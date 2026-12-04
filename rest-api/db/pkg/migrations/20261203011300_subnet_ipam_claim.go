// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations

import (
	"context"
	"errors"

	"github.com/uptrace/bun"
)

func init() {
	Migrations.MustRegister(func(ctx context.Context, db *bun.DB) error {
		// Keep the original Site VPC for a subnet whose prefix REST claimed before creation.
		_, err := db.ExecContext(ctx, "ALTER TABLE subnet ADD COLUMN IF NOT EXISTS claimed_vpc_id UUID")
		return err
	}, func(context.Context, *bun.DB) error {
		return errors.New("subnet creation claims cannot be rolled back")
	})
}
