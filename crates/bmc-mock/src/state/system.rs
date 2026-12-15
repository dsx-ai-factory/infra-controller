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

//! Mutable state and snapshots of one computer system.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use super::bios::{BiosMode, BiosState};
use super::boot::{BootSnapshot, BootState};
use super::virtual_media::VirtualMediaState;
use crate::PowerState;

pub(crate) struct ComputerSystemState {
    power_state: Mutex<Option<PowerState>>,
    serial_console_ssh_port: Mutex<Option<u16>>,
    serial_console_ipmi_port: Mutex<Option<u16>>,
    pub(crate) virtual_media: Option<VirtualMediaState>,
    pub(crate) boot: BootState,
    secure_boot_enabled: AtomicBool,
    pub(crate) bios: BiosState,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedSystemState {
    bios_overrides: serde_json::Value,
    #[serde(flatten)]
    boot: BootSnapshot,
    secure_boot_enabled: bool,
}

impl PersistedSystemState {
    pub(crate) fn is_valid(&self) -> bool {
        self.bios_overrides.is_object()
    }
}

impl ComputerSystemState {
    pub(crate) fn new(
        bios_mode: BiosMode,
        ilo_boot_order: bool,
        virtual_media: Option<VirtualMediaState>,
    ) -> Self {
        Self {
            power_state: Mutex::new(None),
            serial_console_ssh_port: Mutex::new(None),
            serial_console_ipmi_port: Mutex::new(None),
            virtual_media,
            boot: BootState::new(ilo_boot_order),
            secure_boot_enabled: AtomicBool::new(false),
            bios: BiosState::new(bios_mode),
        }
    }

    pub(crate) fn power_state(&self) -> Option<PowerState> {
        *self.power_state.lock().expect("power state lock poisoned")
    }

    pub(crate) fn set_power_state(&self, power_state: PowerState) {
        *self.power_state.lock().expect("power state lock poisoned") = Some(power_state);
    }

    pub(crate) fn powered_on(&self) -> bool {
        self.power_state()
            .is_none_or(|power_state| power_state == PowerState::On)
    }

    pub(crate) fn serial_console_ssh_port(&self) -> Option<u16> {
        *self.serial_console_ssh_port.lock().expect("mutex poisoned")
    }

    pub(crate) fn set_serial_console_ssh_port(&self, port: Option<u16>) {
        *self.serial_console_ssh_port.lock().expect("mutex poisoned") = port;
    }

    pub(crate) fn serial_console_ipmi_port(&self) -> Option<u16> {
        *self
            .serial_console_ipmi_port
            .lock()
            .expect("mutex poisoned")
    }

    pub(crate) fn set_serial_console_ipmi_port(&self, port: Option<u16>) {
        *self
            .serial_console_ipmi_port
            .lock()
            .expect("mutex poisoned") = port;
    }

    pub(crate) fn secure_boot_enabled(&self) -> bool {
        self.secure_boot_enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn set_secure_boot_enabled(&self, enabled: bool) {
        self.secure_boot_enabled.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> PersistedSystemState {
        PersistedSystemState {
            bios_overrides: self.bios.saved_overrides(),
            boot: self.boot.snapshot(),
            secure_boot_enabled: self.secure_boot_enabled.load(Ordering::SeqCst),
        }
    }

    pub(crate) fn restore(&self, saved: &PersistedSystemState) {
        self.bios.restore_overrides(saved.bios_overrides.clone());
        self.boot.restore(&saved.boot);
        self.secure_boot_enabled
            .store(saved.secure_boot_enabled, Ordering::SeqCst);
    }
}
