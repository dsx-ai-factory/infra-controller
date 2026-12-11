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
use bmc_mock::test_support::{self, TestBmcHandle};
use model::site_explorer::EndpointType;
use nv_redfish::ServiceRoot;
use serde_json::{Value, json};

use crate::common;

const SYSTEM: &str = "/redfish/v1/Systems/System_0";
const HTTP_BOOT: &str = "/redfish/v1/Systems/System_0/BootOptions/0003";
const BOOT_MAC: &str = "14:78:30:11:64:47";
const HTTP_PATH: &str = "PciRoot(0x21)/Pci(0x2,0x0)/Pci(0x0,0x0)/MAC(147830116447,0x1)/IPv4(0.0.0.0)/Uri(http://boot.example/image)";

fn patch(id: &str, path: &str, value: Value) -> Rule {
    Rule {
        id: id.into(),
        selector: Selector::OdataId(path.into()),
        action: Action::JsonMerge(value),
        remaining: None,
    }
}

async fn lpx_bmc() -> TestBmcHandle {
    let mut h = test_support::nvidia_dgx_vr_host_bmc().await;
    h.state.injection.put(vec![
        patch(
            "lpx-root",
            "/redfish/v1",
            json!({"Vendor": "NVIDIA", "Product": "LP30"}),
        ),
        patch(
            "lpx-system",
            SYSTEM,
            json!({
                "Manufacturer": "NVIDIA",
                "Model": "NVIDIA LP30 Compute Tray",
                "Boot": {"BootOrder": ["Boot0003", "Boot0002"]}
            }),
        ),
        Rule {
            id: "lpx-bios".into(),
            selector: Selector::OdataId(format!("{SYSTEM}/Bios")),
            action: Action::Replace(json!({
                "@odata.id": format!("{SYSTEM}/Bios"),
                "@odata.type": "#Bios.v1_2_3.Bios",
                "Id": "BIOS", "Name": "BIOS",
                "Attributes": {
                    "TpmDevice": "Disabled", "NvidiaInfiniteBoot": "Disabled",
                    "OpRomRpDisMask_low": 4294836479u32,
                    "OpRomRpDisMask_high": 4294967295u32
                }
            })),
            remaining: None,
        },
        // Collection order differs from BootOrder; both entries boot the same NIC.
        patch(
            "lpx-boot-options",
            &format!("{SYSTEM}/BootOptions"),
            json!({"Members": [
                {"@odata.id": format!("{SYSTEM}/BootOptions/0002")},
                {"@odata.id": HTTP_BOOT}
            ]}),
        ),
        patch(
            "lpx-other-http",
            &format!("{SYSTEM}/BootOptions/0002"),
            json!({
                "DisplayName": "Alternate HTTP boot",
                "BootOptionEnabled": true,
                "UefiDevicePath": HTTP_PATH.replace("http://boot.example/image", "")
            }),
        ),
        patch(
            "lpx-http",
            HTTP_BOOT,
            json!({
                "DisplayName": "UEFI HTTPv4 (MAC:147830116447)",
                "BootOptionEnabled": true,
                "UefiDevicePath": HTTP_PATH
            }),
        ),
        patch(
            "lpx-secure-boot",
            &format!("{SYSTEM}/SecureBoot"),
            json!({
                "SecureBootEnable": false, "SecureBootCurrentBoot": "Disabled"
            }),
        ),
    ]);
    h.service_root = ServiceRoot::new(h.bmc.clone())
        .await
        .unwrap()
        .restrict_expand()
        .into();
    h
}

#[tokio::test]
async fn lpx_setup_accepts_http_boot_without_other_platforms_bios_attributes() {
    let h = lpx_bmc().await;
    let mut config = common::explorer_config();
    config.boot_interface_mac = Some(BOOT_MAC.parse().unwrap());
    let report = nv_generate_exploration_report(h.service_root, &config)
        .await
        .unwrap();
    assert_eq!(report.endpoint_type, EndpointType::Bmc);
    assert_eq!(report.vendor, Some(bmc_vendor::BMCVendor::Nvidia));
    assert_eq!(report.systems[0].id, "System_0");
    assert_eq!(
        report.systems[0].model.as_deref(),
        Some("NVIDIA LP30 Compute Tray")
    );
    assert_eq!(report.systems[0].attributes.is_infinite_boot_enabled, None);
    assert_eq!(report.lockdown_status, None);
    let setup = report.machine_setup_status.unwrap();
    assert!(setup.is_done, "{:?}", setup.diffs);
}
