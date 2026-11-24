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
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{
    InstanceState, ManagedHostState, ManagedHostStateSnapshot, ReprovisionRequest,
};
use model::machine_update_module::{
    AutomaticFirmwareUpdateReference, DPU_FIRMWARE_UPDATE_TARGET, DpuReprovisionInitiator,
    HOST_UPDATE_HEALTH_PROBE_ID, HOST_UPDATE_HEALTH_REPORT_SOURCE,
};
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{DatabaseError, Transaction};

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

pub struct CompletedDpuUpdates {
    pub host_machine_id: HostMachineId,
    pub dpus: Vec<DpuMachineUpdate>,
    inspected_report: String,
}

impl CompletedDpuUpdates {
    /// A missing host, missing report or replacement report leaves cleanup unapplied.
    pub async fn try_remove_marker(&self, txn: &mut PgConnection) -> Result<bool, DatabaseError> {
        let query = "UPDATE machines SET health_reports = health_reports #- ARRAY['merges', $2]
                     WHERE id = $1 AND health_reports->'merges'->$2 = $3::text::jsonb";
        let result = sqlx::query(query)
            .bind(self.host_machine_id)
            .bind(HOST_UPDATE_HEALTH_REPORT_SOURCE)
            .bind(&self.inspected_report)
            .execute(txn)
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
        Ok(result.rows_affected() == 1)
    }
}

pub async fn get_updated_machines<DB>(
    conn: &mut DB,
) -> Result<Vec<CompletedDpuUpdates>, DatabaseError>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    let machine_ids = crate::machine::find_machine_ids::<HostMachineId>(
        &mut *conn,
        MachineSearchConfig {
            only_with_health_alert: Some(HOST_UPDATE_HEALTH_REPORT_SOURCE.to_owned()),
            include_predicted_host: true,
            ..Default::default()
        },
    )
    .await?;
    if machine_ids.is_empty() {
        return Ok(Vec::new());
    }

    #[derive(sqlx::FromRow)]
    struct MarkedHost {
        #[sqlx(flatten)]
        host: ManagedHostStateSnapshot,
        inspected_report: Option<String>,
    }

    // Capture the stored marker in the same snapshot as readiness and firmware.
    // Reserializing the typed report would lose legacy nulls and unrecognized fields.
    let mut query =
        sqlx::QueryBuilder::new("SELECT s.*, s.host_snapshot->'health_reports'->'merges'->>");
    query
        .push_bind(HOST_UPDATE_HEALTH_REPORT_SOURCE)
        .push(" AS inspected_report FROM (")
        .push(crate::queries::MANAGED_HOSTS_NO_HISTORY.as_str());
    // Keep the singleton index lookup used by managed_host::load_by_machine_ids.
    if let [id] = machine_ids.as_slice() {
        query.push(" WHERE m.id = ").push_bind(id);
    } else {
        query
            .push(" WHERE m.id = ANY(")
            .push_bind(&machine_ids)
            .push(")");
    }
    query.push(") s");
    let snapshots: Vec<MarkedHost> = query
        .build_query_as()
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| DatabaseError::new("get_updated_machines", e))?;

    let mut completed = Vec::new();
    for MarkedHost {
        host,
        inspected_report,
    } in snapshots
    {
        let Some(inspected_report) = inspected_report else {
            continue;
        };
        let host_machine_id = host.host_snapshot.id;
        if !host
            .host_snapshot
            .health_reports
            .merges
            .get(HOST_UPDATE_HEALTH_REPORT_SOURCE)
            .is_some_and(|report| {
                report.alerts.iter().any(|alert| {
                    alert.id == *HOST_UPDATE_HEALTH_PROBE_ID
                        && alert.target.as_deref() == Some(DPU_FIRMWARE_UPDATE_TARGET)
                })
            })
        {
            continue;
        }
        if !matches!(
            host.managed_state,
            ManagedHostState::Ready
                | ManagedHostState::Assigned {
                    instance_state: InstanceState::Ready
                }
        ) || host
            .dpu_snapshots
            .iter()
            .any(|dpu| dpu.reprovision_requested.is_some())
        {
            continue;
        }
        let dpus = host
            .dpu_snapshots
            .iter()
            .map(|dpu| DpuMachineUpdate {
                host_machine_id,
                dpu_machine_id: dpu.id,
                firmware_version: dpu
                    .status
                    .hardware_info
                    .as_ref()
                    .and_then(|info| info.dpu_info.as_ref())
                    .map(|info| info.firmware_version.clone())
                    .unwrap_or_default(),
                dpf_managed: host.host_snapshot.config.dpf.used_for_ingestion,
            })
            .collect();
        completed.push(CompletedDpuUpdates {
            host_machine_id,
            dpus,
            inspected_report,
        });
    }
    Ok(completed)
}
