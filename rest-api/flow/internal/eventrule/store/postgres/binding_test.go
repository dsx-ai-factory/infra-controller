// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package postgres

import (
	"context"
	"database/sql"
	"strings"
	"testing"
	"time"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/migrations"
	dbmodel "github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	inventorystore "github.com/NVIDIA/infra-controller/rest-api/flow/internal/inventory/store"
	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
)

type bindingListSnapshotContextKey struct{}

type bindingListCountHook struct {
	afterCount func() error
	countDone  chan struct{}
	err        error
}

func (h *bindingListCountHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if ctx.Value(bindingListSnapshotContextKey{}) != nil &&
		strings.Contains(event.Query, `"event_rule_bindings"`) &&
		!strings.HasPrefix(event.Query, "SELECT count(*)") {
		// Bun can dispatch ScanAndCount's queries concurrently. Hold the page
		// query until the count and the independent writer have finished.
		select {
		case <-h.countDone:
		case <-ctx.Done():
		}
	}
	return ctx
}

func (h *bindingListCountHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	if ctx.Value(bindingListSnapshotContextKey{}) == nil ||
		!strings.Contains(event.Query, `"event_rule_bindings"`) ||
		!strings.HasPrefix(event.Query, "SELECT count(*)") {
		return
	}
	defer close(h.countDone)
	h.err = event.Err
	if h.err == nil {
		h.err = h.afterCount()
	}
}

func TestStore_ListBindings(t *testing.T) {
	t.Run("first matching binding commits between count and page", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
		defer cancel()
		store := newTestStore(t)
		rule, err := store.Create(ctx, &eventrule.Rule{
			ID:        uuid.New(),
			Origin:    eventrule.RuleOriginPersisted,
			Name:      "binding snapshot policy",
			EventType: "test.event",
			Policy: eventrule.Policy{Actions: []eventrule.Action{
				{Name: "noop", Spec: &eventrule.Noop{}},
			}},
		})
		require.NoError(t, err)
		binding := eventrule.Binding{
			ID:        uuid.New(),
			RuleID:    rule.ID,
			EventType: rule.EventType,
			Scope:     eventrule.Scope{Type: eventrule.ScopeTypeSite},
		}
		hook := &bindingListCountHook{
			countDone: make(chan struct{}),
			afterCount: func() error {
				// Use an untagged context so the writer's queries bypass the
				// page-query gate and commit on a separate connection.
				_, _, err := store.Bind(ctx, binding, 0)
				return err
			},
		}
		store.pg.DB.AddQueryHook(hook)
		request := eventrule.BindingListRequest{RuleID: rule.ID, Limit: 1}
		listCtx := context.WithValue(ctx, bindingListSnapshotContextKey{}, true)
		rows, total, err := store.ListBindings(listCtx, request)
		require.NoError(t, err)
		select {
		case <-hook.countDone:
		default:
			t.Fatal("binding creation must commit between the count and page queries")
		}
		require.NoError(t, hook.err)
		require.Zero(t, total)
		require.Empty(t, rows)

		next, total, err := store.ListBindings(ctx, request)
		require.NoError(t, err)
		require.Equal(t, 1, total)
		require.Len(t, next, 1)
		require.Positive(t, next[0].Revision)
		binding.Revision = next[0].Revision
		require.Equal(t, []eventrule.Binding{binding}, next)
	})
}

type bindingWriter func(context.Context, *Store, eventrule.Binding) error

type bindingUpdateHook func()

func (hook bindingUpdateHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if strings.HasPrefix(event.Query, `UPDATE "event_rule_bindings"`) {
		hook()
	}
	return ctx
}

func (bindingUpdateHook) AfterQuery(context.Context, *bun.QueryEvent) {}

type bindingDeleteHook func()

func (hook bindingDeleteHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if strings.HasPrefix(event.Query, `DELETE FROM "event_rule_bindings"`) {
		hook()
	}
	return ctx
}

func (bindingDeleteHook) AfterQuery(context.Context, *bun.QueryEvent) {}

func TestStore_Unbind(t *testing.T) {
	for _, test := range []struct {
		name    string
		cascade bool
		reuseID bool
	}{
		{name: "cascade after binding validation", cascade: true},
		{name: "Rack cleanup and UUID reuse without expected revision", reuseID: true},
		{name: "delete cancellation is not binding not found"},
	} {
		t.Run(test.name, func(t *testing.T) {
			store := newTestStore(t)
			ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
			defer cancel()
			rule, err := store.Create(ctx, &eventrule.Rule{
				ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: "current policy", EventType: "test.event",
				Policy: eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{}}}},
			})
			require.NoError(t, err)
			scope := eventrule.Scope{Type: eventrule.ScopeTypeSite}
			if test.reuseID {
				rack := &dbmodel.Rack{ID: uuid.New(), Name: "unbind UUID reuse rack"}
				require.NoError(t, rack.Create(ctx, store.pg.DB))
				scope = eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rack.ID}
			}
			created, _, err := store.Bind(ctx, eventrule.Binding{
				ID: uuid.New(), RuleID: rule.ID, EventType: rule.EventType, Scope: scope,
			}, 0)
			require.NoError(t, err)
			binding := created
			unbindCtx, cancelUnbind := context.WithCancel(ctx)
			defer cancelUnbind()
			var cascadeErr error
			var reused *eventrule.Binding
			fired := false
			store.pg.DB.AddQueryHook(bindingDeleteHook(func() {
				if fired {
					// The inventory cleanup also deletes binding rows; let that
					// nested query proceed without repeating the interleaving.
					return
				}
				fired = true
				if test.reuseID {
					cascadeErr = inventorystore.NewPostgres(store.pg).DeleteRack(ctx, scope.ID)
					if cascadeErr == nil {
						// A Site assignment uses another scope lock and can reuse
						// the removed UUID while retaining the same policy.
						reused, _, cascadeErr = store.Bind(ctx, eventrule.Binding{
							ID: binding.ID, RuleID: rule.ID, EventType: rule.EventType, Scope: eventrule.Scope{Type: eventrule.ScopeTypeSite},
						}, 0)
					}
				} else if test.cascade {
					// Simulate an out-of-band parent deletion and its database FK
					// cascade. The public policy-delete path rejects bound rules.
					_, cascadeErr = store.pg.DB.NewDelete().Model((*dbmodel.EventRule)(nil)).Where("id = ?", rule.ID).Exec(ctx)
				} else {
					cancelUnbind()
				}
			}))
			expectedRevision := binding.Revision
			if test.reuseID {
				// Omitting the caller precondition must still protect the exact
				// binding found in the requested Rack slot.
				expectedRevision = 0
			}
			err = store.Unbind(unbindCtx, binding.EventType, binding.Scope, binding.RuleID, expectedRevision)
			require.True(t, fired, "the DELETE must be reached after binding validation")
			require.NoError(t, cascadeErr)
			if test.cascade || test.reuseID {
				require.ErrorIs(t, err, eventrule.ErrBindingNotFound)
			} else {
				require.ErrorIs(t, err, context.Canceled)
			}
			stored, err := store.GetForScope(ctx, binding.EventType, binding.Scope)
			require.NoError(t, err)
			if test.cascade || test.reuseID {
				require.Nil(t, stored)
			} else {
				require.Equal(t, binding, stored, "failed DELETE must preserve the original assignment")
			}
			if test.cascade {
				_, err = store.GetByID(ctx, rule.ID)
				require.ErrorIs(t, err, eventrule.ErrRuleNotFound)
			} else if test.reuseID {
				require.NotNil(t, reused)
				require.Greater(t, reused.Revision, binding.Revision)
				stored, err = store.GetForScope(ctx, binding.EventType, reused.Scope)
				require.NoError(t, err)
				require.Equal(t, reused, stored, "Rack unbind must preserve the recreated Site assignment")
				storedRule, err := store.GetByID(ctx, rule.ID)
				require.NoError(t, err)
				require.Equal(t, rule, storedRule)
			}
		})
	}
}

func TestStore_Bind(t *testing.T) {
	t.Run("revisions remain conditional after rollback and re-upgrade", func(t *testing.T) {
		store := newTestStore(t)
		ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
		defer cancel()

		rules := make([]*eventrule.Rule, 0, 2)
		for _, name := range []string{"original policy", "replacement policy"} {
			rule, err := store.Create(ctx, &eventrule.Rule{
				ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: name, EventType: "test.event",
				Policy: eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{}}}},
			})
			require.NoError(t, err)
			rules = append(rules, rule)
		}
		eventType := rules[0].EventType
		scope := eventrule.Scope{Type: eventrule.ScopeTypeSite}
		request := eventrule.Binding{ID: uuid.New(), RuleID: rules[0].ID, EventType: eventType, Scope: scope}
		observed, created, err := store.Bind(ctx, request, 0)
		require.NoError(t, err)
		require.True(t, created)
		require.NotNil(t, observed)

		// Roll back the shipped migration and let a predecessor writer change
		// the assignment without revisions, then restore revision support.
		appliedAt := time.Now().UTC().Add(time.Hour)
		_, err = store.pg.DB.ExecContext(ctx, "UPDATE migrations SET applied_date=? WHERE id='20261214224802'", appliedAt)
		require.NoError(t, err)
		require.NoError(t, migrations.RollbackWithDB(ctx, store.pg.DB, appliedAt.Add(-time.Minute)))
		_, err = store.pg.DB.ExecContext(ctx, "UPDATE event_rule_bindings SET rule_id=? WHERE id=?", rules[1].ID, observed.ID)
		require.NoError(t, err)
		require.NoError(t, migrations.MigrateWithDB(ctx, store.pg.DB, migrations.MigrateOptions{}))
		refreshed, err := store.GetForScope(ctx, eventType, scope)
		require.NoError(t, err)
		require.NotNil(t, refreshed)
		require.Equal(t, rules[1].ID, refreshed.RuleID)
		require.Greater(t, refreshed.Revision, observed.Revision)

		// A request saved before rollback cannot replace or delete the newer
		// assignment, even though the binding UUID is unchanged.
		binding, created, err := store.Bind(ctx, request, observed.Revision)
		require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
		require.Nil(t, binding)
		require.False(t, created)
		err = store.Unbind(ctx, eventType, scope, uuid.Nil, observed.Revision)
		require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
		current, err := store.GetForScope(ctx, eventType, scope)
		require.NoError(t, err)
		require.Equal(t, refreshed, current)

		// Fresh revisions must still authorize real mutations after re-upgrade.
		binding, created, err = store.Bind(ctx, request, refreshed.Revision)
		require.NoError(t, err)
		require.NotNil(t, binding)
		require.False(t, created)
		require.Equal(t, rules[0].ID, binding.RuleID)
		require.Greater(t, binding.Revision, refreshed.Revision)
		current, err = store.GetForScope(ctx, eventType, scope)
		require.NoError(t, err)
		require.Equal(t, binding, current)
		require.NoError(t, store.Unbind(ctx, eventType, scope, rules[0].ID, current.Revision))
		current, err = store.GetForScope(ctx, eventType, scope)
		require.NoError(t, err)
		require.Nil(t, current)
	})

	testBindingRackRemoval(t, func(ctx context.Context, store *Store, binding eventrule.Binding) error {
		_, _, err := store.Bind(ctx, binding, 0)
		return err
	})
	for _, test := range []struct {
		name    string
		cascade bool
		reuseID bool
	}{
		{name: "cascade after revision validation", cascade: true},
		{name: "cascade and UUID reuse in another scope", cascade: true, reuseID: true},
		{name: "update cancellation is not a revision mismatch"},
	} {
		t.Run(test.name, func(t *testing.T) {
			store := newTestStore(t)
			ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
			defer cancel()
			names := []string{"current policy", "destination policy"}
			var reusedScope eventrule.Scope
			if test.reuseID {
				names = append(names, "unrelated policy")
				rack := &dbmodel.Rack{ID: uuid.New(), Name: "UUID reuse rack"}
				require.NoError(t, rack.Create(ctx, store.pg.DB))
				reusedScope = eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rack.ID}
			}
			rules := make([]*eventrule.Rule, 0, len(names))
			for _, name := range names {
				rule, err := store.Create(ctx, &eventrule.Rule{
					ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: name, EventType: "test.event",
					Policy: eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{}}}},
				})
				require.NoError(t, err)
				rules = append(rules, rule)
			}
			binding := eventrule.Binding{ID: uuid.New(), RuleID: rules[0].ID, EventType: rules[0].EventType, Scope: eventrule.Scope{Type: eventrule.ScopeTypeSite}}
			created, _, err := store.Bind(ctx, binding, 0)
			require.NoError(t, err)
			replacement := binding
			replacement.RuleID = rules[1].ID
			putCtx, cancelPut := context.WithCancel(ctx)
			defer cancelPut()
			var cascadeErr error
			var reused *eventrule.Binding
			fired := false
			store.pg.DB.AddQueryHook(bindingUpdateHook(func() {
				fired = true
				if test.cascade {
					// Exercise the database boundary with an out-of-band parent
					// deletion. Public policy deletion rejects bound rules, but
					// a raw SQL delete can still trigger the existing FK cascade.
					_, cascadeErr = store.pg.DB.NewDelete().Model((*dbmodel.EventRule)(nil)).Where("id = ?", rules[0].ID).Exec(ctx)
					if cascadeErr == nil && test.reuseID {
						// A new Rack assignment uses different scope and policy
						// locks, so it can reuse the deleted UUID before the UPDATE.
						reused, _, cascadeErr = store.Bind(ctx, eventrule.Binding{
							ID: binding.ID, RuleID: rules[2].ID, EventType: binding.EventType, Scope: reusedScope,
						}, 0)
					}
				} else {
					cancelPut()
				}
			}))
			result, wasCreated, err := store.Bind(putCtx, replacement, created.Revision)
			require.True(t, fired, "the replacement UPDATE must be reached after revision validation")
			require.NoError(t, cascadeErr)
			if test.cascade {
				require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
			} else {
				require.ErrorIs(t, err, context.Canceled)
			}
			require.Nil(t, result)
			require.False(t, wasCreated)
			stored, err := store.GetForScope(ctx, binding.EventType, binding.Scope)
			require.NoError(t, err)
			if test.cascade {
				require.Nil(t, stored)
				_, err = store.GetByID(ctx, rules[0].ID)
				require.ErrorIs(t, err, eventrule.ErrRuleNotFound)
			} else {
				require.Equal(t, created, stored, "failed UPDATE must preserve the original assignment")
			}
			if test.reuseID {
				require.NotNil(t, reused)
				require.Greater(t, reused.Revision, created.Revision)
				stored, err = store.GetForScope(ctx, binding.EventType, reusedScope)
				require.NoError(t, err)
				require.Equal(t, reused, stored, "stale Site replacement must not change the recreated Rack assignment")
			}
			destination, err := store.GetByID(ctx, rules[1].ID)
			require.NoError(t, err)
			require.Equal(t, rules[1], destination)
		})
	}
}

func testBindingRackRemoval(t *testing.T, write bindingWriter) {
	t.Helper()
	for _, tc := range []struct {
		name    string
		missing bool
		deleted bool
	}{
		{name: "missing Rack", missing: true},
		{name: "soft-deleted Rack", deleted: true},
		{name: "binding serializes with Rack removal"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := t.Context()
			store := newTestStore(t)
			rack := &dbmodel.Rack{ID: uuid.New(), Name: "binding rack"}
			if !tc.missing {
				require.NoError(t, rack.Create(ctx, store.pg.DB))
			}
			rule, err := store.Create(ctx, &eventrule.Rule{
				ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: "shared policy", EventType: "test.event",
				Policy: eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{}}}},
			})
			require.NoError(t, err)
			binding := eventrule.Binding{ID: uuid.New(), RuleID: rule.ID, EventType: rule.EventType, Scope: eventrule.Scope{Type: eventrule.ScopeTypeRack, ID: rack.ID}}
			if tc.deleted {
				require.NoError(t, inventorystore.NewPostgres(store.pg).DeleteRack(ctx, rack.ID))
			}
			if tc.missing || tc.deleted {
				require.ErrorIs(t, write(ctx, store, binding), eventrule.ErrRuleTargetNotFound)
				return
			}
			testBindingDuringRackRemoval(t, store, binding, write)
		})
	}
}

func testBindingDuringRackRemoval(t *testing.T, store *Store, binding eventrule.Binding, write bindingWriter) {
	t.Helper()
	ctx, cancel := context.WithTimeout(t.Context(), 15*time.Second)
	defer cancel()
	gate, err := store.pg.DB.BeginTx(ctx, nil)
	require.NoError(t, err)
	var written, removed chan struct{}
	waitForWorker := func(ctx context.Context, done <-chan struct{}) error {
		select {
		case <-done:
			return nil
		default:
		}
		select {
		case <-done:
			return nil
		case <-ctx.Done():
			return ctx.Err()
		}
	}
	defer func() {
		cancel()
		rollbackErr := gate.Rollback()
		// The race context can already be canceled; give workers a separate,
		// bounded opportunity to return after cancellation and gate release.
		cleanupCtx, cleanupCancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cleanupCancel()
		for _, worker := range []struct {
			name string
			done <-chan struct{}
		}{
			{name: "binding writer", done: written},
			{name: "Rack removal", done: removed},
		} {
			if worker.done == nil {
				continue
			}
			err := waitForWorker(cleanupCtx, worker.done)
			if err != nil {
				t.Errorf("waiting for %s during cleanup: %v", worker.name, err)
			}
		}
		if rollbackErr != nil {
			require.ErrorIs(t, rollbackErr, sql.ErrTxDone)
		}
	}()
	// Hold the policy row so the real writer pauses after locking the Rack.
	var id uuid.UUID
	err = gate.NewSelect().Model((*dbmodel.EventRule)(nil)).Column("id").
		Where("er.id = ?", binding.RuleID).For("UPDATE").Scan(ctx, &id)
	require.NoError(t, err)
	var writeErr, removeErr error
	written = make(chan struct{})
	go func() {
		defer close(written)
		writeErr = write(ctx, store, binding)
	}()
	waitForBlockedBindingQuery(t, ctx, store, `%FROM "event_rules"%FOR UPDATE%`, binding.RuleID)
	removed = make(chan struct{})
	go func() {
		defer close(removed)
		removeErr = inventorystore.NewPostgres(store.pg).DeleteRack(ctx, binding.Scope.ID)
	}()
	// Removal must wait for the writer's Rack lock, then clean up its binding.
	waitForBlockedBindingQuery(t, ctx, store, `%UPDATE "rack"%`, binding.Scope.ID)
	require.NoError(t, gate.Commit())
	require.NoError(t, waitForWorker(ctx, written), "waiting for binding writer")
	require.NoError(t, waitForWorker(ctx, removed), "waiting for Rack removal")
	require.NoError(t, writeErr)
	require.NoError(t, removeErr)
	bindings, err := store.pg.DB.NewSelect().Model((*dbmodel.EventRuleBinding)(nil)).Where("scope_id = ?", binding.Scope.ID).Count(ctx)
	require.NoError(t, err)
	require.Zero(t, bindings)
	_, err = store.GetByID(ctx, binding.RuleID)
	require.NoError(t, err, "removing a Rack must preserve its shared policy")
}

func waitForBlockedBindingQuery(t *testing.T, ctx context.Context, store *Store, pattern string, id uuid.UUID) {
	t.Helper()
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	ticker := time.NewTicker(10 * time.Millisecond)
	defer ticker.Stop()
	for {
		var blocked bool
		err := store.pg.DB.NewSelect().ColumnExpr(`EXISTS (
			SELECT 1 FROM pg_stat_activity
			WHERE datname = current_database() AND wait_event_type = 'Lock'
			AND query LIKE ? AND query LIKE ?
		)`, pattern, "%"+id.String()+"%").Scan(ctx, &blocked)
		if err == nil && blocked {
			return
		}
		select {
		case <-ctx.Done():
			t.Fatalf("expected a blocked query matching %s for %s: %v (last query error: %v)", pattern, id, ctx.Err(), err)
		case <-ticker.C:
		}
	}
}
