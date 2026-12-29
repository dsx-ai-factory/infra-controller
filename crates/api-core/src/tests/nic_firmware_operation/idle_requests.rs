// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Accepted lifecycle requests take precedence over read-only idle preparation.

use std::time::Duration;

use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
use model::machine::{BomValidating, MachineValidatingState, ValidationState};
use rpc::forge;
use tokio::time::timeout;

use super::idle_allocation::prepared_idle_update;
use super::idle_preflight::idle_environment;
use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::tests::common::postgres::pending_at;

/// Construct an updater on the fixture's database, site policy, and work lease.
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

/// Reopen the existing target's read, giving its delayed response a current
/// correlation revision without repeating inventory and profile setup.
///
/// # Arguments
/// * `env` - Core instance that serves the authenticated Scout poll.
/// * `id` - Ready host whose first target loses its saved lockdown result
///   before the fixture advances the Ready revision.
async fn request_status(env: &TestEnv, id: HostMachineId) -> fac::MlxDeviceLockdown {
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut baseline.idle_update
        else {
            panic!("expected prepared idle work");
        };
        preparation.targets[0].lockdown = None;
        preparation.diagnostic = None;
    })
    .await
    .unwrap();
    db::machine::update_state(&mut txn, &id, &ManagedHostState::Ready)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    lockdown_action(env, id).await
}

/// Clearing a DPU reprovision request while Redfish is accepting its restart
/// must leave the Ready iteration free to commit its hardware evidence.
#[crate::sqlx_test]
async fn idle_operator_request_yields_to_in_flight_dpu_restart(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    use forge::dpu_reprovisioning_request::Mode;

    let mut config = super::idle_preflight::idle_config();
    config.power_manager_options.enabled = false;
    config.dpf.enabled = false;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let host = super::idle_preflight::create_ready_host(&env).await;
    host.network_configured(&env).await;
    let id = *host.id;
    let dpu = host.dpu();
    let bmc = dpu.bmc_ip(&env.pool).await.unwrap().to_string();
    host.mark_machine_for_updates().await;
    dpu.trigger_dpu_reprovisioning(Mode::Set, false).await;
    let before = env.redfish_sim.timepoint();
    let started = Utc::now();
    let restart = SystemPowerControl::ForceRestart;
    let (entered, resume) = env.redfish_sim.pause_next_power_action(&bmc, restart);
    let controller = env.run_machine_state_controller_iteration_without_requeue();
    tokio::pin!(controller);
    tokio::select! {
        _ = &mut controller => panic!("the controller must send the DPU restart"),
        result = timeout(Duration::from_secs(15), entered) => result??,
    }
    // The ordinary eligibility snapshot now looks idle, but the controller
    // still owns its queue entry and the transition following this restart.
    dpu.trigger_dpu_reprovisioning(Mode::Clear, false).await;
    remove_health_report_entry(&env, &id.into(), "host-update".into()).await;
    let snapshot = host.snapshot(&mut env.db_reader()).await;
    assert!(snapshot.is_usable_as_instance(false).is_ok());
    let rejected = env
        .api
        .request_nic_firmware_update(Request::new(forge::RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap_err();
    assert_eq!(rejected.code(), Code::Unavailable);
    assert!(rejected.message().contains("state controller"));
    assert_eq!(
        machine(&env, id).await.current_version(),
        snapshot.host_snapshot.state.version
    );
    assert!(saved_baseline(&env, id).await.idle_update.is_none());

    resume
        .send(())
        .expect("the controller is waiting for the simulated BMC");
    controller.await;
    assert!(
        env.redfish_sim
            .actions_since(&before)
            .for_host(&bmc)
            .contains(&RedfishSimAction::Power(restart))
    );
    assert!(matches!(
        machine(&env, id).await.current_state(),
        ManagedHostState::DPUReprovision { .. }
    ));
    let saved = dpu
        .db_machine(&env.pool)
        .await
        .status
        .last_reboot_requested
        .unwrap();
    assert!(saved.time >= started);
    assert_eq!(saved.restart_verified, Some(false));
    Ok(())
}

/// A Ready host can have an unsettled admin dispatch or a reboot still awaiting verification.
#[crate::sqlx_test]
async fn idle_operator_request_waits_for_outstanding_hardware_work(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    use model::hardware_dispatch::{HardwareDispatchOwner, MlxAdminCommand};

    let env = idle_environment(pool).await;
    let host = super::idle_preflight::create_ready_host(&env).await;
    host.network_configured(&env).await;
    let id = *host.id;
    let version = machine(&env, id).await.current_version();
    let request = || {
        env.api
            .request_nic_firmware_update(Request::new(forge::RequestNicFirmwareUpdateRequest {
                machine_id: Some(id.into()),
            }))
    };
    let assert_blocked = async |case: &str| {
        let rejected = request().await.unwrap_err();
        assert_eq!(rejected.code(), Code::FailedPrecondition, "{case}");
        assert!(
            rejected.message().contains("hardware work"),
            "{case}: {rejected}"
        );
        assert!(
            saved_baseline(&env, id).await.idle_update.is_none(),
            "{case}"
        );
        assert_eq!(machine(&env, id).await.current_version(), version, "{case}");
    };

    // A command sent outside the state controller can still own a Ready host.
    let owner = HardwareDispatchOwner::MlxAdmin {
        machine_id: id.into(),
        command: MlxAdminCommand::ConfigSet,
    };
    let token = uuid::Uuid::new_v4();
    let mut txn = env.db_txn().await;
    assert_eq!(
        db::hardware_dispatch::begin(&mut txn, token, &owner).await?,
        Some(id)
    );
    txn.commit().await?;
    assert_blocked("unsettled MLX command").await;
    let mut txn = env.db_txn().await;
    assert!(db::hardware_dispatch::settle(&mut txn, id, token, &owner).await?);
    txn.commit().await?;

    // Verify each reboot before recording the next so each refusal has one cause.
    for (case, machine_id) in [
        ("host reboot", id.into()),
        ("DPU reboot", host.dpu().id.into()),
    ] {
        let reboot = MachineLastRebootRequested {
            time: Utc::now(),
            mode: MachineLastRebootRequestedMode::Reboot,
            restart_verified: Some(false),
            verification_attempts: Some(0),
        };
        let mut txn = env.db_txn().await;
        db::machine::record_reboot_request(&machine_id, txn.as_mut(), &reboot).await?;
        txn.commit().await?;
        assert_blocked(case).await;
        let mut txn = env.db_txn().await;
        assert_eq!(
            db::machine::update_restart_verification_status(
                &machine_id,
                reboot,
                Some(true),
                1,
                &mut txn
            )
            .await?,
            db::ConditionalWrite::Applied(()),
            "{case}"
        );
        txn.commit().await?;
    }
    assert_eq!(
        request().await?.into_inner().state(),
        forge::NicFirmwareUpdateState::Pending
    );
    Ok(())
}

/// A request must release its locks and healthy pool connection after contention,
/// and a failed commit must roll back both the request and the Scout revisions.
#[crate::sqlx_test]
async fn idle_operator_request_rolls_back_before_retry(pool: sqlx::PgPool) -> eyre::Result<()> {
    let env = idle_environment(pool).await;
    let host = super::idle_preflight::create_ready_host(&env).await;
    host.network_configured(&env).await;
    let id = *host.id;
    let host_version = machine(&env, id).await.current_version();
    let dpu_version = host.dpu().db_machine(&env.pool).await.current_version();
    // A single connection exposes unnecessary disconnects on ordinary rejection.
    let single_connection_api = |options: sqlx::postgres::PgPoolOptions| {
        let pool = options
            .max_connections(1)
            .connect_lazy_with(env.pool.connect_options().as_ref().clone());
        crate::test_support::builder::TestApiBuilder::new(
            pool,
            env.api.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .with_runtime_config(env.config.clone())
        .build()
    };
    let options = sqlx::postgres::PgPoolOptions::new();
    let api = single_connection_api(options.clone().acquire_timeout(Duration::from_secs(2)));
    let default_checkout = single_connection_api(options);
    let message = || {
        Request::new(forge::RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        })
    };
    let request = || api.request_nic_firmware_update(message());
    let backend =
        || sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()").fetch_one(api.pg_pool());
    let original_backend = backend().await?;
    for (case, service, limit) in [
        // A shorter SQLx checkout limit must produce the public deadline error.
        ("pool deadline", &api, Duration::from_secs(2)),
        // Default SQLx waits longer than the RPC, so Core must enforce five seconds.
        ("RPC deadline", &default_checkout, Duration::from_secs(5)),
    ] {
        let _held = service.pg_pool().acquire().await?;
        tokio::time::pause();
        let waiting = service.request_nic_firmware_update(message());
        tokio::pin!(waiting);
        assert!(futures::poll!(waiting.as_mut()).is_pending(), "{case}");
        tokio::time::advance(limit - Duration::from_millis(100)).await;
        assert!(futures::poll!(waiting.as_mut()).is_pending(), "{case}");
        tokio::time::advance(Duration::from_millis(200)).await;
        tokio::time::resume();
        let std::task::Poll::Ready(Err(deadline)) = futures::poll!(waiting.as_mut()) else {
            panic!("{case} must expire while the only connection is still checked out");
        };
        assert_eq!(deadline.code(), Code::DeadlineExceeded, "{case}");
        assert!(deadline.message().contains("read status"), "{case}");
        assert_eq!(
            deadline.metadata().get("nico-error-code").unwrap(),
            "NICO-API-504",
            "{case}"
        );
    }

    let mut replacement = env.db_txn().await;
    sqlx::query("LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE")
        .execute(replacement.as_mut())
        .await?;
    let busy = request().await.unwrap_err();
    assert_eq!(busy.code(), Code::Unavailable);
    assert!(busy.message().contains("SKU replacement"));
    assert!(db::machine::try_lock_by_id_for_update(replacement.as_mut(), &id.into()).await?);
    replacement.commit().await?;
    assert_eq!(backend().await?, original_backend);

    for hold_history in [true, false] {
        // Both controller history and the host row can be held independently.
        let mut holder = env.db_txn().await;
        if hold_history {
            db::machine::lock_machine_state_history(holder.as_mut(), &id.into()).await?;
        } else {
            db::machine::lock_by_id_for_update(holder.as_mut(), &id.into()).await?;
        }
        let busy = request().await.unwrap_err();
        assert_eq!(busy.code(), Code::Unavailable);
        assert!(busy.message().contains("host is busy"));
        // SKU replacement can proceed before the busy host is released.
        sqlx::query("LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE NOWAIT")
            .execute(holder.as_mut())
            .await?;
        assert!(db::machine::try_lock_machine_state_history(holder.as_mut(), &id.into()).await?);
        holder.commit().await?;
    }
    assert!(saved_baseline(&env, id).await.idle_update.is_none());
    assert_eq!(machine(&env, id).await.current_version(), host_version);
    assert_eq!(backend().await?, original_backend);

    // The first history INSERT follows the Pending and operator attribution writes.
    // Cancel the RPC while PostgreSQL is waiting there, before it can reach COMMIT.
    let mut history = env.db_txn().await;
    sqlx::query("LOCK TABLE machine_state_history IN SHARE MODE")
        .execute(history.as_mut())
        .await?;
    let blocker = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(history.as_mut())
        .await?;
    {
        let interrupted = request();
        tokio::pin!(interrupted);
        let writer = pending_at(
            interrupted.as_mut(),
            &env.pool,
            blocker,
            "INSERT INTO machine_state_history",
        )
        .await;
        assert_eq!(writer, original_backend);
    }
    assert_ne!(backend().await?, original_backend);

    // Keep the history INSERT blocked until a separate connection takes the
    // host lock. Releasing history first could let the abandoned writer finish.
    timeout(
        Duration::from_secs(15),
        db::machine::lock_by_id_for_update(&mut *env.pool.acquire().await?, &id.into()),
    )
    .await??;
    history.commit().await?;
    let assert_unchanged = async || -> eyre::Result<()> {
        let saved = db::nic_firmware::idle::read_request(&env.pool, id)
            .await?
            .unwrap();
        assert!(saved.idle_update.is_none() && saved.requested_by.is_none());
        assert!(saved.requested_at.is_none() && saved.started_at.is_none());
        assert_eq!(machine(&env, id).await.current_version(), host_version);
        assert_eq!(
            host.dpu().db_machine(&env.pool).await.current_version(),
            dpu_version
        );
        Ok(())
    };
    assert_unchanged().await?;

    // Reject COMMIT after Pending, attribution and both revisions have been written.
    sqlx::raw_sql("CREATE TABLE test_allowed_request_sources (source machine_pending_action_actor PRIMARY KEY);
                   ALTER TABLE machines ADD CONSTRAINT test_request_source
                   FOREIGN KEY (nic_firmware_idle_requested_by) REFERENCES test_allowed_request_sources
                   DEFERRABLE INITIALLY DEFERRED").execute(&env.pool).await?;
    let rejected = request().await.unwrap_err();
    let source = std::error::Error::source(&rejected)
        .unwrap()
        .downcast_ref::<crate::errors::CarbideErrorWithLocation>()
        .unwrap();
    let crate::errors::CarbideError::DBError(error) = &source.error else {
        panic!("the deferred request write must reach commit: {source:?}");
    };
    assert_eq!(
        error.source.as_database_error().unwrap().constraint(),
        Some("test_request_source")
    );
    assert_unchanged().await?;
    sqlx::query("INSERT INTO test_allowed_request_sources VALUES ($1)")
        .bind(model::machine_pending_action::MachinePendingActionActor::AdminCli)
        .execute(&env.pool)
        .await?;
    let queued = request().await?.into_inner();
    assert_eq!(queued.state(), forge::NicFirmwareUpdateState::Pending);
    assert_eq!(
        queued.initiator,
        Some(forge::UpdateInitiator::AdminCli.into())
    );
    assert!(queued.requested_at.is_some());
    assert!(queued.started_at.is_none());
    assert_eq!(super::idle_lifecycle::update_status(&env, id).await, queued);
    let queued_version = machine(&env, id).await.current_version();
    assert_ne!(queued_version, host_version);
    assert_eq!(
        host.dpu().db_machine(&env.pool).await.current_version(),
        queued_version
    );
    Ok(())
}

/// Neither a valid status reply nor a new inventory assessment may consume the
/// timestamp that makes an acknowledged SKU verification visible to the controller.
#[crate::sqlx_test]
async fn idle_preflight_preserves_requested_sku_verification(pool: sqlx::PgPool) {
    let env = idle_environment(pool.clone()).await;
    let updater = manager(&env);
    let target = fixtures::target();
    let (host, _) = prepared_idle_update(&env, &updater, target.clone()).await;
    let id = *host.id;

    // Install a real SKU without requesting verification until the status read
    // is in flight. Enable BOM handling in a fresh Core context over the same DB.
    let mut txn = env.db_txn().await;
    let mut sku = db::sku::generate_sku_from_machine(txn.as_mut(), &id.into())
        .await
        .unwrap();
    sku.id = "idle-request-sku".into();
    db::sku::create(&mut txn, &sku).await.unwrap();
    db::machine::assign_sku(&mut txn, &id.into(), &sku.id)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let mut config = (*env.config).clone();
    config.bom_validation.enabled = true;
    let recovery = create_test_env_with_overrides(
        pool,
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..TestEnvOverrides::no_network_segments()
        },
    )
    .await;
    let request = request_status(&recovery, id).await;
    recovery
        .api
        .verify_sku_for_machine(Request::new(id.into()))
        .await
        .unwrap();
    let requested = machine(&recovery, id).await;
    assert!(requested.is_sku_verification_requested());
    assert_eq!(
        request.controller_state_version,
        requested.current_version().to_string()
    );
    let before = saved_baseline(&recovery, id).await;
    publish(
        &recovery,
        id,
        lockdown_observation(&request, &target, status(&target, false)),
    )
    .await;
    assert_eq!(saved_baseline(&recovery, id).await, before);
    assert_eq!(
        machine(&recovery, id).await.current_version(),
        requested.current_version()
    );

    // A replacement collection would normally advance preparation's revision.
    // Keep the accepted request ahead of that writer as well as the status writer.
    let devices = requested
        .status
        .mlx_device_observation
        .as_ref()
        .unwrap()
        .devices
        .iter()
        .cloned()
        .map(Into::into)
        .collect();
    inventory(&recovery, id, devices).await;
    manager(&recovery).run_single_iteration().await.unwrap();
    let deferred = machine(&recovery, id).await;
    assert_eq!(deferred.current_version(), requested.current_version());
    assert_eq!(
        deferred.status.hw_sku.as_ref().unwrap().verify_request_time,
        requested
            .status
            .hw_sku
            .as_ref()
            .unwrap()
            .verify_request_time,
    );
    assert!(deferred.is_sku_verification_requested());
    let mut retained = saved_baseline(&recovery, id).await;
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut retained.idle_update else {
        panic!("SKU verification must leave idle work unreserved");
    };
    // A scheduling diagnostic may change; the collected evidence must not.
    preparation.diagnostic = None;
    assert_eq!(retained, before);

    recovery
        .run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        machine(&recovery, id).await.current_state(),
        ManagedHostState::BomValidating {
            bom_validating_state: BomValidating::UpdatingInventory(_),
        }
    ));
}

/// A DPU UEFI rotation requested after preflight takes precedence at reservation.
/// Clearing it lets the manager admit the same prepared firmware without a new report.
#[crate::sqlx_test]
async fn idle_admission_yields_to_requested_dpu_uefi_rotation(pool: sqlx::PgPool) {
    use forge::uefi_credential_rotation_request::Mode;

    let env = idle_environment(pool).await;
    let updater = manager(&env);
    let (host, _) = prepared_idle_update(&env, &updater, fixtures::target()).await;
    let id = *host.id;
    let dpu = host.dpu();
    let request = |mode: Mode| {
        Request::new(forge::UefiCredentialRotationRequest {
            machine_id: Some(dpu.id.into()),
            bmc_mac: None,
            mode: mode.into(),
        })
    };

    // Pause after the manager selects its prepared candidate. Only the locked
    // reservation check can see a request accepted on the DPU row from here.
    let mut blocker = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(blocker.as_mut())
        .await
        .unwrap();
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();
    let pass = updater.run_single_iteration();
    tokio::pin!(pass);
    pending_at(
        pass.as_mut(),
        &env.pool,
        pid,
        "SELECT pg_advisory_xact_lock(",
    )
    .await;
    let pending = saved_baseline(&env, id).await;
    env.api
        .trigger_uefi_credential_rotation(request(Mode::Set))
        .await
        .unwrap();
    blocker.commit().await.unwrap();
    pass.await.unwrap();

    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    assert!(
        dpu.db_machine(&env.pool)
            .await
            .uefi_credential_rotation_requested
    );
    assert_eq!(saved_baseline(&env, id).await, pending);

    env.api
        .trigger_uefi_credential_rotation(request(Mode::Clear))
        .await
        .unwrap();
    updater.run_single_iteration().await.unwrap();
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = pending.idle_update else {
        panic!("the manager must retain the prepared request while rotation is pending");
    };
    assert_eq!(
        operation(&env, id).await.targets[0].resolution,
        preparation.targets[0].resolution
    );
}

/// A validation request accepted after preparation must still win the locked
/// reservation check, preserving its real run for the ordinary controller.
#[crate::sqlx_test]
async fn idle_admission_yields_to_accepted_machine_validation(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let updater = manager(&env);
    let (host, _) = prepared_idle_update(&env, &updater, fixtures::target()).await;
    let id = *host.id;
    let mut blocker = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(blocker.as_mut())
        .await
        .unwrap();
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();
    let pass = updater.run_single_iteration();
    tokio::pin!(pass);
    pending_at(
        pass.as_mut(),
        &env.pool,
        blocker_pid,
        "SELECT pg_advisory_xact_lock(",
    )
    .await;
    let pending = saved_baseline(&env, id).await;
    env.api
        .on_demand_machine_validation(Request::new(forge::MachineValidationOnDemandRequest {
            machine_id: Some(id.into()),
            action: forge::machine_validation_on_demand_request::Action::Start.into(),
            tags: Vec::new(),
            allowed_tests: Vec::new(),
            run_unverfied_tests: false,
            contexts: Vec::new(),
        }))
        .await
        .unwrap();
    let accepted = machine(&env, id).await;
    let run_id = accepted.on_demand_machine_validation_id.unwrap();
    assert_eq!(accepted.on_demand_machine_validation_request, Some(true));
    let conflict = env
        .api
        .request_nic_firmware_update(Request::new(forge::RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), Code::FailedPrecondition);
    assert!(
        conflict
            .message()
            .contains("waiting for on-demand machine validation")
    );
    blocker.commit().await.unwrap();
    pass.await.unwrap();
    let deferred = machine(&env, id).await;
    assert_eq!(deferred.current_state(), &ManagedHostState::Ready);
    assert_eq!(deferred.current_version(), accepted.current_version());
    assert_eq!(deferred.on_demand_machine_validation_id, Some(run_id));
    assert_eq!(deferred.on_demand_machine_validation_request, Some(true));
    assert_eq!(saved_baseline(&env, id).await, pending);
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        machine(&env, id).await.current_state(),
        ManagedHostState::Validation {
            validation_state: ValidationState::MachineValidation {
                machine_validation: MachineValidatingState::RebootHost { validation_id },
            },
        } if *validation_id == run_id
    ));
}

/// An accepted DPU reprovision suppresses new idle reads and prevents the
/// preceding read's reply from changing the revision used for the DPU restart.
#[crate::sqlx_test]
async fn idle_preflight_yields_to_queued_dpu_reprovision(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let updater = manager(&env);
    let target = fixtures::target();
    let (host, _) = prepared_idle_update(&env, &updater, target.clone()).await;
    let id = *host.id;
    let request = request_status(&env, id).await;
    host.mark_machine_for_updates().await;
    host.dpu()
        .trigger_dpu_reprovisioning(forge::dpu_reprovisioning_request::Mode::Set, false)
        .await;
    // Remove the admission alert so a generic health guard cannot hide a missing
    // queued-request check. The accepted DPU request remains the only blocker.
    remove_health_report_entry(&env, &id.into(), "host-update".into()).await;
    let before = machine(&env, id).await;
    let pending = saved_baseline(&env, id).await;
    let queued = host
        .dpu()
        .db_machine(&env.pool)
        .await
        .reprovision_requested
        .unwrap();
    assert!(queued.started_at.is_none());
    assert_eq!(action(&env, id).await, fac::Action::noop());
    publish(
        &env,
        id,
        lockdown_observation(&request, &target, status(&target, false)),
    )
    .await;
    assert_eq!(
        machine(&env, id).await.current_version(),
        before.current_version()
    );
    assert_eq!(saved_baseline(&env, id).await, pending);
    let before_restart = host
        .dpu()
        .db_machine(&env.pool)
        .await
        .status
        .last_reboot_requested;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let dpu = host.dpu().db_machine(&env.pool).await;
    assert!(matches!(
        machine(&env, id).await.current_state(),
        ManagedHostState::DPUReprovision { .. }
    ));
    assert!(
        dpu.reprovision_requested
            .as_ref()
            .unwrap()
            .started_at
            .is_some()
    );
    assert_ne!(dpu.status.last_reboot_requested, before_restart);
    // The DPU start owns the slot. It discards pre-restart NIC qualification
    // so the later handoff requires fresh Scout inventory.
    assert_eq!(
        saved_baseline(&env, id).await,
        NicFirmwareBaseline {
            idle_update: Some(NicFirmwareIdleUpdate::Started),
            initial_preparation: Some(InitialNicFirmwareStage::Requalifying {
                cards: Vec::new(),
                submitted: Vec::new(),
            }),
            ..pending
        }
    );
}

/// A held DPU row defers both a new handout and an in-flight status reply.
/// The same read can resume after contention, and allocation can withdraw it.
#[crate::sqlx_test]
async fn idle_status_defers_busy_dpu_and_releases_host(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let updater = manager(&env);
    let target = fixtures::target();
    let (host, _) = prepared_idle_update(&env, &updater, target.clone()).await;
    let id = *host.id;
    let request = request_status(&env, id).await;
    let pending = saved_baseline(&env, id).await;
    let before = machine(&env, id).await;
    let mut gate = env.db_txn().await;
    db::machine::lock_by_id_for_update(gate.as_mut(), &host.dpu().id.into())
        .await
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), action(&env, id))
            .await
            .expect("Ready poll must defer while the DPU row is held"),
        fac::Action::noop()
    );
    timeout(
        Duration::from_secs(5),
        publish(
            &env,
            id,
            lockdown_observation(&request, &target, status(&target, false)),
        ),
    )
    .await
    .expect("Ready status must defer while the DPU row is held");
    assert_eq!(saved_baseline(&env, id).await, pending);
    assert_eq!(
        machine(&env, id).await.current_version(),
        before.current_version()
    );
    gate.rollback().await.unwrap();
    // The deferred status RPC queues rollback of its own history and host
    // locks. Begin the retry only after those locks are available again.
    let mut settled = env.db_txn().await;
    assert_eq!(
        db::machine::lock_controller_state(&mut settled, &id, before.current_version())
            .await
            .unwrap(),
        db::ConditionalWrite::Applied(())
    );
    settled.rollback().await.unwrap();
    assert_eq!(lockdown_action(&env, id).await, request);
    publish(
        &env,
        id,
        lockdown_observation(&request, &target, status(&target, false)),
    )
    .await;
    let after = machine(&env, id).await;
    assert_ne!(after.current_version(), before.current_version());
    let saved = saved_baseline(&env, id).await;
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = saved.idle_update else {
        panic!("successful status must leave the update pending");
    };
    assert_eq!(
        preparation.targets[0].lockdown,
        Some(NicFirmwareLockdownStatus::Unlocked)
    );

    // Another busy read must release the host even while the DPU stays locked,
    // allowing allocation to withdraw Pending through the public API.
    let request = request_status(&env, id).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    let mut gate = env.db_txn().await;
    db::machine::lock_by_id_for_update(gate.as_mut(), &host.dpu().id.into())
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        publish(
            &env,
            id,
            lockdown_observation(&request, &target, status(&target, false)),
        )
        .await;
        allocate_owner(&env, &host, segment).await;
    })
    .await
    .expect("a deferred Ready reply must release the host for allocation");
    assert!(saved_baseline(&env, id).await.idle_update.is_none());
    gate.rollback().await.unwrap();
}

/// Idle admission waits for a DPF release checking DPU currency and for a
/// claimed DPF worker that may still be releasing a provisioning hold.
#[crate::sqlx_test]
async fn idle_reservation_yields_to_outstanding_dpu_service_sync(pool: sqlx::PgPool) {
    use std::sync::Arc;

    use carbide_machine_controller::dpf::MockDpfOperations;
    use carbide_machine_controller::io::MachineStateControllerIO;
    use model::machine_pending_action::MachinePendingActionKind::DpuServiceSync;
    use state_controller::controller::db::{
        acquire_queued_objects, delete_queued_objects, queue_objects,
    };
    use state_controller::io::StateControllerIO;

    use crate::test_support::builder::TestApiBuilder;

    let env = idle_environment(pool).await;
    let updater = manager(&env);
    let (host, _) = prepared_idle_update(&env, &updater, fixtures::target()).await;
    let id = *host.id;

    let (entered, checking) = tokio::sync::oneshot::channel();
    let (resume, permission) = std::sync::mpsc::channel();
    let (observed_hold, mut hold_for_check) = tokio::sync::oneshot::channel();
    let (checked_currency, mut currency_for_patch) = tokio::sync::oneshot::channel();
    let mut dpf = MockDpfOperations::new();
    let hold = carbide_dpf::DpfResourcePreconditions {
        uid: "nic-admission-hold".into(),
        resource_version: "1".into(),
    };
    let observed = hold.clone();
    dpf.expect_observe_maintenance_hold()
        .once()
        .return_once(move |_| {
            observed_hold.send(()).unwrap();
            Ok(Some(observed))
        });
    dpf.expect_is_dpu_outdated().once().return_once(move |_| {
        hold_for_check
            .try_recv()
            .expect("currency check must cover the observed hold");
        entered.send(()).unwrap();
        permission.recv_timeout(Duration::from_secs(15)).unwrap();
        checked_currency.send(()).unwrap();
        Ok(false)
    });
    dpf.expect_release_observed_maintenance_hold()
        .once()
        .return_once(move |_, current| {
            currency_for_patch
                .try_recv()
                .expect("release requires a completed currency check");
            assert_eq!(current, &hold);
            Ok(())
        });
    let admin = TestApiBuilder::new(
        env.pool.clone(),
        env.api.common_pools.clone(),
        env.api.work_lock_manager_handle.clone(),
    )
    .with_dpf_sdk(Arc::new(dpf))
    .build();

    // Hold the manager after candidate selection, before its final host lock,
    // so an early eligibility check alone cannot pass this test.
    let mut gate = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(gate.as_mut())
        .await
        .unwrap();
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await
        .unwrap();
    let pass = updater.run_single_iteration();
    tokio::pin!(pass);
    let admission_pid = pending_at(
        pass.as_mut(),
        &env.pool,
        pid,
        "SELECT pg_advisory_xact_lock(",
    )
    .await;
    let pending = saved_baseline(&env, id).await;
    let requested = db::machine_pending_action::request(
        &mut env.pool.acquire().await.unwrap(),
        &id,
        DpuServiceSync,
    )
    .await
    .unwrap();
    // The mock's synchronous currency callback runs on a blocking worker so
    // the SQLx test runtime can drive the manager while the DPF read is open.
    let request = Request::new(forge::ReleaseDpuServiceSyncHoldRequest {
        target: Some(
            forge::release_dpu_service_sync_hold_request::Target::MachineIds(
                ::rpc::common::HostMachineIdList {
                    machine_ids: vec![id],
                },
            ),
        ),
    });
    let release = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current().block_on(admin.release_dpu_service_sync_hold(request))
    });
    timeout(Duration::from_secs(10), checking)
        .await
        .unwrap()
        .unwrap();
    // A statement timeout while the admin reached DPF would also leave Ready
    // unchanged. Verify admission is still waiting when we let it proceed.
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT $1 = ANY(pg_blocking_pids($2))")
            .bind(pid)
            .bind(admission_pid)
            .fetch_one(gate.as_mut())
            .await
            .unwrap()
    );
    gate.commit().await.unwrap();
    pass.await.unwrap();
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    assert_eq!(saved_baseline(&env, id).await, pending);
    assert_eq!(
        db::machine_pending_action::find_outstanding_by_machine_ids(
            &env.pool,
            DpuServiceSync,
            &[id]
        )
        .await
        .unwrap(),
        vec![requested]
    );

    resume.send(()).unwrap();
    let result = release.await.unwrap().unwrap().into_inner();
    assert_eq!(
        result.results[0].status(),
        forge::DpuServiceSyncReleaseStatus::Released
    );
    // Provisioning can still own a queue entry after the service hold is gone.
    // With power management off, only the DPF worker can keep this host Ready.
    assert!(!env.config.power_manager_options.enabled);
    assert!(
        !db::machine_pending_action::is_outstanding(&env.pool, &id, DpuServiceSync)
            .await
            .unwrap()
    );
    let table = MachineStateControllerIO::DB_QUEUED_OBJECTS_TABLE_NAME;
    let queued = [id.to_string()];
    let worker = "dpf-provisioner";
    let mut txn = env.db_txn().await;
    db::machine::mark_machine_ingestion_done_with_dpf(txn.as_mut(), &id)
        .await
        .unwrap();
    queue_objects(txn.as_mut(), table, &queued).await.unwrap();
    let claimed = acquire_queued_objects(txn.as_mut(), table, 1, worker, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(claimed[0].object_id, queued[0]);
    txn.commit().await.unwrap();
    updater.run_single_iteration().await.unwrap();
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    assert_eq!(saved_baseline(&env, id).await, pending);
    assert_eq!(
        delete_queued_objects(
            &mut env.pool.acquire().await.unwrap(),
            table,
            &queued,
            worker
        )
        .await
        .unwrap(),
        1
    );

    updater.run_single_iteration().await.unwrap();
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = pending.idle_update else {
        panic!("the host must retain its qualified NIC request while DPF owns the hold");
    };
    let admitted = operation(&env, id).await;
    assert_eq!(
        admitted.targets[0].resolution,
        preparation.targets[0].resolution
    );
    assert_eq!(
        saved_baseline(&env, id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    );
}

/// A prepared host needs recent Scout contact and current SiteCache support
/// before taking a slot. A returning Scout must collect fresh evidence.
#[crate::sqlx_test]
async fn idle_site_cache_reservation_rechecks_scout_contact_and_capability(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let (host, approved) = prepared_idle_update(&env, &manager(&env), fixtures::target()).await;
    let id = *host.id;
    // A Scout that prepared a Direct update can still be running when the
    // manager switches to SiteCache on the same database.
    let mut config = (*env.config).clone();
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::SiteCache;
    let cache = env.restart_with_config(config).await;
    let manager = manager(&cache);
    manager.run_single_iteration().await.unwrap();
    assert!(matches!(
        saved_baseline(&env, id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { scout: Some(scout), .. }) if !scout.site_cache_supported
    ));

    // Let a capable Scout qualify, then expire its heartbeat after the
    // manager selected it and before the locked reservation can read it.
    assert_eq!(
        action_with_site_cache_support(&cache, id, true).await,
        fac::Action::noop()
    );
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
    let timeout = env.config.machine_state_controller.scout_reporting_timeout;
    let now = db::machine::database_now(&mut gate).await.unwrap();
    db::nic_firmware::baseline::update(&mut gate, id, |baseline| {
        let Some(NicFirmwareIdleUpdate::Pending {
            scout: Some(scout), ..
        }) = &mut baseline.idle_update
        else {
            panic!("a physical Scout advertised SiteCache support");
        };
        assert!(scout.site_cache_supported);
        scout.last_seen = now - timeout - chrono::Duration::seconds(1);
    })
    .await
    .unwrap();
    gate.commit().await.unwrap();
    pass.await.unwrap();
    let offline = machine(&env, id).await;
    assert_eq!(offline.current_state(), &ManagedHostState::Ready);
    let expired = super::idle_lifecycle::update_status(&cache, id).await;
    assert_eq!(expired.state(), forge::NicFirmwareUpdateState::Pending);
    assert_eq!(
        expired.diagnostic.as_deref(),
        Some("waiting for a recent physical Scout poll")
    );

    // Keep the manager's last assessment visible alongside the expired Scout contact.
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut baseline.idle_update
        else {
            panic!("the expired Scout must leave the request pending");
        };
        preparation.diagnostic = Some("waiting for machine update capacity".into());
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(
        super::idle_lifecycle::update_status(&cache, id)
            .await
            .diagnostic
            .as_deref(),
        Some("waiting for a recent physical Scout poll (waiting for machine update capacity)")
    );

    // The old Scout gets no SiteCache preflight even though its return after
    // the outage invalidates the previous report and makes inventory actionable.
    assert_eq!(action(&cache, id).await, fac::Action::noop());
    assert!(matches!(
        saved_baseline(&cache, id).await.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { scout: Some(scout), .. }) if !scout.site_cache_supported
    ));
    assert!(matches!(
        action_with_site_cache_support(&cache, id, true).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    let Some(NicFirmwareIdleUpdate::Pending {
        preparation,
        scout: Some(scout),
    }) = saved_baseline(&cache, id).await.idle_update
    else {
        panic!("a returning Scout must refresh the pending request");
    };
    assert!(scout.site_cache_supported);
    assert!(preparation.current_inventory(&offline.status).is_none());
    let devices = offline
        .status
        .mlx_device_observation
        .unwrap()
        .devices
        .into_iter()
        .map(Into::into)
        .collect();
    inventory(&cache, id, devices).await;
    manager.run_single_iteration().await.unwrap();

    // An older Scout polling the Direct replica can still return a valid
    // lockdown status. Its poll withdraws support before SiteCache reservation.
    let mut installed = fixtures::target();
    installed.resolution.entry.firmware = approved.cards[0].firmware.clone();
    report_lockdown(&env, id, &installed, status(&installed, false)).await;
    manager.run_single_iteration().await.unwrap();
    let Some(NicFirmwareIdleUpdate::Pending {
        preparation,
        scout: Some(scout),
    }) = saved_baseline(&env, id).await.idle_update
    else {
        panic!("a downgraded Scout cannot reserve SiteCache work");
    };
    assert!(!scout.site_cache_supported);
    // The request remains fully prepared, so its blocker comes from the last Scout poll.
    let blocked = super::idle_lifecycle::update_status(&cache, id).await;
    assert_eq!(
        blocked.diagnostic.as_deref(),
        Some("the last Scout poll did not advertise SiteCache support")
    );
    assert_eq!(
        preparation.targets[0].lockdown,
        Some(NicFirmwareLockdownStatus::Unlocked)
    );
    assert_eq!(
        action_with_site_cache_support(&cache, id, true).await,
        fac::Action::noop()
    );
    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        operation(&env, id).await.delivery_mode,
        FirmwareDeliveryMode::SiteCache
    );
}
