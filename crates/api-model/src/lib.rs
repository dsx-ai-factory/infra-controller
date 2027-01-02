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

//! Describes the Forge site controller internal data model
//!
//! The model described here is used in both internal decision logic and might
//! be stored in database fields.
//! Data inside this module therefore needs to be backward compatible with previous
//! versions of Forge that are deployed.
//!
//! The module should only contain data definitions and associated helper functions,
//! but no actual business logic.

use std::fmt;
use std::ops::{Deref, DerefMut};

use carbide_hw_identification::bluefield_bmc::BlueFieldGeneration;
use carbide_uuid::machine::MachineId;
use carbide_uuid::network::NetworkSegmentId;
use instance::config::network::InterfaceFunctionId;
use mac_address::MacAddress;
use serde::{Deserialize, Serialize};

pub mod address_selection_strategy;
pub mod allocation_type;
pub mod attestation;
pub mod attestation_message;
pub mod attestation_scheduling;
pub mod bmc_info;
pub mod bmc_redfish_session;
pub mod bmc_suppression;
pub mod component_manager;
pub mod compute_allocation;
pub mod controller_outcome;
pub mod dhcp_option_set;
pub mod dhcp_record;
pub mod dns;
pub mod domain_profile;
pub mod dpa_interface;
pub mod dpu_machine_update;
pub mod dpu_remediation;
pub mod errors;
pub mod expected_entity;
pub mod expected_machine;
pub mod expected_power_shelf;
pub mod expected_rack;
pub mod expected_rack_group;
pub mod expected_switch;
pub mod extension_service;
pub mod firmware;
pub mod firmware_baseline;
pub mod gw_object;
pub mod gw_slot;
pub mod hardware_dispatch;
pub mod hardware_info;
pub mod health;
pub mod host_machine_update;
pub mod ib;
pub mod ib_partition;
pub mod instance;
pub mod instance_address;
pub mod instance_type;
pub mod lldp;
pub mod machine;
pub mod machine_boot_interface;
pub mod machine_boot_override;
pub mod machine_interface;
pub mod machine_interface_address;
pub mod machine_pending_action;
pub mod machine_update_module;
pub mod machine_validation;
pub mod metadata;
pub mod network_devices;
pub mod network_prefix;
pub mod network_security_group;
pub mod network_segment;
pub mod nic_firmware;
pub mod nmxc;
pub mod nvl_logical_partition;
pub mod nvl_partition;
pub mod nvlink_domain;
pub mod operating_system_definition;
pub mod os;
pub mod pci;
pub mod power_manager;
pub mod power_shelf;
pub mod predicted_machine_interface;
pub mod public_ip;
pub mod rack;
pub mod rack_type;
pub mod redfish;
pub mod resource_pool;
pub mod route_server;
pub mod secrets;
pub mod site_explorer;
pub mod site_prefix;
pub mod sku;
pub mod spx_partition;
pub mod state_history;
pub mod storage;
pub mod switch;
pub mod tenant;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod tray_internet_link;
pub mod trim_table;
pub mod vpc;
pub mod vpc_prefix;

// Lets the database round-trip tests use `#[crate::sqlx_test]` to get a per-test
// Postgres pool from the shared harness (DATABASE_URL via .envrc).
#[cfg(test)]
pub(crate) use carbide_macros::sqlx_test;

/// Error that is returned when we validate various configurations that are obtained
/// from Forge users.
#[derive(Debug, thiserror::Error, Clone)]
pub enum ConfigValidationError {
    /// A configuration value is invalid
    #[error("invalid value: {0}")]
    InvalidValue(String),

    #[error(
        "initial VPC `{name}` cannot define `routing_profile_overrides`; inline routing-profile \
         overrides are only supported by VPC creation requests"
    )]
    InitialVpcRoutingProfileOverridesUnsupported { name: String },

    #[error("found unknown segments")]
    UnknownSegments,

    #[error("segment is still not updated for {0:?}")]
    MissingSegment(InterfaceFunctionId),

    #[error("no vpc is attached to segment {0}")]
    VpcNotAttachedToSegment(NetworkSegmentId),

    #[error("found segments attached to multiple VPCs")]
    MultipleVpcFound,

    #[error("IP addresses / IP networks not configured for the same prefixes")]
    NetworkPrefixAllocationMismatch,

    #[error("segment {0} is not yet ready. current state: {1}")]
    NetworkSegmentNotReady(NetworkSegmentId, String),

    #[error("segment {0} is requested to be deleted")]
    NetworkSegmentToBeDeleted(NetworkSegmentId),

    #[error("configuration value cannot be modified: {0}")]
    ConfigCanNotBeModified(String),

    #[error("duplicate tenant KeySet ID found: {0}")]
    DuplicateTenantKeysetId(String),

    #[error("more than {0} tenant KeySet IDs are not allowed")]
    TenantKeysetIdsOverMax(usize),

    #[error("storage volumes defined {0} > 8")]
    StorageVolumeCountExceeded(usize),

    #[error("instance cannot connect to multiple storage clusters")]
    StorageClusterInvalid,

    /// The host has no address in any prefix of the HostInband segment.
    #[error(
        "machine {machine_id} has no interface address in any prefix of HostInband network segment {segment_id}"
    )]
    NetworkSegmentUnavailableOnHost {
        machine_id: MachineId,
        segment_id: NetworkSegmentId,
    },

    #[error("another instance network config update is already in progress")]
    InstanceNetworkConfigUpdateAlreadyInProgress,

    #[error("instance deletion request is already received")]
    InstanceDeletionIsRequested,

    #[error(
        "instance release is blocked: aggregate health includes a PreventInstanceDeletion alert. remove the alert or the health override that carries it, then retry"
    )]
    InstanceReleaseBlockedByPreventInstanceDeletion,

    #[error("instance is not ready yet. can't apply the config")]
    InvalidState,
}

impl ConfigValidationError {
    /// Creates a [ConfigValidationError::InvalidValue] variant
    pub fn invalid_value<T: Into<String>>(value: T) -> Self {
        Self::InvalidValue(value.into())
    }
}

// Error that is returned when we validate various status that are obtained
/// from Forge system components
#[derive(Debug, thiserror::Error, Clone)]
pub enum StatusValidationError {
    /// A configuration value is invalid
    #[error("invalid value: {0}")]
    InvalidValue(String),
}

/// Filter for controlling whether deleted resources are included in search results.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DeletedFilter {
    /// Exclude deleted resources (default)
    #[default]
    Exclude,
    /// Return only deleted resources
    Only,
    /// Include both deleted and non-deleted resources
    Include,
}

impl From<i32> for DeletedFilter {
    fn from(value: i32) -> Self {
        match value {
            1 => DeletedFilter::Only,
            2 => DeletedFilter::Include,
            _ => DeletedFilter::Exclude,
        }
    }
}

/// A transparent wrapper around [`MacAddress`] that enables serde serialization
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct SerializableMacAddress(MacAddress);

impl Deref for SerializableMacAddress {
    type Target = MacAddress;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SerializableMacAddress {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<MacAddress> for SerializableMacAddress {
    fn from(mac: MacAddress) -> Self {
        SerializableMacAddress(mac)
    }
}

impl From<SerializableMacAddress> for MacAddress {
    fn from(mac: SerializableMacAddress) -> Self {
        mac.0
    }
}

#[cfg(test)]
impl SerializableMacAddress {
    /// Converts the wrapper into a plain `MacAddress`
    pub fn into_inner(self) -> MacAddress {
        self.0
    }
}

impl Serialize for SerializableMacAddress {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        // mac_address's Display discards formatter errors; serialize the complete
        // string so a fallible serializer still propagates its write errors.
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for SerializableMacAddress {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StringVisitor;

        impl serde::de::Visitor<'_> for StringVisitor {
            type Value = Result<SerializableMacAddress, String>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(value
                    .parse()
                    .map(SerializableMacAddress)
                    .map_err(|_| format!("Invalid MAC address: {value}")))
            }

            fn visit_bytes<E: serde::de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
                let value = std::str::from_utf8(value)
                    .map_err(|_| E::invalid_value(serde::de::Unexpected::Bytes(value), &self))?;
                self.visit_str(value)
            }
        }

        // Convert domain errors after the string read to preserve diagnostic positions.
        deserializer
            .deserialize_string(StringVisitor)?
            .map_err(serde::de::Error::custom)
    }
}

fn deserialize_from_str<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
    D: serde::Deserializer<'de>,
{
    struct StringVisitor<T>(std::marker::PhantomData<T>);

    impl<T> serde::de::Visitor<'_> for StringVisitor<T>
    where
        T: std::str::FromStr,
        T::Err: std::fmt::Display,
    {
        type Value = Result<T, T::Err>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a string")
        }

        fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
            Ok(value.parse())
        }

        fn visit_bytes<E: serde::de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
            let value = std::str::from_utf8(value)
                .map_err(|_| E::invalid_value(serde::de::Unexpected::Bytes(value), &self))?;
            self.visit_str(value)
        }
    }

    // Convert domain errors after the string read to preserve diagnostic positions.
    deserializer
        .deserialize_string(StringVisitor(std::marker::PhantomData))?
        .map_err(serde::de::Error::custom)
}

/// Specifies the SLA for a resource in a specific state
#[derive(Default, Debug, Clone)]
pub struct StateSla {
    /// The SLA for the current state
    /// This field will be absent if there is no SLA defined for a field
    /// A value of 0 (instead of absent) will indicate the `time_in_state` will always
    /// be above SLA. This can happen for certain states that should never be entered
    /// for correct operation.
    pub sla: ::core::option::Option<std::time::Duration>,
    /// Whether the object has been in the state for a longer time than permitted
    /// by the SLA.
    pub time_in_state_above_sla: bool,
}

impl StateSla {
    /// Creates a `StateSla` object which indicates that no SLA applies for the state
    pub fn no_sla() -> Self {
        Self {
            sla: None,
            time_in_state_above_sla: false,
        }
    }

    /// Creates a new StateSla object with the SLA that immediately evaluates
    /// if a certain time is above the SLA
    pub fn with_sla(sla: std::time::Duration, time_in_state: std::time::Duration) -> Self {
        Self {
            time_in_state_above_sla: time_in_state > sla,
            sla: Some(sla),
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use carbide_uuid::{DbColumns, DbTable};
    use itertools::Itertools;

    use super::*;
    use crate::network_devices::NetworkDevice;
    use crate::network_prefix::NetworkPrefix;
    use crate::storage::OsImage;
    use crate::vpc::Vpc;

    #[test]
    fn manual_db_table_aliases_preserve_table_and_column_order() {
        value_scenarios!(run = |(table, columns, alias): (&str, DbColumns, &str)| {
            (
                format!("{table} AS {alias}"),
                columns
                    .as_slice()
                    .iter()
                    .format_with(", ", |column, formatter| {
                        formatter(&format_args!("{alias}.{column}"))
                    })
                    .to_string(),
            )
        };
            "manual column mappings" {
                (NetworkDevice::db_table_name(), NetworkDevice::db_table_columns(), "l")
                    => (
                        NetworkDevice::db_aliased_table().to_string(),
                        NetworkDevice::db_aliased_columns().to_string(),
                    ),
                (NetworkPrefix::db_table_name(), NetworkPrefix::db_table_columns(), "np")
                    => (
                        NetworkPrefix::db_aliased_table().to_string(),
                        NetworkPrefix::db_aliased_columns().to_string(),
                    ),
                (Vpc::db_table_name(), Vpc::db_table_columns(), "v")
                    => (
                        Vpc::db_aliased_table().to_string(),
                        Vpc::db_aliased_columns().to_string(),
                    ),
                (OsImage::db_table_name(), OsImage::db_table_columns(), "l")
                    => (
                        OsImage::db_aliased_table().to_string(),
                        OsImage::db_aliased_columns().to_string(),
                    ),
            }
        );
    }

    #[test]
    fn dpu_model_display_uses_stable_spellings() {
        value_scenarios!(run = |model: DpuModel| model.to_string();
            "BF2" { DpuModel::BlueField2 => "bluefield2".to_string(), }
            "BF3" { DpuModel::BlueField3 => "bluefield3".to_string(), }
            "BF4" { DpuModel::BlueField4 => "bluefield4".to_string(), }
            "unknown" { DpuModel::Unknown => "unknown".to_string(), }
        );
    }

    #[test]
    fn dpu_model_from_description_preserves_legacy_generations() {
        value_scenarios!(run = |description: &str| DpuModel::from(description);
            "Scout and firmware model strings" {
                "BlueField-2 P-Series DPU" => DpuModel::BlueField2,
                "Bluefield 3 SmartNIC Main Card" => DpuModel::BlueField3,
                "NVIDIA BlueField-4 B4220 P-Series FHHL DPU" => DpuModel::Unknown,
                "B4240V" => DpuModel::Unknown,
            }
        );
    }

    #[test]
    fn text_models_preserve_reader_owned_and_byte_inputs() {
        fn check<T: serde::de::DeserializeOwned + Serialize>(text: &str, expected: &str) {
            use serde::de::value::{
                BorrowedBytesDeserializer, Error, StrDeserializer, StringDeserializer,
            };

            let json = serde_json::to_string(text).unwrap();
            // An escape forces serde_json to pass transient text to the string visitor.
            let escaped = json.replacen(&text[..1], &format!("\\u{:04x}", text.as_bytes()[0]), 1);
            let cases = [
                (
                    "reader",
                    serde_json::from_reader::<_, T>(json.as_bytes()).map_err(|e| e.to_string()),
                ),
                (
                    "escaped",
                    serde_json::from_str::<T>(&escaped).map_err(|e| e.to_string()),
                ),
                (
                    "transient",
                    T::deserialize(StrDeserializer::<Error>::new(text)).map_err(|e| e.to_string()),
                ),
                (
                    "owned",
                    T::deserialize(StringDeserializer::<Error>::new(text.to_string()))
                        .map_err(|e| e.to_string()),
                ),
                (
                    "bytes",
                    T::deserialize(BorrowedBytesDeserializer::<Error>::new(text.as_bytes()))
                        .map_err(|e| e.to_string()),
                ),
            ];
            for (scenario, parsed) in cases {
                assert_eq!(
                    serde_json::to_string(&parsed.unwrap()).unwrap(),
                    expected,
                    "{scenario}"
                );
            }
            let error = T::deserialize(BorrowedBytesDeserializer::<Error>::new(&[0xff]))
                .err()
                .unwrap();
            let expected_error =
                String::deserialize(BorrowedBytesDeserializer::<Error>::new(&[0xff])).unwrap_err();
            assert_eq!(error.to_string(), expected_error.to_string());
        }

        check::<SerializableMacAddress>("0A:02:03:04:05:FF", r#""0A:02:03:04:05:FF""#);
        check::<crate::ib_partition::PartitionKey>("0x7ABC", r#""0x7abc""#);
        check::<crate::hardware_info::TpmEkCertificate>("AAH/", r#""AAH/""#);
        check::<crate::errors::ErrorCode>("NICO-SITEEXPLORER-145", r#""NICO-SITEEXPLORER-145""#);
        check::<crate::rack_type::RackProductFamily>(" gb400 ", r#""gb400""#);
        check::<crate::nic_firmware::NicFirmwareProfileId>("profile-v1", r#""profile-v1""#);
    }

    #[test]
    fn serialize_mac_address() {
        let mac = MacAddress::new([1, 2, 3, 4, 5, 6]);
        let serialized = serde_json::to_string(&SerializableMacAddress::from(mac)).unwrap();
        assert_eq!(serialized, "\"01:02:03:04:05:06\"");
        assert_eq!(
            serde_json::from_str::<SerializableMacAddress>(&serialized)
                .unwrap()
                .into_inner(),
            mac
        );
    }

    #[test]
    fn mac_json_errors_match_former_string_decoder() {
        #[derive(Debug)]
        struct FormerMac;

        impl<'de> Deserialize<'de> for FormerMac {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                value
                    .parse::<MacAddress>()
                    .map(|_| Self)
                    .map_err(|_| serde::de::Error::custom(format!("Invalid MAC address: {value}")))
            }
        }

        #[derive(Debug, Deserialize)]
        struct Envelope<T> {
            #[serde(rename = "mac_address")]
            _mac_address: Option<T>,
            #[serde(rename = "following")]
            _following: bool,
        }

        let json = r#"{"mac_address":"invalid","following":true}"#;
        let current = serde_json::from_str::<Envelope<SerializableMacAddress>>(json)
            .expect_err("invalid MAC should fail");
        let former = serde_json::from_str::<Envelope<FormerMac>>(json)
            .expect_err("former decoder rejects invalid MAC");
        assert_eq!(current.to_string(), former.to_string());
    }

    #[test]
    fn mac_serialization_propagates_writer_errors() {
        struct FailOnce {
            remaining: usize,
            failed: bool,
        }

        impl std::io::Write for FailOnce {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.failed {
                    return Ok(bytes.len());
                }
                if self.remaining == 0 {
                    self.failed = true;
                    return Err(std::io::Error::other("injected MAC write failure"));
                }
                let written = bytes.len().min(self.remaining);
                self.remaining -= written;
                Ok(written)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        type SerializeCase = fn(&mut dyn std::io::Write) -> serde_json::Result<()>;
        let cases: [(&str, SerializeCase); 2] = [
            ("MAC wrapper", |writer| {
                serde_json::to_writer(
                    writer,
                    &SerializableMacAddress::from(MacAddress::new([1, 2, 3, 4, 5, 6])),
                )
            }),
            ("optional explored DPU MAC", |writer| {
                serde_json::to_writer(
                    writer,
                    &crate::site_explorer::ExploredDpu {
                        bmc_ip: "192.0.2.1".parse().unwrap(),
                        host_pf_mac_address: Some(MacAddress::new([1, 2, 3, 4, 5, 6])),
                        host_chassis_id: None,
                        report: Default::default(),
                    },
                )
            }),
        ];

        for (scenario, serialize) in cases {
            let mut baseline = Vec::new();
            serialize(&mut baseline).unwrap();
            let mac_offset = baseline
                .windows(17)
                .position(|bytes| bytes == b"01:02:03:04:05:06")
                .expect("serialized MAC");
            // Fail inside the MAC, then accept later writes so a swallowed
            // error cannot be hidden by another failure at the closing quote.
            let mut writer = FailOnce {
                remaining: mac_offset + 3,
                failed: false,
            };
            let result = serialize(&mut writer);
            assert!(writer.failed, "{scenario}: failure was injected");
            let error = result.expect_err(scenario);
            assert!(error.is_io(), "{scenario}: {error}");
            assert!(
                error.to_string().contains("injected MAC write failure"),
                "{scenario}: {error}"
            );
        }
    }
}

/// Model of a DPU endpoint, including cards whose generation could not be identified.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DpuModel {
    BlueField2,
    BlueField3,
    BlueField4,
    Unknown,
}

impl DpuModel {
    fn from_generation(generation: BlueFieldGeneration) -> Self {
        match generation {
            BlueFieldGeneration::BlueField2 => Self::BlueField2,
            BlueFieldGeneration::BlueField3 => Self::BlueField3,
            BlueFieldGeneration::BlueField4 => Self::BlueField4,
        }
    }
}

impl<T> From<T> for DpuModel
where
    T: AsRef<str>,
{
    fn from(model: T) -> Self {
        match model.as_ref().to_lowercase().replace("-", " ") {
            value if value.contains("bluefield 2") => DpuModel::BlueField2,
            value if value.contains("bluefield 3") => DpuModel::BlueField3,
            _ => DpuModel::Unknown,
        }
    }
}

impl fmt::Display for DpuModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BlueField2 => "bluefield2",
            Self::BlueField3 => "bluefield3",
            Self::BlueField4 => "bluefield4",
            Self::Unknown => "unknown",
        })
    }
}
