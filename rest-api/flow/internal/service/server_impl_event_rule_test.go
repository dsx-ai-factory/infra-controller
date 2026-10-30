// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"context"
	"errors"
	"fmt"
	"math"
	"strings"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/stretchr/testify/require"
	"google.golang.org/genproto/googleapis/rpc/errdetails"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"

	dbquery "github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/query"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/codec"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/deviceinfo"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/component"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/rack"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
)

var _ eventRuleManager = (*mockEventRuleManager)(nil)

func TestFlowServerImpl_CreateEventRule(t *testing.T) {
	tests := []struct {
		name        string
		manager     *mockEventRuleManager
		mutate      func(*pb.CreateEventRuleRequest)
		wantCode    codes.Code
		wantCalled  bool
		wantEnabled bool
	}{
		{name: "existing name", manager: &mockEventRuleManager{createErr: &eventrule.RuleNameConflictError{ID: uuid.MustParse("550e8400-e29b-41d4-a716-446655440000"), Name: "Example"}}, wantCode: codes.AlreadyExists, wantCalled: true},
		{name: "creates disabled rule", manager: &mockEventRuleManager{}, wantCalled: true},
		{name: "legacy creation rejects resource-kind conditions", manager: &mockEventRuleManager{}, mutate: func(req *pb.CreateEventRuleRequest) {
			req.Actions[0].Condition = &pb.EventRuleActionCondition{ResourceKinds: []pb.EventResourceType{pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK}}
		}, wantCode: codes.InvalidArgument},
		{name: "rejects NUL name before creation", manager: &mockEventRuleManager{}, mutate: func(req *pb.CreateEventRuleRequest) { req.Name = "A\x00B" }, wantCode: codes.InvalidArgument},
		{
			name: "preserves v1 description above REST limit", manager: &mockEventRuleManager{}, wantCalled: true,
			mutate: func(req *pb.CreateEventRuleRequest) {
				req.Description = strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)
			},
		},
		{
			name: "creates initially enabled rule atomically", manager: &mockEventRuleManager{}, wantCalled: true, wantEnabled: true,
			mutate: func(req *pb.CreateEventRuleRequest) { enabled := true; req.Enabled = &enabled },
		},
		{
			name:    "rejects invalid action at boundary",
			manager: &mockEventRuleManager{},
			mutate: func(req *pb.CreateEventRuleRequest) {
				req.Actions[0].Spec = nil
			},
			wantCode: codes.InvalidArgument,
		},
		{
			name: "maps runtime validation",
			manager: &mockEventRuleManager{
				createErr: fmt.Errorf("%w: unsupported action", eventrule.ErrInvalidRuleInput),
			},
			wantCode:   codes.InvalidArgument,
			wantCalled: true,
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			server := &FlowServerImpl{eventRuleManager: test.manager}
			req := validCreateEventRuleRequest()
			if test.mutate != nil {
				test.mutate(req)
			}

			client := flowRPCClient(t, server)
			response, err := client.CreateEventRule(t.Context(), req) //nolint:staticcheck // Preserve the deprecated v1 method path and omission behavior.

			require.Equal(t, test.wantCode, status.Code(err))
			require.Equal(t, test.wantCalled, test.manager.createCalls == 1)
			require.Zero(t, test.manager.setEnabledCalls, "creation must pass the initial state directly to Create")
			if test.wantCalled {
				require.Equal(t, test.wantEnabled, test.manager.createInput.Enabled)
				require.Equal(t, req.GetDescription(), test.manager.createInput.Metadata.Description)
			}
			if test.wantCode == codes.AlreadyExists {
				details := status.Convert(err).Details()
				require.Len(t, details, 1)
				resource, ok := details[0].(*errdetails.ResourceInfo)
				require.True(t, ok)
				require.Equal(t, "event_rule", resource.GetResourceType())
				require.Equal(t, "550e8400-e29b-41d4-a716-446655440000", resource.GetResourceName())
			}
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			require.Equal(t, test.manager.rule.ID.String(), response.GetId().GetId())
			require.Equal(t, req.GetDescription(), response.GetDescription())
			require.False(t, response.GetReadOnly())
			require.Equal(t, test.wantEnabled, response.GetEnabled())
			require.Len(t, response.GetActions(), 1)
			require.NotNil(t, response.GetActions()[0].GetNoop())
		})
	}
}

func TestFlowServerImpl_CreateEventRuleWithState(t *testing.T) {
	for _, test := range []struct {
		name       string
		enabled    bool
		legacy     bool
		invalid    bool
		kinds      []pb.EventResourceType
		managerErr error
		wantCode   codes.Code
		wantCalls  int
	}{
		{name: "creates enabled atomically", enabled: true, wantCalls: 1},
		{name: "creates Rack-only policy", enabled: true, kinds: []pb.EventResourceType{pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK}, wantCalls: 1},
		{name: "rejects unknown kind", kinds: []pb.EventResourceType{999}, wantCode: codes.InvalidArgument},
		{name: "rejects unspecified kind", kinds: []pb.EventResourceType{pb.EventResourceType_EVENT_RESOURCE_TYPE_UNSPECIFIED}, wantCode: codes.InvalidArgument},
		{name: "omitted state creates disabled atomically", wantCalls: 1},
		{name: "rejects invalid definition", enabled: true, invalid: true, wantCode: codes.InvalidArgument},
		{name: "preserves name conflict", enabled: true, managerErr: &eventrule.RuleNameConflictError{ID: uuid.New(), Name: "Example"}, wantCode: codes.AlreadyExists, wantCalls: 1},
		{name: "older server does not fall back to legacy creation", enabled: true, legacy: true, wantCode: codes.Unimplemented},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{createErr: test.managerErr}
			legacy := &legacyEventRuleCreateServer{}
			var server pb.FlowServer = &FlowServerImpl{eventRuleManager: manager}
			if test.legacy {
				server = legacy
			}
			client := flowRPCClient(t, server)
			legacyRequest := validCreateEventRuleRequest()
			request := &pb.CreateEventRuleWithStateRequest{
				Name: legacyRequest.GetName(), Description: "Record critical leakage",
				EventType: legacyRequest.GetEventType(), Actions: legacyRequest.GetActions(), Enabled: test.enabled,
			}
			if test.kinds != nil {
				request.Actions[0].Condition = &pb.EventRuleActionCondition{ResourceKinds: test.kinds}
			}
			if test.invalid {
				request.Actions[0].Spec = nil
			}

			response, err := client.CreateEventRuleWithState(t.Context(), request)

			require.Equal(t, test.wantCode, status.Code(err))
			require.Equal(t, test.wantCalls, manager.createCalls)
			require.Zero(t, manager.setEnabledCalls, "initial state belongs in the create transaction")
			require.Zero(t, legacy.createCalls, "unsupported atomic creation must not call the legacy method")
			if test.wantCalls > 0 {
				require.Equal(t, test.enabled, manager.createInput.Enabled)
			}
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			require.Equal(t, manager.rule.ID.String(), response.GetId().GetId())
			require.Equal(t, test.enabled, response.GetEnabled())
			require.Equal(t, request.GetName(), response.GetName())
			require.Equal(t, request.GetDescription(), response.GetDescription())
			require.Len(t, response.GetActions(), 1)
			require.NotNil(t, response.GetActions()[0].GetNoop())
			require.Equal(t, test.kinds, response.GetActions()[0].GetCondition().GetResourceKinds())
			if test.kinds != nil {
				require.Equal(t, []eventrule.ResourceKind{eventrule.ResourceKindRack}, manager.createInput.Policy.Actions[0].Condition.ResourceKinds)
			}
		})
	}
}

// legacyEventRuleCreateServer models a server that only implements the original creation RPC.
type legacyEventRuleCreateServer struct {
	pb.UnimplementedFlowServer
	createCalls int
}

func (s *legacyEventRuleCreateServer) CreateEventRule(context.Context, *pb.CreateEventRuleRequest) (*pb.EventRule, error) {
	s.createCalls++
	return &pb.EventRule{}, nil
}

func TestFlowServerImpl_GetEventRuleReturnsBuiltIn(t *testing.T) {
	manager := &mockEventRuleManager{rule: validAPIEventRule(eventrule.RuleOriginBuiltIn)}
	server := &FlowServerImpl{eventRuleManager: manager}

	response, err := server.GetEventRule(context.Background(), &pb.GetEventRuleRequest{
		RuleId: &pb.UUID{Id: manager.rule.ID.String()},
	})

	require.NoError(t, err)
	require.True(t, response.GetReadOnly())
	require.True(t, response.GetEnabled())
	require.Nil(t, response.GetCreatedAt())
	require.Nil(t, response.GetUpdatedAt())
}

func TestFlowServerImpl_GetEffectiveEventRule(t *testing.T) {
	tests := []struct {
		name     string
		request  func(uuid.UUID) *pb.GetEffectiveEventRuleRequest
		wantKind eventrule.ResourceKind
		wantCode codes.Code
	}{
		{
			name: "rack target",
			request: func(id uuid.UUID) *pb.GetEffectiveEventRuleRequest {
				return &pb.GetEffectiveEventRuleRequest{
					EventType: "hardware.leak.detected",
					Target: &pb.GetEffectiveEventRuleRequest_RackId{
						RackId: &pb.UUID{Id: id.String()},
					},
				}
			},
			wantKind: eventrule.ResourceKindRack,
		},
		{
			name: "component target",
			request: func(id uuid.UUID) *pb.GetEffectiveEventRuleRequest {
				return &pb.GetEffectiveEventRuleRequest{
					EventType: "hardware.leak.detected",
					Target: &pb.GetEffectiveEventRuleRequest_ComponentId{
						ComponentId: &pb.UUID{Id: id.String()},
					},
				}
			},
			wantKind: eventrule.ResourceKindComponent,
		},
		{
			name: "missing target",
			request: func(uuid.UUID) *pb.GetEffectiveEventRuleRequest {
				return &pb.GetEffectiveEventRuleRequest{EventType: "hardware.leak.detected"}
			},
			wantCode: codes.InvalidArgument,
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			targetID := uuid.New()
			manager := &mockEventRuleManager{
				effectiveRule: validAPIEventRule(eventrule.RuleOriginBuiltIn),
			}
			server := &FlowServerImpl{eventRuleManager: manager}

			response, err := server.GetEffectiveEventRule(
				context.Background(),
				test.request(targetID),
			)

			require.Equal(t, test.wantCode, status.Code(err))
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			require.True(t, response.GetReadOnly())
			require.Equal(t, test.wantKind, manager.effectiveTarget.Kind)
			require.Equal(t, targetID, manager.effectiveTarget.ID)
		})
	}
}

func TestFlowServerImpl_QueryEventRules(t *testing.T) {
	tests := map[string]struct {
		filterName *string
		bound      *bool
		enabled    *bool
		eventType  *string
		pagination *pb.Pagination
		page       eventrule.RuleListPage
		wantCode   codes.Code
		wantOffset int
		wantLimit  int
	}{
		"returns filtered page and total": {
			filterName: proto.String("Example"), bound: proto.Bool(false), enabled: proto.Bool(false), eventType: proto.String("hardware.leak.detected"),
			pagination: &pb.Pagination{Offset: 5, Limit: 10},
			page: eventrule.RuleListPage{
				Rules: []*eventrule.Rule{validAPIEventRule(eventrule.RuleOriginPersisted)},
				Total: 42,
			},
			wantOffset: 5,
			wantLimit:  10,
		},
		"uses default pagination": {
			page:      eventrule.RuleListPage{Total: 1},
			wantLimit: dbquery.DefaultPaginationLimit,
		},
		"returns total beyond int32": {
			page:      eventrule.RuleListPage{Total: math.MaxInt32 + 1},
			wantLimit: dbquery.DefaultPaginationLimit,
		},
		"rejects invalid pagination": {
			pagination: &pb.Pagination{},
			wantCode:   codes.InvalidArgument,
		},
		"rejects NUL name before listing": {filterName: proto.String("A\x00B"), wantCode: codes.InvalidArgument},
	}

	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			manager := &mockEventRuleManager{listPage: test.page}
			server := &FlowServerImpl{eventRuleManager: manager}

			response, err := flowRPCClient(t, server).QueryEventRules(
				t.Context(),
				&pb.QueryEventRulesRequest{Pagination: test.pagination, Name: test.filterName, Bound: test.bound, Enabled: test.enabled, EventType: test.eventType},
			)

			require.Equal(t, test.wantCode, status.Code(err))
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				require.Zero(t, manager.listCalls)
				return
			}

			require.EqualValues(t, test.page.Total, response.GetTotal())
			require.Len(t, response.GetRules(), len(test.page.Rules))
			require.Equal(t, 1, manager.listCalls)
			require.Equal(t, test.wantOffset, manager.listRequest.Offset)
			require.Equal(t, test.wantLimit, manager.listRequest.Limit)
			require.Equal(t, test.filterName, manager.listRequest.Filter.Name)
			require.Equal(t, test.bound, manager.listRequest.Filter.Bound)
			require.Equal(t, test.enabled, manager.listRequest.Filter.Enabled)
			if test.eventType != nil {
				require.NotNil(t, manager.listRequest.Filter.EventType)
				require.Equal(t, eventrule.Type(*test.eventType), *manager.listRequest.Filter.EventType)
			}
			for i, rule := range test.page.Rules {
				require.Equal(t, rule.ID.String(), response.GetRules()[i].GetId().GetId())
			}
		})
	}
	t.Run("older server rejects query without listing", func(t *testing.T) {
		server := &legacyEventRuleListServer{}
		response, err := flowRPCClient(t, server).QueryEventRules(t.Context(), &pb.QueryEventRulesRequest{Name: proto.String("Example"), Bound: proto.Bool(false)})
		require.Equal(t, codes.Unimplemented, status.Code(err))
		require.Nil(t, response)
		require.Zero(t, server.listCalls)
	})
}

func TestFlowServerImpl_ListEventRules(t *testing.T) {
	for _, test := range []struct {
		name    string
		request *pb.ListEventRulesRequest
		offset  int
		limit   int
		code    codes.Code
	}{
		{name: "empty request defaults", limit: dbquery.DefaultPaginationLimit},
		{name: "published v1 filters and pagination", request: &pb.ListEventRulesRequest{EventType: proto.String("hardware.leak.detected"), Enabled: proto.Bool(false), Pagination: &pb.Pagination{Offset: 2, Limit: 3}}, offset: 2, limit: 3},
		{name: "invalid pagination", request: &pb.ListEventRulesRequest{Pagination: &pb.Pagination{}}, code: codes.InvalidArgument},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{listPage: eventrule.RuleListPage{Rules: []*eventrule.Rule{validAPIEventRule(eventrule.RuleOriginPersisted)}, Total: 7}}
			response, err := flowRPCClient(t, &FlowServerImpl{eventRuleManager: manager}).ListEventRules(t.Context(), test.request)
			require.Equal(t, test.code, status.Code(err))
			if test.code != codes.OK {
				require.Nil(t, response)
				require.Zero(t, manager.listCalls)
				return
			}
			require.Equal(t, 1, manager.listCalls)
			require.Equal(t, test.offset, manager.listRequest.Offset)
			require.Equal(t, test.limit, manager.listRequest.Limit)
			require.Nil(t, manager.listRequest.Filter.Bound)
			require.Nil(t, manager.listRequest.Filter.Name)
			if test.request != nil {
				require.Equal(t, eventrule.Type(test.request.GetEventType()), *manager.listRequest.Filter.EventType)
				require.NotNil(t, manager.listRequest.Filter.Enabled)
				require.False(t, *manager.listRequest.Filter.Enabled)
			}
			require.EqualValues(t, 7, response.GetTotal())
			require.Len(t, response.GetRules(), 1)
			require.Equal(t, manager.listPage.Rules[0].ID.String(), response.GetRules()[0].GetId().GetId())
		})
	}
}

// legacyEventRuleListServer implements the published v1 list method without the new query method.
type legacyEventRuleListServer struct {
	pb.UnimplementedFlowServer
	listCalls int
}

func (s *legacyEventRuleListServer) ListEventRules(context.Context, *pb.ListEventRulesRequest) (*pb.ListEventRulesResponse, error) {
	s.listCalls++
	return &pb.ListEventRulesResponse{}, nil
}

func TestFlowServerImpl_UpdateEventRule(t *testing.T) {
	const id = "550e8400-e29b-41d4-a716-446655440000"
	description := strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)
	for _, test := range []struct {
		name       string
		actions    bool
		change     func(*pb.UpdateEventRuleRequest)
		managerErr error
		code       codes.Code
		called     bool
	}{
		{name: "metadata preserves UUID and long v1 description", called: true},
		{name: "replaces complete action list", actions: true, called: true},
		{name: "legacy action update rejects resource-kind conditions", actions: true, change: func(r *pb.UpdateEventRuleRequest) {
			r.GetActions().Actions[0].Condition = &pb.EventRuleActionCondition{ResourceKinds: []pb.EventResourceType{pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT}}
		}, code: codes.InvalidArgument},
		{name: "missing update", change: func(r *pb.UpdateEventRuleRequest) { r.Update = nil }, code: codes.InvalidArgument},
		{name: "invalid ID", change: func(r *pb.UpdateEventRuleRequest) { r.RuleId.Id = "invalid" }, code: codes.InvalidArgument},
		{name: "invalid action", actions: true, change: func(r *pb.UpdateEventRuleRequest) { r.GetActions().Actions[0].Spec = nil }, code: codes.InvalidArgument},
		{name: "missing policy", managerErr: eventrule.ErrRuleNotFound, code: codes.NotFound, called: true},
		{name: "built-in immutable", managerErr: eventrule.ErrBuiltInRuleImmutable, code: codes.FailedPrecondition, called: true},
		{name: "occupied name", managerErr: eventrule.ErrRuleNameConflict, code: codes.AlreadyExists, called: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{rule: validAPIEventRule(eventrule.RuleOriginPersisted), updateErr: test.managerErr}
			manager.rule.ID = uuid.MustParse(id)
			request := &pb.UpdateEventRuleRequest{RuleId: &pb.UUID{Id: id}, Update: &pb.UpdateEventRuleRequest_Metadata{Metadata: &pb.EventRuleMetadataUpdate{Name: "Renamed policy", Description: description}}}
			if test.actions {
				request.Update = &pb.UpdateEventRuleRequest_Actions{Actions: &pb.EventRuleActionsUpdate{Actions: []*pb.EventRuleAction{{Name: "updated", Spec: &pb.EventRuleAction_Noop{Noop: &pb.EventRuleNoopAction{Reason: "new action"}}}}}}
			}
			if test.change != nil {
				test.change(request)
			}
			client := flowRPCClient(t, &FlowServerImpl{eventRuleManager: manager})
			response, err := client.UpdateEventRule(t.Context(), request) //nolint:staticcheck // Preserve the published v1 method path.
			require.Equal(t, test.code, status.Code(err))
			require.Equal(t, test.called, manager.metadataCalls+manager.actionsCalls == 1)
			require.Zero(t, manager.getByIDCalls, "return the mutation snapshot without a later read")
			if test.called {
				require.Equal(t, uuid.MustParse(id), manager.updateID)
			}
			if test.code != codes.OK {
				require.Nil(t, response)
				return
			}
			require.Equal(t, id, response.GetId().GetId())
			if test.actions {
				require.Zero(t, manager.metadataCalls)
				require.Len(t, response.GetActions(), 1)
				require.Equal(t, "updated", response.GetActions()[0].GetName())
				require.Equal(t, "new action", response.GetActions()[0].GetNoop().GetReason())
			} else {
				require.Zero(t, manager.actionsCalls)
				require.Equal(t, "Renamed policy", response.GetName())
				require.Equal(t, description, response.GetDescription())
			}
		})
	}
}

func TestFlowServerImpl_SetEventRuleEnabled(t *testing.T) {
	id := uuid.New()
	for _, test := range []struct {
		name       string
		ruleID     *pb.UUID
		enabled    *bool
		managerErr error
		code       codes.Code
		wantCalls  int
		laterState *bool
	}{
		{name: "enable", ruleID: &pb.UUID{Id: id.String()}, enabled: proto.Bool(true), wantCalls: 1},
		{name: "disable", ruleID: &pb.UUID{Id: id.String()}, enabled: proto.Bool(false), wantCalls: 1},
		{name: "later mutation preserves this response", ruleID: &pb.UUID{Id: id.String()}, enabled: proto.Bool(true), wantCalls: 1, laterState: proto.Bool(false)},
		{name: "missing state", ruleID: &pb.UUID{Id: id.String()}, code: codes.InvalidArgument},
		{name: "missing ID", enabled: proto.Bool(false), code: codes.InvalidArgument},
		{name: "invalid ID", ruleID: &pb.UUID{Id: "invalid"}, enabled: proto.Bool(true), code: codes.InvalidArgument},
		{name: "read-only rule", ruleID: &pb.UUID{Id: id.String()}, enabled: proto.Bool(true), managerErr: eventrule.ErrBuiltInRuleImmutable, code: codes.FailedPrecondition, wantCalls: 1},
		{name: "unknown rule", ruleID: &pb.UUID{Id: id.String()}, enabled: proto.Bool(false), managerErr: eventrule.ErrRuleNotFound, code: codes.NotFound, wantCalls: 1},
		{name: "storage failure", ruleID: &pb.UUID{Id: id.String()}, enabled: proto.Bool(true), managerErr: errors.New("store unavailable"), code: codes.Internal, wantCalls: 1},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{setEnabledErr: test.managerErr, rule: validAPIEventRule(eventrule.RuleOriginPersisted), laterEnabled: test.laterState}
			if test.enabled != nil {
				manager.rule.Enabled = !*test.enabled
			}
			server := &FlowServerImpl{eventRuleManager: manager}
			response, err := server.SetEventRuleEnabled(t.Context(), &pb.SetEventRuleEnabledRequest{RuleId: test.ruleID, Enabled: test.enabled})
			require.Equal(t, test.code, status.Code(err))
			require.Equal(t, test.wantCalls, manager.setEnabledCalls)
			require.Zero(t, manager.getByIDCalls, "return the mutation snapshot without a separate read")
			if test.wantCalls > 0 {
				require.Equal(t, id, manager.setEnabledID)
			}
			if test.code != codes.OK {
				require.Nil(t, response)
				return
			}
			require.Equal(t, *test.enabled, response.GetEnabled())
			if test.laterState != nil {
				require.Equal(t, *test.laterState, manager.rule.Enabled)
			}
		})
	}
}

func TestFlowServerImpl_EnableEventRule(t *testing.T) {
	testEventRuleStateAlias(t, true, func(ctx context.Context, client pb.FlowClient, id *pb.UUID) (*pb.EventRule, error) {
		return client.EnableEventRule(ctx, &pb.EnableEventRuleRequest{RuleId: id}) //nolint:staticcheck // Exercise the deprecated v1 method path.
	})
}

func TestFlowServerImpl_DisableEventRule(t *testing.T) {
	testEventRuleStateAlias(t, false, func(ctx context.Context, client pb.FlowClient, id *pb.UUID) (*pb.EventRule, error) {
		return client.DisableEventRule(ctx, &pb.DisableEventRuleRequest{RuleId: id}) //nolint:staticcheck // Exercise the deprecated v1 method path.
	})
}

func testEventRuleStateAlias(
	t *testing.T,
	enabled bool,
	invoke func(context.Context, pb.FlowClient, *pb.UUID) (*pb.EventRule, error),
) {
	t.Helper()
	id := uuid.New()
	for _, test := range []struct {
		name       string
		managerErr error
		code       codes.Code
	}{
		{name: "changes state through the legacy RPC"},
		{name: "forwards manager error", managerErr: eventrule.ErrRuleNotFound, code: codes.NotFound},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{setEnabledErr: test.managerErr, rule: validAPIEventRule(eventrule.RuleOriginPersisted)}
			manager.rule.Enabled = !enabled
			client := flowRPCClient(t, &FlowServerImpl{eventRuleManager: manager})
			response, err := invoke(t.Context(), client, &pb.UUID{Id: id.String()})
			require.Equal(t, test.code, status.Code(err))
			require.Equal(t, 1, manager.setEnabledCalls)
			require.Equal(t, id, manager.setEnabledID)
			require.Zero(t, manager.getByIDCalls, "return the mutation snapshot without a separate read")
			if test.code != codes.OK {
				require.Nil(t, response)
				return
			}
			require.Equal(t, enabled, response.GetEnabled())
			require.Equal(t, enabled, manager.rule.Enabled)
		})
	}
}

func TestFlowServerImpl_DeleteEventRule(t *testing.T) {
	id := uuid.New()
	for _, test := range []struct {
		name       string
		ruleID     *pb.UUID
		managerErr error
		code       codes.Code
	}{
		{name: "unbound policy", ruleID: &pb.UUID{Id: id.String()}},
		{name: "missing policy ID", code: codes.InvalidArgument},
		{name: "invalid policy ID", ruleID: &pb.UUID{Id: "invalid"}, code: codes.InvalidArgument},
		{name: "bound policy", ruleID: &pb.UUID{Id: id.String()}, managerErr: fmt.Errorf("%w: remaining assignment", eventrule.ErrBindingConflict), code: codes.AlreadyExists},
		{name: "unknown policy", ruleID: &pb.UUID{Id: id.String()}, managerErr: eventrule.ErrRuleNotFound, code: codes.NotFound},
		{name: "built-in policy", ruleID: &pb.UUID{Id: id.String()}, managerErr: eventrule.ErrBuiltInRuleImmutable, code: codes.FailedPrecondition},
		{name: "storage failure", ruleID: &pb.UUID{Id: id.String()}, managerErr: fmt.Errorf("storage failure"), code: codes.Internal},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{deleteErr: test.managerErr}
			server := &FlowServerImpl{eventRuleManager: manager}
			response, err := server.DeleteEventRule(t.Context(), &pb.DeleteEventRuleRequest{RuleId: test.ruleID})
			require.Equal(t, test.code, status.Code(err))
			if test.code == codes.InvalidArgument {
				require.Equal(t, uuid.Nil, manager.deletedRuleID)
			} else {
				require.Equal(t, id, manager.deletedRuleID)
			}
			if test.code != codes.OK {
				require.Nil(t, response)
				return
			}
			require.NotNil(t, response)
		})
	}
}

func TestFlowServerImpl_DeleteEventRuleIfUnbound(t *testing.T) {
	for _, test := range []struct {
		name       string
		legacy     bool
		managerErr error
		wantCode   codes.Code
	}{
		{name: "deletes an unbound policy"},
		{name: "preserves a bound policy", managerErr: eventrule.ErrBindingConflict, wantCode: codes.AlreadyExists},
		{name: "older server does not fall back to cascading deletion", legacy: true, wantCode: codes.Unimplemented},
	} {
		t.Run(test.name, func(t *testing.T) {
			id := uuid.New()
			manager := &mockEventRuleManager{deleteErr: test.managerErr}
			legacy := &legacyEventRuleDeleteServer{}
			var server pb.FlowServer = &FlowServerImpl{eventRuleManager: manager}
			if test.legacy {
				server = legacy
			}
			client := flowRPCClient(t, server)
			response, err := client.DeleteEventRuleIfUnbound(t.Context(), &pb.DeleteEventRuleRequest{RuleId: &pb.UUID{Id: id.String()}})
			require.Equal(t, test.wantCode, status.Code(err))
			require.Zero(t, legacy.deleteCalls, "unsupported conditional deletion must not call the legacy method")
			if test.legacy {
				require.Equal(t, uuid.Nil, manager.deletedRuleID)
			} else {
				require.Equal(t, id, manager.deletedRuleID)
			}
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			require.NotNil(t, response)
		})
	}
}

// legacyEventRuleDeleteServer models a server implementing only the original deletion RPC.
type legacyEventRuleDeleteServer struct {
	pb.UnimplementedFlowServer
	deleteCalls int
}

func (s *legacyEventRuleDeleteServer) DeleteEventRule(context.Context, *pb.DeleteEventRuleRequest) (*emptypb.Empty, error) {
	s.deleteCalls++
	return &emptypb.Empty{}, nil
}

func TestFlowServerImpl_CreateEventRuleBinding(t *testing.T) {
	rackID := uuid.New()
	tests := map[string]struct {
		scope       *pb.EventRuleScope
		bindErr     error
		wantCode    codes.Code
		noInventory bool
	}{
		"creates Site binding":             {},
		"legacy canonical Rack scope":      {scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}},
		"external Rack scope":              {scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}},
		"canonical Rack without inventory": {scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}, noInventory: true},
		"invalid rack scope":               {bindErr: fmt.Errorf("%w: rack does not exist", eventrule.ErrInvalidRuleInput), wantCode: codes.InvalidArgument},
		"hierarchy conflict":               {bindErr: fmt.Errorf("%w: mixed scope", eventrule.ErrBindingConflict), wantCode: codes.FailedPrecondition},
	}
	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			manager := &mockEventRuleManager{bindErr: test.bindErr}
			inventory := newMockManager()
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}
			if test.noInventory {
				server.inventoryManager = nil
			}
			rule := manager.ensureRule()
			scope := test.scope
			wantScope := eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}
			if scope == nil {
				scope = &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE}
				wantScope = eventrule.Scope{Type: eventrule.ScopeTypeSite}
			}
			response, err := server.CreateEventRuleBinding(t.Context(), &pb.CreateEventRuleBindingRequest{RuleId: &pb.UUID{Id: rule.ID.String()}, Scope: scope})
			require.Equal(t, test.wantCode, status.Code(err))
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			require.NotNil(t, response)
			require.EqualValues(t, 17, response.GetRevision())
			require.Equal(t, wantScope, manager.binding.Scope)
			require.Nil(t, response.GetScope().RackExternalId)
			if wantScope.Type == eventrule.ScopeTypeRack {
				require.Equal(t, rackID.String(), response.GetScope().GetId().GetId())
				if test.noInventory {
					require.Nil(t, response.RackExternalId)
				} else {
					require.Equal(t, "rack-17", response.GetRackExternalId())
				}
			} else {
				require.Nil(t, response.GetScope().GetId())
				require.Nil(t, response.RackExternalId)
			}
		})
	}
}

func TestFlowServerImpl_GetEventRuleBinding(t *testing.T) {
	rackID := uuid.New()
	legacyRequest := &pb.GetEventRuleBindingRequest{}
	require.NoError(t, protojson.Unmarshal([]byte(`{"eventType":"hardware.leak.detected","scope":{"type":"EVENT_RULE_SCOPE_TYPE_SITE"}}`), legacyRequest))
	for _, test := range []struct {
		name       string
		request    *pb.GetEventRuleBindingRequest
		found      bool
		lookupErr  error
		wantLookup bool
		wantScope  eventrule.Scope
		wantCode   codes.Code
	}{
		{name: "legacy Site request with absent binding", request: legacyRequest, wantLookup: true, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeSite}, wantCode: codes.NotFound},
		{name: "legacy canonical Rack scope", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}}, found: true, wantLookup: true, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}},
		{name: "external Rack scope", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}}, found: true, wantLookup: true, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}},
		{name: "raw inventory failure stops binding read", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}}, lookupErr: errors.New("NVLink domain query failed"), wantCode: codes.Internal},
		{name: "unknown public Rack", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")}}, wantCode: codes.NotFound},
		{name: "invalid canonical scope", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK}}, wantCode: codes.InvalidArgument},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{}
			if test.found {
				manager.binding = &eventrule.Binding{ID: uuid.New(), RuleID: uuid.New(), EventType: "hardware.leak.detected", Scope: test.wantScope}
			}
			inventory := newMockManager()
			inventory.rackLookupErr = test.lookupErr
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}
			response, err := server.GetEventRuleBinding(t.Context(), test.request)
			require.Equal(t, test.wantCode, status.Code(err))
			if test.wantLookup {
				require.Equal(t, 1, manager.bindingLookupCalls)
				require.Equal(t, test.wantScope, manager.bindingLookupScope)
				require.Equal(t, eventrule.Type("hardware.leak.detected"), manager.bindingLookupEventType)
			} else {
				require.Zero(t, manager.bindingLookupCalls)
			}
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			require.Equal(t, rackID.String(), response.GetScope().GetId().GetId())
			require.Nil(t, response.GetScope().RackExternalId)
		})
	}
}

func TestFlowServerImpl_ListEventRuleBindings(t *testing.T) {
	rackID, policyID := uuid.New(), uuid.New()
	uuidExternalID := uuid.NewString()
	for _, test := range []struct {
		name        string
		mutate      func(*pb.ListEventRuleBindingsRequest)
		wantType    eventrule.Type
		wantScope   eventrule.ScopeType
		wantRack    uuid.UUID
		wantPolicy  uuid.UUID
		bad         bool
		missingRack bool
		externalID  string
	}{
		{name: "all assignments"},
		{name: "event type", mutate: func(r *pb.ListEventRuleBindingsRequest) { v := "hardware.leak.detected"; r.EventType = &v }, wantType: "hardware.leak.detected"},
		{name: "Rack scope", mutate: func(r *pb.ListEventRuleBindingsRequest) {
			r.ScopeType = pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK
		}, wantScope: eventrule.ScopeTypeRack},
		{name: "UUID-shaped external ID matching another Rack UUID", mutate: func(r *pb.ListEventRuleBindingsRequest) { r.RackId = &uuidExternalID }, externalID: uuidExternalID, wantRack: rackID},
		{name: "public Rack", mutate: func(r *pb.ListEventRuleBindingsRequest) { v := "rack-17"; r.RackId = &v }, wantRack: rackID},
		{name: "unknown public Rack", mutate: func(r *pb.ListEventRuleBindingsRequest) { v := "missing-rack"; r.RackId = &v }, missingRack: true},
		{name: "policy filter", mutate: func(r *pb.ListEventRuleBindingsRequest) { r.RuleId = &pb.UUID{Id: policyID.String()} }, wantPolicy: policyID},
		{name: "empty event type", mutate: func(r *pb.ListEventRuleBindingsRequest) { v := ""; r.EventType = &v }, bad: true},
		{name: "unknown scope", mutate: func(r *pb.ListEventRuleBindingsRequest) { r.ScopeType = pb.EventRuleScopeType(99) }, bad: true},
		{name: "invalid policy UUID", mutate: func(r *pb.ListEventRuleBindingsRequest) { r.RuleId = &pb.UUID{Id: "bad"} }, bad: true},
		{name: "Site and Rack", mutate: func(r *pb.ListEventRuleBindingsRequest) {
			r.ScopeType = pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE
			v := "rack-17"
			r.RackId = &v
		}, bad: true},
		{name: "negative offset", mutate: func(r *pb.ListEventRuleBindingsRequest) { r.Pagination.Offset = -1 }, bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{}
			inventory := newMockManager()
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			if test.externalID != "" {
				inventory.racks[rackID].ExternalID = test.externalID
				otherID := uuid.MustParse(test.externalID)
				inventory.racks[otherID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: otherID}, ExternalID: "other-rack"}
			}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}
			request := &pb.ListEventRuleBindingsRequest{Pagination: &pb.Pagination{Offset: 2, Limit: 3}}
			if test.mutate != nil {
				test.mutate(request)
			}
			response, err := server.ListEventRuleBindings(t.Context(), request)
			if test.bad {
				require.Equal(t, codes.InvalidArgument, status.Code(err))
				return
			}
			require.NoError(t, err)
			require.Empty(t, response.GetBindings())
			require.Zero(t, inventory.rackExternalIDCalls, "empty pages need no identity lookup")
			if test.missingRack {
				require.Equal(t, eventrule.BindingListRequest{}, manager.bindingQuery)
				return
			}
			require.Equal(t, eventrule.BindingListRequest{EventType: test.wantType, RuleID: test.wantPolicy, ScopeType: test.wantScope, RackID: test.wantRack, Offset: 2, Limit: 3}, manager.bindingQuery)
		})
	}
	t.Run("page identity enrichment", func(t *testing.T) {
		first, second, missing, unidentified := uuid.New(), uuid.New(), uuid.New(), uuid.New()
		makeBinding := func(scope eventrule.Scope, eventType eventrule.Type) eventrule.Binding {
			return eventrule.Binding{ID: uuid.New(), RuleID: uuid.New(), EventType: eventType, Scope: scope, Revision: 17}
		}
		site := makeBinding(eventrule.Scope{Type: eventrule.ScopeTypeSite}, "hardware.leak.detected")
		rows := []eventrule.Binding{
			makeBinding(eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: second}, "hardware.leak.detected"), site,
			makeBinding(eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: first}, "hardware.leak.detected"),
			makeBinding(eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: second}, "test.other"),
			makeBinding(eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: missing}, "hardware.leak.detected"),
			makeBinding(eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: unidentified}, "hardware.leak.detected"),
		}
		for _, test := range []struct {
			name        string
			siteOnly    bool
			noInventory bool
			err         error
			calls       int
		}{
			{name: "mixed page keeps order and omits unresolved identities", calls: 1},
			{name: "inventory error keeps canonical page", err: errors.New("inventory database unavailable"), calls: 1},
			{name: "unconfigured inventory keeps canonical page", noInventory: true},
			{name: "Site page skips inventory", siteOnly: true},
		} {
			t.Run(test.name, func(t *testing.T) {
				page := rows
				if test.siteOnly {
					page = []eventrule.Binding{site}
				}
				manager := &mockEventRuleManager{bindingRows: page, bindingTotal: 23}
				inventory := newMockManager()
				inventory.rackLookupErr = errors.New("single Rack lookups must not be used for page enrichment")
				inventory.rackExternalIDErr = test.err
				inventory.racks[first] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: first}, ExternalID: "rack-z"}
				inventory.racks[second] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: second}, ExternalID: "rack-a"}
				inventory.racks[unidentified] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: unidentified}}
				server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}
				if test.noInventory {
					server.inventoryManager = nil
				}
				response, err := server.ListEventRuleBindings(t.Context(), &pb.ListEventRuleBindingsRequest{Pagination: &pb.Pagination{Offset: 2, Limit: 6}})
				require.NoError(t, err)
				require.EqualValues(t, 23, response.GetTotal())
				require.Len(t, response.GetBindings(), len(page))
				require.Equal(t, test.calls, inventory.rackExternalIDCalls)
				require.Zero(t, inventory.rackLookupCalls)
				if test.calls > 0 {
					requested := make(map[uuid.UUID]bool)
					for _, id := range inventory.rackExternalIDArgs {
						requested[id] = true
					}
					require.Equal(t, map[uuid.UUID]bool{first: true, second: true, missing: true, unidentified: true}, requested)
				}
				for i, original := range page {
					got := response.Bindings[i]
					require.Equal(t, original.ID.String(), got.GetId().GetId(), "preserve page order")
					require.Equal(t, original.RuleID.String(), got.GetRuleId().GetId())
					require.EqualValues(t, original.Revision, got.GetRevision())
					require.Nil(t, got.GetScope().RackExternalId)
					want := ""
					if !test.noInventory && test.err == nil && original.Scope.Type == eventrule.ScopeTypeRack {
						want = map[uuid.UUID]string{first: "rack-z", second: "rack-a"}[original.Scope.ID]
					}
					require.Equal(t, want, got.GetRackExternalId())
					if want == "" {
						require.Nil(t, got.RackExternalId)
					}
					if original.Scope.Type == eventrule.ScopeTypeRack {
						require.Equal(t, original.Scope.ID.String(), got.GetScope().GetId().GetId())
					} else {
						require.Nil(t, got.GetScope().GetId())
					}
				}
			})
		}
	})

}

func TestFlowServerImpl_PutEventRuleBinding(t *testing.T) {
	for _, test := range []struct {
		name             string
		expectedRevision *int64
		created          bool
		rackScope        bool
		managerErr       error
		wantCode         codes.Code
	}{
		{name: "assign Site", created: true},
		{name: "conditional replacement", expectedRevision: proto.Int64(7)},
		{name: "occupied scope requires revision", managerErr: eventrule.ErrBindingRevisionMismatch, wantCode: codes.AlreadyExists},
		{name: "invalid revision", expectedRevision: proto.Int64(0), wantCode: codes.InvalidArgument},
		{name: "stale revision", expectedRevision: proto.Int64(7), managerErr: eventrule.ErrBindingRevisionMismatch, wantCode: codes.AlreadyExists},
		{name: "resolve public Rack and return public identifier", rackScope: true, created: true},
		{name: "missing body policy is invalid input", managerErr: eventrule.ErrRuleNotFound, wantCode: codes.InvalidArgument},
		{name: "policy type mismatch is invalid input", managerErr: eventrule.ErrInvalidRuleInput, wantCode: codes.InvalidArgument},
	} {
		t.Run(test.name, func(t *testing.T) {
			policyID, rackID := uuid.New(), uuid.New()
			manager := &mockEventRuleManager{bindErr: test.managerErr, bindingCreated: test.created}
			inventory := newMockManager()
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}
			scope := &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE}
			if test.rackScope {
				scope.Type = pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK
				scope.RackExternalId = proto.String("rack-17")
			}
			response, err := server.PutEventRuleBinding(t.Context(), &pb.PutEventRuleBindingRequest{ExpectedRevision: test.expectedRevision, RuleId: &pb.UUID{Id: policyID.String()}, EventType: "hardware.leak.detected", Scope: scope})
			require.Equal(t, test.wantCode, status.Code(err))
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			if test.expectedRevision != nil {
				require.Equal(t, *test.expectedRevision, manager.bindingExpectedRevision)
			}
			require.EqualValues(t, 11, response.GetBinding().GetRevision())
			require.Equal(t, test.created, response.GetCreated())
			require.Nil(t, response.GetBinding().GetScope().RackExternalId)
			require.Equal(t, policyID.String(), response.GetBinding().GetRuleId().GetId())
			require.Equal(t, "hardware.leak.detected", response.GetBinding().GetEventType())
			if test.rackScope {
				require.Equal(t, rackID, manager.binding.Scope.ID)
				require.Equal(t, rackID.String(), response.GetBinding().GetScope().GetId().GetId())
				require.Equal(t, "rack-17", response.GetBinding().GetRackExternalId())
			} else {
				require.Equal(t, eventrule.Scope{Type: eventrule.ScopeTypeSite}, manager.binding.Scope)
			}
		})
	}
}

func TestFlowServerImpl_DeleteEventRuleBinding(t *testing.T) {
	policyID, rackID := uuid.New(), uuid.New()
	eventType := eventrule.Type("hardware.leak.detected")
	siteScope := eventrule.Scope{Type: eventrule.ScopeTypeSite}
	validRequest := func() *pb.DeleteEventRuleBindingRequest {
		return &pb.DeleteEventRuleBindingRequest{
			EventType:      string(eventType),
			ExpectedRuleId: &pb.UUID{Id: policyID.String()},
			Scope: &pb.EventRuleScope{
				Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE,
			},
		}
	}

	legacyRequest := &pb.DeleteEventRuleBindingRequest{}
	require.NoError(t, protojson.Unmarshal([]byte(`{"eventType":"hardware.leak.detected","scope":{"type":"EVENT_RULE_SCOPE_TYPE_SITE"}}`), legacyRequest))
	tests := map[string]struct {
		request    *pb.DeleteEventRuleBindingRequest
		unbindErr  error
		wantCode   codes.Code
		wantRuleID uuid.UUID
		wantScope  eventrule.Scope
		lookupErr  error
	}{
		"deletes resolution slot": {
			request:    validRequest(),
			wantCode:   codes.OK,
			wantRuleID: policyID,
		},
		"legacy canonical Rack scope without expected policy": {
			request:   &pb.DeleteEventRuleBindingRequest{EventType: string(eventType), Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}},
			wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID},
		},
		"external Rack scope with expected policy": {
			request:   &pb.DeleteEventRuleBindingRequest{EventType: string(eventType), Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}, ExpectedRuleId: &pb.UUID{Id: policyID.String()}},
			wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}, wantRuleID: policyID,
		},
		"invalid event type": {
			request: &pb.DeleteEventRuleBindingRequest{
				EventType:      "Invalid",
				Scope:          validRequest().Scope,
				ExpectedRuleId: validRequest().ExpectedRuleId,
			},
			wantCode: codes.InvalidArgument,
		},
		"legacy request without expected policy": {
			request:  legacyRequest,
			wantCode: codes.OK,
		},
		"empty expected policy": {
			request:  &pb.DeleteEventRuleBindingRequest{EventType: string(eventType), Scope: validRequest().Scope, ExpectedRuleId: &pb.UUID{}},
			wantCode: codes.InvalidArgument,
		},
		"zero expected policy": {
			request:  &pb.DeleteEventRuleBindingRequest{EventType: string(eventType), Scope: validRequest().Scope, ExpectedRuleId: &pb.UUID{Id: uuid.Nil.String()}},
			wantCode: codes.InvalidArgument,
		},
		"malformed expected policy": {
			request:  &pb.DeleteEventRuleBindingRequest{EventType: string(eventType), Scope: validRequest().Scope, ExpectedRuleId: &pb.UUID{Id: "invalid"}},
			wantCode: codes.InvalidArgument,
		},
		"policy replaced": {
			request:   validRequest(),
			unbindErr: eventrule.ErrBindingRuleMismatch,
			wantCode:  codes.AlreadyExists,
		},
		"missing scope": {
			request: &pb.DeleteEventRuleBindingRequest{
				EventType:      string(eventType),
				ExpectedRuleId: &pb.UUID{Id: policyID.String()},
			},
			wantCode: codes.InvalidArgument,
		},
		"raw inventory failure stops deletion": {
			request:   &pb.DeleteEventRuleBindingRequest{EventType: string(eventType), ExpectedRuleId: validRequest().ExpectedRuleId, Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}},
			lookupErr: errors.New("NVLink domain query failed"), wantCode: codes.Internal,
		},
		"unknown public Rack": {
			request: &pb.DeleteEventRuleBindingRequest{
				EventType:      string(eventType),
				ExpectedRuleId: &pb.UUID{Id: policyID.String()},
				Scope:          &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")},
			},
			wantCode: codes.NotFound,
		},
		"binding not found": {
			request:   validRequest(),
			unbindErr: fmt.Errorf("%w: missing binding", eventrule.ErrBindingNotFound),
			wantCode:  codes.NotFound,
		},
	}

	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			manager := &mockEventRuleManager{unbindErr: test.unbindErr}
			inventory := newMockManager()
			inventory.rackLookupErr = test.lookupErr
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}

			response, err := server.DeleteEventRuleBinding(
				context.Background(),
				test.request,
			)

			require.Equal(t, test.wantCode, status.Code(err))
			if test.lookupErr != nil {
				require.Empty(t, manager.unboundEventType)
			}
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}

			require.NotNil(t, response)
			require.Equal(t, eventType, manager.unboundEventType)
			wantScope := test.wantScope
			if wantScope.Type == "" {
				wantScope = siteScope
			}
			require.Equal(t, wantScope, manager.unboundScope)
			require.Equal(t, test.wantRuleID, manager.unboundRuleID)
		})
	}
}

func TestFlowServerImpl_resolveEventRuleScope(t *testing.T) {
	rackID, externalRackID := uuid.New(), uuid.New()
	uuidExternalID := uuid.NewString()
	inventory := newMockManager()
	inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-external-1"}
	inventory.racks[externalRackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: externalRackID}, ExternalID: uuidExternalID}
	decoyID := uuid.MustParse(uuidExternalID)
	inventory.racks[decoyID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: decoyID}, ExternalID: "different-external-id"}
	for _, test := range []struct {
		name        string
		scope       *pb.EventRuleScope
		lookupErr   error
		noInventory bool
		wantScope   eventrule.Scope
		wantCode    codes.Code
	}{
		{name: "Site needs no inventory lookup", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE}, noInventory: true, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeSite}},
		{name: "canonical Rack UUID needs no inventory lookup", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}, noInventory: true, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}},
		{name: "external Rack ID", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-external-1")}, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}},
		{name: "UUID-shaped external ID does not select an internal UUID", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: &uuidExternalID}, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: externalRackID}},
		{name: "missing scope", wantCode: codes.InvalidArgument},
		{name: "Site with canonical ID", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE, Id: &pb.UUID{Id: rackID.String()}}, wantCode: codes.InvalidArgument},
		{name: "Site with external ID", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE, RackExternalId: proto.String("rack-external-1")}, wantCode: codes.InvalidArgument},
		{name: "Rack without identifier", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK}, wantCode: codes.InvalidArgument},
		{name: "both identifiers rejected before lookup", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}, RackExternalId: proto.String("rack-external-1")}, noInventory: true, wantCode: codes.InvalidArgument},
		{name: "NUL external ID rejected before lookup", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-\x0017")}, noInventory: true, wantCode: codes.InvalidArgument},
		{name: "empty external ID rejected before lookup", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("")}, noInventory: true, wantCode: codes.InvalidArgument},
		{name: "malformed canonical Rack UUID", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: "not-a-uuid"}}, wantCode: codes.InvalidArgument},
		{name: "zero canonical Rack UUID", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: uuid.Nil.String()}}, wantCode: codes.InvalidArgument},
		{name: "unknown scope type", scope: &pb.EventRuleScope{}, wantCode: codes.InvalidArgument},
		{name: "raw inventory failure", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-external-1")}, lookupErr: errors.New("NVLink domain query failed"), wantCode: codes.Internal},
		{name: "preserves inventory Unavailable", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-external-1")}, lookupErr: status.Error(codes.Unavailable, "inventory unavailable"), wantCode: codes.Unavailable},
		{name: "unknown external Rack", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")}, wantCode: codes.NotFound},
		{name: "external ID needs inventory", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-external-1")}, noInventory: true, wantCode: codes.FailedPrecondition},
	} {
		t.Run(test.name, func(t *testing.T) {
			inventory.rackLookupErr = test.lookupErr
			server := &FlowServerImpl{}
			if !test.noInventory {
				server.inventoryManager = inventory
			}
			got, err := server.resolveEventRuleScope(t.Context(), test.scope)
			require.Equal(t, test.wantCode, status.Code(err))
			if test.wantCode != codes.OK {
				return
			}
			require.Equal(t, test.wantScope, got)
		})
	}
}

type mockEventRuleManager struct {
	bindingLookupCalls      int
	bindingLookupScope      eventrule.Scope
	bindingLookupEventType  eventrule.Type
	bindingRows             []eventrule.Binding
	bindingTotal            int
	bindingQuery            eventrule.BindingListRequest
	bindingCreated          bool
	bindingExpectedRevision int64
	query                   eventrule.HandlingQuery
	eventRuleManager
	rule             *eventrule.Rule
	createCalls      int
	createInput      eventrule.RuleCreate
	updateErr        error
	updateID         uuid.UUID
	metadataCalls    int
	actionsCalls     int
	createErr        error
	getByIDCalls     int
	setEnabledCalls  int
	setEnabledID     uuid.UUID
	setEnabledErr    error
	laterEnabled     *bool
	bindErr          error
	unbindErr        error
	binding          *eventrule.Binding
	effectiveRule    *eventrule.Rule
	effectiveTarget  eventrule.ResourceIdentity
	listPage         eventrule.RuleListPage
	listRequest      eventrule.RuleListRequest
	listCalls        int
	unboundEventType eventrule.Type
	unboundRuleID    uuid.UUID
	unboundRevision  int64
	unboundScope     eventrule.Scope
	handling         []eventrule.Handling
	handlingTotal    int
	handlingCalls    int
	handlingErr      error
	deleteErr        error
	deletedRuleID    uuid.UUID
}

func (m *mockEventRuleManager) ListBindings(_ context.Context, query eventrule.BindingListRequest) ([]eventrule.Binding, int, error) {
	m.bindingQuery = query
	return m.bindingRows, m.bindingTotal, nil
}

func (m *mockEventRuleManager) PutBinding(_ context.Context, eventType eventrule.Type, id uuid.UUID, scope eventrule.Scope, expectedRevision int64) (*eventrule.BindingPutResult, error) {
	if m.bindErr != nil {
		return nil, m.bindErr
	}
	m.bindingExpectedRevision = expectedRevision
	m.binding = &eventrule.Binding{Revision: 11, ID: uuid.New(), RuleID: id, EventType: eventType, Scope: scope}
	return &eventrule.BindingPutResult{Binding: m.binding, Created: m.bindingCreated}, nil
}

func (m *mockEventRuleManager) ensureRule() *eventrule.Rule {
	if m.rule == nil {
		m.rule = validAPIEventRule(eventrule.RuleOriginPersisted)
	}
	return m.rule
}

func (m *mockEventRuleManager) Create(
	_ context.Context,
	input eventrule.RuleCreate,
) (*eventrule.Rule, error) {
	m.createCalls++
	m.createInput = input
	if m.createErr != nil {
		return nil, m.createErr
	}
	rule := m.ensureRule()
	rule.Name = input.Metadata.Name
	rule.Description = input.Metadata.Description
	rule.EventType = input.EventType
	rule.Enabled = input.Enabled
	rule.Policy = input.Policy
	cloned := rule.Clone()
	return &cloned, nil
}

func (m *mockEventRuleManager) UpdateMetadata(_ context.Context, id uuid.UUID, metadata eventrule.RuleMetadata) (*eventrule.Rule, error) {
	m.metadataCalls++
	m.updateID = id
	if m.updateErr != nil {
		return nil, m.updateErr
	}
	rule := m.ensureRule()
	rule.Name, rule.Description = metadata.Name, metadata.Description
	snapshot := rule.Clone()
	return &snapshot, nil
}

func (m *mockEventRuleManager) ReplaceActions(_ context.Context, id uuid.UUID, actions []eventrule.Action) (*eventrule.Rule, error) {
	m.actionsCalls++
	m.updateID = id
	if m.updateErr != nil {
		return nil, m.updateErr
	}
	rule := m.ensureRule()
	rule.Actions = eventrule.CloneActions(actions)
	snapshot := rule.Clone()
	return &snapshot, nil
}

func (m *mockEventRuleManager) GetByID(context.Context, uuid.UUID) (*eventrule.Rule, error) {
	m.getByIDCalls++
	rule := m.ensureRule()
	cloned := rule.Clone()
	return &cloned, nil
}

func (m *mockEventRuleManager) GetEffective(
	_ context.Context,
	_ eventrule.Type,
	target eventrule.ResourceIdentity,
) (*eventrule.Rule, error) {
	m.effectiveTarget = target
	if m.effectiveRule == nil {
		return nil, nil
	}
	cloned := m.effectiveRule.Clone()
	return &cloned, nil
}

func (m *mockEventRuleManager) List(
	_ context.Context,
	request eventrule.RuleListRequest,
) (eventrule.RuleListPage, error) {
	m.listCalls++
	m.listRequest = request
	return m.listPage, nil
}

func (m *mockEventRuleManager) SetEnabled(_ context.Context, id uuid.UUID, enabled bool) (*eventrule.Rule, error) {
	m.setEnabledCalls++
	m.setEnabledID = id
	if m.setEnabledErr != nil {
		return nil, m.setEnabledErr
	}
	m.ensureRule().Enabled = enabled
	snapshot := m.rule.Clone()
	if m.laterEnabled != nil {
		m.rule.Enabled = *m.laterEnabled
	}
	return &snapshot, nil
}

func (m *mockEventRuleManager) Delete(_ context.Context, id uuid.UUID) error {
	m.deletedRuleID = id
	return m.deleteErr
}

func (m *mockEventRuleManager) Bind(
	_ context.Context,
	ruleID uuid.UUID,
	scope eventrule.Scope,
) (*eventrule.Binding, error) {
	if m.bindErr != nil {
		return nil, m.bindErr
	}
	m.binding = &eventrule.Binding{
		Revision:  17,
		ID:        uuid.New(),
		RuleID:    ruleID,
		EventType: m.ensureRule().EventType,
		Scope:     scope,
	}
	return m.binding, nil
}

func (m *mockEventRuleManager) GetBindingForScope(
	_ context.Context,
	eventType eventrule.Type,
	scope eventrule.Scope,
) (*eventrule.Binding, error) {
	m.bindingLookupCalls++
	m.bindingLookupScope = scope
	m.bindingLookupEventType = eventType
	return m.binding, nil
}

func (m *mockEventRuleManager) Unbind(
	_ context.Context,
	eventType eventrule.Type,
	scope eventrule.Scope,
	expectedRuleID uuid.UUID,
	expectedRevision int64,
) error {
	m.unboundEventType = eventType
	m.unboundScope = scope
	m.unboundRuleID = expectedRuleID
	m.unboundRevision = expectedRevision

	return m.unbindErr
}

func validCreateEventRuleRequest() *pb.CreateEventRuleRequest {
	return &pb.CreateEventRuleRequest{
		Name:      "leak response",
		EventType: "hardware.leak.detected",
		Actions: []*pb.EventRuleAction{{
			Name: "audit",
			Spec: &pb.EventRuleAction_Noop{
				Noop: &pb.EventRuleNoopAction{Reason: "test"},
			},
		}},
	}
}

func validAPIEventRule(origin eventrule.RuleOrigin) *eventrule.Rule {
	now := time.Date(2026, 8, 31, 12, 0, 0, 0, time.UTC)
	rule := &eventrule.Rule{
		ID:        uuid.New(),
		Origin:    origin,
		Name:      "leak response",
		Enabled:   origin == eventrule.RuleOriginBuiltIn,
		EventType: "hardware.leak.detected",
		Policy: eventrule.Policy{
			Actions: []eventrule.Action{{
				Name: "audit",
				Spec: &eventrule.Noop{Reason: "test"},
			}},
		},
	}
	if origin == eventrule.RuleOriginPersisted {
		rule.CreatedAt = now
		rule.UpdatedAt = now
	}
	return rule
}

func (m *mockEventRuleManager) ValidateEventType(value eventrule.Type) error {
	if value != "hardware.leak.detected" {
		return fmt.Errorf("%w: unsupported event type", eventrule.ErrInvalidRuleInput)
	}
	return nil
}
func (m *mockEventRuleManager) ListEventHandlings(_ context.Context, query eventrule.HandlingQuery) ([]eventrule.Handling, int, error) {
	m.handlingCalls++
	m.query = query
	return m.handling, m.handlingTotal, m.handlingErr
}

func TestFlowServerImpl_ListEventHandlings(t *testing.T) {
	eventType, empty, unknown := "hardware.leak.detected", "", "other.event"
	rackID, componentID, policyID, eventID := uuid.New(), uuid.New(), uuid.New(), uuid.New()
	publicRack, publicComponent := "rack-17", "component-17"
	uuidExternalID := uuid.NewString()
	handledAt := time.Date(2026, 10, 26, 16, 0, 0, 0, time.UTC)
	for _, tc := range []struct {
		name          string
		filter        *pb.EventHandlingFilter
		page          *pb.Pagination
		code          codes.Code
		lookupErr     error
		managerErr    error
		invalidPolicy bool
		externalID    string
		wantQuery     eventrule.HandlingQuery
	}{
		{name: "all event types", wantQuery: eventrule.HandlingQuery{Limit: dbquery.DefaultPaginationLimit}},
		{name: "UUID-shaped external ID matching another Rack UUID", filter: &pb.EventHandlingFilter{RackId: &uuidExternalID}, externalID: uuidExternalID, wantQuery: eventrule.HandlingQuery{RackID: rackID, Limit: dbquery.DefaultPaginationLimit}},
		{name: "combined captured filters", filter: &pb.EventHandlingFilter{EventType: &eventType, PolicyId: &pb.UUID{Id: policyID.String()}, RackId: &publicRack}, page: &pb.Pagination{Offset: 2, Limit: 5}, wantQuery: eventrule.HandlingQuery{EventType: eventrule.Type(eventType), PolicyID: policyID, RackID: rackID, Offset: 2, Limit: 5}},
		{name: "component snapshot and offset", filter: &pb.EventHandlingFilter{EventType: &eventType, ResourceType: pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, ResourceId: &publicComponent}, page: &pb.Pagination{Offset: 5, Limit: 20}, wantQuery: eventrule.HandlingQuery{EventType: eventrule.Type(eventType), ResourceType: eventrule.ResourceKindComponent, ResourceID: componentID, Offset: 5, Limit: 20}},
		{name: "Rack source", filter: &pb.EventHandlingFilter{EventType: &eventType, ResourceType: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, ResourceId: &publicRack}, wantQuery: eventrule.HandlingQuery{EventType: eventrule.Type(eventType), ResourceType: eventrule.ResourceKindRack, ResourceID: rackID, Limit: dbquery.DefaultPaginationLimit}},
		{name: "raw Rack source lookup failure", filter: &pb.EventHandlingFilter{ResourceType: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, ResourceId: &publicRack}, lookupErr: errors.New("NVLink domain query failed"), code: codes.Internal},
		{name: "preserves Rack source NotFound", filter: &pb.EventHandlingFilter{ResourceType: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, ResourceId: &publicRack}, lookupErr: status.Error(codes.NotFound, "rack not found"), code: codes.NotFound},
		{name: "empty type", filter: &pb.EventHandlingFilter{EventType: &empty}, code: codes.InvalidArgument},
		{name: "unregistered type", filter: &pb.EventHandlingFilter{EventType: &unknown}, code: codes.InvalidArgument},
		{name: "NUL Rack", filter: &pb.EventHandlingFilter{RackId: proto.String("rack-\x0017")}, code: codes.InvalidArgument},
		{name: "NUL Rack source", filter: &pb.EventHandlingFilter{ResourceType: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, ResourceId: proto.String("rack-\x0017")}, code: codes.InvalidArgument},
		{name: "empty Rack", filter: &pb.EventHandlingFilter{RackId: &empty}, code: codes.InvalidArgument},
		{name: "unpaired source", filter: &pb.EventHandlingFilter{ResourceId: &publicRack}, code: codes.InvalidArgument},
		{name: "invalid policy UUID", filter: &pb.EventHandlingFilter{PolicyId: &pb.UUID{Id: "invalid"}}, code: codes.InvalidArgument},
		{name: "negative offset", page: &pb.Pagination{Offset: -1, Limit: 1}, code: codes.InvalidArgument},
		{name: "excessive limit", page: &pb.Pagination{Limit: maxEventHandlingLimit + 1}, code: codes.InvalidArgument},
		{name: "invalid manager input", managerErr: fmt.Errorf("%w: unsupported event type", eventrule.ErrInvalidRuleInput), code: codes.InvalidArgument},
		{name: "wrapped database failure", managerErr: fmt.Errorf("list event handlings: %w", &pgconn.PgError{Code: "08006", Message: "database connection failed"}), code: codes.Internal},
		{name: "invalid stored action", invalidPolicy: true, code: codes.Internal},
	} {
		t.Run(tc.name, func(t *testing.T) {
			inventory := newMockManager()
			inventory.rackLookupErr = tc.lookupErr
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: publicRack}
			if tc.externalID != "" {
				inventory.racks[rackID].ExternalID = tc.externalID
				otherID := uuid.MustParse(tc.externalID)
				inventory.racks[otherID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: otherID}, ExternalID: "other-rack"}
			}
			inventory.components[componentID] = &component.Component{Info: deviceinfo.DeviceInfo{ID: componentID}, ComponentID: publicComponent}
			policy := eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{Reason: "record leakage"}}}}
			if tc.invalidPolicy {
				policy.Actions[0].Spec = &eventrule.SubmitTask{}
			}
			resourceID, resourceType := publicComponent, eventrule.ResourceKindComponent
			if tc.wantQuery.ResourceType == eventrule.ResourceKindRack {
				resourceID, resourceType = publicRack, eventrule.ResourceKindRack
			}
			manager := &mockEventRuleManager{handlingErr: tc.managerErr, handlingTotal: 23, handling: []eventrule.Handling{{
				ID: eventID, EventType: eventrule.Type(eventType), EventSummary: "Leak detected", AppliedPolicy: policy,
				Executions: []eventrule.HandlingExecution{{ID: eventID, ActionName: "record", Status: eventrule.ExecutionStatusDeferred, Reason: eventrule.ExecutionReasonAttemptInterrupted}},
				ResourceID: resourceID, ResourceType: resourceType, HandledAt: handledAt,
			}}}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}
			response, err := server.ListEventHandlings(t.Context(), &pb.ListEventHandlingsRequest{Filter: tc.filter, Pagination: tc.page})
			require.Equal(t, tc.code, status.Code(err))
			if tc.name == "NUL Rack" || tc.name == "NUL Rack source" {
				require.Zero(t, inventory.rackLookupCalls)
				require.Zero(t, manager.handlingCalls)
			}

			if tc.lookupErr != nil {
				require.Zero(t, manager.handlingCalls)
				require.Nil(t, response)
			}
			if tc.managerErr != nil {
				require.Contains(t, status.Convert(err).Message(), tc.managerErr.Error())
			}
			if tc.code != codes.OK {
				return
			}
			require.Equal(t, tc.wantQuery, manager.query)
			require.Len(t, response.GetHandlings(), 1)
			item := response.GetHandlings()[0]
			require.Equal(t, eventID.String(), item.GetId().GetId())
			require.Equal(t, "Leak detected", item.GetEventSummary())
			require.Equal(t, resourceID, item.GetResourceId())
			require.Equal(t, pb.EventHandlingStatus_EVENT_HANDLING_STATUS_RETRYING, item.GetHandlingStatus())
			require.Equal(t, pb.EventHandlingReason_EVENT_HANDLING_REASON_ATTEMPT_INTERRUPTED, item.GetReason())
			require.Equal(t, "A handling attempt was interrupted; another attempt is scheduled.", item.GetMessage())
			require.Equal(t, "record leakage", item.GetAppliedPolicy().GetActions()[0].GetNoop().GetReason())
			require.EqualValues(t, 23, response.GetTotalCount())
		})
	}
}

func TestFlowServerImpl_DeleteEventRuleBindingIfRevision(t *testing.T) {
	for _, test := range []struct {
		name       string
		revision   *int64
		managerErr error
		want       codes.Code
		called     bool
	}{
		{name: "missing revision", want: codes.InvalidArgument},
		{name: "zero revision", revision: proto.Int64(0), want: codes.InvalidArgument},
		{name: "negative revision", revision: proto.Int64(-1), want: codes.InvalidArgument},
		{name: "matching revision", revision: proto.Int64(7), called: true},
		{name: "stale revision", revision: proto.Int64(7), managerErr: eventrule.ErrBindingRevisionMismatch, want: codes.AlreadyExists, called: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{unbindErr: test.managerErr}
			server := &FlowServerImpl{eventRuleManager: manager}
			policyID := uuid.New()
			_, err := server.DeleteEventRuleBindingIfRevision(t.Context(), &pb.DeleteEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE}, ExpectedRuleId: &pb.UUID{Id: policyID.String()}, ExpectedRevision: test.revision})
			require.Equal(t, test.want, status.Code(err))
			if test.called {
				require.EqualValues(t, 7, manager.unboundRevision)
				require.Equal(t, policyID, manager.unboundRuleID)
			} else {
				require.Empty(t, manager.unboundEventType)
			}
		})
	}
}

func TestEventRuleStatusError(t *testing.T) {
	for _, test := range []struct {
		name    string
		data    string
		code    codes.Code
		message string
	}{
		{name: "wrapped future action", data: `{"version":1,"actions":[{"version":3}]}`, code: codes.FailedPrecondition, message: "unsupported event action version 3; use a compatible Flow version"},
		{name: "wrapped future policy", data: `{"version":2}`, code: codes.FailedPrecondition, message: "unsupported event policy version 2; use a compatible Flow version"},
		{name: "corrupt data stays internal", data: `{"version":1,"actions":[{"version":2,"garbage":true}]}`, code: codes.Internal},
	} {
		t.Run(test.name, func(t *testing.T) {
			_, decodeErr := codec.UnmarshalPolicy([]byte(test.data))
			require.Error(t, decodeErr)
			err := eventRuleStatusError(codes.Internal, fmt.Errorf("%w: decode policy: %w", eventrule.ErrInvalidPersistedRule, decodeErr))
			require.Equal(t, test.code, status.Code(err))
			if test.message != "" {
				require.Equal(t, test.message, status.Convert(err).Message())
			}
		})
	}
}
