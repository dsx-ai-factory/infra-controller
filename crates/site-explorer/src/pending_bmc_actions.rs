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

//! Runs the actions NICo owes BMCs ([`db::bmcs`]) with the report Site Explorer
//! just stored. Credential setup adds them.

use std::sync::Arc;

use db::bmcs::BmcAction;
use futures_util::StreamExt as _;
use mac_address::MacAddress;
use model::site_explorer::{EndpointExplorationError, EndpointExplorationReport};
use sqlx::PgPool;

use crate::Endpoint;
use crate::bmc_endpoint_explorer::AuthenticatedBmcClient;

pub(crate) struct PendingBmcActions {
    bmc_client: Arc<AuthenticatedBmcClient>,
    database_connection: PgPool,
}

impl PendingBmcActions {
    pub(crate) fn new(
        bmc_client: Arc<AuthenticatedBmcClient>,
        database_connection: PgPool,
    ) -> Self {
        Self {
            bmc_client,
            database_connection,
        }
    }

    /// Runs the pending actions of each BMC whose report this pass stored,
    /// once per BMC, with that report. A failed action is logged and stays
    /// pending; it runs again the next time the BMC is explored.
    pub(crate) async fn run<'r>(
        &self,
        refreshed: impl Iterator<Item = (Endpoint<'r>, &'r EndpointExplorationReport)>,
        concurrency: usize,
    ) -> Result<(), db::DatabaseError> {
        let refreshed = refreshed.collect::<Vec<_>>();
        let macs = refreshed
            .iter()
            .map(|(endpoint, _)| endpoint.iface.mac_address)
            .collect::<Vec<_>>();
        let mut pending = db::bmcs::find_pending_actions(&self.database_connection, &macs).await?;
        let mut runs = Vec::new();
        for (endpoint, report) in refreshed {
            if let Some(actions) = pending.remove(&endpoint.iface.mac_address) {
                runs.push(self.run_actions(endpoint, report, actions));
            }
        }
        futures_util::stream::iter(runs)
            .buffer_unordered(concurrency)
            .collect::<Vec<()>>()
            .await;
        Ok(())
    }

    /// Runs the BMC's pending actions in order, stopping at the first failure.
    async fn run_actions(
        &self,
        endpoint: Endpoint<'_>,
        report: &EndpointExplorationReport,
        actions: Vec<BmcAction>,
    ) {
        for action in actions {
            if !self.run_action(endpoint, report, action).await {
                return;
            }
        }
    }

    /// Runs one action and records it as done, or logs the failure. Returns
    /// whether it succeeded.
    #[tracing::instrument(skip_all, fields(object_id = %endpoint.target, bmc_mac = %endpoint.iface.mac_address, ?action))]
    async fn run_action(
        &self,
        endpoint: Endpoint<'_>,
        report: &EndpointExplorationReport,
        action: BmcAction,
    ) -> bool {
        let mac = endpoint.iface.mac_address;
        let outcome = async {
            match action {
                BmcAction::ApplyAccountPolicy => {
                    self.apply_account_policy(endpoint, report).await?
                }
            }
            self.record_done(mac, action).await
        }
        .await;
        let Err(error) = outcome else {
            tracing::info!("Ran pending BMC action");
            return true;
        };
        tracing::warn!(%error, "Pending BMC action failed; retrying after the next exploration");
        false
    }

    /// Applies the account policy as the BMC's stored root credential. `report`
    /// selects the platform driver from the BMC's inventory.
    async fn apply_account_policy(
        &self,
        endpoint: Endpoint<'_>,
        report: &EndpointExplorationReport,
    ) -> Result<(), EndpointExplorationError> {
        let mac = endpoint.iface.mac_address;
        let credentials = self
            .bmc_client
            .credential_client
            .get_bmc_root_credentials(mac)
            .await?;
        self.bmc_client
            .redfish_client
            .apply_bmc_root_policy(endpoint.target, mac, Some(report), credentials)
            .await
    }

    async fn record_done(
        &self,
        mac: MacAddress,
        action: BmcAction,
    ) -> Result<(), EndpointExplorationError> {
        let recorded = async {
            let mut conn = self
                .database_connection
                .acquire()
                .await
                .map_err(db::DatabaseError::acquire)?;
            db::bmcs::complete_pending_action(&mut conn, mac, action).await
        }
        .await;
        recorded.map_err(|error| EndpointExplorationError::Other {
            details: format!("failed to record the BMC action as done: {error}"),
        })
    }
}
