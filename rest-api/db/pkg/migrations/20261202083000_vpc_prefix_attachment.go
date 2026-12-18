// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

package migrations

import (
	"context"
	"database/sql"
	"fmt"

	"github.com/uptrace/bun"
)

func init() {
	Migrations.MustRegister(func(ctx context.Context, db *bun.DB) error {
		tx, terr := db.BeginTx(ctx, &sql.TxOptions{})
		if terr != nil {
			handlePanic(terr, "failed to begin transaction")
		}

		_, err := tx.ExecContext(ctx, `
			ALTER TABLE "vpc_prefix"
			ADD COLUMN IF NOT EXISTS attachment TEXT NOT NULL DEFAULT 'L3';
			ALTER TABLE "vpc_prefix"
			ADD COLUMN IF NOT EXISTS l2_network_segment_id UUID`)
		handleError(tx, err)

		terr = tx.Commit()
		if terr != nil {
			handlePanic(terr, "failed to commit transaction")
		}

		fmt.Print(" [up migration] Added vpc_prefix.attachment and l2_network_segment_id. ")
		return nil
	}, func(ctx context.Context, db *bun.DB) error {
		if _, err := db.ExecContext(ctx, `
			ALTER TABLE "vpc_prefix" DROP COLUMN IF EXISTS l2_network_segment_id;
			ALTER TABLE "vpc_prefix" DROP COLUMN IF EXISTS attachment`); err != nil {
			return err
		}
		fmt.Print(" [down migration] Dropped vpc_prefix.attachment and l2_network_segment_id. ")
		return nil
	})
}
