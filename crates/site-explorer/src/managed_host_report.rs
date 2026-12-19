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

use std::borrow::Cow;
use std::collections::HashSet;
use std::net::IpAddr;

use db::DatabaseError;
use model::expected_machine::HostDpuPolicy;
use model::site_explorer::{
    BlueFieldBmcRules, EndpointType, ExploredEndpoint, ExploredManagedHost,
    index_dpu_endpoints_by_serial,
};
use sqlx::PgPool;

use crate::DpuConfigStatus;
use crate::config::SiteExplorerConfig;
use crate::endpoint_exploration_report_ext::EndpointExplorationReportExt;
use crate::host_dpu_matches::HostDpuMatches;
use crate::inventory_creator::MachineCreator;

/// Selects the hosts to report and the source of their DPU reports.
pub enum ManagedHostReportScope<'a> {
    /// Match hosts against the complete set of explored endpoints for the site,
    /// including DPU endpoints with duplicate serial numbers.
    All(&'a [ExploredEndpoint]),
    /// Load hosts by BMC IP and look up their DPU endpoints by serial number.
    ByIps(Vec<IpAddr>),
}

/// Host and DPU associations derived from stored inventory, which may be incomplete.
pub struct ReportedManagedHost {
    /// The host and its matched DPUs. `host.dpus` can contain matches while
    /// `has_primary_dpu` is `false`.
    pub host: ExploredManagedHost,
    /// Whether the first entry in `host.dpus` is the primary DPU.
    pub has_primary_dpu: bool,
}

/// Derive host/DPU associations for an operator report from stored inventory.
pub async fn match_explored_managed_hosts(
    pool: &PgPool,
    scope: ManagedHostReportScope<'_>,
    config: &SiteExplorerConfig,
    rules: &BlueFieldBmcRules,
) -> Result<Vec<ReportedManagedHost>, DatabaseError> {
    let paged = matches!(scope, ManagedHostReportScope::ByIps(_));
    let endpoints = match scope {
        ManagedHostReportScope::All(endpoints) => Cow::Borrowed(endpoints),
        ManagedHostReportScope::ByIps(ips) => {
            Cow::Owned(db::explored_endpoints::find_by_ips(pool, ips).await?)
        }
    };
    let hosts = endpoints
        .iter()
        .filter(|ep| {
            ep.report.endpoint_type == EndpointType::Bmc
                && !ep.report.is_dpu()
                && !ep.report.is_switch()
                && !ep.report.is_power_shelf()
        })
        .collect::<Vec<_>>();
    if hosts.is_empty() {
        return Ok(Vec::new());
    }

    let host_addresses = hosts.iter().map(|ep| ep.address).collect::<Vec<_>>();
    let interfaces = db::machine_interface::find_by_ips(pool, &host_addresses).await?;
    let host_macs = interfaces
        .values()
        .map(|interface| interface.mac_address)
        .collect::<Vec<_>>();
    let expected_by_mac =
        db::expected_machine::find_many_by_bmc_mac_address(pool, &host_macs).await?;
    let expected_for_host = |host: &ExploredEndpoint| {
        interfaces
            .get(&host.address)
            .and_then(|interface| expected_by_mac.get(&interface.mac_address))
    };
    let fetched_dpus;
    let dpu_endpoints = if paged {
        // The matcher considers all inventory serials, including devices with
        // missing part numbers, as well as the explicitly configured fallbacks.
        let mut serials = HashSet::new();
        for host in &hosts {
            serials.extend(
                host.report
                    .devices_with_unique_serials(&config.host_bluefield_rules)
                    .into_iter()
                    .filter_map(|device| device.serial_number()),
            );
            if let Some(expected) = expected_for_host(host) {
                serials.extend(
                    expected
                        .data
                        .fallback_dpu_serial_numbers
                        .iter()
                        .map(|serial| serial.trim())
                        .filter(|serial| !serial.is_empty()),
                );
            }
        }
        fetched_dpus = db::explored_endpoints::find_by_dpu_serial_numbers(
            pool,
            serials.into_iter().map(str::to_owned).collect(),
        )
        .await?;
        fetched_dpus.as_slice()
    } else {
        endpoints.as_ref()
    };
    let dpus_by_serial = index_dpu_endpoints_by_serial(
        dpu_endpoints
            .iter()
            .filter(|ep| ep.report.endpoint_type == EndpointType::Bmc),
    );

    let mut managed_hosts = Vec::new();
    for host in hosts {
        let expected = expected_for_host(host);
        let policy = HostDpuPolicy::resolve(
            expected.map(|machine| machine.data.dpu_policy),
            config.dpu_policy,
        );
        let (mut dpus, all_dpus_ready) = if policy.expects_managed_dpus() {
            let matches = HostDpuMatches::new(
                host,
                &dpus_by_serial,
                expected,
                policy,
                &config.host_bluefield_rules,
            );
            let mut status = DpuConfigStatus::new();
            for dpu in &matches.matched_dpus {
                // As in ingestion, only a known mismatch requires a mode change.
                let needs_mode_change = dpu
                    .target_operating_mode
                    .zip(dpu.endpoint.report.bluefield_operating_mode())
                    .is_some_and(|(target, observed)| target != observed);
                if !needs_mode_change {
                    status.record_matched_dpu(dpu, host, None, rules);
                }
            }
            let all_dpus_ready =
                status.running_as_dpu.len() + status.running_as_nic_total == matches.expected_total;
            (status.running_as_dpu, all_dpus_ready)
        } else {
            (Vec::new(), true)
        };
        if dpus.is_empty() && policy.expects_managed_dpus() {
            continue;
        }
        let has_primary_dpu = MachineCreator::order_reported_dpus(
            &host.report,
            &mut dpus,
            expected.and_then(|machine| machine.data.declared_primary_mac()),
            all_dpus_ready,
        );
        managed_hosts.push(ReportedManagedHost {
            host: ExploredManagedHost {
                host_bmc_ip: host.address,
                dpus,
            },
            has_primary_dpu,
        });
    }
    managed_hosts.sort_unstable_by_key(|report| report.host.host_bmc_ip);
    Ok(managed_hosts)
}
