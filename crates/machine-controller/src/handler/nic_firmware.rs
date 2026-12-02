/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Check NIC preparation during initial discovery and reconcile frozen NIC firmware operations.
//! Each transition is a committed recovery point. Scout command delivery consumes
//! that state independently, while this handler owns activation and continuation.

use std::time::Duration;

use bmc_platform::ResetType;
use carbide_libmlx_model::firmware::operation::FirmwareOperationState;
use chrono::{DateTime, Utc};
use db::TransactionVending as _;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::nic_firmware::{
    NicFirmwareActivation, NicFirmwareBaselineContinuation, NicFirmwareLockdownPolicy,
    NicFirmwareLockdownProgress, NicFirmwareLockdownResult, NicFirmwareLockdownStep,
    NicFirmwareOperation, NicFirmwarePhase, NicFirmwarePurpose, NicFirmwareTarget,
};
use model::machine::status::MlxDeviceObservation;
use model::machine::{
    CleanupState, InstanceState, MachineState, ManagedHostState, ManagedHostStateSnapshot,
};
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::context::MachineStateHandlerContextObjects;

// One attempt includes client/credential lookup and the power request. A timeout
// leaves activation pending: only Scout's reboot report can advance the phase.
const REBOOT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(120);

/// Remember the actual hardware-ingestion lifecycle before its shared HostInit
/// and validation states lose that distinction. Already-running and later
/// tenant/idle lifecycles never adopt policy merely by returning to Discovered.
pub(super) async fn begin_discovery(
    snapshot: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let host = &snapshot.host_snapshot;
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    db::machine::lock_controller_state(&mut txn, &host.id, host.state.version)
        .await?
        .check_applied()?;
    db::nic_firmware::preparation::set_initial_discovery(&mut txn, host.id).await?;
    Ok(StateHandlerOutcome::wait("starting initial NIC firmware preparation".into()).with_txn(txn))
}

/// Queue read-only preparation once per discovery cycle. Consume its completion
/// with the normal transition so a later discovery must check fresh hardware.
pub(super) async fn after_discovery(
    snapshot: &ManagedHostStateSnapshot,
    skip_reboot_wait: bool,
    next: ManagedHostState,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let host = &snapshot.host_snapshot;
    let enabled = ctx
        .services
        .site_config
        .firmware_global
        .nic_firmware_updates_enabled;
    let baseline = host.status.nic_firmware_baseline.as_ref();
    if next != ManagedHostState::Ready && !baseline.is_some_and(|b| b.needs_discovery_check()) {
        return Ok(StateHandlerOutcome::transition(next));
    }
    finish_discovery(snapshot, skip_reboot_wait, next, enabled, None, ctx).await
}

/// Consume qualification in the transaction entering Ready, including when existing boot
/// configuration performs its final write and transition together.
pub(super) async fn finish_discovery(
    snapshot: &ManagedHostStateSnapshot,
    skip_reboot_wait: bool,
    next: ManagedHostState,
    enabled: bool,
    txn: Option<db::Transaction<'static>>,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let host = &snapshot.host_snapshot;
    let verifying_boot = txn.is_some();
    let mut txn = match txn {
        Some(txn) => txn,
        None => ctx
            .services
            .db_pool
            .txn_begin()
            .await
            .map_err(StateHandlerError::from_transaction)?,
    };
    let entering_ready = next == ManagedHostState::Ready;
    use db::nic_firmware::preparation::ReadyQualification;
    let qualification = if entering_ready {
        db::nic_firmware::preparation::lock_ready_qualification(&mut txn, host.id).await?
    } else {
        ReadyQualification::CheckBaseline
    };
    // Final boot verification and the Ready check lock the host first. Yield
    // to a writer that already owns its history before taking the normal locks.
    if (verifying_boot || entering_ready)
        && !db::machine::try_lock_machine_state_history(txn.as_mut(), &host.id.into()).await?
    {
        txn.rollback()
            .await
            .map_err(StateHandlerError::from_transaction)?;
        return Ok(StateHandlerOutcome::wait(
            "waiting to finish boot and NIC firmware qualification".into(),
        ));
    }

    if matches!(qualification, ReadyQualification::Complete) {
        return Ok(StateHandlerOutcome::transition(next).with_txn(txn));
    }
    if verifying_boot
        && matches!(
            snapshot.managed_state,
            ManagedHostState::BootConfiguring { .. }
        )
    {
        // Boot verification is complete. Commit it before taking any NIC interface
        // locks. Discovered rechecks boot intent and finishes NIC qualification.
        return Ok(StateHandlerOutcome::transition(ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: true,
            },
        })
        .with_txn(txn));
    }
    if matches!(qualification, ReadyQualification::WaitingForMlxConfig) {
        return Ok(StateHandlerOutcome::wait(
            "waiting for host mlxconfig changes before entering Ready".into(),
        ));
    }

    let purpose = NicFirmwarePurpose::Baseline {
        continuation: NicFirmwareBaselineContinuation::InitialPreparation { skip_reboot_wait },
    };
    db::machine::prepare_nic_firmware_completion(&mut txn, &host.id, host.state.version, &purpose)
        .await?
        .check_applied()?;
    // Firmware and register commands can invalidate approval without changing the
    // controller state version. Read the same row that guards this transition.
    let current = db::machine::find_one(&mut *txn, &host.id, Default::default())
        .await?
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: host.id.to_string(),
            missing: "NIC firmware host after state lock",
        })?;
    let mut baseline = current
        .status
        .nic_firmware_baseline
        .clone()
        .unwrap_or_default();
    // A newer boot request can commit without advancing the controller state
    // version. Carry the NIC check through that boot before consuming its marker.
    let next = if entering_ready
        && matches!(
            snapshot.managed_state,
            ManagedHostState::HostInit {
                machine_state: MachineState::Discovered { .. },
            }
        ) {
        super::pending_ready_boot_config_state(&current).unwrap_or(next)
    } else {
        next
    };
    if !baseline.needs_discovery_check() {
        return Ok(StateHandlerOutcome::transition(next).with_txn(txn));
    }
    if current
        .status
        .hardware_dispatch
        .as_ref()
        .is_some_and(|d| d.is_pending())
    {
        return Ok(StateHandlerOutcome::wait(
            "waiting for host hardware work before finishing NIC qualification".into(),
        ));
    }
    if (!enabled && !baseline.qualification_required && baseline.restoration_targets.is_empty())
        || (baseline.preparation_checked
            && baseline.restoration_targets.is_empty()
            && if enabled {
                db::nic_firmware::preparation::selection_is_current(&mut txn, &current).await?
            } else {
                db::nic_firmware::preparation::approved_cards_are_current(&current, &baseline)
            })
    {
        // Boot configuration can own several more passes before Ready. Keep the
        // marker and qualification until its actual transition to Ready.
        if matches!(next, ManagedHostState::Ready) {
            baseline.preparation_checked = false;
            baseline.initial_discovery = false;
            baseline.rediscover_after_flash = false;
            baseline.qualification_required = false;
            baseline.checked_cards.clear();
            db::nic_firmware::preparation::store_baseline(&mut txn, host.id, &baseline).await?;
        }
        return Ok(StateHandlerOutcome::transition(next).with_txn(txn));
    }
    let requested_at = db::machine::database_now(&mut *txn).await?;
    let preparation = model::machine::nic_firmware::NicFirmwarePreparation {
        skip_reboot_wait,
        requested_at,
        targets: Vec::new(),
        retry_inventory_after: None,
        preflight_inventory_received_at: None,
        observed_dispatch: None,
        diagnostic: None,
    };
    Ok(
        StateHandlerOutcome::transition(ManagedHostState::CheckingNicFirmware { preparation })
            .with_txn(txn),
    )
}

pub(super) async fn handle(
    snapshot: &ManagedHostStateSnapshot,
    operation: &NicFirmwareOperation,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    operation.validate().map_err(|error| {
        StateHandlerError::ManualInterventionRequired(format!(
            "invalid admitted NIC firmware operation: {error}"
        ))
    })?;

    // Older allocation records may have been submitted before baseline tracking.
    // Keep an uncertain send excluded. A terminal pre-mutation receipt can
    // release only the obligation added for that exact card and operation.
    let host = &snapshot.host_snapshot;
    let baseline = host.status.nic_firmware_baseline.as_ref();
    let mut changes = Vec::new();
    for (index, target) in operation.targets.iter().enumerate() {
        let known_not_written = target.confirms_no_firmware_write(&operation.operation_id);
        let needs_checkpoint = if known_not_written {
            baseline
                .and_then(|b| b.pending_firmware_write.as_ref())
                .is_some_and(|write| {
                    write.operation_id == operation.operation_id
                        && write.selector == target.selector
                })
        } else {
            matches!(operation.purpose, NicFirmwarePurpose::Allocation { .. })
                && (target.receipt.is_some()
                    || matches!(operation.phase, NicFirmwarePhase::UpdatingFirmware { target_index } if target_index == index))
                && !baseline.is_some_and(|b| {
                    b.restoration_targets.iter().any(|debt| {
                        b.restoration_identity(debt) == b.restoration_identity(&target.selector)
                    })
                })
        };
        if needs_checkpoint {
            changes.push((&target.selector, known_not_written));
        }
    }
    if !changes.is_empty() {
        let mut txn = ctx
            .services
            .db_pool
            .txn_begin()
            .await
            .map_err(StateHandlerError::from_transaction)?;
        for (selector, known_not_written) in changes {
            if known_not_written {
                db::nic_firmware::preparation::confirm_firmware_not_written(
                    &mut txn,
                    host.id,
                    host.state.version,
                    &operation.operation_id,
                    selector,
                )
                .await?;
            } else {
                db::nic_firmware::preparation::invalidate_firmware(
                    &mut txn,
                    host.id,
                    host.state.version,
                    &operation.operation_id,
                    selector,
                )
                .await?;
            }
        }
        txn.commit()
            .await
            .map_err(StateHandlerError::from_transaction)?;
    }

    if snapshot
        .host_snapshot
        .status
        .hardware_dispatch
        .as_ref()
        .is_some_and(|dispatch| dispatch.is_pending())
    {
        return Ok(StateHandlerOutcome::wait(
            "an earlier hardware command is still awaiting its result".to_string(),
        ));
    }

    let machine_failure = super::get_failed_state(snapshot);
    let machine_failure_reason = machine_failure.as_ref().map(|(machine_id, details)| {
        // FailureDetails Display can include free text for some causes.
        // Keep the blocker bounded without changing that shared contract.
        format!(
            "NIC firmware is blocked by recorded machine failure on {machine_id}: {}/{}",
            details.source,
            details.cause.metric_label(),
        )
    });
    if let Some(reason) = db::nic_firmware::preparation::target_ownership_error(host, operation) {
        if matches!(
            operation.phase,
            NicFirmwarePhase::ObservingSupervisor { target_index: 0 }
        ) {
            // The snapshot may have been superseded by discovery or a Scout report.
            return confirm_initial_nic_ownership(
                host,
                operation,
                StateHandlerOutcome::wait("NIC ownership changed during preparation".into()),
                ctx,
            )
            .await;
        }
        return Err(StateHandlerError::ManualInterventionRequired(reason));
    }
    let stop_reason = machine_failure_reason
        .clone()
        .or_else(|| ownership_failure(snapshot, &operation.purpose));
    if let Some(reason) = stop_reason {
        let recovering = matches!(
            operation.phase,
            NicFirmwarePhase::Rebooting { .. }
                | NicFirmwarePhase::RestoringLockdown {
                    failure: Some(_),
                    ..
                }
                | NicFirmwarePhase::Failed { .. }
        );
        if !recovering {
            if let Some(target) = operation.current_target() {
                let possibly_submitted = target.receipt.is_some()
                    || matches!(operation.phase, NicFirmwarePhase::UpdatingFirmware { .. });
                if possibly_submitted && !target.can_restore_lockdown(&operation.operation_id) {
                    let reason = with_target_diagnostic(
                        target,
                        format!(
                            "{reason}; waiting for already authorized NIC firmware effects to settle"
                        ),
                    );
                    // An absent receipt in `UpdatingFirmware` is not proof that
                    // submission never happened, even on the same helper.
                    if target.receipt.is_none()
                        && target
                            .delivery_error_code
                            .is_some_and(|code| code.requires_intervention())
                    {
                        return Err(StateHandlerError::ManualInterventionRequired(reason));
                    }
                    if target
                        .receipt
                        .as_ref()
                        .is_none_or(|receipt| execution_pending(receipt.state))
                    {
                        return Ok(StateHandlerOutcome::wait(reason));
                    }
                    return Err(StateHandlerError::ManualInterventionRequired(reason));
                }
            }
            return Ok(transition(
                operation,
                NicFirmwarePhase::RestoringLockdown {
                    target_index: 0,
                    failure: Some(reason),
                },
            ));
        }
    }

    match &operation.phase {
        NicFirmwarePhase::ObservingSupervisor { target_index } => {
            let target = current_target(operation)?;
            if let Some(receipt) = &target.receipt {
                if !execution_pending(receipt.state)
                    && !target.can_restore_lockdown(&operation.operation_id)
                {
                    return Err(StateHandlerError::ManualInterventionRequired(
                        with_target_diagnostic(
                            target,
                            format!(
                                "NIC firmware operation {} has unresolved {:?} execution evidence",
                                operation.operation_id, receipt.state,
                            ),
                        ),
                    ));
                }
                // A retained receipt proves prior admission, not permission to
                // unlock or submit again. Resume status-only reconciliation.
                return Ok(transition(
                    operation,
                    NicFirmwarePhase::UpdatingFirmware {
                        target_index: *target_index,
                    },
                ));
            }
            if target
                .delivery_error_code
                .is_some_and(|code| code.requires_intervention())
            {
                return Err(StateHandlerError::ManualInterventionRequired(
                    target.diagnostic.clone().unwrap_or_else(|| {
                        "NIC firmware delivery requires operator intervention".into()
                    }),
                ));
            }
            if target.supervisor_instance_id.is_none() {
                return Ok(StateHandlerOutcome::wait(
                    target.diagnostic.clone().unwrap_or_else(|| {
                        "waiting for the initial NIC firmware supervisor observation".into()
                    }),
                ));
            }
            let unlock = transition(
                operation,
                NicFirmwarePhase::Unlocking {
                    target_index: *target_index,
                },
            );
            if *target_index != 0
                || !matches!(
                    operation.purpose,
                    NicFirmwarePurpose::Baseline {
                        continuation: NicFirmwareBaselineContinuation::InitialPreparation { .. }
                    }
                )
            {
                return Ok(unlock);
            }
            confirm_initial_nic_ownership(host, operation, unlock, ctx).await
        }
        NicFirmwarePhase::Unlocking { target_index } => {
            if let Some(pending) = reconcile_lockdown(operation)? {
                return Ok(pending);
            }
            Ok(transition(
                operation,
                NicFirmwarePhase::UpdatingFirmware {
                    target_index: *target_index,
                },
            ))
        }
        NicFirmwarePhase::UpdatingFirmware { target_index } => {
            let target = current_target(operation)?;
            let Some(receipt) = &target.receipt else {
                if target
                    .delivery_error_code
                    .is_some_and(|code| code.requires_intervention())
                {
                    return Err(StateHandlerError::ManualInterventionRequired(
                        target.diagnostic.clone().unwrap_or_else(|| {
                            "NIC firmware delivery requires operator intervention".into()
                        }),
                    ));
                }
                return Ok(StateHandlerOutcome::wait(
                    target.diagnostic.clone().unwrap_or_else(|| {
                        "waiting for the correlated NIC firmware receipt".into()
                    }),
                ));
            };
            if execution_pending(receipt.state) {
                return Ok(StateHandlerOutcome::wait(with_target_diagnostic(
                    target,
                    format!(
                        "NIC firmware operation {} is {:?}",
                        operation.operation_id, receipt.state
                    ),
                )));
            }
            if !target.is_complete(&operation.operation_id, &operation.options) {
                let reason = with_target_diagnostic(
                    target,
                    format!(
                        "NIC firmware operation {} ended in {:?} without successful requested-phase evidence",
                        operation.operation_id, receipt.state,
                    ),
                );
                if !target.can_restore_lockdown(&operation.operation_id) {
                    // Keep the receipt and execution phase visible. Terminal
                    // uncertainty does not permit another mutation or safe exit.
                    return Err(StateHandlerError::ManualInterventionRequired(reason));
                }
                return Ok(transition(
                    operation,
                    NicFirmwarePhase::RestoringLockdown {
                        target_index: 0,
                        failure: Some(reason),
                    },
                ));
            }
            if *target_index + 1 < operation.targets.len() {
                return Ok(transition(
                    operation,
                    NicFirmwarePhase::ObservingSupervisor {
                        target_index: *target_index + 1,
                    },
                ));
            }
            let now = db::machine::database_now(&ctx.services.db_pool).await?;
            let phase = if matches!(
                operation.options.activation,
                NicFirmwareActivation::HostReboot
            ) {
                // All burn receipts and this activation intent commit before the
                // first reboot. A lost runtime journal cannot recreate the burns.
                NicFirmwarePhase::Rebooting {
                    started_at: now,
                    last_attempt_at: None,
                }
            } else {
                NicFirmwarePhase::Reobserving { not_before: now }
            };
            Ok(transition(operation, phase))
        }
        NicFirmwarePhase::Rebooting {
            started_at,
            last_attempt_at,
        } => {
            // Recheck feedback under the state and machine locks before either
            // confirming activation or committing another attempt. A snapshot
            // taken before Scout's report must not cause an avoidable reboot.
            let version = snapshot.host_snapshot.state.version;
            let host_machine_id = snapshot.host_snapshot.id;
            let mut txn = ctx
                .services
                .db_pool
                .txn_begin()
                .await
                .map_err(StateHandlerError::from_transaction)?;
            db::machine::lock_controller_state(&mut txn, &host_machine_id, version)
                .await?
                .check_applied()?;
            let current = db::machine::find_one(
                txn.as_mut(),
                &host_machine_id,
                MachineSearchConfig::default(),
            )
            .await?
            .ok_or_else(|| StateHandlerError::MissingData {
                object_id: host_machine_id.to_string(),
                missing: "NIC firmware host after state lock",
            })?;
            if let Some(reported_at) = current.status.last_reboot_time
                && reboot_report_covers_attempt(
                    reported_at,
                    *started_at,
                    *last_attempt_at,
                    current
                        .status
                        .last_reboot_requested
                        .map(|request| request.time),
                )
            {
                // `RebootCompleted` is Core receipt ordering, not a hardware
                // boot ID. Inventory still has to arrive after this boundary.
                if let Some(request) = current.status.last_reboot_requested
                    && request.restart_verified == Some(false)
                {
                    db::machine::update_restart_verification_status(
                        &host_machine_id.into(),
                        request,
                        Some(true),
                        0,
                        &mut txn,
                    )
                    .await?
                    .check_applied()?;
                }
                return Ok(transition(
                    operation,
                    NicFirmwarePhase::Reobserving {
                        not_before: reported_at,
                    },
                )
                .with_txn(txn));
            }
            if snapshot
                .aggregate_health
                .is_reboot_blocked_in_state_machine()
            {
                return Ok(StateHandlerOutcome::wait(
                    "NIC firmware activation reboot is blocked by a health override".into(),
                )
                .with_txn(txn));
            }
            // Count from the persisted attempt start. The minimum includes the
            // bounded 120-second call plus a minute for Scout to report back.
            let retry_delay = ctx
                .services
                .site_config
                .machine_state_controller
                .failure_retry_time
                .max(chrono::Duration::seconds(
                    REBOOT_ATTEMPT_TIMEOUT.as_secs() as i64 + 60,
                ));
            let now = db::machine::database_now(&mut *txn).await?;
            if last_attempt_at.is_some_and(|attempt| now < attempt + retry_delay) {
                return Ok(StateHandlerOutcome::wait(
                    "waiting for Scout to report the NIC firmware activation reboot".into(),
                )
                .with_txn(txn));
            }
            // Commit the attempt marker before external work so retries retain
            // the same interval across controller crashes. A crash before sending
            // only delays the next attempt by that interval.
            // This checkpoint updates progress within Rebooting through state
            // persistence and history. Phase changes use the processor's hooks.
            let mut next = operation.clone();
            next.phase = NicFirmwarePhase::Rebooting {
                started_at: *started_at,
                last_attempt_at: Some(now),
            };
            db::machine::try_update_controller_state(
                &mut txn,
                &host_machine_id,
                version,
                version.increment(),
                &ManagedHostState::NicFirmwareUpdating { operation: next },
            )
            .await?
            .check_applied()?;
            txn.commit()
                .await
                .map_err(StateHandlerError::from_transaction)?;

            let attempt = tokio::time::timeout(
                REBOOT_ATTEMPT_TIMEOUT,
                super::handler_host_power_control_with_location(
                    snapshot,
                    ctx,
                    ResetType::ForceRestart,
                    std::panic::Location::caller(),
                    Some(now),
                ),
            )
            .await;
            match attempt {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(
                    host_machine_id = %snapshot.host_snapshot.id,
                    error = %error,
                    "NIC firmware activation reboot attempt failed"
                ),
                Err(error) => tracing::warn!(
                    host_machine_id = %snapshot.host_snapshot.id,
                    error = %error,
                    "NIC firmware activation reboot attempt timed out"
                ),
            }
            // Even an accepted power request is not reboot-completion evidence.
            // The attempt state already committed; do not repeat its CAS in the
            // outer processor. Scout feedback will enqueue the next iteration.
            Ok(StateHandlerOutcome::wait(
                "waiting for Scout to report the NIC firmware activation reboot".into(),
            ))
        }
        NicFirmwarePhase::Reobserving { not_before } => {
            let Some(observation) = &snapshot.host_snapshot.status.mlx_device_observation else {
                return Ok(StateHandlerOutcome::wait(
                    "waiting for ordinary NIC inventory after activation".into(),
                ));
            };
            if let Err(reason) = accept_inventory(operation, observation, *not_before) {
                return Ok(StateHandlerOutcome::wait(reason));
            }
            let mut next = operation.clone();
            next.phase = NicFirmwarePhase::RestoringLockdown {
                target_index: 0,
                failure: None,
            };
            next.lockdown = NicFirmwareLockdownProgress::default();
            let outcome = StateHandlerOutcome::transition(ManagedHostState::NicFirmwareUpdating {
                operation: next,
            });
            let host = &snapshot.host_snapshot;
            if matches!(operation.purpose, NicFirmwarePurpose::Allocation { .. })
                || host.status.nic_firmware_baseline.is_none()
            {
                return Ok(outcome);
            }
            let mut txn = ctx
                .services
                .db_pool
                .txn_begin()
                .await
                .map_err(StateHandlerError::from_transaction)?;
            db::machine::prepare_nic_firmware_completion(
                &mut txn,
                &host.id,
                host.state.version,
                &operation.purpose,
            )
            .await?
            .check_applied()?;
            let current = db::machine::find_one(&mut *txn, &host.id, Default::default())
                .await?
                .ok_or_else(|| StateHandlerError::MissingData {
                    object_id: host.id.to_string(),
                    missing: "NIC inventory after state lock",
                })?;
            let Some(observation) = current.status.mlx_device_observation.as_ref() else {
                return Ok(StateHandlerOutcome::wait(
                    "waiting for ordinary NIC inventory after activation".into(),
                ));
            };
            if let Err(reason) = accept_inventory(operation, observation, *not_before) {
                return Ok(StateHandlerOutcome::wait(reason));
            }
            let verified = verified_inventory(operation, observation)?;
            db::nic_firmware::preparation::store_verified_inventory(&mut txn, host.id, &verified)
                .await?;
            Ok(outcome.with_txn(txn))
        }
        NicFirmwarePhase::RestoringLockdown {
            target_index,
            failure,
        } => {
            if let Some(pending) = reconcile_lockdown(operation)? {
                return Ok(pending);
            }
            if *target_index + 1 < operation.targets.len() {
                return Ok(transition(
                    operation,
                    NicFirmwarePhase::RestoringLockdown {
                        target_index: *target_index + 1,
                        failure: failure.clone(),
                    },
                ));
            }
            match failure {
                None => complete(snapshot, operation, ctx).await,
                Some(reason) => Ok(transition(
                    operation,
                    NicFirmwarePhase::Failed {
                        reason: reason.clone(),
                    },
                )),
            }
        }
        NicFirmwarePhase::Failed { reason } => {
            if machine_failure.is_none()
                && let NicFirmwarePurpose::Allocation { instance_id, .. } = operation.purpose
                && snapshot.instance.as_ref().is_some_and(|instance| {
                    instance.id == instance_id && instance.deleted.is_some()
                })
            {
                // Only safe, independently restored failure reaches this phase.
                // A deleted original owner must still follow normal network and
                // instance teardown; jumping to cleanup would skip those steps.
                let mut txn = ctx
                    .services
                    .db_pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;
                db::machine::prepare_nic_firmware_owner_release(
                    &mut txn,
                    &snapshot.host_snapshot.id,
                    snapshot.host_snapshot.state.version,
                    &instance_id,
                )
                .await?
                .check_applied()?;
                return Ok(StateHandlerOutcome::transition(ManagedHostState::Assigned {
                    instance_state: InstanceState::WaitingForRebootToReady,
                })
                .with_txn(txn));
            }
            let reason = match machine_failure_reason {
                Some(blocker) if !reason.contains(blocker.as_str()) => {
                    format!("{reason}; {blocker}")
                }
                _ => reason.clone(),
            };
            Err(StateHandlerError::ManualInterventionRequired(reason))
        }
    }
}

/// The first initial-preparation phase is still read-only. Keep the ownership
/// evidence stable through its first unlock or its safe failure transition.
async fn confirm_initial_nic_ownership(
    host: &model::machine::HostMachine,
    operation: &NicFirmwareOperation,
    when_owned: StateHandlerOutcome<ManagedHostState>,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    db::machine::lock_controller_state(&mut txn, &host.id, host.state.version)
        .await?
        .check_applied()?;
    if !db::machine::try_lock_host_interfaces(&mut txn, &host.id).await? {
        return Ok(StateHandlerOutcome::wait(
            "waiting for NIC ownership before unlocking".into(),
        ));
    }
    let current = db::machine::find_one(&mut *txn, &host.id, Default::default())
        .await?
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: host.id.to_string(),
            missing: "NIC firmware host after state lock",
        })?;
    if let Some(reason) = db::nic_firmware::preparation::target_ownership_error(&current, operation)
    {
        if operation.targets.iter().any(|t| t.receipt.is_some())
            || current
                .status
                .nic_firmware_baseline
                .as_ref()
                .and_then(|b| b.pending_firmware_write.as_ref())
                .is_some_and(|p| p.operation_id == operation.operation_id)
        {
            return Err(StateHandlerError::ManualInterventionRequired(reason));
        }
        return Ok(transition(operation, NicFirmwarePhase::Failed { reason }).with_txn(txn));
    }
    Ok(when_owned.with_txn(txn))
}

/// Require a target for a card-specific phase before any command is considered.
fn current_target(
    operation: &NicFirmwareOperation,
) -> Result<&NicFirmwareTarget, StateHandlerError> {
    operation.current_target().ok_or_else(|| {
        StateHandlerError::ManualInterventionRequired(
            "NIC firmware phase has no valid frozen target".into(),
        )
    })
}

/// Check the lifecycle owner before effects; completion repeats this check
/// transactionally so a snapshot race cannot resume a stale caller.
fn ownership_failure(
    snapshot: &ManagedHostStateSnapshot,
    purpose: &NicFirmwarePurpose,
) -> Option<String> {
    let owner = snapshot
        .instance
        .as_ref()
        .map(|instance| (instance.id, instance.deleted.is_some()));
    (!purpose.matches_owner(owner))
        .then(|| "NIC firmware lifecycle owner changed; no new cards will be submitted".into())
}

/// Start each phase with fresh lockdown readback, retaining all frozen requests.
fn transition(
    operation: &NicFirmwareOperation,
    phase: NicFirmwarePhase,
) -> StateHandlerOutcome<ManagedHostState> {
    let mut next = operation.clone();
    if let NicFirmwarePhase::Unlocking { target_index }
    | NicFirmwarePhase::RestoringLockdown { target_index, .. } = operation.phase
        && let Some(NicFirmwareLockdownResult::Status(status)) = &operation.lockdown.result
        && Some(*status) == operation.desired_lockdown()
        && let Some(target) = next.targets.get_mut(target_index)
    {
        target.diagnostic = None;
    }
    next.phase = phase;
    next.lockdown = NicFirmwareLockdownProgress::default();
    StateHandlerOutcome::transition(ManagedHostState::NicFirmwareUpdating { operation: next })
}

/// Consume one lockdown report before authorizing the next command. Even a change
/// error returns to observation: the command might have changed the card before
/// its response was lost, so its reply cannot establish the final policy.
fn reconcile_lockdown(
    operation: &NicFirmwareOperation,
) -> Result<Option<StateHandlerOutcome<ManagedHostState>>, StateHandlerError> {
    let desired = operation.desired_lockdown().ok_or_else(|| {
        StateHandlerError::ManualInterventionRequired(
            "NIC firmware lockdown phase has no valid frozen target".into(),
        )
    })?;
    let target = current_target(operation)?;
    let change_required = operation.lockdown.step == NicFirmwareLockdownStep::Change
        || (operation.lockdown.step == NicFirmwareLockdownStep::Observe
            && matches!(
                &operation.lockdown.result,
                Some(NicFirmwareLockdownResult::Status(status)) if *status != desired
            ));
    if change_required
        && matches!(
            target.original_lockdown,
            NicFirmwareLockdownPolicy::Unlocked
        )
    {
        return Err(StateHandlerError::ManualInterventionRequired(
            with_target_diagnostic(
                target,
                "NIC firmware lockdown change requires a frozen key identity".into(),
            ),
        ));
    }
    let Some(result) = &operation.lockdown.result else {
        return Ok(Some(StateHandlerOutcome::wait(with_target_diagnostic(
            target,
            "waiting for the correlated NIC lockdown report".into(),
        ))));
    };
    let (step, diagnostic) = match (operation.lockdown.step, result) {
        (NicFirmwareLockdownStep::Observe, NicFirmwareLockdownResult::Status(status))
            if *status == desired =>
        {
            return Ok(None);
        }
        (NicFirmwareLockdownStep::Observe, NicFirmwareLockdownResult::Status(_)) => {
            (NicFirmwareLockdownStep::Change, None)
        }
        (NicFirmwareLockdownStep::Change, NicFirmwareLockdownResult::Changed) => {
            (NicFirmwareLockdownStep::Observe, None)
        }
        (_, NicFirmwareLockdownResult::Error { diagnostic }) => {
            (NicFirmwareLockdownStep::Observe, Some(diagnostic.clone()))
        }
        _ => {
            return Err(StateHandlerError::ManualInterventionRequired(
                "NIC firmware lockdown report does not match its requested step".into(),
            ));
        }
    };
    let mut next = operation.clone();
    next.lockdown = NicFirmwareLockdownProgress { step, result: None };
    let target_index = match operation.phase {
        NicFirmwarePhase::Unlocking { target_index }
        | NicFirmwarePhase::RestoringLockdown { target_index, .. } => target_index,
        _ => {
            return Err(StateHandlerError::ManualInterventionRequired(
                "NIC firmware lockdown report has no current lockdown phase".into(),
            ));
        }
    };
    let target = next.targets.get_mut(target_index).ok_or_else(|| {
        StateHandlerError::ManualInterventionRequired(
            "NIC firmware lockdown report has no current target".into(),
        )
    })?;
    target.diagnostic = diagnostic;
    Ok(Some(StateHandlerOutcome::transition(
        ManagedHostState::NicFirmwareUpdating { operation: next },
    )))
}

/// Pending execution can still change the card; keep observing its receipt.
fn execution_pending(state: FirmwareOperationState) -> bool {
    matches!(
        state,
        FirmwareOperationState::Accepted
            | FirmwareOperationState::Running
            | FirmwareOperationState::CancelRequested
    )
}

/// Include retained delivery evidence when explaining why a phase is blocked.
fn with_target_diagnostic(target: &NicFirmwareTarget, reason: String) -> String {
    match target.diagnostic.as_deref().or_else(|| {
        target
            .receipt
            .as_ref()
            .and_then(|receipt| receipt.diagnostic.as_deref())
    }) {
        Some(diagnostic) => format!("{reason}: {diagnostic}"),
        None => reason,
    }
}

/// A reboot report must follow activation and cover the latest durable attempt.
fn reboot_report_covers_attempt(
    reported_at: DateTime<Utc>,
    started_at: DateTime<Utc>,
    last_attempt_at: Option<DateTime<Utc>>,
    requested_at: Option<DateTime<Utc>>,
) -> bool {
    reported_at > started_at
        && last_attempt_at.is_none_or(|attempt| reported_at >= attempt)
        && requested_at.is_none_or(|request| reported_at >= request)
}

/// Accept the whole frozen target set from one post-activation inventory. A
/// partial, stale, ambiguous or mismatched report remains retryable. Evidence is
/// accepted only by the controller transition after this whole-set check.
fn accept_inventory(
    operation: &NicFirmwareOperation,
    observation: &MlxDeviceObservation,
    not_before: DateTime<Utc>,
) -> Result<(), String> {
    let received_at = observation
        .received_at
        .ok_or_else(|| "waiting for inventory with a Core receipt timestamp".to_string())?;
    // Receipt time alone cannot distinguish a resend of an old collection.
    // These comparisons require synchronized Scout and database clocks.
    if received_at <= not_before || observation.observed_at <= not_before {
        return Err("waiting for inventory collected after firmware activation".into());
    }
    for target in &operation.targets {
        let (index, address) =
            model::machine::nic_firmware::unique_card_slot(&target.selector, &observation.devices)?;
        let device = &observation.devices[index];
        let firmware = &target.resolution.entry.firmware;
        if address != target.pci_name
            || device.part_number.as_deref() != Some(firmware.part_number.as_str())
            || device.psid.as_deref() != Some(firmware.psid.as_str())
            || device.fw_version_current.as_deref() != Some(firmware.version.as_str())
            || device.fw_version_running.as_deref() != Some(firmware.version.as_str())
        {
            return Err(format!(
                "waiting for the requested firmware identity and version on {}",
                target.pci_name
            ));
        }
    }
    Ok(())
}

/// Capture only aliases uniquely tied to a frozen target in the already-validated
/// report. A later unrelated or partial inventory cannot undo this observation.
fn verified_inventory(
    operation: &NicFirmwareOperation,
    observation: &MlxDeviceObservation,
) -> Result<model::machine::nic_firmware::NicFirmwareVerifiedInventory, StateHandlerError> {
    use model::nic_firmware::NicFirmwareCardSelector;
    let mut selectors = Vec::new();
    let mut target_guids = Vec::new();
    for target in &operation.targets {
        let index = target
            .selector
            .device_index(&observation.devices)
            .map_err(|e| StateHandlerError::ManualInterventionRequired(e.to_string()))?;
        let device = &observation.devices[index];
        target_guids.push(device.base_guid.clone().filter(|guid| {
            NicFirmwareCardSelector::Guid(guid.clone())
                .validate()
                .and_then(|id| id.device_index(&observation.devices))
                == Ok(index)
        }));
        for selector in [
            Some(target.selector.clone()),
            device.base_mac.map(NicFirmwareCardSelector::Mac),
            device.base_guid.clone().map(NicFirmwareCardSelector::Guid),
        ]
        .into_iter()
        .flatten()
        {
            if selector
                .clone()
                .validate()
                .and_then(|id| id.device_index(&observation.devices))
                == Ok(index)
                && !selectors.contains(&selector)
            {
                selectors.push(selector);
            }
        }
    }
    Ok(model::machine::nic_firmware::NicFirmwareVerifiedInventory {
        operation_id: operation.operation_id.clone(),
        observed_at: observation.observed_at,
        received_at: observation
            .received_at
            .expect("accepted inventory has a receipt time"),
        selectors,
        target_guids,
    })
}

/// Resume the frozen lifecycle purpose only after all cards have converged and
/// their original lockdown policies have been independently observed.
async fn complete(
    snapshot: &ManagedHostStateSnapshot,
    operation: &NicFirmwareOperation,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let mut continuation = match &operation.purpose {
        NicFirmwarePurpose::Baseline { continuation } => match continuation {
            NicFirmwareBaselineContinuation::InitialPreparation { skip_reboot_wait } => {
                ManagedHostState::HostInit {
                    machine_state: MachineState::Discovered {
                        skip_reboot_wait: *skip_reboot_wait,
                    },
                }
            }
            NicFirmwareBaselineContinuation::Ready => ManagedHostState::Ready,
        },
        NicFirmwarePurpose::Allocation { .. } => ManagedHostState::Assigned {
            instance_state: InstanceState::DpaProvisioning,
        },
        NicFirmwarePurpose::RestoreBaseline {
            cleanup_context, ..
        } => ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::Init,
            cleanup_context: *cleanup_context,
        },
    };
    // Recheck the owner under the same locks and transaction as the ordinary
    // controller state transition, so a stale snapshot cannot hand off a host.
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    db::machine::prepare_nic_firmware_completion(
        &mut txn,
        &snapshot.host_snapshot.id,
        snapshot.host_snapshot.state.version,
        &operation.purpose,
    )
    .await?
    .check_applied()?;
    // Historical operations with no baseline retain their saved continuation.
    // Allocation updates leave the restoration obligation for tenant release.
    if !matches!(operation.purpose, NicFirmwarePurpose::Allocation { .. }) {
        let current =
            db::machine::find_one(&mut *txn, &snapshot.host_snapshot.id, Default::default())
                .await?
                .ok_or_else(|| StateHandlerError::MissingData {
                    object_id: snapshot.host_snapshot.id.to_string(),
                    missing: "NIC firmware host after state lock",
                })?;
        let Some(mut baseline) = current.status.nic_firmware_baseline else {
            return Ok(StateHandlerOutcome::transition(continuation).with_txn(txn));
        };
        let verified = match baseline.verified_inventory.take() {
            Some(verified) if verified.operation_id == operation.operation_id => verified,
            // A predecessor can enter restoration before this checkpoint exists.
            // Request a fresh whole-host inventory after the completed mutation;
            // its saved phase also tells Scout exactly what to collect.
            _ => {
                let not_before = db::machine::database_now(&mut *txn).await?;
                return Ok(
                    transition(operation, NicFirmwarePhase::Reobserving { not_before })
                        .with_txn(txn),
                );
            }
        };
        let confirmed = operation
            .targets
            .iter()
            .enumerate()
            .map(
                |(index, target)| model::machine::nic_firmware::NicFirmwareBaselineCard {
                    base_guid: verified.target_guids.get(index).cloned().flatten(),
                    selector: target.selector.clone(),
                    resolution: target.resolution.clone(),
                    observed_at: verified.observed_at,
                    received_at: verified.received_at,
                },
            )
            .collect();
        baseline.approve_verified(confirmed, |selector| verified.selectors.contains(selector));
        let initial = matches!(
            operation.purpose,
            NicFirmwarePurpose::Baseline {
                continuation: NicFirmwareBaselineContinuation::InitialPreparation { .. }
            }
        );
        if initial {
            baseline.finish_initial_update(&operation.targets);
        }
        baseline.qualification_required = initial || !baseline.restoration_targets.is_empty();
        baseline.preparation_checked = initial && baseline.restoration_targets.is_empty();
        db::nic_firmware::preparation::store_baseline(
            &mut txn,
            snapshot.host_snapshot.id,
            &baseline,
        )
        .await?;
        if initial {
            continuation = ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForPlatformConfiguration { retry_count: 0 },
            };
        }
    }
    Ok(StateHandlerOutcome::transition(continuation).with_txn(txn))
}

#[cfg(test)]
mod tests {
    use carbide_libmlx_model::device::info::MlxDeviceInfo;
    use carbide_test_support::{Case, Check, Outcome, check_cases, check_values};
    use model::nic_firmware::NicFirmwareCardSelector;
    use model::test_support::nic_firmware::operation;

    use super::*;

    /// Ordinary inventory for the fixture card, with matching installed and
    /// running firmware. Cases alter only the fact whose acceptance they test.
    fn inventory(barrier: DateTime<Utc>) -> MlxDeviceObservation {
        MlxDeviceObservation {
            observed_at: barrier + chrono::Duration::seconds(1),
            received_at: Some(barrier + chrono::Duration::seconds(1)),
            devices: vec![MlxDeviceInfo {
                pci_name: "0000:01:00.0".into(),
                device_type: "test-card".into(),
                device_description: None,
                base_mac: Some("02:00:00:00:00:01".parse().expect("fixture MAC")),
                base_guid: None,
                part_number: Some("test-card".into()),
                psid: Some("test-psid".into()),
                fw_version_current: Some("1.2.3".into()),
                fw_version_running: Some("1.2.3".into()),
                pxe_version_current: None,
                uefi_version_current: None,
                uefi_version_virtio_blk_current: None,
                uefi_version_virtio_net_current: None,
                status: None,
            }],
        }
    }

    /// Collection and receipt ordering protect different boundaries: resending
    /// old data is not activation proof, even with a new database receipt time.
    #[test]
    fn inventory_must_be_fresh_and_match_frozen_running_firmware() {
        let barrier = "2026-10-27T12:00:00Z".parse().expect("fixture time");
        let report = |edit: fn(&mut MlxDeviceObservation)| {
            let mut report = inventory(barrier);
            edit(&mut report);
            report
        };
        check_cases(
            [
                Case {
                    scenario: "fresh versions at the same domain-zero function confirm activation",
                    input: report(|report| report.devices[0].pci_name = "01:00.0".into()),
                    expect: Outcome::Yields(()),
                },
                Case {
                    scenario: "new receipt cannot freshen a preactivation collection",
                    input: report(|report| report.observed_at -= chrono::Duration::seconds(2)),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "a collection at the activation boundary is not later evidence",
                    input: report(|report| report.observed_at -= chrono::Duration::seconds(1)),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "a receipt at the activation boundary is not later evidence",
                    input: report(|report| {
                        report.received_at = Some(report.observed_at - chrono::Duration::seconds(1))
                    }),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "legacy inventory has no Core reception boundary",
                    input: report(|report| report.received_at = None),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "selector reuse at a different PCI function is not the frozen card",
                    input: report(|report| report.devices[0].pci_name = "0000:02:00.0".into()),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "missing part number cannot establish hardware compatibility",
                    input: report(|report| report.devices[0].part_number = None),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "a different PSID is not the selected firmware target",
                    input: report(|report| report.devices[0].psid = Some("different-psid".into())),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "running target alone does not replace installed-image evidence",
                    input: report(|report| {
                        report.devices[0].fw_version_current = Some("old-version".into())
                    }),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "installed target alone does not prove it is running",
                    input: report(|report| {
                        report.devices[0].fw_version_running = Some("old-version".into())
                    }),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "an unavailable running fact cannot certify activation",
                    input: report(|report| report.devices[0].fw_version_running = None),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "another function on the frozen slot invalidates activation proof",
                    input: report(|report| {
                        report.devices.push(MlxDeviceInfo {
                            pci_name: "01:00.1".into(),
                            base_mac: Some("02:00:00:00:00:02".parse().unwrap()),
                            ..report.devices[0].clone()
                        })
                    }),
                    expect: Outcome::Fails,
                },
                Case {
                    scenario: "an ambiguous physical selector cannot choose a card",
                    input: report(|report| report.devices.push(report.devices[0].clone())),
                    expect: Outcome::Fails,
                },
            ],
            |report| accept_inventory(&operation(), &report, barrier),
        );
    }

    /// One matching card cannot advance a host while a later frozen card still
    /// runs its old firmware. A later complete report may arrive in any order.
    #[test]
    fn inventory_confirms_the_whole_frozen_target_set() {
        let barrier = "2026-10-27T12:00:00Z".parse().expect("fixture time");
        let mut operation = operation();
        let mut report = inventory(barrier);
        let second_mac = "02:00:00:00:00:02".parse().expect("fixture MAC");
        let second_device = MlxDeviceInfo {
            pci_name: "0000:02:00.0".into(),
            base_mac: Some(second_mac),
            ..report.devices[0].clone()
        };
        let mut second_target = operation.targets[0].clone();
        second_target.selector = NicFirmwareCardSelector::Mac(second_mac);
        second_target.pci_name = second_device.pci_name.clone();
        operation.targets.push(second_target);
        report.devices.push(MlxDeviceInfo {
            fw_version_running: Some("old-version".into()),
            ..second_device.clone()
        });
        assert!(accept_inventory(&operation, &report, barrier).is_err());

        // Inventory order does not select the target: the physical selector does.
        report.devices = vec![second_device, report.devices.remove(0)];
        operation.targets[0].selector = NicFirmwareCardSelector::Guid("original".into());
        report.devices[1].base_guid = Some("original".into());
        accept_inventory(&operation, &report, barrier).expect("complete later inventory");
        // A replacement reusing the same MAC, slot and version cannot establish
        // that the original card completed activation.
        report.devices[1].base_guid = Some("replacement".into());
        assert!(accept_inventory(&operation, &report, barrier).is_err());
    }

    /// A delayed report from an earlier retry must not verify a newer request.
    /// These timestamps are Core receipt ordering, not hardware boot identity.
    #[test]
    fn reboot_report_must_cover_activation_latest_attempt_and_latest_request() {
        let started_at = "2026-10-27T12:00:00Z".parse().expect("fixture time");
        let earlier = started_at - chrono::Duration::seconds(1);
        let later = started_at + chrono::Duration::seconds(1);
        check_values(
            [
                Check {
                    scenario: "report at activation boundary is stale",
                    input: (started_at, None, None),
                    expect: false,
                },
                Check {
                    scenario: "report before latest committed attempt",
                    input: (later, Some(later + chrono::Duration::seconds(1)), None),
                    expect: false,
                },
                Check {
                    scenario: "report before newer power request",
                    input: (
                        later,
                        Some(started_at),
                        Some(later + chrono::Duration::seconds(1)),
                    ),
                    expect: false,
                },
                Check {
                    scenario: "report covers every persisted boundary",
                    input: (later, Some(started_at), Some(started_at)),
                    expect: true,
                },
                Check {
                    scenario: "report after activation covers an older request",
                    input: (later, None, Some(earlier)),
                    expect: true,
                },
            ],
            |(reported_at, last_attempt_at, requested_at)| {
                reboot_report_covers_attempt(reported_at, started_at, last_attempt_at, requested_at)
            },
        );
    }
}
