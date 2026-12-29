// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pending intent survives temporary blockers without becoming a maintenance reservation.

use health_report::{
    HealthAlertClassification, HealthProbeAlert, HealthReport, HealthReportApplyMode,
};
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;

use super::idle_allocation::prepared_idle_update;
use super::idle_preflight::{create_ready_host, idle_environment};
use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::tests::common::postgres::wait_for_blocked_query;

/// Use the fixture's existing configuration and lease owner for real manager passes.
///
/// # Arguments
/// * `env` - Ready-host fixture with generic NIC updates enabled.
pub(super) fn manager(env: &TestEnv) -> MachineUpdateManager {
    MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        env.api.dpf_sdk.clone(),
        env.api.instrumentation.clone(),
    )
}

/// An allocation-preventing health report pauses prepared automatic work;
/// after recovery the same preflight can reserve its update.
#[crate::sqlx_test]
async fn idle_preparation_waits_for_transient_health(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let manager = manager(&env);
    let (host, approved) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let requested = saved_baseline(&env, id).await;
    let mut health = HealthReport::empty("idle-test-health".into());
    health.alerts.push(HealthProbeAlert {
        id: "Fan".parse().unwrap(),
        target: None,
        in_alert_since: None,
        message: "temporary fan failure".into(),
        tenant_message: None,
        classifications: vec![HealthAlertClassification::prevent_allocations()],
    });
    send_health_report_entry(&env, &id.into(), (health, HealthReportApplyMode::Merge)).await;
    let blocked_version = machine(&env, id).await.current_version();
    manager.run_single_iteration().await.unwrap();
    let mut blocked = saved_baseline(&env, id).await;
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut blocked.idle_update else {
        panic!("temporary health failure must preserve the prepared update");
    };
    assert!(
        preparation
            .diagnostic
            .as_deref()
            .unwrap()
            .contains("temporary fan failure")
    );
    // Only the displayed blocker changes; preflight evidence and request time survive.
    let Some(NicFirmwareIdleUpdate::Pending {
        preparation: original,
        ..
    }) = &requested.idle_update
    else {
        panic!("automatic preparation must remain pending");
    };
    preparation.diagnostic = original.diagnostic.clone();
    assert_eq!(blocked, requested);
    assert_eq!(machine(&env, id).await.current_version(), blocked_version);

    remove_health_report_entry(&env, &id.into(), "idle-test-health".into()).await;
    manager.run_single_iteration().await.unwrap();
    let started = saved_baseline(&env, id).await;
    assert!(matches!(
        started.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    ));
    assert_eq!(started.cards, approved.cards);
    assert_eq!(operation(&env, id).await.targets.len(), 1);
}

/// A busy attached DPU must not hold the Ready host's allocation row while
/// preflight changes its revision. The same saved request retries afterward.
#[crate::sqlx_test]
async fn idle_preparation_defers_busy_dpu_without_waiting(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let manager = manager(&env);
    let (host, _) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let current = machine(&env, id).await;
    let baseline = saved_baseline(&env, id).await;
    // A new collection invalidates the old lockdown reply. This pass must write
    // a new preparation revision, rather than only hit the existing admission guard.
    inventory(
        &env,
        id,
        current
            .status
            .mlx_device_observation
            .as_ref()
            .unwrap()
            .devices
            .iter()
            .cloned()
            .map(Into::into)
            .collect(),
    )
    .await;
    let dpu = current
        .status
        .interfaces
        .iter()
        .find_map(|interface| interface.attached_dpu_machine_id)
        .unwrap();
    let mut blocker = env.db_txn().await;
    db::machine::lock_by_id_for_update(blocker.as_mut(), &dpu.into())
        .await
        .unwrap();
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();
    tokio::select! {
        result = tokio::time::timeout(std::time::Duration::from_secs(15), manager.run_single_iteration()) => {
            result.expect("busy DPU must not stall the pass").unwrap();
        }
        _ = wait_for_blocked_query(&env.pool, blocker_pid, "machines") => {
            panic!("Ready preparation must not wait for the attached DPU");
        }
    }
    assert_eq!(saved_baseline(&env, id).await, baseline);
    assert_eq!(
        machine(&env, id).await.current_version(),
        current.current_version()
    );
    // Allocation's row is available even though the DPU writer is still active.
    let mut allocator = env.db_txn().await;
    assert!(
        db::machine::try_lock_by_id_for_update(allocator.as_mut(), &id.into())
            .await
            .unwrap()
    );
    allocator.rollback().await.unwrap();
    blocker.commit().await.unwrap();
    manager.run_single_iteration().await.unwrap();
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) =
        saved_baseline(&env, id).await.idle_update
    else {
        panic!("the deferred preparation must retry after the DPU is available");
    };
    assert_eq!(preparation.targets.len(), 1);
    assert!(preparation.targets[0].lockdown.is_none());
    let mut installed = fixtures::target();
    installed.resolution.entry.firmware.version = "1.0.0".into();
    report_lockdown(&env, id, &installed, status(&installed, false)).await;
    manager.run_single_iteration().await.unwrap();
    assert!(matches!(
        saved_baseline(&env, id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    ));
}

/// A new unusable inventory moves the collection cutoff. Once the first
/// report clears the lockdown target, there is no status reply to invalidate.
#[crate::sqlx_test]
async fn idle_rejected_inventory_advances_cutoff_without_revising_ready(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let manager = manager(&env);
    let target = fixtures::target();
    let (host, _) = prepared_idle_update(&env, &manager, target.clone()).await;
    let id = *host.id;
    let prepared = machine(&env, id).await;
    let prepared_version = prepared.current_version();
    let mut devices: Vec<pb::MlxDeviceInfo> = prepared
        .status
        .mlx_device_observation
        .unwrap()
        .devices
        .into_iter()
        .map(Into::into)
        .collect();
    // Core gets a complete scan, but the selected NIC no longer reports
    // the running firmware version required to assess it.
    devices
        .iter_mut()
        .find(|d| d.pci_name == target.pci_name)
        .unwrap()
        .fw_version_running = None;
    let first = inventory(&env, id, devices.clone()).await;
    manager.run_single_iteration().await.unwrap();
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) =
        saved_baseline(&env, id).await.idle_update
    else {
        panic!("missing running version must keep the request pending");
    };
    assert!(preparation.targets.is_empty());
    assert_eq!(preparation.retry_inventory_after, Some(first));
    let version = machine(&env, id).await.current_version();
    assert_ne!(version, prepared_version);

    let second = inventory(&env, id, devices).await;
    assert!(second > first);
    manager.run_single_iteration().await.unwrap();
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) =
        saved_baseline(&env, id).await.idle_update
    else {
        panic!("a second unusable report must request another collection");
    };
    assert!(preparation.targets.is_empty());
    assert_eq!(preparation.retry_inventory_after, Some(second));
    let current = machine(&env, id).await;
    assert_eq!(current.current_state(), &ManagedHostState::Ready);
    assert_eq!(current.current_version(), version);
}

/// Temporary controller work keeps unreserved intent. A later terminal departure
/// withdraws it without adding another transition or invalidating that controller.
#[crate::sqlx_test]
async fn idle_pending_departure_preserves_controller_revision(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let manager = manager(&env);
    let (host, _) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let requested = saved_baseline(&env, id).await;

    // An ordinary DPU maintenance window can temporarily return through HostInit.
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let temporary = machine(&env, id).await;
    manager.run_single_iteration().await.unwrap();
    assert_eq!(saved_baseline(&env, id).await, requested);
    assert_eq!(
        machine(&env, id).await.current_version(),
        temporary.current_version()
    );

    // Force deletion ends the idle request; the manager must not repeat this transition.
    let mut txn = env.db_txn().await;
    db::machine::update_state(&mut txn, &id, &ManagedHostState::ForceDeletion)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let departed = machine(&env, id).await;
    manager.run_single_iteration().await.unwrap();
    let mut withdrawn = requested;
    withdrawn.idle_update = None;
    assert_eq!(saved_baseline(&env, id).await, withdrawn);
    let after = machine(&env, id).await;
    assert_eq!(after.current_state(), departed.current_state());
    assert_eq!(after.current_version(), departed.current_version());
}

/// A current card gets its first approval without flashing, preserving unrelated
/// history so a later change to image bytes is visible even at the same version.
#[crate::sqlx_test]
async fn idle_current_refreshes_approval_without_losing_history(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let target = fixtures::target();
    let reported = device(&target);
    let identity = NicFirmwareCardSelector::Guid(reported.base_guid.clone().unwrap());
    let mut historical = fixtures::verified_card("unrelated-card", "ConnectX");
    historical.firmware.part_number = "other-card".into();
    historical.base_mac = None;
    let mut txn = env.db_txn().await;
    let profile = db::nic_firmware::create(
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
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.cards = vec![historical.clone()];
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    // Matching versions without an approval still need one fresh collection.
    // The unrelated approval must not suppress that first per-card check.
    let dpu = pb::MlxDeviceInfo {
        pci_name: "0000:fe:00.0".into(),
        base_guid: None,
        device_type: "BlueField".into(),
        base_mac: machine(&env, id)
            .await
            .status
            .interfaces
            .iter()
            .find(|interface| interface.attached_dpu_machine_id.is_some())
            .unwrap()
            .mac_address
            .to_string(),
        ..reported.clone()
    };
    let report = vec![reported, dpu];
    inventory(&env, id, report.clone()).await;
    let manager = manager(&env);
    manager.run_single_iteration().await.unwrap();
    assert!(matches!(
        saved_baseline(&env, id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { .. })
    ));
    inventory(&env, id, report.clone()).await;
    let observed = machine(&env, id)
        .await
        .status
        .mlx_device_observation
        .unwrap();
    manager.run_single_iteration().await.unwrap();
    let completed = saved_baseline(&env, id).await;
    assert!(completed.idle_update.is_none());
    assert!(completed.cards.contains(&historical));
    assert_eq!(completed.cards.len(), 2);
    let current = completed
        .cards
        .iter()
        .find(|card| card.identity == identity)
        .unwrap();
    assert_eq!(current.profile_version, profile.version);
    assert_eq!(current.image, target.resolution.entry.image);
    assert_eq!(current.received_at, observed.received_at.unwrap());
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    assert!(
        db::machine::find_host_nic_firmware_operations(&env.pool)
            .await
            .unwrap()
            .is_empty()
    );

    // No card bytes changed, but the selected bundle did. Only the saved first
    // approval lets the next pass distinguish these equal reported versions.
    let mut replacement = target.resolution.entry.clone();
    replacement.image.sha256 = "ef".repeat(32);
    let mut txn = env.db_txn().await;
    db::nic_firmware::update(
        txn.as_mut(),
        &profile.id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![replacement.clone()],
        },
        profile.version,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    manager.run_single_iteration().await.unwrap();
    assert!(matches!(
        saved_baseline(&env, id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { .. })
    ));
    inventory(&env, id, report).await;
    manager.run_single_iteration().await.unwrap();
    let changed = saved_baseline(&env, id).await;
    assert_eq!(changed.cards, completed.cards);
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = changed.idle_update else {
        panic!("the replacement image must get its own preflight");
    };
    assert_eq!(preparation.targets.len(), 1);
    assert_eq!(preparation.targets[0].resolution.entry, replacement);
    assert!(preparation.targets[0].lockdown.is_none());
}
