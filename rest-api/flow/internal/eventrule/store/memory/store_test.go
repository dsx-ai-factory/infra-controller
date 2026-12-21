// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package memory

import (
	"context"
	"testing"
	"time"

	dbmodel "github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/store/storetest"
	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
)

func TestStoreContract(t *testing.T) {
	storetest.RunRuleBindingContract(t, func(_ *testing.T, _ ...uuid.UUID) (eventrule.RuleStore, eventrule.BindingStore) {
		store := New()

		return store, store
	})

	storetest.RunExecutionContract(t, func(now *time.Time) storetest.EventExecutionStore {
		return NewWithClock(func() time.Time { return *now })
	})
}

func TestStore_Update(t *testing.T) {
	for _, tc := range []struct {
		name        string
		clockOffset time.Duration
		update      eventrule.RuleUpdate
	}{
		{name: "equal clock advances description update", update: eventrule.RuleUpdate{Description: new("updated description")}},
		{name: "backward clock advances enabled update", clockOffset: -time.Hour, update: eventrule.RuleUpdate{Enabled: new(true)}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := t.Context()
			now := time.Date(2026, 8, 7, 12, 0, 0, 0, time.UTC)
			store := NewWithClock(func() time.Time { return now })
			created, err := store.Create(ctx, &eventrule.Rule{
				ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: "policy", Description: "original description", EventType: "test.event",
				Policy: eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{}}}},
			})
			require.NoError(t, err)
			now = now.Add(tc.clockOffset)
			updated, err := store.Update(ctx, created.ID, tc.update)
			require.NoError(t, err)
			expected := created.Clone()
			if tc.update.Description != nil {
				expected.Description = *tc.update.Description
			}
			if tc.update.Enabled != nil {
				expected.Enabled = *tc.update.Enabled
			}
			expected.UpdatedAt = created.UpdatedAt.Add(time.Nanosecond)
			require.Equal(t, &expected, updated)
			persisted, err := store.GetByID(ctx, created.ID)
			require.NoError(t, err)
			require.Equal(t, &expected, persisted)

			// A later clock reading must not change a no-op update's timestamp.
			now = expected.UpdatedAt.Add(time.Hour)
			unchanged, err := store.Update(ctx, created.ID, tc.update)
			require.NoError(t, err)
			require.Equal(t, &expected, unchanged)
			persisted, err = store.GetByID(ctx, created.ID)
			require.NoError(t, err)
			require.Equal(t, &expected, persisted)
		})
	}
}

func TestBindingScansIgnoreUnrelatedInvalidRecords(t *testing.T) {
	ctx := context.Background()
	store := New()
	invalidID := uuid.New()
	store.bindings[invalidID] = dbmodel.EventRuleBinding{
		ID:        invalidID,
		RuleID:    uuid.New(),
		EventType: "invalid",
		ScopeType: "invalid",
	}

	rule, err := store.Create(ctx, &eventrule.Rule{
		ID:        uuid.New(),
		Origin:    eventrule.RuleOriginPersisted,
		Name:      "test",
		EventType: "test.event",
		Policy: eventrule.Policy{Actions: []eventrule.Action{
			{Name: "noop", Spec: &eventrule.Noop{}},
		}},
	})
	require.NoError(t, err)

	scope := eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: uuid.New()}
	binding := eventrule.Binding{
		ID:        uuid.New(),
		RuleID:    rule.ID,
		EventType: rule.EventType,
		Scope:     scope,
	}
	_, _, err = store.Bind(ctx, binding, 0)
	require.NoError(t, err)

	found, err := store.GetForScope(ctx, rule.EventType, scope)
	require.NoError(t, err)
	require.Positive(t, found.Revision)
	binding.Revision = found.Revision
	require.Equal(t, &binding, found)
	require.NoError(t, store.Unbind(ctx, rule.EventType, scope, rule.ID, 0))
	require.NoError(t, store.Delete(ctx, rule.ID))
}

func TestStore_CommitEventPlanRejectsDanglingIndexes(t *testing.T) {
	now := time.Date(2026, 8, 7, 12, 0, 0, 0, time.UTC)
	store := NewWithClock(func() time.Time { return now })
	definition := eventrule.Event{
		Key:           eventrule.EventKey{SourceName: "test", SourceKey: "event-1"},
		Type:          "test.event",
		Resource:      eventrule.ResourceIdentity{Kind: eventrule.ResourceKindRack, ID: uuid.New()},
		AppliedRuleID: uuid.New(),
		EffectivePolicy: eventrule.Policy{Actions: []eventrule.Action{
			{Name: "action", Spec: &eventrule.Noop{}},
		}},
		Summary: "Test event",
	}

	store.eventsByKey[definition.Key] = uuid.New()

	event, err := store.CommitEventPlan(context.Background(), definition, []eventrule.PlannedExecution{{
		ActionName:    "action",
		ExecutionPlan: &eventrule.NoopPlan{},
	}})

	require.ErrorIs(t, err, eventrule.ErrEventNotFound)
	require.Nil(t, event)
}
