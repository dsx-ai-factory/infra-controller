// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pending intent survives temporary blockers without becoming a maintenance reservation.

use health_report::{
    HealthAlertClassification, HealthProbeAlert, HealthReport, HealthReportApplyMode,
};
use model::machine::nic_firmware::baseline::VerifiedNicFirmware;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use rpc::forge::RequestNicFirmwareUpdateRequest;

use super::idle_preflight::{create_ready_host, idle_environment};
use super::*;
use crate::machine_update_manager::MachineUpdateManager;

/// Use the fixture's existing configuration and lease owner for real manager passes.
///
/// # Arguments
/// * `env` - Ready-host fixture with generic NIC updates enabled.
fn manager(env: &TestEnv) -> MachineUpdateManager {
    MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    )
}

/// A real allocation-preventing health report must pause the accepted request;
/// after recovery the same request can finish without inventing automatic intent.
#[crate::sqlx_test]
async fn idle_request_retains_attribution_during_transient_health(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let manager = manager(&env);
    let unchanged = machine(&env, id).await.current_version();
    // A Ready host with no selected NIC policy does not need automatic enrollment.
    manager.run_single_iteration().await.unwrap();
    assert!(saved_baseline(&env, id).await.idle_update.is_none());
    assert_eq!(machine(&env, id).await.current_version(), unchanged);

    let accepted = env
        .api
        .request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap()
        .into_inner();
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
    let Some(NicFirmwareIdleUpdate::Pending {
        initiator,
        preparation,
    }) = &mut blocked.idle_update
    else {
        panic!("temporary health failure must preserve the accepted request");
    };
    assert_eq!(initiator.as_str(), "AdminCli");
    assert_eq!(Some(preparation.requested_at.into()), accepted.requested_at);
    assert!(
        preparation
            .diagnostic
            .as_deref()
            .unwrap()
            .contains("temporary fan failure")
    );
    // Only the displayed blocker changes; preflight evidence and attribution survive.
    let Some(NicFirmwareIdleUpdate::Pending {
        preparation: original,
        ..
    }) = &requested.idle_update
    else {
        panic!("the public request must have queued preparation");
    };
    preparation.diagnostic = original.diagnostic.clone();
    assert_eq!(blocked, requested);
    assert_eq!(machine(&env, id).await.current_version(), blocked_version);

    remove_health_report_entry(&env, &id.into(), "idle-test-health".into()).await;
    manager.run_single_iteration().await.unwrap();
    assert!(saved_baseline(&env, id).await.idle_update.is_none());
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
}

/// Temporary controller work keeps unreserved intent. A later terminal departure
/// withdraws it without adding another transition or invalidating that controller.
#[crate::sqlx_test]
async fn idle_pending_departure_preserves_controller_revision(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    env.api
        .request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap();
    let requested = saved_baseline(&env, id).await;
    let manager = manager(&env);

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

/// Current firmware refreshes the matching approval through the existing helper,
/// while preserving unrelated historical records instead of discarding all evidence.
#[crate::sqlx_test]
async fn idle_current_refreshes_approval_without_losing_history(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let target = fixtures::target();
    let reported = device(&target);
    let before = Utc::now() - chrono::Duration::minutes(1);
    let approval = VerifiedNicFirmware::from_inventory(
        &target,
        NicFirmwareCardSelector::Guid(reported.base_guid.clone().unwrap()),
        &reported.clone().try_into().unwrap(),
        before,
        before,
    );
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
        baseline.cards = vec![approval.clone(), historical.clone()];
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    env.api
        .request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap();

    // Publish fresh current inventory after the request; the DPU remains outside
    // generic policy and the selected NIC already has the approved image digest.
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
    inventory(&env, id, vec![reported, dpu]).await;
    let observed = machine(&env, id)
        .await
        .status
        .mlx_device_observation
        .unwrap();
    manager(&env).run_single_iteration().await.unwrap();
    let completed = saved_baseline(&env, id).await;
    assert!(completed.idle_update.is_none());
    assert!(completed.cards.contains(&historical));
    assert_eq!(completed.cards.len(), 2);
    let current = completed
        .cards
        .iter()
        .find(|card| card.identity == approval.identity)
        .unwrap();
    assert_eq!(current.profile_version, profile.version);
    assert_eq!(current.image, approval.image);
    assert_eq!(current.received_at, observed.received_at.unwrap());
    assert!(current.received_at > approval.received_at);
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
}
