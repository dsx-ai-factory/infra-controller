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

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use model::machine::MachineInterfaceSnapshot;
use model::site_explorer::{
    EndpointExplorationError, EndpointExplorationReport, EndpointType, ExploredEndpoint,
};

use super::ExplorationResults;
use crate::Endpoint;
use crate::endpoint_exploration_service::{EndpointExplorationTaskResult, EndpointProbeFailure};
use crate::test_support::explored_endpoint;

#[test]
fn applied_writes_select_only_their_own_refreshes_and_remediation() {
    let addresses = [1, 2, 3, 4, 5, 6].map(|last| IpAddr::V4(Ipv4Addr::new(192, 0, 2, last)));
    let iface = MachineInterfaceSnapshot::mock_with_mac("02:00:00:00:00:01".parse().unwrap());
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        last_exploration_latency: Some(Duration::from_millis(2)),
        ..Default::default()
    };
    let previous = addresses.map(|address| ExploredEndpoint {
        address,
        ..explored_endpoint(report.clone())
    });
    let redfish = EndpointExplorationError::RedfishError {
        details: "test redfish failure".to_string(),
        response_body: None,
        response_code: None,
        firmware_inventory_only: false,
    };
    let errors = [
        None,                                         // .1: accepted report
        None,                                         // .2: rejected report
        Some(redfish.clone()),                        // .3: accepted Redfish error
        Some(redfish.clone()),                        // .4: rejected Redfish error
        Some(EndpointExplorationError::AvoidLockout), // .5: accepted lockout error
        Some(redfish.clone()),                        // .6: accepted Redfish error
    ];
    let results = ExplorationResults::new(
        previous
            .iter()
            .zip(errors)
            .map(|(previous, error)| EndpointExplorationTaskResult {
                endpoint: Endpoint {
                    target: SocketAddr::new(previous.address, 443),
                    iface: &iface,
                    last_explored: Some(previous),
                    expected: None,
                    pause_ingestion_and_poweron: false,
                },
                result: match error {
                    Some(error) => Err(EndpointProbeFailure {
                        error,
                        latency: Duration::from_millis(3),
                        report_with_last_firmware: None,
                    }),
                    None => Ok(report.clone()),
                },
                redfish_explore: Duration::from_millis(1),
                failure_context_load: None,
            })
            .collect(),
    );
    let applied = HashSet::from([addresses[0], addresses[2], addresses[4], addresses[5]]);
    let explored = results.explored_this_run(&applied);
    assert_eq!(explored.endpoints, HashSet::from(addresses));
    assert_eq!(explored.refreshed, HashSet::from([addresses[0]]));
    assert_eq!(
        results
            .redfish_errors(&applied)
            .map(|(error, endpoint)| (error.clone(), endpoint.target.ip()))
            .collect::<Vec<_>>(),
        vec![(redfish.clone(), addresses[2]), (redfish, addresses[5])]
    );
}

#[test]
fn empty_results_have_no_probes_refreshes_or_remediation() {
    let results = ExplorationResults::new(vec![]);
    let applied = HashSet::new();
    let explored = results.explored_this_run(&applied);
    assert!(explored.endpoints.is_empty());
    assert!(explored.refreshed.is_empty());
    assert_eq!(results.redfish_errors(&applied).count(), 0);
}
