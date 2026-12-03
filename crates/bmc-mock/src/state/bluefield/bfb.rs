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

//! BlueField disk state and BFB install transitions.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::{ActionError, Callbacks, ResourceResetType};

pub(crate) struct BfbUpdateState {
    pub(crate) inventory_id: &'static str,
    /// Acquire after the update tasks lock when a transition touches both.
    pub(crate) os: Mutex<DpuOs>,
}

impl BfbUpdateState {
    pub(crate) fn new(inventory_id: &'static str) -> Self {
        Self {
            inventory_id,
            os: Mutex::default(),
        }
    }
}

pub(crate) async fn restart_for_install<C: Callbacks>(
    callbacks: Option<&C>,
    power_off: bool,
) -> Result<(), ActionError> {
    let callbacks = callbacks
        .ok_or_else(|| ActionError::Internal(eyre::eyre!("BMC has no DPU power control")))?;
    let (reset, alternate) = if power_off {
        (ResourceResetType::On, ResourceResetType::ForceRestart)
    } else {
        (ResourceResetType::ForceRestart, ResourceResetType::On)
    };
    let result = callbacks.computer_system_reset(reset).await;
    // The backend's power state may have changed since the observation.
    // A rejected reset has no effect, so try the alternate once.
    if matches!(&result, Err(ActionError::BadRequest(_))) {
        callbacks.computer_system_reset(alternate).await
    } else {
        result
    }
}

/// File name of the vanilla BFB that NICo installs to decommission a DPU.
const PRE_INGESTION_BFB: &str = "preingestion.bfb";

/// The OS image on a BlueField's disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DpuOsImage {
    /// A NICo-managed image that runs the DPU agent: `forge.bfb`, a DPF
    /// bundle, or the agent image a netboot installs.
    Managed,
    /// The vanilla pre-ingestion BFB that decommissioning installs. It runs no
    /// NICo agent.
    PreIngestion,
}

impl DpuOsImage {
    /// Classify a SimpleUpdate `ImageURI` by its file name. Any BFB other than
    /// the pre-ingestion image is a managed image.
    pub(crate) fn from_image_uri(image_uri: &str) -> Self {
        if image_uri.rsplit('/').next() == Some(PRE_INGESTION_BFB) {
            Self::PreIngestion
        } else {
            Self::Managed
        }
    }
}

/// What a BlueField BMC knows about the DPU's disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpuOsStatus {
    /// The installed image, or `None` for an empty disk.
    pub image: Option<DpuOsImage>,
    /// Number of times the installed image has changed. A new value means a
    /// new install; consumers compare it with the last value they saw.
    pub generation: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DpuBootProgress {
    Off,
    BootStarted(String),
    Running(String),
}

/// A BFB install that has not landed yet.
#[derive(Clone, Serialize, Deserialize)]
struct BfbInstall {
    task_id: String,
    image: DpuOsImage,
    /// The transfer finished and this install owns restart dispatch. Runtime
    /// admission still gates lifecycle publication until the backend accepts it.
    rebooting: bool,
    #[serde(skip)]
    recovering: bool,
    #[serde(skip)]
    restart_pending: Option<BfbRestartEvents>,
}

// Backend callbacks may publish lifecycle events before their response arrives.
// Buffer those observations until acceptance, or discard them on rejection.
#[derive(Clone, Default)]
struct BfbRestartEvents {
    power_on: bool,
    boot_completed: bool,
}

// Equality describes the portable snapshot. Runtime recovery and dispatch
// observations are omitted, like their serde representation.
impl PartialEq for BfbInstall {
    fn eq(&self, other: &Self) -> bool {
        self.task_id == other.task_id
            && self.image == other.image
            && self.rebooting == other.rebooting
    }
}

impl Eq for BfbInstall {}

/// The last boot stage the BMC observed, for `BootProgress`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BootRecord {
    last_state: String,
    time: String,
    /// The image generation this boot started from.
    generation: u64,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DpuOs {
    image: Option<DpuOsImage>,
    generation: u64,
    install: Option<BfbInstall>,
    boot: Option<BootRecord>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RestartInProgress;

impl DpuOs {
    pub(crate) fn status(&self) -> DpuOsStatus {
        DpuOsStatus {
            image: self.image,
            generation: self.generation,
        }
    }

    pub(crate) fn set_image(&mut self, image: Option<DpuOsImage>) {
        if self.image != image {
            self.image = image;
            self.generation += 1;
        }
    }

    pub(crate) fn install_task_id(&self) -> Option<&str> {
        self.install
            .as_ref()
            .map(|install| install.task_id.as_str())
    }

    pub(crate) fn restart_admission_pending(&self) -> bool {
        self.install
            .as_ref()
            .is_some_and(|install| install.restart_pending.is_some())
    }

    /// Fence a restored install from startup power-on until its recovery restart is admitted.
    pub(crate) fn prepare_install_recovery(&mut self) -> Option<String> {
        let install = self.install.as_mut()?;
        install.rebooting = false;
        install.recovering = true;
        install.restart_pending = None;
        Some(install.task_id.clone())
    }

    /// Queue an image and return the ID of any transfer it supersedes.
    pub(crate) fn queue_install(
        &mut self,
        task_id: String,
        image: DpuOsImage,
    ) -> Result<Option<String>, RestartInProgress> {
        if self
            .install
            .as_ref()
            .is_some_and(|install| install.rebooting || install.recovering)
        {
            return Err(RestartInProgress);
        }
        Ok(self
            .install
            .replace(BfbInstall {
                task_id,
                image,
                rebooting: false,
                recovering: false,
                restart_pending: None,
            })
            .map(|previous| previous.task_id))
    }

    /// Claim dispatch for this install and buffer lifecycle events until the callback replies.
    pub(crate) fn begin_restart(&mut self, task_id: &str) -> bool {
        let Some(install) = &mut self.install else {
            return false;
        };
        if install.task_id != task_id || install.rebooting {
            return false;
        }
        install.rebooting = true;
        install.restart_pending = Some(BfbRestartEvents::default());
        true
    }

    /// Replay buffered events after admission and return the ID if the install landed.
    pub(crate) fn admit_restart(&mut self, task_id: &str) -> Option<String> {
        let install = self.install.as_mut()?;
        if install.task_id != task_id || !install.rebooting {
            return None;
        }
        install.recovering = false;
        let events = install.restart_pending.take()?;
        if !events.power_on {
            return None;
        }
        let completed = self.commit_install()?;
        self.record_boot(if events.boot_completed {
            "OSRunning"
        } else {
            "OSBootStarted"
        });
        Some(completed)
    }

    pub(crate) fn fail_install(&mut self, task_id: &str) {
        if self.install_task_id() == Some(task_id) {
            self.install = None;
        }
    }

    /// Start a new boot and return the ID if an admitted install landed.
    pub(crate) fn on_power_on(&mut self) -> Option<String> {
        let admitted = match self.install.as_mut() {
            Some(install) if install.rebooting => {
                if let Some(events) = &mut install.restart_pending {
                    events.power_on = true;
                    events.boot_completed = false;
                    false
                } else {
                    !install.recovering
                }
            }
            _ => false,
        };
        let completed = if admitted {
            self.commit_install()
        } else {
            None
        };
        self.record_boot("OSBootStarted");
        completed
    }

    pub(crate) fn on_boot_completed(&mut self) {
        if let Some(events) = self
            .install
            .as_mut()
            .and_then(|install| install.restart_pending.as_mut())
            && events.power_on
        {
            events.boot_completed = true;
        }
        if self.image.is_some() {
            self.record_boot("OSRunning");
        }
    }

    /// The last boot state and its timestamp, when applicable.
    pub(crate) fn boot_progress(&self, powered_on: bool) -> Option<DpuBootProgress> {
        let boot = self.boot.as_ref()?;
        if !powered_on {
            return Some(DpuBootProgress::Off);
        }
        Some(
            if boot.last_state == "OSRunning" && boot.generation == self.generation {
                DpuBootProgress::Running(boot.time.clone())
            } else {
                DpuBootProgress::BootStarted(boot.time.clone())
            },
        )
    }

    pub(crate) fn validate_boot_record(&self) -> Result<(), &'static str> {
        if self.boot.as_ref().is_some_and(|boot| {
            !matches!(boot.last_state.as_str(), "OSBootStarted" | "OSRunning")
                || boot.generation > self.generation
        }) {
            return Err("invalid DPU boot record");
        }
        Ok(())
    }

    fn commit_install(&mut self) -> Option<String> {
        let install = self.install.take()?;
        self.image = Some(install.image);
        // An install is observable even when it replaced an image with the same kind.
        self.generation += 1;
        Some(install.task_id)
    }

    fn record_boot(&mut self, last_state: &str) {
        self.boot = Some(BootRecord {
            last_state: last_state.to_owned(),
            time: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            generation: self.generation,
        });
    }
}
