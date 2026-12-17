// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! An admitted idle update keeps its reservation until the host is Ready again.

use carbide_utils::test_support::test_meter::TestMeter;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::{MachineValidatingState, ValidationState};

use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::tests::common::postgres::pending_at;

/// Queue a SKU replacement after the authenticated poll's first snapshot. Its
/// catalog lock must change a pending flash handout into a read-only observation.
///
/// # Arguments
/// * `env` - The restarted Core handling this admitted update.
/// * `id` - Host whose next Scout handout would submit firmware.
async fn contend_with_scout_submission(env: &TestEnv, id: HostMachineId) -> eyre::Result<()> {
    let before = operation(env, id).await;
    let evidence = saved_baseline(env, id).await;
    let mut row = env.db_txn().await;
    db::machine::lock_by_id_for_update(row.as_mut(), &id.into()).await?;
    let row_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(row.as_mut())
        .await?;
    let poll = action(env, id);
    tokio::pin!(poll);
    let poll_pid = pending_at(
        poll.as_mut(),
        &env.pool,
        row_pid,
        "SET last_scout_contact_time",
    )
    .await;
    let mut replacing = env.db_txn().await;
    {
        // The contact transaction has the catalog read lock. Once it commits,
        // the queued replacement wins before the separate mutation transaction.
        let lock = sqlx::query("LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE")
            .execute(replacing.as_mut());
        tokio::pin!(lock);
        pending_at(
            lock.as_mut(),
            &env.pool,
            poll_pid,
            "LOCK TABLE machine_skus",
        )
        .await;
        row.commit().await?;
        let (action, locked) = tokio::join!(poll, lock);
        locked?;
        assert!(
            matches!(command(action), fac::mlx_device_action::Command::ObserveFirmwareUpdate(reply)
            if reply.operation_id == before.operation_id)
        );
    }
    replacing.commit().await?;
    assert_eq!(operation(env, id).await, before);
    assert_eq!(saved_baseline(env, id).await, evidence);
    Ok(())
}

/// Exercise the locked qualification read after the controller has loaded the
/// host. Contention must release its locks and preserve the reservation for retry.
///
/// # Arguments
/// * `env` - The restarted controller operating with new admission disabled.
/// * `host` - Idle host returning through discovery or the final NIC check.
async fn contend_with_qualification(env: &TestEnv, host: &TestManagedHost) -> eyre::Result<()> {
    let id = *host.id;
    let mut snapshot = host.snapshot(&mut env.db_reader()).await;
    let state = snapshot.managed_state.clone();
    let version = snapshot.host_snapshot.state.version;
    let evidence = saved_baseline(env, id).await;
    let mut replacing = env.db_txn().await;
    sqlx::query("LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE")
        .execute(replacing.as_mut())
        .await?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut ctx = StateHandlerContext {
        deadline,
        services: &mut env.machine_state_handler_services(),
        metrics: &mut MachineMetrics::default(),
        pending_db_writes: &mut DbWriteBatch::new(),
    };
    let outcome = tokio::time::timeout_at(
        deadline,
        env.machine_state_handler
            .handle_object_state(&id, &mut snapshot, &state, &mut ctx),
    )
    .await
    .expect("qualification must yield to the active replacement")?;
    assert!(
        matches!(outcome, StateHandlerOutcome::Wait { reason, txn: None, .. }
        if reason == "waiting for SKU replacement before checking NIC firmware")
    );
    assert!(db::machine::try_lock_by_id_for_no_key_update(replacing.as_mut(), &id.into()).await?);
    replacing.commit().await?;
    let saved = machine(env, id).await.state;
    assert_eq!(saved.value, state);
    assert_eq!(saved.version, version);
    assert_eq!(saved_baseline(env, id).await, evidence);
    Ok(())
}

/// Disabling new updates after admission must preserve the saved operation and
/// its capacity slot through firmware verification, rediscovery and final Ready.
#[crate::sqlx_test]
async fn idle_update_finishes_after_disable_and_releases_its_slot_at_ready(pool: sqlx::PgPool) {
    // Keep the processor scenario's future off the test thread's stack.
    Box::pin(async move {
        let env = super::idle_preflight::idle_environment(pool).await;
        let meter = TestMeter::default();
        let manager = MachineUpdateManager::new(
            env.pool.clone(),
            env.config.clone(),
            meter.meter(),
            env.api.work_lock_manager_handle.clone(),
            None,
            env.api.instrumentation.clone(),
        );
        let card = fixtures::target();
        let (mut host, _) =
            super::idle_allocation::prepared_idle_update(&env, &manager, card.clone()).await;
        let id = *host.id;
        manager.run_single_iteration().await.unwrap();
        let admitted = operation(&env, id).await;
        let started = saved_baseline(&env, id).await;
        assert_eq!(started.idle_update, Some(NicFirmwareIdleUpdate::Started));
        assert_eq!(admitted.targets.len(), 1);
        let mut devices: Vec<pb::MlxDeviceInfo> = machine(&env, id)
            .await
            .status
            .mlx_device_observation
            .unwrap()
            .devices
            .into_iter()
            .map(Into::into)
            .collect();

        // A fresh API/controller context must resume the accepted operation even
        // when both new-update enablement and its live platform entry are gone.
        let mut disabled = (*env.config).clone();
        disabled.firmware_global.nic_firmware_updates_enabled = false;
        disabled.firmware_global.nic_firmware_platforms.clear();
        let recovery = env.restart_with_config(disabled).await;
        // Scout and DPU reports from this host now go to the restarted API.
        host.api = recovery.api.clone();
        drop(manager);
        drop(env);
        assert_eq!(operation(&recovery, id).await, admitted);
        assert_eq!(saved_baseline(&recovery, id).await, started);
        let target = &admitted.targets[0];
        publish(
            &recovery,
            id,
            missing(&admitted, target, "idle-maintenance-supervisor"),
        )
        .await;
        recovery
            .run_machine_state_controller_iteration_without_requeue()
            .await;
        report_lockdown(&recovery, id, &card, status(&card, false)).await;
        recovery
            .run_machine_state_controller_iteration_without_requeue()
            .await;
        contend_with_scout_submission(&recovery, id).await.unwrap();
        assert!(matches!(
            command(action(&recovery, id).await),
            fac::mlx_device_action::Command::UpdateFirmware(_)
        ));
        publish(
            &recovery,
            id,
            observation(
                &admitted,
                target,
                FirmwareResult::Receipt(complete(&admitted, target).into()),
            ),
        )
        .await;
        recovery
            .run_machine_state_controller_iteration_without_requeue()
            .await;
        devices[0] = device(&card);
        inventory(&recovery, id, devices.clone()).await;
        recovery
            .run_machine_state_controller_iteration_without_requeue()
            .await;
        report_lockdown(&recovery, id, &card, status(&card, false)).await;
        recovery
            .run_machine_state_controller_iteration_without_requeue()
            .await;
        assert_eq!(
            saved_baseline(&recovery, id).await.idle_update,
            Some(NicFirmwareIdleUpdate::Started)
        );
        assert!(
            db::nic_firmware::idle::in_progress(&recovery.pool)
                .await
                .unwrap()
                .contains(&id)
        );
        assert!(matches!(
            machine(&recovery, id).await.state.value,
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForPlatformConfiguration { .. }
            }
        ));

        // Drive the same BMC through platform setup and rediscovery after restart.
        // The disabled controller must keep its slot throughout these transitions.
        recovery.run_machine_state_controller_iteration_until_state_condition(&id, 20, |m| matches!(
            m.current_state(), ManagedHostState::HostInit { machine_state: MachineState::WaitingForLockdown { lockdown_info } }
                if lockdown_info.state == model::machine::LockdownState::WaitForDPUUp
        )).await;
        host.network_configured(&recovery).await;
        recovery.run_machine_state_controller_iteration_until_state_matches(
            &id,
            30,
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForDiscovery,
            },
        )
        .await;
        assert_eq!(
            saved_baseline(&recovery, id).await.idle_update,
            Some(NicFirmwareIdleUpdate::Started)
        );
        assert!(
            db::nic_firmware::idle::in_progress(&recovery.pool)
                .await
                .unwrap()
                .contains(&id)
        );
        assert!(matches!(
            action(&recovery, id).await,
            fac::Action::Rediscovery(_)
        ));
        host.host().discovery_completed().await;
        recovery.run_ib_fabric_monitor_iteration().await;
        crate::tests::common::api_fixtures::host::host_uefi_setup(&recovery, id).await;
        for _ in 0..40 {
            match machine(&recovery, id).await.state.value {
                ManagedHostState::HostInit {
                    machine_state: MachineState::Discovered { .. },
                } => break,
                ManagedHostState::HostInit {
                    machine_state: MachineState::WaitingForLockdown { .. },
                } => host.network_configured(&recovery).await,
                ManagedHostState::Validation {
                    validation_state:
                        ValidationState::MachineValidation {
                            machine_validation: MachineValidatingState::MachineValidating { .. },
                        },
                } => host.machine_validation_completed().await,
                _ => {}
            }
            recovery.run_machine_state_controller_iteration_without_requeue()
                .await;
        }
        assert!(matches!(machine(&recovery, id).await.state.value, ManagedHostState::HostInit {
            machine_state: MachineState::Discovered { .. },
        }));
        host.host().reboot_completed().await;
        contend_with_qualification(&recovery, &host).await.unwrap();
        recovery
            .run_machine_state_controller_iteration_until_state_condition(&id, 5, |m| {
                matches!(
                    m.current_state(),
                    ManagedHostState::HostInit {
                        machine_state: MachineState::CheckingNicFirmware { .. }
                    }
                )
            })
            .await;
        assert_eq!(
            saved_baseline(&recovery, id).await.idle_update,
            Some(NicFirmwareIdleUpdate::Started)
        );
        inventory(&recovery, id, devices).await;
        contend_with_qualification(&recovery, &host).await.unwrap();
        recovery
            .run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
            .await;
        let completed = saved_baseline(&recovery, id).await;
        assert!(completed.idle_update.is_none());
        assert!(completed.initial_preparation.is_none());
        assert!(completed.writes.is_empty());
        let [approved] = completed.cards.as_slice() else {
            panic!("the updated card must be the sole retained approval");
        };
        assert_eq!(
            approved.identity,
            NicFirmwareCardSelector::Guid(device(&card).base_guid.unwrap())
        );
        assert_eq!(approved.selector, target.selector);
        assert_eq!(approved.profile_id, target.resolution.profile_id);
        assert_eq!(approved.profile_version, target.resolution.profile_version);
        assert_eq!(approved.firmware, target.resolution.entry.firmware);
        assert_eq!(approved.image, target.resolution.entry.image);
        assert!(
            db::nic_firmware::idle::in_progress(&recovery.pool)
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}
