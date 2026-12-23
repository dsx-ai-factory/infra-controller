// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Ingestion and release use ordinary platform setup, reboot and boot configuration.
//! The update manager alone can turn a read-only check into a firmware operation.

use db::TransactionVending as _;
use db::nic_firmware::initial::{
    Check, CombinedHardwareCheck, assess, check_combined_hardware, checking_baseline,
    recheck_qualified_cards,
};
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::{
    InitialNicFirmwareStage, NicFirmwarePreparation, merge_verified_card_selectors,
};
use model::machine::nic_firmware::{NicFirmwareBaselineContinuation, NicFirmwarePurpose};
use model::machine::{
    CleanupContext, CleanupState, HostReprovisionState, MachineState, ManagedHostState,
    ManagedHostStateSnapshot,
};
use model::machine_interface::InterfaceType;
use model::machine_update_module::HOST_UPDATE_HEALTH_REPORT_SOURCE;
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::context::MachineStateHandlerContextObjects;
use crate::handler::{pending_ready_boot_config_state, rebooted};
use crate::health_report::has_dpu_firmware_update_marker;

type Outcome = StateHandlerOutcome<ManagedHostState>;

// A later controller pass recognizes this saved diagnostic once restart verification settles.
const DPU_RESTART_WAIT: &str = "waiting for restart verification before releasing DPU maintenance";
const LEGACY_DPF_RESTART_WAIT: &str =
    "waiting for restart verification before releasing DPF maintenance";

/// Enroll ingestion (including full re-ingestion) at the DPU-to-host handoff and
/// release when deprovisioning starts, including recovery from a failed release.
/// Release keeps its ordinary cleanup and validation before the NIC check.
/// Reserved idle NIC work returns through discovery after DPU maintenance.
/// Routine SKU validation alone does not enroll the host.
pub(in crate::handler) async fn lifecycle_transition(
    snapshot: &ManagedHostStateSnapshot,
    mut outcome: Outcome,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<Outcome, StateHandlerError> {
    let Outcome::Transition { next_state, .. } = &outcome else {
        return Ok(outcome);
    };
    let host = &snapshot.host_snapshot;
    let enabled = ctx
        .services
        .site_config
        .firmware_global
        .nic_firmware_updates_enabled;
    let entering_ingestion = enabled
        && matches!(
            snapshot.managed_state,
            ManagedHostState::DpuDiscoveringState { .. } | ManagedHostState::DPUInit { .. }
        )
        && matches!(next_state, ManagedHostState::HostInit { .. });
    let entering_release = matches!(
        snapshot.managed_state,
        ManagedHostState::PostAssignedMeasuring { .. } | ManagedHostState::Failed { .. }
    ) && matches!(
        next_state,
        ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::Init,
            cleanup_context: CleanupContext::Deprovision,
        }
    );
    let discovered = matches!(
        snapshot.managed_state,
        ManagedHostState::HostInit {
            machine_state: MachineState::Discovered { .. }
        }
    ) && matches!(
        next_state,
        ManagedHostState::Ready | ManagedHostState::BootConfiguring { .. }
    );
    let finishing_boot = matches!(
        snapshot.managed_state,
        ManagedHostState::BootConfiguring { .. } | ManagedHostState::HostReprovision { .. }
    ) && *next_state == ManagedHostState::Ready;
    let entering_ready = *next_state == ManagedHostState::Ready;
    // Maintenance and recovery can also return to Ready. Any saved NIC
    // check must finish there, even when the automatic-update switch is off.
    if !entering_ingestion && !entering_release && !discovered && !entering_ready {
        return Ok(outcome);
    }

    let mut txn = match outcome.take_transaction() {
        Some(txn) => txn,
        None => ctx
            .services
            .db_pool
            .txn_begin()
            .await
            .map_err(StateHandlerError::from_transaction)?,
    };
    let saved = db::nic_firmware::baseline::find(&mut *txn, host.id).await?;
    let stage = saved
        .as_ref()
        .and_then(|baseline| baseline.initial_preparation.as_ref());
    // API writers can change the baseline without the controller lock. Decide
    // which writes to retain again inside baseline::update's row lock.
    let entering = entering_ingestion
        || (entering_release
            && (enabled
                || saved.as_ref().is_some_and(|baseline| {
                    !baseline.cards.is_empty() || !baseline.writes.is_empty()
                })));
    // A release that enrolls nothing must still run cleanup. A saved stage must
    // not replace the cleanup transition with CheckingNicFirmware here.
    if !entering && (entering_release || stage.is_none()) {
        return Ok(outcome.with_txn(txn));
    }
    // Boot verification may already hold the host row. Yield to a history
    // writer rather than taking these two locks in opposite orders.
    if !db::machine::try_lock_machine_state_history(txn.as_mut(), &host.id.into()).await? {
        txn.rollback()
            .await
            .map_err(StateHandlerError::from_transaction)?;
        return Ok(Outcome::wait("waiting to finish NIC preparation".into()));
    }
    db::machine::lock_controller_state(&mut txn, &host.id, host.state.version)
        .await?
        .check_applied()?;
    if entering {
        db::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
            if entering_release {
                // Disabling new updates cannot approve an unresolved write,
                // including a first write with no earlier verified image.
                if !enabled && baseline.writes.is_empty() {
                    return;
                }
                // Keep the cleanup transition. HostInit checks current policy
                // after cleanup and validation; retained cards cannot pass that
                // check merely because their current selection disappeared.
                let stage = baseline.initial_preparation.get_or_insert(
                    InitialNicFirmwareStage::Requalifying {
                        cards: Vec::new(),
                        submitted: Vec::new(),
                    },
                );
                if matches!(stage, InitialNicFirmwareStage::Discovery) {
                    *stage = InitialNicFirmwareStage::Requalifying {
                        cards: Vec::new(),
                        submitted: Vec::new(),
                    };
                }
                if let InitialNicFirmwareStage::Requalifying { cards, .. }
                | InitialNicFirmwareStage::Checked { cards } = stage
                {
                    for write in &baseline.writes {
                        if !cards.contains(&write.identity) {
                            cards.push(write.identity.clone());
                        }
                    }
                }
                return;
            }
            // Managed-host reset can delete an instance while retaining a
            // started host reprovision. Ready resumes that earlier request.
            if host
                .host_reprovision_requested
                .as_ref()
                .is_some_and(|r| r.started_at.is_some())
            {
                if matches!(
                    baseline.initial_preparation,
                    Some(InitialNicFirmwareStage::Discovery)
                ) {
                    baseline.initial_preparation = None;
                }
            } else {
                baseline
                    .initial_preparation
                    .get_or_insert(InitialNicFirmwareStage::Discovery);
            }
        })
        .await?;
        return Ok(outcome.with_txn(txn));
    }
    // A handout can change the saved cards while this transition waits for the
    // host lock. Read the stage again after acquiring it.
    let (baseline, first_write) = checking_baseline(&mut *txn, host.id).await?;
    let Some(stage) = &baseline.initial_preparation else {
        return Ok(outcome.with_txn(txn));
    };
    if !enabled && matches!(stage, InitialNicFirmwareStage::Discovery) {
        // `firmware_global.nic_firmware_updates_enabled` is off and this
        // discovery marker has not started an update. Clear it at Ready.
        if entering_ready {
            db::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
                baseline.initial_preparation = None;
            })
            .await?;
        }
        return Ok(outcome.with_txn(txn));
    }
    // Instance deletion can mark an existing host reprovision as started before
    // release. Run that existing workflow first, without exposing Ready to an
    // allocator or dropping the NIC check that must follow it. Read through the
    // outcome transaction: reprovision completion may have just cleared it.
    // Both the host and attached-DPU snapshots join the SKU catalog. A
    // replacement may already own it while waiting for this host's row.
    if !db::sku::try_lock_for_machine_snapshot(&mut txn).await? {
        return wait_for_sku_replacement(txn).await;
    }
    let current = db::machine::find_one(&mut *txn, &host.id, Default::default())
        .await?
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: host.id.to_string(),
            missing: "host during NIC preparation",
        })?;
    if current
        .host_reprovision_requested
        .as_ref()
        .is_some_and(|request| request.started_at.is_some())
    {
        if !entering_ready {
            // Discovered may still need boot configuration before reprovision.
            return Ok(outcome.with_txn(txn));
        }
        db::machine::insert_health_report(
            &mut txn,
            &host.id,
            health_report::HealthReportApplyMode::Merge,
            &super::super::create_host_update_health_report_hostfw(),
            false,
        )
        .await?;
        return Ok(Outcome::transition(ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::CheckingFirmwareV2 {
                firmware_type: None,
                firmware_number: None,
            },
            retry_count: 0,
        })
        .with_txn(txn));
    }
    // The Ready handler starts DPU reprovision with its selected install route and
    // restart. A started DPU request already prevents allocation in Ready.
    // Its completion returns through Discovered after clearing the request, so
    // the retained NIC check runs then. Read through any completion transaction.
    let dpus = db::machine::find_dpus_by_host_machine_id(&mut *txn, &host.id).await?;
    if dpus.iter().any(|dpu| {
        dpu.reprovision_requested
            .as_ref()
            .is_some_and(|request| request.started_at.is_some())
    }) {
        return Ok(outcome.with_txn(txn));
    }
    if finishing_boot {
        // Commit the boot controller's work before collecting fresh NIC evidence.
        return Ok(Outcome::transition(ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: true,
            },
        })
        .with_txn(txn));
    }
    // An unstarted DPU request does not own a health marker. Retire the completed
    // window's marker after the terminal reboot, even if another request is queued.
    if discovered
        && rebooted(&current)
        && baseline
            .is_unsubmitted_combined_check(first_write, current.config.dpf.used_for_ingestion)
        && has_dpu_firmware_update_marker(&current.health_reports)
    {
        db::machine::remove_health_report(
            &mut txn,
            &host.id,
            health_report::HealthReportApplyMode::Merge,
            HOST_UPDATE_HEALTH_REPORT_SOURCE,
        )
        .await?;
    }
    let preparation = NicFirmwarePreparation {
        requested_at: db::machine::database_now(txn.as_mut()).await?,
        retry_inventory_after: None,
        preflight_inventory_received_at: None,
        diagnostic: None,
        targets: Vec::new(),
        observed_dispatch: None,
    };
    Ok(checking(preparation).with_txn(txn))
}

fn checking(preparation: NicFirmwarePreparation) -> Outcome {
    Outcome::transition(ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    })
}

/// Release the host and any work in the outcome transaction so the catalog
/// writer can finish and the controller can retry the same saved state.
///
/// # Arguments
/// * `txn` - Preparation transaction in which the SKU lock was unavailable.
async fn wait_for_sku_replacement(txn: db::Transaction<'_>) -> Result<Outcome, StateHandlerError> {
    txn.rollback()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    Ok(Outcome::wait(
        "waiting for SKU replacement before checking NIC firmware".into(),
    ))
}

/// Compare current host inventory and policy under the same state version as
/// the transition. Waiting for a slot never reserves capacity or writes a card.
pub(in crate::handler) async fn check(
    snapshot: &ManagedHostStateSnapshot,
    preparation: &NicFirmwarePreparation,
    power_management_enabled: bool,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<Outcome, StateHandlerError> {
    let host = &snapshot.host_snapshot;
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    let purpose = NicFirmwarePurpose::Baseline {
        continuation: NicFirmwareBaselineContinuation::InitialPreparation {
            skip_reboot_wait: true,
        },
    };
    db::machine::prepare_nic_firmware_completion(&mut txn, &host.id, host.state.version, &purpose)
        .await?
        .check_applied()?;
    if !db::sku::try_lock_for_machine_snapshot(&mut txn).await? {
        return wait_for_sku_replacement(txn).await;
    }
    let host = db::machine::find_one(&mut *txn, &host.id, Default::default())
        .await?
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: host.id.to_string(),
            missing: "host during NIC firmware preparation",
        })?;
    let (baseline, first_write) = checking_baseline(&mut *txn, host.id).await?;
    let retained = match &baseline.initial_preparation {
        Some(
            InitialNicFirmwareStage::Requalifying { cards, .. }
            | InitialNicFirmwareStage::Checked { cards },
        ) => cards.as_slice(),
        Some(InitialNicFirmwareStage::Discovery) => &[],
        None => {
            return Err(StateHandlerError::ManualInterventionRequired(
                "NIC firmware check has no saved discovery marker".into(),
            ));
        }
    };
    let site = &ctx.services.site_config;
    let mut pending = preparation.clone();
    let reboot_pending = host
        .status
        .last_reboot_requested
        .is_some_and(|request| request.restart_verified == Some(false))
        || snapshot.dpu_snapshots.iter().any(|dpu| {
            dpu.status
                .last_reboot_requested
                .is_some_and(|request| request.restart_verified == Some(false))
        });
    if reboot_pending {
        // The verifier can retry either the host or an attached DPU before
        // reaching this check. Its queued result and this fresh-inventory cutoff
        // commit together; a failed commit leaves verification pending to retry.
        pending.retry_inventory_after = pending
            .retry_inventory_after
            .max(Some(db::machine::database_now(txn.as_mut()).await?));
        pending.preflight_inventory_received_at = None;
        pending.targets.clear();
        pending.observed_dispatch = None;
        pending.diagnostic = None;
    }
    // Ready consumes a pending decommission. Re-ingestion must finish any
    // previously authorized qualification without starting another flash.
    let updates_enabled =
        site.firmware_global.nic_firmware_updates_enabled && !host.decommission_requested;
    let can_yield =
        baseline.can_yield_combined_check(first_write, host.config.dpf.used_for_ingestion);
    let before_first_write = can_yield || first_write;
    // Discovery can attach a different DPU without changing the host state version.
    // The verifier needs a snapshot of each locked data-interface DPU before we release the host.
    let waiting_for_restart = before_first_write
        && (reboot_pending
            || host
                .status
                .interfaces
                .iter()
                .filter(|interface| interface.interface_type != InterfaceType::Bmc)
                .filter_map(|interface| interface.attached_dpu_machine_id)
                .any(|id| !snapshot.dpu_snapshots.iter().any(|dpu| dpu.id == id)));
    let hardware_blocker = if updates_enabled && before_first_write && !waiting_for_restart {
        match check_combined_hardware(
            &mut txn,
            host.id,
            can_yield,
            power_management_enabled,
            site.dpf_enabled,
        )
        .await?
        {
            CombinedHardwareCheck::Retry(reason) => {
                txn.rollback()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;
                return Ok(Outcome::wait(reason.into()));
            }
            CombinedHardwareCheck::Blocked(reason) => Some(reason),
            CombinedHardwareCheck::Eligible => None,
        }
    } else {
        None
    };
    let decision = if waiting_for_restart {
        // Even an empty NIC selection must keep the slot while the verifier can restart the host.
        pending.diagnostic = Some(DPU_RESTART_WAIT.into());
        Check::Waiting
    } else if hardware_blocker.is_some() && can_yield {
        // An empty stage may yield immediately, even before Scout can produce inventory.
        Check::PolicyBlocked
    } else if updates_enabled {
        // The inventory check preserves a rejected report's diagnostic until the next collection.
        if matches!(
            pending.diagnostic.as_deref(),
            Some(DPU_RESTART_WAIT | LEGACY_DPF_RESTART_WAIT)
        ) {
            pending.diagnostic = None;
        }
        assess(
            &mut txn,
            &host,
            &mut pending,
            site.firmware_global.nic_firmware_delivery_mode,
            site.machine_state_controller.scout_reporting_timeout,
            |cards, changes| {
                site.firmware_global.initial_nic_firmware_options(
                    &host,
                    cards.iter().map(|card| &card.resolution.entry.firmware),
                    changes,
                    &site.legacy_supernic_firmware_pairs,
                )
            },
        )
        .await?
    } else if before_first_write
        && pending.retry_inventory_after.is_some()
        && pending.current_inventory(&host.status).is_none()
    {
        // With new writes disabled, Scout must still report after the verifier's last reboot.
        pending.diagnostic =
            Some("waiting for fresh NIC inventory before releasing DPU maintenance".into());
        Check::Waiting
    } else if retained.is_empty() {
        Check::Current(Vec::new())
    } else if let Some(current) = pending
        .current_inventory(&host.status)
        .and_then(|_| recheck_qualified_cards(&host, &baseline, retained))
    {
        Check::Current(current)
    } else {
        pending.targets.clear();
        pending.diagnostic = Some("waiting for verification of previously updated NICs".into());
        pending.retry_inventory_after = pending.retry_inventory_after.max(
            host.status
                .mlx_device_observation
                .as_ref()
                .map(|r| r.observed_at),
        );
        Check::Waiting
    };
    // A retained card may still qualify without writing. Preserve that read-only result,
    // but never hand an update to the manager while first-write hardware policy blocks it.
    let decision = if let Some(reason) = hardware_blocker
        && !matches!(decision, Check::Current(_))
    {
        pending.targets.clear();
        pending.preflight_inventory_received_at = None;
        pending.diagnostic = Some(reason.into());
        Check::PolicyBlocked
    } else {
        decision
    };
    match decision {
        Check::Current(current) => {
            let boot = pending_ready_boot_config_state(&host);
            db::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
                if boot.is_none()
                    && matches!(baseline.idle_update, Some(NicFirmwareIdleUpdate::Started))
                {
                    // Firmware verification and boot configuration are complete; release the slot.
                    baseline.idle_update = None;
                }
                baseline.initial_preparation = boot.as_ref().map(|_| {
                    let mut cards = retained.to_vec();
                    merge_verified_card_selectors(
                        &mut cards,
                        &current,
                        host.status
                            .mlx_device_observation
                            .as_ref()
                            .map_or(&[], |report| report.devices.as_slice()),
                    );
                    InitialNicFirmwareStage::Checked { cards }
                });
                baseline.remember_current(current);
            })
            .await?;
            Ok(Outcome::transition(boot.unwrap_or(ManagedHostState::Ready)).with_txn(txn))
        }
        Check::PolicyBlocked
            if can_yield
                // Committed power/credential policy can require Ready before
                // Scout can supply inventory.
                && (hardware_blocker.is_some() || pending.current_inventory(&host.status).is_some())
                && !host
                    .status
                    .hardware_dispatch
                    .as_ref()
                    .is_some_and(|dispatch| dispatch.is_pending()) =>
        {
            // DPU maintenance finished, but the new inventory or policy no
            // longer qualifies this NIC. No NIC write has been admitted.
            db::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
                baseline.initial_preparation = None;
                baseline.idle_update = Some(NicFirmwareIdleUpdate::Pending {
                    preparation: pending,
                    scout: None,
                });
            })
            .await?;
            Ok(Outcome::transition(
                pending_ready_boot_config_state(&host).unwrap_or(ManagedHostState::Ready),
            )
            .with_txn(txn))
        }
        Check::Waiting | Check::PolicyBlocked | Check::Update { .. } => {
            if matches!(decision, Check::Update { .. })
                && matches!(
                    baseline.initial_preparation,
                    Some(InitialNicFirmwareStage::Checked { .. })
                )
            {
                // Another write or policy change during boot setup reopened a
                // previously checked card. Keep its physical identity until Ready.
                db::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
                    baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
                        cards: retained.to_vec(),
                        submitted: Vec::new(),
                    });
                })
                .await?;
            }
            let outcome = if pending != *preparation {
                checking(pending)
            } else {
                Outcome::wait(
                    pending
                        .diagnostic
                        .unwrap_or_else(|| "waiting for a shared firmware update slot".into()),
                )
            };
            Ok(outcome.with_txn(txn))
        }
    }
}
