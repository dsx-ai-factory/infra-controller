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
pub(crate) use nic_firmware::NicFirmwareWakeup;
use sqlx::{PgConnection, PgPool};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use self::dpu_nic_firmware::DpuNicFirmwareUpdate;
use self::metrics::MachineUpdateManagerMetrics;
use crate::cfg::file::{CarbideConfig, MaxConcurrentUpdates};
use crate::{CarbideError, CarbideResult};

/// The MachineUpdateManager periodically runs [modules](machine_update_module::MachineUpdateModule) to initiate upgrades of machine components.
/// On each iteration the MachineUpdateManager will:
/// 1. collect the number of outstanding updates from all modules.
/// 2. if there are less than the max allowed updates each module will be told to start updates until
///    the number of updates reaches the maximum allowed.
///
/// Config from [CarbideConfig]:
/// * `max_concurrent_machine_updates` the maximum number of updates allowed across all modules
/// * `machine_update_run_interval` how often the manager calls the modules to start updates
pub(crate) struct MachineUpdateManager {
    instrumentation: carbide_instrument::Instrumentation,
    database_connection: PgPool,
    max_concurrent_machine_updates: MaxConcurrentUpdates,
    run_interval: Duration,
    firmware_wakeup: Arc<tokio::sync::Notify>,
    firmware_state_emitter: Option<Arc<nic_firmware::StateEmitter>>,
    update_modules: Vec<Box<dyn MachineUpdateModule>>,
    metrics: Option<MachineUpdateManagerMetrics>,
    host_health: HostHealthConfig,
    work_lock_manager_handle: WorkLockManagerHandle,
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
            firmware_wakeup: Default::default(),
            firmware_state_emitter: None,
            update_modules: modules,
            metrics: None,
            host_health: config.host_health,
            work_lock_manager_handle,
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
        update_modules.push(Box::new(nic_firmware::NicFirmwareUpdate {
            firmware: config.firmware_global.clone(),
            legacy_pairs: if config.is_ewethers_enabled() && config.is_svpc_enabled() {
                config
                    .supernic_firmware_profiles
                    .iter()
                    .flat_map(|(part, profiles)| {
                        profiles.keys().map(|psid| (part.clone(), psid.clone()))
                    })
                    .collect()
            } else {
                Vec::new()
            },
        }));

        MachineUpdateManager {
            instrumentation,
            database_connection,
            max_concurrent_machine_updates: config.max_concurrent_machine_updates(),
            run_interval: Duration::from_secs(config.machine_update_run_interval_secs()),
            firmware_wakeup: Default::default(),
            firmware_state_emitter: None,
            update_modules,
            metrics: Some(machine_update_metrics),
            host_health: config.host_health,
            work_lock_manager_handle,
        }
    }

    /// Share the notification used by committed Scout and controller updates.
    pub(crate) fn with_firmware_notifications(
        mut self,
        notify: Arc<tokio::sync::Notify>,
        emitter: Arc<nic_firmware::StateEmitter>,
    ) -> Self {
        self.firmware_state_emitter = Some(emitter);
        self.firmware_wakeup = notify;
        self
    }

    #[cfg(test)]
    pub(crate) fn run_interval(&self) -> Duration {
        self.run_interval
    }

    /// Start the MachineUpdateManager and return a [sending channel](tokio::sync::oneshot::Sender) that will stop the MachineUpdateManager when dropped.
    pub(crate) fn start(
        self,
        join_set: &mut JoinSet<()>,
        cancel_token: CancellationToken,
    ) -> io::Result<()> {
        if !self.update_modules.is_empty() {
            join_set
                .build_task()
                .name("machine_update_manager")
                .spawn(async move { self.run(cancel_token).await })?;
        } else {
            tracing::info!("No modules configured.  Machine updates disabled");
        }
        Ok(())
    }

    async fn run(&self, cancel_token: CancellationToken) {
        let timer = PeriodicTimer::new(self.run_interval);
        loop {
            let tick = timer.tick();
            let result = self.reconcile_updates(&cancel_token, None).await;
            self.instrumentation.emit(ManagedLoopIteration::from_result(
                LoopManager::MachineUpdateManager,
                &result,
            ));

            // Yield NIC wake work at the periodic deadline. Once a commit starts, finish it and emit its state change.
            let deadline = tokio::time::Instant::now() + tick.remaining();
            let sleep = tokio::time::sleep_until(deadline);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        tracing::info!("Machine update manager stop was requested");
                        return;
                    }
                    _ = &mut sleep => break,
                    _ = self.firmware_wakeup.notified() => {
                        let result = self.reconcile_updates(&cancel_token, Some(deadline)).await;
                        if let Err(error) = result {
                            tracing::warn!(%error, "NIC preparation wake failed; the periodic pass will retry");
                        }
                    }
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

    #[cfg(test)]
    pub(crate) async fn run_single_iteration(&self) -> CarbideResult<()> {
        self.reconcile_updates(&CancellationToken::new(), None)
            .await
    }

    async fn reconcile_updates(
        &self,
        shutdown: &CancellationToken,
        wake_deadline: Option<tokio::time::Instant>,
    ) -> CarbideResult<()> {
        let wake = wake_deadline.map(|deadline| (shutdown, deadline));
        let mut started_hosts = HashSet::new();
        // A wake can mean a slot was released with no discovery waiting. Skip
        // even the manager lease and its renewal task in that case.
        let pending_ids = if wake.is_some() {
            let Some(ids) = before_wake_deadline(
                wake,
                db::nic_firmware::preparation::pending_hosts(&self.database_connection),
            )
            .await
            .transpose()?
            else {
                return Ok(());
            };
            if ids.is_empty() {
                return Ok(());
            }
            Some(ids)
        } else {
            None
        };

        // The lock manager processes acquire and release in FIFO order. Receive
        // the guard even if the wake expires, so its release is queued before
        // the next periodic pass asks for the same lock.
        let lease = self
            .work_lock_manager_handle
            .try_acquire_lock(Self::ITERATION_WORK_KEY.into())
            .await;
        if wake_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
            || shutdown.is_cancelled()
        {
            return Ok(());
        }
        let work_lock = match lease {
            Ok(lock) => lock,
            Err(e @ AcquireLockError::WorkAlreadyLocked(_)) => {
                if wake.is_some() {
                    tracing::debug!(error = %e, "another machine update manager owns the firmware wake");
                } else {
                    tracing::warn!(error = %e, "another machine update manager owns the periodic pass");
                }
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

        if wake.is_none() {
            let mut txn = update_transaction(&self.database_connection, &work_lock).await?;
            let mut completion_events = Vec::new();
            for module in &self.update_modules {
                completion_events.extend(module.clear_completed_updates(&mut txn).await?);
            }
            txn.commit().await?;
            for event in completion_events {
                self.instrumentation.emit(event);
            }
        }

        let read = async {
            let mut txn = self.database_connection.txn_begin().await?;
            let mut updating = HashSet::<HostMachineId>::new();
            let mut modules = Vec::with_capacity(self.update_modules.len());
            for module in &self.update_modules {
                let active = module.get_updates_in_progress(&mut txn).await?;
                modules.push((module, !active.is_empty()));
                updating.extend(active);
            }
            // An absolute budget needs only the candidates. A percentage budget
            // still uses the ordinary health calculation across the complete fleet.
            let snapshots = match pending_ids.as_deref() {
                Some(ids) if !self.max_concurrent_machine_updates.needs_fleet_health() => {
                    db::managed_host::load_by_machine_ids(
                        &mut *txn,
                        ids,
                        LoadSnapshotOptions {
                            include_history: false,
                            include_instance_data: false,
                            host_health_config: self.host_health,
                        },
                    )
                    .await?
                }
                _ => self.get_all_snapshots(&mut txn).await?,
            };
            txn.commit().await?;
            Ok::<_, CarbideError>((updating, snapshots, modules))
        };
        let Some((mut current_updating_machines, snapshots, modules)) =
            before_wake_deadline(wake, read).await.transpose()?
        else {
            return Ok(());
        };
        let (all_count, unhealthy_count) =
            db::machine::count_healthy_unhealthy_host_machines(&snapshots);
        let max_concurrent_updates = self
            .max_concurrent_machine_updates
            .max_concurrent_updates(unhealthy_count, all_count)
            .unwrap_or(MachineUpdateManager::DEFAULT_MAX_CONCURRENT_MACHINE_UPDATES)
            .max(0);
        for (update_module, has_active_updates) in modules {
            tracing::debug!(
                current_updating_machines = ?current_updating_machines,
                "Machine updates in progress",
            );
            let available_updates = max_concurrent_updates - current_updating_machines.len() as i32;

            let updates_started = update_module
                .run_update_pass(machine_update_module::UpdatePass {
                    pool: &self.database_connection,
                    work_lock: &work_lock,
                    capacity: available_updates,
                    updating: &current_updating_machines,
                    has_active_updates,
                    snapshots: &snapshots,
                    shutdown,
                    wake,
                    instrumentation: &self.instrumentation,
                    emitter: self.firmware_state_emitter.as_deref(),
                })
                .await?;
            tracing::debug!(
                updates_started = ?updates_started,
                "Machine updates started",
            );

            // A reprovision request and NIC work on the same host share one slot.
            started_hosts.extend(updates_started.iter().copied());
            current_updating_machines.extend(updates_started);
        }
        // These gauges describe completed periodic passes across every module.
        if wake.is_some() {
            return Ok(());
        }
        let current_updating_count = current_updating_machines.len();

        // Publish the gauges only after every module has completed its periodic refresh.
        let mut txn = self.database_connection.txn_begin().await?;
        let snapshots = self.get_all_snapshots(&mut txn).await?;
        txn.commit().await?;
        for update_module in &self.update_modules {
            update_module
                .update_metrics(&self.database_connection, &snapshots)
                .await?;
        }

        if let Some(metrics) = self.metrics.as_ref() {
            metrics
                .machine_updates_started
                .store(started_hosts.len() as u64, Ordering::Relaxed);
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

/// A NIC wake may abandon read-only setup and uncommitted transactions. A
/// candidate that has begun committing must finish and notify its observers.
async fn before_wake_deadline<T>(
    wake: Option<(&CancellationToken, tokio::time::Instant)>,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    match wake {
        None => Some(work.await),
        Some((cancel, deadline)) => tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            _ = tokio::time::sleep_until(deadline) => None,
            result = work => Some(result),
        },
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
