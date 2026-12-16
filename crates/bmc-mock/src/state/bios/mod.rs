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

use std::sync::Mutex;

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
    overrides: Mutex<Value>,
    passwords: passwords::SetupPasswords,
}

impl BiosState {
    pub(crate) fn new(mode: BiosMode) -> Self {
        Self {
            mode,
            overrides: Mutex::new(json!({})),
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
        if self.mode == BiosMode::DellOem
            && let Some(attributes) = patch.get_mut("Attributes").and_then(Value::as_object_mut)
        {
            idrac_bios::apply_attribute_effects(attributes);
        }
        json_patch(&mut self.overrides.lock().expect("mutex poisoned"), patch);
    }

    pub(crate) fn saved_overrides(&self) -> Value {
        self.overrides.lock().expect("mutex poisoned").clone()
    }

    pub(crate) fn restore_overrides(&self, overrides: Value) {
        *self.overrides.lock().expect("mutex poisoned") = overrides;
    }

    /// Reset the BIOS attributes while keeping the setup passwords.
    pub(crate) fn reset_settings(&self) {
        self.restore_overrides(json!({}));
    }
}
