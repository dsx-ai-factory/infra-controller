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
use model::machine::nic_firmware::initial::{NicFirmwarePreparation, NicFirmwarePreparationTarget};
use model::test_support::ManagedHostConfig;

use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::machine_update_manager::machine_update_module::MachineUpdateModule;
use crate::machine_update_manager::metrics::FirmwareUpdateProgress;
use crate::test_support::fixture_config::FixtureDefault as _;
use crate::tests::common::postgres::pending_at;

/// Enable qualified Direct NIC updates without selecting firmware or running a legacy producer.
///
/// # Arguments
/// * `pool` - Isolated database for the fixture and public Scout handlers.
pub(super) async fn idle_environment(pool: sqlx::PgPool) -> TestEnv {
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
    create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await
}

/// Finish normal ingestion before the caller installs a NIC selection.
///
/// # Arguments
/// * `env` - Idle-update fixture with no selected NIC firmware yet.
pub(super) async fn create_ready_host(env: &TestEnv) -> TestManagedHost {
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
            initiator: "preflight-test".into(),
            preparation: preparation.clone(),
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
    started: Arc<tokio::sync::Notify>,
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
        self.started.notify_one();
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
    tokio::time::timeout(Duration::from_secs(8), async {
        tokio::select! {
            _ = independent.started.notified() => {}
            result = pass.as_mut() => panic!("pending lookup aborted independent updates: {result:?}"),
        }
    })
    .await
    .expect("pending lookup must defer at its deadline and run the next module");
    // Metrics need machines too. Release the writer only after the independent
    // module proves that the blocked pending read has already been deferred.
    pending_blocker.commit().await.unwrap();
    pass.await.unwrap();
    assert_eq!(independent.starts.load(Ordering::SeqCst), 1);
    assert_eq!(independent.metrics.load(Ordering::SeqCst), 1);
    for host in &hosts {
        assert!(saved_baseline(&env, *host.id).await.idle_update.is_none());
    }

    for (case, saved_request) in [
        // The bounded read-only prefilter must defer without enrolling either host.
        ("new requests", false),
        // Saved requests bypass that prefilter; stop after the first canceled write transaction.
        ("saved requests", true),
    ] {
        let mut before = Vec::new();
        for host in &hosts {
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
        pending_at(
            pass.as_mut(),
            &env.pool,
            blocker_pid,
            "nic_firmware_profiles",
        )
        .await;
        // One read can spend five seconds; two pending hosts would spend ten
        // without the shared-cancellation exit. Leave room for ordinary SQL work.
        tokio::time::timeout(Duration::from_secs(8), pass.as_mut())
            .await
            .unwrap_or_else(|_| panic!("{case}: repeated catalog waits stalled the manager"))
            .unwrap_or_else(|error| panic!("{case}: independent updates were aborted: {error}"));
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

        blocker.commit().await.unwrap();
        manager.run_single_iteration().await.unwrap();
        for ((host, report), (baseline, version)) in hosts.iter().zip(&reports).zip(&before) {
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
                // Fresh evidence sends the next pass through the saved-request
                // assessment and its catalog query, not the read-only prefilter.
                inventory(&env, id, report.clone()).await;
            }
        }
    }
    manager_pool.close().await;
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

/// A requested empty collection may replace inventory on Ready, while live admin
/// diagnostics remain visible without becoming that pending request's evidence.
#[crate::sqlx_test]
async fn idle_preflight_accepts_fresh_empty_inventory_and_keeps_admin_reads_separate(
    pool: sqlx::PgPool,
) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let target = device(&fixtures::target());
    inventory(&env, id, vec![target.clone()]).await;
    let before = stored_inventory(&env.pool, id).await.unwrap();
    let pending = request_inventory(&env, id).await;
    assert!(matches!(
        action(&env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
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
        .publish_mlx_device_report(authenticated(
            pb::PublishMlxDeviceReportRequest {
                is_partial: false,
                report: Some(pb::MlxDeviceReport {
                    machine_id: Some(id.into()),
                    timestamp: Some(pending.requested_at.into()),
                    ..Default::default()
                }),
            },
            id.into(),
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);

    // The rejected report also releases its row lock through asynchronous
    // rollback. This success check starts after cleanup, not against that lock.
    let mut settled = env.db_txn().await;
    db::machine::lock_managed_host_state(&mut settled, &id)
        .await
        .unwrap();
    settled.rollback().await.unwrap();
    let collected = inventory(&env, id, vec![]).await;
    let observed = stored_inventory(&env.pool, id).await.unwrap();
    assert_eq!(observed.observed_at, collected);
    assert!(observed.devices.is_empty());
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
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
    sqlx::query("UPDATE machines SET last_scout_contact_time = NULL WHERE id = $1")
        .bind(id)
        .execute(&env.pool)
        .await
        .unwrap();
    let before = saved_baseline(&env, id).await;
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
