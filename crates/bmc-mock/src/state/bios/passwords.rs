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

//! The setup passwords on a simulated system.

use std::collections::BTreeMap;
use std::sync::Mutex;

pub(crate) type SavedPasswords = BTreeMap<String, String>;

#[derive(Default)]
pub(crate) struct SetupPasswords {
    entries: Mutex<SavedPasswords>,
}

impl SetupPasswords {
    /// An unset password matches an empty old password. An empty new password
    /// clears the named entry.
    pub(crate) fn change(&self, name: String, old: &str, new: String) -> bool {
        let mut entries = self.entries.lock().expect("BIOS password mutex poisoned");
        if entries.get(&name).map_or("", String::as_str) != old {
            return false;
        }
        if new.is_empty() {
            entries.remove(&name);
        } else {
            entries.insert(name, new);
        }
        true
    }

    pub(crate) fn has_password(&self) -> bool {
        self.entries
            .lock()
            .expect("BIOS password mutex poisoned")
            .values()
            .any(|password| !password.is_empty())
    }

    pub(crate) fn snapshot(&self) -> SavedPasswords {
        self.entries
            .lock()
            .expect("BIOS password mutex poisoned")
            .clone()
    }

    pub(crate) fn restore(&self, saved: SavedPasswords) {
        *self.entries.lock().expect("BIOS password mutex poisoned") = saved;
    }
}
