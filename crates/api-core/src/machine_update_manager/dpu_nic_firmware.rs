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
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use carbide_machine_controller::dpf::{DpfOperations, validate_reprovision_compatibility};
use carbide_uuid::machine::{DpuMachineId, HostMachineId};
use db::dpu_machine_update;
use db::work_lock_manager::WorkLock;
use model::dpu_machine_update::{DpuMachineUpdate, OutdatedDpfDpu};
use model::machine::{ManagedHostStateSnapshot, dpf_based_dpu_provisioning_possible};
use sqlx::PgConnection;
use tokio::time::{Instant, timeout_at};

use super::dpu_nic_firmware_metrics::DpuNicFirmwareUpdateMetrics;
use super::machine_update_module::MachineUpdateModule;
use super::metrics::{
    FirmwareUpdateFailed, FirmwareUpdateFailureCause, FirmwareUpdatePhase, FirmwareUpdateProgress,
    FirmwareUpdateTarget,
};
use crate::cfg::file::CarbideConfig;
use crate::{CarbideResult, DatabaseError};

// Bound compatibility work across the whole admission pass, rather than
// spending a complete Ready-check budget on every unavailable candidate.
const DPF_ADMISSION_TIMEOUT: Duration = Duration::from_secs(30);

/// DpuNicFirmwareUpdate is a module used [MachineUpdateManager](crate::machine_update_manager::MachineUpdateManager)
/// to ensure that DPU NIC firmware matches the expected version of the carbide release.
///
/// Config used from [CarbideConfig](crate::cfg::CarbideConfig)
/// * `dpu_config.dpu_nic_firmware_update_versions` lists the accepted DPU NIC firmware versions.
///
/// Note that if the version does not match in either direction, the DPU will be updated.
pub(crate) struct DpuNicFirmwareUpdate {
    pub(crate) instrumentation: carbide_instrument::Instrumentation,
    pub(crate) metrics: Option<DpuNicFirmwareUpdateMetrics>,
    pub(crate) config: Arc<CarbideConfig>,
    /// DPF handle for discovering outdated DPUs and checking reprovision compatibility.
    /// `None` when DPF is disabled in config; then DPF discovery is not called.
    pub(crate) dpf: Option<Arc<dyn DpfOperations>>,
    /// Wrong-version outcomes already counted, keyed by DPU and the version it
    /// landed on: the condition persists across manager passes (the update
    /// marker stays until an operator intervenes or a new update runs), and a
    /// counter must record the outcome once, not once per poll. An entry
    /// clears when the DPU's markers clear, so a later attempt that lands
    /// wrong again is a new outcome. In-memory: a restart re-reports at most
    /// once per stuck DPU.
    pub(crate) reported_wrong_versions: std::sync::Mutex<HashSet<(DpuMachineId, String)>>,
}

#[async_trait]
impl MachineUpdateModule for DpuNicFirmwareUpdate {
    async fn get_updates_in_progress(
        &self,
        txn: &mut PgConnection,
    ) -> CarbideResult<HashSet<HostMachineId>> {
        if !self
            .config
            .dpu_config
            .dpu_nic_firmware_reprovision_update_enabled
        {
            return Ok(HashSet::new());
        }
        let current_updating_machines =
            dpu_machine_update::get_reprovisioning_machines(txn).await?;

        Ok(current_updating_machines
            .iter()
            .map(|mu| mu.host_machine_id)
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
        if available_updates <= 0
            || !self
                .config
                .dpu_config
                .dpu_nic_firmware_reprovision_update_enabled
        {
            return Ok(HashSet::new());
        }
        // A host can have several outdated DPUs but uses one update slot.
        let mut host_machine_updates: HashMap<HostMachineId, Vec<DpuMachineUpdate>> =
            HashMap::new();

        for machine_update in self.check_for_updates(snapshots).await {
            host_machine_updates
                .entry(machine_update.host_machine_id)
                .or_default()
                .push(machine_update);
        }

        let mut updates_started = HashSet::default();
        let mut compatibility_deadline = None;

        for (host_machine_id, machine_updates) in host_machine_updates {
            if updates_started.len() >= available_updates as usize {
                break;
            }
            if updating_host_machines.contains(&host_machine_id) {
                continue;
            }

            if let Some(snapshot) = snapshots.get(&host_machine_id)
                && snapshot.host_snapshot.config.dpf.used_for_ingestion
                && dpf_based_dpu_provisioning_possible(snapshot, self.config.dpf.enabled, true)
            {
                let Some(dpf) = self.dpf.as_deref() else {
                    tracing::warn!(%host_machine_id, "Deferring DPF update: SDK is unavailable");
                    continue;
                };
                // DPF checks share a deadline; expiry leaves classic candidates eligible.
                let deadline = *compatibility_deadline
                    .get_or_insert_with(|| Instant::now() + DPF_ADMISSION_TIMEOUT);
                if Instant::now() >= deadline {
                    continue;
                }
                let requested_dpus = machine_updates
                    .iter()
                    .map(|update| update.dpu_machine_id)
                    .collect::<Vec<_>>();
                match timeout_at(
                    deadline,
                    validate_reprovision_compatibility(
                        snapshot,
                        &requested_dpus,
                        pool,
                        &self.config.rack_profiles,
                        dpf,
                    ),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::warn!(%host_machine_id, %error, "Deferring DPF update");
                        continue;
                    }
                    Err(_) => {
                        tracing::warn!(%host_machine_id, "DPF admission compatibility deadline reached");
                        continue;
                    }
                }
            }

            let mut dpu_update_string = String::new();
            for dpu in &machine_updates {
                write!(
                    dpu_update_string,
                    "{} ({}) ",
                    dpu.dpu_machine_id, dpu.firmware_version
                )
                .expect("writing to a String cannot fail");
            }

            let mut txn = super::update_transaction(pool, work_lock).await?;
            // A manual DPU window can acquire its NIC reservation while we
            // check compatibility. Count each host once, including our starts.
            let reserved =
                super::newly_reserved_idle_hosts(&mut txn, updating_host_machines).await?;
            if reserved.union(&updates_started).count() >= available_updates as usize {
                break;
            }
            if reserved.contains(&host_machine_id) {
                continue;
            }
            match dpu_machine_update::trigger_reprovisioning_for_managed_host(
                &mut txn,
                &machine_updates,
            )
            .await
            {
                Ok(true) => {}
                Ok(false) => continue,
                Err(reprovisioning_err) => match reprovisioning_err {
                    DatabaseError::NotFoundError { id, .. } => {
                        self.instrumentation.emit(FirmwareUpdateFailed {
                            target: FirmwareUpdateTarget::DpuNic,
                            cause: FirmwareUpdateFailureCause::NoUpdateMatch,
                            machine_id: host_machine_id.into(),
                            unmatched_dpu_machine_id: id,
                            firmware_version: String::new(),
                        });
                        continue;
                    }
                    _ => {
                        return Err(reprovisioning_err.into());
                    }
                },
            }

            txn.commit().await?;

            // Count only committed admissions. A DPU that left Ready or gained
            // another request after the snapshot has not started this update.
            self.instrumentation.emit(FirmwareUpdateProgress {
                target: FirmwareUpdateTarget::DpuNic,
                phase: FirmwareUpdatePhase::Started,
                machine_id: host_machine_id,
                detail: dpu_update_string,
            });
            updates_started.insert(host_machine_id);
        }

        Ok(updates_started)
    }

    async fn clear_completed_updates(
        &self,
        txn: &mut PgConnection,
    ) -> CarbideResult<Vec<FirmwareUpdateProgress>> {
        let completed_hosts = dpu_machine_update::get_updated_machines(txn).await?;
        tracing::debug!(
            updated_machine_count = completed_hosts
                .iter()
                .map(|host| host.dpus.len())
                .sum::<usize>(),
            "found updated machines",
        );
        for host in completed_hosts {
            // DPF selects firmware by the deployment's expected BFB. Classic hosts
            // keep the existing policy that any accepted NIC version can clear the marker.
            let (accepted, wrong): (Vec<_>, Vec<_>) = host.dpus.iter().partition(|dpu| {
                dpu.dpf_managed
                    || self
                        .config
                        .dpu_config
                        .dpu_nic_firmware_update_versions
                        .contains(&dpu.firmware_version)
            });
            for dpu in wrong {
                if self
                    .reported_wrong_versions
                    .lock()
                    .is_ok_and(|mut reported| {
                        reported.insert((dpu.dpu_machine_id, dpu.firmware_version.clone()))
                    })
                {
                    self.instrumentation.emit(FirmwareUpdateFailed {
                        target: FirmwareUpdateTarget::DpuNic,
                        cause: FirmwareUpdateFailureCause::WrongVersionAfterUpdate,
                        machine_id: host.host_machine_id.into(),
                        unmatched_dpu_machine_id: String::new(),
                        firmware_version: dpu.firmware_version.clone(),
                    });
                }
            }
            if accepted.is_empty() {
                continue;
            }
            match host.try_remove_marker(txn).await {
                Ok(true) => {
                    if let Ok(mut reported) = self.reported_wrong_versions.lock() {
                        reported.retain(|(id, _)| {
                            !accepted.iter().any(|dpu| dpu.dpu_machine_id == *id)
                        });
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(machine_id = %host.host_machine_id, %error, "Failed to remove machine update markers")
                }
            }
        }
        Ok(Vec::new())
    }

    async fn update_metrics(
        &self,
        pool: &sqlx::Pool<sqlx::Postgres>,
        snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
    ) -> CarbideResult<()> {
        if !self
            .config
            .dpu_config
            .dpu_nic_firmware_reprovision_update_enabled
        {
            return Ok(());
        }
        let dpf_outdated = self.fetch_dpf_outdated().await;
        match DpuMachineUpdate::find_available_outdated_dpus(
            None,
            &self.config.dpu_config.dpu_nic_firmware_update_versions,
            snapshots,
            &dpf_outdated,
        ) {
            Ok(outdated_dpus) => {
                if let Some(metrics) = &self.metrics {
                    metrics
                        .pending_firmware_updates
                        .store(outdated_dpus.len() as u64, Ordering::Relaxed);
                }
            }
            Err(e) => tracing::warn!(error=%e, "Error geting outdated dpus for metrics"),
        }

        let outdated_dpus = DpuMachineUpdate::find_unavailable_outdated_dpus(
            &self.config.dpu_config.dpu_nic_firmware_update_versions,
            snapshots,
        )?;
        if let Some(metrics) = &self.metrics {
            metrics
                .unavailable_dpu_updates
                .store(outdated_dpus.len() as u64, Ordering::Relaxed);
        }

        match dpu_machine_update::get_fw_updates_running_count(pool).await {
            Ok(count) => {
                if let Some(metrics) = &self.metrics {
                    metrics
                        .running_dpu_updates
                        .store(count as u64, Ordering::Relaxed);
                }
            }
            Err(e) => tracing::warn!(
                error = %e,
                "Error getting running upgrade count for metrics",
            ),
        }

        Ok(())
    }
}

impl DpuNicFirmwareUpdate {
    pub(crate) fn new(
        config: Arc<CarbideConfig>,
        meter: opentelemetry::metrics::Meter,
        dpf: Option<Arc<dyn DpfOperations>>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        let metrics = config
            .dpu_config
            .dpu_nic_firmware_reprovision_update_enabled
            .then(|| {
                let mut metrics = DpuNicFirmwareUpdateMetrics::new();
                metrics.register_callbacks(&meter);
                metrics
            });
        DpuNicFirmwareUpdate {
            instrumentation,
            reported_wrong_versions: std::sync::Mutex::new(HashSet::new()),
            metrics,
            config,
            dpf,
        }
    }

    pub(crate) async fn check_for_updates(
        &self,
        snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
    ) -> Vec<DpuMachineUpdate> {
        let dpf_outdated = self.fetch_dpf_outdated().await;
        // `start_updates` applies capacity after checking compatibility so a
        // blocked host does not keep another candidate out of this pass.
        match DpuMachineUpdate::find_available_outdated_dpus(
            None,
            &self.config.dpu_config.dpu_nic_firmware_update_versions,
            snapshots,
            &dpf_outdated,
        ) {
            Ok(machine_updates) => machine_updates,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "Failed to find machines needing updates",
                );
                vec![]
            }
        }
    }

    /// Best-effort fetch of DPF-managed outdated DPUs. Returns an empty vec
    /// when DPF is disabled or the query fails — callers should treat the
    /// result as "what we know right now" rather than authoritative.
    async fn fetch_dpf_outdated(&self) -> Vec<OutdatedDpfDpu> {
        let Some(dpf) = self.dpf.as_ref() else {
            return vec![];
        };
        match dpf.find_outdated_dpus_dpf().await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "Failed to fetch DPF outdated DPUs");
                vec![]
            }
        }
    }
}

impl fmt::Display for DpuNicFirmwareUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DpuNicFirmwareUpdate")
    }
}
