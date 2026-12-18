// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package postgres

import (
	"errors"
	"fmt"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
)

func TestStore_Create(t *testing.T) {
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
	for _, phase := range []struct {
		name      string
		addColumn bool
	}{
		{name: "before column addition"},
		{name: "after column addition", addColumn: true},
	} {
		t.Run(phase.name, func(t *testing.T) {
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
			err = store.pg.DB.QueryRowContext(ctx, `SELECT name FROM pg_prepared_statements
				WHERE statement LIKE 'INSERT INTO "event_rules" %'
				AND statement NOT LIKE '%pg_prepared_statements%'`).Scan(&currentPreparedName)
			require.NoError(t, err)
			if phase.addColumn {
				require.Equal(t, preparedName, currentPreparedName)
			} else {
				preparedName = currentPreparedName
			}
			// Reuse the same ID and values so the next Create uses the cached SQL.
			require.NoError(t, store.Delete(ctx, rule.ID))
		})
	}

	for _, test := range []struct {
		name           string
		reuseID        bool
		wantConstraint string
	}{
		{name: "duplicate name is a conflict", wantConstraint: "event_rules_name_key"},
		{name: "duplicate UUID is not a name conflict", reuseID: true, wantConstraint: "event_rules_pkey"},
	} {
		t.Run(test.name, func(t *testing.T) {
			store := newTestStore(t)
			ctx := t.Context()
			existing, err := store.Create(ctx, rule)
			require.NoError(t, err)
			input := rule.Clone()
			input.Description = "must not overwrite the existing policy"
			if test.reuseID {
				input.Name = "another policy name"
			} else {
				input.ID = uuid.New()
			}

			created, err := store.Create(ctx, &input)
			require.Nil(t, created)
			require.Error(t, err)
			require.Equal(t, !test.reuseID, errors.Is(err, eventrule.ErrRuleNameConflict))
			var pgErr *pgconn.PgError
			require.ErrorAs(t, err, &pgErr, "the original database cause must be retained")
			require.Equal(t, test.wantConstraint, pgErr.ConstraintName)
			stored, err := store.GetByID(ctx, rule.ID)
			require.NoError(t, err)
			require.Equal(t, existing, stored)
			if !test.reuseID {
				_, err = store.GetByID(ctx, input.ID)
				require.ErrorIs(t, err, eventrule.ErrRuleNotFound)
			}
		})
	}
}

func TestStore_UpdateMetadata(t *testing.T) {
	store := newTestStore(t)
	ctx := t.Context()
	var rules []*eventrule.Rule
	for _, name := range []string{"occupied name", "original name"} {
		rule, err := store.Create(ctx, &eventrule.Rule{
			ID: uuid.New(), Origin: eventrule.RuleOriginPersisted, Name: name, EventType: "test.event",
			Description: "original description",
			Policy:      eventrule.Policy{Actions: []eventrule.Action{{Name: "record", Spec: &eventrule.Noop{}}}},
		})
		require.NoError(t, err)
		rules = append(rules, rule)
	}

	err := store.UpdateMetadata(ctx, rules[1].ID, eventrule.RuleMetadata{
		Name: rules[0].Name, Description: "must not be applied",
	})
	require.ErrorIs(t, err, eventrule.ErrRuleNameConflict)
	var pgErr *pgconn.PgError
	require.ErrorAs(t, err, &pgErr)
	require.Equal(t, "event_rules_name_key", pgErr.ConstraintName)
	for _, expected := range rules {
		stored, err := store.GetByID(ctx, expected.ID)
		require.NoError(t, err)
		require.Equal(t, expected, stored)
	}
}

func TestClassifyRuleWriteError(t *testing.T) {
	for _, test := range []struct {
		name string
		err  error
	}{
		{name: "different SQLSTATE", err: &pgconn.PgError{Code: "23514", ConstraintName: "event_rules_name_key"}},
		{name: "other database failure", err: fmt.Errorf("write failed: %w", errors.New("database unavailable"))},
	} {
		t.Run(test.name, func(t *testing.T) {
			err := classifyRuleWriteError(test.err)
			require.Same(t, test.err, err)
			require.NotErrorIs(t, err, eventrule.ErrRuleNameConflict)
		})
	}
}

func TestObserveEvent(t *testing.T) {
	ctx := t.Context()
	store := newTestStore(t)
	store.pg.DB.SetMaxOpenConns(1)
	store.pg.DB.SetMaxIdleConns(1)
	createdAt := time.Date(2026, 9, 1, 12, 0, 0, 0, time.UTC)
	store.timestamps = fixedTimestampSource{now: &createdAt}
	definition := testEventDefinition()
	created, err := store.CommitEventPlan(ctx, definition, testEventPlan())
	require.NoError(t, err)
	require.NotNil(t, created)
	executions, err := store.Executions(ctx)
	require.NoError(t, err)
	require.Len(t, executions, 1)
	observedAt := createdAt.Add(time.Minute)
	var backendPID int
	err = store.pg.DB.QueryRowContext(ctx, "SELECT pg_backend_pid()").Scan(&backendPID)
	require.NoError(t, err)
	var preparedName string
	for _, phase := range []struct {
		name         string
		addColumn    bool
		observations int
	}{
		{name: "before column addition", observations: 2},
		{name: "after column addition", addColumn: true, observations: 3},
	} {
		t.Run(phase.name, func(t *testing.T) {
			if phase.addColumn {
				_, err = store.pg.DB.ExecContext(ctx, "ALTER TABLE events ADD COLUMN test_added_column text")
				require.NoError(t, err)
			}
			// Keep the timestamp argument fixed so both calls use the same SQL.
			observed, err := observeEvent(ctx, store.pg.DB, definition.Key, observedAt)
			require.NoError(t, err)
			expected := *created
			expected.Observations = phase.observations
			expected.LastObservedAt = observedAt
			require.Equal(t, &expected, observed)
			storedEvents, err := store.Events(ctx)
			require.NoError(t, err)
			require.Equal(t, []eventrule.Event{*observed}, storedEvents)
			storedExecutions, err := store.Executions(ctx)
			require.NoError(t, err)
			require.Equal(t, executions, storedExecutions)

			var currentPID int
			err = store.pg.DB.QueryRowContext(ctx, "SELECT pg_backend_pid()").Scan(&currentPID)
			require.NoError(t, err)
			require.Equal(t, backendPID, currentPID)
			var currentPreparedName string
			err = store.pg.DB.QueryRowContext(ctx, `SELECT name FROM pg_prepared_statements
				WHERE statement LIKE 'UPDATE "events" AS "e" %'
				AND statement NOT LIKE '%pg_prepared_statements%'`).Scan(&currentPreparedName)
			require.NoError(t, err)
			if phase.addColumn {
				require.Equal(t, preparedName, currentPreparedName)
			} else {
				preparedName = currentPreparedName
			}
		})
	}
}
