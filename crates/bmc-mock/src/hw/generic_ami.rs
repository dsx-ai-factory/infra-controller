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

use std::borrow::Cow;
use std::sync::Arc;

use nv_redfish_server_core::FiniteF64;
use serde_json::json;

use crate::state::update::{HostFirmwareConfig, UpdateModeConfig};
use crate::{BootOptionKind, Callbacks, hw, redfish};

pub(crate) struct GenericAmi<'a> {
    pub(crate) product_serial_number: Cow<'a, str>,
    pub(crate) nics: Vec<(hw::nic::SlotNumber, hw::nic::Nic<'a>)>,
}

const STORAGE_ID: &str = "NVMeSSD";

/// Two backplane enclosures that each number bays from zero, so `Drive.Id`
/// collides across enclosures and consumers must key by `@odata.id`.
fn storage_backplanes() -> impl Iterator<Item = (String, Vec<String>)> {
    const BACKPLANES: u8 = 2;
    const BAYS_PER_BACKPLANE: u8 = 4;
    (0..BACKPLANES).map(|group| {
        let bays = (0..BAYS_PER_BACKPLANE)
            .map(|bay| format!("Disk.Bay.{bay}"))
            .collect();
        (format!("NVMeSSD.0.Group.{group}.StorageBackplane"), bays)
    })
}

/// Intentionally omits fields real backplanes leave null (`MediaType`,
/// `Revision`, `FailurePredicted`).
fn healthy_drive(
    backplane_id: &str,
    drive_id: &str,
    group: usize,
    bay: usize,
) -> redfish::drive::Drive {
    let resource = redfish::drive::chassis_resource(backplane_id, drive_id);
    redfish::drive::builder(&resource)
        .manufacturer("Solidigm")
        .model("SOLIDIGM SSDPF2KX153T1")
        .serial_number(format!("MOCK{group}{bay:02}00GK15PFGN"))
        .protocol(redfish::schema::protocol::Protocol::Nvme)
        .capacity_bytes(15_362_991_415_296)
        .predicted_media_life_left_percent(
            FiniteF64::try_from(98.0).expect("finite media life percentage"),
        )
        .status_indicator(redfish::schema::drive::StatusIndicator::Ok)
        .status(redfish::resource::Status::Ok.into())
        .physical_location(
            redfish::schema::resource::Location::new().part_location(
                redfish::schema::resource::PartLocation::new()
                    .location_type(redfish::schema::resource::LocationType::Bay)
                    .location_ordinal_value(bay as i64),
            ),
        )
        .build()
}

impl GenericAmi<'_> {
    pub(crate) fn ami_service_root_config(&self) -> redfish::service_root::Config {
        redfish::service_root::Config {
            vendor: redfish::oem::BmcVendor::Ami,
            product: Some("AMI Redfish Server"),
            redfish_version: "1.17.0",
            advertises_computer_systems: true,
        }
    }

    pub(crate) fn supermicro_service_root_config(&self) -> redfish::service_root::Config {
        redfish::service_root::Config {
            vendor: redfish::oem::BmcVendor::Supermicro,
            product: Some("Super Server"),
            redfish_version: "1.17.0",
            advertises_computer_systems: true,
        }
    }

    pub(crate) fn event_service_config(&self) -> Option<crate::EventServiceConfig> {
        Some(crate::EventServiceConfig::default())
    }

    pub(crate) fn manager_config(&self) -> redfish::manager::Config {
        let bmc_manager_id = "Self";
        redfish::manager::Config {
            managers: vec![redfish::manager::SingleConfig {
                id: bmc_manager_id,
                eth_interfaces: Some(vec![]),
                host_interfaces: Some(vec![
                    redfish::host_interface::builder(&redfish::host_interface::manager_resource(
                        bmc_manager_id,
                        "Self",
                    ))
                    .interface_enabled(true)
                    .build(),
                ]),
                serial_interfaces: None,
                firmware_version: Some("47.20.02"),
                oem: None,
            }],
        }
    }

    pub(crate) fn system_config<C: Callbacks>(
        &self,
        callbacks: Arc<C>,
    ) -> redfish::computer_system::Config<C> {
        let system_id = "Self";

        let mut storage = redfish::storage::Storage::new(STORAGE_ID);
        for (chassis_id, bays) in storage_backplanes() {
            storage.enclosures.push(Cow::Owned(
                redfish::chassis::resource(&chassis_id)
                    .odata_id
                    .into_owned(),
            ));
            storage.drives.extend(bays.iter().map(|bay| {
                Cow::Owned(
                    redfish::drive::chassis_resource(&chassis_id, bay)
                        .odata_id
                        .into_owned(),
                )
            }));
        }

        let boot_opt_builder = |id: &str| {
            redfish::boot_option::builder(&redfish::boot_option::resource(system_id, id))
                .boot_option_reference(id)
        };
        let boot_options = self
            .nics
            .iter()
            .map(|(slot_number, nic)| {
                (
                    format!(
                        "UEFI P{slot_number}: HTTP IPv4 Nvidia Network Adapter - {}",
                        nic.mac_address
                    ),
                    BootOptionKind::Network,
                )
            })
            .chain(std::iter::once((
                "UEFI OS".to_string(),
                BootOptionKind::Disk,
            )))
            .enumerate()
            .map(|(index, (display_name, kind))| {
                boot_opt_builder(&format!("Boot{index:04X}"))
                    .display_name(&display_name)
                    .build(kind)
            })
            .collect::<Vec<_>>();
        redfish::computer_system::Config {
            systems: Some(vec![redfish::computer_system::SingleSystemConfig {
                id: Cow::Borrowed(system_id),
                manufacturer: None,
                model: None,
                bios_version: None,
                eth_interfaces: Some(vec![]),
                serial_number: Some(self.product_serial_number.to_string().into()),
                boot_order_mode: redfish::computer_system::BootOrderMode::Generic,
                callbacks: Some(callbacks),
                chassis: vec!["Self".into()],
                boot_options: Some(boot_options),
                bios_mode: redfish::computer_system::BiosMode::Generic,
                oem: redfish::computer_system::Oem::Generic,
                log_services: None,
                storage: Some(vec![storage]),
                processors: None,
                memory: None,
                base_bios: Some(
                    redfish::bios::builder(&redfish::bios::resource(system_id)).with_attributes(
                        json!({
                            "EndlessBoot": "",
                            "KCSACP": "Allow All",
                            "USB000": "Enabled",
                        }),
                    ),
                ),
                serial_console: None,
                secure_boot_available: false,
            }]),
        }
    }

    pub(crate) fn chassis_config(&self) -> redfish::chassis::ChassisConfig {
        let chassis_id = "Self";

        let pcie_devices = self
            .nics
            .iter()
            .map(|(slot, nic)| {
                let pcie_device_id = format!("mat_{}", slot);
                nic.pcie_device_builder(&redfish::pcie_device::chassis_resource(
                    chassis_id,
                    &pcie_device_id,
                ))
                .status(redfish::resource::Status::Ok.into())
                .build()
            })
            .collect();

        let backplanes = storage_backplanes()
            .enumerate()
            .map(|(group, (backplane_id, bays))| {
                let drives = bays
                    .iter()
                    .enumerate()
                    .map(|(bay, drive_id)| healthy_drive(&backplane_id, drive_id, group, bay))
                    .collect();
                redfish::chassis::SingleChassisConfig {
                    id: backplane_id.into(),
                    chassis_type: redfish::schema::chassis::ChassisType::StorageEnclosure,
                    drives: Some(drives),
                    ..redfish::chassis::SingleChassisConfig::defaults()
                }
            });

        redfish::chassis::ChassisConfig {
            chassis: std::iter::once(redfish::chassis::SingleChassisConfig {
                id: chassis_id.into(),
                chassis_type: redfish::schema::chassis::ChassisType::Component,
                pcie_devices: Some(pcie_devices),
                ..redfish::chassis::SingleChassisConfig::defaults()
            })
            .chain(backplanes)
            .collect(),
        }
    }

    pub(crate) fn update_service_config(&self) -> redfish::update_service::UpdateServiceConfig {
        redfish::update_service::UpdateServiceConfig {
            firmware_inventory: [
                // BMC version matches manager_config firmware_version.
                ("HostBMC_0", "47.20.02"),
                // Representative UEFI version for a generic AMI server.
                ("HostBIOS_0", "02.04.01"),
            ]
            .iter()
            .map(|(id, version)| {
                redfish::software_inventory::builder(
                    &redfish::software_inventory::firmware_inventory_resource(id),
                )
                .version(*version)
                .build()
            })
            .collect(),
            mode: UpdateModeConfig::HostFirmware(HostFirmwareConfig {
                bmc_inventory_id: "HostBMC_0".into(),
                uefi_inventory_id: Some("HostBIOS_0".into()),
            }),
            ..Default::default()
        }
    }
}
