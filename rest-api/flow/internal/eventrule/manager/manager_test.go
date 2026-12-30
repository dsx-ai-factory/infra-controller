// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package manager

import (
	"context"
	"fmt"
	"strings"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	eventexecutor "github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/executor"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/leakage"
	eventscheduler "github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/scheduler"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/store/memory"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/task/operations"
	identifier "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/Identifier"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/deviceinfo"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/common/devicetypes"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/component"
	"github.com/NVIDIA/infra-controller/rest-api/flow/pkg/inventoryobjects/rack"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
)

func TestNewArrangesBuiltInRules(t *testing.T) {
	manager, err := New(testManagerConfig())
	require.NoError(t, err)

	expected := leakage.DefaultRule()
	actual, err := manager.GetByID(context.Background(), expected.ID)
	require.NoError(t, err)
	require.Equal(t, expected, actual)
}

func TestManager_ListBindings(t *testing.T) {
	for _, test := range []struct {
		name  string
		query eventrule.BindingListRequest
		bad   bool
	}{
		{name: "all event types", query: eventrule.BindingListRequest{Limit: 1}},
		{name: "unknown policy is an empty filter", query: eventrule.BindingListRequest{RuleID: uuid.New(), Limit: 1}},
		{name: "unsupported event type", query: eventrule.BindingListRequest{EventType: "hardware.temperature.high", Limit: 1}, bad: true},
		{name: "invalid pagination", query: eventrule.BindingListRequest{Offset: -1, Limit: 1}, bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager, err := New(testManagerConfig())
			require.NoError(t, err)
			rows, total, err := manager.ListBindings(t.Context(), test.query)
			if test.bad {
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
				return
			}
			require.NoError(t, err)
			require.Empty(t, rows)
			require.Zero(t, total)
		})
	}
}

func TestManager_ListEventHandlings(t *testing.T) {
	manager, err := New(testManagerConfig())
	require.NoError(t, err)

	tests := map[string]struct {
		eventType eventrule.Type
		wantErr   bool
	}{
		"supported event type": {
			eventType: leakage.TypeHardwareLeakDetected,
		},
		"invalid event type": {
			eventType: "Invalid",
			wantErr:   true,
		},
		"unregistered event type": {
			eventType: "hardware.temperature.high",
			wantErr:   true,
		},
	}

	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			_, _, err := manager.ListEventHandlings(t.Context(), eventrule.HandlingQuery{EventType: test.eventType, ResourceType: eventrule.ResourceKindRack, ResourceID: uuid.New(), Limit: 1})
			if test.wantErr {
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
				return
			}

			require.NoError(t, err)
		})
	}
}

func TestManagerUnifiedReadsAndMutationRouting(t *testing.T) {
	ctx := context.Background()
	rackID := uuid.New()
	config := testManagerConfig()
	config.Inventory = testInventory{
		rack: &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}},
	}
	manager, err := New(config)
	require.NoError(t, err)

	input := testRuleCreate(leakage.TypeHardwareLeakDetected, "new rule")
	created, err := manager.Create(ctx, input)
	require.NoError(t, err)
	require.NotEqual(t, uuid.Nil, created.ID)
	require.Equal(t, eventrule.RuleOriginPersisted, created.Origin)
	require.False(t, created.Enabled)

	input.Policy.Actions[0].Name = "changed"
	require.Equal(t, "noop", created.Actions[0].Name)

	builtIn := leakage.DefaultRule()
	for _, id := range []uuid.UUID{created.ID, builtIn.ID} {
		rule, err := manager.GetByID(ctx, id)
		require.NoError(t, err)
		require.Equal(t, id, rule.ID)
	}

	rules, err := manager.List(ctx, eventrule.RuleListRequest{Limit: 100})
	require.NoError(t, err)
	require.Equal(t, 2, rules.Total)
	require.Len(t, rules.Rules, 2)
	require.Equal(t, eventrule.RuleOriginPersisted, rules.Rules[0].Origin)
	require.Equal(t, eventrule.RuleOriginBuiltIn, rules.Rules[1].Origin)

	for _, rule := range []*eventrule.Rule{created, builtIn} {
		t.Run("name filter "+rule.Name, func(t *testing.T) {
			page, err := manager.List(ctx, eventrule.RuleListRequest{Filter: eventrule.RuleFilter{Name: &rule.Name}, Limit: 1})
			require.NoError(t, err)
			require.Equal(t, 1, page.Total)
			require.Len(t, page.Rules, 1)
			require.Equal(t, rule.ID, page.Rules[0].ID)
		})
	}

	secondPage, err := manager.List(ctx, eventrule.RuleListRequest{Offset: 1, Limit: 1})
	require.NoError(t, err)
	require.Equal(t, 2, secondPage.Total)
	require.Len(t, secondPage.Rules, 1)
	require.Equal(t, eventrule.RuleOriginBuiltIn, secondPage.Rules[0].Origin)

	_, err = manager.Create(ctx, eventrule.RuleCreate{})
	require.Error(t, err)
	_, err = manager.Create(ctx, testRuleCreate("unsupported.event", "unsupported"))
	require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
	require.ErrorContains(t, err, `unsupported event type "unsupported.event"`)

	unsupportedEventType := eventrule.Type("unsupported.event")
	_, err = manager.List(ctx, eventrule.RuleListRequest{
		Filter: eventrule.RuleFilter{EventType: &unsupportedEventType},
		Limit:  100,
	})
	require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)

	_, err = manager.Update(ctx, created.ID, eventrule.RuleUpdate{Enabled: new(true)})
	require.NoError(t, err)
	updated, err := manager.GetByID(ctx, created.ID)
	require.NoError(t, err)
	require.True(t, updated.Enabled)
	require.Equal(t, created.Name, updated.Name)
	require.Equal(t, created.Description, updated.Description)
	require.Equal(t, created.Policy, updated.Policy)

	scope := eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}
	binding, err := manager.Bind(ctx, created.ID, scope, nil)
	require.NoError(t, err)
	require.NotEqual(t, uuid.Nil, binding.ID)
	require.Equal(t, created.ID, binding.RuleID)
	require.Equal(t, created.EventType, binding.EventType)
	require.Equal(t, scope, binding.Scope)
}

func TestManager_Update(t *testing.T) {
	description := strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)
	for _, test := range []struct {
		name                string
		initialEnabled      bool
		update              eventrule.RuleUpdate
		unsupportedExecutor bool
		legacyWindow        bool
		legacySeverity      bool
		wantErr             error
	}{
		{name: "enable", update: eventrule.RuleUpdate{Enabled: new(true)}},
		{name: "already enabled", initialEnabled: true, update: eventrule.RuleUpdate{Enabled: new(true)}},
		{name: "disable", initialEnabled: true, update: eventrule.RuleUpdate{Enabled: new(false)}},
		{name: "already disabled", update: eventrule.RuleUpdate{Enabled: new(false)}},
		{name: "description only", initialEnabled: true, update: eventrule.RuleUpdate{Description: new("updated description")}},
		{name: "clear description", update: eventrule.RuleUpdate{Description: new("")}},
		{name: "both mutable fields", update: eventrule.RuleUpdate{Description: new("updated description"), Enabled: new(true)}},
		{name: "unchanged description", update: eventrule.RuleUpdate{Description: &description}},
		{name: "empty update", wantErr: eventrule.ErrInvalidRuleInput},
		{name: "enable requires runtime validation", unsupportedExecutor: true, update: eventrule.RuleUpdate{Enabled: new(true)}, wantErr: eventrule.ErrInvalidRuleInput},
		{name: "description skips runtime validation", unsupportedExecutor: true, update: eventrule.RuleUpdate{Description: new("updated description")}},
		{name: "enable preserves stored partial window", legacyWindow: true, update: eventrule.RuleUpdate{Enabled: new(true)}},
		{name: "enable preserves stored unmatched severity", legacySeverity: true, update: eventrule.RuleUpdate{Enabled: new(true)}},
		{name: "disable preserves stored partial window", legacyWindow: true, initialEnabled: true, update: eventrule.RuleUpdate{Enabled: new(false)}},
		{name: "description preserves stored partial window", legacyWindow: true, update: eventrule.RuleUpdate{Description: new("updated description")}},
	} {
		t.Run(test.name, func(t *testing.T) {
			now := time.Date(2026, 8, 31, 12, 0, 0, 0, time.UTC)
			config := testManagerConfig()
			config.Store = memory.NewWithClock(func() time.Time { return now })
			manager, err := New(config)
			require.NoError(t, err)
			action := eventrule.Action{Name: "noop", Spec: &eventrule.Noop{}}
			if test.unsupportedExecutor {
				action = eventrule.Action{Name: "alert", Spec: &eventrule.SendAlert{Severity: eventrule.SeverityWarning}}
			}
			if test.legacyWindow {
				// Seed the stored definition without applying new-create validation.
				action = eventrule.Action{Name: "upgrade", Spec: &eventrule.SubmitTask{
					Operation:      &operations.FirmwareControlTaskInfo{Operation: operations.FirmwareOperationUpgrade, StartTime: 123},
					TargetStrategy: eventrule.TargetStrategyRack, ConflictStrategy: eventrule.ConflictStrategyQueue,
				}}
			}
			if test.legacySeverity {
				action.Condition.Severities = []eventrule.Severity{eventrule.SeverityWarning}
			}
			rule, err := config.Store.Create(t.Context(), &eventrule.Rule{
				ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: "test rule", Description: description,
				EventType: leakage.TypeHardwareLeakDetected, Enabled: test.initialEnabled,
				Policy: eventrule.Policy{Actions: []eventrule.Action{action}},
			})
			require.NoError(t, err)
			now = now.Add(time.Minute)
			snapshot, err := manager.Update(t.Context(), rule.ID, test.update)
			expected := rule.Clone()
			if test.wantErr != nil {
				require.ErrorIs(t, err, test.wantErr)
				require.Nil(t, snapshot)
			} else {
				require.NoError(t, err)
				if test.update.Enabled != nil {
					expected.Enabled = *test.update.Enabled
				}
				if test.update.Description != nil {
					expected.Description = *test.update.Description
				}
				if expected.Enabled != rule.Enabled || expected.Description != rule.Description {
					expected.UpdatedAt = now
				}
				require.Equal(t, &expected, snapshot)
			}
			persisted, err := manager.GetByID(t.Context(), rule.ID)
			require.NoError(t, err)
			require.Equal(t, &expected, persisted)
		})
	}
}

func TestManager_Delete(t *testing.T) {
	for _, test := range []struct {
		name  string
		bound bool
	}{
		{name: "unbound policy is deleted"},
		{name: "bound policy is preserved", bound: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			ctx := t.Context()
			config := testManagerConfig()
			manager, err := New(config)
			require.NoError(t, err)
			rule, err := manager.Create(ctx, testRuleCreate(leakage.TypeHardwareLeakDetected, "policy"))
			require.NoError(t, err)
			scope := eventrule.Scope{Type: eventrule.ScopeTypeSite}
			var binding *eventrule.Binding
			if test.bound {
				binding, err = manager.Bind(ctx, rule.ID, scope, nil)
				require.NoError(t, err)
			}
			err = manager.Delete(ctx, rule.ID)
			if test.bound {
				require.ErrorIs(t, err, eventrule.ErrBindingConflict)
			} else {
				require.NoError(t, err)
			}
			persisted, ruleErr := manager.GetByID(ctx, rule.ID)
			remaining, bindingErr := manager.GetBindingForScope(ctx, rule.EventType, scope)
			require.NoError(t, bindingErr)
			if test.bound {
				require.NoError(t, ruleErr)
				require.Equal(t, rule, persisted)
				require.Equal(t, binding, remaining)
			} else {
				require.ErrorIs(t, ruleErr, eventrule.ErrRuleNotFound)
				require.Nil(t, remaining)
			}
		})
	}
}

func TestManager_ReplaceBinding(t *testing.T) {
	for _, test := range []struct {
		name            string
		bound           bool
		samePolicy      bool
		invalidRevision int64
		rackScope       bool
	}{
		{name: "replaces the observed assignment", bound: true},
		{name: "Rack replacement needs only identity", bound: true, rackScope: true},
		{name: "same policy preserves the assignment", bound: true, samePolicy: true},
		{name: "zero revision cannot create a binding"},
		{name: "negative revision cannot create a binding", invalidRevision: -1},
	} {
		t.Run(test.name, func(t *testing.T) {
			ctx := t.Context()
			rackID := uuid.New()
			config := testManagerConfig()
			config.Inventory = testInventory{rack: &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}}, rejectFullRackRead: true}
			manager, err := New(config)
			require.NoError(t, err)
			original, err := manager.Create(ctx, testRuleCreate(leakage.TypeHardwareLeakDetected, "original"))
			require.NoError(t, err)
			destination, err := manager.Create(ctx, testRuleCreate(leakage.TypeHardwareLeakDetected, "replacement"))
			require.NoError(t, err)
			scope := eventrule.Scope{Type: eventrule.ScopeTypeSite}
			if test.rackScope {
				scope = eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}
			}
			revision := test.invalidRevision
			var observed *eventrule.Binding
			if test.bound {
				observed, err = manager.Bind(ctx, original.ID, scope, nil)
				require.NoError(t, err)
				revision = observed.Revision
			}
			if test.samePolicy {
				destination = original
			}
			result, err := manager.ReplaceBinding(ctx, original.EventType, destination.ID, scope, revision)
			if !test.bound {
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
				require.Nil(t, result)
				stored, readErr := manager.GetBindingForScope(ctx, original.EventType, scope)
				require.NoError(t, readErr)
				require.Nil(t, stored)
				return
			}
			require.NoError(t, err)
			require.NotNil(t, result)
			require.Equal(t, observed.ID, result.ID)
			require.Equal(t, destination.ID, result.RuleID)
			if test.samePolicy {
				require.Equal(t, observed, result)
			} else {
				require.Greater(t, result.Revision, observed.Revision)
			}
			stored, err := manager.GetBindingForScope(ctx, original.EventType, scope)
			require.NoError(t, err)
			require.Equal(t, result, stored)
		})
	}
}

func TestManager_Bind(t *testing.T) {
	rackID := uuid.New()
	missingRackID := uuid.New()
	for _, test := range []struct {
		name              string
		scope             eventrule.Scope
		bad               bool
		expectedEventType *eventrule.Type
		typeError         bool
		occupied          bool
	}{
		{name: "Site binding returns stored revision", scope: eventrule.Scope{Type: eventrule.ScopeTypeSite}},
		{name: "matching event type", scope: eventrule.Scope{Type: eventrule.ScopeTypeSite}, expectedEventType: new(leakage.TypeHardwareLeakDetected)},
		{name: "explicit empty event type", scope: eventrule.Scope{Type: eventrule.ScopeTypeSite}, expectedEventType: new(eventrule.Type("")), typeError: true},
		{name: "mismatching event type cannot create a slot", scope: eventrule.Scope{Type: eventrule.ScopeTypeSite}, expectedEventType: new(eventrule.Type("hardware.temperature.high")), typeError: true},
		{name: "event type mismatch precedes occupied slot", scope: eventrule.Scope{Type: eventrule.ScopeTypeSite}, expectedEventType: new(eventrule.Type("hardware.temperature.high")), typeError: true, occupied: true},
		{name: "Rack binding returns stored revision", scope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}},
		{name: "missing Rack", scope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: missingRackID}, bad: true},
		{name: "occupied scope preserves legacy conflict", scope: eventrule.Scope{Type: eventrule.ScopeTypeSite}, occupied: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			ctx := t.Context()
			config := testManagerConfig()
			config.Inventory = testInventory{rack: &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}}, rejectFullRackRead: true}
			manager, err := New(config)
			require.NoError(t, err)
			rule, err := manager.Create(ctx, testRuleCreate(leakage.TypeHardwareLeakDetected, "binding policy"))
			require.NoError(t, err)
			var original *eventrule.Binding
			if test.occupied {
				result, _, err := config.Store.Bind(ctx, eventrule.Binding{ID: uuid.New(), RuleID: rule.ID, EventType: rule.EventType, Scope: test.scope}, 0)
				require.NoError(t, err)
				original = result
			}

			binding, err := manager.Bind(ctx, rule.ID, test.scope, test.expectedEventType)
			if test.typeError {
				require.Nil(t, binding)
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
				stored, readErr := config.Store.GetForScope(ctx, rule.EventType, test.scope)
				require.NoError(t, readErr)
				require.Equal(t, original, stored)
				return
			}
			if test.occupied {
				require.Nil(t, binding)
				require.ErrorIs(t, err, eventrule.ErrBindingConflict)
				stored, err := config.Store.GetForScope(ctx, rule.EventType, test.scope)
				require.NoError(t, err)
				require.Equal(t, original, stored, "legacy creation must preserve an occupied assignment")
				return
			}
			if test.bad {
				require.Nil(t, binding)
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
				require.ErrorContains(t, err, fmt.Sprintf("rack scope id %s does not identify an existing rack", missingRackID))
				return
			}
			require.NoError(t, err)
			require.NotNil(t, binding)
			require.Positive(t, binding.Revision)
			stored, err := config.Store.GetForScope(ctx, rule.EventType, test.scope)
			require.NoError(t, err)
			require.Equal(t, stored, binding)
		})
	}
}

func TestManager_GetEffective(t *testing.T) {
	rackID := uuid.New()
	componentID := uuid.New()
	config := testManagerConfig()
	config.Inventory = testInventory{
		rejectFullRackRead: true,
		rack:               &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}},
		component: &component.Component{
			Info:   deviceinfo.DeviceInfo{ID: componentID},
			Type:   devicetypes.ComponentTypeCompute,
			RackID: rackID,
		},
	}
	manager, err := New(config)
	require.NoError(t, err)

	tests := []struct {
		name   string
		target eventrule.ResourceIdentity
	}{
		{
			name: "rack target",
			target: eventrule.ResourceIdentity{
				Kind: eventrule.ResourceKindRack,
				ID:   rackID,
			},
		},
		{
			name: "component target",
			target: eventrule.ResourceIdentity{
				Kind: eventrule.ResourceKindComponent,
				ID:   componentID,
			},
		},
	}

	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			rule, err := manager.GetEffective(
				context.Background(),
				leakage.TypeHardwareLeakDetected,
				test.target,
			)

			require.NoError(t, err)
			require.Equal(t, leakage.DefaultRule().ID, rule.ID)
		})
	}

	_, err = manager.GetEffective(
		context.Background(),
		leakage.TypeHardwareLeakDetected,
		eventrule.ResourceIdentity{Kind: eventrule.ResourceKindRack, ID: uuid.New()},
	)
	require.ErrorIs(t, err, eventrule.ErrRuleTargetNotFound)

	_, err = manager.GetEffective(
		context.Background(),
		"unsupported.event",
		eventrule.ResourceIdentity{Kind: eventrule.ResourceKindRack, ID: rackID},
	)
	require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
	require.ErrorContains(t, err, `unsupported event type "unsupported.event"`)
}

func TestRuleResolver_GetEffective(t *testing.T) {
	ctx := context.Background()
	eventType := leakage.TypeHardwareLeakDetected
	rackID := uuid.New()
	config := testManagerConfig()
	config.Inventory = testInventory{
		rack: &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}},
	}
	manager, err := New(config)
	require.NoError(t, err)
	resolver := &ruleResolver{builtIns: manager.builtIns, store: manager.store}

	builtIn := leakage.DefaultRule()
	rule, err := resolver.GetEffective(ctx, eventType, rackID)
	require.NoError(t, err)
	require.Equal(t, builtIn.ID, rule.ID)

	site, err := manager.Create(ctx, testRuleCreate(eventType, "site"))
	require.NoError(t, err)
	_, err = manager.Bind(ctx, site.ID, eventrule.Scope{Type: eventrule.ScopeTypeSite}, nil)
	require.NoError(t, err)
	_, err = manager.Update(ctx, site.ID, eventrule.RuleUpdate{Enabled: new(true)})
	require.NoError(t, err)

	rule, err = resolver.GetEffective(ctx, eventType, rackID)
	require.NoError(t, err)
	require.Equal(t, site.ID, rule.ID)

	rackRule, err := manager.Create(ctx, testRuleCreate(eventType, "rack"))
	require.NoError(t, err)
	_, err = manager.Bind(ctx, rackRule.ID, eventrule.Scope{
		Type: eventrule.ScopeTypeRack,
		ID:   rackID,
	}, nil)
	require.NoError(t, err)
	_, err = manager.Update(ctx, rackRule.ID, eventrule.RuleUpdate{Enabled: new(true)})
	require.NoError(t, err)

	rule, err = resolver.GetEffective(ctx, eventType, rackID)
	require.NoError(t, err)
	require.Equal(t, rackRule.ID, rule.ID)

	_, err = manager.Update(ctx, rackRule.ID, eventrule.RuleUpdate{Enabled: new(false)})
	require.NoError(t, err)
	rule, err = resolver.GetEffective(ctx, eventType, rackID)
	require.NoError(t, err)
	require.Equal(t, site.ID, rule.ID)

	_, err = manager.Update(ctx, site.ID, eventrule.RuleUpdate{Enabled: new(false)})
	require.NoError(t, err)
	rule, err = resolver.GetEffective(ctx, eventType, rackID)
	require.NoError(t, err)
	require.Equal(t, builtIn.ID, rule.ID)

	rule, err = resolver.GetEffective(ctx, "unknown.event", rackID)
	require.NoError(t, err)
	require.Nil(t, rule)
}

func TestManagerRejectsMissingIDs(t *testing.T) {
	manager, err := New(testManagerConfig())
	require.NoError(t, err)

	_, err = manager.GetByID(context.Background(), uuid.Nil)
	require.ErrorContains(t, err, "event rule id is required")
	require.ErrorContains(
		t,
		manager.Delete(context.Background(), uuid.Nil),
		"event rule id is required",
	)
	_, err = manager.Update(context.Background(), uuid.Nil, eventrule.RuleUpdate{Enabled: new(true)})
	require.ErrorContains(t, err, "event rule id is required")

	_, err = manager.Bind(
		context.Background(),
		uuid.Nil,
		eventrule.Scope{Type: eventrule.ScopeTypeSite}, nil,
	)
	require.ErrorContains(t, err, "event rule id is required")
}

func TestManager_Unbind(t *testing.T) {
	manager, err := New(testManagerConfig())
	require.NoError(t, err)

	tests := map[string]struct {
		eventType     eventrule.Type
		scope         eventrule.Scope
		wantIs        error
		missingPolicy bool
	}{
		"invalid event type": {
			eventType: "Invalid",
			scope:     eventrule.Scope{Type: eventrule.ScopeTypeSite},
			wantIs:    eventrule.ErrInvalidRuleInput,
		},
		"invalid scope": {
			eventType: leakage.TypeHardwareLeakDetected,
			scope:     eventrule.Scope{},
			wantIs:    eventrule.ErrInvalidRuleInput,
		},
		"unsupported event type": {
			eventType: "unsupported.event",
			scope:     eventrule.Scope{Type: eventrule.ScopeTypeSite},
			wantIs:    eventrule.ErrInvalidRuleInput,
		},
		"missing binding without expected policy": {
			eventType:     leakage.TypeHardwareLeakDetected,
			scope:         eventrule.Scope{Type: eventrule.ScopeTypeSite},
			missingPolicy: true,
			wantIs:        eventrule.ErrBindingNotFound,
		},
		"missing binding": {
			eventType: leakage.TypeHardwareLeakDetected,
			scope:     eventrule.Scope{Type: eventrule.ScopeTypeSite},
			wantIs:    eventrule.ErrBindingNotFound,
		},
	}

	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			expectedRuleID := uuid.New()
			if test.missingPolicy {
				expectedRuleID = uuid.Nil
			}
			err := manager.Unbind(context.Background(), test.eventType, test.scope, expectedRuleID, 0)
			require.ErrorIs(t, err, test.wantIs)
		})
	}
}

func TestManager_GetBindingForScope(t *testing.T) {
	manager, err := New(testManagerConfig())
	require.NoError(t, err)

	tests := map[string]struct {
		eventType eventrule.Type
		scope     eventrule.Scope
	}{
		"invalid event type": {
			eventType: "Invalid",
			scope:     eventrule.Scope{Type: eventrule.ScopeTypeSite},
		},
		"invalid scope": {
			eventType: leakage.TypeHardwareLeakDetected,
			scope:     eventrule.Scope{},
		},
	}

	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			binding, err := manager.GetBindingForScope(
				context.Background(),
				test.eventType,
				test.scope,
			)

			require.Nil(t, binding)
			require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
		})
	}
}

func TestManagerRejectsBuiltInRuleMutations(t *testing.T) {
	builtIn := leakage.DefaultRule()
	manager, err := New(testManagerConfig())
	require.NoError(t, err)

	tests := map[string]func(context.Context) error{
		"update description": func(ctx context.Context) error {
			_, err := manager.Update(ctx, builtIn.ID, eventrule.RuleUpdate{Description: new("updated description")})
			return err
		},
		"delete": func(ctx context.Context) error {
			return manager.Delete(ctx, builtIn.ID)
		},
		"bind": func(ctx context.Context) error {
			_, err := manager.Bind(
				ctx,
				builtIn.ID,
				eventrule.Scope{Type: eventrule.ScopeTypeSite}, nil,
			)

			return err
		},
		"set enabled": func(ctx context.Context) error {
			_, err := manager.Update(ctx, builtIn.ID, eventrule.RuleUpdate{Enabled: new(false)})
			return err
		},
	}

	for name, mutate := range tests {
		t.Run(name, func(t *testing.T) {
			err := mutate(context.Background())
			require.ErrorContains(t, err, "is a built-in and cannot be mutated")
		})
	}
}

func TestManagerValidatesConfiguredActionExecutors(t *testing.T) {
	tests := map[string]struct {
		alertSender *testAlertSender
		wantErr     string
	}{
		"rejects alert without sender": {
			wantErr: "no executor registered for action type \"send_alert\"",
		},
		"accepts alert with sender": {
			alertSender: &testAlertSender{},
		},
	}

	for name, test := range tests {
		t.Run(name, func(t *testing.T) {
			config := testManagerConfig()
			if test.alertSender != nil {
				config.AlertSender = test.alertSender
			}

			manager, err := New(config)
			require.NoError(t, err)

			_, err = manager.Create(context.Background(), eventrule.RuleCreate{
				Metadata:  eventrule.RuleMetadata{Name: "alert"},
				EventType: leakage.TypeHardwareLeakDetected,
				Policy: eventrule.Policy{Actions: []eventrule.Action{
					{
						Name: "send",
						Spec: &eventrule.SendAlert{
							Severity: eventrule.SeverityWarning,
							Message:  "test alert",
						},
					},
				}},
			})
			if test.wantErr != "" {
				require.ErrorContains(t, err, test.wantErr)
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
				return
			}

			require.NoError(t, err)
		})
	}
}

func testManagerConfig() Config {
	return Config{
		Store: memory.New(),
		Scheduler: SchedulerConfig{
			InstanceID: "event-rule-manager-test",
			Runtime:    eventscheduler.DefaultRuntimeConfig(),
			Policy:     eventscheduler.DefaultPolicyConfig(),
		},
		Inventory:      testInventory{},
		TaskManager:    configTaskManager{},
		HandlingReader: configHandlingReader{},
	}
}

func testRuleCreate(
	eventType eventrule.Type,
	name string,
) eventrule.RuleCreate {
	return eventrule.RuleCreate{
		Metadata:  eventrule.RuleMetadata{Name: name},
		EventType: eventType,
		Policy: eventrule.Policy{Actions: []eventrule.Action{
			{Name: "noop", Spec: &eventrule.Noop{}},
		}},
	}
}

type testInventory struct {
	rejectFullRackRead bool
	component          *component.Component
	rack               *rack.Rack
}

func (i testInventory) ResolveRackID(_ context.Context, ref identifier.Identifier) (uuid.UUID, error) {
	if i.rack == nil || i.rack.Info.ID != ref.ID {
		return uuid.Nil, nil
	}
	return i.rack.Info.ID, nil
}

func (i testInventory) GetComponentByID(
	_ context.Context,
	id uuid.UUID,
) (*component.Component, error) {
	if i.component == nil || i.component.Info.ID != id {
		return nil, nil
	}

	return i.component, nil
}

func (testInventory) GetComponentsByExternalIDs(
	context.Context,
	[]string,
) ([]*component.Component, error) {
	return nil, nil
}

func (i testInventory) GetRackByIdentifier(
	_ context.Context,
	ref identifier.Identifier,
	_ bool,
) (*rack.Rack, error) {
	if i.rejectFullRackRead {
		return nil, fmt.Errorf("Rack status or NVL domains must not be read")
	}
	if i.rack == nil || i.rack.Info.ID != ref.ID {
		return nil, nil
	}

	return i.rack, nil
}

type testAlertSender struct{}

func (*testAlertSender) SendAlert(
	context.Context,
	eventexecutor.AlertRequest,
) (string, error) {
	return uuid.NewString(), nil
}

func TestManager_Create(t *testing.T) {
	for _, tc := range []struct {
		name           string
		enabled        bool
		description    string
		invalidActions bool
		partialWindow  bool
		severities     []eventrule.Severity
		eventType      eventrule.Type
		wantErr        string
		bad            bool
		strategy       eventrule.TargetStrategy
	}{
		{name: "disabled initial state"},
		{name: "enabled initial state", enabled: true},
		{name: "Component strategy is supported for new policies", enabled: true, strategy: eventrule.TargetStrategyComponent},
		{name: "invalid enabled policy persists nothing", enabled: true, invalidActions: true, bad: true},
		{name: "NUL description persists nothing", description: "A \x00", bad: true},
		{name: "partial firmware window persists nothing", enabled: true, partialWindow: true, bad: true, wantErr: "actions[1] firmware control: start time and end time must be supplied together"},
		{name: "impossible severity persists nothing even when disabled", severities: []eventrule.Severity{eventrule.SeverityWarning}, bad: true, wantErr: `actions[0] condition.severities[0]: severity "warning" cannot match event type "hardware.leak.detected"; expected "critical"`},
		{name: "unsupported event type is rejected before validator dispatch", eventType: "unsupported.event", bad: true, wantErr: `unsupported event type "unsupported.event"`},
		{name: "description above REST limit persists unchanged", enabled: true, description: strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			config := testManagerConfig()
			manager, err := New(config)
			require.NoError(t, err)
			input := testRuleCreate(leakage.TypeHardwareLeakDetected, "Initial state")
			input.Enabled = tc.enabled
			input.Metadata.Description = tc.description
			input.Policy.Actions[0].Condition.Severities = tc.severities
			if tc.eventType != "" {
				input.EventType = tc.eventType
			}
			if tc.strategy != "" {
				input.Policy.Actions = []eventrule.Action{{Name: "shutdown", Spec: &eventrule.SubmitTask{
					Operation:        &operations.PowerControlTaskInfo{Operation: operations.PowerOperationForcePowerOff},
					TargetStrategy:   tc.strategy,
					ConflictStrategy: eventrule.ConflictStrategyQueue,
				}}}
			}
			if tc.invalidActions {
				input.Policy.Actions = nil
			}
			if tc.partialWindow {
				input.Policy.Actions = append(input.Policy.Actions, eventrule.Action{Name: "upgrade", Spec: &eventrule.SubmitTask{
					Operation:      &operations.FirmwareControlTaskInfo{Operation: operations.FirmwareOperationUpgrade, StartTime: 123},
					TargetStrategy: eventrule.TargetStrategyRack, ConflictStrategy: eventrule.ConflictStrategyQueue,
				}})
			}
			rule, err := manager.Create(t.Context(), input)
			if tc.bad {
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
				if tc.wantErr != "" {
					require.ErrorContains(t, err, tc.wantErr)
				}
				require.Nil(t, rule)
				page, listErr := config.Store.List(t.Context(), eventrule.RuleListRequest{Limit: 10})
				require.NoError(t, listErr)
				require.Zero(t, page.Total)
				input.Metadata.Description = "corrected description"
				input.EventType = leakage.TypeHardwareLeakDetected
				input.Policy = testRuleCreate(input.EventType, input.Metadata.Name).Policy
				retried, retryErr := manager.Create(t.Context(), input)
				require.NoError(t, retryErr)
				require.Equal(t, input.Metadata.Name, retried.Name)
				return
			}
			require.NoError(t, err)
			stored, err := config.Store.GetByID(t.Context(), rule.ID)
			require.NoError(t, err)
			require.Equal(t, tc.enabled, stored.Enabled)
			require.Equal(t, tc.description, rule.Description)
			require.Equal(t, tc.description, stored.Description)
		})
	}
}
