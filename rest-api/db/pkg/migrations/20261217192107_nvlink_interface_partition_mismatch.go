// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations

import (
	"context"

	"github.com/uptrace/bun"
)

func init() {
	Migrations.MustRegister(func(ctx context.Context, db *bun.DB) error {
		// Fresh installations already have this column from the current model.
		_, err := db.ExecContext(ctx, `ALTER TABLE nvlink_interface
			ADD COLUMN IF NOT EXISTS partition_mismatch BOOLEAN NOT NULL DEFAULT false`)
		return err
	}, func(context.Context, *bun.DB) error {
		return nil
	})
}
