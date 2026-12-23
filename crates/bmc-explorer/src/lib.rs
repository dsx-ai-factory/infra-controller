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

//! Collects Redfish inventory into exploration reports.
//!
//! When extending exploration, separate resource collection, model conversion,
//! and report analysis. Collect the required resources into `Explored*` objects
//! before constructing model records. Their `to_model()` methods operate on
//! collected data without BMC requests; derived report values are computed by
//! the consumers that need them.
//!
//! Use configuration to control which resources and links are explored, reusing
//! the same collection path for a resource kind across use cases. Keep collected
//! inventory independent of which member a particular consumer will use. For
//! optional inventory, preserve the distinction between collection that was not
//! requested and requested collection with no usable members.
//!
//! Prefer `nv_redfish` resource accessors, including OEM accessors. Where an
//! accessor is missing, use the typed SDK schema exposed by `raw()` rather than
//! defining a parallel payload schema. If `nv-redfish` does not support a
//! required resource, add that support to `nv-redfish` first, then use it in
//! `bmc-explorer`. Decode vendor/OEM data in the explorer and pass normalized
//! values to the model, retaining only fields needed by report consumers.
//!
//! Resource selection, precedence between sources, and decisions spanning
//! resources belong to consumers of the completed report. Individual resource
//! conversion normalizes its own fields; `Explored*` objects retain the inputs
//! rather than caching the outcome of a report-level decision.

mod chassis;
mod component_integrity;
mod computer_system;
mod drives;
mod error;
pub mod hw;
mod inventories;
mod manager;
mod network_adapter;
mod processors;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
use std::collections::HashMap;
use std::convert::identity;
use std::sync::Arc;
use std::time::Duration;

use bmc_platform::ServiceRootIdentity;
use carbide_network::BaseMac;
use carbide_network::ip::IpAddressFamily;
use chassis::ExploredChassisCollection;
use component_integrity::ExploredComponentIntegrity;
use computer_system::ExploredComputerSystem;
pub use computer_system::model_power_state;
use drives::ExploredDrives;
pub use error::Error;
use error::FIRMWARE_INVENTORIES;
use inventories::ExploredInventories;
use itertools::Itertools;
use mac_address::MacAddress;
use manager::ExploredManager;
use model::site_explorer::{
    ComputerSystem, EndpointExplorationReport, EndpointType, InternalLockdownStatus,
    LockdownStatus, MachineSetupDiff, MachineSetupStatus, Service, ServiceRoot as ModelServiceRoot,
    derive_hardware_class,
};
use nv_redfish::computer_system::BootOption;
use nv_redfish::core::{BmcError as _, BmcErrorClass, ODataId};
use nv_redfish::oem::ami::config_bmc::{
    LockdownBiosSettingsChangeState, LockdownBiosUpgradeDowngradeState,
};
use nv_redfish::oem::lenovo::computer_system::{FpMode, PortSwitchingTo};
use nv_redfish::oem::lenovo::manager::KcsState;
use nv_redfish::oem::lenovo::security_service::FwRollbackState;
use nv_redfish::oem::oem_value;
use nv_redfish::oem::supermicro::Privilege as SupermicroPrivilege;
use nv_redfish::schema::computer_system::BootSource;
use nv_redfish::schema::host_interface::{
    AuthenticationMode, HostInterface as HostInterfaceSchema,
};
pub use nv_redfish::service_root::Product;
use nv_redfish::service_root::Vendor;
use nv_redfish::{Bmc, ServiceRoot};
pub use processors::ProcessorExt;

#[derive(PartialEq, Eq)]
pub enum ErrorClass {
    NotFound,
    InternalServerError,
}

pub type ErrorClassifier<'a, B> = &'a (dyn Fn(&<B as Bmc>::Error) -> Option<ErrorClass> + Sync);

/// The [`ErrorClassifier`] for nv-redfish's HTTP client.
pub fn nv_redfish_error_class(
    error: &nv_redfish::bmc_http::reqwest::BmcError,
) -> Option<ErrorClass> {
    match error {
        nv_redfish::bmc_http::reqwest::BmcError::InvalidResponse { status, .. } => {
            match status.as_u16() {
                404 => Some(ErrorClass::NotFound),
                500 => Some(ErrorClass::InternalServerError),
                _ => None,
            }
        }
        _ => None,
    }
}

fn is_bluefield_system_id(id: &str) -> bool {
    matches!(id, "Bluefield" | "BlueField_0")
}

fn is_hgx_baseboard_system_id(id: &str) -> bool {
    id.starts_with("HGX_Baseboard_")
}

/// The Vera Rubin compute-tray host BMC the service root names, if it names
/// one: NVIDIA's or Ingrasys's.
fn vera_rubin_type<B: Bmc>(root: &ServiceRoot<B>) -> Option<hw::HwType> {
    match root.product()?.into_inner() {
        "VR NVL72" => Some(hw::HwType::VeraRubin),
        "IGS-VR-NVL72" if root.vendor() == Some(Vendor::new("Ingrasys")) => {
            Some(hw::HwType::IngrasysVeraRubin)
        }
        _ => None,
    }
}

/// Selects a Redfish chassis whose Assembly link should be followed.
pub type ChassisAssemblyFilter<'a> =
    &'a (dyn Fn(&nv_redfish::schema::chassis::Chassis) -> bool + Sync);

/// Inventory to collect and the host setup to check during one Redfish probe.
pub struct Config<'a, B: Bmc> {
    /// Expected HTTP boot NIC. Without a MAC, only checks that require it are skipped.
    pub boot_interface_mac: Option<MacAddress>,
    /// Address family to verify even when the NIC is unknown. An IPv6
    /// request reports setup as not ready when inventory collection succeeds;
    /// no platform here verifies IPv6 HTTP boot.
    pub boot_address_family: IpAddressFamily,
    pub error_classifier: ErrorClassifier<'a, B>,
    pub retry_timeout: Duration,
    /// Follow the Assembly link when this predicate matches the chassis.
    pub collect_chassis_assembly: ChassisAssemblyFilter<'a>,
    /// Whether to read drive firmware versions from the primary system's
    /// Storage subsystems and report each enabled drive with a usable model
    /// and version as a `Drive_<Model>_<DriveId>` firmware inventory entry.
    /// Costs one request per Storage subsystem and per drive.
    pub explore_drive_firmware: bool,
}

impl<B: Bmc> Config<'_, B> {
    /// Inventory can succeed on an endpoint with no host firmware, such as a
    /// power shelf. It does not satisfy an explicit IPv6 HTTP boot check.
    fn setup_status(&self, mut diffs: Vec<MachineSetupDiff>) -> MachineSetupStatus {
        if self.boot_address_family == IpAddressFamily::Ipv6 {
            diffs.push(MachineSetupDiff {
                key: "boot_first".into(),
                expected: self
                    .boot_interface_mac
                    .map_or_else(|| "IPv6 HTTP".into(), |mac| format!("IPv6 HTTP on {mac}")),
                actual: "IPv6 HTTP boot verification is not supported".into(),
            });
        }
        MachineSetupStatus {
            is_done: diffs.is_empty(),
            diffs,
            evaluated_boot_interface: None,
        }
    }
}

pub fn is_bf4_product(product: Option<Product<&str>>) -> bool {
    // TODO: we should use part_number similar to BF3.
    product == Some(Product::new("B4240V")) || product == Some(Product::new("BlueField-4"))
}

/// Exclude the IRoT NIC chassis from BlueField-4 exploration.
fn should_fetch_bf4_chassis_except_irot_nic(odata_id: &ODataId) -> bool {
    odata_id.last_segment() != Some("BlueField_IRoT_NIC_0")
}

/// Builds the chassis exploration config shared by [`nv_generate_exploration_report`]
/// and the [`detect_hw_type`] accessor, so detection cannot drift between them.
fn build_chassis_explore_config<'a, B: Bmc>(
    root: &ServiceRoot<B>,
    collect_chassis_assembly: ChassisAssemblyFilter<'a>,
) -> chassis::Config<'a> {
    let is_nvidia_vendor = root.vendor() == Some(Vendor::new("Nvidia"))
        || root.vendor() == Some(Vendor::new("NVIDIA"));
    let need_bf4_network_device_fns = is_nvidia_vendor && is_bf4_product(root.product());

    chassis::Config {
        collect_chassis_assembly,
        network_adapter: network_adapter::Config {
            // Dell exploration needs NDF data for host-DPU pairing. BF4 needs
            // NDF0 `PermanentMACAddress` to derive PF0 base MAC as (NDF0 - 0x10)
            // while some BMC firmware does not expose ComputerSystem BaseMAC.
            need_network_device_fns: root.vendor() == Some(Vendor::new("Dell"))
                || need_bf4_network_device_fns,
        },
        // BlueField-3 DPU (Tested on BF-25.10-9 firmware) has issue
        // with ERoT chassis. It stucks sometimes until next request
        // of BlueField_ERoT. Because carbide doesn't need
        // BlueField_ERoT we just skip it.
        // GB200/GB300 host BMCs: the BMC's ERoT chassis intermittently
        // times out the same way, and carbide doesn't need it either.
        lazy_fetch: if is_nvidia_vendor && is_bf4_product(root.product()) {
            Some(should_fetch_bf4_chassis_except_irot_nic)
        } else if root.vendor() == Some(Vendor::new("NVIDIA"))
            && root.product() == Some(Product::new("GB BMC"))
        {
            Some(|odata_id| odata_id.last_segment() != Some("ERoT_BMC_0"))
        } else {
            (root.vendor() == Some(Vendor::new("Nvidia"))
                && root.product() == Some(Product::new("BlueField-3 DPU")))
            .then_some(|odata_id| odata_id.last_segment() != Some("Bluefield_ERoT"))
        },
        // Supermicro lists the RAID storage enclosure in the chassis collection
        // while the host is rebooting, but fetching it returns 404 until the
        // controller is up. Skip a listed chassis that answers 404 for the cycle
        // rather than failing the whole exploration.
        skip_not_found_members: root.vendor() == Some(Vendor::new("Supermicro")),
    }
}

/// Index of the host system among a BMC's systems: the first that reports a
/// BIOS and is not an HGX GPU baseboard, otherwise the first. BMCs list
/// baseboards before or after the host, and a baseboard can carry a BIOS link
/// aggregated from the HMC, so neither member order nor the link alone
/// identifies the host. `None` when the BMC lists no systems.
pub fn primary_system_index<B: Bmc>(
    systems: &[nv_redfish::computer_system::ComputerSystem<B>],
) -> Option<usize> {
    if systems.is_empty() {
        return None;
    }
    Some(
        systems
            .iter()
            .position(|system| {
                system.raw().bios.is_some() && !is_hgx_baseboard_system_id(&system.raw().id)
            })
            .unwrap_or(0),
    )
}

/// Index of the manager for `system` among a BMC's managers: the one whose
/// `ManagerForServers` links `system`, otherwise the first, as for BMCs that
/// don't populate the link or list no systems. `None` when the BMC lists no
/// managers.
pub fn primary_manager_index<B: Bmc>(
    managers: &[nv_redfish::manager::Manager<B>],
    system: Option<&nv_redfish::computer_system::ComputerSystem<B>>,
) -> Option<usize> {
    if managers.is_empty() {
        return None;
    }
    let linked = system.and_then(|system| {
        managers.iter().position(|manager| {
            manager
                .raw()
                .links
                .as_ref()
                .and_then(|links| links.manager_for_servers.as_ref())
                .is_some_and(|servers| {
                    servers
                        .iter()
                        .any(|server| *server.id() == system.raw().odata_id)
                })
        })
    });
    Some(linked.unwrap_or(0))
}

/// Collects Redfish inventory and compares it with the requested host setup.
/// An unsupported boot check adds a setup difference; it does not skip required
/// inventory reads. The primary System may omit its BootOptions link, but a
/// failed read of an advertised collection or member is an exploration error.
#[tracing::instrument(name = "generate_exploration_report", skip_all)]
pub async fn nv_generate_exploration_report<B: Bmc>(
    mut root: Arc<ServiceRoot<B>>,
    config: &Config<'_, B>,
) -> Result<EndpointExplorationReport, Error<B>> {
    let chassis_explore_config =
        build_chassis_explore_config(&root, config.collect_chassis_assembly);
    let mut explored_chassis =
        ExploredChassisCollection::explore(&root, &chassis_explore_config, config.error_classifier)
            .await?;
    let explored_inventories = ExploredInventories::explore(&root).await;
    let explored_component_integrities = ExploredComponentIntegrity::explore(&root).await;

    // Keep the temporary ComputerSystem compatibility for power shelves.
    // Check the advertised link before calling systems(): older nv-redfish
    // versions fetch an undeclared /Systems for these BMCs.
    let powershelf_hw_type = if explored_chassis.is_delta_powershelf() {
        Some(hw::HwType::DeltaPowerShelf)
    } else if root.root.systems.is_none() && explored_chassis.is_liteon_powershelf() {
        Some(hw::HwType::LiteonPowerShelf)
    } else {
        None
    };
    if let Some(hw_type) = powershelf_hw_type {
        return build_powershelf_report(
            &root,
            hw_type,
            config,
            explored_chassis,
            explored_inventories,
            explored_component_integrities,
        )
        .await;
    }

    if explored_chassis.is_bluefield2() {
        root = root.as_ref().clone().restrict_expand().into();
    }

    let systems = root
        .systems()
        .await
        .map_err(Error::nv_redfish("systems"))?
        .ok_or_else(Error::bmc_not_provided("systems"))?
        .members()
        .await
        .map_err(Error::nv_redfish("systems members"))?;

    let primary_index = primary_system_index(&systems)
        .ok_or_else(Error::bmc_not_provided("at least one computer system"))?;
    let mut systems = systems;
    let system = systems.swap_remove(primary_index);
    let primary_system_id = system.raw().id.clone();
    let systems = std::iter::once(system).chain(
        systems
            .into_iter()
            .filter(|other| other.raw().id != primary_system_id)
            .sorted_by(|left, right| left.raw().id.cmp(&right.raw().id))
            .dedup_by(|left, right| left.raw().id == right.raw().id),
    );
    let mut explored_systems = Vec::new();
    for (index, system) in systems.enumerate() {
        let need_inventory = index == 0;
        let is_bluefield_system = need_inventory && is_bluefield_system_id(&system.raw().id);
        let system_explore_config = computer_system::Config {
            need_bios: need_inventory,
            need_boot_options: need_inventory,
            need_ethernet_interfaces: need_inventory,
            need_secure_boot: need_inventory,
            need_processors: vera_rubin_type(&root).is_some()
                && system.raw().id == "HGX_Baseboard_0",
            need_oem_nvidia_bluefield: is_bluefield_system,
            ignore_500_on_bios_fetch: is_bluefield_system,
            retry_404_on_eth_interfaces: is_bluefield_system,
            explore: config,
        };
        explored_systems
            .push(ExploredComputerSystem::explore(system, &system_explore_config).await?);
    }
    let explored_system = &explored_systems[0];

    let mut managers = root
        .managers()
        .await
        .map_err(Error::nv_redfish("managers"))?
        .ok_or_else(Error::bmc_not_provided("managers"))?
        .members()
        .await
        .map_err(Error::nv_redfish("managers members"))?;

    let manager_index = primary_manager_index(&managers, Some(&explored_system.system))
        .ok_or_else(Error::bmc_not_provided("at least one manager"))?;
    let manager = managers.swap_remove(manager_index);

    let hw_type = hw_type(&root, explored_system, &explored_chassis);
    if hw_type == Some(hw::HwType::Hpe) {
        // Keep the remaining inventory when the individual read fails, but
        // never use a possibly stale expanded order to report boot readiness.
        let system_id = &explored_system.system.raw().odata_id;
        let order = bmc_platform::HpeBootOrder::read(&root, system_id).await;
        if let Err(error) = &order {
            // Raw errors can contain response bodies or boot URI credentials.
            // Preserve the failure category/status without publishing those bytes.
            let error_class = match error {
                nv_redfish::Error::Bmc(error) => error.error_class(),
                nv_redfish::Error::Json(_) | nv_redfish::Error::Decode(_) => {
                    BmcErrorClass::ResponseParse
                }
                _ => BmcErrorClass::Other,
            };
            tracing::warn!(%system_id, ?error_class, "Unable to read HPE persistent boot order");
        }
        explored_systems[0].hpe_order = Some(order);
    }
    let explored_system = &explored_systems[0];
    let explored_drives = if config.explore_drive_firmware {
        Some(ExploredDrives::explore(&explored_system.system).await)
    } else {
        None
    };
    let linked_chassis_ids = explored_system.linked_chassis_ids();
    let has_system_mac_address = explored_system.has_usable_ethernet_mac_address();
    if should_use_network_adapter_port_fallback(
        hw_type,
        has_system_mac_address,
        &linked_chassis_ids,
    ) || should_fetch_supplemental_network_adapter_ports(
        hw_type,
        has_system_mac_address,
        &linked_chassis_ids,
    ) {
        explored_chassis
            .fetch_network_adapter_ports(&linked_chassis_ids)
            .await;
    }
    let is_mgx_c2 = explored_chassis.is_mgx_c2();
    let manager_explore_config = hw_type
        .map(|hw_type| match hw_type {
            hw::HwType::Ami => manager::Config {
                need_host_interfaces: true,
                ..Default::default()
            },
            hw::HwType::Dell => manager::Config {
                need_oem_dell_attributes: true,
                ..Default::default()
            },
            hw::HwType::Lenovo => manager::Config {
                need_oem_lenovo_security_service: true,
                ..Default::default()
            },
            hw::HwType::LenovoAmi => manager::Config {
                need_oem_ami_config_bmc: true,
                need_host_interfaces: true,
                ..Default::default()
            },
            hw::HwType::LenovoGb300 => manager::Config {
                need_host_interfaces: true,
                ..Default::default()
            },
            hw::HwType::GigaComputingAmi => manager::Config {
                need_host_interfaces: true,
                ..Default::default()
            },
            hw::HwType::Supermicro => manager::Config {
                need_host_interfaces: true,
                need_oem_supermicro_kcs_interface: !is_mgx_c2,
                need_oem_supermicro_sys_lockdown: true,
                ..Default::default()
            },
            _ => manager::Config::default(),
        })
        .unwrap_or_default();

    let explored_manager = ExploredManager::explore(manager, &manager_explore_config).await?;

    let pcie_devices = explored_chassis
        .pcie_devices(|chassis| match hw_type {
            Some(hw::HwType::Viking) => {
                let chassis_id = chassis.chassis.raw().id.clone();
                chassis_id.starts_with("HGX_GPU_SXM") || chassis_id.starts_with("HGX_NVSwitch")
            }
            // When needed Chassis Id is equal to System Id.
            Some(
                hw::HwType::Ami
                | hw::HwType::GigaComputingAmi
                | hw::HwType::Dell
                | hw::HwType::Hpe
                | hw::HwType::Lenovo
                | hw::HwType::Supermicro,
            ) => chassis.chassis.raw().id == explored_system.system.raw().id,
            // Provides only one Chassis.
            Some(hw::HwType::LenovoAmi) => true,
            Some(
                hw::HwType::LenovoGb300
                | hw::HwType::DgxGb300
                | hw::HwType::SupermicroGb300
                | hw::HwType::VeraRubin
                | hw::HwType::IngrasysVeraRubin,
            ) => chassis.chassis.raw().id.starts_with("HGX_GPU_"),
            // No meaningful PCIeDevices.
            Some(
                hw::HwType::Bluefield
                | hw::HwType::Gb200
                | hw::HwType::LiteonPowerShelf
                | hw::HwType::DeltaPowerShelf
                | hw::HwType::NvSwitch
                | hw::HwType::Sushy
                | hw::HwType::Lpx,
            ) => false,
            None => false,
        })
        .await?;

    let lockdown_status = hw_type
        .map(|hw_type| {
            lockdown_status(
                &hw_type,
                explored_system,
                &explored_manager,
                &explored_chassis,
            )
        })
        .transpose()?
        .and_then(identity);

    let secure_boot_status = match hw_type {
        Some(hw::HwType::LiteonPowerShelf | hw::HwType::DeltaPowerShelf | hw::HwType::NvSwitch) => {
            None
        }
        _ => explored_system
            .secure_boot_status()
            .inspect_err(
                |error| tracing::warn!(%error, "Failed to fetch forge secure boot status."),
            )
            .ok()
            .flatten(),
    };

    let setup_diffs = hw_type
        .map(|hw_type| {
            machine_setup_diffs(
                &hw_type,
                &explored_manager,
                &explored_chassis,
                explored_system,
                &lockdown_status,
                config,
            )
        })
        .unwrap_or_else(|| {
            vec![MachineSetupDiff {
                key: "platform type".into(),
                expected: "can detect".into(),
                actual: "cannot detect".into(),
            }]
        });

    let systems = explored_systems
        .iter()
        .enumerate()
        .map(|(index, system)| {
            let is_primary = index == 0;
            system.to_model(
                hw_type.filter(|_| is_primary),
                is_primary.then_some(&explored_chassis),
                if is_primary { &pcie_devices } else { &[] },
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let manager = explored_manager.to_model()?;
    let service = explored_inventories
        .map(|inventories| inventories.to_model(hw_type, explored_drives.as_ref()));
    let hardware_class = hardware_class(&root, &systems[0]);
    let chassis = explored_chassis.to_model();
    let component_integrities = explored_component_integrities.to_model();
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        last_exploration_error: None,
        last_exploration_latency: None,
        machine_id: None,
        managers: vec![manager],
        systems,
        chassis,
        component_integrities: component_integrities.entries,
        component_integrity_unavailable: component_integrities.unavailable,
        vendor: hw_type.and_then(|hw_type| hw_type.bmc_vendor()),
        service_root: Some(service_root(&root)),
        hardware_class: Some(hardware_class),
        versions: HashMap::default(),
        model: None,
        power_shelf_id: None,
        switch_id: None,
        machine_setup_status: Some(config.setup_status(setup_diffs)),
        secure_boot_status,
        lockdown_status,
        ..Default::default()
    };
    with_firmware_inventory(report, service)
}

/// `should_use_network_adapter_port_fallback` limits supplemental host MAC
/// discovery to platforms where we have verified the Redfish relationship.
///
/// Lenovo XCC can omit usable `EthernetInterfaces` while exposing host MAC
/// addresses through adapter `Ports` on the linked chassis. Keep this policy
/// narrow: a chassis `Port` is not necessarily a host or PXE interface.
fn should_use_network_adapter_port_fallback(
    hw_type: Option<hw::HwType>,
    has_system_mac_address: bool,
    linked_chassis_ids: &[nv_redfish::core::ODataId],
) -> bool {
    hw_type == Some(hw::HwType::Lenovo) && !has_system_mac_address && !linked_chassis_ids.is_empty()
}

/// Whether linked adapter Ports can supplement a Lenovo XCC's System inventory.
fn should_fetch_supplemental_network_adapter_ports(
    hw_type: Option<hw::HwType>,
    has_system_mac_address: bool,
    linked_chassis_ids: &[nv_redfish::core::ODataId],
) -> bool {
    hw_type == Some(hw::HwType::Lenovo) && has_system_mac_address && !linked_chassis_ids.is_empty()
}

/// Builds a compatibility report for a power shelf without advertised Systems.
///
/// The synthesized system is temporary until report consumers support power
/// shelves with empty systems, matching the legacy Delta discovery behavior.
async fn build_powershelf_report<B: Bmc>(
    root: &ServiceRoot<B>,
    hw_type: hw::HwType,
    config: &Config<'_, B>,
    explored_chassis: ExploredChassisCollection<B>,
    explored_inventories: Result<ExploredInventories<B>, Error<B>>,
    explored_component_integrities: ExploredComponentIntegrity<B>,
) -> Result<EndpointExplorationReport, Error<B>> {
    let manager = root
        .managers()
        .await
        .map_err(Error::nv_redfish("managers"))?
        .ok_or_else(Error::bmc_not_provided("managers"))?
        .members()
        .await
        .map_err(Error::nv_redfish("managers members"))?
        .into_iter()
        .next()
        .ok_or_else(Error::bmc_not_provided("at least one manager"))?;
    let explored_manager = ExploredManager::explore(manager, &manager::Config::default()).await?;

    let system = explored_chassis.synthesized_powershelf_system();
    let hardware_class = hardware_class(root, &system);
    let component_integrities = explored_component_integrities.to_model();

    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        last_exploration_error: None,
        last_exploration_latency: None,
        machine_id: None,
        managers: vec![explored_manager.to_model()?],
        systems: vec![system],
        chassis: explored_chassis.to_model(),
        component_integrities: component_integrities.entries,
        component_integrity_unavailable: component_integrities.unavailable,
        vendor: hw_type.bmc_vendor(),
        service_root: Some(service_root(root)),
        hardware_class: Some(hardware_class),
        versions: HashMap::default(),
        model: None,
        power_shelf_id: None,
        switch_id: None,
        machine_setup_status: Some(config.setup_status(Vec::new())),
        secure_boot_status: None,
        lockdown_status: None,
        ..Default::default()
    };
    let service = explored_inventories.map(|inventories| inventories.to_model(Some(hw_type), None));
    with_firmware_inventory(report, service)
}

fn with_firmware_inventory<B: Bmc>(
    report: EndpointExplorationReport,
    service: Result<Vec<Service>, Error<B>>,
) -> Result<EndpointExplorationReport, Error<B>> {
    match service {
        Ok(service) => Ok(EndpointExplorationReport { service, ..report }),
        Err(Error::NvRedfish {
            context: FIRMWARE_INVENTORIES,
            err,
        }) => Err(Error::FirmwareInventory {
            context: FIRMWARE_INVENTORIES,
            err,
            report: Box::new(report),
        }),
        Err(err) => Err(err),
    }
}

/// The class recorded for an endpoint: the host system's reported identity,
/// with the service root standing in for the fields it left empty.
/// The service root fields the report records.
fn service_root<B: Bmc>(root: &ServiceRoot<B>) -> ModelServiceRoot {
    ModelServiceRoot {
        vendor: root.vendor().map(|vendor| vendor.into_inner().to_string()),
        product: root
            .product()
            .map(|product| product.into_inner().to_string()),
        oem_keys: root
            .root
            .oem
            .as_ref()
            .and_then(|oem| oem.additional_properties.as_object())
            .map(|oem| oem.keys().cloned().collect())
            .unwrap_or_default(),
    }
}

/// The service root part of the identity driver selection matches on, read
/// from `root` directly. It is all a BMC in factory state serves.
pub fn service_root_identity<B: Bmc>(root: &ServiceRoot<B>) -> ServiceRootIdentity {
    ServiceRootIdentity::from_service_root(root)
}

fn hardware_class<B: Bmc>(root: &ServiceRoot<B>, system: &ComputerSystem) -> String {
    derive_hardware_class(
        Some(system),
        root.vendor().map(Vendor::into_inner),
        root.product().map(Product::into_inner),
    )
}

pub(crate) fn hw_type<B: Bmc>(
    root: &nv_redfish::ServiceRoot<B>,
    explored_system: &ExploredComputerSystem<B>,
    explored_chassis: &ExploredChassisCollection<B>,
) -> Option<hw::HwType> {
    let system = &explored_system.system;
    let oem_id = root
        .root
        .oem
        .as_ref()
        .and_then(|oem| oem.additional_properties.as_object())
        .and_then(|properties| properties.keys().next())
        .map(String::as_str);

    // GB300 is an NVIDIA HGX platform identity, recognized by the NVIDIA "NVIDIA GB300"
    // GPU chassis (`is_gb300()`) independent of the host BMC vendor. Resolve it before the
    // host-vendor match below so platform classification is not gated on the host ODM; the
    // ODM only selects the ODM-specific variant.
    if explored_chassis.is_gb300() {
        // Lenovo GB300: AMI host BMC + Lenovo host chassis.
        if explored_chassis.is_lenovo() {
            return Some(hw::HwType::LenovoGb300);
        }
        // DGX GB300: NVIDIA "GB BMC" host (same BMC family as GB200). Resolved here, ahead of
        // the GB200 arm below, since it shares GB200's ServiceRoot signature -- the GB300 GPU
        // chassis (`is_gb300()`) is what distinguishes it from a real GB200.
        if root.vendor() == Some(Vendor::new("NVIDIA"))
            && root.product() == Some(Product::new("GB BMC"))
        {
            return Some(hw::HwType::DgxGb300);
        }
        // SMC GB300: Supermicro OpenBMC host.
        if root.vendor() == Some(Vendor::new("Supermicro")) {
            return Some(hw::HwType::SupermicroGb300);
        }
    }

    if let Some(vera_rubin) = vera_rubin_type(root) {
        return Some(vera_rubin);
    }

    if root.vendor() == Some(Vendor::new("NVIDIA"))
        && matches!(
            root.product(),
            Some(product) if product.into_inner() == "LP30"
        )
    {
        return Some(hw::HwType::Lpx);
    }

    root.vendor()
        .map(|v| v.into_inner())
        .or_else(|| (oem_id == Some("Supermicro")).then_some("Supermicro"))
        .and_then(|vendor_id| match vendor_id {
            "AMI" if system.raw().id == "DGX" => Some(hw::HwType::Viking),
            "AMI"
                if system
                    .hardware_id()
                    .manufacturer
                    .is_some_and(|m| m.into_inner().eq_ignore_ascii_case("Giga Computing")) =>
            {
                Some(hw::HwType::GigaComputingAmi)
            }
            "AMI" => Some(hw::HwType::Ami),
            "Dell" => Some(hw::HwType::Dell),
            "Lenovo" if oem_id == Some("Ami") => Some(hw::HwType::LenovoAmi),
            "Lenovo" if oem_id != Some("Ami") => Some(hw::HwType::Lenovo),
            "Supermicro" => Some(hw::HwType::Supermicro),
            "HPE" => Some(hw::HwType::Hpe),
            "Nvidia" if is_bluefield_system_id(&system.raw().id) => Some(hw::HwType::Bluefield),
            "WIWYNN" | "NVIDIA"
                if root.product() == Some(Product::new("GB200 NVL"))
                    || root.product() == Some(Product::new("GB BMC")) =>
            {
                Some(hw::HwType::Gb200)
            }
            "NVIDIA" if root.product() == Some(Product::new("P3809")) => Some(hw::HwType::NvSwitch),
            "Contoso" | "Sushy" | "RedVirt" => Some(hw::HwType::Sushy),
            _ => None,
        })
        .or_else(|| {
            explored_chassis
                .is_liteon_powershelf()
                .then_some(hw::HwType::LiteonPowerShelf)
        })
        .or_else(|| {
            explored_chassis
                .is_delta_powershelf()
                .then_some(hw::HwType::DeltaPowerShelf)
        })
}

fn lockdown_status<B: Bmc>(
    hw_type: &hw::HwType,
    explored_system: &ExploredComputerSystem<B>,
    explored_manager: &ExploredManager<B>,
    explored_chassis: &ExploredChassisCollection<B>,
) -> Result<Option<LockdownStatus>, Error<B>> {
    let bios = &explored_system.bios;
    let system = &explored_system.system;
    let manager = &explored_manager.manager;

    match hw_type {
        hw::HwType::Viking => {
            let bios = bios.as_ref().ok_or_else(Error::bmc_not_provided("bios"))?;
            let kcs_intreface = bios.attribute("KcsInterfaceDisable");
            let redfish_enable = bios.attribute("RedfishEnable");
            let kcs_intreface = kcs_intreface.as_ref().and_then(|attr| attr.str_value());
            let redfish_enable = redfish_enable.as_ref().and_then(|attr| attr.str_value());
            let message = [
                ("ipmi_kcs_disable", &kcs_intreface),
                ("redfish_enable", &redfish_enable),
            ]
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| format!("{k}={v}")))
            .join(", ")
                + ".";
            let status = match (kcs_intreface, redfish_enable) {
                (None, None) => InternalLockdownStatus::Disabled,
                (Some("Deny All"), Some(_)) => InternalLockdownStatus::Enabled,
                (Some("Allow All"), Some("Enabled")) => InternalLockdownStatus::Disabled,
                (_, _) => InternalLockdownStatus::Partial,
            };
            Ok(Some(LockdownStatus { status, message }))
        }
        hw::HwType::Ami => {
            let bios = bios.as_ref().ok_or_else(Error::bmc_not_provided("bios"))?;
            let kcsacp = bios.attribute("KCSACP");
            let usb000 = bios.attribute("USB000");
            let hi_enabled = explored_manager
                .host_interfaces
                .as_ref()
                .ok_or_else(Error::bmc_not_provided("host interfaces"))?
                .iter()
                .any(|i| i.interface_enabled().is_none_or(identity));
            let kcsacp = kcsacp.as_ref().and_then(|v| v.str_value());
            let usb000 = usb000.as_ref().and_then(|v| v.str_value());
            let message =
                format!("kcsacp: {kcsacp:?}; usb000: {usb000:?}; host_interfaces: {hi_enabled}");
            match (kcsacp, usb000, hi_enabled) {
                (Some("Deny All"), Some("Disabled"), false) => Ok(InternalLockdownStatus::Enabled),
                (Some("Allow All"), Some("Enabled"), true) => Ok(InternalLockdownStatus::Disabled),
                _ => Ok(InternalLockdownStatus::Partial),
            }
            .map(|status| Some(LockdownStatus { status, message }))
        }

        // LenovoGB300 (Grace-based AMI host BMC) has neither the KCS BIOS
        // attribute nor the OEM ConfigBMC endpoint. Lockdown is read from the
        // USB support attribute (attribute-id prefixed enum, e.g.
        // "USB000Disabled") together with the host interface state.
        hw::HwType::LenovoGb300 => {
            let bios = bios.as_ref().ok_or_else(Error::bmc_not_provided("bios"))?;
            let usb000 = bios.attribute("USB000");
            let usb000 = usb000.as_ref().and_then(|v| v.str_value());
            let hi_enabled = explored_manager
                .host_interfaces
                .as_ref()
                .ok_or_else(Error::bmc_not_provided("host interfaces"))?
                .iter()
                .any(|i| i.interface_enabled().is_none_or(identity));
            let message = format!("usb_support={usb000:?}; host_interface={hi_enabled}");
            match (usb000, hi_enabled) {
                (Some("USB000Disabled"), false) => Ok(InternalLockdownStatus::Enabled),
                (Some("USB000Enabled"), true) => Ok(InternalLockdownStatus::Disabled),
                _ => Ok(InternalLockdownStatus::Partial),
            }
            .map(|status| Some(LockdownStatus { status, message }))
        }

        hw::HwType::GigaComputingAmi => {
            let host_interfaces = explored_manager
                .host_interfaces
                .as_ref()
                .ok_or_else(Error::bmc_not_provided("host interfaces"))?
                .iter()
                .map(|hi| hi.raw())
                .collect::<Vec<_>>();
            Ok(Some(giga_computing_ami_lockdown_status(&host_interfaces)))
        }

        hw::HwType::Dell => {
            let attributes = explored_manager
                .oem_dell_attributes
                .as_ref()
                .ok_or_else(Error::bmc_not_provided("Dell OEM Attributes"))?;
            let system_lockdown = attributes.attribute("Lockdown.1.SystemLockdown");
            let racadm = attributes.attribute("Racadm.1.Enable");
            let system_lockdown = system_lockdown
                .as_ref()
                .and_then(|v| v.str_value())
                .ok_or_else(Error::bmc_not_provided(
                    "Dell OEM Attributes: SystemLockdown",
                ))?;
            let racadm = racadm
                .as_ref()
                .and_then(|v| v.str_value())
                .ok_or_else(Error::bmc_not_provided("Dell OEM Attributes: Racadm"))?;
            let message = format!("BMC: system_lockdown={system_lockdown}, racadm={racadm}.");
            match (system_lockdown, racadm) {
                ("Enabled", "Disabled") => Ok(InternalLockdownStatus::Enabled),
                ("Disabled", "Enabled") => Ok(InternalLockdownStatus::Disabled),
                (_, _) => Ok(InternalLockdownStatus::Partial),
            }
            .map(|status| Some(LockdownStatus { status, message }))
        }

        hw::HwType::LenovoAmi => {
            let config_bmc = explored_manager
                .oem_ami_config_bmc
                .as_ref()
                .ok_or_else(Error::bmc_not_provided("AMI Manager ConfigBMC"))?;
            let attrs = config_bmc.raw();
            let interface = explored_manager
                .host_interfaces
                .as_ref()
                .ok_or_else(Error::bmc_not_provided("host interfaces"))?
                .first()
                .map(|interface| interface.interface_enabled().unwrap_or(true));
            Ok(Some(lenovo_ami_lockdown_status(&attrs, interface)))
        }

        hw::HwType::Lenovo => {
            let oem_lenovo_manager = manager
                .oem_lenovo()
                .map_err(Error::nv_redfish("Lenovo manager OEM"))?
                .ok_or_else(Error::bmc_not_provided("Lenovo manager OEM"))?;
            let kcs_enabled = oem_lenovo_manager
                .kcs_enabled()
                .ok_or(Error::BmcNotProvided("Lenovo manager: KCS state"))?;
            let firmware_rollback = explored_manager
                .oem_lenovo_security_service
                .as_ref()
                .ok_or_else(Error::bmc_not_provided("Lenovo security service"))?
                .fw_rollback()
                .ok_or(Error::BmcNotProvided(
                    "Lenovo security service: firmware rollback status",
                ))?;
            let eth_usb = explored_manager
                .eth_interfaces
                .iter()
                .find(|iface| iface.raw().id == "ToHost")
                .and_then(|iface| iface.interface_enabled())
                .ok_or(Error::BmcNotProvided(
                    "Lenovo manager ethernet interfaces: enabled property",
                ))?;

            let oem_lenovo_system = system
                .oem_lenovo()
                .map_err(Error::nv_redfish("Lenovo computer system"))?
                .ok_or_else(Error::bmc_not_provided("Lenovo computer system"))?;

            let fp_mode = oem_lenovo_system
                .front_panel_mode()
                .ok_or(Error::BmcNotProvided(
                    "Lenovo computer system: front panel mode",
                ))?;
            let port_switching_to =
                oem_lenovo_system
                    .port_switching_to()
                    .ok_or(Error::BmcNotProvided(
                        "Lenovo computer system: port switching to",
                    ))?;

            let message = format!(
                "kcs={}, firmware_rollback={firmware_rollback:?}, ethernet_over_usb={eth_usb:?}, front_panel_usb={fp_mode:?}/{port_switching_to:?}",
                kcs_enabled == KcsState::Enabled
            );

            match (
                kcs_enabled,
                firmware_rollback,
                eth_usb,
                fp_mode,
                port_switching_to,
            ) {
                (KcsState::Disabled, FwRollbackState::Disabled, false, FpMode::Server, _) => {
                    Ok(InternalLockdownStatus::Enabled)
                }
                (
                    KcsState::Enabled,
                    FwRollbackState::Enabled,
                    true,
                    FpMode::Shared,
                    PortSwitchingTo::Server,
                ) => Ok(InternalLockdownStatus::Disabled),
                (_, _, _, _, _) => Ok(InternalLockdownStatus::Partial),
            }
            .map(|status| Some(LockdownStatus { status, message }))
        }

        hw::HwType::Supermicro => {
            let hi_enabled = explored_manager
                .host_interfaces
                .as_ref()
                .ok_or_else(Error::bmc_not_provided("host interfaces"))?
                .iter()
                .any(|i| i.interface_enabled().is_none_or(identity));
            let kcs_privilege = explored_manager
                .oem_supermicro_kcs_interface
                .as_ref()
                .and_then(|iface| iface.privilege());
            let is_syslockdown = explored_manager
                .oem_supermicro_sys_lockdown
                .as_ref()
                .and_then(|lck| lck.sys_lockdown_enabled())
                .ok_or_else(Error::bmc_not_provided("Supermicro lockdown status"))?;
            let ipmi_host_interface_enabled = system
                .raw()
                .ipmi_host_interface
                .as_ref()
                .and_then(|interface| interface.service_enabled);
            let message = format!(
                "SysLockdownEnabled={is_syslockdown}, kcs_privilege={kcs_privilege:#?}, \
                 host_interface_enabled={hi_enabled}, \
                 ipmi_host_interface_enabled={ipmi_host_interface_enabled:?}"
            );

            let model = system.hardware_id().model.map(|v| v.into_inner());
            let must_keep_host_interface_enabled = model.is_some_and(|model| {
                model.contains("ARS-121L-DNR") || model.contains("ARS-221GL-FNB-NC24B")
            });
            let (inband_locked, inband_unlocked) = if explored_chassis.is_mgx_c2() {
                (
                    ipmi_host_interface_enabled.is_none_or(|enabled| !enabled),
                    ipmi_host_interface_enabled.is_none_or(identity),
                )
            } else {
                (
                    kcs_privilege == Some(SupermicroPrivilege::Callback),
                    kcs_privilege.is_none()
                        || kcs_privilege == Some(SupermicroPrivilege::Administrator),
                )
            };
            // ARS-121L-DNR and ARS-221GL-FNB-NC24B must keep HostInterface enabled to PXE boot.
            let host_interface_locked = must_keep_host_interface_enabled || !hi_enabled;

            let status = if is_syslockdown && inband_locked && host_interface_locked {
                InternalLockdownStatus::Enabled
            } else if !is_syslockdown && inband_unlocked && hi_enabled {
                InternalLockdownStatus::Disabled
            } else {
                InternalLockdownStatus::Partial
            };
            Ok(Some(LockdownStatus { status, message }))
        }

        hw::HwType::Hpe => {
            let bios = bios.as_ref().ok_or_else(Error::bmc_not_provided("bios"))?;
            let usb_boot = bios.attribute("UsbBoot");
            let usb_boot = usb_boot.as_ref().and_then(|v| v.str_value());
            let virtual_nic_enabled = manager
                .oem_hpe()
                .map_err(Error::nv_redfish("HPE manager OEM"))?
                .and_then(|oem| oem.virtual_nic_enabled())
                .ok_or_else(Error::bmc_not_provided("HPE manager virtual NIC state"))?;
            let message = format!(
                "usb_boot={}, virtual_nic_enabled={}",
                usb_boot.unwrap_or("Unknown"),
                virtual_nic_enabled
            );
            // TODO: (not nv-redfish todo): kcs_enabled not implemented...
            let status = match (usb_boot, virtual_nic_enabled) {
                (Some("Disabled"), false) => InternalLockdownStatus::Enabled,
                (Some("Enabled"), true) => InternalLockdownStatus::Disabled,
                (_, _) => InternalLockdownStatus::Partial,
            };
            Ok(Some(LockdownStatus { message, status }))
        }

        _ => Ok(None),
    }
}

fn lenovo_ami_lockdown_status(
    attrs: &nv_redfish::oem::ami::schema::ami_manager::ConfigBmc,
    interface: Option<bool>,
) -> LockdownStatus {
    let descr = [
        (
            "LockdownBiosSettingsChange",
            attrs
                .lockdown_bios_settings_change
                .map(|v| v == LockdownBiosSettingsChangeState::Enable),
        ),
        (
            "LockdownBiosUpgradeDowngrade",
            attrs
                .lockdown_bios_upgrade_downgrade
                .map(|v| v == LockdownBiosUpgradeDowngradeState::Enable),
        ),
    ];
    let all_enabled =
        descr.iter().all(|(_, value)| *value == Some(true)) && interface == Some(false);
    let all_disabled =
        descr.iter().all(|(_, value)| *value == Some(false)) && interface == Some(true);
    let status = if all_enabled {
        InternalLockdownStatus::Enabled
    } else if all_disabled {
        InternalLockdownStatus::Disabled
    } else {
        InternalLockdownStatus::Partial
    };
    let message = descr
        .iter()
        .filter_map(|(name, enabled)| {
            enabled.map(|enabled| format!("{name}={}", if enabled { "Enable" } else { "Disable" }))
        })
        .join(", ");
    let message = format!("{message}, host_interface={interface:?}");
    LockdownStatus { status, message }
}

/// WARNING: KCS is not represented: it is neither configurable nor readable over
/// Redfish on this platform, so `Enabled` means "every path we can see is
/// closed", not "the host cannot reach the BMC".
fn giga_computing_ami_lockdown_status(
    host_interfaces: &[Arc<HostInterfaceSchema>],
) -> LockdownStatus {
    let verdicts = host_interfaces
        .iter()
        .map(|hi| {
            // If the BMC does not report InterfaceEnabled (property absent or null)
            // the code assumes the interface is open.
            let interface = hi.interface_enabled.flatten().unwrap_or(true);
            // auth_none answers "can the host talk to the BMC without credentials?"
            // true only if the list contains AuthNone or AuthenticationMode is absent.
            let auth_none = hi
                .authentication_modes
                .as_ref()
                .is_none_or(|modes| modes.contains(&AuthenticationMode::AuthNone));
            // Credential bootstrapping is a Redfish feature (DMTF DSP0270, Host Interface spec)
            // that lets the OS on the host create its own BMC account without knowing any password.
            // bootstrap == true means "the host can still obtain a BMC admin account on its own"
            let bootstrap = hi
                .credential_bootstrapping
                .as_ref()
                .and_then(|cb| cb.enabled.flatten())
                .unwrap_or(true);
            (interface, auth_none, bootstrap)
        })
        .collect::<Vec<_>>();

    let message = if verdicts.is_empty() {
        "no host interfaces found".to_string()
    } else {
        verdicts
            .iter()
            .map(|(interface, auth_none, bootstrap)| {
                format!(
                    "host_interface={interface}, auth_none={auth_none}, cred_bootstrap={bootstrap}"
                )
            })
            .join("; ")
    } + "; KCS not exposed via Redfish on this platform (state unknown)";

    let is_locked = !verdicts.is_empty()
        && verdicts
            .iter()
            .all(|(interface, auth_none, bootstrap)| !interface && !auth_none && !bootstrap);
    let is_unlocked = !verdicts.is_empty()
        && verdicts
            .iter()
            .all(|(interface, auth_none, bootstrap)| *interface && *auth_none && *bootstrap);

    let status = if is_locked {
        InternalLockdownStatus::Enabled
    } else if is_unlocked {
        InternalLockdownStatus::Disabled
    } else {
        InternalLockdownStatus::Partial
    };
    LockdownStatus { status, message }
}

/// Compares the host's observed settings with NICo's policy for the requested family.
fn machine_setup_diffs<B: Bmc>(
    hw_type: &hw::HwType,
    explored_manager: &ExploredManager<B>,
    chassis: &ExploredChassisCollection<B>,
    explored_system: &ExploredComputerSystem<B>,
    lockdown_status: &Option<LockdownStatus>,
    config: &Config<'_, B>,
) -> Vec<MachineSetupDiff> {
    // These checks implement the existing IPv4 policy. Depending on the
    // platform they may check a network group or NIC alias rather than the
    // protocol. Independent NIC settings still use the requested MAC.
    let boot_interface_mac = match config.boot_address_family {
        IpAddressFamily::Ipv4 => config.boot_interface_mac,
        IpAddressFamily::Ipv6 => None,
    };
    let verify_bios_attr = |expected: &hw::BiosAttr<'_>| {
        if hw_type.checks_bios_attr(expected.key, config.boot_address_family) {
            explored_system.verify_bios_attr(expected)
        } else {
            None
        }
    };
    let mut diffs = Vec::new();

    if let Some(lockdown_status) = lockdown_status
        && lockdown_status.status != InternalLockdownStatus::Enabled
    {
        diffs.push(MachineSetupDiff {
            key: "lockdown".to_string(),
            expected: "Enabled".to_string(),
            actual: format!("{:?}", lockdown_status.status),
        });
    }
    match hw_type {
        hw::HwType::LiteonPowerShelf => (),
        hw::HwType::DeltaPowerShelf => (),
        hw::HwType::NvSwitch => (),
        hw::HwType::Sushy => (),
        hw::HwType::GigaComputingAmi => {
            diffs.extend(
                hw::giga_computing_ami::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );
            if let Some(mac) = boot_interface_mac
                && let Some(diff) = explored_system.check_boot_by_uefi_prefix(mac)
            {
                diffs.push(diff)
            }
        }
        hw::HwType::Viking => {
            diffs.extend(
                hw::viking::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );
            if let Some(mac) = boot_interface_mac
                && let Some(diff) = explored_system.check_boot_by_uefi_prefix(mac)
            {
                diffs.push(diff)
            }
        }

        hw::HwType::Ami | hw::HwType::LenovoAmi => {
            diffs.extend(
                hw::lenovo_ami::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );
            if let Some(mac) = boot_interface_mac
                && let Some(diff) = explored_system.check_boot_by_uefi_prefix(mac)
            {
                diffs.push(diff)
            }
        }

        hw::HwType::Hpe => {
            diffs.extend(
                hw::hpe::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );
            if let Some(mac) = boot_interface_mac {
                // References identify firmware entries; neither collection
                // position nor a resource Id can stand in for BootOrder.
                let order = explored_system.persistent_order().unwrap_or_default();
                let expected = order.iter().find(|entry| {
                    explored_system.boot_options.iter().flatten().any(|option| {
                        option.raw().boot_option_reference.as_deref() == Some(*entry.inner())
                            && bmc_platform::hpe_http_boot_option_matches(option, mac)
                    })
                });
                let first = order.first();
                if expected.is_none() || expected != first {
                    diffs.push(MachineSetupDiff {
                        key: "boot_first".into(),
                        expected: expected
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("IPv4 HTTP on {mac}")),
                        actual: first.map(ToString::to_string).unwrap_or_else(|| {
                            match explored_system.hpe_order.as_ref() {
                                Some(Err(_)) => "Unable to read the persistent boot order".into(),
                                _ => "Not found".into(),
                            }
                        }),
                    });
                }
            }
        }

        hw::HwType::Bluefield => {
            // Check BIOS configuration:
            diffs.extend(
                hw::bluefield::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );
        }

        hw::HwType::Dell => {
            // Bios attributes:
            diffs.extend(
                hw::dell::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );

            // Dell BMC Attrbiutes:
            if let Some(oem_dell_attributes) = &explored_manager.oem_dell_attributes {
                // Manager attributes:
                for (key, expected) in [
                    ("WebServer.1.HostHeaderCheck", "Disabled"),
                    ("IPMILan.1.Enable", "Enabled"),
                    ("OS-BMC.1.AdminState", "Disabled"),
                ] {
                    if let Some(actual) = oem_dell_attributes.attribute(key)
                        && actual.str_value() != Some(expected)
                    {
                        diffs.push(MachineSetupDiff {
                            key: key.to_string(),
                            expected: expected.to_string(),
                            actual: actual.str_value().unwrap_or("unexpected type").to_string(),
                        })
                    }
                }
            }

            // HttpDev1Interface selects the NIC independently of HttpDev1Protocol.
            let function = config.boot_interface_mac.and_then(|mac| {
                chassis
                    .members
                    .iter()
                    .find_map(|c| c.network_adapters.find_by_mac(mac))
                    .map(|(_, function)| function.raw())
            });
            if let Some(function) = &function
                && let Some(bios_interface) = explored_system
                    .bios
                    .as_ref()
                    .and_then(|bios| bios.attribute("HttpDev1Interface"))
                && bios_interface.str_value() != Some(&function.id)
            {
                diffs.push(MachineSetupDiff {
                    key: "HttpDev1Interface".to_string(),
                    expected: function.id.clone(),
                    actual: bios_interface
                        .str_value()
                        .unwrap_or("unexpected type")
                        .to_string(),
                });
            }

            // Check the first BootOrder option's own RelatedItem, falling back to
            // Dell's NIC description when that option supplies no links.
            if boot_interface_mac.is_some() {
                let actual = explored_system.boot_order_first_option();
                let expected = function.and_then(|function| {
                    let expected_name = function
                        .oem
                        .as_ref()
                        .and_then(|oem| oem_value(oem, "Dell"))
                        .and_then(|dell| dell.get("DellNIC"))
                        .and_then(|nic| nic.get("DeviceDescription"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|description| !description.trim().is_empty())
                        .map(|description| format!("HTTP Device 1: {description}"));
                    // Identified HTTP options take precedence over generic links.
                    // Within either kind, prefer BootOrder's first option.
                    actual
                        .into_iter()
                        .chain(explored_system.boot_options.iter().flatten())
                        .filter_map(|option| {
                            dell_boot_option_match(
                                option,
                                &function.odata_id,
                                expected_name.as_deref(),
                            )
                            .map(|kind| (kind, option))
                        })
                        .min_by_key(|(kind, _)| *kind)
                        .map(|(_, option)| option)
                });

                if let Some(diff) = compare_boot_options(expected, actual) {
                    diffs.push(diff);
                }
            }
        }

        hw::HwType::Lenovo => {
            // Check BIOS configuration:
            diffs.extend(
                hw::lenovo::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );

            // Boot order:
            let expected_name = "Network";
            if let Some(actual_opt) = explored_system.boot_order_first_option()
                && actual_opt.raw().name != expected_name
            {
                diffs.push(MachineSetupDiff {
                    key: "boot_first_type".to_string(),
                    expected: expected_name.to_string(),
                    actual: actual_opt.raw().name.clone(),
                });
            }
        }

        hw::HwType::LenovoGb300 => {
            // Check BIOS configuration:
            diffs.extend(
                hw::lenovo_gb300::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );
            if let Some(mac) = boot_interface_mac {
                if let Some(diff) = explored_system.check_boot_by_uefi_prefix(mac) {
                    diffs.push(diff);
                }
                if let Some(diff) = explored_system.check_boot_option_enabled_by_uefi_prefix(mac) {
                    diffs.push(diff);
                }
            }
        }

        hw::HwType::Supermicro => {
            // BIOS.
            let bios_raw = explored_system.bios.as_ref().map(|bios| bios.raw());
            let attrs_json = bios_raw
                .as_ref()
                .and_then(|raw| raw.attributes.as_ref())
                .map(|attributes| &attributes.dynamic_properties);
            // Transform all BIOS keys by pattern:
            // {"X_a": 1, "X_b": 2, "Y_c": 3, "Z_z_d": 4}
            // => {"X": ["X_a", "X_b"], "Y": ["Y_c"], "Z_z": ["Z_z_d"]}
            // It is needed to handle suffixes of Supermicro:
            // Attribute names examples:
            //  "IPv4HTTPSupport_009F", "DeviceSelect_0034", "DeviceSelect_003D", "SR_IOVSupport_002B"
            let actual_attrs_keys = attrs_json
                .iter()
                .flat_map(|m| {
                    m.keys().map(|k| {
                        if let Some((prefix, _)) = k.rsplit_once("_") {
                            (prefix, k.as_str())
                        } else {
                            (k.as_str(), k.as_str())
                        }
                    })
                })
                .fold(HashMap::<_, Vec<_>>::new(), |mut acc, (k, v)| {
                    acc.entry(k).or_default().push(v);
                    acc
                });

            // Go through prefixes to veryfy and check that each
            // attribute with the prefix has expected value.
            diffs.extend(
                hw::supermicro::EXPECTED_BIOS_ATTRS_PREFIXES
                    .iter()
                    .filter(|expected| {
                        hw_type.checks_bios_attr(expected.key, config.boot_address_family)
                    })
                    .flat_map(|expected| {
                        actual_attrs_keys
                            .get(expected.key)
                            .into_iter()
                            .flat_map(|actual_keys| {
                                actual_keys.iter().filter_map(|actual_key| {
                                    explored_system.verify_bios_attr(&hw::BiosAttr {
                                        key: actual_key,
                                        value: expected.value,
                                    })
                                })
                            })
                    }),
            );

            // Boot order:
            if let Some(mac) = boot_interface_mac {
                let mac_str = mac.to_string();
                const MELLANOX_UEFI_HTTP_IPV4: &str = "UEFI HTTP IPv4 Mellanox Network Adapter";
                const NVIDIA_UEFI_HTTP_IPV4: &str = "UEFI HTTP IPv4 Nvidia Network Adapter";
                let expected = explored_system
                    .boot_options
                    .iter()
                    .flatten()
                    .find(|boot_opt| {
                        boot_opt.display_name().is_some_and(|v| {
                            (v.inner().contains(MELLANOX_UEFI_HTTP_IPV4)
                                || v.inner().contains(NVIDIA_UEFI_HTTP_IPV4))
                                && v.inner().contains(&mac_str)
                        })
                    });
                let actual = explored_system.boot_order_first_option();
                if let Some(diff) = compare_boot_options(expected, actual) {
                    diffs.push(diff);
                }
            }
        }

        hw::HwType::Gb200 => {
            if explored_system
                .secure_boot_status()
                .is_ok_and(|s| s.is_some_and(|s| s.is_enabled))
            {
                diffs.push(MachineSetupDiff {
                    key: "SecureBoot".to_string(),
                    expected: "false".to_string(),
                    actual: "true".to_string(),
                })
            }
            // BIOS configuration:
            diffs.extend(
                hw::gb200::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );
            // Boot order
            if let Some(mac) = boot_interface_mac {
                diffs.extend(gbx00_boot_diff(explored_system, mac));
            }
        }

        hw::HwType::VeraRubin => diffs.extend(vera_rubin_setup_diffs(
            explored_system,
            &hw::vera_rubin::EXPECTED_BIOS_ATTRS,
            boot_interface_mac,
        )),

        hw::HwType::IngrasysVeraRubin => diffs.extend(vera_rubin_setup_diffs(
            explored_system,
            &hw::ingrasys_vera_rubin::EXPECTED_BIOS_ATTRS,
            boot_interface_mac,
        )),

        hw::HwType::Lpx => {
            if explored_system
                .secure_boot_status()
                .is_ok_and(|s| s.is_some_and(|s| s.is_enabled))
            {
                diffs.push(MachineSetupDiff {
                    key: "SecureBoot".to_string(),
                    expected: "false".to_string(),
                    actual: "true".to_string(),
                })
            }
            if let Some(mac) = boot_interface_mac {
                let mac_str = uefi_mac_needle(mac);
                let actual = explored_system.boot_order_first_option();
                let expected = actual.filter(|option| {
                    option.enabled() != Some(false)
                        && option.uefi_device_path().is_some_and(|path| {
                            path.inner()
                                .split_once("/Uri(")
                                .is_some_and(|(device, uri)| {
                                    device.contains(&mac_str)
                                        && device.contains("/IPv4(")
                                        && uri.ends_with(')')
                                })
                        })
                });
                if let Some(diff) = compare_boot_options(expected, actual) {
                    diffs.push(diff)
                }
            }
        }

        hw::HwType::DgxGb300 => {
            // DGX GB300 on the NVIDIA "GB BMC" uses the platform-level setup expectations:
            // secure boot off and boot order by MAC.
            // TODO(dgx-gb300): add EXPECTED_BIOS_ATTRS once the tray BIOS is characterized.
            if explored_system
                .secure_boot_status()
                .is_ok_and(|s| s.is_some_and(|s| s.is_enabled))
            {
                diffs.push(MachineSetupDiff {
                    key: "SecureBoot".to_string(),
                    expected: "false".to_string(),
                    actual: "true".to_string(),
                })
            }
            if let Some(mac) = boot_interface_mac {
                diffs.extend(gbx00_boot_diff(explored_system, mac));
            }
        }

        hw::HwType::SupermicroGb300 => {
            // Supermicro GB300 uses the GBx00 OpenBMC flow, but its firmware does not expose
            // SecureBootEnable or EmbeddedUefiShell. Verify only the controls present in the
            // real tray: TPM support and the DPU-facing PCIe option ROMs.
            diffs.extend(
                hw::supermicro_gb300::EXPECTED_BIOS_ATTRS
                    .iter()
                    .filter_map(verify_bios_attr),
            );
            if let Some(mac) = boot_interface_mac {
                diffs.extend(gbx00_boot_diff(explored_system, mac));
            }
        }
    }

    diffs
}

fn uefi_mac_needle(mac: MacAddress) -> String {
    format!("/MAC({},", BaseMac::from(mac))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DellBootOptionMatch {
    Http,
    Linked,
}

fn dell_boot_option_match<B: Bmc>(
    option: &BootOption<B>,
    function_odata_id: &ODataId,
    expected_name: Option<&str>,
) -> Option<DellBootOptionMatch> {
    let raw = option.raw();
    let related_items = raw.related_item.as_deref().unwrap_or_default();
    let linked = related_items
        .iter()
        .any(|item| &item.odata_id == function_odata_id);
    if !related_items.is_empty() && !linked {
        return None;
    }
    let alias = raw.alias.flatten();
    let display_name = option.display_name().map(|name| *name.inner());
    if alias == Some(BootSource::Pxe)
        || display_name.is_some_and(|name| name.starts_with("PXE Device"))
    {
        return None;
    }
    let http_name_matches = expected_name
        .zip(display_name)
        .is_some_and(|(expected, name)| {
            // Keep the same detail delimiter as bmc-drivers' iDRAC name_matches:
            // Partition 1 must not match Partition 11.
            name.strip_prefix(expected)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(" - "))
        });
    if http_name_matches || (linked && alias == Some(BootSource::UefiHttp)) {
        return Some(DellBootOptionMatch::Http);
    }
    linked.then_some(DellBootOptionMatch::Linked)
}

/// What a Vera Rubin tray's setup lacks: secure boot off, `expected_bios_attrs`,
/// and the boot interface's HTTP option first.
fn vera_rubin_setup_diffs<B: Bmc>(
    explored_system: &ExploredComputerSystem<B>,
    expected_bios_attrs: &[hw::BiosAttr<'_>],
    boot_interface_mac: Option<MacAddress>,
) -> Vec<MachineSetupDiff> {
    let mut diffs = Vec::new();
    if explored_system
        .secure_boot_status()
        .is_ok_and(|s| s.is_some_and(|s| s.is_enabled))
    {
        diffs.push(MachineSetupDiff {
            key: "SecureBoot".to_string(),
            expected: "false".to_string(),
            actual: "true".to_string(),
        })
    }
    diffs.extend(
        expected_bios_attrs
            .iter()
            .flat_map(|expected| explored_system.verify_bios_attr(expected)),
    );
    if let Some(mac) = boot_interface_mac {
        // Looking for UEFI Device path:
        // VenHw(...)/.../MAC(020304050607,0x1)/IPv4(0.0.0.0)/Uri()
        let actual = explored_system.boot_order_first_option();
        let mac_str = uefi_mac_needle(mac);
        let expected = explored_system
            .boot_options
            .iter()
            .flatten()
            .find(|option| {
                option.uefi_device_path().is_some_and(|path| {
                    path.inner().contains(&mac_str)
                        && path.inner().contains("/IPv4(")
                        && path.inner().ends_with("/Uri()")
                })
            });
        if let Some(diff) = compare_boot_options(expected, actual) {
            diffs.push(diff)
        }
    }
    diffs
}

/// Collection order is not boot order. Two IPv4 HTTP options can both be
/// valid for the same NIC; report drift only if the active first one is not.
fn gbx00_boot_diff<B: Bmc>(
    system: &ExploredComputerSystem<B>,
    mac: MacAddress,
) -> Option<MachineSetupDiff> {
    let order = system
        .system
        .boot_order()
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let options = system.boot_options.as_deref().unwrap_or_default();
    let Ok(listed) = bmc_platform::gbx00_ordered_boot_options(&order, options) else {
        return Some(MachineSetupDiff {
            key: "boot_first".into(),
            expected: format!("IPv4 HTTP on {mac}"),
            actual: "BootOrder includes an unresolved option".into(),
        });
    };
    let actual = listed.first().copied();
    if actual.is_some_and(|option| bmc_platform::gbx00_http_boot_option_matches(option, mac)) {
        return None;
    }
    let expected = system
        .boot_options
        .iter()
        .flatten()
        .find(|option| bmc_platform::gbx00_http_boot_option_matches(option, mac));
    compare_boot_options(expected, actual)
}

fn compare_boot_options<B: Bmc>(
    expected: Option<&BootOption<B>>,
    actual: Option<&BootOption<B>>,
) -> Option<MachineSetupDiff> {
    if expected.is_none()
        || actual.map(|v| v.raw().id.clone()) != expected.map(|v| v.raw().id.clone())
    {
        Some(MachineSetupDiff {
            key: "boot_first".to_string(),
            expected: expected
                .map(|v| {
                    v.display_name()
                        .map(|v| v.into_inner().to_string())
                        .unwrap_or_else(|| v.raw().id.clone())
                })
                .unwrap_or_else(|| "Not found".to_string()),
            actual: actual
                .map(|v| {
                    v.display_name()
                        .map(|v| v.into_inner().to_string())
                        .unwrap_or_else(|| v.raw().id.clone())
                })
                .unwrap_or_else(|| "Not found".to_string()),
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use nv_redfish::core::ODataId;

    use super::hw::HwType;
    use super::{
        InternalLockdownStatus, Product, giga_computing_ami_lockdown_status, is_bf4_product,
        lenovo_ami_lockdown_status, should_fetch_bf4_chassis_except_irot_nic,
        should_fetch_supplemental_network_adapter_ports, should_use_network_adapter_port_fallback,
    };

    #[test]
    fn uefi_mac_needle_preserves_padding_uppercase_and_path_delimiters() {
        let mac = mac_address::MacAddress::new([0, 1, 10, 16, 160, 255]);
        assert_eq!(super::uefi_mac_needle(mac), "/MAC(00010A10A0FF,");
    }

    #[test]
    fn lenovo_ami_lockdown_requires_config_and_host_interface_to_agree() {
        for (value, interface, expected) in [
            ("Enable", Some(false), InternalLockdownStatus::Enabled),
            ("Disable", Some(true), InternalLockdownStatus::Disabled),
            ("Enable", Some(true), InternalLockdownStatus::Partial),
            ("Disable", Some(false), InternalLockdownStatus::Partial),
            ("Disable", None, InternalLockdownStatus::Partial),
        ] {
            let attrs = serde_json::from_value(serde_json::json!({
                "@odata.id": "/redfish/v1/Managers/Self/Oem/ConfigBMC",
                "LockoutHostControl": if value == "Enable" { "Disable" } else { "Enable" },
                "LockoutBiosVariableWriteMode": if value == "Enable" { "Disable" } else { "Enable" },
                "LockdownBiosSettingsChange": value,
                "LockdownBiosUpgradeDowngrade": value,
            }))
            .unwrap();
            let status = lenovo_ami_lockdown_status(&attrs, interface);
            assert_eq!(status.status, expected, "{value}, {interface:?}");
            assert!(
                status
                    .message
                    .contains(&format!("host_interface={interface:?}"))
            );
        }
    }

    /// Build a host interface schema from the JSON a Giga Computing BMC returns
    /// for `Managers/Self/HostInterfaces/Self`, keeping only the lockdown fields.
    fn giga_host_interface(json: serde_json::Value) -> std::sync::Arc<super::HostInterfaceSchema> {
        let mut json = json;
        json.as_object_mut().expect("object").extend([
            (
                "@odata.id".to_string(),
                serde_json::json!("/redfish/v1/Managers/Self/HostInterfaces/Self"),
            ),
            ("Id".to_string(), serde_json::json!("Self")),
            ("Name".to_string(), serde_json::json!("Host Interface")),
        ]);
        std::sync::Arc::new(serde_json::from_value(json).expect("valid HostInterface"))
    }

    #[test]
    fn giga_computing_ami_lockdown_status_requires_every_redfish_path_closed() {
        value_scenarios!(run = |interfaces: Vec<serde_json::Value>| {
            let interfaces = interfaces.into_iter().map(giga_host_interface).collect::<Vec<_>>();
            giga_computing_ami_lockdown_status(&interfaces).status
        };
            "interface disabled, AuthNone dropped, bootstrapping off" {
                vec![serde_json::json!({
                    "InterfaceEnabled": false,
                    "AuthenticationModes": ["RedfishSessionAuth"],
                    "CredentialBootstrapping": {"Enabled": false},
                })] => InternalLockdownStatus::Enabled,
            }
            "factory state: everything open" {
                vec![serde_json::json!({
                    "InterfaceEnabled": true,
                    "AuthenticationModes": ["AuthNone", "BasicAuth", "RedfishSessionAuth"],
                    "CredentialBootstrapping": {"Enabled": true},
                })] => InternalLockdownStatus::Disabled,
            }
            "interface disabled but bootstrapping still on (older lockdown)" {
                vec![serde_json::json!({
                    "InterfaceEnabled": false,
                    "AuthenticationModes": ["RedfishSessionAuth"],
                    "CredentialBootstrapping": {"Enabled": true},
                })] => InternalLockdownStatus::Partial,
            }
            "interface disabled but AuthNone still allowed" {
                vec![serde_json::json!({
                    "InterfaceEnabled": false,
                    "AuthenticationModes": ["AuthNone"],
                    "CredentialBootstrapping": {"Enabled": false},
                })] => InternalLockdownStatus::Partial,
            }
            "absent properties read as open" {
                vec![serde_json::json!({})] => InternalLockdownStatus::Disabled,
            }
            "absent bootstrapping block reads as open even when the rest is shut" {
                vec![serde_json::json!({
                    "InterfaceEnabled": false,
                    "AuthenticationModes": ["RedfishSessionAuth"],
                })] => InternalLockdownStatus::Partial,
            }
            "no host interfaces at all is not lockdown" {
                Vec::<serde_json::Value>::new() => InternalLockdownStatus::Partial,
            }
        );
    }

    #[test]
    fn is_bf4_product_matches_bf4_service_root_products() {
        assert!(is_bf4_product(Some(Product::new("B4240V"))));
        assert!(is_bf4_product(Some(Product::new("BlueField-4"))));
        assert!(!is_bf4_product(Some(Product::new("BlueField-3 DPU"))));
        assert!(!is_bf4_product(None));
    }

    #[test]
    fn bf4_chassis_fetch_excludes_irot_nic() {
        assert!(!should_fetch_bf4_chassis_except_irot_nic(&ODataId::from(
            "/redfish/v1/Chassis/BlueField_IRoT_NIC_0".to_string()
        )));
        assert!(should_fetch_bf4_chassis_except_irot_nic(&ODataId::from(
            "/redfish/v1/Chassis/BlueField_ERoT_BMC_0".to_string()
        )));
        assert!(should_fetch_bf4_chassis_except_irot_nic(&ODataId::from(
            "/redfish/v1/Chassis/BlueField_0".to_string()
        )));
    }

    #[test]
    fn lenovo_network_adapter_port_fallback_is_narrow() {
        value_scenarios!(run = |(hw_type, has_system_mac_address, has_linked_chassis)| {
            let linked_chassis_ids = has_linked_chassis
                .then(|| ODataId::from("/redfish/v1/Chassis/Self".to_string()))
                .into_iter()
                .collect::<Vec<_>>();

            should_use_network_adapter_port_fallback(
                hw_type,
                has_system_mac_address,
                &linked_chassis_ids,
            )
        };
            "Lenovo XCC without a System MAC and with a chassis link" {
                (Some(HwType::Lenovo), false, true) => true,
            }
            "non-Lenovo host" {
                (Some(HwType::Ami), false, true) => false,
            }
            "Lenovo AMI host" {
                (Some(HwType::LenovoAmi), false, true) => false,
            }
            "Lenovo XCC with a System MAC" {
                (Some(HwType::Lenovo), true, true) => false,
            }
            "Lenovo XCC without a linked chassis" {
                (Some(HwType::Lenovo), false, false) => false,
            }
        );
    }

    #[test]
    fn lenovo_network_adapter_port_fetch_supplements_partial_inventory() {
        value_scenarios!(run = |(hw_type, has_system_mac_address, has_linked_chassis)| {
            let linked_chassis_ids = has_linked_chassis
                .then(|| ODataId::from("/redfish/v1/Chassis/Self".to_string()))
                .into_iter()
                .collect::<Vec<_>>();

            should_fetch_supplemental_network_adapter_ports(
                hw_type,
                has_system_mac_address,
                &linked_chassis_ids,
            )
        };
            "Lenovo XCC without a System MAC" {
                (Some(HwType::Lenovo), false, true) => false,
            }
            "Lenovo XCC with a System MAC supplements its inventory" {
                (Some(HwType::Lenovo), true, true) => true,
            }
            "non-Lenovo host" {
                (Some(HwType::Ami), true, true) => false,
            }
            "Lenovo AMI host" {
                (Some(HwType::LenovoAmi), true, true) => false,
            }
            "Lenovo XCC without a linked chassis" {
                (Some(HwType::Lenovo), true, false) => false,
            }
        );
    }
}
