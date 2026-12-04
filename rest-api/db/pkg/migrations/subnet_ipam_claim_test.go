// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations

import (
	"context"
	"testing"

	"github.com/google/uuid"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun/migrate"

	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
)

// TestSubnetClaimMigration checks that old rows and inserts from old writers have no
// claim, and that rolling back the migration preserves an outstanding claim.
func TestSubnetClaimMigration(t *testing.T) {
	ctx := context.Background()
	session := util.GetTestDBSession(t, true)
	defer session.Close()
	_, err := session.DB.ExecContext(ctx, "CREATE TABLE subnet (id UUID PRIMARY KEY, status TEXT NOT NULL)")
	require.NoError(t, err)
	existing := uuid.New()
	_, err = session.DB.ExecContext(ctx, "INSERT INTO subnet (id, status) VALUES (?, 'Pending')", existing)
	require.NoError(t, err)

	target := migrate.NewMigrations()
	for _, m := range Migrations.Sorted() {
		if m.Name == "20261203011300" {
			target.Add(m)
		}
	}
	require.Len(t, target.Sorted(), 1)
	migrator := migrate.NewMigrator(session.DB, target, migrate.WithMarkAppliedOnSuccess(true))
	require.NoError(t, migrator.Init(ctx))
	_, err = migrator.Migrate(ctx)
	require.NoError(t, err)
	_, err = session.DB.ExecContext(ctx, "INSERT INTO subnet (id, status) VALUES (?, 'Ready')", uuid.New())
	require.NoError(t, err)
	var legacy int
	err = session.DB.QueryRowContext(ctx, "SELECT count(*) FROM subnet WHERE claimed_vpc_id IS NULL").Scan(&legacy)
	require.NoError(t, err)
	require.Equal(t, 2, legacy)

	// A failed migration rollback preserves an in-flight delete and its original claim.
	vpcID := uuid.New()
	_, err = session.DB.ExecContext(ctx, "UPDATE subnet SET status = 'Deleting', claimed_vpc_id = ? WHERE id = ?", vpcID, existing)
	require.NoError(t, err)
	_, err = migrator.Rollback(ctx)
	require.ErrorContains(t, err, "subnet creation claims cannot be rolled back")
	var retained uuid.UUID
	var subnetStatus string
	err = session.DB.QueryRowContext(ctx, "SELECT claimed_vpc_id, status FROM subnet WHERE id = ?", existing).Scan(&retained, &subnetStatus)
	require.NoError(t, err)
	require.Equal(t, vpcID, retained)
	require.Equal(t, "Deleting", subnetStatus)
	status, err := migrator.MigrationsWithStatus(ctx)
	require.NoError(t, err)
	require.Len(t, status, 1)
	require.True(t, status[0].IsApplied())
}
