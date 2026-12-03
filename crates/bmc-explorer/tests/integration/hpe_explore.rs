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
use bmc_platform::IpAddressFamily;
use nv_redfish::bmc_http::{BmcCredentials, HttpClient};
use nv_redfish::core::NoRepair;
use serde_json::json;

use crate::common;

/// Given a boot family and NIC, Site Explorer must distinguish its HTTP entry
/// from same-port PXE and report BIOS drift independently of the boot order.
#[tokio::test]
async fn hpe_reports_the_selected_http_family() {
    const NIC: &str = "B8:3F:D2:D7:F7:4A";
    const SYSTEM: &str = "/redfish/v1/Systems/1";
    let h = test_support::hpe_proliant_dl380a_gen11_bmc().await;
    let patch = |path: String, value| {
        h.state.injection.upsert(Rule {
            id: path.clone().into(),
            selector: Selector::OdataId(path),
            action: Action::JsonMerge(value),
            remaining: None,
        })
    };
    // The OCP label does not identify the NIC; the terminal UEFI path does.
    patch(
        format!("{SYSTEM}/BootOptions/Boot0001"),
        json!({
            "DisplayName": "OCP Slot 10 Port 1 (HTTP(S) IPv6)", "BootOptionEnabled": true,
            "UefiDevicePath":"MAC(B83FD2D7F74A)/IPv6(0:0:0:0:0:0:0:0)/Dns(2001:db8::53)/Uri()"
        }),
    );
    let config = bmc_explorer::Config {
        boot_interface: Some((NIC.parse().expect("fixture MAC"), IpAddressFamily::Ipv6)),
        ..common::explorer_config()
    };
    // Vary one prerequisite at a time: neither correct BIOS settings nor
    // a correct boot order alone proves that the host can boot over IPv6.
    for (first, policy, addressing, http, drift) in [
        (
            "Boot0000",
            "Auto",
            Some("Automatic"),
            "Auto",
            Some("boot_first"),
        ),
        (
            "Boot0001",
            "IPv4",
            Some("Automatic"),
            "Auto",
            Some("PrebootNetworkEnvPolicy"),
        ),
        (
            "Boot0001",
            "Auto",
            Some("Manual"),
            "Auto",
            Some("Ipv6ConfigPolicy"),
        ),
        (
            "Boot0001",
            "Auto",
            Some("Automatic"),
            "Disabled",
            Some("HttpSupport"),
        ),
        // A missing key is not evidence that the BIOS applied the IPv6 policy.
        ("Boot0001", "Auto", None, "Auto", Some("Ipv6ConfigPolicy")),
        ("Boot0001", "Auto", Some("Automatic"), "Auto", None),
    ] {
        patch(SYSTEM.to_string(), json!({"Boot":{"BootOrder":[first]}}));
        // When first, 0000 is PXE despite its HTTP-looking label. When unlisted,
        // it is an eligible HTTP duplicate that must not mask the listed 0001.
        let suffix = if first == "Boot0000" { "" } else { "/Uri()" };
        patch(
            format!("{SYSTEM}/BootOptions/Boot0000"),
            json!({
                "DisplayName":format!("HTTP IPv6 : {NIC}"), "BootOptionEnabled": true,
                "UefiDevicePath":format!("MAC(B83FD2D7F74A)/IPv6(::){suffix}")
            }),
        );
        let mut attributes = json!({"IntelProcVtd":"Enabled","Dhcpv4":"Enabled",
            "PrebootNetworkEnvPolicy":policy,"HttpSupport":http});
        if let Some(addressing) = addressing {
            attributes["Ipv6ConfigPolicy"] = json!(addressing);
        }
        patch(format!("{SYSTEM}/Bios"), json!({"Attributes":attributes}));
        let root = h.service_root.as_ref().clone().restrict_expand().into();
        let report = nv_generate_exploration_report(root, &config)
            .await
            .expect("HPE exploration");
        let status = report.machine_setup_status.expect("firmware status");
        assert_eq!(
            status.is_done,
            drift.is_none(),
            "{first}: {:?}",
            status.diffs
        );
        if addressing.is_none() {
            assert!(
                status
                    .diffs
                    .iter()
                    .any(|diff| diff.key == "Ipv6ConfigPolicy" && diff.actual == "Not provided")
            );
        }
        if drift == Some("boot_first") {
            assert!(
                status.diffs.iter().any(|diff| diff.key == "boot_first"
                    && diff.expected.contains("HTTP")
                    && diff.actual == "Boot0000"),
                "an unlisted HTTP option cannot be promoted"
            );
        }
        for key in [
            "boot_first",
            "PrebootNetworkEnvPolicy",
            "Ipv6ConfigPolicy",
            "HttpSupport",
        ] {
            assert_eq!(
                status.diffs.iter().any(|diff| diff.key == key),
                drift == Some(key),
                "{first} {key}: {:?}",
                status.diffs
            );
        }
    }
    // An earlier inventory resource borrows the first reference's spelling as
    // its Id. Only the other option explicitly declares that firmware reference.
    patch(
        format!("{SYSTEM}/BootOptions/Boot0000"),
        json!({
            "Id":"Boot0001", "BootOptionReference":null
        }),
    );
    patch(
        format!("{SYSTEM}/BootOptions/Boot0001"),
        json!({
            "Id":"0001", "BootOptionReference":"Boot0001", "BootOptionEnabled":true,
            "UefiDevicePath":"MAC(B83FD2D7F74A)/IPv6(::)/Uri()"
        }),
    );
    let root = h.service_root.as_ref().clone().restrict_expand().into();
    let report = nv_generate_exploration_report(root, &config)
        .await
        .expect("read colliding resource and reference");
    let first = report.systems[0]
        .boot_order
        .as_ref()
        .expect("observed boot order")
        .boot_order
        .first()
        .expect("first firmware option");
    assert_eq!(
        first.id, "0001",
        "inventory must identify the same option as readiness"
    );
    let status = report.machine_setup_status.expect("firmware status");
    assert!(
        status.is_done,
        "an unrelated resource Id cannot shadow Boot0001: {:?}",
        status.diffs
    );

    // Keep an expanded System with a distinguishable inventory value and an
    // older (ready) order. The individual GET owns boot readiness, not inventory.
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
    expanded["SerialNumber"] = json!("expanded-hpe-inventory");
    patch("/redfish/v1/Systems".into(), json!({"Members":[expanded]}));
    patch(
        SYSTEM.into(),
        json!({"Boot":{"BootOrder":["Boot0000","Boot0001"]}}),
    );
    let observe = || {
        nv_generate_exploration_report(
            h.service_root.as_ref().clone().restrict_expand().into(),
            &config,
        )
    };
    let fresh = observe()
        .await
        .expect("read independent order and inventory");
    assert_eq!(
        fresh.systems[0].serial_number.as_deref(),
        Some("expanded-hpe-inventory")
    );
    assert!(
        fresh.systems[0].boot_order.is_none(),
        "an unresolved first option cannot silently promote the next inventory entry"
    );
    assert!(
        fresh
            .machine_setup_status
            .expect("observed target")
            .diffs
            .iter()
            .any(|d| d.key == "boot_first" && d.actual == "Boot0000" && d.expected == "Boot0001")
    );

    // A failed individual read makes only the order unknown. In particular
    // the stale expanded order cannot certify readiness or replace it in inventory.
    h.state.injection.upsert(Rule {
        id: "individual-system-unavailable".into(),
        selector: Selector::Path {
            method: Some("GET".into()),
            glob: SYSTEM.into(),
        },
        action: Action::Status(503),
        remaining: None,
    });
    let partial = observe()
        .await
        .expect("retain independently collected inventory");
    assert_eq!(
        partial.systems[0].serial_number.as_deref(),
        Some("expanded-hpe-inventory")
    );
    assert!(partial.systems[0].boot_order.is_none());
    let status = partial.machine_setup_status.expect("partial setup status");
    assert!(!status.is_done);
    assert!(
        status.diffs.iter().any(
            |d| d.key == "boot_first" && d.actual == "Unable to read the persistent boot order"
        )
    );

    // A malformed firmware field may contain credentials. The new inventory
    // warning must report the failure without formatting the decoding error.
    h.state.injection.upsert(Rule {
        id: "individual-system-unavailable".into(),
        selector: Selector::Path {
            method: Some("GET".into()),
            glob: SYSTEM.into(),
        },
        action: Action::Replace(json!({"Boot": {"BootOrder": "synthetic-boot-secret"}})),
        remaining: None,
    });
    let (result, logs) = carbide_instrument::testing::capture_logs_async(observe()).await;
    let partial = result.expect("malformed order must not discard other inventory");
    assert!(partial.systems[0].boot_order.is_none());
    let warnings: Vec<_> = logs
        .iter()
        .filter(|log| {
            log.message
                == "HPE persistent boot order unavailable; reporting the remaining inventory"
        })
        .collect();
    assert_eq!(warnings.len(), 1, "exercise the actual warning");
    assert_eq!(warnings[0].field("error_class"), Some("unclassified"));
    assert!(!format!("{warnings:?}").contains("synthetic-boot-secret"));
}
