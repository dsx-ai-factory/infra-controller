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

//! Boot source overrides that can expire when the system finishes booting.

use nv_redfish::schema::computer_system::BootSourceOverrideEnabled;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BootSourceOverride {
    pub(crate) mode: Option<String>,
    #[serde(rename = "enabled")]
    pub(crate) duration: Option<BootSourceOverrideEnabled>,
    pub(crate) target: Option<String>,
}

impl BootSourceOverride {
    pub(crate) fn on_boot_completed(&mut self) {
        if self.duration == Some(BootSourceOverrideEnabled::Once) {
            self.duration = Some(BootSourceOverrideEnabled::Disabled);
        }
    }

    pub(super) fn selected_device(&self) -> Option<crate::BootOptionKind> {
        if !matches!(
            self.duration,
            Some(BootSourceOverrideEnabled::Once | BootSourceOverrideEnabled::Continuous)
        ) || self.mode.as_deref() != Some("UEFI")
        {
            return None;
        }
        match self.target.as_deref()? {
            "Hdd" => Some(crate::BootOptionKind::Disk),
            "UefiHttp" | "Pxe" => Some(crate::BootOptionKind::Network),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn restores_boot_override_snapshots_with_string_values() {
        for (saved_duration, expected_duration) in [
            ("Disabled", BootSourceOverrideEnabled::Disabled),
            ("Once", BootSourceOverrideEnabled::Once),
            ("Continuous", BootSourceOverrideEnabled::Continuous),
        ] {
            let saved = json!({"mode": "UEFI", "enabled": saved_duration, "target": "Pxe"});
            let settings: BootSourceOverride = serde_json::from_value(saved.clone()).unwrap();
            assert_eq!(
                settings.duration,
                Some(expected_duration),
                "{saved_duration}"
            );
            assert_eq!(serde_json::to_value(settings).unwrap(), saved);
        }
    }
}
