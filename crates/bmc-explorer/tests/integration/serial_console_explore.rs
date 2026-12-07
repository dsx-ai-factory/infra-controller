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
use serde_json::json;

use crate::common;

#[tokio::test]
async fn reports_distinct_manager_and_sol_ipmi_ports() {
    let h = test_support::generic_ami_bmc().await;
    h.state.manager.set_ipmi_endpoint(Some(1623));
    h.state.injection.upsert(Rule {
        id: "system-sol-port".into(),
        selector: Selector::OdataId("/redfish/v1/Systems/Self".into()),
        action: Action::JsonMerge(json!({
            "SerialConsole": {"IPMI": {"ServiceEnabled": true, "Port": 2623}}
        })),
        remaining: None,
    });

    let report = nv_generate_exploration_report(h.service_root, &common::explorer_config())
        .await
        .unwrap();
    assert_eq!(report.managers[0].ipmi_port, Some(1623));
    assert_eq!(report.systems[0].serial_console_ipmi_port, Some(2623));
}

#[tokio::test]
async fn manager_ipmi_port_does_not_imply_a_sol_port() {
    let h = test_support::generic_ami_bmc().await;
    h.state.manager.set_ipmi_endpoint(Some(1623));

    let report = nv_generate_exploration_report(h.service_root, &common::explorer_config())
        .await
        .unwrap();
    assert_eq!(report.managers[0].ipmi_port, Some(1623));
    assert_eq!(report.systems[0].serial_console_ipmi_port, None);
}
