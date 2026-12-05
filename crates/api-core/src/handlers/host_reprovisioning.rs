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
use ::rpc::forge as rpc;
use carbide_uuid::machine::{HostMachineId, MachineId, StableHostMachineId};
use itertools::Itertools;
use model::machine::{
    HostReprovisionState, InstanceState, LoadSnapshotOptions, ManagedHostState, ScoutUpgradeResult,
};
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data, truncate};
use crate::handlers::utils::{
    StateHandlerWakeupFailed, WakeupTrigger, convert_and_log_machine_id, grpc_request_deadline,
};

pub(crate) async fn reset_host_reprovisioning(
    api: &Api,
    request: Request<StableHostMachineId>,
) -> Result<Response<()>, Status> {
    log_request_data(&request);
    let machine_id = request.into_inner();

    let mut txn = api.txn_begin().await?;

    db::host_machine_update::reset_host_reprovisioning_request(&mut txn, &machine_id, false)
        .await?;
    txn.commit().await?;

    Ok(Response::new(()))
}

pub(crate) async fn trigger_host_reprovisioning(
    api: &Api,
    request: Request<rpc::HostReprovisioningRequest>,
) -> Result<Response<()>, Status> {
    use ::rpc::forge::host_reprovisioning_request::Mode;

    log_request_data(&request);
    let req = request.into_inner();
    let machine_id: StableHostMachineId = convert_and_log_machine_id(req.machine_id.as_ref())?;

    let mut txn = api.txn_begin().await?;

    let snapshot =
        db::managed_host::load_snapshot(&mut txn, &machine_id, LoadSnapshotOptions::default())
            .await?
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "machine",
                id: machine_id.to_string(),
            })?;

    if let Some(request) = snapshot.host_snapshot.reprovision_requested
        && request.started_at.is_some()
    {
        return Err(CarbideError::internal("reprovisioning is already started".to_string()).into());
    }

    let started_initiator = match req.mode() {
        Mode::Set => {
            let initiator = req.initiator().as_str_name();
            db::host_machine_update::trigger_host_reprovisioning_request(
                &mut txn,
                initiator,
                &machine_id,
            )
            .await?;
            Some(initiator)
        }
        Mode::Clear => {
            db::host_machine_update::clear_host_reprovisioning_request(&mut txn, &machine_id)
                .await?;
            None
        }
    };

    txn.commit().await?;

    // Manual initiations pair with the same completion emit the update
    // manager's automatic path gets, keeping the started-to-completed gap
    // truthful for every initiator. Counted only after the commit: a
    // rolled-back trigger never started anything.
    if let Some(initiator) = started_initiator {
        api.instrumentation.emit(
            crate::machine_update_manager::metrics::FirmwareUpdateProgress {
                target: crate::machine_update_manager::metrics::FirmwareUpdateTarget::Host,
                phase: crate::machine_update_manager::metrics::FirmwareUpdatePhase::Started,
                machine_id: machine_id.into(),
                detail: initiator.to_string(),
            },
        );
    }

    Ok(Response::new(()))
}

pub(crate) async fn list_hosts_waiting_for_reprovisioning(
    api: &Api,
    request: Request<rpc::HostReprovisioningListRequest>,
) -> Result<Response<rpc::HostReprovisioningListResponse>, Status> {
    log_request_data(&request);

    let hosts =
        db::machine::list_machines_requested_for_host_reprovisioning(&api.database_connection)
            .await?
            .into_iter()
            .map(
                |x| rpc::host_reprovisioning_list_response::HostReprovisioningListItem {
                    id: Some(x.id),
                    state: x.current_state().to_string(),
                    requested_at: x
                        .reprovision_requested
                        .as_ref()
                        .map(|a| a.requested_at.into()),
                    initiator: x
                        .reprovision_requested
                        .as_ref()
                        .map(|a| a.initiator.clone())
                        .unwrap_or_default(),
                    initiated_at: x
                        .reprovision_requested
                        .as_ref()
                        .map(|a| a.started_at.map(|x| x.into()))
                        .unwrap_or_default(),
                    user_approval_received: x
                        .reprovision_requested
                        .as_ref()
                        .map(|x| x.user_approval_received)
                        .unwrap_or_default(),
                },
            )
            .collect_vec();

    Ok(Response::new(rpc::HostReprovisioningListResponse { hosts }))
}

pub(crate) async fn mark_manual_firmware_upgrade_complete(
    api: &Api,
    request: Request<MachineId>,
) -> Result<Response<()>, Status> {
    log_request_data(&request);
    let machine_id = convert_and_log_machine_id(Some(&request.into_inner()))?;

    let mut txn = api.txn_begin().await?;

    db::host_machine_update::set_manual_firmware_upgrade_completed(&mut txn, &machine_id).await?;

    txn.commit().await?;

    Ok(Response::new(()))
}

pub(crate) async fn report_scout_firmware_upgrade_status(
    api: &Api,
    request: Request<rpc::ScoutFirmwareUpgradeStatusRequest>,
) -> Result<Response<()>, Status> {
    const REPORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

    // This persistence backstop includes pool acquisition, retries, and commit.
    // Scout's default transport and API admission budgets can expire earlier.
    // Preserve valid device results when an optional timeout header is malformed.
    let server_deadline = tokio::time::Instant::now() + REPORT_TIMEOUT;
    let deadline = grpc_request_deadline(&request)
        .ok()
        .flatten()
        .map_or(server_deadline, |caller| caller.min(server_deadline));
    log_request_data(&request);

    let req = request.into_inner();
    let machine_id: HostMachineId = convert_and_log_machine_id(req.machine_id.as_ref())?;

    if tokio::time::Instant::now() >= deadline {
        return Err(CarbideError::ScoutFirmwareReportDeadlineExceeded.into());
    }

    tokio::time::timeout_at(deadline, async {
        let db_error = |error| scout_database_error(error, deadline);
        loop {
            use db::machine::ManagedHostTransitionAdmission;

            let mut session = db::DbSessionGuard::acquire(api.pg_pool())
                .await
                .map_err(db_error)?;
            // PostgreSQL takes whole milliseconds. Rounding down can cancel SQL
            // before the request budget expires; allow at most one extra ms.
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now())
                + std::time::Duration::from_millis(1);
            let mut txn = session
                .begin_with_statement_timeout(remaining)
                .await
                .map_err(db_error)?;
            let machine: Option<model::machine::HostMachine> =
                db::machine::find_one(txn.as_mut(), &machine_id, Default::default())
                    .await
                    .map_err(db_error)?;
            let Some(machine) = machine else {
                txn.rollback().await.map_err(db_error)?;
                session.return_to_pool();
                return Err(CarbideError::NotFoundError {
                    kind: "machine",
                    id: machine_id.to_string(),
                }
                .into());
            };
            // Reject an obsolete task before reading or waiting on its DPUs.
            // Admission below verifies this same host token under its row lock;
            // a changed token causes a fresh read and authorization check.
            let mut new_state = machine.current_state().clone();
            let reprovision_state = match &mut new_state {
                ManagedHostState::HostReprovision {
                    reprovision_state, ..
                }
                | ManagedHostState::Assigned {
                    instance_state: InstanceState::HostReprovision { reprovision_state },
                } => Some(reprovision_state),
                _ => None,
            };
            let Some(HostReprovisionState::WaitingForScoutUpgrade {
                upgrade_task_id,
                result,
                ..
            }) = reprovision_state
            else {
                txn.rollback().await.map_err(db_error)?;
                session.return_to_pool();
                return Err(CarbideError::FailedPrecondition(format!(
                    "machine {machine_id} is not in WaitingForScoutUpgrade state"
                ))
                .into());
            };
            if req.upgrade_task_id != *upgrade_task_id {
                tracing::warn!(
                    %machine_id,
                    expected_upgrade_task_id = %upgrade_task_id,
                    reported_upgrade_task_id = %req.upgrade_task_id,
                    "Rejecting stale scout firmware upgrade status report",
                );
                txn.rollback().await.map_err(db_error)?;
                session.return_to_pool();
                return Err(CarbideError::FailedPrecondition(format!(
                    "scout firmware upgrade status task ID mismatch for machine {machine_id}"
                ))
                .into());
            }

            let dpu_ids = db::machine::find_dpu_ids_by_host_machine_id(txn.as_mut(), &machine_id)
                .await
                .map_err(db_error)?;
            match db::machine::try_prepare_managed_host_transition(
                txn.as_mut(),
                &machine_id,
                machine.state.version,
                &dpu_ids,
            )
            .await
            .map_err(db_error)?
            {
                ManagedHostTransitionAdmission::Acquired => {}
                ManagedHostTransitionAdmission::Contended(resource) => {
                    txn.rollback().await.map_err(db_error)?;
                    session.return_to_pool();
                    db::machine::wait_for_managed_host_transition_lock(
                        api.pg_pool(),
                        &resource,
                        deadline,
                    )
                    .await
                    .map_err(db_error)?;
                    continue;
                }
                ManagedHostTransitionAdmission::Stale => {
                    txn.rollback().await.map_err(db_error)?;
                    session.return_to_pool();
                    continue;
                }
            }

            // Keep the JSON state row small. Scout logs retain the captured,
            // sanitized output up to Scout's own capture limit.
            const MAX_STORED_OUTPUT_SIZE: usize = 1500;
            *result = Some(Box::new(ScoutUpgradeResult {
                success: req.success,
                exit_code: req.exit_code,
                stdout: truncate(req.stdout, MAX_STORED_OUTPUT_SIZE),
                stderr: truncate(req.stderr, MAX_STORED_OUTPUT_SIZE),
                error: truncate(req.error, MAX_STORED_OUTPUT_SIZE),
            }));

            let version = machine.state.version;
            if matches!(
                db::machine::try_update_controller_state(
                    &mut txn,
                    &machine_id,
                    version,
                    version.increment(),
                    &new_state,
                )
                .await
                .map_err(db_error)?,
                db::ConditionalWrite::NotApplied(_)
            ) {
                txn.rollback().await.map_err(db_error)?;
                session.return_to_pool();
                return Err(Status::aborted(
                    "scout firmware task state changed; retry completion report",
                ));
            }

            // Do not dispatch a commit once this handler knows its budget expired.
            // Cancellation after COMMIT was sent can still leave a committed result.
            if tokio::time::Instant::now() >= deadline {
                return Err(CarbideError::ScoutFirmwareReportDeadlineExceeded.into());
            }
            txn.commit().await.map_err(db_error)?;
            session.return_to_pool();
            return Ok::<(), Status>(());
        }
    })
    .await
    .map_err(|_| CarbideError::ScoutFirmwareReportDeadlineExceeded)??;

    if let Err(err) = api
        .machine_state_handler_enqueuer
        .enqueue_object(&machine_id)
        .await
    {
        api.instrumentation.emit(StateHandlerWakeupFailed {
            trigger: WakeupTrigger::ScoutFirmwareUpgradeStatus,
            machine_id: machine_id.into(),
            err: err.to_string(),
        });
    }

    Ok(Response::new(()))
}

fn scout_database_error(error: db::DatabaseError, deadline: tokio::time::Instant) -> Status {
    // PostgreSQL and Tokio can report cancellation in either order. Once the
    // request budget has elapsed, a SQL cancellation has the same deadline
    // status. A shorter operator limit or cancellation received before then
    // remains a database error, with Core's operator metadata and diagnostics.
    let error = CarbideError::from(error);
    if tokio::time::Instant::now() >= deadline && error.pg_sqlstate().as_deref() == Some("57014") {
        tracing::warn!(%error, "Scout SQL cancellation arrived after the report deadline");
        CarbideError::ScoutFirmwareReportDeadlineExceeded.into()
    } else {
        error.into()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[crate::sqlx_test]
    async fn sql_timeout_status_respects_the_remaining_request_budget(pool: sqlx::PgPool) {
        let mut connection = pool.acquire().await.unwrap();
        sqlx::query("SET statement_timeout = '10ms'")
            .execute(&mut *connection)
            .await
            .unwrap();
        // Real PostgreSQL time distinguishes SQL-first cancellation from the
        // virtual-clock tests of the enclosing Tokio deadline.
        for (budget, expected) in [
            (Duration::from_millis(10), tonic::Code::DeadlineExceeded),
            (Duration::from_secs(60), tonic::Code::Internal),
        ] {
            let deadline = tokio::time::Instant::now() + budget;
            let query = "SELECT pg_sleep(1)";
            let error = sqlx::query(query)
                .execute(&mut *connection)
                .await
                .unwrap_err();
            let status = scout_database_error(db::DatabaseError::query(query, error), deadline);
            assert_eq!(status.code(), expected);
            assert!(status.metadata().get("nico-error-code").is_some());
            if expected == tonic::Code::DeadlineExceeded {
                assert_eq!(
                    status.metadata().get("nico-error-code").unwrap(),
                    "NICO-API-504"
                );
            }
        }
    }
}
