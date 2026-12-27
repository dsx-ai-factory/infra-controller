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

//! Store verified firmware and possible writes on the host row.

use carbide_uuid::machine::HostMachineId;
use model::machine::nic_firmware::baseline::NicFirmwareBaseline;
use model::machine::status::MlxDeviceObservation;
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult, Transaction};

/// Read the saved approvals, pending writes and any collection awaiting lockdown
/// verification. A missing host or SQL NULL returns `None`.
pub async fn find(
    db: impl DbReader<'_>,
    host: HostMachineId,
) -> DatabaseResult<Option<NicFirmwareBaseline>> {
    let query = "SELECT nic_firmware_baseline FROM machines WHERE id = $1 AND nic_firmware_baseline IS NOT NULL";
    let saved: Option<Json<NicFirmwareBaseline>> = sqlx::query_scalar(query)
        .bind(host)
        .fetch_optional(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(saved.map(|b| b.0))
}

/// Merge a change with the latest firmware record while holding the host row lock.
pub async fn update<T>(
    txn: &mut Transaction<'_>,
    host: HostMachineId,
    change: impl FnOnce(&mut NicFirmwareBaseline) -> T,
) -> DatabaseResult<T> {
    edit(txn, host, false, |baseline, _| change(baseline)).await
}

/// Read the inventory and change the firmware record under the same row lock.
/// Callers updating controller state take its history lock first.
pub async fn update_with_inventory<T>(
    txn: &mut Transaction<'_>,
    host: HostMachineId,
    change: impl FnOnce(&mut NicFirmwareBaseline, Option<&MlxDeviceObservation>) -> T,
) -> DatabaseResult<T> {
    edit(txn, host, true, change).await
}

async fn edit<T>(
    txn: &mut PgConnection,
    host: HostMachineId,
    read_inventory: bool,
    change: impl FnOnce(&mut NicFirmwareBaseline, Option<&MlxDeviceObservation>) -> T,
) -> DatabaseResult<T> {
    let query = "SELECT nic_firmware_baseline, CASE WHEN $2 THEN mlx_device_observation END
                 FROM machines WHERE id = $1 FOR NO KEY UPDATE";
    let (saved, observation): (
        Option<Json<NicFirmwareBaseline>>,
        Option<Json<MlxDeviceObservation>>,
    ) = sqlx::query_as(query)
        .bind(host)
        .bind(read_inventory)
        .fetch_one(&mut *txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    let previous = saved.map(|b| b.0).unwrap_or_default();
    let mut baseline = previous.clone();
    let result = change(&mut baseline, observation.as_ref().map(|o| &o.0));
    if baseline != previous {
        let query = "UPDATE machines SET nic_firmware_baseline = $2 WHERE id = $1";
        sqlx::query(query)
            .bind(host)
            .bind((baseline != NicFirmwareBaseline::default()).then_some(Json(baseline)))
            .execute(txn)
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
    }
    Ok(result)
}
