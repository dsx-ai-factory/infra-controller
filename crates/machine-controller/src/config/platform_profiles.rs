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

//! Site-configured BIOS and BMC manager attribute profiles.

use std::collections::{BTreeMap, HashMap};

use bmc_platform::PlatformIdentity;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Which of a system model's configured profiles a site applies.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlatformProfileType {
    #[default]
    Performance,
    PowerEfficiency,
}

/// One system model's attribute values, by profile type.
type ModelProfiles = HashMap<PlatformProfileType, BTreeMap<String, Value>>;

/// Attribute values a site configures by BMC vendor, system model and profile
/// type. Vendor keys are stored lowercase and match the vendor a BMC's service
/// root names in any case; a model key is the system model with spaces
/// replaced by underscores.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(transparent)]
pub struct PlatformProfiles(pub(crate) HashMap<String, HashMap<String, ModelProfiles>>);

/// Lowercases vendor keys, rejecting two that differ only by case.
impl<'de> Deserialize<'de> for PlatformProfiles {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let configured =
            HashMap::<String, HashMap<String, ModelProfiles>>::deserialize(deserializer)?;
        let mut spellings = HashMap::with_capacity(configured.len());
        let mut profiles = HashMap::with_capacity(configured.len());
        for (vendor, models) in configured {
            let key = vendor.to_ascii_lowercase();
            if let Some(other) = spellings.insert(key.clone(), vendor.clone()) {
                return Err(D::Error::custom(format!(
                    "profile vendor keys `{other}` and `{vendor}` differ only by case"
                )));
            }
            profiles.insert(key, models);
        }
        Ok(Self(profiles))
    }
}

impl PlatformProfiles {
    /// The attributes configured for the BMC with `identity` under
    /// `profile_type`, or none when no profile names its vendor and model.
    pub fn attributes(
        &self,
        identity: &PlatformIdentity,
        profile_type: PlatformProfileType,
    ) -> BTreeMap<String, Value> {
        let Some(vendor) = identity.service_root.vendor.as_deref() else {
            return BTreeMap::new();
        };
        let model = identity
            .system
            .as_ref()
            .and_then(|system| system.model.as_deref())
            .unwrap_or_default()
            .replace(' ', "_");
        self.0
            .get(&vendor.to_ascii_lowercase())
            .and_then(|models| models.get(&model))
            .and_then(|profiles| profiles.get(&profile_type))
            .cloned()
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use bmc_platform::{ServiceRootIdentity, SystemIdentity};
    use serde_json::json;

    use super::*;

    /// A profile applies to the BMCs whose service root vendor names its
    /// vendor key in any case and whose system model, with spaces made
    /// underscores, names its model key.
    #[test]
    fn profiles_follow_the_configured_vendor_and_model() {
        let profiles: PlatformProfiles = serde_json::from_value(json!({
            "Hpe": {"Model_X": {
                "performance": {"Attribute": "Value"},
                "powerefficiency": {"Attribute": "Saving"},
            }},
        }))
        .expect("profiles parse");
        let identity = |vendor: &str, model: &str| PlatformIdentity {
            service_root: ServiceRootIdentity {
                vendor: Some(vendor.to_string()),
                ..Default::default()
            },
            system: Some(SystemIdentity {
                model: Some(model.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let attribute = |value: &str| BTreeMap::from([("Attribute".to_string(), json!(value))]);

        for (scenario, identity, profile_type, expected) in [
            (
                "the configured vendor and model",
                identity("HPE", "Model X"),
                PlatformProfileType::Performance,
                attribute("Value"),
            ),
            (
                "the vendor in another case",
                identity("hpe", "Model X"),
                PlatformProfileType::Performance,
                attribute("Value"),
            ),
            (
                "another profile type",
                identity("HPE", "Model X"),
                PlatformProfileType::PowerEfficiency,
                attribute("Saving"),
            ),
            (
                "another model",
                identity("HPE", "Model Y"),
                PlatformProfileType::Performance,
                BTreeMap::new(),
            ),
            (
                "another vendor",
                identity("Dell", "Model X"),
                PlatformProfileType::Performance,
                BTreeMap::new(),
            ),
        ] {
            assert_eq!(
                profiles.attributes(&identity, profile_type),
                expected,
                "{scenario}"
            );
        }
    }

    /// Two vendor keys that differ only by case would name the same BMCs, so
    /// loading them is an error rather than a choice between them.
    #[test]
    fn vendors_differing_only_by_case_are_rejected() {
        let profile = json!({"Model_X": {"performance": {"Attribute": "Value"}}});
        let error =
            serde_json::from_value::<PlatformProfiles>(json!({"Dell": profile, "DELL": profile}))
                .expect_err("case-only duplicates are rejected");
        assert!(error.to_string().contains("differ only by case"), "{error}");
    }
}
