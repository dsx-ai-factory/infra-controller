/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
//! Database operations for the GW config version of each DPU.
//!
//! Core keeps a number and a digest of the GW rows it sends a DPU, and raises
//! the number when the digest changes, so a number is never sent twice. A build
//! locks the DPU's row before it reads what goes into the rows, so a change
//! that commits after the lock is always in a later number.

use carbide_uuid::machine::DpuMachineId;
use sqlx::PgConnection;

use crate::{DatabaseError, DatabaseResult};

/// The number and digest Core last sent a DPU.
#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub struct DpuGwConfigVersion {
    pub version: i64,
    pub digest: String,
}

/// Locks the DPU's row until the transaction ends, creating it at number 1
/// with an empty digest when the DPU has none.
pub async fn lock(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
) -> DatabaseResult<DpuGwConfigVersion> {
    let query = "INSERT INTO dpu_gw_configs (dpu_machine_id, version, digest)
        VALUES ($1, 1, '') ON CONFLICT (dpu_machine_id) DO NOTHING";
    sqlx::query(query)
        .bind(dpu_machine_id)
        .execute(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let query = "SELECT version, digest FROM dpu_gw_configs
        WHERE dpu_machine_id = $1 FOR UPDATE";
    sqlx::query_as(query)
        .bind(dpu_machine_id)
        .fetch_one(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Returns the number for rows with `digest`: the locked number when the
/// digest is unchanged, the next one otherwise. Call [`lock`] first in the
/// same transaction.
pub async fn settle(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
    locked: &DpuGwConfigVersion,
    digest: &str,
) -> DatabaseResult<i64> {
    if locked.digest == digest {
        return Ok(locked.version);
    }
    let query = "UPDATE dpu_gw_configs
        SET version = version + 1, digest = $2, updated_at = now()
        WHERE dpu_machine_id = $1 RETURNING version";
    sqlx::query_scalar(query)
        .bind(dpu_machine_id)
        .bind(digest)
        .fetch_one(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};

    use super::*;

    fn dpu() -> DpuMachineId {
        MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [0x21; 32],
            MachineType::Dpu,
        )
        .try_into()
        .unwrap()
    }

    #[crate::sqlx_test]
    async fn the_number_rises_with_each_new_digest_and_never_repeats(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dpu = dpu();
        let mut seen = Vec::new();
        for digest in ["a", "a", "b", "a"] {
            let mut txn = crate::Transaction::begin(&pool).await?;
            let locked = lock(txn.as_pgconn(), &dpu).await?;
            seen.push(settle(txn.as_pgconn(), &dpu, &locked, digest).await?);
            txn.commit().await?;
        }
        // Returning to digest "a" still takes a new number.
        assert_eq!(seen, vec![2, 2, 3, 4]);
        Ok(())
    }
}
