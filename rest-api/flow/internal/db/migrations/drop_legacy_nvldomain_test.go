// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations_test

import (
	_ "embed"
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"

	"github.com/NVIDIA/infra-controller/rest-api/flow/internal/eventrule/store/storetest"
)

//go:embed 20261218220840_drop_legacy_nvldomain.up.sql
var dropLegacyNVLDomainUp string

//go:embed 20261218220840_drop_legacy_nvldomain.down.sql
var dropLegacyNVLDomainDown string

func TestDropLegacyNVLDomainMigration(t *testing.T) {
	ctx := t.Context()
	session := storetest.NewPostgresTestSession(t)
	_, err := session.DB.ExecContext(ctx, dropLegacyNVLDomainDown)
	require.NoError(t, err)
	domainID := uuid.New()
	_, err = session.DB.ExecContext(ctx, "INSERT INTO nvldomain (id, name) VALUES (?, 'manual')", domainID)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx,
		"INSERT INTO rack (name, manufacturer, serial_number, nvldomain_id) VALUES ('rack-1', 'm', 's1', ?)", domainID)
	require.NoError(t, err)

	_, err = session.DB.ExecContext(ctx, dropLegacyNVLDomainUp)
	require.NoError(t, err)
	var racks int
	require.NoError(t, session.DB.NewRaw("SELECT count(*) FROM rack WHERE name = 'rack-1'").Scan(ctx, &racks))
	require.Equal(t, 1, racks, "a rack assigned to a legacy Domain is kept")
	var leftovers int
	require.NoError(t, session.DB.NewRaw(
		`SELECT (SELECT count(*) FROM information_schema.tables WHERE table_name = 'nvldomain')
		      + (SELECT count(*) FROM information_schema.columns WHERE table_name = 'rack' AND column_name = 'nvldomain_id')`,
	).Scan(ctx, &leftovers))
	require.Zero(t, leftovers)

	_, err = session.DB.ExecContext(ctx, dropLegacyNVLDomainDown)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx, "INSERT INTO nvldomain (external_id) VALUES ('group-01')")
	require.NoError(t, err, "a predecessor writer can insert an unnamed Domain after rollback")
}
