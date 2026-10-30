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

func TestManager_UpdateMetadata(t *testing.T) {
	for _, test := range []struct {
		name string
		id   uuid.UUID
		bad  bool
	}{
		{name: "legacy long description and renamed policy"},
		{name: "invalid metadata", bad: true},
		{name: "unknown ID", id: uuid.New()},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager, err := New(testManagerConfig())
			require.NoError(t, err)
			rule, err := manager.Create(t.Context(), testRuleCreate(leakage.TypeHardwareLeakDetected, "original"))
			require.NoError(t, err)
			id := rule.ID
			if test.id != uuid.Nil {
				id = test.id
			}
			metadata := eventrule.RuleMetadata{Name: "renamed", Description: strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)}
			if test.bad {
				metadata.Name = "invalid "
			}
			updated, err := manager.UpdateMetadata(t.Context(), id, metadata)
			if test.bad {
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
			} else if test.id != uuid.Nil {
				require.ErrorIs(t, err, eventrule.ErrRuleNotFound)
			} else {
				require.NoError(t, err)
				require.Equal(t, metadata.Name, updated.Name)
				require.Equal(t, metadata.Description, updated.Description)
				rule = updated
			}
			persisted, err := manager.GetByID(t.Context(), rule.ID)
			require.NoError(t, err)
			require.Equal(t, rule, persisted)
		})
	}
}

func TestManager_ReplaceActions(t *testing.T) {
	for _, test := range []struct {
		name    string
		actions []eventrule.Action
		bad     bool
	}{
		{name: "supported replacement", actions: []eventrule.Action{{Name: "updated", Spec: &eventrule.Noop{Reason: "replacement"}}}},
		{name: "empty list", bad: true},
		{name: "unconfigured executor", actions: []eventrule.Action{{Name: "alert", Spec: &eventrule.SendAlert{Severity: eventrule.SeverityWarning}}}, bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			manager, err := New(testManagerConfig())
			require.NoError(t, err)
			rule, err := manager.Create(t.Context(), testRuleCreate(leakage.TypeHardwareLeakDetected, "original"))
			require.NoError(t, err)
			updated, err := manager.ReplaceActions(t.Context(), rule.ID, test.actions)
			if test.bad {
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
			} else {
				require.NoError(t, err)
				require.Equal(t, test.actions, updated.Actions)
				rule = updated
			}
			persisted, err := manager.GetByID(t.Context(), rule.ID)
			require.NoError(t, err)
			require.Equal(t, rule, persisted)
		})
	}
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

	_, err = manager.SetEnabled(ctx, created.ID, true)
	require.NoError(t, err)
	updated, err := manager.GetByID(ctx, created.ID)
	require.NoError(t, err)
	require.True(t, updated.Enabled)
	require.Equal(t, created.Name, updated.Name)
	require.Equal(t, created.Description, updated.Description)
	require.Equal(t, created.Policy, updated.Policy)

	scope := eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}
	binding, err := manager.Bind(ctx, created.ID, scope)
	require.NoError(t, err)
	require.NotEqual(t, uuid.Nil, binding.ID)
	require.Equal(t, created.ID, binding.RuleID)
	require.Equal(t, created.EventType, binding.EventType)
	require.Equal(t, scope, binding.Scope)
}

func TestManager_SetEnabled(t *testing.T) {
	now := time.Date(2026, 8, 31, 12, 0, 0, 0, time.UTC)
	config := testManagerConfig()
	config.Store = memory.NewWithClock(func() time.Time { return now })
	manager, err := New(config)
	require.NoError(t, err)
	// Seed a rule directly to exercise descriptions above the REST creation limit.
	description := strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)
	rule, err := config.Store.Create(t.Context(), &eventrule.Rule{
		ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: "test rule", Description: description,
		EventType: leakage.TypeHardwareLeakDetected,
		Policy:    eventrule.Policy{Actions: []eventrule.Action{{Name: "noop", Spec: &eventrule.Noop{}}}},
	})
	require.NoError(t, err)

	previous := rule
	for _, test := range []struct {
		name    string
		enabled bool
	}{
		{name: "enable", enabled: true},
		{name: "already enabled", enabled: true},
		{name: "disable"},
		{name: "already disabled"},
	} {
		t.Run(test.name, func(t *testing.T) {
			now = now.Add(time.Minute)
			snapshot, err := manager.SetEnabled(t.Context(), rule.ID, test.enabled)
			require.NoError(t, err)
			require.Equal(t, test.enabled, snapshot.Enabled)
			require.Equal(t, description, snapshot.Description)
			if previous.Enabled == test.enabled {
				require.Equal(t, previous.UpdatedAt, snapshot.UpdatedAt)
			} else {
				require.Equal(t, now, snapshot.UpdatedAt)
			}
			persisted, err := manager.GetByID(t.Context(), rule.ID)
			require.NoError(t, err)
			require.Equal(t, snapshot, persisted)
			previous = snapshot
		})
	}
}

func TestManager_Bind(t *testing.T) {
	rackID := uuid.New()
	missingRackID := uuid.New()
	for _, test := range []struct {
		name  string
		scope eventrule.Scope
		bad   bool
	}{
		{name: "Site binding returns stored revision", scope: eventrule.Scope{Type: eventrule.ScopeTypeSite}},
		{name: "Rack binding returns stored revision", scope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}},
		{name: "missing Rack", scope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: missingRackID}, bad: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			ctx := t.Context()
			config := testManagerConfig()
			config.Inventory = testInventory{rack: &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}}}
			manager, err := New(config)
			require.NoError(t, err)
			rule, err := manager.Create(ctx, testRuleCreate(leakage.TypeHardwareLeakDetected, "binding policy"))
			require.NoError(t, err)

			binding, err := manager.Bind(ctx, rule.ID, test.scope)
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
		rack: &rack.Rack{Info: deviceinfo.DeviceInfo{ID: rackID}},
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
	_, err = manager.Bind(ctx, site.ID, eventrule.Scope{Type: eventrule.ScopeTypeSite})
	require.NoError(t, err)
	_, err = manager.SetEnabled(ctx, site.ID, true)
	require.NoError(t, err)

	rule, err = resolver.GetEffective(ctx, eventType, rackID)
	require.NoError(t, err)
	require.Equal(t, site.ID, rule.ID)

	rackRule, err := manager.Create(ctx, testRuleCreate(eventType, "rack"))
	require.NoError(t, err)
	_, err = manager.Bind(ctx, rackRule.ID, eventrule.Scope{
		Type: eventrule.ScopeTypeRack,
		ID:   rackID,
	})
	require.NoError(t, err)
	_, err = manager.SetEnabled(ctx, rackRule.ID, true)
	require.NoError(t, err)

	rule, err = resolver.GetEffective(ctx, eventType, rackID)
	require.NoError(t, err)
	require.Equal(t, rackRule.ID, rule.ID)

	_, err = manager.SetEnabled(ctx, rackRule.ID, false)
	require.NoError(t, err)
	rule, err = resolver.GetEffective(ctx, eventType, rackID)
	require.NoError(t, err)
	require.Equal(t, site.ID, rule.ID)

	_, err = manager.SetEnabled(ctx, site.ID, false)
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
	_, err = manager.SetEnabled(context.Background(), uuid.Nil, true)
	require.ErrorContains(t, err, "event rule id is required")

	_, err = manager.Bind(
		context.Background(),
		uuid.Nil,
		eventrule.Scope{Type: eventrule.ScopeTypeSite},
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
		"update metadata": func(ctx context.Context) error {
			_, err := manager.UpdateMetadata(ctx, builtIn.ID, eventrule.RuleMetadata{Name: "renamed"})
			return err
		},
		"replace actions": func(ctx context.Context) error {
			_, err := manager.ReplaceActions(ctx, builtIn.ID, builtIn.Actions)
			return err
		},
		"delete": func(ctx context.Context) error {
			return manager.Delete(ctx, builtIn.ID)
		},
		"bind": func(ctx context.Context) error {
			_, err := manager.Bind(
				ctx,
				builtIn.ID,
				eventrule.Scope{Type: eventrule.ScopeTypeSite},
			)

			return err
		},
		"set enabled": func(ctx context.Context) error {
			_, err := manager.SetEnabled(ctx, builtIn.ID, false)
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
	component *component.Component
	rack      *rack.Rack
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
		bad            bool
	}{
		{name: "disabled initial state"},
		{name: "enabled initial state", enabled: true},
		{name: "invalid enabled policy persists nothing", enabled: true, invalidActions: true, bad: true},
		{name: "description above REST limit persists unchanged", enabled: true, description: strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			config := testManagerConfig()
			manager, err := New(config)
			require.NoError(t, err)
			input := testRuleCreate(leakage.TypeHardwareLeakDetected, "Initial state")
			input.Enabled = tc.enabled
			input.Metadata.Description = tc.description
			if tc.invalidActions {
				input.Policy.Actions = nil
			}
			rule, err := manager.Create(t.Context(), input)
			if tc.bad {
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
				page, listErr := config.Store.List(t.Context(), eventrule.RuleListRequest{Limit: 10})
				require.NoError(t, listErr)
				require.Zero(t, page.Total)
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
