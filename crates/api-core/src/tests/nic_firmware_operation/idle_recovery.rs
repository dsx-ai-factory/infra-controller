// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Re-ingestion preserves an already reserved idle maintenance window.

use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
use model::machine::{DpuInitState, DpuInitStates};
use rpc::forge;

use super::*;

/// A started host reprovision may survive reset, but must not discard the NIC
/// check that owns its idle capacity slot through the eventual Ready transition.
#[crate::sqlx_test]
async fn idle_update_retains_reservation_across_reingestion(pool: sqlx::PgPool) {
    reingestion_retains_reservation(pool, true).await;
}

/// Disablement skips an unadmitted NIC update only after the already-started
/// host maintenance finishes; it must not expose an intervening Ready state.
#[crate::sqlx_test]
async fn disabled_idle_update_finishes_existing_host_reprovision(pool: sqlx::PgPool) {
    reingestion_retains_reservation(pool, false).await;
}

/// Exercise the same already-started maintenance with either rollout policy.
/// The enabled path must reach Checking; both paths must first finish reprovision.
async fn reingestion_retains_reservation(pool: sqlx::PgPool, enabled: bool) {
    let mut config = get_config();
    config.ewethers_config = None;
    config.firmware_global.autoupdate = false;
    config.firmware_global.nic_firmware_updates_enabled = enabled;
    config
        .machine_updater
        .max_concurrent_machine_updates_absolute = Some(1);
    config
        .machine_updater
        .max_concurrent_machine_updates_percent = None;
    config
        .dpu_config
        .dpu_nic_firmware_reprovision_update_enabled = false;
    // No host image or NIC selection is needed to prove continuation and cleanup.
    config.host_models.clear();
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let host = super::idle_preflight::create_ready_host(&env).await;
    let id = *host.id;

    let mut txn = env.db_txn().await;
    let now = db::machine::database_now(txn.as_mut()).await.unwrap();
    let started = NicFirmwareIdleUpdate::Started {
        initiator: "AdminCli".into(),
        requested_at: now - chrono::Duration::minutes(2),
        started_at: now - chrono::Duration::minutes(1),
    };
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.initial_preparation = Some(InitialNicFirmwareStage::Discovery);
        baseline.idle_update = Some(started.clone());
    })
    .await
    .unwrap();
    db::host_machine_update::trigger_host_reprovisioning_request(&mut txn, "AdminCli", &id)
        .await
        .unwrap();
    db::machine::update_host_reprovision_start_time(&id, txn.as_mut())
        .await
        .unwrap();
    // Enter at reset's DPU-to-host handoff; the real transition must preserve
    // both the queued NIC check and the exact reserved request attribution.
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::DPUInit {
            dpu_states: DpuInitStates {
                states: host
                    .dpu_ids
                    .iter()
                    .copied()
                    .map(|id| (id, DpuInitState::WaitingForNetworkConfig))
                    .collect(),
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    host.network_configured(&env).await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &id,
        5,
        ManagedHostState::HostInit {
            machine_state: MachineState::EnableIpmiOverLan,
        },
    )
    .await;
    let retained = saved_baseline(&env, id).await;
    assert_eq!(
        retained.initial_preparation,
        Some(InitialNicFirmwareStage::Discovery)
    );
    assert_eq!(retained.idle_update, Some(started.clone()));
    assert!(
        db::nic_firmware::idle::in_progress(&env.pool)
            .await
            .unwrap()
            .contains(&id)
    );

    // Platform setup is covered by ingestion tests. Resume at its completion
    // and prove the saved host reprovision still runs before the NIC check.
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: true,
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |machine| {
        matches!(
            machine.current_state(),
            ManagedHostState::HostReprovision { .. }
        )
    })
    .await;
    let retained = saved_baseline(&env, id).await;
    assert_eq!(
        retained.initial_preparation,
        Some(InitialNicFirmwareStage::Discovery)
    );
    assert_eq!(retained.idle_update, Some(started.clone()));

    if enabled {
        // Final Ready alone could pass through a shortcut that skipped the
        // retained NIC check. Observe that intermediate persisted obligation.
        env.run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &id,
            10,
            false,
            |machine| {
                matches!(
                    machine.current_state(),
                    ManagedHostState::HostInit {
                        machine_state: MachineState::CheckingNicFirmware { .. }
                    }
                )
            },
        )
        .await;
        let checking = saved_baseline(&env, id).await;
        assert_eq!(
            checking.initial_preparation,
            Some(InitialNicFirmwareStage::Discovery)
        );
        assert_eq!(checking.idle_update, Some(started));
    }

    env.run_machine_state_controller_iteration_until_state_matches(
        &id,
        10,
        ManagedHostState::Ready,
    )
    .await;
    assert!(machine(&env, id).await.host_reprovision_requested.is_none());
    let completed = saved_baseline(&env, id).await;
    assert!(completed.initial_preparation.is_none());
    assert!(completed.idle_update.is_none());
    assert!(
        !db::nic_firmware::idle::in_progress(&env.pool)
            .await
            .unwrap()
            .contains(&id)
    );
}

/// Known-unqualified NIC work cannot extend independently requested DPU maintenance.
#[crate::sqlx_test]
async fn unqualified_idle_nic_does_not_extend_dpu_maintenance(pool: sqlx::PgPool) {
    Box::pin(dpu_maintenance_loses_nic_qualification(pool, true)).await;
}

/// A saved window is not a frozen firmware operation: removed qualification
/// returns it to Pending after the already-started DPU work finishes.
#[crate::sqlx_test]
async fn idle_dpu_continuation_rechecks_removed_nic_qualification(pool: sqlx::PgPool) {
    Box::pin(dpu_maintenance_loses_nic_qualification(pool, false)).await;
}

/// Exercise qualification removal on either side of the DPU reservation.
///
/// # Arguments
/// * `pool` - Isolated database shared by both controller contexts.
/// * `before_start` - Remove qualification before DPU start instead of afterward.
async fn dpu_maintenance_loses_nic_qualification(pool: sqlx::PgPool, before_start: bool) {
    let env = super::idle_preflight::idle_environment(pool.clone()).await;
    let host = super::idle_preflight::create_ready_host(&env).await;
    let id = *host.id;
    let card = fixtures::target();
    env.api
        .create_nic_firmware_profile(Request::new(forge::CreateNicFirmwareProfileRequest {
            id: "idle-dpu-qualification".into(),
            config: Some(forge::NicFirmwareProfileConfig {
                entries: vec![card.resolution.entry.clone().into()],
            }),
        }))
        .await
        .unwrap();
    env.api
        .set_nic_firmware_site_selection(Request::new(forge::SetNicFirmwareSiteSelectionRequest {
            hardware: Some(forge::NicFirmwareHardware {
                part_number: card.resolution.entry.firmware.part_number.clone(),
                psid: card.resolution.entry.firmware.psid.clone(),
            }),
            action: Some(
                forge::set_nic_firmware_site_selection_request::Action::ProfileId(
                    "idle-dpu-qualification".into(),
                ),
            ),
            if_version_match: None,
        }))
        .await
        .unwrap();
    let mut old = device(&card);
    old.fw_version_current = "1.0.0".into();
    old.fw_version_running = Some(old.fw_version_current.clone());
    let mut devices = vec![old];
    for (index, interface) in machine(&env, id)
        .await
        .status
        .interfaces
        .iter()
        .filter(|interface| interface.attached_dpu_machine_id.is_some())
        .enumerate()
    {
        devices.push(pb::MlxDeviceInfo {
            pci_name: format!("0000:{:02x}:00.0", 240 + index),
            base_mac: interface.mac_address.to_string(),
            base_guid: None,
            device_type: "BlueField".into(),
            ..device(&card)
        });
    }
    inventory(&env, id, devices.clone()).await;
    env.api
        .request_nic_firmware_update(Request::new(forge::RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap();
    let requested = saved_baseline(&env, id).await.idle_update.unwrap();
    let NicFirmwareIdleUpdate::Pending {
        initiator,
        preparation,
    } = &requested
    else {
        panic!("operator request must be pending before DPU maintenance")
    };
    // Only qualification changes; the replacement controller reloads the same
    // durable request and DPU maintenance from the database.
    let mut config = (*env.config).clone();
    config.firmware_global.nic_firmware_platforms.clear();
    let unqualified = create_test_env_with_overrides(
        pool,
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..TestEnvOverrides::no_network_segments()
        },
    )
    .await;
    host.mark_machine_for_updates().await;
    host.host()
        .trigger_dpu_reprovisioning(forge::dpu_reprovisioning_request::Mode::Set, false)
        .await;
    let start_env = if before_start { &unqualified } else { &env };
    start_env
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        machine(start_env, id).await.state.value,
        ManagedHostState::DPUReprovision { .. }
    ));
    let started = saved_baseline(start_env, id).await;
    if before_start {
        // Policy rejection must not create a post-DPU readiness obligation.
        assert!(started.initial_preparation.is_none());
        assert!(matches!(&started.idle_update,
            Some(NicFirmwareIdleUpdate::Pending { preparation, .. })
            if preparation.diagnostic.as_deref()
                == Some("selected NIC firmware is not qualified for this platform")));
        assert!(
            !db::nic_firmware::idle::in_progress(&env.pool)
                .await
                .unwrap()
                .contains(&id)
        );
    } else {
        // Positive control: removing qualification later must retire a real window.
        assert!(matches!(
            started.idle_update,
            Some(NicFirmwareIdleUpdate::Started { .. })
        ));
        assert_eq!(
            started.initial_preparation,
            Some(InitialNicFirmwareStage::Discovery)
        );
        assert!(
            db::nic_firmware::idle::in_progress(&env.pool)
                .await
                .unwrap()
                .contains(&id)
        );
    }
    // DPU installation is covered elsewhere. Its actual terminal handler must
    // clear the requests and return through normal host setup.
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &host.new_dpu_reprovision_state(model::machine::ReprovisionState::RebootHost),
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    unqualified
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    for dpu_id in &host.dpu_ids {
        assert!(
            db::machine::find_one(&env.pool, dpu_id, Default::default())
                .await
                .unwrap()
                .unwrap()
                .reprovision_requested
                .is_none()
        );
    }
    remove_health_report_entry(&env, &id.into(), "host-update".into()).await;
    host.host().reboot_completed().await;
    if !before_start {
        unqualified
            .run_machine_state_controller_iteration_until_state_condition_with_requeue(
                &id,
                5,
                false,
                |machine| {
                    matches!(
                        machine.current_state(),
                        ManagedHostState::HostInit {
                            machine_state: MachineState::CheckingNicFirmware { .. }
                        }
                    )
                },
            )
            .await;
        // The post-DPU check still requires a complete collection from this boot.
        inventory(&unqualified, id, devices).await;
    }
    unqualified
        .run_machine_state_controller_iteration_until_state_condition_with_requeue(
            &id,
            5,
            false,
            |machine| machine.current_state() == &ManagedHostState::Ready,
        )
        .await;
    let completed = saved_baseline(&unqualified, id).await;
    assert!(completed.initial_preparation.is_none());
    let Some(NicFirmwareIdleUpdate::Pending {
        initiator: retained_initiator,
        preparation: retained,
    }) = completed.idle_update
    else {
        panic!("unqualified work must remain visible as Pending")
    };
    assert_eq!(retained_initiator, *initiator);
    assert_eq!(retained.requested_at, preparation.requested_at);
    assert_eq!(
        retained.diagnostic.as_deref(),
        Some("selected NIC firmware is not qualified for this platform")
    );
    assert!(
        !db::nic_firmware::idle::in_progress(&env.pool)
            .await
            .unwrap()
            .contains(&id)
    );
}
