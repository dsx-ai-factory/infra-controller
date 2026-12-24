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

//! Live firmware and BlueField update state.
//!
//! Firmware uploads complete after a configurable delay. Task completion and
//! staging hold the tasks lock followed by the firmware lock. A host power-on
//! activates completed uploads. A BMC reset activates only BMC firmware.
//! Pending targets stay in order until their versions activate.
//!
//! The short-lived task timers run detached. The simulator can stop without
//! waiting for them, and a failed timer remains visible as a running task.
//!
//! After its transfer delay, a BFB install requests a DPU restart. Power-on
//! commits the disk and task together. Recovery restores the captured install
//! and delays its completion until the backend admits the recovery restart.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use firmware::FirmwareState;
use snapshot::PersistedDpuUpdate;
use tasks::{BmcTaskState, FirmwareComponent, FirmwareTask, TaskState, UpdateTasks};

use crate::Callbacks;
use crate::state::bluefield::bfb::{
    BfbUpdateState, DpuBootProgress, DpuOsImage, DpuOsStatus, restart_for_install,
};

pub(crate) mod firmware;
pub(crate) mod snapshot;
pub(crate) mod tasks;

#[cfg(test)]
mod tests;

pub(crate) enum UpdateModeConfig {
    Generic,
    HostFirmware(HostFirmwareConfig),
    BlueField { bfb_install_target: &'static str },
}

pub(crate) struct HostFirmwareConfig {
    pub(crate) bmc_inventory_id: Cow<'static, str>,
    pub(crate) uefi_inventory_id: Option<Cow<'static, str>>,
}

enum UpdateMode {
    Generic,
    HostFirmware(HostFirmwareConfig),
    BlueField(BfbUpdateState),
}

impl From<UpdateModeConfig> for UpdateMode {
    fn from(config: UpdateModeConfig) -> Self {
        match config {
            UpdateModeConfig::Generic => Self::Generic,
            UpdateModeConfig::HostFirmware(host) => Self::HostFirmware(host),
            UpdateModeConfig::BlueField { bfb_install_target } => {
                Self::BlueField(BfbUpdateState::new(bfb_install_target))
            }
        }
    }
}

/// Why a BFB install was not accepted.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BfbInstallRefused {
    /// This BMC manages no DPU OS.
    NoDpuOs,
    /// An earlier install is restarting the DPU and has not landed yet.
    RestartInProgress,
}

/// Read-only access to a BlueField's [`DpuOsStatus`] that does not keep the
/// BMC alive, so an embedder can observe the disk without a lifetime cycle.
#[derive(Clone, Debug)]
pub struct DpuOsStatusSource {
    update_service: Weak<UpdateServiceState>,
}

impl DpuOsStatusSource {
    /// The current status, or `None` once the BMC is dropped or when it
    /// manages no DPU OS.
    pub fn status(&self) -> Option<DpuOsStatus> {
        self.update_service.upgrade()?.dpu_os_status()
    }
}

/// Live firmware, task, and BlueField update state for a BMC.
pub struct UpdateServiceState {
    firmware: RwLock<FirmwareState>,
    tasks: RwLock<UpdateTasks>,
    task_completion_delay: Duration,
    task_completion_jitter: Duration,
    mode: UpdateMode,
}

impl UpdateServiceState {
    pub(crate) fn new(
        firmware: FirmwareState,
        mode: UpdateModeConfig,
        task_completion_delay: Duration,
        task_completion_jitter: Duration,
    ) -> Self {
        Self {
            firmware: RwLock::new(firmware),
            tasks: RwLock::default(),
            task_completion_delay,
            task_completion_jitter,
            mode: mode.into(),
        }
    }

    /// The BMC and optional UEFI inventory IDs for a profile with host firmware simulation.
    pub fn host_firmware_inventory_ids(&self) -> Option<(&str, Option<&str>)> {
        let UpdateMode::HostFirmware(host) = &self.mode else {
            return None;
        };
        Some((&host.bmc_inventory_id, host.uefi_inventory_id.as_deref()))
    }

    fn bluefield(&self) -> Option<&BfbUpdateState> {
        let UpdateMode::BlueField(bluefield) = &self.mode else {
            return None;
        };
        Some(bluefield)
    }

    pub(crate) fn is_bfb_install_target(&self, inventory_id: &str) -> bool {
        self.bluefield()
            .is_some_and(|bluefield| bluefield.inventory_id == inventory_id)
    }

    /// The active version of a firmware inventory item, if it has a version.
    pub fn firmware_version(&self, id: &str) -> Option<String> {
        self.firmware
            .read()
            .unwrap()
            .active_version(id)
            .map(str::to_owned)
    }

    /// Queue a version when it differs from the active one. Withdrawing the
    /// target also drops any staged upload so it cannot activate on power-on.
    pub fn retarget_pending_upgrade(&self, component_id: &str, desired: Option<&str>) {
        self.firmware
            .write()
            .unwrap()
            .retarget(component_id, desired);
    }

    /// Set the versions, by inventory ID, that the next landed BFB install activates.
    pub fn set_bfb_firmware(&self, versions: BTreeMap<String, String>) {
        self.firmware.write().unwrap().set_bfb(versions);
    }

    /// Which host firmware component an inventory id names on this platform.
    fn component_kind(&self, component_id: &str) -> FirmwareComponent {
        let Some((bmc, uefi)) = self.host_firmware_inventory_ids() else {
            return FirmwareComponent::Other;
        };
        if bmc == component_id {
            FirmwareComponent::Bmc
        } else if uefi == Some(component_id) {
            FirmwareComponent::Uefi
        } else {
            FirmwareComponent::Other
        }
    }

    pub(crate) fn find_task(&self, id: &str) -> Option<FirmwareTask> {
        self.tasks.read().unwrap().find(id).cloned()
    }

    pub(crate) fn task_ids(&self) -> Vec<String> {
        let mut ids = self
            .tasks
            .read()
            .unwrap()
            .iter()
            .map(|task| task.id.clone())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids
    }

    pub(crate) fn task_states(&self) -> HashMap<String, BmcTaskState> {
        self.tasks
            .read()
            .unwrap()
            .iter()
            .map(|task| (task.id.clone(), task.state.observed()))
            .collect()
    }

    /// Create a task in `Running` state for `component_id`.
    ///
    /// The task transitions to `Completed` after `task_completion_delay + jitter`
    /// via a background tokio task.  The task state and the staged firmware entry
    /// are written in the **same** critical section (single `tasks` write-lock
    /// acquisition) to eliminate the race window where `BmcEvent::PowerOn` fires
    /// between "task marked Completed" and "version inserted into staged_firmware".
    ///
    /// The `JoinHandle` is intentionally dropped (fire-and-forget); see the
    /// module-level doc comment for the rationale.
    pub(crate) fn record_upload(
        self: &Arc<Self>,
        component_id: &str,
        target_version: String,
    ) -> FirmwareTask {
        let task = {
            let mut tasks = self.tasks.write().unwrap();
            let task = FirmwareTask {
                id: tasks.allocate_id(),
                component_id: component_id.to_owned(),
                target_version,
                state: TaskState::Running,
                component: self.component_kind(component_id),
                simple_update_body: None,
            };
            tasks.live.insert(task.id.clone(), task.clone());
            task
        };

        if task.target_version.is_empty() {
            tracing::debug!(
                component_id,
                "firmware upload accepted but pending_upgrades queue was empty; \
                 no version will be staged — carbide will see no inventory change after PowerOn"
            );
        }

        let state = Arc::clone(self);
        let delay = self.completion_delay();
        let task_id = task.id.clone();
        // JoinHandle dropped intentionally — see module doc for rationale.
        drop(tokio::spawn(async move {
            tokio::time::sleep(delay).await;

            let mut tasks = state.tasks.write().unwrap();
            if let Some(task) = tasks.live.get_mut(&task_id) {
                state.firmware.write().unwrap().complete_upload(task);
            }
        }));

        task
    }

    /// The configured completion delay plus true random jitter, which
    /// desynchronises resets across many simulated hosts.
    fn completion_delay(&self) -> Duration {
        let jitter_ms = self.task_completion_jitter.as_millis();
        let jitter_offset = if jitter_ms == 0 {
            0u64
        } else {
            rand::random::<u64>() % jitter_ms as u64
        };
        self.task_completion_delay + Duration::from_millis(jitter_offset)
    }

    pub(crate) fn peek_pending(&self) -> Option<(String, String)> {
        self.firmware.read().unwrap().peek_pending()
    }

    pub(crate) fn explicit_target_version(&self, component_id: &str) -> Option<String> {
        let configured = self.component_kind(component_id) != FirmwareComponent::Other;
        self.firmware
            .read()
            .unwrap()
            .explicit_target_version(component_id, configured)
    }

    /// Complete and stage firmware uploads immediately for HTTP-level tests.
    #[cfg(test)]
    pub fn complete_all_tasks_for_test(&self) {
        let mut tasks = self.tasks.write().unwrap();
        self.firmware
            .write()
            .unwrap()
            .complete_all_for_test(&mut tasks);
    }

    /// Apply staged firmware versions to the active inventory.
    /// Only fires for components that have completed tasks (the gate that prevents
    /// initial-boot power-on from applying staged versions prematurely).
    ///
    /// Host power-on applies all staged components. A BMC-only reset uses
    /// `apply_staged_bmc_firmware` so it cannot activate UEFI firmware.
    ///
    /// Completed tasks move to the bounded history after their firmware is
    /// applied, so the live map does not grow without bound in long-running
    /// load tests and a late poll still reads the task.
    /// Successfully applied components are also removed from `pending_upgrades`
    /// so a subsequent peek returns the next entry in the ordered map.
    pub(crate) fn apply_staged_firmware(&self) {
        self.apply_staged_component(None);
    }

    /// Activate only completed host BMC firmware on a BMC reset.
    pub(crate) fn apply_staged_bmc_firmware(&self) {
        self.apply_staged_component(Some(FirmwareComponent::Bmc));
    }

    /// Apply the staged versions of completed tasks, all of them or only those
    /// for one component kind.
    fn apply_staged_component(&self, component: Option<FirmwareComponent>) {
        let mut tasks = self.tasks.write().unwrap();
        self.firmware
            .write()
            .unwrap()
            .activate_completed(&mut tasks, component);
    }
}

impl UpdateServiceState {
    pub(crate) fn persisted_dpu_update(&self) -> Option<PersistedDpuUpdate> {
        let bluefield = self.bluefield()?;
        let tasks = self.tasks.read().unwrap();
        let firmware = self.firmware.read().unwrap().active_versions();
        Some(PersistedDpuUpdate::capture(&tasks, bluefield, firmware))
    }

    /// Check whether this instance can restore a structurally validated snapshot.
    pub(crate) fn validate_dpu_update_restore(
        &self,
        saved: &PersistedDpuUpdate,
    ) -> Result<(), &'static str> {
        if self.bluefield().is_none() {
            return Err("DPU update snapshot does not match the BMC profile");
        }
        if saved.has_pending_install() && tokio::runtime::Handle::try_current().is_err() {
            return Err("DPU install recovery requires a Tokio runtime");
        }
        Ok(())
    }

    /// Restore before serving requests. Pending installs keep their IDs and are
    /// fenced from startup PowerOn until their own recovery restart is admitted.
    pub(crate) fn restore_dpu_update<C: Callbacks>(
        self: &Arc<Self>,
        saved: &PersistedDpuUpdate,
        callbacks: Option<Arc<C>>,
        power_off: impl FnOnce() -> bool + Send + 'static,
    ) {
        let bluefield = self.bluefield().expect("validated DPU profile");
        self.firmware
            .write()
            .unwrap()
            .restore_active_versions(&saved.firmware);
        let pending = saved.restore(&mut self.tasks.write().unwrap(), bluefield);
        if let Some(id) = pending {
            self.schedule_bfb_restart(id, callbacks, power_off);
        }
    }

    /// The BlueField disk image and its generation, or `None` for a BMC that
    /// manages no DPU OS.
    pub fn dpu_os_status(&self) -> Option<DpuOsStatus> {
        Some(self.bluefield()?.os.lock().unwrap().status())
    }

    /// Whether a DPU restart callback is waiting for backend admission.
    /// After publishing PowerOn, embedders must hold subsequent boot actions
    /// while this is true, then read the committed disk before choosing an OS.
    /// Returns false when this BMC manages no DPU OS.
    pub fn dpu_restart_admission_pending(&self) -> bool {
        self.bluefield()
            .is_some_and(|bluefield| bluefield.os.lock().unwrap().restart_admission_pending())
    }

    /// A weak, read-only source of [`DpuOsStatus`] for this BMC.
    pub fn dpu_os_status_source(self: &Arc<Self>) -> DpuOsStatusSource {
        DpuOsStatusSource {
            update_service: Arc::downgrade(self),
        }
    }

    /// Record an image that was installed without a BFB task, such as the
    /// agent image a netboot writes, or the disk contents an embedder restores
    /// at startup. Advances the generation only when the image changes.
    /// Returns the resulting status, or `None` for a BMC with no DPU OS.
    pub fn record_dpu_os_image(&self, image: Option<DpuOsImage>) -> Option<DpuOsStatus> {
        let mut os = self.bluefield()?.os.lock().unwrap();
        os.set_image(image);
        Some(os.status())
    }

    /// The BlueField boot observation for the current power state.
    pub(crate) fn dpu_boot_progress(&self, powered_on: bool) -> Option<DpuBootProgress> {
        self.bluefield()?
            .os
            .lock()
            .unwrap()
            .boot_progress(powered_on)
    }

    /// Accept a BFB install and return its task. An install still in transfer
    /// is superseded and its task fails. Once an install has begun restarting
    /// the DPU it owns the DPU until it lands or fails, and a new install is
    /// refused, as a BMC refuses an update while one is in progress. After the
    /// transfer delay the BMC restarts the DPU through `callbacks`; the image
    /// lands on the next power-on (see `on_dpu_power_on`).
    pub(crate) fn start_bfb_install<C: Callbacks>(
        self: &Arc<Self>,
        image: DpuOsImage,
        simple_update_body: Option<String>,
        callbacks: Option<Arc<C>>,
        power_off: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<FirmwareTask, BfbInstallRefused> {
        let bluefield = self.bluefield().ok_or(BfbInstallRefused::NoDpuOs)?;
        let task = {
            let mut tasks = self.tasks.write().unwrap();
            let mut os = bluefield.os.lock().unwrap();
            let task_id = tasks.allocate_id();
            let superseded = os
                .queue_install(task_id.clone(), image)
                .map_err(|_| BfbInstallRefused::RestartInProgress)?;
            if let Some(id) = superseded
                && let Some(task) = tasks.live.get_mut(&id)
            {
                task.state = TaskState::Exception("Superseded by a newer BFB install.".to_string());
                tasks.retire(&id);
            }
            let task = FirmwareTask {
                id: task_id,
                component_id: bluefield.inventory_id.to_owned(),
                target_version: String::new(),
                state: TaskState::Running,
                component: FirmwareComponent::DpuOs,
                simple_update_body,
            };
            tasks.live.insert(task.id.clone(), task.clone());
            task
        };

        self.schedule_bfb_restart(task.id.clone(), callbacks, power_off);
        Ok(task)
    }

    fn schedule_bfb_restart<C: Callbacks>(
        self: &Arc<Self>,
        task_id: String,
        callbacks: Option<Arc<C>>,
        power_off: impl FnOnce() -> bool + Send + 'static,
    ) {
        let state = Arc::downgrade(self);
        let delay = self.completion_delay();
        drop(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            // A replaced BMC must not dispatch its old delayed restart.
            let Some(state) = state.upgrade() else {
                return;
            };
            if !state.begin_bfb_reboot(&task_id) {
                return;
            }
            match restart_for_install(callbacks.as_deref(), power_off()).await {
                Ok(()) => state.admit_bfb_restart(&task_id),
                Err(error) => {
                    state.fail_bfb_install(&task_id, &format!("DPU restart failed: {error}"))
                }
            }
        }));
    }

    /// Claim restart dispatch for `task_id`. New installs are refused until
    /// it lands or fails, but lifecycle events cannot apply the image before
    /// the callback accepts the restart. A superseded task cannot claim it.
    fn begin_bfb_reboot(&self, task_id: &str) -> bool {
        self.bluefield()
            .is_some_and(|bluefield| bluefield.os.lock().unwrap().begin_restart(task_id))
    }

    fn admit_bfb_restart(&self, task_id: &str) {
        let Some(bluefield) = self.bluefield() else {
            return;
        };
        let mut tasks = self.tasks.write().unwrap();
        let mut os = bluefield.os.lock().unwrap();
        if let Some(completed) = os.admit_restart(task_id) {
            self.complete_bfb_task(&mut tasks, &completed);
        }
    }

    // The tasks and disk locks are held until the image, firmware and task all commit.
    fn complete_bfb_task(&self, tasks: &mut UpdateTasks, task_id: &str) {
        self.firmware.write().unwrap().activate_bfb();
        if let Some(task) = tasks.live.get_mut(task_id) {
            task.state = TaskState::Completed;
            tasks.retire(task_id);
        }
    }

    fn fail_bfb_install(&self, task_id: &str, message: &str) {
        let Some(bluefield) = self.bluefield() else {
            return;
        };
        let mut tasks = self.tasks.write().unwrap();
        let mut os = bluefield.os.lock().unwrap();
        os.fail_install(task_id);
        if let Some(task) = tasks.live.get_mut(task_id)
            && task.state == TaskState::Running
        {
            task.state = TaskState::Exception(message.to_string());
            tasks.retire(task_id);
        }
    }

    /// The DPU powered on. An install whose restart was issued lands now: the
    /// image and firmware change, the generation advances and its task completes. Every
    /// power-on starts a new boot, so `BootProgress` leaves `OSRunning`.
    pub(crate) fn on_dpu_power_on(&self) {
        let Some(bluefield) = self.bluefield() else {
            return;
        };
        let mut tasks = self.tasks.write().unwrap();
        let mut os = bluefield.os.lock().unwrap();
        if let Some(completed) = os.on_power_on() {
            self.complete_bfb_task(&mut tasks, &completed);
        }
    }

    /// The DPU finished booting. With an image on disk, its OS is now running.
    pub(crate) fn on_dpu_boot_completed(&self) {
        let Some(bluefield) = self.bluefield() else {
            return;
        };
        bluefield.os.lock().unwrap().on_boot_completed();
    }
}
