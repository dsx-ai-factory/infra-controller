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

use carbide_uuid::switch::SwitchId;
use db::TransactionVending as _;
use mac_address::MacAddress;
use model::expected_switch::ExpectedSwitch;
use model::site_explorer::{EndpointType, ExploredEndpoint};
use sqlx::{PgConnection, PgPool};

use super::{Config, load_completed_bmc_report};
use crate::errors::SiteExplorerResult;
use crate::explored_endpoint_index::ExploredEndpointIndex;
use crate::metrics::SiteExplorationMetrics;

pub struct SwitchCreator {
    database_connection: PgPool,
    config: Config,
}

impl SwitchCreator {
    pub(super) async fn identify_switches_to_ingest(
        &self,
        expected_endpoint_index: &ExploredEndpointIndex,
        suppressed_bmc_macs: &HashSet<MacAddress>,
        completed_endpoints: Option<&[ExploredEndpoint]>,
    ) -> SiteExplorerResult<Vec<IpAddr>> {
        let refreshed_endpoints;
        let explored_endpoints = match completed_endpoints {
            Some(endpoints) => endpoints,
            None => {
                let addresses = expected_endpoint_index
                    .expected_switch_addresses()
                    .collect::<Vec<_>>();
                refreshed_endpoints = db::explored_endpoints::find_preingestion_complete_by_ips(
                    &self.database_connection,
                    &addresses,
                )
                .await?;
                &refreshed_endpoints
            }
        };

        let switch_addresses = explored_endpoints
            .iter()
            .filter(|ep| {
                let Some(expected) = expected_endpoint_index.matched_expected_switch(&ep.address)
                else {
                    return false;
                };
                if suppressed_bmc_macs.contains(&expected.bmc_mac_address) {
                    tracing::info!(
                        bmc_ip_address = %ep.address,
                        bmc_mac_address = %expected.bmc_mac_address,
                        "Skipping ingestion of suppressed switch",
                    );
                    return false;
                }
                true
            })
            .filter(|ep| ep.report.endpoint_type == EndpointType::Bmc && ep.report.is_switch())
            .map(|ep| ep.address)
            .collect::<Vec<_>>();

        Ok(switch_addresses)
    }

    pub fn new(database_connection: PgPool, config: Config) -> Self {
        Self {
            database_connection,
            config,
        }
    }

    pub(super) async fn create_switches(
        &self,
        metrics: &mut SiteExplorationMetrics,
        switch_addresses: &[IpAddr],
        expected_explored_endpoint_index: &ExploredEndpointIndex,
    ) -> SiteExplorerResult<()> {
        // One query replaces a per-switch transaction for switches that already
        // exist; `create_switch` keeps its own checks for the rest.
        let existing_bmc_macs =
            db::switch::find_all_bmc_mac_addresses(&self.database_connection).await?;

        let mut skipped_existing_switches = 0usize;
        let switches = switch_addresses.iter().filter_map(|&address| {
            expected_explored_endpoint_index
                .matched_expected_switch(&address)
                .map(|expected| (address, expected))
        });
        for (bmc_ip_address, expected_switch) in switches {
            // The cap counts every pass of the run, so a later pass starts
            // from where the earlier ones left the count.
            if metrics.created_switches_count as u64 >= self.config.switches_created_per_run {
                break;
            }
            if existing_bmc_macs.contains(&expected_switch.bmc_mac_address) {
                skipped_existing_switches += 1;
                continue;
            }

            match self
                .create_managed_switch(bmc_ip_address, expected_switch, &self.database_connection)
                .await
            {
                Ok(true) => {
                    tracing::info!(
                        %bmc_ip_address,
                        bmc_mac_address = %expected_switch.bmc_mac_address,
                        rack_id = ?expected_switch.rack_id,
                        "Created managed switch from explored endpoint"
                    );

                    metrics.created_switches_count += 1;
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::error!(
                        %error,
                        %bmc_ip_address,
                        "Failed to create managed switch"
                    );
                }
            }
        }

        if skipped_existing_switches > 0 {
            tracing::info!(
                skipped_existing_switches,
                "Skipped switches that already exist"
            );
        }

        Ok(())
    }

    /// Creates a switch only after every allocated address on its BMC interface
    /// has an explored endpoint with completed preingestion. Returns false while
    /// the candidate no longer belongs to its BMC, any alias is unexplored or
    /// unfinished, the switch already exists, or the
    /// current candidate report is not a switch BMC. Identity comes from that report.
    pub async fn create_managed_switch(
        &self,
        bmc_ip_address: IpAddr,
        expected_switch: &ExpectedSwitch,
        pool: &PgPool,
    ) -> SiteExplorerResult<bool> {
        let mut txn = pool.txn_begin().await?;

        let created = self
            .create_switch(&mut txn, bmc_ip_address, expected_switch)
            .await?
            .is_some();

        txn.commit().await?;

        Ok(created)
    }

    async fn create_switch(
        &self,
        txn: &mut PgConnection,
        bmc_ip_address: IpAddr,
        expected_switch: &ExpectedSwitch,
    ) -> SiteExplorerResult<Option<SwitchId>> {
        // Defense against the duplicate-switches bug: if a switch already
        // exists in the database for this BMC MAC, don't make another one.
        // This catches the case where the chassis serial drifts between
        // exploration cycles (e.g. "NA" on the first read, a real value on
        // the second) and produces a different `SwitchId` second time round.
        if let Some(existing) =
            db::switch::find_by_bmc_mac_address(&mut *txn, expected_switch.bmc_mac_address).await?
        {
            tracing::warn!(
                bmc_mac_address = %expected_switch.bmc_mac_address,
                existing_switch_id = %existing.id,
                "Switch already exists for this BMC MAC; skipping discovery",
            );
            return Ok(None);
        }

        let Some(mut report) =
            load_completed_bmc_report(txn, expected_switch.bmc_mac_address, bmc_ip_address).await?
        else {
            return Ok(None);
        };
        if report.endpoint_type != EndpointType::Bmc || !report.is_switch() {
            tracing::info!(
                %bmc_ip_address,
                bmc_mac_address = %expected_switch.bmc_mac_address,
                "Selected endpoint is no longer a switch BMC",
            );
            return Ok(None);
        }

        // `generate_switch_id` returns `MissingHardwareInfo::Serial` for both
        // a missing chassis serial and the literal `"NA"` placeholder (see
        // `switch_id::from_hardware_info_with_type`), so a junk-serial BMC
        // read fails loudly here and is picked back up on the next
        // exploration cycle once the real serial is reported.
        let switch_id = report.generate_switch_id()?.unwrap();

        tracing::info!(%switch_id, "switch ID generated");

        let existing_switch = db::switch::find_by_id(&mut *txn, &switch_id).await?;

        if let Some(_existing_switch) = existing_switch {
            tracing::warn!(
                %switch_id,
                "Switch already exists, skipping."
            );
            return Ok(None);
        }
        self.create_switch_from_explored_switch(txn, expected_switch, switch_id)
            .await?;
        Ok(Some(switch_id))
    }

    async fn create_switch_from_explored_switch(
        &self,
        txn: &mut PgConnection,
        expected_switch: &ExpectedSwitch,
        switch_id: SwitchId,
    ) -> SiteExplorerResult<()> {
        let name = match expected_switch.metadata.name.is_empty() {
            true => expected_switch.serial_number.to_string(),
            false => expected_switch.metadata.name.to_string(),
        };

        let config = model::switch::SwitchConfig {
            name,
            enable_nmxc: false,
            fabric_manager_config: None,
        };

        let new_switch = model::switch::NewSwitch {
            id: switch_id,
            slot_number: None,
            tray_index: None,
            config,
            bmc_mac_address: Some(expected_switch.bmc_mac_address),
            metadata: Some(expected_switch.metadata.clone()),
            rack_id: expected_switch.rack_id.clone(),
        };

        _ = db::switch::create(txn, &new_switch).await?;

        // Link the switch's BMC machine_interface back to the switch and mark it
        // as a `Bmc` interface (mirroring host BMC linking from #1610 and the
        // power shelf PMC linking). This is what lets the API resolve the
        // switch's `bmc_info` (MAC/IP + interface id) via the interface link.
        let bmc_interfaces =
            db::machine_interface::find_by_mac_address(&mut *txn, expected_switch.bmc_mac_address)
                .await?;
        if let Some(interface) = bmc_interfaces.first() {
            db::machine_interface::associate_bmc_interface(
                &interface.id,
                model::machine_interface_address::MachineInterfaceAssociation::Switch(switch_id),
                &mut *txn,
            )
            .await?;
        }

        if let Some(ref rack_id) = expected_switch.rack_id {
            let _ = crate::ensure_rack_exists(&mut *txn, rack_id).await?;
        }

        Ok(())
    }
}
