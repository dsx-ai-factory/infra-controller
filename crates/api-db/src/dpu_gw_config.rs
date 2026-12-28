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

use std::collections::HashMap;

use carbide_uuid::machine::DpuMachineId;
use chrono::{DateTime, Utc};
use sqlx::PgConnection;

use crate::db_read::DbReader;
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

/// Records that the DPU applied `applied`, if that is the number Core would send it now. Returns
/// `None` when it is not: a report against an older number describes rows the DPU no longer gets
/// and is not stored. Otherwise returns whether the DPU had not reported `applied` before, which
/// is the only time something released can be let go. A DPU recorded as fenced that applies the
/// current number is back, so its fence is cleared.
pub async fn record_applied(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
    applied: i64,
) -> DatabaseResult<Option<bool>> {
    let query = "UPDATE dpu_gw_configs config
        SET applied_version = $2, reported_at = now(), fenced_at = NULL, updated_at = now()
        FROM (SELECT applied_version FROM dpu_gw_configs
            WHERE dpu_machine_id = $1 FOR UPDATE) previous
        WHERE config.dpu_machine_id = $1 AND config.version = $2
        RETURNING previous.applied_version IS DISTINCT FROM $2";
    sqlx::query_scalar(query)
        .bind(dpu_machine_id)
        .bind(applied)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Whether Core ever sent the DPU GW rows. A DPU that left the GW DPUs keeps getting a number,
/// with no rows, so it can report that it dropped what it had.
pub async fn exists(db: impl DbReader<'_>, dpu_machine_id: &DpuMachineId) -> DatabaseResult<bool> {
    let query = "SELECT EXISTS (SELECT 1 FROM dpu_gw_configs WHERE dpu_machine_id = $1)";
    sqlx::query_scalar(query)
        .bind(dpu_machine_id)
        .fetch_one(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Locks the rows of the DPUs a release waits for and returns the number each has now: those of
/// `dpus` that reported an applied number and are not fenced. A DPU that never reported renders
/// no GW object and is not waited for. Their digests are cleared, so the next rows each one
/// fetches carry a later number even when they did not change.
///
/// A build locks the same row before it reads what goes into the rows. If a build got there
/// first, the number returned is the one it settled, which may still carry the released object;
/// any build after the release goes without it. So a DPU that applied a later number dropped it.
pub async fn lock_waited(
    txn: &mut PgConnection,
    dpus: &[DpuMachineId],
) -> DatabaseResult<HashMap<DpuMachineId, i64>> {
    if dpus.is_empty() {
        return Ok(HashMap::new());
    }
    let query = "SELECT dpu_machine_id, version FROM dpu_gw_configs
        WHERE dpu_machine_id = ANY($1) AND applied_version IS NOT NULL AND fenced_at IS NULL
        ORDER BY dpu_machine_id FOR UPDATE";
    let waited: Vec<(DpuMachineId, i64)> = sqlx::query_as(query)
        .bind(dpus)
        .fetch_all(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if waited.is_empty() {
        return Ok(HashMap::new());
    }
    let locked: Vec<DpuMachineId> = waited.iter().map(|(dpu, _)| *dpu).collect();
    let query = "UPDATE dpu_gw_configs SET digest = '', updated_at = now()
        WHERE dpu_machine_id = ANY($1)";
    sqlx::query(query)
        .bind(locked)
        .execute(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(waited.into_iter().collect())
}

/// Locks the DPU's row and returns when it last reported an applied number. `None` when Core
/// never sent it GW rows.
pub async fn lock_reported_at(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
) -> DatabaseResult<Option<Option<DateTime<Utc>>>> {
    let query = "SELECT reported_at FROM dpu_gw_configs WHERE dpu_machine_id = $1 FOR UPDATE";
    sqlx::query_scalar(query)
        .bind(dpu_machine_id)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Records the DPU as fenced: powered off or cut off from its uplinks. Releases made from now
/// on do not wait for it.
pub async fn record_fenced(
    txn: &mut PgConnection,
    dpu_machine_id: &DpuMachineId,
) -> DatabaseResult<()> {
    let query = "UPDATE dpu_gw_configs SET fenced_at = now(), updated_at = now()
        WHERE dpu_machine_id = $1";
    sqlx::query(query)
        .bind(dpu_machine_id)
        .execute(txn)
        .await
        .map(|_| ())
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

    #[crate::sqlx_test]
    async fn only_the_current_number_is_recorded_as_applied(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dpu = dpu();
        let mut txn = crate::Transaction::begin(&pool).await?;
        let locked = lock(txn.as_pgconn(), &dpu).await?;
        assert_eq!(settle(txn.as_pgconn(), &dpu, &locked, "a").await?, 2);
        assert_eq!(record_applied(txn.as_pgconn(), &dpu, 1).await?, None);
        assert_eq!(record_applied(txn.as_pgconn(), &dpu, 2).await?, Some(true));
        // The same number again is stored and lets nothing go.
        assert_eq!(record_applied(txn.as_pgconn(), &dpu, 2).await?, Some(false));
        txn.commit().await?;

        let (applied, reported): (Option<i64>, bool) = sqlx::query_as(
            "SELECT applied_version, reported_at IS NOT NULL FROM dpu_gw_configs
            WHERE dpu_machine_id = $1",
        )
        .bind(dpu)
        .fetch_one(&pool)
        .await?;
        assert_eq!((applied, reported), (Some(2), true));
        Ok(())
    }
}
