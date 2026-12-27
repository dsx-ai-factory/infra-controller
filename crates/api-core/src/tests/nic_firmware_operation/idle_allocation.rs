// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Allocation and idle NIC maintenance share the existing Machine row lock.

use std::sync::Arc;

use carbide_utils::test_support::test_meter::TestMeter;
use model::machine::NotAllocatableReason;
use model::machine::nic_firmware::baseline::VerifiedNicFirmware;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
use rpc::forge::{
    GetNicFirmwareUpdateStatusRequest, NicFirmwareUpdateState, RequestNicFirmwareUpdateRequest,
    UpdateInitiator,
};

use super::idle_preflight::{create_ready_host, idle_environment};
use super::*;
use crate::machine_update_manager::MachineUpdateManager;
use crate::tests::common::postgres::pending_at;

/// Start with an approved Ready host, then let the real manager request fresh
/// evidence for a newer site selection. Stop before its reservation pass.
///
/// # Arguments
/// * `env` - Qualified fixture with no firmware selection yet.
/// * `manager` - Manager that will discover and prepare the idle request.
/// * `desired` - Selected image to compare with the previously approved firmware.
pub(super) async fn prepared_idle_update(
    env: &TestEnv,
    manager: &MachineUpdateManager,
    desired: NicFirmwareTarget,
) -> (TestManagedHost, NicFirmwareBaseline) {
    let (host, old) = idle_update_candidate(env, &desired).await;
    let approved = preflight_idle_update(env, manager, &host, &old, &desired).await;
    (host, approved)
}

/// Approve the currently installed image and select its replacement, without
/// running the manager so that the caller can choose how to queue the update.
///
/// # Arguments
/// * `env` - Site fixture with no selected firmware.
/// * `desired` - Replacement image to select for the installed card.
pub(super) async fn idle_update_candidate(
    env: &TestEnv,
    desired: &NicFirmwareTarget,
) -> (TestManagedHost, NicFirmwareTarget) {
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
        &reported.try_into().unwrap(),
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
    (host, old)
}

/// Collect inventory and lockdown evidence and return the baseline from before preflight.
///
/// # Arguments
/// * `env` - Site fixture serving the Scout reports.
/// * `manager` - Updater that assesses the selected image between reports.
/// * `host` - Ready host with the previous image approved.
/// * `installed` - Firmware to report as present on the card.
/// * `desired` - Site selection the manager should qualify for admission.
pub(super) async fn preflight_idle_update(
    env: &TestEnv,
    manager: &MachineUpdateManager,
    host: &TestManagedHost,
    installed: &NicFirmwareTarget,
    desired: &NicFirmwareTarget,
) -> NicFirmwareBaseline {
    let id = *host.id;
    let reported = device(installed);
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
    // The first manager pass must request fresh Scout evidence even if the host
    // has an approval and has never submitted an inventory report.
    assert!(
        machine(env, id)
            .await
            .status
            .mlx_device_observation
            .is_none()
    );
    manager.run_single_iteration().await.unwrap();
    let requested = saved_baseline(env, id).await;
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &requested.idle_update else {
        panic!("idle preflight must queue the selected firmware");
    };
    assert!(preparation.targets.is_empty());
    assert_eq!(requested.cards, approved.cards);
    assert!(matches!(
        action(env, id).await,
        fac::Action::MlxDeviceInfoReport(_)
    ));
    inventory(env, id, report).await;
    manager.run_single_iteration().await.unwrap();
    report_lockdown(env, id, installed, status(installed, false)).await;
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
    approved
}

/// Allocation can win after preflight. The final locked admission must reload
/// its owner and preserve the allocation's withdrawal of unreserved intent.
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
    let target = fixtures::target();
    let (host, installed) = idle_update_candidate(&env, &target).await;
    let id = *host.id;
    let approved = saved_baseline(&env, id).await;
    let update = RequestNicFirmwareUpdateRequest {
        machine_id: Some(id.into()),
    };
    let read = || {
        env.api
            .get_nic_firmware_update_status(Request::new(GetNicFirmwareUpdateStatusRequest {
                machine_id: Some(id.into()),
            }))
    };
    let manual = env
        .api
        .request_nic_firmware_update(Request::new(update.clone()))
        .await
        .unwrap()
        .into_inner();
    preflight_idle_update(&env, &manager, &host, &installed, &target).await;
    let pending = saved_baseline(&env, id).await;
    // Retrying after Scout's preflight must preserve the collected evidence
    // and the original operator's place in the queue.
    let revision = machine(&env, id).await.current_version();
    let duplicate = env
        .api
        .request_nic_firmware_update(Request::new(update.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(duplicate.state(), NicFirmwareUpdateState::Pending);
    assert_eq!(duplicate.initiator, Some(UpdateInitiator::AdminCli.into()));
    assert_eq!(duplicate.requested_at, manual.requested_at);
    assert!(duplicate.started_at.is_none());
    assert_eq!(saved_baseline(&env, id).await, pending);
    assert_eq!(machine(&env, id).await.current_version(), revision);
    let segment = env.create_vpc_and_tenant_segment().await;
    let request = InstanceAllocationRequest::builder(false)
        .machine_id(host.host().id)
        .config(
            InstanceConfig::default_tenant_and_os()
                .network(single_interface_network_config(segment)),
        )
        .tonic_request()
        .into_inner();

    // Force COMMIT itself to fail after allocation withdrew Pending. Earlier
    // validation failures would leave it untouched even outside the transaction.
    sqlx::raw_sql(
        "CREATE TABLE test_committable_instances (id uuid PRIMARY KEY);
         ALTER TABLE instances ADD CONSTRAINT test_reject_instance_commit
           FOREIGN KEY (id) REFERENCES test_committable_instances DEFERRABLE INITIALLY DEFERRED",
    )
    .execute(&env.pool)
    .await
    .unwrap();
    let error = env
        .api
        .allocate_instance(Request::new(request.clone()))
        .await
        .unwrap_err();
    let source = std::error::Error::source(&error)
        .unwrap()
        .downcast_ref::<crate::errors::CarbideErrorWithLocation>()
        .unwrap();
    let crate::errors::CarbideError::DBError(annotated) = &source.error else {
        panic!("expected the deferred allocation failure: {source:?}");
    };
    assert_eq!(
        annotated.source.as_database_error().unwrap().constraint(),
        Some("test_reject_instance_commit")
    );
    assert_eq!(saved_baseline(&env, id).await, pending);
    assert_eq!(read().await.unwrap().into_inner(), duplicate);
    assert!(
        db::instance::find_id_by_machine_id(&env.pool, &id.into())
            .await
            .unwrap()
            .is_none()
    );
    sqlx::query("ALTER TABLE instances DROP CONSTRAINT test_reject_instance_commit")
        .execute(&env.pool)
        .await
        .unwrap();

    // Let the manager prepare its candidate, then hold admission before it
    // locks the host. The public allocation commits while that candidate is stale.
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
    assert_eq!(saved_baseline(&env, id).await, pending);
    let instance = env
        .api
        .allocate_instance(Request::new(request))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(saved_baseline(&env, id).await, approved);
    let withdrawn = read().await.unwrap().into_inner();
    assert_eq!(withdrawn.state(), NicFirmwareUpdateState::NoRequest);
    assert!(withdrawn.initiator.is_none() && withdrawn.requested_at.is_none());
    // The public view also omits metadata when the slot is absent. Verify
    // that withdrawal cleared the stored values before a new request can start.
    let row = db::nic_firmware::idle::read_request(&env.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (row.requested_by, row.requested_at, row.started_at),
        (None, None, None)
    );
    blocker.commit().await.unwrap();
    pass.await.unwrap();
    assert_eq!(
        db::instance::find_id_by_machine_id(&env.pool, &id.into())
            .await
            .unwrap(),
        instance.id,
    );
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    let occupied = env
        .api
        .request_nic_firmware_update(Request::new(update))
        .await
        .unwrap_err();
    assert_eq!(occupied.code(), Code::FailedPrecondition);
    assert!(
        occupied
            .message()
            .contains(&NotAllocatableReason::PendingInstanceCreation.to_string()),
        "{occupied}"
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

/// Only admission makes the host unavailable. Disabled updates and exhausted
/// capacity leave the prepared Ready host on its previous approved firmware.
#[crate::sqlx_test]
async fn idle_manager_reservation_prevents_public_allocation(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    // This peer supplies real site occupancy for the prepared candidate below.
    let occupied = create_ready_host(&env).await;
    let meter = TestMeter::default();
    let metrics = carbide_instrument::testing::MetricsCapture::for_registry(meter.registry());
    let nic_starts = || {
        metrics.counter_delta(
            "carbide_firmware_updates_total",
            &[("target", "nic"), ("phase", "started")],
        )
    };
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        env.config.clone(),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        carbide_instrument::Instrumentation::new(meter.meter()),
    );
    let target = fixtures::target();
    let (host, installed) = idle_update_candidate(&env, &target).await;
    let id = *host.id;
    let approved = saved_baseline(&env, id).await;
    env.api
        .request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap();
    preflight_idle_update(&env, &manager, &host, &installed, &target).await;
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

    let ready_version = machine(&env, id).await.current_version();
    let mut waiting = pending.clone();
    let mut txn = env.db_txn().await;
    assert!(
        host.snapshot(&mut txn)
            .await
            .is_usable_as_instance(false)
            .is_ok()
    );
    txn.commit().await.unwrap();

    // Fill the only slot after the manager's occupancy snapshot. The final
    // reservation must see the peer's window while it completes rediscovery.
    let mut txn = env.db_txn().await;
    db::nic_firmware_artifact::lock_retention(txn.as_mut())
        .await
        .unwrap();
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(txn.as_mut())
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
    db::nic_firmware::baseline::update(&mut txn, *occupied.id, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
    })
    .await
    .unwrap();
    db::machine::update_state(
        &mut txn,
        &occupied.id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    pass.await.unwrap();
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    assert_eq!(saved_baseline(&env, id).await, pending);

    // Once the full budget is visible at pass entry, publish its diagnostic
    // once. The tuple's xmin detects an UPDATE even if its value is changed back.
    manager.run_single_iteration().await.unwrap();
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut waiting.idle_update else {
        panic!("capacity does not reserve the candidate");
    };
    preparation.diagnostic = Some("waiting for machine update capacity".into());
    let status = env
        .api
        .get_nic_firmware_update_status(Request::new(GetNicFirmwareUpdateStatusRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(status.state(), NicFirmwareUpdateState::Pending);
    assert_eq!(status.initiator, Some(UpdateInitiator::AdminCli.into()));
    assert_eq!(status.diagnostic, preparation.diagnostic);
    assert_eq!(saved_baseline(&env, id).await, waiting);
    assert_eq!(machine(&env, id).await.current_version(), ready_version);
    let tuple_version = || {
        sqlx::query_scalar::<_, String>("SELECT xmin::text FROM machines WHERE id = $1")
            .bind(id)
            .fetch_one(&env.pool)
    };
    let version = tuple_version().await.unwrap();
    manager.run_single_iteration().await.unwrap();
    assert_eq!(tuple_version().await.unwrap(), version);
    assert_eq!(nic_starts(), 0.0);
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
    let rejected = env
        .api
        .request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap_err();
    assert_eq!(rejected.code(), Code::FailedPrecondition);
    assert!(rejected.message().contains("hardware work"), "{rejected}");
    assert_eq!(saved_baseline(&env, id).await, prepared);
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

    // Remove this blocker so the next reservation reaches the queued DPU check.
    let mut txn = env.db_txn().await;
    assert!(
        db::machine::clear_managed_host_reset_request(txn.as_mut(), &id.into(), true)
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();

    // A manual DPU request has no automatic-capacity footprint and leaves the
    // Ready version unchanged. It must still win the final eligibility recheck.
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
    let ready_version = machine(&env, id).await.current_version();
    let dpu = host.dpu().db_machine(&env.pool).await;
    let mut txn = env.db_txn().await;
    db::machine::trigger_dpu_reprovisioning_request(
        &dpu.id,
        txn.as_mut(),
        "idle-admission-operator",
        true,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let requested = host
        .dpu()
        .db_machine(&env.pool)
        .await
        .reprovision_requested
        .clone();
    assert!(
        requested
            .as_ref()
            .is_some_and(|request| request.started_at.is_none())
    );
    blocker.commit().await.unwrap();
    pass.await.unwrap();
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    assert_eq!(machine(&env, id).await.current_version(), ready_version);
    assert_eq!(saved_baseline(&env, id).await, prepared);
    assert_eq!(
        host.dpu().db_machine(&env.pool).await.reprovision_requested,
        requested
    );
    let mut txn = env.db_txn().await;
    db::machine::clear_dpu_reprovisioning_request(txn.as_mut(), &dpu.id, true)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let segment = env.create_vpc_and_tenant_segment().await;
    // Pause the final history write after reservation holds the machine row.
    // Allocation must reload that row after the manager commits its new state.
    let mut history = env.db_txn().await;
    sqlx::query("LOCK TABLE machine_state_history IN SHARE MODE")
        .execute(history.as_mut())
        .await
        .unwrap();
    let history_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(history.as_mut())
        .await
        .unwrap();
    let pass = manager.run_single_iteration();
    tokio::pin!(pass);
    let manager_pid = pending_at(
        pass.as_mut(),
        &env.pool,
        history_pid,
        "INSERT INTO machine_state_history",
    )
    .await;
    let allocation = env.api.allocate_instance(
        InstanceAllocationRequest::builder(false)
            .machine_id(host.host().id)
            .config(
                InstanceConfig::default_tenant_and_os()
                    .network(single_interface_network_config(segment)),
            )
            .tonic_request(),
    );
    tokio::pin!(allocation);
    pending_at(
        allocation.as_mut(),
        &env.pool,
        manager_pid,
        "SELECT row_to_json",
    )
    .await;
    history.commit().await.unwrap();
    pass.await.unwrap();
    let error = allocation.await.unwrap_err();
    let admitted = operation(&env, id).await;
    assert_eq!(nic_starts(), 1.0);
    assert_eq!(admitted.targets.len(), 1);
    assert_eq!(
        admitted.targets[0].resolution.entry,
        fixtures::target().resolution.entry
    );
    assert_eq!(admitted.delivery_mode, FirmwareDeliveryMode::Direct);
    let started = saved_baseline(&env, id).await;
    assert!(matches!(
        &started.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    ));
    assert_eq!(started.cards, approved.cards);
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

/// An operator retry must preserve the automatic request and its collected evidence.
#[crate::sqlx_test]
async fn idle_operator_request_preserves_automatic_preflight(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let manager = super::idle_preparation::manager(&env);
    let (host, _) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let pending = saved_baseline(&env, id).await;
    let version = machine(&env, id).await.current_version();
    let update = RequestNicFirmwareUpdateRequest {
        machine_id: Some(id.into()),
    };
    let duplicate = env
        .api
        .request_nic_firmware_update(Request::new(update))
        .await
        .unwrap()
        .into_inner();
    let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &pending.idle_update else {
        panic!("expected the manager's prepared request");
    };
    assert_eq!(duplicate.state(), NicFirmwareUpdateState::Pending);
    assert_eq!(duplicate.initiator, Some(UpdateInitiator::Automatic.into()));
    assert_eq!(
        duplicate.requested_at,
        Some(preparation.requested_at.into())
    );
    assert!(duplicate.started_at.is_none());
    assert_eq!(
        super::idle_lifecycle::update_status(&env, id).await,
        duplicate
    );
    assert_eq!(saved_baseline(&env, id).await, pending);
    assert_eq!(machine(&env, id).await.current_version(), version);
}

/// Losing platform qualification after lockdown preflight must leave the
/// host allocatable even though the site selection still requires a flash.
#[crate::sqlx_test]
async fn idle_manager_requires_current_platform_qualification(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let manager = super::idle_preparation::manager(&env);
    let (host, approved) = prepared_idle_update(&env, &manager, fixtures::target()).await;
    let id = *host.id;
    let mut config = (*env.config).clone();
    config.firmware_global.nic_firmware_platforms.clear();
    let unqualified = MachineUpdateManager::new(
        env.pool.clone(),
        Arc::new(config),
        env.test_meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    unqualified.run_single_iteration().await.unwrap();
    let baseline = saved_baseline(&env, id).await;
    assert_eq!(baseline.cards, approved.cards);
    assert!(matches!(
        baseline.idle_update,
        Some(NicFirmwareIdleUpdate::Pending { preparation, .. })
            if preparation.diagnostic.as_deref() == Some("selected NIC firmware is not qualified for this platform")
    ));
    let mut txn = env.db_txn().await;
    let snapshot = host.snapshot(&mut txn).await;
    assert_eq!(snapshot.managed_state, ManagedHostState::Ready);
    assert!(snapshot.is_usable_as_instance(false).is_ok());

    // Boot can leave Checked on Ready while a DPU is being reprovisioned.
    // A fresh report may now identify the same card only by MAC. Until a
    // verified report relates both selectors, retain the earlier GUID too.
    let checked_guid = approved.cards[0].identity.clone();
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.initial_preparation = Some(InitialNicFirmwareStage::Checked {
            cards: vec![checked_guid.clone()],
        });
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let mut installed = fixtures::target();
    installed.resolution.entry.firmware.version = approved.cards[0].firmware.version.clone();
    let observation = snapshot
        .host_snapshot
        .status
        .mlx_device_observation
        .unwrap();
    let mut report: Vec<pb::MlxDeviceInfo> =
        observation.devices.into_iter().map(Into::into).collect();
    report
        .iter_mut()
        .find(|d| d.pci_name == installed.pci_name)
        .unwrap()
        .base_guid = None;
    inventory(&env, id, report).await;
    manager.run_single_iteration().await.unwrap();
    let read = lockdown_action(&env, id).await;
    let mut reply = lockdown_observation(&read, &installed, status(&installed, false));
    reply.device_info.as_mut().unwrap().base_guid = None;
    publish(&env, id, reply).await;
    manager.run_single_iteration().await.unwrap();
    assert_eq!(
        operation(&env, id).await.targets[0].selector,
        installed.selector
    );
    assert!(matches!(saved_baseline(&env, id).await.initial_preparation,
        Some(InitialNicFirmwareStage::Requalifying { cards, .. })
            if cards.contains(&checked_guid) && cards.contains(&installed.selector)
    ));
}

/// SiteCache delivery starts after reservation. The manager still rechecks
/// policy under the admission locks before freezing the selected image.
#[crate::sqlx_test]
async fn idle_manager_rechecks_selection_before_site_cache_reservation(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let mut origin = mockito::Server::new_async().await;
    // No origin GET is allowed while qualifying or reserving the host.
    let source = origin
        .mock("GET", mockito::Matcher::Any)
        .with_status(404)
        .expect(0)
        .create_async()
        .await;
    let mut desired = fixtures::target();
    desired.resolution.entry.image.url = format!("{}/image", origin.url()).parse().unwrap();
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
    // A Direct preparation can reserve SiteCache only after a capable physical Scout polls.
    assert_eq!(
        action_with_site_cache_support(&env, id, true).await,
        fac::Action::noop()
    );

    let mut config = (*env.config).clone();
    config.firmware_global.nic_firmware_delivery_mode = FirmwareDeliveryMode::SiteCache;
    let manager = MachineUpdateManager::new(
        env.pool.clone(),
        Arc::new(config),
        meter.meter(),
        env.api.work_lock_manager_handle.clone(),
        None,
        env.api.instrumentation.clone(),
    );
    let mut replacement = desired.clone();
    replacement.resolution.entry.firmware.version = "2.0.0".into();
    replacement.resolution.entry.image.url =
        format!("{}/replacement", origin.url()).parse().unwrap();
    replacement.resolution.entry.image.sha256 = "ef".repeat(32);

    // Change policy while admission waits for the retention lock. The locked
    // reassessment must reject the old preflight without reserving the host.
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
    let mut txn = env.db_txn().await;
    let profile = db::nic_firmware::find_by_ids(
        &mut txn,
        std::slice::from_ref(&desired.resolution.profile_id),
    )
    .await
    .unwrap()
    .pop()
    .unwrap();
    db::nic_firmware::update(
        txn.as_mut(),
        &profile.id,
        &model::nic_firmware::NicFirmwareProfileConfig {
            entries: vec![replacement.resolution.entry.clone()],
        },
        profile.version,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    blocker.commit().await.unwrap();
    pass.await.unwrap();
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
    let fac::mlx_device_action::Command::Lockdown(request) =
        command(action_with_site_cache_support(&env, id, true).await)
    else {
        panic!("the updated selection needs a fresh lockdown read");
    };
    publish(
        &env,
        id,
        lockdown_observation(&request, &observed, status(&observed, false)),
    )
    .await;
    manager.run_single_iteration().await.unwrap();
    let admitted = operation(&env, id).await;
    assert_eq!(admitted.delivery_mode, FirmwareDeliveryMode::SiteCache);
    assert_eq!(admitted.targets.len(), 1);
    assert_eq!(
        admitted.targets[0].resolution.entry,
        replacement.resolution.entry
    );
    let started = saved_baseline(&env, id).await;
    assert_eq!(started.cards, approved.cards);
    assert!(matches!(
        &started.idle_update,
        Some(NicFirmwareIdleUpdate::Started)
    ));
    source.assert_async().await;
    source.remove_async().await;

    // A real cache miss happens only after Scout receives the frozen image
    // request. An unavailable origin must leave the admitted window occupied.
    let unavailable = origin
        .mock("GET", "/replacement")
        .with_status(404)
        .expect(1)
        .create_async()
        .await;
    let target = &admitted.targets[0];
    publish(
        &env,
        id,
        missing(&admitted, target, "idle-cache-supervisor"),
    )
    .await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let fac::mlx_device_action::Command::Lockdown(request) =
        command(action_with_site_cache_support(&env, id, true).await)
    else {
        panic!("expected lockdown readback before firmware delivery");
    };
    publish(
        &env,
        id,
        lockdown_observation(&request, &observed, status(&observed, false)),
    )
    .await;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(matches!(
        command(action_with_site_cache_support(&env, id, true).await),
        fac::mlx_device_action::Command::UpdateFirmware(_)
    ));
    let transferring = operation(&env, id).await;
    assert_eq!(
        crate::tests::nic_firmware_artifact::fetch_admitted_image(&env.pool, id, &transferring)
            .await,
        axum::http::StatusCode::BAD_GATEWAY
    );
    unavailable.assert_async().await;
    assert_eq!(operation(&env, id).await, transferring);
    assert!(
        db::nic_firmware::idle::in_progress(&env.pool)
            .await
            .unwrap()
            .contains(&id)
    );
}
