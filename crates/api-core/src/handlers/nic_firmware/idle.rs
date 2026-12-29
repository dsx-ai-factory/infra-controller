// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Operator access to the machine update manager's idle NIC request.

use std::time::Duration;

use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
use carbide_libmlx_model::firmware::operation::FirmwareOperationState;
use carbide_machine_controller::io::MachineStateControllerIO;
use carbide_uuid::machine::{HostMachineId, MachineId};
use db::db_read::AsDbReader;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::NicFirmwarePreparation;
use model::machine::nic_firmware::{
    NicFirmwareLockdownResult, NicFirmwareOperation, NicFirmwarePhase,
};
use model::machine::{
    HardwareInfoScope, LoadSnapshotOptions, MachineState, ManagedHostState, ReadyBootConfigState,
};
use model::machine_pending_action::MachinePendingActionActor;
use rpc::forge as rpc;
use state_controller::controller::db::try_lock_idle_object;
use tokio::time::Instant;
use tonic::{Request, Response, Status};

use crate::api::{Api, log_request_data};
use crate::cfg::file::CarbideConfig;
use crate::handlers::utils::convert_and_log_machine_id;
use crate::{CarbideError, CarbideResult};

// Bound checkout, lock waits and commit together. A lost response can follow a commit.
const DATABASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Both operator calls settle a bounded transaction before returning the connection.
enum IdleRequestAction {
    Queue,
    Status,
}

/// Apply one deadline to pool checkout, the request and its commit or rollback.
/// A shorter PostgreSQL statement timeout still applies inside the transaction.
///
/// # Arguments
/// * `api` - Core service with the operational pool and site policy.
/// * `id` - Host to queue or inspect.
/// * `action` - Queue intent under the host locks, or read a repeatable snapshot.
async fn run_request(
    api: &Api,
    id: HostMachineId,
    action: IdleRequestAction,
) -> CarbideResult<rpc::NicFirmwareUpdateStatus> {
    let message = match action {
        IdleRequestAction::Queue => "NIC firmware request timed out; read status before retrying",
        IdleRequestAction::Status => "NIC firmware status read timed out",
    };
    let deadline = Instant::now() + DATABASE_TIMEOUT;
    let attempt = async {
        let mut session = match db::DbSessionGuard::acquire(api.pg_pool()).await {
            Err(db::DatabaseError::Sqlx(error))
                if matches!(error.source, sqlx::Error::PoolTimedOut) =>
            {
                return Err(CarbideError::NicFirmwareDeadlineExceeded(message));
            }
            result => result?,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_millis(1) {
            session.return_to_pool();
            return Err(CarbideError::NicFirmwareDeadlineExceeded(message));
        }
        let (txn, result) = match action {
            IdleRequestAction::Queue => {
                let mut txn = session.begin_with_statement_timeout(remaining).await?;
                let result = queue(api, &mut txn, id).await;
                (txn, result)
            }
            IdleRequestAction::Status => {
                let mut txn = session.begin_read_only_snapshot(remaining).await?;
                let result = read_status(&mut txn, id, &api.runtime_config).await;
                (txn, result)
            }
        };
        // Return a healthy connection after rejection. If rollback also fails, the
        // session guard discards the connection and the caller gets the original error.
        if result.is_ok() {
            txn.commit().await?;
        } else if let Err(error) = txn.rollback().await {
            tracing::warn!(machine_id = %id, %error, "Unable to roll back idle NIC firmware transaction");
            return result;
        }
        session.return_to_pool();
        result
    };
    match tokio::time::timeout_at(deadline, attempt).await {
        Err(_) => Err(CarbideError::NicFirmwareDeadlineExceeded(message)),
        Ok(Err(error)) if error.pg_sqlstate().as_deref() == Some("57014") => {
            tracing::warn!(%error, "PostgreSQL cancelled an idle NIC firmware query");
            Err(CarbideError::NicFirmwareDeadlineExceeded(message))
        }
        Ok(Err(error))
            if error.pg_sqlstate().as_deref() == Some("55P03")
                || error.is_retryable_transaction_error() =>
        {
            tracing::warn!(%error, "Idle NIC firmware transaction encountered contention");
            Err(CarbideError::UnavailableError(
                "NIC firmware database is busy, retry after the concurrent operation".into(),
            ))
        }
        Ok(result) => result,
    }
}

/// Queue the configured selection for ordinary idle preflight and admission.
///
/// # Arguments
/// * `api` - Core service with the site's admission settings and operational pool.
/// * `request` - Operator request naming the unassigned host.
pub(crate) async fn request(
    api: &Api,
    request: Request<rpc::RequestNicFirmwareUpdateRequest>,
) -> Result<Response<rpc::NicFirmwareUpdateStatus>, Status> {
    log_request_data(&request);
    let id = host_id(request.get_ref().machine_id.as_ref())?;
    if !api
        .runtime_config
        .firmware_global
        .nic_firmware_updates_enabled
    {
        return Err(
            CarbideError::FailedPrecondition("NIC firmware updates are disabled".into()).into(),
        );
    }
    run_request(api, id, IdleRequestAction::Queue)
        .await
        .map(Response::new)
        .map_err(Into::into)
}

/// Read eligibility and return the saved request from the same transaction.
/// SKU replacement takes the catalog before machine rows. Allocation and the
/// update manager share the host history and row locks.
///
/// # Arguments
/// * `api` - Site eligibility and admission settings.
/// * `txn` - Request transaction, held through the status read and commit.
/// * `id` - Host the operator selected.
async fn queue(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    id: HostMachineId,
) -> CarbideResult<rpc::NicFirmwareUpdateStatus> {
    if !db::sku::try_lock_for_machine_snapshot(txn).await? {
        return Err(CarbideError::UnavailableError(
            "SKU replacement is in progress, retry the NIC firmware request".into(),
        ));
    }
    // Do not hold up SKU replacement while a controller or an allocation owns the host.
    if !db::machine::try_lock_machine_state_history(txn, &id.into()).await?
        || !db::machine::try_lock_by_id_for_update(txn, &id.into()).await?
    {
        if db::machine::lookup_managed_host_state(&mut *txn, id.into())
            .await?
            .is_none()
        {
            return Err(missing_host(id));
        }
        return Err(CarbideError::UnavailableError(
            "host is busy, retry the NIC firmware request".into(),
        ));
    }
    if !db::machine::try_lock_nic_firmware_dependencies(txn, &id).await? {
        if db::machine::has_recorded_managed_host_failure(&mut *txn, &id).await? {
            return Err(CarbideError::FailedPrecondition(
                "host or attached DPU has a recorded failure".into(),
            ));
        }
        return Err(CarbideError::UnavailableError(
            "host or attached DPU is busy, retry the NIC firmware request".into(),
        ));
    }
    if api.runtime_config.power_manager_options.enabled
        && !db::power_options::try_lock_for_read(&id, txn).await?
    {
        return Err(CarbideError::UnavailableError(
            "host power policy is busy, retry the NIC firmware request".into(),
        ));
    }
    let snapshot = db::managed_host::load_snapshot_with_hardware_info_scope(
        txn,
        &id.into(),
        LoadSnapshotOptions::default().with_host_health(api.runtime_config.host_health),
        HardwareInfoScope::WithoutComponents,
    )
    .await?
    .ok_or_else(|| missing_host(id))?;
    let baseline = db::nic_firmware::baseline::find(&mut *txn, id)
        .await?
        .unwrap_or_default();
    if matches!(baseline.idle_update, Some(NicFirmwareIdleUpdate::Started)) {
        return Err(CarbideError::FailedPrecondition(
            "NIC maintenance already reserved this host".into(),
        ));
    }
    snapshot.is_usable_as_instance(false).map_err(|reason| {
        CarbideError::FailedPrecondition(format!(
            "host is not eligible for an idle NIC update: {reason}"
        ))
    })?;
    if let Some(reason) =
        crate::nic_firmware::locked_idle_wait_reason(txn, &snapshot, &api.runtime_config).await?
    {
        return Err(CarbideError::FailedPrecondition(reason.into()));
    }
    // The operator gets an immediate refusal for conflicting hardware work.
    // The manager can wait through the same work for an existing idle request.
    let host = &snapshot.host_snapshot;
    if host.reset_requested.is_some()
        || host
            .status
            .hardware_dispatch
            .as_ref()
            .is_some_and(|command| command.is_pending())
        || host
            .status
            .last_reboot_requested
            .is_some_and(|reboot| reboot.restart_verified == Some(false))
        || snapshot.dpu_snapshots.iter().any(|dpu| {
            dpu.status
                .last_reboot_requested
                .is_some_and(|reboot| reboot.restart_verified == Some(false))
        })
        || baseline.restoring.is_some()
    {
        return Err(CarbideError::FailedPrecondition(
            "host has conflicting hardware work".into(),
        ));
    }
    if baseline.idle_update.is_none() {
        // A Ready handler can already have sent a DPU restart even when the
        // pending restart was cleared. Let that handler commit its reboot evidence.
        if !try_lock_idle_object::<MachineStateControllerIO>(txn, &id).await? {
            return Err(CarbideError::UnavailableError(
                "machine state controller is busy, retry the NIC firmware request".into(),
            ));
        }
        create_request(txn, id).await?;
    }
    read_status(txn, id, &api.runtime_config).await
}

/// Save new idle intent and advance the Ready revision used by Scout while the
/// caller holds the host, attached DPU, and machine state controller locks.
///
/// # Arguments
/// * `txn` - Transaction that established eligibility and holds those locks.
/// * `id` - Ready host with no saved idle request.
async fn create_request(txn: &mut db::Transaction<'_>, id: HostMachineId) -> CarbideResult<()> {
    let requested_at = db::machine::database_now(&mut *txn).await?;
    let pending = NicFirmwareIdleUpdate::Pending {
        preparation: NicFirmwarePreparation {
            requested_at,
            retry_inventory_after: None,
            preflight_inventory_received_at: None,
            diagnostic: Some("waiting for fresh NIC inventory".into()),
            targets: Vec::new(),
            observed_dispatch: None,
        },
        scout: None,
    };
    db::nic_firmware::baseline::update(txn, id, |baseline| {
        baseline.idle_update = Some(pending);
    })
    .await?;
    // The baseline trigger clears attribution for a new request. Record the
    // operator in the same transaction so other readers see the correct source.
    db::nic_firmware::idle::mark_operator_request(txn, id).await?;
    // A delayed reply for a withdrawn request must not satisfy its replacement.
    db::machine::update_state(txn, &id, &ManagedHostState::Ready).await?;
    Ok(())
}

/// Read the request and host progress together, including when admission is disabled.
///
/// # Arguments
/// * `api` - Core service supplying the read-only snapshot and current site policy.
/// * `request` - Status poll naming the host.
pub(crate) async fn status(
    api: &Api,
    request: Request<rpc::GetNicFirmwareUpdateStatusRequest>,
) -> Result<Response<rpc::NicFirmwareUpdateStatus>, Status> {
    log_request_data(&request);
    let id = host_id(request.get_ref().machine_id.as_ref())?;
    run_request(api, id, IdleRequestAction::Status)
        .await
        .map(Response::new)
        .map_err(Into::into)
}

/// Require a host ID, including when the protobuf contains an empty nested message.
///
/// # Arguments
/// * `id` - Machine ID as received from the request or status RPC.
fn host_id(id: Option<&MachineId>) -> CarbideResult<HostMachineId> {
    convert_and_log_machine_id(id.filter(|id| !id.is_placeholder()))
}

/// Identify the missing machine consistently for request and status callers.
///
/// # Arguments
/// * `id` - Host missing from the caller's transaction.
fn missing_host(id: HostMachineId) -> CarbideError {
    CarbideError::NotFoundError {
        kind: "machine",
        id: id.to_string(),
    }
}

/// Project the saved lifecycle and its current blockers. All reads use the same
/// read-only snapshot or the queue transaction holding the host and dependencies.
///
/// # Arguments
/// * `db` - The caller's transaction.
/// * `id` - Host whose idle request is being inspected.
/// * `config` - Live admission policy and Scout reporting window for pending work.
async fn read_status(
    db: &mut impl AsDbReader,
    id: HostMachineId,
    config: &CarbideConfig,
) -> CarbideResult<rpc::NicFirmwareUpdateStatus> {
    let saved = db::nic_firmware::idle::read_request(db.as_db_reader(), id)
        .await?
        .ok_or_else(|| missing_host(id))?;
    let mut status = rpc::NicFirmwareUpdateStatus {
        machine_id: Some(id.into()),
        host_state: saved.host_state.to_string(),
        state_reason: saved.state_reason.map(Into::into),
        state: rpc::NicFirmwareUpdateState::NoRequest.into(),
        ..Default::default()
    };
    let Some(request) = saved.idle_update else {
        return Ok(status);
    };
    status.initiator = Some(
        match saved.requested_by {
            Some(MachinePendingActionActor::AdminCli) => rpc::UpdateInitiator::AdminCli,
            Some(MachinePendingActionActor::Automatic) | None => rpc::UpdateInitiator::Automatic,
        }
        .into(),
    );
    let recorded_failure = db::machine::recorded_managed_host_failure(db.as_db_reader(), &id)
        .await?
        .map(|(machine, details)| format!("{machine}: {details}"));
    // A host may leave Ready after the request is queued. Its terminal state
    // can explain either a pending or reserved request independently of failure_details.
    status.diagnostic = match &saved.host_state {
        ManagedHostState::BootConfiguring {
            boot_config_state: ReadyBootConfigState::Failed { failure },
            ..
        } => Some(failure.clone()),
        ManagedHostState::Failed {
            machine_id,
            details,
            ..
        } => Some(format!("{machine_id}: {details}")),
        _ => None,
    };
    match request {
        NicFirmwareIdleUpdate::Pending { preparation, scout } => {
            status.state = rpc::NicFirmwareUpdateState::Pending.into();
            status.requested_at = Some(
                saved
                    .requested_at
                    .unwrap_or(preparation.requested_at)
                    .into(),
            );
            if status.diagnostic.is_none() && recorded_failure.is_none() {
                status.diagnostic = if saved.host_state != ManagedHostState::Ready {
                    Some(format!(
                        "waiting for the host to return to Ready from {}",
                        status.host_state
                    ))
                } else if !config.firmware_global.nic_firmware_updates_enabled {
                    Some("new NIC firmware updates are disabled".into())
                } else {
                    let scout_wait = if let Some(scout) = scout
                        && scout.is_recent(
                            db::machine::database_now(db.as_db_reader()).await?,
                            config.machine_state_controller.scout_reporting_timeout,
                        ) {
                        (config.firmware_global.nic_firmware_delivery_mode
                            == FirmwareDeliveryMode::SiteCache
                            && !scout.site_cache_supported)
                            .then_some("the last Scout poll did not advertise SiteCache support")
                    } else {
                        Some("waiting for a recent physical Scout poll")
                    };
                    match (scout_wait, preparation.diagnostic) {
                        (Some(blocker), Some(reason)) => Some(format!("{blocker} ({reason})")),
                        (Some(blocker), None) => Some(blocker.into()),
                        (None, reason) => reason,
                    }
                };
            }
        }
        NicFirmwareIdleUpdate::Started => {
            status.state = rpc::NicFirmwareUpdateState::Started.into();
            status.requested_at = saved.requested_at.map(Into::into);
            status.started_at = saved.started_at.map(Into::into);
            match saved.host_state {
                ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware { preparation },
                } => {
                    status.diagnostic = preparation.diagnostic;
                }
                ManagedHostState::NicFirmwareUpdating { operation } => {
                    status.phase = Some(operation.phase.to_string());
                    status.diagnostic = operation_diagnostic(&operation);
                    status.operation_id = Some(operation.operation_id);
                }
                _ => {}
            }
        }
    }
    if let Some(failure) = recorded_failure {
        status.diagnostic = Some(match status.diagnostic {
            Some(reason) if reason != failure => {
                format!("{reason} (recorded machine failure: {failure})")
            }
            _ => failure,
        });
    }
    Ok(status)
}

/// Include errors Scout has committed even before the next controller iteration.
/// During restoration both the original firmware failure and the current lockdown
/// error matter to the operator.
///
/// # Arguments
/// * `operation` - Saved operation for the host's started idle request.
fn operation_diagnostic(operation: &NicFirmwareOperation) -> Option<String> {
    let target = operation.current_target();
    let (source, card_diagnostic) = match &operation.lockdown.result {
        Some(NicFirmwareLockdownResult::Error { diagnostic }) => ("lockdown", Some(diagnostic)),
        _ => ("card", target.and_then(|target| target.diagnostic.as_ref())),
    };
    match &operation.phase {
        NicFirmwarePhase::Failed { reason } => Some(reason.clone()),
        NicFirmwarePhase::RestoringLockdown {
            failure: Some(reason),
            ..
        } => Some(match card_diagnostic {
            Some(detail) => format!("{reason} ({source}: {detail})"),
            None => reason.clone(),
        }),
        _ => card_diagnostic.cloned().or_else(|| {
            let target = target?;
            let receipt = target.receipt.as_ref()?;
            let reason = match receipt.state {
                FirmwareOperationState::Complete
                    if !target.is_complete(&operation.operation_id, &operation.options) =>
                {
                    "completed firmware receipt lacks evidence for the requested update".into()
                }
                FirmwareOperationState::Accepted
                | FirmwareOperationState::Running
                | FirmwareOperationState::CancelRequested
                | FirmwareOperationState::Complete => return receipt.diagnostic.clone(),
                state => format!("firmware receipt reports {state:?}"),
            };
            Some(match &receipt.diagnostic {
                Some(detail) => format!("{reason}: {detail}"),
                None => reason,
            })
        }),
    }
}
