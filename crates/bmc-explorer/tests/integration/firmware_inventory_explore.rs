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
use bmc_mock::test_support::{TestBmcHandle, dell_poweredge_r750_bmc, delta_powershelf_bmc};
use model::site_explorer::EndpointExplorationReport;
use serde_json::json;

use crate::common;

const LIST: &str = "/redfish/v1/UpdateService/FirmwareInventory";

async fn report_without_firmware(
    h: TestBmcHandle,
    faults: impl IntoIterator<Item = (&str, Action)>,
) -> Option<Box<EndpointExplorationReport>> {
    for (path, action) in faults {
        h.state.injection.upsert(Rule {
            id: path.into(),
            selector: Selector::OdataId(path.into()),
            action,
            remaining: None,
        });
    }
    nv_generate_exploration_report(h.service_root, &common::explorer_config())
        .await
        .expect_err("exploration fails")
        .take_report()
}

#[tokio::test]
async fn unreadable_firmware_inventory_is_reported_as_such() {
    let entry_without_id = json!({
        "Members": [{
            "@odata.id": format!("{LIST}/BMC"),
            "@odata.type": "#SoftwareInventory.v1_3_0.SoftwareInventory",
            "Name": "BMC",
            "Version": "1.0",
        }]
    });
    for (scenario, action) in [
        ("list unavailable", Action::Status(503)),
        ("entry without Id", Action::JsonMerge(entry_without_id)),
    ] {
        let h = dell_poweredge_r750_bmc().await;
        let report = report_without_firmware(h, [(LIST, action)])
            .await
            .expect(scenario);
        assert!(!report.systems.is_empty(), "{scenario}");
        assert!(!report.chassis.is_empty(), "{scenario}");
        assert!(report.service.is_empty(), "{scenario}");
    }

    let h = delta_powershelf_bmc().await;
    let report = report_without_firmware(h, [(LIST, Action::Status(503))])
        .await
        .expect("the power shelf returned everything else");
    assert!(!report.chassis.is_empty());
    assert!(report.service.is_empty());
}

#[tokio::test]
async fn other_failures_win_over_an_unreadable_firmware_inventory() {
    for path in ["/redfish/v1/Systems", "/redfish/v1/Managers"] {
        let h = dell_poweredge_r750_bmc().await;
        let faults = [(LIST, Action::Status(503)), (path, Action::Status(503))];
        assert!(report_without_firmware(h, faults).await.is_none(), "{path}");
    }

    let h = delta_powershelf_bmc().await;
    let faults = [
        (LIST, Action::Status(503)),
        ("/redfish/v1/Managers", Action::Status(503)),
    ];
    assert!(report_without_firmware(h, faults).await.is_none());
}
