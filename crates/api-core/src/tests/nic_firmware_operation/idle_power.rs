// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use carbide_utils::test_support::test_meter::TestMeter;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
use model::power_manager::PowerState;

use super::idle_allocation::prepared_idle_update;
use super::idle_preflight::{idle_config, idle_environment};
use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::tests::common::api_fixtures::reboot_completed;
use crate::tests::common::postgres::pending_at;

/// Power holds and DPF service sync accepted after post-DPU preflight return
/// the host to Ready before a NIC write. Ingestion retains its own admission policy.
#[crate::sqlx_test]
async fn combined_nic_check_yields_to_a_late_power_hold(pool: sqlx::PgPool) {
    use model::machine_pending_action::MachinePendingActionKind::DpuServiceSync;

    let (fixture, [combined, sync_host, ingestion, recovering]) =
        super::initial_preparation::initial_nic_update_candidates::<4>(pool).await;
    let mut config = (*fixture.config).clone();
    config.power_manager_options.enabled = true;
    let env = fixture.restart_with_config(config).await;
    let manager = super::idle_preparation::manager(&env);

    // The hosts have qualified inventory and lockdown readback. Only
    // the post-DPU checks have a reserved slot and no submitted NIC target.
    let mut setup = env.db_txn().await;
    for id in [combined, sync_host, recovering] {
        db::machine::mark_machine_ingestion_done_with_dpf(setup.as_mut(), &id.into())
            .await
            .unwrap();
        db::nic_firmware::baseline::update(&mut setup, id, |baseline| {
            baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
            baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
                cards: Vec::new(),
                submitted: Vec::new(),
            });
        })
        .await
        .unwrap();
    }
    // Only Ready polls power. Its last Off observation and recovery timer
    // can survive the DPU window even though the host has since rebooted.
    let mut options = db::power_options::get_by_ids(&[recovering], &mut *setup)
        .await
        .unwrap()
        .remove(0);
    db::power_options::update_desired_state(
        &recovering,
        PowerState::On,
        &options.desired_power_state_version,
        setup.as_mut(),
    )
    .await
    .unwrap();
    options.last_fetched_power_state = PowerState::Off;
    options.wait_until_time_before_performing_next_power_action =
        Utc::now() + chrono::Duration::minutes(15);
    db::power_options::persist(&options, setup.as_mut())
        .await
        .unwrap();
    db::machine::update_reboot_time(&machine(&env, recovering).await, setup.as_mut())
        .await
        .unwrap();
    setup.commit().await.unwrap();
    let before = machine(&env, combined).await;
    let reserved = saved_baseline(&env, combined).await;

    // Commit Off on the ingestion peer. Keep the combined host's real policy
    // writer open so admission must yield even before it can read the new value.
    let mut ingestion_writer = env.db_txn().await;
    let mut writer = env.db_txn().await;
    for (id, txn) in [(ingestion, &mut ingestion_writer), (combined, &mut writer)] {
        let options = db::power_options::get_by_ids(&[id], &mut *txn)
            .await
            .unwrap();
        db::power_options::update_desired_state(
            &id,
            PowerState::Off,
            &options[0].desired_power_state_version,
            txn.as_mut(),
        )
        .await
        .unwrap();
    }
    ingestion_writer.commit().await.unwrap();

    // Commit the watcher's notification after this pass chose its prepared
    // candidates. The sync has no corresponding host revision change.
    let mut gate = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(gate.as_mut())
        .await
        .unwrap();
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await
        .unwrap();
    let pass = manager.run_single_iteration();
    tokio::pin!(pass);
    pending_at(
        pass.as_mut(),
        &env.pool,
        pid,
        "SELECT pg_advisory_xact_lock(",
    )
    .await;
    let requested = db::machine_pending_action::request(gate.as_mut(), &sync_host, DpuServiceSync)
        .await
        .unwrap();
    gate.commit().await.unwrap();
    pass.await.unwrap();
    assert_eq!(
        machine(&env, combined).await.current_version(),
        before.current_version()
    );
    assert_eq!(saved_baseline(&env, combined).await, reserved);
    assert_eq!(operation(&env, ingestion).await.targets.len(), 1);
    assert!(matches!(
        machine(&env, sync_host).await.current_state(),
        ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { .. }
        }
    ));
    writer.commit().await.unwrap();

    // The writer has released its lock. Its committed policy must now prevent
    // admission and let the controller release this window to the Ready power handler.
    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        machine(&env, combined).await.current_version(),
        before.current_version()
    );
    // The committed power hold must release the slot even when Scout has yet
    // to replace the qualifying inventory from before this reboot.
    reboot_completed(&env, combined).await;
    assert!(db::nic_firmware::initial::current_inventory(&machine(&env, combined).await).is_none());
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    for (id, reason) in [
        (
            combined,
            "waiting for desired power state to permit maintenance",
        ),
        (sync_host, "waiting for DPF service synchronization"),
    ] {
        assert_eq!(
            machine(&env, id).await.current_state(),
            &ManagedHostState::Ready
        );
        let released = saved_baseline(&env, id).await;
        assert!(released.initial_preparation.is_none());
        assert!(matches!(released.idle_update,
            Some(NicFirmwareIdleUpdate::Pending { preparation, scout: None })
                if preparation.diagnostic.as_deref() == Some(reason)
                    && preparation.targets.is_empty()
                    && preparation.preflight_inventory_received_at.is_none()));
    }
    assert_eq!(
        db::machine_pending_action::find_outstanding_by_machine_ids(
            &env.pool,
            DpuServiceSync,
            &[sync_host]
        )
        .await
        .unwrap(),
        vec![requested],
    );

    // The old NIC report cannot qualify a post-reboot flash. Keeping the slot
    // lets the same window proceed once Scout supplies fresh evidence.
    assert!(matches!(machine(&env, recovering).await.current_state(),
        ManagedHostState::HostInit { machine_state: MachineState::CheckingNicFirmware { preparation } }
        if preparation.targets.is_empty()));
    assert_eq!(
        saved_baseline(&env, recovering).await.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    );
    let report = stored_inventory(&env.pool, recovering).await.unwrap();
    inventory(
        &env,
        recovering,
        report.devices.into_iter().map(Into::into).collect(),
    )
    .await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let card = fixtures::target();
    report_lockdown(&env, recovering, &card, status(&card, false)).await;
    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        operation(&env, recovering).await.targets[0].selector,
        NicFirmwareCardSelector::Guid(device(&card).base_guid.unwrap())
    );
    assert_eq!(
        saved_baseline(&env, recovering).await.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    );
}

/// A power hold committed after preflight must still prevent reservation, even
/// when no allocation-blocking maintenance alert remains on the Ready host.
#[crate::sqlx_test]
async fn idle_reservation_observes_a_late_power_hold(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let meter = TestMeter::default();
    let mut config = (*env.config).clone();
    config.power_manager_options.enabled = true;
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        Arc::new(config),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    let (host, _) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;

    // The real retention lock separates the prepared candidate from the final
    // locked eligibility read. Power policy does not change the Ready revision.
    let before = machine(&env, id).await;
    let pending = saved_baseline(&env, id).await;
    for commit_writer in [false, true] {
        let mut retention = env.db_txn().await;
        db::nic_firmware_artifact::lock_retention(retention.as_mut())
            .await
            .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(retention.as_mut())
            .await
            .unwrap();
        let pass = manager.run_single_iteration();
        tokio::pin!(pass);
        pending_at(
            pass.as_mut(),
            &env.pool,
            pid,
            "SELECT pg_advisory_xact_lock(",
        )
        .await;
        let mut writer = env.db_txn().await;
        let options = db::power_options::get_by_ids(&[id], &mut writer)
            .await
            .unwrap();
        db::power_options::update_desired_state(
            &id,
            PowerState::Off,
            &options[0].desired_power_state_version,
            writer.as_mut(),
        )
        .await
        .unwrap();
        if commit_writer {
            // A completed write must be visible in the reservation snapshot.
            writer.commit().await.unwrap();
            retention.commit().await.unwrap();
            pass.await.unwrap();
        } else {
            // The last committed policy still permits admission. Only the
            // writer's row lock excludes this candidate until rollback.
            retention.commit().await.unwrap();
            pass.await.unwrap();
            writer.rollback().await.unwrap();
        }
        let deferred = machine(&env, id).await;
        assert_eq!(deferred.current_state(), &ManagedHostState::Ready);
        assert_eq!(deferred.current_version(), before.current_version());
        assert_eq!(saved_baseline(&env, id).await, pending);
    }
    // Once the hold is released, an overdue poll alone must still permit
    // reservation on the last observed On state.
    let mut txn = env.db_txn().await;
    let options = db::power_options::get_by_ids(&[id], &mut txn)
        .await
        .unwrap();
    assert_eq!(options[0].desired_power_state, PowerState::Off);
    db::power_options::update_desired_state(
        &id,
        PowerState::On,
        &options[0].desired_power_state_version,
        txn.as_mut(),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE power_options SET last_fetched_next_try_at = now() WHERE host_id = $1")
        .bind(id)
        .execute(txn.as_mut())
        .await
        .unwrap();
    txn.commit().await.unwrap();
    manager.run_single_iteration().await.unwrap();
    assert_eq!(operation(&env, id).await.targets.len(), 1);
}

/// Keep Ready power handling active from the first Off observation through the
/// restart owed after the DPU comes back, even with a fully prepared NIC update.
#[crate::sqlx_test]
async fn idle_update_waits_for_ready_power_on_recovery(pool: sqlx::PgPool) {
    let mut config = idle_config();
    config.power_manager_options.enabled = true;
    config.power_manager_options.next_try_duration_on_failure = chrono::Duration::zero();
    config.power_manager_options.next_try_duration_on_success = chrono::Duration::zero();
    config.power_manager_options.wait_duration_until_host_reboot = chrono::Duration::minutes(15);
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    let (host, _) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let bmc = host.host().bmc_ip(&env.pool).await.unwrap().to_string();
    let before = env.redfish_sim.timepoint();
    env.redfish_sim
        .set_power_state(&bmc, libredfish::PowerState::Off);
    // The first BMC poll normally has a randomized delay.
    sqlx::query("UPDATE power_options SET last_fetched_next_try_at = now() WHERE host_id = $1")
        .bind(id)
        .execute(&env.pool)
        .await
        .unwrap();

    // Pause the first Off observation at its database write. SHARE permits
    // the manager's FOR SHARE SKIP LOCKED read while the committed state is On.
    let pending = saved_baseline(&env, id).await;
    let mut gate = env.db_txn().await;
    sqlx::query("LOCK TABLE power_options IN SHARE MODE")
        .execute(gate.as_mut())
        .await
        .unwrap();
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await
        .unwrap();
    let controller = env.run_machine_state_controller_iteration_without_requeue();
    tokio::pin!(controller);
    pending_at(
        controller.as_mut(),
        &env.pool,
        pid,
        "UPDATE power_options SET",
    )
    .await;
    let options = db::power_options::get_by_ids(&[id], &env.pool)
        .await
        .unwrap();
    assert_eq!(options[0].last_fetched_power_state, PowerState::On);
    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    assert_eq!(saved_baseline(&env, id).await, pending);
    gate.commit().await.unwrap();
    controller.await;

    // Two more Off polls trigger the ordinary power-on, and the next poll
    // sees On while the DPU still owes a report.
    for (polls, observed) in [(0, PowerState::Off), (3, PowerState::On)] {
        for _ in 0..polls {
            env.run_machine_state_controller_iteration_without_requeue()
                .await;
        }
        let options = db::power_options::get_by_ids(&[id], &env.pool)
            .await
            .unwrap();
        assert_eq!(options[0].desired_power_state, PowerState::On);
        assert_eq!(options[0].last_fetched_power_state, observed);
        if observed == PowerState::On {
            assert!(options[0].wait_until_time_before_performing_next_power_action > Utc::now());
        }
        manager.run_single_iteration().await.unwrap();
        let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) =
            saved_baseline(&env, id).await.idle_update
        else {
            panic!("idle firmware must stay pending during power recovery");
        };
        assert_eq!(
            preparation.diagnostic.as_deref(),
            Some("waiting for host power-on recovery")
        );
        assert_eq!(
            machine(&env, id).await.current_state(),
            &ManagedHostState::Ready
        );
    }

    let restart_count = || {
        env.redfish_sim
            .actions_since(&before)
            .for_host(&bmc)
            .iter()
            .filter(|action| **action == RedfishSimAction::Power(SystemPowerControl::ForceRestart))
            .count()
    };
    assert_eq!(restart_count(), 0, "the DPU has not reported yet");
    host.network_configured(&env).await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let options = db::power_options::get_by_ids(&[id], &env.pool)
        .await
        .unwrap();
    assert!(options[0].wait_until_time_before_performing_next_power_action <= Utc::now());
    assert_eq!(
        restart_count(),
        1,
        "Ready restarts the host after the DPU report"
    );
}
