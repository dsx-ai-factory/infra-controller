/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use bmc_explorer::nv_generate_exploration_report;
use bmc_mock::injection::{Action, Rule, Selector};
use bmc_mock::test_support;
use carbide_network::ip::IpAddressFamily;
use nv_redfish::bmc_http::{BmcCredentials, HttpClient};
use nv_redfish::core::NoRepair;
use serde_json::json;

use crate::common;

/// HPE inventory uses the complete individual System order even without a
/// selected NIC. Targeted readiness uses its first reference, not a stale
/// expanded member or an earlier duplicate in the options collection.
#[tokio::test]
async fn hpe_reports_the_actual_persistent_http_order() {
    const SYSTEM: &str = "/redfish/v1/Systems/1";
    const HTTP: &str = "MAC(B83FD2D7F74A)/IPv4(0.0.0.0)/Uri(http://boot.test/ipxe.efi)";
    const PXE: &str = "MAC(B83FD2D7F74A)/IPv4(0.0.0.0)";
    let h = test_support::hpe_proliant_dl380a_gen11_bmc().await;
    let patch = |path: String, value| {
        h.state.injection.upsert(Rule {
            id: path.clone().into(),
            selector: Selector::OdataId(path),
            action: Action::JsonMerge(value),
            remaining: None,
        });
    };
    // Pin unrelated BIOS checks so a boot-order failure owns the reported drift.
    patch(
        format!("{SYSTEM}/Bios"),
        json!({"Attributes": {
            "IntelProcVtd":"Enabled", "Dhcpv4":"Enabled", "HttpSupport":"Auto"
        }}),
    );
    patch(
        format!("{SYSTEM}/BootOptions/Boot0001"),
        json!({
            "Id":"0001", "BootOptionReference":"Boot0001", "BootOptionEnabled":true,
            "DisplayName":"OCP port", "UefiDevicePath":HTTP
        }),
    );
    // Keep a stale, ready expanded member and a distinguishable serial number.
    // The individual GET supplies only the order, not replacement inventory.
    let mut expanded: serde_json::Value = h
        .http_client
        .get(
            format!("https://bmc-mock.local{SYSTEM}")
                .parse()
                .expect("System URL"),
            &BmcCredentials::new("root".into(), "password".into()),
            None,
            &Default::default(),
            &NoRepair,
        )
        .await
        .expect("fixture System");
    let individual = expanded.clone();
    expanded["SerialNumber"] = json!("expanded-inventory");
    expanded["Boot"]["BootOrder"] = json!(["Boot0001"]);
    patch("/redfish/v1/Systems".into(), json!({"Members":[expanded]}));
    let target_mac = "B8:3F:D2:D7:F7:4A".parse().expect("fixture MAC");
    let ipv4_nic = (IpAddressFamily::Ipv4, Some(target_mac));
    struct Case {
        name: &'static str,
        order: Option<Vec<&'static str>>,
        first_option: serde_json::Value,
        expected_order: Option<&'static [&'static str]>,
        expected_diff: Option<(&'static str, &'static str)>,
        probe: (IpAddressFamily, Option<mac_address::MacAddress>),
    }
    for Case {
        name,
        order,
        first_option,
        expected_order,
        expected_diff,
        probe: (boot_address_family, boot_interface_mac),
    } in [
        // A resource Id colliding with a real reference must not shadow it.
        Case {
            name: "reference, not Id",
            order: Some(vec!["Boot0001"]),
            first_option: json!({"Id":"Boot0001", "BootOptionReference":null, "UefiDevicePath":HTTP}),
            expected_order: Some(&["0001"]),
            expected_diff: None,
            probe: ipv4_nic,
        },
        // An HTTP-looking name cannot make the same port's PXE entry suitable.
        Case {
            name: "PXE first",
            order: Some(vec!["Boot0000", "Boot0001"]),
            first_option: json!({"Id":"0000", "BootOptionReference":"Boot0000",
                "DisplayName":"HTTP IPv4 - B8:3F:D2:D7:F7:4A", "UefiDevicePath":PXE}),
            expected_order: Some(&["0000", "0001"]),
            expected_diff: Some(("Boot0001", "Boot0000")),
            probe: ipv4_nic,
        },
        // An unlisted eligible duplicate must not hide the actual first match.
        Case {
            name: "unlisted duplicate",
            order: Some(vec!["Boot0001"]),
            first_option: json!({"UefiDevicePath":HTTP}),
            expected_order: Some(&["0001"]),
            expected_diff: None,
            probe: ipv4_nic,
        },
        // Dropping the unknown first reference would falsely promote the second.
        Case {
            name: "unresolved first",
            order: Some(vec!["missing", "Boot0001"]),
            first_option: json!({}),
            expected_order: None,
            expected_diff: Some(("Boot0001", "missing")),
            probe: ipv4_nic,
        },
        // Inventory completeness cannot depend on knowing which NIC to check.
        Case {
            name: "untargeted unresolved first",
            order: Some(vec!["missing", "Boot0001"]),
            first_option: json!({}),
            expected_order: None,
            expected_diff: None,
            probe: (IpAddressFamily::Ipv4, None),
        },
        // Untargeted inventory must still read the complete individual order,
        // not suppress it or reuse the expanded member's shorter order.
        Case {
            name: "untargeted populated order",
            order: Some(vec!["Boot0000", "Boot0001"]),
            first_option: json!({"Id":"0000", "BootOptionReference":"Boot0000"}),
            expected_order: Some(&["0000", "0001"]),
            expected_diff: None,
            probe: (IpAddressFamily::Ipv4, None),
        },
        // The same complete inventory is useful even when IPv6 cannot be verified.
        Case {
            name: "untargeted IPv6 with populated order",
            order: Some(vec!["Boot0000", "Boot0001"]),
            first_option: json!({"Id":"0000", "BootOptionReference":"Boot0000"}),
            expected_order: Some(&["0000", "0001"]),
            expected_diff: Some(("IPv6 HTTP", "IPv6 HTTP boot verification is not supported")),
            probe: (IpAddressFamily::Ipv6, None),
        },
        // A ready first option does not make an unresolved inventory tail complete.
        Case {
            name: "unresolved tail",
            order: Some(vec!["Boot0001", "missing"]),
            first_option: json!({}),
            expected_order: None,
            expected_diff: None,
            probe: ipv4_nic,
        },
        // Empty reference values must not join into a fabricated complete order.
        Case {
            name: "blank reference",
            order: Some(vec!["", "Boot0001"]),
            first_option: json!({"BootOptionReference":""}),
            expected_order: None,
            expected_diff: Some(("Boot0001", "")),
            probe: ipv4_nic,
        },
        // A failed direct read must not fall back to the stale ready snapshot.
        Case {
            name: "unavailable order",
            order: None,
            first_option: json!({}),
            expected_order: None,
            expected_diff: Some((
                "IPv4 HTTP on B8:3F:D2:D7:F7:4A",
                "Unable to read the persistent boot order",
            )),
            probe: ipv4_nic,
        },
    ] {
        patch(format!("{SYSTEM}/BootOptions/Boot0000"), first_option);
        h.state.injection.upsert(Rule {
            id: "individual-order".into(),
            selector: Selector::Path {
                method: order.is_none().then(|| "GET".into()),
                glob: SYSTEM.into(),
            },
            action: order.map_or(Action::Status(503), |order| {
                Action::JsonMerge(json!({"Boot":{"BootOrder":order}}))
            }),
            remaining: None,
        });
        let config = bmc_explorer::Config {
            boot_address_family,
            boot_interface_mac,
            ..common::explorer_config()
        };
        let report = nv_generate_exploration_report(
            h.service_root.as_ref().clone().restrict_expand().into(),
            &config,
        )
        .await
        .expect("retain the independently collected inventory");
        assert_eq!(
            report.systems[0].serial_number.as_deref(),
            Some("expanded-inventory"),
            "{name}"
        );
        let observed_order = report.systems[0].boot_order.as_ref().map(|order| {
            order
                .boot_order
                .iter()
                .map(|option| option.id.as_str())
                .collect::<Vec<_>>()
        });
        assert_eq!(observed_order.as_deref(), expected_order, "{name}");
        let status = report.machine_setup_status.expect("HPE setup status");
        let boot_diff = status.diffs.iter().find(|d| d.key == "boot_first");
        assert_eq!(
            boot_diff.map(|d| (d.expected.as_str(), d.actual.as_str())),
            expected_diff,
            "{name}"
        );
        assert_eq!(
            status.is_done,
            expected_diff.is_none(),
            "{name}: {:?}",
            status.diffs
        );
    }
    // Omission and an explicitly empty order are different inventory contracts,
    // although neither supplies a ready first boot entry.
    for (name, order, expected_inventory) in [
        // An absent field must not manufacture an empty inventory list.
        ("omitted order", None, None),
        // An explicit null also denotes unavailable inventory, not emptiness.
        ("null order", Some(serde_json::Value::Null), None),
        // A present empty list is complete inventory with no configured entry.
        ("empty order", Some(json!([])), Some(Vec::<String>::new())),
    ] {
        // Replace the resource to exercise real omission: the mock's JsonMerge
        // assigns null rather than removing the key.
        let mut response = individual.clone();
        let boot = response["Boot"]
            .as_object_mut()
            .expect("fixture Boot object");
        if let Some(order) = order {
            boot.insert("BootOrder".into(), order);
        } else {
            boot.remove("BootOrder");
        }
        h.state.injection.upsert(Rule {
            id: "individual-order".into(),
            selector: Selector::OdataId(SYSTEM.into()),
            action: Action::Replace(response),
            remaining: None,
        });
        let config = bmc_explorer::Config {
            boot_interface_mac: Some("B8:3F:D2:D7:F7:4A".parse().expect("fixture MAC")),
            ..common::explorer_config()
        };
        let report = nv_generate_exploration_report(
            h.service_root.as_ref().clone().restrict_expand().into(),
            &config,
        )
        .await
        .expect("missing or empty HPE order");
        assert_eq!(
            report.systems[0].boot_order.as_ref().map(|order| order
                .boot_order
                .iter()
                .map(|option| option.id.clone())
                .collect::<Vec<_>>()),
            expected_inventory,
            "{name}"
        );
        let status = report.machine_setup_status.expect("targeted status");
        assert_eq!(
            status
                .diffs
                .iter()
                .find(|diff| diff.key == "boot_first")
                .map(|diff| (diff.expected.as_str(), diff.actual.as_str())),
            Some(("IPv4 HTTP on B8:3F:D2:D7:F7:4A", "Not found")),
            "{name}"
        );
        assert!(!status.is_done, "{name}");
    }
}

/// NICo expects DHCPv4 enabled in both HPE boot profiles. An unsupported boot-order
/// check must not hide that drift, lockdown, or virtualization settings.
#[tokio::test]
async fn unsupported_boot_family_preserves_independent_setup_diffs() {
    let h = test_support::hpe_proliant_dl380a_gen11_bmc().await;
    h.state.injection.upsert(Rule {
        id: "bios-drift".into(),
        selector: Selector::OdataId("/redfish/v1/Systems/1/Bios".into()),
        action: Action::JsonMerge(json!({"Attributes": {
            "UsbBoot":"Enabled", "IntelProcVtd":"Disabled", "Dhcpv4":"Disabled"
        }})),
        remaining: None,
    });
    let config = bmc_explorer::Config {
        boot_interface_mac: Some("B8:3F:D2:D7:F7:4A".parse().expect("fixture MAC")),
        boot_address_family: IpAddressFamily::Ipv6,
        ..common::explorer_config()
    };
    let report = nv_generate_exploration_report(
        h.service_root.as_ref().clone().restrict_expand().into(),
        &config,
    )
    .await
    .expect("inventory even without an IPv6 boot check");
    let status = report.machine_setup_status.expect("HPE setup status");
    assert!(!status.is_done);
    assert!(status.diffs.iter().any(|diff| diff.key == "lockdown"));
    assert!(
        status
            .diffs
            .iter()
            .any(|diff| diff.key == "IntelProcVtd" && diff.actual == "Disabled")
    );
    assert!(status.diffs.iter().any(|diff| diff.key == "Dhcpv4"
        && diff.expected == "Enabled"
        && diff.actual == "Disabled"));
    assert_eq!(
        status
            .diffs
            .iter()
            .filter(|diff| diff.key == "boot_first")
            .map(|diff| (diff.expected.as_str(), diff.actual.as_str()))
            .collect::<Vec<_>>(),
        [(
            "IPv6 HTTP on B8:3F:D2:D7:F7:4A",
            "IPv6 HTTP boot verification is not supported"
        )]
    );
}

/// Each GBx00 dispatch arm must accept the native driver's nonempty HTTP URI.
/// A foreign NIC path must still fail even when the display name says HTTP.
/// Inventory must preserve the same resolved order, including Id aliases.
#[tokio::test]
async fn gbx00_exploration_uses_the_shared_http_match() {
    for vendor in [
        // Each platform has its own Explorer dispatch arm to wire correctly.
        "gb200",
        // DGX GB300 uses the same predicate, not its own Uri() suffix check.
        "dgx_gb300",
        // Supermicro GB300 has independent BIOS checks but the same boot rule.
        "supermicro_gb300",
    ] {
        let h = match vendor {
            "gb200" => test_support::wiwynn_gb200_bmc().await,
            "dgx_gb300" => test_support::dgx_gb300_bmc().await,
            "supermicro_gb300" => test_support::supermicro_gb300_bmc().await,
            _ => unreachable!("fixture table"),
        };
        let systems = h
            .service_root
            .systems()
            .await
            .expect("systems")
            .expect("systems link")
            .members()
            .await
            .expect("systems members");
        let system = systems
            .iter()
            .find(|s| s.raw().id == "System_0")
            .expect("host System");
        let options = system
            .boot_options()
            .await
            .expect("options")
            .expect("options link")
            .members()
            .await
            .expect("option members");
        let patch = |path: String, value| {
            h.state.injection.upsert(Rule {
                id: path.clone().into(),
                selector: Selector::OdataId(path),
                action: Action::JsonMerge(value),
                remaining: None,
            });
        };
        // Keep an earlier eligible collection entry; firmware boots the later
        // one, and any eligible first entry is sufficient for readiness.
        patch(
            options[0].raw().odata_id.to_string(),
            json!({
                "UefiDevicePath":"MAC(020000000001)/IPv4(0.0.0.0)/Uri()"
            }),
        );
        // Both outcomes exercise each independent dispatch arm; reuse its BMC.
        for matching_nic in [true, false] {
            let mac = if matching_nic {
                "020000000001"
            } else {
                "020000000002"
            };
            patch(
                options[1].raw().odata_id.to_string(),
                json!({
                    "DisplayName": if matching_nic { "OCP Port 1" } else { "UEFI HTTPv4 (MAC:020000000001)" },
                    "UefiDevicePath":format!("MAC({mac})/IPv4(0.0.0.0)/Dns(192.0.2.53)/Uri(http://boot.test/ipxe.efi)")
                }),
            );
            // The shared resolver must retain GBx00's Id/description aliases too.
            let first = if matching_nic {
                format!("{}: selected port", options[1].raw().id)
            } else {
                options[1].boot_reference().to_string()
            };
            patch(
                system.raw().odata_id.to_string(),
                json!({"Boot":{"BootOrder":[
                    first, options[0].boot_reference().to_string()
                ]}}),
            );
            let config = bmc_explorer::Config {
                boot_interface_mac: Some("02:00:00:00:00:01".parse().expect("fixture MAC")),
                ..common::explorer_config()
            };
            let report = nv_generate_exploration_report(
                h.service_root.as_ref().clone().restrict_expand().into(),
                &config,
            )
            .await
            .expect("GBx00 exploration");
            assert_eq!(
                report.systems[0]
                    .boot_order
                    .as_ref()
                    .expect("complete GBx00 order")
                    .boot_order
                    .iter()
                    .map(|option| option.id.as_str())
                    .collect::<Vec<_>>(),
                [options[1].raw().id.as_str(), options[0].raw().id.as_str()],
                "{vendor}: matching NIC = {matching_nic}"
            );
            let status = report.machine_setup_status.expect("targeted setup status");
            let diff = status.diffs.iter().find(|d| d.key == "boot_first");
            if matching_nic {
                assert!(diff.is_none(), "{vendor}: {:?}", status.diffs);
            } else {
                assert_eq!(
                    diff.map(|d| (d.expected.as_str(), d.actual.as_str())),
                    Some((
                        options[0]
                            .display_name()
                            .expect("first option name")
                            .into_inner(),
                        "UEFI HTTPv4 (MAC:020000000001)"
                    )),
                    "{vendor}"
                );
            }
        }
        // Whole-order availability is shared by all dispatch arms. One report
        // proves this failure boundary; the native table owns resolver variants.
        if vendor == "gb200" {
            patch(
                system.raw().odata_id.to_string(),
                json!({"Boot":{"BootOrder":[options[0].boot_reference().to_string(), "missing"]}}),
            );
            let config = bmc_explorer::Config {
                boot_interface_mac: Some("02:00:00:00:00:01".parse().expect("fixture MAC")),
                ..common::explorer_config()
            };
            let report = nv_generate_exploration_report(
                h.service_root.as_ref().clone().restrict_expand().into(),
                &config,
            )
            .await
            .expect("incomplete GBx00 report");
            assert!(report.systems[0].boot_order.is_none());
            let status = report.machine_setup_status.expect("targeted setup status");
            assert_eq!(
                status
                    .diffs
                    .iter()
                    .find(|diff| diff.key == "boot_first")
                    .map(|diff| (diff.expected.as_str(), diff.actual.as_str())),
                Some((
                    "IPv4 HTTP on 02:00:00:00:00:01",
                    "BootOrder includes an unresolved option"
                ))
            );
            assert!(!status.is_done);
        }
    }
}
