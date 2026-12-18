// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use carbide_utils::test_support::test_meter::TestMeter;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::power_manager::PowerState;

use super::idle_allocation::prepared_idle_update;
use super::idle_preflight::{idle_config, idle_environment};
use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::tests::common::postgres::pending_at;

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
