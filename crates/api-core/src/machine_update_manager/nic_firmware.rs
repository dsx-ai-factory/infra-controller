// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Prepare idle requests and start NIC updates through one locked reservation.

use std::collections::{HashMap, HashSet};

use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
use carbide_machine_controller::io::MachineStateControllerIO;
use carbide_uuid::machine::HostMachineId;
use db::db_read::AsDbReader;
use db::nic_firmware::initial;
use db::work_lock_manager::WorkLock;
use model::machine::nic_firmware::baseline::VerifiedNicFirmware;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::{
    InitialNicFirmwareStage, merge_verified_card_selectors,
};
use model::machine::nic_firmware::{
    NicFirmwareBaselineContinuation, NicFirmwareOperation, NicFirmwarePhase, NicFirmwarePurpose,
};
use model::machine::{
    HostMachine, InstanceState, MachineState, ManagedHostState, ManagedHostStateSnapshot,
};
use model::machine_update_module::AutomaticFirmwareUpdateReference;
use state_controller::controller::db::try_lock_idle_object;

use super::metrics::{FirmwareUpdatePhase, FirmwareUpdateProgress, FirmwareUpdateTarget};
use super::{MachineUpdateManager, update_transaction};
use crate::CarbideResult;
use crate::cfg::file::CarbideConfig;

mod idle;

#[cfg(test)]
mod tests;

/// Return hosts reserving a slot for NIC firmware, including started idle updates.
/// A failed tenant handoff keeps the owner blocked after hardware work has settled.
/// All other saved operations keep their reservation until they leave the NIC state.
///
/// # Arguments
/// * `db` - Reader shared across operation and idle-window queries.
pub(super) async fn in_progress<DB: AsDbReader>(
    db: &mut DB,
) -> db::DatabaseResult<HashSet<HostMachineId>> {
    let mut hosts: HashSet<_> = db::machine::find_host_nic_firmware_operations(db.as_db_reader())
        .await?
        .into_iter()
        .filter(|(_, operation)| {
            !(operation.purpose.is_enrolled_allocation()
                && matches!(operation.phase, NicFirmwarePhase::Failed { .. }))
        })
        .map(|(id, _)| id)
        .collect();
    hosts.extend(db::nic_firmware::idle::in_progress(db.as_db_reader()).await?);
    Ok(hosts)
}

/// A prepared Ready host must still pass the locked assessment at reservation.
pub(super) struct IdleCandidate {
    host: HostMachine,
    requested_at: chrono::DateTime<chrono::Utc>,
}

impl MachineUpdateManager {
    /// Admit prepared candidates through the shared locked path in request order.
    /// Scout fetches artifacts through the existing delivery path after reservation.
    ///
    /// # Arguments
    /// * `work_lock` - Manager lease retained by every admission transaction.
    /// * `limit` - Effective site-wide maximum number of updating hosts.
    /// * `updating` - Occupied hosts, extended only after a committed admission.
    /// * `snapshots` - Initial and tenant preparation candidates from this manager iteration.
    /// * `idle_candidates` - Prepared Ready hosts to recheck before admission.
    pub(super) async fn start_nic_updates(
        &self,
        work_lock: &WorkLock,
        limit: i32,
        updating: &mut HashSet<HostMachineId>,
        snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
        idle_candidates: Vec<IdleCandidate>,
    ) -> CarbideResult<usize> {
        let mut candidates = Vec::new();
        for (id, snapshot) in snapshots {
            let preparation = match &snapshot.managed_state {
                ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware { preparation },
                }
                | ManagedHostState::Assigned {
                    instance_state: InstanceState::CheckingNicFirmware { preparation, .. },
                } => preparation,
                _ => continue,
            };
            if !preparation.targets.is_empty()
                && preparation
                    .targets
                    .iter()
                    .all(|target| target.lockdown.is_some())
            {
                candidates.push((
                    preparation.requested_at,
                    *id,
                    snapshot.host_snapshot.clone(),
                ));
            }
        }
        for candidate in idle_candidates {
            candidates.push((candidate.requested_at, candidate.host.id, candidate.host));
        }
        if candidates.is_empty() {
            return Ok(0);
        }
        candidates.sort_unstable_by_key(|(requested_at, id, _)| (*requested_at, *id));
        let legacy_pairs = self.config.legacy_supernic_firmware_pairs();
        let count_dpu_reprovisions = self
            .config
            .dpu_config
            .dpu_nic_firmware_reprovision_update_enabled;

        let mut started = 0;
        for (requested_at, id, host) in candidates {
            // An existing reservation can continue even after the limit reaches
            // zero. Other hosts need capacity before the locked check.
            let reserved = host
                .host_reprovision_requested
                .as_ref()
                .is_some_and(|request| request.started_at.is_none())
                || updating.contains(&id)
                || (count_dpu_reprovisions
                    && snapshots.get(&id).is_some_and(|snapshot| {
                        snapshot.dpu_snapshots.iter().any(|dpu| {
                            dpu.reprovision_requested.as_ref().is_some_and(|request| {
                                request.started_at.is_none()
                                    && request
                                        .initiator
                                        .starts_with(AutomaticFirmwareUpdateReference::REF_NAME)
                            })
                        })
                    }));
            if updating.len() >= limit.max(0) as usize && !reserved {
                if host.state.value == ManagedHostState::Ready {
                    let mut txn = update_transaction(&self.database_connection, work_lock).await?;
                    idle::record_deferral(
                        &mut txn,
                        &host,
                        requested_at,
                        idle::WAITING_FOR_CAPACITY,
                    )
                    .await?;
                    txn.commit().await?;
                }
                continue;
            }
            let mut txn = update_transaction(&self.database_connection, work_lock).await?;
            // Every candidate needs the same artifact and catalog locks.
            if let Err(error) = initial::lock_for_admission(&mut txn).await {
                txn.rollback().await?;
                if retry_candidate(&error) {
                    tracing::warn!(%error, "Deferring NIC firmware updates while artifact retention or the catalog is busy");
                    break;
                }
                return Err(error.into());
            }
            let result = try_start(
                &mut txn,
                &host,
                &self.config,
                &legacy_pairs,
                limit,
                updating,
            )
            .await;
            let did_start = match result {
                Ok(did_start) => did_start,
                Err(error) if retry_candidate(&error) => {
                    txn.rollback().await?;
                    tracing::warn!(machine_id = %id, %error, "Deferring NIC firmware update");
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if !did_start {
                txn.rollback().await?;
                continue;
            }
            txn.commit().await?;
            updating.insert(id);
            started += 1;
            self.instrumentation.emit(FirmwareUpdateProgress {
                target: FirmwareUpdateTarget::Nic,
                phase: FirmwareUpdatePhase::Started,
                machine_id: id,
                detail: String::new(),
            });
            // Keep visiting reserved windows after new capacity is exhausted:
            // their continuation adds no host, including after a limit decrease.
        }
        Ok(started)
    }
}

/// A busy host or an unreadable selected profile must not starve later hosts.
/// Connection failures and a replaced manager still abort the pass.
fn retry_candidate(error: &db::DatabaseError) -> bool {
    if error.is_lock_not_available() {
        return true;
    }
    let db::DatabaseError::Sqlx(error) = error else {
        return false;
    };
    if error.is_retryable_transaction_error()
        || matches!(
            error.source,
            sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_)
        )
    {
        return true;
    }
    let code = error
        .source
        .as_database_error()
        .and_then(|error| error.code());
    // PostgreSQL query_canceled includes expiry of the statement deadline.
    matches!(code.as_deref(), Some("57014"))
}

/// Recheck and start a candidate in the caller's update-manager transaction.
/// The caller holds the manager lease and exclusive artifact-retention lock;
/// this helper locks an allocation's Instance first, then host history and the
/// host row, and reloads its dependencies before reserving the operation.
///
/// # Arguments
/// * `txn` - Admission transaction holding the manager and artifact-retention locks.
/// * `observed` - Candidate revision that must still be current under the host lock.
/// * `config` - Effective firmware, host eligibility and DPU capacity settings.
/// * `legacy_pairs` - Part-number/PSID pairs still managed by legacy SuperNIC policy.
/// * `limit` - Effective site-wide maximum number of updating hosts.
/// * `updating` - Occupancy collected by the manager before the live reservation check.
async fn try_start(
    txn: &mut db::Transaction<'_>,
    observed: &HostMachine,
    config: &CarbideConfig,
    legacy_pairs: &[(String, String)],
    limit: i32,
    updating: &HashSet<HostMachineId>,
) -> db::DatabaseResult<bool> {
    let id = observed.id;
    let firmware = &config.firmware_global;
    // Release and configuration changes lock Instance before Machine. Keep that
    // order while deferring busy owners under the shared site retention lock.
    let purpose = match observed.state.value {
        ManagedHostState::Assigned {
            instance_state: InstanceState::CheckingNicFirmware { instance_id, .. },
        } => {
            if !db::instance::try_lock_by_id_for_update(txn.as_mut(), instance_id).await? {
                return Ok(false);
            }
            NicFirmwarePurpose::Allocation {
                instance_id,
                current_cards: None,
            }
        }
        _ => NicFirmwarePurpose::Baseline {
            continuation: NicFirmwareBaselineContinuation::InitialPreparation {
                skip_reboot_wait: true,
            },
        },
    };
    // Artifact readers share the site lock. Defer busy hosts instead of keeping
    // those readers waiting for this candidate's history or machine row.
    if !db::machine::try_lock_machine_state_history(txn.as_mut(), &id.into()).await?
        || !db::machine::try_lock_by_id_for_update(txn.as_mut(), &id.into()).await?
    {
        return Ok(false);
    }
    if let db::ConditionalWrite::NotApplied(_) =
        db::machine::prepare_nic_firmware_completion(txn, &id, observed.state.version, &purpose)
            .await?
    {
        return Ok(false);
    }
    let Some(host) = db::machine::find_one(&mut *txn, &id, Default::default()).await? else {
        return Ok(false);
    };
    let (mut preparation, first_write_pending, owner) = match &host.state.value {
        ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } => {
            // A power hold or credential request can arrive during DPU reprovision.
            // Recheck under the admission locks before freezing NIC work.
            let (baseline, first_write) = initial::checking_baseline(&mut *txn, id).await?;
            let can_yield =
                baseline.can_yield_combined_check(first_write, host.config.dpf.used_for_ingestion);
            if (first_write || can_yield)
                && !matches!(
                    initial::check_combined_hardware(
                        txn,
                        id,
                        can_yield,
                        config.power_manager_options.enabled,
                        config.dpf.enabled,
                    )
                    .await?,
                    initial::CombinedHardwareCheck::Eligible
                )
            {
                return Ok(false);
            }
            (preparation.clone(), first_write, None)
        }
        ManagedHostState::Assigned {
            instance_state:
                InstanceState::CheckingNicFirmware {
                    instance_id,
                    preparation,
                },
        } => {
            // Desired Off can be committed after lockdown preflight, before the
            // component backend changes physical power. Hold the policy through
            // admission, including when that power request is still committing.
            if config.power_manager_options.enabled
                && (!db::power_options::try_lock_for_read(&id, txn).await?
                    || db::power_options::get_by_ids(&[id], &mut *txn)
                        .await?
                        .iter()
                        .any(|options| {
                            options.desired_power_state == model::power_manager::PowerState::Off
                        }))
            {
                return Ok(false);
            }
            let Some(owner) = db::instance::find_by_id(&mut *txn, *instance_id).await? else {
                return Ok(false);
            };
            (preparation.clone(), false, Some(owner))
        }
        ManagedHostState::Ready => {
            // Power policy has its own row. Retain its current value through
            // reservation, just as the host lock protects allocation ownership.
            if config.power_manager_options.enabled
                && !db::power_options::try_lock_for_read(&id, txn).await?
            {
                return Ok(false);
            }
            let Some(snapshot) = db::managed_host::load_snapshot(
                txn,
                &id.into(),
                model::machine::LoadSnapshotOptions {
                    include_history: false,
                    // The locked eligibility check must see a committed allocation
                    // before its controller state advances beyond Ready.
                    include_instance_data: true,
                    host_health_config: config.host_health,
                },
            )
            .await?
            else {
                return Ok(false);
            };
            // Existing host or DPU maintenance takes precedence over a new NIC
            // reservation. The pending request can be checked again when idle.
            if snapshot.is_usable_as_instance(false).is_err()
                || host.reset_requested.is_some()
                || crate::nic_firmware::locked_idle_wait_reason(txn, &snapshot, config)
                    .await?
                    .is_some()
            {
                return Ok(false);
            }
            let Some(NicFirmwareIdleUpdate::Pending {
                preparation,
                scout: Some(scout),
            }) = db::nic_firmware::baseline::find(&mut *txn, id)
                .await?
                .and_then(|baseline| baseline.idle_update)
            else {
                return Ok(false);
            };
            // Capacity may have become available long after preflight. Only
            // reserve for a recent physical Scout that can execute this mode.
            if (firmware.nic_firmware_delivery_mode == FirmwareDeliveryMode::SiteCache
                && !scout.site_cache_supported)
                || !scout.is_recent(
                    db::machine::database_now(&mut *txn).await?,
                    config.machine_state_controller.scout_reporting_timeout,
                )
            {
                return Ok(false);
            }
            // A claimed Ready handler may have sent a DPU restart even after an
            // operator cleared the request. Fence all Ready handlers through reservation.
            if !try_lock_idle_object::<MachineStateControllerIO>(txn, &id).await? {
                return Ok(false);
            }
            (preparation, false, None)
        }
        _ => return Ok(false),
    };
    if host.force_delete_requires_admin_ack.is_some() {
        return Ok(false);
    }

    let qualify = |selected: &[initial::SelectedCard], targets: &[_]| {
        firmware.initial_nic_firmware_options(
            &host,
            selected.iter().map(|card| &card.resolution.entry.firmware),
            targets,
            legacy_pairs,
        )
    };
    let delivery = firmware.nic_firmware_delivery_mode;
    let check = match owner {
        Some(ref instance) => {
            initial::assess_allocation(
                txn,
                &host,
                &mut preparation,
                instance,
                delivery,
                config.machine_state_controller.scout_reporting_timeout,
                qualify,
            )
            .await?
        }
        None => {
            initial::assess(
                txn,
                &host,
                &mut preparation,
                delivery,
                config.machine_state_controller.scout_reporting_timeout,
                qualify,
            )
            .await?
        }
    };
    let initial::Check::Update { current, operation } = check else {
        return Ok(false);
    };
    if !db::nic_firmware::initial_capacity::has_slot(
        &mut *txn,
        id,
        limit,
        updating,
        config
            .dpu_config
            .dpu_nic_firmware_reprovision_update_enabled,
    )
    .await?
    {
        return Ok(false);
    }
    // Tenant images never replace the provider approvals used on release.
    if owner.is_none() && !reserve_baseline(txn, &host, &operation, current).await? {
        return Ok(false);
    }
    if first_write_pending {
        initial::finish_combined_admission(txn, id).await?;
    }
    db::machine::update_state(
        txn,
        &id,
        &ManagedHostState::NicFirmwareUpdating {
            operation: *operation,
        },
    )
    .await?;
    Ok(true)
}

/// Retain the provider's readiness obligations when admission starts an initial or idle update.
async fn reserve_baseline(
    txn: &mut db::Transaction<'_>,
    host: &HostMachine,
    operation: &NicFirmwareOperation,
    current: Vec<VerifiedNicFirmware>,
) -> db::DatabaseResult<bool> {
    db::nic_firmware::baseline::update(txn, host.id, |baseline| {
        let mut cards = match &baseline.initial_preparation {
            Some(InitialNicFirmwareStage::Discovery) => Vec::new(),
            Some(InitialNicFirmwareStage::Requalifying {
                cards: previous, ..
            }) => {
                // A changed profile can drop a previously flashed card from this
                // operation. Keep its physical identity for the final Ready check.
                previous.clone()
            }
            // Boot can return to Ready with a checked stage while a DPU is
            // reprovisioning. Once eligible again, retain its verified cards.
            Some(InitialNicFirmwareStage::Checked { cards })
                if matches!(host.state.value, ManagedHostState::Ready) =>
            {
                cards.clone()
            }
            None if matches!(host.state.value, ManagedHostState::Ready) => Vec::new(),
            _ => return false,
        };
        for target in &operation.targets {
            if !cards.contains(&target.selector) {
                cards.push(target.selector.clone());
            }
        }
        merge_verified_card_selectors(
            &mut cards,
            &current,
            host.status
                .mlx_device_observation
                .as_ref()
                .map_or(&[], |report| report.devices.as_slice()),
        );
        baseline.remember_current(current);
        baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
            cards,
            submitted: Vec::new(),
        });
        if matches!(
            baseline.idle_update,
            Some(NicFirmwareIdleUpdate::Pending { .. })
        ) {
            // Initial ingestion may follow a reset that superseded unreserved
            // idle work. Only a Ready reservation starts an idle maintenance slot.
            baseline.idle_update = matches!(host.state.value, ManagedHostState::Ready)
                .then_some(NicFirmwareIdleUpdate::Started);
        }
        true
    })
    .await
}
