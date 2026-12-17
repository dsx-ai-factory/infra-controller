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

use std::sync::Mutex;

use serde_json::{Value, json};

use crate::json::json_patch;

pub(crate) struct SupermicroState {
    kcs_interface: Mutex<Value>,
    sys_lockdown: Mutex<Value>,
}

impl Default for SupermicroState {
    fn default() -> Self {
        Self {
            kcs_interface: Mutex::new(json!({})),
            sys_lockdown: Mutex::new(json!({})),
        }
    }
}

impl SupermicroState {
    pub(super) fn reset_to_defaults(&self) {
        *self.kcs_interface.lock().expect("mutex poisoned") = json!({});
        *self.sys_lockdown.lock().expect("mutex poisoned") = json!({});
    }

    pub(crate) fn kcs_interface_overrides(&self) -> Value {
        self.kcs_interface.lock().expect("mutex poisoned").clone()
    }

    pub(crate) fn patch_kcs_interface(&self, patch: Value) {
        json_patch(
            &mut self.kcs_interface.lock().expect("mutex poisoned"),
            patch,
        );
    }

    pub(crate) fn sys_lockdown_overrides(&self) -> Value {
        self.sys_lockdown.lock().expect("mutex poisoned").clone()
    }

    pub(crate) fn patch_sys_lockdown(&self, patch: Value) {
        json_patch(
            &mut self.sys_lockdown.lock().expect("mutex poisoned"),
            patch,
        );
    }
}
