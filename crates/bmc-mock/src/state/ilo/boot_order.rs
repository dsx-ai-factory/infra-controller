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

use crate::BootOptionKind;

const BOOT_OPTION_SEPARATOR: &str = ".BootOption.";

#[derive(Default)]
pub(crate) struct BootOrder {
    entries: Mutex<Option<Vec<String>>>,
}

impl BootOrder {
    pub(crate) fn set(&self, entries: Option<Vec<String>>) {
        *self.entries.lock().expect("mutex poisoned") = entries;
    }

    pub(crate) fn overridden_entries(&self) -> Option<Vec<String>> {
        self.entries.lock().expect("mutex poisoned").clone()
    }

    pub(crate) fn entries<'a>(
        &self,
        configured_options: impl Iterator<Item = (BootOptionKind, &'a str)>,
    ) -> Vec<String> {
        self.overridden_entries().unwrap_or_else(|| {
            configured_options
                .map(|(kind, reference)| {
                    format!("{}{BOOT_OPTION_SEPARATOR}{reference}", device_prefix(kind))
                })
                .collect()
        })
    }

    /// An iLO override selects a configured option with the same device kind and reference.
    pub(crate) fn first_configured_device<'a>(
        &self,
        configured_options: impl Iterator<Item = (BootOptionKind, &'a str)> + Clone,
    ) -> Option<BootOptionKind> {
        let entries = self.entries.lock().expect("mutex poisoned");
        entries.as_ref()?.iter().find_map(|entry| {
            let (prefix, reference) = entry.split_once(BOOT_OPTION_SEPARATOR)?;
            configured_options
                .clone()
                .find_map(|(kind, boot_reference)| {
                    (prefix == device_prefix(kind) && reference == boot_reference).then_some(kind)
                })
        })
    }
}

fn device_prefix(kind: BootOptionKind) -> &'static str {
    match kind {
        BootOptionKind::Disk => "HD",
        BootOptionKind::Network => "NIC",
    }
}
