// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations_test

import (
	_ "embed"
	"testing"

	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/store/storetest"
)

//go:embed 20261214000000_component_external_id_live_only.up.sql
var componentExternalIDLiveOnlyUp string

func TestComponentExternalIDLiveOnlyMigration(t *testing.T) {
	ctx := t.Context()
	session := storetest.NewPostgresTestSession(t)

	// Restore the predecessor index, which also covered soft-deleted rows.
	_, err := session.DB.ExecContext(ctx, `DROP INDEX component_type_external_id_idx;
CREATE UNIQUE INDEX component_type_external_id_idx ON component (type, external_id) WHERE external_id IS NOT NULL`)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx, `INSERT INTO component (type, external_id, deleted_at) VALUES ('Compute', 'machine-1', now())`)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx, `INSERT INTO component (type, external_id) VALUES ('Compute', 'machine-1')`)
	require.Error(t, err, "predecessor index lets a tombstone block the live row")

	_, err = session.DB.ExecContext(ctx, componentExternalIDLiveOnlyUp)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx, `INSERT INTO component (type, external_id) VALUES ('Compute', 'machine-1')`)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx, `INSERT INTO component (type, external_id) VALUES ('Compute', 'machine-1')`)
	require.Error(t, err, "live rows must still be unique")
}
