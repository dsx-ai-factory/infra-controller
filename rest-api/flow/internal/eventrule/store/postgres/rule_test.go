// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package postgres

import (
	"context"
	"database/sql"
	"errors"
	"strings"
	"testing"
	"time"

	dbmodel "github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/model"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	flowvalidation "github.com/NVIDIA/infra-controller/rest-api/flow/pkg/validation"
	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun"
)

type ruleListSnapshotContextKey struct{}

type ruleListCountHook struct {
	afterCount func() error
	countDone  chan struct{}
	err        error
}

func (h *ruleListCountHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if ctx.Value(ruleListSnapshotContextKey{}) != nil &&
		strings.Contains(event.Query, `"event_rules"`) &&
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

func (h *ruleListCountHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	if ctx.Value(ruleListSnapshotContextKey{}) == nil ||
		!strings.Contains(event.Query, `"event_rules"`) ||
		!strings.HasPrefix(event.Query, "SELECT count(*)") {
		return
	}
	defer close(h.countDone)
	h.err = event.Err
	if h.err == nil {
		h.err = h.afterCount()
	}
}

func TestStore_List(t *testing.T) {
	firstID := uuid.MustParse("00000000-0000-0000-0000-000000000001")
	secondID := uuid.MustParse("00000000-0000-0000-0000-000000000002")
	tests := []struct {
		name        string
		offset      int
		limit       int
		wantIDs     []uuid.UUID
		wantNextIDs []uuid.UUID
	}{
		{
			name:        "empty page keeps the count snapshot",
			offset:      1,
			limit:       1,
			wantNextIDs: []uuid.UUID{secondID},
		},
		{
			name:        "populated page keeps the count snapshot",
			limit:       2,
			wantIDs:     []uuid.UUID{firstID},
			wantNextIDs: []uuid.UUID{firstID, secondID},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
			defer cancel()
			store := newTestStore(t)
			for _, id := range []uuid.UUID{firstID, secondID} {
				_, err := store.Create(ctx, &eventrule.Rule{
					ID:        id,
					Origin:    eventrule.RuleOriginPersisted,
					Name:      "snapshot policy " + id.String(),
					EventType: "test.event",
					Policy: eventrule.Policy{Actions: []eventrule.Action{
						{Name: "noop", Spec: &eventrule.Noop{}},
					}},
				})
				require.NoError(t, err)
			}
			scope := eventrule.Scope{Type: eventrule.ScopeTypeSite}
			_, _, err := store.Bind(ctx, eventrule.Binding{
				ID:        uuid.New(),
				RuleID:    secondID,
				EventType: "test.event",
				Scope:     scope,
			}, 0)
			require.NoError(t, err)

			hook := &ruleListCountHook{
				countDone: make(chan struct{}),
				afterCount: func() error {
					// Use an untagged context so the writer's queries bypass the
					// page-query gate and commit on a separate connection.
					return store.Unbind(ctx, "test.event", scope, secondID, 0)
				},
			}
			store.pg.DB.AddQueryHook(hook)
			bound := false
			request := eventrule.RuleListRequest{
				Filter: eventrule.RuleFilter{Bound: &bound},
				Offset: tc.offset,
				Limit:  tc.limit,
			}
			listCtx := context.WithValue(ctx, ruleListSnapshotContextKey{}, true)
			page, err := store.List(listCtx, request)
			require.NoError(t, err)
			select {
			case <-hook.countDone:
			default:
				t.Fatal("binding removal must commit between the count and page queries")
			}
			require.NoError(t, hook.err)
			require.Equal(t, 1, page.Total)
			require.Len(t, page.Rules, len(tc.wantIDs))
			for i, id := range tc.wantIDs {
				require.Equal(t, id, page.Rules[i].ID)
			}

			next, err := store.List(ctx, request)
			require.NoError(t, err)
			require.Equal(t, 2, next.Total)
			require.Len(t, next.Rules, len(tc.wantNextIDs))
			for i, id := range tc.wantNextIDs {
				require.Equal(t, id, next.Rules[i].ID)
			}
		})
	}
}

func TestStore_Create(t *testing.T) {
	t.Run("shared name limit and description above REST limit", func(t *testing.T) {
		store := newTestStore(t)
		name := strings.Repeat("é", flowvalidation.MaxEventRuleNameBytes/len("é")) + strings.Repeat("a", flowvalidation.MaxEventRuleNameBytes%len("é"))
		description := strings.Repeat("d", flowvalidation.MaxEventRuleDescriptionBytes+1)
		created, err := store.Create(t.Context(), &eventrule.Rule{
			ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: name, Description: description, EventType: "test.event",
			Policy: eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{}}}},
		})
		require.NoError(t, err)
		require.Equal(t, name, created.Name)
		require.Equal(t, description, created.Description)
		stored, err := store.GetByID(t.Context(), created.ID)
		require.NoError(t, err)
		require.Equal(t, created, stored)
	})

	t.Run("prepared statement reuse after column addition", func(t *testing.T) {
		ctx := t.Context()
		store := newTestStore(t)
		// Retain the pgx connection and its prepared statements between writes.
		store.pg.DB.SetMaxOpenConns(1)
		store.pg.DB.SetMaxIdleConns(1)
		callerTime := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
		rule := &eventrule.Rule{
			ID:          uuid.New(),
			Origin:      eventrule.RuleOriginPersisted,
			Name:        "projection rule",
			Description: "keep every returned rule field",
			Enabled:     true,
			EventType:   "test.event",
			Policy: eventrule.Policy{Actions: []eventrule.Action{
				{Name: "notify", Spec: &eventrule.Noop{Reason: "audit"}},
			}},
			CreatedAt: callerTime,
			UpdatedAt: callerTime,
		}
		var backendPID int
		err := store.pg.DB.QueryRowContext(ctx, "SELECT pg_backend_pid()").Scan(&backendPID)
		require.NoError(t, err)
		var preparedName string
		var preparedAt time.Time
		// Both phases belong to one scenario: the second must reuse the
		// statement prepared by the first, even in a filtered test run.
		for _, phase := range []struct {
			name      string
			addColumn bool
		}{
			{name: "before column addition"},
			{name: "after column addition", addColumn: true},
		} {
			t.Log(phase.name)
			if phase.addColumn {
				_, err = store.pg.DB.ExecContext(ctx, "ALTER TABLE event_rules ADD COLUMN test_added_column text")
				require.NoError(t, err)
			}
			created, err := store.Create(ctx, rule)
			require.NoError(t, err)
			require.NotZero(t, created.CreatedAt)
			require.NotEqual(t, callerTime, created.CreatedAt)
			require.Equal(t, created.CreatedAt, created.UpdatedAt)
			expected := rule.Clone()
			expected.CreatedAt = created.CreatedAt
			expected.UpdatedAt = created.UpdatedAt
			require.Equal(t, &expected, created)
			stored, err := store.GetByID(ctx, rule.ID)
			require.NoError(t, err)
			require.Equal(t, created, stored)

			var currentPID int
			err = store.pg.DB.QueryRowContext(ctx, "SELECT pg_backend_pid()").Scan(&currentPID)
			require.NoError(t, err)
			require.Equal(t, backendPID, currentPID)
			var currentPreparedName string
			var currentPreparedAt time.Time
			err = store.pg.DB.QueryRowContext(ctx, `SELECT name, prepare_time FROM pg_prepared_statements
				WHERE statement LIKE 'INSERT INTO "event_rules" %'
				AND statement NOT LIKE '%pg_prepared_statements%'`).Scan(&currentPreparedName, &currentPreparedAt)
			require.NoError(t, err)
			if phase.addColumn {
				require.Equal(t, preparedName, currentPreparedName)
				// SQL-derived names survive re-preparation; the preparation time must match too.
				require.Equal(t, preparedAt, currentPreparedAt)
			} else {
				preparedName = currentPreparedName
				preparedAt = currentPreparedAt
			}
			// Reuse the same ID and values so the next Create uses the cached SQL.
			require.NoError(t, store.Delete(ctx, rule.ID))
		}
	})
}

type ruleUpdateLockContextKey struct{}

type ruleUpdateLockHook struct {
	beforeLock  chan struct{}
	allowLock   chan struct{}
	locked      chan struct{}
	allowUpdate chan struct{}
	updateQuery string
}

func (h *ruleUpdateLockHook) BeforeQuery(ctx context.Context, event *bun.QueryEvent) context.Context {
	if ctx.Value(ruleUpdateLockContextKey{}) == nil {
		return ctx
	}
	if strings.HasPrefix(event.Query, `UPDATE "event_rules"`) {
		h.updateQuery = event.Query
		return ctx
	}
	if !strings.Contains(event.Query, `FROM "event_rules"`) ||
		!strings.Contains(event.Query, "FOR UPDATE") {
		return ctx
	}
	close(h.beforeLock)
	select {
	case <-h.allowLock:
	case <-ctx.Done():
	}
	return ctx
}

func (h *ruleUpdateLockHook) AfterQuery(ctx context.Context, event *bun.QueryEvent) {
	if ctx.Value(ruleUpdateLockContextKey{}) == nil || event.Err != nil ||
		!strings.Contains(event.Query, `FROM "event_rules"`) ||
		!strings.Contains(event.Query, "FOR UPDATE") {
		return
	}
	close(h.locked)
	select {
	case <-h.allowUpdate:
	case <-ctx.Done():
	}
}

func TestStore_Update(t *testing.T) {
	t.Run("earlier transaction waits for a later writer", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
		defer cancel()
		store := newTestStore(t)
		rule, err := store.Create(ctx, &eventrule.Rule{
			ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: "contended update", Description: "before", EventType: "test.event",
			Policy: eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{}}}},
		})
		require.NoError(t, err)
		hook := &ruleUpdateLockHook{
			beforeLock:  make(chan struct{}),
			allowLock:   make(chan struct{}),
			locked:      make(chan struct{}),
			allowUpdate: make(chan struct{}),
		}
		store.pg.DB.AddQueryHook(hook)
		type updateResult struct {
			rule *eventrule.Rule
			err  error
		}
		results := make(chan updateResult, 1)
		finished := make(chan struct{})
		var gate *bun.Tx
		defer func() {
			cancel()
			if gate != nil {
				rollbackErr := gate.Rollback()
				if rollbackErr != nil && !errors.Is(rollbackErr, sql.ErrTxDone) {
					t.Errorf("release row lock: %v", rollbackErr)
				}
			}
			cleanupCtx, cleanupCancel := context.WithTimeout(context.WithoutCancel(t.Context()), 5*time.Second)
			defer cleanupCancel()
			select {
			case <-finished:
			case <-cleanupCtx.Done():
				t.Errorf("waiting for update during cleanup: %v", cleanupCtx.Err())
			}
		}()
		go func() {
			defer close(finished)
			requestCtx := context.WithValue(ctx, ruleUpdateLockContextKey{}, true)
			updated, updateErr := store.Update(requestCtx, rule.ID, eventrule.RuleUpdate{Description: new("after lock")})
			results <- updateResult{rule: updated, err: updateErr}
		}()

		// The Update transaction begins first but pauses before taking its
		// row lock, letting a later transaction become the first writer.
		select {
		case <-hook.beforeLock:
		case <-ctx.Done():
			t.Fatalf("waiting for update transaction: %v", ctx.Err())
		}
		transaction, err := store.pg.DB.BeginTx(ctx, nil)
		require.NoError(t, err)
		gate = &transaction
		var lockedID uuid.UUID
		err = gate.NewSelect().Model((*dbmodel.EventRule)(nil)).Column("id").
			Where("er.id = ?", rule.ID).For("UPDATE").Scan(ctx, &lockedID)
		require.NoError(t, err)
		var enabledAt time.Time
		err = gate.QueryRowContext(ctx, "UPDATE event_rules SET enabled=true, updated_at=clock_timestamp() WHERE id=? RETURNING updated_at", rule.ID).Scan(&enabledAt)
		require.NoError(t, err)
		close(hook.allowLock)
		waitForBlockedBindingQuery(t, ctx, store, `%FROM "event_rules"%FOR UPDATE%`, rule.ID)
		require.NoError(t, gate.Commit())

		// Let the update proceed after it acquires the row lock. Check its
		// clock expression below without assuming the wall clock is monotonic.
		select {
		case <-hook.locked:
		case <-ctx.Done():
			t.Fatalf("waiting for update row lock: %v", ctx.Err())
		}
		close(hook.allowUpdate)
		var result updateResult
		select {
		case result = <-results:
		case <-ctx.Done():
			t.Fatalf("waiting for update result: %v", ctx.Err())
		}
		require.NoError(t, result.err)
		require.NotNil(t, result.rule)
		require.True(t, result.rule.UpdatedAt.After(enabledAt))
		require.Contains(t, hook.updateQuery, "clock_timestamp()")
		expected := rule.Clone()
		expected.Enabled = true
		expected.Description = "after lock"
		expected.UpdatedAt = result.rule.UpdatedAt
		require.Equal(t, &expected, result.rule)
		persisted, err := store.GetByID(ctx, rule.ID)
		require.NoError(t, err)
		require.Equal(t, result.rule, persisted)
	})

	t.Run("clock behind stored timestamp advances changes and preserves no-op", func(t *testing.T) {
		ctx := t.Context()
		store := newTestStore(t)
		rule, err := store.Create(ctx, &eventrule.Rule{
			ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: "future timestamp", EventType: "test.event",
			Policy: eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{}}}},
		})
		require.NoError(t, err)
		var ahead time.Time
		err = store.pg.DB.QueryRowContext(ctx, "UPDATE event_rules SET updated_at=clock_timestamp() + INTERVAL '1 hour' WHERE id=? RETURNING updated_at", rule.ID).Scan(&ahead)
		require.NoError(t, err)
		updated, err := store.Update(ctx, rule.ID, eventrule.RuleUpdate{Description: new("changed")})
		require.NoError(t, err)
		expected := rule.Clone()
		expected.Description = "changed"
		expected.UpdatedAt = ahead.UTC().Add(time.Microsecond)
		require.Equal(t, &expected, updated)
		persisted, err := store.GetByID(ctx, rule.ID)
		require.NoError(t, err)
		require.Equal(t, updated, persisted)
		unchanged, err := store.Update(ctx, rule.ID, eventrule.RuleUpdate{Description: new("changed"), Enabled: new(false)})
		require.NoError(t, err)
		require.Equal(t, updated, unchanged)
		persisted, err = store.GetByID(ctx, rule.ID)
		require.NoError(t, err)
		require.Equal(t, unchanged, persisted)
	})
}
