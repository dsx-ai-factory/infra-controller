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

use std::collections::{HashMap, HashSet};
use std::fmt;

use async_trait::async_trait;
use carbide_uuid::machine::HostMachineId;
use db::work_lock_manager::WorkLock;
use model::machine::ManagedHostStateSnapshot;
use sqlx::PgConnection;

use super::metrics::FirmwareUpdateProgress;
use crate::CarbideResult;

/// The lease, fleet snapshot, and remaining shared capacity for one module in a
/// manager iteration. A NIC notification may yield after each committed host.
pub(crate) struct UpdatePass<'a> {
    pub(super) pool: &'a sqlx::PgPool,
    pub(super) work_lock: &'a WorkLock,
    pub(super) capacity: i32,
    pub(super) updating: &'a HashSet<HostMachineId>,
    /// Read across the fleet, including when a notification loads only the waiting candidates.
    pub(super) has_active_updates: bool,
    pub(super) snapshots: &'a HashMap<HostMachineId, ManagedHostStateSnapshot>,
    pub(super) shutdown: &'a tokio_util::sync::CancellationToken,
    pub(super) wake: Option<(
        &'a tokio_util::sync::CancellationToken,
        tokio::time::Instant,
    )>,
    pub(super) instrumentation: &'a carbide_instrument::Instrumentation,
    pub(super) emitter: Option<&'a super::nic_firmware::StateEmitter>,
}

/// Used by [MachineUpdateManager](crate::machine_update_manager::MachineUpdateManager) to initiate
/// machine updates.  A module is responsible for managing its own updates and accurately reporting
/// the number of outstanding updates.
///
/// NOTE: Updating machines are treated as managed hosts and identified by the host machine id.  DPU
/// updates are identified by using the host machine id, and the host/DPU pair should be treated as one.
#[async_trait]
pub(crate) trait MachineUpdateModule: Send + Sync + fmt::Display {
    /// Existing host and DPU work runs on periodic passes with an available
    /// slot. NIC preparation also has read-only work when capacity is exhausted.
    async fn run_update_pass(&self, pass: UpdatePass<'_>) -> CarbideResult<HashSet<HostMachineId>> {
        if pass.wake.is_some() || pass.capacity <= 0 {
            return Ok(HashSet::new());
        }
        self.start_updates(
            pass.pool,
            pass.work_lock,
            pass.capacity,
            pass.updating,
            pass.snapshots,
        )
        .await
    }

    async fn get_updates_in_progress(
        &self,
        txn: &mut PgConnection,
    ) -> CarbideResult<HashSet<HostMachineId>>;

    /// Start at most the available number of host updates. Fence every
    /// admission transaction with `work_lock` before protected writes so an
    /// iteration replaced by another worker cannot consume that worker's budget.
    /// Nominal lease expiry without takeover does not reject the transaction.
    async fn start_updates(
        &self,
        pool: &sqlx::Pool<sqlx::Postgres>,
        work_lock: &WorkLock,
        available_updates: i32,
        updating_host_machines: &HashSet<HostMachineId>,
        snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
    ) -> CarbideResult<HashSet<HostMachineId>>;

    /// Clear completed update markers and return progress events for the
    /// manager to emit only after the cleanup transaction commits.
    async fn clear_completed_updates(
        &self,
        txn: &mut PgConnection,
    ) -> CarbideResult<Vec<FirmwareUpdateProgress>>;

    async fn update_metrics(
        &self,
        pool: &sqlx::Pool<sqlx::Postgres>,
        snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
    ) -> CarbideResult<()>;
}
