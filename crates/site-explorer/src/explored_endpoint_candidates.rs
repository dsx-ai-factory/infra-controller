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

use std::collections::HashMap;
use std::net::IpAddr;

use carbide_instrument::Instrumentation;
use model::machine::MachineInterfaceSnapshot;
use model::site_explorer::ExploredEndpoint;

use crate::explored_endpoint_index::ExploredEndpointIndex;
use crate::suppression::SiteExplorerSuppressions;

/// An explored endpoint and the underlay interface it is probed through.
pub(super) type Candidate<'a> = (IpAddr, &'a MachineInterfaceSnapshot, &'a ExploredEndpoint);

/// Classifies known endpoints for periodic exploration or stale-row cleanup.
pub(super) struct ExploredEndpointCandidates<'a> {
    pub(super) eligible: Vec<Candidate<'a>>,
    pub(super) stale_addresses: Vec<IpAddr>,
}

impl<'a> ExploredEndpointCandidates<'a> {
    pub(super) fn new(
        index: &'a ExploredEndpointIndex,
        explored_endpoints: &'a HashMap<IpAddr, ExploredEndpoint>,
        suppressions: &SiteExplorerSuppressions,
        instrumentation: &Instrumentation,
    ) -> Self {
        let mut stale_endpoints = Vec::new();
        let mut candidates: Vec<Candidate<'_>> = Vec::with_capacity(explored_endpoints.len());
        for (address, endpoint) in explored_endpoints {
            match index.underlay_interface(address) {
                Some(iface) => {
                    if suppressions.should_skip_periodic_probe(
                        *address,
                        iface.mac_address,
                        instrumentation,
                    ) {
                        continue;
                    }
                    candidates.push((*address, iface, endpoint));
                }
                None => {
                    if endpoint.report.is_power_shelf() {
                        tracing::info!(bmc_ip_address = %address, "Retaining power shelf endpoint with no underlay interface; power shelves are sourced from their expected static IP");
                    } else {
                        stale_endpoints.push(*address);
                    }
                }
            }
        }
        Self {
            eligible: candidates,
            stale_addresses: stale_endpoints,
        }
    }
}
