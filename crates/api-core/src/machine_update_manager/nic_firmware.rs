// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Start initial NIC updates that have finished their read-only preflight.

use std::collections::{HashMap, HashSet};

use carbide_machine_controller::config::FirmwareGlobal;
use carbide_uuid::machine::HostMachineId;
use db::db_read::DbReader;
use db::nic_firmware::initial;
use db::work_lock_manager::WorkLock;
use model::machine::nic_firmware::initial::{
    InitialNicFirmwareStage, merge_verified_card_selectors,
};
use model::machine::nic_firmware::{NicFirmwareBaselineContinuation, NicFirmwarePurpose};
use model::machine::{HostMachine, MachineState, ManagedHostState, ManagedHostStateSnapshot};
use model::machine_update_module::AutomaticFirmwareUpdateReference;

use super::metrics::{FirmwareUpdatePhase, FirmwareUpdateProgress, FirmwareUpdateTarget};
use super::{MachineUpdateManager, update_transaction};
use crate::CarbideResult;

#[cfg(test)]
mod tests;

/// Failed operations continue to occupy the host until the controller leaves the state.
pub(super) async fn in_progress(
    db: impl DbReader<'_>,
) -> db::DatabaseResult<HashSet<HostMachineId>> {
    Ok(db::machine::find_host_nic_firmware_operations(db)
        .await?
        .into_iter()
        .map(|(id, _)| id)
        .collect())
}

impl MachineUpdateManager {
    pub(super) async fn start_initial_nic_updates(
        &self,
        work_lock: &WorkLock,
        limit: i32,
        updating: &mut HashSet<HostMachineId>,
        snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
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
                candidates.push((preparation.requested_at, *id, snapshot));
            }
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
        for (_, id, snapshot) in candidates {
            // A pending reprovision already reserves this host's update slot.
            // Other candidates need free capacity before doing the locked check.
            let reserved = snapshot
                .host_snapshot
                .host_reprovision_requested
                .as_ref()
                .is_some_and(|request| request.started_at.is_none())
                || (count_dpu_reprovisions
                    && snapshot.dpu_snapshots.iter().any(|dpu| {
                        dpu.reprovision_requested.as_ref().is_some_and(|request| {
                            request.started_at.is_none()
                                && request
                                    .initiator
                                    .starts_with(AutomaticFirmwareUpdateReference::REF_NAME)
                        })
                    }));
            if updating.len() >= limit as usize && !reserved {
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
                &snapshot.host_snapshot,
                &self.config.firmware_global,
                &legacy_pairs,
                limit,
                updating,
                count_dpu_reprovisions,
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
            updating.insert(id);
            started += 1;
            self.instrumentation.emit(FirmwareUpdateProgress {
                target: FirmwareUpdateTarget::Nic,
                phase: FirmwareUpdatePhase::Started,
                machine_id: id,
                detail: String::new(),
            });
            if started >= limit as usize {
                break;
            }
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
/// this helper locks and reloads the host before reserving its operation.
async fn try_start(
    txn: &mut db::Transaction<'_>,
    observed: &HostMachine,
    firmware: &FirmwareGlobal,
    legacy_pairs: &[(String, String)],
    limit: i32,
    updating: &HashSet<HostMachineId>,
    count_dpu_reprovisions: bool,
) -> db::DatabaseResult<bool> {
    let id = observed.id;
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
    let ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    } = &host.state.value
    else {
        return Ok(false);
    };
    if host.force_delete_requires_admin_ack.is_some() {
        return Ok(false);
    }

    let mut preparation = preparation.clone();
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
    if !db::nic_firmware::initial_capacity::has_slot(
        &mut *txn,
        id,
        limit,
        updating,
        count_dpu_reprovisions,
    )
    .await?
    {
        return Ok(false);
    }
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
