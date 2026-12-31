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

use std::time::SystemTime;

use async_trait::async_trait;
use nv_redfish::core::Bmc;
use nv_redfish::resource::{PowerState, ResetType};
/// The Redfish boot stages a [`BootProgress`] reports.
pub use nv_redfish::schema::computer_system::BootProgressTypes;

use crate::{DriverOutcome, FixedBiosSettings, OpCx, PlatformError};

/// What a system reports of its last boot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BootProgress {
    pub last_state: Option<BootProgressTypes>,
    pub last_state_time: Option<SystemTime>,
    pub oem_last_state: Option<String>,
}

/// Host and chassis power observations and mutations.
///
/// Every operation defaults to delegating to [`Self::standard`], so a driver
/// implements only the operations its platform deviates on.
#[async_trait]
pub trait Power<B: Bmc>: Send + Sync {
    /// The driver every operation this driver does not implement delegates to.
    ///
    /// Vendor and model drivers return the capability's standard driver and
    /// implement only their deviations. The standard driver implements every
    /// operation and returns `self`.
    fn standard(&self) -> &dyn Power<B>;

    /// The BIOS attributes this driver writes itself; the default is empty.
    fn reserved_bios_attributes(&self) -> FixedBiosSettings {
        FixedBiosSettings::default()
    }

    /// The power state; `None` when the platform cannot tell, such as a power
    /// shelf whose supplies disagree or do not report.
    async fn state(&self, cx: &OpCx<'_, B>) -> Result<Option<PowerState>, PlatformError> {
        self.standard().state(cx).await
    }

    /// What the system reports of its last boot; `None` when it reports none.
    /// A platform that reports a running OS through an OEM state reports
    /// [`BootProgressTypes::OsRunning`].
    async fn boot_progress(&self, cx: &OpCx<'_, B>) -> Result<Option<BootProgress>, PlatformError> {
        self.standard().boot_progress(cx).await
    }

    /// Whether `set` can perform [`ResetType::FullPowerCycle`] on this platform.
    async fn ac_power_cycle_supported(&self, cx: &OpCx<'_, B>) -> Result<bool, PlatformError> {
        self.standard().ac_power_cycle_supported(cx).await
    }

    /// Whether `set` can issue an IPMI restart, including a restart selected from live power state.
    fn may_use_ipmi_restart(&self, cx: &OpCx<'_, B>, reset_type: ResetType) -> bool {
        self.standard().may_use_ipmi_restart(cx, reset_type)
    }

    /// Requests `reset_type`.
    ///
    /// A platform that accepts [`ResetType::FullPowerCycle`] only on a
    /// powered-off host forces the host off and answers
    /// [`PlatformError::NotReady`] until it reports off; the caller asks
    /// again later rather than the call waiting for the host.
    async fn set(
        &self,
        cx: &OpCx<'_, B>,
        reset_type: ResetType,
    ) -> Result<DriverOutcome, PlatformError> {
        self.standard().set(cx, reset_type).await
    }

    async fn chassis_reset(
        &self,
        cx: &OpCx<'_, B>,
        chassis_id: &str,
        reset_type: ResetType,
    ) -> Result<DriverOutcome, PlatformError> {
        self.standard()
            .chassis_reset(cx, chassis_id, reset_type)
            .await
    }

    /// When the system last restarted at or after `since`, compared to the
    /// whole second, as the BMC reports it; `None` when it reports no restart
    /// since then. A platform reading a paged source reads only its first
    /// page, so `None` does not prove the system did not restart.
    /// [`PlatformError::Unsupported`] on a platform that reports no restarts.
    async fn restarted_since(
        &self,
        cx: &OpCx<'_, B>,
        since: SystemTime,
    ) -> Result<Option<SystemTime>, PlatformError> {
        self.standard().restarted_since(cx, since).await
    }
}
