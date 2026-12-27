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
use carbide_uuid::DbTable;
use carbide_uuid::machine::{HostMachineId, MachineId};
use config_version::ConfigVersion;
use model::power_manager::{PowerOptions, PowerState};
use sqlx::PgConnection;

use crate::DatabaseError;
use crate::db_read::DbReader;

#[cfg(test)]
mod test_explicit_columns;

/// Create a power option entry for a host into db.
pub async fn create(
    host_id: &MachineId,
    txn: &mut PgConnection,
) -> Result<PowerOptions, DatabaseError> {
    let query = format!(
        "INSERT INTO power_options ( host_id ) VALUES ($1) RETURNING {}",
        PowerOptions::db_table_columns(),
    );

    let options = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(host_id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))?;

    Ok(options)
}

pub async fn update_desired_state(
    host_id: &HostMachineId,
    power_state: PowerState,
    current_version: &ConfigVersion,
    txn: &mut PgConnection,
) -> Result<PowerOptions, DatabaseError> {
    let query = format!(
        "UPDATE power_options
        SET desired_power_state=$1, desired_power_state_version=$2
        WHERE host_id=$3
        RETURNING {}",
        PowerOptions::db_table_columns(),
    );

    let config_version = current_version.increment();

    let updated_value = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(power_state)
        .bind(config_version)
        .bind(host_id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))?;

    Ok(updated_value)
}

pub async fn get_all(conn: impl DbReader<'_>) -> Result<Vec<PowerOptions>, DatabaseError> {
    let query = format!(
        "SELECT {} FROM power_options",
        PowerOptions::db_table_columns(),
    );

    let all_options = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))?;

    Ok(all_options)
}

pub async fn get_by_ids(
    machine_ids: &[HostMachineId],
    conn: impl DbReader<'_>,
) -> Result<Vec<PowerOptions>, DatabaseError> {
    let query = format!(
        "SELECT {} FROM power_options WHERE host_id = ANY($1)",
        PowerOptions::db_table_columns(),
    );

    let all_options = sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(machine_ids)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))?;

    Ok(all_options)
}

/// Hold the power policy and observations stable for the caller's eligibility
/// snapshot. A concurrent writer returns false. A host without power options
/// returns true because the caller's host lock prevents a new attachment.
///
/// # Arguments
/// * `host_id` - Ready host whose power options the caller will read.
/// * `txn` - Transaction already holding the host row for update.
pub async fn try_lock_for_read(
    host_id: &HostMachineId,
    txn: &mut crate::Transaction<'_>,
) -> Result<bool, DatabaseError> {
    let query =
        "SELECT EXISTS (SELECT 1 FROM power_options WHERE host_id = $1 FOR SHARE SKIP LOCKED)
                     OR NOT EXISTS (SELECT 1 FROM power_options WHERE host_id = $1)";
    sqlx::query_scalar(query)
        .bind(host_id)
        .fetch_one(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

pub async fn persist(options: &PowerOptions, txn: &mut PgConnection) -> Result<(), DatabaseError> {
    let query = "UPDATE power_options SET 
                                    last_fetched_updated_at=$1, last_fetched_next_try_at=$2,
                                    last_fetched_power_state=$3, last_fetched_off_counter=$4,
                                    wait_until_time_before_performing_next_power_action=$5,
                                    tried_triggering_on_at=$6, tried_triggering_on_counter=$7
                                WHERE host_id=$8";

    sqlx::query(query)
        .bind(options.last_fetched_updated_at)
        .bind(options.last_fetched_next_try_at)
        .bind(options.last_fetched_power_state)
        .bind(options.last_fetched_off_counter)
        .bind(options.wait_until_time_before_performing_next_power_action)
        .bind(options.tried_triggering_on_at)
        .bind(options.tried_triggering_on_counter)
        .bind(options.host_id)
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(())
}
