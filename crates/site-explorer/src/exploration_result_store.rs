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
use std::time::Duration;

use carbide_instrument::Instrumentation;
use carbide_uuid::machine::MachineId;
use config_version::ConfigVersion;
use db::explored_endpoints::EndpointReportNotCurrent;
use db::{ConditionalWrite, DatabaseError};
use model::site_explorer::{EndpointExplorationError, EndpointExplorationReport};
use sqlx::PgPool;

use crate::attester_inventory;

/// Successful reports remain borrowed; only a failed first attempt needs a new report.
pub(super) enum InsertReport<'a> {
    Inventory(&'a EndpointExplorationReport),
    Failure(Box<EndpointExplorationReport>),
}

impl AsRef<EndpointExplorationReport> for InsertReport<'_> {
    fn as_ref(&self) -> &EndpointExplorationReport {
        match self {
            Self::Inventory(report) => report,
            Self::Failure(report) => report,
        }
    }
}

pub(super) enum InitialPreingestion {
    Complete,
    CheckIngested,
}

pub(super) struct TopologyWrite<'a> {
    pub(super) machine_id: Option<MachineId>,
    pub(super) bmc_version: &'a str,
    pub(super) bios_version: &'a str,
}

/// A write with its report-version precondition and dependent writes.
pub(super) enum ExplorationWrite<'a> {
    Insert {
        address: IpAddr,
        report: InsertReport<'a>,
        pause_ingestion_and_poweron: bool,
        preingestion: InitialPreingestion,
        topology: Option<TopologyWrite<'a>>,
    },
    UpdateReport {
        address: IpAddr,
        version: ConfigVersion,
        report: &'a EndpointExplorationReport,
        log_initial_exploration: bool,
        topology: Option<TopologyWrite<'a>>,
    },
    UpdateError {
        address: IpAddr,
        version: ConfigVersion,
        error: &'a EndpointExplorationError,
        latency: Duration,
        report_with_last_firmware: Option<&'a EndpointExplorationReport>,
    },
}

impl ExplorationWrite<'_> {
    fn address(&self) -> IpAddr {
        match self {
            Self::Insert { address, .. }
            | Self::UpdateReport { address, .. }
            | Self::UpdateError { address, .. } => *address,
        }
    }

    fn topology(&self) -> Option<&TopologyWrite<'_>> {
        match self {
            Self::Insert { topology, .. } | Self::UpdateReport { topology, .. } => {
                topology.as_ref()
            }
            Self::UpdateError { .. } => None,
        }
    }
}

#[derive(Default)]
pub(super) struct WriteStats {
    pub(super) attempted: usize,
    pub(super) insert_attempts: usize,
    pub(super) report_update_attempts: usize,
    pub(super) error_update_attempts: usize,
    pub(super) firmware_update_attempts: usize,
}

/// Applies an IP-ordered batch atomically, returning accepted addresses only after commit.
pub(super) struct ExplorationResultStore {
    pool: PgPool,
    instrumentation: Instrumentation,
}

impl ExplorationResultStore {
    pub(super) fn new(pool: PgPool, instrumentation: Instrumentation) -> Self {
        Self {
            pool,
            instrumentation,
        }
    }

    // Preserve attempted-write statistics even when the batch rolls back.
    pub(super) async fn persist<'a>(
        &self,
        writes: impl Iterator<Item = ExplorationWrite<'a>>,
    ) -> (Result<HashSet<IpAddr>, DatabaseError>, WriteStats) {
        let mut stats = WriteStats::default();
        let applied = self.persist_batch(writes, &mut stats).await;
        (applied, stats)
    }

    async fn persist_batch<'a>(
        &self,
        writes: impl Iterator<Item = ExplorationWrite<'a>>,
        stats: &mut WriteStats,
    ) -> Result<HashSet<IpAddr>, DatabaseError> {
        let mut txn =
            db::Transaction::begin_instrumented(&self.pool, &self.instrumentation).await?;
        let mut applied_addresses = HashSet::new();
        for write in writes {
            stats.attempted += 1;
            let address = write.address();
            // Keep topology writes ahead of endpoint writes to match machine deletion's
            // lock order. A savepoint lets a rejected report undo only its own topology.
            let mut txn = db::Transaction::begin_inner(txn.as_pgconn()).await?;
            if let Some(topology) = write.topology() {
                let machine_id = match topology.machine_id {
                    Some(machine_id) => Some(machine_id),
                    None => db::machine::find_id_by_bmc_ip(&mut txn, &address).await?,
                };
                if let Some(machine_id) = machine_id {
                    db::machine_topology::update_firmware_version_by_machine_id(
                        &mut txn,
                        &machine_id,
                        topology.bmc_version,
                        topology.bios_version,
                    )
                    .await?;
                    stats.firmware_update_attempts += 1;
                }
            }
            let applied = match write {
                ExplorationWrite::UpdateReport {
                    version,
                    report,
                    log_initial_exploration,
                    ..
                } => {
                    if log_initial_exploration {
                        tracing::info!(bmc_ip_address = %address, exploration_report = ?report, "Initial exploration of endpoint");
                    }
                    let applied = db::explored_endpoints::try_update(
                        address, version, report, false, &mut txn,
                    )
                    .await?;
                    stats.report_update_attempts += 1;
                    match applied {
                        ConditionalWrite::Applied(()) => {
                            attester_inventory::record(report, &mut txn, &self.instrumentation)
                                .await?;
                            true
                        }
                        ConditionalWrite::NotApplied(EndpointReportNotCurrent) => {
                            txn.rollback().await?;
                            continue;
                        }
                    }
                }
                ExplorationWrite::UpdateError {
                    version,
                    error,
                    latency,
                    report_with_last_firmware,
                    ..
                } => {
                    let applied = match report_with_last_firmware {
                        Some(report) => {
                            db::explored_endpoints::try_update(
                                address, version, report, true, &mut txn,
                            )
                            .await?
                        }
                        None => {
                            db::explored_endpoints::try_update_last_exploration_error(
                                address, version, error, latency, &mut txn,
                            )
                            .await?
                        }
                    };
                    stats.error_update_attempts += 1;
                    let applied = matches!(applied, ConditionalWrite::Applied(()));
                    if applied && let Some(report) = report_with_last_firmware {
                        attester_inventory::record(report, &mut txn, &self.instrumentation).await?;
                    }
                    applied
                }
                ExplorationWrite::Insert {
                    report,
                    pause_ingestion_and_poweron,
                    preingestion,
                    ..
                } => {
                    let has_fresh_inventory = matches!(report, InsertReport::Inventory(_));
                    let report = report.as_ref();
                    if has_fresh_inventory {
                        tracing::info!(bmc_ip_address = %address, exploration_report = ?report, "Initial exploration of endpoint");
                    }
                    db::explored_endpoints::insert(
                        address,
                        report,
                        pause_ingestion_and_poweron,
                        &mut txn,
                    )
                    .await?;
                    stats.insert_attempts += 1;
                    if has_fresh_inventory {
                        attester_inventory::record(report, &mut txn, &self.instrumentation).await?;
                    }
                    if matches!(preingestion, InitialPreingestion::Complete)
                        || db::machine_interface::is_bmc_ingested(txn.as_pgconn(), address).await?
                    {
                        db::explored_endpoints::set_preingestion_complete(address, &mut txn)
                            .await?;
                    }
                    // The existing insert API treats ON CONFLICT DO NOTHING as success.
                    true
                }
            };
            txn.commit().await?;
            if applied {
                applied_addresses.insert(address);
            }
        }
        txn.commit().await?;
        Ok(applied_addresses)
    }
}
