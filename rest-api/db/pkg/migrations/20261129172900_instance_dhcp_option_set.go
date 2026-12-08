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

		// The DHCP Option Set that an Instance with the External OS boots from. On a fresh
		// database the initial migration creates the column before dhcp_option_set exists,
		// so the constraint is added here.
		_, err := tx.ExecContext(ctx, `ALTER TABLE instance ADD COLUMN IF NOT EXISTS dhcp_option_set_id UUID`)
		handleError(tx, err)
		_, err = tx.ExecContext(ctx, `ALTER TABLE instance DROP CONSTRAINT IF EXISTS instance_dhcp_option_set_id_fkey`)
		handleError(tx, err)
		_, err = tx.ExecContext(ctx, `ALTER TABLE instance ADD CONSTRAINT instance_dhcp_option_set_id_fkey FOREIGN KEY (dhcp_option_set_id) REFERENCES public.dhcp_option_set(id)`)
		handleError(tx, err)

		terr = tx.Commit()
		if terr != nil {
			handlePanic(terr, "failed to commit transaction")
		}

		fmt.Print(" [up migration] Added 'dhcp_option_set_id' column to 'instance' table successfully. ")
		return nil
	}, func(ctx context.Context, db *bun.DB) error {
		fmt.Print(" [down migration] ")
		return nil
	})
}
