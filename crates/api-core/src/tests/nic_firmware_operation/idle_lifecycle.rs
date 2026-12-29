// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! An admitted idle update keeps its reservation until the host is Ready again.

use carbide_utils::test_support::test_meter::TestMeter;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::{MachineValidatingState, ValidationState};
use rpc::forge::{
    GetNicFirmwareUpdateStatusRequest, NicFirmwareUpdateState, NicFirmwareUpdateStatus,
    RequestNicFirmwareUpdateRequest, UpdateInitiator,
};

use super::idle_allocation::{idle_update_candidate, preflight_idle_update};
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

/// Read the same persisted status an operator sees.
///
/// # Arguments
/// * `env` - API instance serving the status poll.
/// * `id` - Host whose current request and progress are being inspected.
pub(super) async fn update_status(env: &TestEnv, id: HostMachineId) -> NicFirmwareUpdateStatus {
    env.api
        .get_nic_firmware_update_status(Request::new(GetNicFirmwareUpdateStatusRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap()
        .into_inner()
}

/// Status reads one snapshot of host and DPU failures and explains why a
/// pending or reserved host can no longer make progress.
#[crate::sqlx_test]
async fn idle_status_reads_saved_failures_only_for_the_current_request(pool: sqlx::PgPool) {
    use model::machine::{FailureCause, FailureDetails, FailureSource, ReadyBootConfigState};
    use model::machine_boot_interface::MachineBootInterfaceTarget;

    let env = super::idle_preflight::idle_environment(pool).await;
    let host = super::idle_preflight::create_ready_host(&env).await;
    host.network_configured(&env).await;
    let id = *host.id;
    let request = || {
        env.api
            .request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
                machine_id: Some(id.into()),
            }))
    };
    request().await.unwrap();
    let dpu = host.dpu().id;
    // Contention is retryable. A committed failure on that same DPU requires recovery.
    let mut holder = env.db_txn().await;
    db::machine::lock_by_id_for_update(holder.as_mut(), &dpu.into())
        .await
        .unwrap();
    assert_eq!(request().await.unwrap_err().code(), Code::Unavailable);
    holder.commit().await.unwrap();
    record_cleanup_failure(&env, dpu.into(), "DPU cleanup failed").await;
    let rejected = request().await.unwrap_err();
    assert_eq!(rejected.code(), Code::FailedPrecondition);
    assert!(rejected.message().contains("recorded failure"));
    let pending = update_status(&env, id).await;
    assert_eq!(pending.state(), NicFirmwareUpdateState::Pending);
    assert_eq!(
        pending.diagnostic,
        Some(format!("{dpu}: Scout/NVMECleanFailed"))
    );

    // The in-flight poll must keep the host failure it saw in its snapshot
    // even if that failure is cleared before the host and DPU query runs.
    record_cleanup_failure(&env, id.into(), "host cleanup failed").await;
    let mut clearing = env.db_txn().await;
    sqlx::query("LOCK TABLE machines IN ACCESS EXCLUSIVE MODE")
        .execute(clearing.as_mut())
        .await
        .unwrap();
    let blocker = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(clearing.as_mut())
        .await
        .unwrap();
    let reading = update_status(&env, id);
    tokio::pin!(reading);
    pending_at(
        reading.as_mut(),
        &env.pool,
        blocker,
        "nic_firmware_idle_requested_by AS requested_by",
    )
    .await;
    db::machine::clear_failure_details(&id.into(), clearing.as_mut())
        .await
        .unwrap();
    clearing.commit().await.unwrap();
    assert_eq!(
        reading.await.diagnostic,
        Some(format!("{id}: Scout/NVMECleanFailed"))
    );
    assert_eq!(
        update_status(&env, id).await.diagnostic,
        Some(format!("{dpu}: Scout/NVMECleanFailed"))
    );

    let mut txn = env.db_txn().await;
    db::machine::clear_failure_details(&dpu.into(), txn.as_mut())
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let boot = |boot_config_state| ManagedHostState::BootConfiguring {
        desired_version: config_version::ConfigVersion::initial(),
        desired_boot_interface: MachineBootInterfaceTarget::MacOnly(
            "02:00:00:00:00:01".parse().unwrap(),
        ),
        post_lock_verification_retry_count: 0,
        boot_config_state,
    };
    for (request_state, state, diagnostic) in [
        // Preflight must wait while boot configuration owns the host.
        (
            NicFirmwareUpdateState::Pending,
            boot(ReadyBootConfigState::Prepare),
            "waiting for the host to return to Ready from BootConfiguring/Prepare".into(),
        ),
        // A terminal boot error explains what prevents the pending host from returning.
        (
            NicFirmwareUpdateState::Pending,
            boot(ReadyBootConfigState::Failed {
                failure: "boot order verification failed".into(),
            }),
            "boot order verification failed".into(),
        ),
        // A reserved host's failed state identifies the member that stopped progress.
        (
            NicFirmwareUpdateState::Started,
            ManagedHostState::Failed {
                machine_id: dpu.into(),
                retry_count: 0,
                details: FailureDetails {
                    cause: FailureCause::SpdmAttestationFailed {
                        err: "measurement mismatch".into(),
                    },
                    source: FailureSource::StateMachine,
                    failed_at: Utc::now(),
                },
            },
            format!("{dpu}: StateMachine/SpdmAttestationFailed: measurement mismatch"),
        ),
    ] {
        let mut txn = env.db_txn().await;
        if request_state == NicFirmwareUpdateState::Started {
            db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
                baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
            })
            .await
            .unwrap();
        }
        db::machine::update_state(&mut txn, &id, &state)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let saved = update_status(&env, id).await;
        assert_eq!(saved.state(), request_state);
        assert_eq!(saved.host_state, state.to_string());
        assert_eq!(saved.diagnostic, Some(diagnostic));
    }
}

/// Show the supervisor outcome and any independent lockdown or card error as
/// the controller reconciles the operation, only while that idle request exists.
#[crate::sqlx_test]
async fn idle_status_tracks_receipts_and_lockdown_recovery(pool: sqlx::PgPool) {
    let env = super::idle_preflight::idle_environment(pool).await;
    let host = super::idle_preflight::create_ready_host(&env).await;
    let id = *host.id;
    let dpu = host.dpu().id;
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // A terminal receipt clears the target diagnostic before the controller can consume it.
    let mut admitted = fixtures::operation();
    admitted.purpose = NicFirmwarePurpose::Baseline {
        continuation: NicFirmwareBaselineContinuation::InitialPreparation {
            skip_reboot_wait: true,
        },
    };
    admitted.phase = NicFirmwarePhase::UpdatingFirmware { target_index: 0 };
    admitted.targets[0].supervisor_instance_id = Some("idle-status-helper".into());
    let mut card_reset = admitted.clone();
    card_reset.options.activation = NicFirmwareActivation::CardReset {
        reset_level: 3,
        post_reset_verify_timeout_seconds: None,
        post_reset_verify_retry_interval_seconds: None,
    };
    let completed = FirmwareOperation {
        diagnostic: Some("supervisor finished".into()),
        ..complete(&admitted, &admitted.targets[0])
    };
    let failed = FirmwareOperation {
        operation_id: admitted.operation_id.clone(),
        state: FirmwareOperationState::Failed,
        phase: Some(FirmwareOperationPhase::Inspect),
        report: Default::default(),
        diagnostic: None,
    };
    for (operation, receipt, expected) in [
        // Host activation leaves reset to Core. A missing card reset is correct here.
        (&admitted, completed.clone(), "supervisor finished"),
        // The same receipt cannot prove a requested card reset, even with supervisor text.
        (
            &card_reset,
            completed,
            "completed firmware receipt lacks evidence for the requested update: supervisor finished",
        ),
        // Some supervisors only record the terminal receipt state.
        (&admitted, failed.clone(), "firmware receipt reports Failed"),
        // The supervisor text alone cannot tell the operator that intervention is required.
        (
            &admitted,
            FirmwareOperation {
                state: FirmwareOperationState::ManualIntervention,
                diagnostic: Some("device read timed out".into()),
                ..failed.clone()
            },
            "firmware receipt reports ManualIntervention: device read timed out",
        ),
        // A failure during inspection permits restoration, which can report the same device error.
        (
            &admitted,
            FirmwareOperation {
                diagnostic: Some("device read timed out".into()),
                ..failed
            },
            "firmware receipt reports Failed: device read timed out",
        ),
    ] {
        seed(&env, id, operation.clone()).await;
        publish(
            &env,
            id,
            observation(
                operation,
                &operation.targets[0],
                FirmwareResult::Receipt(receipt.into()),
            ),
        )
        .await;
        assert_eq!(
            update_status(&env, id).await.diagnostic.as_deref(),
            Some(expected)
        );
    }

    // Only the pending Scout result identifies this card diagnostic as a lockdown error.
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let NicFirmwarePhase::RestoringLockdown {
        failure: Some(reason),
        ..
    } = operation(&env, id).await.phase
    else {
        panic!("the failed firmware receipt must lead to lockdown restoration");
    };
    assert!(reason.ends_with("device read timed out"));
    report_lockdown(
        &env,
        id,
        &admitted.targets[0],
        LockdownResult::Error("device read timed out".into()),
    )
    .await;
    let restoring = update_status(&env, id).await;
    assert_eq!(restoring.phase.as_deref(), Some("RestoringLockdown"));
    assert_eq!(
        restoring.diagnostic,
        Some(format!("{reason} (lockdown: device read timed out)"))
    );
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let retry = operation(&env, id).await;
    assert!(retry.lockdown.result.is_none());
    assert_eq!(retry.lockdown.step, NicFirmwareLockdownStep::Observe);
    assert_eq!(
        retry.targets[0].diagnostic.as_deref(),
        Some("device read timed out")
    );
    assert_eq!(
        update_status(&env, id).await.diagnostic,
        Some(format!("{reason} (card: device read timed out)"))
    );

    // A DPU failure can start restoration with an earlier delivery error still on the card.
    let observing = fixtures::operation();
    seed(&env, id, observing.clone()).await;
    publish(
        &env,
        id,
        observation(
            &observing,
            &observing.targets[0],
            FirmwareResult::Error(pb::MlxDeviceUpdateFirmwareError {
                code: pb::MlxDeviceUpdateFirmwareErrorCode::Unavailable.into(),
                diagnostic: "helper connection interrupted".into(),
            }),
        ),
    )
    .await;
    record_cleanup_failure(&env, dpu.into(), "DPU cleanup failed").await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let restoring = update_status(&env, id).await;
    assert_eq!(restoring.phase.as_deref(), Some("RestoringLockdown"));
    assert!(
        restoring
            .diagnostic
            .unwrap()
            .contains("(card: helper connection interrupted)")
    );

    // A generic operation with its own controller outcome and no idle request must expose only host progress.
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| baseline.idle_update = None)
        .await
        .unwrap();
    db::machine::update_controller_state_outcome(
        txn.as_mut(),
        &id.into(),
        PersistentStateHandlerOutcome::Wait {
            reason: "waiting for supervisor".into(),
            source_ref: None,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let unrelated = update_status(&env, id).await;
    assert_eq!(unrelated.state(), NicFirmwareUpdateState::NoRequest);
    assert_eq!(
        unrelated.state_reason.unwrap().outcome_msg.as_deref(),
        Some("waiting for supervisor")
    );
    assert!(
        unrelated.operation_id.is_none()
            && unrelated.phase.is_none()
            && unrelated.diagnostic.is_none()
    );
}

/// An operator request uses the manager's preflight and retains its operation,
/// status and capacity slot through restart, verification and final Ready.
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
        let (mut host, installed) = idle_update_candidate(&env, &card).await;
        let id = *host.id;
        let requested = env
            .api
            .request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
                machine_id: Some(id.into()),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(requested.state(), NicFirmwareUpdateState::Pending);
        assert_eq!(requested.initiator, Some(UpdateInitiator::AdminCli.into()));
        assert!(requested.requested_at.is_some());
        assert!(requested.started_at.is_none());
        preflight_idle_update(&env, &manager, &host, &installed, &card).await;
        manager.run_single_iteration().await.unwrap();
        let admitted = operation(&env, id).await;
        let started = saved_baseline(&env, id).await;
        assert_eq!(started.idle_update, Some(NicFirmwareIdleUpdate::Started));
        assert_eq!(admitted.targets.len(), 1);
        // Once the manager reserves the host, another operator request cannot replace its frozen plan.
        let repeated = env.api.request_nic_firmware_update(Request::new(
            RequestNicFirmwareUpdateRequest { machine_id: Some(id.into()) },
        )).await.unwrap_err();
        assert_eq!(repeated.code(), Code::FailedPrecondition);
        assert!(repeated.message().contains("already reserved"));
        assert_eq!(operation(&env, id).await, admitted);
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
        let started_at = update_status(&env, id).await.started_at;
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
        let resumed = update_status(&recovery, id).await;
        assert_eq!(resumed.state(), NicFirmwareUpdateState::Started);
        assert_eq!(resumed.initiator, requested.initiator);
        assert_eq!(resumed.requested_at, requested.requested_at);
        assert_eq!(resumed.started_at, started_at);
        let queued_at = chrono::DateTime::<Utc>::try_from(requested.requested_at.unwrap()).unwrap();
        let reserved_at = chrono::DateTime::<Utc>::try_from(resumed.started_at.unwrap()).unwrap();
        assert!(reserved_at >= queued_at);
        assert_eq!(resumed.operation_id.as_ref(), Some(&admitted.operation_id));
        assert_eq!(resumed.phase, Some(admitted.phase.to_string()));
        assert_eq!(resumed.host_state, machine(&recovery, id).await.state.value.to_string());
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
        // Scout can record a delivery diagnostic and a DPU can fail before the next
        // controller pass. Both reports describe the same still-reserved request.
        publish(&recovery, id, observation(&admitted, target, FirmwareResult::Error(pb::MlxDeviceUpdateFirmwareError {
            code: pb::MlxDeviceUpdateFirmwareErrorCode::Unavailable.into(),
            diagnostic: "helper connection interrupted".into(),
        }))).await;
        let dpu = host.dpu().id;
        record_cleanup_failure(&recovery, dpu.into(), "DPU cleanup failed").await;
        let blocked = update_status(&recovery, id).await;
        assert_eq!(blocked.state(), NicFirmwareUpdateState::Started);
        assert_eq!(blocked.phase.as_deref(), Some("UpdatingFirmware"));
        assert_eq!(blocked.diagnostic, Some(format!("helper connection interrupted (recorded machine failure: {dpu}: Scout/NVMECleanFailed)")));
        let mut txn = recovery.db_txn().await;
        db::machine::clear_failure_details(&dpu.into(), txn.as_mut()).await.unwrap();
        txn.commit().await.unwrap();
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

        assert_eq!(update_status(&recovery, id).await.started_at, Some(reserved_at.into()));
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
        // The first qualification pass persists its reason for requiring fresh
        // inventory even though new admissions are disabled after restart.
        recovery.run_machine_state_controller_iteration_without_requeue().await;
        let qualifying = update_status(&recovery, id).await;
        assert_eq!(qualifying.state(), NicFirmwareUpdateState::Started);
        assert_eq!(qualifying.diagnostic.as_deref(), Some("waiting for verification of previously updated NICs"));
        inventory(&recovery, id, devices).await;
        contend_with_qualification(&recovery, &host).await.unwrap();
        recovery
            .run_machine_state_controller_iteration_until_state_matches(&id, 5, ManagedHostState::Ready)
            .await;
        let completed = saved_baseline(&recovery, id).await;
        assert!(completed.idle_update.is_none());
        assert!(completed.initial_preparation.is_none());
        assert!(completed.writes.is_empty());
        // The enablement check rejects a new request while saved status remains readable.
        let rejected = recovery.api.request_nic_firmware_update(Request::new(
            RequestNicFirmwareUpdateRequest { machine_id: Some(id.into()) },
        )).await.unwrap_err();
        assert_eq!(rejected.code(), Code::FailedPrecondition);
        assert!(rejected.message().contains("NIC firmware updates are disabled"));
        let status = update_status(&recovery, id).await;
        assert_eq!(status.state(), NicFirmwareUpdateState::NoRequest);
        assert!(status.initiator.is_none());
        assert!(status.requested_at.is_none());
        assert!(status.started_at.is_none());
        assert!(status.operation_id.is_none());
        assert!(status.phase.is_none());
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

/// A timed-out status read must stop waiting in PostgreSQL even if the operator
/// holds the machines table past the client deadline.
#[crate::sqlx_test]
async fn idle_status_releases_its_database_wait_before_retry(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    use std::time::Duration;

    use carbide_uuid::machine::{MachineIdSource, MachineType};
    use db::test_support::postgres::count_blocked_queries;

    let env = super::idle_preflight::idle_environment(pool).await;
    // Isolate the reader's site settings from the session holding the table lock.
    let readers = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(env.pool.connect_options().as_ref().clone())
        .await?;
    let api = crate::test_support::builder::TestApiBuilder::new(
        readers.clone(),
        env.api.common_pools.clone(),
        env.api.work_lock_manager_handle.clone(),
    )
    .with_runtime_config(env.config.clone())
    .build();
    let missing = MachineId::new(MachineIdSource::Tpm, [255; 32], MachineType::Host);
    let read = || {
        api.get_nic_firmware_update_status(Request::new(GetNicFirmwareUpdateStatusRequest {
            machine_id: Some(missing),
        }))
    };
    let mut lock = env.db_txn().await;
    sqlx::query("LOCK TABLE machines IN ACCESS EXCLUSIVE MODE")
        .execute(lock.as_mut())
        .await?;
    let blocker = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(lock.as_mut())
        .await?;

    for (statement_limit, lock_limit, expected, error_code) in [
        // With no site limit the RPC must install its own on the server.
        ("0", "0", Code::DeadlineExceeded, "NICO-API-504"),
        // A shorter site deadline fires in PostgreSQL before the outer RPC timer.
        ("1500ms", "0", Code::DeadlineExceeded, "NICO-API-504"),
        // PostgreSQL reports a lock timeout separately from a statement timeout.
        ("0", "1000ms", Code::Unavailable, "NICO-API-503"),
    ] {
        // A proactive disconnect check could mask a missing server-side timeout.
        sqlx::query(
            "SELECT set_config('statement_timeout', $1, false),
                    set_config('lock_timeout', $2, false),
                    set_config('client_connection_check_interval', '0', false)",
        )
        .bind(statement_limit)
        .bind(lock_limit)
        .execute(&readers)
        .await?;
        let request = read();
        tokio::pin!(request);
        let query = "nic_firmware_idle_requested_by AS requested_by";
        let waiting_pid = pending_at(request.as_mut(), &env.pool, blocker, query).await;
        let error = request.await.unwrap_err();
        assert_eq!(error.code(), expected);
        assert_eq!(error.metadata().get("nico-error-code").unwrap(), error_code);
        // A detached client can return before the server finishes cancelling.
        // Keep the lock held until the database itself reports no waiter.
        tokio::time::timeout(Duration::from_secs(3), async {
            while count_blocked_queries(&env.pool, blocker, query).await != 0 {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        if statement_limit != "0" || lock_limit != "0" {
            let recovered_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&readers)
                .await?;
            assert_eq!(
                recovered_pid, waiting_pid,
                "the shorter SQL limit ended the read"
            );
        }
    }
    lock.commit().await?;
    assert_eq!(read().await.unwrap_err().code(), Code::NotFound);
    assert_eq!(
        api.request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
            machine_id: Some(missing),
        }))
        .await
        .unwrap_err()
        .code(),
        Code::NotFound
    );
    Ok(())
}

/// Prost's present but empty machine ID must be rejected before either RPC
/// turns it into a database lookup for its synthetic host ID.
#[crate::sqlx_test]
async fn idle_operator_rpcs_reject_an_empty_wire_host_id(pool: sqlx::PgPool) -> eyre::Result<()> {
    use prost::Message as _;

    let env = super::idle_preflight::idle_environment(pool).await;
    // Both requests encode machine_id as length-delimited field 1.
    let wire = &[0x0a, 0][..];
    let request = RequestNicFirmwareUpdateRequest::decode(wire)?;
    let status = GetNicFirmwareUpdateStatusRequest::decode(wire)?;
    assert!(request.machine_id.is_some() && status.machine_id.is_some());
    assert_eq!(
        env.api
            .request_nic_firmware_update(Request::new(request))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    assert_eq!(
        env.api
            .get_nic_firmware_update_status(Request::new(status))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    Ok(())
}
