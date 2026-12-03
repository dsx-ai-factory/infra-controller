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

//! Configured update modes and their platform-specific state.

use std::borrow::Cow;

use crate::state::bluefield::bfb::BfbUpdateState;

pub(crate) mod firmware;
pub(crate) mod snapshot;
pub(crate) mod tasks;

pub(crate) enum UpdateModeConfig {
    Generic,
    HostFirmware(HostFirmwareConfig),
    BlueField { bfb_install_target: &'static str },
}

pub(crate) struct HostFirmwareConfig {
    pub(crate) bmc_inventory_id: Cow<'static, str>,
    pub(crate) uefi_inventory_id: Option<Cow<'static, str>>,
}

pub(crate) enum UpdateMode {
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
