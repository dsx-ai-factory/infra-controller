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

//! Configured BlueField device behavior.

use mac_address::MacAddress;
use mode::{Mode, ModeState};

pub(crate) mod bfb;
pub(crate) mod mode;

pub(crate) struct BluefieldState {
    mode: Option<ModeState>,
    base_mac: Option<MacAddress>,
}

impl BluefieldState {
    pub(crate) fn new_bf3(nic_mode: bool, base_mac: MacAddress) -> Self {
        Self {
            mode: Some(ModeState::new(if nic_mode { Mode::Nic } else { Mode::Dpu })),
            base_mac: Some(base_mac),
        }
    }

    pub(crate) fn new_bf4() -> Self {
        Self {
            mode: None,
            base_mac: None,
        }
    }

    pub(crate) fn mode(&self) -> Option<Mode> {
        self.mode.as_ref().map(ModeState::current)
    }

    pub(crate) fn base_mac(&self) -> Option<MacAddress> {
        self.base_mac
    }

    pub(crate) fn stage_mode(&self, requested: Mode) {
        if let Some(mode) = &self.mode {
            mode.stage(requested);
        }
    }

    pub(super) fn on_power_on(&self) {
        if let Some(mode) = &self.mode {
            mode.on_power_on();
        }
    }
}
