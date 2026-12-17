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

//! Simulated boot behavior.

use std::collections::HashMap;
use std::sync::Mutex;

use nv_redfish::schema::computer_system::BootSourceOverrideEnabled;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::BootOptionKind;
use crate::json::json_patch;
use crate::state::ilo::boot_order::BootOrder as IloBootOrder;

pub(crate) mod source_override;

use source_override::BootSourceOverride;

/// Partial changes from a caller. An explicit null clears the corresponding field.
#[derive(Default)]
pub(crate) struct BootSourcePatch {
    pub(crate) mode: Option<Option<String>>,
    pub(crate) duration: Option<Option<BootSourceOverrideEnabled>>,
    pub(crate) target: Option<Option<String>>,
}

pub(crate) struct BootState {
    order: Mutex<Option<Vec<String>>>,
    ilo_order: Option<IloBootOrder>,
    options: Mutex<HashMap<String, Value>>,
    source: Mutex<BootSourceOverride>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BootSnapshot {
    boot_order: Option<Vec<String>>,
    hpe_boot_order: Option<Vec<String>>,
    boot_options: HashMap<String, Value>,
    boot_source: BootSourceOverride,
}

impl BootState {
    pub(crate) fn new(ilo_settings: bool) -> Self {
        Self {
            order: Mutex::default(),
            ilo_order: ilo_settings.then(IloBootOrder::default),
            options: Mutex::default(),
            source: Mutex::default(),
        }
    }

    pub(crate) fn order(&self) -> Option<Vec<String>> {
        self.order.lock().unwrap().clone()
    }

    pub(crate) fn set_order(&self, order: Vec<String>) {
        *self.order.lock().unwrap() = Some(order);
    }

    pub(crate) fn ilo_order(&self) -> Option<&IloBootOrder> {
        self.ilo_order.as_ref()
    }

    pub(crate) fn option_overrides(&self, id: &str) -> Option<Value> {
        self.options
            .lock()
            .expect("mutex poisoned")
            .get(id)
            .cloned()
    }

    pub(crate) fn patch_option(&self, id: &str, patch: Value) {
        let mut options = self.options.lock().expect("mutex poisoned");
        let overrides = options.entry(id.to_owned()).or_insert_with(|| json!({}));
        json_patch(overrides, patch);
    }

    pub(crate) fn source_override(&self) -> BootSourceOverride {
        self.source.lock().unwrap().clone()
    }

    pub(crate) fn patch_source(&self, patch: BootSourcePatch) {
        if patch.mode.is_none() && patch.duration.is_none() && patch.target.is_none() {
            return;
        }
        let mut source = self.source.lock().unwrap();
        if let Some(mode) = patch.mode {
            source.mode = mode;
        }
        if let Some(duration) = patch.duration {
            source.duration = duration;
        }
        if let Some(target) = patch.target {
            source.target = target;
        }
    }

    pub(crate) fn on_boot_completed(&self) {
        self.source.lock().unwrap().on_boot_completed();
    }

    /// Prefer the first configured iLO entry, then the first standard override,
    /// then the first configured option.
    pub(crate) fn persistent_selection<'a>(
        &self,
        mut options: impl Iterator<Item = (BootOptionKind, &'a str)> + Clone,
    ) -> Option<BootOptionKind> {
        let order = self.order.lock().unwrap();
        self.ilo_order()
            .and_then(|ilo| ilo.first_configured_device(options.clone()))
            .or_else(|| {
                let first = order.as_ref()?.first()?;
                options
                    .clone()
                    .find_map(|(kind, reference)| (reference == first).then_some(kind))
            })
            .or_else(|| options.next().map(|(kind, _)| kind))
    }

    pub(crate) fn current_selection<'a>(
        &self,
        options: impl Iterator<Item = (BootOptionKind, &'a str)> + Clone,
    ) -> Option<BootOptionKind> {
        let source = self.source.lock().unwrap();
        source
            .selected_device()
            .filter(|kind| options.clone().any(|(available, _)| available == *kind))
            .or_else(|| self.persistent_selection(options))
    }

    pub(crate) fn snapshot(&self) -> BootSnapshot {
        // Release each lock before acquiring the next. Boot resolution may
        // hold the source and order locks together.
        let boot_order = self.order();
        let hpe_boot_order = self.ilo_order().and_then(IloBootOrder::overridden_entries);
        let boot_options = self.options.lock().expect("mutex poisoned").clone();
        let boot_source = self.source_override();
        BootSnapshot {
            boot_order,
            hpe_boot_order,
            boot_options,
            boot_source,
        }
    }

    pub(crate) fn restore(&self, saved: &BootSnapshot) {
        *self.order.lock().unwrap() = saved.boot_order.clone();
        if let Some(order) = self.ilo_order() {
            order.set(saved.hpe_boot_order.clone());
        }
        *self.options.lock().expect("mutex poisoned") = saved.boot_options.clone();
        *self.source.lock().unwrap() = saved.boot_source.clone();
    }
}
