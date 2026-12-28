// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

// Package storetest contains reusable event-rule store contract tests.
package storetest

import (
	"context"
	"math"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

// RuleBindingFactory constructs empty rule and binding stores that share one
// persistence boundary, with active fixtures for the requested Rack IDs. The
// supplied test owns the fixtures and any setup failures.
type RuleBindingFactory func(t *testing.T, rackIDs ...uuid.UUID) (eventrule.RuleStore, eventrule.BindingStore)

// receiveRaceResult checks for queued results before reporting an expired deadline.
func receiveRaceResult[T any](ctx context.Context, results <-chan T) (T, error) {
	for {
		err := ctx.Err()
		if err != nil {
			select {
			case result := <-results:
				return result, nil
			default:
				var zero T
				return zero, err
			}
		}
		select {
		case result := <-results:
			return result, nil
		case <-ctx.Done():
			// The deadline and a queued result can become ready together.
			// Recheck the queue before treating the result as missing.
		}
	}
}

// RunRuleBindingContract executes the shared rule and binding store contract.
func RunRuleBindingContract(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	t.Run("binding revisions", func(t *testing.T) { testBindingRevisions(t, factory) })
	t.Run("binding creation race", func(t *testing.T) { testBindingCreationRace(t, factory) })
	t.Run("binding UUID collisions", func(t *testing.T) { testBindingUUIDCollisions(t, factory) })
	t.Run("unique names", func(t *testing.T) { testUniqueRuleNames(t, factory) })
	t.Run("reusable policy bindings", func(t *testing.T) { testReusablePolicyBindings(t, factory) })
	t.Run("unbind", func(t *testing.T) { testUnbind(t, factory) })
	t.Run("conditional unbind replacement race", func(t *testing.T) { testConditionalUnbindReplacementRace(t, factory) })
	t.Run("binding deletion race", func(t *testing.T) { testBindingDeletionRace(t, factory) })
	t.Run("rule lifecycle", func(t *testing.T) {
		testRuleLifecycle(t, factory)
	})
	t.Run("update snapshots", func(t *testing.T) { testUpdateSnapshots(t, factory) })
	t.Run("mutable field updates", func(t *testing.T) { testRuleUpdates(t, factory) })
	t.Run("binding invariants", func(t *testing.T) {
		testBindingInvariants(t, factory)
	})
	t.Run("delete requires no bindings", func(t *testing.T) {
		testDeleteRequiresNoBindings(t, factory)
	})
}

func testRuleLifecycle(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	ctx := context.Background()
	rules, _ := factory(t)
	rule := newRule("test.event")
	rule.ID = uuid.UUID{0: 3, 15: 1}
	rule.Actions[0].Condition.ResourceKinds = []eventrule.ResourceKind{eventrule.ResourceKindRack}
	expected := rule.Clone()

	created, err := rules.Create(ctx, rule)
	require.NoError(t, err)
	require.NotNil(t, created)
	require.NotZero(t, created.CreatedAt)
	assert.Equal(t, created.CreatedAt, created.UpdatedAt)
	expected.CreatedAt = created.CreatedAt
	expected.UpdatedAt = created.UpdatedAt
	require.Equal(t, &expected, created)
	_, err = rules.Create(ctx, rule)
	require.Error(t, err)

	invalid := newRule("test.invalid")
	invalid.Name = ""
	_, err = rules.Create(ctx, invalid)
	require.Error(t, err)
	_, err = rules.GetByID(ctx, invalid.ID)
	require.ErrorIs(t, err, eventrule.ErrRuleNotFound)

	loaded, err := rules.GetByID(ctx, rule.ID)
	require.NoError(t, err)
	require.Equal(t, &expected, loaded)
	originalName := rule.Name
	loaded.Name = "caller mutation"
	reloaded, err := rules.GetByID(ctx, rule.ID)
	require.NoError(t, err)
	assert.Equal(t, originalName, reloaded.Name)

	updated, err := rules.Update(ctx, rule.ID, eventrule.RuleUpdate{Enabled: new(true)})
	require.NoError(t, err)
	persisted, err := rules.GetByID(ctx, rule.ID)
	require.NoError(t, err)
	require.Equal(t, persisted, updated)
	assert.Equal(t, created.Name, updated.Name)
	assert.Equal(t, created.Description, updated.Description)
	assert.Equal(t, created.Policy, updated.Policy)
	assert.True(t, updated.Enabled)
	assert.False(t, updated.UpdatedAt.Before(updated.CreatedAt))
	unchanged, err := rules.Update(ctx, rule.ID, eventrule.RuleUpdate{Enabled: new(true)})
	require.NoError(t, err)
	persisted, err = rules.GetByID(ctx, rule.ID)
	require.NoError(t, err)
	require.Equal(t, persisted, unchanged)
	assert.Equal(t, updated, unchanged)

	enabled := true
	listed, err := rules.List(ctx, eventrule.RuleListRequest{
		Filter: eventrule.RuleFilter{
			EventType: &rule.EventType,
			Enabled:   &enabled,
		},
		Limit: 100,
	})
	require.NoError(t, err)
	require.Equal(t, 1, listed.Total)
	require.Len(t, listed.Rules, 1)
	assert.Equal(t, rule.ID, listed.Rules[0].ID)

	second := newRule(rule.EventType)
	second.ID = uuid.UUID{0: 1, 15: 3}
	second.Enabled = true
	third := newRule(rule.EventType)
	third.ID = uuid.UUID{0: 2, 15: 2}
	for _, r := range []*eventrule.Rule{second, third} {
		expected := r.Clone()
		created, err := rules.Create(ctx, r)
		require.NoError(t, err)
		require.NotNil(t, created)
		require.NotZero(t, created.CreatedAt)
		require.Equal(t, created.CreatedAt, created.UpdatedAt)
		expected.CreatedAt = created.CreatedAt
		expected.UpdatedAt = created.UpdatedAt
		require.Equal(t, &expected, created)
		persisted, err := rules.GetByID(ctx, r.ID)
		require.NoError(t, err)
		require.Equal(t, &expected, persisted)
	}
	type pageCase struct {
		name    string
		query   eventrule.RuleListRequest
		wantIDs []uuid.UUID
		wantErr string
	}
	pages := []pageCase{
		{name: "ordinary rule page", query: eventrule.RuleListRequest{Offset: 1, Limit: 2}, wantIDs: []uuid.UUID{third.ID, rule.ID}},
		{name: "maximum rule offset retains total", query: eventrule.RuleListRequest{Offset: math.MaxInt32, Limit: 1}},
		{name: "maximum rule limit with offset", query: eventrule.RuleListRequest{Offset: 1, Limit: math.MaxInt32}, wantIDs: []uuid.UUID{third.ID, rule.ID}},
	}
	if strconv.IntSize == 64 {
		tooLarge := int64(math.MaxInt32) + 1
		pages = append(pages,
			pageCase{name: "rejects oversized rule offset", query: eventrule.RuleListRequest{Offset: int(tooLarge), Limit: 1}, wantErr: "offset must not exceed"},
			pageCase{name: "rejects oversized rule limit", query: eventrule.RuleListRequest{Limit: int(tooLarge)}, wantErr: "limit must not exceed"},
		)
	}
	for _, test := range pages {
		t.Run(test.name, func(t *testing.T) {
			page, err := rules.List(ctx, test.query)
			if test.wantErr != "" {
				require.ErrorContains(t, err, test.wantErr)
				require.Empty(t, page.Rules)
				require.Zero(t, page.Total)
				return
			}
			require.NoError(t, err)
			require.Equal(t, 3, page.Total)
			require.Len(t, page.Rules, len(test.wantIDs))
			for i, id := range test.wantIDs {
				require.Equal(t, id, page.Rules[i].ID)
			}
		})
	}

	_, err = rules.List(ctx, eventrule.RuleListRequest{})
	require.ErrorContains(t, err, "limit must be positive")

	require.NoError(t, rules.Delete(ctx, rule.ID))
	_, err = rules.GetByID(ctx, rule.ID)
	require.ErrorIs(t, err, eventrule.ErrRuleNotFound)

	unknownID := uuid.New()
	mutations := map[string]func() error{
		"delete": func() error {
			return rules.Delete(ctx, unknownID)
		},
		"set enabled": func() error {
			_, err := rules.Update(ctx, unknownID, eventrule.RuleUpdate{Enabled: new(true)})
			return err
		},
	}
	for name, mutate := range mutations {
		t.Run("unknown ID "+name, func(t *testing.T) {
			require.ErrorIs(t, mutate(), eventrule.ErrRuleNotFound)
		})
	}
}

func testRuleUpdates(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	for _, test := range []struct {
		name   string
		update eventrule.RuleUpdate
		bad    bool
	}{
		{name: "bound description update", update: eventrule.RuleUpdate{Description: new("updated description")}},
		{name: "clear description", update: eventrule.RuleUpdate{Description: new("")}},
		{name: "enabled only", update: eventrule.RuleUpdate{Enabled: new(true)}},
		{name: "combined update", update: eventrule.RuleUpdate{Description: new("updated description"), Enabled: new(true)}},
		{name: "combined no-op", update: eventrule.RuleUpdate{Description: new("original description"), Enabled: new(false)}},
		{name: "invalid description prevents state change", update: eventrule.RuleUpdate{Description: new("invalid "), Enabled: new(true)}, bad: true},
		{name: "empty update", bad: true},
		{name: "description above REST limit", update: eventrule.RuleUpdate{Description: new(strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1))}},
	} {
		t.Run(test.name, func(t *testing.T) {
			rules, bindings := factory(t)
			ctx := t.Context()
			input := newRule("test.event")
			input.Description = "original description"
			rule, err := rules.Create(ctx, input)
			require.NoError(t, err)
			scope := eventrule.Scope{Type: eventrule.ScopeTypeSite}
			binding, _, err := bindings.Bind(ctx, newBinding(rule, scope), 0)
			require.NoError(t, err)
			before := rule.Clone()
			updated, err := rules.Update(ctx, before.ID, test.update)
			expected := before.Clone()
			if test.bad {
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
				require.Nil(t, updated)
			} else {
				require.NoError(t, err)
				if test.update.Description != nil {
					expected.Description = *test.update.Description
				}
				if test.update.Enabled != nil {
					expected.Enabled = *test.update.Enabled
				}
				if expected.Description != before.Description || expected.Enabled != before.Enabled {
					require.True(t, updated.UpdatedAt.After(before.UpdatedAt))
					expected.UpdatedAt = updated.UpdatedAt
				}
				require.Equal(t, &expected, updated)
			}
			persisted, err := rules.GetByID(ctx, before.ID)
			require.NoError(t, err)
			require.Equal(t, &expected, persisted)
			unchanged, err := bindings.GetForScope(ctx, before.EventType, scope)
			require.NoError(t, err)
			require.Equal(t, binding, unchanged, "updates preserve binding identity and revision")
		})
	}
}

func testUpdateSnapshots(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	rules, _ := factory(t)
	rule := createRule(t, t.Context(), rules, "test.event")
	before := rule.Clone()
	type mutationResult struct {
		snapshot    *eventrule.Rule
		enabled     bool
		description string
		err         error
	}
	raceCtx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	start := make(chan struct{})
	completed := make(chan mutationResult, 2)
	for _, enabled := range []bool{true, false} {
		go func() {
			<-start
			description := "disabled description"
			if enabled {
				description = "enabled description"
			}
			snapshot, err := rules.Update(raceCtx, before.ID, eventrule.RuleUpdate{Description: &description, Enabled: new(enabled)})
			completed <- mutationResult{snapshot: snapshot, enabled: enabled, description: description, err: err}
		}()
	}
	close(start)
	results := make([]mutationResult, 0, 2)
	for range 2 {
		result, err := receiveRaceResult(raceCtx, completed)
		require.NoError(t, err, "policy update did not complete")
		results = append(results, result)
	}
	for _, result := range results {
		require.NoError(t, result.err)
		require.NotNil(t, result.snapshot)
		expected := before.Clone()
		expected.Enabled = result.enabled
		expected.Description = result.description
		require.True(t, result.snapshot.UpdatedAt.After(before.UpdatedAt))
		expected.UpdatedAt = result.snapshot.UpdatedAt
		require.Equal(t, &expected, result.snapshot)
	}
	require.False(t, results[0].snapshot.UpdatedAt.Equal(results[1].snapshot.UpdatedAt),
		"each real update must advance the timestamp")
	latest := results[0].snapshot
	if results[1].snapshot.UpdatedAt.After(latest.UpdatedAt) {
		latest = results[1].snapshot
	}
	readCtx, cancelRead := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancelRead()
	current, err := rules.GetByID(readCtx, before.ID)
	require.NoError(t, err)
	require.Equal(t, latest, current, "the stored policy must match the last committed update")
	noOpExpected := current.Clone()
	unchanged, err := rules.Update(readCtx, before.ID, eventrule.RuleUpdate{Enabled: new(current.Enabled)})
	require.NoError(t, err)
	require.Equal(t, &noOpExpected, unchanged, "a no-op must return the full existing policy")
}

func testBindingInvariants(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	ctx := context.Background()
	rackID, otherRackID, mismatchedRackID := uuid.New(), uuid.New(), uuid.New()
	rules, bindings := factory(t, rackID, otherRackID, mismatchedRackID)
	first := createRule(t, ctx, rules, "test.event")
	second := createRule(t, ctx, rules, "test.event")
	firstRack := newBinding(first, eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID})
	created, _, err := bindings.Bind(ctx, firstRack, 0)
	require.NoError(t, err)
	require.NotNil(t, created)
	require.Positive(t, created.Revision)

	found, err := bindings.GetForScope(ctx, first.EventType, firstRack.Scope)
	require.NoError(t, err)
	require.NotNil(t, found)
	require.Equal(t, created, found)
	firstRack.Revision = created.Revision
	require.Equal(t, &firstRack, found)

	missing, err := bindings.GetForScope(
		ctx,
		first.EventType,
		eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: uuid.New()},
	)
	require.NoError(t, err)
	assert.Nil(t, missing)

	rejected, rejectedCreated, err := bindings.Bind(ctx, newBinding(
		second,
		eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID},
	), 0)
	require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
	require.Nil(t, rejected)
	require.False(t, rejectedCreated)
	// A rule already assigned to a Rack can also occupy the Site slot.
	firstSite, _, err := bindings.Bind(ctx, newBinding(first, eventrule.Scope{Type: eventrule.ScopeTypeSite}), 0)
	require.NoError(t, err)
	found, err = bindings.GetForScope(ctx, first.EventType, firstSite.Scope)
	require.NoError(t, err)
	require.Equal(t, firstSite, found)
	rejected, rejectedCreated, err = bindings.Bind(ctx, newBinding(
		first,
		eventrule.Scope{Type: eventrule.ScopeTypeSite},
	), 0)
	require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
	require.Nil(t, rejected)
	require.False(t, rejectedCreated)
	rejected, rejectedCreated, err = bindings.Bind(ctx, newBinding(
		second,
		eventrule.Scope{Type: eventrule.ScopeTypeSite},
	), 0)
	require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
	require.Nil(t, rejected)
	require.False(t, rejectedCreated)
	found, err = bindings.GetForScope(ctx, first.EventType, firstSite.Scope)
	require.NoError(t, err)
	require.Equal(t, firstSite, found, "CREATE must not replace an occupied slot")

	require.NoError(t, bindings.Unbind(ctx, first.EventType, firstSite.Scope, first.ID, firstSite.Revision))
	secondSite, _, err := bindings.Bind(ctx, newBinding(second, firstSite.Scope), 0)
	require.NoError(t, err)
	// Sharing also works in the opposite order, from Site to Rack.
	secondRack, _, err := bindings.Bind(ctx, newBinding(second, eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: otherRackID}), 0)
	require.NoError(t, err)
	found, err = bindings.GetForScope(ctx, second.EventType, secondRack.Scope)
	require.NoError(t, err)
	require.Equal(t, secondRack, found)

	mismatched := newBinding(first, eventrule.Scope{
		Type: eventrule.ScopeTypeRack,
		ID:   mismatchedRackID,
	})
	mismatched.EventType = "other.event"
	rejected, rejectedCreated, err = bindings.Bind(ctx, mismatched, 0)
	require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput)
	require.Nil(t, rejected)
	require.False(t, rejectedCreated)
	found, err = bindings.GetForScope(ctx, mismatched.EventType, mismatched.Scope)
	require.NoError(t, err)
	require.Nil(t, found)

	require.NoError(t, bindings.Unbind(ctx, first.EventType, firstRack.Scope, first.ID, created.Revision))
	require.ErrorIs(
		t,
		bindings.Unbind(ctx, first.EventType, firstRack.Scope, first.ID, 0),
		eventrule.ErrBindingNotFound,
	)
	found, err = bindings.GetForScope(ctx, first.EventType, firstRack.Scope)
	require.NoError(t, err)
	assert.Nil(t, found)

	require.NoError(t, bindings.Unbind(ctx, second.EventType, secondSite.Scope, second.ID, 0))
	found, err = bindings.GetForScope(ctx, second.EventType, secondSite.Scope)
	require.NoError(t, err)
	assert.Nil(t, found)
}

func testDeleteRequiresNoBindings(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	for _, test := range []struct {
		name    string
		enabled bool
	}{
		{name: "enabled policy", enabled: true},
		{name: "disabled policy"},
	} {
		t.Run(test.name, func(t *testing.T) {
			ctx := t.Context()
			scope := eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: uuid.New()}
			rules, bindings := factory(t, scope.ID)
			rule := createRule(t, ctx, rules, "test.event")
			rule, err := rules.Update(ctx, rule.ID, eventrule.RuleUpdate{Enabled: new(test.enabled)})
			require.NoError(t, err)
			binding, _, err := bindings.Bind(ctx, newBinding(rule, scope), 0)
			require.NoError(t, err)
			require.NotNil(t, binding)
			require.Positive(t, binding.Revision)
			before := rule.Clone()

			require.ErrorIs(t, rules.Delete(ctx, rule.ID), eventrule.ErrBindingConflict)
			retained, err := rules.GetByID(ctx, rule.ID)
			require.NoError(t, err)
			require.Equal(t, &before, retained)
			found, err := bindings.GetForScope(ctx, rule.EventType, scope)
			require.NoError(t, err)
			require.Equal(t, binding, found, "rejected deletion must preserve the original binding and revision")

			require.NoError(t, bindings.Unbind(ctx, rule.EventType, scope, rule.ID, 0))
			require.NoError(t, rules.Delete(ctx, rule.ID))
			_, err = rules.GetByID(ctx, rule.ID)
			require.ErrorIs(t, err, eventrule.ErrRuleNotFound)
		})
	}
}

func createRule(
	t *testing.T,
	ctx context.Context,
	store eventrule.RuleStore,
	eventType eventrule.Type,
) *eventrule.Rule {
	t.Helper()
	created, err := store.Create(ctx, newRule(eventType))
	require.NoError(t, err)
	return created
}

func newRule(eventType eventrule.Type) *eventrule.Rule {
	return &eventrule.Rule{
		ID:        uuid.New(),
		Origin:    eventrule.RuleOriginPersisted,
		Name:      "test-" + uuid.NewString(),
		EventType: eventType,
		Policy: eventrule.Policy{
			Actions: []eventrule.Action{
				{Name: "noop", Spec: &eventrule.Noop{}},
			},
		},
	}
}

func newBinding(rule *eventrule.Rule, scope eventrule.Scope) eventrule.Binding {
	return eventrule.Binding{
		ID:        uuid.New(),
		RuleID:    rule.ID,
		EventType: rule.EventType,
		Scope:     scope,
	}
}

func testReusablePolicyBindings(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	rack := eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: uuid.UUID{15: 2}}
	lowerRack := eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: uuid.UUID{15: 1}}
	rules, bindings := factory(t, rack.ID, lowerRack.ID)
	ctx := t.Context()
	first, second := newRule("test.event"), newRule("test.event")
	// Put the bound policy first so a one-row unbound page must skip it.
	first.ID, second.ID = uuid.UUID{15: 1}, uuid.UUID{15: 2}
	_, err := rules.Create(ctx, first)
	require.NoError(t, err)
	_, err = rules.Create(ctx, second)
	require.NoError(t, err)
	site := eventrule.Scope{Type: eventrule.ScopeTypeSite}
	var firstSite, firstRack eventrule.Binding
	for _, scope := range []eventrule.Scope{site, rack} {
		binding := eventrule.Binding{ID: uuid.New(), RuleID: first.ID, EventType: first.EventType, Scope: scope}
		saved, savedCreated, err := bindings.Bind(ctx, binding, 0)
		require.NoError(t, err)
		require.NotNil(t, saved)
		if scope.Type == eventrule.ScopeTypeSite {
			firstSite = *saved
		} else {
			firstRack = *saved
		}
		binding.ID = uuid.New()
		repeated, repeatedCreated, err := bindings.Bind(ctx, binding, saved.Revision)
		require.NoError(t, err)
		require.True(t, savedCreated)
		require.False(t, repeatedCreated)
		require.Equal(t, saved.ID, repeated.ID)
	}
	rows, total, err := bindings.ListBindings(ctx, eventrule.BindingListRequest{RuleID: first.ID, Limit: 10})
	require.NoError(t, err)
	require.Equal(t, 2, total)
	require.Len(t, rows, 2)
	require.Equal(t, []eventrule.Binding{firstSite, firstRack}, rows)
	other := newRule("test.other")
	other.Enabled = true
	_, err = rules.Create(ctx, other)
	require.NoError(t, err)
	var otherSite, otherRack eventrule.Binding
	for _, scope := range []eventrule.Scope{site, lowerRack} {
		saved, _, err := bindings.Bind(ctx, newBinding(other, scope), 0)
		require.NoError(t, err)
		require.NotNil(t, saved)
		if scope.Type == eventrule.ScopeTypeSite {
			otherSite = *saved
		} else {
			otherRack = *saved
		}
	}
	type listCase struct {
		name    string
		query   eventrule.BindingListRequest
		want    []eventrule.Binding
		total   int
		wantErr string
	}
	tests := []listCase{
		{name: "all event types and enabled states", want: []eventrule.Binding{firstSite, otherSite, otherRack, firstRack}, total: 4},
		{name: "Site scopes", query: eventrule.BindingListRequest{ScopeType: eventrule.ScopeTypeSite}, want: []eventrule.Binding{firstSite, otherSite}, total: 2},
		{name: "Rack scopes", query: eventrule.BindingListRequest{ScopeType: eventrule.ScopeTypeRack}, want: []eventrule.Binding{otherRack, firstRack}, total: 2},
		{name: "event type", query: eventrule.BindingListRequest{EventType: first.EventType}, want: []eventrule.Binding{firstSite, firstRack}, total: 2},
		{name: "one Rack", query: eventrule.BindingListRequest{RackID: rack.ID}, want: []eventrule.Binding{firstRack}, total: 1},
		{name: "policy rows match the count", query: eventrule.BindingListRequest{RuleID: first.ID}, want: []eventrule.Binding{firstSite, firstRack}, total: 2},
		{name: "filters combine", query: eventrule.BindingListRequest{EventType: other.EventType, ScopeType: eventrule.ScopeTypeRack, RuleID: other.ID}, want: []eventrule.Binding{otherRack}, total: 1},
		{name: "unbound policy", query: eventrule.BindingListRequest{RuleID: second.ID}},
		{name: "unknown policy", query: eventrule.BindingListRequest{RuleID: uuid.New()}},
		{name: "unknown Rack", query: eventrule.BindingListRequest{RackID: uuid.New()}},
		{name: "Rack UUID precedes event type", query: eventrule.BindingListRequest{ScopeType: eventrule.ScopeTypeRack, Limit: 1}, want: []eventrule.Binding{otherRack}, total: 2},
		{name: "next filtered Rack page", query: eventrule.BindingListRequest{ScopeType: eventrule.ScopeTypeRack, Offset: 1, Limit: 1}, want: []eventrule.Binding{firstRack}, total: 2},
		{name: "stable page across event types", query: eventrule.BindingListRequest{Offset: 1, Limit: 2}, want: []eventrule.Binding{otherSite, otherRack}, total: 4},
		{name: "empty page retains total", query: eventrule.BindingListRequest{Offset: 100}, total: 4},
		{name: "maximum binding offset retains total", query: eventrule.BindingListRequest{Offset: math.MaxInt32, Limit: 1}, total: 4},
		{name: "maximum binding limit with offset", query: eventrule.BindingListRequest{Offset: 1, Limit: math.MaxInt32}, want: []eventrule.Binding{otherSite, otherRack, firstRack}, total: 4},
	}
	if strconv.IntSize == 64 {
		tooLarge := int64(math.MaxInt32) + 1
		tests = append(tests,
			listCase{name: "rejects oversized binding offset", query: eventrule.BindingListRequest{Offset: int(tooLarge), Limit: 1}, wantErr: "offset must not exceed"},
			listCase{name: "rejects oversized binding limit", query: eventrule.BindingListRequest{Limit: int(tooLarge)}, wantErr: "limit must not exceed"},
		)
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			query := test.query
			if query.Limit == 0 {
				query.Limit = 10
			}
			rows, total, err := bindings.ListBindings(ctx, query)
			if test.wantErr != "" {
				require.ErrorContains(t, err, test.wantErr)
				require.Empty(t, rows)
				require.Zero(t, total)
				return
			}
			require.NoError(t, err)
			require.Equal(t, test.total, total)
			require.Len(t, rows, len(test.want))
			if len(test.want) > 0 {
				require.Equal(t, test.want, rows)
			}
		})
	}
	bound := true
	unbound := false
	for _, test := range []struct {
		name  string
		bound *bool
		ids   []uuid.UUID
		limit int
	}{
		{name: "omitted binding filter", ids: []uuid.UUID{first.ID, second.ID}},
		{name: "bound policies", bound: &bound, ids: []uuid.UUID{first.ID}},
		{name: "unbound policies", bound: &unbound, ids: []uuid.UUID{second.ID}},
		{name: "unbound filter precedes pagination", bound: &unbound, ids: []uuid.UUID{second.ID}, limit: 1},
	} {
		t.Run(test.name, func(t *testing.T) {
			limit := test.limit
			if limit == 0 {
				limit = 10
			}
			page, err := rules.List(ctx, eventrule.RuleListRequest{Filter: eventrule.RuleFilter{Bound: test.bound, EventType: &first.EventType}, Limit: limit})
			require.NoError(t, err)
			require.Equal(t, len(test.ids), page.Total)
			ids := make([]uuid.UUID, 0, len(page.Rules))
			for _, rule := range page.Rules {
				ids = append(ids, rule.ID)
				require.False(t, rule.Enabled)
			}
			require.ElementsMatch(t, test.ids, ids)
		})
	}
	replacement, replacementCreated, err := bindings.Bind(ctx, eventrule.Binding{ID: uuid.New(), RuleID: second.ID, EventType: second.EventType, Scope: rack}, rows[1].Revision)
	require.NoError(t, err)
	require.False(t, replacementCreated)
	require.Equal(t, rows[1].ID, replacement.ID)
	retained, err := bindings.GetForScope(ctx, first.EventType, site)
	require.NoError(t, err)
	require.Equal(t, first.ID, retained.RuleID)
	rows, total, err = bindings.ListBindings(ctx, eventrule.BindingListRequest{RuleID: second.ID, Offset: 100, Limit: 1})
	require.NoError(t, err)
	require.Empty(t, rows)
	require.Equal(t, 1, total)
	require.NoError(t, bindings.Unbind(ctx, first.EventType, site, first.ID, 0))
	require.NoError(t, rules.Delete(ctx, first.ID))
	_, err = rules.GetByID(ctx, second.ID)
	require.NoError(t, err)
}

func testBindingDeletionRace(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	rules, bindings := factory(t)
	rule := newRule("test.event")
	created, err := rules.Create(t.Context(), rule)
	require.NoError(t, err)
	before := created.Clone()
	binding := newBinding(rule, eventrule.Scope{Type: eventrule.ScopeTypeSite})
	ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancel()
	start := make(chan struct{})
	put := make(chan error, 1)
	deleted := make(chan error, 1)
	go func() { <-start; _, _, err := bindings.Bind(ctx, binding, 0); put <- err }()
	go func() { <-start; deleted <- rules.Delete(ctx, rule.ID) }()
	close(start)
	putErr, err := receiveRaceResult(ctx, put)
	require.NoError(t, err, "binding creation did not complete")
	deleteErr, err := receiveRaceResult(ctx, deleted)
	require.NoError(t, err, "policy deletion did not complete")
	readCtx, cancelRead := context.WithTimeout(t.Context(), 10*time.Second)
	defer cancelRead()
	persisted, ruleErr := rules.GetByID(readCtx, rule.ID)
	found, bindingErr := bindings.GetForScope(readCtx, rule.EventType, binding.Scope)
	require.NoError(t, bindingErr)
	if putErr == nil {
		require.ErrorIs(t, deleteErr, eventrule.ErrBindingConflict)
		require.NoError(t, ruleErr)
		require.Equal(t, &before, persisted)
		require.NotNil(t, found)
		require.Positive(t, found.Revision)
		binding.Revision = found.Revision
		require.Equal(t, &binding, found)
	} else {
		require.NoError(t, deleteErr)
		require.ErrorIs(t, putErr, eventrule.ErrRuleNotFound)
		require.ErrorIs(t, ruleErr, eventrule.ErrRuleNotFound)
		require.Nil(t, found)
	}
}

func testUnbind(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	for _, scope := range []eventrule.Scope{{Type: eventrule.ScopeTypeSite}, {Type: eventrule.ScopeTypeRack, ID: uuid.New()}} {
		t.Run(string(scope.Type), func(t *testing.T) {
			rules, bindings := factory(t, scope.ID)
			ctx := t.Context()
			first := createRule(t, ctx, rules, "test.event")
			second := createRule(t, ctx, rules, "test.event")
			other := createRule(t, ctx, rules, "test.other")
			created, _, err := bindings.Bind(ctx, newBinding(first, scope), 0)
			require.NoError(t, err)
			require.NotNil(t, created)
			require.Positive(t, created.Revision)
			initial := *created
			otherBinding, _, err := bindings.Bind(ctx, newBinding(other, scope), 0)
			require.NoError(t, err)
			require.NotNil(t, otherBinding)
			require.Positive(t, otherBinding.Revision)
			otherBefore := *otherBinding
			for _, test := range []struct {
				name     string
				ruleID   uuid.UUID
				revision int64
				wantErr  error
			}{
				{name: "wrong policy without revision", ruleID: second.ID, wantErr: eventrule.ErrBindingRuleMismatch},
				{name: "wrong policy with matching revision", ruleID: second.ID, revision: initial.Revision, wantErr: eventrule.ErrBindingRuleMismatch},
				{name: "negative revision", ruleID: first.ID, revision: -1, wantErr: eventrule.ErrInvalidRuleInput},
			} {
				t.Run(test.name, func(t *testing.T) {
					err := bindings.Unbind(ctx, first.EventType, scope, test.ruleID, test.revision)
					require.ErrorIs(t, err, test.wantErr)
					retained, err := bindings.GetForScope(ctx, first.EventType, scope)
					require.NoError(t, err)
					require.Equal(t, &initial, retained, "a rejected deletion must preserve the entire binding")
					retained, err = bindings.GetForScope(ctx, other.EventType, scope)
					require.NoError(t, err)
					require.Equal(t, &otherBefore, retained)
				})
			}

			replaced, _, err := bindings.Bind(ctx, newBinding(second, scope), initial.Revision)
			require.NoError(t, err)
			require.NotNil(t, replaced)
			replacedBefore := *replaced
			require.ErrorIs(t, bindings.Unbind(ctx, first.EventType, scope, first.ID, 0), eventrule.ErrBindingRuleMismatch)
			retained, err := bindings.GetForScope(ctx, first.EventType, scope)
			require.NoError(t, err)
			require.Equal(t, &replacedBefore, retained)
			t.Run("revision-only stale assignment", func(t *testing.T) {
				require.Greater(t, replacedBefore.Revision, initial.Revision)
				err := bindings.Unbind(ctx, first.EventType, scope, uuid.Nil, initial.Revision)
				require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
				retained, err := bindings.GetForScope(ctx, first.EventType, scope)
				require.NoError(t, err)
				require.Equal(t, &replacedBefore, retained)
			})
			require.NoError(t, bindings.Unbind(ctx, second.EventType, scope, second.ID, 0))
			retained, err = bindings.GetForScope(ctx, second.EventType, scope)
			require.NoError(t, err)
			require.Nil(t, retained)
			require.ErrorIs(t, bindings.Unbind(ctx, second.EventType, scope, second.ID, 0), eventrule.ErrBindingNotFound)
			retained, err = bindings.GetForScope(ctx, other.EventType, scope)
			require.NoError(t, err)
			require.Equal(t, &otherBefore, retained, "deletion must not remove another event type's binding")

			created, _, err = bindings.Bind(ctx, newBinding(first, scope), 0)
			require.NoError(t, err)
			_, _, err = bindings.Bind(ctx, newBinding(second, scope), created.Revision)
			require.NoError(t, err)
			require.NoError(t, bindings.Unbind(ctx, first.EventType, scope, uuid.Nil, 0))
			retained, err = bindings.GetForScope(ctx, first.EventType, scope)
			require.NoError(t, err)
			require.Nil(t, retained)
			require.ErrorIs(t, bindings.Unbind(ctx, first.EventType, scope, uuid.Nil, 0), eventrule.ErrBindingNotFound)

			created, _, err = bindings.Bind(ctx, newBinding(first, scope), 0)
			require.NoError(t, err)
			require.NotNil(t, created)
			require.NoError(t, bindings.Unbind(ctx, first.EventType, scope, uuid.Nil, created.Revision))
			retained, err = bindings.GetForScope(ctx, first.EventType, scope)
			require.NoError(t, err)
			require.Nil(t, retained, "a matching revision authorizes deletion without a policy precondition")
			retained, err = bindings.GetForScope(ctx, other.EventType, scope)
			require.NoError(t, err)
			require.Equal(t, &otherBefore, retained)
		})
	}
}

func testConditionalUnbindReplacementRace(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	for _, scope := range []eventrule.Scope{{Type: eventrule.ScopeTypeSite}, {Type: eventrule.ScopeTypeRack, ID: uuid.New()}} {
		t.Run(string(scope.Type), func(t *testing.T) {
			rules, bindings := factory(t, scope.ID)
			ctx := t.Context()
			first := createRule(t, ctx, rules, "test.event")
			second := createRule(t, ctx, rules, "test.event")
			created, _, err := bindings.Bind(ctx, newBinding(first, scope), 0)
			require.NoError(t, err)
			raceCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
			defer cancel()
			start := make(chan struct{})
			put := make(chan error, 1)
			deleted := make(chan error, 1)
			var putResult *eventrule.Binding
			var putCreated bool
			go func() {
				<-start
				result, wasCreated, err := bindings.Bind(raceCtx, newBinding(second, scope), created.Revision)
				putResult, putCreated = result, wasCreated
				put <- err
			}()
			go func() {
				<-start
				deleted <- bindings.Unbind(raceCtx, first.EventType, scope, first.ID, 0)
			}()
			close(start)
			putErr, err := receiveRaceResult(raceCtx, put)
			require.NoError(t, err, "binding replacement did not complete")
			deleteErr, err := receiveRaceResult(raceCtx, deleted)
			require.NoError(t, err, "binding deletion did not complete")
			readCtx, cancelRead := context.WithTimeout(t.Context(), 10*time.Second)
			defer cancelRead()
			retained, err := bindings.GetForScope(readCtx, first.EventType, scope)
			require.NoError(t, err)
			if deleteErr == nil {
				require.ErrorIs(t, putErr, eventrule.ErrBindingRevisionMismatch)
				require.Nil(t, putResult)
				require.False(t, putCreated)
				require.Nil(t, retained)
			} else {
				require.NoError(t, putErr)
				require.ErrorIs(t, deleteErr, eventrule.ErrBindingRuleMismatch)
				require.NotNil(t, putResult)
				require.False(t, putCreated)
				require.Equal(t, putResult, retained)
				require.Equal(t, second.ID, retained.RuleID)
			}
		})
	}
}

func testUniqueRuleNames(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	for _, tc := range []struct {
		name   string
		change func(*eventrule.Rule)
	}{
		{name: "identical definition"},
		{name: "different enabled state", change: func(r *eventrule.Rule) { r.Enabled = !r.Enabled }},
		{name: "different event type", change: func(r *eventrule.Rule) { r.EventType = "other.event" }},
		{name: "different action", change: func(r *eventrule.Rule) { r.Policy.Actions[0].Spec = &eventrule.Noop{Reason: "different"} }},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rules, _ := factory(t)
			existing := createRule(t, t.Context(), rules, "test.event")
			duplicate := existing.Clone()
			duplicate.ID = uuid.New()
			if tc.change != nil {
				tc.change(&duplicate)
			}
			_, err := rules.Create(t.Context(), &duplicate)
			require.ErrorIs(t, err, eventrule.ErrRuleNameConflict)
			var conflict *eventrule.RuleNameConflictError
			require.ErrorAs(t, err, &conflict)
			require.Equal(t, existing.ID, conflict.ID)
			persisted, err := rules.GetByID(t.Context(), existing.ID)
			require.NoError(t, err)
			require.Equal(t, existing, persisted)
			_, err = rules.GetByID(t.Context(), duplicate.ID)
			require.ErrorIs(t, err, eventrule.ErrRuleNotFound)
		})
	}
	t.Run("case-sensitive lookup and name reuse", func(t *testing.T) {
		rules, _ := factory(t)
		existing := createRule(t, t.Context(), rules, "test.event")
		duplicate := existing.Clone()
		duplicate.ID = uuid.New()

		// Exact filtering combines with other predicates and keeps totals on empty pages.
		otherEnabled := !existing.Enabled
		for _, query := range []struct {
			name                string
			filter              eventrule.RuleFilter
			offset, total, rows int
		}{
			{name: "exact", filter: eventrule.RuleFilter{Name: &existing.Name}, total: 1, rows: 1},
			{name: "beyond last page", filter: eventrule.RuleFilter{Name: &existing.Name}, offset: 1, total: 1},
			{name: "AND enabled", filter: eventrule.RuleFilter{Name: &existing.Name, Enabled: &otherEnabled}},
		} {
			t.Run(query.name, func(t *testing.T) {
				page, err := rules.List(t.Context(), eventrule.RuleListRequest{Filter: query.filter, Offset: query.offset, Limit: 1})
				require.NoError(t, err)
				require.Equal(t, query.total, page.Total)
				require.Len(t, page.Rules, query.rows)
				if query.rows > 0 {
					require.Equal(t, existing.ID, page.Rules[0].ID)
				}
			})
		}
		differentCase := existing.Clone()
		differentCase.ID = uuid.New()
		differentCase.Name = strings.ToUpper(existing.Name)
		_, err := rules.Create(t.Context(), &differentCase)
		require.NoError(t, err)
		page, err := rules.List(t.Context(), eventrule.RuleListRequest{Filter: eventrule.RuleFilter{Name: &existing.Name}, Limit: 10})
		require.NoError(t, err)
		require.Equal(t, 1, page.Total)
		require.Len(t, page.Rules, 1)
		require.Equal(t, existing.ID, page.Rules[0].ID)
		require.NoError(t, rules.Delete(t.Context(), existing.ID))
		recreated, err := rules.Create(t.Context(), &duplicate)
		require.NoError(t, err)
		require.Equal(t, duplicate.ID, recreated.ID)
	})
	t.Run("concurrent creates", func(t *testing.T) {
		rules, _ := factory(t)
		ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
		defer cancel()
		first := newRule("test.event")
		second := first.Clone()
		second.ID = uuid.New()
		type result struct {
			rule *eventrule.Rule
			err  error
		}
		results := make(chan result, 2)
		start := make(chan struct{})
		for _, rule := range []*eventrule.Rule{first, &second} {
			go func() {
				<-start
				created, err := rules.Create(ctx, rule)
				results <- result{created, err}
			}()
		}
		close(start)
		var winner *eventrule.Rule
		var conflict *eventrule.RuleNameConflictError
		for range 2 {
			result, err := receiveRaceResult(ctx, results)
			require.NoError(t, err, "concurrent creation did not complete")
			if result.err == nil {
				require.Nil(t, winner)
				winner = result.rule
			} else {
				require.ErrorAs(t, result.err, &conflict)
			}
		}
		require.NotNil(t, winner)
		require.NotNil(t, conflict)
		require.Equal(t, winner.ID, conflict.ID)
		readCtx, cancelRead := context.WithTimeout(t.Context(), 10*time.Second)
		defer cancelRead()
		page, err := rules.List(readCtx, eventrule.RuleListRequest{Limit: 10})
		require.NoError(t, err)
		require.Equal(t, 1, page.Total)
	})
}

func testBindingUUIDCollisions(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	for _, test := range []struct {
		name    string
		replace bool
	}{
		{name: "creation rejects another slot UUID"},
		{name: "replacement reuses target slot UUID", replace: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			ctx := t.Context()
			rack := eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: uuid.New()}
			rules, bindings := factory(t, rack.ID)
			first := createRule(t, ctx, rules, "test.event")
			second := createRule(t, ctx, rules, first.EventType)
			site := eventrule.Scope{Type: eventrule.ScopeTypeSite}
			original, _, err := bindings.Bind(ctx, newBinding(first, site), 0)
			require.NoError(t, err)
			var previous *eventrule.Binding
			var revision int64
			if test.replace {
				previous, _, err = bindings.Bind(ctx, newBinding(first, rack), 0)
				require.NoError(t, err)
				revision = previous.Revision
			}
			input := newBinding(second, rack)
			input.ID = original.ID
			result, resultCreated, err := bindings.Bind(ctx, input, revision)
			if test.replace {
				require.NoError(t, err)
				require.False(t, resultCreated)
				require.Equal(t, previous.ID, result.ID)
				require.Equal(t, second.ID, result.RuleID)
				require.Greater(t, result.Revision, revision)
			} else {
				require.Error(t, err)
				require.Nil(t, result)
				require.False(t, resultCreated)
			}
			retained, err := bindings.GetForScope(ctx, first.EventType, site)
			require.NoError(t, err)
			require.Equal(t, original, retained)
			current, err := bindings.GetForScope(ctx, first.EventType, rack)
			require.NoError(t, err)
			if test.replace {
				require.Equal(t, result, current)
			} else {
				require.Nil(t, current, "a UUID collision must leave the destination slot empty")
			}
		})
	}
}

func testBindingRevisions(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	for _, scopeType := range []eventrule.ScopeType{eventrule.ScopeTypeSite, eventrule.ScopeTypeRack} {
		t.Run(string(scopeType), func(t *testing.T) {
			ctx := t.Context()
			rackID := uuid.New()
			rules, bindings := factory(t, rackID)
			first := createRule(t, ctx, rules, "test.event")
			second := createRule(t, ctx, rules, "test.event")
			scope := eventrule.Scope{Type: scopeType}
			otherScope := eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rackID}
			if scopeType == eventrule.ScopeTypeRack {
				scope.ID = rackID
				otherScope = eventrule.Scope{Type: eventrule.ScopeTypeSite}
			}
			input := newBinding(first, scope)
			input.Revision = math.MaxInt64
			created, _, err := bindings.Bind(ctx, input, 0)
			require.NoError(t, err)
			require.Positive(t, created.Revision)
			require.NotEqual(t, input.Revision, created.Revision)
			initial := *created
			for _, policy := range []*eventrule.Rule{first, second} {
				rejected, rejectedCreated, err := bindings.Bind(ctx, newBinding(policy, scope), 0)
				require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch, "an occupied slot requires a revision, including for a no-op")
				require.Nil(t, rejected)
				require.False(t, rejectedCreated)
				retained, err := bindings.GetForScope(ctx, first.EventType, scope)
				require.NoError(t, err)
				require.Equal(t, &initial, retained)
			}
			rejected, rejectedCreated, err := bindings.Bind(ctx, newBinding(first, otherScope), initial.Revision)
			require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch, "a supplied revision cannot create a binding")
			require.Nil(t, rejected)
			require.False(t, rejectedCreated)
			for _, target := range []eventrule.Scope{scope, otherScope} {
				rejected, rejectedCreated, err := bindings.Bind(ctx, newBinding(first, target), -1)
				require.ErrorIs(t, err, eventrule.ErrInvalidRuleInput, "negative revisions cannot create or replace bindings")
				require.Nil(t, rejected)
				require.False(t, rejectedCreated)
				retained, err := bindings.GetForScope(ctx, first.EventType, target)
				require.NoError(t, err)
				if target == scope {
					require.Equal(t, &initial, retained)
				} else {
					require.Nil(t, retained)
				}
			}
			first, err = rules.Update(ctx, first.ID, eventrule.RuleUpdate{Enabled: new(true)})
			require.NoError(t, err)
			policiesBefore := []eventrule.Rule{first.Clone(), second.Clone()}
			state, err := bindings.GetForScope(ctx, first.EventType, scope)
			require.NoError(t, err)
			require.Equal(t, initial.Revision, state.Revision, "policy state does not modify the binding")
			unrelated, _, err := bindings.Bind(ctx, newBinding(first, otherScope), 0)
			require.NoError(t, err)
			require.Greater(t, unrelated.Revision, initial.Revision, "one allocator serves all bindings")
			unchanged, unchangedCreated, err := bindings.Bind(ctx, newBinding(first, scope), initial.Revision)
			require.NoError(t, err)
			require.Equal(t, &initial, unchanged)
			require.False(t, unchangedCreated)
			replaced, _, err := bindings.Bind(ctx, newBinding(second, scope), initial.Revision)
			require.NoError(t, err)
			require.Equal(t, initial.ID, replaced.ID)
			require.Greater(t, replaced.Revision, unrelated.Revision)
			rejected, rejectedCreated, err = bindings.Bind(ctx, newBinding(first, scope), initial.Revision)
			require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
			require.Nil(t, rejected)
			require.False(t, rejectedCreated)
			restored, _, err := bindings.Bind(ctx, newBinding(first, scope), replaced.Revision)
			require.NoError(t, err)
			require.Greater(t, restored.Revision, replaced.Revision)
			for _, expected := range policiesBefore {
				retained, err := rules.GetByID(ctx, expected.ID)
				require.NoError(t, err)
				require.Equal(t, &expected, retained, "binding no-ops and replacements must preserve both policies")
			}
			rejected, rejectedCreated, err = bindings.Bind(ctx, newBinding(first, scope), initial.Revision)
			require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch, "stale no-op requests must also fail")
			require.Nil(t, rejected)
			require.False(t, rejectedCreated)
			err = bindings.Unbind(ctx, first.EventType, scope, first.ID, initial.Revision)
			require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
			stored, err := bindings.GetForScope(ctx, first.EventType, scope)
			require.NoError(t, err)
			require.Equal(t, restored, stored)
			require.NoError(t, bindings.Unbind(ctx, first.EventType, scope, first.ID, stored.Revision))
			recreated, _, err := bindings.Bind(ctx, newBinding(first, scope), 0)
			require.NoError(t, err)
			require.Greater(t, recreated.Revision, stored.Revision)
			require.NotEqual(t, stored.ID, recreated.ID)
			err = bindings.Unbind(ctx, first.EventType, scope, first.ID, stored.Revision)
			require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
			retained, err := bindings.GetForScope(ctx, first.EventType, otherScope)
			require.NoError(t, err)
			require.Equal(t, unrelated, retained)

			// Both conditional mutations observe one revision; only one may succeed.
			revision := recreated.Revision
			type outcome struct {
				put bool
				err error
			}
			start := make(chan struct{})
			done := make(chan outcome, 2)
			raceCtx, cancel := context.WithTimeout(ctx, 10*time.Second)
			defer cancel()
			go func() {
				<-start
				_, _, err := bindings.Bind(raceCtx, newBinding(second, scope), revision)
				done <- outcome{put: true, err: err}
			}()
			go func() {
				<-start
				err := bindings.Unbind(raceCtx, first.EventType, scope, first.ID, revision)
				done <- outcome{err: err}
			}()
			close(start)
			var winner outcome
			successes := 0
			for range 2 {
				result, err := receiveRaceResult(raceCtx, done)
				require.NoError(t, err, "conditional mutations did not complete")
				if result.err == nil {
					winner = result
					successes++
				} else {
					require.ErrorIs(t, result.err, eventrule.ErrBindingRevisionMismatch)
				}
			}
			require.Equal(t, 1, successes)
			readCtx, cancelRead := context.WithTimeout(t.Context(), 10*time.Second)
			defer cancelRead()
			stored, err = bindings.GetForScope(readCtx, first.EventType, scope)
			require.NoError(t, err)
			if winner.put {
				require.NotNil(t, stored)
				require.Equal(t, second.ID, stored.RuleID)
				require.Greater(t, stored.Revision, revision)
			} else {
				require.Nil(t, stored)
			}
		})
	}
}

// Two creation requests cannot replace one another, regardless of their order.
func testBindingCreationRace(t *testing.T, factory RuleBindingFactory) {
	t.Helper()
	for _, scopeType := range []eventrule.ScopeType{eventrule.ScopeTypeSite, eventrule.ScopeTypeRack} {
		t.Run(string(scopeType), func(t *testing.T) {
			scope := eventrule.Scope{Type: scopeType}
			if scopeType == eventrule.ScopeTypeRack {
				scope.ID = uuid.New()
			}
			rules, bindings := factory(t, scope.ID)
			first := createRule(t, t.Context(), rules, "test.event")
			second := createRule(t, t.Context(), rules, "test.event")
			type outcome struct {
				result  *eventrule.Binding
				created bool
				err     error
			}
			ctx, cancel := context.WithTimeout(t.Context(), 10*time.Second)
			defer cancel()
			start := make(chan struct{})
			done := make(chan outcome, 2)
			for _, policy := range []*eventrule.Rule{first, second} {
				go func() {
					<-start
					result, created, err := bindings.Bind(ctx, newBinding(policy, scope), 0)
					done <- outcome{result: result, created: created, err: err}
				}()
			}
			close(start)
			var winner *eventrule.Binding
			successes := 0
			for range 2 {
				result, err := receiveRaceResult(ctx, done)
				require.NoError(t, err, "binding creations did not complete")
				if result.err == nil {
					require.NotNil(t, result.result)
					require.True(t, result.created)
					winner = result.result
					successes++
				} else {
					require.ErrorIs(t, result.err, eventrule.ErrBindingRevisionMismatch)
					require.Nil(t, result.result)
					require.False(t, result.created)
				}
			}
			require.Equal(t, 1, successes)
			readCtx, cancelRead := context.WithTimeout(t.Context(), 10*time.Second)
			defer cancelRead()
			stored, err := bindings.GetForScope(readCtx, first.EventType, scope)
			require.NoError(t, err)
			require.Equal(t, winner, stored)
		})
	}
}
