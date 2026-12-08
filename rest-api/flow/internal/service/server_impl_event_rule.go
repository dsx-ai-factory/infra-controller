// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"context"
	"errors"
	"fmt"

	"github.com/google/uuid"
	"google.golang.org/genproto/googleapis/rpc/errdetails"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/converter/protobuf"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	eventrulecodec "github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/codec"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
)

type eventRuleManager interface {
	PutBinding(context.Context, eventrule.Type, uuid.UUID, eventrule.Scope, int64) (*eventrule.BindingPutResult, error)
	ListBindings(context.Context, eventrule.BindingListRequest) ([]eventrule.Binding, int, error)
	ValidateEventType(eventrule.Type) error
	ListEventHandlings(context.Context, eventrule.HandlingQuery) ([]eventrule.Handling, int, error)
	Create(context.Context, eventrule.RuleCreate) (*eventrule.Rule, error)
	UpdateMetadata(context.Context, uuid.UUID, eventrule.RuleMetadata) (*eventrule.Rule, error)
	ReplaceActions(context.Context, uuid.UUID, []eventrule.Action) (*eventrule.Rule, error)
	GetByID(context.Context, uuid.UUID) (*eventrule.Rule, error)
	GetEffective(context.Context, eventrule.Type, eventrule.ResourceIdentity) (*eventrule.Rule, error)
	List(context.Context, eventrule.RuleListRequest) (eventrule.RuleListPage, error)
	SetEnabled(context.Context, uuid.UUID, bool) (*eventrule.Rule, error)
	Delete(context.Context, uuid.UUID) error
	Bind(context.Context, uuid.UUID, eventrule.Scope) (*eventrule.Binding, error)
	GetBindingForScope(
		context.Context,
		eventrule.Type,
		eventrule.Scope,
	) (*eventrule.Binding, error)
	Unbind(context.Context, eventrule.Type, eventrule.Scope, uuid.UUID, int64) error
}

func (rs *FlowServerImpl) requireEventRuleManager() (eventRuleManager, error) {
	if rs == nil || rs.eventRuleManager == nil {
		return nil, status.Error(codes.FailedPrecondition, "event rule manager is not configured")
	}

	return rs.eventRuleManager, nil
}

// CreateEventRule preserves the v1 creation contract, including disabled creation
// when enabled is omitted.
//
// Deprecated: Use CreateEventRuleWithState. Supported throughout v1.
func (rs *FlowServerImpl) CreateEventRule(
	ctx context.Context,
	req *pb.CreateEventRuleRequest,
) (*pb.EventRule, error) {
	err := rejectLegacyResourceKindConditions(req.GetActions())
	if err != nil {
		return nil, err
	}
	return rs.createEventRule(ctx, req)
}

func rejectLegacyResourceKindConditions(actions []*pb.EventRuleAction) error {
	for _, action := range actions {
		if len(action.GetCondition().GetResourceKinds()) > 0 {
			return status.Error(codes.InvalidArgument, "resource_kinds conditions require CreateEventRuleWithState; create a replacement policy")
		}
	}
	return nil
}

// CreateEventRuleWithState atomically creates a policy with its initial state,
// defaulting to disabled when enabled is omitted.
func (rs *FlowServerImpl) CreateEventRuleWithState(
	ctx context.Context,
	req *pb.CreateEventRuleWithStateRequest,
) (*pb.EventRule, error) {
	if req == nil {
		return rs.createEventRule(ctx, nil)
	}
	return rs.createEventRule(ctx, &pb.CreateEventRuleRequest{
		Name: req.GetName(), Description: req.GetDescription(), EventType: req.GetEventType(),
		Actions: req.GetActions(), Enabled: proto.Bool(req.GetEnabled()),
	})
}

func (rs *FlowServerImpl) createEventRule(
	ctx context.Context,
	req *pb.CreateEventRuleRequest,
) (*pb.EventRule, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	input, err := protobuf.EventRuleCreateFrom(req)
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}

	rule, err := manager.Create(ctx, input)
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}

	return eventRuleResponse(rule)
}

func (rs *FlowServerImpl) GetEventRule(
	ctx context.Context,
	req *pb.GetEventRuleRequest,
) (*pb.EventRule, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	id, err := requiredEventRuleUUID(req.GetRuleId(), "event rule ID")
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}

	rule, err := manager.GetByID(ctx, id)
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}

	return eventRuleResponse(rule)
}

func (rs *FlowServerImpl) GetEffectiveEventRule(
	ctx context.Context,
	req *pb.GetEffectiveEventRuleRequest,
) (*pb.EventRule, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	eventType := eventrule.Type(req.GetEventType())
	if err := eventType.Validate(); err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}

	target, err := eventRuleTargetFrom(req)
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}

	rule, err := manager.GetEffective(ctx, eventType, target)
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}

	if rule == nil {
		return nil, status.Error(codes.NotFound, "effective event rule was not found")
	}

	return eventRuleResponse(rule)
}

// ListEventRules preserves the v1 query contract for event type and enabled state.
func (rs *FlowServerImpl) ListEventRules(ctx context.Context, req *pb.ListEventRulesRequest) (*pb.ListEventRulesResponse, error) {
	if req == nil {
		return rs.QueryEventRules(ctx, nil)
	}
	return rs.QueryEventRules(ctx, &pb.QueryEventRulesRequest{
		EventType: req.EventType, Enabled: req.Enabled, Pagination: req.Pagination,
	})
}

// QueryEventRules enforces every supported policy filter before pagination.
func (rs *FlowServerImpl) QueryEventRules(
	ctx context.Context,
	req *pb.QueryEventRulesRequest,
) (*pb.ListEventRulesResponse, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	request, err := protobuf.EventRuleQueryRequestFrom(req)
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}

	page, err := manager.List(ctx, request)
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}

	converted := make([]*pb.EventRule, len(page.Rules))
	for i, rule := range page.Rules {
		converted[i], err = protobuf.EventRuleTo(rule)
		if err != nil {
			return nil, status.Error(codes.Internal, err.Error())
		}
	}

	return &pb.ListEventRulesResponse{
		Rules: converted,
		Total: int64(page.Total),
	}, nil
}

// UpdateEventRule preserves v1 in-place definition edits, including bound policies.
//
// Deprecated: Create a replacement policy and replace bindings. Supported throughout v1.
func (rs *FlowServerImpl) UpdateEventRule(ctx context.Context, req *pb.UpdateEventRuleRequest) (*pb.EventRule, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}
	id, err := requiredEventRuleUUID(req.GetRuleId(), "event rule ID")
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	var rule *eventrule.Rule
	switch update := req.GetUpdate().(type) {
	case *pb.UpdateEventRuleRequest_Metadata:
		if update.Metadata == nil {
			return nil, status.Error(codes.InvalidArgument, "event rule metadata update is required")
		}
		rule, err = manager.UpdateMetadata(ctx, id, eventrule.RuleMetadata{Name: update.Metadata.GetName(), Description: update.Metadata.GetDescription()})
	case *pb.UpdateEventRuleRequest_Actions:
		if update.Actions == nil {
			return nil, status.Error(codes.InvalidArgument, "event rule actions update is required")
		}
		err = rejectLegacyResourceKindConditions(update.Actions.GetActions())
		if err != nil {
			return nil, err
		}
		actions, convertErr := protobuf.EventRuleActionsFrom(update.Actions.GetActions())
		if convertErr != nil {
			return nil, status.Error(codes.InvalidArgument, convertErr.Error())
		}
		rule, err = manager.ReplaceActions(ctx, id, actions)
	default:
		return nil, status.Error(codes.InvalidArgument, "exactly one event rule update is required")
	}
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}
	return eventRuleResponse(rule)
}

// SetEventRuleEnabled applies an explicit enabled state to a policy.
func (rs *FlowServerImpl) SetEventRuleEnabled(
	ctx context.Context,
	req *pb.SetEventRuleEnabledRequest,
) (*pb.EventRule, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}
	id, err := requiredEventRuleUUID(req.GetRuleId(), "event rule ID")
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	if req.Enabled == nil {
		return nil, status.Error(codes.InvalidArgument, "enabled is required")
	}
	rule, err := manager.SetEnabled(ctx, id, req.GetEnabled())
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}
	return eventRuleResponse(rule)
}

// EnableEventRule preserves the published v1 enable operation.
//
// Deprecated: Use SetEventRuleEnabled with enabled=true. Supported throughout v1.
func (rs *FlowServerImpl) EnableEventRule(ctx context.Context, req *pb.EnableEventRuleRequest) (*pb.EventRule, error) {
	return rs.SetEventRuleEnabled(ctx, &pb.SetEventRuleEnabledRequest{RuleId: req.GetRuleId(), Enabled: proto.Bool(true)})
}

// DisableEventRule preserves the published v1 disable operation.
//
// Deprecated: Use SetEventRuleEnabled with enabled=false. Supported throughout v1.
func (rs *FlowServerImpl) DisableEventRule(ctx context.Context, req *pb.DisableEventRuleRequest) (*pb.EventRule, error) {
	return rs.SetEventRuleEnabled(ctx, &pb.SetEventRuleEnabledRequest{RuleId: req.GetRuleId(), Enabled: proto.Bool(false)})
}

// DeleteEventRuleIfUnbound exposes conditional deletion under a distinct method
// so servers predating the guarantee cannot accept it as a cascading deletion.
func (rs *FlowServerImpl) DeleteEventRuleIfUnbound(ctx context.Context, req *pb.DeleteEventRuleRequest) (*emptypb.Empty, error) {
	return rs.DeleteEventRule(ctx, req)
}

func (rs *FlowServerImpl) DeleteEventRule(
	ctx context.Context,
	req *pb.DeleteEventRuleRequest,
) (*emptypb.Empty, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	id, err := requiredEventRuleUUID(req.GetRuleId(), "event rule ID")
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	err = manager.Delete(ctx, id)
	if errors.Is(err, eventrule.ErrBindingConflict) {
		return nil, status.Error(codes.AlreadyExists, "policy still has bindings")
	}
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}

	return &emptypb.Empty{}, nil
}

func (rs *FlowServerImpl) CreateEventRuleBinding(
	ctx context.Context,
	req *pb.CreateEventRuleBindingRequest,
) (*pb.EventRuleBinding, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	ruleID, err := requiredEventRuleUUID(req.GetRuleId(), "event rule ID")
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}

	scope, err := rs.resolveEventRuleScope(ctx, req.GetScope())
	if err != nil {
		return nil, err
	}

	binding, err := manager.Bind(ctx, ruleID, scope)
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}

	result, err := eventRuleBindingResponse(binding)
	if err == nil {
		rs.bindingRackID(ctx, result)
	}
	return result, err
}

func (rs *FlowServerImpl) GetEventRuleBinding(
	ctx context.Context,
	req *pb.GetEventRuleBindingRequest,
) (*pb.EventRuleBinding, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	eventType := eventrule.Type(req.GetEventType())
	if err := eventType.Validate(); err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	scope, err := rs.resolveEventRuleScope(ctx, req.GetScope())
	if err != nil {
		return nil, eventRuleStatusError(codes.InvalidArgument, err)
	}

	binding, err := manager.GetBindingForScope(ctx, eventType, scope)
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}
	if binding == nil {
		return nil, status.Error(codes.NotFound, "event rule binding was not found")
	}

	result, err := eventRuleBindingResponse(binding)
	if err == nil {
		rs.bindingRackID(ctx, result)
	}
	return result, err
}

// DeleteEventRuleBindingIfRevision fails closed on servers predating revision support.
func (rs *FlowServerImpl) DeleteEventRuleBindingIfRevision(ctx context.Context, req *pb.DeleteEventRuleBindingRequest) (*emptypb.Empty, error) {
	if req.GetExpectedRevision() <= 0 {
		return nil, status.Error(codes.InvalidArgument, "expected revision is required and must be positive")
	}
	return rs.DeleteEventRuleBinding(ctx, req)
}

func (rs *FlowServerImpl) DeleteEventRuleBinding(
	ctx context.Context,
	req *pb.DeleteEventRuleBindingRequest,
) (*emptypb.Empty, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	eventType := eventrule.Type(req.GetEventType())
	if err := eventType.Validate(); err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	var expectedRuleID uuid.UUID
	if req.GetExpectedRuleId() != nil {
		expectedRuleID, err = requiredEventRuleUUID(req.GetExpectedRuleId(), "expected policy ID")
		if err != nil {
			return nil, status.Error(codes.InvalidArgument, err.Error())
		}
	}
	if req.ExpectedRevision != nil && req.GetExpectedRevision() <= 0 {
		return nil, status.Error(codes.InvalidArgument, "expected revision must be positive")
	}
	scope, err := rs.resolveEventRuleScope(ctx, req.GetScope())
	if err != nil {
		return nil, eventRuleStatusError(codes.InvalidArgument, err)
	}

	err = manager.Unbind(ctx, eventType, scope, expectedRuleID, req.GetExpectedRevision())
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}

	return &emptypb.Empty{}, nil
}

// resolveEventRuleScope validates the public scope and resolves external Rack IDs.
// Canonical UUID scopes do not require an inventory lookup.
func (rs *FlowServerImpl) resolveEventRuleScope(
	ctx context.Context,
	scope *pb.EventRuleScope,
) (eventrule.Scope, error) {
	if scope == nil {
		return eventrule.Scope{}, status.Error(codes.InvalidArgument, "event rule scope is required")
	}

	canonical := &pb.EventRuleScope{Type: scope.GetType(), Id: scope.GetId()}
	switch scope.GetType() {
	case pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE:
		if scope.GetId() != nil || scope.RackExternalId != nil {
			return eventrule.Scope{}, status.Error(codes.InvalidArgument, "site scope must not include a rack identifier")
		}
	case pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK:
		if (scope.GetId() != nil) == (scope.RackExternalId != nil) {
			return eventrule.Scope{}, status.Error(codes.InvalidArgument, "rack scope requires exactly one of id or rack_external_id")
		}
		if scope.RackExternalId != nil {
			if scope.GetRackExternalId() == "" {
				return eventrule.Scope{}, status.Error(codes.InvalidArgument, "rack external ID is required")
			}
			err := flowvalidation.ValidateExternalID(scope.GetRackExternalId())
			if err != nil {
				return eventrule.Scope{}, status.Error(codes.InvalidArgument, err.Error())
			}
			if rs.inventoryManager == nil {
				return eventrule.Scope{}, status.Error(codes.FailedPrecondition, "inventory manager is not configured")
			}
			rack, err := rs.inventoryManager.GetRackByIdentifier(ctx, externalRackIdentifier(scope.GetRackExternalId()), false)
			if err != nil {
				return eventrule.Scope{}, eventRuleStatusError(codes.Internal, err)
			}
			canonical.Id = protobuf.UUIDTo(rack.Info.ID)
		}
	default:
		return eventrule.Scope{}, status.Errorf(codes.InvalidArgument, "unknown event rule scope type %q", scope.GetType())
	}

	resolved, err := protobuf.EventRuleScopeFrom(canonical)
	if err != nil {
		return eventrule.Scope{}, status.Error(codes.InvalidArgument, err.Error())
	}
	return resolved, nil
}

func (rs *FlowServerImpl) resolveEventHandlingResource(
	ctx context.Context,
	resourceType pb.EventResourceType,
	resourceID string,
) (eventrule.ResourceKind, uuid.UUID, error) {
	err := flowvalidation.ValidateExternalID(resourceID)
	if err != nil {
		return "", uuid.Nil, status.Error(codes.InvalidArgument, err.Error())
	}
	switch resourceType {
	case pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT:
		component, err := rs.resolveComponentIdentifier(ctx, resourceID)
		if err != nil {
			return "", uuid.Nil, err
		}
		return eventrule.ResourceKindComponent, component.Info.ID, nil
	case pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK:
		rack, err := rs.inventoryManager.GetRackByIdentifier(
			ctx,
			externalRackIdentifier(resourceID),
			false,
		)
		if err != nil {
			return "", uuid.Nil, eventRuleStatusError(codes.Internal, err)
		}
		return eventrule.ResourceKindRack, rack.Info.ID, nil
	default:
		return "", uuid.Nil, status.Error(
			codes.InvalidArgument,
			"resource_type must be COMPONENT or RACK",
		)
	}
}

func requiredEventRuleUUID(value *pb.UUID, name string) (uuid.UUID, error) {
	if value == nil || value.GetId() == "" {
		return uuid.Nil, fmt.Errorf("%s is required", name)
	}

	id, err := uuid.Parse(value.GetId())
	if err != nil || id == uuid.Nil {
		return uuid.Nil, fmt.Errorf("%s must be a valid non-zero UUID", name)
	}

	return id, nil
}

func eventRuleTargetFrom(
	req *pb.GetEffectiveEventRuleRequest,
) (eventrule.ResourceIdentity, error) {
	if req == nil {
		return eventrule.ResourceIdentity{}, fmt.Errorf("event rule target is required")
	}

	var kind eventrule.ResourceKind
	var value *pb.UUID
	var name string
	switch target := req.GetTarget().(type) {
	case *pb.GetEffectiveEventRuleRequest_RackId:
		kind = eventrule.ResourceKindRack
		value = target.RackId
		name = "rack ID"
	case *pb.GetEffectiveEventRuleRequest_ComponentId:
		kind = eventrule.ResourceKindComponent
		value = target.ComponentId
		name = "component ID"
	default:
		return eventrule.ResourceIdentity{}, fmt.Errorf("event rule target is required")
	}

	id, err := requiredEventRuleUUID(value, name)
	if err != nil {
		return eventrule.ResourceIdentity{}, err
	}

	return eventrule.ResourceIdentity{Kind: kind, ID: id}, nil
}

func eventRuleResponse(rule *eventrule.Rule) (*pb.EventRule, error) {
	converted, err := protobuf.EventRuleTo(rule)
	if err != nil {
		return nil, status.Error(codes.Internal, err.Error())
	}

	return converted, nil
}

func eventRuleBindingResponse(binding *eventrule.Binding) (*pb.EventRuleBinding, error) {
	converted, err := protobuf.EventRuleBindingTo(binding)
	if err != nil {
		return nil, status.Error(codes.Internal, err.Error())
	}

	return converted, nil
}

func eventRuleStatusError(defaultCode codes.Code, err error) error {
	if _, ok := status.FromError(err); ok {
		return err
	}
	var unsupported *eventrulecodec.UnsupportedVersionError
	if errors.As(err, &unsupported) {
		return status.Error(codes.FailedPrecondition, unsupported.Error()+"; use a compatible Flow version")
	}

	var conflict *eventrule.RuleNameConflictError
	if errors.As(err, &conflict) {
		detailed, detailErr := status.New(codes.AlreadyExists, conflict.Error()).WithDetails(&errdetails.ResourceInfo{
			ResourceType: "event_rule", ResourceName: conflict.ID.String(),
			Description: "A persisted event policy already uses this name",
		})
		if detailErr != nil {
			return status.Error(codes.Internal, "failed to encode event rule name conflict")
		}
		return detailed.Err()
	}
	code := defaultCode
	switch {
	case errors.Is(err, eventrule.ErrInvalidRuleInput):
		code = codes.InvalidArgument
	case errors.Is(err, eventrule.ErrRuleNameConflict):
		code = codes.AlreadyExists
	case errors.Is(err, eventrule.ErrRuleTargetNotFound):
		code = codes.NotFound
	case errors.Is(err, eventrule.ErrRuleNotFound),
		errors.Is(err, eventrule.ErrBindingNotFound):
		code = codes.NotFound
	case errors.Is(err, eventrule.ErrBindingRuleMismatch), errors.Is(err, eventrule.ErrBindingRevisionMismatch):
		code = codes.AlreadyExists
	case errors.Is(err, eventrule.ErrBuiltInRuleImmutable),
		errors.Is(err, eventrule.ErrBindingConflict):
		code = codes.FailedPrecondition
	}

	return status.Error(code, err.Error())
}

// PutEventRuleBinding atomically selects an existing policy for a scope.
func (rs *FlowServerImpl) PutEventRuleBinding(ctx context.Context, req *pb.PutEventRuleBindingRequest) (*pb.PutEventRuleBindingResponse, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}
	id, err := requiredEventRuleUUID(req.GetRuleId(), "policy ID")
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	if req.ExpectedRevision != nil && req.GetExpectedRevision() <= 0 {
		return nil, status.Error(codes.InvalidArgument, "expected revision must be positive")
	}
	scope, err := rs.resolveEventRuleScope(ctx, req.GetScope())
	if err != nil {
		return nil, err
	}
	binding, err := manager.PutBinding(ctx, eventrule.Type(req.GetEventType()), id, scope, req.GetExpectedRevision())
	if errors.Is(err, eventrule.ErrRuleNotFound) {
		return nil, status.Error(codes.InvalidArgument, "policy specified in body does not exist")
	}
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}
	result, err := eventRuleBindingResponse(binding.Binding)
	if err == nil {
		rs.bindingRackID(ctx, result)
	}
	if err != nil {
		return nil, err
	}
	return &pb.PutEventRuleBindingResponse{Binding: result, Created: binding.Created}, nil
}

func (rs *FlowServerImpl) bindingRackID(ctx context.Context, binding *pb.EventRuleBinding) {
	if binding.GetScope().GetType() != pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK || rs.inventoryManager == nil {
		return
	}
	id, err := uuid.Parse(binding.GetScope().GetId().GetId())
	if err != nil {
		return
	}
	rack, err := rs.inventoryManager.GetRackByIdentifier(ctx, identifier.Identifier{ID: id}, false)
	// Keep the canonical scope UUID if inventory has disappeared.
	if err == nil && rack != nil && rack.ExternalID != "" {
		binding.RackExternalId = &rack.ExternalID
	}
}

// ListEventRuleBindings lists explicit references without resolving fallback policies.
func (rs *FlowServerImpl) ListEventRuleBindings(ctx context.Context, req *pb.ListEventRuleBindingsRequest) (*pb.ListEventRuleBindingsResponse, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}
	page := protobuf.PaginationFrom(req.GetPagination())
	err = page.Validate()
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	query := eventrule.BindingListRequest{Offset: page.Offset, Limit: page.Limit}
	if req.GetRuleId() != nil {
		query.RuleID, err = requiredEventRuleUUID(req.GetRuleId(), "policy ID")
		if err != nil {
			return nil, status.Error(codes.InvalidArgument, err.Error())
		}
	}
	if req.EventType != nil {
		if req.GetEventType() == "" {
			return nil, status.Error(codes.InvalidArgument, "event_type must not be empty")
		}
		query.EventType = eventrule.Type(req.GetEventType())
		err = manager.ValidateEventType(query.EventType)
		if err != nil {
			return nil, eventRuleStatusError(codes.InvalidArgument, err)
		}
	}
	switch req.GetScopeType() {
	case pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_UNSPECIFIED:
	case pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_SITE:
		query.ScopeType = eventrule.ScopeTypeSite
	case pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK:
		query.ScopeType = eventrule.ScopeTypeRack
	default:
		return nil, status.Error(codes.InvalidArgument, "unknown binding scope type")
	}
	if req.RackId != nil {
		if req.GetRackId() == "" || query.ScopeType == eventrule.ScopeTypeSite {
			return nil, status.Error(codes.InvalidArgument, "rack_id requires a nonempty Rack selector")
		}
		requestedScope := &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: req.RackId}
		scope, resolveErr := rs.resolveEventRuleScope(ctx, requestedScope)
		if status.Code(resolveErr) == codes.NotFound {
			return &pb.ListEventRuleBindingsResponse{Bindings: []*pb.EventRuleBinding{}}, nil
		}
		if resolveErr != nil {
			return nil, resolveErr
		}
		query.RackID = scope.ID
	}
	err = query.Validate()
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	rows, total, err := manager.ListBindings(ctx, query)
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}
	result := &pb.ListEventRuleBindingsResponse{Total: int64(total), Bindings: make([]*pb.EventRuleBinding, 0, len(rows))}
	rackIDs := make([]uuid.UUID, 0, len(rows))
	for i := range rows {
		binding, err := eventRuleBindingResponse(&rows[i])
		if err != nil {
			return nil, err
		}
		result.Bindings = append(result.Bindings, binding)
		if rows[i].Scope.Type == eventrule.ScopeTypeRack {
			rackIDs = append(rackIDs, rows[i].Scope.ID)
		}
	}
	if len(rackIDs) > 0 && rs.inventoryManager != nil {
		externalIDs, lookupErr := rs.inventoryManager.GetRackExternalIDs(ctx, rackIDs)
		// Public IDs are optional enrichment; preserve the canonical page if
		// inventory is unavailable, just as single-binding responses do.
		if lookupErr == nil {
			for i := range rows {
				externalID := externalIDs[rows[i].Scope.ID]
				if rows[i].Scope.Type == eventrule.ScopeTypeRack && externalID != "" {
					result.Bindings[i].RackExternalId = proto.String(externalID)
				}
			}
		}
	}
	return result, nil
}

const maxEventHandlingLimit = 100

func (rs *FlowServerImpl) eventHandlingQuery(ctx context.Context, filter *pb.EventHandlingFilter, page *pb.Pagination) (eventrule.HandlingQuery, error) {
	pagination := protobuf.PaginationFrom(page)
	err := pagination.Validate()
	if err != nil || pagination.Limit > maxEventHandlingLimit {
		return eventrule.HandlingQuery{}, status.Error(codes.InvalidArgument, "invalid pagination")
	}
	query := eventrule.HandlingQuery{Offset: pagination.Offset, Limit: pagination.Limit}
	if filter.GetEventType() != "" {
		err = rs.eventRuleManager.ValidateEventType(eventrule.Type(filter.GetEventType()))
		if err != nil {
			return query, eventRuleStatusError(codes.InvalidArgument, err)
		}
		query.EventType = eventrule.Type(filter.GetEventType())
	} else if filter != nil && filter.EventType != nil {
		return query, status.Error(codes.InvalidArgument, "event_type must not be empty")
	}
	if filter.GetPolicyId() != nil {
		query.PolicyID, err = requiredEventRuleUUID(filter.GetPolicyId(), "policy ID")
		if err != nil {
			return query, status.Error(codes.InvalidArgument, err.Error())
		}
	}
	if filter.GetRackId() != "" {
		requestedScope := &pb.EventRuleScope{Type: pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK, RackExternalId: filter.RackId}
		scope, resolveErr := rs.resolveEventRuleScope(ctx, requestedScope)
		if resolveErr != nil {
			return query, resolveErr
		}
		query.RackID = scope.ID
	} else if filter != nil && filter.RackId != nil {
		return query, status.Error(codes.InvalidArgument, "rack_id must not be empty")
	}
	if filter != nil && filter.ResourceId != nil && filter.GetResourceId() == "" {
		return query, status.Error(codes.InvalidArgument, "resource_id must not be empty")
	}
	if filter.GetResourceId() != "" || filter.GetResourceType() != pb.EventResourceType_EVENT_RESOURCE_TYPE_UNSPECIFIED {
		if filter.GetResourceId() == "" {
			return query, status.Error(codes.InvalidArgument, "source ID is required with source type")
		}
		query.ResourceType, query.ResourceID, err = rs.resolveEventHandlingResource(ctx, filter.GetResourceType(), filter.GetResourceId())
		if err != nil {
			return query, err
		}
	}
	return query, nil
}

// ListEventHandlings returns aggregate results across matching captured events.
func (rs *FlowServerImpl) ListEventHandlings(ctx context.Context, req *pb.ListEventHandlingsRequest) (*pb.ListEventHandlingsResponse, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}
	query, err := rs.eventHandlingQuery(ctx, req.GetFilter(), req.GetPagination())
	if err != nil {
		return nil, err
	}
	rows, total, err := manager.ListEventHandlings(ctx, query)
	if err != nil {
		return nil, eventRuleStatusError(codes.Internal, err)
	}
	result := &pb.ListEventHandlingsResponse{TotalCount: int32(total), Handlings: make([]*pb.EventHandling, 0, len(rows))}
	for _, row := range rows {
		value, err := protobuf.EventHandlingTo(row)
		if err != nil {
			return nil, status.Error(codes.Internal, "Failed to render event handling")
		}
		result.Handlings = append(result.Handlings, value)
	}
	return result, nil
}
