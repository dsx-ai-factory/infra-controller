// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Allocation and idle NIC maintenance share the existing Machine row lock.

use std::sync::Arc;
use std::time::Duration;

use carbide_firmware::downloader::FirmwareDownloadConfig;
use carbide_firmware::{FirmwareArtifactCache, FirmwareDownloader};
use carbide_instrument::testing::MetricsCapture;
use carbide_utils::test_support::test_meter::TestMeter;
use model::machine::nic_firmware::baseline::VerifiedNicFirmware;
use model::machine::nic_firmware::idle::{AUTOMATIC_NIC_UPDATE_INITIATOR, NicFirmwareIdleUpdate};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::idle_preflight::{create_ready_host, idle_environment};
use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::tests::common::postgres::{pending_at, wait_for_blocked_query};

/// Start with an approved Ready host, then let the real manager request fresh
/// evidence for a newer site selection. Stop before its reservation pass.
///
/// # Arguments
/// * `env` - Qualified fixture with no firmware selection yet.
/// * `manager` - Manager that will discover and prepare the idle request.
/// * `desired` - Selected image to compare with the previously approved firmware.
async fn prepared_idle_update(
    env: &TestEnv,
    manager: &MachineUpdateManager,
    desired: NicFirmwareTarget,
) -> (TestManagedHost, NicFirmwareBaseline) {
    let host = create_ready_host(env).await;
    host.network_configured(env).await;
    let id = *host.id;
    let mut old = desired.clone();
    old.resolution.entry.firmware.version = "1.0.0".into();
    old.resolution.entry.image.sha256 = "cd".repeat(32);
    let reported = device(&old);
    let approval = VerifiedNicFirmware::from_inventory(
        &old,
        NicFirmwareCardSelector::Guid(reported.base_guid.clone().unwrap()),
        &reported.clone().try_into().unwrap(),
        Utc::now(),
        Utc::now(),
    );
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.cards = vec![approval];
    })
    .await
    .unwrap();
    db::nic_firmware::create(
        &mut txn,
        &desired.resolution.profile_id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![desired.resolution.entry.clone()],
        },
    )
    .await
    .unwrap();
    db::nic_firmware::set_site_selection(
        &mut txn,
        &model::nic_firmware::NicFirmwareHardware {
            part_number: desired.resolution.entry.firmware.part_number.clone(),
            psid: desired.resolution.entry.firmware.psid.clone(),
        },
        &desired.resolution.profile_id,
        None,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let approved = saved_baseline(env, id).await;
    // Include the attached DPU on a different slot so the ordinary reset-scope
    // qualification sees the whole host, not an invented NIC-only topology.
    let dpu = pb::MlxDeviceInfo {
        pci_name: "0000:fe:00.0".into(),
        base_mac: machine(env, id)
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
    let report = vec![reported, dpu];
    inventory(env, id, report.clone()).await;
    manager.run_single_iteration().await.unwrap();
    let requested = saved_baseline(env, id).await;
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &requested.idle_update else {
        panic!("the changed selection must create an idle request");
    };
    assert!(preparation.targets.is_empty());
    assert_eq!(requested.cards, approved.cards);
    assert!(matches!(
        action(env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    inventory(env, id, report).await;
    manager.run_single_iteration().await.unwrap();
    report_lockdown(env, id, &old, status(&old, false)).await;
    let pending = saved_baseline(env, id).await;
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &pending.idle_update else {
        panic!("read-only preflight must leave the request pending");
    };
    assert_eq!(preparation.targets.len(), 1);
    assert_eq!(
        preparation.targets[0].lockdown,
        Some(NicFirmwareLockdownStatus::Unlocked)
    );
    assert_eq!(
        preparation.targets[0].resolution.entry,
        desired.resolution.entry
    );
    assert_eq!(pending.cards, approved.cards);
    assert!(pending.initial_preparation.is_none());
    assert_eq!(
        machine(env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    let mut txn = env.db_txn().await;
    assert!(
        host.snapshot(&mut txn)
            .await
            .is_usable_as_instance(false)
            .is_ok()
    );
    txn.commit().await.unwrap();
    (host, approved)
}

/// A busy Machine row defers the manager; allocation then withdraws pending
/// intent in its transaction without changing the host's approved firmware.
#[crate::sqlx_test]
async fn idle_allocation_withdraws_pending_update_before_manager_reservation(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    let (host, approved) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let pending = saved_baseline(&env, id).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    let request = InstanceAllocationRequest::builder(false)
        .machine_id(host.host().id)
        .config(
            InstanceConfig::default_tenant_and_os()
                .network(single_interface_network_config(segment)),
        )
        .tonic_request();

    // Observe the actual allocation query waiting, then run the competing manager
    // while the same Machine lock is held. No elapsed sleep proves this ordering.
    let mut blocker = env.db_txn().await;
    db::machine::find_one(
        blocker.as_mut(),
        &host.host().id,
        MachineSearchConfig {
            for_update: true,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();
    let allocation = env.api.allocate_instance(request);
    tokio::pin!(allocation);
    pending_at(
        allocation.as_mut(),
        &env.pool,
        blocker_pid,
        "SELECT row_to_json",
    )
    .await;
    manager.run_single_iteration().await.unwrap();
    assert_eq!(saved_baseline(&env, id).await, pending);
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    blocker.commit().await.unwrap();
    let instance = allocation.await.unwrap().into_inner();
    assert_eq!(
        db::instance::find_id_by_machine_id(&env.pool, &id.into())
            .await
            .unwrap(),
        instance.id,
    );
    assert_eq!(saved_baseline(&env, id).await, approved);

    // The next manager must see allocation's committed owner, not recreate the
    // request from the still-old firmware inventory and selected newer profile.
    manager.run_single_iteration().await.unwrap();
    assert_eq!(saved_baseline(&env, id).await, approved);
    assert!(
        db::machine::find_host_nic_firmware_operations(&env.pool)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Only admission makes the host unavailable. Disabled updates and an unavailable
/// cache leave the prepared Ready host on its previous approved firmware.
#[crate::sqlx_test]
async fn idle_manager_reservation_prevents_public_allocation(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    // This peer supplies real site occupancy for the prepared candidate below.
    let occupied = create_ready_host(&env).await;
    let meter = TestMeter::default();
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    let (host, approved) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let pending = saved_baseline(&env, id).await;
    let mut disabled = (*env.config).clone();
    disabled.firmware_global.nic_firmware_updates_enabled = false;
    let disabled_manager = MachineUpdateManager::new(
        env.pool.clone(),
        Arc::new(disabled),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    disabled_manager.run_single_iteration().await.unwrap();
    assert_eq!(saved_baseline(&env, id).await, pending);
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );

    // Warming must succeed before admission in SiteCache mode. This manager has
    // no cache installed; the same prepared request can still run through Direct.
    let mut cached = (*env.config).clone();
    cached.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::SiteCache;
    let cache_manager = MachineUpdateManager::new(
        env.pool.clone(),
        Arc::new(cached),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    action_with_site_cache_support(&env, id, true).await;
    let ready_version = machine(&env, id).await.current_version();
    cache_manager.run_single_iteration().await.unwrap();
    let mut waiting = pending.clone();
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut waiting.idle_update else {
        panic!("prepared request is pending");
    };
    preparation.diagnostic = Some("waiting for the firmware artifact cache".into());
    assert_eq!(saved_baseline(&env, id).await, waiting);
    let status = env
        .api
        .get_nic_firmware_update_status(Request::new(
            rpc::forge::GetNicFirmwareUpdateStatusRequest {
                machine_id: Some(id.into()),
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(status.state(), rpc::forge::NicFirmwareUpdateState::Pending);
    assert_eq!(
        status.diagnostic.as_deref(),
        Some("waiting for the firmware artifact cache")
    );
    assert_eq!(machine(&env, id).await.current_version(), ready_version);
    // Reassessment can replace status text without invalidating the same preflight.
    cache_manager.run_single_iteration().await.unwrap();
    assert_eq!(saved_baseline(&env, id).await, waiting);
    assert_eq!(machine(&env, id).await.current_version(), ready_version);
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    let mut txn = env.db_txn().await;
    assert!(
        host.snapshot(&mut txn)
            .await
            .is_usable_as_instance(false)
            .is_ok()
    );
    txn.commit().await.unwrap();

    // A peer already reserved for DPU work consumes the only slot. Keep its
    // controller state consistent with Started; Ready would be allocatable.
    let mut txn = env.db_txn().await;
    let now = db::machine::database_now(txn.as_mut()).await.unwrap();
    db::nic_firmware::baseline::update(&mut txn, *occupied.id, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started {
            initiator: "capacity-test".into(),
            requested_at: now,
            started_at: now,
        });
    })
    .await
    .unwrap();
    db::machine::update_state(
        &mut txn,
        &occupied.id,
        &occupied.new_dpu_reprovision_state(model::machine::ReprovisionState::RebootHost),
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    manager.run_single_iteration().await.unwrap();
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut waiting.idle_update else {
        panic!("capacity does not reserve the candidate");
    };
    preparation.diagnostic = Some("waiting for machine update capacity".into());
    assert_eq!(saved_baseline(&env, id).await, waiting);
    assert_eq!(machine(&env, id).await.current_version(), ready_version);
    let status = env
        .api
        .get_nic_firmware_update_status(Request::new(
            rpc::forge::GetNicFirmwareUpdateStatusRequest {
                machine_id: Some(id.into()),
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        status.diagnostic.as_deref(),
        Some("waiting for machine update capacity")
    );
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, *occupied.id, |baseline| {
        baseline.idle_update = None;
    })
    .await
    .unwrap();
    // Model departure from the peer's completed maintenance window together
    // with clearing its reservation, rather than leaving mismatched occupancy.
    db::machine::update_state(&mut txn, &occupied.id, &ManagedHostState::Ready)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    // Queue reset after preparation, while admission waits for artifact retention.
    // This writer leaves the Ready revision unchanged, so version checks alone
    // cannot preserve reset precedence at the final locked eligibility check.
    let mut blocker = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(blocker.as_mut())
        .await
        .unwrap();
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();
    let pass = manager.run_single_iteration();
    tokio::pin!(pass);
    pending_at(
        pass.as_mut(),
        &env.pool,
        blocker_pid,
        "SELECT pg_advisory_xact_lock(",
    )
    .await;
    let prepared = saved_baseline(&env, id).await;
    let before_reset = machine(&env, id).await;
    let mut txn = env.db_txn().await;
    assert!(
        db::machine::trigger_managed_host_reset_request(
            txn.as_mut(),
            "idle-admission-test",
            &id.into(),
            false,
        )
        .await
        .unwrap()
    );
    txn.commit().await.unwrap();
    let reset = machine(&env, id).await;
    assert!(reset.reset_requested.is_some());
    assert_eq!(reset.current_version(), before_reset.current_version());
    blocker.commit().await.unwrap();
    pass.await.unwrap();
    let deferred = machine(&env, id).await;
    assert_eq!(deferred.current_state(), &ManagedHostState::Ready);
    assert_eq!(deferred.current_version(), reset.current_version());
    let retained_reset = deferred.reset_requested.as_ref().unwrap();
    assert_eq!(
        retained_reset.requested_at,
        reset.reset_requested.as_ref().unwrap().requested_at
    );
    assert_eq!(retained_reset.initiator, "idle-admission-test");
    assert!(retained_reset.started_at.is_none());
    assert_eq!(saved_baseline(&env, id).await, prepared);

    // Clearing the unstarted reset lets the retained preparation run normally.
    let mut txn = env.db_txn().await;
    assert!(
        db::machine::clear_managed_host_reset_request(txn.as_mut(), &id.into(), true)
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();
    manager.run_single_iteration().await.unwrap();
    let admitted = operation(&env, id).await;
    assert_eq!(admitted.targets.len(), 1);
    assert_eq!(
        admitted.targets[0].resolution.entry,
        fixtures::target().resolution.entry
    );
    assert_eq!(admitted.delivery_mode, FirmwareDeliveryMode::Direct);
    let started = saved_baseline(&env, id).await;
    assert!(matches!(
        &started.idle_update,
        Some(NicFirmwareIdleUpdate::Started { initiator, .. })
            if initiator == AUTOMATIC_NIC_UPDATE_INITIATOR
    ));
    assert_eq!(started.cards, approved.cards);
    let segment = env.create_vpc_and_tenant_segment().await;
    let error = env
        .api
        .allocate_instance(
            InstanceAllocationRequest::builder(false)
                .machine_id(host.host().id)
                .config(
                    InstanceConfig::default_tenant_and_os()
                        .network(single_interface_network_config(segment)),
                )
                .tonic_request(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(error.message().contains("NicFirmwareUpdating"));
    assert!(
        db::instance::find_id_by_machine_id(&env.pool, &id.into())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(operation(&env, id).await, admitted);
    assert_eq!(saved_baseline(&env, id).await, started);
}

/// Cache failures leave old approvals usable. A repaired transfer still needs
/// the manager's final policy check before its frozen image can reserve a host.
#[crate::sqlx_test]
async fn idle_manager_retries_origin_and_rechecks_warmed_selection(pool: sqlx::PgPool) {
    const IMAGE: &[u8] = b"initial selected firmware";
    const REPLACEMENT: &[u8] = b"replacement selected firmware";
    const DOWNLOADS: &str = "carbide_firmware_download_duration_seconds";
    let env = idle_environment(pool).await;
    let mut origin = mockito::Server::new_async().await;
    let unavailable = origin
        .mock("GET", "/image")
        .with_status(404)
        .create_async()
        .await;
    let mut desired = fixtures::target();
    desired.resolution.entry.image.url = format!("{}/image", origin.url()).parse().unwrap();
    desired.resolution.entry.image.sha256 = hex::encode(Sha256::digest(IMAGE));
    let meter = TestMeter::default();
    let preparation_manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    let (host, approved) = prepared_idle_update(&env, &preparation_manager, desired.clone()).await;
    let id = *host.id;
    action_with_site_cache_support(&env, id, true).await;

    let metrics = MetricsCapture::owned();
    let directory = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let mut tasks = JoinSet::new();
    let cache = FirmwareArtifactCache::new(
        directory.path().to_path_buf(),
        128,
        FirmwareDownloader::with_config(
            FirmwareDownloadConfig {
                max_download_bytes: 64,
                ..Default::default()
            },
            metrics.instrumentation().clone(),
        )
        .unwrap(),
        cancel.clone(),
        &mut tasks,
    )
    .unwrap();
    let mut config = (*env.config).clone();
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::SiteCache;
    // Admission must use the same limits as the installed test cache.
    config.firmware_global.nic_firmware_cache_capacity_bytes = 128;
    config.firmware_global.downloads.max_download_bytes = 64;
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        Arc::new(config),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    )
    .with_firmware_artifact_cache(cache);

    // Wait for the downloader's completed failure, not merely the first Pending
    // cache lookup. Every pass uses the production manager and its installed cache.
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            manager.run_single_iteration().await.unwrap();
            if metrics.histogram_count_delta(DOWNLOADS, &[("outcome", "status")]) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the real origin failure must finish");
    let failed = saved_baseline(&env, id).await;
    assert_eq!(failed.cards, approved.cards);
    assert!(matches!(
        &failed.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { preparation, .. })
            if preparation.targets.len() == 1
                && preparation.targets[0].resolution.entry == desired.resolution.entry
    ));
    let mut txn = env.db_txn().await;
    assert!(
        host.snapshot(&mut txn)
            .await
            .is_usable_as_instance(false)
            .is_ok()
    );
    txn.commit().await.unwrap();

    unavailable.remove_async().await;
    let repaired = origin
        .mock("GET", "/image")
        .with_body(IMAGE)
        .create_async()
        .await;
    let replacement_source = origin
        .mock("GET", "/replacement")
        .with_body(REPLACEMENT)
        .create_async()
        .await;
    let mut replacement = desired.clone();
    replacement.resolution.entry.firmware.version = "2.0.0".into();
    replacement.resolution.entry.image.url =
        format!("{}/replacement", origin.url()).parse().unwrap();
    replacement.resolution.entry.image.sha256 = hex::encode(Sha256::digest(REPLACEMENT));

    // A shared retention reader permits warming but blocks the final admission
    // writer. Replace policy at that observed SQL wait, after the old image warmed.
    let mut blocker = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(blocker.as_mut())
        .await
        .unwrap();
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let pass = manager.run_single_iteration();
            tokio::pin!(pass);
            tokio::select! {
                result = pass.as_mut() => result.unwrap(),
                _ = wait_for_blocked_query(&env.pool, blocker_pid, "SELECT pg_advisory_xact_lock(") => {
                    assert!(metrics.histogram_count_delta(DOWNLOADS, &[("outcome", "ok")]) > 0);
                    let mut txn = env.db_txn().await;
                    let profile = db::nic_firmware::find_by_ids(
                        &mut txn,
                        std::slice::from_ref(&desired.resolution.profile_id),
                    ).await.unwrap().pop().unwrap();
                    db::nic_firmware::update(
                        txn.as_mut(),
                        &profile.id,
                        &model::nic_firmware::NicFirmwareProfileConfig {
                            entries: vec![replacement.resolution.entry.clone()],
                        },
                        profile.version,
                    ).await.unwrap();
                    txn.commit().await.unwrap();
                    blocker.commit().await.unwrap();
                    pass.await.unwrap();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a repaired cache must reach the final admission lock");
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    let rejected = saved_baseline(&env, id).await;
    assert_eq!(rejected.cards, approved.cards);
    assert!(matches!(&rejected.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { preparation, .. })
            if preparation.targets.len() == 1
                && preparation.targets[0].resolution.entry == desired.resolution.entry));
    assert!(
        db::machine::find_host_nic_firmware_operations(&env.pool)
            .await
            .unwrap()
            .is_empty()
    );

    // The rejected proposal does not reuse the old lockdown reply. One normal
    // preparation pass requests fresh evidence for the replacement selection.
    manager.run_single_iteration().await.unwrap();
    let fresh = saved_baseline(&env, id).await;
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &fresh.idle_update else {
        panic!("the changed selection must remain pending");
    };
    assert_eq!(preparation.targets.len(), 1);
    assert_eq!(
        preparation.targets[0].resolution.entry,
        replacement.resolution.entry
    );
    assert_eq!(preparation.targets[0].lockdown, None);
    let mut observed = desired;
    observed.resolution.entry.firmware.version = "1.0.0".into();
    report_lockdown(&env, id, &observed, status(&observed, false)).await;
    // The status helper polls with SiteCache disabled, so advertise the actual
    // delivery capability again before asking the manager to reserve the image.
    action_with_site_cache_support(&env, id, true).await;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            manager.run_single_iteration().await.unwrap();
            if matches!(
                machine(&env, id).await.current_state(),
                ManagedHostState::NicFirmwareUpdating { .. }
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fresh evidence and a repaired origin must permit admission");
    let admitted = operation(&env, id).await;
    assert_eq!(admitted.delivery_mode, FirmwareDeliveryMode::SiteCache);
    assert_eq!(admitted.targets.len(), 1);
    assert_eq!(
        admitted.targets[0].resolution.entry,
        replacement.resolution.entry
    );
    assert_eq!(
        admitted.targets[0].resolution.entry.image.sha256,
        hex::encode(Sha256::digest(REPLACEMENT))
    );
    let started = saved_baseline(&env, id).await;
    assert_eq!(started.cards, approved.cards);
    assert!(matches!(&started.idle_update,
        Some(NicFirmwareIdleUpdate::Started { initiator, .. })
            if initiator == AUTOMATIC_NIC_UPDATE_INITIATOR));
    repaired.assert_async().await;
    replacement_source.assert_async().await;
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
    })
    .await
    .expect("cache workers must finish before their directory is removed");
}
