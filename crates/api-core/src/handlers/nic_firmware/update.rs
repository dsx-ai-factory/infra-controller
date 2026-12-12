// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Operator requests share the update manager's idle queue and saved execution state.

use std::time::Duration;

use carbide_uuid::machine::HostMachineId;
use model::machine::nic_firmware::NicFirmwarePhase;
use model::machine::nic_firmware::baseline::NicFirmwareBaseline;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::NicFirmwarePreparation;
use model::machine::{HostMachine, LoadSnapshotOptions, MachineState, ManagedHostState};
use rpc::forge as rpc;
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data};
use crate::handlers::utils::convert_and_log_machine_id;

// Bound checkout, setup, lock waits and commit together. A timed-out write
// can still have committed, so callers must inspect status before retrying.
const DB_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

/// `request` saves an idle host for the update manager to assess on its next pass.
/// An existing pending request keeps its preparation and controller version;
/// creating one advances that version so old Scout replies cannot qualify it.
/// This transaction does not reserve update capacity or send hardware commands.
///
/// # Arguments
///
/// * `api` - Database access and the site's firmware and host eligibility policy.
/// * `request` - Host to update using its configured firmware selections.
pub(crate) async fn request(
    api: &Api,
    request: Request<rpc::RequestNicFirmwareUpdateRequest>,
) -> Result<Response<rpc::NicFirmwareUpdateStatus>, Status> {
    log_request_data(&request);
    let id: HostMachineId = convert_and_log_machine_id(request.get_ref().machine_id.as_ref())?;
    if !api
        .runtime_config
        .firmware_global
        .nic_firmware_updates_enabled
    {
        return Err(
            CarbideError::FailedPrecondition("NIC firmware updates are disabled".into()).into(),
        );
    }
    tokio::time::timeout(DB_ATTEMPT_TIMEOUT, async {
        let mut session = db::DbSessionGuard::acquire(&api.database_connection).await?;
        let mut txn = session
            .begin_with_statement_timeout(DB_ATTEMPT_TIMEOUT)
            .await?;
        // Read after both locks: another identical request may have queued this
        // host while we waited. A new request advances Ready's version, so a
        // delayed Scout reply cannot qualify a withdrawn request's replacement.
        db::machine::lock_machine_state_history(txn.as_mut(), &id.into()).await?;
        db::machine::lock_by_id_for_update(txn.as_mut(), &id.into()).await?;
        let snapshot = db::managed_host::load_snapshot(
            &mut txn,
            &id.into(),
            LoadSnapshotOptions::default().with_host_health(api.runtime_config.host_health),
        )
        .await
        .map_err(CarbideError::from)?
        .ok_or_else(|| missing_host(id))?;
        snapshot.is_usable_as_instance(false).map_err(|reason| {
            CarbideError::FailedPrecondition(format!(
                "host is not eligible for an idle NIC update: {reason}"
            ))
        })?;
        let host = &snapshot.host_snapshot;
        let mut baseline = db::nic_firmware::baseline::find(&mut txn, id)
            .await
            .map_err(CarbideError::from)?
            .unwrap_or_default();
        if matches!(
            baseline.idle_update,
            Some(NicFirmwareIdleUpdate::Started { .. })
        ) {
            return Err(CarbideError::FailedPrecondition(
                "NIC maintenance already reserved this host".into(),
            ));
        }
        if baseline.idle_update.is_none() {
            if host.reset_requested.is_some()
                || host
                    .status
                    .hardware_dispatch
                    .as_ref()
                    .is_some_and(|dispatch| dispatch.is_pending())
                || host
                    .host_reprovision_requested
                    .as_ref()
                    .is_some_and(|request| request.started_at.is_some())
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
            let requested_at = db::machine::database_now(&mut txn)
                .await
                .map_err(CarbideError::from)?;
            let pending = NicFirmwareIdleUpdate::Pending {
                initiator: "AdminCli".into(),
                preparation: NicFirmwarePreparation {
                    requested_at,
                    retry_inventory_after: None,
                    preflight_inventory_received_at: None,
                    diagnostic: Some("waiting for fresh NIC inventory".into()),
                    targets: Vec::new(),
                    observed_dispatch: None,
                },
            };
            db::nic_firmware::baseline::update(&mut txn, id, |saved| {
                saved.idle_update = Some(pending.clone());
            })
            .await
            .map_err(CarbideError::from)?;
            db::machine::update_state(&mut txn, &id, &ManagedHostState::Ready)
                .await
                .map_err(CarbideError::from)?;
            baseline.idle_update = Some(pending);
        }
        let status = project(host, &baseline, true);
        txn.commit().await?;
        session.return_to_pool();
        Ok::<_, CarbideError>(Response::new(status))
    })
    .await
    .map_err(|_| {
        Status::deadline_exceeded("NIC firmware request timed out; read status before retrying")
    })?
    .map_err(Into::into)
}

/// `status` reads request progress and verified firmware from one database snapshot.
/// It remains available with updates disabled and does not contact Scout.
///
/// # Arguments
///
/// * `api` - Database access and the update enablement flag shown in pending status.
/// * `request` - Host whose saved request and firmware evidence should be returned.
pub(crate) async fn status(
    api: &Api,
    request: Request<rpc::GetNicFirmwareUpdateStatusRequest>,
) -> Result<Response<rpc::NicFirmwareUpdateStatus>, Status> {
    log_request_data(&request);
    let id: HostMachineId = convert_and_log_machine_id(request.get_ref().machine_id.as_ref())?;
    tokio::time::timeout(DB_ATTEMPT_TIMEOUT, async {
        let mut session = db::DbSessionGuard::acquire(&api.database_connection).await?;
        // Completion clears the request and saves its approvals atomically.
        // Read that evidence with progress from the same bounded snapshot.
        let mut txn = session.begin_read_only_snapshot(DB_ATTEMPT_TIMEOUT).await?;
        let host = db::machine::find_one(&mut txn, &id, Default::default())
            .await
            .map_err(CarbideError::from)?
            .ok_or_else(|| missing_host(id))?;
        let baseline = db::nic_firmware::baseline::find(&mut txn, id)
            .await
            .map_err(CarbideError::from)?
            .unwrap_or_default();
        let status = project(
            &host,
            &baseline,
            api.runtime_config
                .firmware_global
                .nic_firmware_updates_enabled,
        );
        txn.commit().await?;
        session.return_to_pool();
        Ok::<_, CarbideError>(Response::new(status))
    })
    .await
    .map_err(|_| Status::deadline_exceeded("NIC firmware status read timed out"))?
    .map_err(Into::into)
}

/// Keep unknown-host errors consistent between request and status.
///
/// # Arguments
///
/// * `id` - Host whose lookup returned no row.
fn missing_host(id: HostMachineId) -> CarbideError {
    CarbideError::NotFoundError {
        kind: "machine",
        id: id.to_string(),
    }
}

/// Project stored evidence without interpreting a completed receipt as final
/// host readiness or an old approval as proof of unchanged physical hardware.
///
/// # Arguments
///
/// * `host` - Host state read from the same snapshot as `baseline`.
/// * `baseline` - Saved request, approvals and unresolved writes for this host.
/// * `updates_enabled` - Whether a pending request can start; this only changes
///   its displayed diagnostic, not progress for already-started maintenance.
fn project(
    host: &HostMachine,
    baseline: &NicFirmwareBaseline,
    updates_enabled: bool,
) -> rpc::NicFirmwareUpdateStatus {
    let mut status = rpc::NicFirmwareUpdateStatus {
        machine_id: Some(host.id.into()),
        state: rpc::NicFirmwareUpdateState::NoRequest.into(),
        host_state: host.state.value.to_string(),
        state_reason: host.controller_state_outcome.clone().map(Into::into),
        verified_cards: baseline
            .cards
            .iter()
            .map(|card| rpc::NicFirmwareVerifiedCard {
                selector: Some(card.identity.clone().into()),
                profile_id: card.profile_id.to_string(),
                profile_version: card.profile_version.version_string(),
                firmware: Some(card.firmware.clone().into()),
                observed_at: Some(card.observed_at.into()),
                has_unresolved_write: baseline
                    .writes
                    .iter()
                    .any(|write| write.affects_approval(card)),
            })
            .collect(),
        ..Default::default()
    };
    match &baseline.idle_update {
        Some(NicFirmwareIdleUpdate::Pending {
            initiator,
            preparation,
        }) => {
            status.state = rpc::NicFirmwareUpdateState::Pending.into();
            status.initiator = Some(initiator.clone());
            status.requested_at = Some(preparation.requested_at.into());
            status.diagnostic = if updates_enabled {
                Some(preparation.diagnostic.clone().unwrap_or_else(|| {
                    "waiting for the machine update manager to start maintenance".into()
                }))
            } else {
                Some("new NIC firmware updates are disabled".into())
            };
            status.targets = preparation_targets(preparation);
        }
        Some(NicFirmwareIdleUpdate::Started {
            initiator,
            requested_at,
            started_at,
        }) => {
            status.state = rpc::NicFirmwareUpdateState::Started.into();
            status.initiator = Some(initiator.clone());
            status.requested_at = Some((*requested_at).into());
            status.started_at = Some((*started_at).into());
            if let ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { preparation },
            } = &host.state.value
            {
                // This is fresh post-DPU preparation. Its collection boundary
                // must not replace the original request or reservation times.
                status.diagnostic = preparation.diagnostic.clone();
                status.targets = preparation_targets(preparation);
            }
        }
        None => {}
    }
    if let ManagedHostState::NicFirmwareUpdating { operation } = &host.state.value {
        status.operation_id = Some(operation.operation_id.clone());
        status.phase = Some(operation.phase.to_string());
        status.diagnostic = match &operation.phase {
            NicFirmwarePhase::Failed { reason } => Some(reason.clone()),
            NicFirmwarePhase::RestoringLockdown { failure, .. } => failure.clone(),
            _ => None,
        };
        status.targets = operation
            .targets
            .iter()
            .map(|target| rpc::NicFirmwareUpdateTarget {
                selector: Some(target.selector.clone().into()),
                pci_name: target.pci_name.clone(),
                profile_id: target.resolution.profile_id.to_string(),
                profile_version: target.resolution.profile_version.version_string(),
                firmware: Some(target.resolution.entry.firmware.clone().into()),
                receipt: target.receipt.clone().map(Into::into),
                diagnostic: target.diagnostic.clone(),
            })
            .collect();
    }
    status
}

/// Expose read-only per-card preparation without inventing execution receipts.
///
/// # Arguments
///
/// * `preparation` - Saved pending or post-DPU check, before a firmware operation exists.
fn preparation_targets(preparation: &NicFirmwarePreparation) -> Vec<rpc::NicFirmwareUpdateTarget> {
    preparation
        .targets
        .iter()
        .map(|target| rpc::NicFirmwareUpdateTarget {
            selector: Some(target.selector.clone().into()),
            pci_name: target.pci_name.clone(),
            profile_id: target.resolution.profile_id.to_string(),
            profile_version: target.resolution.profile_version.version_string(),
            firmware: Some(target.resolution.entry.firmware.clone().into()),
            receipt: None,
            diagnostic: Some(
                match target.lockdown {
                    Some(model::machine::nic_firmware::NicFirmwareLockdownStatus::Locked) => {
                        "read-only lockdown status: locked"
                    }
                    Some(model::machine::nic_firmware::NicFirmwareLockdownStatus::Unlocked) => {
                        "read-only lockdown status: unlocked"
                    }
                    None => "waiting for NIC lockdown status",
                }
                .into(),
            ),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use carbide_libmlx_model::firmware::operation::{FirmwareOperation, FirmwareOperationState};
    use model::test_support::{machine_snapshot, nic_firmware as fixtures};

    use super::*;

    /// Status keeps execution evidence separate from host readiness and records
    /// when an old approval has been invalidated by a later firmware write.
    #[test]
    fn status_projects_saved_receipts_and_invalidated_approvals() {
        let mut host: HostMachine = machine_snapshot::host_machine().into();
        let approval = fixtures::verified_card("card-a", "ConnectX");
        let mut operation = fixtures::operation();
        operation.targets[0].selector = approval.identity.clone();
        operation.targets[0].receipt = Some(FirmwareOperation {
            operation_id: operation.operation_id.clone(),
            state: FirmwareOperationState::Running,
            phase: None,
            report: Default::default(),
            diagnostic: Some("waiting for card reset".into()),
        });
        let mut baseline = NicFirmwareBaseline {
            cards: vec![approval.clone()],
            idle_update: Some(NicFirmwareIdleUpdate::Started {
                initiator: "AdminCli".into(),
                requested_at: approval.observed_at,
                started_at: approval.observed_at,
            }),
            ..Default::default()
        };
        baseline.record_submission(
            &operation.operation_id,
            &approval.identity,
            &approval.firmware,
            &[],
        );
        host.state.value = ManagedHostState::NicFirmwareUpdating {
            operation: operation.clone(),
        };
        let status = project(&host, &baseline, false);
        assert_eq!(status.state(), rpc::NicFirmwareUpdateState::Started);
        assert_eq!(
            status.operation_id.as_deref(),
            Some(operation.operation_id.as_str())
        );
        assert_eq!(
            status.targets[0].receipt,
            operation.targets[0].receipt.clone().map(Into::into)
        );
        assert!(status.verified_cards[0].has_unresolved_write);
        assert_eq!(
            status.verified_cards[0].firmware,
            Some(approval.firmware.into())
        );
        assert!(
            status.diagnostic.is_none(),
            "disablement must not stop retained execution"
        );

        // Without a request, historical evidence never invents a completed-job result.
        baseline.idle_update = None;
        host.state.value = ManagedHostState::Ready;
        let status = project(&host, &baseline, false);
        assert_eq!(status.state(), rpc::NicFirmwareUpdateState::NoRequest);
        assert!(status.targets.is_empty());
        assert!(status.operation_id.is_none());
        assert!(status.verified_cards[0].has_unresolved_write);
    }
    /// Post-DPU preparation has its own freshness time, but status must retain
    /// the original request/maintenance times and show each card's actual read progress.
    #[test]
    fn started_status_projects_preparation_without_replacing_request_times() {
        use model::machine::nic_firmware::NicFirmwareLockdownStatus;
        use model::machine::nic_firmware::initial::NicFirmwarePreparationTarget;
        let mut host: HostMachine = machine_snapshot::host_machine().into();
        let target = fixtures::target();
        let requested_at = chrono::Utc::now();
        let started_at = requested_at + chrono::Duration::seconds(1);
        let preparation_at = started_at + chrono::Duration::seconds(1);
        let mut other = target.clone();
        other.selector = model::nic_firmware::NicFirmwareCardSelector::Guid("other-card".into());
        other.pci_name = "0000:02:00.0".into();
        let preparation = NicFirmwarePreparation {
            requested_at: preparation_at,
            retry_inventory_after: None,
            preflight_inventory_received_at: Some(preparation_at + chrono::Duration::seconds(1)),
            diagnostic: Some("waiting for NIC lockdown status".into()),
            observed_dispatch: None,
            targets: vec![
                // The first read is complete; the second card must remain visibly pending.
                NicFirmwarePreparationTarget {
                    selector: target.selector,
                    pci_name: target.pci_name,
                    resolution: target.resolution,
                    lockdown: Some(NicFirmwareLockdownStatus::Unlocked),
                },
                NicFirmwarePreparationTarget {
                    selector: other.selector,
                    pci_name: other.pci_name,
                    resolution: other.resolution,
                    lockdown: None,
                },
            ],
        };
        let mut baseline = NicFirmwareBaseline {
            idle_update: Some(NicFirmwareIdleUpdate::Started {
                initiator: "AdminCli".into(),
                requested_at,
                started_at,
            }),
            ..Default::default()
        };
        host.state.value = ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware {
                preparation: preparation.clone(),
            },
        };
        let started = project(&host, &baseline, false);
        assert_eq!(started.state(), rpc::NicFirmwareUpdateState::Started);
        assert_eq!(started.requested_at, Some(requested_at.into()));
        assert_eq!(started.started_at, Some(started_at.into()));
        assert_eq!(started.diagnostic, preparation.diagnostic);
        assert_eq!(started.targets.len(), 2);
        assert_eq!(
            started.targets[0].diagnostic.as_deref(),
            Some("read-only lockdown status: unlocked")
        );
        assert_eq!(
            started.targets[1].diagnostic.as_deref(),
            Some("waiting for NIC lockdown status")
        );
        assert!(
            started
                .targets
                .iter()
                .all(|target| target.receipt.is_none())
        );
        assert!(started.operation_id.is_none());
        assert!(started.phase.is_none());
        // The same per-card evidence is available before any reservation too.
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Pending {
            initiator: "AdminCli".into(),
            preparation,
        });
        host.state.value = ManagedHostState::Ready;
        let pending = project(&host, &baseline, true);
        assert_eq!(pending.state(), rpc::NicFirmwareUpdateState::Pending);
        assert_eq!(pending.targets, started.targets);
        assert!(pending.started_at.is_none());
    }
}
