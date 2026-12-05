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
                status
                    .diffs
                    .iter()
                    .any(|diff| diff.key == "boot_first" && diff.expected == "Not found"),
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
}
