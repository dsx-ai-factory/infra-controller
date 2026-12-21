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

//go:embed 20260930235900_nullable_domain_name.up.sql
var nullableDomainNameUp string

//go:embed 20260930235900_nullable_domain_name.down.sql
var nullableDomainNameDown string

func TestNullableDomainNameMigration(t *testing.T) {
	ctx := t.Context()
	session := storetest.NewPostgresTestSession(t)
	_, err := session.DB.ExecContext(ctx, nullableDomainNameDown)
	require.NoError(t, err)
	legacyID := uuid.New()
	_, err = session.DB.ExecContext(ctx, "INSERT INTO nvldomain (id, name) VALUES (?, 'legacy-name')", legacyID)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx, nullableDomainNameUp)
	require.NoError(t, err)
	var legacyName string
	require.NoError(t, session.DB.NewRaw("SELECT name FROM nvldomain WHERE id = ?", legacyID).Scan(ctx, &legacyName))
	require.Equal(t, "legacy-name", legacyName)
	_, err = session.DB.ExecContext(ctx, "INSERT INTO nvldomain (name) VALUES ('old-writer')")
	require.NoError(t, err, "predecessor writers can still insert named domains")
	_, err = session.DB.ExecContext(ctx, "INSERT INTO nvldomain (name) VALUES ('legacy-name')")
	require.Error(t, err, "nonempty domain names remain unique")

	for _, group := range []string{"group-a", "group-b"} {
		_, err = session.DB.ExecContext(ctx, "INSERT INTO nvldomain (external_id) VALUES (?)", group)
		require.NoError(t, err, "a domain needs no name")
	}
	var unnamed int
	require.NoError(t, session.DB.NewRaw("SELECT count(*) FROM nvldomain WHERE name IS NULL").Scan(ctx, &unnamed))
	require.Equal(t, 2, unnamed)
	_, err = session.DB.ExecContext(ctx, nullableDomainNameDown)
	require.Error(t, err, "rollback must refuse unnamed domains without rewriting their names")
	require.NoError(t, session.DB.NewRaw("SELECT count(*) FROM nvldomain WHERE name IS NULL").Scan(ctx, &unnamed))
	require.Equal(t, 2, unnamed)
	_, err = session.DB.ExecContext(ctx, "UPDATE nvldomain SET name = external_id WHERE name IS NULL")
	require.NoError(t, err, "simulate explicit operator naming before rollback")
	_, err = session.DB.ExecContext(ctx, nullableDomainNameDown)
	require.NoError(t, err)
}
