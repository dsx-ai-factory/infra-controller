// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use carbide_machine_controller::config::firmware_global::NicFirmwarePlatform;
use model::hardware_info::HardwareInfo;
use model::machine::nic_firmware::NicFirmwareExecutionOptions;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::{
    InitialNicFirmwareStage, NicFirmwarePreparation, NicFirmwarePreparationTarget,
};
use model::power_manager::PowerState;
use model::test_support::ManagedHostConfig;

use super::*;
use crate::cfg::file::CarbideConfig;
use crate::machine_update_manager::MachineUpdateManager;
use crate::machine_update_manager::machine_update_module::MachineUpdateModule;
use crate::machine_update_manager::metrics::FirmwareUpdateProgress;
use crate::test_support::fixture_config::FixtureDefault as _;
use crate::tests::common::postgres::{pending_at, wait_for_blocked_query};

/// Enable qualified Direct NIC updates without selecting firmware or running a legacy producer.
///
/// # Arguments
/// * `pool` - Isolated database for the fixture and public Scout handlers.
pub(super) async fn idle_environment(pool: sqlx::PgPool) -> TestEnv {
    create_test_env_with_overrides(pool, TestEnvOverrides::with_config(idle_config())).await
}

/// Use the same NIC qualification and slot limit when exercising other site policies.
pub(in crate::tests) fn idle_config() -> CarbideConfig {
    let target = fixtures::target();
    let firmware = &target.resolution.entry.firmware;
    let dmi = HardwareInfo::from(&ManagedHostConfig::default())
        .dmi_data
        .unwrap();
    let mut config = get_config();
    config.ewethers_config = None;
    config.firmware_global.autoupdate = false;
    config
        .dpu_config
        .dpu_nic_firmware_reprovision_update_enabled = false;
    config
        .machine_updater
        .max_concurrent_machine_updates_absolute = Some(1);
    config
        .machine_updater
        .max_concurrent_machine_updates_percent = None;
    config.firmware_global.nic_firmware_updates_enabled = true;
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::Direct;
    config.firmware_global.nic_firmware_platforms = vec![NicFirmwarePlatform {
        sys_vendor: dmi.sys_vendor,
        product_name: dmi.product_name,
        part_number: firmware.part_number.clone(),
        psid: firmware.psid.clone(),
        options: NicFirmwareExecutionOptions {
            verify_version: true,
            verify_image: false,
            activation: NicFirmwareActivation::CardReset {
                reset_level: 3,
                post_reset_verify_timeout_seconds: None,
                post_reset_verify_retry_interval_seconds: None,
            },
        },
    }];
    config
}

/// Finish normal ingestion before the caller installs a NIC selection.
///
/// # Arguments
/// * `env` - Idle-update fixture with no selected NIC firmware yet.
pub(in crate::tests) async fn create_ready_host(env: &TestEnv) -> TestManagedHost {
    super::initial_preparation::create_ready_host_with_initial_nic_checks(env).await
}

/// Seed only the manager-owned pending record; the public Scout RPCs gather its evidence.
///
/// # Arguments
/// * `env` - Fixture sharing the persisted pending record with Scout handlers.
/// * `id` - Ready host whose current inventory must be refreshed.
async fn request_inventory(env: &TestEnv, id: HostMachineId) -> NicFirmwarePreparation {
    let mut txn = env.db_txn().await;
    // The manager changes the Ready revision whenever it replaces preparation.
    db::machine::update_state(&mut txn, &id, &ManagedHostState::Ready)
        .await
        .unwrap();
    let preparation = NicFirmwarePreparation {
        requested_at: sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(txn.as_mut())
            .await
            .unwrap(),
        retry_inventory_after: None,
        preflight_inventory_received_at: None,
        diagnostic: None,
        targets: Vec::new(),
        observed_dispatch: None,
    };
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Pending {
            preparation: preparation.clone(),
            scout: None,
        });
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    preparation
}

/// Persist the manager's selected card after a real inventory publication.
///
/// # Arguments
/// * `env` - Fixture owning the published whole-host inventory.
/// * `id` - Ready host with a pending inventory request.
/// * `target` - Selected card whose next read must report lockdown status.
async fn request_lockdown(env: &TestEnv, id: HostMachineId, target: &NicFirmwareTarget) {
    let mut txn = env.db_txn().await;
    db::machine::update_state(&mut txn, &id, &ManagedHostState::Ready)
        .await
        .unwrap();
    let host = db::machine::find_one(&mut txn, &id, Default::default())
        .await
        .unwrap()
        .unwrap();
    let inventory = host.status.mlx_device_observation.as_ref().unwrap();
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut baseline.idle_update
        else {
            panic!("pending fixture exists");
        };
        preparation.preflight_inventory_received_at = inventory.received_at;
        preparation.observed_dispatch = host.status.hardware_dispatch.as_ref().map(|d| d.token);
        preparation.targets = vec![NicFirmwarePreparationTarget {
            selector: target.selector.clone(),
            pci_name: target.pci_name.clone(),
            resolution: target.resolution.clone(),
            lockdown: None,
        }];
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
}

/// Observe the existing module hooks without introducing another hardware
/// producer. The contention test proves manager dispatch and metrics progress.
#[derive(Clone, Default)]
struct IndependentUpdateModule {
    starts: Arc<AtomicUsize>,
    metrics: Arc<AtomicUsize>,
}

impl std::fmt::Display for IndependentUpdateModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("independent-update-test")
    }
}

#[async_trait]
impl MachineUpdateModule for IndependentUpdateModule {
    async fn get_updates_in_progress(
        &self,
        _txn: &mut sqlx::PgConnection,
    ) -> crate::CarbideResult<HashSet<HostMachineId>> {
        Ok(HashSet::new())
    }

    async fn start_updates(
        &self,
        _pool: &sqlx::PgPool,
        _work_lock: &db::work_lock_manager::WorkLock,
        _available_updates: i32,
        _updating_hosts: &HashSet<HostMachineId>,
        _snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
    ) -> crate::CarbideResult<HashSet<HostMachineId>> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(HashSet::new())
    }

    async fn clear_completed_updates(
        &self,
        _txn: &mut sqlx::PgConnection,
    ) -> crate::CarbideResult<Vec<FirmwareUpdateProgress>> {
        Ok(Vec::new())
    }

    async fn update_metrics(
        &self,
        _pool: &sqlx::PgPool,
        _snapshots: &HashMap<HostMachineId, ManagedHostStateSnapshot>,
    ) -> crate::CarbideResult<()> {
        self.metrics.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Pending lookup and catalog waits defer NIC work, preserve request state, and
/// let other module hooks run. The next pass retries normally.
#[crate::sqlx_test]
async fn idle_preflight_bounds_catalog_wait_and_retries_enrollment(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    // Two pending hosts distinguish one shared timeout from waiting once per host.
    let hosts = [create_ready_host(&env).await, create_ready_host(&env).await];
    for host in &hosts {
        host.network_configured(&env).await;
    }
    let target = fixtures::target();
    let mut txn = env.db_txn().await;
    db::nic_firmware::create(
        &mut txn,
        &target.resolution.profile_id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![target.resolution.entry.clone()],
        },
    )
    .await
    .unwrap();
    db::nic_firmware::set_site_selection(
        &mut txn,
        &model::nic_firmware::NicFirmwareHardware {
            part_number: target.resolution.entry.firmware.part_number.clone(),
            psid: target.resolution.entry.firmware.psid.clone(),
        },
        &target.resolution.profile_id,
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let mut reported = device(&target);
    reported.fw_version_current = "1.0.0".into();
    reported.fw_version_running = Some("1.0.0".into());
    let mut reports = Vec::new();
    for host in &hosts {
        let id = *host.id;
        // Include the attached DPU so normal whole-host qualification applies.
        let dpu = pb::MlxDeviceInfo {
            pci_name: "0000:fe:00.0".into(),
            base_mac: machine(&env, id)
                .await
                .status
                .interfaces
                .iter()
                .find(|interface| interface.attached_dpu_machine_id.is_some())
                .unwrap()
                .mac_address
                .to_string(),
            base_guid: None,
            device_type: "BlueField".into(),
            ..reported.clone()
        };
        reports.push(vec![reported.clone(), dpu]);
        inventory(&env, id, reports.last().unwrap().clone()).await;
        assert!(saved_baseline(&env, id).await.idle_update.is_none());
    }

    // A separate pool removes fixture-level timers. Only the new candidate read
    // can bound the actual catalog lock wait, not an inherited session timeout.
    let manager_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("SELECT set_config('statement_timeout', '0', false), set_config('lock_timeout', '0', false)")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(env.pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let independent = IndependentUpdateModule::default();
    let manager = MachineUpdateManager::new_with_modules(
        manager_pool.clone(),
        env.config.clone(),
        vec![Box::new(independent.clone())],
        env.api.work_lock_manager_handle.clone(),
        env.api.instrumentation.clone(),
    );
    // Let the manager acquire its snapshot's machines read lock, then queue a
    // table writer behind it. That writer wins before the later pending lookup;
    // locking machines at pass entry would only test the earlier snapshot reads.
    let mut snapshot_blocker = env.db_txn().await;
    sqlx::query("LOCK TABLE machine_interfaces IN ACCESS EXCLUSIVE MODE")
        .execute(snapshot_blocker.as_mut())
        .await
        .unwrap();
    let snapshot_blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(snapshot_blocker.as_mut())
        .await
        .unwrap();
    let mut pending_blocker = env.db_txn().await;
    let pending_blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(pending_blocker.as_mut())
        .await
        .unwrap();
    let pass = manager.run_single_iteration();
    tokio::pin!(pass);
    let manager_pid = pending_at(
        pass.as_mut(),
        &env.pool,
        snapshot_blocker_pid,
        "SELECT m.* FROM (",
    )
    .await;
    {
        let table_lock = sqlx::query("LOCK TABLE machines IN ACCESS EXCLUSIVE MODE")
            .execute(pending_blocker.as_mut());
        tokio::pin!(table_lock);
        pending_at(
            table_lock.as_mut(),
            &env.pool,
            manager_pid,
            "LOCK TABLE machines",
        )
        .await;
        snapshot_blocker.commit().await.unwrap();
        tokio::select! {
            result = table_lock.as_mut() => { result.unwrap(); }
            result = pass.as_mut() => panic!("manager completed before pending lookup: {result:?}"),
        }
    }
    pending_at(
        pass.as_mut(),
        &env.pool,
        pending_blocker_pid,
        "nic_firmware_baseline->'idle_update'->>'state' = 'pending'",
    )
    .await;
    assert_eq!(independent.starts.load(Ordering::SeqCst), 1);
    // Advance only the manager's client clock while PostgreSQL is still
    // blocked. Poll once before unlocking: without the client deadline the
    // read would succeed on unlock and both hosts would be enrolled.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    assert!(futures::poll!(pass.as_mut()).is_pending());
    pending_blocker.commit().await.unwrap();
    pass.await.unwrap();
    assert_eq!(independent.starts.load(Ordering::SeqCst), 1);
    assert_eq!(independent.metrics.load(Ordering::SeqCst), 1);
    for host in &hosts {
        assert!(saved_baseline(&env, *host.id).await.idle_update.is_none());
    }

    for (case, saved_request) in [
        // The bounded read-only prefilter must supply its own deadline.
        ("new requests without an inherited timeout", false),
        // Saved requests bypass that prefilter and take a nonblocking catalog lock.
        ("saved requests behind catalog DDL", true),
    ] {
        let mut before = Vec::new();
        for (host, report) in hosts.iter().zip(&reports) {
            if saved_request {
                // Either candidate would save a new inventory watermark if visited.
                inventory(&env, *host.id, report.clone()).await;
            }
            let baseline = saved_baseline(&env, *host.id).await;
            assert_eq!(baseline.idle_update.is_some(), saved_request, "{case}");
            before.push((baseline, machine(&env, *host.id).await.current_version()));
        }
        let mut blocker = env.db_txn().await;
        sqlx::query("LOCK TABLE nic_firmware_profiles IN ACCESS EXCLUSIVE MODE")
            .execute(blocker.as_mut())
            .await
            .unwrap();
        let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(blocker.as_mut())
            .await
            .unwrap();
        let starts = independent.starts.load(Ordering::SeqCst);
        let metrics = independent.metrics.load(Ordering::SeqCst);
        let pass = manager.run_single_iteration();
        tokio::pin!(pass);
        if saved_request {
            tokio::select! {
                result = pass.as_mut() => result.unwrap(),
                _ = wait_for_blocked_query(&env.pool, blocker_pid, "nic_firmware_profiles") => {
                    panic!("{case}: idle preparation queued behind catalog DDL");
                }
            }
            blocker.commit().await.unwrap();
        } else {
            pending_at(
                pass.as_mut(),
                &env.pool,
                blocker_pid,
                "nic_firmware_profiles",
            )
            .await;
            // Allocation must be able to lock either host during the prefilter's catalog wait.
            for host in &hosts {
                assert!(
                    db::machine::try_lock_by_id_for_update(blocker.as_mut(), &host.id.into())
                        .await
                        .unwrap(),
                    "{case}"
                );
            }
            // Only Tokio time advances while the SQL is blocked; a server-side
            // statement timer cannot prove the per-candidate client deadline.
            // Unlock after the expired future is polled, so an erroneous retry
            // on the second host would persist its preparation in this pass.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(6)).await;
            tokio::time::resume();
            assert!(futures::poll!(pass.as_mut()).is_pending());
            blocker.commit().await.unwrap();
            pass.await.unwrap();
        }
        assert_eq!(
            independent.starts.load(Ordering::SeqCst),
            starts + 1,
            "{case}"
        );
        assert_eq!(
            independent.metrics.load(Ordering::SeqCst),
            metrics + 1,
            "{case}"
        );
        for (host, (baseline, version)) in hosts.iter().zip(&before) {
            assert_eq!(&saved_baseline(&env, *host.id).await, baseline, "{case}");
            assert_eq!(
                machine(&env, *host.id).await.current_version(),
                *version,
                "{case}"
            );
        }

        manager.run_single_iteration().await.unwrap();
        for (host, (baseline, version)) in hosts.iter().zip(&before) {
            let id = *host.id;
            let after = saved_baseline(&env, id).await;
            let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &after.idle_update
            else {
                panic!("{case}: retry must persist pending preparation");
            };
            assert_eq!(
                preparation.targets.len(),
                usize::from(saved_request),
                "{case}"
            );
            assert_eq!(after.cards, baseline.cards, "{case}");
            let enrolled = machine(&env, id).await;
            assert_eq!(enrolled.current_state(), &ManagedHostState::Ready, "{case}");
            assert_ne!(enrolled.current_version(), *version, "{case}");
            if !saved_request {
                assert!(matches!(
                    action(&env, id).await,
                    fac::Action::MlxDeviceInfoReport(_)
                ));
            }
        }
    }

    // A prepared lifecycle candidate must still reach reservation when the idle
    // candidate's catalog read gives up. Hold retention independently so reaching
    // it proves the initial path ran before the catalog blocker is released.
    let lifecycle_id = *hosts[0].id;
    let idle_id = *hosts[1].id;
    let mut installed = target.clone();
    installed.resolution.entry.firmware.version = "1.0.0".into();
    report_lockdown(&env, lifecycle_id, &installed, status(&installed, false)).await;
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) =
        saved_baseline(&env, lifecycle_id).await.idle_update
    else {
        panic!("fixture must have completed preflight");
    };
    assert!(
        preparation
            .targets
            .iter()
            .all(|target| target.lockdown.is_some())
    );
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, lifecycle_id, |baseline| {
        baseline.idle_update = None;
        baseline.initial_preparation =
            Some(model::machine::nic_firmware::initial::InitialNicFirmwareStage::Discovery);
    })
    .await
    .unwrap();
    db::machine::update_state(
        txn.as_mut(),
        &lifecycle_id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let idle_before = saved_baseline(&env, idle_id).await;
    // First keep the catalog locked through reservation, then release it between
    // preflight and reservation. Both passes must still reach the metrics hook.
    for keep_catalog_locked in [true, false] {
        let metrics = independent.metrics.load(Ordering::SeqCst);
        let mut catalog_blocker = env.db_txn().await;
        sqlx::query("LOCK TABLE nic_firmware_profiles IN ACCESS EXCLUSIVE MODE")
            .execute(catalog_blocker.as_mut())
            .await
            .unwrap();
        let catalog_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(catalog_blocker.as_mut())
            .await
            .unwrap();
        let mut retention_blocker = env.db_txn().await;
        db::nic_firmware_artifact::lock_retention(retention_blocker.as_mut())
            .await
            .unwrap();
        let retention_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(retention_blocker.as_mut())
            .await
            .unwrap();
        let pass = manager.run_single_iteration();
        tokio::pin!(pass);
        pending_at(
            pass.as_mut(),
            &env.pool,
            retention_pid,
            "SELECT pg_advisory_xact_lock(",
        )
        .await;
        if keep_catalog_locked {
            retention_blocker.commit().await.unwrap();
            tokio::select! {
                result = pass.as_mut() => result.unwrap(),
                _ = wait_for_blocked_query(&env.pool, catalog_pid, "nic_firmware_profiles") => {
                    panic!("reservation waited again on the shared catalog");
                }
            }
            catalog_blocker.commit().await.unwrap();
            assert!(matches!(
                machine(&env, lifecycle_id).await.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware { .. }
                }
            ));
        } else {
            catalog_blocker.commit().await.unwrap();
            retention_blocker.commit().await.unwrap();
            pass.await.unwrap();
            assert_eq!(operation(&env, lifecycle_id).await.targets.len(), 1);
        }
        assert_eq!(independent.metrics.load(Ordering::SeqCst), metrics + 1);
        assert_eq!(saved_baseline(&env, idle_id).await, idle_before);
    }
    manager_pool.close().await;
}

/// A SKU replacement arriving after preflight must not make the manager hold
/// the machine row while it waits for the catalog to become readable again.
#[crate::sqlx_test]
async fn idle_reservation_leaves_the_host_unlocked_during_sku_replacement(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let manager = super::idle_preparation::manager(&env);
    let (host, _) =
        super::idle_allocation::prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let pending = saved_baseline(&env, id).await;
    let mut retention = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(retention.as_mut())
        .await
        .unwrap();
    let retention_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(retention.as_mut())
        .await
        .unwrap();
    let pass = manager.run_single_iteration();
    tokio::pin!(pass);
    pending_at(
        pass.as_mut(),
        &env.pool,
        retention_pid,
        "SELECT pg_advisory_xact_lock(",
    )
    .await;

    // This is the table lock used by both old and current SKU replacements.
    // The ordinary end-of-pass metrics snapshot may wait behind it.
    let mut replacement = env.db_txn().await;
    sqlx::query("LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE")
        .execute(replacement.as_mut())
        .await
        .unwrap();
    let sku_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(replacement.as_mut())
        .await
        .unwrap();
    retention.commit().await.unwrap();
    // The enrichment JOIN can appear beyond pg_stat_activity's query-text
    // limit. This transaction holds only the SKU table, so its PID identifies
    // the first blocked statement irrespective of the snapshot's SQL length.
    pending_at(pass.as_mut(), &env.pool, sku_pid, "").await;
    assert!(
        db::machine::try_lock_by_id_for_update(replacement.as_mut(), &id.into())
            .await
            .unwrap()
    );
    replacement.commit().await.unwrap();
    pass.await.unwrap();
    assert_eq!(saved_baseline(&env, id).await, pending);
    manager.run_single_iteration().await.unwrap();
    assert_eq!(operation(&env, id).await.targets.len(), 1);
}

/// Read-only preflight stays Ready, preserves approvals, and cannot resurrect
/// the pending request after the real allocation transaction withdraws it.
#[crate::sqlx_test]
async fn idle_preflight_preserves_readiness_and_discards_reply_after_allocation(
    pool: sqlx::PgPool,
) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let target = fixtures::target();
    let approval = fixtures::verified_card("approved-card", "ConnectX");
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.cards = vec![approval.clone()];
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    request_inventory(&env, id).await;

    let error = env
        .api
        .forge_agent_control(Request::new(ForgeAgentControlRequest {
            machine_id: Some(id.into()),
            nic_firmware_site_cache_supported: false,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    inventory(&env, id, vec![device(&target)]).await;
    request_lockdown(&env, id, &target).await;
    // New inventory can arrive without a state transition. Even identical card
    // facts cannot make the prior collection's lockdown reply current.
    let stale = lockdown_action(&env, id).await;
    let pending = saved_baseline(&env, id).await;
    let version = machine(&env, id).await.current_version();
    let first = stored_inventory(&env.pool, id).await.unwrap();
    inventory(&env, id, vec![device(&target)]).await;
    let replacement = stored_inventory(&env.pool, id).await.unwrap();
    assert!(replacement.received_at.unwrap() > first.received_at.unwrap());
    assert_eq!(machine(&env, id).await.current_version(), version);
    publish(
        &env,
        id,
        lockdown_observation(&stale, &target, status(&target, false)),
    )
    .await;
    assert_eq!(saved_baseline(&env, id).await, pending);
    assert_eq!(machine(&env, id).await.current_version(), version);

    request_lockdown(&env, id, &target).await;
    let before = machine(&env, id).await;
    let request = report_lockdown(&env, id, &target, status(&target, false)).await;
    assert!(matches!(request.request, Some(LockdownRequest::Status(_))));
    let after = machine(&env, id).await;
    assert_eq!(after.current_state(), &ManagedHostState::Ready);
    assert_ne!(after.current_version(), before.current_version());
    let baseline = saved_baseline(&env, id).await;
    assert_eq!(baseline.cards, vec![approval]);
    assert!(baseline.initial_preparation.is_none());
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = baseline.idle_update else {
        panic!("status must remain pending until manager reservation");
    };
    assert_eq!(
        preparation.targets[0].lockdown,
        Some(NicFirmwareLockdownStatus::Unlocked)
    );

    // A new read is already in flight when allocation wins the host row.
    request_lockdown(&env, id, &target).await;
    let delayed = lockdown_action(&env, id).await;
    host.network_configured(&env).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    allocate_owner(&env, &host, segment).await;
    assert!(saved_baseline(&env, id).await.idle_update.is_none());
    let allocated = machine(&env, id).await;
    publish(
        &env,
        id,
        lockdown_observation(&delayed, &target, status(&target, false)),
    )
    .await;
    let after_reply = machine(&env, id).await;
    assert_eq!(after_reply.current_state(), allocated.current_state());
    assert_eq!(after_reply.current_version(), allocated.current_version());
    assert!(saved_baseline(&env, id).await.idle_update.is_none());
}

/// Restarting with updates disabled leaves both kinds of outstanding Ready
/// handout dormant, even when Scout replies to an eligible request.
#[crate::sqlx_test]
async fn idle_disabled_pending_rejects_late_scout_evidence(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let id = *create_ready_host(&env).await.id;
    let target = fixtures::target();
    inventory(&env, id, vec![device(&target)]).await;
    let original = stored_inventory(&env.pool, id).await.unwrap();
    request_inventory(&env, id).await;
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    let before = saved_baseline(&env, id).await;
    let version = machine(&env, id).await.current_version();
    let mut config = (*env.config).clone();
    config.firmware_global.nic_firmware_updates_enabled = false;
    // Reopening Core with the existing site credentials must work without a write.
    env.test_credential_manager
        .set_set_credentials_failure(true);
    let disabled = env.restart_with_config(config).await;
    // Operators can still see the saved request and why the restarted Core paused it.
    let pending_status = super::idle_lifecycle::update_status(&disabled, id).await;
    assert_eq!(
        pending_status.state(),
        rpc::forge::NicFirmwareUpdateState::Pending
    );
    assert_eq!(
        pending_status.diagnostic.as_deref(),
        Some("new NIC firmware updates are disabled")
    );
    assert_eq!(action(&disabled, id).await, fac::Action::noop());
    let response = disabled
        .api
        .publish_mlx_device_report(empty_inventory_report(id, Utc::now()))
        .await
        .unwrap_err();
    assert_eq!(response.code(), Code::InvalidArgument);
    assert_eq!(stored_inventory(&env.pool, id).await.unwrap(), original);
    assert_eq!(saved_baseline(&env, id).await, before);
    assert_eq!(machine(&env, id).await.current_version(), version);

    // Populated inventory still publishes normally. Obtain the next real
    // status handout from the enabled replica and deliver it to the disabled one.
    inventory(&disabled, id, vec![device(&target)]).await;
    let observed = stored_inventory(&env.pool, id).await.unwrap();
    assert!(observed.received_at.unwrap() > original.received_at.unwrap());
    request_lockdown(&env, id, &target).await;
    let request = lockdown_action(&env, id).await;
    let before = saved_baseline(&env, id).await;
    let version = machine(&env, id).await.current_version();
    publish(
        &disabled,
        id,
        lockdown_observation(&request, &target, status(&target, false)),
    )
    .await;
    assert_eq!(saved_baseline(&env, id).await, before);
    assert_eq!(stored_inventory(&env.pool, id).await.unwrap(), observed);
    let host = machine(&env, id).await;
    assert_eq!(host.current_version(), version);
    assert_eq!(host.current_state(), &ManagedHostState::Ready);
}

/// Pending Ready preparation can accept a fresh empty report after a Noop
/// poll. Live admin diagnostics remain separate from that stored evidence.
#[crate::sqlx_test]
async fn idle_preflight_accepts_fresh_empty_inventory_and_keeps_admin_reads_separate(
    pool: sqlx::PgPool,
) {
    let mut config = idle_config();
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::SiteCache;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let target = device(&fixtures::target());
    inventory(&env, id, vec![target.clone()]).await;
    let before = stored_inventory(&env.pool, id).await.unwrap();
    let pending = request_inventory(&env, id).await;
    // The public report RPC uses saved preparation and host eligibility. It
    // can accept a fresh complete inventory even when no action was offered.
    assert_eq!(action(&env, id).await, fac::Action::noop());
    assert!(matches!(
        saved_baseline(&env, id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { scout: Some(scout), .. }) if !scout.site_cache_supported
    ));

    let (sender, mut requests) = scout_connection(&env.api, id.into(), Some(id.into()))
        .await
        .unwrap();
    live_report(
        &env.api,
        id.into(),
        &sender,
        &mut requests,
        pb::MlxDeviceReport {
            timestamp: Some(Utc::now().into()),
            devices: vec![target],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        stored_inventory(&env.pool, id).await.as_ref(),
        Some(&before)
    );

    // Skipped admin retention drops its transaction and queues rollback. Wait
    // for that row lock before the next RPC uses the short Scout lock budget.
    let mut settled = env.db_txn().await;
    db::machine::lock_managed_host_state(&mut settled, &id)
        .await
        .unwrap();
    settled.rollback().await.unwrap();

    // The request timestamp is a strict boundary even when the report is empty.
    let error = env
        .api
        .publish_mlx_device_report(empty_inventory_report(id, pending.requested_at))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);

    assert!(
        error
            .message()
            .contains("collection after its inventory cutoff")
    );
    assert_eq!(
        stored_inventory(&env.pool, id).await.as_ref(),
        Some(&before)
    );

    // The rejected report also releases its row lock through asynchronous
    // rollback. This success check starts after cleanup, not against that lock.
    let mut settled = env.db_txn().await;
    db::machine::lock_managed_host_state(&mut settled, &id)
        .await
        .unwrap();
    settled.rollback().await.unwrap();
    // A SKU replacement takes this lock before marking its assigned hosts.
    // Empty publication has the host row first and must yield the snapshot.
    let mut replacing = env.db_txn().await;
    sqlx::query("LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE")
        .execute(replacing.as_mut())
        .await
        .unwrap();
    let collected = Utc::now();
    let busy = env
        .api
        .publish_mlx_device_report(empty_inventory_report(id, collected))
        .await
        .unwrap_err();
    assert_eq!(busy.code(), Code::Unavailable);
    db::machine::lock_managed_host_state(&mut replacing, &id)
        .await
        .unwrap();
    replacing.commit().await.unwrap();
    assert_eq!(
        stored_inventory(&env.pool, id).await.as_ref(),
        Some(&before)
    );
    inventory_at(&env, id, Vec::new(), collected).await;
    let observed = stored_inventory(&env.pool, id).await.unwrap();
    assert_eq!(observed.observed_at, collected);
    assert!(observed.devices.is_empty());
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
}

/// A delayed empty reply must not erase inventory after ordinary DPU work
/// takes priority. Populated Scout reports still publish independently.
#[crate::sqlx_test]
async fn idle_empty_inventory_yields_to_queued_dpu_reprovision(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let device = device(&fixtures::target());
    inventory(&env, id, vec![device.clone()]).await;
    let before = stored_inventory(&env.pool, id).await.unwrap();
    let preparation = request_inventory(&env, id).await;
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    let expected = saved_baseline(&env, id).await;
    let collected = Utc::now();
    assert!(collected > preparation.requested_at);

    // The automatic updater writes only the DPU. Its uncommitted request is
    // invisible to a snapshot taken under the host row lock alone.
    let mut writer = env.db_txn().await;
    assert!(
        db::dpu_machine_update::trigger_reprovisioning_for_managed_host(
            &mut writer,
            &[model::dpu_machine_update::DpuMachineUpdate {
                host_machine_id: id,
                dpu_machine_id: host.dpu().id,
                firmware_version: "11.10.1000".into(),
                dpf_managed: false,
            }],
        )
        .await
        .unwrap()
    );
    let publish_empty = || {
        env.api
            .publish_mlx_device_report(empty_inventory_report(id, collected))
    };
    let busy = tokio::time::timeout(Duration::from_secs(5), publish_empty())
        .await
        .expect("empty inventory must defer while the automatic DPU request is uncommitted");
    assert_eq!(busy.unwrap_err().code(), Code::InvalidArgument);

    // Wait for the rejected publication's rollback before retrying against
    // the committed DPU request and the Scout RPC's short host lock deadline.
    db::machine::lock_managed_host_state(&mut writer, &id)
        .await
        .unwrap();
    writer.commit().await.unwrap();
    assert_eq!(
        publish_empty().await.unwrap_err().code(),
        Code::InvalidArgument
    );
    assert_eq!(stored_inventory(&env.pool, id).await.unwrap(), before);
    assert_eq!(saved_baseline(&env, id).await, expected);

    let refreshed = inventory(&env, id, vec![device]).await;
    let retained = stored_inventory(&env.pool, id).await.unwrap();
    assert_eq!(retained.observed_at, refreshed);
    assert_eq!(retained.devices, before.devices);
}

/// An independent Ready power observation can take priority while Scout's
/// requested inventory is in flight, even before the new power state is visible.
#[crate::sqlx_test]
async fn idle_empty_inventory_yields_to_ready_power_observation(pool: sqlx::PgPool) {
    let mut config = idle_config();
    config.power_manager_options.enabled = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let manager = super::idle_preparation::manager(&env);
    let (host, approved) =
        super::idle_allocation::prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let before = stored_inventory(&env.pool, id).await.unwrap();
    let pending = request_inventory(&env, id).await;
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    let expected = saved_baseline(&env, id).await;
    let collected = Utc::now();
    assert!(collected > pending.requested_at);

    // Ready persists its BMC reading in a transaction independent of the host
    // row. The old On observation would allow this empty reply to replace inventory.
    let mut power = db::power_options::get_by_ids(&[id], &env.pool)
        .await
        .unwrap()
        .pop()
        .expect("Ready fixture has power options");
    assert_eq!(power.desired_power_state, PowerState::On);
    assert_eq!(power.last_fetched_power_state, PowerState::On);
    power.last_fetched_power_state = PowerState::Off;
    let mut writer = env.db_txn().await;
    db::power_options::persist(&power, &mut writer)
        .await
        .unwrap();
    // The manager also sees the committed On state. If it assesses this
    // newly reset request without the power lock it would change the saved
    // inventory diagnostic. Neither the evidence nor Ready revision may move.
    let revision = machine(&env, id).await.current_version();
    manager.run_single_iteration().await.unwrap();
    assert_eq!(saved_baseline(&env, id).await, expected);
    assert_eq!(machine(&env, id).await.current_version(), revision);
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        env.api
            .publish_mlx_device_report(empty_inventory_report(id, collected)),
    )
    .await
    .expect("empty inventory must defer while Ready persists an Off observation");
    assert_eq!(reply.unwrap_err().code(), Code::InvalidArgument);
    assert_eq!(stored_inventory(&env.pool, id).await.unwrap(), before);

    writer.commit().await.unwrap();
    assert_eq!(action(&env, id).await, fac::Action::noop());
    assert_eq!(saved_baseline(&env, id).await, expected);
    manager.run_single_iteration().await.unwrap();
    assert!(matches!(
        saved_baseline(&env, id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { preparation, .. })
            if preparation.diagnostic.as_deref() == Some("waiting for host power-on recovery")
    ));
    assert_eq!(machine(&env, id).await.current_version(), revision);

    // One transient Off observation can recover on the next poll without a
    // reboot. The same pending request can now accept a fresh empty collection.
    power.last_fetched_power_state = PowerState::On;
    let mut writer = env.db_txn().await;
    db::power_options::persist(&power, &mut writer)
        .await
        .unwrap();
    writer.commit().await.unwrap();
    let fresh = inventory(&env, id, vec![]).await;
    let observed = stored_inventory(&env.pool, id).await.unwrap();
    assert_eq!(observed.observed_at, fresh);
    assert!(observed.devices.is_empty());

    // The complete scan now rules out this site's configured NIC. Withdraw
    // the request once and keep the prior approval and the host's availability.
    manager.run_single_iteration().await.unwrap();
    assert_eq!(saved_baseline(&env, id).await, approved);
    let mut txn = env.db_txn().await;
    let ready = host.snapshot(&mut txn).await;
    assert!(ready.is_usable_as_instance(false).is_ok());
    txn.commit().await.unwrap();
    manager.run_single_iteration().await.unwrap();
    assert_eq!(saved_baseline(&env, id).await, approved);
    assert_eq!(
        machine(&env, id).await.current_version(),
        ready.host_snapshot.state.version
    );
}

/// The simulator service keeps its ordinary contact/Noop behavior. Another
/// machine's identity must not obtain this host's read-only preflight action.
#[crate::sqlx_test]
async fn idle_preflight_keeps_machineatron_contact_without_handout(pool: sqlx::PgPool) {
    use carbide_authn::middleware::Principal;
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    request_inventory(&env, id).await;
    // Only an authenticated physical Scout can establish or renew its sampled
    // contact and SiteCache support. A simulator still updates the generic heartbeat.
    assert!(matches!(
        action_with_site_cache_support(&env, id, true).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    sqlx::query("UPDATE machines SET last_scout_contact_time = NULL WHERE id = $1")
        .bind(id)
        .execute(&env.pool)
        .await
        .unwrap();
    let before = saved_baseline(&env, id).await;
    assert!(matches!(&before.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { scout: Some(scout), .. }) if scout.site_cache_supported
    ));
    let payload = ForgeAgentControlRequest {
        machine_id: Some(id.into()),
        nic_firmware_site_cache_supported: false,
    };
    let mut simulator = Request::new(payload.clone());
    simulator.extensions_mut().insert(AuthContext {
        principals: vec![Principal::SpiffeServiceIdentifier("machine-a-tron".into())],
        ..Default::default()
    });
    let reply = env
        .api
        .forge_agent_control(simulator)
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(reply.action, Some(fac::Action::Noop(_))));
    let contacted = machine(&env, id).await;
    assert!(contacted.status.last_scout_contact_time.is_some());
    assert_eq!(saved_baseline(&env, id).await, before);
    let other: MachineId = "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530"
        .parse()
        .unwrap();
    assert_ne!(other, id.into());
    let error = env
        .api
        .forge_agent_control(authenticated(payload, other))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    assert_eq!(
        machine(&env, id).await.status.last_scout_contact_time,
        contacted.status.last_scout_contact_time
    );
    assert_eq!(saved_baseline(&env, id).await, before);
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
}

/// Idle inventory can discover a SuperNIC without adding it to the interfaces
/// available for SPX allocation. Ordinary Scout startup still registers it.
#[crate::sqlx_test]
async fn idle_inventory_does_not_register_svpc_interfaces(pool: sqlx::PgPool) {
    let mut config = idle_config();
    config.ewethers_config = get_config().ewethers_config;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let id = *create_ready_host(&env).await.id;
    let mut preparation = request_inventory(&env, id).await;
    assert!(matches!(
        action(&env, id).await,
        fac::Action::IdleMlxDeviceInfoReport(_)
    ));

    // This host has no selected firmware. The description and MAC would still
    // make this card eligible for registration through ordinary S-VPC inventory.
    let supernic = pb::MlxDeviceInfo {
        device_description: "ConnectX-8 SuperNIC".into(),
        ..device(&fixtures::target())
    };
    env.api
        .publish_mlx_device_report(authenticated(
            pb::PublishMlxDeviceReportRequest {
                report: Some(pb::MlxDeviceReport {
                    machine_id: None,
                    timestamp: Some(Utc::now().into()),
                    devices: vec![supernic.clone()],
                    ..Default::default()
                }),
                is_partial: false,
            },
            id.into(),
        ))
        .await
        .unwrap();
    let observed = stored_inventory(&env.pool, id).await.unwrap();
    assert_eq!(observed.devices, vec![supernic.clone().try_into().unwrap()]);
    assert!(
        db::dpa_interface::find_by_machine_id(&env.pool, id, Default::default())
            .await
            .unwrap()
            .is_empty()
    );

    // Pending firmware work must still let an independent startup report register the card.
    inventory(&env, id, vec![supernic.clone()]).await;
    let interfaces = db::dpa_interface::find_by_machine_id(&env.pool, id, Default::default())
        .await
        .unwrap();
    assert_eq!(interfaces.len(), 1);
    assert_eq!(interfaces[0].pci_name, supernic.pci_name);
    assert_eq!(interfaces[0].mac_address.to_string(), supernic.base_mac);

    // Release, standalone NIC work and combined DPF maintenance all reach
    // Checking on the same kind of host. Only the unsubmitted DPF window
    // requests a report that skips SuperNIC registration.
    let mut txn = env.db_txn().await;
    db::machine::mark_machine_ingestion_done_with_dpf(txn.as_mut(), &id.into())
        .await
        .unwrap();
    preparation.requested_at = db::machine::database_now(txn.as_mut()).await.unwrap();
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let ordinary = fac::Action::MlxDeviceInfoReport(fac::MlxDeviceInfoReport {});
    for (owner, idle_update, cards) in [
        (
            "standalone NIC",
            Some(NicFirmwareIdleUpdate::Started),
            vec![fixtures::target().selector],
        ),
        ("release", None, vec![]),
    ] {
        let mut txn = env.db_txn().await;
        db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
            baseline.idle_update = idle_update;
            baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
                submitted: cards.clone(),
                cards,
            });
        })
        .await
        .unwrap();
        txn.commit().await.unwrap();
        assert_eq!(action(&env, id).await, ordinary, "{owner}");
    }
    let mut txn = env.db_txn().await;
    db::nic_firmware::initial::reserve_after_dpu(&mut txn, id)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(
        action(&env, id).await,
        fac::Action::IdleMlxDeviceInfoReport(fac::MlxDeviceInfoReport {})
    );
}
