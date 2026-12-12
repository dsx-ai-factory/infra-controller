// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! One unassigned maintenance window covers DPU work and the selected NIC update.

use std::sync::Arc;

use carbide_machine_controller::io::MachineStateControllerIO;
use carbide_utils::test_support::test_meter::TestMeter;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::{MachineValidatingState, ValidationState};
use model::test_support::ManagedHostConfig;
use rpc::forge;
use state_controller::controller::StateController;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::test_support::fixture_config::ManagedHostConfigExt as _;
use crate::tests::common::api_fixtures::create_managed_host_with_config;

/// A slow, failed BMC call must leave a committed maintenance claim without
/// holding its database locks. A fresh controller with NIC updates disabled
/// retries with that same claim and its original start time.
///
/// # Arguments
/// * `env` - Qualified classic-DPU fixture with queued combined maintenance.
/// * `host` - Ready host whose DPU requests have not started yet.
async fn assert_classic_claim_survives_restart_failure(env: &TestEnv, host: &TestManagedHost) {
    let id = *host.id;
    let mut power_started = env.redfish_sim.delay_next_power_action(
        SystemPowerControl::ForceRestart,
        std::time::Duration::from_secs(1),
    );
    env.redfish_sim.fail_next_power_action(
        SystemPowerControl::ForceRestart,
        "injected classic DPU restart failure",
    );
    let mut snapshot = host.snapshot(&mut env.db_reader()).await;
    let state = snapshot.host_snapshot.state.value.clone();
    let mut services = env.machine_state_handler_services();
    let mut metrics = MachineMetrics::default();
    let mut pending_db_writes = DbWriteBatch::new();
    let mut ctx = StateHandlerContext {
        deadline: tokio::time::Instant::now()
            + services
                .site_config
                .machine_state_controller
                .controller
                .max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut pending_db_writes,
    };
    let mut claimed_requests = Vec::new();
    let error = {
        let attempt =
            env.machine_state_handler
                .handle_object_state(&id, &mut snapshot, &state, &mut ctx);
        tokio::pin!(attempt);
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::select! {
                _ = &mut attempt => panic!("DPU start returned before the delayed power call"),
                started = &mut power_started => started.expect("DPU start must reach the power call"),
            }
            // The handler future is suspended inside the BMC call. A successful
            // try-lock proves that its claim committed before external work.
            let mut txn = env.db_txn().await;
            assert!(db::machine::try_lock_by_id_for_update(txn.as_mut(), &id.into()).await.unwrap());
            for dpu_id in &host.dpu_ids {
                assert!(db::machine::try_lock_by_id_for_update(txn.as_mut(), &(*dpu_id).into()).await.unwrap());
                let dpu = db::machine::find_one(txn.as_mut(), dpu_id, Default::default())
                    .await.unwrap().unwrap();
                let request = dpu.reprovision_requested.unwrap();
                assert!(request.started_at.is_some());
                claimed_requests.push((*dpu_id, request));
            }
            txn.commit().await.unwrap();
            let reserved = host.snapshot(&mut env.db_reader()).await;
            assert_eq!(reserved.managed_state, ManagedHostState::Ready);
            assert!(matches!(
                reserved.is_usable_as_instance(true),
                Err(model::machine::NotAllocatableReason::DpuReprovisioningStarted)
            ), "the public allocation guard must exclude the committed claim even when health holds are ignored");
            assert!(matches!(saved_baseline(env, id).await.idle_update,
                Some(NicFirmwareIdleUpdate::Started { .. })));
            attempt.await
        })
        .await
        .expect("the delayed DPU restart must finish")
        .err()
        .expect("the injected restart failure must reach the handler")
    };
    assert!(
        error
            .to_string()
            .contains("injected classic DPU restart failure")
    );
    assert_eq!(machine(env, id).await.state.value, ManagedHostState::Ready);
    let reserved = saved_baseline(env, id).await;
    // Disable new NIC work in a fresh processor after the failed send. The
    // ordinary Ready retry must preserve the committed start, not timestamp it
    // again merely because the new claim path is disabled.
    let mut site_config = env.config.machine_state_handler_site_config();
    site_config.firmware_global.nic_firmware_updates_enabled = false;
    let mut services = env.machine_state_handler_services();
    services.site_config = Arc::new(site_config);
    let mut controller = StateController::<MachineStateControllerIO>::builder()
        .database(
            env.pool.clone(),
            env.api.work_lock_manager_handle.clone(),
            &env.api.instrumentation,
        )
        .processor_id(uuid::Uuid::new_v4().to_string())
        .services(Arc::new(services))
        .state_handler(Arc::new(env.machine_state_handler.clone()))
        .io(Arc::new(MachineStateControllerIO {
            host_health: env.config.host_health,
            sla_config: model::machine::slas::MachineSlaConfig::new(
                env.config.machine_state_controller.failure_retry_time,
            ),
        }))
        .build_for_manual_iterations(CancellationToken::new())
        .unwrap();
    controller.run_single_iteration_ext(false).await;
    assert!(matches!(
        machine(env, id).await.state.value,
        ManagedHostState::DPUReprovision { .. }
    ));
    assert_eq!(saved_baseline(env, id).await, reserved);
    for (dpu_id, request) in claimed_requests {
        let dpu = db::machine::find_one(&env.pool, &dpu_id, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            dpu.reprovision_requested,
            Some(request),
            "retry must preserve the committed start time"
        );
    }
}

/// DPU request deletion must not free the host's slot before its NIC check, and
/// completion must clear the operator request with the final Ready transition.
#[crate::sqlx_test]
async fn idle_update_retains_one_window_after_multiple_dpus(pool: sqlx::PgPool) {
    // Keep the processor scenario's future off the test thread's stack.
    Box::pin(async move {
        let env = super::idle_preflight::idle_environment(pool.clone()).await;
        let host = create_managed_host_with_config(
            &env,
            ManagedHostConfig {
                expected_state: ManagedHostState::HostInit {
                    machine_state: MachineState::Discovered {
                        skip_reboot_wait: false,
                    },
                },
                ..env.managed_host_config().with_dpu_count(2)
            },
        )
        .await;
        let id = *host.id;
        host.host().reboot_completed().await;
        env.run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
            .await;

        let card = fixtures::target();
        env.api
            .create_nic_firmware_profile(Request::new(forge::CreateNicFirmwareProfileRequest {
                id: "idle-maintenance".into(),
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
                        "idle-maintenance".into(),
                    ),
                ),
                if_version_match: None,
            }))
            .await
            .unwrap();
        let mut old = device(&card);
        old.fw_version_current = "1.0.0".into();
        old.fw_version_running = Some(old.fw_version_current.clone());
        let before = machine(&env, id).await;
        let mut devices = vec![old];
        for (index, interface) in before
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
        let requested = env
            .api
            .request_nic_firmware_update(Request::new(forge::RequestNicFirmwareUpdateRequest {
                machine_id: Some(id.into()),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            requested.state,
            forge::NicFirmwareUpdateState::Pending as i32
        );

        // The public DPU API requires its existing operator hold. Queue both DPUs
        // before any NIC manager pass can reserve the host on its own.
        host.mark_machine_for_updates().await;
        host.host()
            .trigger_dpu_reprovisioning(forge::dpu_reprovisioning_request::Mode::Set, false)
            .await;
        // Pending status explains the existing DPU hold without discarding
        // the operator request or invalidating its read-only preflight version.
        let meter = TestMeter::default();
        let manager = MachineUpdateManager::new(
            env.pool.clone(),
            env.config.clone(),
            meter.meter(),
            env.api.work_lock_manager_handle.clone(),
            None,
            env.api.instrumentation.clone(),
        );
        let pending_version = machine(&env, id).await.current_version();
        manager.run_single_iteration().await.unwrap();
        let pending = saved_baseline(&env, id).await;
        assert!(matches!(&pending.idle_update,
            Some(NicFirmwareIdleUpdate::Pending { preparation, .. })
            if preparation.diagnostic.as_deref() == Some("waiting for queued DPU maintenance")));
        assert_eq!(machine(&env, id).await.current_version(), pending_version);
        // Contention on the new continuation lock must defer the whole DPU
        // start, including its external reset and persisted start timestamps.
        let mut history = env.db_txn().await;
        db::machine::lock_machine_state_history(history.as_mut(), &id.into())
            .await
            .unwrap();
        let before_start = env.redfish_sim.timepoint();
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        assert_eq!(machine(&env, id).await.state.value, ManagedHostState::Ready);
        assert_eq!(saved_baseline(&env, id).await, pending);
        assert!(env.redfish_sim.actions_since(&before_start).all_hosts().iter().all(
            |action| !matches!(action, RedfishSimAction::Power(_))
        ));
        for dpu_id in &host.dpu_ids {
            let dpu = db::machine::find_one(&env.pool, dpu_id, Default::default())
                .await
                .unwrap()
                .unwrap();
            assert!(dpu.reprovision_requested.unwrap().started_at.is_none());
        }
        history.rollback().await.unwrap();
        assert_classic_claim_survives_restart_failure(&env, &host).await;
        let started = saved_baseline(&env, id).await.idle_update.unwrap();
        assert!(
            matches!(&started, NicFirmwareIdleUpdate::Started { initiator, .. } if initiator == "AdminCli")
        );
        let ManagedHostState::DPUReprovision { dpu_states } = machine(&env, id).await.state.value
        else {
            panic!("DPU work must reserve the host before NIC execution");
        };
        assert_eq!(
            env.redfish_sim.actions_since(&before_start).all_hosts().into_iter()
                .filter(|action| matches!(action, RedfishSimAction::Power(_)))
                .collect::<Vec<_>>(),
            vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart); 2],
            "each requested DPU starts once after the reservation lock is available"
        );
        for dpu_id in &host.dpu_ids {
            assert!(!matches!(
                dpu_states.states[dpu_id],
                model::machine::ReprovisionState::NotUnderReprovision
            ));
            let dpu = db::machine::find_one(&env.pool, dpu_id, Default::default())
                .await
                .unwrap()
                .unwrap();
            assert!(dpu.reprovision_requested.unwrap().started_at.is_some());
            // The total count alone would also accept resetting one DPU twice.
            assert_eq!(
                env.redfish_sim.actions_since(&before_start)
                    .for_host(&dpu.status.bmc_info.ip.unwrap().to_string())
                    .into_iter()
                    .filter(|action| matches!(action, RedfishSimAction::Power(_)))
                    .collect::<Vec<_>>(),
                vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)],
                "requested DPU {dpu_id} must restart exactly once"
            );
        }
        assert_eq!(
            db::nic_firmware::idle::in_progress(&env.pool)
                .await
                .unwrap(),
            std::collections::HashSet::from([id])
        );

        // Finish the separately-tested DPU installation at its real terminal state.
        // The handler clears both requests, while the saved NIC window remains occupied.
        let mut txn = env.db_txn().await;
        db::machine::update_state(
            &mut txn,
            &id,
            &host.new_dpu_reprovision_state(model::machine::ReprovisionState::RebootHost),
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        env.run_machine_state_controller_iteration_without_requeue()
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
        assert_eq!(
            saved_baseline(&env, id).await.idle_update,
            Some(started.clone())
        );
        assert_eq!(
            db::nic_firmware::idle::in_progress(&env.pool)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(matches!(
            machine(&env, id).await.state.value,
            ManagedHostState::HostInit { .. }
        ));
        remove_health_report_entry(&env, &id.into(), "host-update".into()).await;
        host.host().reboot_completed().await;
        env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |m| {
            matches!(
                m.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware { .. }
                }
            )
        })
        .await;
        inventory(&env, id, devices.clone()).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        report_lockdown(&env, id, &card, status(&card, false)).await;
        // A limit reduction prevents new windows; this host already owns one
        // and must drain through NIC admission rather than wait for another slot.
        let mut draining_config = (*env.config).clone();
        draining_config.machine_updater.max_concurrent_machine_updates_absolute = Some(0);
        let draining_manager = MachineUpdateManager::new(
            env.pool.clone(),
            std::sync::Arc::new(draining_config),
            meter.meter(),
            env.api.work_lock_manager_handle.clone(),
            None,
            env.api.instrumentation.clone(),
        );
        draining_manager.run_single_iteration().await.unwrap();
        let admitted = operation(&env, id).await;
        assert_eq!(
            admitted.targets.len(),
            1,
            "managed DPUs do not become generic NIC targets"
        );
        assert_eq!(
            saved_baseline(&env, id).await.idle_update,
            Some(started.clone())
        );

        // Reload status through a fresh API context, then supply the successful
        // supervisor receipt. Generic execution failures remain in the shared suite.
        let recovery = create_test_env_with_overrides(
            pool,
            TestEnvOverrides {
                config: Some(Box::new((*env.config).clone())),
                ..TestEnvOverrides::no_network_segments()
            },
        )
        .await;
        let resumed = recovery
            .api
            .get_nic_firmware_update_status(Request::new(forge::GetNicFirmwareUpdateStatusRequest {
                machine_id: Some(id.into()),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resumed.state, forge::NicFirmwareUpdateState::Started as i32);
        let target = &admitted.targets[0];
        publish(
            &env,
            id,
            missing(&admitted, target, "idle-maintenance-supervisor"),
        )
        .await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        report_lockdown(&env, id, &card, status(&card, false)).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        assert!(matches!(
            command(action(&env, id).await),
            fac::mlx_device_action::Command::UpdateFirmware(_)
        ));
        publish(
            &env,
            id,
            observation(
                &admitted,
                target,
                FirmwareResult::Receipt(complete(&admitted, target).into()),
            ),
        )
        .await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        devices[0] = device(&card);
        inventory(&env, id, devices.clone()).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        report_lockdown(&env, id, &card, status(&card, false)).await;
        env.run_machine_state_controller_iteration_without_requeue()
            .await;
        assert_eq!(saved_baseline(&env, id).await.idle_update, Some(started));
        assert!(matches!(
            machine(&env, id).await.state.value,
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForPlatformConfiguration { .. }
            }
        ));

        env.run_machine_state_controller_iteration_until_state_condition(&id, 20, |m| matches!(
            m.current_state(), ManagedHostState::HostInit { machine_state: MachineState::WaitingForLockdown { lockdown_info } }
                if lockdown_info.state == model::machine::LockdownState::WaitForDPUUp
        )).await;
        host.network_configured(&env).await;
        env.run_machine_state_controller_iteration_until_state_matches(
            &id,
            30,
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForDiscovery,
            },
        )
        .await;
        assert!(matches!(
            action(&env, id).await,
            fac::Action::Rediscovery(_)
        ));
        host.host().discovery_completed().await;
        env.run_ib_fabric_monitor_iteration().await;
        crate::tests::common::api_fixtures::host::host_uefi_setup(&env, id).await;
        for _ in 0..40 {
            match machine(&env, id).await.state.value {
                ManagedHostState::HostInit {
                    machine_state: MachineState::Discovered { .. },
                } => break,
                ManagedHostState::HostInit {
                    machine_state: MachineState::WaitingForLockdown { .. },
                } => host.network_configured(&env).await,
                ManagedHostState::Validation {
                    validation_state:
                        ValidationState::MachineValidation {
                            machine_validation: MachineValidatingState::MachineValidating { .. },
                        },
                } => host.machine_validation_completed().await,
                _ => {}
            }
            env.run_machine_state_controller_iteration_without_requeue()
                .await;
        }
        host.host().reboot_completed().await;
        env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |m| {
            matches!(
                m.current_state(),
                ManagedHostState::HostInit {
                    machine_state: MachineState::CheckingNicFirmware { .. }
                }
            )
        })
        .await;
        inventory(&env, id, devices).await;
        env.run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
            .await;
        let completed = saved_baseline(&env, id).await;
        assert!(completed.idle_update.is_none());
        assert!(completed.initial_preparation.is_none());
        assert!(completed.writes.is_empty());
        assert_eq!(completed.cards.len(), 1);
        assert!(
            db::nic_firmware::idle::in_progress(&env.pool)
                .await
                .unwrap()
                .is_empty()
        );
        let status = recovery
            .api
            .get_nic_firmware_update_status(Request::new(forge::GetNicFirmwareUpdateStatusRequest {
                machine_id: Some(id.into()),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            status.state,
            forge::NicFirmwareUpdateState::NoRequest as i32
        );
        assert_eq!(status.verified_cards.len(), 1);
    })
    .await;
}
