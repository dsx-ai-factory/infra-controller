// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations

import (
	"context"

	"github.com/uptrace/bun"
)

func init() {
	Migrations.MustRegister(func(ctx context.Context, db *bun.DB) error {
		// An interrupted concurrent build can leave an invalid index with this name.
		_, err := db.ExecContext(ctx, "DROP INDEX CONCURRENTLY IF EXISTS vpc_site_identity_idx")
		if err != nil {
			return err
		}
		_, err = db.ExecContext(ctx, `CREATE INDEX CONCURRENTLY vpc_site_identity_idx
			ON vpc (site_id, (COALESCE(controller_vpc_id, id))) WHERE deleted IS NULL`)
		return err
	}, func(ctx context.Context, db *bun.DB) error {
		_, err := db.ExecContext(ctx, "DROP INDEX CONCURRENTLY IF EXISTS vpc_site_identity_idx")
		return err
	})
}
