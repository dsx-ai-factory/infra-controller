// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations

import (
	"context"

	"github.com/uptrace/bun"
)

// init registers storage for attachment VPC selections so PATCH and inventory retain connectivity.
func init() {
	Migrations.MustRegister(func(ctx context.Context, db *bun.DB) error {
		// Fresh databases create the current model in the original deployment migration.
		_, err := db.ExecContext(ctx, "ALTER TABLE dpu_extension_service_deployment ADD COLUMN IF NOT EXISTS service_vpc_ids UUID[]")
		return err
	}, func(ctx context.Context, db *bun.DB) error {
		_, err := db.ExecContext(ctx, "ALTER TABLE dpu_extension_service_deployment DROP COLUMN IF EXISTS service_vpc_ids")
		return err
	})
}
