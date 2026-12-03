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

//! Configured iDRAC behavior.

use std::sync::Mutex;

use serde_json::{Value, json};

use crate::json::json_patch;

pub(crate) mod bios;
pub(crate) mod jobs;

pub(crate) struct IdracState {
    pub(crate) jobs: jobs::Jobs,
    attributes: Mutex<Value>,
}

impl Default for IdracState {
    fn default() -> Self {
        Self {
            jobs: jobs::Jobs::default(),
            attributes: Mutex::new(json!({})),
        }
    }
}

impl IdracState {
    pub(super) fn reset_attributes(&self) {
        *self.attributes.lock().expect("mutex poisoned") = json!({});
    }

    pub(crate) fn patch_attributes(&self, patch: Value) {
        json_patch(&mut self.attributes.lock().expect("mutex poisoned"), patch);
    }

    pub(crate) fn attribute_overrides(&self) -> Value {
        self.attributes.lock().expect("mutex poisoned").clone()
    }
}
