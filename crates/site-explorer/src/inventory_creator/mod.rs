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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use carbide_hw_identification::host_bluefield::HostBlueFieldRules;
use carbide_resource_pool::ResourcePoolRegistry;
use component_manager::MachineInfoProvider;
use mac_address::MacAddress;
use model::expected_machine::HostDpuPolicy;
use model::rack_type::RackProfileConfig;
use model::resource_pool::common::CommonPools;
use model::site_explorer::{EndpointExplorationReport, ExploredEndpoint, PreingestionState};
use sqlx::{PgConnection, PgPool};

use crate::errors::SiteExplorerResult;
use crate::explored_endpoint_index::ExploredEndpointIndex;
use crate::metrics::SiteExplorationMetrics;
use crate::{IdentifiedManagedHost, rack_order};

mod machine_creator;
mod power_shelf_creator;
mod switch_creator;

pub use machine_creator::MachineCreator;
pub(super) use machine_creator::{
    ConfiguredIngestionCandidate, attempt_deadline, reconcile_host_admin_addresses_after_commit,
};
pub use power_shelf_creator::PowerShelfCreator;
pub use switch_creator::SwitchCreator;

/// Settings used to create inventory from exploration results.
#[derive(Clone)]
pub struct Config {
    /// Whether machine creation is enabled at runtime.
    pub create_machines: Arc<AtomicBool>,
    /// Maximum number of machines created in one run.
    pub machines_created_per_run: u64,
    /// Managed hosts created at the same time within one run, before the
    /// clamp below the admin-lock admission permits.
    pub machine_creation_concurrency: u64,
    /// How often the switch and power shelf pass runs while hosts are still
    /// being created; zero disables the extra passes.
    pub switch_and_power_shelf_pass_interval: Duration,
    /// Deadline of one managed host creation attempt once it holds its
    /// admission permit.
    pub machine_creation_timeout: Duration,
    /// Whether power shelf creation is enabled at runtime.
    pub create_power_shelves: Arc<AtomicBool>,
    /// Maximum number of power shelves created in one run.
    pub power_shelves_created_per_run: u64,
    /// Whether switch creation is enabled at runtime.
    pub create_switches: Arc<AtomicBool>,
    /// Maximum number of switches created in one run.
    pub switches_created_per_run: u64,
    /// Enables BF4-specific discovery and report-driven boot reconciliation for this site.
    pub bf4_host_pf_alignment_enabled: bool,
    /// Whether host interfaces can use IPv6-only admin segments.
    pub admin_fnn_enabled: bool,
    /// Site policy inherited by hosts without an explicit Nic or Ignore policy.
    pub dpu_policy: Option<HostDpuPolicy>,
    /// Effective host part-number rules used by pairing and provisional hardware construction.
    pub host_bluefield_rules: HostBlueFieldRules,
    /// How long retained boot interfaces remain applicable; `None` means forever.
    pub retained_boot_interface_window: Option<chrono::Duration>,
}

/// Creates inventory from identified hosts and explored endpoints.
pub(super) struct InventoryCreator {
    config: Config,
    machine_creator: MachineCreator,
    power_shelf_creator: PowerShelfCreator,
    switch_creator: SwitchCreator,
}

impl InventoryCreator {
    /// Stop new provider preparation on Site Explorer shutdown while existing
    /// exploration and creation transactions retain their normal drain behavior.
    pub(super) fn set_preparation_cancel_token(
        &mut self,
        cancel_token: tokio_util::sync::CancellationToken,
    ) {
        self.machine_creator.preparation_cancel_token = cancel_token;
    }

    #[allow(clippy::too_many_arguments)] // The creator shares its parent's dependencies.
    pub(super) fn new(
        database_connection: PgPool,
        config: Config,
        resource_pool_registry: ResourcePoolRegistry,
        common_pools: Arc<CommonPools>,
        rack_profiles: Arc<RackProfileConfig>,
        machine_info_provider: Option<Arc<dyn MachineInfoProvider>>,
        dpf_enabled_at_site: bool,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        Self {
            machine_creator: MachineCreator::new(
                database_connection.clone(),
                config.clone(),
                resource_pool_registry,
                common_pools,
                rack_profiles,
                machine_info_provider,
                dpf_enabled_at_site,
                instrumentation,
            ),
            power_shelf_creator: PowerShelfCreator::new(
                database_connection.clone(),
                config.clone(),
            ),
            switch_creator: SwitchCreator::new(database_connection, config.clone()),
            config,
        }
    }

    /// Creates hosts, with periodic switch and power-shelf passes. The first
    /// periodic pass clears the shared snapshot so later passes read fresh reports.
    pub(super) async fn create_hosts(
        &self,
        metrics: &mut SiteExplorationMetrics,
        identified_hosts: &mut [IdentifiedManagedHost],
        expected_endpoint_index: &ExploredEndpointIndex,
        already_ingested_bmc_ips: &HashSet<IpAddr>,
        suppressed_bmc_macs: &HashSet<MacAddress>,
        inventory_endpoints: &mut Option<Vec<ExploredEndpoint>>,
    ) {
        if self.config.create_machines.load(Ordering::Relaxed) {
            // The identify phase hands the hosts over in hash order. Creating
            // them in rack order lets each run complete the racks it can.
            let rack_host_fill = rack_order::order_hosts_by_rack_completion(
                identified_hosts,
                |bmc_ip| {
                    let expected = expected_endpoint_index.matched_expected_machine(bmc_ip)?;
                    Some((&expected.bmc_mac_address, expected.data.rack_id.as_ref()?))
                },
                &expected_endpoint_index.expected_hosts_per_rack(),
                already_ingested_bmc_ips,
            );
            metrics.rack_host_fill = Some(rack_host_fill);
            tracing::info!(
                expected_rack_count = rack_host_fill.expected,
                all_hosts_ingested_rack_count = rack_host_fill.all_hosts_ingested,
                completable_this_run_rack_count = rack_host_fill.completable_this_run,
                "Ordered the identified hosts by rack completion"
            );

            // The switch and power shelf pass runs between host creations
            // whenever the run pauses for it, so devices that completed
            // preingestion do not wait for the end of a long creation phase.
            let mut creation = self.machine_creator.creation_run(
                identified_hosts,
                expected_endpoint_index,
                already_ingested_bmc_ips,
            );
            let mut create_machines_latency = Duration::ZERO;
            loop {
                let start_create_hosts = Instant::now();
                let progress = creation.create_hosts(metrics).await;
                create_machines_latency += start_create_hosts.elapsed();
                match progress {
                    machine_creator::CreationProgress::Done => break,
                    machine_creator::CreationProgress::PassDue => {
                        // A periodic pass needs current readiness and reports.
                        // Release the initial snapshot before refreshing so the
                        // final pass also reads fresh reports.
                        drop(inventory_endpoints.take());
                        tracing::info!(
                            created_machine_count = metrics.created_machines,
                            "Running the switch and power shelf pass between host creations"
                        );
                        if let Err(error) = self
                            .create_switches_and_power_shelves(
                                metrics,
                                expected_endpoint_index,
                                suppressed_bmc_macs,
                                None,
                            )
                            .await
                        {
                            tracing::warn!(
                                %error,
                                "Switch and power shelf pass between host creations failed; the end-of-run pass retries"
                            );
                        }
                    }
                }
            }
            metrics.create_machines_latency = Some(create_machines_latency);
            metrics.record_phase_latency("create_machines", create_machines_latency);
        }
    }

    /// Identifies and creates the power shelves and switches whose endpoints
    /// have completed preingestion. Runs once at the end of every run and,
    /// while hosts are still being created, each time
    /// `switch_and_power_shelf_pass_interval` has elapsed since host creation
    /// started or since the previous pass and the in-flight host creations
    /// have finished. The interval is checked when a host attempt completes
    /// and restarts when the pass becomes due, before the pass runs. The
    /// per-run latency totals and the per-run caps accumulate over the passes
    /// of one run.
    ///
    /// Without a periodic pass, the final pass reuses the completed reports
    /// read after probing. Devices absent from the resulting candidate list
    /// wait for the next run. Creation still rechecks all allocated aliases,
    /// so a selected device can be created if its remaining aliases complete
    /// before that check. Once a periodic pass runs, all remaining passes read
    /// fresh reports instead.
    pub(super) async fn create_switches_and_power_shelves(
        &self,
        metrics: &mut SiteExplorationMetrics,
        expected_endpoint_index: &ExploredEndpointIndex,
        suppressed_bmc_macs: &HashSet<MacAddress>,
        completed_endpoints: Option<&[ExploredEndpoint]>,
    ) -> SiteExplorerResult<()> {
        let identify_power_shelves_to_ingest_start = Instant::now();
        let power_shelf_addresses = self
            .power_shelf_creator
            .identify_power_shelves_to_ingest(
                expected_endpoint_index,
                suppressed_bmc_macs,
                completed_endpoints,
            )
            .await?;
        metrics.record_phase_latency(
            "identify_power_shelves_to_ingest",
            identify_power_shelves_to_ingest_start.elapsed(),
        );

        if self.config.create_power_shelves.load(Ordering::Relaxed) {
            let start_create_power_shelves = Instant::now();
            let create_power_shelves_res = self
                .power_shelf_creator
                .create_power_shelves(metrics, power_shelf_addresses, expected_endpoint_index)
                .await;
            let create_power_shelves_latency = start_create_power_shelves.elapsed();
            metrics.create_power_shelves_latency = Some(
                metrics.create_power_shelves_latency.unwrap_or_default()
                    + create_power_shelves_latency,
            );
            metrics.record_phase_latency("create_power_shelves", create_power_shelves_latency);
            create_power_shelves_res?;
        } else if !power_shelf_addresses.is_empty() {
            tracing::info!(
                power_shelf_count = power_shelf_addresses.len(),
                "Power shelf BMC reports match expected addresses, but create_power_shelves=false; skipping PowerShelf creation. \
                 Set [site_explorer] create_power_shelves=true to enable eligible power shelf creation."
            );
        }

        let identify_switches_to_ingest_start = Instant::now();
        let switch_addresses = self
            .switch_creator
            .identify_switches_to_ingest(
                expected_endpoint_index,
                suppressed_bmc_macs,
                completed_endpoints,
            )
            .await?;
        metrics.record_phase_latency(
            "identify_switches_to_ingest",
            identify_switches_to_ingest_start.elapsed(),
        );

        if self.config.create_switches.load(Ordering::Relaxed) {
            let start_create_switches = Instant::now();
            let create_switches_res = self
                .switch_creator
                .create_switches(metrics, &switch_addresses, expected_endpoint_index)
                .await;
            let create_switches_latency = start_create_switches.elapsed();
            metrics.create_switches_latency =
                Some(metrics.create_switches_latency.unwrap_or_default() + create_switches_latency);
            metrics.record_phase_latency("create_switches", create_switches_latency);
            create_switches_res?;
        } else if !switch_addresses.is_empty() {
            tracing::info!(
                switch_count = switch_addresses.len(),
                "Switch BMC reports match expected addresses, but create_switches=false; skipping Switch creation. \
                 Set [site_explorer] create_switches=true to enable eligible switch creation."
            );
        }

        Ok(())
    }
}

/// Returns the candidate report after checking completed preingestion for every
/// allocated BMC address. Creation uses this report because
/// an explicit refresh can replace reports retained during host creation.
/// Returns `None` if the candidate no longer belongs to this BMC or any alias
/// is unexplored or unfinished.
/// The caller must retain the interface locks through its inventory creation writes.
async fn load_completed_bmc_report(
    txn: &mut PgConnection,
    bmc_mac_address: MacAddress,
    bmc_ip_address: IpAddr,
) -> SiteExplorerResult<Option<EndpointExplorationReport>> {
    // Re-read aliases under the interface locks because candidate selection can be stale.
    let interfaces =
        db::machine_interface::find_by_mac_address_for_update(txn, bmc_mac_address).await?;
    let addresses = interfaces
        .iter()
        .flat_map(|interface| interface.addresses.iter().copied())
        .collect::<HashSet<_>>();
    // An operator can reassign this address after selection. Its replacement
    // report must not supply another device's identity for this BMC.
    if !addresses.contains(&bmc_ip_address) {
        tracing::info!(
            %bmc_mac_address,
            %bmc_ip_address,
            "Selected endpoint no longer belongs to the expected BMC",
        );
        return Ok(None);
    }
    let endpoints =
        db::explored_endpoints::find_by_ips(&mut *txn, addresses.iter().copied().collect()).await?;
    for address in addresses {
        if !endpoints.iter().any(|endpoint| {
            endpoint.address == address
                && endpoint.preingestion_state == PreingestionState::Complete
        }) {
            tracing::info!(
                %bmc_mac_address,
                bmc_ip_address = %address,
                "Waiting for all BMC endpoints to complete preingestion",
            );
            return Ok(None);
        }
    }
    Ok(endpoints
        .into_iter()
        .find(|endpoint| endpoint.address == bmc_ip_address)
        .map(|endpoint| endpoint.report))
}
