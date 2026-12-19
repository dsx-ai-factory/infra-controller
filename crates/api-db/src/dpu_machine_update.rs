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
use carbide_uuid::machine::HostMachineId;
use model::dpu_machine_update::DpuMachineUpdate;
use model::machine::{
    DpuMachine, HostHealthConfig, LoadSnapshotOptions, ManagedHostState, ReprovisionRequest,
};
use model::machine_update_module::{
    AutomaticFirmwareUpdateReference, DPU_FIRMWARE_UPDATE_TARGET, DpuReprovisionInitiator,
    HOST_UPDATE_HEALTH_PROBE_ID, HOST_UPDATE_HEALTH_REPORT_SOURCE,
};
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{
    ConditionalWrite, ControllerStateNotCurrent, DatabaseError, DatabaseResult, Transaction,
};

#[cfg(test)]
mod tests;

pub async fn get_fw_updates_running_count(conn: impl DbReader<'_>) -> Result<i64, DatabaseError> {
    let query = r#"SELECT COUNT(*) as count FROM machines m
            WHERE (reprovisioning_requested->>'update_firmware')::boolean is true
            AND reprovisioning_requested->>'started_at' IS NOT NULL;"#;
    let (count,): (i64,) = sqlx::query_as(query)
        .fetch_one(conn)
        .await
        .map_err(|e| DatabaseError::new("get_fw_updates_running_count", e))?;

    Ok(count)
}

/// Queues every supplied DPU atomically. Returns false if a Ready DPU already
/// has a request, preserving it and rolling back this batch. A missing Ready
/// row remains `NotFoundError`; other database errors propagate.
pub async fn trigger_reprovisioning_for_managed_host(
    txn: &mut PgConnection,
    machine_updates: &[DpuMachineUpdate],
) -> Result<bool, DatabaseError> {
    let mut inner_txn = Transaction::begin_inner(txn).await?;

    for machine_update in machine_updates {
        let query = r#"SELECT reprovisioning_requested IS NOT NULL FROM machines
            WHERE controller_state = '{"state": "ready"}' AND id = $1 FOR UPDATE"#;
        let has_request: bool = sqlx::query_scalar(query)
            .bind(machine_update.dpu_machine_id)
            .fetch_one(inner_txn.as_pgconn())
            .await
            .map_err(|error| match error {
                sqlx::Error::RowNotFound => DatabaseError::NotFoundError {
                    kind: "trigger_reprovisioning_for_managed_host",
                    id: machine_update.dpu_machine_id.to_string(),
                },
                _ => DatabaseError::query(query, error),
            })?;
        if has_request {
            inner_txn.rollback().await?;
            return Ok(false);
        }

        let initiator = DpuReprovisionInitiator::Automatic(AutomaticFirmwareUpdateReference {
            from: machine_update.firmware_version.clone(),
            to: "".to_string(),
        });

        let reprovision_time = chrono::Utc::now();
        let req = ReprovisionRequest {
            requested_at: reprovision_time,
            initiator: initiator.to_string(),
            update_firmware: true,
            started_at: None,
            combined_route: None,
            user_approval_received: false,
            restart_reprovision_requested_at: reprovision_time,
        };

        let query = r#"UPDATE machines SET reprovisioning_requested=$1
            WHERE controller_state = '{"state": "ready"}' AND id=$2
            AND reprovisioning_requested IS NULL RETURNING id"#;
        sqlx::query(query)
            .bind(sqlx::types::Json(req))
            .bind(machine_update.dpu_machine_id)
            .fetch_one(inner_txn.as_pgconn())
            .await
            .map_err(|err: sqlx::Error| match err {
                sqlx::Error::RowNotFound => DatabaseError::NotFoundError {
                    kind: "trigger_reprovisioning_for_managed_host",
                    id: machine_update.dpu_machine_id.to_string(),
                },
                _ => DatabaseError::query(query, err),
            })?;
    }

    inner_txn.commit().await?;

    Ok(true)
}

pub async fn get_reprovisioning_machines(
    conn: impl DbReader<'_>,
) -> Result<Vec<DpuMachineUpdate>, DatabaseError> {
    let reference = AutomaticFirmwareUpdateReference::REF_NAME.to_string() + "%";

    let query = r#"SELECT mi.machine_id AS host_machine_id, m.id AS dpu_machine_id, '' AS firmware_version
            FROM machines m
            INNER JOIN machine_interfaces mi ON m.id = mi.attached_dpu_machine_id
            WHERE m.reprovisioning_requested->>'initiator' like $1
            AND mi.interface_type != 'Bmc'
            AND mi.attached_dpu_machine_id != mi.machine_id;"#;

    let result: Vec<DpuMachineUpdate> = sqlx::query_as(query)
        .bind(&reference)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;

    Ok(result)
}

/// Persist the live NIC component readback for a combined automatic DPU update.
/// The caller holds the host's controller-state lock and commits the verified
/// transition in this transaction. Missing inputs, a detached DPU, a superseded request,
/// busy dependencies, and a missing DPU record or changed topology version all return
/// `NotApplied`. Roll back and reload for another verification. A changed version clears
/// its old release date. The write preserves unrelated hardware data and pending discovery.
///
/// # Arguments
/// * `txn` - The transaction committing this DPU's verification.
/// * `host` - Host whose state transition will update every attached DPU.
/// * `dpu` - The DPU request and previous NIC version observed before the BMC read.
/// * `verified` - The live version accepted by the automatic update policy.
pub async fn record_verified_nic_version(
    txn: &mut Transaction<'_>,
    host: &HostMachineId,
    dpu: &DpuMachine,
    verified: &str,
) -> DatabaseResult<ConditionalWrite<(), ControllerStateNotCurrent>> {
    let rejected = ConditionalWrite::NotApplied(ControllerStateNotCurrent);
    let (Some(expected), Some(previous)) = (
        &dpu.reprovision_requested,
        dpu.reported_nic_firmware_version(),
    ) else {
        return Ok(rejected);
    };
    // Public Restart locks the whole DPU group. Acquire the history and row locks
    // needed by the later state transition before taking any one DPU out of order.
    let attached = crate::machine::try_lock_attached_dpu_states(txn, host).await?;
    if attached.is_none_or(|ids| !ids.contains(&dpu.id)) {
        return Ok(rejected);
    }
    // Decode before comparing: older requests omit optional fields.
    let query =
        "SELECT COALESCE(reprovisioning_requested, 'null'::jsonb) FROM machines WHERE id = $1";
    let current: sqlx::types::Json<Option<ReprovisionRequest>> = sqlx::query_scalar(query)
        .bind(dpu.id)
        .fetch_one(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if current.0.as_ref() != Some(expected) {
        return Ok(rejected);
    }
    // Preserve independent topology fields and the discovery refresh flag. If
    // discovery changed this version during the BMC read, collect a new sample.
    // Serde omits an empty firmware_version from an existing DpuData object.
    let query = r#"WITH matching_topology AS (
                     SELECT machine_id FROM machine_topologies
                     WHERE machine_id = $1
                       AND jsonb_typeof(topology #> '{discovery_data,Info,dpu_info}') = 'object'
                       AND COALESCE(topology #> '{discovery_data,Info,dpu_info,firmware_version}',
                                    '""'::jsonb) = to_jsonb($2::text)
                     FOR UPDATE SKIP LOCKED
                 )
                 UPDATE machine_topologies AS mt SET topology = CASE WHEN $2::text = $3::text
                     THEN mt.topology ELSE jsonb_set(mt.topology #- '{discovery_data,Info,dpu_info,firmware_date}',
                         '{discovery_data,Info,dpu_info,firmware_version}', to_jsonb($3::text)) END
                 FROM matching_topology WHERE mt.machine_id = matching_topology.machine_id"#;
    let updated = sqlx::query(query)
        .bind(dpu.id)
        .bind(previous)
        .bind(verified)
        .execute(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(if updated.rows_affected() == 1 {
        ConditionalWrite::Applied(())
    } else {
        rejected
    })
}

pub async fn get_updated_machines<DB>(
    conn: &mut DB,
    host_health_config: HostHealthConfig,
) -> Result<Vec<DpuMachineUpdate>, DatabaseError>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    let machine_ids = crate::managed_host::load_host_ids(&mut *conn).await?;
    let snapshots = crate::managed_host::load_by_machine_ids(
        conn,
        &machine_ids,
        LoadSnapshotOptions {
            include_history: false,
            include_instance_data: false,
            host_health_config,
        },
    )
    .await?;

    let updated_machines: Vec<DpuMachineUpdate> = snapshots
        .into_iter()
        .filter_map(|(machine_id, managed_host)| {
            // Skip looking at any machines that are not marked for updates
            if !managed_host
                .host_snapshot
                .health_reports
                .merges
                .get(HOST_UPDATE_HEALTH_REPORT_SOURCE)
                .is_some_and(|updater_report| {
                    updater_report.alerts.iter().any(|alert| {
                        alert.id == *HOST_UPDATE_HEALTH_PROBE_ID
                            && alert.target.as_deref() == Some(DPU_FIRMWARE_UPDATE_TARGET)
                    })
                })
            {
                return None;
            }
            // Skip any machines that are not done updating
            if !matches!(managed_host.managed_state, ManagedHostState::Ready) {
                return None;
            }
            // Check if all DPUs have the `reprovisioning_requested` flag cleared
            if managed_host
                .dpu_snapshots
                .iter()
                .any(|dpu| dpu.reprovision_requested.is_some())
            {
                return None;
            }

            let dpf_managed = managed_host.host_snapshot.config.dpf.used_for_ingestion;

            // We only signal an update as complete once ALL DPUs are done
            // That prevents removing the updating flags from the Host
            // if just one DPU completes the update
            let completed_updates: Result<Vec<DpuMachineUpdate>, DatabaseError> = managed_host
                .dpu_snapshots
                .iter()
                .map(|dpu| {
                    Ok(DpuMachineUpdate {
                        host_machine_id: machine_id,
                        dpu_machine_id: dpu.id,
                        firmware_version: dpu
                            .reported_nic_firmware_version()
                            .unwrap_or_default()
                            .to_owned(),
                        dpf_managed,
                    })
                })
                .collect();

            Some(completed_updates)
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();

    Ok(updated_machines)
}
