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
use bmc_explorer::nv_generate_exploration_report;
use bmc_mock::injection::{Action, Rule, Selector};
use bmc_mock::test_support;
use carbide_network::ip::IpAddressFamily;
use model::site_explorer::{EndpointExplorationReport, EndpointType};
use serde_json::{Value, json};
use tokio::test;

use crate::common;

#[test]
async fn explore_dell_poweredge_r750() {
    let h = test_support::dell_poweredge_r750_bmc().await;
    assert!(!h.state.has_enabled_ssh_serial_console());
    assert!(!h.state.set_serial_console_ssh_port(Some(3222)));
    let report = nv_generate_exploration_report(h.service_root, &common::explorer_config())
        .await
        .unwrap();

    assert_eq!(report.endpoint_type, EndpointType::Bmc);
    assert_eq!(report.vendor, Some(bmc_vendor::BMCVendor::Dell));
    assert!(!report.systems.is_empty(), "systems must be present");
    assert_eq!(report.systems[0].serial_console_ssh_port, None);
    assert!(!report.chassis.is_empty(), "chassis must be present");
    // This iDRAC advertises no ComponentIntegrity collection, which the report
    // records as absent rather than as one reported empty.
    assert_eq!(report.component_integrities, None);
    assert!(!report.component_integrity_unavailable);
    assert!(
        report
            .service
            .iter()
            .any(|service| service.id == "FirmwareInventory"),
        "firmware inventory service must be present"
    );
    assert!(
        report
            .machine_setup_status
            .as_ref()
            .is_some_and(|status| !status.diffs.is_empty() || status.is_done),
        "machine setup status must be present and structurally valid"
    );
    assert!(
        report
            .machine_setup_status
            .as_ref()
            .is_some_and(|status| { status.diffs.iter().any(|diff| diff.key == "BootSeqRetry") }),
        "disabled BootSeqRetry must be reported as a setup mismatch"
    );
}

#[test]
async fn dell_boot_order_uses_nic_description_when_related_item_is_absent() {
    const SYSTEM: &str = "/redfish/v1/Systems/System.Embedded.1";
    const ADAPTERS: &str = "/redfish/v1/Chassis/System.Embedded.1/NetworkAdapters";
    const FUNCTION: &str = "/redfish/v1/Chassis/System.Embedded.1/NetworkAdapters/NIC.Slot.2/NetworkDeviceFunctions/NIC.Slot.2-1-1";
    const MAC: &str = "00:11:22:33:44:55";
    const FUNCTION_ID: &str = "NIC.Slot.2-1-1";
    const DESCRIPTION: &str = "NIC in Slot 2 Port 1 Partition 1";
    const HTTP: &str = "HTTP Device 1: NIC in Slot 2 Port 1 Partition 1 - Nvidia Network Adapter - 00:11:22:33:44:55 - IPv4";
    const OTHER: &str = "HTTP Device 1: NIC in Slot 3 Port 1 Partition 1";
    const PXE: &str = "PXE Device 1: NIC in Slot 2 Port 1 Partition 1";

    #[derive(Clone, Copy)]
    struct Case {
        name: &'static str,
        display_name: &'static str,
        second_display_name: &'static str,
        alias: Option<&'static str>,
        second_alias: Option<&'static str>,
        related_items: Option<&'static [&'static str]>,
        second_related_items: Option<&'static [&'static str]>,
        description: Option<&'static str>,
        bios_interface: &'static str,
        first: &'static str,
        expected_diff: Option<(&'static str, &'static str)>,
        expected_bios_diff: Option<(&'static str, &'static str)>,
        family: IpAddressFamily,
    }

    let correct = Case {
        name: "correct first HTTP option with a null link and Dell detail suffix",
        display_name: HTTP,
        second_display_name: OTHER,
        alias: None,
        second_alias: None,
        related_items: None,
        second_related_items: Some(&["/redfish/v1/Chassis/Other/NetworkDeviceFunctions/Other"]),
        description: Some(DESCRIPTION),
        bios_interface: FUNCTION_ID,
        first: "Boot0001",
        expected_diff: None,
        expected_bios_diff: None,
        family: IpAddressFamily::Ipv4,
    };
    let cases = [
        correct,
        // HttpDev1Interface identifies the NIC even when Explorer cannot
        // check the requested family's boot order.
        Case {
            name: "IPv6 keeps the NIC selection mismatch",
            family: IpAddressFamily::Ipv6,
            bios_interface: "NIC.Slot.3-1-1",
            expected_bios_diff: Some((FUNCTION_ID, "NIC.Slot.3-1-1")),
            expected_diff: Some((
                "IPv6 HTTP on 00:11:22:33:44:55",
                "IPv6 HTTP boot verification is not supported",
            )),
            ..correct
        },
        Case {
            name: "first of equivalent unlinked options still reports an independent BIOS conflict",
            display_name: "HTTP Device 1: NIC in Slot 2 Port 1 Partition 1",
            second_display_name: "HTTP Device 1: NIC in Slot 2 Port 1 Partition 1",
            related_items: Some(&[]),
            second_related_items: Some(&[]),
            bios_interface: "NIC.Slot.3-1-1",
            first: "Boot0002",
            expected_bios_diff: Some((FUNCTION_ID, "NIC.Slot.3-1-1")),
            ..correct
        },
        Case {
            name: "linked PXE cannot displace linked HTTP regardless of collection order",
            second_display_name: PXE,
            related_items: Some(&[FUNCTION]),
            second_related_items: Some(&[FUNCTION]),
            first: "Boot0002",
            expected_diff: Some((HTTP, PXE)),
            ..correct
        },
        Case {
            name: "a blank description cannot establish NIC identity",
            description: Some(" \t"),
            display_name: "HTTP Device 1:  \t",
            expected_diff: Some(("Not found", "HTTP Device 1:  \t")),
            ..correct
        },
        Case {
            name: "a longer partition number must not match the description prefix",
            display_name: "HTTP Device 1: NIC in Slot 2 Port 1 Partition 11",
            expected_diff: Some((
                "Not found",
                "HTTP Device 1: NIC in Slot 2 Port 1 Partition 11",
            )),
            ..correct
        },
        Case {
            name: "a conflicting link cannot be overridden by the name",
            related_items: Some(&["/redfish/v1/Chassis/Other/NetworkDeviceFunctions/Other"]),
            expected_diff: Some(("Not found", HTTP)),
            ..correct
        },
        Case {
            name: "a matching link remains authoritative without a matching name",
            display_name: "Linked boot interface",
            related_items: Some(&[
                "/redfish/v1/Chassis/Other/NetworkDeviceFunctions/Other",
                FUNCTION,
            ]),
            description: None,
            ..correct
        },
        Case {
            name: "a later linked option for the same NIC cannot displace the correct first option",
            display_name: "HTTP Device 1: NIC in Slot 2 Port 1 Partition 1 - Adapter with PXE Device support",
            second_display_name: "HTTP Device 1: NIC in Slot 2 Port 1 Partition 1",
            second_related_items: Some(&[FUNCTION]),
            ..correct
        },
        Case {
            name: "a PXE alias contradicts a generic target link",
            display_name: "Linked boot interface",
            second_display_name: HTTP,
            alias: Some("Pxe"),
            related_items: Some(&[FUNCTION]),
            second_related_items: Some(&[FUNCTION]),
            expected_diff: Some((HTTP, "Linked boot interface")),
            ..correct
        },
        Case {
            name: "a target link with an HTTP alias takes precedence over a generic target link",
            display_name: "Linked boot interface",
            second_display_name: "HTTP boot interface",
            second_alias: Some("UefiHttp"),
            related_items: Some(&[FUNCTION]),
            second_related_items: Some(&[FUNCTION]),
            description: None,
            expected_diff: Some(("HTTP boot interface", "Linked boot interface")),
            ..correct
        },
    ];
    for case in cases {
        let h = test_support::dell_poweredge_r750_bmc().await;
        let boot_option =
            |reference: &str, name: &str, alias: Option<&str>, links: Option<&[&str]>| {
                let id = format!("Option-{reference}");
                json!({
                    "@odata.id": format!("{SYSTEM}/BootOptions/{id}"),
                    "@odata.type": "#BootOption.v1_0_4.BootOption",
                    "Id": id, "Name": "UEFI boot option",
                    "BootOptionReference": reference,
                    "DisplayName": name,
                    "Alias": alias,
                    "RelatedItem": links.map(|links| {
                        links.iter().map(|path| json!({"@odata.id": path})).collect::<Vec<_>>()
                    })
                })
            };
        let network_function =
            |id: &str, current_mac: &str, permanent_mac: &str, description: Option<&str>| {
                json!({
                    "@odata.id": format!("{ADAPTERS}/NIC.Slot.2/NetworkDeviceFunctions/{id}"),
                    "@odata.type": "#NetworkDeviceFunction.v1_9_0.NetworkDeviceFunction",
                    "Id": id, "Name": "Network device function",
                    "Ethernet": {
                        "MACAddress": current_mac,
                        "PermanentMACAddress": permanent_mac
                    },
                    "Oem": {"Dell": {"DellNIC": {"DeviceDescription": description}}}
                })
            };
        for (id, path, patch) in [
            (
                "boot-order",
                SYSTEM.to_string(),
                json!({"Boot": {"BootOrder": [case.first, if case.first == "Boot0001" { "Boot0002" } else { "Boot0001" }]}}),
            ),
            (
                "http-interface",
                format!("{SYSTEM}/Bios"),
                json!({"Attributes": {"HttpDev1Interface": case.bios_interface}}),
            ),
            (
                "boot-options",
                format!("{SYSTEM}/BootOptions"),
                json!({"Members@odata.count": 2, "Members": [
                    boot_option("Boot0001", case.display_name, case.alias, case.related_items),
                    boot_option("Boot0002", case.second_display_name, case.second_alias, case.second_related_items)
                ]}),
            ),
            (
                "network-adapters",
                ADAPTERS.to_string(),
                json!({"Members@odata.count": 1, "Members": [{
                    "@odata.id": format!("{ADAPTERS}/NIC.Slot.2"),
                    "@odata.type": "#NetworkAdapter.v1_7_0.NetworkAdapter",
                    "Id": "NIC.Slot.2", "Name": "Network adapter",
                    "NetworkDeviceFunctions": {
                        "@odata.id": format!("{ADAPTERS}/NIC.Slot.2/NetworkDeviceFunctions"),
                        "@odata.type": "#NetworkDeviceFunctionCollection.NetworkDeviceFunctionCollection",
                        "Name": "Network device functions",
                        "Members@odata.count": 2,
                        "Members": [
                            network_function(
                                "NIC.Slot.2-2-1", MAC, "00:11:22:33:44:66",
                                Some("NIC in Slot 2 Port 2 Partition 1")
                            ),
                            network_function(
                                FUNCTION_ID, "00:11:22:33:44:77", MAC, case.description
                            )
                        ]
                    }
                }]}),
            ),
        ] {
            h.state.injection.upsert(Rule {
                id: id.into(),
                selector: Selector::OdataId(path),
                action: Action::JsonMerge(patch),
                remaining: None,
            });
        }
        let config = bmc_explorer::Config {
            boot_interface_mac: Some(MAC.parse().expect("boot interface MAC")),
            boot_address_family: case.family,
            ..common::explorer_config()
        };
        let report = nv_generate_exploration_report(h.service_root, &config)
            .await
            .expect("Dell exploration report");
        let status = report.machine_setup_status.expect("machine setup status");
        let bios_diff = status
            .diffs
            .iter()
            .find(|diff| diff.key == "HttpDev1Interface");
        assert_eq!(
            bios_diff.map(|diff| (diff.expected.as_str(), diff.actual.as_str())),
            case.expected_bios_diff,
            "{}: BIOS interface",
            case.name
        );
        let boot_diff = status.diffs.iter().find(|diff| diff.key == "boot_first");
        assert_eq!(
            boot_diff.map(|diff| (diff.expected.as_str(), diff.actual.as_str())),
            case.expected_diff,
            "{}",
            case.name
        );
    }
}

const STORAGE: &str = "/redfish/v1/Systems/System.Embedded.1/Storage";

fn storage(id: &str, drive_paths: &[&str]) -> Value {
    json!({
        "@odata.id": format!("{STORAGE}/{id}"),
        "@odata.type": "#Storage.v1_16_0.Storage",
        "Id": id,
        "Name": id,
        "Drives": drive_paths.iter().map(|path| json!({ "@odata.id": path })).collect::<Vec<_>>()
    })
}

/// A Storage that reports its NVMe drive's firmware only on the embedded
/// controller, as the Lenovo HS350X V3's AMI BMC does.
fn nvme_storage(id: &str, drive_path: &str) -> Value {
    let mut storage = storage(id, &[drive_path]);
    storage["StorageControllers"] = json!([{
        "@odata.id": format!("{STORAGE}/{id}#/StorageControllers/0"),
        "MemberId": "StorageUnit_0",
        "Model": "Micron_7450_MTFDKBG960TFR",
        "FirmwareVersion": "E2MU116"
    }]);
    storage
}

fn nvme(path: &str) -> Value {
    let id = path.rsplit('/').next().unwrap();
    json!({
        "@odata.id": path,
        "@odata.type": "#Drive.v1_19_0.Drive",
        "Id": id,
        "Name": id,
        "Model": "Micron_7450_MTFDKBG960TFR",
        "Revision": "NVMe Spec v1.4",
        "Status": { "State": "Enabled" }
    })
}

fn hdd(path: &str, state: &str) -> Value {
    let id = path.rsplit('/').next().unwrap();
    json!({
        "@odata.id": path,
        "@odata.type": "#Drive.v1_19_0.Drive",
        "Id": id,
        "Name": id,
        "MediaType": "HDD",
        "Model": "TOSHIBA MG11ACA2",
        "Revision": "GR02",
        "Status": { "State": state }
    })
}

#[test]
async fn explore_dell_poweredge_r750_reports_drive_firmware_when_enabled() {
    let bay0 = format!("{STORAGE}/NonRAID.Slot.5-1/Drives/Disk.Bay.0");
    let bay1 = format!("{STORAGE}/NonRAID.Slot.5-1/Drives/Disk.Bay.1");
    let unserved = format!("{STORAGE}/BOSS.SL.14-1/Drives/Disk.Direct.0-0");
    let nvme0 = format!("{STORAGE}/NVMe.1/Drives/0");
    let storages = vec![
        storage("NonRAID.Slot.5-1", &[&bay0, &bay1]),
        // A second Storage linking the same drive must not duplicate its entry.
        storage("AHCI.Embedded.1-1", &[&bay0]),
        // A Storage whose drive cannot be fetched is skipped, not fatal.
        storage("BOSS.SL.14-1", &[&unserved]),
        // A drive without a usable version takes its controller's.
        nvme_storage("NVMe.1", &nvme0),
    ];
    let drives = vec![hdd(&bay0, "Enabled"), hdd(&bay1, "Absent"), nvme(&nvme0)];

    for (explore_drive_firmware, expected) in [
        (false, vec![]),
        (
            true,
            vec![
                ("Drive_Micron_7450_MTFDKBG960TFR_0", Some("E2MU116")),
                ("Drive_TOSHIBA MG11ACA2_Disk.Bay.0", Some("GR02")),
            ],
        ),
    ] {
        let h =
            test_support::dell_poweredge_r750_bmc_with_storage(storages.clone(), drives.clone())
                .await;
        let config = bmc_explorer::Config {
            explore_drive_firmware,
            ..common::explorer_config()
        };
        let report = nv_generate_exploration_report(h.service_root, &config)
            .await
            .unwrap();

        assert_eq!(
            drive_entries(&report),
            expected,
            "explore_drive_firmware = {explore_drive_firmware}"
        );
    }
}

#[test]
async fn explore_drive_firmware_uses_controllers_of_every_linking_storage() {
    let nvme0 = format!("{STORAGE}/NVMe.1/Drives/0");
    // The same drive linked from a Storage without controllers must keep the
    // version from the Storage with them, in either order.
    let with_controllers = nvme_storage("NVMe.1", &nvme0);
    let without_controllers = storage("NVMe.2", &[&nvme0]);
    for storages in [
        vec![with_controllers.clone(), without_controllers.clone()],
        vec![without_controllers, with_controllers],
    ] {
        let order = storages
            .iter()
            .map(|storage| storage["Id"].to_string())
            .collect::<Vec<_>>();
        let h =
            test_support::dell_poweredge_r750_bmc_with_storage(storages, vec![nvme(&nvme0)]).await;
        let config = bmc_explorer::Config {
            explore_drive_firmware: true,
            ..common::explorer_config()
        };
        let report = nv_generate_exploration_report(h.service_root, &config)
            .await
            .unwrap();
        assert_eq!(
            drive_entries(&report),
            vec![("Drive_Micron_7450_MTFDKBG960TFR_0", Some("E2MU116"))],
            "storage order {order:?}"
        );
    }
}

/// The drive entries of the report's firmware inventory, as `(id, version)`.
fn drive_entries(report: &EndpointExplorationReport) -> Vec<(&str, Option<&str>)> {
    report
        .service
        .iter()
        .filter(|service| service.id == "FirmwareInventory")
        .flat_map(|service| &service.inventories)
        .filter(|inventory| inventory.id.starts_with("Drive_"))
        .map(|inventory| (inventory.id.as_str(), inventory.version.as_deref()))
        .collect()
}
