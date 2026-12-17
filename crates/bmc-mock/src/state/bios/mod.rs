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

//! Simulated BIOS behavior.

use std::mem;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::json::json_patch;
use crate::state::idrac::bios as idrac_bios;

pub(crate) mod passwords;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BiosMode {
    DellOem,
    Generic,
}

pub(crate) struct BiosState {
    mode: BiosMode,
    settings: Mutex<BiosSettings>,
    passwords: passwords::SetupPasswords,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BiosSettings {
    pub(super) bios_overrides: Value,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    tpm_clear_pending: bool,
}

impl Default for BiosSettings {
    fn default() -> Self {
        Self {
            bios_overrides: json!({}),
            tpm_clear_pending: false,
        }
    }
}

impl BiosState {
    pub(crate) fn new(mode: BiosMode) -> Self {
        Self {
            mode,
            settings: Mutex::default(),
            passwords: passwords::SetupPasswords::default(),
        }
    }

    pub(crate) fn mode(&self) -> BiosMode {
        self.mode
    }

    pub(crate) fn passwords(&self) -> &passwords::SetupPasswords {
        &self.passwords
    }

    pub(crate) fn patch_settings(&self, mut patch: Value) {
        let mut settings = self.settings.lock().expect("mutex poisoned");
        if self.mode == BiosMode::DellOem
            && let Some(attributes) = patch.get_mut("Attributes").and_then(Value::as_object_mut)
            && let Some(clear) = idrac_bios::stage_tpm_clear(attributes)
        {
            settings.tpm_clear_pending = clear;
        }
        json_patch(&mut settings.bios_overrides, patch);
    }

    pub(crate) fn pending_attributes(&self) -> Value {
        if self
            .settings
            .lock()
            .expect("mutex poisoned")
            .tpm_clear_pending
        {
            idrac_bios::pending_tpm_clear_attributes()
        } else {
            json!({})
        }
    }

    pub(crate) fn apply_pending_tpm_clear(&self) -> bool {
        let mut settings = self.settings.lock().expect("mutex poisoned");
        if self.mode != BiosMode::DellOem || !mem::take(&mut settings.tpm_clear_pending) {
            return false;
        }
        idrac_bios::apply_tpm_clear(&mut settings.bios_overrides);
        true
    }

    pub(crate) fn cancel_pending_tpm_clear(&self) {
        self.settings
            .lock()
            .expect("mutex poisoned")
            .tpm_clear_pending = false;
    }

    pub(crate) fn attribute_overrides(&self) -> Value {
        self.settings
            .lock()
            .expect("mutex poisoned")
            .bios_overrides
            .clone()
    }

    pub(super) fn snapshot(&self) -> BiosSettings {
        self.settings.lock().expect("mutex poisoned").clone()
    }

    pub(super) fn restore(&self, saved: BiosSettings) {
        *self.settings.lock().expect("mutex poisoned") = saved;
    }

    /// Reset the BIOS attributes while keeping the setup passwords.
    pub(crate) fn reset_settings(&self) {
        self.restore(BiosSettings::default());
    }
}
