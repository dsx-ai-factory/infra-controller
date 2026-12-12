// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations

import (
	"context"

	"github.com/uptrace/bun"
)

func init() {
	Migrations.MustRegister(dpuExtensionServiceServiceVpcInterfacesUpMigration, dpuExtensionServiceServiceVpcInterfacesDownMigration)
}

// dpuExtensionServiceServiceVpcInterfacesUpMigration adds nullable cached requirements for inventory to populate from Core.
func dpuExtensionServiceServiceVpcInterfacesUpMigration(ctx context.Context, db *bun.DB) error {
	// The table migration uses the current DpuExtensionService model, so fresh databases already have this column.
	_, err := db.ExecContext(ctx, `ALTER TABLE dpu_extension_service
		ADD COLUMN IF NOT EXISTS service_vpc_interfaces JSONB`)
	return err
}

// dpuExtensionServiceServiceVpcInterfacesDownMigration removes the cached requirements when rolling back.
func dpuExtensionServiceServiceVpcInterfacesDownMigration(ctx context.Context, db *bun.DB) error {
	_, err := db.ExecContext(ctx, `ALTER TABLE dpu_extension_service
		DROP COLUMN service_vpc_interfaces`)
	return err
}
