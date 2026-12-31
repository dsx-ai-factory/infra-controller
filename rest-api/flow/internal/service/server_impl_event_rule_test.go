// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"strings"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"google.golang.org/genproto/googleapis/rpc/errdetails"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/timestamppb"

	dbquery "github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/query"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/codec"
	inventoryresolver "github.com/NVIDIA/infra-controller/rest-api/flow/internal/inventory/resolver"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/deviceinfo"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/component"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/rack"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
)

var _ eventRuleManager = (*mockEventRuleManager)(nil)

func TestFlowServerImpl_CreateEventRule(t *testing.T) {
	conflictID := uuid.MustParse("550e8400-e29b-41d4-a716-446655440000")
	for _, test := range []struct {
		name       string
		enabled    *bool
		kinds      []pb.EventResourceType
		wantKinds  []eventrule.ResourceKind
		mutate     func(*pb.CreateEventRuleRequest)
		managerErr error
		wantCode   codes.Code
		wantCalls  int
	}{
		{name: "omitted state creates disabled", wantCalls: 1},
		{name: "explicit false creates disabled", enabled: new(false), wantCalls: 1},
		{name: "creates initially enabled atomically", enabled: new(true), wantCalls: 1},
		{name: "Rack-only policy", enabled: new(true), kinds: []pb.EventResourceType{pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK}, wantKinds: []eventrule.ResourceKind{eventrule.ResourceKindRack}, wantCalls: 1},
		{name: "Component-only policy", kinds: []pb.EventResourceType{pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT}, wantKinds: []eventrule.ResourceKind{eventrule.ResourceKindComponent}, wantCalls: 1},
		{name: "critical severity is supported", mutate: func(r *pb.CreateEventRuleRequest) {
			r.Actions[0].Condition = &pb.EventRuleActionCondition{Severities: []pb.EventRuleSeverity{pb.EventRuleSeverity_EVENT_RULE_SEVERITY_CRITICAL}}
		}, wantCalls: 1},
		{name: "unknown resource kind", kinds: []pb.EventResourceType{999}, wantCode: codes.InvalidArgument},
		{name: "unspecified resource kind", kinds: []pb.EventResourceType{pb.EventResourceType_EVENT_RESOURCE_TYPE_UNSPECIFIED}, wantCode: codes.InvalidArgument},
		{name: "NUL name rejected before creation", mutate: func(r *pb.CreateEventRuleRequest) { r.Name = "A\x00B" }, wantCode: codes.InvalidArgument},
		{name: "NUL description rejected before creation", mutate: func(r *pb.CreateEventRuleRequest) { r.Description = "A \x00" }, wantCode: codes.InvalidArgument},
		{name: "description above REST limit", mutate: func(r *pb.CreateEventRuleRequest) {
			r.Description = strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)
		}, wantCalls: 1},
		{name: "invalid action rejected before creation", mutate: func(r *pb.CreateEventRuleRequest) { r.Actions[0].Spec = nil }, wantCode: codes.InvalidArgument},
		{name: "start-only firmware rejected before creation", mutate: func(r *pb.CreateEventRuleRequest) {
			r.Actions[0].Spec = &pb.EventRuleAction_SubmitTask{SubmitTask: &pb.EventRuleSubmitTaskAction{
				Operation: &pb.TaskOperation{Operation: &pb.TaskOperation_FirmwareControl{FirmwareControl: &pb.FirmwareControlTaskOperation{
					Operation: pb.FirmwareControlOperation_FIRMWARE_CONTROL_OPERATION_UPGRADE, StartTime: &timestamppb.Timestamp{Seconds: 123},
				}}},
				TargetStrategy: pb.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_RACK, ConflictStrategy: pb.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
			}}
		}, wantCode: codes.InvalidArgument},
		{name: "end-only firmware rejected before enabled creation", enabled: new(true), mutate: func(r *pb.CreateEventRuleRequest) {
			r.Actions[0].Spec = &pb.EventRuleAction_SubmitTask{SubmitTask: &pb.EventRuleSubmitTaskAction{
				Operation: &pb.TaskOperation{Operation: &pb.TaskOperation_FirmwareControl{FirmwareControl: &pb.FirmwareControlTaskOperation{
					Operation: pb.FirmwareControlOperation_FIRMWARE_CONTROL_OPERATION_UPGRADE, EndTime: &timestamppb.Timestamp{Seconds: 456},
				}}},
				TargetStrategy: pb.EventRuleTargetStrategy_EVENT_RULE_TARGET_STRATEGY_RACK, ConflictStrategy: pb.EventRuleConflictStrategy_EVENT_RULE_CONFLICT_STRATEGY_QUEUE,
			}}
		}, wantCode: codes.InvalidArgument},
		{name: "runtime validation", managerErr: fmt.Errorf("%w: unsupported action", eventrule.ErrInvalidRuleInput), wantCode: codes.InvalidArgument, wantCalls: 1},
		{name: "existing name preserves conflict detail", enabled: new(true), managerErr: &eventrule.RuleNameConflictError{ID: conflictID, Name: "Example"}, wantCode: codes.AlreadyExists, wantCalls: 1},
		{name: "sanitizes creation failure", managerErr: errors.New("insert event_rules failed"), wantCode: codes.Internal, wantCalls: 1},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{createErr: test.managerErr}
			request := validCreateEventRuleRequest()
			request.Enabled = test.enabled
			if test.kinds != nil {
				request.Actions[0].Condition = &pb.EventRuleActionCondition{ResourceKinds: test.kinds}
			}
			if test.mutate != nil {
				test.mutate(request)
			}
			response, err := flowRPCClient(t, &FlowServerImpl{eventRuleManager: manager}).CreateEventRule(t.Context(), request)
			require.Equal(t, test.wantCode, status.Code(err))
			require.Equal(t, test.wantCalls, manager.createCalls)
			require.Zero(t, manager.updateCalls, "initial state belongs in the create transaction")
			if test.wantCalls > 0 {
				require.Equal(t, request.GetEnabled(), manager.createInput.Enabled)
				require.Equal(t, request.GetDescription(), manager.createInput.Metadata.Description)
				if test.kinds != nil {
					require.Equal(t, test.wantKinds, manager.createInput.Policy.Actions[0].Condition.ResourceKinds)
				}
			}
			if test.wantCode == codes.AlreadyExists {
				details := status.Convert(err).Details()
				require.Len(t, details, 1)
				resource, ok := details[0].(*errdetails.ResourceInfo)
				require.True(t, ok)
				require.Equal(t, "event_rule", resource.GetResourceType())
				require.Equal(t, conflictID.String(), resource.GetResourceName())
			}
			if test.wantCode == codes.Internal {
				require.Equal(t, "Failed to process event rule request", status.Convert(err).Message())
			}
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			require.Equal(t, manager.rule.ID.String(), response.GetId().GetId())
			require.Equal(t, request.GetName(), response.GetName())
			require.Equal(t, request.GetDescription(), response.GetDescription())
			require.Equal(t, request.GetEnabled(), response.GetEnabled())
			require.Equal(t, request.GetEventType(), response.GetEventType())
			require.Equal(t, manager.rule.CreatedAt, response.GetCreatedAt().AsTime())
			require.Equal(t, manager.rule.UpdatedAt, response.GetUpdatedAt().AsTime())
			require.False(t, response.GetReadOnly())
			require.Len(t, response.GetActions(), 1)
			require.Equal(t, request.Actions[0].GetName(), response.GetActions()[0].GetName())
			require.NotNil(t, response.GetActions()[0].GetNoop())
			require.Equal(t, request.Actions[0].GetNoop().GetReason(), response.GetActions()[0].GetNoop().GetReason())
			require.Equal(t, test.kinds, response.GetActions()[0].GetCondition().GetResourceKinds())
		})
	}
}

func TestFlowServerImpl_GetEventRule(t *testing.T) {
	for _, tc := range []struct {
		name     string
		origin   eventrule.RuleOrigin
		readOnly bool
	}{
		{name: "persisted policy", origin: eventrule.RuleOriginPersisted},
		{name: "built-in policy", origin: eventrule.RuleOriginBuiltIn, readOnly: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rule := validAPIEventRule(tc.origin)
			manager := &mockEventRuleManager{rule: rule}
			server := &FlowServerImpl{eventRuleManager: manager}
			response, err := server.GetEventRule(t.Context(), &pb.GetEventRuleRequest{RuleId: &pb.UUID{Id: rule.ID.String()}})
			require.NoError(t, err)
			require.Equal(t, rule.ID.String(), response.GetId().GetId())
			require.Equal(t, rule.Name, response.GetName())
			require.Equal(t, rule.Description, response.GetDescription())
			require.Equal(t, string(rule.EventType), response.GetEventType())
			require.Equal(t, tc.readOnly, response.GetReadOnly())
			require.Equal(t, rule.Enabled, response.GetEnabled())
			require.Len(t, response.GetActions(), 1)
			require.Equal(t, "audit", response.GetActions()[0].GetName())
			require.Equal(t, "test", response.GetActions()[0].GetNoop().GetReason())
			if tc.readOnly {
				require.Nil(t, response.CreatedAt)
				require.Nil(t, response.UpdatedAt)
			} else {
				require.Equal(t, rule.CreatedAt, response.GetCreatedAt().AsTime())
				require.Equal(t, rule.UpdatedAt, response.GetUpdatedAt().AsTime())
			}
		})
	}
}

func TestFlowServerImpl_GetEffectiveEventRule(t *testing.T) {
	const externalUUID = "22222222-2222-4222-8222-222222222222"
	externalRequest := func(id string) *pb.GetEffectiveEventRuleRequest {
		return &pb.GetEffectiveEventRuleRequest{
			EventType: "hardware.leak.detected",
			Target:    &pb.GetEffectiveEventRuleRequest_RackExternalId{RackExternalId: id},
		}
	}
	tests := []struct {
		name           string
		request        func(uuid.UUID) *pb.GetEffectiveEventRuleRequest
		wantKind       eventrule.ResourceKind
		wantCode       codes.Code
		wantMessage    string
		wantLookups    int
		rackExternalID string
		lookupErr      error
		noInventory    bool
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
			wantKind: eventrule.ResourceKindRack, noInventory: true,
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
			wantKind: eventrule.ResourceKindComponent, noInventory: true,
		},
		{
			name: "external rack target",
			request: func(uuid.UUID) *pb.GetEffectiveEventRuleRequest {
				return externalRequest("rack-external-1")
			},
			wantKind: eventrule.ResourceKindRack, wantLookups: 1,
		},
		{
			name: "UUID-shaped external ID does not select the internal UUID",
			request: func(uuid.UUID) *pb.GetEffectiveEventRuleRequest {
				return externalRequest(externalUUID)
			},
			rackExternalID: externalUUID, wantKind: eventrule.ResourceKindRack, wantLookups: 1,
		},
		{
			name: "empty external target rejected before lookup",
			request: func(uuid.UUID) *pb.GetEffectiveEventRuleRequest {
				return externalRequest("")
			},
			wantCode: codes.InvalidArgument, wantMessage: "rack external ID is required", noInventory: true,
		},
		{
			name: "missing external rack preserves NotFound",
			request: func(uuid.UUID) *pb.GetEffectiveEventRuleRequest {
				return externalRequest("missing-rack")
			},
			wantCode: codes.NotFound, wantMessage: "rack not found", wantLookups: 1,
		},
		{
			name: "inventory failure stays private",
			request: func(uuid.UUID) *pb.GetEffectiveEventRuleRequest {
				return externalRequest("rack-external-1")
			},
			lookupErr: errors.New("private inventory query failure"), wantCode: codes.Internal,
			wantMessage: "Failed to process event rule request", wantLookups: 1,
		},
		{
			name: "invalid event type rejected before external lookup",
			request: func(uuid.UUID) *pb.GetEffectiveEventRuleRequest {
				request := externalRequest("rack-external-1")
				request.EventType = ""
				return request
			},
			wantCode: codes.InvalidArgument,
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
			targetID := uuid.MustParse("11111111-1111-4111-8111-111111111111")
			manager := &mockEventRuleManager{
				effectiveRule: validAPIEventRule(eventrule.RuleOriginBuiltIn),
			}
			inventory := newMockManager()
			publicID := "rack-external-1"
			if test.rackExternalID != "" {
				publicID = test.rackExternalID
			}
			inventory.racks[targetID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: targetID}, ExternalID: publicID}
			otherID := uuid.MustParse(externalUUID)
			inventory.racks[otherID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: otherID}, ExternalID: "other-rack"}
			inventory.rackIDLookupErr = test.lookupErr
			inventory.rackLookupErr = errors.New("full Rack reads must not be used")
			server := &FlowServerImpl{eventRuleManager: manager}
			if !test.noInventory {
				server.inventoryManager = inventory
			}

			// Exercise protobuf target selection, including an explicitly empty external ID.
			wire, err := proto.Marshal(test.request(targetID))
			require.NoError(t, err)
			var request pb.GetEffectiveEventRuleRequest
			require.NoError(t, proto.Unmarshal(wire, &request))
			response, err := server.GetEffectiveEventRule(t.Context(), &request)

			require.Equal(t, test.wantCode, status.Code(err))
			require.Equal(t, test.wantLookups, inventory.rackIDLookupCalls)
			require.Zero(t, inventory.rackLookupCalls)
			if test.wantLookups != 0 {
				require.Equal(t, externalRackIdentifier(request.GetRackExternalId()), inventory.rackIDLookupArgs[0])
			}
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				require.Empty(t, manager.effectiveTarget)
				if test.wantMessage != "" {
					require.Equal(t, test.wantMessage, status.Convert(err).Message())
				}
				return
			}
			require.True(t, response.GetReadOnly())
			require.Equal(t, manager.effectiveRule.ID.String(), response.GetId().GetId())
			require.Equal(t, manager.effectiveRule.Name, response.GetName())
			require.Equal(t, manager.effectiveRule.Description, response.GetDescription())
			require.Equal(t, string(manager.effectiveRule.EventType), response.GetEventType())
			require.True(t, response.GetEnabled())
			require.Len(t, response.GetActions(), 1)
			require.Equal(t, "test", response.GetActions()[0].GetNoop().GetReason())
			require.Equal(t, test.wantKind, manager.effectiveTarget.Kind)
			require.Equal(t, targetID, manager.effectiveTarget.ID)
		})
	}
}

func TestFlowServerImpl_ListEventRules(t *testing.T) {
	enabledPolicy := validAPIEventRule(eventrule.RuleOriginPersisted)
	enabledPolicy.Enabled = true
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
		managerErr error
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
		"original selectors omit new filters": {
			eventType: new("hardware.leak.detected"), enabled: new(false),
			pagination: &pb.Pagination{Offset: 2, Limit: 3},
			page:       eventrule.RuleListPage{Rules: []*eventrule.Rule{validAPIEventRule(eventrule.RuleOriginPersisted)}, Total: 7},
			wantOffset: 2, wantLimit: 3,
		},
		"uses default pagination": {
			page:      eventrule.RuleListPage{Rules: []*eventrule.Rule{enabledPolicy, validAPIEventRule(eventrule.RuleOriginBuiltIn)}, Total: 2},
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
		"sanitizes database failure":      {managerErr: fmt.Errorf("query policies: %w", &pgconn.PgError{Code: "08006", Message: "database connection failed"}), wantCode: codes.Internal},
	}

	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			manager := &mockEventRuleManager{listPage: test.page, listErr: test.managerErr}
			server := &FlowServerImpl{eventRuleManager: manager}

			response, err := flowRPCClient(t, server).ListEventRules(
				t.Context(),
				&pb.ListEventRulesRequest{Pagination: test.pagination, Name: test.filterName, Bound: test.bound, Enabled: test.enabled, EventType: test.eventType},
			)

			require.Equal(t, test.wantCode, status.Code(err))
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				if test.managerErr != nil {
					require.Equal(t, 1, manager.listCalls)
					require.Equal(t, "Failed to process event rule request", status.Convert(err).Message())
				} else {
					require.Zero(t, manager.listCalls)
				}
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
				got := response.GetRules()[i]
				require.Equal(t, rule.ID.String(), got.GetId().GetId())
				require.Equal(t, rule.Name, got.GetName())
				require.Equal(t, rule.Description, got.GetDescription())
				require.Equal(t, rule.Enabled, got.GetEnabled())
				require.Equal(t, string(rule.EventType), got.GetEventType())
				require.Equal(t, rule.Origin == eventrule.RuleOriginBuiltIn, got.GetReadOnly())
				if rule.Origin == eventrule.RuleOriginBuiltIn {
					require.Nil(t, got.CreatedAt)
					require.Nil(t, got.UpdatedAt)
				} else {
					require.Equal(t, rule.CreatedAt, got.GetCreatedAt().AsTime())
					require.Equal(t, rule.UpdatedAt, got.GetUpdatedAt().AsTime())
				}
				require.Len(t, got.GetActions(), 1)
				require.Equal(t, "audit", got.GetActions()[0].GetName())
				require.Equal(t, "test", got.GetActions()[0].GetNoop().GetReason())
			}
		})
	}
}

func TestFlowServerImpl_UpdateEventRule(t *testing.T) {
	id := uuid.New()
	const ruleName = "Original policy"
	longDescription := strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)
	for _, test := range []struct {
		name        string
		legacyName  string
		description *string
		change      func(*pb.UpdateEventRuleRequest)
		managerErr  error
		code        codes.Code
		wantCalls   int
		wantReads   int
	}{
		{name: "description preserves identity and behavior", wantCalls: 1},
		{name: "clear description", description: new(""), wantCalls: 1},
		{name: "unchanged legacy name", legacyName: ruleName, wantCalls: 1, wantReads: 1},
		{name: "rename is rejected", legacyName: "Renamed policy", code: codes.InvalidArgument, wantReads: 1},
		{name: "actions are immutable", change: func(r *pb.UpdateEventRuleRequest) {
			r.Update = &pb.UpdateEventRuleRequest_Actions{Actions: &pb.EventRuleActionsUpdate{Actions: []*pb.EventRuleAction{{Name: "replacement", Spec: &pb.EventRuleAction_Noop{Noop: &pb.EventRuleNoopAction{}}}}}}
		}, code: codes.InvalidArgument},
		{name: "missing update", change: func(r *pb.UpdateEventRuleRequest) { r.Update = nil }, code: codes.InvalidArgument},
		{name: "invalid ID", change: func(r *pb.UpdateEventRuleRequest) { r.RuleId.Id = "invalid" }, code: codes.InvalidArgument},
		{name: "invalid description", description: new("invalid "), code: codes.InvalidArgument},
		{name: "missing policy", managerErr: eventrule.ErrRuleNotFound, code: codes.NotFound, wantCalls: 1},
		{name: "built-in immutable", managerErr: eventrule.ErrBuiltInRuleImmutable, code: codes.FailedPrecondition, wantCalls: 1},
		{name: "storage failure", managerErr: errors.New("update database failed"), code: codes.Internal, wantCalls: 1},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{rule: validAPIEventRule(eventrule.RuleOriginPersisted), updateErr: test.managerErr}
			manager.rule.ID = id
			manager.rule.Name = ruleName
			before := manager.rule.Clone()
			description := longDescription
			if test.description != nil {
				description = *test.description
			}
			request := &pb.UpdateEventRuleRequest{RuleId: &pb.UUID{Id: id.String()}, Update: &pb.UpdateEventRuleRequest_Metadata{Metadata: &pb.EventRuleMetadataUpdate{Name: test.legacyName, Description: description}}}
			if test.change != nil {
				test.change(request)
			}
			response, err := flowRPCClient(t, &FlowServerImpl{eventRuleManager: manager}).UpdateEventRule(t.Context(), request)
			require.Equal(t, test.code, status.Code(err))
			require.Equal(t, test.wantCalls, manager.updateCalls)
			require.Equal(t, test.wantReads, manager.getByIDCalls, "only legacy name assertions need a read")
			if test.wantCalls > 0 {
				require.Equal(t, id, manager.updateID)
				require.Equal(t, eventrule.RuleUpdate{Description: &description}, manager.updateInput)
			}
			if test.code != codes.OK {
				require.Nil(t, response)
				require.Equal(t, &before, manager.rule)
				return
			}
			before.Description = description
			expected, err := eventRuleResponse(&before)
			require.NoError(t, err)
			require.True(t, proto.Equal(expected, response), "description updates preserve all other response fields")
		})
	}
}

func TestFlowServerImpl_EnableEventRule(t *testing.T) {
	testEventRuleState(t, true, func(ctx context.Context, client pb.FlowClient, id *pb.UUID) (*pb.EventRule, error) {
		return client.EnableEventRule(ctx, &pb.EnableEventRuleRequest{RuleId: id})
	})
}

func TestFlowServerImpl_DisableEventRule(t *testing.T) {
	testEventRuleState(t, false, func(ctx context.Context, client pb.FlowClient, id *pb.UUID) (*pb.EventRule, error) {
		return client.DisableEventRule(ctx, &pb.DisableEventRuleRequest{RuleId: id})
	})
}

func testEventRuleState(t *testing.T, enabled bool, invoke func(context.Context, pb.FlowClient, *pb.UUID) (*pb.EventRule, error)) {
	t.Helper()
	id := uuid.New()
	for _, test := range []struct {
		name       string
		ruleID     *pb.UUID
		managerErr error
		code       codes.Code
		wantCalls  int
		laterState *bool
	}{
		{name: "applies desired state", ruleID: &pb.UUID{Id: id.String()}, wantCalls: 1},
		{name: "later mutation preserves this response", ruleID: &pb.UUID{Id: id.String()}, wantCalls: 1, laterState: new(!enabled)},
		{name: "missing ID", code: codes.InvalidArgument},
		{name: "invalid ID", ruleID: &pb.UUID{Id: "invalid"}, code: codes.InvalidArgument},
		{name: "read-only rule", ruleID: &pb.UUID{Id: id.String()}, managerErr: eventrule.ErrBuiltInRuleImmutable, code: codes.FailedPrecondition, wantCalls: 1},
		{name: "unknown rule", ruleID: &pb.UUID{Id: id.String()}, managerErr: eventrule.ErrRuleNotFound, code: codes.NotFound, wantCalls: 1},
		{name: "storage failure", ruleID: &pb.UUID{Id: id.String()}, managerErr: errors.New("database failed"), code: codes.Internal, wantCalls: 1},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{updateErr: test.managerErr, rule: validAPIEventRule(eventrule.RuleOriginPersisted), laterEnabled: test.laterState}
			manager.rule.Enabled = !enabled
			expected := manager.rule.Clone()
			expected.Enabled = enabled
			response, err := invoke(t.Context(), flowRPCClient(t, &FlowServerImpl{eventRuleManager: manager}), test.ruleID)
			require.Equal(t, test.code, status.Code(err))
			require.Equal(t, test.wantCalls, manager.updateCalls)
			require.Zero(t, manager.getByIDCalls, "return the mutation snapshot without a separate read")
			if test.wantCalls > 0 {
				require.Equal(t, id, manager.updateID)
				require.Equal(t, eventrule.RuleUpdate{Enabled: &enabled}, manager.updateInput)
			}
			if test.code != codes.OK {
				require.Nil(t, response)
				return
			}
			require.Equal(t, enabled, response.GetEnabled())
			expectedResponse, err := eventRuleResponse(&expected)
			require.NoError(t, err)
			require.True(t, proto.Equal(expectedResponse, response), "state updates preserve the complete mutation snapshot")
			if test.laterState != nil {
				require.Equal(t, *test.laterState, manager.rule.Enabled)
			}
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
		{name: "bound policy is preserved", ruleID: &pb.UUID{Id: id.String()}, managerErr: eventrule.ErrBindingConflict, code: codes.AlreadyExists},
		{name: "missing policy ID", code: codes.InvalidArgument},
		{name: "invalid policy ID", ruleID: &pb.UUID{Id: "invalid"}, code: codes.InvalidArgument},
		{name: "unknown policy", ruleID: &pb.UUID{Id: id.String()}, managerErr: eventrule.ErrRuleNotFound, code: codes.NotFound},
		{name: "built-in policy", ruleID: &pb.UUID{Id: id.String()}, managerErr: eventrule.ErrBuiltInRuleImmutable, code: codes.FailedPrecondition},
		{name: "storage failure", ruleID: &pb.UUID{Id: id.String()}, managerErr: fmt.Errorf("storage failure"), code: codes.Internal},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{deleteErr: test.managerErr}
			server := &FlowServerImpl{eventRuleManager: manager}
			response, err := flowRPCClient(t, server).DeleteEventRule(t.Context(), &pb.DeleteEventRuleRequest{RuleId: test.ruleID})
			require.Equal(t, test.code, status.Code(err))
			if test.code == codes.InvalidArgument {
				require.Equal(t, uuid.Nil, manager.deletedRuleID)
				require.Zero(t, manager.deleteCalls)
			} else {
				require.Equal(t, id, manager.deletedRuleID)
				require.Equal(t, 1, manager.deleteCalls)
			}
			if test.code != codes.OK {
				require.Nil(t, response)
				return
			}
			require.NotNil(t, response)
		})
	}
}

func TestFlowServerImpl_CreateEventRuleBinding(t *testing.T) {
	rackID := uuid.New()
	tests := map[string]struct {
		scope               *pb.EventRuleScope
		eventType           *string
		rejectBeforeManager bool
		bindErr             error
		identityErr         error
		wantCode            codes.Code
		noInventory         bool
		additionalEventType eventrule.Type
		wantRackLookups     int
	}{
		"creates Site binding":                          {},
		"matching event type is forwarded":              {eventType: proto.String("hardware.leak.detected")},
		"explicit empty event type":                     {eventType: proto.String(""), rejectBeforeManager: true, wantCode: codes.InvalidArgument},
		"malformed event type":                          {eventType: proto.String("Invalid"), rejectBeforeManager: true, wantCode: codes.InvalidArgument},
		"policy type mismatch":                          {eventType: proto.String("hardware.temperature.high"), additionalEventType: "hardware.temperature.high", bindErr: eventrule.ErrInvalidRuleInput, wantCode: codes.InvalidArgument},
		"unsupported type precedes missing Rack":        {eventType: proto.String("hardware.temperature.high"), scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")}, rejectBeforeManager: true, wantCode: codes.InvalidArgument},
		"supported type resolves missing Rack":          {eventType: proto.String("hardware.leak.detected"), scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")}, rejectBeforeManager: true, wantCode: codes.NotFound, wantRackLookups: 1},
		"missing policy":                                {bindErr: fmt.Errorf("%w: missing policy", eventrule.ErrRuleNotFound), wantCode: codes.InvalidArgument},
		"built-in policy preserves precondition status": {bindErr: eventrule.ErrBuiltInRuleImmutable, wantCode: codes.FailedPrecondition},
		"storage failure stays internal":                {bindErr: errors.New("private database diagnostics"), wantCode: codes.Internal},
		"legacy canonical Rack scope":                   {scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}},
		"identity failure stops creation":               {scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}, identityErr: context.DeadlineExceeded, rejectBeforeManager: true, wantCode: codes.Internal},
		"external Rack scope":                           {scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}, wantRackLookups: 1},
		"canonical Rack without inventory":              {scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}, noInventory: true},
		"invalid rack scope":                            {bindErr: fmt.Errorf("%w: rack does not exist", eventrule.ErrInvalidRuleInput), wantCode: codes.InvalidArgument},
		"occupied scope":                                {bindErr: fmt.Errorf("%w: scope is occupied", eventrule.ErrBindingConflict), wantCode: codes.AlreadyExists},
	}
	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			manager := &mockEventRuleManager{bindErr: test.bindErr}
			if test.additionalEventType != "" {
				manager.additionalEventTypes = map[eventrule.Type]bool{test.additionalEventType: true}
			}
			inventory := newMockManager()
			inventory.rackExternalIDErr = test.identityErr
			inventory.rackExternalIDCheck = func(context.Context) {
				assert.Zero(t, manager.bindCalls, "identity lookup must precede the write")
			}
			inventory.rackLookupErr = errors.New("Rack status or NVL-domain read must not be used")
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
			response, err := flowRPCClient(t, server).CreateEventRuleBinding(t.Context(), &pb.CreateEventRuleBindingRequest{EventType: test.eventType, RuleId: &pb.UUID{Id: rule.ID.String()}, Scope: scope})
			require.Zero(t, inventory.rackLookupCalls)
			require.Equal(t, test.wantRackLookups, inventory.rackIDLookupCalls)
			wantValidationCalls := 0
			if test.eventType != nil {
				wantValidationCalls = 1
			}
			require.Equal(t, wantValidationCalls, manager.eventTypeValidationCalls)
			require.Equal(t, test.wantCode, status.Code(err))
			wantCalls := 1
			if test.rejectBeforeManager {
				wantCalls = 0
			}
			require.Equal(t, wantCalls, manager.bindCalls)
			require.Zero(t, manager.getByIDCalls, "creation must not need a separate policy read")
			if test.eventType == nil || test.rejectBeforeManager {
				require.Nil(t, manager.bindingExpectedEventType)
			} else {
				require.Equal(t, new(eventrule.Type(*test.eventType)), manager.bindingExpectedEventType)
			}
			wantIdentityCalls := 0
			if scope.GetId() != nil && !test.noInventory {
				wantIdentityCalls = 1
				require.Equal(t, []uuid.UUID{rackID}, inventory.rackExternalIDArgs)
			}
			require.Equal(t, wantIdentityCalls, inventory.rackExternalIDCalls)
			if test.wantCode == codes.Internal {
				require.Equal(t, "Failed to process event rule request", status.Convert(err).Message())
			}
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			require.NotNil(t, response)
			require.EqualValues(t, 17, response.GetRevision())
			require.Equal(t, manager.binding.ID.String(), response.GetId().GetId())
			require.Equal(t, rule.ID.String(), response.GetRuleId().GetId())
			require.Equal(t, string(rule.EventType), response.GetEventType())
			require.Equal(t, wantScope, manager.binding.Scope)
			require.Nil(t, response.GetScope().RackExternalId)
			if wantScope.Type == eventrule.ScopeTypeRack {
				require.Equal(t, pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, response.GetScope().GetType())
				require.Equal(t, rackID.String(), response.GetScope().GetId().GetId())
				if test.noInventory {
					require.Nil(t, response.RackExternalId)
				} else {
					require.Equal(t, "rack-17", response.GetRackExternalId())
				}
			} else {
				require.Equal(t, pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE, response.GetScope().GetType())
				require.Nil(t, response.GetScope().GetId())
				require.Nil(t, response.RackExternalId)
			}
		})
	}
}

func TestFlowServerImpl_GetEventRuleBinding(t *testing.T) {
	const revision int64 = 17
	rackID := uuid.New()
	legacyRequest := &pb.GetEventRuleBindingRequest{}
	require.NoError(t, protojson.Unmarshal([]byte(`{"eventType":"hardware.leak.detected","scope":{"type":"EVENT_RULE_SCOPE_TYPE_SITE"}}`), legacyRequest))
	for _, test := range []struct {
		name            string
		request         *pb.GetEventRuleBindingRequest
		found           bool
		lookupErr       error
		identityErr     error
		wantLookup      bool
		wantScope       eventrule.Scope
		wantCode        codes.Code
		wantRackLookups int
	}{
		{name: "legacy Site request with absent binding", request: legacyRequest, wantLookup: true, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeSite}, wantCode: codes.NotFound},
		{name: "Site scope returns binding revision", request: legacyRequest, found: true, wantLookup: true, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeSite}},
		{name: "legacy canonical Rack scope", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}}, found: true, wantLookup: true, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}},
		{name: "identity failure stops binding read", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}}, identityErr: context.DeadlineExceeded, wantCode: codes.Internal},
		{name: "external Rack scope", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}}, found: true, wantLookup: true, wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}, wantRackLookups: 1},
		{name: "raw inventory failure stops binding read", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}}, lookupErr: errors.New("Rack identity query failed"), wantCode: codes.Internal, wantRackLookups: 1},
		{name: "unknown public Rack", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")}}, wantCode: codes.NotFound, wantRackLookups: 1},
		{name: "unsupported type precedes missing Rack", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.temperature.high", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")}}, wantCode: codes.InvalidArgument},
		{name: "invalid canonical scope", request: &pb.GetEventRuleBindingRequest{EventType: "hardware.leak.detected", Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK}}, wantCode: codes.InvalidArgument},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager := &mockEventRuleManager{}
			if test.found {
				manager.binding = &eventrule.Binding{Revision: revision, ID: uuid.New(), RuleID: uuid.New(), EventType: "hardware.leak.detected", Scope: test.wantScope}
			}
			inventory := newMockManager()
			inventory.rackExternalIDErr = test.identityErr
			inventory.rackExternalIDCheck = func(context.Context) {
				assert.Zero(t, manager.bindingLookupCalls, "identity lookup must precede the binding read")
			}
			inventory.rackIDLookupErr = test.lookupErr
			inventory.rackLookupErr = errors.New("Rack status or NVL-domain read must not be used")
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}
			response, err := server.GetEventRuleBinding(t.Context(), test.request)
			require.Equal(t, test.wantRackLookups, inventory.rackIDLookupCalls)
			require.Equal(t, test.wantCode, status.Code(err))
			wantIdentityCalls := 0
			if test.request.GetScope().GetId() != nil {
				wantIdentityCalls = 1
				require.Equal(t, []uuid.UUID{rackID}, inventory.rackExternalIDArgs)
			}
			require.Equal(t, wantIdentityCalls, inventory.rackExternalIDCalls)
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
			require.Equal(t, revision, response.GetRevision())
			require.Equal(t, manager.binding.ID.String(), response.GetId().GetId())
			require.Equal(t, manager.binding.RuleID.String(), response.GetRuleId().GetId())
			require.Equal(t, string(manager.binding.EventType), response.GetEventType())
			require.Nil(t, response.GetScope().RackExternalId)
			if test.wantScope.Type == eventrule.ScopeTypeRack {
				require.Equal(t, pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, response.GetScope().GetType())
				require.Equal(t, rackID.String(), response.GetScope().GetId().GetId())
				require.Equal(t, "rack-17", response.GetRackExternalId())
			} else {
				require.Equal(t, pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE, response.GetScope().GetType())
				require.Nil(t, response.GetScope().Id)
				require.Nil(t, response.RackExternalId)
			}
		})
	}
}

func TestFlowServerImpl_bindingRackID(t *testing.T) {
	rackID := uuid.New()
	for _, tc := range []struct {
		name           string
		lookupErr      error
		missingRack    bool
		externalScope  bool
		wantExternalID string
		wantCode       codes.Code
		wantCalls      int
	}{
		{name: "identity survives unrelated Rack read failure", wantExternalID: "rack-17", wantCalls: 1},
		{name: "identity lookup failure is returned", lookupErr: errors.New("identity query failed"), wantCode: codes.Internal, wantCalls: 1},
		{name: "unresolved identity is omitted", missingRack: true, wantCalls: 1},
		{name: "resolved external scope needs no identity lookup", externalScope: true, wantExternalID: "rack-17"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			inventory := newMockManager()
			inventory.rackLookupErr = errors.New("Rack status or NVL-domain query failed")
			inventory.rackExternalIDErr = tc.lookupErr
			if !tc.missingRack {
				inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			}
			requested := &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}
			if tc.externalScope {
				requested.Id = nil
				requested.RackExternalId = proto.String("rack-17")
			}
			server := &FlowServerImpl{inventoryManager: inventory}
			externalID, err := server.bindingRackID(t.Context(), eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}, requested)
			require.Equal(t, tc.wantCode, status.Code(err))
			if tc.wantExternalID == "" {
				require.Nil(t, externalID)
			} else {
				require.Equal(t, proto.String(tc.wantExternalID), externalID)
			}
			require.Equal(t, tc.wantCalls, inventory.rackExternalIDCalls)
			if tc.wantCalls > 0 {
				require.Equal(t, []uuid.UUID{rackID}, inventory.rackExternalIDArgs)
			}
			require.Zero(t, inventory.rackLookupCalls, "identity lookup must not read Rack status or NVL domains")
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
		lookupErr   error
	}{
		{name: "all assignments"},
		{name: "event type", mutate: func(r *pb.ListEventRuleBindingsRequest) { v := "hardware.leak.detected"; r.EventType = &v }, wantType: "hardware.leak.detected"},
		{name: "Rack scope", mutate: func(r *pb.ListEventRuleBindingsRequest) {
			r.ScopeType = pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK
		}, wantScope: eventrule.ScopeTypeRack},
		{name: "UUID-shaped external ID matching another Rack UUID", mutate: func(r *pb.ListEventRuleBindingsRequest) { r.RackId = &uuidExternalID }, externalID: uuidExternalID, wantRack: rackID},
		{name: "public Rack", mutate: func(r *pb.ListEventRuleBindingsRequest) { v := "rack-17"; r.RackId = &v }, wantRack: rackID},
		{name: "unknown public Rack", mutate: func(r *pb.ListEventRuleBindingsRequest) { v := "missing-rack"; r.RackId = &v }, missingRack: true},
		{name: "sanitizes Rack filter lookup failure", mutate: func(r *pb.ListEventRuleBindingsRequest) { r.RackId = proto.String("rack-17") }, lookupErr: status.Error(codes.Internal, "private inventory database failure")},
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
			inventory.rackIDLookupErr = test.lookupErr
			inventory.rackLookupErr = errors.New("Rack status or NVL-domain read must not be used")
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
			if test.lookupErr != nil {
				require.Equal(t, codes.Internal, status.Code(err))
				require.Equal(t, "Failed to process event rule request", status.Convert(err).Message())
				require.Nil(t, response)
				require.Equal(t, eventrule.BindingListRequest{}, manager.bindingQuery)
				return
			}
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
		var revision int64 = 17
		makeBinding := func(scope eventrule.Scope, eventType eventrule.Type) eventrule.Binding {
			revision++
			return eventrule.Binding{ID: uuid.New(), RuleID: uuid.New(), EventType: eventType, Scope: scope, Revision: revision}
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
			{name: "inventory error fails the request", err: errors.New("inventory database unavailable"), calls: 1},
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
				if test.err != nil {
					require.Equal(t, codes.Internal, status.Code(err))
					require.Equal(t, test.calls, inventory.rackExternalIDCalls)
					require.Nil(t, response)
					return
				}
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
					require.Equal(t, string(original.EventType), got.GetEventType())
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
						require.Equal(t, pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, got.GetScope().GetType())
						require.Equal(t, original.Scope.ID.String(), got.GetScope().GetId().GetId())
					} else {
						require.Equal(t, pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE, got.GetScope().GetType())
						require.Nil(t, got.GetScope().GetId())
					}
				}
			})
		}
	})

}

func TestFlowServerImpl_ReplaceEventRuleBinding(t *testing.T) {
	invalidRack := fmt.Errorf("%w: rack scope: %w", eventrule.ErrInvalidRuleInput,
		fmt.Errorf("%w: %w", inventoryresolver.ErrUnresolvable, status.Error(codes.NotFound, "rack not found")))
	for _, test := range []struct {
		name                string
		expectedRevision    *int64
		rackScope           bool
		managerErr          error
		identityErr         error
		wantCode            codes.Code
		wantReplaceCalls    int
		eventType           *string
		missingRack         bool
		wantRackLookups     int
		additionalEventType eventrule.Type
		canonicalRack       bool
	}{
		{name: "conditional Site replacement", expectedRevision: proto.Int64(7), wantReplaceCalls: 1},
		{name: "missing revision", wantCode: codes.InvalidArgument},
		{name: "zero revision", expectedRevision: proto.Int64(0), wantCode: codes.InvalidArgument},
		{name: "negative revision", expectedRevision: proto.Int64(-1), wantCode: codes.InvalidArgument},
		{name: "stale revision", expectedRevision: proto.Int64(7), managerErr: eventrule.ErrBindingRevisionMismatch, wantCode: codes.AlreadyExists, wantReplaceCalls: 1},
		{name: "missing binding", expectedRevision: proto.Int64(7), managerErr: eventrule.ErrBindingRevisionMismatch, wantCode: codes.AlreadyExists, wantReplaceCalls: 1},
		{name: "resolve public Rack and return public identifier", expectedRevision: proto.Int64(7), rackScope: true, wantReplaceCalls: 1, wantRackLookups: 1},
		{name: "unsupported type precedes missing Rack", expectedRevision: proto.Int64(7), rackScope: true, missingRack: true, eventType: proto.String("hardware.temperature.high"), wantCode: codes.InvalidArgument},
		{name: "supported type resolves missing Rack", expectedRevision: proto.Int64(7), rackScope: true, missingRack: true, wantCode: codes.NotFound, wantRackLookups: 1},
		{name: "unresolved canonical Rack is invalid input", expectedRevision: proto.Int64(7), canonicalRack: true, missingRack: true, managerErr: invalidRack, wantCode: codes.InvalidArgument, wantReplaceCalls: 1},
		{name: "identity failure stops replacement", expectedRevision: proto.Int64(7), canonicalRack: true, identityErr: context.DeadlineExceeded, wantCode: codes.Internal},
		{name: "canonical Rack returns public identifier", expectedRevision: proto.Int64(7), canonicalRack: true, wantReplaceCalls: 1},
		{name: "missing body policy is invalid input", expectedRevision: proto.Int64(7), managerErr: eventrule.ErrRuleNotFound, wantCode: codes.InvalidArgument, wantReplaceCalls: 1},
		{name: "policy type mismatch is invalid input", expectedRevision: proto.Int64(7), eventType: proto.String("hardware.temperature.high"), additionalEventType: "hardware.temperature.high", managerErr: eventrule.ErrInvalidRuleInput, wantCode: codes.InvalidArgument, wantReplaceCalls: 1},
		{name: "sanitizes storage status", expectedRevision: proto.Int64(7), managerErr: status.Error(codes.Internal, "update event_rule_bindings failed"), wantCode: codes.Internal, wantReplaceCalls: 1},
	} {
		t.Run(test.name, func(t *testing.T) {
			policyID, rackID := uuid.New(), uuid.New()
			manager := &mockEventRuleManager{bindErr: test.managerErr}
			if test.additionalEventType != "" {
				manager.additionalEventTypes = map[eventrule.Type]bool{test.additionalEventType: true}
			}
			inventory := newMockManager()
			inventory.rackExternalIDErr = test.identityErr
			inventory.rackExternalIDCheck = func(context.Context) {
				assert.Zero(t, manager.replaceBindingCalls, "identity lookup must precede the write")
			}
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			if test.missingRack {
				delete(inventory.racks, rackID)
			}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}
			scope := &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE}
			if test.rackScope {
				scope.Type = pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK
				scope.RackExternalId = proto.String("rack-17")
			}
			if test.canonicalRack {
				scope.Type = pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK
				scope.Id = &pb.UUID{Id: rackID.String()}
			}
			eventType := "hardware.leak.detected"
			if test.eventType != nil {
				eventType = *test.eventType
			}
			response, err := flowRPCClient(t, server).ReplaceEventRuleBinding(t.Context(), &pb.ReplaceEventRuleBindingRequest{ExpectedRevision: test.expectedRevision, RuleId: &pb.UUID{Id: policyID.String()}, EventType: eventType, Scope: scope})
			require.Equal(t, test.wantRackLookups, inventory.rackIDLookupCalls)
			require.Equal(t, test.wantReplaceCalls, manager.replaceBindingCalls)
			require.Equal(t, test.wantCode, status.Code(err))
			wantIdentityCalls := 0
			if test.canonicalRack && test.expectedRevision != nil && *test.expectedRevision > 0 {
				wantIdentityCalls = 1
				require.Equal(t, []uuid.UUID{rackID}, inventory.rackExternalIDArgs)
			}
			require.Equal(t, wantIdentityCalls, inventory.rackExternalIDCalls)
			if test.wantCode == codes.Internal {
				require.Equal(t, "Failed to process event rule request", status.Convert(err).Message())
			}
			if test.wantCode != codes.OK {
				require.Nil(t, response)
				return
			}
			if test.expectedRevision != nil {
				require.Equal(t, *test.expectedRevision, manager.bindingExpectedRevision)
			}
			require.EqualValues(t, 11, response.GetRevision())
			require.Equal(t, manager.binding.ID.String(), response.GetId().GetId())
			require.Equal(t, scope.GetType(), response.GetScope().GetType())
			require.Nil(t, response.GetScope().RackExternalId)
			require.Equal(t, policyID.String(), response.GetRuleId().GetId())
			require.Equal(t, "hardware.leak.detected", response.GetEventType())
			if test.rackScope || test.canonicalRack {
				require.Equal(t, rackID, manager.binding.Scope.ID)
				require.Equal(t, rackID.String(), response.GetScope().GetId().GetId())
				require.Equal(t, "rack-17", response.GetRackExternalId())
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
			ExpectedRevision: proto.Int64(7),
			EventType:        string(eventType),
			ExpectedRuleId:   &pb.UUID{Id: policyID.String()},
			Scope: &pb.EventRuleScope{
				Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE,
			},
		}
	}

	legacyRequest := &pb.DeleteEventRuleBindingRequest{}
	require.NoError(t, protojson.Unmarshal([]byte(`{"eventType":"hardware.leak.detected","scope":{"type":"EVENT_RULE_SCOPE_TYPE_SITE"}}`), legacyRequest))
	tests := map[string]struct {
		request         *pb.DeleteEventRuleBindingRequest
		unbindErr       error
		wantCode        codes.Code
		wantRuleID      uuid.UUID
		wantScope       eventrule.Scope
		lookupErr       error
		wantCalls       int
		wantRackLookups int
	}{
		"deletes resolution slot": {
			wantCalls:  1,
			request:    validRequest(),
			wantCode:   codes.OK,
			wantRuleID: policyID,
		},
		"canonical Rack scope without expected policy": {
			wantCalls: 1,
			request:   &pb.DeleteEventRuleBindingRequest{ExpectedRevision: proto.Int64(7), EventType: string(eventType), Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, Id: &pb.UUID{Id: rackID.String()}}},
			wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID},
		},
		"external Rack scope with expected policy": {
			wantCalls: 1,
			request:   &pb.DeleteEventRuleBindingRequest{ExpectedRevision: proto.Int64(7), EventType: string(eventType), Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}, ExpectedRuleId: &pb.UUID{Id: policyID.String()}},
			wantScope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}, wantRuleID: policyID,
			wantRackLookups: 1,
		},
		"unsupported type precedes missing Rack": {
			request: &pb.DeleteEventRuleBindingRequest{
				ExpectedRevision: proto.Int64(7),
				EventType:        "hardware.temperature.high",
				ExpectedRuleId:   validRequest().ExpectedRuleId,
				Scope:            &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")},
			},
			wantCode: codes.InvalidArgument,
		},
		"explicit zero revision": {
			request: func() *pb.DeleteEventRuleBindingRequest {
				request := validRequest()
				request.ExpectedRevision = proto.Int64(0)
				return request
			}(),
			wantCode: codes.InvalidArgument,
		},
		"negative revision": {
			request: func() *pb.DeleteEventRuleBindingRequest {
				request := validRequest()
				request.ExpectedRevision = proto.Int64(-1)
				return request
			}(),
			wantCode: codes.InvalidArgument,
		},
		"missing revision with expected policy": {
			request: func() *pb.DeleteEventRuleBindingRequest {
				request := validRequest()
				request.ExpectedRevision = nil
				return request
			}(),
			wantCode: codes.InvalidArgument,
		},
		"stale revision": {
			request:   validRequest(),
			unbindErr: eventrule.ErrBindingRevisionMismatch,
			wantCode:  codes.AlreadyExists,
			wantCalls: 1,
		},
		"invalid event type": {
			request: &pb.DeleteEventRuleBindingRequest{
				ExpectedRevision: proto.Int64(7),
				EventType:        "Invalid",
				Scope:            validRequest().Scope,
				ExpectedRuleId:   validRequest().ExpectedRuleId,
			},
			wantCode: codes.InvalidArgument,
		},
		"legacy request without revision is rejected": {
			request:  legacyRequest,
			wantCode: codes.InvalidArgument,
		},
		"empty expected policy": {
			request:  &pb.DeleteEventRuleBindingRequest{ExpectedRevision: proto.Int64(7), EventType: string(eventType), Scope: validRequest().Scope, ExpectedRuleId: &pb.UUID{}},
			wantCode: codes.InvalidArgument,
		},
		"zero expected policy": {
			request:  &pb.DeleteEventRuleBindingRequest{ExpectedRevision: proto.Int64(7), EventType: string(eventType), Scope: validRequest().Scope, ExpectedRuleId: &pb.UUID{Id: uuid.Nil.String()}},
			wantCode: codes.InvalidArgument,
		},
		"malformed expected policy": {
			request:  &pb.DeleteEventRuleBindingRequest{ExpectedRevision: proto.Int64(7), EventType: string(eventType), Scope: validRequest().Scope, ExpectedRuleId: &pb.UUID{Id: "invalid"}},
			wantCode: codes.InvalidArgument,
		},
		"policy replaced": {
			wantCalls: 1,
			request:   validRequest(),
			unbindErr: eventrule.ErrBindingRuleMismatch,
			wantCode:  codes.AlreadyExists,
		},
		"missing scope": {
			request: &pb.DeleteEventRuleBindingRequest{
				ExpectedRevision: proto.Int64(7),
				EventType:        string(eventType),
				ExpectedRuleId:   &pb.UUID{Id: policyID.String()},
			},
			wantCode: codes.InvalidArgument,
		},
		"raw inventory failure stops deletion": {
			request:   &pb.DeleteEventRuleBindingRequest{ExpectedRevision: proto.Int64(7), EventType: string(eventType), ExpectedRuleId: validRequest().ExpectedRuleId, Scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-17")}},
			lookupErr: errors.New("Rack identity query failed"), wantCode: codes.Internal,
			wantRackLookups: 1,
		},
		"unknown public Rack": {
			request: &pb.DeleteEventRuleBindingRequest{
				ExpectedRevision: proto.Int64(7),
				EventType:        string(eventType),
				ExpectedRuleId:   &pb.UUID{Id: policyID.String()},
				Scope:            &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")},
			},
			wantCode:        codes.NotFound,
			wantRackLookups: 1,
		},
		"binding not found": {
			wantCalls: 1,
			request:   validRequest(),
			unbindErr: fmt.Errorf("%w: missing binding", eventrule.ErrBindingNotFound),
			wantCode:  codes.NotFound,
		},
	}

	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			manager := &mockEventRuleManager{unbindErr: test.unbindErr}
			inventory := newMockManager()
			inventory.rackIDLookupErr = test.lookupErr
			inventory.rackLookupErr = errors.New("Rack status or NVL-domain read must not be used")
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}

			response, err := flowRPCClient(t, server).DeleteEventRuleBinding(
				t.Context(),
				test.request,
			)

			require.Equal(t, test.wantRackLookups, inventory.rackIDLookupCalls)
			require.Equal(t, test.wantCode, status.Code(err))
			require.Equal(t, test.wantCalls, manager.unbindCalls)
			if test.wantCalls > 0 {
				require.EqualValues(t, 7, manager.unboundRevision)
			}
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
		{name: "raw inventory failure", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-external-1")}, lookupErr: errors.New("Rack identity query failed"), wantCode: codes.Internal},
		{name: "preserves inventory Unavailable", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-external-1")}, lookupErr: status.Error(codes.Unavailable, "inventory unavailable"), wantCode: codes.Unavailable},
		{name: "unknown external Rack", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("missing-rack")}, wantCode: codes.NotFound},
		{name: "external ID needs inventory", scope: &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: proto.String("rack-external-1")}, noInventory: true, wantCode: codes.FailedPrecondition},
	} {
		t.Run(test.name, func(t *testing.T) {
			inventory.rackIDLookupErr = test.lookupErr
			inventory.rackLookupErr = errors.New("Rack status or NVL-domain read must not be used")
			inventory.rackIDLookupCalls = 0
			inventory.rackIDLookupArgs = nil
			server := &FlowServerImpl{}
			if !test.noInventory {
				server.inventoryManager = inventory
			}
			got, err := server.resolveEventRuleScope(t.Context(), test.scope)
			require.Zero(t, inventory.rackLookupCalls)
			require.Equal(t, test.wantCode, status.Code(err))
			if test.wantCode != codes.OK {
				return
			}
			require.Equal(t, test.wantScope, got)
			if test.scope.GetRackExternalId() != "" {
				require.Equal(t, []identifier.Identifier{{ExternalID: test.scope.GetRackExternalId()}}, inventory.rackIDLookupArgs)
			} else {
				require.Zero(t, inventory.rackIDLookupCalls)
			}
		})
	}
}

type mockEventRuleManager struct {
	additionalEventTypes     map[eventrule.Type]bool
	eventTypeValidationCalls int
	replaceBindingCalls      int
	bindCalls                int
	bindingExpectedEventType *eventrule.Type
	bindingLookupCalls       int
	bindingLookupScope       eventrule.Scope
	bindingLookupEventType   eventrule.Type
	bindingRows              []eventrule.Binding
	bindingTotal             int
	bindingQuery             eventrule.BindingListRequest
	bindingExpectedRevision  int64
	query                    eventrule.HandlingQuery
	eventRuleManager
	rule             *eventrule.Rule
	createCalls      int
	createInput      eventrule.RuleCreate
	updateErr        error
	updateID         uuid.UUID
	updateCalls      int
	updateInput      eventrule.RuleUpdate
	createErr        error
	getByIDCalls     int
	laterEnabled     *bool
	bindErr          error
	unbindErr        error
	binding          *eventrule.Binding
	effectiveRule    *eventrule.Rule
	effectiveTarget  eventrule.ResourceIdentity
	listPage         eventrule.RuleListPage
	listErr          error
	listRequest      eventrule.RuleListRequest
	listCalls        int
	unbindCalls      int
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
	deleteCalls      int
}

func (m *mockEventRuleManager) ListBindings(_ context.Context, query eventrule.BindingListRequest) ([]eventrule.Binding, int, error) {
	m.bindingQuery = query
	return m.bindingRows, m.bindingTotal, nil
}

func (m *mockEventRuleManager) ReplaceBinding(_ context.Context, eventType eventrule.Type, id uuid.UUID, scope eventrule.Scope, expectedRevision int64) (*eventrule.Binding, error) {
	m.replaceBindingCalls++
	if m.bindErr != nil {
		return nil, m.bindErr
	}
	m.bindingExpectedRevision = expectedRevision
	m.binding = &eventrule.Binding{Revision: 11, ID: uuid.New(), RuleID: id, EventType: eventType, Scope: scope}
	return m.binding, nil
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

func (m *mockEventRuleManager) Update(_ context.Context, id uuid.UUID, update eventrule.RuleUpdate) (*eventrule.Rule, error) {
	m.updateCalls++
	m.updateID = id
	m.updateInput = update
	if m.updateErr != nil {
		return nil, m.updateErr
	}
	rule := m.ensureRule()
	if update.Description != nil {
		rule.Description = *update.Description
	}
	if update.Enabled != nil {
		rule.Enabled = *update.Enabled
	}
	snapshot := rule.Clone()
	if m.laterEnabled != nil {
		rule.Enabled = *m.laterEnabled
	}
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
	return m.listPage, m.listErr
}

func (m *mockEventRuleManager) Delete(_ context.Context, id uuid.UUID) error {
	m.deleteCalls++
	m.deletedRuleID = id
	return m.deleteErr
}

func (m *mockEventRuleManager) Bind(
	_ context.Context,
	ruleID uuid.UUID,
	scope eventrule.Scope,
	expectedEventType *eventrule.Type,
) (*eventrule.Binding, error) {
	m.bindCalls++
	m.bindingExpectedEventType = expectedEventType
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
	m.unbindCalls++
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
		ID:          uuid.New(),
		Origin:      origin,
		Name:        "leak response",
		Description: "Leak automation policy",
		Enabled:     origin == eventrule.RuleOriginBuiltIn,
		EventType:   "hardware.leak.detected",
		Policy: eventrule.Policy{
			Actions: []eventrule.Action{{
				Name: "audit",
				Spec: &eventrule.Noop{Reason: "test"},
			}},
		},
	}
	if origin == eventrule.RuleOriginPersisted {
		rule.CreatedAt = now
		rule.UpdatedAt = now.Add(time.Minute)
	}
	return rule
}

func (m *mockEventRuleManager) ValidateEventType(value eventrule.Type) error {
	m.eventTypeValidationCalls++
	if value != "hardware.leak.detected" && !m.additionalEventTypes[value] {
		return fmt.Errorf("%w: unsupported event type", eventrule.ErrInvalidRuleInput)
	}
	return nil
}
func (m *mockEventRuleManager) ListEventHandlings(_ context.Context, query eventrule.HandlingQuery) ([]eventrule.Handling, int, error) {
	m.handlingCalls++
	m.query = query
	return m.handling, m.handlingTotal, m.handlingErr
}

func TestFlowServerImpl_eventHandlingQuery(t *testing.T) {
	rackID, otherRackID, componentID := uuid.New(), uuid.New(), uuid.New()
	for _, test := range []struct {
		name                 string
		sourceType           pb.EventResourceType
		sourceID             string
		wantSourceType       eventrule.ResourceKind
		wantSourceID         uuid.UUID
		wantRackLookups      []identifier.Identifier
		wantComponentLookups int
	}{
		{
			name: "identical Rack selectors share resolution", sourceType: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, sourceID: "rack-17",
			wantSourceType: eventrule.ResourceKindRack, wantSourceID: rackID,
			wantRackLookups: []identifier.Identifier{{ExternalID: "rack-17"}},
		},
		{
			name: "different Rack selectors resolve separately", sourceType: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, sourceID: "rack-18",
			wantSourceType: eventrule.ResourceKindRack, wantSourceID: otherRackID,
			wantRackLookups: []identifier.Identifier{{ExternalID: "rack-17"}, {ExternalID: "rack-18"}},
		},
		{
			name: "component with identical public ID resolves separately", sourceType: pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, sourceID: "rack-17",
			wantSourceType: eventrule.ResourceKindComponent, wantSourceID: componentID,
			wantRackLookups: []identifier.Identifier{{ExternalID: "rack-17"}}, wantComponentLookups: 1,
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			inventory := newMockManager()
			inventory.racks[rackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}, ExternalID: "rack-17"}
			inventory.racks[otherRackID] = &rack.Rack{Info: deviceinfo.DeviceInfo{ID: otherRackID}, ExternalID: "rack-18"}
			inventory.components[componentID] = &component.Component{Info: deviceinfo.DeviceInfo{ID: componentID}, ComponentID: "rack-17"}
			server := &FlowServerImpl{inventoryManager: inventory}
			query, err := server.eventHandlingQuery(t.Context(), &pb.EventHandlingFilter{
				RackId: proto.String("rack-17"), Source: &pb.EventHandlingSourceFilter{Type: test.sourceType, Id: test.sourceID},
			}, nil)
			require.NoError(t, err)
			require.Equal(t, eventrule.HandlingQuery{
				RackID: rackID, ResourceType: test.wantSourceType, ResourceID: test.wantSourceID, Limit: dbquery.DefaultPaginationLimit,
			}, query)
			require.Equal(t, test.wantRackLookups, inventory.rackIDLookupArgs)
			require.Equal(t, test.wantComponentLookups, inventory.componentExternalIDCalls)
		})
	}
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
		filterJSON    string
		page          *pb.Pagination
		code          codes.Code
		lookupErr     error
		componentErr  error
		managerErr    error
		message       string
		invalidPolicy bool
		noLookups     bool
		externalID    string
		wantQuery     eventrule.HandlingQuery
		total         int
	}{
		{name: "all event types", wantQuery: eventrule.HandlingQuery{Limit: dbquery.DefaultPaginationLimit}},
		{name: "empty filter omits source selection", filter: &pb.EventHandlingFilter{}, wantQuery: eventrule.HandlingQuery{Limit: dbquery.DefaultPaginationLimit}},
		{name: "JSON source selector", filterJSON: `{"source":{"type":"EVENT_RESOURCE_TYPE_RACK","id":"rack-17"}}`, wantQuery: eventrule.HandlingQuery{ResourceType: eventrule.ResourceKindRack, ResourceID: rackID, Limit: dbquery.DefaultPaginationLimit}},
		{name: "total beyond int32", total: math.MaxInt32 + 1, wantQuery: eventrule.HandlingQuery{Limit: dbquery.DefaultPaginationLimit}},
		{name: "UUID-shaped external ID matching another Rack UUID", filter: &pb.EventHandlingFilter{RackId: &uuidExternalID}, externalID: uuidExternalID, wantQuery: eventrule.HandlingQuery{RackID: rackID, Limit: dbquery.DefaultPaginationLimit}},
		{name: "combined captured filters", filter: &pb.EventHandlingFilter{EventType: &eventType, PolicyId: &pb.UUID{Id: policyID.String()}, RackId: &publicRack}, page: &pb.Pagination{Offset: 2, Limit: 5}, wantQuery: eventrule.HandlingQuery{EventType: eventrule.Type(eventType), PolicyID: policyID, RackID: rackID, Offset: 2, Limit: 5}},
		{name: "component snapshot and offset", filter: &pb.EventHandlingFilter{EventType: &eventType, Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, Id: publicComponent}}, page: &pb.Pagination{Offset: 5, Limit: 20}, wantQuery: eventrule.HandlingQuery{EventType: eventrule.Type(eventType), ResourceType: eventrule.ResourceKindComponent, ResourceID: componentID, Offset: 5, Limit: 20}},
		{name: "raw component inventory failure", filter: &pb.EventHandlingFilter{Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, Id: publicComponent}}, componentErr: fmt.Errorf("query components: %w", &pgconn.PgError{Code: "08006", Message: "database connection failed"}), code: codes.Internal, message: "Failed to process event rule request"},
		{name: "Rack source", filter: &pb.EventHandlingFilter{EventType: &eventType, Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, Id: publicRack}}, wantQuery: eventrule.HandlingQuery{EventType: eventrule.Type(eventType), ResourceType: eventrule.ResourceKindRack, ResourceID: rackID, Limit: dbquery.DefaultPaginationLimit}},
		{name: "raw Rack source lookup failure", filter: &pb.EventHandlingFilter{Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, Id: publicRack}}, lookupErr: errors.New("Rack identity query failed"), code: codes.Internal, message: "Failed to process event rule request"},
		{name: "preserves Rack source NotFound", filter: &pb.EventHandlingFilter{Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, Id: publicRack}}, lookupErr: status.Error(codes.NotFound, "rack not found"), code: codes.NotFound, message: "rack not found"},
		{name: "Rack filter database failure", filter: &pb.EventHandlingFilter{RackId: &publicRack}, lookupErr: fmt.Errorf("lookup Rack: %w", &pgconn.PgError{Code: "08006", Message: "database connection failed"}), code: codes.Internal, message: "Failed to process event rule request"},
		{name: "Rack filter Internal lookup failure", filter: &pb.EventHandlingFilter{RackId: &publicRack}, lookupErr: status.Error(codes.Internal, "NVLink domain query failed"), code: codes.Internal, message: "Failed to process event rule request"},
		{name: "preserves Rack filter NotFound", filter: &pb.EventHandlingFilter{RackId: &publicRack}, lookupErr: status.Error(codes.NotFound, "rack not found"), code: codes.NotFound, message: "rack not found"},
		{name: "preserves Rack filter InvalidArgument", filter: &pb.EventHandlingFilter{RackId: &publicRack}, lookupErr: status.Error(codes.InvalidArgument, "rack identifier is ambiguous"), code: codes.InvalidArgument, message: "rack identifier is ambiguous"},
		{name: "empty type", filter: &pb.EventHandlingFilter{EventType: &empty}, code: codes.InvalidArgument},
		{name: "unregistered type", filter: &pb.EventHandlingFilter{EventType: &unknown}, code: codes.InvalidArgument},
		{name: "NUL Rack", filter: &pb.EventHandlingFilter{RackId: proto.String("rack-\x0017")}, code: codes.InvalidArgument},
		{name: "NUL Rack source", filter: &pb.EventHandlingFilter{Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK, Id: "rack-\x0017"}}, code: codes.InvalidArgument},
		{name: "empty Rack precedes source validation", filter: &pb.EventHandlingFilter{RackId: &empty, Source: &pb.EventHandlingSourceFilter{}}, code: codes.InvalidArgument, message: "external ID is required", noLookups: true},
		{name: "source without type", filter: &pb.EventHandlingFilter{Source: &pb.EventHandlingSourceFilter{Id: publicRack}}, code: codes.InvalidArgument},
		{name: "empty source selector", filter: &pb.EventHandlingFilter{Source: &pb.EventHandlingSourceFilter{}}, code: codes.InvalidArgument, noLookups: true},
		{name: "source type without ID before missing Rack", filter: &pb.EventHandlingFilter{RackId: proto.String("missing-rack"), Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK}}, code: codes.InvalidArgument, noLookups: true},
		{name: "source type without ID before existing Rack", filter: &pb.EventHandlingFilter{RackId: &publicRack, Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK}}, code: codes.InvalidArgument, noLookups: true},
		{name: "source ID without type before missing Rack", filter: &pb.EventHandlingFilter{RackId: proto.String("missing-rack"), Source: &pb.EventHandlingSourceFilter{Id: publicRack}}, code: codes.InvalidArgument, noLookups: true},
		{name: "unknown source type before missing Rack", filter: &pb.EventHandlingFilter{RackId: proto.String("missing-rack"), Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType(999), Id: publicRack}}, code: codes.InvalidArgument, noLookups: true},
		{name: "empty source ID before missing Rack", filter: &pb.EventHandlingFilter{RackId: proto.String("missing-rack"), Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, Id: empty}}, code: codes.InvalidArgument, noLookups: true},
		{name: "invalid source ID before missing Rack", filter: &pb.EventHandlingFilter{RackId: proto.String("missing-rack"), Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, Id: "component-\x0017"}}, code: codes.InvalidArgument, noLookups: true},
		{name: "valid source selector with missing Rack", filter: &pb.EventHandlingFilter{RackId: proto.String("missing-rack"), Source: &pb.EventHandlingSourceFilter{Type: pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, Id: publicComponent}}, code: codes.NotFound},
		{name: "invalid policy UUID", filter: &pb.EventHandlingFilter{PolicyId: &pb.UUID{Id: "invalid"}}, code: codes.InvalidArgument},
		{name: "negative offset", page: &pb.Pagination{Offset: -1, Limit: 1}, code: codes.InvalidArgument},
		{name: "excessive limit", page: &pb.Pagination{Limit: maxEventHandlingLimit + 1}, code: codes.InvalidArgument},
		{name: "invalid manager input", managerErr: fmt.Errorf("%w: unsupported event type", eventrule.ErrInvalidRuleInput), code: codes.InvalidArgument, message: "invalid event rule input: unsupported event type"},
		{name: "wrapped database failure", managerErr: fmt.Errorf("list event handlings: %w", &pgconn.PgError{Code: "08006", Message: "database connection failed"}), code: codes.Internal, message: "Failed to process event rule request"},
		{name: "unexpected storage failure", managerErr: errors.New("query event_actions failed"), code: codes.Internal, message: "Failed to process event rule request"},
		{name: "wrapped Internal status", managerErr: fmt.Errorf("read captured policy: %w", status.Error(codes.Internal, "query event_actions failed")), code: codes.Internal, message: "Failed to process event rule request"},
		{name: "unsupported captured action version", managerErr: fmt.Errorf("%w: %w", eventrule.ErrInvalidPersistedRule, &codec.UnsupportedVersionError{Format: "event action", Version: 3}), code: codes.FailedPrecondition, message: "unsupported event action version 3; use a compatible Flow version"},
		{name: "invalid stored action", invalidPolicy: true, code: codes.Internal, message: "Failed to process event rule request"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var diagnostics bytes.Buffer
			restoreLogger(t, &diagnostics)
			inventory := newMockManager()
			inventory.rackIDLookupErr = tc.lookupErr
			inventory.rackLookupErr = errors.New("Rack status or NVL-domain read must not be used")
			inventory.componentLookupErr = tc.componentErr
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
			total := 23
			if tc.total != 0 {
				total = tc.total
			}
			manager := &mockEventRuleManager{handlingErr: tc.managerErr, handlingTotal: total, handling: []eventrule.Handling{{
				ID: eventID, EventType: eventrule.Type(eventType), EventSummary: "Leak detected", AppliedPolicy: policy,
				AppliedRuleID: policyID, FirstObservedAt: handledAt.Add(-time.Minute),
				Key:        eventrule.EventKey{SourceName: "collector", SourceKey: "observation-1"},
				Payload:    json.RawMessage(`{"value":42}`),
				Executions: []eventrule.HandlingExecution{{ID: eventID, ActionName: "record", Status: eventrule.ExecutionStatusDeferred, Reason: eventrule.ExecutionReasonAttemptInterrupted}},
				ResourceID: resourceID, ResourceType: resourceType, HandledAt: handledAt,
			}}}
			server := &FlowServerImpl{eventRuleManager: manager, inventoryManager: inventory}
			filter := tc.filter
			if tc.filterJSON != "" {
				filter = &pb.EventHandlingFilter{}
				require.NoError(t, protojson.Unmarshal([]byte(tc.filterJSON), filter))
			}
			response, err := server.ListEventHandlings(t.Context(), &pb.ListEventHandlingsRequest{Filter: filter, Pagination: tc.page})
			require.Equal(t, tc.code, status.Code(err))
			if tc.message != "" {
				require.Equal(t, tc.message, status.Convert(err).Message())
			}
			if filter != nil && filter.EventType != nil {
				require.Equal(t, 1, manager.eventTypeValidationCalls)
			} else {
				require.Zero(t, manager.eventTypeValidationCalls)
			}
			if tc.noLookups || tc.name == "NUL Rack" || tc.name == "NUL Rack source" {
				require.Zero(t, inventory.rackIDLookupCalls)
				require.Zero(t, inventory.rackLookupCalls)
				require.Zero(t, inventory.componentExternalIDCalls)
				require.Zero(t, manager.handlingCalls)
			}

			if tc.lookupErr != nil {
				require.Zero(t, manager.handlingCalls)
				require.Nil(t, response)
				if tc.code == codes.Internal {
					require.Contains(t, diagnostics.String(), tc.lookupErr.Error())
					require.NotContains(t, status.Convert(err).Message(), tc.lookupErr.Error())
				}
			}
			if tc.componentErr != nil {
				require.Zero(t, manager.handlingCalls)
				require.Nil(t, response)
				require.Contains(t, diagnostics.String(), tc.componentErr.Error())
				require.NotContains(t, status.Convert(err).Message(), tc.componentErr.Error())
			}
			if tc.managerErr != nil {
				require.Nil(t, response)
				if tc.code == codes.Internal {
					require.Contains(t, diagnostics.String(), tc.managerErr.Error())
					require.NotContains(t, status.Convert(err).Message(), tc.managerErr.Error())
				}
			}
			if tc.invalidPolicy {
				require.Nil(t, response)
				require.Contains(t, diagnostics.String(), "submit_task action is required")
				require.Contains(t, diagnostics.String(), eventID.String())
				require.NotContains(t, status.Convert(err).Message(), "submit_task action is required")
			}
			if tc.code != codes.OK {
				return
			}
			require.Equal(t, tc.wantQuery, manager.query)
			require.Len(t, response.GetHandlings(), 1)
			item := response.GetHandlings()[0]
			require.Equal(t, eventID.String(), item.GetId().GetId())
			require.Equal(t, policyID.String(), item.GetAppliedRuleId().GetId())
			require.Equal(t, eventType, item.GetEventType())
			require.Equal(t, handledAt, item.GetHandledAt().AsTime())
			require.Equal(t, handledAt.Add(-time.Minute), item.GetEventFirstObservedAt().AsTime())
			require.Equal(t, "Leak detected", item.GetEventSummary())
			require.Equal(t, "collector", item.GetSourceName())
			require.Equal(t, "observation-1", item.GetSourceKey())
			require.NotNil(t, item.PayloadJson)
			require.JSONEq(t, `{"value":42}`, item.GetPayloadJson())
			require.Equal(t, resourceID, item.GetResourceId())
			wantResourceType := pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT
			if resourceType == eventrule.ResourceKindRack {
				wantResourceType = pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK
			}
			require.Equal(t, wantResourceType, item.GetResourceType())
			require.Equal(t, pb.EventHandlingStatus_EVENT_HANDLING_STATUS_RETRYING, item.GetHandlingStatus())
			require.Equal(t, pb.EventHandlingReason_EVENT_HANDLING_REASON_ATTEMPT_INTERRUPTED, item.GetReason())
			require.Equal(t, "A handling attempt was interrupted; another attempt is scheduled.", item.GetMessage())
			require.Equal(t, "record leakage", item.GetAppliedPolicy().GetActions()[0].GetNoop().GetReason())
			require.EqualValues(t, total, response.GetTotalCount())
		})
	}
}

func TestEventRuleStatusError(t *testing.T) {
	internal, detailErr := status.New(codes.Internal, "database query failed").WithDetails(&errdetails.DebugInfo{Detail: "private database diagnostics"})
	require.NoError(t, detailErr)
	invalidRack := fmt.Errorf("%w: rack scope: %w", eventrule.ErrInvalidRuleInput,
		fmt.Errorf("%w: %w", inventoryresolver.ErrUnresolvable, status.Error(codes.NotFound, "rack not found")))
	conflictID := uuid.New()
	for _, test := range []struct {
		name     string
		data     string
		input    error
		code     codes.Code
		message  string
		private  bool
		resource bool
	}{
		{name: "wrapped database error", input: fmt.Errorf("read policy: %w", &pgconn.PgError{Code: "08006", Message: "database connection failed"}), code: codes.Internal, message: "Failed to process event rule request", private: true},
		{name: "unexpected error", input: errors.New("private storage failure"), code: codes.Internal, message: "Failed to process event rule request", private: true},
		{name: "wrapped Internal status with private details", input: fmt.Errorf("read policy: %w", internal.Err()), code: codes.Internal, message: "Failed to process event rule request", private: true},
		{name: "Unknown status", input: status.Error(codes.Unknown, "private storage failure"), code: codes.Internal, message: "Failed to process event rule request", private: true},
		{name: "validation error", input: fmt.Errorf("%w: unsupported type", eventrule.ErrInvalidRuleInput), code: codes.InvalidArgument, message: "invalid event rule input: unsupported type"},
		{name: "validation overrides nested inventory NotFound", input: invalidRack, code: codes.InvalidArgument, message: invalidRack.Error()},
		{name: "validation wrapping Internal remains private", input: fmt.Errorf("%w: %w", eventrule.ErrInvalidRuleInput, internal.Err()), code: codes.Internal, message: "Failed to process event rule request", private: true},
		{name: "validation wrapping Unknown remains private", input: fmt.Errorf("%w: %w", eventrule.ErrInvalidRuleInput, status.Error(codes.Unknown, "private storage failure")), code: codes.Internal, message: "Failed to process event rule request", private: true},
		{name: "typed NotFound", input: status.Error(codes.NotFound, "policy not found"), code: codes.NotFound, message: "policy not found"},
		{name: "name conflict keeps resource details", input: &eventrule.RuleNameConflictError{ID: conflictID, Name: "Example"}, code: codes.AlreadyExists, resource: true},
		{name: "wrapped name constraint conflict", input: fmt.Errorf("%w: %w", eventrule.ErrRuleNameConflict, &pgconn.PgError{Code: "23505", Message: "duplicate key violates event_rules_name_key"}), code: codes.AlreadyExists, message: eventrule.ErrRuleNameConflict.Error(), private: true},
		{name: "wrapped future action", data: `{"version":1,"actions":[{"version":3}]}`, code: codes.FailedPrecondition, message: "unsupported event action version 3; use a compatible Flow version"},
		{name: "wrapped future policy", data: `{"version":2}`, code: codes.FailedPrecondition, message: "unsupported event policy version 2; use a compatible Flow version"},
		{name: "corrupt data stays internal", data: `{"version":1,"actions":[{"version":2,"garbage":true}]}`, code: codes.Internal, message: "Failed to process event rule request", private: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			var diagnostics bytes.Buffer
			restoreLogger(t, &diagnostics)
			input := test.input
			if test.data != "" {
				_, decodeErr := codec.UnmarshalPolicy([]byte(test.data))
				require.Error(t, decodeErr)
				input = fmt.Errorf("%w: decode policy: %w", eventrule.ErrInvalidPersistedRule, decodeErr)
			}
			err := eventRuleStatusError(input)
			require.Equal(t, test.code, status.Code(err))
			if test.message != "" {
				require.Equal(t, test.message, status.Convert(err).Message())
			}
			if test.code == codes.Internal {
				var entry struct {
					Error string `json:"error"`
				}
				decodeErr := json.NewDecoder(strings.NewReader(diagnostics.String())).Decode(&entry)
				require.NoError(t, decodeErr)
				require.Equal(t, input.Error(), entry.Error)
			} else {
				require.Empty(t, diagnostics.String(), "expected errors should not be logged as server failures")
			}
			if test.private {
				require.NotContains(t, status.Convert(err).Message(), input.Error())
				require.Empty(t, status.Convert(err).Details())
			}
			if test.resource {
				details := status.Convert(err).Details()
				require.Len(t, details, 1)
				resource, ok := details[0].(*errdetails.ResourceInfo)
				require.True(t, ok)
				require.Equal(t, "event_rule", resource.GetResourceType())
				require.Equal(t, conflictID.String(), resource.GetResourceName())
			}
		})
	}
}
