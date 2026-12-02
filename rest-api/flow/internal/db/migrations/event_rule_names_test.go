// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations_test

import (
	_ "embed"
	"testing"

	"github.com/google/uuid"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/store/storetest"
)

//go:embed 20261201000000_unique_event_rule_names.up.sql
var uniqueEventRuleNamesUp string

//go:embed 20261201000000_unique_event_rule_names.down.sql
var uniqueEventRuleNamesDown string

func TestUniqueEventRuleNamesMigration(t *testing.T) {
	for _, tc := range []struct {
		name      string
		duplicate bool
	}{
		{name: "preserves existing rows and enforces uniqueness"},
		{name: "requires duplicate names to be resolved", duplicate: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			session := storetest.NewPostgresTestSession(t)
			ctx := t.Context()
			_, err := session.DB.ExecContext(ctx, uniqueEventRuleNamesDown)
			require.NoError(t, err)
			firstID, secondID := uuid.New(), uuid.New()
			insert := `INSERT INTO event_rules (id,name,description,enabled,event_type,policy) VALUES (?,?,'existing description',false,'test.event','{"version":1,"actions":[{"version":1,"name":"record","type":"noop","condition":{},"spec":{"reason":"Existing policy"}}]}')`
			_, err = session.DB.ExecContext(ctx, insert, firstID, "Policy")
			require.NoError(t, err)
			secondName := "policy"
			if tc.duplicate {
				secondName = "Policy"
			}
			_, err = session.DB.ExecContext(ctx, insert, secondID, secondName)
			require.NoError(t, err)
			bindingID := uuid.New()
			_, err = session.DB.ExecContext(ctx, `INSERT INTO event_rule_bindings (id,rule_id,event_type,scope_type) VALUES (?,?,'test.event','site')`, bindingID, firstID)
			require.NoError(t, err)
			var before string
			err = session.DB.QueryRowContext(ctx, `SELECT jsonb_agg(to_jsonb(er) ORDER BY id)::text FROM event_rules er`).Scan(&before)
			require.NoError(t, err)
			_, err = session.DB.ExecContext(ctx, uniqueEventRuleNamesUp)
			if tc.duplicate {
				var conflict *pgconn.PgError
				require.ErrorAs(t, err, &conflict)
				require.Equal(t, "23505", conflict.Code)
				// An operator-approved rename resolves the collision without changing IDs.
				_, err = session.DB.ExecContext(ctx, `UPDATE event_rules SET name='Renamed policy' WHERE id=?`, secondID)
				require.NoError(t, err)
				err = session.DB.QueryRowContext(ctx, `SELECT jsonb_agg(to_jsonb(er) ORDER BY id)::text FROM event_rules er`).Scan(&before)
				require.NoError(t, err)
				_, err = session.DB.ExecContext(ctx, uniqueEventRuleNamesUp)
			}
			require.NoError(t, err)
			var after string
			err = session.DB.QueryRowContext(ctx, `SELECT jsonb_agg(to_jsonb(er) ORDER BY id)::text FROM event_rules er`).Scan(&after)
			require.NoError(t, err)
			require.Equal(t, before, after)
			var boundID uuid.UUID
			err = session.DB.QueryRowContext(ctx, `SELECT rule_id FROM event_rule_bindings WHERE id=?`, bindingID).Scan(&boundID)
			require.NoError(t, err)
			require.Equal(t, firstID, boundID)
			// The predecessor's INSERT remains valid for an unused name.
			_, err = session.DB.ExecContext(ctx, insert, uuid.New(), "New policy")
			require.NoError(t, err)
			_, err = session.DB.ExecContext(ctx, insert, uuid.New(), "Policy")
			var conflict *pgconn.PgError
			require.ErrorAs(t, err, &conflict)
			require.Equal(t, "event_rules_name_key", conflict.ConstraintName)
		})
	}
}
