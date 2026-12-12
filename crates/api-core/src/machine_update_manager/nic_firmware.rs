// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Prepare idle requests and start NIC updates through one locked reservation.

use std::collections::{HashMap, HashSet};

use carbide_uuid::machine::HostMachineId;
use db::db_read::DbReader;
use db::nic_firmware::initial;
use db::work_lock_manager::WorkLock;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::{
    InitialNicFirmwareStage, merge_verified_card_selectors,
};
use model::machine::nic_firmware::{
    NicFirmwareBaselineContinuation, NicFirmwareOperation, NicFirmwarePurpose,
};
use model::machine::{HostMachine, MachineState, ManagedHostState, ManagedHostStateSnapshot};
use model::machine_update_module::AutomaticFirmwareUpdateReference;

use super::metrics::{FirmwareUpdatePhase, FirmwareUpdateProgress, FirmwareUpdateTarget};
use super::{MachineUpdateManager, update_transaction};
use crate::CarbideResult;
use crate::cfg::file::CarbideConfig;

mod cache;
mod idle;

pub(super) use cache::Warming;

// Inspect four positions of the rotating SiteCache queue each pass. The cache
// helper separately limits active tasks to two, independently of update slots.
const MAX_NIC_WARM_ATTEMPTS: usize = 4;

#[cfg(test)]
mod tests;

/// Count operations and reserved idle windows until the controller releases them,
/// including failed operations and the gap between DPU and NIC work.
///
/// # Arguments
/// * `db` - Reader shared across operation and idle-window queries.
pub(super) async fn in_progress<DB>(db: &mut DB) -> db::DatabaseResult<HashSet<HostMachineId>>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    let mut hosts: HashSet<_> = db::machine::find_host_nic_firmware_operations(&mut *db)
        .await?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    hosts.extend(db::nic_firmware::idle::in_progress(&mut *db).await?);
    Ok(hosts)
}

/// A read-only proposal remains eligible only while its locked Ready revision
/// and freshly assessed image selection still match at reservation.
pub(super) struct IdleCandidate {
    host: HostMachine,
    requested_at: chrono::DateTime<chrono::Utc>,
    operation: Box<NicFirmwareOperation>,
}

impl MachineUpdateManager {
    /// Warm idle artifacts without reserving hosts, then admit ready candidates
    /// through the shared locked path in request order.
    ///
    /// # Arguments
    /// * `work_lock` - Manager lease retained by every admission transaction.
    /// * `limit` - Effective site-wide maximum number of updating hosts.
    /// * `updating` - Occupied hosts, extended only after a committed admission.
    /// * `snapshots` - Initial-preparation candidates from this manager iteration.
    /// * `idle_candidates` - Read-only Ready proposals to warm and recheck before admission.
    pub(super) async fn start_nic_updates(
        &self,
        work_lock: &WorkLock,
        limit: i32,
        updating: &mut HashSet<HostMachineId>,
        snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
        mut idle_candidates: Vec<IdleCandidate>,
    ) -> CarbideResult<usize> {
        let mut candidates = Vec::new();
        for (id, snapshot) in snapshots {
            if let ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { preparation },
            } = &snapshot.managed_state
                && !preparation.targets.is_empty()
                && preparation
                    .targets
                    .iter()
                    .all(|target| target.lockdown.is_some())
            {
                candidates.push((
                    preparation.requested_at,
                    *id,
                    snapshot.host_snapshot.clone(),
                    None,
                ));
            }
        }
        idle_candidates
            .sort_unstable_by_key(|candidate| (candidate.requested_at, candidate.host.id));
        let warmed = self.warm_idle_candidates(&idle_candidates)?;
        for candidate in idle_candidates {
            if let cache::WarmStatus::Pending(diagnostic) = warmed[&candidate.host.id] {
                let mut txn = update_transaction(&self.database_connection, work_lock).await?;
                idle::record_deferral(
                    &mut txn,
                    &candidate.host,
                    candidate.requested_at,
                    diagnostic,
                )
                .await?;
                txn.commit().await?;
                continue;
            }
            candidates.push((
                candidate.requested_at,
                candidate.host.id,
                candidate.host,
                Some(candidate.operation),
            ));
        }
        if candidates.is_empty() {
            return Ok(0);
        }
        candidates.sort_unstable_by_key(|(requested_at, id, _, _)| (*requested_at, *id));
        let legacy_pairs = self.config.legacy_supernic_firmware_pairs();
        let count_dpu_reprovisions = self
            .config
            .dpu_config
            .dpu_nic_firmware_reprovision_update_enabled;

        let mut started = 0;
        for (requested_at, id, host, proposed) in candidates {
            // A pending reprovision already reserves this host's update slot.
            // Other candidates need free capacity before doing the locked check.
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
                if proposed.is_some() {
                    let mut txn = update_transaction(&self.database_connection, work_lock).await?;
                    idle::record_deferral(
                        &mut txn,
                        &host,
                        requested_at,
                        "waiting for machine update capacity",
                    )
                    .await?;
                    txn.commit().await?;
                }
                continue;
            }
            let mut txn = update_transaction(&self.database_connection, work_lock).await?;
            // Every candidate needs this site-wide lock. If it is busy, retry
            // the pass later instead of spending the same deadline on each host.
            if let Err(error) = db::nic_firmware_artifact::lock_retention_for_update(&mut txn).await
            {
                txn.rollback().await?;
                if retry_candidate(&error) {
                    tracing::warn!(%error, "Deferring initial NIC firmware updates while artifact retention is busy");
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
                proposed.as_deref(),
            )
            .await;
            let did_start = match result {
                Ok(did_start) => did_start,
                Err(error) if retry_candidate(&error) => {
                    txn.rollback().await?;
                    tracing::warn!(machine_id = %id, %error, "Deferring initial NIC firmware update");
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if !did_start {
                txn.rollback().await?;
                continue;
            }
            txn.commit().await?;
            self.forget_nic_warming(id);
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

/// Bound cache work and rotate the next pass past candidates that stayed pending.
/// Admission still considers every successfully warmed candidate oldest first.
///
/// # Arguments
/// * `count` - Number of current SiteCache candidates; zero produces no indices.
/// * `start` - In-memory cursor, wrapped to the current candidate count.
fn warming_indices(count: usize, start: usize) -> impl Iterator<Item = usize> {
    (0..count.min(MAX_NIC_WARM_ATTEMPTS)).map(move |offset| (start % count + offset) % count)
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
/// this helper locks and reloads the host before reserving its operation.
///
/// # Arguments
/// * `txn` - Admission transaction holding the manager and artifact-retention locks.
/// * `observed` - Candidate revision that must still be current under the host lock.
/// * `config` - Effective firmware, host eligibility and DPU capacity settings.
/// * `legacy_pairs` - Part-number/PSID pairs still managed by legacy SuperNIC policy.
/// * `limit` - Effective site-wide maximum number of updating hosts.
/// * `updating` - Occupancy collected by the manager before the live reservation check.
/// * `proposed` - Warmed idle proposal whose artifacts must match the locked reassessment.
async fn try_start(
    txn: &mut db::Transaction<'_>,
    observed: &HostMachine,
    config: &CarbideConfig,
    legacy_pairs: &[(String, String)],
    limit: i32,
    updating: &HashSet<HostMachineId>,
    proposed: Option<&NicFirmwareOperation>,
) -> db::DatabaseResult<bool> {
    let id = observed.id;
    let firmware = &config.firmware_global;
    // Artifact readers share the site lock. Defer busy hosts instead of keeping
    // those readers waiting for this candidate's history or machine row.
    if !db::machine::try_lock_machine_state_history(txn.as_mut(), &id.into()).await?
        || !db::machine::try_lock_by_id_for_update(txn.as_mut(), &id.into()).await?
    {
        return Ok(false);
    }
    let purpose = NicFirmwarePurpose::Baseline {
        continuation: NicFirmwareBaselineContinuation::InitialPreparation {
            skip_reboot_wait: true,
        },
    };
    if let db::ConditionalWrite::NotApplied(_) =
        db::machine::prepare_nic_firmware_completion(txn, &id, observed.state.version, &purpose)
            .await?
    {
        return Ok(false);
    }
    let Some(host) = db::machine::find_one(&mut *txn, &id, Default::default()).await? else {
        return Ok(false);
    };
    let mut preparation = match &host.state.value {
        ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } => preparation.clone(),
        ManagedHostState::Ready => {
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
            // DPU maintenance runs first and retains this pending NIC request
            // when it reserves the unassigned host.
            if snapshot.is_usable_as_instance(false).is_err()
                || host.reset_requested.is_some()
                || snapshot
                    .dpu_snapshots
                    .iter()
                    .any(|dpu| dpu.reprovision_requested.is_some())
                || host.host_reprovision_requested.is_some()
            {
                return Ok(false);
            }
            let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) =
                db::nic_firmware::baseline::find(&mut *txn, id)
                    .await?
                    .and_then(|baseline| baseline.idle_update)
            else {
                return Ok(false);
            };
            preparation
        }
        _ => return Ok(false),
    };
    if host.force_delete_requires_admin_ack.is_some() {
        return Ok(false);
    }

    let initial::Check::Update { current, operation } = initial::assess(
        txn,
        &host,
        &mut preparation,
        firmware.nic_firmware_delivery_mode,
        |selected, targets| {
            firmware.initial_nic_firmware_options(
                &host,
                selected.iter().map(|card| &card.resolution.entry.firmware),
                targets,
                legacy_pairs,
            )
        },
    )
    .await?
    else {
        return Ok(false);
    };
    if let Some(proposed) = proposed
        && !operation.targets.iter().all(|target| {
            proposed.targets.iter().any(|warmed| {
                warmed.resolution.entry.image == target.resolution.entry.image
                    && warmed.resolution.entry.device_config
                        == target.resolution.entry.device_config
            })
        })
    {
        return Ok(false);
    }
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
    let started_at = db::machine::database_now(txn.as_mut()).await?;
    let expected_stage = db::nic_firmware::baseline::update(txn, id, |baseline| {
        let mut cards = match &baseline.initial_preparation {
            Some(InitialNicFirmwareStage::Discovery) => Vec::new(),
            Some(InitialNicFirmwareStage::Requalifying {
                cards: previous, ..
            }) => {
                // A changed profile can drop a previously flashed card from this
                // operation. Keep its physical identity for the final Ready check.
                previous.clone()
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
        if let Some(NicFirmwareIdleUpdate::Pending {
            initiator,
            preparation,
        }) = &baseline.idle_update
        {
            baseline.idle_update = Some(NicFirmwareIdleUpdate::Started {
                initiator: initiator.clone(),
                requested_at: preparation.requested_at,
                started_at,
            });
        }
        true
    })
    .await?;
    if !expected_stage {
        return Ok(false);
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
