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

//! Operator-requested managed host reset, as reached through
//! `managed-host reset set|clear|list`.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use carbide_dpf::types::{DpuDeviceSummary, DpuNodeSummary, HostDpfSnapshot};
use carbide_dpf::{DpuDeploymentType, DpuPhase};
use carbide_machine_controller::dpf::{DpfOperations, MockDpfOperations};
use carbide_resource_pool::PoolDefinitionSource;
use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType, PredictedHostMachineId};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::machine::{
    CleanupContext, CleanupState, DpuDiscoveringState, FailureCause, FailureDetails, FailureSource,
    ManagedHostState, ResetState, StateMachineArea,
};
use model::resource_pool::allocation::AllocationState;
use model::resource_pool::common::VPC_DPU_LOOPBACK;
use rpc::forge::forge_server::Forge;
use rpc::forge::managed_host_reset_request::Mode;
use rpc::forge::{ManagedHostResetListRequest, ManagedHostResetRequest, UpdateInitiator};
use state_controller::db_write_batch::DbWriteBatch;
use state_controller::state_handler::{StateHandler as _, StateHandlerContext};
use tokio::time::timeout;
use tonic::{Code, Request};

use crate::tests::common::api_fixtures::test_managed_host::{
    TestManagedHost, TestPredictedManagedHost,
};
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, create_managed_host, create_managed_host_with_dpf,
    create_managed_host_with_dpf_multi, create_test_env, create_test_env_with_overrides,
    get_config, network_configured_with_health,
};
use crate::tests::common::resource_pool::RemotePoolFixture;
use crate::tests::dpf::phase_observation;

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A retained reboot attempt must not intercept the operator's reset transition.
#[crate::sqlx_test]
async fn reset_preempts_a_pending_instance_reboot(pool: sqlx::PgPool) {
    let env = dpf_test_env(pool).await;
    let host = dpf_ingested_host(&env).await;
    let segment = env.create_vpc_and_tenant_segment().await;
    let instance =
        crate::tests::instance_ipxe_behaviors::create_instance(&env, &host, false, segment).await;
    // Saved requests remain meaningful after new queue entries are disabled.
    assert!(
        !env.api
            .runtime_config
            .machine_state_controller
            .instance_reboot_queue_enabled
    );
    let before = db::machine::find_one(&env.pool, &host.id, Default::default())
        .await
        .unwrap()
        .unwrap();
    let mut txn = env.pool.begin().await.unwrap();
    let token = uuid::Uuid::new_v4();
    db::hardware_dispatch::begin(
        txn.as_mut(),
        token,
        &model::hardware_dispatch::HardwareDispatchOwner::InstanceReboot {
            machine_id: *host.id,
            instance_id: instance.id,
            bmc: before.status.bmc_info.clone(),
            first_attempt_at: None,
            last_attempt_at: None,
            reconcile_after: None,
        },
    )
    .await
    .unwrap();
    let queued = db::hardware_dispatch::find(txn.as_mut(), token)
        .await
        .unwrap()
        .unwrap()
        .1;
    txn.commit().await.unwrap();

    // A process can stop after committing the attempt and before its BMC call.
    // Reload this reachable checkpoint through the real controller below.
    let mut txn = env.pool.begin().await.unwrap();
    let pending = db::hardware_dispatch::record_instance_reboot_attempt(
        txn.as_mut(),
        *host.id,
        &queued,
        chrono::Duration::minutes(9),
    )
    .await
    .unwrap()
    .unwrap();
    txn.commit().await.unwrap();
    host.mark_machine_for_updates().await;
    env.api
        .trigger_managed_host_reset(reset_request_allowing_instance(host.id.into()))
        .await
        .unwrap();
    let actions = env.redfish_sim.timepoint();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;

    let after = db::machine::find_one(&env.pool, &host.id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        after.state.value,
        ManagedHostState::Reset {
            reset_state: ResetState::DeletingInstance,
        }
    );
    assert_ne!(after.state.version, before.state.version);
    assert!(after.reset_requested.unwrap().started_at.is_some());
    assert_eq!(after.status.hardware_dispatch.as_ref(), Some(&pending));
    assert!(pending.is_pending());
    assert!(
        env.redfish_sim
            .actions_since(&actions)
            .all_hosts()
            .is_empty()
    );
}

mod current_result_admission {
    use carbide_machine_controller::metrics::MachineMetrics;
    use carbide_redfish::libredfish::test_support::RedfishSimAction;
    use carbide_uuid::machine::HostMachineId;
    use db::state_history::StateHistoryTableId;
    use futures_util::future::maybe_done;
    use libredfish::SystemPowerControl;
    use model::firmware::FirmwareComponentType;
    use model::machine::{HostReprovisionState, ManagedHostStateSnapshot, ResetRequest};
    use state_controller::db_write_batch::DbWriteBatch;
    use state_controller::state_handler::{StateHandler, StateHandlerContext, StateHandlerError};

    use super::*;
    use crate::tests::common::postgres::wait_for_blocked_query;

    const HOST_WAIT: &str = "SELECT id FROM machines WHERE id = $1 FOR UPDATE";

    async fn snapshot(env: &TestEnv, host: &TestManagedHost) -> Box<ManagedHostStateSnapshot> {
        let mut txn = env.db_txn().await;
        let snapshot = host.snapshot(&mut txn).await;
        txn.commit().await.unwrap();
        snapshot
    }

    async fn histories(
        env: &TestEnv,
        host: &TestManagedHost,
    ) -> Vec<Vec<(config_version::ConfigVersion, String)>> {
        let mut txn = env.db_txn().await;
        let mut result = Vec::new();
        for machine in [MachineId::from(host.id), host.dpu_ids[0].into()] {
            result.push(
                db::state_history::for_object(txn.as_mut(), StateHistoryTableId::Machine, &machine)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|record| (record.state_version, record.state))
                    .collect(),
            );
        }
        txn.commit().await.unwrap();
        result
    }

    async fn prepare(env: &TestEnv, host: &TestManagedHost) {
        let waiting = ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
                upgrade_task_id: "current-scout-task".into(),
                firmware_type: FirmwareComponentType::Bmc,
                final_version: "1.2.3".into(),
                power_drains_needed: Some(2),
                started_at: chrono::Utc::now(),
                deadline: chrono::Utc::now() + chrono::Duration::minutes(60),
                delivered_at: None,
                task_json: "current-task-json".into(),
                result: None,
            },
            retry_count: 7,
        };
        let mut txn = env.db_txn().await;
        db::machine::update_state(txn.as_mut(), &host.id.into(), &waiting)
            .await
            .unwrap();
        for id in [MachineId::from(host.id), host.dpu_ids[0].into()] {
            sqlx::query(
                "UPDATE machines SET reset_requested = NULL, reprovisioning_requested = NULL,
                host_reprovisioning_requested = NULL, last_reboot_requested = NULL,
                controller_state_outcome = NULL WHERE id = $1",
            )
            .bind(id)
            .execute(txn.as_mut())
            .await
            .unwrap();
        }
        txn.commit().await.unwrap();
        host.mark_machine_for_updates().await;
        network_configured_with_health(env, &host.dpu_ids[0], None).await;
    }

    fn report(host: &TestManagedHost) -> Request<rpc::forge::ScoutFirmwareUpgradeStatusRequest> {
        Request::new(rpc::forge::ScoutFirmwareUpgradeStatusRequest {
            machine_id: Some(host.id.into()),
            upgrade_task_id: "current-scout-task".into(),
            success: true,
            exit_code: 0,
            stdout: "o".repeat(1600),
            stderr: "s".repeat(1600),
            error: "e".repeat(1600),
        })
    }

    fn assert_started(actual: &ResetRequest, pending: &ResetRequest) {
        assert!(actual.started_at.is_some());
        assert_eq!(
            actual,
            &ResetRequest {
                started_at: actual.started_at,
                ..pending.clone()
            }
        );
    }

    #[crate::sqlx_test]
    async fn scout_result_propagates_complete_state_and_history(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let host = create_managed_host(&env).await;
        prepare(&env, &host).await;
        let mut waiting = snapshot(&env, &host).await.managed_state.clone();
        let ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::WaitingForScoutUpgrade { delivered_at, .. },
            ..
        } = &mut waiting
        else {
            panic!("waiting fixture")
        };
        *delivered_at = Some(chrono::Utc::now());
        let mut txn = env.db_txn().await;
        db::machine::update_state(txn.as_mut(), &host.id.into(), &waiting)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let before = snapshot(&env, &host).await;
        let history_before = histories(&env, &host).await;
        let mut request = report(&host);
        *request.get_mut() = rpc::forge::ScoutFirmwareUpgradeStatusRequest {
            success: false,
            exit_code: 23,
            stdout: "started".into(),
            stderr: "diagnostic".into(),
            error: "upgrade failed".into(),
            ..request.get_ref().clone()
        };
        let expected_result = model::machine::ScoutUpgradeResult {
            success: false,
            exit_code: 23,
            stdout: "started".into(),
            stderr: "diagnostic".into(),
            error: "upgrade failed".into(),
        };
        let ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::WaitingForScoutUpgrade { result, .. },
            ..
        } = &mut waiting
        else {
            panic!("waiting fixture")
        };
        *result = Some(Box::new(expected_result));
        env.api
            .report_scout_firmware_upgrade_status(request)
            .await
            .unwrap();
        let after = snapshot(&env, &host).await;
        assert_eq!(after.managed_state, waiting);
        assert_eq!(after.dpu_snapshots[0].state.value, waiting);
        assert_eq!(
            after.host_snapshot.state.version.version_nr(),
            before.host_snapshot.state.version.version_nr() + 1
        );
        assert_eq!(
            after.dpu_snapshots[0].state.version,
            after.host_snapshot.state.version
        );
        for (before_history, after_history) in
            history_before.iter().zip(histories(&env, &host).await)
        {
            assert_eq!(after_history.len(), before_history.len() + 1);
            let (version, state) = after_history.last().unwrap();
            assert_eq!(*version, after.host_snapshot.state.version);
            assert_eq!(
                serde_json::from_str::<ManagedHostState>(state).unwrap(),
                waiting
            );
        }
    }

    #[crate::sqlx_test]
    async fn scout_and_reset_keep_history_order_and_defer_busy_admission(pool: sqlx::PgPool) {
        Box::pin(async move {
            let env = dpf_test_env(pool).await;
            let host = dpf_ingested_host(&env).await;
            for history_busy in [true, false] {
                prepare(&env, &host).await;
                env.api
                    .trigger_managed_host_reset(reset_request(host.id.into(), Mode::Set))
                    .await
                    .unwrap();
                let before = snapshot(&env, &host).await;
                let pending = before.host_snapshot.reset_requested.clone().unwrap();
                let checkpoint = env.redfish_sim.timepoint();
                let mut gate = env.db_txn().await;
                if history_busy {
                    db::machine::lock_machine_state_history(gate.as_mut(), &host.id.into())
                    .await
                    .unwrap();
                } else {
                    let ddl = format!("CREATE FUNCTION pause_reset_start() RETURNS trigger LANGUAGE plpgsql AS $$
                        BEGIN PERFORM pg_advisory_xact_lock(8908, 1); RETURN NEW; END $$;
                        CREATE TRIGGER pause_reset_start BEFORE UPDATE OF reset_requested ON machines
                        FOR EACH ROW WHEN (OLD.id = '{}' AND NEW.reset_requested->'started_at' <> 'null'::jsonb)
                        EXECUTE FUNCTION pause_reset_start()", host.id);
                    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
                        .execute(&env.pool)
                        .await
                        .unwrap();
                    sqlx::query("SELECT pg_advisory_xact_lock(8908, 1)")
                        .execute(gate.as_mut())
                        .await
                        .unwrap();
                }
                let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(gate.as_mut())
                    .await
                    .unwrap();
                let scout = maybe_done(env.api.report_scout_firmware_upgrade_status(report(&host)));
                let controller = maybe_done(env.run_machine_state_controller_iteration_no_requeue());
                tokio::pin!(scout, controller);
                if history_busy {
                    // Both writers start behind an unrelated history owner.
                    // Reset must return without persisting an outcome.
                    tokio::select! {
                        () = &mut scout => panic!("Scout passed the history gate"),
                        _ = wait_for_blocked_query(&env.pool, gate_pid, "SELECT pg_advisory_xact_lock") => {}
                    }
                    timeout(TEST_TIMEOUT, &mut controller)
                        .await
                        .expect("busy reset defers without retaining history");
                    let deferred = snapshot(&env, &host).await;
                    assert_eq!(deferred.host_snapshot.reset_requested.as_ref(), Some(&pending));
                    assert_eq!(
                        deferred.host_snapshot.state.version,
                        before.host_snapshot.state.version
                    );
                    assert_eq!(
                        deferred.host_snapshot.controller_state_outcome,
                        before.host_snapshot.controller_state_outcome
                    );
                    gate.rollback().await.unwrap();
                    timeout(TEST_TIMEOUT, &mut scout)
                        .await
                        .expect("Scout completes after history release");
                    scout.as_mut().take_output().unwrap().unwrap();
                    let reported = snapshot(&env, &host).await;
                    assert!(matches!(reported.managed_state, ManagedHostState::HostReprovision {
                        reprovision_state: HostReprovisionState::WaitingForScoutUpgrade { result: Some(_), .. }, retry_count: 7
                    }));
                    env.run_machine_state_controller_iteration_no_requeue().await;
                } else {
                    // Reset has admitted its dependencies before reaching the
                    // stamp gate. Scout waits until reset commits and rejects.
                    let controller_pid = tokio::select! {
                        () = &mut controller => panic!("reset passed its admitted stamp gate"),
                        pid = wait_for_blocked_query(&env.pool, gate_pid, "UPDATE machines") => pid,
                    };
                    tokio::select! {
                        () = &mut controller => panic!("reset passed its stamp gate"),
                        () = &mut scout => panic!("Scout passed reset's history admission"),
                        _ = wait_for_blocked_query(&env.pool, controller_pid, "SELECT pg_advisory_xact_lock") => {}
                    }
                    gate.rollback().await.unwrap();
                    timeout(TEST_TIMEOUT, async {
                        tokio::join!(&mut controller, &mut scout);
                    })
                    .await
                    .expect("opposing writers finish without cancellation");
                    assert_eq!(
                        scout.as_mut().take_output().unwrap().unwrap_err().code(),
                        Code::FailedPrecondition
                    );
                    sqlx::raw_sql("DROP TRIGGER pause_reset_start ON machines; DROP FUNCTION pause_reset_start()")
                        .execute(&env.pool).await.unwrap();
                }
                let after = snapshot(&env, &host).await;
                assert_eq!(
                    after.managed_state,
                    ManagedHostState::Reset { reset_state: ResetState::DeletingInstance }
                );
                assert_started(after.host_snapshot.reset_requested.as_ref().unwrap(), &pending);
                assert_eq!(after.host_snapshot.state.version, after.dpu_snapshots[0].state.version);
                assert_eq!(after.dpu_snapshots[0].state.value, after.managed_state);
                let reset_history = histories(&env, &host).await;
                for history in &reset_history {
                    let resets = history
                        .iter()
                        .filter(|(version, state)| {
                            version.version_nr() > before.host_snapshot.state.version.version_nr()
                                && matches!(
                                    serde_json::from_str::<ManagedHostState>(state).unwrap(),
                                    ManagedHostState::Reset { reset_state: ResetState::DeletingInstance }
                                )
                        })
                        .count();
                    assert_eq!(resets, 1);
                    assert_eq!(history.last().unwrap().0, after.host_snapshot.state.version);
                }
                assert!(env.redfish_sim.actions_since(&checkpoint).all_hosts().is_empty());
            }
        }).await;
    }

    #[crate::sqlx_test]
    async fn scout_releases_prefix_then_rejects_a_replaced_task(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let host = create_managed_host(&env).await;
        // The host case covers history-to-host inversion. The DPU case proves
        // Scout releases the admitted host/interface prefix before a later wait.
        for blocked_machine in [MachineId::from(host.id), host.dpu_ids[0].into()] {
            prepare(&env, &host).await;
            let before = snapshot(&env, &host).await;
            let mut replacement = before.managed_state.clone();
            let ManagedHostState::HostReprovision {
                reprovision_state:
                    HostReprovisionState::WaitingForScoutUpgrade {
                        upgrade_task_id, ..
                    },
                ..
            } = &mut replacement
            else {
                panic!("waiting fixture")
            };
            *upgrade_task_id = "replacement-scout-task".into();
            let mut writer = env.db_txn().await;
            sqlx::query(HOST_WAIT)
                .bind(blocked_machine)
                .execute(writer.as_mut())
                .await
                .unwrap();
            let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(writer.as_mut())
                .await
                .unwrap();
            let scout = maybe_done(env.api.report_scout_firmware_upgrade_status(report(&host)));
            tokio::pin!(scout);
            tokio::select! {
                () = &mut scout => panic!("Scout passed the selected Machine row gate"),
                _ = wait_for_blocked_query(&env.pool, writer_pid, HOST_WAIT) => {}
            }
            assert!(
                db::machine::try_lock_machine_state_history(writer.as_mut(), &host.id.into())
                    .await
                    .unwrap()
            );
            sqlx::query(
                "SELECT id FROM machine_interfaces WHERE machine_id = $1 FOR UPDATE NOWAIT",
            )
            .bind(host.id)
            .execute(writer.as_mut())
            .await
            .expect("Scout releases interface locks before its isolated wait");
            assert!(
                db::machine::try_lock_machine_state_history(
                    writer.as_mut(),
                    &host.dpu_ids[0].into(),
                )
                .await
                .unwrap(),
                "Scout releases DPU history before its isolated wait"
            );
            let machine = db::machine::find_one(writer.as_mut(), &host.id, Default::default())
                .await
                .unwrap()
                .unwrap();
            let advanced = timeout(
                TEST_TIMEOUT,
                db::machine::advance(&machine, writer.as_mut(), &replacement, None),
            )
            .await;
            if matches!(&advanced, Ok(Ok(_))) {
                writer.commit().await.unwrap();
            } else {
                writer.rollback().await.unwrap();
            }
            let winning_history = histories(&env, &host).await;
            timeout(TEST_TIMEOUT, &mut scout)
                .await
                .expect("Scout rejoins after the writer commits");
            advanced
                .expect("opposing state writer must finish while Scout waits")
                .unwrap();
            assert_eq!(
                scout.as_mut().take_output().unwrap().unwrap_err().code(),
                Code::FailedPrecondition
            );
            let after = snapshot(&env, &host).await;
            assert_eq!(after.managed_state, replacement);
            assert_eq!(
                after.host_snapshot.state.version.version_nr(),
                before.host_snapshot.state.version.version_nr() + 1
            );
            assert_eq!(
                after.host_snapshot.reset_requested,
                before.host_snapshot.reset_requested
            );
            assert_eq!(histories(&env, &host).await, winning_history);
        }
    }

    #[crate::sqlx_test]
    async fn reset_rejects_withdrawn_replaced_and_changed_token_inputs(pool: sqlx::PgPool) {
        Box::pin(async move {
            let env = dpf_test_env(pool).await;
            let host = dpf_ingested_host(&env).await;
            for change in ["withdrawn", "replaced", "host token", "force delete"] {
                prepare(&env, &host).await;
                env.api
                    .trigger_managed_host_reset(reset_request(host.id.into(), Mode::Set))
                    .await
                    .unwrap();
                let mut captured = snapshot(&env, &host).await;
                if change == "force delete" {
                    let mut txn = env.db_txn().await;
                    sqlx::query(
                        "UPDATE machines SET force_delete_requires_admin_ack = false WHERE id = $1",
                    )
                    .bind(host.id)
                    .execute(txn.as_mut())
                    .await
                    .unwrap();
                    txn.commit().await.unwrap();
                } else if change == "host token" {
                    let mut txn = env.db_txn().await;
                    db::machine::update_state(
                        txn.as_mut(),
                        &host.id.into(),
                        &captured.managed_state,
                    )
                    .await
                    .unwrap();
                    txn.commit().await.unwrap();
                } else {
                    env.api
                        .trigger_managed_host_reset(reset_request(host.id.into(), Mode::Clear))
                        .await
                        .unwrap();
                    if change == "replaced" {
                        let mut replacement = reset_request(host.id.into(), Mode::Set);
                        replacement.get_mut().ignore_cleanup = true;
                        env.api
                            .trigger_managed_host_reset(replacement)
                            .await
                            .unwrap();
                    }
                }
                let winner = snapshot(&env, &host).await;
                let winning_history = histories(&env, &host).await;
                let mut services = env.machine_state_handler_services();
                let mut metrics = MachineMetrics::default();
                let mut pending = DbWriteBatch::new();
                let mut ctx = StateHandlerContext {
                    deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(30),
                    services: &mut services,
                    metrics: &mut metrics,
                    pending_db_writes: &mut pending,
                };
                let state = captured.managed_state.clone();
                let id: HostMachineId = host.id.into();
                let result = env
                    .machine_state_handler
                    .handle_object_state(&id, &mut captured, &state, &mut ctx)
                    .await
                    .map(|outcome| outcome.to_string());
                assert!(
                    matches!(result, Err(StateHandlerError::IterationInvalidated { .. })),
                    "{change}: {result:?}"
                );
                let after = snapshot(&env, &host).await;
                assert_eq!(
                    after.host_snapshot.reset_requested, winner.host_snapshot.reset_requested,
                    "{change}"
                );
                assert_eq!(
                    after.host_snapshot.state.version, winner.host_snapshot.state.version,
                    "{change}"
                );
                assert_eq!(after.managed_state, winner.managed_state, "{change}");
                assert_eq!(histories(&env, &host).await, winning_history, "{change}");
            }
        })
        .await;
    }

    #[crate::sqlx_test]
    async fn reset_defers_before_stamping_when_a_dpu_dependency_is_busy(pool: sqlx::PgPool) {
        let env = dpf_test_env(pool).await;
        let host = dpf_ingested_host(&env).await;
        for history in [true, false] {
            prepare(&env, &host).await;
            env.api
                .trigger_managed_host_reset(reset_request(host.id.into(), Mode::Set))
                .await
                .unwrap();
            let before = snapshot(&env, &host).await;
            let history_before = histories(&env, &host).await;
            let mut gate = env.db_txn().await;
            let dpu = host.dpu_ids[0].into();
            if history {
                db::machine::lock_machine_state_history(gate.as_mut(), &dpu)
                    .await
                    .unwrap();
            } else {
                db::machine::lock_by_id_for_update(gate.as_mut(), &dpu)
                    .await
                    .unwrap();
            }
            env.assert_machine_iteration_deferred(&host).await;
            let completed = timeout(
                TEST_TIMEOUT,
                env.run_machine_state_controller_iteration_no_requeue(),
            )
            .await;
            let deferred = snapshot(&env, &host).await;
            let deferred_history = histories(&env, &host).await;
            gate.rollback().await.unwrap();
            completed.expect("busy DPU must defer before framework persistence");
            assert_eq!(
                deferred.host_snapshot.reset_requested,
                before.host_snapshot.reset_requested
            );
            assert_eq!(
                deferred.host_snapshot.controller_state_outcome,
                before.host_snapshot.controller_state_outcome
            );
            assert_eq!(
                deferred.host_snapshot.state.value,
                before.host_snapshot.state.value
            );
            assert_eq!(
                deferred.host_snapshot.state.version,
                before.host_snapshot.state.version
            );
            assert_eq!(
                deferred.dpu_snapshots[0].state.value,
                before.dpu_snapshots[0].state.value
            );
            assert_eq!(
                deferred.dpu_snapshots[0].state.version,
                before.dpu_snapshots[0].state.version
            );
            assert_eq!(deferred_history, history_before);
            env.run_machine_state_controller_iteration_no_requeue()
                .await;
            let after = snapshot(&env, &host).await;
            assert_eq!(
                after.managed_state,
                ManagedHostState::Reset {
                    reset_state: ResetState::DeletingInstance
                }
            );
            assert_started(
                after.host_snapshot.reset_requested.as_ref().unwrap(),
                before.host_snapshot.reset_requested.as_ref().unwrap(),
            );
            assert_eq!(after.dpu_snapshots[0].state.value, after.managed_state);
            assert_eq!(
                after.host_snapshot.state.version,
                after.dpu_snapshots[0].state.version
            );
        }
    }

    #[crate::sqlx_test]
    async fn reset_contention_preserves_accepted_verification_restarts(pool: sqlx::PgPool) {
        use model::machine::{MachineLastRebootRequested, MachineLastRebootRequestedMode};

        let env = dpf_test_env(pool).await;
        let host = dpf_ingested_host(&env).await;
        // Host and DPU verification have separate early-return paths. Both must
        // save an accepted restart before reset admission can defer the pass.
        for restart_host in [true, false] {
            prepare(&env, &host).await;
            env.api
                .trigger_managed_host_reset(reset_request(host.id.into(), Mode::Set))
                .await
                .unwrap();
            let before = snapshot(&env, &host).await;
            let machine_id = if restart_host {
                host.id.into()
            } else {
                host.dpu_ids[0].into()
            };
            let bmc_ip = if restart_host {
                before.host_snapshot.status.bmc_info.ip.unwrap()
            } else {
                before.dpu_snapshots[0].status.bmc_info.ip.unwrap()
            };
            env.redfish_sim
                .set_bmc_event_log(&bmc_ip.to_string(), Vec::new());
            let receipt = MachineLastRebootRequested {
                time: chrono::Utc::now(),
                mode: MachineLastRebootRequestedMode::Reboot,
                restart_verified: Some(false),
                verification_attempts: Some(2),
            };
            let mut txn = env.db_txn().await;
            db::machine::record_reboot_request(&machine_id, &mut txn, &receipt)
                .await
                .unwrap();
            txn.commit().await.unwrap();
            let actions = env.redfish_sim.timepoint();
            let history_before = histories(&env, &host).await;
            let mut gate = env.db_txn().await;
            db::machine::lock_machine_state_history(gate.as_mut(), &host.dpu_ids[0].into())
                .await
                .unwrap();

            let first = timeout(
                TEST_TIMEOUT,
                env.run_machine_state_controller_iteration_no_requeue(),
            )
            .await;
            let saved = snapshot(&env, &host).await;
            let second = timeout(
                TEST_TIMEOUT,
                env.run_machine_state_controller_iteration_no_requeue(),
            )
            .await;
            let deferred = snapshot(&env, &host).await;
            let history_deferred = histories(&env, &host).await;
            gate.rollback().await.unwrap();
            first.expect("verification bookkeeping must not wait for reset admission");
            second.expect("reset must defer while DPU history is busy");

            for snapshot in [&saved, &deferred] {
                let actual = if restart_host {
                    snapshot.host_snapshot.status.last_reboot_requested
                } else {
                    snapshot.dpu_snapshots[0].status.last_reboot_requested
                };
                assert_eq!(
                    actual,
                    Some(MachineLastRebootRequested {
                        restart_verified: None,
                        verification_attempts: Some(0),
                        ..receipt
                    })
                );
                assert_eq!(
                    snapshot.host_snapshot.reset_requested,
                    before.host_snapshot.reset_requested
                );
                assert_eq!(
                    snapshot.host_snapshot.state.version,
                    before.host_snapshot.state.version
                );
            }
            assert_eq!(
                deferred.host_snapshot.controller_state_outcome,
                saved.host_snapshot.controller_state_outcome
            );
            assert_eq!(history_deferred, history_before);
            assert_eq!(
                env.redfish_sim.actions_since(&actions).all_hosts(),
                vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)]
            );
            env.run_machine_state_controller_iteration_no_requeue()
                .await;
            let after = snapshot(&env, &host).await;
            assert_started(
                after.host_snapshot.reset_requested.as_ref().unwrap(),
                before.host_snapshot.reset_requested.as_ref().unwrap(),
            );
            assert_eq!(
                after.managed_state,
                ManagedHostState::Reset {
                    reset_state: ResetState::DeletingInstance,
                }
            );
            assert_eq!(
                env.redfish_sim.actions_since(&actions).all_hosts(),
                vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)]
            );
        }
    }

    #[crate::sqlx_test]
    async fn admitted_writes_roll_back_when_framework_outcome_persistence_fails(
        pool: sqlx::PgPool,
    ) {
        #[derive(Debug, Clone, Copy)]
        enum Change {
            HeartbeatTimeout,
            ResetStart,
        }

        let env = dpf_test_env(pool).await;
        let host = dpf_ingested_host(&env).await;
        for change in [Change::HeartbeatTimeout, Change::ResetStart] {
            prepare(&env, &host).await;
            let staged_write = match change {
                Change::HeartbeatTimeout => {
                    let mut txn = env.db_txn().await;
                    let dpu = host.dpu().db_machine(&mut txn).await;
                    let mut observation = dpu.network_status_observation.unwrap();
                    observation.observed_at = chrono::Utc::now() - chrono::Duration::hours(1);
                    sqlx::query(
                        "UPDATE machines SET network_status_observation = $1 WHERE id = $2",
                    )
                    .bind(sqlx::types::Json(observation))
                    .bind(host.dpu_ids[0])
                    .execute(txn.as_mut())
                    .await
                    .unwrap();
                    txn.commit().await.unwrap();
                    format!(
                        "EXISTS (SELECT 1 FROM machines WHERE id = '{}' AND \
                         jsonb_path_exists(health_reports, '$.**.id ? (@ == \"HeartbeatTimeout\")'))",
                        host.dpu_ids[0],
                    )
                }
                Change::ResetStart => {
                    env.api
                        .trigger_managed_host_reset(reset_request(host.id.into(), Mode::Set))
                        .await
                        .unwrap();
                    "NEW.reset_requested->>'started_at' IS NOT NULL".to_string()
                }
            };
            let before = snapshot(&env, &host).await;
            let history_before = histories(&env, &host).await;
            // A sequence survives rollback: it proves the injected failure was
            // reached after the branch's write was visible in this transaction.
            // Interpolation is limited to canonical typed IDs and the two
            // fixed predicates above; no caller-supplied SQL is accepted.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE SEQUENCE outcome_faults;
                 CREATE FUNCTION fail_admitted_outcome() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     IF NOT ({staged_write}) THEN RAISE EXCEPTION 'branch write was not staged'; END IF;
                     PERFORM nextval('outcome_faults');
                     RAISE EXCEPTION 'injected outcome persistence failure';
                 END $$;
                 CREATE TRIGGER fail_admitted_outcome BEFORE UPDATE OF controller_state_outcome
                 ON machines FOR EACH ROW WHEN (OLD.id = '{}')
                 EXECUTE FUNCTION fail_admitted_outcome()",
                host.id,
            ))).execute(&env.pool).await.unwrap();
            env.run_machine_state_controller_iteration_no_requeue()
                .await;
            let (faults, called): (i64, bool) =
                sqlx::query_as("SELECT last_value, is_called FROM outcome_faults")
                    .fetch_one(&env.pool)
                    .await
                    .unwrap();
            let rolled_back = snapshot(&env, &host).await;
            let rolled_back_history = histories(&env, &host).await;
            sqlx::raw_sql(
                "DROP TRIGGER fail_admitted_outcome ON machines;
                          DROP FUNCTION fail_admitted_outcome(); DROP SEQUENCE outcome_faults",
            )
            .execute(&env.pool)
            .await
            .unwrap();
            assert_eq!(
                (faults, called),
                (1, true),
                "{change:?}: injected failure was reached"
            );
            assert_eq!(
                rolled_back.host_snapshot.reset_requested,
                before.host_snapshot.reset_requested
            );
            assert_eq!(
                rolled_back.host_snapshot.state.value,
                before.host_snapshot.state.value
            );
            assert_eq!(
                rolled_back.host_snapshot.state.version,
                before.host_snapshot.state.version
            );
            assert_eq!(
                rolled_back.host_snapshot.controller_state_outcome,
                before.host_snapshot.controller_state_outcome
            );
            assert_eq!(
                rolled_back.dpu_snapshots[0].dpu_agent_health_report(),
                before.dpu_snapshots[0].dpu_agent_health_report()
            );
            assert_eq!(
                rolled_back.dpu_snapshots[0].state.value,
                before.dpu_snapshots[0].state.value
            );
            assert_eq!(
                rolled_back.dpu_snapshots[0].state.version,
                before.dpu_snapshots[0].state.version
            );
            assert_eq!(rolled_back_history, history_before);

            env.run_machine_state_controller_iteration_no_requeue()
                .await;
            let recovered = snapshot(&env, &host).await;
            match change {
                Change::HeartbeatTimeout => {
                    let report = recovered.dpu_snapshots[0]
                        .dpu_agent_health_report()
                        .unwrap();
                    assert_eq!(report.alerts.len(), 1);
                    assert_eq!(
                        report.alerts[0].id,
                        health_report::HealthProbeId::heartbeat_timeout()
                    );
                    assert!(matches!(
                        recovered.host_snapshot.controller_state_outcome,
                        Some(PersistentStateHandlerOutcome::DoNothing { .. })
                    ));
                }
                Change::ResetStart => {
                    assert_started(
                        recovered.host_snapshot.reset_requested.as_ref().unwrap(),
                        before.host_snapshot.reset_requested.as_ref().unwrap(),
                    );
                    assert_eq!(
                        recovered.managed_state,
                        ManagedHostState::Reset {
                            reset_state: ResetState::DeletingInstance,
                        }
                    );
                    assert_eq!(
                        recovered.dpu_snapshots[0].state.value,
                        recovered.managed_state
                    );
                }
            }
        }
    }

    #[crate::sqlx_test]
    async fn obsolete_scout_task_is_rejected_without_waiting_and_reuses_its_connection(
        pool: sqlx::PgPool,
    ) {
        use crate::test_support::builder::TestApiBuilder;

        let env = create_test_env(pool.clone()).await;
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let api = TestApiBuilder::new(
            limited.clone(),
            env.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .build();
        let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&limited)
            .await
            .unwrap();
        let host = create_managed_host(&env).await;
        prepare(&env, &host).await;
        let before = snapshot(&env, &host).await;
        let history_before = histories(&env, &host).await;
        let mut gate = env.db_txn().await;
        db::machine::lock_machine_state_history(gate.as_mut(), &host.dpu_ids[0].into())
            .await
            .unwrap();
        let mut request = report(&host);
        request.get_mut().upgrade_task_id = "obsolete-task".into();
        let response = timeout(
            TEST_TIMEOUT,
            api.report_scout_firmware_upgrade_status(request),
        )
        .await;
        let reused: i32 = timeout(
            TEST_TIMEOUT,
            sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&limited),
        )
        .await
        .expect("rejection returns its healthy session")
        .unwrap();
        gate.rollback().await.unwrap();
        assert_eq!(reused, backend);
        assert_eq!(
            response
                .expect("wrong task must not wait for DPU history")
                .unwrap_err()
                .code(),
            Code::FailedPrecondition
        );
        assert_eq!(histories(&env, &host).await, history_before);
        let after = snapshot(&env, &host).await;
        assert_eq!(
            after.host_snapshot.state.value,
            before.host_snapshot.state.value
        );
        assert_eq!(
            after.host_snapshot.state.version,
            before.host_snapshot.state.version
        );
        assert_eq!(
            after.dpu_snapshots[0].state.value,
            before.dpu_snapshots[0].state.value
        );
        assert_eq!(
            after.dpu_snapshots[0].state.version,
            before.dpu_snapshots[0].state.version
        );
        limited.close().await;
    }

    #[crate::sqlx_test]
    async fn scout_deadline_encloses_retries_and_releases_pool_capacity(pool: sqlx::PgPool) {
        use crate::test_support::builder::TestApiBuilder;

        let env = create_test_env(pool.clone()).await;
        let host = create_managed_host(&env).await;
        prepare(&env, &host).await;
        let before = snapshot(&env, &host).await;
        let history_before = histories(&env, &host).await;
        // Only Scout uses this single-slot pool; blockers and observations use
        // the independent fixture pool, so they cannot mask a leaked slot.
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let api = TestApiBuilder::new(
            limited.clone(),
            env.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .build();
        let mut row_gate = env.db_txn().await;
        sqlx::query(HOST_WAIT)
            .bind(host.id)
            .execute(row_gate.as_mut())
            .await
            .unwrap();
        let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(row_gate.as_mut())
            .await
            .unwrap();
        // Scout normally sends no timeout header: exercise the server cap.
        let scout = maybe_done(api.report_scout_firmware_upgrade_status(report(&host)));
        tokio::pin!(scout);
        timeout(TEST_TIMEOUT, async {
            tokio::select! {
                () = &mut scout => panic!("Scout did not reach isolated host wait"),
                _ = wait_for_blocked_query(&env.pool, gate_pid, HOST_WAIT) => {}
            }
        })
        .await
        .expect("Scout reaches its first database wait");
        let mut history_gate = env.db_txn().await;
        assert!(
            db::machine::try_lock_machine_state_history(history_gate.as_mut(), &host.id.into())
                .await
                .unwrap()
        );
        let history_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(history_gate.as_mut())
            .await
            .unwrap();
        // Advance only after an observed database gate. Resume before waiting
        // for PostgreSQL so Tokio cannot auto-advance while network I/O is pending.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(100)).await;
        tokio::time::resume();
        row_gate.rollback().await.unwrap();
        timeout(TEST_TIMEOUT, async {
            tokio::select! {
                () = &mut scout => panic!("Scout did not retry history admission"),
                _ = wait_for_blocked_query(&env.pool, history_pid, "SELECT pg_advisory_xact_lock") => {}
            }
        }).await.expect("Scout reaches its second database wait");
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(201)).await;
        tokio::time::resume();
        let completed = timeout(Duration::from_secs(2), &mut scout).await;
        let probe = timeout(
            Duration::from_secs(2),
            sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&limited),
        )
        .await;
        history_gate.rollback().await.unwrap();
        timeout(TEST_TIMEOUT, &mut scout)
            .await
            .expect("Scout joins after gate release");
        completed.expect("one original deadline covers both waits");
        assert_eq!(
            probe
                .expect("cancelled Scout releases the pool slot before gate release")
                .unwrap(),
            1
        );
        let error = scout.as_mut().take_output().unwrap().unwrap_err();
        assert_eq!(error.code(), Code::DeadlineExceeded);
        let after = snapshot(&env, &host).await;
        assert_eq!(
            after.host_snapshot.state.version,
            before.host_snapshot.state.version
        );
        assert_eq!(after.managed_state, before.managed_state);
        assert_eq!(histories(&env, &host).await, history_before);

        // The main write session has a separate owner from isolated waits.
        // Block the actual state UPDATE after admission and prove cancellation
        // releases its pool slot without committing state/history.
        sqlx::raw_sql("CREATE FUNCTION pause_scout_state_write() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN PERFORM pg_advisory_xact_lock(8908, 2); RETURN NEW; END $$;
            CREATE TRIGGER pause_scout_state_write BEFORE UPDATE OF controller_state_version ON machines
            FOR EACH ROW EXECUTE FUNCTION pause_scout_state_write()")
            .execute(&env.pool).await.unwrap();
        let mut write_gate = env.db_txn().await;
        sqlx::query("SELECT pg_advisory_xact_lock(8908, 2)")
            .execute(write_gate.as_mut())
            .await
            .unwrap();
        let write_gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(write_gate.as_mut())
            .await
            .unwrap();
        let mut request = report(&host);
        request.set_timeout(Duration::from_secs(60));
        let writer = maybe_done(api.report_scout_firmware_upgrade_status(request));
        tokio::pin!(writer);
        timeout(TEST_TIMEOUT, async {
            tokio::select! {
                () = &mut writer => panic!("Scout did not reach its state write"),
                _ = wait_for_blocked_query(&env.pool, write_gate_pid, "UPDATE machines") => {}
            }
        })
        .await
        .expect("Scout reaches its admitted state UPDATE");
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::time::resume();
        let completed = timeout(Duration::from_secs(2), &mut writer).await;
        let probe = timeout(
            Duration::from_secs(2),
            sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&limited),
        )
        .await;
        write_gate.rollback().await.unwrap();
        timeout(TEST_TIMEOUT, &mut writer)
            .await
            .expect("Scout writer joins after release");
        sqlx::raw_sql("DROP TRIGGER pause_scout_state_write ON machines; DROP FUNCTION pause_scout_state_write()")
            .execute(&env.pool).await.unwrap();
        limited.close().await;
        completed.expect("the deadline covers the admitted write");
        assert_eq!(
            probe
                .expect("cancelled write releases capacity before its blocker")
                .unwrap(),
            1
        );
        assert_eq!(
            writer.as_mut().take_output().unwrap().unwrap_err().code(),
            Code::DeadlineExceeded
        );
        let after = snapshot(&env, &host).await;
        assert_eq!(
            after.host_snapshot.state.value,
            before.host_snapshot.state.value
        );
        assert_eq!(
            after.host_snapshot.state.version,
            before.host_snapshot.state.version
        );
        assert_eq!(histories(&env, &host).await, history_before);
    }

    #[crate::sqlx_test]
    async fn scout_deadline_includes_initial_pool_acquisition(pool: sqlx::PgPool) {
        use crate::test_support::builder::TestApiBuilder;

        let env = create_test_env(pool.clone()).await;
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(120))
            .connect_with(pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let api = TestApiBuilder::new(
            limited.clone(),
            env.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .build();
        let held = limited.acquire().await.unwrap();
        let mut request = Request::new(rpc::forge::ScoutFirmwareUpgradeStatusRequest {
            machine_id: Some(
                "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30"
                    .parse()
                    .unwrap(),
            ),
            ..Default::default()
        });
        // The listener's ingress stamp must survive intervening admission time.
        // An already expired request returns on its first poll, before acquiring
        // the held pool connection or starting a fresh handler-relative timeout.
        let mut expired = Request::new(request.get_ref().clone());
        expired.set_timeout(Duration::from_millis(100));
        expired
            .extensions_mut()
            .insert(crate::api::RequestReceivedAt(
                tokio::time::Instant::now() - Duration::from_secs(1),
            ));
        let mut expired_call = Box::pin(api.report_scout_firmware_upgrade_status(expired));
        let std::task::Poll::Ready(expired_result) = futures_util::poll!(&mut expired_call) else {
            panic!("expired ingress must not restart the budget at handler entry");
        };
        assert_eq!(expired_result.unwrap_err().code(), Code::DeadlineExceeded);
        drop(expired_call);
        request.set_timeout(Duration::from_millis(100));
        let result = timeout(
            Duration::from_secs(5),
            api.report_scout_firmware_upgrade_status(request),
        )
        .await;
        drop(held);
        let error = result
            .expect("request deadline precedes the pool acquire timeout")
            .unwrap_err();
        assert_eq!(error.code(), Code::DeadlineExceeded);
        assert_eq!(error.message(), "scout firmware report deadline exceeded");
        assert_eq!(
            error.metadata().get("nico-error-code").unwrap(),
            "NICO-API-504"
        );
        limited.close().await;
    }
}

/// Expectations for the initial provisioning flow, shared by every env below.
fn provisioning_mock() -> MockDpfOperations {
    let mut mock = MockDpfOperations::new();
    mock.expect_register_dpu_device()
        .returning(|_, _, _| Ok(()));
    mock.expect_register_dpu_node().returning(|_| Ok(()));
    mock.expect_release_maintenance_hold().returning(|_| Ok(()));
    mock.expect_is_reboot_required().returning(|_| Ok(false));
    mock.expect_get_dpu_phase_observation()
        .returning(|_, _| Ok(phase_observation(DpuPhase::Ready)));
    mock.expect_deployment_type_for_dpu()
        .returning(|_, _| Ok(DpuDeploymentType::Bf3));
    mock.expect_verify_node_labels().returning(|_, _| Ok(true));
    // BMC MACs are recorded before discovery, so its DPU service lookup is reached, not skipped.
    crate::tests::dpf::expect_dpf_service_inventory(&mut mock);
    mock
}

/// A reset is only offered to DPF-ingested hosts, and `create_managed_host_with_dpf`
/// drives the real provisioning flow, so these tests need DPF enabled in config plus an
/// SDK for it to register against. Same starting point as the `dpf` suites.
pub(in crate::tests) async fn dpf_test_env(pool: sqlx::PgPool) -> TestEnv {
    env_with_dpf_mock(pool, provisioning_mock()).await
}

/// What `snapshot_host` reports for the host's DPF CRs, which is the only thing
/// `DeletingCrs` polls on.
#[derive(Clone, Copy)]
enum DpfCrs {
    Present { dpu_count: usize },
    Gone,
}

async fn reset_controller_env(pool: sqlx::PgPool, crs: DpfCrs) -> TestEnv {
    let mut mock = provisioning_mock();
    mock.expect_force_delete_host().returning(|_, _| Ok(()));
    mock.expect_delete_host_bmc_credential_secrets()
        .returning(|_, _| Ok(true));
    mock.expect_snapshot_host()
        .returning(move |_| Ok(host_dpf_snapshot(crs)));

    env_with_dpf_mock(pool, mock).await
}

/// A present CR set must match the fixture's DPU count. An incomplete set
/// reports a teardown error instead of waiting for all CRs to disappear.
fn host_dpf_snapshot(crs: DpfCrs) -> HostDpfSnapshot {
    match crs {
        DpfCrs::Gone => HostDpfSnapshot {
            dpu_node: None,
            dpu_devices: Vec::new(),
            dpus: Vec::new(),
        },
        DpfCrs::Present { dpu_count } => {
            let device_names = (0..dpu_count)
                .map(|index| format!("device-{index}"))
                .collect::<Vec<_>>();
            HostDpfSnapshot {
                dpu_node: Some(DpuNodeSummary {
                    name: "node-mock".to_string(),
                    labels: Default::default(),
                    annotations: Default::default(),
                    dpu_device_refs: device_names.clone(),
                }),
                dpu_devices: device_names
                    .into_iter()
                    .map(|name| DpuDeviceSummary {
                        name,
                        labels: Default::default(),
                        bmc_ip: None,
                        bmc_port: None,
                        serial_number: String::new(),
                    })
                    .collect(),
                dpus: Vec::new(),
            }
        }
    }
}

async fn env_with_dpf_mock(pool: sqlx::PgPool, mock: MockDpfOperations) -> TestEnv {
    let dpf_sdk: Arc<dyn DpfOperations> = Arc::new(mock);

    let mut config = get_config();
    config.dpf = crate::cfg::file::DpfConfig {
        enabled: true,
        deployments: crate::cfg::file::DpfDeploymentsConfig {
            bf3: crate::cfg::file::DpfDeploymentConfig {
                bfb_url: Some("http://example.com/test.bfb".to_string()),
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };

    create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_dpf_sdk(dpf_sdk),
    )
    .await
}

pub(in crate::tests) async fn dpf_ingested_host(env: &TestEnv) -> TestManagedHost {
    timeout(TEST_TIMEOUT, create_managed_host_with_dpf(env))
        .await
        .expect("timed out during initial provisioning")
}

fn reset_request(machine_id: MachineId, mode: Mode) -> Request<ManagedHostResetRequest> {
    Request::new(ManagedHostResetRequest {
        machine_id: Some(machine_id),
        mode: mode.into(),
        initiator: UpdateInitiator::AdminCli.into(),
        allow_reset_with_instance: false,
        ignore_cleanup: false,
    })
}

/// The operator's acknowledgement that the reset may destroy a live instance.
pub(in crate::tests) fn reset_request_allowing_instance(
    machine_id: MachineId,
) -> Request<ManagedHostResetRequest> {
    let mut request = reset_request(machine_id, Mode::Set);
    request.get_mut().allow_reset_with_instance = true;
    request
}

/// `Set` persists a pending request in `machines.reset_requested` that both
/// the controller and `reset list` can read. With no Instance to retain, Reset
/// proceeds to DPF teardown even when no DPU network observation is available.
#[crate::sqlx_test]
async fn reset_without_instance_records_request_and_skips_network_wait(pool: sqlx::PgPool) {
    let env = dpf_test_env(pool).await;
    let managed_host = dpf_ingested_host(&env).await;
    managed_host.mark_machine_for_updates().await;
    let host_id: MachineId = managed_host.id.into();

    // Nothing is pending beforehand, so the list is selecting on the column rather than
    // returning every host.
    let listed = env
        .api
        .list_managed_hosts_waiting_for_reset(Request::new(ManagedHostResetListRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert!(listed.hosts.is_empty());

    env.api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .unwrap();

    let request = managed_host
        .host()
        .db_machine(&env.pool)
        .await
        .reset_requested
        .expect("the reset request should persist on the host row");
    assert_eq!(request.initiator, UpdateInitiator::AdminCli.as_str_name());
    assert!(
        request.started_at.is_none(),
        "a fresh request is unstarted, which is the condition the controller hinge fires on"
    );

    let listed = env
        .api
        .list_managed_hosts_waiting_for_reset(Request::new(ManagedHostResetListRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.hosts.len(), 1);
    assert_eq!(listed.hosts[0].id, Some(host_id));
    assert_eq!(
        listed.hosts[0].initiator,
        UpdateInitiator::AdminCli.as_str_name()
    );
    assert!(listed.hosts[0].requested_at.is_some());
    assert!(
        listed.hosts[0].started_at.is_none(),
        "the operator reads an absent Started At as 'the controller has not picked this up'"
    );

    // An unassigned host can need Reset precisely because its agent never
    // reported a usable configuration. There is no tenant allocation to retain.
    sqlx::query("UPDATE machines SET network_status_observation = NULL WHERE id = $1")
        .bind(managed_host.dpu_ids[0])
        .execute(&env.pool)
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_until_state_matches(
        &managed_host.host().id,
        3,
        ManagedHostState::Reset {
            reset_state: ResetState::DeletingCrs,
        },
    )
    .await;
    let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
    assert!(snapshot.instance.is_none());
    assert!(
        snapshot.dpu_snapshots[0]
            .network_status_observation
            .is_none()
    );
    assert!(
        snapshot
            .host_snapshot
            .reset_requested
            .as_ref()
            .unwrap()
            .started_at
            .is_some()
    );
}

/// A preparation failure is safe to recover, but reset must still wait for
/// independent lockdown readback and the controller's persisted Failed phase.
#[crate::sqlx_test]
async fn reset_waits_for_nic_firmware_lockdown_restoration(pool: sqlx::PgPool) {
    use carbide_libmlx_model::firmware::operation::{
        FirmwareOperation, FirmwareOperationPhase, FirmwareOperationState,
    };
    use carbide_libmlx_model::firmware::result::FirmwareFlashReport;
    use model::machine::nic_firmware::NicFirmwarePhase;
    use model::test_support::nic_firmware as fixtures;
    use rpc::protos::mlx_device as pb;
    use rpc::protos::mlx_device::mlx_device_lockdown_result::Result as LockdownResult;

    use crate::auth::AuthContext;

    let env = dpf_test_env(pool).await;
    let managed_host = dpf_ingested_host(&env).await;
    managed_host.mark_machine_for_updates().await;
    let host_id: MachineId = managed_host.id.into();

    // A reset queued before firmware recovery resumed remains withdrawable.
    env.api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .unwrap();
    let mut admitted = fixtures::operation();
    admitted.phase = NicFirmwarePhase::UpdatingFirmware { target_index: 0 };
    let target = &mut admitted.targets[0];
    target.supervisor_instance_id = Some("reset-test-helper".into());
    target.receipt = Some(FirmwareOperation {
        operation_id: admitted.operation_id.clone(),
        state: FirmwareOperationState::Failed,
        phase: Some(FirmwareOperationPhase::Prepare),
        report: FirmwareFlashReport {
            expected_version: Some(target.resolution.entry.firmware.version.clone()),
            ..Default::default()
        },
        diagnostic: Some("image preparation failed before mutation".into()),
    });
    admitted.validate().expect("valid admitted operation");
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        managed_host.id.as_host_machine_id(),
        &ManagedHostState::NicFirmwareUpdating {
            operation: admitted,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Clear))
        .await
        .unwrap();
    let error = env
        .api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(error.message().contains("NIC firmware recovery"));
    let active = db::machine::find_one(&env.pool, &managed_host.id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert!(active.reset_requested.is_none());
    assert!(matches!(
        active.state.value,
        ManagedHostState::NicFirmwareUpdating {
            operation: model::machine::nic_firmware::NicFirmwareOperation {
                phase: NicFirmwarePhase::UpdatingFirmware { .. },
                ..
            }
        }
    ));

    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let restoring = db::machine::find_one(&env.pool, &managed_host.id, Default::default())
        .await
        .unwrap()
        .unwrap();
    let ManagedHostState::NicFirmwareUpdating { operation } = &restoring.state.value else {
        panic!("preparation failure must restore lockdown before allowing reset");
    };
    assert!(matches!(
        operation.phase,
        NicFirmwarePhase::RestoringLockdown {
            failure: Some(_),
            ..
        }
    ));
    assert!(operation.lockdown.result.is_none());

    // The reset API must preserve restoration ownership until its independent
    // status read has committed, even though preparation already failed safely.
    let error = env
        .api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .expect_err("reset must wait for lockdown restoration");
    assert_eq!(error.code(), Code::FailedPrecondition);
    let retained = db::machine::find_one(&env.pool, &managed_host.id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert!(retained.reset_requested.is_none());
    assert_eq!(retained.state.value, restoring.state.value);
    assert_eq!(retained.state.version, restoring.state.version);

    // Report a separate status read for the restoration revision before the
    // controller can persist Failed and release the reset guard.
    let target = &operation.targets[0];
    let model::nic_firmware::NicFirmwareCardSelector::Mac(mac) = target.selector else {
        panic!("fixture selects its card by MAC")
    };
    let observed_device = pb::MlxDeviceInfo {
        pci_name: target.pci_name.clone(),
        base_mac: mac.to_string(),
        ..Default::default()
    };
    let mut request = Request::new(pb::PublishMlxObservationReportRequest {
        report: Some(pb::MlxObservationReport {
            machine_id: Some(host_id),
            observations: vec![pb::MlxObservation {
                device_info: Some(observed_device),
                lockdown_result: Some(pb::MlxDeviceLockdownResult {
                    controller_state_version: restoring.state.version.to_string(),
                    pci_name: target.pci_name.clone(),
                    expected_device: Some(target.selector.clone().into()),
                    result: Some(LockdownResult::StatusReport(pb::StatusReport {
                        device_id: target.pci_name.clone(),
                        status: pb::LockStatus::Unlocked.into(),
                        timestamp: chrono::Utc::now().to_rfc3339(),
                    })),
                }),
                ..Default::default()
            }],
            ..Default::default()
        }),
    });
    let mut auth = AuthContext::default();
    auth.principals
        .push(carbide_authn::middleware::Principal::SpiffeMachineIdentifier(host_id.to_string()));
    request.extensions_mut().insert(auth);
    env.api
        .publish_mlx_observation_report(request)
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;

    let failed = db::machine::find_one(&env.pool, &managed_host.id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        failed.state.value,
        ManagedHostState::NicFirmwareUpdating {
            operation: model::machine::nic_firmware::NicFirmwareOperation {
                phase: NicFirmwarePhase::Failed { .. },
                ..
            }
        }
    ));
    assert!(failed.reset_requested.is_none());
    env.api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;

    let resetting = db::machine::find_one(&env.pool, &managed_host.id, Default::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        resetting.state.value,
        ManagedHostState::Reset {
            reset_state: ResetState::DeletingInstance,
        }
    );
    assert!(
        resetting
            .reset_requested
            .expect("accepted reset")
            .started_at
            .is_some()
    );
}

/// A reset tears down every DPU attached to a host, so it is only expressible against the
/// host; and the host-update alert is what takes the host out of allocation before its
/// data is destroyed. Neither refusal may leave a half-recorded reset behind.
#[crate::sqlx_test]
async fn reset_set_rejects_a_dpu_target_and_an_unacknowledged_host(pool: sqlx::PgPool) {
    let env = dpf_test_env(pool).await;
    let managed_host = dpf_ingested_host(&env).await;

    let error = env
        .api
        .trigger_managed_host_reset(reset_request(managed_host.dpu().id.into(), Mode::Set))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(
        error.message().contains("not a host machine"),
        "unexpected message: {}",
        error.message()
    );

    // DPF-ingested, but no operator has taken it out of service yet.
    let error = env
        .api
        .trigger_managed_host_reset(reset_request(managed_host.id.into(), Mode::Set))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(
        error.message().contains("HostUpdateInProgress"),
        "unexpected message: {}",
        error.message()
    );

    assert!(
        managed_host
            .host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .is_none()
    );
}

/// Re-ingestion re-registers the host's DPF CRs, so a host that was never ingested through
/// DPF has nothing to come back as and is refused before anything is recorded.
#[crate::sqlx_test]
async fn reset_set_rejects_a_host_not_ingested_through_dpf(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    // Carries the alert, so the DPF gate is the only precondition it can fail.
    managed_host.mark_machine_for_updates().await;

    let error = env
        .api
        .trigger_managed_host_reset(reset_request(managed_host.id.into(), Mode::Set))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().contains("not ingested via DPF"),
        "unexpected message: {}",
        error.message()
    );

    assert!(
        managed_host
            .host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .is_none()
    );
}

/// A reset destroys a live instance and its data, so the flag is the only thing allowing it.
#[crate::sqlx_test]
async fn reset_set_destroys_a_live_instance_only_when_the_operator_allows_it(pool: sqlx::PgPool) {
    let env = dpf_test_env(pool).await;
    let managed_host = dpf_ingested_host(&env).await;
    let host_id: MachineId = managed_host.id.into();

    // The required alert prevents allocation, so allocate before marking for updates.
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let _instance = managed_host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    managed_host.mark_machine_for_updates().await;

    let error = env
        .api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().contains("--allow-reset-with-instance"),
        "the refusal has to name the flag that overrides it: {}",
        error.message()
    );

    assert!(
        managed_host
            .host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .is_none()
    );

    // Same host, same live instance: the acknowledgement is the only thing that changes.
    env.api
        .trigger_managed_host_reset(reset_request_allowing_instance(host_id))
        .await
        .unwrap();

    assert!(
        managed_host
            .host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .is_some(),
        "an acknowledged reset has to be recorded for the controller to act on"
    );
}

/// The controller stops managing a force-deleting host, so a reset recorded there never runs.
#[crate::sqlx_test]
async fn reset_set_rejects_a_force_deleting_host(pool: sqlx::PgPool) {
    let env = dpf_test_env(pool).await;
    let managed_host = dpf_ingested_host(&env).await;
    // Every other precondition is satisfied, so force-deletion is the only one left to fail.
    managed_host.mark_machine_for_updates().await;

    let mut txn = env.db_txn().await;
    let host = managed_host.host().db_machine(&mut txn).await;
    assert!(
        db::machine::advance(&host, &mut txn, &ManagedHostState::ForceDeletion, None)
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();

    let error = env
        .api
        .trigger_managed_host_reset(reset_request(managed_host.id.into(), Mode::Set))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().contains("force-deleted"),
        "unexpected message: {}",
        error.message()
    );

    assert!(
        managed_host
            .host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .is_none()
    );
}

/// Pending force deletion must reject replacement reset requests for either Admin-wait choice,
/// while list and Clear preserve the operator's ability to inspect and withdraw an earlier request.
#[crate::sqlx_test]
async fn pending_force_delete_rejects_reset_set_but_preserves_list_and_clear(pool: sqlx::PgPool) {
    struct Case {
        requires_admin_ack: bool,
    }

    let env = dpf_test_env(pool).await;
    for case in [
        // False still records force-delete intent even though the extra Admin wait was omitted.
        Case {
            requires_admin_ack: false,
        },
        // True must impose the same reset refusal without restricting withdrawal.
        Case {
            requires_admin_ack: true,
        },
    ] {
        // Record a valid pending reset before force deletion takes precedence over it.
        let managed_host = dpf_ingested_host(&env).await;
        managed_host.mark_machine_for_updates().await;
        let host_id: MachineId = managed_host.id.into();
        env.api
            .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
            .await
            .expect("record the initial reset");
        let mut txn = env.db_txn().await;
        let original_request = managed_host
            .host()
            .db_machine(&mut txn)
            .await
            .reset_requested
            .expect("find the recorded request");
        sqlx::query("UPDATE machines SET force_delete_requires_admin_ack = $2 WHERE id = $1")
            .bind(host_id)
            .bind(case.requires_admin_ack)
            .execute(txn.as_mut())
            .await
            .expect("persist pending force-delete intent");
        txn.commit().await.expect("commit force-delete intent");

        // A new Set must fail before it replaces the request the operator can still withdraw.
        let error = env
            .api
            .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
            .await
            .expect_err("pending force deletion must reject a new reset");
        assert_eq!(error.code(), Code::FailedPrecondition);
        assert!(error.message().contains("force-deleted"));
        let mut txn = env.db_txn().await;
        let retained_request = managed_host
            .host()
            .db_machine(&mut txn)
            .await
            .reset_requested
            .expect("retain the earlier reset after refusing its replacement");
        assert_eq!(retained_request.requested_at, original_request.requested_at);
        assert_eq!(retained_request.started_at, original_request.started_at);
        txn.commit()
            .await
            .expect("finish the rejected replacement check");

        // List and Clear remain available even though another Set cannot be fulfilled.
        let listed = env
            .api
            .list_managed_hosts_waiting_for_reset(Request::new(ManagedHostResetListRequest {}))
            .await
            .expect("list the earlier reset")
            .into_inner();
        assert!(listed.hosts.iter().any(|host| host.id == Some(host_id)));
        env.api
            .trigger_managed_host_reset(reset_request(host_id, Mode::Clear))
            .await
            .expect("withdraw the unstarted reset");
        let mut txn = env.db_txn().await;
        let persisted = managed_host.host().db_machine(&mut txn).await;
        assert!(persisted.reset_requested.is_none());
        assert_eq!(
            persisted.force_delete_requires_admin_ack,
            Some(case.requires_admin_ack)
        );
        txn.commit()
            .await
            .expect("finish the persisted withdrawal check");
    }
}

/// A reset Set validated before concurrent force-delete intent commits must fail its atomic write,
/// preventing successful API acknowledgement of a request that the controller will never consume.
#[crate::sqlx_test]
async fn reset_set_rechecks_force_delete_intent_after_waiting_for_the_host(pool: sqlx::PgPool) {
    let env = dpf_test_env(pool).await;
    let managed_host = dpf_ingested_host(&env).await;
    managed_host.mark_machine_for_updates().await;
    let host_id: MachineId = managed_host.id.into();

    // Hold uncommitted force-delete intent so Set loads the earlier eligible snapshot.
    let mut force_delete = env.db_txn().await;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(force_delete.as_mut())
        .await
        .expect("find the force-delete transaction");
    sqlx::query("UPDATE machines SET force_delete_requires_admin_ack = false WHERE id = $1")
        .bind(host_id)
        .execute(force_delete.as_mut())
        .await
        .expect("record intent while retaining the host row lock");
    let commit_force_delete = async {
        // Commit only after Set reaches its conditional write, proving snapshot validation already passed.
        db::test_support::postgres::wait_for_blocked_query(
            &mut env.db_reader(),
            blocker_pid,
            "UPDATE machines SET reset_requested",
        )
        .await;
        force_delete
            .commit()
            .await
            .expect("publish force-delete intent");
    };

    // Release the concurrent writer only at the reset write, then observe the API refusal.
    let (reset_result, ()) = timeout(TEST_TIMEOUT, async {
        tokio::join!(
            env.api
                .trigger_managed_host_reset(reset_request(host_id, Mode::Set)),
            commit_force_delete,
        )
    })
    .await
    .expect("reset must finish after the force-delete transaction commits");
    let error = reset_result.expect_err("newly committed force-delete intent must reject Set");
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(error.message().contains("force-deleted"));

    // Reload the row to prove the rejected API call did not leave a reset behind.
    let mut txn = env.db_txn().await;
    let persisted = managed_host.host().db_machine(&mut txn).await;
    assert!(persisted.reset_requested.is_none());
    assert_eq!(persisted.force_delete_requires_admin_ack, Some(false));
    txn.commit()
        .await
        .expect("finish the concurrent reset check");
}

/// A pending force-delete writer holds the host row. Reset admission must defer
/// without persisting a start timestamp, state transition, or controller outcome.
#[crate::sqlx_test]
async fn queued_reset_defers_while_force_delete_holds_the_host_row(pool: sqlx::PgPool) {
    // Provision a DPF host and satisfy the operator precondition for queuing reset.
    let env = dpf_test_env(pool).await;
    let managed_host = dpf_ingested_host(&env).await;
    managed_host.mark_machine_for_updates().await;
    let host_id: MachineId = managed_host.id.into();

    // Queue reset through the API while force deletion has not been requested.
    env.api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .expect("record the queued reset");

    // Reload the queued request and save the version to detect a committed controller transition.
    let mut txn = env.db_txn().await;
    let queued_host = managed_host.host().db_machine(&mut txn).await;
    let queued_reset = queued_host
        .reset_requested
        .as_ref()
        .expect("the reset is persisted before the controller loads it");
    assert!(queued_reset.started_at.is_none());
    txn.commit().await.expect("finish the queued reset read");

    // Record default graceful intent directly to isolate reset admission from DPF observations and cleanup.
    // Keep its row lock uncommitted so the controller chooses reset from the earlier snapshot.
    let mut force_delete = env.db_txn().await;
    sqlx::query("UPDATE machines SET force_delete_requires_admin_ack = false WHERE id = $1")
        .bind(host_id)
        .execute(force_delete.as_mut())
        .await
        .expect("record intent while retaining the host row lock");
    // A busy row defers the real framework pass without writing an outcome.
    // Always release the gate before asserting so a regression cannot strand cleanup.
    let iteration = timeout(
        TEST_TIMEOUT,
        env.run_machine_state_controller_iteration_no_requeue(),
    )
    .await;
    force_delete
        .commit()
        .await
        .expect("publish force-delete intent");
    iteration.expect("busy reset admission must finish before the force-delete lock is released");

    // Reload controller state and reset to prove rejected admission committed neither teardown nor its start time.
    let mut txn = env.db_txn().await;
    let retained = managed_host.host().db_machine(&mut txn).await;
    assert_eq!(retained.state.value, ManagedHostState::Ready);
    assert_eq!(retained.state.version, queued_host.state.version);
    assert_eq!(retained.force_delete_requires_admin_ack, Some(false));
    let retained_reset = retained
        .reset_requested
        .expect("force deletion retains the queued reset for operator withdrawal");
    assert_eq!(&retained_reset, queued_reset);
    assert_eq!(
        retained.controller_state_outcome,
        queued_host.controller_state_outcome
    );
    txn.commit()
        .await
        .expect("finish the rejected reset-start check");
}

/// `Clear` is the withdrawal path, and it closes once the controller stamps `started_at`
/// and begins tearing the host down. Both halves matter: an operator has to be able to take
/// back a request that has not started, and a late clear must not cancel a teardown that is
/// already deleting the tenant instance and the host's DPF CRs. A second `set` is refused for
/// the same reason: it would restart the teardown from scratch.
#[crate::sqlx_test]
async fn reset_set_and_clear_are_refused_once_a_reset_has_started(pool: sqlx::PgPool) {
    let env = dpf_test_env(pool).await;
    let managed_host = dpf_ingested_host(&env).await;
    managed_host.mark_machine_for_updates().await;
    let host_id: MachineId = managed_host.id.into();

    env.api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .unwrap();
    env.api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Clear))
        .await
        .unwrap();

    assert!(
        managed_host
            .host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .is_none()
    );

    // Nothing pending matches no row, which has to surface as a precondition, not a raw
    // database error.
    let error = env
        .api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Clear))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);

    // Request again, then stamp it started the way the controller hinge does when it moves
    // the host into `Reset`.
    env.api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .unwrap();
    start_pending_reset_fixture(&env, &managed_host, ResetState::DeletingInstance).await;

    let error = env
        .api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Clear))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().contains("already started"),
        "unexpected message: {}",
        error.message()
    );

    // A second `set` must not replace a started reset.
    let error = env
        .api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().contains("already in progress"),
        "unexpected message: {}",
        error.message()
    );

    let request = managed_host
        .host()
        .db_machine(&env.pool)
        .await
        .reset_requested
        .expect("the started reset should survive a refused clear and set");
    assert!(request.started_at.is_some());
}

/// Records a reset the way an operator would, then drops the host straight into
/// `DeletingCrs` so a single iteration exercises that substate on its own. `started_at` is
/// stamped because the hinge fires on any unstarted request and would otherwise pull the
/// host back to `DeletingInstance`.
async fn enter_deleting_crs(env: &TestEnv, managed_host: &TestManagedHost) {
    managed_host.mark_machine_for_updates().await;
    let host_id: MachineId = managed_host.id.into();
    env.api
        .trigger_managed_host_reset(reset_request(host_id, Mode::Set))
        .await
        .unwrap();

    start_pending_reset_fixture(env, managed_host, ResetState::DeletingCrs).await;
}

/// Keep the stamp and propagated controller state in the same transaction, as
/// required by reset admission. Tests choose the substate they need to exercise.
async fn start_pending_reset_fixture(
    env: &TestEnv,
    managed_host: &TestManagedHost,
    reset_state: ResetState,
) {
    let mut txn = env.db_txn().await;
    let current = managed_host.host().db_machine(&mut txn).await;
    assert_eq!(
        db::machine::try_start_managed_host_reset(
            txn.as_mut(),
            &managed_host.id.into(),
            current.state.version,
            current
                .reset_requested
                .as_ref()
                .expect("pending reset fixture"),
            &managed_host.dpu_ids,
        )
        .await
        .unwrap(),
        db::machine::ManagedHostResetAdmission::Started,
    );
    assert_eq!(
        db::machine::try_update_controller_state(
            txn.as_mut(),
            &managed_host.id.into(),
            current.state.version,
            current.state.version.increment(),
            &ManagedHostState::Reset { reset_state },
        )
        .await
        .unwrap(),
        db::ConditionalWrite::Applied(()),
    );
    txn.commit().await.unwrap();
}

async fn host_state(env: &TestEnv, managed_host: &TestManagedHost) -> ManagedHostState {
    managed_host
        .host()
        .db_machine(&env.pool)
        .await
        .current_state()
        .clone()
}

/// Registration refuses a CR that still carries a `deletionTimestamp`, so `DeletingCrs`
/// waits for the delete to drain rather than for it to be accepted. Re-ingesting early
/// would recreate nothing and strand the host.
#[crate::sqlx_test]
async fn reset_holds_in_deleting_crs_while_the_dpf_crs_remain(pool: sqlx::PgPool) {
    let env = reset_controller_env(pool, DpfCrs::Present { dpu_count: 1 }).await;
    let managed_host = dpf_ingested_host(&env).await;
    enter_deleting_crs(&env, &managed_host).await;

    timeout(TEST_TIMEOUT, env.run_machine_state_controller_iteration())
        .await
        .expect("timed out during state controller iteration");

    let state = host_state(&env, &managed_host).await;
    assert!(
        matches!(
            state,
            ManagedHostState::Reset {
                reset_state: ResetState::DeletingCrs
            }
        ),
        "an undrained CR set has to hold the reset, got {state:?}"
    );
}

/// CR deletion hands off to credential cleanup. Pending finalizers and a transient
/// cleanup failure must retain the reset request until discovery can safely restart.
#[crate::sqlx_test]
async fn reset_waits_for_bmc_credential_secrets_before_reingestion(pool: sqlx::PgPool) {
    let mut mock = provisioning_mock();
    mock.expect_force_delete_host().returning(|_, _| Ok(()));
    mock.expect_snapshot_host()
        .returning(|_| Ok(host_dpf_snapshot(DpfCrs::Gone)));
    let mut attempts = 0;
    mock.expect_delete_host_bmc_credential_secrets()
        .returning(move |_, _| {
            attempts += 1;
            match attempts {
                1 => Ok(false),
                2 => Err(carbide_dpf::DpfError::InvalidState(
                    "injected credential cleanup failure".to_string(),
                )),
                _ => Ok(true),
            }
        });
    let env = env_with_dpf_mock(pool, mock).await;
    let managed_host = dpf_ingested_host(&env).await;
    enter_deleting_crs(&env, &managed_host).await;

    timeout(TEST_TIMEOUT, env.run_machine_state_controller_iteration())
        .await
        .expect("timed out during state controller iteration");

    let deleting_secrets = ManagedHostState::Reset {
        reset_state: ResetState::DeletingBmcCredentialSecrets,
    };
    assert_eq!(host_state(&env, &managed_host).await, deleting_secrets);
    env.run_machine_state_controller_iteration().await;
    {
        let mut txn = env.db_txn().await;
        let host = managed_host.host().db_machine(&mut txn).await;
        assert_eq!(*host.current_state(), deleting_secrets);
        assert!(host.reset_requested.as_ref().unwrap().started_at.is_some());
        assert!(matches!(&host.controller_state_outcome,
            Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason == "waiting for managed host BMC credential Secrets to be deleted"));
    }
    env.run_machine_state_controller_iteration().await;
    assert_eq!(host_state(&env, &managed_host).await, deleting_secrets);
    env.run_machine_state_controller_iteration().await;
    match host_state(&env, &managed_host).await {
        ManagedHostState::DpuDiscoveringState { dpu_states } => {
            assert!(!dpu_states.states.is_empty());
            for (dpu_id, dpu_state) in &dpu_states.states {
                assert_eq!(
                    *dpu_state,
                    DpuDiscoveringState::Initializing,
                    "DPU {dpu_id} has to re-enter discovery from the start"
                );
            }
        }
        other => panic!("a drained reset re-enters DPU discovery, got {other:?}"),
    }

    assert!(
        managed_host
            .host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .is_none()
    );
}

/// The controller parks any host carrying a failure record in `Failed` before it dispatches on
/// state, and `Failed` refuses `Clear`, so a parked reset can neither finish nor be withdrawn.
#[crate::sqlx_test]
async fn reset_completes_while_the_host_carries_a_failure_record(pool: sqlx::PgPool) {
    let env = reset_controller_env(pool, DpfCrs::Gone).await;
    let managed_host = dpf_ingested_host(&env).await;
    enter_deleting_crs(&env, &managed_host).await;

    let mut txn = env.db_txn().await;
    let host = managed_host.host().db_machine(&mut txn).await;
    db::machine::update_failure_details(
        &host,
        &mut txn,
        FailureDetails {
            cause: model::machine::FailureCause::NVMECleanFailed {
                err: "failed before the reset was requested".to_string(),
            },
            source: model::machine::FailureSource::Scout,
            failed_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    timeout(TEST_TIMEOUT, env.run_machine_state_controller_iteration())
        .await
        .expect("timed out during state controller iteration");

    assert_eq!(
        host_state(&env, &managed_host).await,
        ManagedHostState::Reset {
            reset_state: ResetState::DeletingBmcCredentialSecrets,
        }
    );
    timeout(TEST_TIMEOUT, env.run_machine_state_controller_iteration())
        .await
        .expect("timed out during credential cleanup");

    let state = host_state(&env, &managed_host).await;
    assert!(
        matches!(state, ManagedHostState::DpuDiscoveringState { .. }),
        "a failure record must not park a reset that is already tearing the host down, \
         got {state:?}"
    );
}

/// Targeted Instance cleanup preserves the DPU's Admin grant. A subsequent
/// reset returns only the tenant grant through the configured provider.
#[crate::sqlx_test]
async fn reset_releases_only_the_tenant_vpc_loopback_through_its_provider(
    database: sqlx::PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(database, VPC_DPU_LOOPBACK).await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let env = &fixture.env;
    let host = create_managed_host(env).await;
    let dpu = host.dpu_ids[0];
    let segment = env.create_vpc_and_tenant_segment().await;
    let tenant = db::vpc::find_by_segment(&env.pool, segment)
        .await?
        .expect("tenant segment")
        .id;
    let instance = host
        .instance_builer(env)
        .single_interface_network_config(segment)
        .build()
        .await;
    crate::db_init::create_admin_vpc(&env.api, Some(65_000)).await?;
    let admin = db::network_segment::admin(&env.pool).await?[0]
        .config
        .vpc_id
        .expect("Admin VPC");
    let (_, tenant_grant) = fixture.attach_vpc_loopback(dpu, tenant).await?;
    let (admin_ip, admin_grant) = fixture.attach_vpc_loopback(dpu, admin).await?;

    // Present the Admin pair as a removed Instance membership to the shared
    // cleanup path. Only the Admin segment still needs this grant.
    let mut txn = env.db_txn().await;
    db::instance::find_by_id_for_update(&mut txn, instance.id)
        .await?
        .expect("live loopback owner");
    let removed = db::vpc_dpu_loopback::delete_unretained_instance_loopbacks(
        &mut txn,
        instance.id,
        &HashSet::from([(dpu, admin)]),
        &HashSet::new(),
    )
    .await?;
    carbide_machine_controller::handler::release_removed_vpc_dpu_loopbacks(
        &env.api.instrumentation,
        &env.api.resource_pool_registry,
        &env.common_pools,
        &mut txn,
        removed,
    )
    .await?;
    txn.commit().await?;

    // Resume a saved reset. The first iteration switches to Admin networking.
    let reset = ManagedHostState::Reset {
        reset_state: model::machine::ResetState::DeletingInstance,
    };
    sqlx::query("UPDATE machines SET controller_state = $2 WHERE id = $1")
        .bind(host.id)
        .bind(sqlx::types::Json(&reset))
        .execute(&env.pool)
        .await?;
    env.run_machine_state_controller_iteration_no_requeue()
        .await;
    host.network_configured(env).await;
    let mut snapshot = host.snapshot(&mut env.db_reader()).await;
    assert!(snapshot.use_admin_network() && snapshot.managed_host_network_config_version_synced());

    // Finish reset with services built from the API that owns these grants.
    let mut services = env.machine_state_handler_services();
    let mut writes = DbWriteBatch::new();
    let mut context = StateHandlerContext {
        deadline: tokio::time::Instant::now() + TEST_TIMEOUT,
        services: &mut services,
        metrics: &mut Default::default(),
        pending_db_writes: &mut writes,
    };
    let mut outcome = env
        .machine_state_handler
        .handle_object_state(&host.id, &mut snapshot, &reset, &mut context)
        .await?;
    let mut txn = outcome
        .take_transaction()
        .expect("reset commits Instance cleanup");
    writes.apply_all(&mut txn).await?;
    txn.commit().await?;

    // The tenant now has a release request. Admin still owns the same address and grant.
    assert!(
        db::instance::find_by_id(&env.pool, instance.id)
            .await?
            .is_none()
    );
    assert!(
        db::vpc_dpu_loopback::find(&env.pool, &dpu, &tenant)
            .await?
            .is_none()
    );
    let queued = db::resource_pool::remote::load(&env.pool, tenant_grant.allocation_id)
        .await?
        .expect("tenant release");
    assert_eq!(queued.state, AllocationState::ReleaseRequested);
    assert_eq!(queued.source, tenant_grant.source);
    assert_eq!(
        db::vpc_dpu_loopback::find(&env.pool, &dpu, &admin).await?,
        Some(admin_ip)
    );
    assert_eq!(
        db::resource_pool::remote::load(&env.pool, admin_grant.allocation_id).await?,
        Some(admin_grant)
    );
    fixture.stop().await
}

/// Reset retains the Instance and its addresses until both DPUs acknowledge
/// Admin, including when release has started or cleanup is disabled. Tenant loopbacks
/// are released only after acknowledgement. Admin loopbacks stay allocated.
#[crate::sqlx_test]
async fn reset_retains_instance_until_every_dpu_acknowledges_admin(pool: sqlx::PgPool) {
    struct Case {
        name: &'static str,
        release_before_reset: bool,
        ignore_cleanup: bool,
    }

    let env = reset_controller_env(pool, DpfCrs::Present { dpu_count: 2 }).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let tenant_vpc: carbide_uuid::vpc::VpcId =
        sqlx::query_scalar("SELECT vpc_id FROM network_segments WHERE id = $1")
            .bind(segment_id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    crate::db_init::create_admin_vpc(&env.api, Some(65_000))
        .await
        .unwrap();
    let admin_vpc = db::network_segment::admin(&env.pool).await.unwrap()[0]
        .config
        .vpc_id
        .unwrap();
    for case in [
        Case {
            name: "active Instance with host cleanup",
            release_before_reset: false,
            ignore_cleanup: false,
        },
        Case {
            name: "terminating Instance with cleanup disabled",
            release_before_reset: true,
            ignore_cleanup: true,
        },
    ] {
        let managed_host = timeout(TEST_TIMEOUT, create_managed_host_with_dpf_multi(&env, 2))
            .await
            .expect("timed out during initial provisioning");
        let host_id: MachineId = managed_host.id.into();
        let instance = managed_host
            .instance_builer(&env)
            .single_interface_network_config(segment_id)
            .build()
            .await;

        // Reset removes the tenant association while the same DPU keeps its Admin address.
        let dpu_id = managed_host.dpu_ids[0];
        let mut txn = env.db_txn().await;
        let mut loopbacks = Vec::new();
        for vpc_id in [tenant_vpc, admin_vpc] {
            let address = db::vpc_dpu_loopback::get_or_allocate_loopback_ip_for_vpc(
                &env.common_pools,
                txn.as_mut(),
                &dpu_id,
                &vpc_id,
                None,
                &env.api.instrumentation,
            )
            .await
            .unwrap();
            loopbacks.push((vpc_id, address));
        }
        txn.commit().await.unwrap();

        let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
        assert!(!snapshot.use_admin_network(), "{}", case.name);
        assert!(
            snapshot.managed_host_network_config_version_synced(),
            "{}",
            case.name
        );
        let tenant_version = snapshot.host_snapshot.network_config.version;
        let allocated_addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
            &env.pool,
            &instance.id,
            &segment_id,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|address| (address.address, address.prefix, address.vpc_id))
        .collect::<Vec<_>>();
        assert!(!allocated_addresses.is_empty(), "{}", case.name);

        if case.release_before_reset {
            env.api
                .release_instance(Request::new(rpc::InstanceReleaseRequest {
                    id: Some(instance.id),
                    issue: None,
                    is_repair_tenant: None,
                    delete_attribution: None,
                }))
                .await
                .unwrap();
        }
        managed_host.mark_machine_for_updates().await;
        let mut request = reset_request(host_id, Mode::Set);
        request.get_mut().allow_reset_with_instance = !case.release_before_reset;
        request.get_mut().ignore_cleanup = case.ignore_cleanup;
        env.api.trigger_managed_host_reset(request).await.unwrap();

        let deleting_instance = ManagedHostState::Reset {
            reset_state: ResetState::DeletingInstance,
        };
        env.run_machine_state_controller_iteration_until_state_matches(
            &managed_host.host().id,
            3,
            deleting_instance.clone(),
        )
        .await;
        env.run_machine_state_controller_iteration().await;

        let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
        assert!(snapshot.use_admin_network(), "{}", case.name);
        let admin_version = snapshot.host_snapshot.network_config.version;
        assert_ne!(admin_version, tenant_version, "{}", case.name);
        assert!(
            !snapshot.managed_host_network_config_version_synced(),
            "{}",
            case.name
        );

        for dpu_id in &managed_host.dpu_ids {
            let response = env
                .api
                .get_managed_host_network_config(Request::new(
                    rpc::forge::ManagedHostNetworkConfigRequest {
                        dpu_machine_id: Some(*dpu_id),
                    },
                ))
                .await
                .unwrap()
                .into_inner();
            assert!(response.use_admin_network, "{}", case.name);
            assert!(response.tenant_interfaces.is_empty(), "{}", case.name);
            assert_eq!(
                response.managed_host_config_version,
                admin_version.to_string(),
                "{}",
                case.name
            );
        }

        // Reload persisted snapshots on each pass. Neither a stale observation
        // nor one DPU's acknowledgement permits releasing the tenant's addresses.
        for acknowledged_dpus in [0, 1] {
            if acknowledged_dpus == 1 {
                network_configured_with_health(&env, &managed_host.dpu_ids[0], None).await;
            }
            env.run_machine_state_controller_iteration().await;
            let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
            assert_eq!(snapshot.managed_state, deleting_instance, "{}", case.name);
            assert_eq!(
                snapshot.instance.as_ref().unwrap().id,
                instance.id,
                "{}",
                case.name
            );
            assert_eq!(
                snapshot.host_snapshot.network_config.version, admin_version,
                "{}",
                case.name
            );
            assert!(
                !snapshot.managed_host_network_config_version_synced(),
                "{}",
                case.name
            );
            let retained_addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
                &env.pool,
                &instance.id,
                &segment_id,
            )
            .await
            .unwrap()
            .into_iter()
            .map(|address| (address.address, address.prefix, address.vpc_id))
            .collect::<Vec<_>>();
            assert_eq!(retained_addresses, allocated_addresses, "{}", case.name);
            // A DPU still on tenant networking must be able to use its loopback.
            for (vpc, address) in &loopbacks {
                let current = db::vpc_dpu_loopback::find(&env.pool, &dpu_id, vpc)
                    .await
                    .unwrap();
                assert_eq!(
                    current.expect(case.name).loopback_ip,
                    *address,
                    "{}",
                    case.name
                );
            }
            assert_eq!(
                instance.rpc_instance().await.status().tenant(),
                rpc::TenantState::Terminating,
                "{}",
                case.name
            );
        }

        network_configured_with_health(&env, &managed_host.dpu_ids[1], None).await;
        let deleting_crs = ManagedHostState::Reset {
            reset_state: ResetState::DeletingCrs,
        };
        let next_state = if case.ignore_cleanup {
            deleting_crs.clone()
        } else {
            ManagedHostState::WaitingForCleanup {
                cleanup_state: CleanupState::HostCleanup {
                    boss_controller_id: None,
                },
                cleanup_context: CleanupContext::Reset,
            }
        };
        env.run_machine_state_controller_iteration_until_state_matches(
            &managed_host.host().id,
            5,
            next_state,
        )
        .await;

        let mut txn = env.db_txn().await;
        assert!(
            db::instance::find_id_by_machine_id(txn.as_mut(), &host_id)
                .await
                .unwrap()
                .is_none(),
            "{}",
            case.name
        );
        assert!(
            db::instance_address::find_all_by_instance_id_and_segment_id(
                txn.as_mut(),
                &instance.id,
                &segment_id,
            )
            .await
            .unwrap()
            .is_empty(),
            "{}",
            case.name
        );

        for (vpc_id, address) in loopbacks {
            let association = db::vpc_dpu_loopback::find(txn.as_mut(), &dpu_id, &vpc_id)
                .await
                .unwrap();
            let allocation = db::resource_pool::find_value(txn.as_mut(), &address.to_string())
                .await
                .unwrap()
                .into_iter()
                .find(|entry| {
                    entry.pool_name == env.common_pools.ethernet.pool_vpc_dpu_loopback_ip.name()
                })
                .unwrap();
            if vpc_id == admin_vpc {
                assert_eq!(association.unwrap().loopback_ip, address);
                assert_eq!(
                    allocation.state.0,
                    model::resource_pool::ResourcePoolEntryState::Allocated {
                        owner: dpu_id.to_string(),
                        owner_type: model::resource_pool::OwnerType::Machine.to_string(),
                    }
                );
            } else {
                assert!(association.is_none());
                assert_eq!(
                    allocation.state.0,
                    model::resource_pool::ResourcePoolEntryState::Free
                );
            }
        }

        if !case.ignore_cleanup {
            // Scout's completion report permits the existing cleanup path to
            // hand the host over to DPF teardown.
            let host = managed_host.host().db_machine(&mut txn).await;
            db::machine::update_reboot_time(&host, &mut txn)
                .await
                .unwrap();
            db::machine::update_cleanup_time(&host, &mut txn)
                .await
                .unwrap();
        }
        txn.commit().await.unwrap();
        if !case.ignore_cleanup {
            env.run_machine_state_controller_iteration_until_state_matches(
                &managed_host.host().id,
                3,
                deleting_crs,
            )
            .await;
        }
    }
}

/// A predicted host in Failed/DpfProvisioning with dpf.used_for_ingestion=true
/// and the HostUpdateInProgress alert can be reset.
#[crate::sqlx_test]
async fn reset_set_accepts_predicted_host_after_dpf_failure(pool: sqlx::PgPool) {
    let env = dpf_test_env(pool).await;
    let managed_host = dpf_ingested_host(&env).await;
    // Preserve the DPF fixture's persisted attachments, replacing only its host identity.
    let predicted_id: PredictedHostMachineId = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0xAC; 32],
        MachineType::PredictedHost,
    )
    .try_into()
    .unwrap();
    let mut txn = env.db_txn().await;
    let renamed = sqlx::query("UPDATE machines SET id = $1 WHERE id = $2")
        .bind(predicted_id)
        .bind(managed_host.id)
        .execute(&mut *txn)
        .await
        .unwrap();
    assert_eq!(renamed.rows_affected(), 1);
    let predicted_host = TestPredictedManagedHost {
        id: predicted_id,
        dpu_ids: managed_host.dpu_ids,
        api: env.api.clone(),
    };
    let predicted_host_id: MachineId = predicted_host.id.into();

    db::machine::update_state(
        &mut txn,
        predicted_id.as_host_machine_id(),
        &ManagedHostState::Failed {
            details: FailureDetails {
                cause: FailureCause::DpfProvisioning {
                    err: "test failure".to_string(),
                },
                failed_at: chrono::Utc::now(),
                source: FailureSource::StateMachineArea(StateMachineArea::MainFlow),
            },
            machine_id: predicted_host_id,
            retry_count: 0,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    let snapshot = predicted_host.snapshot(&mut env.db_reader()).await;
    assert_eq!(
        snapshot.host_snapshot.id.machine_type(),
        MachineType::PredictedHost
    );
    assert!(snapshot.host_snapshot.config.dpf.used_for_ingestion);
    assert!(snapshot.instance.is_none());
    assert!(matches!(
        snapshot.managed_state,
        ManagedHostState::Failed {
            details: FailureDetails {
                cause: FailureCause::DpfProvisioning { .. },
                ..
            },
            ..
        }
    ));

    let error = env
        .api
        .trigger_managed_host_reset(reset_request(predicted_host_id, Mode::Set))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(error.message().contains("HostUpdateInProgress"));

    predicted_host.mark_machine_for_updates().await;

    env.api
        .trigger_managed_host_reset(reset_request(predicted_host_id, Mode::Set))
        .await
        .unwrap();

    let request = predicted_host
        .host()
        .db_machine(&env.pool)
        .await
        .reset_requested
        .expect("the reset request should persist on the host row");
    assert_eq!(request.initiator, UpdateInitiator::AdminCli.as_str_name());
    assert!(request.started_at.is_none(), "a fresh request is unstarted");

    // The same host-only gate protects Clear; withdraw before the controller picks it up.
    env.api
        .trigger_managed_host_reset(reset_request(predicted_host_id, Mode::Clear))
        .await
        .unwrap();
    assert!(
        predicted_host
            .host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .is_none()
    );
    env.api
        .trigger_managed_host_reset(reset_request(predicted_host_id, Mode::Set))
        .await
        .unwrap();

    env.run_machine_state_controller_iteration_without_requeue()
        .await;

    let snapshot = predicted_host.snapshot(&mut env.db_reader()).await;
    assert_eq!(
        snapshot.managed_state,
        ManagedHostState::Reset {
            reset_state: ResetState::DeletingInstance,
        }
    );
    assert!(
        snapshot
            .host_snapshot
            .reset_requested
            .as_ref()
            .unwrap()
            .started_at
            .is_some()
    );
}
