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

use bmc_explorer::hw::HwType;
use bmc_explorer::nv_generate_exploration_report;
use bmc_explorer::test_support::detect_hw_type;
use bmc_mock::injection::{Action, Rule, Selector};
use bmc_mock::test_support;
use nv_redfish::ServiceRoot;
use serde_json::{Value, json};

use crate::common;

const SYSTEM: &str = "/redfish/v1/Systems/System_0";

fn patch(id: &str, path: &str, value: Value) -> Rule {
    Rule {
        id: id.into(),
        selector: Selector::OdataId(path.into()),
        action: Action::JsonMerge(value),
        remaining: None,
    }
}

/// A Vera Rubin tray under the Ingrasys service root, with its AMI BIOS as
/// captured: GPU exposure as an enumeration and no TPM attribute. Setup is
/// done there, where NVIDIA's expectations would flag `GpuExposeAsPcie`.
#[tokio::test]
async fn ingrasys_setup_reads_its_own_bios_attributes() {
    let mut h = test_support::nvidia_dgx_vr_host_bmc().await;
    h.state.injection.put(vec![
        patch(
            "ingrasys-root",
            "/redfish/v1",
            json!({"Vendor": "Ingrasys", "Product": "IGS-VR-NVL72"}),
        ),
        patch(
            "ingrasys-system",
            SYSTEM,
            json!({"Manufacturer": "Ingrasys", "Model": "IGS-VR072"}),
        ),
        Rule {
            id: "ingrasys-bios".into(),
            selector: Selector::OdataId(format!("{SYSTEM}/Bios")),
            action: Action::Replace(json!({
                "@odata.id": format!("{SYSTEM}/Bios"),
                "@odata.type": "#Bios.v1_2_0.Bios",
                "Id": "Bios", "Name": "BIOS",
                "Attributes": {"EmbeddedUefiShell": "Disabled", "GpuExposeAsPcie": "Enabled"}
            })),
            remaining: None,
        },
        patch(
            "ingrasys-secure-boot",
            &format!("{SYSTEM}/SecureBoot"),
            json!({"SecureBootEnable": false, "SecureBootCurrentBoot": "Disabled"}),
        ),
    ]);
    h.service_root = ServiceRoot::new(h.bmc.clone())
        .await
        .unwrap()
        .restrict_expand()
        .into();
    let config = common::explorer_config();

    assert_eq!(
        detect_hw_type(h.service_root.clone(), &config)
            .await
            .unwrap(),
        Some(HwType::IngrasysVeraRubin),
    );
    let report = nv_generate_exploration_report(h.service_root, &config)
        .await
        .unwrap();
    assert_eq!(report.vendor, Some(bmc_vendor::BMCVendor::Nvidia));
    assert_eq!(
        report.systems[0].attributes.is_infinite_boot_enabled,
        Some(true)
    );
    let hgx = &report.systems[1];
    assert_eq!(hgx.id, "HGX_Baseboard_0");
    assert!(hgx.processors.is_some(), "HGX GPUs are collected");
    let setup = report.machine_setup_status.unwrap();
    assert!(setup.is_done, "{:?}", setup.diffs);
}
