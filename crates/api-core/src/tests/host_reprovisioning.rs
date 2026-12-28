/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! `TriggerHostReprovisioning` and `ListHostsWaitingForReprovisioning` work on
//! the host request (`host_reprovision_requested`), not the DPU request.

use chrono::Utc;
use common::api_fixtures::{TestEnv, TestManagedHost, create_managed_host, create_test_env};
use model::firmware::FirmwareComponentType;
use model::machine::{HostReprovisionState, ManagedHostState};
use rpc::forge::forge_server::Forge;
use rpc::forge::host_reprovisioning_request::Mode;
use rpc::forge::{HostReprovisioningListRequest, HostReprovisioningRequest, UpdateInitiator};
use tonic::Request;

use crate::tests::common;

async fn trigger(
    env: &TestEnv,
    host: &TestManagedHost,
    mode: Mode,
    initiator: UpdateInitiator,
) -> Result<(), tonic::Status> {
    env.api
        .trigger_host_reprovisioning(Request::new(HostReprovisioningRequest {
            machine_id: Some(host.id),
            mode: mode.into(),
            initiator: initiator.into(),
        }))
        .await
        .map(|response| response.into_inner())
}

async fn set_state(env: &TestEnv, host: &TestManagedHost, state: ManagedHostState) {
    let mut txn = env.db_txn().await;
    db::machine::update_state(&mut txn, host.id.as_host_machine_id(), &state)
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

async fn initiator(env: &TestEnv, host: &TestManagedHost) -> Option<String> {
    host.host()
        .db_machine(&env.pool)
        .await
        .host_reprovision_requested
        .map(|request| request.initiator)
}

fn assert_refused(result: Result<(), tonic::Status>, case: &str) {
    let status = result.expect_err(case);
    assert_eq!(
        status.code(),
        tonic::Code::FailedPrecondition,
        "{case}: {status:?}"
    );
}

async fn listed_request(
    env: &TestEnv,
    host: &TestManagedHost,
) -> rpc::forge::host_reprovisioning_list_response::HostReprovisioningListItem {
    env.api
        .list_hosts_waiting_for_reprovisioning(Request::new(HostReprovisioningListRequest {}))
        .await
        .unwrap()
        .into_inner()
        .hosts
        .into_iter()
        .find(|item| item.id.map(|id| id.to_string()) == Some(host.id.to_string()))
        .expect("the host is listed")
}

/// The list reports the host request, so every field must match it: first as
/// queued, then once started and approved. The host record's DPU request field
/// stays empty, so a list that read it would report no start and no approval.
#[crate::sqlx_test]
async fn list_returns_the_host_request(db_pool: sqlx::PgPool) {
    let env = create_test_env(db_pool).await;
    let host = create_managed_host(&env).await;
    trigger(&env, &host, Mode::Set, UpdateInitiator::AdminCli)
        .await
        .unwrap();
    // The old list read this field of the host record, the DPU request, which
    // is always empty on a host.
    assert!(
        host.host()
            .db_machine(&env.pool)
            .await
            .reprovision_requested
            .is_none()
    );

    let item = listed_request(&env, &host).await;
    let stored = host
        .host()
        .db_machine(&env.pool)
        .await
        .host_reprovision_requested
        .unwrap();
    assert_eq!(item.initiator, "AdminCli");
    assert_eq!(item.requested_at, Some(stored.requested_at.into()));
    assert_eq!(item.initiated_at, None);
    assert!(!item.user_approval_received);

    let mut txn = env.db_txn().await;
    db::machine::update_host_reprovision_start_time(host.id.as_host_machine_id(), &mut txn)
        .await
        .unwrap();
    db::machine::approve_host_reprovision_request(host.id.as_host_machine_id(), &mut txn)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let item = listed_request(&env, &host).await;
    let stored = host
        .host()
        .db_machine(&env.pool)
        .await
        .host_reprovision_requested
        .unwrap();
    let started_at = stored.started_at.expect("the start is recorded");
    assert_eq!(item.initiator, "AdminCli");
    assert_eq!(item.requested_at, Some(stored.requested_at.into()));
    assert_eq!(item.initiated_at, Some(started_at.into()));
    assert!(item.user_approval_received);
}

#[crate::sqlx_test]
async fn started_host_request_cannot_be_replaced_or_cleared(db_pool: sqlx::PgPool) {
    let env = create_test_env(db_pool).await;
    let host = create_managed_host(&env).await;

    // An update that has not started can still be replaced and cleared.
    trigger(&env, &host, Mode::Set, UpdateInitiator::Automatic)
        .await
        .unwrap();
    trigger(&env, &host, Mode::Clear, UpdateInitiator::AdminCli)
        .await
        .unwrap();
    assert_eq!(initiator(&env, &host).await, None);
    trigger(&env, &host, Mode::Set, UpdateInitiator::AdminCli)
        .await
        .unwrap();

    // The controller records the start of the update.
    let mut txn = env.db_txn().await;
    db::machine::update_host_reprovision_start_time(host.id.as_host_machine_id(), &mut txn)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    assert_refused(
        trigger(&env, &host, Mode::Set, UpdateInitiator::Automatic).await,
        "Set after start",
    );
    assert_refused(
        trigger(&env, &host, Mode::Clear, UpdateInitiator::AdminCli).await,
        "Clear after start",
    );
    let request = host
        .host()
        .db_machine(&env.pool)
        .await
        .host_reprovision_requested
        .expect("the running request is kept");
    assert_eq!(request.initiator, "AdminCli");
    assert!(request.started_at.is_some());
}

/// An unassigned host's request never gets a `started_at`, so the
/// host-reprovision state alone has to mark the update as running.
#[crate::sqlx_test]
async fn host_in_reprovisioning_refuses_set_and_clear(db_pool: sqlx::PgPool) {
    let env = create_test_env(db_pool).await;
    let host = create_managed_host(&env).await;
    trigger(&env, &host, Mode::Set, UpdateInitiator::AdminCli)
        .await
        .unwrap();

    set_state(
        &env,
        &host,
        ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::CheckingFirmwareV2 {
                firmware_type: None,
                firmware_number: None,
            },
            retry_count: 0,
        },
    )
    .await;

    assert_refused(
        trigger(&env, &host, Mode::Set, UpdateInitiator::Automatic).await,
        "Set during HostReprovision",
    );
    assert_refused(
        trigger(&env, &host, Mode::Clear, UpdateInitiator::AdminCli).await,
        "Clear during HostReprovision",
    );
    assert_eq!(initiator(&env, &host).await.as_deref(), Some("AdminCli"));
}

/// After a failed firmware upgrade the controller takes a new request to retry,
/// so `Set` is still accepted there, even for a request that had started.
#[crate::sqlx_test]
async fn failed_firmware_upgrade_accepts_a_new_request(db_pool: sqlx::PgPool) {
    let env = create_test_env(db_pool).await;
    let host = create_managed_host(&env).await;
    trigger(&env, &host, Mode::Set, UpdateInitiator::Automatic)
        .await
        .unwrap();
    let mut txn = env.db_txn().await;
    db::machine::update_host_reprovision_start_time(host.id.as_host_machine_id(), &mut txn)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    set_state(
        &env,
        &host,
        ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::FailedFirmwareUpgrade {
                firmware_type: FirmwareComponentType::Bmc,
                report_time: Some(Utc::now()),
                reason: Some("test failure".to_string()),
            },
            retry_count: 3,
        },
    )
    .await;

    trigger(&env, &host, Mode::Set, UpdateInitiator::AdminCli)
        .await
        .unwrap();
    let request = host
        .host()
        .db_machine(&env.pool)
        .await
        .host_reprovision_requested
        .unwrap();
    assert_eq!(request.initiator, "AdminCli");
    assert!(request.started_at.is_none());
}
