// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package eventrule

import (
	"fmt"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
	"github.com/google/uuid"
)

// RuleOrigin identifies whether a rule is persisted or defined by code.
type RuleOrigin string

const (
	RuleOriginPersisted RuleOrigin = "persisted"
	RuleOriginBuiltIn   RuleOrigin = "built_in"
)

// Validate checks that the rule origin is supported.
func (o RuleOrigin) Validate() error {
	switch o {
	case RuleOriginPersisted, RuleOriginBuiltIn:
		return nil
	default:
		return fmt.Errorf("unknown rule origin %q", o)
	}
}

// Policy defines how a selected event rule responds to an event. EventType
// remains on the owning rule because it controls selection.
type Policy struct {
	Actions []Action
}

// Clone returns an independent copy of the policy and its mutable data.
func (p Policy) Clone() Policy {
	cloned := p
	cloned.Actions = CloneActions(p.Actions)

	return cloned
}

// Validate checks each present action and action-name uniqueness. An empty
// policy is structurally valid; owning types decide whether they require an
// action.
func (p Policy) Validate() error {
	return ValidateActions(p.Actions)
}

// Rule is the in-memory domain type for a persisted or built-in event policy.
type Rule struct {
	ID          uuid.UUID
	Origin      RuleOrigin
	Name        string
	Description string
	Enabled     bool
	EventType   Type
	Policy
	CreatedAt time.Time
	UpdatedAt time.Time
}

// RuleMetadata contains the descriptive fields supplied when creating a rule.
type RuleMetadata struct {
	Name        string
	Description string
}

// RuleUpdate contains only mutable rule fields. Nil fields remain unchanged;
// an explicit empty description clears it. Both fields may be updated together.
type RuleUpdate struct {
	Description *string
	Enabled     *bool
}

// Validate requires an update and validates only the supplied text.
func (u RuleUpdate) Validate() error {
	if u.Description == nil && u.Enabled == nil {
		return fmt.Errorf("at least one mutable field is required")
	}
	if u.Description != nil {
		err := flowvalidation.ValidateText(*u.Description)
		if err != nil {
			return fmt.Errorf("event rule description: %w", err)
		}
		return validateOptionalString("event rule description", *u.Description)
	}
	return nil
}

// RuleCreate contains the caller-provided fields for a persisted rule.
type RuleCreate struct {
	Enabled   bool
	Metadata  RuleMetadata
	EventType Type
	Policy    Policy
}

// Validate checks new policy definitions. Stored rules use Rule.Validate so
// legacy firmware windows remain readable and mutable fields can still change.
func (c RuleCreate) Validate() error {
	err := flowvalidation.ValidateText(c.Metadata.Description)
	if err != nil {
		return fmt.Errorf("event rule description: %w", err)
	}
	if err := c.Metadata.Validate(); err != nil {
		return err
	}

	if err := c.EventType.Validate(); err != nil {
		return err
	}
	if len(c.Policy.Actions) == 0 {
		return fmt.Errorf("actions are required")
	}

	err = c.Policy.Validate()
	if err != nil {
		return err
	}
	// Enforce complete windows only for new definitions, not when decoding
	// existing policies or capturing their actions in handling snapshots.
	for i, action := range c.Policy.Actions {
		submit, ok := action.Spec.(*SubmitTask)
		if !ok {
			continue
		}
		firmware, ok := submit.Operation.(*operations.FirmwareControlTaskInfo)
		if !ok {
			continue
		}
		var start, end *time.Time
		if firmware.StartTime != 0 {
			start = new(time.Unix(firmware.StartTime, 0))
		}
		if firmware.EndTime != 0 {
			end = new(time.Unix(firmware.EndTime, 0))
		}
		err = flowvalidation.ValidateUnixSecondTimeWindow(start, end)
		if err != nil {
			return fmt.Errorf("actions[%d] firmware control: %w", i, err)
		}
	}
	return nil
}

// Validate checks rule metadata.
func (m RuleMetadata) Validate() error {
	err := flowvalidation.ValidateEventRuleName(m.Name)
	if err != nil {
		return err
	}
	return validateOptionalString("event rule description", m.Description)
}

// Clone returns an independent copy of the rule and its mutable policy data.
func (r Rule) Clone() Rule {
	cloned := r
	cloned.Policy = r.Policy.Clone()
	return cloned
}

// Validate checks rule metadata and policy.
func (r *Rule) Validate() error {
	if r == nil {
		return fmt.Errorf("event rule is nil")
	}
	if r.ID == uuid.Nil {
		return fmt.Errorf("event rule id is required")
	}
	if err := r.Origin.Validate(); err != nil {
		return err
	}
	if r.Origin == RuleOriginBuiltIn && !r.Enabled {
		return fmt.Errorf("built-in event rule must be enabled")
	}
	if err := (RuleMetadata{Name: r.Name, Description: r.Description}).Validate(); err != nil {
		return err
	}
	if err := r.EventType.Validate(); err != nil {
		return err
	}
	if len(r.Actions) == 0 {
		return fmt.Errorf("actions are required")
	}
	return r.Policy.Validate()
}

// ScopeType identifies an event-rule binding scope.
type ScopeType string

const (
	ScopeTypeSite ScopeType = "site"
	ScopeTypeRack ScopeType = "rack"
)

// Scope identifies either the site-wide scope or one rack.
type Scope struct {
	Type ScopeType
	ID   uuid.UUID
}

// HasID reports whether the scope carries a resource identifier.
func (s Scope) HasID() bool {
	return s.ID != uuid.Nil
}

// Validate checks the scope type and identifier contract.
func (s Scope) Validate() error {
	switch s.Type {
	case ScopeTypeSite:
		if s.HasID() {
			return fmt.Errorf("site scope must not have an id")
		}
	case ScopeTypeRack:
		if !s.HasID() {
			return fmt.Errorf("rack scope requires an id")
		}
	default:
		return fmt.Errorf("unknown event rule scope type %q", s.Type)
	}

	return nil
}

// Binding associates a persisted rule with an event-rule scope.
type Binding struct {
	Revision  int64
	ID        uuid.UUID
	RuleID    uuid.UUID
	EventType Type
	Scope     Scope
}

// BindingListRequest filters explicit assignments before deterministic pagination.
// Empty selectors impose no constraint; disabled policies' bindings are included.
// Offset and Limit use the same bounds as RuleListRequest.
type BindingListRequest struct {
	EventType Type
	RuleID    uuid.UUID
	ScopeType ScopeType
	RackID    uuid.UUID
	Offset    int
	Limit     int
}

// Validate checks scope selectors and pagination bounds.
func (q BindingListRequest) Validate() error {
	if q.EventType != "" {
		err := q.EventType.Validate()
		if err != nil {
			return err
		}
	}
	switch q.ScopeType {
	case "", ScopeTypeSite, ScopeTypeRack:
	default:
		return fmt.Errorf("unknown binding scope type %q", q.ScopeType)
	}
	if q.ScopeType == ScopeTypeSite && q.RackID != uuid.Nil {
		return fmt.Errorf("rack ID cannot be combined with Site scope")
	}
	return (RuleListRequest{Offset: q.Offset, Limit: q.Limit}).Validate()
}

// Validate checks binding identity, event type, and scope.
func (b Binding) Validate() error {
	if b.ID == uuid.Nil {
		return fmt.Errorf("event rule binding id is required")
	}

	if b.RuleID == uuid.Nil {
		return fmt.Errorf("event rule binding rule id is required")
	}

	if err := b.EventType.Validate(); err != nil {
		return fmt.Errorf("event rule binding event type: %w", err)
	}

	return b.Scope.Validate()
}
