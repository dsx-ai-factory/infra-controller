// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations_test

import (
	_ "embed"
	"math"
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/store/storetest"
)

//go:embed 20261201010000_event_rule_binding_revision.up.sql
var eventBindingRevisionUp string

//go:embed 20261201010000_event_rule_binding_revision.down.sql
var eventBindingRevisionDown string

func TestEventRuleBindingRevisionMigration(t *testing.T) {
	session := storetest.NewPostgresTestSession(t)
	ctx := t.Context()
	_, err := session.DB.ExecContext(ctx, eventBindingRevisionDown)
	require.NoError(t, err)
	firstID, secondID := uuid.New(), uuid.New()
	for _, fixture := range []struct {
		id              uuid.UUID
		name, eventType string
	}{{firstID, "first", "test.one"}, {secondID, "second", "test.two"}} {
		_, err = session.DB.ExecContext(ctx, `INSERT INTO event_rules (id,name,description,enabled,event_type,policy) VALUES (?,?,'',false,?,'{"version":1,"actions":[{"version":1,"name":"record","type":"noop","condition":{},"spec":{}}]}')`, fixture.id, fixture.name, fixture.eventType)
		require.NoError(t, err)
		_, err = session.DB.ExecContext(ctx, `INSERT INTO event_rule_bindings (id,rule_id,event_type,scope_type) VALUES (?,?,?,'site')`, uuid.New(), fixture.id, fixture.eventType)
		require.NoError(t, err)
	}
	var before string
	err = session.DB.QueryRowContext(ctx, `SELECT jsonb_agg(to_jsonb(b) ORDER BY id)::text FROM event_rule_bindings b`).Scan(&before)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx, eventBindingRevisionUp)
	require.NoError(t, err)
	var after string
	err = session.DB.QueryRowContext(ctx, `SELECT jsonb_agg(to_jsonb(b)-'revision' ORDER BY id)::text FROM event_rule_bindings b`).Scan(&after)
	require.NoError(t, err)
	require.JSONEq(t, before, after)
	var minimum, distinct int64
	err = session.DB.QueryRowContext(ctx, `SELECT min(revision),count(DISTINCT revision) FROM event_rule_bindings`).Scan(&minimum, &distinct)
	require.NoError(t, err)
	require.Positive(t, minimum)
	require.EqualValues(t, 2, distinct)
	var cycle bool
	var maximum int64
	err = session.DB.QueryRowContext(ctx, `SELECT cycle,max_value FROM pg_sequences WHERE sequencename='event_rule_binding_revision_seq'`).Scan(&cycle, &maximum)
	require.NoError(t, err)
	require.False(t, cycle)
	require.EqualValues(t, math.MaxInt64, maximum)
	tx, err := session.DB.BeginTx(ctx, nil)
	require.NoError(t, err)
	var abandoned int64
	err = tx.QueryRowContext(ctx, `SELECT nextval('event_rule_binding_revision_seq')`).Scan(&abandoned)
	require.NoError(t, err)
	require.NoError(t, tx.Rollback())
	// An existing writer can still INSERT with only the predecessor's columns.
	var allocated int64
	err = session.DB.QueryRowContext(ctx, `INSERT INTO event_rule_bindings (id,rule_id,event_type,scope_type,scope_id) VALUES (?,?,'test.one','rack',?) RETURNING revision`, uuid.New(), firstID, uuid.New()).Scan(&allocated)
	require.NoError(t, err)
	require.Greater(t, allocated, abandoned)
}
