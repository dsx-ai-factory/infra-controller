// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations_test

import (
	"context"
	"math"
	"testing"
	"time"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/db/migrations"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule"
	eventstore "github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/store/postgres"
	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/store/storetest"
)

const enhanceEventRulesMigrationID = "20261214224802"

func TestEnhanceEventRulesMigration(t *testing.T) {
	for _, test := range []struct {
		name      string
		duplicate bool
	}{
		{name: "preserves predecessor rows and supports rollback"},
		{name: "duplicate names roll back the entire upgrade", duplicate: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			session := storetest.NewPostgresTestSession(t)
			ctx, cancel := context.WithTimeout(t.Context(), 30*time.Second)
			defer cancel()

			// Roll back only this migration through the real runner, leaving the
			// schema and migration history at the predecessor revision, while
			// retaining the revision allocator.
			rollback := func() {
				appliedAt := time.Now().UTC().Add(time.Hour)
				result, err := session.DB.ExecContext(ctx, "UPDATE migrations SET applied_date = ? WHERE id = ?", appliedAt, enhanceEventRulesMigrationID)
				require.NoError(t, err)
				count, err := result.RowsAffected()
				require.NoError(t, err)
				require.EqualValues(t, 1, count)
				require.NoError(t, migrations.RollbackWithDB(ctx, session.DB, appliedAt.Add(-time.Minute)))
			}
			assertPredecessorSchema := func(allocatorRetained bool) {
				var columns int
				err := session.DB.QueryRowContext(ctx, `SELECT count(*) FROM information_schema.columns WHERE table_schema = 'public' AND ((table_name = 'events' AND column_name IN ('first_observed_at', 'rack_id')) OR (table_name = 'event_rule_bindings' AND column_name = 'revision'))`).Scan(&columns)
				require.NoError(t, err)
				require.Zero(t, columns)
				for _, name := range []string{"events_rack_id_created_at_idx", "event_rule_binding_revision_seq"} {
					var relation *string
					err = session.DB.QueryRowContext(ctx, "SELECT to_regclass(?)::text", "public."+name).Scan(&relation)
					require.NoError(t, err)
					if name == "event_rule_binding_revision_seq" && allocatorRetained {
						require.NotNil(t, relation, name)
					} else {
						require.Nil(t, relation, name)
					}
				}
				var constraints int
				err = session.DB.QueryRowContext(ctx, "SELECT count(*) FROM pg_constraint WHERE conrelid = 'event_rules'::regclass AND conname = 'event_rules_name_key'").Scan(&constraints)
				require.NoError(t, err)
				require.Zero(t, constraints)
				var records int
				err = session.DB.QueryRowContext(ctx, "SELECT count(*) FROM migrations WHERE id = ?", enhanceEventRulesMigrationID).Scan(&records)
				require.NoError(t, err)
				require.Zero(t, records)
			}
			rollback()
			assertPredecessorSchema(true)
			// The fixture starts fully migrated. Only this never-used allocator
			// is removed to exercise first installation from the original schema.
			var issued bool
			err := session.DB.QueryRowContext(ctx, "SELECT is_called FROM event_rule_binding_revision_seq").Scan(&issued)
			require.NoError(t, err)
			require.False(t, issued)
			_, err = session.DB.ExecContext(ctx, "DROP SEQUENCE event_rule_binding_revision_seq")
			require.NoError(t, err)
			assertPredecessorSchema(false)

			const policy = `{"version":1,"actions":[{"version":1,"name":"record","type":"noop","condition":{},"spec":{"reason":"Existing policy"}}]}`
			const insertRule = `INSERT INTO event_rules (id,name,description,enabled,event_type,policy) VALUES (?,?,'existing description',false,?,?::jsonb)`
			firstID, secondID := uuid.New(), uuid.New()
			secondName := "policy"
			if test.duplicate {
				secondName = "Policy"
			}
			createdAt := time.Date(2026, time.October, 1, 12, 0, 0, 0, time.UTC)
			for _, fixture := range []struct {
				id                            uuid.UUID
				name, eventType, resourceKind string
			}{
				{id: firstID, name: "Policy", eventType: "test.one", resourceKind: "rack"},
				{id: secondID, name: secondName, eventType: "test.two", resourceKind: "component"},
			} {
				_, err := session.DB.ExecContext(ctx, insertRule, fixture.id, fixture.name, fixture.eventType, policy)
				require.NoError(t, err)
				_, err = session.DB.ExecContext(ctx, `INSERT INTO event_rule_bindings (id,rule_id,event_type,scope_type) VALUES (?,?,?,'site')`, uuid.New(), fixture.id, fixture.eventType)
				require.NoError(t, err)
				_, err = session.DB.ExecContext(ctx, `INSERT INTO events (id,source_name,source_key,event_type,resource_id,resource_kind,applied_rule_id,effective_policy,summary,observations,created_at,last_observed_at) VALUES (?,'legacy',?,?,?,?,?,?::jsonb,'Existing observation',2,?,?)`, uuid.New(), fixture.id.String(), fixture.eventType, uuid.New(), fixture.resourceKind, fixture.id, policy, createdAt, createdAt)
				require.NoError(t, err)
			}

			// Compare all predecessor fields, including UUIDs, timestamps, and
			// captured policies, while allowing only the migration's new columns.
			queries := []struct {
				before string
				after  string
			}{
				{before: "SELECT jsonb_agg(to_jsonb(r) ORDER BY id)::text FROM event_rules r", after: "SELECT jsonb_agg(to_jsonb(r) ORDER BY id)::text FROM event_rules r"},
				{before: "SELECT jsonb_agg(to_jsonb(b) ORDER BY id)::text FROM event_rule_bindings b", after: "SELECT jsonb_agg(to_jsonb(b)-'revision' ORDER BY id)::text FROM event_rule_bindings b"},
				{before: "SELECT jsonb_agg(to_jsonb(e) ORDER BY id)::text FROM events e", after: "SELECT jsonb_agg(to_jsonb(e)-'first_observed_at'-'rack_id' ORDER BY id)::text FROM events e"},
			}
			readRows := func(query string) string {
				var rows string
				err := session.DB.QueryRowContext(ctx, query).Scan(&rows)
				require.NoError(t, err)
				return rows
			}
			before := make([]string, len(queries))
			for i, query := range queries {
				before[i] = readRows(query.before)
			}

			// MigrateWithDB executes the embedded shipped SQL and records the
			// combined change in the same transaction as its schema updates.
			err = migrations.MigrateWithDB(ctx, session.DB, migrations.MigrateOptions{})
			if test.duplicate {
				require.ErrorContains(t, err, "event_rules_name_key")
				require.ErrorContains(t, err, "23505")
				assertPredecessorSchema(false)
				for i, query := range queries {
					require.JSONEq(t, before[i], readRows(query.before))
				}
				// Resolve the collision without changing policy identities, then
				// retry exactly the same migration as an operator would.
				_, err = session.DB.ExecContext(ctx, "UPDATE event_rules SET name='Renamed policy' WHERE id=?", secondID)
				require.NoError(t, err)
				before[0] = readRows(queries[0].before)
				err = migrations.MigrateWithDB(ctx, session.DB, migrations.MigrateOptions{})
			}
			require.NoError(t, err)
			for i, query := range queries {
				require.JSONEq(t, before[i], readRows(query.after))
			}
			var migrationName string
			err = session.DB.QueryRowContext(ctx, "SELECT name FROM migrations WHERE id = ?", enhanceEventRulesMigrationID).Scan(&migrationName)
			require.NoError(t, err)
			require.Equal(t, "enhance_event_rules", migrationName)

			var legacyEvents int
			err = session.DB.QueryRowContext(ctx, "SELECT count(*) FROM events WHERE first_observed_at IS NULL AND rack_id IS NULL").Scan(&legacyEvents)
			require.NoError(t, err)
			require.Equal(t, 2, legacyEvents)
			var indexDefinition string
			err = session.DB.QueryRowContext(ctx, "SELECT indexdef FROM pg_indexes WHERE schemaname='public' AND indexname='events_rack_id_created_at_idx'").Scan(&indexDefinition)
			require.NoError(t, err)
			require.Contains(t, indexDefinition, "(rack_id, created_at DESC, id DESC)")

			var minimum, distinct int64
			err = session.DB.QueryRowContext(ctx, "SELECT min(revision),count(DISTINCT revision) FROM event_rule_bindings").Scan(&minimum, &distinct)
			require.NoError(t, err)
			require.Positive(t, minimum)
			require.EqualValues(t, 2, distinct)
			var cycle bool
			var maximum int64
			err = session.DB.QueryRowContext(ctx, "SELECT cycle,max_value FROM pg_sequences WHERE schemaname='public' AND sequencename='event_rule_binding_revision_seq'").Scan(&cycle, &maximum)
			require.NoError(t, err)
			require.False(t, cycle)
			require.EqualValues(t, math.MaxInt64, maximum)
			tx, err := session.DB.BeginTx(ctx, nil)
			require.NoError(t, err)
			var abandoned int64
			err = tx.QueryRowContext(ctx, "SELECT nextval('event_rule_binding_revision_seq')").Scan(&abandoned)
			require.NoError(t, err)
			require.NoError(t, tx.Rollback())

			// Predecessor INSERTs still work: new bindings receive revisions,
			// and a rolled-back sequence allocation is never reused.
			replacementPolicyID := uuid.New()
			_, err = session.DB.ExecContext(ctx, insertRule, replacementPolicyID, "New policy", "test.one", policy)
			require.NoError(t, err)
			var allocated int64
			err = session.DB.QueryRowContext(ctx, `INSERT INTO event_rule_bindings (id,rule_id,event_type,scope_type,scope_id) VALUES (?,?,'test.one','rack',?) RETURNING revision`, uuid.New(), firstID, uuid.New()).Scan(&allocated)
			require.NoError(t, err)
			require.Greater(t, allocated, abandoned)
			_, err = session.DB.ExecContext(ctx, insertRule, uuid.New(), "Policy", "test.one", policy)
			var conflict *pgconn.PgError
			require.ErrorAs(t, err, &conflict)
			require.Equal(t, "event_rules_name_key", conflict.ConstraintName)
			_, err = session.DB.ExecContext(ctx, `INSERT INTO event_rule_bindings (id,rule_id,event_type,scope_type,scope_id,revision) VALUES (?,?,'test.one','rack',?,0)`, uuid.New(), firstID, uuid.New())
			require.ErrorAs(t, err, &conflict)
			require.Equal(t, "event_rule_bindings_revision_check", conflict.ConstraintName)

			store := eventstore.New(session)
			eventType := eventrule.Type("test.one")
			scope := eventrule.Scope{Type: eventrule.ScopeTypeSite}
			observed, err := store.GetForScope(ctx, eventType, scope)
			require.NoError(t, err)
			require.NotNil(t, observed)

			// Consume a value above every persisted revision, then abort. A
			// re-upgrade must preserve allocator history, not just MAX(revision).
			tx, err = session.DB.BeginTx(ctx, nil)
			require.NoError(t, err)
			var highestIssued int64
			err = tx.QueryRowContext(ctx, "SELECT nextval('event_rule_binding_revision_seq')").Scan(&highestIssued)
			require.NoError(t, err)
			require.NoError(t, tx.Rollback())
			require.Greater(t, highestIssued, allocated)

			// Down removes the new columns but preserves the allocator. Rows
			// can change under an older writer before revision support returns.
			for i, query := range queries {
				before[i] = readRows(query.after)
			}
			rollback()
			assertPredecessorSchema(true)
			for i, query := range queries {
				require.JSONEq(t, before[i], readRows(query.before))
			}
			var retained int64
			err = session.DB.QueryRowContext(ctx, "SELECT last_value FROM event_rule_binding_revision_seq").Scan(&retained)
			require.NoError(t, err)
			require.Equal(t, highestIssued, retained)
			result, err := session.DB.ExecContext(ctx, "UPDATE event_rule_bindings SET rule_id=? WHERE id=?", replacementPolicyID, observed.ID)
			require.NoError(t, err)
			changed, err := result.RowsAffected()
			require.NoError(t, err)
			require.EqualValues(t, 1, changed)
			before[1] = readRows(queries[1].before)
			require.NoError(t, migrations.MigrateWithDB(ctx, session.DB, migrations.MigrateOptions{}))
			for i, query := range queries {
				require.JSONEq(t, before[i], readRows(query.after))
			}
			err = session.DB.QueryRowContext(ctx, "SELECT min(revision) FROM event_rule_bindings").Scan(&minimum)
			require.NoError(t, err)
			require.Greater(t, minimum, highestIssued)
			refreshed, err := store.GetForScope(ctx, eventType, scope)
			require.NoError(t, err)
			require.NotNil(t, refreshed)
			require.Equal(t, replacementPolicyID, refreshed.RuleID)

			// Requests saved before rollback cannot replace or delete the
			// assignment changed by the older writer.
			request := eventrule.Binding{ID: uuid.New(), RuleID: firstID, EventType: eventType, Scope: scope}
			binding, created, err := store.Bind(ctx, request, observed.Revision)
			require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
			require.Nil(t, binding)
			require.False(t, created)
			err = store.Unbind(ctx, eventType, scope, uuid.Nil, observed.Revision)
			require.ErrorIs(t, err, eventrule.ErrBindingRevisionMismatch)
			current, err := store.GetForScope(ctx, eventType, scope)
			require.NoError(t, err)
			require.Equal(t, refreshed, current)

			// Freshly read revisions still authorize real mutations: protection
			// must not turn into unconditional rejection after re-upgrade.
			binding, created, err = store.Bind(ctx, request, refreshed.Revision)
			require.NoError(t, err)
			require.NotNil(t, binding)
			require.False(t, created)
			require.Equal(t, firstID, binding.RuleID)
			require.Greater(t, binding.Revision, refreshed.Revision)
			current, err = store.GetForScope(ctx, eventType, scope)
			require.NoError(t, err)
			require.Equal(t, binding, current)
			require.NoError(t, store.Unbind(ctx, eventType, scope, firstID, current.Revision))
			current, err = store.GetForScope(ctx, eventType, scope)
			require.NoError(t, err)
			require.Nil(t, current)
		})
	}
}
