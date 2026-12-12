// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::NicFirmwarePreparationTarget;
use rpc::forge::{
    GetNicFirmwareUpdateStatusRequest, NicFirmwareUpdateState, RequestNicFirmwareUpdateRequest,
};

use super::idle_preflight::{create_ready_host, idle_environment};
use super::*;
use crate::test_support::builder::TestApiBuilder;
use crate::tests::common::postgres::wait_for_blocked_queries;

/// A request only queues preparation. Retries and reads through a fresh API
/// context preserve its freshness boundary and previously approved firmware.
#[crate::sqlx_test]
async fn operator_nic_request_is_pending_idempotent_and_visible_from_fresh_api(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let approved = fixtures::verified_card("already-approved", "ConnectX");
    let mut txn = env.db_txn().await;
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.cards = vec![approved.clone()];
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let before = machine(&env, id).await;
    let request = RequestNicFirmwareUpdateRequest {
        machine_id: Some(id.into()),
    };
    // Both public requests reach the same history lock before either writes.
    // The waiter must classify the winner's Pending record, not reject its new version.
    let mut gate = env.db_txn().await;
    db::machine::lock_machine_state_history(gate.as_mut(), &id.into())
        .await
        .unwrap();
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await
        .unwrap();
    let mut requests = Box::pin(async {
        tokio::join!(
            env.api
                .request_nic_firmware_update(Request::new(request.clone())),
            env.api
                .request_nic_firmware_update(Request::new(request.clone())),
        )
    });
    tokio::select! {
        _ = requests.as_mut() => panic!("both requests must wait for the history lock"),
        _ = wait_for_blocked_queries(&env.pool, gate_pid, "pg_advisory_xact_lock", 2) => {},
    }
    gate.commit().await.unwrap();
    let (accepted, concurrent) = requests.await;
    let accepted = accepted.unwrap().into_inner();
    assert_eq!(concurrent.unwrap().into_inner(), accepted);
    assert_eq!(accepted.state(), NicFirmwareUpdateState::Pending);
    assert_eq!(accepted.initiator.as_deref(), Some("AdminCli"));
    assert!(accepted.requested_at.is_some());
    assert!(accepted.started_at.is_none());
    assert!(accepted.operation_id.is_none());
    let first = machine(&env, id).await;
    assert_eq!(first.current_state(), &ManagedHostState::Ready);
    assert_ne!(first.current_version(), before.current_version());
    assert_eq!(
        first.status.last_reboot_requested,
        before.status.last_reboot_requested
    );
    let saved = saved_baseline(&env, id).await;
    assert_eq!(saved.cards, vec![approved]);
    assert!(saved.initial_preparation.is_none());
    assert!(
        matches!(&saved.idle_update, Some(NicFirmwareIdleUpdate::Pending { preparation, .. })
        if preparation.targets.is_empty() && Some(preparation.requested_at.into()) == accepted.requested_at)
    );

    // Preserve real prepared-card fields as well as the request time on later retries.
    let target = fixtures::target();
    let mut txn = env.db_txn().await;
    db::machine::lock_machine_state_history(txn.as_mut(), &id.into())
        .await
        .unwrap();
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        let Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) = &mut baseline.idle_update
        else {
            panic!("request remains pending");
        };
        preparation.targets = vec![NicFirmwarePreparationTarget {
            selector: target.selector.clone(),
            pci_name: target.pci_name.clone(),
            resolution: target.resolution.clone(),
            lockdown: Some(NicFirmwareLockdownStatus::Unlocked),
        }];
        preparation.diagnostic = Some("waiting for machine update capacity".into());
    })
    .await
    .unwrap();
    db::machine::update_state(&mut txn, &id, &ManagedHostState::Ready)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let prepared = saved_baseline(&env, id).await;
    let prepared_version = machine(&env, id).await.current_version();
    let duplicate = env
        .api
        .request_nic_firmware_update(Request::new(request.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(duplicate.requested_at, accepted.requested_at);
    assert_eq!(duplicate.targets[0].selector, Some(target.selector.into()));
    assert_eq!(
        duplicate.targets[0].diagnostic.as_deref(),
        Some("read-only lockdown status: unlocked")
    );
    assert_eq!(machine(&env, id).await.current_version(), prepared_version);
    assert_eq!(saved_baseline(&env, id).await, prepared);

    // Reading retained work must not depend on the feature still being enabled.
    let mut disabled = (*env.config).clone();
    disabled.firmware_global.nic_firmware_updates_enabled = false;
    let recovery = create_test_env_with_overrides(
        env.pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(disabled)),
            ..TestEnvOverrides::no_network_segments()
        },
    )
    .await;
    let recovered = recovery
        .api
        .get_nic_firmware_update_status(Request::new(GetNicFirmwareUpdateStatusRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(recovered.state(), NicFirmwareUpdateState::Pending);
    assert_eq!(recovered.requested_at, accepted.requested_at);
    assert_eq!(recovered.verified_cards, accepted.verified_cards);
    assert_eq!(
        recovered.diagnostic.as_deref(),
        Some("new NIC firmware updates are disabled")
    );
    let error = recovery
        .api
        .request_nic_firmware_update(Request::new(request))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert_eq!(saved_baseline(&recovery, id).await, prepared);
}

/// Ready can coexist briefly with a committed allocation. Check the allocation
/// row under the shared host lock rather than relying on the visible state name.
#[crate::sqlx_test]
async fn operator_nic_request_rejects_a_new_allocation_before_controller_transition(
    pool: sqlx::PgPool,
) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    host.network_configured(&env).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    allocate_owner(&env, &host, segment).await;
    assert_eq!(
        machine(&env, id).await.current_state(),
        &ManagedHostState::Ready
    );
    let before = saved_baseline(&env, id).await;
    let error = env
        .api
        .request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error
            .message()
            .contains("pending instance creation request")
    );
    assert_eq!(saved_baseline(&env, id).await, before);
    assert!(before.idle_update.is_none());
}

/// Checkout is inside both RPC deadlines. Releasing a saturated pool must let a
/// later operator request succeed without a partial pending record from the timeout.
#[crate::sqlx_test]
async fn operator_nic_database_deadline_allows_a_later_request(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let before = saved_baseline(&env, id).await;
    let limited = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(30))
        .connect_with(env.pool.connect_options().as_ref().clone())
        .await
        .unwrap();
    let api = TestApiBuilder::new(
        limited.clone(),
        env.common_pools.clone(),
        env.api.work_lock_manager_handle.clone(),
    )
    .with_runtime_config(env.config.clone())
    .build();
    let held = limited.acquire().await.unwrap();
    tokio::time::pause();
    let errors = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            api.request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
                machine_id: Some(id.into()),
            })),
            api.get_nic_firmware_update_status(Request::new(GetNicFirmwareUpdateStatusRequest {
                machine_id: Some(id.into()),
            })),
        )
    })
    .await;
    tokio::time::resume();
    drop(held);
    let (request, status) = errors.expect("RPC deadlines must beat the longer pool timeout");
    assert_eq!(request.unwrap_err().code(), Code::DeadlineExceeded);
    assert_eq!(status.unwrap_err().code(), Code::DeadlineExceeded);
    assert_eq!(saved_baseline(&env, id).await, before);
    let accepted = api
        .request_nic_firmware_update(Request::new(RequestNicFirmwareUpdateRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap()
        .into_inner();
    let recovered = api
        .get_nic_firmware_update_status(Request::new(GetNicFirmwareUpdateStatusRequest {
            machine_id: Some(id.into()),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(accepted, recovered);
    assert_eq!(recovered.state(), NicFirmwareUpdateState::Pending);
    limited.close().await;
}

/// A Ready host can still have an attached DPU's unresolved reboot. Reject new
/// intent without changing its baseline, then accept after that same marker settles.
#[crate::sqlx_test]
async fn operator_nic_request_waits_for_attached_dpu_reboot(pool: sqlx::PgPool) {
    let env = idle_environment(pool).await;
    let host = create_ready_host(&env).await;
    let id = *host.id;
    let dpu = machine(&env, id)
        .await
        .associated_dpu_machine_ids()
        .into_iter()
        .next()
        .unwrap();
    let reboot = MachineLastRebootRequested {
        time: Utc::now(),
        mode: MachineLastRebootRequestedMode::Reboot,
        restart_verified: Some(false),
        verification_attempts: Some(0),
    };
    let mut txn = env.db_txn().await;
    db::machine::record_reboot_request(&dpu.into(), txn.as_mut(), &reboot)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let before = saved_baseline(&env, id).await;
    let request = RequestNicFirmwareUpdateRequest {
        machine_id: Some(id.into()),
    };
    let error = env
        .api
        .request_nic_firmware_update(Request::new(request.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(error.message().contains("conflicting hardware work"));
    assert_eq!(saved_baseline(&env, id).await, before);
    let mut txn = env.db_txn().await;
    db::machine::record_reboot_request(
        &dpu.into(),
        txn.as_mut(),
        &MachineLastRebootRequested {
            restart_verified: Some(true),
            ..reboot
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(
        env.api
            .request_nic_firmware_update(Request::new(request))
            .await
            .unwrap()
            .into_inner()
            .state(),
        NicFirmwareUpdateState::Pending
    );
}
