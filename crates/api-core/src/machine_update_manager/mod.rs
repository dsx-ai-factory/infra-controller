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
use db::TransactionVending as _;
pub(crate) mod dpu_nic_firmware;
pub(crate) mod dpu_nic_firmware_metrics;
mod host_firmware;
pub(crate) mod machine_update_module;
pub(crate) mod metrics;
mod nic_firmware;

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use carbide_machine_controller::config::FirmwareGlobal;
use carbide_machine_controller::dpf::DpfOperations;
use carbide_utils::managed_loop::{LoopManager, ManagedLoopIteration};
use carbide_utils::periodic_timer::PeriodicTimer;
use carbide_uuid::machine::HostMachineId;
use db::Transaction;
use db::work_lock_manager::{AcquireLockError, WorkLock, WorkLockManagerHandle};
use host_firmware::HostFirmwareUpdate;
use machine_update_module::MachineUpdateModule;
use model::dpu_machine_update::DpuMachineUpdate;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{HostHealthConfig, LoadSnapshotOptions, ManagedHostStateSnapshot};
use model::machine_update_module::HOST_UPDATE_HEALTH_REPORT_SOURCE;
use sqlx::{PgConnection, PgPool};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use self::dpu_nic_firmware::DpuNicFirmwareUpdate;
use self::metrics::MachineUpdateManagerMetrics;
use crate::cfg::file::{CarbideConfig, MaxConcurrentUpdates};
use crate::{CarbideError, CarbideResult};

/// `MachineUpdateManager` periodically starts upgrades of machine components.
/// Each iteration counts outstanding updates and prepares idle NIC requests,
/// then runs the [modules](machine_update_module::MachineUpdateModule) followed
/// by NIC admission. Both use the shared automatic-update capacity limit.
///
/// Config from [CarbideConfig]:
/// * `max_concurrent_machine_updates` limits automatic updates across modules and NICs.
/// * `machine_update_run_interval` controls how often the manager runs these passes.
pub(crate) struct MachineUpdateManager {
    instrumentation: carbide_instrument::Instrumentation,
    database_connection: PgPool,
    max_concurrent_machine_updates: MaxConcurrentUpdates,
    run_interval: Duration,
    update_modules: Vec<Box<dyn MachineUpdateModule>>,
    config: Arc<CarbideConfig>,
    metrics: Option<MachineUpdateManagerMetrics>,
    host_health: HostHealthConfig,
    work_lock_manager_handle: WorkLockManagerHandle,
    firmware_artifact_cache: Option<carbide_firmware::FirmwareArtifactCache>,
    nic_firmware_warming: std::sync::Mutex<nic_firmware::Warming>,
    nic_firmware_warm_requests: Arc<tokio::sync::Semaphore>,
    nic_warm_cursor: std::sync::atomic::AtomicUsize,
}

impl MachineUpdateManager {
    const ITERATION_WORK_KEY: &'static str = "MachineUpdateManager::run_single_iteration";
    const DEFAULT_MAX_CONCURRENT_MACHINE_UPDATES: i32 = 0;

    /// create a MachineUpdateManager with provided modules, overriding the default.
    #[cfg(test)]
    pub(crate) fn new_with_modules(
        database_connection: sqlx::PgPool,
        config: Arc<CarbideConfig>,
        modules: Vec<Box<dyn MachineUpdateModule>>,
        work_lock_manager_handle: WorkLockManagerHandle,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        MachineUpdateManager {
            instrumentation,
            database_connection,
            max_concurrent_machine_updates: config.max_concurrent_machine_updates(),
            run_interval: Duration::from_secs(config.machine_update_run_interval_secs()),
            update_modules: modules,
            metrics: None,
            host_health: config.host_health,
            work_lock_manager_handle,
            firmware_artifact_cache: None,
            nic_firmware_warming: Default::default(),
            nic_firmware_warm_requests: Arc::new(tokio::sync::Semaphore::new(2)),
            nic_warm_cursor: std::sync::atomic::AtomicUsize::new(0),
            config,
        }
    }

    /// Create a MachineUpdateManager with the default modules.
    pub(crate) fn new(
        database_connection: sqlx::PgPool,
        config: Arc<CarbideConfig>,
        meter: opentelemetry::metrics::Meter,
        work_lock_manager_handle: WorkLockManagerHandle,
        dpf: Option<Arc<dyn DpfOperations>>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        let mut update_modules = vec![];

        if let Some(dpu_nic_firmware) =
            DpuNicFirmwareUpdate::new(config.clone(), meter.clone(), dpf, instrumentation.clone())
        {
            update_modules.push(Box::new(dpu_nic_firmware) as Box<dyn MachineUpdateModule>);
        }

        let mut machine_update_metrics = MachineUpdateManagerMetrics::new();
        machine_update_metrics.register_callbacks(&meter);

        if let Some(host_firmware) = HostFirmwareUpdate::new(
            config.clone(),
            meter.clone(),
            config.get_firmware_config(),
            instrumentation.clone(),
        ) {
            update_modules.push(Box::new(host_firmware));
        }

        MachineUpdateManager {
            instrumentation,
            database_connection,
            max_concurrent_machine_updates: config.max_concurrent_machine_updates(),
            run_interval: Duration::from_secs(config.machine_update_run_interval_secs()),
            update_modules,
            metrics: Some(machine_update_metrics),
            host_health: config.host_health,
            work_lock_manager_handle,
            firmware_artifact_cache: None,
            nic_firmware_warming: Default::default(),
            nic_firmware_warm_requests: Arc::new(tokio::sync::Semaphore::new(2)),
            nic_warm_cursor: std::sync::atomic::AtomicUsize::new(0),
            config,
        }
    }

    /// Share the listener's cache and transfer pool for idle-update preparation.
    /// Two preparation permits bound cache workers independently of host slots.
    ///
    /// # Arguments
    /// * `cache` - Existing content cache used by authenticated Scout downloads.
    pub(crate) fn with_firmware_artifact_cache(
        mut self,
        cache: carbide_firmware::FirmwareArtifactCache,
    ) -> Self {
        self.firmware_artifact_cache = Some(cache);
        self
    }

    #[cfg(test)]
    pub(crate) fn run_interval(&self) -> Duration {
        self.run_interval
    }

    /// Spawn the update loop in the supplied task set. The cancellation token
    /// requests shutdown after the current pass finishes.
    pub(crate) fn start(
        self,
        join_set: &mut JoinSet<()>,
        cancel_token: CancellationToken,
    ) -> io::Result<()> {
        join_set
            .build_task()
            .name("machine_update_manager")
            .spawn(async move { self.run(cancel_token).await })?;
        Ok(())
    }

    async fn run(&self, cancel_token: CancellationToken) {
        let timer = PeriodicTimer::new(self.run_interval);
        loop {
            let tick = timer.tick();
            let result = self.run_single_iteration().await;
            self.instrumentation.emit(ManagedLoopIteration::from_result(
                LoopManager::MachineUpdateManager,
                &result,
            ));

            tokio::select! {
                _ = tick.sleep() => {},
                _ = cancel_token.cancelled() => {
                    tracing::info!("Machine update manager stop was requested");
                    self.shutdown_nic_warming().await;
                    return;
                }
            }
        }
    }

    async fn get_all_snapshots(
        &self,
        txn: &mut PgConnection,
    ) -> CarbideResult<HashMap<HostMachineId, ManagedHostStateSnapshot>> {
        let machine_ids = db::machine::find_machine_ids::<HostMachineId>(
            &mut *txn,
            MachineSearchConfig {
                include_predicted_host: true,
                ..Default::default()
            },
        )
        .await?;

        db::managed_host::load_by_machine_ids(
            txn,
            &machine_ids,
            LoadSnapshotOptions {
                include_history: false,
                include_instance_data: false,
                host_health_config: self.host_health,
            },
        )
        .await
        .map_err(Into::into)
    }

    pub(crate) async fn run_single_iteration(&self) -> CarbideResult<()> {
        let mut updates_started_count = 0;

        let work_lock = match self
            .work_lock_manager_handle
            .try_acquire_lock(Self::ITERATION_WORK_KEY.into())
            .await
        {
            Ok(lock) => lock,
            Err(e @ AcquireLockError::WorkAlreadyLocked(_)) => {
                tracing::warn!(
                    error = %e,
                    "MachineUpdateManager failed to acquire work lock: Another instance of carbide running?"
                );
                return Ok(());
            }
            Err(e) => {
                return Err(CarbideError::internal(format!(
                    "failed to acquire machine update work lock: {e}"
                )));
            }
        };

        tracing::trace!(
            lock = MachineUpdateManager::ITERATION_WORK_KEY,
            "Machine update manager acquired the lock",
        );

        let mut txn = update_transaction(&self.database_connection, &work_lock).await?;

        let mut completion_events = Vec::new();
        for update_module in self.update_modules.iter() {
            completion_events.extend(update_module.clear_completed_updates(&mut txn).await?);
        }
        txn.commit().await?;
        for event in completion_events {
            self.instrumentation.emit(event);
        }

        let mut txn = self.database_connection.txn_begin().await?;

        let mut current_updating_machines = HashSet::new();
        for update_module in self.update_modules.iter() {
            current_updating_machines
                .extend(update_module.get_updates_in_progress(&mut txn).await?);
        }
        // An existing NIC operation owns a slot even if new starts are disabled.
        current_updating_machines.extend(nic_firmware::in_progress(&mut txn).await?);

        let snapshots = self.get_all_snapshots(&mut txn).await?;

        txn.commit().await?;

        let (all_count, unhealthy_count) =
            db::machine::count_healthy_unhealthy_host_machines(&snapshots);
        let max_concurrent_updates = self
            .max_concurrent_machine_updates
            .max_concurrent_updates(unhealthy_count, all_count)
            .unwrap_or(MachineUpdateManager::DEFAULT_MAX_CONCURRENT_MACHINE_UPDATES); // XXX
        // Pending idle NIC work remains allocatable and reserves no slot. Save
        // it before DPU requests so unassigned maintenance can retain the host
        // through both updates without an intermediate return to Ready.
        let idle_candidates = if self.config.firmware_global.nic_firmware_updates_enabled {
            self.prepare_idle_nic_updates(&work_lock, &snapshots)
                .await?
        } else {
            self.clear_nic_warming();
            None
        };
        for update_module in self.update_modules.iter() {
            if (current_updating_machines.len() as i32) >= max_concurrent_updates {
                break;
            }
            tracing::debug!(
                current_updating_machines = ?current_updating_machines,
                "Machine updates in progress",
            );
            let available_updates = max_concurrent_updates - current_updating_machines.len() as i32;

            let updates_started = update_module
                .start_updates(
                    &self.database_connection,
                    &work_lock,
                    available_updates,
                    &current_updating_machines,
                    &snapshots,
                )
                .await?;
            tracing::debug!(
                updates_started = ?updates_started,
                "Machine updates started",
            );

            updates_started_count += updates_started.len();

            current_updating_machines = current_updating_machines
                .union(&updates_started)
                .copied()
                .collect();
        }
        // Existing idle windows must finish even if their shared limit is now
        // zero. The locked capacity check still refuses every new reservation.
        // A shared catalog timeout defers NIC work only. Existing modules above
        // and the metrics refresh below still run during that contention.
        if let Some(idle_candidates) = idle_candidates {
            updates_started_count += self
                .start_nic_updates(
                    &work_lock,
                    max_concurrent_updates,
                    &mut current_updating_machines,
                    &snapshots,
                    idle_candidates,
                )
                .await?;
        }
        let current_updating_count = current_updating_machines.len();

        //refresh snapshots for metrics
        let mut txn = self.database_connection.txn_begin().await?;
        let snapshots = self.get_all_snapshots(&mut txn).await?;
        txn.commit().await?;

        for update_module in self.update_modules.iter() {
            update_module
                .update_metrics(&self.database_connection, &snapshots)
                .await?;
        }

        if let Some(metrics) = self.metrics.as_ref() {
            metrics
                .machine_updates_started
                .store(updates_started_count as u64, Ordering::Relaxed);
            metrics
                .machines_in_maintenance
                .store(current_updating_count as u64, Ordering::Relaxed);
            metrics
                .concurrent_machine_updates_available
                .store(max_concurrent_updates as u64, Ordering::Relaxed);
        }

        self.instrumentation.emit(metrics::CompletedPass);
        Ok(())
    }

    /// Removes all markers from a Host that are used to indicate that updates are applied
    /// This includes
    /// - A Health Override
    pub(crate) async fn remove_machine_update_markers(
        txn: &mut PgConnection,
        machine_update: &DpuMachineUpdate,
    ) -> CarbideResult<()> {
        db::machine::remove_health_report(
            txn,
            &machine_update.host_machine_id,
            health_report::HealthReportApplyMode::Merge,
            HOST_UPDATE_HEALTH_REPORT_SOURCE,
        )
        .await?;

        Ok(())
    }
}

/// Begin a protected update transaction with a five-second per-statement
/// limit, preserving a shorter operator limit. The cap and ownership fence
/// remain until commit or rollback; connection acquisition and total transaction
/// duration are not bounded here. A worker replaced by a takeover is rejected;
/// nominal lease expiry without takeover still permits the transaction.
/// Keep filesystem and network work outside this transaction.
async fn update_transaction(
    pool: &PgPool,
    work_lock: &WorkLock,
) -> CarbideResult<Transaction<'static>> {
    let mut txn = pool.txn_begin().await?;
    // `current_setting` includes units such as `5s`; parse the interval to
    // recover milliseconds without scanning `pg_settings` for the cap.
    sqlx::query(
        "SELECT set_config('statement_timeout', \
            LEAST(NULLIF((EXTRACT(EPOCH FROM pg_catalog.current_setting('statement_timeout')::interval) \
                * 1000)::bigint, 0), $1::text::bigint)::text, true)",
    )
    .bind(Duration::from_secs(5).as_millis().to_string())
    .execute(txn.as_pgconn())
    .await
    .map_err(|error| db::DatabaseError::query("set machine update statement timeout", error))?;
    work_lock.fence_transaction(&mut txn).await?;
    Ok(txn)
}

/// Whether `host_disable_autoupdate` lists the host. The list holds host IDs.
pub(crate) fn host_on_disable_list(
    firmware_global: &FirmwareGlobal,
    host_id: &HostMachineId,
) -> bool {
    let disabled_hosts = &firmware_global.host_disable_autoupdate;
    !disabled_hosts.is_empty() && disabled_hosts.contains(&host_id.to_string())
}
