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

//! The operator-driven release: `ReleaseDPUServiceSyncHold` and
//! `ListPendingDPUServiceSyncs`.
//!
//! What these have to prove is that relaxing the host-state requirement did not
//! relax anything else. A hold is still only lifted for a host whose DPUs all
//! match their DPUDeployment, and an assigned host is still protected unless the
//! operator named its tenant.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ::rpc::forge as rpc;
use carbide_dpf::DpfResourcePreconditions;
use carbide_machine_controller::dpf::MockDpfOperations;
use carbide_uuid::machine::{
    HostMachineId, HostMachineIdSubtypeTrait, MachineId, PredictedHostMachineId,
    StableHostMachineId,
};
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::{MachineState, ManagedHostState};
use rpc::DpuServiceSyncReleaseStatus as ReleaseStatus;
use rpc::forge_server::Forge;
use tonic::Request;

use super::dpu_service_sync::{
    Fixture, is_outstanding, provisioned, provisioned_with_sync, request_sync,
    reset_host_to_waiting_for_ready,
};
use crate::test_support::builder::TestApiBuilder;

fn by_machine_ids<ID: HostMachineIdSubtypeTrait>(
    ids: &[ID],
) -> rpc::ReleaseDpuServiceSyncHoldRequest {
    rpc::ReleaseDpuServiceSyncHoldRequest {
        target: Some(
            rpc::release_dpu_service_sync_hold_request::Target::MachineIds(
                ::rpc::common::HostMachineIdList {
                    machine_ids: ids.iter().map(|id| id.to_host_machine_id()).collect(),
                },
            ),
        ),
    }
}

async fn release(
    fixture: &Fixture,
    request: rpc::ReleaseDpuServiceSyncHoldRequest,
) -> Vec<(HostMachineId, ReleaseStatus, String)> {
    fixture
        .env
        .api
        .release_dpu_service_sync_hold(Request::new(request))
        .await
        .expect("release call")
        .into_inner()
        .results
        .into_iter()
        .map(|result| {
            (
                result.machine_id.expect("machine id"),
                result.status(),
                result.detail,
            )
        })
        .collect()
}

/// The worklist as an operator reads it: ids first, detail fetched per page.
async fn worklist_ids(fixture: &Fixture) -> Vec<HostMachineId> {
    fixture
        .env
        .api
        .find_pending_dpu_service_sync_ids(Request::new(
            rpc::FindPendingDpuServiceSyncIdsRequest {},
        ))
        .await
        .expect("worklist ids")
        .into_inner()
        .machine_ids
}

fn unsynced() -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    )
}

/// Allocates a real instance onto the fixture's host.
///
/// Goes through the allocation RPC rather than writing the row directly, so the
/// host is assigned the same way production assigns it -- which is what the
/// release path re-reads.
async fn allocate(fixture: &Fixture) -> carbide_uuid::instance::InstanceId {
    let segment_id = fixture.env.create_vpc_and_tenant_segment().await;
    let (instance, _) = fixture
        .mh
        .instance_builer(&fixture.env)
        .single_interface_network_config(segment_id)
        .build_and_return()
        .await;
    instance.id
}

/// Manual release checks DPU currency before the host's idle NIC reservation
/// when automatic DPF sync is disabled.
#[crate::sqlx_test]
async fn manual_release_with_sync_disabled_honors_the_idle_nic_reservation(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned_with_sync(pool, outdated.clone(), release_fails, false).await;
    let id = *fixture.mh.id;
    // Seed the post-flash state with an idle reservation during rediscovery.
    let mut txn = fixture.env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        },
    )
    .await
    .unwrap();
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();

    request_sync(&fixture.pool, &id).await;
    // Currency must pass before the idle reservation can decide the result.
    outdated.store(true, Ordering::SeqCst);
    let results = release(&fixture, by_machine_ids(&[fixture.mh.id])).await;
    assert_eq!(results[0].1, ReleaseStatus::DeferredDpuOutdated);
    assert!(is_outstanding(&fixture.pool, &id).await);
    assert_eq!(fixture.calls.hold_releases.load(Ordering::SeqCst), 0);

    outdated.store(false, Ordering::SeqCst);
    let results = release(&fixture, by_machine_ids(&[fixture.mh.id])).await;
    assert_eq!(results[0].1, ReleaseStatus::Failed);
    assert!(results[0].2.contains("idle NIC firmware update"));
    assert!(results[0].2.contains("retry"));
    assert!(is_outstanding(&fixture.pool, &id).await);
    assert_eq!(fixture.calls.hold_releases.load(Ordering::SeqCst), 0);

    // Seed a Ready host with the reservation cleared and retry the same action.
    let mut txn = fixture.env.db_txn().await;
    db::machine::update_state(&mut txn, &id, &ManagedHostState::Ready)
        .await
        .unwrap();
    db::nic_firmware::baseline::update(&mut txn, id, |baseline| baseline.idle_update = None)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let results = release(&fixture, by_machine_ids(&[fixture.mh.id])).await;

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].1, ReleaseStatus::Released);
    assert!(!is_outstanding(&fixture.pool, &id).await);
    assert_eq!(fixture.calls.hold_releases.load(Ordering::SeqCst), 1);
}

/// A predicted host is a real host row whose stable hardware identity is not
/// known yet, so an operator must still be able to release its DPF hold.
#[crate::sqlx_test]
async fn a_predicted_host_can_be_released_by_hand(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned_with_sync(pool, outdated, release_fails, false).await;
    let predicted_id: PredictedHostMachineId = MachineId::new(
        carbide_uuid::machine::MachineIdSource::ProductBoardChassisSerial,
        [0xAC; 32],
        carbide_uuid::machine::MachineType::PredictedHost,
    )
    .try_into()
    .unwrap();
    let renamed = sqlx::query("UPDATE machines SET id = $1 WHERE id = $2")
        .bind(predicted_id)
        .bind(fixture.mh.id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    assert_eq!(renamed.rows_affected(), 1);
    request_sync(&fixture.pool, predicted_id.as_host_machine_id()).await;

    let worklist = worklist_ids(&fixture).await;
    assert_eq!(worklist, vec![predicted_id.to_host_machine_id()]);
    let detail = fixture
        .env
        .api
        .find_pending_dpu_service_syncs_by_ids(Request::new(
            rpc::FindPendingDpuServiceSyncsByIdsRequest {
                machine_ids: worklist,
            },
        ))
        .await
        .expect("predicted host worklist detail")
        .into_inner()
        .pending;
    assert_eq!(
        detail[0].machine_id,
        Some(predicted_id.to_host_machine_id())
    );

    let results = release(&fixture, by_machine_ids(&[predicted_id])).await;

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, predicted_id.to_host_machine_id());
    assert_eq!(results[0].1, ReleaseStatus::Released);
    assert!(
        !is_outstanding(&fixture.pool, predicted_id.as_host_machine_id()).await,
        "a successful release must complete the predicted host's pending action"
    );
    assert_eq!(fixture.calls.hold_releases.load(Ordering::SeqCst), 1);
}

/// The second reason: a host that never reaches `Ready` can never be released
/// automatically, and a bad DPUService version is exactly what strands one.
#[crate::sqlx_test]
async fn a_host_that_never_reaches_ready_can_be_released(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned(pool, outdated, release_fails).await;
    request_sync(&fixture.pool, &fixture.mh.id).await;
    reset_host_to_waiting_for_ready(&fixture.pool, &fixture.mh.id, &fixture.mh.dpu_ids[0]).await;

    let results = release(&fixture, by_machine_ids(&[fixture.mh.id])).await;

    assert_eq!(results[0].1, ReleaseStatus::Released);
    assert!(!is_outstanding(&fixture.pool, &fixture.mh.id).await);
}

/// The invariant the whole feature protects. Relaxing the state gate must not
/// have relaxed this one: assert no release was attempted, not merely that the
/// status says so.
#[crate::sqlx_test]
async fn an_outdated_dpu_is_deferred_and_never_released(pool: sqlx::PgPool) {
    let fixture = provisioned(
        pool,
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(false)),
    )
    .await;
    request_sync(&fixture.pool, &fixture.mh.id).await;

    // If the GET fails, report its cause even though the DPU would be outdated.
    fixture
        .calls
        .hold_observation_fails
        .store(true, Ordering::SeqCst);
    let failure = release(&fixture, by_machine_ids(&[fixture.mh.id])).await;
    assert_eq!(failure[0].1, ReleaseStatus::Failed);
    assert!(
        failure[0].2.contains("maintenance GET refused"),
        "{}",
        failure[0].2
    );
    assert_eq!(fixture.calls.outdated_checks.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.calls.hold_releases.load(Ordering::SeqCst), 0);
    assert!(is_outstanding(&fixture.pool, &fixture.mh.id).await);

    fixture
        .calls
        .hold_observation_fails
        .store(false, Ordering::SeqCst);
    let results = release(&fixture, by_machine_ids(&[fixture.mh.id])).await;

    assert_eq!(results[0].1, ReleaseStatus::DeferredDpuOutdated);
    assert_eq!(
        fixture.calls.hold_releases.load(Ordering::SeqCst),
        0,
        "an outdated DPU must not have its hold lifted by any path"
    );
    assert!(
        is_outstanding(&fixture.pool, &fixture.mh.id).await,
        "deferring must leave the work owed"
    );
}

/// A successful PATCH can return after another operator has acted on the
/// same work. Its late reply reports whether that work is still outstanding.
#[crate::sqlx_test]
async fn a_late_hold_release_preserves_the_newer_attempt(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned(pool, outdated, release_fails.clone()).await;
    let id = fixture.mh.id;
    for (newer_fails, newer_status, late_status) in [
        // The newer caller already retired the action. A late success is harmless.
        (false, ReleaseStatus::Released, ReleaseStatus::NotPending),
        // The replacement is still held. The late caller must leave it retryable.
        (true, ReleaseStatus::Failed, ReleaseStatus::Failed),
    ] {
        request_sync(&fixture.pool, &id).await;
        // Delay the response to the first accepted patch. The second caller
        // can see the open hold or a replacement that needs its own PATCH.
        let (patched, accepted) = tokio::sync::oneshot::channel();
        let (resume, response) = std::sync::mpsc::channel();
        let mut delayed = MockDpfOperations::new();
        delayed
            .expect_is_dpu_outdated()
            .once()
            .returning(|_| Ok(false));
        delayed
            .expect_observe_maintenance_hold()
            .once()
            .returning(|_| {
                Ok(Some(DpfResourcePreconditions {
                    uid: "earlier-hold".into(),
                    resource_version: "1".into(),
                }))
            });
        delayed
            .expect_release_observed_maintenance_hold()
            .once()
            .return_once(move |_, observed| {
                assert_eq!(observed.uid, "earlier-hold");
                assert_eq!(observed.resource_version, "1");
                patched.send(()).unwrap();
                response.recv_timeout(Duration::from_secs(15)).unwrap();
                Ok(())
            });
        let first = TestApiBuilder::new(
            fixture.pool.clone(),
            fixture.env.api.common_pools.clone(),
            fixture.env.api.work_lock_manager_handle.clone(),
        )
        .with_dpf_sdk(Arc::new(delayed))
        .build();
        let request = Request::new(by_machine_ids(&[id]));
        let late = tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(first.release_dpu_service_sync_hold(request))
        });
        tokio::time::timeout(Duration::from_secs(10), accepted)
            .await
            .unwrap()
            .unwrap();

        fixture
            .calls
            .hold_open
            .store(!newer_fails, Ordering::SeqCst);
        release_fails.store(newer_fails, Ordering::SeqCst);
        let releases = fixture.calls.hold_releases.load(Ordering::SeqCst);
        let newer = release(&fixture, by_machine_ids(&[id])).await;
        assert_eq!(newer[0].1, newer_status);
        assert_eq!(
            fixture.calls.hold_releases.load(Ordering::SeqCst),
            releases + usize::from(newer_fails)
        );
        resume.send(()).unwrap();
        let earlier = late.await.unwrap().unwrap().into_inner();
        assert_eq!(earlier.results[0].status(), late_status);
        assert_eq!(is_outstanding(&fixture.pool, &id).await, newer_fails);
    }

    release_fails.store(false, Ordering::SeqCst);
    let retry = release(&fixture, by_machine_ids(&[id])).await;
    assert_eq!(retry[0].1, ReleaseStatus::Released);
    assert!(!is_outstanding(&fixture.pool, &id).await);
}

/// An accepted PATCH followed by a failed database completion retries the
/// bookkeeping from fresh hold readback and sends only one PATCH.
#[crate::sqlx_test]
async fn a_failed_completion_retries_without_releasing_an_open_hold(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned(pool, outdated, release_fails).await;
    request_sync(&fixture.pool, &fixture.mh.id).await;

    // Let the initial claim commit, then reject the completion after Kubernetes
    // accepts the PATCH. Existing history is outside this injected failure.
    sqlx::query(
        "ALTER TABLE machine_pending_actions
         ADD CONSTRAINT injected_sync_completion CHECK (completed_at IS NULL) NOT VALID",
    )
    .execute(&fixture.pool)
    .await
    .unwrap();
    let results = release(&fixture, by_machine_ids(&[fixture.mh.id])).await;
    assert_eq!(results[0].1, ReleaseStatus::Failed);
    assert!(fixture.calls.hold_open.load(Ordering::SeqCst));
    assert_eq!(fixture.calls.hold_releases.load(Ordering::SeqCst), 1);
    assert!(is_outstanding(&fixture.pool, &fixture.mh.id).await);

    sqlx::query("ALTER TABLE machine_pending_actions DROP CONSTRAINT injected_sync_completion")
        .execute(&fixture.pool)
        .await
        .unwrap();
    let retry = release(&fixture, by_machine_ids(&[fixture.mh.id])).await;
    assert_eq!(retry[0].1, ReleaseStatus::Released);
    assert_eq!(fixture.calls.hold_observations.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.calls.hold_releases.load(Ordering::SeqCst), 1);
    let history = db::machine_pending_action::find_all_for_machine(&fixture.pool, &fixture.mh.id)
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].completed_at.is_some());
    assert_eq!(
        history[0].completed_by,
        Some(model::machine_pending_action::MachinePendingActionActor::AdminCli)
    );
}

/// A batch is expected to be partly inapplicable, so one entry declining must
/// not fail the call or stop the others.
#[crate::sqlx_test]
async fn a_mixed_batch_reports_one_result_per_machine_in_request_order(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned(pool, outdated, release_fails).await;
    request_sync(&fixture.pool, &fixture.mh.id).await;

    // The same host twice: pending on the first pass, already handled on the
    // second, which is the shape a partly-drained worklist produces.
    let results = release(&fixture, by_machine_ids(&[fixture.mh.id, fixture.mh.id])).await;

    assert_eq!(results.len(), 2, "one result per named machine");
    assert_eq!(results[0].0, fixture.mh.id.to_host_machine_id());
    assert_eq!(results[0].1, ReleaseStatus::Released);
    assert_eq!(results[1].1, ReleaseStatus::NotPending);
    assert_eq!(fixture.calls.hold_observations.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.calls.outdated_checks.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.calls.hold_releases.load(Ordering::SeqCst), 1);
}

/// Naming a machine says nothing about the tenant that happens to be on it, so
/// the bulk path protects them. An operator pasting a worklist is not making a
/// tenant-impact decision per line.
#[crate::sqlx_test]
async fn an_assigned_host_named_by_machine_id_is_deferred(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned(pool, outdated, release_fails).await;
    let _instance = allocate(&fixture).await;
    request_sync(&fixture.pool, &fixture.mh.id).await;

    let results = release(&fixture, by_machine_ids(&[fixture.mh.id])).await;

    assert_eq!(results[0].1, ReleaseStatus::DeferredHostAssigned);
    assert_eq!(
        fixture.calls.hold_releases.load(Ordering::SeqCst),
        0,
        "a tenant must not be disrupted by a request that never named them"
    );
    assert!(
        is_outstanding(&fixture.pool, &fixture.mh.id).await,
        "the work is still owed once the host frees up"
    );
}

/// Naming the tenant's instance *is* the consent, and it is the only way to
/// deliver a fix to a host whose DPU services are broken while it is allocated.
#[crate::sqlx_test]
async fn an_assigned_host_named_by_instance_id_is_released(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned(pool, outdated, release_fails).await;
    let instance_id = allocate(&fixture).await;
    request_sync(&fixture.pool, &fixture.mh.id).await;

    let results = release(
        &fixture,
        rpc::ReleaseDpuServiceSyncHoldRequest {
            target: Some(
                rpc::release_dpu_service_sync_hold_request::Target::InstanceIds(
                    rpc::InstanceIdList {
                        instance_ids: vec![instance_id],
                    },
                ),
            ),
        },
    )
    .await;

    assert_eq!(results.len(), 1, "the instance resolves to its one host");
    assert_eq!(results[0].0, fixture.mh.id.to_host_machine_id());
    assert_eq!(results[0].1, ReleaseStatus::Released);
    assert!(!is_outstanding(&fixture.pool, &fixture.mh.id).await);
}

/// Naming something that cannot be released must not release anything else in
/// the same call: the action is irreversible, so validation happens first.
#[crate::sqlx_test]
async fn an_unknown_machine_rejects_the_whole_call_before_releasing(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned(pool, outdated, release_fails).await;
    request_sync(&fixture.pool, &fixture.mh.id).await;

    let unknown: StableHostMachineId = MachineId::new(
        carbide_uuid::machine::MachineIdSource::ProductBoardChassisSerial,
        [0xAB; 32],
        carbide_uuid::machine::MachineType::Host,
    )
    .try_into()
    .unwrap();
    let status = fixture
        .env
        .api
        .release_dpu_service_sync_hold(Request::new(by_machine_ids(&[fixture.mh.id, unknown])))
        .await
        .expect_err("unknown machine should be rejected");

    assert_eq!(status.code(), tonic::Code::NotFound);
    assert_eq!(
        fixture.calls.hold_releases.load(Ordering::SeqCst),
        0,
        "a rejected request must not have released the valid machines first"
    );
    assert!(is_outstanding(&fixture.pool, &fixture.mh.id).await);
}

/// The worklist is what an operator reads before naming anything, so a released
/// machine must leave it and the history must record who acted.
#[crate::sqlx_test]
async fn the_worklist_empties_on_release_and_the_history_records_the_operator(pool: sqlx::PgPool) {
    let (outdated, release_fails) = unsynced();
    let fixture = provisioned(pool, outdated, release_fails).await;
    request_sync(&fixture.pool, &fixture.mh.id).await;

    let worklist = worklist_ids(&fixture).await;
    assert_eq!(worklist, vec![fixture.mh.id.to_host_machine_id()]);

    let detail = fixture
        .env
        .api
        .find_pending_dpu_service_syncs_by_ids(Request::new(
            rpc::FindPendingDpuServiceSyncsByIdsRequest {
                machine_ids: worklist.clone(),
            },
        ))
        .await
        .expect("detail")
        .into_inner()
        .pending;
    assert_eq!(detail.len(), 1);
    let worklist = detail;
    assert!(
        worklist[0].completed_by.is_none(),
        "an outstanding action has nobody to credit; UpdateInitiator::AdminCli is zero, \
         so a default here would misreport every waiting machine"
    );

    release(&fixture, by_machine_ids(&[fixture.mh.id])).await;

    assert!(
        worklist_ids(&fixture).await.is_empty(),
        "a released machine leaves the worklist"
    );

    let history = fixture
        .env
        .api
        .list_dpu_service_sync_history(Request::new(rpc::ListDpuServiceSyncHistoryRequest {
            machine_id: Some(fixture.mh.id.to_host_machine_id()),
        }))
        .await
        .expect("history")
        .into_inner()
        .pending;
    assert_eq!(history.len(), 1);
    assert!(history[0].completed_at.is_some());
    assert_eq!(
        history[0].completed_by(),
        rpc::UpdateInitiator::AdminCli,
        "an operator-driven release must be distinguishable from carbide's own"
    );
}
