// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package service

import (
	"context"
	"errors"
	"fmt"

	"github.com/google/uuid"
	"github.com/rs/zerolog/log"
	"google.golang.org/genproto/googleapis/rpc/errdetails"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/types/known/emptypb"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/converter/protobuf"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	eventrulecodec "github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/codec"
	pb "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/proto/v1"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
)

type eventRuleManager interface {
	ReplaceBinding(context.Context, eventrule.Type, uuid.UUID, eventrule.Scope, int64) (*eventrule.Binding, error)
	ListBindings(context.Context, eventrule.BindingListRequest) ([]eventrule.Binding, int, error)
	ValidateEventType(eventrule.Type) error
	ListEventHandlings(context.Context, eventrule.HandlingQuery) ([]eventrule.Handling, int, error)
	Create(context.Context, eventrule.RuleCreate) (*eventrule.Rule, error)
	Update(context.Context, uuid.UUID, eventrule.RuleUpdate) (*eventrule.Rule, error)
	GetByID(context.Context, uuid.UUID) (*eventrule.Rule, error)
	GetEffective(context.Context, eventrule.Type, eventrule.ResourceIdentity) (*eventrule.Rule, error)
	List(context.Context, eventrule.RuleListRequest) (eventrule.RuleListPage, error)
	Delete(context.Context, uuid.UUID) error
	Bind(context.Context, uuid.UUID, eventrule.Scope, *eventrule.Type) (*eventrule.Binding, error)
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

// CreateEventRule validates and atomically creates a policy with its initial state.
// Omitting enabled creates a disabled policy. Resource-kind conditions are supported.
func (rs *FlowServerImpl) CreateEventRule(ctx context.Context, req *pb.CreateEventRuleRequest) (*pb.EventRule, error) {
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
		return nil, eventRuleStatusError(err)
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
		return nil, eventRuleStatusError(err)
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
	err = eventType.Validate()
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}

	target, err := rs.resolveEventRuleTarget(ctx, req)
	if err != nil {
		return nil, err
	}

	rule, err := manager.GetEffective(ctx, eventType, target)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}

	if rule == nil {
		return nil, status.Error(codes.NotFound, "effective event rule was not found")
	}

	return eventRuleResponse(rule)
}

// ListEventRules enforces every supported policy filter before pagination.
func (rs *FlowServerImpl) ListEventRules(
	ctx context.Context,
	req *pb.ListEventRulesRequest,
) (*pb.ListEventRulesResponse, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	request, err := protobuf.EventRuleListRequestFrom(req)
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}

	page, err := manager.List(ctx, request)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}

	converted := make([]*pb.EventRule, len(page.Rules))
	for i, rule := range page.Rules {
		converted[i], err = protobuf.EventRuleTo(rule)
		if err != nil {
			return nil, eventRuleStatusError(err)
		}
	}

	return &pb.ListEventRulesResponse{
		Rules: converted,
		Total: int64(page.Total),
	}, nil
}

// UpdateEventRule changes the description without changing the rule definition.
// Legacy metadata may include the unchanged name; renames and action edits are rejected.
func (rs *FlowServerImpl) UpdateEventRule(ctx context.Context, req *pb.UpdateEventRuleRequest) (*pb.EventRule, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}
	id, err := requiredEventRuleUUID(req.GetRuleId(), "event rule ID")
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	var update eventrule.RuleUpdate
	switch value := req.GetUpdate().(type) {
	case *pb.UpdateEventRuleRequest_Metadata:
		if value.Metadata == nil {
			return nil, status.Error(codes.InvalidArgument, "event rule metadata update is required")
		}
		update.Description = new(value.Metadata.GetDescription())
		err = update.Validate()
		if err != nil {
			return nil, status.Error(codes.InvalidArgument, err.Error())
		}
		if value.Metadata.GetName() != "" {
			rule, err := manager.GetByID(ctx, id)
			if err != nil {
				return nil, eventRuleStatusError(err)
			}
			if rule.Name != value.Metadata.GetName() {
				return nil, status.Error(codes.InvalidArgument, "event rule name is immutable")
			}
		}
	case *pb.UpdateEventRuleRequest_Actions:
		return nil, status.Error(codes.InvalidArgument, "event rule actions are immutable; create a replacement policy")
	default:
		return nil, status.Error(codes.InvalidArgument, "event rule description update is required")
	}
	rule, err := manager.Update(ctx, id, update)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}
	return eventRuleResponse(rule)
}

// EnableEventRule enables a persisted rule after runtime validation.
func (rs *FlowServerImpl) EnableEventRule(ctx context.Context, req *pb.EnableEventRuleRequest) (*pb.EventRule, error) {
	return rs.setEventRuleEnabled(ctx, req.GetRuleId(), true)
}

// DisableEventRule disables selection without changing bindings or existing work.
func (rs *FlowServerImpl) DisableEventRule(ctx context.Context, req *pb.DisableEventRuleRequest) (*pb.EventRule, error) {
	return rs.setEventRuleEnabled(ctx, req.GetRuleId(), false)
}

func (rs *FlowServerImpl) setEventRuleEnabled(ctx context.Context, ruleID *pb.UUID, enabled bool) (*pb.EventRule, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}
	id, err := requiredEventRuleUUID(ruleID, "event rule ID")
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	rule, err := manager.Update(ctx, id, eventrule.RuleUpdate{Enabled: &enabled})
	if err != nil {
		return nil, eventRuleStatusError(err)
	}
	return eventRuleResponse(rule)
}

// DeleteEventRule removes an unbound policy and rejects all remaining bindings.
func (rs *FlowServerImpl) DeleteEventRule(ctx context.Context, req *pb.DeleteEventRuleRequest) (*emptypb.Empty, error) {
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
		return nil, eventRuleStatusError(err)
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

	var expectedEventType *eventrule.Type
	if req.EventType != nil {
		value := eventrule.Type(req.GetEventType())
		err = manager.ValidateEventType(value)
		if err != nil {
			return nil, eventRuleStatusError(err)
		}
		expectedEventType = &value
	}

	scope, err := rs.resolveEventRuleScope(ctx, req.GetScope())
	if err != nil {
		return nil, err
	}

	rackExternalID, err := rs.bindingRackID(ctx, scope, req.GetScope())
	if err != nil {
		return nil, err
	}

	binding, err := manager.Bind(ctx, ruleID, scope, expectedEventType)
	if errors.Is(err, eventrule.ErrRuleNotFound) {
		return nil, status.Error(codes.InvalidArgument, "policy specified in body does not exist")
	}
	if errors.Is(err, eventrule.ErrBindingConflict) {
		return nil, status.Error(codes.AlreadyExists, err.Error())
	}
	if err != nil {
		return nil, eventRuleStatusError(err)
	}

	return eventRuleBindingResponse(binding, rackExternalID)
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
	err = manager.ValidateEventType(eventType)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}
	scope, err := rs.resolveEventRuleScope(ctx, req.GetScope())
	if err != nil {
		return nil, eventRuleStatusError(err)
	}

	rackExternalID, err := rs.bindingRackID(ctx, scope, req.GetScope())
	if err != nil {
		return nil, err
	}

	binding, err := manager.GetBindingForScope(ctx, eventType, scope)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}
	if binding == nil {
		return nil, status.Error(codes.NotFound, "event rule binding was not found")
	}

	return eventRuleBindingResponse(binding, rackExternalID)
}

// DeleteEventRuleBinding deletes only the binding revision observed by the caller.
func (rs *FlowServerImpl) DeleteEventRuleBinding(
	ctx context.Context,
	req *pb.DeleteEventRuleBindingRequest,
) (*emptypb.Empty, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}

	eventType := eventrule.Type(req.GetEventType())
	err = manager.ValidateEventType(eventType)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}
	var expectedRuleID uuid.UUID
	if req.GetExpectedRuleId() != nil {
		expectedRuleID, err = requiredEventRuleUUID(req.GetExpectedRuleId(), "expected policy ID")
		if err != nil {
			return nil, status.Error(codes.InvalidArgument, err.Error())
		}
	}
	if req.GetExpectedRevision() <= 0 {
		return nil, status.Error(codes.InvalidArgument, "expected revision is required and must be positive")
	}
	scope, err := rs.resolveEventRuleScope(ctx, req.GetScope())
	if err != nil {
		return nil, eventRuleStatusError(err)
	}

	err = manager.Unbind(ctx, eventType, scope, expectedRuleID, req.GetExpectedRevision())
	if err != nil {
		return nil, eventRuleStatusError(err)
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
			id, err := rs.inventoryManager.ResolveRackID(ctx, externalRackIdentifier(scope.GetRackExternalId()))
			if err != nil {
				return eventrule.Scope{}, eventRuleStatusError(err)
			}
			canonical.Id = protobuf.UUIDTo(id)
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
	switch resourceType {
	case pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT:
		component, err := rs.resolveComponentIdentifier(ctx, resourceID)
		if err != nil {
			return "", uuid.Nil, eventRuleStatusError(err)
		}
		return eventrule.ResourceKindComponent, component.Info.ID, nil
	case pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK:
		id, err := rs.inventoryManager.ResolveRackID(
			ctx,
			externalRackIdentifier(resourceID),
		)
		if err != nil {
			return "", uuid.Nil, eventRuleStatusError(err)
		}
		return eventrule.ResourceKindRack, id, nil
	default:
		return "", uuid.Nil, status.Error(
			codes.InvalidArgument,
			"source type must be COMPONENT or RACK",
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

// resolveEventRuleTarget accepts canonical identities or resolves an external Rack ID.
func (rs *FlowServerImpl) resolveEventRuleTarget(
	ctx context.Context,
	req *pb.GetEffectiveEventRuleRequest,
) (eventrule.ResourceIdentity, error) {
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
	case *pb.GetEffectiveEventRuleRequest_RackExternalId:
		scope, err := rs.resolveEventRuleScope(ctx, &pb.EventRuleScope{
			Type:           pb.EventRuleScopeType_EVENT_RULE_SCOPE_TYPE_RACK,
			RackExternalId: proto.String(target.RackExternalId),
		})
		if err != nil {
			return eventrule.ResourceIdentity{}, err
		}
		return eventrule.ResourceIdentity{Kind: eventrule.ResourceKindRack, ID: scope.ID}, nil
	default:
		return eventrule.ResourceIdentity{}, status.Error(codes.InvalidArgument, "event rule target is required")
	}

	id, err := requiredEventRuleUUID(value, name)
	if err != nil {
		return eventrule.ResourceIdentity{}, status.Error(codes.InvalidArgument, err.Error())
	}

	return eventrule.ResourceIdentity{Kind: kind, ID: id}, nil
}

func eventRuleResponse(rule *eventrule.Rule) (*pb.EventRule, error) {
	converted, err := protobuf.EventRuleTo(rule)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}

	return converted, nil
}

func eventRuleBindingResponse(binding *eventrule.Binding, rackExternalID *string) (*pb.EventRuleBinding, error) {
	converted, err := protobuf.EventRuleBindingTo(binding)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}

	converted.RackExternalId = rackExternalID
	return converted, nil
}

// eventRuleStatusError preserves public domain errors and keeps unexpected
// storage and inventory diagnostics in server logs, including prebuilt statuses.
func eventRuleStatusError(err error) error {
	rpcStatus, ok := status.FromError(err)
	if ok {
		if rpcStatus.Code() != codes.Internal && rpcStatus.Code() != codes.Unknown {
			// Managers can classify an inventory NotFound as an invalid reference.
			if errors.Is(err, eventrule.ErrInvalidRuleInput) {
				return status.Error(codes.InvalidArgument, err.Error())
			}
			return err
		}

		// Existing statuses can already contain private messages and details.
		// Log the original error and return a new status without those details.
		log.Error().Err(err).Msg("event rule request failed")
		return status.Error(codes.Internal, "Failed to process event rule request")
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
			log.Error().Err(fmt.Errorf("encode event rule name conflict: %w", detailErr)).Msg("event rule request failed")
			return status.Error(codes.Internal, "Failed to process event rule request")
		}
		return detailed.Err()
	}

	switch {
	case errors.Is(err, eventrule.ErrInvalidRuleInput):
		return status.Error(codes.InvalidArgument, err.Error())
	case errors.Is(err, eventrule.ErrRuleNameConflict):
		// The wrapped cause may contain SQL diagnostics; return only the public message.
		return status.Error(codes.AlreadyExists, eventrule.ErrRuleNameConflict.Error())
	case errors.Is(err, eventrule.ErrRuleTargetNotFound):
		return status.Error(codes.NotFound, err.Error())
	case errors.Is(err, eventrule.ErrRuleNotFound),
		errors.Is(err, eventrule.ErrBindingNotFound):
		return status.Error(codes.NotFound, err.Error())
	case errors.Is(err, eventrule.ErrBindingRuleMismatch), errors.Is(err, eventrule.ErrBindingRevisionMismatch):
		return status.Error(codes.AlreadyExists, err.Error())
	case errors.Is(err, eventrule.ErrBuiltInRuleImmutable),
		errors.Is(err, eventrule.ErrBindingConflict):
		return status.Error(codes.FailedPrecondition, err.Error())
	default:
		// Unrecognized raw errors would otherwise expose diagnostics as Unknown.
		log.Error().Err(err).Msg("event rule request failed")
		return status.Error(codes.Internal, "Failed to process event rule request")
	}
}

// ReplaceEventRuleBinding replaces an assignment at the revision observed by the caller.
func (rs *FlowServerImpl) ReplaceEventRuleBinding(ctx context.Context, req *pb.ReplaceEventRuleBindingRequest) (*pb.EventRuleBinding, error) {
	manager, err := rs.requireEventRuleManager()
	if err != nil {
		return nil, err
	}
	id, err := requiredEventRuleUUID(req.GetRuleId(), "policy ID")
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, err.Error())
	}
	if req.GetExpectedRevision() <= 0 {
		return nil, status.Error(codes.InvalidArgument, "expected revision is required and must be positive")
	}
	eventType := eventrule.Type(req.GetEventType())
	err = manager.ValidateEventType(eventType)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}
	scope, err := rs.resolveEventRuleScope(ctx, req.GetScope())
	if err != nil {
		return nil, err
	}
	rackExternalID, err := rs.bindingRackID(ctx, scope, req.GetScope())
	if err != nil {
		return nil, err
	}

	binding, err := manager.ReplaceBinding(ctx, eventType, id, scope, req.GetExpectedRevision())
	if errors.Is(err, eventrule.ErrRuleNotFound) {
		return nil, status.Error(codes.InvalidArgument, "policy specified in body does not exist")
	}
	if err != nil {
		return nil, eventRuleStatusError(err)
	}
	return eventRuleBindingResponse(binding, rackExternalID)
}

// bindingRackID obtains response identity from an already resolved scope.
// Call it before binding mutations so inventory cannot delay returning a
// committed binding and its revision.
func (rs *FlowServerImpl) bindingRackID(ctx context.Context, scope eventrule.Scope, requested *pb.EventRuleScope) (*string, error) {
	if scope.Type != eventrule.ScopeTypeRack {
		return nil, nil
	}
	if requested.RackExternalId != nil {
		return proto.String(requested.GetRackExternalId()), nil
	}
	if rs.inventoryManager == nil {
		return nil, nil
	}
	// Read identity without loading Rack status or NVL-domain information.
	externalIDs, err := rs.inventoryManager.GetRackExternalIDs(ctx, []uuid.UUID{scope.ID})
	if err != nil {
		return nil, eventRuleStatusError(err)
	}
	if externalIDs[scope.ID] == "" {
		return nil, nil
	}
	return proto.String(externalIDs[scope.ID]), nil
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
			return nil, eventRuleStatusError(err)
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
		return nil, eventRuleStatusError(err)
	}
	rackIDs := make([]uuid.UUID, 0, len(rows))
	for i := range rows {
		if rows[i].Scope.Type == eventrule.ScopeTypeRack {
			rackIDs = append(rackIDs, rows[i].Scope.ID)
		}
	}
	var externalIDs map[uuid.UUID]string
	if len(rackIDs) > 0 && rs.inventoryManager != nil {
		externalIDs, err = rs.inventoryManager.GetRackExternalIDs(ctx, rackIDs)
		if err != nil {
			return nil, eventRuleStatusError(err)
		}
	}
	result := &pb.ListEventRuleBindingsResponse{Total: int64(total), Bindings: make([]*pb.EventRuleBinding, 0, len(rows))}
	for i := range rows {
		var rackExternalID *string
		externalID := externalIDs[rows[i].Scope.ID]
		if rows[i].Scope.Type == eventrule.ScopeTypeRack && externalID != "" {
			rackExternalID = proto.String(externalID)
		}
		binding, err := eventRuleBindingResponse(&rows[i], rackExternalID)
		if err != nil {
			return nil, err
		}
		result.Bindings = append(result.Bindings, binding)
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
	if filter == nil {
		return query, nil
	}

	if filter.EventType != nil {
		err = rs.eventRuleManager.ValidateEventType(eventrule.Type(filter.GetEventType()))
		if err != nil {
			return eventrule.HandlingQuery{}, status.Error(codes.InvalidArgument, err.Error())
		}

		query.EventType = eventrule.Type(filter.GetEventType())
	}

	if filter.GetPolicyId() != nil {
		query.PolicyID, err = requiredEventRuleUUID(filter.GetPolicyId(), "policy ID")
		if err != nil {
			return eventrule.HandlingQuery{}, status.Error(codes.InvalidArgument, err.Error())
		}
	}

	// Validate selectors before inventory lookups can mask invalid input.
	rackExternalID := filter.GetRackId()
	if filter.RackId != nil {
		err = flowvalidation.ValidateExternalID(rackExternalID)
		if err != nil {
			return eventrule.HandlingQuery{}, status.Error(codes.InvalidArgument, err.Error())
		}
	}

	source := filter.GetSource()
	if source != nil {
		switch source.GetType() {
		case pb.EventResourceType_EVENT_RESOURCE_TYPE_COMPONENT, pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK:
			err = flowvalidation.ValidateExternalID(source.GetId())
			if err != nil {
				return eventrule.HandlingQuery{}, status.Error(codes.InvalidArgument, err.Error())
			}
		default:
			return eventrule.HandlingQuery{}, status.Error(codes.InvalidArgument, "source type must be COMPONENT or RACK")
		}
	}

	if rackExternalID != "" {
		query.RackID, err = rs.inventoryManager.ResolveRackID(ctx, externalRackIdentifier(rackExternalID))
		if err != nil {
			return eventrule.HandlingQuery{}, eventRuleStatusError(err)
		}
	}

	if source != nil {
		if source.GetType() == pb.EventResourceType_EVENT_RESOURCE_TYPE_RACK && source.GetId() == rackExternalID {
			// Resolve identical Rack selectors once so inventory changes cannot
			// give the same public ID conflicting UUIDs within one query.
			query.ResourceType, query.ResourceID = eventrule.ResourceKindRack, query.RackID
		} else {
			query.ResourceType, query.ResourceID, err = rs.resolveEventHandlingResource(ctx, source.GetType(), source.GetId())
			if err != nil {
				return eventrule.HandlingQuery{}, err
			}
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
		return nil, eventRuleStatusError(err)
	}
	rows, total, err := manager.ListEventHandlings(ctx, query)
	if err != nil {
		return nil, eventRuleStatusError(err)
	}
	result := &pb.ListEventHandlingsResponse{TotalCount: int64(total), Handlings: make([]*pb.EventHandling, 0, len(rows))}
	for _, row := range rows {
		value, err := protobuf.EventHandlingTo(row)
		if err != nil {
			return nil, eventRuleStatusError(fmt.Errorf("convert event handling %s: %w", row.ID, err))
		}
		result.Handlings = append(result.Handlings, value)
	}
	return result, nil
}
