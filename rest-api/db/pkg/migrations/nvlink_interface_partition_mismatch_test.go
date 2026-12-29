// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations

import (
	"testing"

	"github.com/NVIDIA/infra-controller/rest-api/db/pkg/util"
	"github.com/google/uuid"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	"github.com/uptrace/bun/migrate"
)

func TestNVLinkInterfacePartitionMismatchMigration(t *testing.T) {
	ctx := t.Context()
	session := util.GetTestDBSession(t, true)
	defer session.Close()

	_, err := session.DB.ExecContext(ctx, `CREATE TABLE nvlink_interface (id UUID PRIMARY KEY, status TEXT NOT NULL)`)
	require.NoError(t, err)
	insert := `INSERT INTO nvlink_interface (id, status) VALUES (?, 'Error')`
	existingID := uuid.New()
	_, err = session.DB.ExecContext(ctx, insert, existingID)
	require.NoError(t, err)

	target := migrate.NewMigrations()
	for _, migration := range Migrations.Sorted() {
		if migration.Name == "20261217192107" {
			target.Add(migration)
		}
	}
	require.Len(t, target.Sorted(), 1)
	require.NoError(t, target.Sorted()[0].Up(ctx, session.DB))

	newID := uuid.New()
	_, err = session.DB.ExecContext(ctx, insert, newID)
	require.NoError(t, err)

	for _, tc := range []struct {
		name string
		id   uuid.UUID
	}{
		{"existing Error is not attributed to a partition mismatch", existingID},
		{"older writers can insert without the marker", newID},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var status string
			var mismatch bool
			err := session.DB.QueryRowContext(ctx, "SELECT status, partition_mismatch FROM nvlink_interface WHERE id = ?", tc.id).Scan(&status, &mismatch)
			require.NoError(t, err)
			assert.Equal(t, "Error", status)
			assert.False(t, mismatch)
		})
	}
}
