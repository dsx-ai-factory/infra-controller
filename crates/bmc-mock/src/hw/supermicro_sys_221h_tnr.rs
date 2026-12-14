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

use mac_address::MacAddress;
use serde_json::json;

use crate::state::update::{HostFirmwareConfig, UpdateModeConfig};
use crate::{BootOptionKind, Callbacks, hw, redfish};

/// A Supermicro SYS-221H-TNR rack server (X13DEM board) as its BMC presents
/// it: the system, manager and chassis are all "1", the manager carries the
/// Supermicro OEM block, and the rack-mount chassis reports the same serial as
/// the system.
pub(crate) struct SupermicroSys221hTnr<'a> {
    pub(crate) bmc_mac_address: MacAddress,
    pub(crate) product_serial_number: Cow<'a, str>,
    pub(crate) nics: Vec<(hw::nic::SlotNumber, hw::nic::Nic<'a>)>,
}

const MANUFACTURER: &str = "Supermicro";
/// The BMC's ServiceRoot names the product line, not the model.
const PRODUCT: &str = "Super Server";
const SYSTEM_MODEL: &str = "SYS-221H-TNR";
const CHASSIS_MODEL: &str = "X13DEM";
const BMC_FIRMWARE_VERSION: &str = "01.03.15";
const BIOS_VERSION: &str = "2.1";

impl SupermicroSys221hTnr<'_> {
    pub(crate) fn service_root_config(&self) -> redfish::service_root::Config {
        redfish::service_root::Config {
            vendor: redfish::oem::BmcVendor::Supermicro,
            product: Some(PRODUCT),
            redfish_version: "1.17.0",
            advertises_computer_systems: true,
        }
    }

    pub(crate) fn event_service_config(&self) -> Option<crate::EventServiceConfig> {
        Some(crate::EventServiceConfig::default())
    }

    pub(crate) fn manager_config(&self) -> redfish::manager::Config {
        redfish::manager::Config {
            managers: vec![redfish::manager::SingleConfig {
                id: "1",
                eth_interfaces: Some(vec![
                    redfish::ethernet_interface::builder(
                        &redfish::ethernet_interface::manager_resource("1", "1"),
                    )
                    .mac_address((self.bmc_mac_address).to_string())
                    .interface_enabled(true)
                    .build(),
                ]),
                host_interfaces: None,
                serial_interfaces: None,
                firmware_version: Some(BMC_FIRMWARE_VERSION),
                oem: Some(redfish::manager::Oem::Supermicro),
            }],
        }
    }

    pub(crate) fn system_config<C: Callbacks>(
        &self,
        callbacks: Arc<C>,
    ) -> redfish::computer_system::Config<C> {
        let system_id = "1";

        let eth_interfaces = self
            .nics
            .iter()
            .enumerate()
            .map(|(index, (_slot, nic))| {
                let eth_id = (index + 1).to_string();
                let resource = redfish::ethernet_interface::system_resource(system_id, &eth_id);
                redfish::ethernet_interface::builder(&resource)
                    .mac_address((nic.mac_address).to_string())
                    .interface_enabled(true)
                    .build()
            })
            .collect();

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
                manufacturer: Some(MANUFACTURER.into()),
                model: Some(SYSTEM_MODEL.into()),
                bios_version: Some(BIOS_VERSION.into()),
                eth_interfaces: Some(eth_interfaces),
                serial_number: Some(self.product_serial_number.to_string().into()),
                boot_order_mode: redfish::computer_system::BootOrderMode::Generic,
                callbacks: Some(callbacks),
                chassis: vec!["1".into()],
                boot_options: Some(boot_options),
                bios_mode: redfish::computer_system::BiosMode::Generic,
                oem: redfish::computer_system::Oem::Generic,
                log_services: None,
                storage: None,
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
        let chassis_id = "1";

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

        redfish::chassis::ChassisConfig {
            chassis: vec![redfish::chassis::SingleChassisConfig {
                id: Cow::Borrowed(chassis_id),
                chassis_type: redfish::schema::chassis::ChassisType::RackMount,
                manufacturer: Some(MANUFACTURER.into()),
                model: Some(CHASSIS_MODEL.into()),
                serial_number: Some(self.product_serial_number.to_string().into()),
                pcie_devices: Some(pcie_devices),
                ..redfish::chassis::SingleChassisConfig::defaults()
            }],
        }
    }

    pub(crate) fn update_service_config(&self) -> redfish::update_service::UpdateServiceConfig {
        redfish::update_service::UpdateServiceConfig {
            firmware_inventory: [("BMC", BMC_FIRMWARE_VERSION), ("BIOS", BIOS_VERSION)]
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
                bmc_inventory_id: "BMC".into(),
                uefi_inventory_id: Some("BIOS".into()),
            }),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::header::CONTENT_TYPE;
    use axum::http::{Method, Request, StatusCode};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::test_support::{TestBmcConfig, create_test_bmc, host_info};
    use crate::{HardwareType, MachineInfo, MachineRouterOptions};

    async fn send(router: &Router, method: Method, path: &str, body: Option<Value>) -> Value {
        let request = Request::builder().method(method).uri(path);
        let request = match body {
            Some(body) => request
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        let response = router.clone().oneshot(request.unwrap()).await.unwrap();
        let status = response.status();
        assert!(status.is_success(), "{path}: {status}");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        if status == StatusCode::NO_CONTENT || body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        }
    }

    async fn get(router: &Router, path: &str) -> Value {
        send(router, Method::GET, path, None).await
    }

    fn supermicro_sys_221h_tnr() -> (Router, MachineInfo) {
        let info = host_info(HardwareType::SupermicroSys221hTnr);
        let (router, _) = create_test_bmc(
            &info,
            TestBmcConfig::default(),
            "test-host-id".into(),
            false,
            MachineRouterOptions::default(),
        );
        (router, info)
    }

    /// The system, its manager and its rack-mount chassis are "1", as on a real
    /// Supermicro BMC; the chassis the system links to reports the system's serial,
    /// and the manager names its vendor in its OEM block and reports the BMC's MAC.
    #[tokio::test]
    async fn a_supermicro_sys_221h_tnr_reports_its_identity_like_a_supermicro_bmc() {
        let (router, info) = supermicro_sys_221h_tnr();
        let MachineInfo::Host(host) = info else {
            panic!("expected a host");
        };

        let system = get(&router, "/redfish/v1/Systems/1").await;
        assert_eq!(system["Manufacturer"], "Supermicro");
        assert_eq!(system["Model"], "SYS-221H-TNR");
        assert_eq!(system["SerialNumber"], json!(host.serial));
        assert_eq!(system["Boot"]["BootSourceOverrideEnabled"], "Disabled");

        let chassis_uri = system["Links"]["Chassis"][0]["@odata.id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(chassis_uri, "/redfish/v1/Chassis/1");
        let chassis = get(&router, &chassis_uri).await;
        assert_eq!(chassis["ChassisType"], "RackMount");
        assert_eq!(chassis["Model"], "X13DEM");
        assert_eq!(chassis["SerialNumber"], system["SerialNumber"]);

        let manager = get(&router, "/redfish/v1/Managers/1").await;
        assert!(manager["Oem"]["Supermicro"].is_object(), "{manager}");
        let bmc_interface = get(&router, "/redfish/v1/Managers/1/EthernetInterfaces/1").await;
        assert_eq!(
            bmc_interface["MACAddress"],
            json!(host.bmc_mac_address.to_string())
        );

        let host_interface = get(&router, "/redfish/v1/Systems/1/EthernetInterfaces/1").await;
        assert_eq!(
            host_interface["MACAddress"],
            json!(host.non_dpu_mac_address.unwrap().to_string())
        );
    }

    /// Supermicro BMCs attach the virtual CD over USB, so an installer boots it
    /// through a one-time `UsbCd` override.
    #[tokio::test]
    async fn a_supermicro_sys_221h_tnr_accepts_a_one_time_usb_cd_override() {
        let (router, _) = supermicro_sys_221h_tnr();
        send(
            &router,
            Method::PATCH,
            "/redfish/v1/Systems/1",
            Some(json!({"Boot": {
                "BootSourceOverrideEnabled": "Once",
                "BootSourceOverrideTarget": "UsbCd",
            }})),
        )
        .await;
        let system = get(&router, "/redfish/v1/Systems/1").await;
        assert_eq!(system["Boot"]["BootSourceOverrideEnabled"], "Once");
        assert_eq!(system["Boot"]["BootSourceOverrideTarget"], "UsbCd");
    }
}
