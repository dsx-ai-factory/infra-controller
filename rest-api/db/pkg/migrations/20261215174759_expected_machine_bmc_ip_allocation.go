// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations

import (
	"context"

	"github.com/uptrace/bun"
)

func init() {
	Migrations.MustRegister(func(ctx context.Context, db *bun.DB) error {
		// Fresh installs create expected_machine from the current Bun model.
		_, err := db.ExecContext(ctx, "ALTER TABLE expected_machine ADD COLUMN IF NOT EXISTS bmc_ip_allocation TEXT")
		return err
	}, func(context.Context, *bun.DB) error {
		// Keep the recorded policy; older versions do not read this column.
		return nil
	})
}
