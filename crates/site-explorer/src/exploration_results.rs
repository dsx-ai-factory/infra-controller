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
use std::net::IpAddr;
use std::slice;

use model::expected_entity::ExpectedEntity;
use model::site_explorer::{EndpointExplorationError, EndpointExplorationReport, EndpointType};

use crate::endpoint_exploration_service::EndpointExplorationTaskResult;
use crate::exploration_result_store::{
    ExplorationWrite, InitialPreingestion, InsertReport, TopologyWrite,
};
use crate::explored_endpoint_index::ExploredEndpointIndex;
use crate::{Endpoint, ExploredThisRun, pause_ingestion_and_poweron, topology_firmware_versions};

/// Completed, enriched attempts. Persistence never mutates their observations.
pub(super) struct ExplorationResults<'a> {
    results: Vec<EndpointExplorationTaskResult<'a>>,
}

impl<'a> ExplorationResults<'a> {
    pub(super) fn new(results: Vec<EndpointExplorationTaskResult<'a>>) -> Self {
        Self { results }
    }

    pub(super) fn iter(&self) -> slice::Iter<'_, EndpointExplorationTaskResult<'a>> {
        self.results.iter()
    }

    pub(super) fn writes<'r>(
        &'r self,
        index: &'r ExploredEndpointIndex,
    ) -> impl Iterator<Item = ExplorationWrite<'r>> {
        self.results.iter().map(move |attempt| {
            let endpoint = attempt.endpoint;
            let address = endpoint.target.ip();
            let topology = attempt.result.as_ref().ok().and_then(|report| {
                topology_firmware_versions(report).map(|(bmc_version, bios_version)| {
                    TopologyWrite {
                        machine_id: report.machine_id,
                        bmc_version,
                        bios_version,
                    }
                })
            });
            match (endpoint.last_explored, &attempt.result) {
                (Some(previous), Ok(report)) => ExplorationWrite::UpdateReport {
                    address,
                    version: previous.report_version,
                    report,
                    log_initial_exploration: previous.report.endpoint_type == EndpointType::Unknown,
                    topology,
                },
                (Some(previous), Err(failure)) => ExplorationWrite::UpdateError {
                    address,
                    version: previous.report_version,
                    error: &failure.error,
                    latency: failure.latency,
                },
                (None, result) => ExplorationWrite::Insert {
                    address,
                    report: match result {
                        Ok(report) => InsertReport::Inventory(report),
                        Err(failure) => InsertReport::Failure(Box::new(failure.into())),
                    },
                    pause_ingestion_and_poweron: pause_ingestion_and_poweron(
                        index.expected(),
                        &endpoint.iface.mac_address,
                    ),
                    preingestion: if matches!(
                        endpoint.expected,
                        Some(ExpectedEntity::PowerShelf(_))
                    ) {
                        InitialPreingestion::Complete
                    } else {
                        InitialPreingestion::CheckIngested
                    },
                    topology,
                },
            }
        })
    }

    pub(super) fn explored_this_run(&self, applied: &HashSet<IpAddr>) -> ExploredThisRun {
        ExploredThisRun {
            endpoints: self
                .results
                .iter()
                .map(|r| r.endpoint.target.ip())
                .collect(),
            refreshed: self
                .results
                .iter()
                .filter(|r| r.result.is_ok() && applied.contains(&r.endpoint.target.ip()))
                .map(|r| r.endpoint.target.ip())
                .collect(),
        }
    }

    /// Reports this run stored, with the endpoints they were read from.
    pub(super) fn refreshed_reports<'r>(
        &'r self,
        applied: &'r HashSet<IpAddr>,
    ) -> impl Iterator<Item = (Endpoint<'a>, &'r EndpointExplorationReport)> {
        self.results.iter().filter_map(move |attempt| {
            let report = attempt.result.as_ref().ok()?;
            applied
                .contains(&attempt.endpoint.target.ip())
                .then_some((attempt.endpoint, report))
        })
    }

    pub(super) fn redfish_errors<'r>(
        &'r self,
        applied: &'r HashSet<IpAddr>,
    ) -> impl Iterator<Item = (&'r EndpointExplorationError, Endpoint<'a>)> {
        self.results.iter().filter_map(move |attempt| {
            let failure = attempt.result.as_ref().err()?;
            (applied.contains(&attempt.endpoint.target.ip()) && failure.error.is_redfish())
                .then_some((&failure.error, attempt.endpoint))
        })
    }
}

#[cfg(test)]
mod tests;
