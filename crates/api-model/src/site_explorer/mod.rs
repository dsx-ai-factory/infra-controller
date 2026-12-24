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
mod host_serial;

use std::collections::{BTreeSet, HashMap};
use std::fmt::Display;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;

use carbide_hw_identification::bluefield_bmc::{self, is_dpu_product_chassis_id};
use carbide_hw_identification::host_serial::is_compute_tray_assembly;
use carbide_network::BaseMac;
use carbide_utils::arch::CpuArchitecture;
use carbide_utils::none_if_empty::NoneIfEmpty;
use carbide_uuid::machine::{DpuMachineId, MachineId, MachineType};
use carbide_uuid::power_shelf::{PowerShelfId, PowerShelfIdSource, PowerShelfType};
use carbide_uuid::switch::{SwitchId, SwitchIdSource, SwitchType};
use chrono::{DateTime, Utc};
use config_version::ConfigVersion;
use itertools::Itertools;
use mac_address::MacAddress;
#[cfg(test)]
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use sha2::Digest;

use super::DpuModel;
use super::bmc_info::BmcInfo;
use super::hardware_info::DpuData;
use crate::errors::{ErrorCode, ErrorSubsystem, ModelError, ModelResult, OperatorError};
use crate::firmware::{Firmware, FirmwareComponentType};
use crate::hardware_info::{DmiData, HardwareInfo, HardwareInfoError};
use crate::machine::machine_id::{MissingHardwareInfo, from_hardware_info_with_type};
use crate::machine_boot_interface::{
    BootInterfaceSelectionSource, MachineBootInterface, MachineBootInterfaceTarget,
};
use crate::pci::{UefiPciOrderingKey, UefiPciOrderingKeyParseError, normalize_uefi_device_path};
use crate::power_shelf::power_shelf_id;
use crate::switch::switch_id;

/// Stands in for a field the BMC left empty, so every explored endpoint gets a
/// class an operator can key a profile to rather than no class at all.
const ABSENT_MANUFACTURER: &str = "unknown";
const ABSENT_MODEL: &str = "nomodel";

/// GB200 reports the host BMC version in this firmware inventory entry.
const GB200_HOST_BMC_INVENTORY_ID: &str = "FW_BMC_0";
/// GB200 leaves `System_0.BiosVersion` blank and reports the host BIOS here.
const GB200_HOST_BIOS_INVENTORY_ID: &str = "HGX_FW_CPU_0";

/// Derives an endpoint's hardware class from what its BMC reports about the
/// host system: manufacturer and model, joined by `_`.
///
/// The service root's vendor and product stand in for the two fields it also
/// reports, so one empty Redfish property does not sink the key. `_` cannot
/// survive normalisation, so a class name parses back into exactly two fields,
/// and since there are always two it can never collide with the reserved
/// `any`.
///
/// `ComputerSystem.SKU` is deliberately not part of the key. Redfish leaves its
/// meaning to the vendor, and vendors disagree: it is a service tag on Dell,
/// a product part number on HPE, a machine type model on Lenovo, and empty on
/// NVIDIA. Keying on it would mint a class per machine wherever it identifies
/// a unit. Hardware of one model carrying different components is told apart by
/// its attester set instead, which is measured rather than asserted.
pub fn derive_hardware_class(
    system: Option<&ComputerSystem>,
    root_vendor: Option<&str>,
    root_product: Option<&str>,
) -> String {
    let manufacturer = class_field(
        system.and_then(|system| system.manufacturer.as_deref()),
        root_vendor,
        ABSENT_MANUFACTURER,
    );
    let model = class_field(
        system.and_then(|system| system.model.as_deref()),
        root_product,
        ABSENT_MODEL,
    );
    format!("{manufacturer}_{model}")
}

/// The first source that normalises to something, or the absent marker. A field
/// of only punctuation normalises to nothing, so it falls through rather than
/// keying on an empty string.
fn class_field(preferred: Option<&str>, fallback: Option<&str>, absent: &str) -> String {
    [preferred, fallback]
        .into_iter()
        .flatten()
        .map(normalize_class_field)
        .find(|field| !field.is_empty())
        .unwrap_or_else(|| absent.to_string())
}

/// Lowercases and joins the alphanumeric runs with `-`, which collapses every
/// other character and drops leading and trailing separators.
fn normalize_class_field(value: &str) -> String {
    let mut normalized = value
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|run| !run.is_empty())
        .join("-");
    normalized.make_ascii_lowercase();
    normalized
}

/// How many explored endpoints carry one hardware class, or carry none.
#[derive(Clone, Debug, sqlx::FromRow)]
pub struct HardwareClassCount {
    pub hardware_class: Option<String>,
    pub endpoints: i64,
}

/// Filters explored endpoints by values in their exploration reports.
#[derive(Clone, Debug, Default)]
pub struct ExploredEndpointSearchFilter {
    /// Match this machine ID; `None` includes reports with any or no machine ID.
    pub machine_id: Option<MachineId>,
}

/// One member of a BMC's `ComponentIntegrity` collection: what the BMC says it
/// can attest, before any eligibility filter. `ComponentIntegrityEnabled` is
/// read-write, so a device switched off has to stay distinguishable from one
/// that is absent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ComponentIntegrityEntry {
    pub id: String,
    pub component_integrity_type: String,
    pub component_integrity_enabled: bool,
}

/// The `ComponentIntegrityType` of a member that speaks SPDM. A `TPM` member is
/// never attested.
const SPDM_INTEGRITY_TYPE: &str = "SPDM";

/// The SPDM-capable attesters one endpoint reported, and a digest identifying
/// the set. Hardware of one class carrying different attesters has different
/// digests, which is the drift pattern matching alone cannot show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttesterSet {
    pub digest: String,
    pub ids: Vec<String>,
}

impl AttesterSet {
    /// Selects the SPDM members and digests their IDs.
    ///
    /// Membership is scoped by type alone. `ComponentIntegrityEnabled` is
    /// read-write, so filtering on it would put configuration inside the
    /// identity: switching SPDM off on one GPU would read as hardware drift.
    /// Measurements are left out for the same reason, since they move with
    /// every firmware update.
    fn of(entries: &[ComponentIntegrityEntry]) -> Self {
        let ids: Vec<String> = entries
            .iter()
            .filter(|entry| entry.component_integrity_type == SPDM_INTEGRITY_TYPE)
            .map(|entry| entry.id.clone())
            .sorted()
            .collect();

        Self {
            digest: hex::encode(sha2::Sha256::digest(ids.join("\n").as_bytes())),
            ids,
        }
    }
}

/// Data that we gathered about a particular endpoint during site exploration
/// This data is stored as JSON in the Database. Therefore the format can
/// only be adjusted in a backward compatible fashion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct EndpointExplorationReport {
    /// The type of the endpoint
    pub endpoint_type: EndpointType,
    /// If the endpoint could not be explored, this contains the last error
    pub last_exploration_error: Option<EndpointExplorationError>,
    /// The time it took to explore the endpoint in the last site explorer run
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exploration_latency: Option<std::time::Duration>,
    /// Vendor as reported by Redfish
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<bmc_vendor::BMCVendor>,
    /// The Redfish service root as the BMC reported it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_root: Option<ServiceRoot>,
    /// The class [`derive_hardware_class`] derived from what the BMC reported.
    /// `None` if no exploration has recorded one for this endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_class: Option<String>,
    /// `Managers` reported by Redfish
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub managers: Vec<Manager>,
    /// ComputerSystems reported by Redfish, with the primary system first.
    /// Additional systems are ordered by ID and contain resource fields only;
    /// their linked BIOS, EthernetInterfaces, BootOptions and PCIe inventory
    /// have not been explored. Empty linked inventory does not imply absence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub systems: Vec<ComputerSystem>,
    /// `Chassis` reported by Redfish
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chassis: Vec<Chassis>,
    /// `Service` reported by Redfish
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service: Vec<Service>,
    /// The `ComponentIntegrity` collection reported by Redfish, recorded
    /// unfiltered. `None` means the BMC reported no collection, which is
    /// distinct from `Some([])` for one it reported empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component_integrities: Option<Vec<ComponentIntegrityEntry>>,
    /// Set when the BMC advertised a `ComponentIntegrity` collection that
    /// could not be fetched, so `component_integrities` is absent for want of
    /// an answer rather than because the BMC reports none. A transient BMC
    /// failure must not read as hardware losing its attesters, so the endpoint
    /// keeps the digest its last successful exploration recorded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub component_integrity_unavailable: bool,
    /// If the endpoint is a BMC that belongs to a Machine and enough data is
    /// available to calculate the `MachineId`, this field contains the `MachineId`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<MachineId>,
    /// Parsed versions, serializtion override means it will always be sorted
    #[serde(
        default,
        serialize_with = "carbide_utils::ordered_map",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub versions: HashMap<FirmwareComponentType, String>,
    /// Model, parsed out of chassis and service
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "ForgeSetupStatus"
    )]
    pub machine_setup_status: Option<MachineSetupStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure_boot_status: Option<SecureBootStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lockdown_status: Option<LockdownStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_shelf_id: Option<PowerShelfId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_id: Option<SwitchId>,
    // TODO: Remove the legacy cached position fields after release 2.5.
    /// Legacy cached position; retained for compatibility with stored reports.
    #[deprecated(note = "use rack_position() instead")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_slot_number: Option<i32>,
    /// Legacy cached position; retained for compatibility with stored reports.
    #[deprecated(note = "use rack_position() instead")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_tray_index: Option<i32>,
    /// Legacy cached position; retained for compatibility with stored reports.
    #[deprecated(note = "use rack_position() instead")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology_id: Option<i32>,
    /// Legacy cached position; retained for compatibility with stored reports.
    #[deprecated(note = "use rack_position() instead")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<i32>,
}

impl EndpointExplorationReport {
    /// Returns the system selected for endpoint identity and host management.
    /// The first entry is primary; an empty report has no primary system.
    pub fn primary_system(&self) -> Option<&ComputerSystem> {
        self.systems.first()
    }

    /// Builds a PoweredOff health alert from the primary system's power state.
    /// Transitional states are allowed during graceful power resets; additional
    /// systems do not determine the host's power health.
    pub fn power_state_alert(&self, address: IpAddr) -> Option<health_report::HealthProbeAlert> {
        let system = self.primary_system().filter(|system| {
            !matches!(
                system.power_state,
                PowerState::On | PowerState::PoweringOn | PowerState::PoweringOff
            )
        })?;
        Some(health_report::HealthProbeAlert {
            id: "PoweredOff".parse().unwrap(),
            target: Some(address.to_string()),
            in_alert_since: None,
            message: format!(
                "System \"{}\" power state is \"{:?}\"",
                system.id, system.power_state
            ),
            tenant_message: None,
            classifications: vec![health_report::HealthAlertClassification::prevent_allocations()],
        })
    }

    /// Returns the primary system model, falling back to DPU or chassis identification.
    pub fn model(&self) -> Option<String> {
        // Prefer Systems, not Chassis; at least for Lenovo, Chassis has what is more of a SKU instead of the actual model name.
        let system_with_model = self
            .primary_system()
            .filter(|system| system.model.is_some());
        Some(match system_with_model {
            Some(system) => match &system.model {
                Some(model) => model.to_owned(),
                None => {
                    return None;
                }
            },
            None if self.is_dpu() => self
                .identify_dpu()
                .map(|d| d.to_string())
                .unwrap_or_else(|| "unknown model".to_string()),
            None => match self.chassis.iter().find(|&x| x.model.is_some()) {
                Some(chassis) => chassis.model.as_ref().unwrap().to_string(),
                None => {
                    return None;
                }
            },
        })
    }

    pub fn all_mac_addresses(&self) -> Vec<MacAddress> {
        self.systems
            .iter()
            .flat_map(|s| s.ethernet_interfaces.as_slice())
            .filter_map(|e| e.mac_address)
            .chain(
                self.chassis
                    .iter()
                    .flat_map(|chassis| &chassis.network_adapters)
                    .flat_map(|adapter| adapter.port_mac_addresses.iter().copied()),
            )
            .unique()
            .collect()
    }

    /// Finds the Redfish interface id of the host ethernet interface whose MAC
    /// matches `mac`, if any. An interface that reports an empty id is treated
    /// as having none, so callers never capture an empty string as the id (which
    /// would otherwise clobber a previously stored, valid one).
    ///
    /// Used to capture the boot interface's [stable] Redfish interface id
    /// alongside its MAC, giving setup calls a second, [stable] handle to target
    /// in addition to the MAC.
    pub fn find_interface_id_for_mac(&self, mac: MacAddress) -> Option<&str> {
        self.systems
            .iter()
            .flat_map(|s| s.ethernet_interfaces.iter())
            .find(|e| e.mac_address == Some(mac))
            .and_then(|e| e.id.as_deref().none_if_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExploredEndpoint {
    /// The IP address of the endpoint we explored
    pub address: std::net::IpAddr,
    /// The data we gathered about the endpoint
    pub report: EndpointExplorationReport,
    /// The version of `report`.
    /// Will increase every time the report gets updated.
    pub report_version: ConfigVersion,
    /// State within preingestion state machine
    pub preingestion_state: PreingestionState,
    /// Indicates that preingestion is waiting for site explorer to refresh the state
    pub waiting_for_explorer_refresh: bool,
    /// Whether exploration is queued. Pending requests remain queued while suppressed.
    pub exploration_requested: bool,
    /// Last BMC Reset issued through redfish
    pub last_redfish_bmc_reset: Option<chrono::DateTime<chrono::Utc>>,
    /// Last BMC Reset issued through ipmitool
    pub last_ipmitool_bmc_reset: Option<chrono::DateTime<chrono::Utc>>,
    /// Last Reboot issued through redfish
    pub last_redfish_reboot: Option<chrono::DateTime<chrono::Utc>>,
    /// Last Powercycle issued through redfish
    pub last_redfish_powercycle: Option<chrono::DateTime<chrono::Utc>>,
    /// whether this host is allowed to power on
    pub pause_ingestion_and_poweron: bool,
    /// Flag to prevent site explorer from taking remediation actions on redfish errors
    pub pause_remediation: bool,
    /// The MAC address of the boot interface (primary interface) for this host endpoint
    pub boot_interface_mac: Option<MacAddress>,
    /// The vendor-native Redfish interface id of the boot interface, captured
    /// alongside `boot_interface_mac`. [`ExploredEndpoint::boot_interface`]
    /// returns the complete pair, while
    /// [`ExploredEndpoint::boot_interface_target`] preserves a MAC-only target.
    pub boot_interface_id: Option<String>,
}

impl Display for ExploredEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} / {}", self.address, self.report_version)
    }
}

/// How many failed probes keep an expected, never-explored endpoint in the
/// refresh-wait tier. Only failures advance the report version of a row that
/// no exploration has typed, so the version counts them.
const NEVER_EXPLORED_QUICK_RETRIES: u64 = 3;

impl ExploredEndpoint {
    /// The budget tier this endpoint competes in. `expected` says whether its
    /// BMC MAC belongs to an expected machine, switch or power shelf. An
    /// expected endpoint that no exploration has typed yet (a failed probe
    /// stores its error on a report without an endpoint type) is a refresh
    /// wait for its first [`NEVER_EXPLORED_QUICK_RETRIES`] failures whatever
    /// its preingestion state, so a declared BMC whose first probe failed is
    /// retried ahead of the routine refresh. After that it is routine, so
    /// declared hardware that is not powered on yet does not hold refresh-wait
    /// slots. An undeclared one is routine from the start: an underlay address
    /// that never answers Redfish would otherwise hold a slot for good.
    /// A BMC whose explorations timed out fewer than
    /// `timeouts_before_prevent_allocations` times in a row is a refresh wait,
    /// so it is re-explored ahead of the routine refresh to confirm or clear
    /// the timeout; once its timeouts prevent allocations it is routine again.
    pub fn exploration_tier(
        &self,
        expected: bool,
        timeouts_before_prevent_allocations: u32,
    ) -> ExplorationTier {
        if self.exploration_requested {
            ExplorationTier::Priority
        } else if (expected
            && self.report.endpoint_type == EndpointType::Unknown
            && self.report_version.version_nr() <= NEVER_EXPLORED_QUICK_RETRIES)
            || (self.waiting_for_explorer_refresh
                && self.preingestion_state.parks_for_explorer_refresh())
            || (self.report.endpoint_type == EndpointType::Bmc
                && matches!(
                    self.report.last_exploration_error,
                    Some(EndpointExplorationError::ConnectionTimeout { consecutive_count, .. })
                        if consecutive_count < timeouts_before_prevent_allocations
                ))
        {
            ExplorationTier::RefreshWait
        } else {
            ExplorationTier::Routine
        }
    }

    /// Returns the fully-populated boot interface (MAC + Redfish interface id)
    /// for this endpoint, or `None` if either part is missing.
    ///
    /// `None` means we have no complete pair yet -- e.g. the endpoint predates
    /// interface-id capture, or has only ever been reported without a resolvable
    /// interface id.
    pub fn boot_interface(&self) -> Option<MachineBootInterface> {
        MachineBootInterface::from_parts(self.boot_interface_mac, self.boot_interface_id.clone())
    }

    /// Returns the boot interface selector Site Explorer should evaluate.
    ///
    /// A complete endpoint record yields [`MachineBootInterfaceTarget::Pair`].
    /// Older records with only `boot_interface_mac` remain usable as
    /// [`MachineBootInterfaceTarget::MacOnly`]. An interface id by itself
    /// cannot identify the target and yields `None`.
    pub fn boot_interface_target(&self) -> Option<MachineBootInterfaceTarget> {
        MachineBootInterfaceTarget::from_parts(
            self.boot_interface_mac,
            self.boot_interface_id.clone(),
        )
    }

    /// find_inventory returns the first inventory entry matching the component's
    /// `current_version_reported_as`; the entry may carry no version.
    pub fn find_inventory(
        &self,
        fw_info: &Firmware,
        firmware_type: FirmwareComponentType,
    ) -> Option<&Inventory> {
        self.report
            .service
            .iter()
            .flat_map(|service| service.inventories.iter())
            .find(|inventory| fw_info.matching_version_id(&inventory.id, firmware_type))
    }

    /// find_version will locate a version number within an ExploredEndpoint
    pub fn find_version(
        &self,
        fw_info: &Firmware,
        firmware_type: FirmwareComponentType,
    ) -> Option<&String> {
        let matching_inventory = self.find_inventory(fw_info, firmware_type)?;
        tracing::debug!(
            bmc_ip_address = %self.address,
            firmware_type = ?firmware_type,
            version = ?matching_inventory.version,
            "Found matching firmware version",
        );
        matching_inventory.reported_version()
    }

    /// Returns the usable versions of every inventory entry that matches the
    /// component. Entries without a usable version (see
    /// [`Inventory::reported_version`]) are skipped, so an empty result means
    /// "nothing to compare", never "current".
    pub fn find_all_versions(
        &self,
        fw_info: &Firmware,
        firmware_type: FirmwareComponentType,
    ) -> Vec<&String> {
        let mut versions = Vec::new();

        // find all matching versions
        for service in self.report.service.iter() {
            for inventory in service.inventories.iter() {
                if fw_info.matching_version_id(&inventory.id, firmware_type)
                    && let Some(version) = inventory.reported_version()
                {
                    versions.push(version);
                };
            }
        }

        tracing::debug!(
            bmc_ip_address = %self.address,
            version_count = versions.len(),
            firmware_type = ?firmware_type,
            versions = ?versions,
            "Found firmware versions",
        );

        versions
    }

    /// Counts matching inventory entries that have no version yet. Some BMCs
    /// report a blank version for a while after an upgrade.
    pub fn matching_inventories_without_version(
        &self,
        fw_info: &Firmware,
        firmware_type: FirmwareComponentType,
    ) -> usize {
        self.report
            .service
            .iter()
            .flat_map(|service| service.inventories.iter())
            .filter(|inventory| {
                fw_info.matching_version_id(&inventory.id, firmware_type)
                    && inventory.reported_version().is_none()
            })
            .count()
    }

    pub fn has_bluefield_part_number(&self) -> bool {
        self.report.chassis.iter().any(|chassis| {
            chassis
                .part_number
                .as_ref()
                .is_some_and(|p| is_bluefield_part_number(p.trim()))
                || chassis.network_adapters.iter().any(|n| {
                    n.part_number
                        .as_ref()
                        .is_some_and(|p| is_bluefield_part_number(p.trim()))
                })
        })
    }
}

impl EndpointExplorationReport {
    /// The boot interface selection for this endpoint's explored default -- the
    /// selection Site Explorer records before any machine owns the endpoint.
    ///
    /// A declared `ExpectedInterface.primary` wins when this report has that NIC
    /// as a full pair -- its MAC present on a system ethernet interface with a
    /// non-empty Redfish interface id -- whatever its type (an integrated NIC as
    /// readily as a DPU host-PF), so the explored default agrees with the managed
    /// store's declared primary across the ownership handoff. A declared NIC
    /// whose id this report has not resolved yet falls back, alongside the
    /// no-declaration case, to the automatic pick: the lowest-PCI DPU host-PF
    /// interface.
    pub fn select_host_primary_interface(
        &self,
        explored_dpus: &[ExploredDpu],
        declared_primary: Option<MacAddress>,
    ) -> Option<HostPrimaryInterfaceSelection> {
        // A declared primary wins as long as the report has it as a full pair
        // (`find_interface_id_for_mac` scans every system ethernet interface,
        // integrated NICs included).
        if let Some(declared) = declared_primary
            && self.find_interface_id_for_mac(declared).is_some()
        {
            return Some(HostPrimaryInterfaceSelection {
                mac_address: declared,
                source: BootInterfaceSelectionSource::ExpectedMachine,
            });
        }

        let system = self.systems.first()?;

        // Gather explored DPUs mac.
        let explored_dpus_macs = explored_dpus
            .iter()
            .filter_map(|x| x.host_pf_mac_address)
            .collect::<Vec<MacAddress>>();

        // Filter PCI device names only for the interfaces which are mapped to DPU.
        // Host might have some integrated or embedded interfaces, which are not used by forge.
        // Need to ignore them.
        let interfaces = system
            .ethernet_interfaces
            .iter()
            .filter(|x| {
                if let Some(mac) = x.mac_address {
                    explored_dpus_macs.contains(&mac)
                } else {
                    false
                }
            })
            .collect::<Vec<&EthernetInterface>>();

        let interfaces = interfaces
            .into_iter()
            .map(|interface| {
                let ordering_key = interface.uefi_device_path.as_ref()?.ordering_key().ok()?;
                Some((interface, ordering_key))
            })
            .collect::<Option<Vec<_>>>()?;
        let (interface_with_min_pci, _) = interfaces
            .into_iter()
            .min_by(|(_, left), (_, right)| left.cmp(right))?;

        // If we know the bootable interface name, find the MAC address associated with it.
        interface_with_min_pci
            .mac_address
            .map(|mac_address| HostPrimaryInterfaceSelection {
                mac_address,
                source: BootInterfaceSelectionSource::RedfishUefiPci,
            })
    }
}

/// A host primary interface decision made from one Site Explorer report.
///
/// Keeping the selected MAC beside the exact input that selected it prevents a
/// later fallback or target resolution step from recording the wrong source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostPrimaryInterfaceSelection {
    /// MAC address selected as the host's primary boot interface.
    pub mac_address: MacAddress,
    /// Exact mechanism that selected `mac_address`.
    pub source: BootInterfaceSelectionSource,
}

/// Data of [`PreingestionState::UpgradeFirmwareWait`]: one firmware push that
/// the BMC accepted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpgradeFirmwareWait {
    pub task_id: String,
    pub final_version: String,
    pub upgrade_type: FirmwareComponentType,
    pub power_drains_needed: Option<u32>,
    pub firmware_number: Option<u32>,
    /// Number of failed pushes before the push that this state waits for,
    /// in the current firmware update of a component. It is 0 for the
    /// first push, and N for retry number N. Defaults to 0 so states
    /// serialized before this field existed still deserialize.
    #[serde(default)]
    pub retry_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum PreingestionState {
    Initial,
    /// Check firmware prerequisites after switch password and TLS setup. A
    /// switch whose rack profile has a firmware object starts its updates here.
    CheckFirmware,
    RecheckVersions,
    ScriptRunning,
    BfbRecoveryNeeded {
        reason: String,
        host_bmc_ip: IpAddr,
        /// DPU BMC identity captured when recovery was queued. Missing in legacy
        /// states, which must be requeued before another copy or power-off.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dpu_bmc_mac: Option<MacAddress>,
        #[serde(default)]
        pre_copy_powercycle: bool,
    },
    BfbPlatformPowercycle {
        host_bmc_ip: IpAddr,
        /// DPU BMC identity captured when recovery was queued. Missing in legacy
        /// states, which must be requeued before another copy or power-off.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dpu_bmc_mac: Option<MacAddress>,
        phase: BfbPlatformPowercyclePhase,
        #[serde(default)]
        post_install: bool,
    },
    BfbCopyInProgress {
        started_at: DateTime<Utc>,
        host_bmc_ip: IpAddr,
        /// DPU BMC identity captured when recovery was queued. Missing in legacy
        /// states, which must be requeued before another copy or power-off.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dpu_bmc_mac: Option<MacAddress>,
    },
    BfbInstallationWait {
        started_at: DateTime<Utc>,
        host_bmc_ip: IpAddr,
        /// DPU BMC identity captured when recovery was queued. Missing in legacy
        /// states, which must be requeued before another copy or power-off.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dpu_bmc_mac: Option<MacAddress>,
    },
    InitialReset {
        phase: InitialResetPhase,
        last_time: DateTime<Utc>,
    },
    /// One-shot BMC reset run immediately after `Initial` for every endpoint,
    /// so a freshly-booted BMC report is what pairing/ingestion reads. Notably
    /// refreshes GB200 host BMCs that intermittently drop a DPU from their
    /// PCIe inventory.
    InitialBMCReset {
        phase: InitialBmcResetPhase,
    },
    /// Configure site NTP servers on the BMC before checking whether its clock
    /// is synchronized. `set_at` records a successful Redfish update so the
    /// state machine can wait for the setting to take effect before checking.
    SetNtpServers {
        set_at: Option<DateTime<Utc>>,
        #[serde(default)]
        attempts: u32,
    },
    /// The firmware check found the exploration report incomplete (no host
    /// model, or a listed component without an inventory entry or version)
    /// and asked the explorer for one refreshed report. The check runs again
    /// on that report and decides on it whatever it says.
    FirmwareCheckRefreshWait,
    TimeSyncReset {
        phase: TimeSyncResetPhase,
        last_time: DateTime<Utc>,
        /// How many full reset cycles have already been attempted for this
        /// endpoint. Used to retry a transient clock failure a bounded number
        /// of times before giving up. Defaults to 0 so states serialized
        /// before this field existed still deserialize.
        #[serde(default)]
        attempt: u32,
    },

    /// RMS firmware submission or its resulting job is pending for one rack
    /// compute tray.
    ///
    /// `None` is persisted before dispatch. If NICo restarts before replacing it
    /// with the RMS job ID, the submission outcome is ambiguous and preingestion
    /// fails closed instead of submitting the update again.
    RackFirmwareUpdateWait {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend_job_id: Option<String>,
    },
    /// Rotate the initial NVOS password before firmware work and switch ingestion.
    NvosPasswordRotation {
        /// Eligibility check or the captured password operation to resume.
        rotation_state: NvosPasswordRotationState,
    },
    /// Replace switch TLS certificates after NVOS password rotation and before firmware work.
    SwitchCertificateRotation {
        rotation_state: SwitchCertificateRotationState,
    },
    /// Update switch firmware and NVOS after `CheckFirmware` submits the
    /// firmware object, in the order switch reprovisioning applies them.
    SwitchFirmwareUpdate {
        update_state: SwitchFirmwareUpdateState,
    },
    /// The fields are stored beside `state`, not in a nested object.
    UpgradeFirmwareWait(UpgradeFirmwareWait),
    ResetForNewFirmware {
        final_version: String,
        upgrade_type: FirmwareComponentType,
        power_drains_needed: Option<u32>,
        delay_until: Option<i64>,
        last_power_drain_operation: Option<PowerDrainState>,
    },
    NewFirmwareReportedWait {
        final_version: String,
        upgrade_type: FirmwareComponentType,
        previous_reset_time: Option<i64>,
    },
    RecheckVersionsAfterFailure {
        reason: String,
        /// Number of failed pushes in the current firmware update of a
        /// component, including the push that led to this state.
        #[serde(default)]
        retry_count: u32,
        /// Component of the failed push. `retry_count` counts only for a
        /// retry of the same component and `final_version`. `None` in rows
        /// stored before this field existed.
        #[serde(default)]
        upgrade_type: Option<FirmwareComponentType>,
        /// Target version of the failed push. `None` in rows stored before
        /// this field existed.
        #[serde(default)]
        final_version: Option<String>,
    },
    Failed {
        reason: String,
    },
    Complete,
}

impl PreingestionState {
    /// DPU BMC identity retained across BFB recovery phases and worker restarts.
    /// `None` denotes a legacy unbound recovery or a state outside BFB recovery.
    pub fn bfb_target_mac(&self) -> Option<MacAddress> {
        match self {
            Self::BfbRecoveryNeeded { dpu_bmc_mac, .. }
            | Self::BfbPlatformPowercycle { dpu_bmc_mac, .. }
            | Self::BfbCopyInProgress { dpu_bmc_mac, .. }
            | Self::BfbInstallationWait { dpu_bmc_mac, .. } => *dpu_bmc_mac,
            _ => None,
        }
    }

    /// Failed firmware pushes to this endpoint in the current firmware update
    /// of a component.
    pub fn failed_firmware_pushes(&self) -> u32 {
        match self {
            Self::UpgradeFirmwareWait(UpgradeFirmwareWait { retry_count, .. })
            | Self::RecheckVersionsAfterFailure { retry_count, .. } => *retry_count,
            _ => 0,
        }
    }

    /// The count of failed firmware pushes stored in this state, but only
    /// when this state is for the same component (`upgrade_type`) and target
    /// version (`final_version`). Otherwise 0, so an update of another
    /// component or to another version starts with all its retries.
    pub fn failed_firmware_pushes_for(
        &self,
        upgrade_type: FirmwareComponentType,
        final_version: &str,
    ) -> u32 {
        match self {
            Self::UpgradeFirmwareWait(UpgradeFirmwareWait {
                retry_count,
                upgrade_type: counted_type,
                final_version: counted_version,
                ..
            }) if *counted_type == upgrade_type && counted_version == final_version => *retry_count,
            Self::RecheckVersionsAfterFailure {
                retry_count,
                upgrade_type: Some(counted_type),
                final_version: Some(counted_version),
                ..
            } if *counted_type == upgrade_type && counted_version == final_version => *retry_count,
            _ => 0,
        }
    }

    /// Whether a `waiting_for_explorer_refresh` set in this state is a
    /// preingestion park that only a fresh exploration report can end. These
    /// are the states whose next step reads the report: the post-reset
    /// inventory, the firmware check's refresh wait, the version check, and
    /// the two rechecks. Preingestion never
    /// sets the flag in `Initial` or the other in-progress states; a flag there
    /// came from a failed probe or an operator error clear, and the next
    /// successful exploration lifts it. `Complete` and `Failed` waits have no
    /// preingestion consumer.
    pub fn parks_for_explorer_refresh(&self) -> bool {
        matches!(
            self,
            Self::InitialBMCReset {
                phase: InitialBmcResetPhase::WaitForExplorerRefresh,
            } | Self::FirmwareCheckRefreshWait
                | Self::RecheckVersions
                | Self::NewFirmwareReportedWait { .. }
                | Self::RecheckVersionsAfterFailure { .. }
        )
    }
}

/// The tier of the site explorer's `explorations_per_run` budget an endpoint
/// competes in. Requests sit outside the budget; the other two tiers share it
/// with the interfaces that have no endpoint yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplorationTier {
    /// An operator requested the exploration.
    Priority,
    /// The endpoint waits on its next report: it is an expected BMC whose
    /// first few probes failed, or preingestion parked it until the explorer
    /// refreshes it.
    RefreshWait,
    /// The periodic refresh of a complete report.
    Routine,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BfbPlatformPowercyclePhase {
    PowerOff,
    PowerOn,
    WaitingForDpuBmc,
}

/// Durable progress of the initial NVOS password operation before ingestion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NvosPasswordRotationState {
    /// Check whether a confirmed NVOS credential version has been recorded.
    Check,
    /// Resume the captured target independently of managed-switch rotation.
    /// `None` is persisted before dispatch and retries the same target.
    Rotate {
        /// Immutable site credential version captured before backend dispatch.
        target_version: u32,
        /// `None` precedes dispatch or retries an ambiguous outcome against the
        /// same target; `Some` retains the backend job for status polling.
        job_id: Option<String>,
    },
}

/// Durable progress of switch TLS setup before ingestion.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SwitchCertificateRotationState {
    /// Remove stale mTLS bindings over SSH. `None` submits the operation;
    /// `Some` polls the saved job. A restart before saving the ID may resubmit.
    DisableMtls { job_id: Option<String> },
    /// Install new certificates after mTLS removal completes.
    /// `None` submits the operation; `Some` polls the saved job.
    ConfigureCertificate { job_id: Option<String> },
}

/// Durable progress of switch firmware and NVOS updates before ingestion.
///
/// Each state polls its saved RMS job when `job_id` is `Some`. The firmware
/// object and NVOS image are saved as submitted before dispatch, so finding
/// one submitted without a job ID means RMS may have accepted a job that was
/// never saved; preingestion fails rather than risk a duplicate update.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SwitchFirmwareUpdateState {
    /// Apply the rack profile's firmware object (BMC, CPLD and BIOS).
    /// `CheckFirmware` saves this state with `job_id: None` just before it
    /// submits.
    FirmwareObject { job_id: Option<String> },
    /// Install the NVOS system image selected from the same firmware object.
    /// `backend_job_submitted` is saved just before submission; without it,
    /// `job_id: None` means the image has not been submitted.
    Nvos {
        job_id: Option<String>,
        backend_job_submitted: bool,
    },
    /// Verify, or restore, the rotated NVOS password once the NVOS image job
    /// ends. An install can reset the password even when RMS reports the job
    /// as failed, including a job RMS lost, so recovery runs either way.
    /// `nvos_failure` holds the image job's failure, which fails preingestion
    /// once recovery finishes. `job_id: None` submits; resubmitting the same
    /// password is safe.
    PasswordRecovery {
        job_id: Option<String>,
        nvos_failure: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InitialResetPhase {
    Start,
    BMCWasReset,
    WaitHostBoot,
}

/// Phases of the one-shot `InitialBMCReset` state. `Start { attempts }` issues
/// the BMC reset; if the BMC is reachable but the reset errors, it retries up
/// to a bound and then proceeds without the reset rather than blocking
/// ingestion. `WaitForBmc` polls until the BMC comes back; an unreachable BMC
/// keeps waiting (it is never a reason to move on). Once it returns, a fresh
/// exploration report is requested and `WaitForExplorerRefresh` waits for it so
/// the relocated checks (and downstream pairing) read the post-reset inventory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InitialBmcResetPhase {
    Start { attempts: u32 },
    WaitForBmc,
    WaitForExplorerRefresh,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TimeSyncResetPhase {
    Start,
    BMCWasReset,
    WaitHostBoot,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PowerDrainState {
    Off,
    Powercycle,
    On,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct PCIeDevice {
    pub description: Option<String>,
    pub firmware_version: Option<String>,
    pub gpu_vendor: Option<String>,
    pub id: Option<String>,
    pub manufacturer: Option<String>,
    pub name: Option<String>,
    pub part_number: Option<String>,
    pub serial_number: Option<String>,
    pub status: Option<SystemStatus>,
}

impl PCIeDevice {
    // is_bluefield returns whether the device is a Bluefield
    pub fn is_bluefield(&self) -> bool {
        let Some(part_number) = &self.part_number else {
            // TODO: maybe model this as an enum that has "Indeterminable" if there's no part number
            // but for now it's 'technically' true
            return false;
        };

        is_bluefield_part_number(part_number)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct SystemStatus {
    pub health: Option<String>,
    pub health_rollup: Option<String>,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExploredDpu {
    /// The DPUs BMC IP
    pub bmc_ip: IpAddr,
    /// The MAC address that is visible to the host (provided by the DPU)
    #[serde(with = "serialize_option_display", default)]
    pub host_pf_mac_address: Option<MacAddress>,
    /// The trimmed, nonblank host BMC `Chassis.id` associated with this DPU's
    /// serial number. Conflicting IDs leave this unset so Site Explorer can
    /// fall back to ordering by DPU serial number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_chassis_id: Option<String>,

    #[serde(skip)]
    pub report: Arc<EndpointExplorationReport>,
}

impl ExploredDpu {
    pub fn machine_id_if_valid_report(&self) -> ModelResult<DpuMachineId> {
        let Some(machine_id) = self.report.machine_id else {
            return Err(ModelError::MissingArgument("Missing Machine ID"));
        };

        if self.report.systems.is_empty() {
            return Err(ModelError::MissingArgument("Missing Systems Info"));
        }

        if self.report.chassis.is_empty() {
            return Err(ModelError::MissingArgument("Missing Chassis Info"));
        }

        if self.report.service.is_empty() {
            return Err(ModelError::MissingArgument("Missing Service Info"));
        }

        Ok(machine_id.try_into()?)
    }

    pub fn bmc_firmware_version(&self) -> Option<String> {
        self.report
            .dpu_component_version(FirmwareComponentType::Bmc)
    }

    pub fn bmc_info(&self) -> BmcInfo {
        BmcInfo {
            ip: Some(self.bmc_ip),
            mac: self
                .report
                .managers
                .first()
                .and_then(|m| m.ethernet_interfaces.first().and_then(|e| e.mac_address)),
            firmware_version: self.bmc_firmware_version(),
            ..Default::default()
        }
    }

    pub fn hardware_info(&self) -> ModelResult<HardwareInfo> {
        let serial_number = self
            .report
            .dpu_pairing_serial_number()
            .ok_or(ModelError::MissingArgument("Missing DPU serial number"))?;
        let vendor = self
            .report
            .systems
            .first()
            .and_then(|system| system.manufacturer.as_ref());
        let model = self
            .report
            .systems
            .first()
            .and_then(|system| system.model.as_ref());
        let dmi_data = self
            .report
            .create_temporary_dmi_data(serial_number, vendor, model);

        let inventory_map = self.report.get_inventory_map();

        let dpu_data = DpuData {
            factory_mac_address: self
                .host_pf_mac_address
                .ok_or(ModelError::MissingArgument("Missing base mac"))?
                .to_string(),
            part_number: self
                .report
                .chassis
                .iter()
                .filter(|chassis| is_dpu_product_chassis_id(&chassis.id))
                .find_map(chassis_part_number)
                .unwrap_or("")
                .to_string(),
            part_description: self
                .report
                .chassis
                .iter()
                .filter(|chassis| is_dpu_product_chassis_id(&chassis.id))
                .find_map(chassis_model)
                .unwrap_or("")
                .to_string(),
            firmware_version: inventory_map
                .get("DPU_NIC")
                .and_then(|value| value.version.as_deref())
                .unwrap_or_default()
                .to_string(),
            firmware_date: inventory_map
                .get("DPU_NIC")
                .and_then(|value| value.release_date.as_deref())
                .unwrap_or_default()
                .to_string(),
            ..Default::default()
        };

        Ok(HardwareInfo {
            dmi_data: Some(dmi_data),
            dpu_info: Some(dpu_data),
            machine_type: CpuArchitecture::Aarch64,
            ..Default::default()
        })
    }
}

/// A combination of DPU and host that was discovered via Site Exploration
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExploredManagedHost {
    /// The Hosts BMC IP
    pub host_bmc_ip: IpAddr,
    /// Attached DPUs
    pub dpus: Vec<ExploredDpu>,
}

impl ExploredManagedHost {
    pub fn bmc_info(&self) -> BmcInfo {
        BmcInfo {
            ip: Some(self.host_bmc_ip),
            ..Default::default()
        }
    }
}

/// Serialization methods for types which support FromStr/Display
mod serialize_option_display {
    use std::fmt::Display;
    use std::str::FromStr;

    use serde::{Deserializer, Serializer, de};

    pub(super) fn serialize<T, S>(value: &Option<T>, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: Display,
        S: Serializer,
    {
        match value {
            // MacAddress's Display ignores formatter errors; preformat so
            // serializer write failures are still returned to the caller.
            Some(value) => serializer.serialize_str(&value.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
    where
        T: FromStr,
        T::Err: Display,
        D: Deserializer<'de>,
    {
        struct OptionVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T> de::Visitor<'de> for OptionVisitor<T>
        where
            T: FromStr,
            T::Err: Display,
        {
            type Value = Option<T>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("option")
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                crate::deserialize_from_str(deserializer).map(Some)
            }
        }

        deserializer.deserialize_option(OptionVisitor(std::marker::PhantomData))
    }
}

/// That that we gathered from exploring a site
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SiteExplorationReport {
    /// Metadata about the latest site explorer run, if site explorer has run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<SiteExplorerLastRun>,
    /// The endpoints that had been explored
    pub endpoints: Vec<ExploredEndpoint>,
    /// The managed-hosts which have been explored
    pub managed_hosts: Vec<ExploredManagedHost>,
}

/// Operator-facing status for the latest site explorer run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SiteExplorerLastRun {
    /// When the run started.
    pub started_at: DateTime<Utc>,
    /// When the run finished.
    pub finished_at: DateTime<Utc>,
    /// Whether the run completed successfully.
    pub success: bool,
    /// Error string for a failed run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Failure category for a failed run, suitable for metrics and alert routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_category: Option<String>,
    /// Number of endpoint exploration attempts made during the run.
    pub endpoint_explorations: i64,
    /// Number of successful endpoint explorations during the run.
    pub endpoint_explorations_success: i64,
    /// Number of endpoint exploration errors during the run.
    pub endpoint_explorations_failed: i64,
    /// When the most recent successful run finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_successful_finished_at: Option<DateTime<Utc>>,
    /// When the most recent failed run finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failed_finished_at: Option<DateTime<Utc>>,
}

impl EndpointExplorationReport {
    /// Returns a report for an endpoint that is not reachable and could therefore
    /// not be explored
    pub fn new_with_error(e: EndpointExplorationError) -> Self {
        Self {
            endpoint_type: EndpointType::Unknown,
            last_exploration_error: Some(e),
            last_exploration_latency: None,
            managers: Vec::new(),
            systems: Vec::new(),
            chassis: Vec::new(),
            service: Vec::new(),
            component_integrities: None,
            component_integrity_unavailable: false,
            vendor: None,
            hardware_class: None,
            machine_id: None,
            versions: HashMap::default(),
            model: None,
            machine_setup_status: None,
            secure_boot_status: None,
            lockdown_status: None,
            power_shelf_id: None,
            switch_id: None,
            ..Default::default()
        }
    }

    /// The SPDM-capable attesters this report recorded, or `None` when the BMC
    /// reported no `ComponentIntegrity` collection at all.
    ///
    /// A collection reported empty, or one holding no SPDM member, is a set
    /// like any other: a tray reporting none where its peers report eight is
    /// drift worth seeing, so it gets a digest rather than being read as
    /// nothing observed.
    pub fn attester_set(&self) -> Option<AttesterSet> {
        self.component_integrities.as_deref().map(AttesterSet::of)
    }

    pub fn bluefield_operating_mode(&self) -> Option<BlueFieldOperatingMode> {
        if self.is_dpu() && !self.systems.is_empty() {
            self.systems[0].attributes.nic_mode
        } else {
            None
        }
    }

    pub fn dpu_part_number(&self) -> Option<&str> {
        if !self.is_dpu() {
            return None;
        }

        self.chassis
            .iter()
            .find(|chassis| chassis.id == "Card1")
            .and_then(chassis_part_number)
            .or_else(|| {
                // BF4 DPU BMC firmware often leaves Card1 empty and publishes the
                // product part on the integrated BMC chassis instead (POR id
                // `Bluefield_BMC` on some trays, `BlueField_BMC_0` on others).
                self.chassis
                    .iter()
                    .filter(|chassis| is_dpu_product_chassis_id(&chassis.id))
                    .find_map(chassis_part_number)
            })
    }

    /// Return `true` if the explored endpoint is a DPU
    pub fn is_dpu(&self) -> bool {
        self.primary_system().is_some_and(is_bluefield_system)
    }

    /// Return `true` if the explored endpoint is a PowerShelf.
    /// This checks if the chassis ID is /Chassis/powershelf, or,
    /// if that fails, checks to see if /Chassis/chassis has
    /// a manufacturer containing "lite-on" or "delta".
    ///
    /// TODO(chet): These are obviously workarounds for now while
    /// we work with vendors to update their BMC firmware.
    pub fn is_power_shelf(&self) -> bool {
        self.chassis.iter().any(|c| {
            c.id.to_lowercase().contains("powershelf")
                || (c.id == "chassis"
                    && c.manufacturer.as_ref().is_some_and(|m| {
                        let m = m.to_lowercase();
                        m.contains("lite-on") || m.contains("delta")
                    }))
        })
    }

    /// Return `true` if the explored endpoint is a Switch
    pub fn is_switch(&self) -> bool {
        self.chassis
            .iter()
            .any(|c| c.id.to_lowercase().contains("mgx_nvswitch_0"))
    }

    /// Return `DpuModel` if the explored endpoint is a DPU.
    /// Return `Unknown` if no DPU generation is recognized or recognized generations conflict.
    pub fn identify_dpu(&self) -> Option<DpuModel> {
        self.is_dpu().then(|| {
            bluefield_bmc::identify_generation(
                self.service_root
                    .as_ref()
                    .and_then(|root| root.product.as_deref()),
                self.chassis
                    .iter()
                    .filter_map(|chassis| Some((chassis.id.as_str(), chassis.model.as_deref()?))),
            )
            .map(DpuModel::from_generation)
            .unwrap_or(DpuModel::Unknown)
        })
    }

    pub fn create_temporary_dmi_data(
        &self,
        serial_number: &str,
        vendor: Option<&String>,
        model: Option<&String>,
    ) -> DmiData {
        let sys_vendor = if let Some(x) = vendor {
            x.to_string()
        } else {
            carbide_utils::DEFAULT_DMI_SYSTEM_MANUFACTURER.to_string()
        };
        let product_name = if let Some(x) = model {
            x.to_string()
        } else {
            carbide_utils::DEFAULT_DMI_SYSTEM_MODEL.to_string()
        };
        // For DPUs the discovered data contains enough information to
        // calculate a MachineId
        // The "Unspecified" strings are delivered as serial numbers when doing
        // inband discovery via libudev. For compatibility we have to use
        // the same values here.
        DmiData {
            product_serial: serial_number.trim().to_string(),
            chassis_serial: carbide_utils::DEFAULT_DPU_DMI_CHASSIS_SERIAL_NUMBER.to_string(),
            board_serial: carbide_utils::DEFAULT_DPU_DMI_BOARD_SERIAL_NUMBER.to_string(),
            bios_version: "".to_string(),
            sys_vendor,
            board_name: "BlueField SoC".to_string(),
            bios_date: "".to_string(),
            board_version: "".to_string(),
            product_name,
        }
    }

    fn machine_id_serial_number(&self) -> Option<&str> {
        self.systems
            .first()
            .and_then(|system| system.serial_number.as_deref().map(str::trim))
            .none_if_empty()
            .or_else(|| {
                self.is_dpu().then(|| {
                    // BF4 reports no system serial in Redfish. The stable product serial is
                    // on the product BMC chassis; use its known legacy/new IDs instead of
                    // depending on chassis collection order or unrelated component serials.
                    self.chassis
                        .iter()
                        .filter(|chassis| is_dpu_product_chassis_id(&chassis.id))
                        .find_map(|chassis| {
                            chassis
                                .serial_number
                                .as_deref()
                                .map(str::trim)
                                .none_if_empty()
                        })
                })?
            })
    }

    /// Tries to generate and store a MachineId for the discovered endpoint if
    /// enough data for generation is available
    pub fn generate_machine_id(
        &mut self,
        force_predicted_host: bool,
    ) -> ModelResult<Option<&MachineId>> {
        if let Some(serial_number) = self.machine_id_serial_number() {
            let vendor = self
                .systems
                .first()
                .and_then(|system| system.manufacturer.as_ref());
            let model = self
                .systems
                .first()
                .and_then(|system| system.model.as_ref());

            let dmi_data = self.create_temporary_dmi_data(serial_number, vendor, model);

            // Construct a HardwareInfo object specifically so that we can mint a MachineId.
            let hardware_info = HardwareInfo {
                dmi_data: Some(dmi_data),
                // This field should not be read, machine_id::from_hardware_info_with_type should not
                // need this, only the dmi_data.
                machine_type: CpuArchitecture::Unknown,
                ..Default::default()
            };

            let machine_type = if self.is_dpu() {
                MachineType::Dpu
            } else if force_predicted_host {
                MachineType::PredictedHost
            } else {
                return Ok(None);
            };

            let machine_id = from_hardware_info_with_type(&hardware_info, machine_type)
                .map_err(|e| ModelError::HardwareInfo(HardwareInfoError::MissingHardwareInfo(e)))?;

            Ok(Some(self.machine_id.insert(machine_id)))
        } else {
            Err(ModelError::HardwareInfo(
                HardwareInfoError::MissingHardwareInfo(MissingHardwareInfo::Serial),
            ))
        }
    }

    /// Tries to generate and store a MachineId for the discovered endpoint if
    /// enough data for generation is available
    pub fn generate_power_shelf_id(&mut self) -> ModelResult<Option<&PowerShelfId>> {
        let chassis = self.chassis.first().unwrap();
        let serial_number = chassis.inventory_serial_number().unwrap_or_default();
        let manufacturer = chassis.manufacturer.as_deref().unwrap_or_default();
        let model = chassis.model.as_deref().unwrap_or_default();

        let power_shelf_type = PowerShelfType::Rack; //TODO Check later if we need to support other types
        let power_shelf_source = PowerShelfIdSource::ProductBoardChassisSerial;

        let power_shelf_id = power_shelf_id::from_hardware_info_with_type(
            serial_number,
            manufacturer,
            model,
            power_shelf_source,
            power_shelf_type,
        )
        .map_err(|_e| {
            ModelError::HardwareInfo(HardwareInfoError::MissingHardwareInfo(
                MissingHardwareInfo::Serial,
            ))
        })?;

        Ok(Some(self.power_shelf_id.insert(power_shelf_id)))
    }

    /// Returns whether `chassis` reports a serial number usable for switch ID
    /// generation.
    ///
    /// The serial is trimmed first; an empty or whitespace-only serial and the
    /// literal `"NA"` are all treated the same as a missing serial because some
    /// switch BMCs return these placeholders in error situations (see
    /// [`switch_id::from_hardware_info_with_type`]). Rejecting them here lets
    /// chassis selection fall through to a subsystem that reports a real serial.
    fn is_switch_chassis_valid(chassis: &Chassis) -> bool {
        matches!(
            chassis.inventory_serial_number(),
            Some(serial) if !serial.is_empty() && serial != "NA"
        )
    }

    /// Returns the chassis reported under the `id` subsystem (matched
    /// case-insensitively) only when it carries a serial number usable for
    /// switch ID generation, per [`Self::is_switch_chassis_valid`].
    fn query_switch_chassis_subsystem(&self, id: &str) -> Option<&Chassis> {
        let id = id.to_lowercase();
        self.chassis
            .iter()
            .find(|c| c.id.to_lowercase() == id)
            .filter(|c| Self::is_switch_chassis_valid(c))
    }

    /// Returns the discovered switch chassis used for hardware identity.
    /// Missing, blank, and `"NA"` serials are excluded.
    pub fn switch_chassis(&self) -> Option<&Chassis> {
        // On GB200 (N5200_LD) the switch serial is reported by the
        // `MGX_NVSwitch_0` chassis. On Vera Rubin (N6100_LD) that chassis
        // reports `"NA"` and the usable serial is surfaced by `Chassis_0`
        // instead, so fall back to it when the primary chassis has no valid
        // serial.
        self.query_switch_chassis_subsystem("mgx_nvswitch_0")
            .or_else(|| self.query_switch_chassis_subsystem("chassis_0"))
    }

    //TODO: refactor for common code with generate_power_shelf_id
    /// Tries to generate and store a SwitchId from the discovered chassis identity.
    pub fn generate_switch_id(&mut self) -> ModelResult<Option<SwitchId>> {
        let chassis = self.switch_chassis().ok_or(ModelError::HardwareInfo(
            HardwareInfoError::MissingHardwareInfo(MissingHardwareInfo::Serial),
        ))?;

        let serial_number = chassis.inventory_serial_number();
        let manufacturer = chassis.manufacturer.as_deref().unwrap_or("NVIDIA");
        let model = "Switch";

        if let Some(serial_number) = serial_number {
            let switch_type = SwitchType::NvLink;
            let switch_source = SwitchIdSource::ProductBoardChassisSerial;

            let switch_id = switch_id::from_hardware_info_with_type(
                serial_number,
                manufacturer,
                model,
                switch_source,
                switch_type,
            )
            .map_err(|_e| {
                ModelError::HardwareInfo(HardwareInfoError::MissingHardwareInfo(
                    MissingHardwareInfo::Serial,
                ))
            })?;
            self.switch_id = Some(switch_id);
            Ok(self.switch_id)
        } else {
            Err(ModelError::HardwareInfo(
                HardwareInfoError::MissingHardwareInfo(MissingHardwareInfo::Serial),
            ))
        }
    }

    pub fn get_inventory_map(&self) -> HashMap<&str, &Inventory> {
        self.service
            .iter()
            .find(|s| s.id == *"FirmwareInventory")
            .map(|s| {
                s.inventories
                    .iter()
                    .map(|i| (i.id.as_str(), i))
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default()
    }

    /// Returns a non-blank version from one exact firmware inventory entry.
    fn firmware_inventory_version(&self, inventory_id: &str) -> Option<&str> {
        self.service
            .iter()
            .find(|service| service.id == "FirmwareInventory")
            .and_then(|service| {
                service
                    .inventories
                    .iter()
                    .find(|inventory| inventory.id == inventory_id)
            })
            .and_then(|inventory| inventory.version.as_deref())
            .map(str::trim)
            .filter(|version| !version.is_empty())
    }

    /// BMC firmware observed from the standard entry or GB200's host BMC entry.
    pub fn observed_host_bmc_version(&self) -> Option<&str> {
        self.firmware_inventory_version("BMC")
            .or_else(|| self.firmware_inventory_version(GB200_HOST_BMC_INVENTORY_ID))
    }

    /// Host BIOS/UEFI version observed on the `System_0` resource.
    pub fn system_bios_version(&self) -> Option<&str> {
        self.systems
            .iter()
            .find(|system| system.id == "System_0")
            .and_then(|system| system.bios_version.as_deref())
            .map(str::trim)
            .filter(|version| !version.is_empty())
    }

    /// Host BIOS observed from `System_0` or GB200's firmware inventory fallback.
    pub fn observed_host_bios_version(&self) -> Option<&str> {
        self.system_bios_version()
            .or_else(|| self.firmware_inventory_version(GB200_HOST_BIOS_INVENTORY_ID))
    }

    pub fn dpu_component_version(&self, component: FirmwareComponentType) -> Option<String> {
        match component {
            FirmwareComponentType::Bmc => self.dpu_bmc_version(),
            FirmwareComponentType::Uefi => self.dpu_uefi_version(),
            _ => None,
        }
    }

    pub fn dpu_bmc_version(&self) -> Option<String> {
        Some(
            self.get_inventory_map()
                .iter()
                // BF3 exposes BMC firmware as inventory id "BMC_Firmware"; BF4
                // uses exactly "BlueField_FW_BMC_0". Matching the full BF4 id
                // (via `ends_with`) excludes unrelated components — including
                // "FW_BMC_0_x" / "FW_BMC_01" and any other id merely ending in
                // "FW_BMC_0". Both ids are unique per report, so `find` selects
                // the single BMC firmware entry unambiguously.
                .find(|s| s.0.contains("BMC_Firmware") || s.0.ends_with("BlueField_FW_BMC_0"))
                .and_then(|value| value.1.version.as_deref())
                .unwrap_or("0")
                .to_lowercase()
                .replace("bf-", "")
                .replace("bf4-", ""),
        )
    }

    pub fn dpu_uefi_version(&self) -> Option<String> {
        self.get_inventory_map()
            .get("DPU_UEFI")
            .and_then(|value| value.version.clone())
    }

    pub fn parse_versions(&mut self, fw_info: &Firmware) -> Vec<FirmwareComponentType> {
        let mut not_found = Vec::new();
        for fwtype in fw_info.components.keys() {
            if let Some(current) = fw_info.find_version(self, *fwtype) {
                self.versions.insert(*fwtype, current);
            } else {
                not_found.push(*fwtype)
            }
        }
        not_found
    }

    /// Computes rack position from normalized inventory without BMC requests.
    /// Chassis values take precedence over the canonical HGX GPU's position per field.
    /// Deprecated cached fields supply values missing from older reports' inventory.
    #[allow(deprecated)] // Read cached fields only as a compatibility fallback.
    pub fn rack_position(&self) -> RackPosition {
        let processor = self
            .systems
            .iter()
            .find(|system| system.id == "HGX_Baseboard_0")
            .and_then(|system| {
                system
                    .processors
                    .iter()
                    .flatten()
                    .find(|processor| processor.id == "GPU_0")
            });
        RackPosition {
            physical_slot_number: self
                .chassis
                .iter()
                .find_map(|chassis| chassis.physical_slot_number)
                .or_else(|| processor.and_then(|processor| processor.physical_slot_number))
                .or(self.physical_slot_number),
            compute_tray_index: self
                .chassis
                .iter()
                .find_map(|chassis| chassis.compute_tray_index)
                .or_else(|| processor.and_then(|processor| processor.compute_tray_index))
                .or(self.compute_tray_index),
            topology_id: self
                .chassis
                .iter()
                .find_map(|chassis| chassis.topology_id)
                .or(self.topology_id),
            revision_id: self
                .chassis
                .iter()
                .find_map(|chassis| chassis.revision_id)
                .or(self.revision_id),
        }
    }

    /// Fills report position fields from collected inventory, preserving existing values.
    // TODO: Remove this compatibility method after release 2.5.
    #[deprecated(note = "use rack_position() to compute position without mutating the report")]
    #[allow(deprecated)] // Retain the legacy mutation contract for existing callers.
    pub fn parse_position_info(&mut self) {
        let position = self.rack_position();
        self.physical_slot_number = self.physical_slot_number.or(position.physical_slot_number);
        self.compute_tray_index = self.compute_tray_index.or(position.compute_tray_index);
        self.topology_id = self.topology_id.or(position.topology_id);
        self.revision_id = self.revision_id.or(position.revision_id);
    }
}

/// Describes errors that might have been encountered during exploring an endpoint
#[derive(thiserror::Error, PartialEq, Eq, Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "Type", rename_all = "PascalCase")]
pub enum EndpointExplorationError {
    /// site-explorer timed out sending a request (or getting a response) from
    /// this endpoint, either due to connectivity issues to the destination IP,
    /// or the destination port [being up but] not responding in a timely
    /// matter. This is ultimately tripped by a reqwest is_timeout error in
    /// the current implementation. For cases where the destination IP *is*
    /// reachable, but the  port is not listening, see ConnectionRefused.
    #[error("site-explorer timed out communicating with the endpoint: {details:?}")]
    #[serde(rename_all = "PascalCase")]
    ConnectionTimeout {
        details: String,
        /// Explorations in a row that timed out, including this one.
        #[serde(default)]
        consecutive_count: u32,
    },
    /// The connection to the configured endpoint was refused. This indicates
    /// that site-explorer probably has connectivity to the target IP (unless
    /// a network device in the path is sending an RST), and is able to positively
    /// confirm the endpoint is not listening on the target port (which probably
    /// means no Redfish API is being exposed), OR, can ALSO mean there was a TLS
    /// handshake failure (since reqwest is_connect errors capture TLS handshake
    /// errors as well). A more common example here is if site-explorer is
    /// [unknowingly] exploring a yet-unpaired DPU, and the IP it is attempting
    /// to explore happens to be the DPU admin IP. Since the admin/host side of
    /// a DPU doesn't expose a Redfish API, you will see ConnectionRefused. This
    /// is ultimately tripped by a reqwest is_connect error in the current
    /// implementation.
    #[error("the connection to the endpoint was refused: {details:?}")]
    #[serde(rename_all = "PascalCase")]
    ConnectionRefused { details: String },
    /// Some other generic error happened while attempting to connect
    /// and make a request (or receive a response) from the endpoint
    /// which was not otherwise handled by connection timeout or
    /// connection refused handlers.
    #[error("the endpoint was not reachable due to a generic network issue: {details:?}")]
    #[serde(rename_all = "PascalCase")]
    Unreachable { details: Option<String> },
    /// A Redfish variant we don't support, typically a new vendor
    #[error("redfish vendor '{vendor}' not supported")]
    UnsupportedVendor { vendor: String },
    /// A generic redfish error. No additional details are available
    #[error(
        "error while performing redfish request: {details}: {response_body:?} (response code: {response_code:?})"
    )]
    #[serde(rename_all = "PascalCase")]
    RedfishError {
        details: String,
        response_body: Option<String>,
        response_code: Option<u16>,
    },
    /// The endpoint returned a 401 Unauthorized or 403 Forbidden Status
    #[error("unauthorized: {details}")]
    #[serde(rename_all = "PascalCase")]
    Unauthorized {
        details: String,
        response_body: Option<String>,
        response_code: Option<u16>,
    },
    #[error("missing credential {key}")]
    MissingCredentials {
        #[serde(default)]
        key: String,
        cause: String,
    },
    #[error("secrets engine error occurred: {cause}")]
    SecretsEngineError {
        #[serde(default)]
        cause: String,
    },
    #[error("failed setting credential {key}: {cause}")]
    SetCredentials { key: String, cause: String },
    /// Deprecated. Replaced by `RedfishError`.
    /// This field just exists here until site-explorer updates existing records
    #[error("endpoint is not a BMC with redfish support at the specified URI")]
    MissingRedfish { uri: Option<String> },
    /// The BMC's Redfish ServiceRoot (`/redfish/v1`) did not yield a vendor we
    /// recognize. `observed` is the raw vendor string we read from the root —
    /// the `Vendor` field, falling back to the first `Oem` key. `None` means the
    /// BMC reported neither, which is commonly transient while the BMC is still
    /// initializing/syncing (exploration will retry). `Some(value)` means the BMC
    /// reported a vendor we don't support yet — `value` is what it sent.
    #[error(
        "BMC ServiceRoot (/redfish/v1) did not report a recognized vendor (observed vendor/oem = {observed:?}); an empty value usually means the BMC is still initializing and exploration will retry"
    )]
    MissingVendor {
        #[serde(default)]
        observed: Option<String>,
    },
    #[error(
        "site explorer will not explore this endpoint to avoid lockout: it could not login previously"
    )]
    AvoidLockout,
    /// An error which is not further detailed
    #[error("error: {details}")]
    #[serde(rename_all = "PascalCase")]
    Other { details: String },

    /// A known, intermittent HTTP 403 from the firmware-inventory endpoint on
    /// DGX H100 BMCs ("Viking" is the internal code name). The variant name is
    /// kept for backward-compatible serialization of stored reports; new
    /// operator-facing text uses the real product name.
    #[error("DGX H100 firmware inventory request was forbidden: {details}")]
    #[serde(rename_all = "PascalCase")]
    VikingFWInventoryForbiddenError {
        details: String,
        response_body: Option<String>,
        response_code: Option<u16>,
    },

    /// Missing DPU BIOS attributes; retained for reading stored exploration errors.
    #[error("invalid redfish response for DPU BIOS: {details}")]
    #[serde(rename_all = "PascalCase")]
    InvalidDpuRedfishBiosResponse {
        details: String,
        response_body: Option<String>,
        response_code: Option<u16>,
    },

    /// An intermittent unauthorized error that occurred even when site-wide
    /// credentials are already set. This is a transient error that should be
    /// retried rather than triggering AvoidLockout behavior.
    /// After `consecutive_count` reaches the threshold, escalates to regular Unauthorized.
    #[error("intermittent unauthorized error (attempt {consecutive_count}): {details}")]
    #[serde(rename_all = "PascalCase")]
    IntermittentUnauthorized {
        details: String,
        response_body: Option<String>,
        response_code: Option<u16>,
        #[serde(default)]
        consecutive_count: u32,
    },
}

impl EndpointExplorationError {
    pub const INVALID_DPU_REDFISH_BIOS_RESPONSE_CODE: ErrorCode =
        ErrorCode::nico(ErrorSubsystem::Dpu, 134);
    pub const INVALID_DPU_REDFISH_BIOS_RESPONSE_MITIGATION: &'static str = "During DPU initialization, the machine controller retries BIOS setup and may restart \
         the DPU to recover missing BIOS attributes. If the error persists, check DPU firmware \
         and BMC health.";

    pub fn is_unauthorized(&self) -> bool {
        matches!(self, EndpointExplorationError::Unauthorized { .. })
            || matches!(self, EndpointExplorationError::AvoidLockout)
    }

    pub fn is_unreachable(&self) -> bool {
        matches!(
            self,
            EndpointExplorationError::ConnectionTimeout { .. }
                | EndpointExplorationError::ConnectionRefused { .. }
                | EndpointExplorationError::Unreachable { .. }
        )
    }

    pub fn is_redfish(&self) -> bool {
        matches!(self, EndpointExplorationError::RedfishError { .. })
            || matches!(
                self,
                EndpointExplorationError::InvalidDpuRedfishBiosResponse { .. }
            )
    }

    /// Returns the consecutive count if this is an IntermittentUnauthorized error.
    pub fn intermittent_unauthorized_count(&self) -> Option<u32> {
        match self {
            EndpointExplorationError::IntermittentUnauthorized {
                consecutive_count, ..
            } => Some(*consecutive_count),
            _ => None,
        }
    }
}

impl OperatorError for EndpointExplorationError {
    fn operator_error_code(&self) -> ErrorCode {
        // Most variants use Site Explorer codes; the DPU BIOS variant below
        // keeps its existing DPU-specific code.
        use ErrorSubsystem::SiteExplorer;
        match self {
            EndpointExplorationError::ConnectionTimeout { .. } => {
                ErrorCode::nico(SiteExplorer, 100)
            }
            EndpointExplorationError::ConnectionRefused { .. } => {
                ErrorCode::nico(SiteExplorer, 101)
            }
            EndpointExplorationError::Unreachable { .. } => ErrorCode::nico(SiteExplorer, 102),
            EndpointExplorationError::UnsupportedVendor { .. } => {
                ErrorCode::nico(SiteExplorer, 120)
            }
            EndpointExplorationError::MissingRedfish { .. } => ErrorCode::nico(SiteExplorer, 121),
            EndpointExplorationError::MissingVendor { .. } => ErrorCode::nico(SiteExplorer, 122),
            EndpointExplorationError::RedfishError { .. } => ErrorCode::nico(SiteExplorer, 130),
            EndpointExplorationError::VikingFWInventoryForbiddenError { .. } => {
                ErrorCode::nico(SiteExplorer, 131)
            }
            EndpointExplorationError::Unauthorized { .. } => ErrorCode::nico(SiteExplorer, 140),
            EndpointExplorationError::MissingCredentials { .. } => {
                ErrorCode::nico(SiteExplorer, 141)
            }
            EndpointExplorationError::SecretsEngineError { .. } => {
                ErrorCode::nico(SiteExplorer, 142)
            }
            EndpointExplorationError::SetCredentials { .. } => ErrorCode::nico(SiteExplorer, 143),
            EndpointExplorationError::AvoidLockout => ErrorCode::nico(SiteExplorer, 144),
            EndpointExplorationError::IntermittentUnauthorized { .. } => {
                ErrorCode::nico(SiteExplorer, 145)
            }
            EndpointExplorationError::Other { .. } => ErrorCode::nico(SiteExplorer, 199),
            EndpointExplorationError::InvalidDpuRedfishBiosResponse { .. } => {
                Self::INVALID_DPU_REDFISH_BIOS_RESPONSE_CODE
            }
        }
    }

    fn operator_mitigation(&self) -> Option<&'static str> {
        match self {
            EndpointExplorationError::ConnectionTimeout { .. }
            | EndpointExplorationError::ConnectionRefused { .. }
            | EndpointExplorationError::Unreachable { .. } => Some(
                "Verify endpoint network reachability and that the BMC Redfish service is listening.",
            ),
            EndpointExplorationError::UnsupportedVendor { .. }
            | EndpointExplorationError::MissingVendor { .. } => Some(
                "Confirm the endpoint's BMC vendor and model are listed in the NICo Hardware \
                 Compatibility List \
                 (https://docs.nvidia.com/infra-controller/documentation/reference/hardware-compatibility-list); \
                 an unsupported or unidentified BMC cannot be explored.",
            ),
            EndpointExplorationError::Unauthorized { .. }
            | EndpointExplorationError::MissingCredentials { .. }
            | EndpointExplorationError::SecretsEngineError { .. }
            | EndpointExplorationError::SetCredentials { .. }
            | EndpointExplorationError::AvoidLockout => Some(
                "Set or correct this endpoint's BMC credentials with \
                 `PUT /v2/org/{org}/nico/credential/bmc` or \
                 `nicocli bmc-credential create`, then re-explore it with \
                 `nico-admin-cli site-explorer refresh <bmc-ip>`.",
            ),
            EndpointExplorationError::IntermittentUnauthorized { .. } => Some(
                "Transient: site explorer retries automatically on its next run (~2 min), or \
                 force one now with `nico-admin-cli site-explorer refresh <bmc-ip>`. If \
                 unauthorized responses persist across runs, correct the BMC credentials with \
                 `PUT /v2/org/{org}/nico/credential/bmc` or \
                 `nicocli bmc-credential create`.",
            ),
            EndpointExplorationError::InvalidDpuRedfishBiosResponse { .. } => {
                Some(Self::INVALID_DPU_REDFISH_BIOS_RESPONSE_MITIGATION)
            }
            EndpointExplorationError::VikingFWInventoryForbiddenError { .. } => Some(
                "No immediate action needed: site explorer treats this DGX H100 \
                 firmware-inventory response as transient and retries on its next run (~2 min). \
                 Force one now with `nico-admin-cli site-explorer refresh <bmc-ip>` if needed. \
                 For general DGX H100/H200 Redfish API information, see \
                 https://docs.nvidia.com/dgx/dgxh100-user-guide/redfish-api-supp.html.",
            ),
            _ => None,
        }
    }
}

/// The type of the endpoint
#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub enum EndpointType {
    Bmc,
    #[default]
    Unknown,
}

#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ComputerSystemAttributes {
    pub nic_mode: Option<BlueFieldOperatingMode>,
    pub is_infinite_boot_enabled: Option<bool>,
}

/// `ComputerSystem` definition. Matches redfish definition
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ComputerSystem {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ethernet_interfaces: Vec<EthernetInterface>,
    pub id: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub serial_number: Option<String>,
    #[serde(default)]
    pub attributes: ComputerSystemAttributes,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pcie_devices: Vec<PCIeDevice>,
    /// Requested processor inventory; `None` when processor discovery was not requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processors: Option<Vec<Processor>>,
    #[serde(default, deserialize_with = "base_mac_deserialize")]
    pub base_mac: Option<BaseMac>,
    #[serde(default)]
    pub power_state: PowerState,
    pub sku: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_order: Option<BootOrder>,
    /// Version reported by the Redfish `ComputerSystem.BiosVersion` property.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bios_version: Option<String>,
    /// SSH port for the system's Redfish serial-console service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_console_ssh_port: Option<u16>,
    /// IPMI SOL port for the managed system, when reported by Redfish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_console_ipmi_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_number: Option<String>,
}

/// Minimal processor inventory with position normalized by the explorer.
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Processor {
    /// Redfish resource identifier within its computer system.
    pub id: String,
    /// Processor model reported by Redfish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Nonnegative tray slot number extracted by the explorer when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_slot_number: Option<i32>,
    /// Nonnegative compute tray index extracted by the explorer when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_tray_index: Option<i32>,
}

/// Rack position derived from the collected chassis and processor inventory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RackPosition {
    pub physical_slot_number: Option<i32>,
    pub compute_tray_index: Option<i32>,
    pub topology_id: Option<i32>,
    pub revision_id: Option<i32>,
}

pub fn base_mac_deserialize<'a, D>(deserializer: D) -> Result<Option<BaseMac>, D::Error>
where
    D: Deserializer<'a>,
{
    let optional_value: Option<String> = Option::deserialize(deserializer)?;
    Ok(optional_value.and_then(|v| v.parse().ok()))
}

impl ComputerSystem {
    pub fn check_serial_number(&self, expected_serial_number: &str) -> bool {
        match self.serial_number {
            Some(ref serial_number) => serial_number == expected_serial_number,
            None => false,
        }
    }

    pub fn check_sku(&self, expected_sku: &str) -> bool {
        match self.sku {
            Some(ref sku) => sku == expected_sku,
            None => false,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum PowerState {
    Off,
    #[default]
    On,
    PoweringOff,
    PoweringOn,
    Paused,
    Hibernating,
    Sleeping,
    Unknown,
}

/// The Redfish `ServiceRoot` fields that identify a BMC.
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ServiceRoot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    /// Keys of the `Oem` object, for example `Ami` or `Dell`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub oem_keys: Vec<String>,
}

/// `Manager` definition. Matches redfish definition
#[derive(Clone, Default, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Manager {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ethernet_interfaces: Vec<EthernetInterface>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipmi_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_version: Option<String>,
}

/// `EthernetInterface` definition. Matches redfish definition
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct EthernetInterface {
    pub description: Option<String>,
    pub id: Option<String>,
    pub interface_enabled: Option<bool>,
    // We want to store as MACAddress in topology data (tbh I don't actually
    // know why, maybe it's fine if we store it as MacAddress), but there are
    // cases where the input data is MacAddress, so we'll allow MacAddress
    // as or MACAddress as inputs, but always serialize out to MACAddress.
    #[serde(
        rename = "MACAddress",
        alias = "MacAddress",
        deserialize_with = "carbide_network::deserialize_optional_mlx_mac"
    )]
    pub mac_address: Option<MacAddress>,

    /// Redfish `LinkStatus` as reported by the BMC (e.g. LinkUp, LinkDown, NoLink).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_status: Option<String>,

    pub uefi_device_path: Option<UefiDevicePath>,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
pub struct UefiDevicePath(String);

impl UefiDevicePath {
    fn ordering_key(&self) -> Result<UefiPciOrderingKey, UefiPciOrderingKeyParseError> {
        UefiPciOrderingKey::from_normalized_uefi_path(&self.0)
    }
}

impl FromStr for UefiDevicePath {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        normalize_uefi_device_path(s)
            .map(UefiDevicePath)
            .map_err(|error| format!("could not parse PCI device path {s}: {error}"))
    }
}

/// Inventory fields from one member of a Redfish chassis Assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ChassisAssembly {
    /// Redfish member ID within this chassis's Assembly.
    pub member_id: String,
    /// Name of the FRU as reported by the BMC.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Model of this assembly member.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Serial number reported on this member.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
}

/// `Chassis` definition. Matches redfish definition
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Chassis {
    pub id: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub part_number: Option<String>,
    /// SerialNumber on the chassis resource. Older reports may contain the compute-tray serial here.
    pub serial_number: Option<String>,
    /// Redfish `SKU` of the chassis, as reported. Absent in older reports.
    #[serde(default, rename = "SKU", skip_serializing_if = "Option::is_none")]
    pub sku: Option<String>,
    /// Assembly members collected for this chassis, in BMC order. Absent in older reports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assemblies: Vec<ChassisAssembly>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_adapters: Vec<NetworkAdapter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_slot_number: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_tray_index: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topology_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<i32>,
}

impl Chassis {
    /// Serial used for inventory matching and the RPC view. For reports without
    /// assembly inventory, the saved chassis serial already provides the fallback.
    pub fn inventory_serial_number(&self) -> Option<&str> {
        self.assemblies
            .iter()
            .find(|assembly| is_compute_tray_assembly(&self.id, assembly.model.as_deref()))
            .and_then(|assembly| assembly.serial_number.as_deref())
            .map(str::trim)
            .none_if_empty()
            .or_else(|| self.serial_number.as_deref().map(str::trim))
    }
}

/// Chassis ID prefix that NVIDIA HMCs use for GPU module chassis, such as `HGX_GPU_0`.
pub const GPU_CHASSIS_ID_PREFIX: &str = "HGX_GPU_";

/// Serial number and Redfish `SKU` of one GPU chassis in a stored exploration report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuChassisSku {
    /// `None` when the chassis reports no serial number.
    pub serial_number: Option<String>,
    /// `None` when the chassis reports no SKU, a blank one, or `NA`.
    pub sku: Option<String>,
}

impl GpuChassisSku {
    /// Builds the SKU view of a chassis whose ID starts with [`GPU_CHASSIS_ID_PREFIX`].
    ///
    /// Returns `None` for a chassis without a model: Vera Rubin NVL72 BMCs list an
    /// extra `HGX_GPU_*` chassis that has a SKU but no model and is not a GPU.
    /// Degraded boards report the SKU `NA`, which is treated as no SKU.
    pub fn from_reported(
        serial_number: Option<String>,
        model: Option<&str>,
        sku: Option<String>,
    ) -> Option<Self> {
        model.filter(|model| !model.trim().is_empty())?;
        Some(Self {
            serial_number,
            sku: sku.filter(|sku| {
                let sku = sku.trim();
                !sku.is_empty() && !sku.eq_ignore_ascii_case("NA")
            }),
        })
    }

    /// Returns the SKU of the host-discovered GPU with `gpu_serial`.
    ///
    /// A GPU board can carry several GPUs under one serial, so a serial can match
    /// several GPU chassis. The SKU is returned only when every match reports the
    /// same value; no match, a match without a SKU, or matches that disagree
    /// return `None`. GB200 and GB300 boards report different SKUs for the two
    /// GPUs that share a serial, so their GPUs get `None`; see [`Self::distinct_skus`].
    pub fn sku_for_gpu_serial<'a>(gpu_chassis: &'a [Self], gpu_serial: &str) -> Option<&'a str> {
        let gpu_serial = gpu_serial.trim();
        if gpu_serial.is_empty() {
            return None;
        }
        let mut skus = gpu_chassis
            .iter()
            .filter(|chassis| chassis.serial_number.as_deref().map(str::trim) == Some(gpu_serial))
            .map(|chassis| chassis.sku.as_deref());
        let sku = skus.next()??;
        skus.all(|other| other == Some(sku)).then_some(sku)
    }

    /// Returns the distinct SKUs that `gpu_chassis` report, sorted. Empty when
    /// none reports a SKU.
    pub fn distinct_skus(gpu_chassis: &[Self]) -> Vec<String> {
        gpu_chassis
            .iter()
            .filter_map(|chassis| chassis.sku.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

/// `NetworkAdapter` definition. Matches redfish definition
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct NetworkAdapter {
    pub id: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    #[serde(rename = "PartNumber")]
    pub part_number: Option<String>,
    #[serde(rename = "SerialNumber")]
    pub serial_number: Option<String>,
    /// MAC addresses reported by the `Port` resources contained by this
    /// adapter.
    ///
    /// These remain attached to the adapter that reported them so callers can
    /// apply their own interface-selection policy without fabricating
    /// `ComputerSystem.EthernetInterfaces` inventory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub port_mac_addresses: Vec<MacAddress>,
}

/// `SecureBootStatus` definition.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct SecureBootStatus {
    pub is_enabled: bool,
}

/// `LockdownStatus` definition. Matches redfish definition
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct LockdownStatus {
    pub status: InternalLockdownStatus,
    pub message: String,
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
pub enum InternalLockdownStatus {
    Enabled,
    Partial,
    #[default]
    Disabled,
}

/// `Service` definition. Matches redfish definition
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Service {
    pub id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inventories: Vec<Inventory>,
}

/// `Inventory` definition. Matches redfish definition
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct Inventory {
    pub id: String,
    pub description: Option<String>,
    pub version: Option<String>,
    pub release_date: Option<String>,
    /// The drive this entry reports, set only on entries that exploration
    /// created from a Redfish Storage drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<DriveIdentity>,
}

/// The drive behind a firmware inventory entry created from Redfish Storage.
/// Host firmware configuration selects drive components by `model`.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct DriveIdentity {
    /// The drive's Redfish `Model`, trimmed. Its form depends on the BMC: some
    /// report the part number alone (`KCD8DPUG15T3` on Lenovo XCC), some add
    /// the vendor (`SAMSUNG MZTL63T8HFLT-00AW7` on GB200), and Dell reports
    /// its own name (`Dell Ent NVMe CM6 RI 1.92TB`).
    pub model: String,
    /// The drive's Redfish `MediaType` (`SSD`, `HDD` or `SMR`), for reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

impl Inventory {
    /// The version Redfish reported for this entry, if it is usable. An
    /// absent, empty or whitespace-only `Version` means the BMC does not know
    /// it (some BMCs report `"    "` for devices they cannot read), so it must
    /// compare neither equal nor unequal to a desired version.
    pub fn reported_version(&self) -> Option<&String> {
        self.version
            .as_ref()
            .filter(|version| !version.trim().is_empty())
    }
}

/// The result of one Redfish machine-setup check.
///
/// Differences can come from the backend or from Explorer comparing inventory
/// with NICo policy. An unsupported boot check is a difference, not readiness.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct MachineSetupStatus {
    pub is_done: bool,
    pub diffs: Vec<MachineSetupDiff>,
    /// The logical boot-interface target NICo asked the backend to assess.
    ///
    /// Site Explorer's IPv4 adapter records the supplied target even when the firmware order
    /// is unavailable or the platform checks only the network boot group. The
    /// target is the probe input, not proof that the NIC was first. For example,
    /// NvRedfish can match by MAC while the report retains the requested `Pair`.
    /// IPv6 boot-order verification is unsupported: the report includes a setup
    /// difference and leaves the target unset. Raw Explorer reports also leave
    /// it unset, as do probes without a target and reports predating target capture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluated_boot_interface: Option<MachineBootInterfaceTarget>,
}

/// `BootOrder` definition.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct BootOrder {
    pub boot_order: Vec<BootOption>,
}

/// `MachineSetupDiff` definition. Matches redfish definition
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct MachineSetupDiff {
    pub key: String,
    pub expected: String,
    pub actual: String,
}

/// `BootOption` definition.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize, Clone)]
#[serde(rename_all = "PascalCase")]
pub struct BootOption {
    pub display_name: String,
    pub id: String,
    pub boot_option_enabled: Option<bool>,
    pub uefi_device_path: Option<String>,
}

/// Whether a found/explored machine is in the set of expected machines,
/// currently defined by the expected_machines table in the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum MachineExpectation {
    #[default]
    NotApplicable,
    Unexpected,
    Expected,
}

impl Display for MachineExpectation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotApplicable => write!(f, "na"),
            Self::Unexpected => write!(f, "unexpected"),
            Self::Expected => write!(f, "expected"),
        }
    }
}

impl From<bool> for MachineExpectation {
    fn from(b: bool) -> Self {
        match b {
            true => MachineExpectation::Expected,
            false => MachineExpectation::Unexpected,
        }
    }
}

impl From<Option<bool>> for MachineExpectation {
    fn from(b: Option<bool>) -> Self {
        match b {
            None => MachineExpectation::NotApplicable,
            Some(true) => MachineExpectation::Expected,
            _ => MachineExpectation::Unexpected,
        }
    }
}

/// The operating mode reported by a BlueField device.
///
/// This is observed hardware state, not the policy NICo applies to the host;
/// see [`crate::expected_machine::HostDpuPolicy`] for the desired behavior.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum BlueFieldOperatingMode {
    #[serde(rename = "DpuMode", alias = "Dpu")]
    Dpu,
    #[serde(rename = "NicMode", alias = "Nic")]
    Nic,
}

impl Display for BlueFieldOperatingMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

/// Lenovo part numbers reported for the NVIDIA BlueField-3 VPI QSFP112 2P 200G
/// PCIe Gen5 x16 DPU, in lowercase:
/// - `sn37b36732`: ThinkSystem SR675 V3
///   (<https://windows-server.lenovo.com/repo/2024_05/html/SR675V3_7D9Q_7D9R-Windows_Server_2019.html>)
/// - `sn37c16116`: ThinkSystem SR650 V4
const LENOVO_BF3_DPU_PART_NUMBERS: &[&str] = &["sn37b36732", "sn37c16116"];

// returns true if the part number is for a Bluefield-3 DPU
pub fn is_bf3_dpu_part_number(part_number: &str) -> bool {
    let normalized_part_number = part_number.trim().to_lowercase();
    // prefix matching for BlueField-3 DPUs (https://docs.nvidia.com/networking/display/bf3dpu)
    normalized_part_number.starts_with("900-9d3b6")
        || LENOVO_BF3_DPU_PART_NUMBERS.contains(&normalized_part_number.as_str())
}

// returns true if the part number is for a Bluefield-3 SuperNIC
pub fn is_bf3_supernic_part_number(part_number: &str) -> bool {
    let normalized_part_number = part_number.trim().to_lowercase();
    // prefix matching for BlueField-3 SuperNICs (https://docs.nvidia.com/networking/display/bf3dpu)
    normalized_part_number.starts_with("900-9d3b4")
        || normalized_part_number.starts_with("900-9d3d4")
}

// returns true if the part number is for a Bluefield-2
pub fn is_bf2_dpu_part_number(part_number: &str) -> bool {
    let normalized_part_number = part_number.trim().to_lowercase();
    // prefix matching for BlueField-2 DPU (https://docs.nvidia.com/nvidia-bluefield-2-ethernet-dpu-user-guide.pdf)
    normalized_part_number.starts_with("mbf2")
}

pub fn is_bf4_dpu_part_number(part_number: &str) -> bool {
    let normalized_part_number = part_number.to_lowercase();
    normalized_part_number.starts_with("900-9d4b4")
        || normalized_part_number.starts_with("900-9d4a4")
}

/// Whether the Redfish ComputerSystem identifies a BlueField endpoint.
pub fn is_bluefield_system(system: &ComputerSystem) -> bool {
    bluefield_bmc::is_bluefield_system_id(&system.id)
}

fn chassis_part_number(chassis: &Chassis) -> Option<&str> {
    chassis
        .part_number
        .as_deref()
        .map(str::trim)
        .none_if_empty()
}

fn chassis_model(chassis: &Chassis) -> Option<&str> {
    chassis
        .model
        .as_deref()
        .map(str::trim)
        .none_if_empty()
        .filter(|model| !model.eq_ignore_ascii_case("n/a"))
}

// returns true if the passed in string is a BlueField part number
pub fn is_bluefield_part_number(part_number: &str) -> bool {
    let normalized_part_number = part_number.trim().to_lowercase();
    normalized_part_number.contains("bluefield")
        || is_bf3_dpu_part_number(&normalized_part_number)
        // prefix matching for BlueField-3 SuperNICs (https://docs.nvidia.com/networking/display/bf3dpu)
        || is_bf3_supernic_part_number(&normalized_part_number)
        // prefix matching for BlueField-2 DPU (https://docs.nvidia.com/nvidia-bluefield-2-ethernet-dpu-user-guide.pdf)
        // TODO (sp): should we be matching on all the individual models listed ("MBF2M516C-CECOT", .. etc)
        || is_bf2_dpu_part_number(&normalized_part_number)
        || is_bf4_dpu_part_number(&normalized_part_number)
}

/// The kind of BlueField/Mellanox device, classified from its Redfish part number.
///
/// The part number identifies the card's factory SKU, not the mode it is
/// operating in: `900-9D3B6` is a BlueField-3 DPU product, while `900-9D3B4`
/// and `900-9D3D4` are BlueField-3 SuperNIC products that ship running as
/// NICs. Reconfiguring a card between DPU and NIC mode (the DPU BMC's
/// `Mode.Set` action) does not change its part number -- a flipped `900-9D3B6`
/// still classifies as [`MlxDeviceKind::Bf3DpuMode`] here. For the mode a
/// device is actually operating in, read [`ExploredMlxDevice::nic_mode`],
/// which comes from the DPU's own BMC.
///
/// The `*Mode` variant names are frozen: they mirror the wire enum from when
/// this classification was believed to track the operating mode.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum MlxDeviceKind {
    /// BlueField-3 SuperNIC (part number `900-9D3B4...`).
    Bf3NicMode,
    /// BlueField-3 DPU (part number `900-9D3B6...`).
    Bf3DpuMode,
    /// BlueField-3 SuperNIC (part number `900-9D3D4...`).
    Bf3SuperNic,
    /// BlueField-2 DPU (part number `MBF2...`).
    Bf2Dpu,
    /// A BlueField we recognized but could not pin to a known part-number prefix.
    Unknown,
}

impl MlxDeviceKind {
    /// Classifies a device by its Redfish part number, returning
    /// [`MlxDeviceKind::Unknown`] for a BlueField whose part number matches no
    /// known prefix (or is absent).
    pub fn from_part_number(part_number: Option<&str>) -> Self {
        let Some(part_number) = part_number else {
            return Self::Unknown;
        };
        let part_number = part_number.trim().to_lowercase();
        // `is_bf3_supernic_part_number` deliberately groups `900-9d3b4` and
        // `900-9d3d4`; here we keep them apart because the wire enum
        // distinguishes the two SuperNIC SKU families.
        if is_bf3_dpu_part_number(&part_number) {
            Self::Bf3DpuMode
        } else if part_number.starts_with("900-9d3b4") {
            Self::Bf3NicMode
        } else if part_number.starts_with("900-9d3d4") {
            Self::Bf3SuperNic
        } else if part_number.starts_with("mbf2") {
            Self::Bf2Dpu
        } else {
            Self::Unknown
        }
    }
}

impl Display for MlxDeviceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            // Both SuperNIC SKU families render under NVIDIA's product name;
            // the part number alongside is the discriminator.
            Self::Bf3NicMode | Self::Bf3SuperNic => "BlueField-3 SuperNIC",
            Self::Bf3DpuMode => "BlueField-3 DPU",
            Self::Bf2Dpu => "BlueField-2 DPU",
            Self::Unknown => "Unknown",
        };
        write!(f, "{label}")
    }
}

/// A Mellanox/BlueField device surfaced from site exploration.
///
/// This is the explored counterpart to scout's live `MlxDeviceReport`: it is
/// derived from a host BMC's Redfish PCIe inventory -- already captured during
/// site exploration -- so it reports a device's NIC firmware, part number and
/// serial even for a BlueField in NIC mode, whose Arm OS is down and so cannot
/// report any of that over its own management channel. A single host exploration
/// report can produce several of these (a machine commonly holds one or two DPUs
/// and up to eight SuperNICs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExploredMlxDevice {
    /// The BMC IP of the host the device was found under.
    pub host_bmc_ip: IpAddr,
    /// The host's `MachineId`, once it has been ingested far enough to derive one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<MachineId>,
    /// The device kind, classified from its part number.
    pub device_kind: MlxDeviceKind,
    /// Redfish PCIe device id / slot (e.g. `188-0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pcie_id: Option<String>,
    /// Manufacturer part number (e.g. `900-9D3B4-00EN-EA0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_number: Option<String>,
    /// Board serial number (e.g. `MT2403X00984`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
    /// The NIC firmware version currently installed (e.g. `32.42.1000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_version: Option<String>,
    /// The long device description as reported by Redfish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The BMC IP of the device's own DPU endpoint, set when the device's serial
    /// matches a DPU we have explored. This is the address to target for a
    /// firmware push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpu_bmc_ip: Option<IpAddr>,
    /// The DPU's authoritative operating mode, read from its own Redfish endpoint
    /// when matched. This is the mode the card is running in right now;
    /// `device_kind` is its factory SKU, and the two legitimately differ for a
    /// DPU reconfigured to run as a NIC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nic_mode: Option<BlueFieldOperatingMode>,
}

impl EndpointExplorationReport {
    /// Projects this report's Redfish PCIe inventory into [`ExploredMlxDevice`]s --
    /// one per BlueField/Mellanox device, with its part number, NIC firmware and
    /// serial. `dpu_bmc_ip`/`nic_mode` are left unset here; they are filled by
    /// [`collect_explored_mlx_devices`] once a device is matched to its DPU endpoint.
    pub fn explored_mlx_devices(&self, host_bmc_ip: IpAddr) -> Vec<ExploredMlxDevice> {
        self.systems
            .iter()
            .flat_map(|system| system.pcie_devices.iter())
            .filter(|device| device.is_bluefield())
            .map(|device| ExploredMlxDevice {
                host_bmc_ip,
                machine_id: self.machine_id,
                device_kind: MlxDeviceKind::from_part_number(device.part_number.as_deref()),
                pcie_id: device.id.clone(),
                part_number: device.part_number.clone(),
                serial_number: device.serial_number.clone(),
                firmware_version: device.firmware_version.clone(),
                description: device.description.clone(),
                dpu_bmc_ip: None,
                nic_mode: None,
            })
            .collect()
    }

    /// Whether this report's Redfish PCIe inventory holds any BlueField/Mellanox
    /// device -- i.e. whether it would yield any [`ExploredMlxDevice`].
    pub fn has_bluefield_devices(&self) -> bool {
        self.systems
            .iter()
            .flat_map(|system| system.pcie_devices.iter())
            .any(|device| device.is_bluefield())
    }

    /// The (trimmed, non-empty) serial numbers of the BlueField devices in this
    /// report's PCIe inventory -- the keys used to match each device to its DPU
    /// endpoint, the same serials [`collect_explored_mlx_devices`] joins on.
    pub fn bluefield_device_serials(&self) -> Vec<String> {
        self.systems
            .iter()
            .flat_map(|system| system.pcie_devices.iter())
            .filter(|device| device.is_bluefield())
            .filter_map(|device| device.serial_number.as_deref())
            .map(str::trim)
            .filter(|serial| !serial.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Serial key used to join a DPU BMC endpoint to the same DPU as reported by
    /// its host BMC.
    pub fn dpu_pairing_serial_number(&self) -> Option<&str> {
        if !self.is_dpu() {
            return None;
        }

        self.systems
            .first()
            .and_then(|system| system.serial_number.as_deref())
            .map(str::trim)
            .none_if_empty()
            .or_else(|| {
                // BF4 Redfish does not currently expose the product serial or
                // DPU/NIC mode on the system object. The stable product serial
                // lives on the product BMC chassis and matches the serial the
                // host BMC reports for the PCIe/network-adapter device.
                self.chassis
                    .iter()
                    .filter(|chassis| is_dpu_product_chassis_id(&chassis.id))
                    .find_map(|chassis| {
                        chassis
                            .serial_number
                            .as_deref()
                            .map(str::trim)
                            .none_if_empty()
                    })
            })
    }
}

/// DPU BMCs keyed by pairing serial. A present key with no endpoint is ambiguous.
pub type DpuEndpointsBySerial<'a> = HashMap<&'a str, Option<&'a ExploredEndpoint>>;

/// Retains ambiguous serials without associating them with a specific BMC.
pub fn index_dpu_endpoints_by_serial<'a>(
    endpoints: impl IntoIterator<Item = &'a ExploredEndpoint>,
) -> DpuEndpointsBySerial<'a> {
    let mut index = DpuEndpointsBySerial::new();
    for ep in endpoints {
        if let Some(serial) = ep.report.dpu_pairing_serial_number() {
            index
                .entry(serial)
                .and_modify(|endpoint| *endpoint = None)
                .or_insert(Some(ep));
        }
    }
    index
}

/// Builds the [`ExploredMlxDevice`] view across a set of explored endpoints.
///
/// Host endpoints contribute their BlueField PCIe devices; DPU endpoints are
/// indexed by serial so each device can be matched back to the DPU's own BMC --
/// yielding the DPU BMC IP to target for an upgrade and the authoritative NIC
/// mode. A device whose DPU BMC we have not (yet) explored still appears, just
/// without those two fields. This is the same serial correlation site
/// exploration already uses to attach DPUs to their hosts.
pub fn collect_explored_mlx_devices(endpoints: &[ExploredEndpoint]) -> Vec<ExploredMlxDevice> {
    let dpu_by_serial = index_dpu_endpoints_by_serial(endpoints);

    endpoints
        .iter()
        // Project from host endpoints; a DPU's own BMC reports no meaningful PCIe
        // inventory, and shouldn't list itself as a host-side device.
        .filter(|ep| !ep.report.is_dpu())
        .flat_map(|ep| ep.report.explored_mlx_devices(ep.address))
        .map(|mut device| {
            if let Some(dpu_ep) = device
                .serial_number
                .as_deref()
                .map(str::trim)
                .none_if_empty()
                .and_then(|serial| dpu_by_serial.get(serial).copied().flatten())
            {
                device.dpu_bmc_ip = Some(dpu_ep.address);
                device.nic_mode = dpu_ep.report.bluefield_operating_mode();
            }
            device
        })
        .collect()
}

#[cfg(test)]
mod explored_mlx_device_tests {
    use super::*;

    fn endpoint(address: &str, report: EndpointExplorationReport) -> ExploredEndpoint {
        ExploredEndpoint {
            address: address.parse().unwrap(),
            report,
            report_version: ConfigVersion::new(1),
            preingestion_state: PreingestionState::Initial,
            waiting_for_explorer_refresh: false,
            exploration_requested: false,
            last_redfish_bmc_reset: None,
            last_ipmitool_bmc_reset: None,
            last_redfish_reboot: None,
            last_redfish_powercycle: None,
            pause_remediation: false,
            boot_interface_mac: None,
            boot_interface_id: None,
            pause_ingestion_and_poweron: false,
        }
    }

    fn pcie(part: &str, fw: &str, serial: &str, id: &str) -> PCIeDevice {
        PCIeDevice {
            description: Some(format!("NVIDIA BlueField-3 {part}")),
            firmware_version: Some(fw.to_string()),
            gpu_vendor: None,
            id: Some(id.to_string()),
            manufacturer: Some("Nvidia".to_string()),
            name: Some("Network Device".to_string()),
            part_number: Some(part.to_string()),
            serial_number: Some(serial.to_string()),
            status: None,
        }
    }

    fn dpu_report_with_card1_part_number(part_number: Option<&str>) -> EndpointExplorationReport {
        EndpointExplorationReport {
            systems: vec![ComputerSystem {
                id: "Bluefield".to_string(),
                ..Default::default()
            }],
            chassis: vec![Chassis {
                id: "Card1".to_string(),
                model: Some("BlueField-3 DPU".to_string()),
                part_number: part_number.map(str::to_string),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn dpu_report_with_bf4_bmc_chassis(
        bmc_chassis_id: &str,
        bmc_part_number: &str,
    ) -> EndpointExplorationReport {
        EndpointExplorationReport {
            systems: vec![ComputerSystem {
                id: if bmc_chassis_id == "BlueField_BMC_0" {
                    "BlueField_0".to_string()
                } else {
                    "Bluefield".to_string()
                },
                ..Default::default()
            }],
            chassis: vec![
                Chassis {
                    id: "Card1".to_string(),
                    ..Default::default()
                },
                Chassis {
                    id: bmc_chassis_id.to_string(),
                    part_number: Some(bmc_part_number.to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn missing_vendor_decodes_legacy_unit_variant() {
        // Records written before `observed` was added are stored as the bare
        // internally-tagged unit form. They must still deserialize, defaulting
        // `observed` to None.
        let legacy: EndpointExplorationError =
            serde_json::from_str(r#"{"Type":"MissingVendor"}"#).expect("legacy form must decode");
        assert_eq!(
            legacy,
            EndpointExplorationError::MissingVendor { observed: None }
        );
    }

    #[test]
    fn missing_vendor_round_trips_with_observed() {
        // New records carry the observed Vendor/Oem string and round-trip.
        let with_observed = EndpointExplorationError::MissingVendor {
            observed: Some("SomeNewVendor".to_string()),
        };
        let json = serde_json::to_string(&with_observed).expect("serialize");
        let decoded: EndpointExplorationError = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, with_observed);

        // And the absent case round-trips too.
        let absent = EndpointExplorationError::MissingVendor { observed: None };
        let json = serde_json::to_string(&absent).expect("serialize");
        let decoded: EndpointExplorationError = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, absent);
    }

    #[test]
    fn dpu_part_number_reads_card1_part_number() {
        assert_eq!(
            dpu_report_with_card1_part_number(Some("900-9D3B6-00CV-AA0")).dpu_part_number(),
            Some("900-9D3B6-00CV-AA0")
        );
        assert_eq!(
            dpu_report_with_card1_part_number(Some("900-9D3B6-00CV-AA0   ")).dpu_part_number(),
            Some("900-9D3B6-00CV-AA0")
        );
        assert_eq!(
            dpu_report_with_card1_part_number(None).dpu_part_number(),
            None
        );
        assert_eq!(
            dpu_report_with_card1_part_number(Some("   ")).dpu_part_number(),
            None
        );
    }

    #[test]
    fn dpu_part_number_falls_back_to_dpu_bmc_chassis_when_card1_empty() {
        const VR_BF4_PART: &str = "900-9D4A4-00CB-TS4";
        assert_eq!(
            dpu_report_with_bf4_bmc_chassis("Bluefield_BMC", VR_BF4_PART).dpu_part_number(),
            Some(VR_BF4_PART)
        );
        assert_eq!(
            dpu_report_with_bf4_bmc_chassis("BlueField_BMC_0", VR_BF4_PART).dpu_part_number(),
            Some(VR_BF4_PART)
        );
        let mut report = dpu_report_with_card1_part_number(Some("900-9D3B6-00CV-AA0"));
        report.chassis.push(Chassis {
            id: "Bluefield_BMC".to_string(),
            part_number: Some(VR_BF4_PART.to_string()),
            ..Default::default()
        });
        assert_eq!(
            report.dpu_part_number(),
            Some("900-9D3B6-00CV-AA0"),
            "Card1 part number must win when present"
        );
    }

    #[test]
    fn recognizes_legacy_and_new_bluefield_system_ids() {
        let system = |id: &str| ComputerSystem {
            id: id.to_string(),
            ..Default::default()
        };
        assert!(is_bluefield_system(&system("Bluefield")));
        assert!(is_bluefield_system(&system("BlueField_0")));
        assert!(!is_bluefield_system(&system("Bluefield_0")));
    }

    #[test]
    fn new_bf4_ids_use_bmc_chassis_for_identity_and_pairing() {
        const SERIAL: &str = "MT2610604VN4";
        let mut report = dpu_report_with_bf4_bmc_chassis("BlueField_BMC_0", "900-9D4A4-00CB-TS4");
        let bmc_chassis = report
            .chassis
            .iter_mut()
            .find(|chassis| chassis.id == "BlueField_BMC_0")
            .unwrap();
        bmc_chassis.serial_number = Some(SERIAL.to_string());
        bmc_chassis.model = Some("B4240".to_string());

        assert_eq!(report.identify_dpu(), Some(DpuModel::BlueField4));
        assert_eq!(report.machine_id_serial_number(), Some(SERIAL));
        assert_eq!(report.dpu_pairing_serial_number(), Some(SERIAL));
    }

    #[test]
    fn is_bf4_dpu_part_number_matches_vera_rubin_sku() {
        assert!(is_bf4_dpu_part_number("900-9D4B4-CWAA-TSA"));
        assert!(is_bf4_dpu_part_number("900-9D4A4-00CB-TS4"));
        assert!(is_bluefield_part_number("900-9D4A4-00CB-TS4"));
        assert!(!is_bf4_dpu_part_number("900-9D3B6-00CV-AA0"));
    }

    #[test]
    fn classifies_bluefield_kind_by_part_number() {
        struct Case {
            name: &'static str,
            part_number: Option<&'static str>,
            expected: MlxDeviceKind,
        }
        let cases = [
            Case {
                name: "bf3 nic mode",
                part_number: Some("900-9D3B4-00EN-EA0"),
                expected: MlxDeviceKind::Bf3NicMode,
            },
            Case {
                name: "bf3 dpu mode",
                part_number: Some("900-9D3B6-00CV-AA0"),
                expected: MlxDeviceKind::Bf3DpuMode,
            },
            Case {
                name: "bf3 supernic",
                part_number: Some("900-9D3D4-00EN-HA0_Ax"),
                expected: MlxDeviceKind::Bf3SuperNic,
            },
            Case {
                name: "bf2 dpu",
                part_number: Some("MBF2H516A-CENOT"),
                expected: MlxDeviceKind::Bf2Dpu,
            },
            Case {
                name: "lenovo-branded bf3 dpu",
                part_number: Some("SN37B36732"),
                expected: MlxDeviceKind::Bf3DpuMode,
            },
            Case {
                name: "lenovo-branded bf3 dpu with trailing spaces",
                part_number: Some("SN37B36732   "),
                expected: MlxDeviceKind::Bf3DpuMode,
            },
            Case {
                name: "lenovo sr650 v4 bf3 dpu",
                part_number: Some("SN37C16116"),
                expected: MlxDeviceKind::Bf3DpuMode,
            },
            Case {
                name: "serial-like lenovo prefix",
                part_number: Some("SN37B36732XYZ"),
                expected: MlxDeviceKind::Unknown,
            },
            Case {
                name: "bluefield without a known prefix",
                part_number: Some("NVIDIA BlueField mystery board"),
                expected: MlxDeviceKind::Unknown,
            },
            Case {
                name: "absent part number",
                part_number: None,
                expected: MlxDeviceKind::Unknown,
            },
        ];
        for case in cases {
            assert_eq!(
                MlxDeviceKind::from_part_number(case.part_number),
                case.expected,
                "{}",
                case.name
            );
        }
        assert!(is_bf3_dpu_part_number(" SN37B36732 "));
        assert!(!is_bf3_dpu_part_number("SN37B36732XYZ"));
    }

    #[test]
    fn projects_pcie_inventory_and_joins_dpu_by_serial() {
        // A host that reports a NIC-mode DPU (outdated FW) and a native SuperNIC.
        let host = endpoint(
            "192.0.2.20",
            EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                systems: vec![ComputerSystem {
                    pcie_devices: vec![
                        pcie("900-9D3B4-00EN-EA0", "32.38.1002", "MT2403X00984", "188-0"),
                        pcie(
                            "900-9D3D4-00EN-HA0_Ax",
                            "32.42.1000",
                            "MT2403X09999",
                            "204-0",
                        ),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        // The NIC-mode DPU's own BMC endpoint, keyed by the matching serial.
        let dpu = endpoint(
            "192.0.2.50",
            EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                systems: vec![ComputerSystem {
                    id: "Bluefield".to_string(),
                    serial_number: Some("MT2403X00984".to_string()),
                    attributes: ComputerSystemAttributes {
                        nic_mode: Some(BlueFieldOperatingMode::Nic),
                        ..Default::default()
                    },
                    ..Default::default()
                }],
                chassis: vec![Chassis {
                    id: "Card1".to_string(),
                    model: Some("NVIDIA BlueField 3".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );

        let mut devices = collect_explored_mlx_devices(&[host, dpu]);
        devices.sort_by(|a, b| a.pcie_id.cmp(&b.pcie_id));
        assert_eq!(devices.len(), 2, "only the host's two BlueField devices");

        let nic_dpu = &devices[0];
        assert_eq!(nic_dpu.device_kind, MlxDeviceKind::Bf3NicMode);
        assert_eq!(nic_dpu.part_number.as_deref(), Some("900-9D3B4-00EN-EA0"));
        assert_eq!(nic_dpu.firmware_version.as_deref(), Some("32.38.1002"));
        assert_eq!(nic_dpu.serial_number.as_deref(), Some("MT2403X00984"));
        assert_eq!(nic_dpu.host_bmc_ip, "192.0.2.20".parse::<IpAddr>().unwrap());
        // matched to its DPU endpoint by serial
        assert_eq!(
            nic_dpu.dpu_bmc_ip,
            Some("192.0.2.50".parse::<IpAddr>().unwrap())
        );
        assert_eq!(nic_dpu.nic_mode, Some(BlueFieldOperatingMode::Nic));

        let supernic = &devices[1];
        assert_eq!(supernic.device_kind, MlxDeviceKind::Bf3SuperNic);
        // no DPU endpoint matched this serial, so the join fields stay unset
        assert_eq!(supernic.dpu_bmc_ip, None);
        assert_eq!(supernic.nic_mode, None);
    }

    #[test]
    fn projects_bf4_and_joins_dpu_by_bluefield_bmc_chassis_serial() {
        const BF4_SERIAL: &str = "MT020000000003";
        let host = endpoint(
            "192.0.2.20",
            EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                systems: vec![ComputerSystem {
                    pcie_devices: vec![pcie(
                        "900-9D4B4-CWAA-TSA",
                        "82.48.0802",
                        BF4_SERIAL,
                        "mat_2",
                    )],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let dpu = endpoint(
            "192.0.2.50",
            EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                systems: vec![ComputerSystem {
                    id: "Bluefield".to_string(),
                    // BF4 leaves the system serial unset; the stable product
                    // serial used for host pairing is on the Bluefield_BMC
                    // chassis below.
                    serial_number: None,
                    ..Default::default()
                }],
                chassis: vec![Chassis {
                    id: "Bluefield_BMC".to_string(),
                    serial_number: Some(BF4_SERIAL.to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );

        let devices = collect_explored_mlx_devices(&[host, dpu]);
        assert_eq!(devices.len(), 1);

        let bf4 = &devices[0];
        assert_eq!(bf4.device_kind, MlxDeviceKind::Unknown);
        assert_eq!(bf4.part_number.as_deref(), Some("900-9D4B4-CWAA-TSA"));
        assert_eq!(bf4.serial_number.as_deref(), Some(BF4_SERIAL));
        assert_eq!(bf4.dpu_bmc_ip, Some("192.0.2.50".parse().unwrap()));
        // BF4 does not currently expose DPU/NIC mode through Redfish; missing
        // mode must not prevent the serial join.
        assert_eq!(bf4.nic_mode, None);
    }

    #[test]
    fn serial_join_skips_empty_and_ambiguous_serials() {
        let dpu = |addr: &str, serial: &str| {
            endpoint(
                addr,
                EndpointExplorationReport {
                    endpoint_type: EndpointType::Bmc,
                    systems: vec![ComputerSystem {
                        id: "Bluefield".to_string(),
                        serial_number: Some(serial.to_string()),
                        attributes: ComputerSystemAttributes {
                            nic_mode: Some(BlueFieldOperatingMode::Nic),
                            ..Default::default()
                        },
                        ..Default::default()
                    }],
                    chassis: vec![Chassis {
                        id: "Card1".to_string(),
                        model: Some("NVIDIA BlueField 3".to_string()),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
        };
        // Host reports one device with an empty serial and one whose serial is
        // claimed by two different DPU endpoints.
        let host = endpoint(
            "192.0.2.20",
            EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                systems: vec![ComputerSystem {
                    pcie_devices: vec![
                        pcie("900-9D3B4-00EN-EA0", "32.38.1002", "", "188-0"),
                        pcie("900-9D3B4-00EN-EA0", "32.38.1002", "DUP123", "204-0"),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );

        let devices = collect_explored_mlx_devices(&[
            host,
            dpu("192.0.2.50", "DUP123"),
            dpu("192.0.2.51", "DUP123"),
        ]);

        // Both devices project, but neither joins: the empty serial is skipped and
        // the duplicated "DUP123" serial is ambiguous.
        assert_eq!(devices.len(), 2);
        for device in &devices {
            assert_eq!(device.dpu_bmc_ip, None);
            assert_eq!(device.nic_mode, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{
        Case, Check, check_cases, check_values, scenarios, value_scenarios,
    };
    use serde_json::json;

    use super::*;
    use crate::firmware::FirmwareComponent;
    use crate::machine::machine_id::from_hardware_info;

    #[test]
    fn bfb_target_identity_survives_serialization() {
        let mac: MacAddress = "02:00:00:00:84:76".parse().unwrap();
        let cases = [
            ("bfbrecoveryneeded", serde_json::json!({"reason": "test"})),
            (
                "bfbplatformpowercycle",
                serde_json::json!({"phase": "poweroff"}),
            ),
            (
                "bfbcopyinprogress",
                serde_json::json!({"started_at": "2026-10-31T00:00:00Z"}),
            ),
            (
                "bfbinstallationwait",
                serde_json::json!({"started_at": "2026-10-31T00:00:00Z"}),
            ),
        ]
        .into_iter()
        .map(|(state, extra)| Check {
            scenario: state,
            input: (state, extra),
            expect: (None, Some(mac), true),
        });
        check_values(cases, |(state, extra)| {
            let mut stored = serde_json::json!({"state": state, "host_bmc_ip": "192.0.2.200"});
            stored
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let legacy: PreingestionState = serde_json::from_value(stored.clone()).unwrap();
            stored["dpu_bmc_mac"] = serde_json::to_value(mac).unwrap();
            let pinned: PreingestionState = serde_json::from_value(stored).unwrap();
            let restored: PreingestionState =
                serde_json::from_str(&serde_json::to_string(&pinned).unwrap()).unwrap();
            (
                legacy.bfb_target_mac(),
                restored.bfb_target_mac(),
                restored == pinned,
            )
        });
    }

    /// The stored JSON of the firmware retry states is a contract with the
    /// rows in the database. A row stored before the states kept a count
    /// still loads, with a count of 0. A row with a count loads, and the
    /// code writes back exactly the same JSON. A change of the Rust shape of
    /// these variants must keep this test green without an edit to the JSON.
    #[test]
    fn firmware_retry_states_keep_their_stored_json() {
        // input: the stored row; expect: (the JSON the code writes, the count)
        check_values(
            [
                Check {
                    scenario: "upgrade wait stored before the count existed",
                    input: json!({
                        "state": "upgradefirmwarewait",
                        "task_id": "0",
                        "final_version": "1.0",
                        "upgrade_type": "bmc",
                        "power_drains_needed": null,
                        "firmware_number": 0,
                    }),
                    expect: (
                        json!({
                            "state": "upgradefirmwarewait",
                            "task_id": "0",
                            "final_version": "1.0",
                            "upgrade_type": "bmc",
                            "power_drains_needed": null,
                            "firmware_number": 0,
                            "retry_count": 0,
                        }),
                        0,
                    ),
                },
                Check {
                    scenario: "upgrade wait with a count",
                    input: json!({
                        "state": "upgradefirmwarewait",
                        "task_id": "JID_1",
                        "final_version": "1.0",
                        "upgrade_type": "uefi",
                        "power_drains_needed": 1,
                        "firmware_number": null,
                        "retry_count": 2,
                    }),
                    expect: (
                        json!({
                            "state": "upgradefirmwarewait",
                            "task_id": "JID_1",
                            "final_version": "1.0",
                            "upgrade_type": "uefi",
                            "power_drains_needed": 1,
                            "firmware_number": null,
                            "retry_count": 2,
                        }),
                        2,
                    ),
                },
                Check {
                    scenario: "recheck stored before the count existed",
                    input: json!({
                        "state": "recheckversionsafterfailure",
                        "reason": "test",
                    }),
                    expect: (
                        json!({
                            "state": "recheckversionsafterfailure",
                            "reason": "test",
                            "retry_count": 0,
                            "upgrade_type": null,
                            "final_version": null,
                        }),
                        0,
                    ),
                },
                Check {
                    scenario: "recheck with a count",
                    input: json!({
                        "state": "recheckversionsafterfailure",
                        "reason": "test",
                        "retry_count": 3,
                        "upgrade_type": "bmc",
                        "final_version": "1.0",
                    }),
                    expect: (
                        json!({
                            "state": "recheckversionsafterfailure",
                            "reason": "test",
                            "retry_count": 3,
                            "upgrade_type": "bmc",
                            "final_version": "1.0",
                        }),
                        3,
                    ),
                },
            ],
            |stored| {
                let state: PreingestionState = serde_json::from_value(stored).unwrap();
                (
                    serde_json::to_value(&state).unwrap(),
                    state.failed_firmware_pushes(),
                )
            },
        );
    }

    /// Stored reports written before inventory entries carried drive data
    /// still load, and the drive data round-trips.
    #[test]
    fn inventory_drive_identity_is_optional_in_stored_reports() {
        let legacy: Inventory =
            serde_json::from_str(r#"{"Id": "BMC-Primary", "Version": "1.0"}"#).unwrap();
        assert_eq!(legacy.drive, None);
        assert!(!serde_json::to_string(&legacy).unwrap().contains("Drive"));

        let drive = Inventory {
            id: "Drive_KCD8DPUG15T3_drive_bay_0".into(),
            version: Some("1XET7106".into()),
            drive: Some(DriveIdentity {
                model: "KCD8DPUG15T3".into(),
                media_type: Some("SSD".into()),
            }),
            ..Default::default()
        };
        let stored = serde_json::to_string(&drive).unwrap();
        assert_eq!(serde_json::from_str::<Inventory>(&stored).unwrap(), drive);
    }

    #[test]
    fn stored_system_sol_ipmi_port_is_optional() {
        let system: ComputerSystem =
            serde_json::from_value(serde_json::json!({"Id":"System_0"})).unwrap();
        assert_eq!(system.serial_console_ipmi_port, None);
        assert!(
            serde_json::to_value(system)
                .unwrap()
                .get("SerialConsoleIpmiPort")
                .is_none()
        );
    }

    fn processor_position_report() -> EndpointExplorationReport {
        EndpointExplorationReport {
            systems: vec![ComputerSystem {
                id: "HGX_Baseboard_0".into(),
                processors: Some(vec![Processor {
                    id: "GPU_0".into(),
                    model: Some("Test GPU".into()),
                    physical_slot_number: Some(26),
                    compute_tray_index: Some(16),
                }]),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn rack_position_selects_canonical_system_and_processor() {
        value_scenarios!(run = |(system_id, processor_id): (&str, &str)| {
            let mut report = processor_position_report();
            report.systems[0].id = system_id.into();
            report.systems[0].processors.as_mut().unwrap()[0].id = processor_id.into();
            let position = report.rack_position();
            (position.physical_slot_number, position.compute_tray_index)
        };
            "resource identity" {
                ("HGX_Baseboard_0", "GPU_0") => (Some(26), Some(16)),
                ("System_0", "GPU_0") => (None, None),
                ("HGX_Baseboard_0", "GPU_1") => (None, None),
            }
        );
    }

    #[test]
    fn chassis_position_takes_precedence_and_missing_fields_use_processors() {
        let mut report = processor_position_report();
        report.chassis = vec![Chassis {
            physical_slot_number: Some(3),
            topology_id: Some(7),
            revision_id: Some(2),
            ..Default::default()
        }];
        assert_eq!(
            report.rack_position(),
            RackPosition {
                physical_slot_number: Some(3),
                compute_tray_index: Some(16),
                topology_id: Some(7),
                revision_id: Some(2),
            }
        );
    }

    #[test]
    fn rack_position_uses_legacy_values_only_when_inventory_has_no_value() {
        let mut json = serde_json::to_value(processor_position_report()).unwrap();
        json["PhysicalSlotNumber"] = serde_json::json!(9);
        json["ComputeTrayIndex"] = serde_json::json!(8);
        json["TopologyId"] = serde_json::json!(7);
        json["RevisionId"] = serde_json::json!(2);
        let report: EndpointExplorationReport = serde_json::from_value(json).unwrap();
        assert_eq!(
            report.rack_position(),
            RackPosition {
                physical_slot_number: Some(26),
                compute_tray_index: Some(16),
                topology_id: Some(7),
                revision_id: Some(2),
            }
        );
    }

    #[test]
    fn legacy_position_survives_a_report_round_trip() {
        let report: EndpointExplorationReport = serde_json::from_value(serde_json::json!({
            "EndpointType": "Bmc",
            "PhysicalSlotNumber": 26, "ComputeTrayIndex": 16,
            "TopologyId": 7, "RevisionId": 2
        }))
        .unwrap();
        let restored: EndpointExplorationReport =
            serde_json::from_value(serde_json::to_value(&report).unwrap()).unwrap();
        assert_eq!(
            restored.rack_position(),
            RackPosition {
                physical_slot_number: Some(26),
                compute_tray_index: Some(16),
                topology_id: Some(7),
                revision_id: Some(2),
            }
        );
    }

    #[test]
    #[allow(deprecated)] // Verify the legacy writer contract needed for rollback.
    fn parse_position_info_preserves_existing_values_and_serializes_position() {
        let mut report = processor_position_report();
        report.compute_tray_index = Some(9);
        report.chassis = vec![Chassis {
            topology_id: Some(7),
            revision_id: Some(2),
            ..Default::default()
        }];
        report.parse_position_info();
        let json = serde_json::to_value(report).unwrap();
        assert_eq!(json["PhysicalSlotNumber"], 26);
        assert_eq!(json["ComputeTrayIndex"], 9);
        assert_eq!(json["TopologyId"], 7);
        assert_eq!(json["RevisionId"], 2);
    }

    #[test]
    fn processor_inventory_survives_serialization_and_old_reports_remain_readable() {
        let report = processor_position_report();
        let encoded = serde_json::to_value(&report).unwrap();
        let restored: EndpointExplorationReport = serde_json::from_value(encoded).unwrap();
        assert_eq!(restored, report);

        let old_system: ComputerSystem = serde_json::from_str(r#"{"Id":"System_0"}"#).unwrap();
        assert_eq!(old_system.processors, None);

        let system = ComputerSystem {
            processors: Some(vec![]),
            ..Default::default()
        };
        let encoded = serde_json::to_value(&system).unwrap();
        assert_eq!(encoded["Processors"], serde_json::json!([]));
        let restored: ComputerSystem = serde_json::from_value(encoded).unwrap();
        assert_eq!(restored.processors, Some(vec![]));
    }

    #[test]
    fn component_power_state_does_not_create_host_power_alert() {
        for component_state in [PowerState::Off, PowerState::Unknown] {
            let report = EndpointExplorationReport {
                systems: vec![
                    ComputerSystem {
                        id: "System_0".into(),
                        power_state: PowerState::On,
                        ..Default::default()
                    },
                    ComputerSystem {
                        id: "HGX_Baseboard_0".into(),
                        power_state: component_state,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            };
            assert!(
                report
                    .power_state_alert("192.0.2.1".parse().unwrap())
                    .is_none()
            );
        }
        let report = EndpointExplorationReport {
            systems: vec![ComputerSystem {
                id: "System_0".into(),
                power_state: PowerState::Off,
                ..Default::default()
            }],
            ..Default::default()
        };
        let alert = report
            .power_state_alert("192.0.2.1".parse().unwrap())
            .unwrap();
        assert_eq!(alert.id.to_string(), "PoweredOff");
        assert_eq!(alert.target.as_deref(), Some("192.0.2.1"));
        assert!(alert.message.contains("System_0"));
    }

    #[test]
    fn primary_power_state_alert() {
        let address = "192.0.2.1".parse().unwrap();
        assert!(
            EndpointExplorationReport::default()
                .power_state_alert(address)
                .is_none()
        );
        for (power_state, expected_alert) in [
            (PowerState::On, false),
            (PowerState::PoweringOn, false),
            (PowerState::PoweringOff, false),
            (PowerState::Off, true),
            (PowerState::Paused, true),
            (PowerState::Hibernating, true),
            (PowerState::Sleeping, true),
            (PowerState::Unknown, true),
        ] {
            let report = EndpointExplorationReport {
                systems: vec![ComputerSystem {
                    id: "System_0".into(),
                    power_state,
                    ..Default::default()
                }],
                ..Default::default()
            };
            assert_eq!(
                report.power_state_alert(address).is_some(),
                expected_alert,
                "{power_state:?}"
            );
        }
    }

    #[test]
    fn additional_systems_do_not_change_host_identity_or_model() {
        let primary = ComputerSystem {
            id: "System_0".into(),
            manufacturer: Some("NVIDIA".into()),
            model: Some("host model".into()),
            serial_number: Some("host serial".into()),
            ethernet_interfaces: vec![EthernetInterface {
                id: Some("eth0".into()),
                mac_address: Some("94:6d:ae:53:cb:9b".parse().unwrap()),
                interface_enabled: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut single = EndpointExplorationReport {
            systems: vec![primary.clone()],
            ..Default::default()
        };
        single.generate_machine_id(true).unwrap();
        assert!(single.machine_id.is_some());
        let mut multiple = EndpointExplorationReport {
            systems: vec![
                primary,
                ComputerSystem {
                    id: "HGX_Baseboard_0".into(),
                    manufacturer: Some("other vendor".into()),
                    model: Some("GPU model".into()),
                    serial_number: Some("GPU serial".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        multiple.generate_machine_id(true).unwrap();
        assert_eq!(multiple.machine_id, single.machine_id);
        assert_eq!(multiple.model(), single.model());
        assert_eq!(multiple.primary_system().unwrap().id, "System_0");
        assert_eq!(multiple.all_mac_addresses(), single.all_mac_addresses());
        let encoded = serde_json::to_string(&multiple).unwrap();
        assert_eq!(
            serde_json::from_str::<EndpointExplorationReport>(&encoded).unwrap(),
            multiple
        );
    }

    #[test]
    fn host_model_uses_primary_or_chassis_without_falling_back_to_component_systems() {
        value_scenarios!(run = |primary_model: Option<&str>| {
            let report = EndpointExplorationReport {
                systems: vec![ComputerSystem {
                    id: "System_0".into(), model: primary_model.map(str::to_string),
                    ..Default::default()
                }, ComputerSystem {
                    id: "HGX_Baseboard_0".into(), model: Some("GPU model".into()),
                    ..Default::default()
                }], chassis: vec![Chassis {
                    model: Some("host chassis".into()), ..Default::default()
                }], ..Default::default()
            };
            report.model()
        };
            "model source" {
                Some("host model") => Some("host model".to_string()),
                None => Some("host chassis".to_string()),
            }
        );
    }

    /// A class is the key an operator writes profiles against, so whatever the
    /// BMC reports has to reduce to a name the API will accept, including when
    /// it reports nothing usable.
    #[test]
    fn hardware_class_derivation() {
        let system =
            |manufacturer: Option<&str>, model: Option<&str>, sku: Option<&str>| ComputerSystem {
                manufacturer: manufacturer.map(str::to_string),
                model: model.map(str::to_string),
                sku: sku.map(str::to_string),
                ..ComputerSystem::default()
            };

        value_scenarios!(
            run = |(system, root_vendor, root_product): (
                ComputerSystem,
                Option<&str>,
                Option<&str>,
            )| derive_hardware_class(Some(&system), root_vendor, root_product);

            "reported fields lowercase and hyphenate into two" {
                (system(Some("Dell Inc."), Some("PowerEdge R750"), None), None, None)
                    => "dell-inc_poweredge-r750".to_string(),
            }

            // The service root reports a vendor and product of its own, which
            // is a truer answer than the marker for an absent field.
            "the service root stands in for what the system omits" {
                (system(None, None, None), Some("NVIDIA"), Some("GB200 NVL"))
                    => "nvidia_gb200-nvl".to_string(),
            }

            // A field that normalises to nothing is no more usable than an
            // absent one, so it falls through rather than keying on empty.
            "a field with nothing to normalise falls through" {
                (system(Some("---"), None, None), None, None)
                    => "unknown_nomodel".to_string(),
            }

            // Dell reports the service tag here, so a class carrying the SKU
            // would name one machine rather than one kind of hardware.
            "a reported SKU stays out of the key" {
                (system(Some("Dell Inc."), Some("PowerEdge R750"), Some("CKNTC2J")), None, None)
                    => "dell-inc_poweredge-r750".to_string(),
            }
        );
    }

    #[test]
    fn identify_dpu_recognizes_bluefield_model_variants() {
        value_scenarios!(
            run = |(system_id, root_product, model): (&str, Option<&str>, &str)| {
                let report = EndpointExplorationReport {
                    service_root: root_product.map(|product| ServiceRoot {
                        product: Some(product.into()),
                        ..Default::default()
                    }),
                    systems: vec![ComputerSystem {
                        id: system_id.to_string(),
                        ..Default::default()
                    }],
                    chassis: vec![Chassis {
                        id: "Card1".to_string(),
                        model: Some(model.to_string()),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                let identified = report.identify_dpu();
                if let Some(dpu_model) = &identified {
                    assert_eq!(report.model(), Some(dpu_model.to_string()));
                }
                identified
            };
            "BlueField model identification" {
                ("Bluefield", None, "NVIDIA BlueField 2 DPU") => Some(DpuModel::BlueField2),
                ("Bluefield", None, "NVIDIA BlueField 3 DPU") => Some(DpuModel::BlueField3),
                ("Bluefield", None, "BlueField-3 DPU") => Some(DpuModel::BlueField3),
                ("Bluefield", None, "unrecognized DPU") => Some(DpuModel::Unknown),
                ("BlueField_0", Some("B4240V"), "N/A") => Some(DpuModel::BlueField4),
                ("Bluefield", Some("B4240"), "BlueField-3 DPU") => Some(DpuModel::Unknown),
                ("System", Some("BlueField-4"), "BlueField-3 DPU") => None,
            }
        );
    }

    #[test]
    fn identify_dpu_requires_agreeing_recognized_chassis_models() {
        value_scenarios!(
            run = |models: Vec<(&str, Option<&str>)>| {
                let mut report = EndpointExplorationReport {
                    systems: vec![ComputerSystem {
                        id: "Bluefield".to_string(),
                        ..Default::default()
                    }],
                    chassis: models.into_iter().map(|(id, model)| Chassis {
                        id: id.to_string(),
                        model: model.map(str::to_string),
                        ..Default::default()
                    }).collect(),
                    ..Default::default()
                };
                let identified = report.identify_dpu();
                assert!(report.is_dpu());
                report.chassis.reverse();
                assert_eq!(report.identify_dpu(), identified, "chassis order must not affect identification");
                identified
            };
            "placeholder Card1 model allows either product BMC chassis" {
                vec![("Card1", Some("N/A")), ("Bluefield_BMC", Some("BlueField-3 DPU"))]
                    => Some(DpuModel::BlueField3),
                vec![("Card1", Some(" n/a ")), ("BlueField_BMC_0", Some("BlueField-3 DPU"))]
                    => Some(DpuModel::BlueField3),
                vec![("Card1", None), ("Bluefield_BMC", Some("BlueField-3 DPU"))]
                    => Some(DpuModel::BlueField3),
                vec![("Card1", Some(" \t ")), ("Bluefield_BMC", Some("BlueField-3 DPU"))]
                    => Some(DpuModel::BlueField3),
            }
            "placeholder BMC model does not mask another product model" {
                vec![("Card1", Some("BlueField-3 DPU")), ("Bluefield_BMC", Some("N/A"))]
                    => Some(DpuModel::BlueField3),
                vec![("Card1", Some("N/A")), ("Bluefield_BMC", Some("N/A")), ("BlueField_BMC_0", Some("BlueField-3 DPU"))]
                    => Some(DpuModel::BlueField3),
            }
            "equivalent model spellings agree" {
                vec![("Card1", Some("NVIDIA BlueField 3 DPU")), ("Bluefield_BMC", Some("BlueField-3 DPU"))]
                    => Some(DpuModel::BlueField3),
            }
            "conflicting recognized product models remain unknown" {
                vec![("Card1", Some("BlueField-3 DPU")), ("Bluefield_BMC", Some("BlueField-2 DPU"))]
                    => Some(DpuModel::Unknown),
                vec![("Card1", Some("N/A")), ("Bluefield_BMC", Some("BlueField-3 DPU")), ("BlueField_BMC_0", Some("BlueField-2 DPU"))]
                    => Some(DpuModel::Unknown),
            }
            "unrecognized chassis models do not mask a recognized DPU generation" {
                vec![("Card1", Some("BlueField-3 DPU")), ("Bluefield_BMC", Some("unrecognized DPU"))]
                    => Some(DpuModel::BlueField3),
                vec![("Card1", Some("unrecognized DPU")), ("Bluefield_BMC", Some("BlueField-3 DPU"))]
                    => Some(DpuModel::BlueField3),
            }
            "no usable product model still identifies a DPU" {
                vec![] => Some(DpuModel::Unknown),
                vec![("Card1", Some("N/A"))] => Some(DpuModel::Unknown),
                vec![("Card1", Some("N/A")), ("unrelated", Some("BlueField-3 DPU"))]
                    => Some(DpuModel::Unknown),
            }
        );
    }

    #[test]
    fn dpu_hardware_info_skips_placeholder_part_descriptions() {
        value_scenarios!(
            run = |bmc_model: Option<&str>| {
                let dpu = ExploredDpu {
                    bmc_ip: "192.0.2.1".parse().unwrap(),
                    host_pf_mac_address: Some("00:11:22:33:44:55".parse().unwrap()),
                    host_chassis_id: None,
                    report: Arc::new(EndpointExplorationReport {
                        systems: vec![ComputerSystem {
                            id: "Bluefield".to_string(),
                            serial_number: Some("test-dpu".to_string()),
                            ..Default::default()
                        }],
                        chassis: vec![
                            Chassis {
                                id: "Card1".to_string(),
                                model: Some("N/A".to_string()),
                                ..Default::default()
                            },
                            Chassis {
                                id: "Bluefield_BMC".to_string(),
                                model: bmc_model.map(str::to_string),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }),
                };
                dpu.hardware_info().unwrap().dpu_info.unwrap().part_description
            };
            "part description uses the next meaningful model or stays empty" {
                Some(" BlueField-3 DPU ") => "BlueField-3 DPU".to_string(),
                Some(" n/a ") => String::new(),
                None => String::new(),
            }
        );
    }

    #[test]
    fn all_mac_addresses_combines_system_and_adapter_inventory_without_duplicates() {
        let system_mac = "02:aa:bb:cc:dd:01".parse().unwrap();
        let adapter_mac = "94:6d:ae:53:cb:9b".parse().unwrap();
        let report = EndpointExplorationReport {
            systems: vec![ComputerSystem {
                ethernet_interfaces: vec![
                    EthernetInterface {
                        mac_address: Some(system_mac),
                        ..Default::default()
                    },
                    EthernetInterface {
                        mac_address: Some(adapter_mac),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            chassis: vec![Chassis {
                network_adapters: vec![NetworkAdapter {
                    port_mac_addresses: vec![system_mac, adapter_mac],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        assert_eq!(report.all_mac_addresses(), vec![system_mac, adapter_mac]);
    }

    #[test]
    fn bluefield_operating_mode_preserves_legacy_serialized_values() {
        scenarios!(
            run = |json| serde_json::from_str::<BlueFieldOperatingMode>(json).map_err(drop);
            "DPU mode canonical value" {
                r#""DpuMode""# => Yields(BlueFieldOperatingMode::Dpu),
            }

            "DPU mode alias" {
                r#""Dpu""# => Yields(BlueFieldOperatingMode::Dpu),
            }

            "NIC mode canonical value" {
                r#""NicMode""# => Yields(BlueFieldOperatingMode::Nic),
            }

            "NIC mode alias" {
                r#""Nic""# => Yields(BlueFieldOperatingMode::Nic),
            }
        );

        assert_eq!(
            serde_json::to_string(&BlueFieldOperatingMode::Dpu).unwrap(),
            r#""DpuMode""#
        );
        assert_eq!(
            serde_json::to_string(&BlueFieldOperatingMode::Nic).unwrap(),
            r#""NicMode""#
        );
    }

    fn create_test_firmware(firmware_type: FirmwareComponentType, regex_pattern: &str) -> Firmware {
        let mut components = HashMap::new();
        components.insert(
            firmware_type,
            FirmwareComponent {
                current_version_reported_as: Some(Regex::new(regex_pattern).unwrap()),
                preingest_upgrade_when_below: None,
                version_format: None,
                known_firmware: vec![],
            },
        );

        Firmware {
            vendor: bmc_vendor::BMCVendor::Nvidia,
            model: "Test Model".to_string(),
            components,
            explicit_start_needed: false,
            ordering: vec![],
        }
    }

    fn create_test_endpoint(inventories: Vec<(&str, Option<&str>)>) -> ExploredEndpoint {
        let inventory_objects: Vec<Inventory> = inventories
            .into_iter()
            .map(|(id, version)| Inventory {
                id: id.to_string(),
                description: None,
                version: version.map(|v| v.to_string()),
                release_date: None,
                drive: None,
            })
            .collect();

        ExploredEndpoint {
            address: "192.168.1.1".parse::<IpAddr>().unwrap(),
            report: EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                service: vec![Service {
                    id: "FirmwareInventory".to_string(),
                    inventories: inventory_objects,
                }],
                ..Default::default()
            },
            report_version: ConfigVersion::new(1),
            preingestion_state: PreingestionState::Initial,
            waiting_for_explorer_refresh: false,
            exploration_requested: false,
            last_redfish_bmc_reset: None,
            last_ipmitool_bmc_reset: None,
            last_redfish_reboot: None,
            last_redfish_powercycle: None,
            pause_remediation: false,
            boot_interface_mac: None,
            boot_interface_id: None,
            pause_ingestion_and_poweron: false,
        }
    }

    /// `exploration_tier` by request flag, report, state, wait flag, report
    /// version and whether an expected machine, switch or power shelf declares
    /// the BMC.
    #[test]
    fn exploration_tier_cases() {
        let parked = || PreingestionState::InitialBMCReset {
            phase: InitialBmcResetPhase::WaitForExplorerRefresh,
        };
        // input: (endpoint type, preingestion state, waiting for refresh, requested, expected, report version)
        check_values(
            [
                Check {
                    scenario: "a request is served first, even when parked",
                    input: (EndpointType::Bmc, parked(), true, true, false, 1),
                    expect: ExplorationTier::Priority,
                },
                Check {
                    scenario: "a request on a never-explored endpoint",
                    input: (
                        EndpointType::Unknown,
                        PreingestionState::Initial,
                        false,
                        true,
                        true,
                        1,
                    ),
                    expect: ExplorationTier::Priority,
                },
                Check {
                    scenario: "an expected endpoint never explored, after a failed retry set the wait flag",
                    input: (
                        EndpointType::Unknown,
                        PreingestionState::Initial,
                        true,
                        false,
                        true,
                        2,
                    ),
                    expect: ExplorationTier::RefreshWait,
                },
                Check {
                    scenario: "an expected endpoint never explored on its last quick retry",
                    input: (
                        EndpointType::Unknown,
                        PreingestionState::Initial,
                        true,
                        false,
                        true,
                        3,
                    ),
                    expect: ExplorationTier::RefreshWait,
                },
                Check {
                    scenario: "an expected endpoint never explored past its quick retries, such as hardware not powered on yet",
                    input: (
                        EndpointType::Unknown,
                        PreingestionState::Initial,
                        true,
                        false,
                        true,
                        4,
                    ),
                    expect: ExplorationTier::Routine,
                },
                Check {
                    scenario: "an expected endpoint never explored under manual ingestion, which completes preingestion at insert",
                    input: (
                        EndpointType::Unknown,
                        PreingestionState::Complete,
                        false,
                        false,
                        true,
                        1,
                    ),
                    expect: ExplorationTier::RefreshWait,
                },
                Check {
                    scenario: "an undeclared endpoint never explored stays routine",
                    input: (
                        EndpointType::Unknown,
                        PreingestionState::Initial,
                        true,
                        false,
                        false,
                        1,
                    ),
                    expect: ExplorationTier::Routine,
                },
                Check {
                    scenario: "parked by preingestion",
                    input: (EndpointType::Bmc, parked(), true, false, false, 1),
                    expect: ExplorationTier::RefreshWait,
                },
                Check {
                    scenario: "the wait flag outside a parking state",
                    input: (
                        EndpointType::Bmc,
                        PreingestionState::Initial,
                        true,
                        false,
                        false,
                        1,
                    ),
                    expect: ExplorationTier::Routine,
                },
                Check {
                    scenario: "a parking state without the wait flag",
                    input: (
                        EndpointType::Bmc,
                        PreingestionState::RecheckVersions,
                        false,
                        false,
                        false,
                        1,
                    ),
                    expect: ExplorationTier::Routine,
                },
                Check {
                    scenario: "a complete report on an expected endpoint",
                    input: (
                        EndpointType::Bmc,
                        PreingestionState::Complete,
                        false,
                        false,
                        true,
                        1,
                    ),
                    expect: ExplorationTier::Routine,
                },
            ],
            |(endpoint_type, state, waiting, requested, expected, version)| {
                let mut endpoint = create_test_endpoint(Vec::new());
                endpoint.report.endpoint_type = endpoint_type;
                endpoint.preingestion_state = state;
                endpoint.waiting_for_explorer_refresh = waiting;
                endpoint.exploration_requested = requested;
                endpoint.report_version = ConfigVersion::new(version);
                endpoint.exploration_tier(expected, 1)
            },
        );
    }

    /// A BMC that timed out is a refresh wait until its timeouts reach the
    /// threshold that prevents allocations.
    #[test]
    fn exploration_tier_timeout_cases() {
        // input: (endpoint type, consecutive timeouts, threshold)
        check_values(
            [
                Check {
                    scenario: "a first timeout is retried on the next run",
                    input: (EndpointType::Bmc, 1, 3),
                    expect: ExplorationTier::RefreshWait,
                },
                Check {
                    scenario: "a timeout one short of the threshold",
                    input: (EndpointType::Bmc, 2, 3),
                    expect: ExplorationTier::RefreshWait,
                },
                Check {
                    scenario: "timeouts that prevent allocations go back to routine",
                    input: (EndpointType::Bmc, 3, 3),
                    expect: ExplorationTier::Routine,
                },
                Check {
                    scenario: "a threshold of one keeps timeouts routine",
                    input: (EndpointType::Bmc, 1, 1),
                    expect: ExplorationTier::Routine,
                },
                Check {
                    scenario: "an endpoint never explored as a BMC stays routine",
                    input: (EndpointType::Unknown, 1, 3),
                    expect: ExplorationTier::Routine,
                },
            ],
            |(endpoint_type, consecutive_count, threshold)| {
                let mut endpoint = create_test_endpoint(Vec::new());
                endpoint.report.endpoint_type = endpoint_type;
                endpoint.report.last_exploration_error =
                    Some(EndpointExplorationError::ConnectionTimeout {
                        details: "timeout".to_string(),
                        consecutive_count,
                    });
                endpoint.exploration_tier(false, threshold)
            },
        );
    }

    #[test]
    fn endpoint_boot_interface_target_preserves_legacy_mac_only_records() {
        let mac = MacAddress::new([0x02, 0, 0, 0, 0, 1]);

        value_scenarios!(run = |(boot_interface_mac, boot_interface_id)| {
            let mut endpoint = create_test_endpoint(Vec::new());
            endpoint.boot_interface_mac = boot_interface_mac;
            endpoint.boot_interface_id = boot_interface_id;
            endpoint.boot_interface_target()
        };
            "complete pair" {
                (Some(mac), Some("NIC.Slot.7-1-1".to_string())) =>
                    Some(MachineBootInterfaceTarget::Pair(MachineBootInterface {
                        mac_address: mac,
                        interface_id: "NIC.Slot.7-1-1".to_string(),
                    })),
            }

            "legacy MAC only" {
                (Some(mac), None) => Some(MachineBootInterfaceTarget::MacOnly(mac)),
            }

            "interface id without MAC" {
                (None, Some("NIC.Slot.7-1-1".to_string())) => None,
            }

            "no stored target" {
                (None, None) => None,
            }
        );
    }

    /// The stored report has to keep three answers apart: a BMC that reported
    /// no `ComponentIntegrity` collection, one that reported an empty
    /// collection, and one that listed members. Absent and empty are the pair a
    /// bare `Vec` would merge, and attestation coverage reads them differently.
    #[test]
    fn component_integrities_keep_unreported_apart_from_empty() {
        value_scenarios!(run = |component_integrities| {
            let report = EndpointExplorationReport {
                component_integrities,
                ..Default::default()
            };
            let json = serde_json::to_value(&report).expect("report serializes");
            let round_trip: EndpointExplorationReport =
                serde_json::from_value(json.clone()).expect("serialized report deserializes");
            (
                json.get("ComponentIntegrities").cloned(),
                round_trip.component_integrities,
            )
        };
            "a BMC that reported no collection stores no field" {
                None => (None, None),
            }

            "a collection reported empty stores an empty list" {
                Some(Vec::new()) => (Some(serde_json::json!([])), Some(Vec::new())),
            }

            "a listed member keeps its type and enabled flag" {
                Some(vec![ComponentIntegrityEntry {
                    id: "ERoT_BMC_0".to_string(),
                    component_integrity_type: "SPDM".to_string(),
                    component_integrity_enabled: false,
                }]) => (
                    Some(serde_json::json!([{
                        "Id": "ERoT_BMC_0",
                        "ComponentIntegrityType": "SPDM",
                        "ComponentIntegrityEnabled": false,
                    }])),
                    Some(vec![ComponentIntegrityEntry {
                        id: "ERoT_BMC_0".to_string(),
                        component_integrity_type: "SPDM".to_string(),
                        component_integrity_enabled: false,
                    }]),
                ),
            }
        );
    }

    /// The digest names which attesters a class carries, so it has to move with
    /// membership and with nothing else. Enablement is read-write and a `TPM`
    /// member is never attested, so neither belongs in the identity.
    #[test]
    fn the_attester_digest_follows_spdm_membership_alone() {
        fn member(id: &str, integrity_type: &str) -> ComponentIntegrityEntry {
            ComponentIntegrityEntry {
                id: id.to_string(),
                component_integrity_type: integrity_type.to_string(),
                component_integrity_enabled: true,
            }
        }

        fn set(members: Vec<ComponentIntegrityEntry>) -> AttesterSet {
            EndpointExplorationReport {
                component_integrities: Some(members),
                ..Default::default()
            }
            .attester_set()
            .expect("a reported collection yields a set")
        }

        let two_gpus = set(vec![
            member("HGX_ERoT_GPU_0", "SPDM"),
            member("HGX_ERoT_GPU_1", "SPDM"),
        ]);

        assert_eq!(
            set(vec![
                member("HGX_ERoT_GPU_1", "SPDM"),
                member("HGX_ERoT_GPU_0", "SPDM"),
            ]),
            two_gpus,
            "the order a BMC happens to list its members in is not part of the set"
        );
        assert_eq!(
            set(vec![
                member("HGX_ERoT_GPU_0", "SPDM"),
                ComponentIntegrityEntry {
                    component_integrity_enabled: false,
                    ..member("HGX_ERoT_GPU_1", "SPDM")
                },
            ]),
            two_gpus,
            "switching SPDM off on one GPU is a configuration change, not hardware drift"
        );
        assert_eq!(
            set(vec![
                member("HGX_ERoT_GPU_0", "SPDM"),
                member("HGX_ERoT_GPU_1", "SPDM"),
                member("TPM_0", "TPM"),
            ]),
            two_gpus,
            "a TPM member is never attested, so it is not one of the attesters"
        );
        assert_ne!(
            set(vec![member("HGX_ERoT_GPU_0", "SPDM")]).digest,
            two_gpus.digest,
            "a tray reporting one root of trust fewer has to read as a different set"
        );

        assert_eq!(
            EndpointExplorationReport::default().attester_set(),
            None,
            "a BMC that reported no collection has no set, which is not an empty one"
        );
        assert_eq!(
            set(vec![member("TPM_0", "TPM")]),
            set(Vec::new()),
            "a collection holding nothing that speaks SPDM is an observed empty set"
        );
    }

    #[test]
    fn machine_setup_status_json_correlates_the_evaluated_target() {
        let mac = MacAddress::new([0x02, 0, 0, 0, 0, 1]);

        value_scenarios!(run = |status: MachineSetupStatus| {
            let json = serde_json::to_value(&status).expect("status serializes");
            let round_trip =
                serde_json::from_value(json.clone()).expect("serialized status deserializes");
            (json, round_trip)
        };
            "status without a target remains backward compatible" {
                MachineSetupStatus {
                    is_done: true,
                    diffs: Vec::new(),
                    evaluated_boot_interface: None,
                } => (
                    serde_json::json!({
                        "IsDone": true,
                        "Diffs": [],
                    }),
                    MachineSetupStatus {
                        is_done: true,
                        diffs: Vec::new(),
                        evaluated_boot_interface: None,
                    },
                ),
            }

            "paired target" {
                MachineSetupStatus {
                    is_done: false,
                    diffs: Vec::new(),
                    evaluated_boot_interface: Some(MachineBootInterfaceTarget::Pair(
                        MachineBootInterface {
                            mac_address: mac,
                            interface_id: "NIC.Slot.7-1-1".to_string(),
                        },
                    )),
                } => (
                    serde_json::json!({
                        "IsDone": false,
                        "Diffs": [],
                        "EvaluatedBootInterface": {
                            "Pair": {
                                "MacAddress": "02:00:00:00:00:01",
                                "InterfaceId": "NIC.Slot.7-1-1",
                            },
                        },
                    }),
                    MachineSetupStatus {
                        is_done: false,
                        diffs: Vec::new(),
                        evaluated_boot_interface: Some(MachineBootInterfaceTarget::Pair(
                            MachineBootInterface {
                                mac_address: mac,
                                interface_id: "NIC.Slot.7-1-1".to_string(),
                            },
                        )),
                    },
                ),
            }

            "legacy MAC-only target" {
                MachineSetupStatus {
                    is_done: true,
                    diffs: Vec::new(),
                    evaluated_boot_interface: Some(MachineBootInterfaceTarget::MacOnly(mac)),
                } => (
                    serde_json::json!({
                        "IsDone": true,
                        "Diffs": [],
                        "EvaluatedBootInterface": {
                            "MacOnly": "02:00:00:00:00:01",
                        },
                    }),
                    MachineSetupStatus {
                        is_done: true,
                        diffs: Vec::new(),
                        evaluated_boot_interface: Some(MachineBootInterfaceTarget::MacOnly(mac)),
                    },
                ),
            }
        );

        let legacy: MachineSetupStatus = serde_json::from_str(r#"{"IsDone":true,"Diffs":[]}"#)
            .expect("reports written before target capture still deserialize");
        assert_eq!(legacy.evaluated_boot_interface, None);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum MitigationGroup {
        Network,
        HardwareCompatibility,
        Credentials,
        IntermittentCredentials,
        DpuRecovery,
        DgxRetry,
        NoMitigation,
    }

    impl MitigationGroup {
        fn from_mitigation(mitigation: Option<&str>) -> Self {
            match mitigation {
                None => Self::NoMitigation,
                Some(mitigation) if mitigation.contains("machine controller") => Self::DpuRecovery,
                Some(mitigation)
                    if mitigation.contains("general DGX H100/H200 Redfish API information") =>
                {
                    Self::DgxRetry
                }
                Some(mitigation) if mitigation.starts_with("Transient:") => {
                    Self::IntermittentCredentials
                }
                Some(mitigation)
                    if mitigation.contains("PUT /v2/org/{org}/nico/credential/bmc") =>
                {
                    Self::Credentials
                }
                Some(mitigation) if mitigation.contains("Hardware Compatibility List") => {
                    Self::HardwareCompatibility
                }
                Some(mitigation) if mitigation.contains("network reachability") => Self::Network,
                Some(mitigation) => panic!("unclassified mitigation: {mitigation}"),
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    struct EndpointErrorBehavior {
        code: ErrorCode,
        unauthorized: bool,
        unreachable: bool,
        redfish: bool,
        intermittent_unauthorized_count: Option<u32>,
        mitigation_group: MitigationGroup,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct EndpointPredicates {
        unauthorized: bool,
        unreachable: bool,
        redfish: bool,
    }

    fn expected_error_behavior(
        code: ErrorCode,
        predicates: EndpointPredicates,
        intermittent_unauthorized_count: Option<u32>,
        mitigation_group: MitigationGroup,
    ) -> EndpointErrorBehavior {
        let EndpointPredicates {
            unauthorized,
            unreachable,
            redfish,
        } = predicates;
        EndpointErrorBehavior {
            code,
            unauthorized,
            unreachable,
            redfish,
            intermittent_unauthorized_count,
            mitigation_group,
        }
    }

    #[test]
    fn endpoint_exploration_error_behavior_is_stable() {
        use ErrorSubsystem::SiteExplorer;
        use MitigationGroup::*;

        check_values(
            [
                Check {
                    scenario: "connection timeout",
                    input: EndpointExplorationError::ConnectionTimeout {
                        details: "timeout".to_string(),
                        consecutive_count: 1,
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 100),
                        EndpointPredicates {
                            unreachable: true,
                            ..Default::default()
                        },
                        None,
                        Network,
                    ),
                },
                Check {
                    scenario: "connection refused",
                    input: EndpointExplorationError::ConnectionRefused {
                        details: "refused".to_string(),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 101),
                        EndpointPredicates {
                            unreachable: true,
                            ..Default::default()
                        },
                        None,
                        Network,
                    ),
                },
                Check {
                    scenario: "unreachable",
                    input: EndpointExplorationError::Unreachable {
                        details: Some("network".to_string()),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 102),
                        EndpointPredicates {
                            unreachable: true,
                            ..Default::default()
                        },
                        None,
                        Network,
                    ),
                },
                Check {
                    scenario: "unsupported vendor",
                    input: EndpointExplorationError::UnsupportedVendor {
                        vendor: "unknown".to_string(),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 120),
                        EndpointPredicates::default(),
                        None,
                        HardwareCompatibility,
                    ),
                },
                Check {
                    scenario: "missing redfish",
                    input: EndpointExplorationError::MissingRedfish { uri: None },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 121),
                        EndpointPredicates::default(),
                        None,
                        NoMitigation,
                    ),
                },
                Check {
                    scenario: "missing vendor",
                    input: EndpointExplorationError::MissingVendor { observed: None },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 122),
                        EndpointPredicates::default(),
                        None,
                        HardwareCompatibility,
                    ),
                },
                Check {
                    scenario: "redfish error",
                    input: EndpointExplorationError::RedfishError {
                        details: "request failed".to_string(),
                        response_body: None,
                        response_code: Some(500),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 130),
                        EndpointPredicates {
                            redfish: true,
                            ..Default::default()
                        },
                        None,
                        NoMitigation,
                    ),
                },
                Check {
                    scenario: "DGX firmware inventory forbidden",
                    input: EndpointExplorationError::VikingFWInventoryForbiddenError {
                        details: "forbidden".to_string(),
                        response_body: None,
                        response_code: Some(403),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 131),
                        EndpointPredicates::default(),
                        None,
                        DgxRetry,
                    ),
                },
                Check {
                    scenario: "unauthorized",
                    input: EndpointExplorationError::Unauthorized {
                        details: "unauthorized".to_string(),
                        response_body: None,
                        response_code: Some(401),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 140),
                        EndpointPredicates {
                            unauthorized: true,
                            ..Default::default()
                        },
                        None,
                        Credentials,
                    ),
                },
                Check {
                    scenario: "missing credentials",
                    input: EndpointExplorationError::MissingCredentials {
                        key: "bmc".to_string(),
                        cause: "missing".to_string(),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 141),
                        EndpointPredicates::default(),
                        None,
                        Credentials,
                    ),
                },
                Check {
                    scenario: "secrets engine",
                    input: EndpointExplorationError::SecretsEngineError {
                        cause: "unavailable".to_string(),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 142),
                        EndpointPredicates::default(),
                        None,
                        Credentials,
                    ),
                },
                Check {
                    scenario: "set credentials",
                    input: EndpointExplorationError::SetCredentials {
                        key: "bmc".to_string(),
                        cause: "failed".to_string(),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 143),
                        EndpointPredicates::default(),
                        None,
                        Credentials,
                    ),
                },
                Check {
                    scenario: "avoid lockout",
                    input: EndpointExplorationError::AvoidLockout,
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 144),
                        EndpointPredicates {
                            unauthorized: true,
                            ..Default::default()
                        },
                        None,
                        Credentials,
                    ),
                },
                Check {
                    scenario: "intermittent unauthorized",
                    input: EndpointExplorationError::IntermittentUnauthorized {
                        details: "temporary unauthorized response".to_string(),
                        response_body: None,
                        response_code: Some(401),
                        consecutive_count: 3,
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 145),
                        EndpointPredicates::default(),
                        Some(3),
                        IntermittentCredentials,
                    ),
                },
                Check {
                    scenario: "other",
                    input: EndpointExplorationError::Other {
                        details: "unexpected".to_string(),
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(SiteExplorer, 199),
                        EndpointPredicates::default(),
                        None,
                        NoMitigation,
                    ),
                },
                Check {
                    scenario: "invalid DPU BIOS response",
                    input: EndpointExplorationError::InvalidDpuRedfishBiosResponse {
                        details: "attributes not ready".to_string(),
                        response_body: None,
                        response_code: None,
                    },
                    expect: expected_error_behavior(
                        ErrorCode::nico(ErrorSubsystem::Dpu, 134),
                        EndpointPredicates {
                            redfish: true,
                            ..Default::default()
                        },
                        None,
                        DpuRecovery,
                    ),
                },
            ],
            |error| {
                let schema = error.operator_error_schema();
                EndpointErrorBehavior {
                    code: schema.error_code,
                    unauthorized: error.is_unauthorized(),
                    unreachable: error.is_unreachable(),
                    redfish: error.is_redfish(),
                    intermittent_unauthorized_count: error.intermittent_unauthorized_count(),
                    mitigation_group: MitigationGroup::from_mitigation(
                        schema.mitigation.as_deref(),
                    ),
                }
            },
        );
    }

    #[test]
    fn dpu_bios_error_schema_contains_operator_action() {
        let error: EndpointExplorationError = serde_json::from_value(serde_json::json!({
            "Type": "InvalidDpuRedfishBiosResponse",
            "Details": "DPU BMC BIOS attributes not ready",
            "ResponseBody": null,
            "ResponseCode": null,
        }))
        .expect("stored DPU BIOS errors remain readable");

        let schema = error.operator_error_schema();
        let mitigation = schema
            .mitigation
            .as_deref()
            .expect("DPU BIOS errors have recovery guidance");

        assert!(mitigation.contains("machine controller"));
        assert!(mitigation.contains("firmware"));
        assert!(
            schema
                .text
                .contains("invalid redfish response for DPU BIOS")
        );
    }

    #[test]
    fn credential_error_schemas_use_rest_first_mitigation() {
        value_scenarios!(
            run = |error: EndpointExplorationError| error
                .operator_error_schema()
                .mitigation
                .is_some_and(|mitigation| {
                    mitigation.contains("PUT /v2/org/{org}/nico/credential/bmc")
                        && mitigation.contains("nicocli bmc-credential create")
                        && !mitigation.contains("nico-admin-cli credential add-bmc")
                });
            "credential errors" {
                EndpointExplorationError::Unauthorized {
                    details: "unauthorized".to_string(),
                    response_body: None,
                    response_code: Some(401),
                } => true,
                EndpointExplorationError::MissingCredentials {
                    key: "bmc".to_string(),
                    cause: "missing".to_string(),
                } => true,
                EndpointExplorationError::SecretsEngineError {
                    cause: "unavailable".to_string(),
                } => true,
                EndpointExplorationError::SetCredentials {
                    key: "bmc".to_string(),
                    cause: "failed".to_string(),
                } => true,
                EndpointExplorationError::AvoidLockout => true,
                EndpointExplorationError::IntermittentUnauthorized {
                    details: "temporary unauthorized response".to_string(),
                    response_body: None,
                    response_code: Some(401),
                    consecutive_count: 1,
                } => true,
            }
        );
    }

    #[test]
    fn intermittent_unauthorized_error_schema_describes_retryable_action() {
        let error = EndpointExplorationError::IntermittentUnauthorized {
            details: "temporary unauthorized response".to_string(),
            response_body: None,
            response_code: Some(401),
            consecutive_count: 1,
        };

        let schema = error.operator_error_schema();

        assert_eq!(
            schema.error_code,
            ErrorCode::nico(ErrorSubsystem::SiteExplorer, 145)
        );
        assert_eq!(schema.error_code.to_string(), "NICO-SITEEXPLORER-145");
        // The mitigation answers "how do I retry?" and "what does escalate mean?"
        // with concrete Site Explorer and credential operations.
        let mitigation = schema.mitigation.as_deref().expect("has a mitigation");
        assert!(mitigation.contains("nico-admin-cli site-explorer refresh"));
        assert!(mitigation.contains("PUT /v2/org/{org}/nico/credential/bmc"));
        assert!(mitigation.contains("nicocli bmc-credential create"));
    }

    #[test]
    fn unsupported_vendor_error_schema_points_at_hcl() {
        const HCL_URL: &str = "https://docs.nvidia.com/infra-controller/documentation/reference/hardware-compatibility-list";

        value_scenarios!(
            run = |error: EndpointExplorationError| error
                .operator_error_schema()
                .mitigation
                .is_some_and(|mitigation| mitigation.contains(HCL_URL));
            "vendor errors" {
                EndpointExplorationError::UnsupportedVendor {
                    vendor: "unknown".to_string(),
                } => true,
                EndpointExplorationError::MissingVendor { observed: None } => true,
            }
        );
    }

    #[test]
    fn dgx_h100_fw_inventory_error_schema_describes_retryable_action() {
        let error = EndpointExplorationError::VikingFWInventoryForbiddenError {
            details: "HTTP 403 at /redfish/v1/UpdateService/FirmwareInventory".to_string(),
            response_body: None,
            response_code: Some(403),
        };

        let serialized = serde_json::to_value(&error).expect("error serializes");
        let schema = error.operator_error_schema();
        let mitigation = schema.mitigation.expect("has a mitigation");

        assert!(schema.text.contains("DGX H100"));
        assert!(!schema.text.contains("Viking"));
        assert_eq!(serialized["Type"], "VikingFWInventoryForbiddenError");
        assert!(mitigation.contains("nico-admin-cli site-explorer refresh"));
        assert!(mitigation.contains("general DGX H100/H200 Redfish API information"));
        assert!(
            mitigation.contains("docs.nvidia.com/dgx/dgxh100-user-guide/redfish-api-supp.html")
        );
    }

    /// `find_version` locates the firmware version matching a component regex,
    /// yielding the version string when an inventory matches and absent otherwise.
    #[test]
    fn test_find_version() {
        let fw_info = create_test_firmware(FirmwareComponentType::Bmc, r"^BMC_Firmware$");
        scenarios!(
            // Build an endpoint from the inventories, then look up the BMC
            // version; absent -> error so the no-match row reads as a failure.
            run = |inventories| {
                create_test_endpoint(inventories)
                    .find_version(&fw_info, FirmwareComponentType::Bmc)
                    .cloned()
                    .ok_or(())
            };
            "single match" {
                vec![("BMC_Firmware", Some("1.2.3")), ("DPU_UEFI", Some("4.5.6"))] => Yields("1.2.3".to_string()),
            }

            "no match" {
                vec![
                    ("DPU_UEFI", Some("4.5.6")),
                    ("Other_Component", Some("7.8.9")),
                ] => Fails,
            }

            // Some BMCs report "    " for devices whose version they cannot read.
            "blank version is unknown" {
                vec![("BMC_Firmware", Some(""))] => Fails,
                vec![("BMC_Firmware", Some("    "))] => Fails,
            }
        );
    }

    /// `find_inventory` tells an entry without a version apart from no entry at all.
    #[test]
    fn find_inventory_keeps_an_entry_that_reports_no_version() {
        let fw_info = create_test_firmware(FirmwareComponentType::Bmc, r"^BMC_Firmware$");
        let endpoint =
            create_test_endpoint(vec![("BMC_Firmware", None), ("DPU_UEFI", Some("4.5.6"))]);

        let inventory = endpoint
            .find_inventory(&fw_info, FirmwareComponentType::Bmc)
            .expect("the entry matches even without a version");
        assert_eq!(inventory.id, "BMC_Firmware");
        assert_eq!(inventory.version, None);
        assert_eq!(
            endpoint.find_version(&fw_info, FirmwareComponentType::Bmc),
            None
        );

        let absent = create_test_endpoint(vec![("DPU_UEFI", Some("4.5.6"))]);
        assert!(
            absent
                .find_inventory(&fw_info, FirmwareComponentType::Bmc)
                .is_none()
        );
    }

    /// The refresh wait is a park only a fresh report ends, and it is stored
    /// as the bare state tag like the other field-less states.
    #[test]
    fn firmware_check_refresh_wait_parks_and_round_trips() {
        assert!(PreingestionState::FirmwareCheckRefreshWait.parks_for_explorer_refresh());
        let stored = serde_json::to_string(&PreingestionState::FirmwareCheckRefreshWait).unwrap();
        assert_eq!(stored, r#"{"state":"firmwarecheckrefreshwait"}"#);
        assert_eq!(
            serde_json::from_str::<PreingestionState>(&stored).unwrap(),
            PreingestionState::FirmwareCheckRefreshWait
        );
    }

    struct FindAllVersionsInput {
        regex_pattern: &'static str,
        inventories: Vec<(&'static str, Option<&'static str>)>,
    }

    #[test]
    fn find_all_versions_returns_each_populated_match() {
        check_values(
            [
                Check {
                    scenario: "anchored pattern returns its exact match",
                    input: FindAllVersionsInput {
                        regex_pattern: r"^BMC_Firmware$",
                        inventories: vec![
                            ("BMC_Firmware", Some("1.2.3")),
                            ("DPU_UEFI", Some("4.5.6")),
                        ],
                    },
                    expect: vec!["1.2.3".to_string()],
                },
                Check {
                    scenario: "returns matching versions in inventory order",
                    input: FindAllVersionsInput {
                        regex_pattern: r"BMC_Firmware",
                        inventories: vec![
                            ("BMC_Firmware_1", Some("1.2.3")),
                            ("BMC_Firmware_2", Some("2.3.4")),
                            ("BMC_Firmware_3", Some("3.4.5")),
                            ("DPU_UEFI", Some("4.5.6")),
                        ],
                    },
                    expect: vec![
                        "1.2.3".to_string(),
                        "2.3.4".to_string(),
                        "3.4.5".to_string(),
                    ],
                },
                Check {
                    scenario: "returns no versions when no inventory matches",
                    input: FindAllVersionsInput {
                        regex_pattern: r"^BMC_Firmware$",
                        inventories: vec![("DPU_UEFI", Some("4.5.6")), ("Other", Some("7.8.9"))],
                    },
                    expect: Vec::new(),
                },
                Check {
                    scenario: "skips a matching inventory without a version",
                    input: FindAllVersionsInput {
                        regex_pattern: r"BMC_Firmware",
                        inventories: vec![
                            ("BMC_Firmware_1", Some("1.2.3")),
                            ("BMC_Firmware_2", None),
                            ("BMC_Firmware_3", Some("3.4.5")),
                        ],
                    },
                    expect: vec!["1.2.3".to_string(), "3.4.5".to_string()],
                },
                Check {
                    scenario: "skips a matching inventory with an empty or blank version",
                    input: FindAllVersionsInput {
                        regex_pattern: r"BMC_Firmware",
                        inventories: vec![
                            ("BMC_Firmware_1", Some("1.2.3")),
                            ("BMC_Firmware_2", Some("")),
                            ("BMC_Firmware_3", Some("    ")),
                        ],
                    },
                    expect: vec!["1.2.3".to_string()],
                },
            ],
            |input| {
                let fw_info = create_test_firmware(FirmwareComponentType::Bmc, input.regex_pattern);
                let endpoint = create_test_endpoint(input.inventories);

                endpoint
                    .find_all_versions(&fw_info, FirmwareComponentType::Bmc)
                    .into_iter()
                    .cloned()
                    .collect()
            },
        );
    }

    /// The update manager compares the report's `Versions` map with the
    /// desired versions. A blank Redfish version must stay out of that map:
    /// recorded as "    " it would read as an installed, wrong version.
    #[test]
    fn parse_versions_leaves_blank_versions_out() {
        let fw_info = create_test_firmware(FirmwareComponentType::Nic, r"^NIC([3-9]|10)$");
        let mut report =
            create_test_endpoint(vec![("NIC3", Some("    ")), ("NIC4", Some("    "))]).report;

        let not_found = report.parse_versions(&fw_info);

        assert_eq!(not_found, vec![FirmwareComponentType::Nic]);
        assert!(report.versions.is_empty());
    }

    #[test]
    fn serialize_endpoint_exploration_error() {
        // test handling legacy format for the Unreachable error
        let report =
            EndpointExplorationReport::new_with_error(EndpointExplorationError::Unreachable {
                details: None,
            });

        let serialized = serde_json::to_string(&report).unwrap();
        assert_eq!(
            serialized,
            r#"{"EndpointType":"Unknown","LastExplorationError":{"Type":"Unreachable","Details":null}}"#
        );
        assert_eq!(
            serde_json::from_str::<EndpointExplorationReport>(&serialized).unwrap(),
            report
        );

        let report =
            EndpointExplorationReport::new_with_error(EndpointExplorationError::Unreachable {
                details: Some("test_details".to_string()),
            });

        let serialized = serde_json::to_string(&report).unwrap();
        assert_eq!(
            serialized,
            r#"{"EndpointType":"Unknown","LastExplorationError":{"Type":"Unreachable","Details":"test_details"}}"#
        );
        assert_eq!(
            serde_json::from_str::<EndpointExplorationReport>(&serialized).unwrap(),
            report
        );

        let mut report =
            EndpointExplorationReport::new_with_error(EndpointExplorationError::RedfishError {
                details: "test".to_string(),
                response_body: None,
                response_code: None,
            });

        let serialized = serde_json::to_string(&report).unwrap();
        assert_eq!(
            serialized,
            r#"{"EndpointType":"Unknown","LastExplorationError":{"Type":"RedfishError","Details":"test","ResponseBody":null,"ResponseCode":null}}"#
        );
        assert_eq!(
            serde_json::from_str::<EndpointExplorationReport>(&serialized).unwrap(),
            report
        );

        let serialized_nobody = r#"{"EndpointType":"Unknown","LastExplorationError":{"Type":"RedfishError","Details":"test"}}"#;
        assert_eq!(
            serde_json::from_str::<EndpointExplorationReport>(serialized_nobody).unwrap(),
            report
        );

        report.last_exploration_latency = Some(std::time::Duration::from_millis(1111));
        let serialized = serde_json::to_string(&report).unwrap();
        assert_eq!(
            serialized,
            r#"{"EndpointType":"Unknown","LastExplorationError":{"Type":"RedfishError","Details":"test","ResponseBody":null,"ResponseCode":null},"LastExplorationLatency":{"secs":1,"nanos":111000000}}"#
        );
        assert_eq!(
            serde_json::from_str::<EndpointExplorationReport>(&serialized).unwrap(),
            report
        );
    }

    #[test]
    fn serialize_explored_managed_host() {
        let host = ExploredManagedHost {
            host_bmc_ip: "1.2.3.4".parse().unwrap(),
            dpus: vec![ExploredDpu {
                bmc_ip: "1.2.3.5".parse().unwrap(),
                host_pf_mac_address: Some("11:22:33:44:55:66".parse().unwrap()),
                host_chassis_id: Some("Riser_Slot2_BlueField_3_Card".to_string()),
                report: Default::default(),
            }],
        };
        let serialized = serde_json::to_string(&host).unwrap();
        assert_eq!(
            serialized,
            r#"{"HostBmcIp":"1.2.3.4","Dpus":[{"BmcIp":"1.2.3.5","HostPfMacAddress":"11:22:33:44:55:66","HostChassisId":"Riser_Slot2_BlueField_3_Card"}]}"#
        );
        assert_eq!(
            serde_json::from_str::<ExploredManagedHost>(&serialized).unwrap(),
            host
        );

        let host = ExploredManagedHost {
            host_bmc_ip: "1.2.3.4".parse().unwrap(),
            dpus: vec![ExploredDpu {
                bmc_ip: "1.2.3.5".parse().unwrap(),
                host_pf_mac_address: None,
                host_chassis_id: None,
                report: Default::default(),
            }],
        };
        let serialized = serde_json::to_string(&host).unwrap();
        assert_eq!(
            serialized,
            r#"{"HostBmcIp":"1.2.3.4","Dpus":[{"BmcIp":"1.2.3.5","HostPfMacAddress":null}]}"#
        );
        assert_eq!(
            serde_json::from_str::<ExploredManagedHost>(&serialized).unwrap(),
            host
        );
        assert_eq!(
            serde_json::from_str::<ExploredManagedHost>(
                r#"{"HostBmcIp":"1.2.3.4","Dpus":[{"BmcIp":"1.2.3.5"}]}"#,
            )
            .unwrap(),
            host
        );
    }

    #[test]
    fn test_firmware_inventory() {
        let uefi_version = Some("4.5.0-46-gf57517d".to_string());
        let uefi_inventory = Inventory {
            id: "DPU_UEFI".to_string(),
            description: Some("Host image".to_string()),
            version: uefi_version.clone(),
            release_date: None,
            drive: None,
        };
        let report = EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            last_exploration_error: None,
            last_exploration_latency: None,
            component_integrities: None,
            component_integrity_unavailable: false,
            vendor: Some(bmc_vendor::BMCVendor::Nvidia),
            hardware_class: None,
            managers: vec![Manager {
                ethernet_interfaces: vec![],
                id: "bmc".to_string(),
                ipmi_port: None,
                firmware_version: None,
                model: None,
            }],
            systems: vec![ComputerSystem {
                ethernet_interfaces: vec![],
                id: "Bluefield".to_string(),
                manufacturer: None,
                model: None,
                serial_number: Some("MT2242XZ00NX".to_string()),
                attributes: ComputerSystemAttributes {
                    nic_mode: Some(BlueFieldOperatingMode::Dpu),
                    is_infinite_boot_enabled: None,
                },
                pcie_devices: vec![],
                base_mac: Some("A088C208804C".parse().unwrap()),
                power_state: PowerState::On,
                sku: None,
                boot_order: None,
                bios_version: None,
                serial_console_ssh_port: None,
                serial_console_ipmi_port: None,
                processors: None,
                part_number: None,
            }],
            chassis: vec![Chassis {
                id: "NIC.Slot.1".to_string(),
                manufacturer: None,
                model: None,
                serial_number: Some("MT2242XZ00NX".to_string()),
                part_number: None,
                sku: None,
                assemblies: Vec::new(),
                network_adapters: vec![],
                physical_slot_number: None,
                compute_tray_index: None,
                topology_id: None,
                revision_id: None,
            }],
            service: vec![
                Service {
                    id: "FirmwareInventory".to_string(),
                    inventories: vec![uefi_inventory],
                },
                Service {
                    id: "SoftwareInventory".to_string(),
                    inventories: vec![],
                },
            ],
            machine_id: None,
            versions: HashMap::default(),
            model: None,
            machine_setup_status: None,
            secure_boot_status: None,
            lockdown_status: None,
            power_shelf_id: None,
            switch_id: None,
            ..Default::default()
        };

        let inventory_map = report.get_inventory_map();
        // SoftwareInventory doesn't have inventories in it. So map should have only FW inventory.
        assert_eq!(inventory_map.len(), 1);
        assert_eq!(report.dpu_uefi_version(), uefi_version);
    }

    #[test]
    fn observed_host_bmc_version_requires_exact_non_blank_inventory() {
        let report_with_inventory = |id: &str, version: &str| EndpointExplorationReport {
            service: vec![Service {
                id: "FirmwareInventory".to_string(),
                inventories: vec![Inventory {
                    id: id.to_string(),
                    version: Some(version.to_string()),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };

        assert_eq!(
            report_with_inventory("BMC-Primary", "1.0.0").observed_host_bmc_version(),
            None,
            "only the exact Lenovo GB300 BMC inventory ID is accepted"
        );
        assert_eq!(
            report_with_inventory("BMC", " \t ").observed_host_bmc_version(),
            None,
            "blank BMC versions are treated as absent"
        );
        assert_eq!(
            report_with_inventory("BMC", " 1.0.0 ").observed_host_bmc_version(),
            Some("1.0.0"),
            "the exact BMC inventory version is trimmed"
        );
    }

    #[test]
    fn system_bios_version_selects_system_0_and_rejects_blank_values() {
        let report = EndpointExplorationReport {
            systems: vec![
                ComputerSystem {
                    id: "HGX_Baseboard_0".to_string(),
                    bios_version: Some("wrong-system-version".to_string()),
                    ..Default::default()
                },
                ComputerSystem {
                    id: "System_0".to_string(),
                    bios_version: Some(" GBHC01A_01.05.0 ".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            report.system_bios_version(),
            Some("GBHC01A_01.05.0"),
            "System_0 must be selected even when the HGX baseboard appears first"
        );

        let blank_report = EndpointExplorationReport {
            systems: vec![ComputerSystem {
                id: "System_0".to_string(),
                bios_version: Some("  ".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            blank_report.system_bios_version(),
            None,
            "blank System_0 BIOS versions are treated as absent"
        );
    }

    /// Verifies GB200 firmware inventory fills only a missing host BIOS observation.
    #[test]
    fn observed_host_bios_version_prefers_system_and_falls_back_to_gb200_inventory() {
        struct BiosVersionCase {
            system_version: Option<&'static str>,
            inventory_version: Option<&'static str>,
        }

        let report = |system_version: Option<&str>, inventory_version: Option<&str>| {
            EndpointExplorationReport {
                systems: vec![ComputerSystem {
                    id: "System_0".to_string(),
                    bios_version: system_version.map(str::to_string),
                    ..Default::default()
                }],
                service: vec![Service {
                    id: "FirmwareInventory".to_string(),
                    inventories: inventory_version
                        .map(|version| Inventory {
                            id: GB200_HOST_BIOS_INVENTORY_ID.to_string(),
                            version: Some(version.to_string()),
                            ..Default::default()
                        })
                        .into_iter()
                        .collect(),
                }],
                ..Default::default()
            }
        };

        value_scenarios!(
            run = |case: BiosVersionCase| {
                report(case.system_version, case.inventory_version)
                    .observed_host_bios_version()
                    .map(str::to_string)
            };
            "host BIOS source precedence and normalization" {
                // The standard Redfish property must win when both sources are usable.
                BiosVersionCase {
                    system_version: Some("system-version"),
                    inventory_version: Some("inventory-version"),
                } => Some("system-version".to_string()),

                // An absent System_0 value activates GB200's trimmed inventory fallback.
                BiosVersionCase {
                    system_version: None,
                    inventory_version: Some(" inventory-version "),
                } => Some("inventory-version".to_string()),

                // Missing sources represent no observation, rather than malformed values.
                BiosVersionCase {
                    system_version: None,
                    inventory_version: None,
                } => None,

                // Whitespace-only values are present but unusable and must normalize to absence.
                BiosVersionCase {
                    system_version: Some(" \t "),
                    inventory_version: Some("  "),
                } => None,
            }
        );
    }

    #[test]
    fn computer_system_bios_version_is_json_compatible() {
        let system = ComputerSystem {
            id: "System_0".to_string(),
            bios_version: Some("GBHC01A_01.05.0".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&system).unwrap();
        assert_eq!(
            serde_json::from_str::<ComputerSystem>(&json).unwrap(),
            system,
            "BiosVersion must round-trip through the exploration-report JSON"
        );

        let without_bios = serde_json::from_str::<ComputerSystem>(r#"{"Id":"System_0"}"#).unwrap();
        assert_eq!(
            without_bios.bios_version, None,
            "older JSON without BiosVersion must remain deserializable"
        );
    }

    #[test]
    fn generate_machine_id_for_dpu() {
        let mut report = EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            last_exploration_error: None,
            last_exploration_latency: None,
            component_integrities: None,
            component_integrity_unavailable: false,
            vendor: Some(bmc_vendor::BMCVendor::Nvidia),
            hardware_class: None,
            managers: vec![Manager {
                ethernet_interfaces: vec![],
                id: "bmc".to_string(),
                ipmi_port: None,
                firmware_version: None,
                model: None,
            }],
            systems: vec![ComputerSystem {
                ethernet_interfaces: vec![],
                id: "Bluefield".to_string(),
                manufacturer: None,
                model: None,
                serial_number: Some("MT2242XZ00NX".to_string()),
                attributes: ComputerSystemAttributes {
                    nic_mode: Some(BlueFieldOperatingMode::Dpu),
                    is_infinite_boot_enabled: None,
                },
                pcie_devices: vec![],
                base_mac: Some("A088C208804C".parse().unwrap()),
                power_state: PowerState::On,
                sku: None,
                boot_order: None,
                bios_version: None,
                serial_console_ssh_port: None,
                serial_console_ipmi_port: None,
                processors: None,
                part_number: None,
            }],
            chassis: vec![Chassis {
                id: "NIC.Slot.1".to_string(),
                manufacturer: None,
                model: None,
                serial_number: Some("MT2242XZ00NX".to_string()),
                part_number: None,
                sku: None,
                assemblies: Vec::new(),
                network_adapters: vec![],
                physical_slot_number: None,
                compute_tray_index: None,
                topology_id: None,
                revision_id: None,
            }],
            service: vec![
                Service {
                    id: "FirmwareInventory".to_string(),
                    inventories: vec![],
                },
                Service {
                    id: "SoftwareInventory".to_string(),
                    inventories: vec![],
                },
            ],
            machine_id: None,
            versions: HashMap::default(),
            model: None,
            machine_setup_status: None,
            secure_boot_status: None,
            lockdown_status: None,
            power_shelf_id: None,
            switch_id: None,
            ..Default::default()
        };
        report
            .generate_machine_id(false)
            .expect("Error generating machine ID");

        let machine_id = report.machine_id.unwrap();

        assert_eq!(
            machine_id.to_string(),
            "fm100dsbiu5ckus880v8407u0mkcensa39cule26im5gnpvmuufckacguc0"
        );

        // Check whether the MachineId is equal to what we generate inband
        let data = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/hardware_info/test_data/dpu_info.json"
        ));
        let info = serde_json::from_slice::<HardwareInfo>(data).unwrap();
        let hardware_info_machine_id = from_hardware_info(&info).unwrap();
        assert_eq!(hardware_info_machine_id, machine_id);

        // Check the MachineId serialization and deserialization
        let serialized = serde_json::to_string(&report).unwrap();
        assert!(serialized.contains(
            r#""MachineId":"fm100dsbiu5ckus880v8407u0mkcensa39cule26im5gnpvmuufckacguc0""#
        ));
        let deserialized = serde_json::from_str::<EndpointExplorationReport>(&serialized).unwrap();
        assert_eq!(deserialized.machine_id.unwrap(), machine_id);
    }

    /// `UefiDevicePath::from_str` parses a UEFI PciRoot/Pci device path into a
    /// dotted decimal address, requiring at least one Pci node after PciRoot.
    #[test]
    fn test_uefi_device_path() {
        check_cases(
            [
                Case {
                    scenario: "two Pci nodes",
                    input: "PciRoot(0X2)/Pci(0x1,0X0)/Pci(0X0,0x1)",
                    expect: Yields("2.1.0.0.1".to_string()),
                },
                Case {
                    scenario: "trailing MAC discarded",
                    input: "PciRoot(0x11)/Pci(0x1,0x0)/Pci(0x0,0xa)/MAC(A088C20C87C6,0x1)",
                    expect: Yields("17.1.0.0.10".to_string()),
                },
                Case {
                    // NIC attached directly to a root port (no PCI-PCI bridge upstream).
                    scenario: "single Pci node on a root port",
                    input: "PciRoot(0x7)/Pci(0x0,0x0)/MAC(525400A8282F,0x1)",
                    expect: Yields("7.0.0".to_string()),
                },
                Case {
                    // Three Pci nodes (NIC behind two upstream bridges/switches).
                    scenario: "three Pci nodes",
                    input: "PciRoot(0x0)/Pci(0x1,0x0)/Pci(0x0,0x0)/Pci(0x0,0x0)",
                    expect: Yields("0.1.0.0.0.0.0".to_string()),
                },
                Case {
                    scenario: "vendor and memory-mapped prefix",
                    input: "VenHw(1E5A432C-0466-4D31-B009-D4D9239271D3)/MemoryMapped(0xB,0x14140000,0x14141FFF)/PciRoot(0x16)/Pci(0x0,0x0)/Pci(0x0,0x0)",
                    expect: Yields("22.0.0.0.0".to_string()),
                },
                Case {
                    // PciRoot without any Pci node should fail.
                    scenario: "PciRoot without any Pci node",
                    input: "PciRoot(0x7)/MAC(525400A8282F,0x1)",
                    expect: Fails,
                },
                Case {
                    scenario: "embedded hexadecimal prefix",
                    input: "PciRoot(0x10x2)/Pci(0x0,0x0)",
                    expect: Fails,
                },
            ],
            // The error type is String, but the failing row only asserts that it
            // errors, so discard it; yield the dotted address on success.
            |path| UefiDevicePath::from_str(path).map(|u| u.0).map_err(drop),
        );

        let malformed = "PciRoot(0x7)/Pci(not-hex,0x0)";
        assert!(
            UefiDevicePath::from_str(malformed)
                .unwrap_err()
                .contains(malformed)
        );
    }

    #[test]
    fn uefi_device_path_json_remains_a_normalized_string() {
        let path = UefiDevicePath::from_str(
            "PciRoot(0x11)/Pci(0x1,0x0)/Pci(0x0,0xa)/MAC(A088C20C87C6,0x1)",
        )
        .unwrap();

        let json = serde_json::to_string(&path).unwrap();
        assert_eq!(json, r#""17.1.0.0.10""#);
        assert_eq!(serde_json::from_str::<UefiDevicePath>(&json).unwrap(), path);
    }

    #[test]
    fn rack_position_uses_first_chassis_value_per_field() {
        // Test that rack_position uses "first wins" strategy
        let report = EndpointExplorationReport {
            chassis: vec![
                Chassis {
                    id: "chassis_0".to_string(),
                    physical_slot_number: Some(1),
                    compute_tray_index: None,
                    topology_id: Some(10),
                    revision_id: None,
                    ..Default::default()
                },
                Chassis {
                    id: "chassis_1".to_string(),
                    physical_slot_number: Some(2), // should be ignored (first wins)
                    compute_tray_index: Some(5),
                    topology_id: Some(20), // should be ignored (first wins)
                    revision_id: Some(3),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let position = report.rack_position();

        // First chassis has physical_slot_number=1, so we get 1 (not 2)
        assert_eq!(position.physical_slot_number, Some(1));
        // First chassis has no compute_tray_index, second has 5, so we get 5
        assert_eq!(position.compute_tray_index, Some(5));
        // First chassis has topology_id=10, so we get 10 (not 20)
        assert_eq!(position.topology_id, Some(10));
        // First chassis has no revision_id, second has 3, so we get 3
        assert_eq!(position.revision_id, Some(3));
    }

    #[test]
    fn rack_position_without_position_data() {
        // Test when no chassis has position info
        let report = EndpointExplorationReport {
            chassis: vec![Chassis {
                id: "chassis_0".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let position = report.rack_position();

        assert_eq!(position.physical_slot_number, None);
        assert_eq!(position.compute_tray_index, None);
        assert_eq!(position.topology_id, None);
        assert_eq!(position.revision_id, None);
    }

    #[test]
    fn rack_position_without_inventory() {
        // Test when there are no chassis entries
        let report = EndpointExplorationReport {
            chassis: vec![],
            ..Default::default()
        };

        let position = report.rack_position();

        assert_eq!(position.physical_slot_number, None);
        assert_eq!(position.compute_tray_index, None);
        assert_eq!(position.topology_id, None);
        assert_eq!(position.revision_id, None);
    }

    // is_power_shelf identifies a power shelf either by a chassis id containing
    // "powershelf" (manufacturer irrelevant) or by the generic "chassis" id paired
    // with a Lite-On or Delta manufacturer. Any other id/manufacturer pairing is
    // not a power shelf. Each row supplies a single chassis's id + manufacturer.
    #[test]
    fn is_power_shelf_by_chassis_id_or_manufacturer() {
        struct ChassisInput {
            id: &'static str,
            manufacturer: Option<&'static str>,
        }
        value_scenarios!(
            run = |ChassisInput { id, manufacturer }| {
                EndpointExplorationReport {
                    chassis: vec![Chassis {
                        id: id.to_string(),
                        manufacturer: manufacturer.map(str::to_string),
                        ..Default::default()
                    }],
                    ..Default::default()
                }
                .is_power_shelf()
            };
            "powershelf chassis id (manufacturer irrelevant)" {
                ChassisInput {
                    id: "powershelf",
                    manufacturer: Some("doesnt-matter-in-this-case"),
                } => true,
            }

            "generic chassis id + Lite-On manufacturer" {
                ChassisInput {
                    id: "chassis",
                    manufacturer: Some("LITE-ON TECHNOLOGY CORP."),
                } => true,
            }

            "generic chassis id + Delta manufacturer" {
                ChassisInput {
                    id: "chassis",
                    manufacturer: Some("DELTA"),
                } => true,
            }

            "generic chassis id + other manufacturer" {
                ChassisInput {
                    id: "chassis",
                    manufacturer: Some("Dell Inc."),
                } => false,
            }

            "generic chassis id + no manufacturer" {
                ChassisInput {
                    id: "chassis",
                    manufacturer: None,
                } => false,
            }
        );
    }

    // `generate_switch_id` prefers the `MGX_NVSwitch_0` chassis serial (GB200)
    // and otherwise falls back to `Chassis_0` (Vera Rubin). A primary serial
    // that is missing, the `"NA"` placeholder, empty, or whitespace-only is
    // unusable and must not block the fallback. Each row varies only the
    // primary serial; `Chassis_0` always carries a real one, so the resulting
    // `SwitchId` reveals which chassis was selected.
    #[test]
    fn generate_switch_id_falls_back_when_primary_serial_unusable() {
        fn expected_switch_id(serial: &str) -> SwitchId {
            switch_id::from_hardware_info_with_type(
                serial,
                "NVIDIA",
                "Switch",
                SwitchIdSource::ProductBoardChassisSerial,
                SwitchType::NvLink,
            )
            .unwrap()
        }

        value_scenarios!(
            run = |primary_serial: Option<&'static str>| {
                let mut report = EndpointExplorationReport {
                    chassis: vec![
                        Chassis {
                            id: "MGX_NVSwitch_0".to_string(),
                            serial_number: primary_serial.map(str::to_string),
                            ..Default::default()
                        },
                        Chassis {
                            id: "Chassis_0".to_string(),
                            serial_number: Some("CHASSIS0".to_string()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                };

                let switch_id = report.generate_switch_id().unwrap().unwrap();
                let serial = report.switch_chassis().unwrap().serial_number.clone().unwrap();

                (switch_id, serial)
            };

            "valid primary serial is used" {
                Some("MGX0") => (expected_switch_id("MGX0"), "MGX0".to_string()),
            }

            "missing primary serial falls back to Chassis_0" {
                None => (expected_switch_id("CHASSIS0"), "CHASSIS0".to_string()),
            }

            "NA primary serial falls back to Chassis_0" {
                Some("NA") => (expected_switch_id("CHASSIS0"), "CHASSIS0".to_string()),
            }

            "empty primary serial falls back to Chassis_0" {
                Some("") => (expected_switch_id("CHASSIS0"), "CHASSIS0".to_string()),
            }

            "whitespace-only primary serial falls back to Chassis_0" {
                Some("   ") => (expected_switch_id("CHASSIS0"), "CHASSIS0".to_string()),
            }
        );
    }

    /// `find_interface_id_for_mac` returns the Redfish interface id of the host
    /// ethernet interface whose MAC matches, treating a missing or empty id (and
    /// an unknown MAC) as absent so a last-known-good capture is never clobbered.
    #[test]
    fn find_interface_id_for_mac() {
        let mac = MacAddress::new([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]);
        let other = MacAddress::new([0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);

        // Report with two interfaces: `other` then `mac`, both with ids.
        let two_iface_report = EndpointExplorationReport {
            systems: vec![ComputerSystem {
                ethernet_interfaces: vec![
                    EthernetInterface {
                        id: Some("NIC.Embedded.1".to_string()),
                        mac_address: Some(other),
                        ..Default::default()
                    },
                    EthernetInterface {
                        id: Some("NIC.Slot.7-1-1".to_string()),
                        mac_address: Some(mac),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        // Single interface carrying `mac` but no usable id.
        let single_iface_report = |id: Option<String>| EndpointExplorationReport {
            systems: vec![ComputerSystem {
                ethernet_interfaces: vec![EthernetInterface {
                    id,
                    mac_address: Some(mac),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        scenarios!(
            run = |(report, mac)| {
                report
                    .find_interface_id_for_mac(mac)
                    .map(str::to_string)
                    .ok_or(())
            };
            "matching MAC yields its interface id" {
                (two_iface_report.clone(), mac) => Yields("NIC.Slot.7-1-1".to_string()),
            }

            "unknown MAC -> None (keeps last-known-good record)" {
                (two_iface_report, MacAddress::new([0, 0, 0, 0, 0, 0])) => Fails,
            }

            "MAC present but no interface id -> no complete pair" {
                (single_iface_report(None), mac) => Fails,
            }

            "empty id treated as absent (don't clobber stored boot interface)" {
                (single_iface_report(Some(String::new())), mac) => Fails,
            }
        );
    }

    /// A `ComputerSystem` deserializes regardless of the `BaseMac` field: a valid
    /// value parses through, while an invalid, null, or missing one becomes `None`.
    /// Each row projects to the resulting `base_mac`.
    #[test]
    fn test_computer_system_base_mac_deserialization() {
        scenarios!(
            // Deserialize and project to base_mac; every row is expected to
            // deserialize, so the (non-PartialEq) serde error is discarded.
            run = |json| {
                serde_json::from_value::<ComputerSystem>(json)
                    .map(|system| system.base_mac)
                    .map_err(drop)
            };
            "invalid BaseMac -> None" {
                serde_json::json!({
                    "EthernetInterfaces": [],
                    "Id": "Bluefield",
                    "Manufacturer": "Nvidia",
                    "Model": "Bluefield-3 DPU",
                    "SerialNumber": "ABC1234",
                    "Attributes": {},
                    "PcieDevices": [],
                    "BaseMac": "pe:",
                    "PowerState": "On"
                }) => Yields(None),
            }

            "valid BaseMac parses through" {
                serde_json::json!({
                    "EthernetInterfaces": [],
                    "Id": "Bluefield",
                    "Manufacturer": "Nvidia",
                    "Model": "Bluefield-3 DPU",
                    "SerialNumber": "ABC1234",
                    "Attributes": {},
                    "PcieDevices": [],
                    "BaseMac": "A088C208804C",
                    "PowerState": "On"
                }) => Yields(Some("A088C208804C".parse().unwrap())),
            }

            "null BaseMac -> None" {
                serde_json::json!({
                    "EthernetInterfaces": [],
                    "Id": "Bluefield",
                    "Manufacturer": "Nvidia",
                    "Model": "Bluefield-3 DPU",
                    "SerialNumber": "ABC1234",
                    "Attributes": {},
                    "PcieDevices": [],
                    "BaseMac": null,
                    "PowerState": "On"
                }) => Yields(None),
            }

            "missing BaseMac -> None" {
                serde_json::json!({
                    "EthernetInterfaces": [],
                    "Id": "Bluefield",
                    "Manufacturer": "Nvidia",
                    "Model": "Bluefield-3 DPU",
                    "SerialNumber": "ABC1234",
                    "Attributes": {},
                    "PcieDevices": [],
                    "PowerState": "On"
                }) => Yields(None),
            }
        );
    }

    /// The chassis SKU is stored under the Redfish `SKU` key, and reports saved
    /// before it was collected still deserialize without one.
    #[test]
    fn chassis_sku_uses_redfish_key_and_is_optional() {
        let chassis = Chassis {
            id: "HGX_GPU_0".to_string(),
            sku: Some("0x6C070000".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_value(&chassis).unwrap();
        assert_eq!(json["SKU"], "0x6C070000");
        assert_eq!(serde_json::from_value::<Chassis>(json).unwrap(), chassis);

        let older = serde_json::json!({ "Id": "HGX_GPU_0", "SerialNumber": "1653" });
        let chassis = serde_json::from_value::<Chassis>(older).unwrap();
        assert_eq!(chassis.sku, None);
        assert!(serde_json::to_value(&chassis).unwrap().get("SKU").is_none());
    }

    /// A GPU gets a SKU only when every GPU chassis carrying its serial agrees on
    /// one value. Serials compare after trimming; SKUs are returned as reported.
    #[test]
    fn gpu_chassis_sku_for_gpu_serial() {
        value_scenarios!(
            run = |(gpu_chassis, gpu_serial): (Vec<GpuChassisSku>, &str)| {
                GpuChassisSku::sku_for_gpu_serial(&gpu_chassis, gpu_serial).map(str::to_string)
            };
            "single matching chassis" {
                (vec![gpu_chassis("1653A", "0x6C070000"), gpu_chassis("1653B", "0x6D070000")], "1653B")
                    => Some("0x6D070000".to_string()),
            }

            "board serial shared by GPUs with the same SKU" {
                (vec![gpu_chassis("1653A", "0x6C070000"), gpu_chassis("1653A", "0x6C070000")], "1653A")
                    => Some("0x6C070000".to_string()),
            }

            "GB300 board serial shared by GPUs with different SKUs" {
                (vec![gpu_chassis("1653A", "0x6C070000"), gpu_chassis("1653A", "0x6D070000")], "1653A")
                    => None,
            }

            "board serial shared with a GPU that reports no SKU" {
                (vec![gpu_chassis("1653A", "0x6C070000"), gpu_chassis_without_sku(Some("1653A"))], "1653A")
                    => None,
            }

            "serials compare after trimming" {
                (vec![gpu_chassis(" 1653A ", "0x6C070000")], "1653A\n") => Some("0x6C070000".to_string()),
            }

            "no chassis with the GPU serial" {
                (vec![gpu_chassis("1653A", "0x6C070000")], "1653C") => None,
            }

            "chassis without a serial does not match" {
                (vec![GpuChassisSku { serial_number: None, sku: Some("0x6C070000".to_string()) }], "1653A")
                    => None,
            }

            "blank GPU serial does not match a blank chassis serial" {
                (vec![gpu_chassis("", "0x6C070000")], " ") => None,
            }
        );
    }

    /// A GPU chassis needs a model, and `NA` or a blank value is no SKU.
    #[test]
    fn gpu_chassis_sku_from_reported() {
        value_scenarios!(
            run = |(model, sku): (Option<&str>, Option<&str>)| {
                GpuChassisSku::from_reported(Some("1653A".to_string()), model, sku.map(str::to_string))
            };
            "GPU chassis keeps its SKU as reported" {
                (Some("NVIDIA GB300"), Some("0x6C070000")) => Some(gpu_chassis("1653A", "0x6C070000")),
            }

            "NA is no SKU" {
                (Some("NVIDIA GB300"), Some("NA")) => Some(gpu_chassis_without_sku(Some("1653A"))),
            }

            "blank is no SKU" {
                (Some("NVIDIA GB300"), Some(" ")) => Some(gpu_chassis_without_sku(Some("1653A"))),
            }

            "Vera Rubin chassis without a model is not a GPU" {
                (None, Some("0x18000002")) => None,
            }

            "blank model is not a GPU" {
                (Some(" "), Some("0x18000002")) => None,
            }
        );
    }

    /// A Machine reports each SKU its GPU chassis report once, regardless of which
    /// GPU carries it.
    #[test]
    fn gpu_chassis_distinct_skus() {
        value_scenarios!(
            run = |gpu_chassis: Vec<GpuChassisSku>| GpuChassisSku::distinct_skus(&gpu_chassis);
            "GB300 tray with two boards sharing serials" {
                vec![
                    gpu_chassis("1653A", "0x6D070000"),
                    gpu_chassis("1653A", "0x6C070000"),
                    gpu_chassis("1653B", "0x6D070000"),
                    gpu_chassis("1653B", "0x6C070000"),
                ] => vec!["0x6C070000".to_string(), "0x6D070000".to_string()],
            }

            "chassis without a SKU are skipped" {
                vec![gpu_chassis("1653A", "0xF1050000"), gpu_chassis_without_sku(Some("1653A"))]
                    => vec!["0xF1050000".to_string()],
            }

            "no SKU reported" {
                vec![gpu_chassis_without_sku(None)] => Vec::<String>::new(),
            }
        );
    }

    fn gpu_chassis(serial_number: &str, sku: &str) -> GpuChassisSku {
        GpuChassisSku {
            serial_number: Some(serial_number.to_string()),
            sku: Some(sku.to_string()),
        }
    }

    fn gpu_chassis_without_sku(serial_number: Option<&str>) -> GpuChassisSku {
        GpuChassisSku {
            serial_number: serial_number.map(str::to_string),
            sku: None,
        }
    }
}
