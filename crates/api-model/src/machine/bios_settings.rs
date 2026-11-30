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

use std::collections::BTreeMap;

use bmc_vendor::BMCVendor;
use config_version::ConfigVersion;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type BiosAttributes = BTreeMap<String, Value>;

static NO_ATTRIBUTES: BiosAttributes = BTreeMap::new();

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiosSettingsGeneration {
    pub version: ConfigVersion,
    pub attributes: BiosAttributes,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostBiosSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired: Option<BiosSettingsGeneration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<BiosSettingsGeneration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<BiosSettingsGeneration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_version: Option<ConfigVersion>,
}

impl HostBiosSettings {
    pub fn is_empty(&self) -> bool {
        self.desired.is_none()
            && self.applied.is_none()
            && self.approved.is_none()
            && self.configured_version.is_none()
    }

    pub fn desired_version(&self) -> Option<ConfigVersion> {
        self.desired.as_ref().map(|desired| desired.version)
    }

    pub fn applied_version(&self) -> Option<ConfigVersion> {
        self.applied.as_ref().map(|applied| applied.version)
    }

    pub fn pending_version(&self) -> Option<ConfigVersion> {
        self.desired_version()
            .filter(|desired| Some(*desired) != self.applied_version())
    }

    pub fn desired_attributes(&self) -> &BiosAttributes {
        self.desired
            .as_ref()
            .map_or(&NO_ATTRIBUTES, |desired| &desired.attributes)
    }

    pub fn approved_pending(&self) -> Option<&BiosSettingsGeneration> {
        self.approved
            .as_ref()
            .filter(|approved| Some(approved.version) != self.applied_version())
    }

    pub fn assigned_attributes(&self) -> &BiosAttributes {
        self.approved_pending()
            .or(self.applied.as_ref())
            .map_or(&NO_ATTRIBUTES, |generation| &generation.attributes)
    }

    pub fn attributes_to_apply(&self, live_instance: bool) -> &BiosAttributes {
        if live_instance {
            self.assigned_attributes()
        } else {
            self.desired_attributes()
        }
    }

    pub fn pending_generation(&self, live_instance: bool) -> Option<&BiosSettingsGeneration> {
        if live_instance {
            self.approved_pending()
        } else {
            self.desired
                .as_ref()
                .filter(|_| self.pending_version().is_some())
        }
    }

    pub fn generation_to_configure(&self, live_instance: bool) -> Option<&BiosSettingsGeneration> {
        self.pending_generation(live_instance)
            .filter(|generation| Some(generation.version) != self.configured_version)
    }

    pub fn with_configured(&self, version: ConfigVersion) -> Option<Self> {
        (self.configured_version != Some(version)).then(|| Self {
            configured_version: Some(version),
            ..self.clone()
        })
    }

    pub fn with_desired(&self, attributes: BiosAttributes) -> Option<Self> {
        if &attributes == self.desired_attributes() {
            return None;
        }
        let version = self
            .desired
            .as_ref()
            .map_or_else(ConfigVersion::initial, |desired| {
                desired.version.increment()
            });
        let desired = BiosSettingsGeneration {
            version,
            attributes,
        };
        if self.applied.as_ref().is_some_and(|applied| {
            desired
                .attributes
                .iter()
                .all(|(name, value)| applied.attributes.get(name) == Some(value))
        }) {
            return Some(Self {
                desired: Some(desired.clone()),
                applied: Some(desired),
                approved: None,
                configured_version: Some(version),
            });
        }
        Some(Self {
            desired: Some(desired),
            ..self.clone()
        })
    }

    pub fn with_approval(&self) -> Option<Self> {
        self.pending_version()?;
        if self.approved.as_ref().map(|approved| approved.version) == self.desired_version() {
            return None;
        }
        Some(Self {
            approved: self.desired.clone(),
            ..self.clone()
        })
    }

    pub fn with_applied(&self, generation: &BiosSettingsGeneration) -> Option<Self> {
        if self.configured_version != Some(generation.version) {
            return None;
        }
        Some(Self {
            applied: Some(generation.clone()),
            approved: self
                .approved
                .clone()
                .filter(|approved| approved.version.version_nr() > generation.version.version_nr()),
            ..self.clone()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BiosSettingState {
    Pending,
    Applied,
    NotApplied,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BiosSettingStatus {
    pub name: String,
    pub desired: Option<Value>,
    pub current: Option<Value>,
    pub state: BiosSettingState,
    pub message: Option<String>,
    pub owned: bool,
}

const LENOVO_XCC_OWNED: &[(&str, Option<&str>)] = &[
    ("Processors_IntelVirtualizationTechnology", Some("Enabled")),
    ("Processors_SVMMode", Some("Enabled")),
    ("BootModes_SystemBootMode", Some("UEFIMode")),
    ("NetworkStackSettings_IPv4HTTPSupport", Some("Enabled")),
    ("NetworkStackSettings_IPv4PXESupport", Some("Disabled")),
    ("NetworkStackSettings_IPv6PXESupport", Some("Disabled")),
    ("BootModes_InfiniteBootRetry", Some("Enabled")),
    ("BootModes_PreventOSChangesToBootOrder", Some("Enabled")),
    ("LegacyBIOS_NonOnboardPXE", Some("Disabled")),
    ("LegacyBIOS_LegacyBIOS", Some("Disabled")),
    ("DevicesandIOPorts_COMPort1", Some("Enabled")),
    ("DevicesandIOPorts_ConsoleRedirection", Some("Enabled")),
    ("DevicesandIOPorts_SerialPortSharing", Some("Enabled")),
    ("DevicesandIOPorts_SerialPortAccessMode", Some("Shared")),
    ("DevicesandIOPorts_SPRedirection", Some("Enabled")),
    ("DevicesandIOPorts_COMPortActiveAfterBoot", Some("Enabled")),
    ("TrustedComputingGroup_DeviceOperation", None),
];

const DELL_IDRAC_OWNED: &[(&str, Option<&str>)] = &[
    ("InBandManageabilityInterface", Some("Disabled")),
    ("UefiVariableAccess", Some("Standard")),
    ("SriovGlobalEnable", Some("Enabled")),
    ("TpmSecurity", Some("On")),
    ("Tpm2Algorithm", Some("SHA256")),
    ("HttpDev1EnDis", Some("Enabled")),
    ("HttpDev1TlsMode", Some("None")),
    ("PxeDev1EnDis", Some("Disabled")),
    ("BootSeqRetry", Some("Enabled")),
    ("RedirAfterBoot", Some("Enabled")),
    ("FailSafeBaud", Some("115200")),
    ("ConTermType", Some("Vt100Vt220")),
    ("BootMode", Some("Uefi")),
    ("SerialComm", None),
    ("SerialPortAddress", None),
    ("Tpm2Hierarchy", None),
    ("HttpDev1Interface", None),
    ("SetBootOrderEn", None),
    ("SetBootOrderDis", None),
];

pub fn nico_owned_bios_settings(
    vendor: BMCVendor,
) -> &'static [(&'static str, Option<&'static str>)] {
    match vendor {
        BMCVendor::Lenovo => LENOVO_XCC_OWNED,
        BMCVendor::Dell => DELL_IDRAC_OWNED,
        _ => &[],
    }
}

pub fn nico_owned_bios_setting(vendor: BMCVendor, name: &str) -> bool {
    nico_owned_bios_settings(vendor)
        .iter()
        .any(|(owned, _)| *owned == name)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BiosReading<'a> {
    Reported {
        current: Option<&'a Value>,
        pending: Option<&'a Value>,
    },
    Unsupported(&'a str),
    Unread(&'a str),
    NotRead,
}

impl BiosSettingStatus {
    pub fn evaluate(name: &str, desired: &Value, reading: BiosReading<'_>, applied: bool) -> Self {
        let status = |current: Option<&Value>, state, message: Option<String>| Self {
            name: name.to_string(),
            desired: Some(desired.clone()),
            current: current.cloned(),
            state,
            message,
            owned: false,
        };
        match reading {
            BiosReading::Unsupported(reason) => {
                status(None, BiosSettingState::NotApplied, Some(reason.to_string()))
            }
            BiosReading::Unread(error) => status(
                None,
                version_state(applied),
                Some(format!("could not read current values: {error}")),
            ),
            BiosReading::NotRead => status(None, version_state(applied), None),
            BiosReading::Reported { current: None, .. } => status(
                None,
                BiosSettingState::NotApplied,
                Some("the BMC does not report this BIOS attribute".to_string()),
            ),
            BiosReading::Reported {
                current: Some(current),
                pending,
            } => {
                if bios_value_matches(current, desired) {
                    status(Some(current), BiosSettingState::Applied, None)
                } else if pending.is_some_and(|pending| bios_value_matches(pending, desired)) {
                    status(
                        Some(current),
                        BiosSettingState::Pending,
                        Some("the BIOS takes it at the next host restart".to_string()),
                    )
                } else if applied {
                    status(
                        Some(current),
                        BiosSettingState::NotApplied,
                        Some(format!("the BIOS reports {current} after NICo applied it")),
                    )
                } else {
                    status(Some(current), BiosSettingState::Pending, None)
                }
            }
        }
    }
}

fn version_state(applied: bool) -> BiosSettingState {
    if applied {
        BiosSettingState::Applied
    } else {
        BiosSettingState::Pending
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BiosReadout {
    Reported {
        current: BiosAttributes,
        pending: BiosAttributes,
    },
    Unsupported(String),
    Unread(String),
    NotRead,
}

impl BiosReadout {
    pub fn reading(&self, name: &str) -> BiosReading<'_> {
        match self {
            Self::Reported { current, pending } => BiosReading::Reported {
                current: current.get(name),
                pending: pending.get(name),
            },
            Self::Unsupported(reason) => BiosReading::Unsupported(reason),
            Self::Unread(error) => BiosReading::Unread(error),
            Self::NotRead => BiosReading::NotRead,
        }
    }
}

impl BiosReadout {
    fn reports(&self, name: &str) -> bool {
        match self {
            Self::Reported { current, .. } => current.contains_key(name),
            Self::Unsupported(_) | Self::Unread(_) | Self::NotRead => false,
        }
    }
}

fn owned_status(name: &str, enforced: Option<&str>, reading: BiosReading<'_>) -> BiosSettingStatus {
    let mut status = match enforced {
        Some(enforced) => BiosSettingStatus::evaluate(
            name,
            &Value::from(enforced),
            reading,
            !matches!(reading, BiosReading::Reported { .. }),
        ),
        None => BiosSettingStatus {
            name: name.to_string(),
            desired: None,
            current: match reading {
                BiosReading::Reported { current, .. } => current.cloned(),
                BiosReading::Unsupported(_) | BiosReading::Unread(_) | BiosReading::NotRead => None,
            },
            state: BiosSettingState::Applied,
            message: Some("NICo machine setup derives it from the host".to_string()),
            owned: true,
        },
    };
    status.owned = true;
    if status.state == BiosSettingState::Pending && status.message.is_none() {
        status.message =
            Some("NICo machine setup sets it at the next boot configuration".to_string());
    }
    status
}

pub fn bios_setting_statuses(
    effective: &BiosAttributes,
    settings: &HostBiosSettings,
    readout: &BiosReadout,
    owned: &[(&str, Option<&str>)],
) -> Vec<BiosSettingStatus> {
    let version_applied = settings.desired.is_some() && settings.pending_version().is_none();
    let is_owned = |name: &str| owned.iter().any(|(owned, _)| *owned == name);
    let mut statuses: Vec<BiosSettingStatus> = effective
        .iter()
        .map(|(name, desired)| {
            let mut status = BiosSettingStatus::evaluate(
                name,
                desired,
                readout.reading(name),
                version_applied && settings.desired_attributes().contains_key(name),
            );
            status.owned = is_owned(name);
            status
        })
        .collect();
    statuses.extend(
        owned
            .iter()
            .filter(|(name, _)| {
                !effective.contains_key(*name)
                    && (readout.reports(name) || !matches!(readout, BiosReadout::Reported { .. }))
            })
            .map(|(name, enforced)| owned_status(name, *enforced, readout.reading(name))),
    );
    statuses.sort_by(|a, b| a.name.cmp(&b.name));
    statuses
}

pub fn bios_value_matches(have: &Value, want: &Value) -> bool {
    match (have, want) {
        (Value::Number(have), Value::Number(want)) => have.as_f64() == want.as_f64(),
        (Value::String(text), Value::Number(number))
        | (Value::Number(number), Value::String(text)) => {
            text.trim().parse::<f64>().ok() == number.as_f64()
        }
        (Value::String(text), Value::Bool(flag)) | (Value::Bool(flag), Value::String(text)) => text
            .trim()
            .eq_ignore_ascii_case(if *flag { "true" } else { "false" }),
        _ => have == want,
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use serde_json::json;

    use super::*;

    fn attributes(value: Value) -> BiosAttributes {
        serde_json::from_value(value).expect("an object")
    }

    fn generation(version: ConfigVersion, value: Value) -> BiosSettingsGeneration {
        BiosSettingsGeneration {
            version,
            attributes: attributes(value),
        }
    }

    #[test]
    fn a_new_desired_map_creates_a_version_and_the_same_map_does_not() {
        let first = HostBiosSettings::default()
            .with_desired(attributes(json!({"A": "On"})))
            .expect("a first map creates a version");
        let first_version = first.desired_version().expect("a desired version");
        assert_eq!(first.pending_version(), Some(first_version));
        assert_eq!(first.with_desired(attributes(json!({"A": "On"}))), None);
        assert_eq!(
            HostBiosSettings::default().with_desired(BiosAttributes::new()),
            None
        );

        let cleared = first
            .with_desired(BiosAttributes::new())
            .expect("clearing a set map creates a version");
        let cleared_version = cleared.desired_version().expect("a desired version");
        assert_eq!(cleared_version.version_nr(), first_version.version_nr() + 1);
        assert!(cleared.desired_attributes().is_empty());
        assert_eq!(cleared.with_desired(BiosAttributes::new()), None);
    }

    #[test]
    fn an_approval_covers_only_the_version_pending_when_it_was_given() {
        let first = HostBiosSettings::default()
            .with_desired(attributes(json!({"A": "On"})))
            .unwrap();
        assert_eq!(HostBiosSettings::default().with_approval(), None);

        let approved = first
            .with_approval()
            .expect("a pending version is approved");
        assert_eq!(approved.approved, first.desired);
        assert_eq!(approved.with_approval(), None);
        assert_eq!(
            approved.assigned_attributes(),
            &attributes(json!({"A": "On"}))
        );

        let newer = approved
            .with_desired(attributes(json!({"A": "Off"})))
            .unwrap();
        assert_eq!(newer.pending_generation(true), first.desired.as_ref());
        assert_eq!(newer.pending_generation(false), newer.desired.as_ref());
        assert_eq!(
            newer.attributes_to_apply(true),
            &attributes(json!({"A": "On"})),
            "a later version does not reach an instance without its own approval"
        );
        assert_eq!(
            newer.attributes_to_apply(false),
            &attributes(json!({"A": "Off"})),
            "a free host or a released instance takes the latest version"
        );
        assert_eq!(first.attributes_to_apply(true), &BiosAttributes::new());
        let first_generation = first.desired.as_ref().unwrap();
        assert_eq!(
            newer.with_applied(first_generation),
            None,
            "a version is applied only after a boot configuration pass wrote or found it"
        );
        let configured = newer.with_configured(first_generation.version).unwrap();
        assert_eq!(configured.generation_to_configure(true), None);
        assert_eq!(
            configured.generation_to_configure(false),
            newer.desired.as_ref()
        );
        let applied = configured.with_applied(first_generation).unwrap();
        assert_eq!(applied.approved, None);
        assert_eq!(applied.applied, first.desired);
        assert_eq!(applied.pending_version(), newer.desired_version());
        assert_eq!(
            applied.assigned_attributes(),
            &attributes(json!({"A": "On"}))
        );

        let reapproved = applied.with_approval().unwrap();
        assert_eq!(
            reapproved.assigned_attributes(),
            &attributes(json!({"A": "Off"}))
        );
        let second = reapproved.desired.as_ref().unwrap();
        let caught_up = reapproved
            .with_configured(second.version)
            .unwrap()
            .with_applied(second)
            .unwrap();
        assert_eq!(caught_up.pending_generation(true), None);
        assert_eq!(caught_up.pending_generation(false), None);
        assert_eq!(caught_up.pending_version(), None);
        assert_eq!(caught_up.with_approval(), None);
    }

    #[test]
    fn dropping_applied_settings_needs_no_apply() {
        let first = HostBiosSettings::default()
            .with_desired(attributes(json!({"A": "On", "B": "Off"})))
            .unwrap();
        let first_generation = first.desired.clone().unwrap();
        let applied = first
            .with_configured(first_generation.version)
            .unwrap()
            .with_applied(&first_generation)
            .unwrap();
        assert_eq!(applied.pending_version(), None);

        let fewer = applied
            .with_desired(attributes(json!({"A": "On"})))
            .expect("a smaller map creates a version");
        assert_eq!(fewer.pending_version(), None);
        assert_eq!(fewer.applied_version(), fewer.desired_version());
        assert_eq!(fewer.approved, None);
        assert_eq!(fewer.generation_to_configure(false), None);

        let cleared = fewer.with_desired(BiosAttributes::new()).unwrap();
        assert_eq!(cleared.pending_version(), None);
        assert!(cleared.desired_attributes().is_empty());

        let changed = cleared
            .with_desired(attributes(json!({"A": "Off"})))
            .unwrap();
        assert!(changed.pending_version().is_some());
        assert_eq!(changed.applied_version(), cleared.applied_version());
    }

    #[test]
    fn applying_an_older_generation_keeps_a_newer_approval() {
        let older = generation(ConfigVersion::initial(), json!({"A": "On"}));
        let newer = generation(older.version.increment(), json!({"A": "Off"}));
        let settings = HostBiosSettings {
            desired: Some(newer.clone()),
            applied: None,
            approved: Some(newer.clone()),
            configured_version: Some(older.version),
        };
        assert_eq!(settings.with_applied(&older).unwrap().approved, Some(newer));
    }

    #[test]
    fn host_bios_settings_round_trip_and_default_when_absent() {
        let settings = HostBiosSettings::default()
            .with_desired(attributes(json!({"A": "On", "B": 3, "C": true})))
            .unwrap();
        let encoded = serde_json::to_value(&settings).unwrap();
        assert_eq!(
            serde_json::from_value::<HostBiosSettings>(encoded).unwrap(),
            settings
        );
        assert_eq!(
            serde_json::to_value(HostBiosSettings::default()).unwrap(),
            json!({})
        );
        assert_eq!(
            serde_json::from_value::<HostBiosSettings>(json!({})).unwrap(),
            HostBiosSettings::default()
        );
    }

    #[test]
    fn bios_values_match_across_the_types_a_bmc_reports() {
        value_scenarios!(run = |(have, want): (Value, Value)| bios_value_matches(&have, &want);
            "equal values" {
                (json!("Enabled"), json!("Enabled")) => true,
                (json!(3), json!(3.0)) => true,
            }
            "numbers and booleans a BMC reports as strings" {
                (json!(" 3 "), json!(3)) => true,
                (json!(3), json!("3")) => true,
                (json!("TRUE"), json!(true)) => true,
                (json!(false), json!("false")) => true,
            }
            "different values" {
                (json!("Enabled"), json!("Disabled")) => false,
                (json!("enabled"), json!("Enabled")) => false,
                (json!("x"), json!(3)) => false,
                (json!("yes"), json!(true)) => false,
            }
        );
    }

    #[test]
    fn only_settings_of_an_applied_version_can_be_reported_not_applied() {
        let settings = HostBiosSettings::default()
            .with_desired(attributes(json!({"Api": "On"})))
            .unwrap();
        let desired = settings.desired.as_ref().unwrap();
        let applied = settings
            .with_configured(desired.version)
            .unwrap()
            .with_applied(desired)
            .unwrap();
        let effective = attributes(json!({"Api": "On", "Profile": "On"}));
        let readout = BiosReadout::Reported {
            current: attributes(json!({"Api": "Off", "Profile": "Off"})),
            pending: BiosAttributes::new(),
        };
        let states = |settings: &HostBiosSettings| {
            bios_setting_statuses(&effective, settings, &readout, &[])
                .into_iter()
                .map(|status| (status.name, status.state))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            states(&settings),
            vec![
                ("Api".to_string(), BiosSettingState::Pending),
                ("Profile".to_string(), BiosSettingState::Pending),
            ]
        );
        assert_eq!(
            states(&applied),
            vec![
                ("Api".to_string(), BiosSettingState::NotApplied),
                ("Profile".to_string(), BiosSettingState::Pending),
            ]
        );
    }

    #[test]
    fn nico_owned_settings_are_reported_even_when_no_one_sets_them() {
        let owned: &[(&str, Option<&str>)] = &[
            ("BootMode", Some("Uefi")),
            ("SerialComm", None),
            ("Absent", Some("On")),
            ("ProfileOwned", Some("On")),
        ];
        let effective = attributes(json!({"ProfileOwned": "On", "Api": "On"}));
        let readout = BiosReadout::Reported {
            current: attributes(json!({
                "BootMode": "Legacy",
                "SerialComm": "OnConRedir",
                "ProfileOwned": "On",
                "Api": "On",
            })),
            pending: BiosAttributes::new(),
        };
        let statuses =
            bios_setting_statuses(&effective, &HostBiosSettings::default(), &readout, owned);
        let summary = statuses
            .iter()
            .map(|status| {
                (
                    status.name.as_str(),
                    status.owned,
                    status.desired.clone(),
                    status.state,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            vec![
                ("Api", false, Some(json!("On")), BiosSettingState::Applied),
                (
                    "BootMode",
                    true,
                    Some(json!("Uefi")),
                    BiosSettingState::Pending
                ),
                (
                    "ProfileOwned",
                    true,
                    Some(json!("On")),
                    BiosSettingState::Applied
                ),
                ("SerialComm", true, None, BiosSettingState::Applied),
            ],
            "owned settings the BIOS reports are listed and marked; Absent is not reported"
        );

        for readout in [
            BiosReadout::Unread("timeout".to_string()),
            BiosReadout::NotRead,
        ] {
            let statuses = bios_setting_statuses(
                &BiosAttributes::new(),
                &HostBiosSettings::default(),
                &readout,
                owned,
            );
            assert_eq!(statuses.len(), owned.len(), "{readout:?}");
            assert!(
                statuses.iter().all(|status| status.owned
                    && status.current.is_none()
                    && status.state == BiosSettingState::Applied),
                "owned settings NICo enforces need no BIOS read: {statuses:?}"
            );
        }
    }

    #[test]
    fn nico_owns_the_machine_setup_settings_of_dell_and_lenovo_xcc() {
        value_scenarios!(run = |(vendor, name): (BMCVendor, &str)| nico_owned_bios_setting(vendor, name);
            "machine setup settings" {
                (BMCVendor::Lenovo, "Processors_SVMMode") => true,
                (BMCVendor::Lenovo, "BootModes_InfiniteBootRetry") => true,
                (BMCVendor::Dell, "SerialComm") => true,
                (BMCVendor::Dell, "HttpDev1EnDis") => true,
            }
            "other settings and vendors" {
                (BMCVendor::Lenovo, "Processors_HyperThreading") => false,
                (BMCVendor::Dell, "Processors_SVMMode") => false,
                (BMCVendor::LenovoAMI, "Processors_SVMMode") => false,
                (BMCVendor::Hpe, "BootSeqRetry") => false,
            }
        );
    }

    #[test]
    fn a_setting_state_follows_the_reading_and_the_applied_version() {
        let desired = json!("Enabled");
        let other = json!("Disabled");
        let state = |reading: BiosReading<'_>, applied: bool| {
            let status = BiosSettingStatus::evaluate("Setting", &desired, reading, applied);
            assert!(!status.owned);
            (status.state, status.current, status.message)
        };
        let reported = |current, pending| BiosReading::Reported { current, pending };
        value_scenarios!(run = |(reading, applied)| state(reading, applied);
            "the BIOS reports the desired value" {
                (reported(Some(&desired), None), false) => (BiosSettingState::Applied, Some(desired.clone()), None),
                (reported(Some(&desired), None), true) => (BiosSettingState::Applied, Some(desired.clone()), None),
            }
            "the BIOS reports another value" {
                (reported(Some(&other), Some(&desired)), false)
                    => (BiosSettingState::Pending, Some(other.clone()), Some("the BIOS takes it at the next host restart".to_string())),
                (reported(Some(&other), None), false) => (BiosSettingState::Pending, Some(other.clone()), None),
                (reported(Some(&other), None), true)
                    => (BiosSettingState::NotApplied, Some(other.clone()), Some("the BIOS reports \"Disabled\" after NICo applied it".to_string())),
            }
            "the BIOS cannot take the setting" {
                (reported(None, None), false)
                    => (BiosSettingState::NotApplied, None, Some("the BMC does not report this BIOS attribute".to_string())),
                (BiosReading::Unsupported("no BIOS driver"), false)
                    => (BiosSettingState::NotApplied, None, Some("no BIOS driver".to_string())),
            }
            "the BIOS could not be read" {
                (BiosReading::Unread("timeout"), false)
                    => (BiosSettingState::Pending, None, Some("could not read current values: timeout".to_string())),
                (BiosReading::Unread("timeout"), true)
                    => (BiosSettingState::Applied, None, Some("could not read current values: timeout".to_string())),
            }
            "the BIOS was not read" {
                (BiosReading::NotRead, false) => (BiosSettingState::Pending, None, None),
                (BiosReading::NotRead, true) => (BiosSettingState::Applied, None, None),
            }
        );
    }
}
