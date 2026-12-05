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

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use chrono::{DateTime, Utc};
use config_version::ConfigVersion;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::FromRow;

use crate::ConfigValidationError;
use crate::attestation::profile::{ANY_HARDWARE_CLASS, validate_hardware_class};
use crate::site_explorer::is_unidentified_hardware_class;

pub const MAX_UEFI_SETTINGS: usize = 512;
pub const MAX_UEFI_SETTING_NAME_BYTES: usize = 128;
pub const MAX_UEFI_SETTING_STRING_BYTES: usize = 256;

/// UEFI settings by attribute name, as a baseline stores them.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct UefiSettingsDocument {
    pub attributes: BTreeMap<String, Value>,
}

impl UefiSettingsDocument {
    /// Checks the number of settings, their names and their values.
    pub fn validate(&self) -> Result<(), ConfigValidationError> {
        if self.attributes.is_empty() {
            return Err(ConfigValidationError::invalid_value(
                "a UEFI settings baseline needs at least one setting",
            ));
        }
        if self.attributes.len() > MAX_UEFI_SETTINGS {
            return Err(ConfigValidationError::invalid_value(format!(
                "a UEFI settings baseline holds at most {MAX_UEFI_SETTINGS} settings, not {}",
                self.attributes.len()
            )));
        }
        for (name, value) in &self.attributes {
            validate_setting_name(name)?;
            validate_setting_value(name, value)?;
        }
        Ok(())
    }

    /// The `keys` this document does not set.
    pub fn uncovered_keys<'a>(&self, keys: impl IntoIterator<Item = &'a str>) -> BTreeSet<&'a str> {
        keys.into_iter()
            .filter(|key| !self.attributes.contains_key(*key))
            .collect()
    }
}

fn validate_setting_name(name: &str) -> Result<(), ConfigValidationError> {
    if name.is_empty() || name.len() > MAX_UEFI_SETTING_NAME_BYTES {
        return Err(ConfigValidationError::invalid_value(format!(
            "UEFI setting name '{name}' must be 1 to {MAX_UEFI_SETTING_NAME_BYTES} bytes"
        )));
    }
    if name
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(ConfigValidationError::invalid_value(format!(
            "UEFI setting name '{}' must not contain whitespace or control characters",
            name.escape_debug()
        )));
    }
    Ok(())
}

fn validate_setting_value(name: &str, value: &Value) -> Result<(), ConfigValidationError> {
    match value {
        Value::Bool(_) => Ok(()),
        Value::Number(number) if number.is_i64() => Ok(()),
        Value::String(text) if text.len() <= MAX_UEFI_SETTING_STRING_BYTES => Ok(()),
        Value::String(_) => Err(ConfigValidationError::invalid_value(format!(
            "UEFI setting '{name}' has a string longer than {MAX_UEFI_SETTING_STRING_BYTES} bytes"
        ))),
        _ => Err(ConfigValidationError::invalid_value(format!(
            "UEFI setting '{name}' must be a string, a boolean or an integer, not {value}"
        ))),
    }
}

/// Checks that `hardware_class` names one identified hardware class.
pub fn validate_baseline_hardware_class(hardware_class: &str) -> Result<(), ConfigValidationError> {
    if hardware_class == ANY_HARDWARE_CLASS {
        return Err(ConfigValidationError::invalid_value(format!(
            "a UEFI settings baseline is for one hardware class, not '{ANY_HARDWARE_CLASS}'"
        )));
    }
    if is_unidentified_hardware_class(hardware_class) {
        return Err(ConfigValidationError::invalid_value(format!(
            "hardware class '{hardware_class}' stands for BMCs that report neither manufacturer \
             nor model, so it names no single hardware type"
        )));
    }
    validate_hardware_class(hardware_class)
}

/// The keys of the current and held profile versions that `baseline` does not set.
pub fn uncovered_profile_keys<'a>(
    baseline: &UefiSettingsDocument,
    current_versions: &'a [BTreeSet<String>],
    held_versions: &'a [BTreeSet<String>],
) -> BTreeSet<&'a str> {
    baseline.uncovered_keys(
        current_versions
            .iter()
            .chain(held_versions)
            .flatten()
            .map(String::as_str),
    )
}

/// The UEFI settings baseline stored for one hardware class.
#[derive(Clone, Debug, FromRow)]
pub struct UefiSettingsBaseline {
    pub hardware_class: String,
    pub version: ConfigVersion,
    #[sqlx(json)]
    pub settings: UefiSettingsDocument,
    pub updated_at: DateTime<Utc>,
    pub updated_by: String,
}

/// A request to create a baseline.
#[derive(Clone, Debug)]
pub struct NewUefiSettingsBaseline {
    pub hardware_class: String,
    pub settings: UefiSettingsDocument,
}

/// A request to replace a baseline's settings.
#[derive(Clone, Debug)]
pub struct UpdateUefiSettingsBaseline {
    pub hardware_class: String,
    pub settings: UefiSettingsDocument,
    pub if_version_match: Option<ConfigVersion>,
}

/// A request to delete a baseline.
#[derive(Clone, Debug)]
pub struct DeleteUefiSettingsBaseline {
    pub hardware_class: String,
    pub if_version_match: Option<ConfigVersion>,
}

/// Why NICo cannot tell which UEFI settings its drivers own on the BMC at
/// `address`, and how to fix it.
pub fn unresolved_drivers_reason(
    address: IpAddr,
    vendor: Option<&str>,
    model: Option<&str>,
    capabilities: &[&str],
    cause: &str,
) -> String {
    let capabilities = capabilities.join(", ");
    format!(
        "NICo cannot resolve a driver for {capabilities} on BMC {address} (vendor {}, model {}): \
         {cause}. Add a bmc_driver_rules entry that selects a driver for {capabilities}; \
         `nico-admin-cli site-explorer drivers {address}` shows how each driver was chosen",
        vendor.unwrap_or("unknown"),
        model.unwrap_or("unknown"),
    )
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use serde_json::json;

    use super::*;

    fn document(attributes: Value) -> UefiSettingsDocument {
        UefiSettingsDocument {
            attributes: serde_json::from_value(attributes).expect("an object"),
        }
    }

    #[test]
    fn documents_hold_named_strings_booleans_and_integers() {
        value_scenarios!(run = |attributes: Value| document(attributes).validate().is_ok();
            "accepted" {
                json!({"NumaNodesPerSocket": "4"}) => true,
                json!({"EgmEnable": true, "CStateLimit": 2, "Mode_00A1": "x"}) => true,
                json!({"Negative": -1}) => true,
                json!({"Max": "x".repeat(MAX_UEFI_SETTING_STRING_BYTES)}) => true,
                json!({"n".repeat(MAX_UEFI_SETTING_NAME_BYTES): "x"}) => true,
            }
            "refused" {
                json!({}) => false,
                json!({"Fraction": 1.5}) => false,
                json!({"TooBig": u64::MAX}) => false,
                json!({"Null": null}) => false,
                json!({"List": ["a"]}) => false,
                json!({"Object": {"a": 1}}) => false,
                json!({"Long": "x".repeat(MAX_UEFI_SETTING_STRING_BYTES + 1)}) => false,
                json!({"n".repeat(MAX_UEFI_SETTING_NAME_BYTES + 1): "x"}) => false,
                json!({"": "x"}) => false,
                json!({"Has Space": "x"}) => false,
                json!({"Tab\tName": "x"}) => false,
                json!({"Bell\u{7}": "x"}) => false,
            }
        );
    }

    #[test]
    fn a_document_holds_at_most_the_setting_limit() {
        let full: BTreeMap<String, Value> = (0..MAX_UEFI_SETTINGS)
            .map(|index| (format!("Setting{index}"), json!(true)))
            .collect();
        let mut over = full.clone();
        over.insert("OneMore".to_string(), json!(true));
        assert!(UefiSettingsDocument { attributes: full }.validate().is_ok());
        assert!(
            UefiSettingsDocument { attributes: over }
                .validate()
                .is_err()
        );
    }

    #[test]
    fn baselines_name_one_identified_hardware_class() {
        value_scenarios!(run = |class: &str| validate_baseline_hardware_class(class).is_ok();
            "accepted" {
                "dell-inc_poweredge-r750" => true,
                "lenovo_thinksystem-sr675-v3" => true,
                "unknown_sr650" => true,
                "lenovo_nomodel" => true,
            }
            "refused" {
                "any" => false,
                "unknown_nomodel" => false,
                "Dell_R750" => false,
                "dell" => false,
                "" => false,
            }
        );
    }

    #[test]
    fn coverage_counts_current_and_held_profile_versions() {
        let baseline = document(json!({"NumaNodesPerSocket": "1", "EgmEnable": false}));
        let keys = |names: &[&str]| -> BTreeSet<String> {
            names.iter().map(|name| name.to_string()).collect()
        };
        let current = [keys(&["NumaNodesPerSocket"]), keys(&["EgmEnable"])];
        let held = [keys(&["NumaNodesPerSocket", "SncMode"])];

        assert!(uncovered_profile_keys(&baseline, &current, &[]).is_empty());
        assert_eq!(
            uncovered_profile_keys(&baseline, &current, &held),
            BTreeSet::from(["SncMode"])
        );
        assert_eq!(
            uncovered_profile_keys(&baseline, &[keys(&["EgmEnable", "Smt"])], &held),
            BTreeSet::from(["SncMode", "Smt"])
        );
        assert!(uncovered_profile_keys(&baseline, &[], &[]).is_empty());
    }
}
