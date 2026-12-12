// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Ingestion and release use ordinary platform setup, reboot and boot configuration.
//! The update manager alone can turn a read-only check into a firmware operation.

use db::TransactionVending as _;
use db::nic_firmware::initial::{Check, assess, recheck_qualified_cards};
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::{
    InitialNicFirmwareStage, NicFirmwarePreparation, merge_verified_card_selectors,
};
use model::machine::nic_firmware::{NicFirmwareBaselineContinuation, NicFirmwarePurpose};
use model::machine::{
    CleanupContext, CleanupState, HostReprovisionState, MachineState, ManagedHostState,
    ManagedHostStateSnapshot,
};
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::context::MachineStateHandlerContextObjects;
use crate::handler::pending_ready_boot_config_state;

type Outcome = StateHandlerOutcome<ManagedHostState>;

/// Enroll ingestion (including full re-ingestion) at the DPU-to-host handoff and
/// release when deprovisioning starts, including recovery from a failed release.
/// Release keeps its ordinary cleanup and validation before the NIC check.
/// Idle DPU maintenance retains a requested NIC check through the same window.
/// Routine SKU validation does not enroll another check.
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
                // A reserved idle window still needs its NIC check after
                // host reprovision, including when reset re-enters ingestion.
                if matches!(
                    baseline.initial_preparation,
                    Some(InitialNicFirmwareStage::Discovery)
                ) && !matches!(
                    baseline.idle_update,
                    Some(NicFirmwareIdleUpdate::Started { .. })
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
    let Some(stage) = db::nic_firmware::baseline::find(&mut *txn, host.id)
        .await?
        .and_then(|baseline| baseline.initial_preparation)
    else {
        return Ok(outcome.with_txn(txn));
    };
    // Instance deletion can mark an existing host reprovision as started before
    // release. Run that existing workflow first, without exposing Ready to an
    // allocator or dropping the NIC check that must follow it. Read through the
    // outcome transaction: reprovision completion may have just cleared it.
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
    // The Ready handler starts DPU reprovision with the existing DPF checks and
    // restart. A started DPU request already prevents allocation in Ready.
    // Its completion returns through Discovered after clearing the request, so
    // the retained NIC check runs then. Read through any completion transaction.
    if db::machine::find_dpus_by_host_machine_id(&mut *txn, &host.id)
        .await?
        .iter()
        .any(|dpu| {
            dpu.reprovision_requested
                .as_ref()
                .is_some_and(|request| request.started_at.is_some())
        })
    {
        return Ok(outcome.with_txn(txn));
    }
    if !enabled && matches!(stage, InitialNicFirmwareStage::Discovery) {
        // The reserved maintenance window outlives its existing host and DPU
        // work. With no admitted NIC operation, disablement skips the next flash.
        if entering_ready {
            db::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
                baseline.initial_preparation = None;
                if matches!(
                    baseline.idle_update,
                    Some(NicFirmwareIdleUpdate::Started { .. })
                ) {
                    baseline.idle_update = None;
                }
            })
            .await?;
        }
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

/// Compare current host inventory and policy under the same state version as
/// the transition. Waiting for a slot never reserves capacity or writes a card.
pub(in crate::handler) async fn check(
    snapshot: &ManagedHostStateSnapshot,
    preparation: &NicFirmwarePreparation,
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
    let host = db::machine::find_one(&mut *txn, &host.id, Default::default())
        .await?
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: host.id.to_string(),
            missing: "host during NIC firmware preparation",
        })?;
    let baseline = db::nic_firmware::baseline::find(&mut *txn, host.id)
        .await?
        .unwrap_or_default();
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
    if host
        .status
        .last_reboot_requested
        .is_some_and(|request| request.restart_verified == Some(false))
        || snapshot.dpu_snapshots.iter().any(|dpu| {
            dpu.status
                .last_reboot_requested
                .is_some_and(|request| request.restart_verified == Some(false))
        })
    {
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
    let decision =
        if site.firmware_global.nic_firmware_updates_enabled && !host.decommission_requested {
            assess(
                &mut txn,
                &host,
                &mut pending,
                site.firmware_global.nic_firmware_delivery_mode,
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
    if matches!(decision, Check::Waiting)
        && matches!(
            baseline.initial_preparation,
            Some(InitialNicFirmwareStage::Discovery)
        )
        && baseline.writes.is_empty()
        && baseline.restoring.is_none()
        && !host
            .status
            .hardware_dispatch
            .as_ref()
            .is_some_and(|dispatch| dispatch.is_pending())
        && pending.current_inventory(&host.status).is_some()
        && let Some(NicFirmwareIdleUpdate::Started {
            initiator,
            requested_at,
            ..
        }) = &baseline.idle_update
        && let Err(db::nic_firmware::initial::IdleUpdateBlocker::Policy(reason)) =
            db::nic_firmware::initial::qualifies_idle_update(&mut txn, &host, |cards, changes| {
                site.firmware_global
                    .initial_nic_firmware_options(
                        &host,
                        cards.iter().map(|card| &card.resolution.entry.firmware),
                        changes,
                        &site.legacy_supernic_firmware_pairs,
                    )
                    .map(|_| ())
            })
            .await?
    {
        // This window has not admitted a NIC write. A policy rejection must not
        // keep completed DPU maintenance unavailable; ordinary missing inventory
        // and lockdown readbacks still wait here with the reservation intact.
        pending.diagnostic = Some(reason);
        // Preserve the operator's request time without weakening the inventory
        // cutoff established after DPU maintenance.
        pending.retry_inventory_after = pending
            .retry_inventory_after
            .max(Some(pending.requested_at));
        pending.requested_at = *requested_at;
        db::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
            baseline.initial_preparation = None;
            baseline.idle_update = Some(NicFirmwareIdleUpdate::Pending {
                initiator: initiator.clone(),
                preparation: pending,
            });
        })
        .await?;
        return Ok(Outcome::transition(
            pending_ready_boot_config_state(&host).unwrap_or(ManagedHostState::Ready),
        )
        .with_txn(txn));
    }
    match decision {
        Check::Current(current) => {
            let boot = pending_ready_boot_config_state(&host);
            db::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
                if boot.is_none()
                    && matches!(
                        baseline.idle_update,
                        Some(NicFirmwareIdleUpdate::Started { .. })
                    )
                {
                    // Release the maintenance slot with the final Ready transition,
                    // after DPU requests and firmware execution have both finished.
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
        Check::Waiting | Check::Update { .. } => {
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
