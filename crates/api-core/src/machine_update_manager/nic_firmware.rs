// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Check pending NIC preparation against the shared host update budget.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use async_trait::async_trait;
use carbide_uuid::machine::HostMachineId;
use db::nic_firmware::preparation::{PreparationCheck, UpdateSlot};
use db::work_lock_manager::WorkLock;
use model::machine::ManagedHostStateSnapshot;
use sqlx::PgConnection;

use super::machine_update_module::{MachineUpdateModule, UpdatePass};
use super::metrics::FirmwareUpdateProgress;
use crate::CarbideResult;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct NicFirmwareUpdate {
    pub(super) firmware: carbide_machine_controller::config::FirmwareGlobal,
    pub(super) legacy_pairs: Vec<(String, String)>,
}

/// Wakes the existing manager after a discovered host enters preparation or an
/// update releases its slot. Periodic passes recover a missed notification.
pub(crate) struct NicFirmwareWakeup(pub(crate) std::sync::Arc<tokio::sync::Notify>);
impl
    state_controller::state_change_emitter::StateChangeHook<
        HostMachineId,
        model::machine::ManagedHostState,
    > for NicFirmwareWakeup
{
    fn on_state_changed(
        &self,
        event: &state_controller::state_change_emitter::StateChangeEvent<
            '_,
            HostMachineId,
            model::machine::ManagedHostState,
        >,
    ) {
        use model::machine::ManagedHostState;
        if (matches!(
            event.new_state,
            ManagedHostState::CheckingNicFirmware { .. }
        ) && !matches!(
            event.previous_state,
            Some(ManagedHostState::CheckingNicFirmware { .. })
        )) || (matches!(
            event.previous_state,
            Some(ManagedHostState::NicFirmwareUpdating { .. })
        ) && !matches!(
            event.new_state,
            ManagedHostState::NicFirmwareUpdating { .. }
        )) {
            self.0.notify_one();
        }
    }
}

pub(super) type StateEmitter = state_controller::state_change_emitter::StateChangeEmitter<
    HostMachineId,
    model::machine::ManagedHostState,
>;

#[async_trait]
impl MachineUpdateModule for NicFirmwareUpdate {
    async fn run_update_pass(&self, pass: UpdatePass<'_>) -> CarbideResult<HashSet<HostMachineId>> {
        let UpdatePass {
            pool,
            work_lock,
            capacity: available_updates,
            updating: updating_host_machines,
            has_active_updates,
            snapshots,
            shutdown,
            wake,
            emitter,
            instrumentation,
        } = pass;
        let mut pending: Vec<_> = snapshots
            .iter()
            .filter_map(|(id, snapshot)| {
                let model::machine::ManagedHostState::CheckingNicFirmware { preparation } =
                    &snapshot.managed_state
                else {
                    return None;
                };
                Some((
                    preparation.requested_at,
                    *id,
                    snapshot.host_snapshot.state.version,
                    preparation,
                ))
            })
            .collect();
        if pending.is_empty() {
            return Ok(HashSet::new());
        }
        pending.sort_by_key(|(requested_at, id, _, _)| (*requested_at, *id));
        // A manual reprovision also reserves the host for NIC work. Keep this
        // additional accounting local to NICs so unrelated updaters keep their policy.
        let mut reserved = updating_host_machines.clone();
        if self.firmware.nic_firmware_updates_enabled || has_active_updates {
            let read = db::nic_firmware::preparation::reprovision_hosts(pool);
            let Some(requested) = shutdown
                .run_until_cancelled(super::before_wake_deadline(wake, read))
                .await
                .flatten()
            else {
                return Ok(HashSet::new());
            };
            reserved.extend(
                requested?
                    .into_iter()
                    .map(|reservation| reservation.host_id),
            );
        }
        let available_updates =
            available_updates - (reserved.len() - updating_host_machines.len()) as i32;
        let mut started = HashSet::new();
        // Unstarted reprovision on a Checking host can execute only after Ready.
        // Its reservation belongs to this host and can cover the NIC work first.
        // Keep a separate limit on physical starts if reservations exceed the cap.
        let deferred: HashSet<_> = pending
            .iter()
            .filter(|(_, id, _, _)| {
                let snapshot = &snapshots[id];
                reserved.contains(id)
                    && snapshot
                        .host_snapshot
                        .host_reprovision_requested
                        .as_ref()
                        .is_none_or(|r| r.started_at.is_none())
                    && snapshot.dpu_snapshots.iter().all(|dpu| {
                        dpu.reprovision_requested
                            .as_ref()
                            .is_none_or(|r| r.started_at.is_none())
                    })
            })
            .map(|(_, id, _, _)| *id)
            .collect();
        let mut counted: HashSet<_> = reserved.difference(&deferred).copied().collect();
        let mut remaining = available_updates;
        let mut physical_slots = remaining + deferred.len() as i32;
        // Manual requests can exceed the site limit. Let no-update hosts resume
        // their reprovisions before lending any reservation to a NIC update.
        let overbooked = remaining < 0 && physical_slots > 0;
        let mut nic_using_slot = has_active_updates;
        let mut pending: VecDeque<_> = pending.into_iter().map(|host| (host, false)).collect();
        while let Some((candidate, recheck)) = pending.pop_front() {
            let (_, id, version, preparation) = candidate;
            if shutdown.is_cancelled()
                || wake.is_some_and(|(_, deadline)| tokio::time::Instant::now() >= deadline)
            {
                break;
            }
            let already_reserved = reserved.contains(&id);
            let slot = if nic_using_slot && physical_slots <= 0 {
                // This host's queued reprovision can run when checking ends. A NIC
                // already occupies that capacity, even if the selection just changed.
                UpdateSlot::FullWithActiveNic
            } else if overbooked && !recheck {
                if deferred.contains(&id) {
                    UpdateSlot::CheckReprovision
                } else {
                    UpdateSlot::Full
                }
            } else if physical_slots > 0 && (already_reserved || remaining > 0) {
                UpdateSlot::Available {
                    counted: &counted,
                    uses_reprovision: already_reserved && physical_slots > remaining,
                    remaining: if already_reserved {
                        physical_slots
                    } else {
                        remaining.min(physical_slots)
                    },
                }
            } else {
                UpdateSlot::Full
            };
            let check = async {
                let mut txn = super::update_transaction(pool, work_lock).await?;
                let policy = db::nic_firmware::preparation::PreparationPolicy {
                    enabled: self.firmware.nic_firmware_updates_enabled,
                    platforms: &self.firmware.nic_firmware_platforms,
                    legacy_pairs: &self.legacy_pairs,
                    delivery: self.firmware.nic_firmware_delivery_mode,
                };
                let result = db::nic_firmware::preparation::check(
                    &mut txn,
                    id,
                    version,
                    preparation.clone(),
                    slot,
                    &policy,
                )
                .await;
                Ok::<_, crate::CarbideError>((txn, result))
            };
            let Some(prepared) = shutdown
                .run_until_cancelled(super::before_wake_deadline(wake, check))
                .await
                .flatten()
                .transpose()?
            else {
                break;
            };
            // Once the database check returns, finish its transaction even if the wake expires.
            let txn = prepared.0;
            let result = prepared.1;
            let result = match result {
                Ok(started) => started,
                Err(error) if candidate_error(&error) => {
                    // The failure belongs to this candidate. Keep its place
                    // and check the next host under a freshly fenced transaction.
                    txn.rollback().await?;
                    tracing::warn!(host_id = %id, %error, "NIC firmware check failed for this host and will retry");
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            txn.commit().await?;
            let next = match result {
                PreparationCheck::RequiresSlot => {
                    pending.push_back((candidate, true));
                    continue;
                }
                PreparationCheck::ReleasedReprovision(next) => {
                    counted.insert(id);
                    physical_slots -= 1;
                    if !already_reserved {
                        remaining -= 1;
                    }
                    *next
                }
                PreparationCheck::Changed(next) => *next,
                PreparationCheck::Unchanged => continue,
            };
            if let Some(emitter) = emitter {
                emitter.emit(state_controller::state_change_emitter::StateChangeEvent {
                    object_id: &id,
                    previous_state: Some(&snapshots[&id].managed_state),
                    new_state: &next,
                    timestamp: chrono::Utc::now(),
                });
            }
            if matches!(
                next,
                model::machine::ManagedHostState::NicFirmwareUpdating { .. }
            ) {
                instrumentation.emit(FirmwareUpdateProgress {
                    target: super::metrics::FirmwareUpdateTarget::Nic,
                    phase: super::metrics::FirmwareUpdatePhase::Started,
                    machine_id: id,
                    detail: String::new(),
                });
                started.insert(id);
                counted.insert(id);
                nic_using_slot = true;
                physical_slots -= 1;
                if !already_reserved {
                    remaining -= 1;
                }
            }
        }
        Ok(started)
    }

    async fn get_updates_in_progress(
        &self,
        txn: &mut PgConnection,
    ) -> CarbideResult<HashSet<HostMachineId>> {
        // Every `NicFirmwareUpdating` phase occupies a slot, including Failed.
        // A read-only preparation state never consumes a slot.
        Ok(db::machine::find_host_nic_firmware_operations(txn)
            .await?
            .into_iter()
            .map(|(host_id, _)| host_id)
            .collect())
    }

    async fn start_updates(
        &self,
        pool: &sqlx::Pool<sqlx::Postgres>,
        work_lock: &WorkLock,
        available_updates: i32,
        updating_host_machines: &HashSet<HostMachineId>,
        snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
    ) -> CarbideResult<HashSet<HostMachineId>> {
        self.run_update_pass(UpdatePass {
            pool,
            work_lock,
            capacity: available_updates,
            updating: updating_host_machines,
            has_active_updates: snapshots.values().any(|snapshot| {
                matches!(
                    snapshot.managed_state,
                    model::machine::ManagedHostState::NicFirmwareUpdating { .. }
                )
            }),
            snapshots,
            shutdown: &tokio_util::sync::CancellationToken::new(),
            wake: None,
            instrumentation: &carbide_instrument::Instrumentation::noop(),
            emitter: None,
        })
        .await
    }

    async fn clear_completed_updates(
        &self,
        _txn: &mut PgConnection,
    ) -> CarbideResult<Vec<FirmwareUpdateProgress>> {
        Ok(Vec::new())
    }

    async fn update_metrics(
        &self,
        _pool: &sqlx::Pool<sqlx::Postgres>,
        _snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
    ) -> CarbideResult<()> {
        Ok(())
    }
}

/// PostgreSQL can cancel or roll back one host's fenced transaction under
/// contention. Pool, connection, and ownership failures still abort the pass.
fn candidate_error(error: &db::DatabaseError) -> bool {
    let db::DatabaseError::Sqlx(error) = error else {
        return matches!(
            error,
            db::DatabaseError::InvalidConfiguration(_)
                | db::DatabaseError::FailedPrecondition(_)
                | db::DatabaseError::ConcurrentModificationError(_, _)
        );
    };
    if matches!(
        error.source,
        sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_)
    ) {
        return true;
    }
    let code = error.source.as_database_error().and_then(|db| db.code());
    matches!(code.as_deref(), Some("55P03" | "57014" | "40P01" | "40001"))
}

impl fmt::Display for NicFirmwareUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NicFirmwareUpdate")
    }
}
