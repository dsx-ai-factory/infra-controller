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

use std::collections::HashMap;
use std::error::Error as _;

use carbide_machine_controller::handler::MachineStateHandlerBuilder;
use carbide_redfish::libredfish::test_support::RedfishSimAction;
use carbide_uuid::machine::{
    DpuMachineId, HostMachineIdSubtypeTrait, MachineId, MachineIdSubtypeTrait,
};
use chrono::Utc;
use common::api_fixtures::{
    create_managed_host_multi_dpu, create_managed_host_with_hardware_info_template,
    create_test_env, reboot_completed,
};
use db::TransactionVending as _;
use libredfish::{EnabledDisabled, SystemPowerControl};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::instance::status::tenant::TenantState;
use model::machine::{
    BiosConfigInfo, BiosConfigState, DpuInitState, FailureCause, FailureDetails, FailureSource,
    InstallDpuOsState, InstanceState, Machine, MachineLastRebootRequestedMode, MachineState,
    ManagedHostState, PowerState, ReprovisionState, SetBootOrderInfo, SetBootOrderState,
    StateMachineArea, UnlockHostState,
};
use model::test_support::HardwareInfoTemplate;
use rpc::forge::MachineArchitecture;
use rpc::forge::dpu_reprovisioning_request::Mode;
use rpc::forge::forge_server::Forge;
use rpc::forge_agent_control_response::Action;
use rpc::model::instance::snapshot::instance_snapshot_derive_status;

use crate::errors::{CarbideError, CarbideErrorWithLocation};
use crate::tests::common;
use crate::tests::common::api_fixtures::dpu::create_dpu_machine_in_waiting_for_network_install;
use crate::tests::common::api_fixtures::instance::{TestInstance, single_interface_network_config};
use crate::tests::common::api_fixtures::rpc_instance::RpcInstance;
use crate::tests::common::api_fixtures::test_machine::TestMachineInterface;
use crate::tests::common::api_fixtures::test_managed_host::TestAnyManagedHost;
use crate::tests::common::api_fixtures::{
    TestEnv, TestMachine, TestManagedHost, create_managed_host, forge_agent_control,
    update_time_params,
};
use crate::tests::common::rpc_builder::InstanceConfigExt;

const DGX_H100_INFO_JSON: &[u8] = br#"{
    "machine_type": "x86_64",
    "dmi_data": {
        "product_name": "DGXH100",
        "sys_vendor": "NVIDIA"
    }
}"#;

fn reprovision_set_host_boot_order_state(
    set_boot_order_state: SetBootOrderState,
) -> ReprovisionState {
    ReprovisionState::SetHostBootOrder {
        set_boot_order_info: SetBootOrderInfo {
            set_boot_order_jid: None,
            set_boot_order_state,
            retry_count: 0,
        },
    }
}

#[derive(Clone, Copy)]
enum ReprovisionHostBootRepairShape {
    SingleDpu,
    AssignedSingleDpu,
    FirstDpuOnly,
    AllDpus,
}

fn reprovision_host_boot_repair_states(
    mh: &TestManagedHost,
    shape: ReprovisionHostBootRepairShape,
) -> Vec<ManagedHostState> {
    let states = [
        ReprovisionState::PrepareHostBootRepair,
        ReprovisionState::UnlockHostForBootRepair {
            unlock_host_state: UnlockHostState::DisableLockdown,
        },
        ReprovisionState::CheckHostBootConfig,
        reprovision_set_host_boot_order_state(SetBootOrderState::SetBootOrder),
        reprovision_set_host_boot_order_state(SetBootOrderState::WaitForSetBootOrderJobScheduled),
        reprovision_set_host_boot_order_state(SetBootOrderState::RebootHost),
        reprovision_set_host_boot_order_state(SetBootOrderState::WaitForSetBootOrderJobCompletion),
        reprovision_set_host_boot_order_state(SetBootOrderState::CheckBootOrder),
        ReprovisionState::LockHostAfterBootRepair,
        ReprovisionState::RebootHostBmc,
    ];

    states
        .into_iter()
        .map(|state| match shape {
            ReprovisionHostBootRepairShape::SingleDpu => mh.new_dpu_reprovision_state(state),
            ReprovisionHostBootRepairShape::AssignedSingleDpu => {
                mh.new_dpu_assigned_reprovision_state(state)
            }
            ReprovisionHostBootRepairShape::FirstDpuOnly => {
                let not_under_reprovision = ReprovisionState::NotUnderReprovision;
                let mut states = vec![&state];
                states.extend((1..mh.dpu_ids.len()).map(|_| &not_under_reprovision));
                mh.new_dpus_reprovision_state(&states)
            }
            ReprovisionHostBootRepairShape::AllDpus => {
                mh.new_dpus_reprovision_state(&vec![&state; mh.dpu_ids.len()])
            }
        })
        .collect()
}

/// Return true when any DPU in a reprovisioning managed-host state matches.
fn has_dpu_reprovision_state(
    state: &ManagedHostState,
    matches_state: impl FnMut(&ReprovisionState) -> bool,
) -> bool {
    match state {
        ManagedHostState::DPUReprovision { dpu_states }
        | ManagedHostState::Assigned {
            instance_state: InstanceState::DPUReprovision { dpu_states },
        } => dpu_states.states.values().any(matches_state),
        _ => false,
    }
}

async fn assert_dpu_reprovision_host_boot_repair<ID>(
    env: &TestEnv,
    machine: &TestMachine<ID>,
    expected_states: Vec<ManagedHostState>,
) -> Box<Machine<ID>>
where
    ID: MachineIdSubtypeTrait,
    db::DatabaseError: From<<ID as TryFrom<MachineId>>::Error>,
{
    env.redfish_sim.set_lockdown(EnabledDisabled::Enabled);
    env.redfish_sim.set_is_bios_setup(true);
    env.redfish_sim.set_is_boot_order_setup(false);

    let redfish_timepoint = env.redfish_sim.timepoint();

    // Drive the shared repair path; each expected state should be externally restartable.
    for expected_state in expected_states {
        let current_machine = machine.next_iteration_machine(env).await;
        assert_eq!(current_machine.current_state(), &expected_state);

        // Keep restart available so wedged BIOS/job/boot-order repair can be operator-restarted.
        assert!(
            current_machine.reprovision_requested.is_some(),
            "expected DPU reprovision request to remain present during host boot repair"
        );

        // Disable lockdown so Redfish reflects writable host BIOS/boot state.
        if has_dpu_reprovision_state(&expected_state, |state| {
            matches!(state, ReprovisionState::CheckHostBootConfig)
        }) {
            assert!(
                env.redfish_sim
                    .lockdown_states()
                    .contains(&EnabledDisabled::Disabled),
                "expected DPU reprovision host boot repair to disable lockdown before boot config checks"
            );
        }

        // Re-enable lockdown so DPU reprovision preserves the host profile's security posture.
        if has_dpu_reprovision_state(&expected_state, |state| {
            matches!(state, ReprovisionState::RebootHostBmc)
        }) {
            let lockdown_states = env.redfish_sim.lockdown_states();
            assert!(
                !lockdown_states.is_empty()
                    && lockdown_states
                        .iter()
                        .all(|state| *state == EnabledDisabled::Enabled),
                "expected DPU reprovision host boot repair to re-enable lockdown before rebooting the host BMC"
            );
        }
    }

    let actions = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    let (set_boot_order_pos, set_boot_order_mac) = actions
        .iter()
        .enumerate()
        .find_map(|(position, action)| match action {
            RedfishSimAction::SetBootOrderDpuFirst { boot_interface_mac } => {
                Some((position, boot_interface_mac))
            }
            _ => None,
        })
        .expect("expected DPU reprovision boot repair to set DPU-first boot order");
    let boot_order_checks = actions
        .iter()
        .enumerate()
        .filter_map(|(position, action)| match action {
            RedfishSimAction::IsBootOrderSetup { boot_interface_mac } => {
                Some((position, boot_interface_mac))
            }
            _ => None,
        })
        .collect::<Vec<_>>();

    assert!(
        actions
            .iter()
            .all(|action| !matches!(action, RedfishSimAction::MachineSetup { .. })),
        "expected order-only DPU reprovision boot repair to preserve the configured HTTP boot device; got: {actions:?}"
    );
    assert!(
        boot_order_checks
            .iter()
            .filter(|(position, _)| *position < set_boot_order_pos)
            .count()
            >= 2,
        "expected both CheckHostBootConfig and SetBootOrder to inspect the order before writing it; got: {actions:?}"
    );
    assert!(
        boot_order_checks
            .iter()
            .any(|(position, _)| *position > set_boot_order_pos),
        "expected boot-order verification after the write; got: {actions:?}"
    );
    assert!(
        boot_order_checks
            .iter()
            .all(|(_, boot_interface_mac)| *boot_interface_mac == set_boot_order_mac),
        "expected every order check and write to target the same interface; got: {actions:?}"
    );

    let rebooting_machine = machine.next_iteration_machine(env).await;
    assert!(
        has_dpu_reprovision_state(rebooting_machine.current_state(), |state| {
            matches!(state, ReprovisionState::RebootHost)
        }),
        "expected DPU reprovision host boot repair to transition to RebootHost; got: {:?}",
        rebooting_machine.current_state()
    );
    assert!(
        rebooting_machine.reprovision_requested.is_some(),
        "expected DPU reprovision request to remain present until the final host reboot is handled"
    );

    // Clearing the request before RebootHost would make wedged repair work non-restartable.
    let final_reboot_timepoint = env.redfish_sim.timepoint();
    let terminal_machine = machine.next_iteration_machine(env).await;
    assert!(
        terminal_machine.reprovision_requested.is_none(),
        "expected DPU reprovision request to be cleared after final host reboot"
    );
    assert_eq!(
        env.redfish_sim
            .actions_since(&final_reboot_timepoint)
            .all_hosts(),
        vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)]
    );

    terminal_machine
}

async fn prepare_dpu_reprovision_host_boot_check(
    env: &TestEnv,
    mh: &TestManagedHost,
) -> TestMachine<DpuMachineId> {
    let dpu_machine = mh.dpu();
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_state(
        &mut txn,
        &mh.id,
        &mh.new_dpu_reprovision_state(ReprovisionState::CheckHostBootConfig),
    )
    .await
    .unwrap();
    db::machine::trigger_dpu_reprovisioning_request(&dpu_machine.id, &mut txn, "AdminCli", true)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    dpu_machine
}

/// Rejects an eligible Set while another transaction holds the host, preserving its DPU request
/// and releasing DPU locks so force deletion can continue in host-before-DPU order. Set and Clear
/// remain available after that transaction releases the host.
#[crate::sqlx_test]
async fn test_dpu_for_set_clear_reprovisioning(pool: sqlx::PgPool) {
    // Create one managed host and attached DPU for reprovisioning admission and Set/Clear recovery.
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none(),);

    // Add the update alert required for a valid reprovisioning request.
    mh.mark_machine_for_updates().await;

    // Bound the entire contention sequence so a blocking admission regression cannot hang the test.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        // Hold the host before its DPU, matching the machine-row order used by force deletion.
        let mut host_writer = env.db_txn().await;
        db::machine::lock_by_id_for_update(host_writer.as_mut(), &mh.id.into())
            .await
            .expect("hold the host during reprovisioning admission");

        // Submit an otherwise eligible Set so refusal must come from the busy host after DPU locking.
        let rejected = env
            .api
            .trigger_dpu_reprovisioning(tonic::Request::new(rpc::forge::DpuReprovisioningRequest {
                machine_id: Some(mh.id.into()),
                mode: Mode::Set as i32,
                initiator: rpc::forge::UpdateInitiator::AdminCli as i32,
                update_firmware: true,
                ..Default::default()
            }))
            .await
            .expect_err("a busy host must reject DPU reprovisioning admission");
        assert_eq!(rejected.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            rejected.message(),
            format!(
                "host {} is unavailable for DPU reprovisioning admission; retry the request",
                mh.id,
            ),
        );

        // Acquire the DPU before releasing the host to prove rejected admission relinquishes its locks.
        db::machine::lock_by_id_for_update(host_writer.as_mut(), &mh.dpu_ids[0].into())
            .await
            .expect("the host transaction can acquire its DPU after rejected admission");
        // Reload the request so refusal cannot hide a committed reprovisioning request.
        let retained_request = mh
            .dpu()
            .db_machine(&mut host_writer)
            .await
            .reprovision_requested;
        assert_eq!(retained_request, dpu.reprovision_requested);
        host_writer
            .rollback()
            .await
            .expect("release the host and DPU");
    })
    .await
    .expect("busy host refusal and the host transaction's DPU acquisition must finish promptly");

    // Retry Set after releasing the host so contention cannot leave admission permanently blocked.
    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, true).await;

    // Reload the queued request before checking the successful Set and its public listing.
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert_eq!(&dpu.reprovision_requested.unwrap().initiator, "AdminCli");

    let res = env
        .api
        .list_dpu_waiting_for_reprovisioning(tonic::Request::new(
            ::rpc::forge::DpuReprovisioningListRequest {},
        ))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(res.dpus.len(), 1);
    assert_eq!(res.dpus[0].id.unwrap().to_string(), mh.dpu().id.to_string());

    // Clear through the public RPC and reload to prove the accepted request can still be cancelled.
    mh.dpu().trigger_dpu_reprovisioning(Mode::Clear, true).await;

    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none());
}

/// Finishes terminal DPU reprovisioning without holding a DPU while waiting for a host writer,
/// preventing release deadlocks after an accepted reboot. A newer host controller-state version
/// or Restart request preserves the DPU request and discards the queued reboot timestamp.
/// A later persistence failure rolls back the clear; a preserved Restart is consumed next pass.
#[crate::sqlx_test]
async fn test_dpu_reprovision_terminal_reboot_locks_host_before_dpu(pool: sqlx::PgPool) {
    #[derive(Clone, Copy)]
    enum CompetingWrite {
        Unchanged,
        State,
        Restart,
        RebootRecordFailure,
    }

    enum Completion {
        Committed,
        Invalidated,
        WriteFailed,
    }

    struct Case {
        scenario: &'static str,
        competing_write: CompetingWrite,
        blocked_query: &'static str,
        completion: Completion,
    }

    // Reuse one host across contention, Restart, and a late persistence failure.
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let dpu = host.dpu();
    // Public Restart requires HostUpdateInProgress; keep that admission condition in every case.
    host.mark_machine_for_updates().await;

    for Case {
        scenario,
        competing_write,
        blocked_query,
        completion,
    } in [
        // A host writer must still acquire the DPU while the reboot waits for its host lock.
        Case {
            scenario: "current state commits after contention",
            competing_write: CompetingWrite::Unchanged,
            blocked_query: "machines",
            completion: Completion::Committed,
        },
        // A state writer holds history first, so the reboot must reject its snapshot after that writer commits.
        Case {
            scenario: "newer state rejects stale reboot writes",
            competing_write: CompetingWrite::State,
            blocked_query: "pg_advisory_xact_lock",
            completion: Completion::Invalidated,
        },
        // Restart advances only its timestamp here, leaving the original request time and host version intact.
        Case {
            scenario: "newer Restart survives old reboot completion",
            competing_write: CompetingWrite::Restart,
            blocked_query: "pg_advisory_xact_lock",
            completion: Completion::Invalidated,
        },
        // A later queued-write failure must roll back a successful request clear.
        Case {
            scenario: "reboot record failure rolls back completion",
            competing_write: CompetingWrite::RebootRecordFailure,
            blocked_query: "machines",
            completion: Completion::WriteFailed,
        },
    ] {
        // Seed the request's Restart timestamp before entering RebootHost so it predates that state version.
        let rebooting = host.new_dpu_reprovision_state(ReprovisionState::RebootHost);
        let mut setup = env
            .pool
            .txn_begin()
            .await
            .expect("begin terminal reboot setup");
        db::machine::trigger_dpu_reprovisioning_request(&dpu.id, &mut setup, "AdminCli", false)
            .await
            .expect("request DPU reprovisioning");
        db::machine::update_dpu_reprovision_start_time(&dpu.id, &mut setup)
            .await
            .expect("mark reprovisioning started");
        db::machine::update_state(&mut setup, &host.id, &rebooting)
            .await
            .expect("enter terminal host reboot");

        // Remove earlier reboot tracking so only this terminal reboot can publish a new timestamp.
        sqlx::query("UPDATE machines SET last_reboot_requested=NULL WHERE id=$1 OR id=$2")
            .bind(host.id)
            .bind(dpu.id)
            .execute(setup.as_mut())
            .await
            .expect("clear prior reboot requests");
        let reboot_snapshot = host.host().db_machine(&mut setup).await;
        let pending_request = dpu
            .db_machine(&mut setup)
            .await
            .reprovision_requested
            .clone();
        if let CompetingWrite::RebootRecordFailure = competing_write {
            // The trigger only fails after it sees this transaction's successful request clear.
            // Only validated MachineIds are interpolated into this test-only DDL.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                r#"
                CREATE FUNCTION fail_terminal_reboot_record() RETURNS trigger
                LANGUAGE plpgsql AS $$
                BEGIN
                    IF EXISTS (SELECT 1 FROM machines
                               WHERE id = '{}' AND reprovisioning_requested IS NULL) THEN
                        RAISE EXCEPTION 'terminal reboot record failed after clearing request';
                    END IF;
                    RAISE EXCEPTION 'terminal completion has not cleared the request';
                END;
                $$;
                CREATE TRIGGER fail_terminal_reboot_record
                BEFORE UPDATE OF last_reboot_requested ON machines
                FOR EACH ROW WHEN (NEW.id = '{}' AND NEW.last_reboot_requested IS NOT NULL)
                EXECUTE FUNCTION fail_terminal_reboot_record();
                "#,
                dpu.id, host.id,
            )))
            .execute(setup.as_mut())
            .await
            .expect("install host-scoped reboot-record failure");
        }
        setup.commit().await.expect("commit terminal reboot setup");

        // Leave the competing writes uncommitted so the controller still reads the preceding version.
        let mut competing = env
            .pool
            .txn_begin()
            .await
            .expect("begin competing host writer");
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(competing.as_mut())
            .await
            .expect("read competing writer PID");
        let expected_version = match competing_write {
            CompetingWrite::State => {
                // A real state writer acquires history before the host and advances both machines.
                let version = reboot_snapshot.state.version.increment();
                assert_eq!(
                    db::machine::try_update_controller_state(
                        competing.as_mut(),
                        &host.id,
                        reboot_snapshot.state.version,
                        version,
                        &rebooting,
                    )
                    .await
                    .expect("stage competing controller state"),
                    db::ConditionalWrite::Applied(()),
                );
                version
            }
            CompetingWrite::Restart => {
                // Hold only host history so the public Restart can acquire the host and DPUs.
                db::machine::lock_machine_state_history(competing.as_mut(), &host.id.into())
                    .await
                    .expect("block completion before it locks the host");
                reboot_snapshot.state.version
            }
            CompetingWrite::Unchanged | CompetingWrite::RebootRecordFailure => {
                // Release already holds the host when it requests the attached DPU rows.
                db::machine::lock_by_id_for_update(competing.as_mut(), &host.id.into())
                    .await
                    .expect("lock the competing writer's host");
                reboot_snapshot.state.version
            }
        };
        let reboot_timepoint = env.redfish_sim.timepoint();
        let complete_competing_writer = async {
            common::postgres::wait_for_blocked_query(&env.pool, blocker_pid, blocked_query).await;

            // Confirm Redfish accepted the reboot before the competing writer finishes its DPU access.
            assert_eq!(
                env.redfish_sim.actions_since(&reboot_timepoint).all_hosts(),
                vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)],
                "{scenario}",
            );
            let expected_request = match competing_write {
                CompetingWrite::Restart => {
                    host.host()
                        .trigger_dpu_reprovisioning(Mode::Restart, false)
                        .await;
                    assert_eq!(
                        host.host().db_machine(&env.pool).await.state.version,
                        reboot_snapshot.state.version,
                        "Restart must not change any part of the host version",
                    );
                    let restarted = dpu.db_machine(&env.pool).await.reprovision_requested;
                    let mut expected = pending_request.clone().expect("seeded request exists");
                    let restart_time = restarted
                        .as_ref()
                        .expect("Restart retains the request")
                        .restart_reprovision_requested_at;
                    assert_ne!(expected.restart_reprovision_requested_at, restart_time);
                    assert!(restart_time > reboot_snapshot.state.version.timestamp());
                    expected.restart_reprovision_requested_at = restart_time;
                    assert_eq!(restarted, Some(expected), "only the restart time changes");
                    restarted
                }
                CompetingWrite::Unchanged
                | CompetingWrite::State
                | CompetingWrite::RebootRecordFailure => {
                    sqlx::query("SELECT id FROM machines WHERE id=$1 FOR UPDATE NOWAIT")
                        .bind(dpu.id)
                        .execute(competing.as_mut())
                        .await
                        .expect("competing writer can lock the DPU while the reboot waits");
                    pending_request.clone()
                }
            };

            competing
                .commit()
                .await
                .expect("commit competing host writer");
            expected_request
        };

        // Run the real controller through reboot, request clearing, queued writes, and state persistence.
        let (_, expected_request) =
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                tokio::join!(
                    env.run_machine_state_controller_iteration_no_requeue(),
                    complete_competing_writer,
                )
            })
            .await
            .expect("terminal reboot finishes after the competing host writer commits");

        // Reload both rows so returned handler values cannot hide rolled-back or missing writes.
        let mut observation = env
            .pool
            .txn_begin()
            .await
            .expect("begin persisted reboot observation");
        let persisted_host = host.host().db_machine(&mut observation).await;
        let persisted_dpu = dpu.db_machine(&mut observation).await;
        observation
            .commit()
            .await
            .expect("finish persisted reboot observation");
        assert_eq!(
            persisted_dpu.current_state(),
            persisted_host.current_state(),
            "{scenario}: host and DPU states commit together",
        );
        assert_eq!(
            persisted_dpu.state.version, persisted_host.state.version,
            "{scenario}: host and DPU versions commit together",
        );
        match completion {
            Completion::Invalidated | Completion::WriteFailed => {
                // Rejected completion preserves the current state and request, with no queued reboot record.
                assert_eq!(persisted_host.state.version, expected_version, "{scenario}");
                assert_eq!(persisted_host.current_state(), &rebooting, "{scenario}");
                assert_eq!(
                    persisted_dpu.reprovision_requested, expected_request,
                    "{scenario}"
                );
                assert!(
                    persisted_host.status.last_reboot_requested.is_none(),
                    "{scenario}"
                );
                match completion {
                    Completion::Invalidated => assert_eq!(
                        persisted_host.controller_state_outcome,
                        reboot_snapshot.controller_state_outcome,
                        "{scenario}: invalidation must not record a handler error",
                    ),
                    Completion::WriteFailed => {
                        assert!(
                            matches!(&persisted_host.controller_state_outcome,
                            Some(PersistentStateHandlerOutcome::Error { err, .. })
                                if err.contains("terminal reboot record failed after clearing request")),
                            "{scenario}: the injected failure must occur after the clear: {:?}",
                            persisted_host.controller_state_outcome,
                        );
                        sqlx::raw_sql(
                            "DROP TRIGGER fail_terminal_reboot_record ON machines;
                         DROP FUNCTION fail_terminal_reboot_record();",
                        )
                        .execute(&env.pool)
                        .await
                        .expect("remove injected reboot-record failure");
                    }
                    Completion::Committed => unreachable!(),
                }
            }
            Completion::Committed => {
                // The accepted reboot must publish its timestamp and clear the request with the terminal transition.
                assert_eq!(
                    persisted_host.state.version.version_nr(),
                    expected_version.version_nr() + 1,
                    "{scenario}",
                );
                assert_eq!(
                    persisted_host.current_state(),
                    &ManagedHostState::HostInit {
                        machine_state: MachineState::Discovered {
                            skip_reboot_wait: false
                        },
                    },
                    "{scenario}",
                );
                assert!(persisted_dpu.reprovision_requested.is_none(), "{scenario}");
                assert_eq!(
                    persisted_host
                        .status
                        .last_reboot_requested
                        .expect("persist queued reboot timestamp")
                        .mode,
                    MachineLastRebootRequestedMode::Reboot,
                    "{scenario}",
                );
            }
        }
        // Finishing or invalidating the contended iteration must not issue another reboot.
        assert_eq!(
            env.redfish_sim.actions_since(&reboot_timepoint).all_hosts(),
            vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)],
            "a contended iteration must issue one reboot: {scenario}",
        );
        if let CompetingWrite::Restart = competing_write {
            // A fresh pass must act on the preserved Restart instead of repeating terminal completion.
            env.run_machine_state_controller_iteration_no_requeue()
                .await;
            let restarted_host = host.host().db_machine(&env.pool).await;
            let restarted_dpu = dpu.db_machine(&env.pool).await;
            assert_eq!(
                restarted_host.current_state(),
                &host.new_dpu_reprovision_state(ReprovisionState::InstallDpuOs {
                    substate: InstallDpuOsState::InstallingBFB,
                }),
            );
            assert_eq!(
                restarted_dpu.current_state(),
                restarted_host.current_state()
            );
            assert_eq!(restarted_dpu.state.version, restarted_host.state.version);
            let restarted_request = restarted_dpu
                .reprovision_requested
                .expect("the next pass retains the Restart request");
            let mut expected = expected_request.expect("Restart was committed by the RPC");
            assert!(restarted_request.started_at > expected.started_at);
            expected.started_at = restarted_request.started_at;
            assert_eq!(restarted_request, expected);
            // Starting DPU reprovisioning reboots the DPU, but must not repeat the host reboot.
            assert_eq!(
                env.redfish_sim.actions_since(&reboot_timepoint).for_host(
                    &persisted_host
                        .status
                        .bmc_info
                        .ip
                        .expect("host has a BMC IP")
                        .to_string(),
                ),
                vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)],
                "the preserved Restart must not repeat the terminal host reboot",
            );
        }
    }
}

#[crate::sqlx_test]
async fn test_dpu_reprovision_host_boot_repair_runs_machine_setup_when_bios_not_setup(
    pool: sqlx::PgPool,
) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu_machine = prepare_dpu_reprovision_host_boot_check(&env, &mh).await;

    env.redfish_sim.set_is_boot_order_setup(true);
    env.redfish_sim.set_is_bios_setup(false);

    let redfish_timepoint = env.redfish_sim.timepoint();

    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::ConfigureHostBoot { retry_count: 0 })
    );

    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForHostBiosJob {
            bios_config_info: BiosConfigInfo {
                bios_job_id: None,
                bios_config_state: BiosConfigState::RebootHost,
                retry_count: 0,
            },
        })
    );

    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::PollingHostBiosSetup { retry_count: 0 })
    );

    let actions = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::MachineSetup { .. })),
        "expected DPU reprovision host boot repair to run machine_setup when BIOS setup is false; got: {actions:?}"
    );
}

#[crate::sqlx_test]
async fn test_dpu_reprovision_viking_repairs_bios_before_boot_order_skip(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(DGX_H100_INFO_JSON),
    )
    .await;
    let dpu_machine = prepare_dpu_reprovision_host_boot_check(&env, &mh).await;

    env.redfish_sim.set_is_boot_order_setup(false);
    env.redfish_sim.set_is_bios_setup(false);

    let redfish_timepoint = env.redfish_sim.timepoint();

    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::ConfigureHostBoot { retry_count: 0 })
    );

    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForHostBiosJob {
            bios_config_info: BiosConfigInfo {
                bios_job_id: None,
                bios_config_state: BiosConfigState::RebootHost,
                retry_count: 0,
            },
        })
    );

    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::PollingHostBiosSetup { retry_count: 0 })
    );

    env.redfish_sim.set_is_bios_setup(true);
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::LockHostAfterBootRepair)
    );

    let actions = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, RedfishSimAction::MachineSetup { .. })),
        "expected DPU reprovision host boot repair to run machine_setup when Viking BIOS setup is false; got: {actions:?}"
    );
    assert!(
        actions.iter().all(|action| !matches!(
            action,
            RedfishSimAction::SetBootOrderDpuFirst { .. }
                | RedfishSimAction::IsBootOrderSetup { .. }
        )),
        "expected Viking DPU reprovision host boot repair to skip boot-order remediation after BIOS repair; got: {actions:?}"
    );
}

#[crate::sqlx_test]
async fn test_dpu_reprovision_viking_skips_boot_order_when_bios_setup(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(DGX_H100_INFO_JSON),
    )
    .await;
    let dpu_machine = prepare_dpu_reprovision_host_boot_check(&env, &mh).await;

    env.redfish_sim.set_is_boot_order_setup(false);
    env.redfish_sim.set_is_bios_setup(true);

    let redfish_timepoint = env.redfish_sim.timepoint();

    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::LockHostAfterBootRepair)
    );

    let actions = env
        .redfish_sim
        .actions_since(&redfish_timepoint)
        .all_hosts();
    assert!(
        actions.iter().all(|action| !matches!(
            action,
            RedfishSimAction::MachineSetup { .. }
                | RedfishSimAction::SetBootOrderDpuFirst { .. }
                | RedfishSimAction::IsBootOrderSetup { .. }
        )),
        "expected Viking DPU reprovision host boot repair to skip BIOS and boot-order remediation when BIOS setup is true; got: {actions:?}"
    );
}

#[crate::sqlx_test]
async fn test_dpu_reprovision_viking_finishes_parked_boot_order_recovery(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(DGX_H100_INFO_JSON),
    )
    .await;
    let dpu_machine = prepare_dpu_reprovision_host_boot_check(&env, &mh).await;

    // A controller upgrade can find a Viking in a persisted recovery substate
    // created before boot-order remediation was disabled for this platform.
    // Finish restoring host power before taking the safe terminal shortcut.
    let parked_recovery = mh.new_dpu_reprovision_state(reprovision_set_host_boot_order_state(
        SetBootOrderState::HandleJobFailure {
            failure: "persisted failed boot-order job".to_string(),
            power_state: PowerState::Off,
        },
    ));
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_state(&mut txn, &mh.id, &parked_recovery)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let redfish_timepoint = env.redfish_sim.timepoint();
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(dpu.current_state(), &parked_recovery);
    assert_eq!(
        env.redfish_sim
            .actions_since(&redfish_timepoint)
            .all_hosts(),
        vec![RedfishSimAction::Power(SystemPowerControl::ForceOff)],
        "Viking policy must not abandon an in-flight power recovery"
    );

    let recovering_power_on = mh.new_dpu_reprovision_state(reprovision_set_host_boot_order_state(
        SetBootOrderState::HandleJobFailure {
            failure: "persisted failed boot-order job".to_string(),
            power_state: PowerState::On,
        },
    ));
    let redfish_timepoint = env.redfish_sim.timepoint();
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(dpu.current_state(), &recovering_power_on);
    assert_eq!(
        env.redfish_sim
            .actions_since(&redfish_timepoint)
            .all_hosts(),
        vec![RedfishSimAction::BmcReset(None)],
        "parked recovery should reset the BMC after the host powers off"
    );

    // ForceOff records last_reboot_requested; backdate it so power_down_wait
    // elapses in-process before the controller restores host power.
    {
        let host = mh.host().db_machine(&env.pool).await;
        update_time_params(&env.pool, &host, 1, None).await;
    }

    let redfish_timepoint = env.redfish_sim.timepoint();
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(dpu.current_state(), &recovering_power_on);
    assert_eq!(
        env.redfish_sim
            .actions_since(&redfish_timepoint)
            .all_hosts(),
        vec![RedfishSimAction::Power(SystemPowerControl::On)],
        "parked recovery should restore host power after the BMC reset"
    );

    let safe_terminal = mh.new_dpu_reprovision_state(reprovision_set_host_boot_order_state(
        SetBootOrderState::CheckBootOrder,
    ));
    let redfish_timepoint = env.redfish_sim.timepoint();
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(dpu.current_state(), &safe_terminal);
    assert!(
        env.redfish_sim
            .actions_since(&redfish_timepoint)
            .all_hosts()
            .is_empty(),
        "completed recovery should naturally reach CheckBootOrder"
    );

    // CheckBootOrder has no unfinished operation behind it, but its preceding
    // reboot may have reverted the HTTP boot device. Repair that BIOS drift
    // without touching the unsupported Viking boot-order APIs, and spend one
    // attempt from the shared convergence budget.
    env.redfish_sim.set_is_bios_setup(false);

    let redfish_timepoint = env.redfish_sim.timepoint();
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::ConfigureHostBoot { retry_count: 1 })
    );
    assert!(
        env.redfish_sim
            .actions_since(&redfish_timepoint)
            .all_hosts()
            .is_empty(),
        "Viking BIOS recovery must not read or write boot order"
    );

    // Once BIOS is intact, the same safe terminal skips boot-order
    // verification and completes the repair.
    env.redfish_sim.set_is_bios_setup(true);
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_state(&mut txn, &mh.id, &safe_terminal)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let redfish_timepoint = env.redfish_sim.timepoint();
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::LockHostAfterBootRepair)
    );
    assert!(
        env.redfish_sim
            .actions_since(&redfish_timepoint)
            .all_hosts()
            .is_empty(),
        "safe Viking completion should not touch Redfish boot order"
    );
}

#[crate::sqlx_test]
async fn test_dpu_for_reprovisioning_fail_if_maintenance_not_set(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none(),);

    assert!(
        env.api
            .trigger_dpu_reprovisioning(tonic::Request::new(
                ::rpc::forge::DpuReprovisioningRequest {
                    dpu_id: None,
                    machine_id: Some(mh.dpu().id.into()),
                    mode: rpc::forge::dpu_reprovisioning_request::Mode::Set as i32,
                    initiator: ::rpc::forge::UpdateInitiator::AdminCli as i32,
                    update_firmware: true
                },
            ))
            .await
            .is_err()
    );
}

#[crate::sqlx_test]
async fn test_dpu_for_reprovisioning_fail_if_state_is_not_ready(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let (_, dpu_machine_id) = create_managed_host(&env).await.into();

    assert!(
        env.api
            .trigger_dpu_reprovisioning(tonic::Request::new(
                ::rpc::forge::DpuReprovisioningRequest {
                    dpu_id: None,
                    machine_id: Some(dpu_machine_id.into()),
                    mode: rpc::forge::dpu_reprovisioning_request::Mode::Set as i32,
                    initiator: ::rpc::forge::UpdateInitiator::AdminCli as i32,
                    update_firmware: true
                },
            ))
            .await
            .is_err()
    );
}

#[crate::sqlx_test]
async fn test_dpu_agent_control_requires_requested_machine(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let dpu_id: DpuMachineId = "fm100dskla0ihp0pn4tv7v1js2k2mo37sl0jjr8141okqg8pjpdpfihaa80"
        .parse()
        .unwrap();

    let error = env
        .api
        .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
            machine_id: Some(dpu_id.into()),
            nic_firmware_site_cache_supported: false,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
    assert_eq!(error.message(), format!("machine not found: {dpu_id}"));
}

#[crate::sqlx_test]
async fn test_dpu_agent_control_preserves_database_error_details(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let dpu_id: DpuMachineId = "fm100dskla0ihp0pn4tv7v1js2k2mo37sl0jjr8141okqg8pjpdpfihaa80"
        .parse()
        .unwrap();

    // Fail transaction acquisition before the DPU lookup; retain operator metadata.
    env.pool.close().await;
    let error = env
        .api
        .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
            machine_id: Some(dpu_id.into()),
            nic_firmware_site_cache_supported: false,
        }))
        .await
        .unwrap_err();

    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(
        error.metadata().get("nico-error-code").unwrap(),
        "NICO-API-500"
    );
}

#[crate::sqlx_test]
async fn test_dpu_agent_control_preserves_lookup_error(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let dpu_id: DpuMachineId = "fm100dskla0ihp0pn4tv7v1js2k2mo37sl0jjr8141okqg8pjpdpfihaa80"
        .parse()
        .unwrap();

    // Keep transaction acquisition working while find_dpu_id cannot read machines.id.
    sqlx::query("ALTER TABLE machines RENAME COLUMN id TO unavailable_id")
        .execute(&env.pool)
        .await
        .expect("rename the machine ID column");

    let response = env
        .api
        .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
            machine_id: Some(dpu_id.into()),
            nic_firmware_site_cache_supported: false,
        }))
        .await;

    // Restore the schema before asserting so a failed test leaves the database inspectable.
    sqlx::query("ALTER TABLE machines RENAME COLUMN unavailable_id TO id")
        .execute(&env.pool)
        .await
        .expect("restore the machine ID column");

    let error = response.expect_err("the DPU lookup must fail");
    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(error.message(), "internal database error");
    assert_eq!(
        error.metadata().get("nico-error-code").unwrap(),
        "NICO-API-500"
    );
    assert_eq!(
        error.metadata().get("nico-error-text").unwrap(),
        "internal database error"
    );

    let source = error
        .source()
        .expect("status retains its error source")
        .downcast_ref::<CarbideErrorWithLocation>()
        .expect("status retains the CarbideError");
    let CarbideError::DBError(database_error) = &source.error else {
        panic!("expected the DPU lookup's database error: {source:?}");
    };
    assert!(
        database_error
            .to_string()
            .contains("query=SELECT id FROM machines WHERE id = $1."),
        "{database_error}"
    );
    assert_eq!(
        database_error
            .source
            .as_database_error()
            .expect("retain the Postgres error")
            .code()
            .as_deref(),
        Some("42703")
    );
}

#[crate::sqlx_test]
async fn test_dpu_agent_control_preserves_host_state_decode_error(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;

    // DPU requests decode the attached host's `controller_state`.
    sqlx::query("UPDATE machines SET controller_state = '{}'::jsonb WHERE id = $1")
        .bind(mh.id)
        .execute(&env.pool)
        .await
        .unwrap();
    let error = env
        .api
        .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
            machine_id: Some(mh.dpu_ids[0].into()),
            nic_firmware_site_cache_supported: false,
        }))
        .await
        .unwrap_err();

    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(error.message(), "internal database error");
    assert_eq!(
        error.metadata().get("nico-error-code").unwrap(),
        "NICO-API-500"
    );
    assert_eq!(
        error.metadata().get("nico-error-text").unwrap(),
        error.message()
    );
    let source = error
        .source()
        .unwrap()
        .downcast_ref::<CarbideErrorWithLocation>()
        .expect("status should retain the API error and conversion location");
    assert!(source.location.contains("handlers/machine_scout.rs:"));
    let CarbideError::DBError(annotated) = &source.error else {
        panic!("expected host state query error, got {:?}", source.error);
    };
    assert!(
        annotated
            .to_string()
            .contains("SELECT m.id, m.controller_state")
    );
    assert!(matches!(
        &annotated.source,
        sqlx::Error::ColumnDecode { index, .. } if index == "1"
    ));
}

#[crate::sqlx_test]
async fn test_host_agent_control_preserves_scout_contact_write_error(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    // Clear the fixture's contact time so the row satisfies the new constraint.
    sqlx::query("UPDATE machines SET last_scout_contact_time = NULL WHERE id = $1")
        .bind(mh.id)
        .execute(&env.pool)
        .await
        .unwrap();

    // The constraint rejects only this host's scout contact write.
    // DDL substitutes a typed machine ID, not caller-supplied SQL.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE machines ADD CONSTRAINT test_reject_scout_contact \
         CHECK (id <> '{}' OR last_scout_contact_time IS NULL)",
        mh.id,
    )))
    .execute(&env.pool)
    .await
    .unwrap();
    let error = env
        .api
        .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
            machine_id: Some(mh.id.into()),
            nic_firmware_site_cache_supported: false,
        }))
        .await
        .unwrap_err();

    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(error.message(), "internal database error");
    assert_eq!(
        error.metadata().get("nico-error-code").unwrap(),
        "NICO-API-500"
    );
    assert_eq!(
        error.metadata().get("nico-error-text").unwrap(),
        error.message()
    );
    let source = error
        .source()
        .unwrap()
        .downcast_ref::<CarbideErrorWithLocation>()
        .expect("status should retain the API error and conversion location");
    assert!(source.location.contains("handlers/machine_scout.rs:"));
    let CarbideError::DBError(annotated) = &source.error else {
        panic!("expected scout contact query error, got {:?}", source.error);
    };
    assert!(
        annotated
            .to_string()
            .contains("UPDATE machines SET last_scout_contact_time=NOW()")
    );
    let database_error = annotated.source.as_database_error().unwrap();
    assert_eq!(database_error.code().as_deref(), Some("23514"));
    assert_eq!(
        database_error.constraint(),
        Some("test_reject_scout_contact")
    );
}

#[crate::sqlx_test]
async fn test_dpu_agent_control_uses_host_state_and_requires_attachment(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let dpu_id = mh.dpu_ids[0];
    let mut txn = env.pool.txn_begin().await.unwrap();
    let host = mh.host().db_machine(&mut txn).await;
    let dpu = mh.dpu().db_machine(&mut txn).await;

    db::machine::advance(
        &host,
        &mut txn,
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall),
        None,
    )
    .await
    .unwrap();
    db::machine::advance(&dpu, &mut txn, &ManagedHostState::Ready, None)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    // The DPU's own `Ready` state maps to `Noop`; its host's state maps to `Discovery`.
    let response = env
        .api
        .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
            machine_id: Some(dpu_id.into()),
            nic_firmware_site_cache_supported: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(response.action, Some(Action::Discovery(_))));

    let mut txn = env.pool.txn_begin().await.unwrap();
    sqlx::query("UPDATE machines SET controller_state = '{}'::jsonb WHERE id = $1")
        .bind(dpu_id)
        .execute(txn.as_mut())
        .await
        .unwrap();
    db::machine::find_one(txn.as_mut(), &dpu_id, Default::default())
        .await
        .expect_err("a full DPU snapshot must reject malformed controller state");
    txn.commit().await.unwrap();

    // Agent control needs the host's state, even if the DPU's own state cannot decode.
    let response = env
        .api
        .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
            machine_id: Some(dpu_id.into()),
            nic_firmware_site_cache_supported: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(matches!(response.action, Some(Action::Discovery(_))));

    let mut txn = env.pool.txn_begin().await.unwrap();
    sqlx::query(
        "UPDATE machine_interfaces SET attached_dpu_machine_id = NULL
         WHERE attached_dpu_machine_id = $1 AND machine_id != $1",
    )
    .bind(dpu_id)
    .execute(txn.as_mut())
    .await
    .unwrap();
    txn.commit().await.unwrap();

    let error = env
        .api
        .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
            machine_id: Some(dpu_id.into()),
            nic_firmware_site_cache_supported: false,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
    assert_eq!(error.message(), format!("machine not found: {dpu_id}"));
}

#[crate::sqlx_test]
async fn test_agent_control_updates_scout_contact_only_for_host_requests(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host(&env).await;
    let dpu_id = mh.dpu_ids[0];
    let stale_contact_time = "2020-01-01T00:00:00Z"
        .parse::<chrono::DateTime<Utc>>()
        .unwrap();
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_state(&mut txn, &mh.id.into(), &ManagedHostState::Ready)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    for (scenario, machine_id, host_contact_updates) in [
        ("host request", MachineId::from(mh.id), true),
        ("DPU request", MachineId::from(dpu_id), false),
    ] {
        sqlx::query("UPDATE machines SET last_scout_contact_time = $1 WHERE id IN ($2, $3)")
            .bind(stale_contact_time)
            .bind(mh.id)
            .bind(dpu_id)
            .execute(&env.pool)
            .await
            .unwrap();

        env.api
            .forge_agent_control(tonic::Request::new(rpc::forge::ForgeAgentControlRequest {
                machine_id: Some(machine_id),
                nic_firmware_site_cache_supported: false,
            }))
            .await
            .unwrap();

        let host_contact_time = mh
            .host()
            .db_machine(&env.pool)
            .await
            .status
            .last_scout_contact_time;
        let dpu_contact_time = mh
            .dpu()
            .db_machine(&env.pool)
            .await
            .status
            .last_scout_contact_time;

        if host_contact_updates {
            assert!(
                host_contact_time.expect("host request records scout contact") > stale_contact_time,
                "{scenario}"
            );
        } else {
            assert_eq!(host_contact_time, Some(stale_contact_time), "{scenario}");
        }
        assert_eq!(dpu_contact_time, Some(stale_contact_time), "{scenario}");
    }
}

#[crate::sqlx_test]
async fn test_dpu_for_reprovisioning_with_no_firmware_upgrade(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none(),);

    let dpu_interface = mh.dpu().first_interface(&env.pool).await;
    let dpu_arch = rpc::forge::MachineArchitecture::Arm;

    mh.mark_machine_for_updates().await;

    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, false).await;

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(dpu.reprovision_requested.unwrap().initiator, "AdminCli");

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB
        }),
    );

    env.run_machine_state_controller_iteration().await;

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert_ne!(pxe.pxe_script, "exit".to_string());

    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Discovery(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Discovery as i32
    );
    mh.dpu().discovery_completed().await;

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::PoweringOffHost)
    );

    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Noop as i32
    );

    for state in [
        ReprovisionState::PowerDown,
        ReprovisionState::VerifyFirmareVersions,
        ReprovisionState::WaitingForNetworkConfig,
    ] {
        let dpu = mh.dpu().next_iteration_machine(&env).await;
        assert_eq!(dpu.current_state(), &mh.new_dpu_reprovision_state(state));
    }

    let _response = mh.dpu().forge_agent_control().await;
    mh.network_configured(&env).await;

    // Repair host boot setup before the final BMC and host reboot sequence.
    let dpu_machine = mh.dpu();
    let dpu = assert_dpu_reprovision_host_boot_repair(
        &env,
        &dpu_machine,
        reprovision_host_boot_repair_states(&mh, ReprovisionHostBootRepairShape::SingleDpu),
    )
    .await;
    assert!(matches!(
        dpu.current_state(),
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered { .. },
        }
    ));

    let _response = mh.host().forge_agent_control().await;
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert!(matches!(dpu.current_state(), &ManagedHostState::Ready));
}

#[test]
fn test_instance_reprov_with_firmware_upgrade() {
    let args = sqlx::testing::TestArgs::new(concat!(
        module_path!(),
        "::test_instance_reprov_with_firmware_upgrade"
    ));
    let test_fn: fn(sqlx::PgPool) -> _ = test_instance_reprov_with_firmware_upgrade_impl;
    // Match Core's worker stack: driving the machine state handler through
    // reprovisioning in a debug build exceeds libtest's default.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || sqlx_testing::TestFn::run_test(test_fn, args))
        .unwrap()
        .join()
        .expect("instance reprovisioning test panicked");
}

async fn test_instance_reprov_with_firmware_upgrade_impl(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host(&env).await;

    let (tinstance, rpc_instance) = mh
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build_and_return()
        .await;

    let dpu_interface = mh.dpu().first_interface(&env.pool).await;

    instance_reprov_start(&env, &mh, &tinstance, &rpc_instance).await;
    instance_reprov_install_dpu_os(&env, &mh, &tinstance, &dpu_interface).await;
    instance_reprov_complete(&env, &mh, &tinstance).await;
}

async fn instance_reprov_start(
    env: &TestEnv,
    mh: &TestManagedHost,
    tinstance: &TestInstance<'_, '_>,
    rpc_instance: &RpcInstance,
) {
    mh.mark_machine_for_updates().await;
    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, true).await;
    env.api
        .invoke_instance_power(tonic::Request::new(::rpc::forge::InstancePowerRequest {
            instance_id: tinstance.id.into(),
            apply_updates_on_reboot: true,
            boot_with_custom_ipxe: false,
            operation: 0,
        }))
        .await
        .unwrap();

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(dpu.reprovision_requested.unwrap().initiator, "AdminCli");

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    mh.network_configured(env).await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    mh.network_configured(env).await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert!(matches!(
        dpu.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::BootingWithDiscoveryImage { .. }
        }
    ));

    assert_reprov_tenant_state(env, mh, tinstance, TenantState::Updating).await;

    _ = forge_agent_control(env, rpc_instance.machine_id()).await;
}

async fn instance_reprov_install_dpu_os(
    env: &TestEnv,
    mh: &TestManagedHost,
    tinstance: &TestInstance<'_, '_>,
    dpu_interface: &TestMachineInterface,
) {
    let dpu_arch = MachineArchitecture::Arm;

    env.run_machine_state_controller_iteration().await;

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB,
        }),
    );

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let dpu = mh.dpu().next_iteration_machine(env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    assert_reprov_tenant_state(env, mh, tinstance, TenantState::Updating).await;

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert_ne!(pxe.pxe_script, "exit".to_string());

    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Discovery(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Discovery as i32
    );
    mh.dpu().discovery_completed().await;

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::PoweringOffHost),
    );

    assert_reprov_tenant_state(env, mh, tinstance, TenantState::Updating).await;

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Assigned/Reprovision/PoweringOffHost")
    );
    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::PowerDown)
    );

    assert_reprov_tenant_state(env, mh, tinstance, TenantState::Updating).await;

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::VerifyFirmareVersions)
    );

    assert_reprov_tenant_state(env, mh, tinstance, TenantState::Updating).await;

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::WaitingForNetworkConfig)
    );

    assert_reprov_tenant_state(env, mh, tinstance, TenantState::Updating).await;

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert!(pxe.pxe_script.contains("exit"));
}

async fn instance_reprov_complete(
    env: &TestEnv,
    mh: &TestManagedHost,
    tinstance: &TestInstance<'_, '_>,
) {
    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Noop as i32
    );
    mh.network_configured(env).await;

    // Repair host boot setup before returning the assigned host to service.
    let dpu_machine = mh.dpu();
    let dpu = assert_dpu_reprovision_host_boot_repair(
        env,
        &dpu_machine,
        reprovision_host_boot_repair_states(mh, ReprovisionHostBootRepairShape::AssignedSingleDpu),
    )
    .await;
    assert!(matches!(
        dpu.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Ready
        }
    ));

    assert_reprov_tenant_state(env, mh, tinstance, TenantState::Configuring).await;
}

async fn assert_reprov_tenant_state(
    env: &TestEnv,
    mh: &TestManagedHost,
    tinstance: &TestInstance<'_, '_>,
    expected: TenantState,
) {
    let host = mh.host().db_machine(&env.pool).await;
    let db_instance = tinstance.db_instance(&env.pool).await;

    let device_id_maps = host.get_dpu_device_and_id_mappings().unwrap();
    assert_eq!(
        instance_snapshot_derive_status(
            &db_instance,
            &[],
            device_id_maps.1,
            host.primary_attached_dpu_machine_id(),
            host.state.clone().value,
            None,
            None,
            None,
            None,
            &host.health_reports,
        )
        .unwrap()
        .tenant
        .unwrap()
        .state,
        expected
    );
}

#[test]
fn test_instance_reprov_without_firmware_upgrade() {
    let args = sqlx::testing::TestArgs::new(concat!(
        module_path!(),
        "::test_instance_reprov_without_firmware_upgrade"
    ));
    let test_fn: fn(sqlx::PgPool) -> _ = instance_reprov_without_firmware_upgrade;
    // Match Core's worker stack: driving the machine state handler through
    // reprovisioning in a debug build exceeds libtest's default.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || sqlx_testing::TestFn::run_test(test_fn, args))
        .unwrap()
        .join()
        .expect("instance reprovisioning test panicked");
}

async fn instance_reprov_without_firmware_upgrade(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host(&env).await;

    let tinstance = mh
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    let dpu_interface = mh.dpu().first_interface(&env.pool).await;
    let host_interface = mh.host().first_interface(&env.pool).await;
    let dpu_arch = MachineArchitecture::Arm;
    let host_arch = MachineArchitecture::X86;

    mh.mark_machine_for_updates().await;

    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, false).await;
    env.api
        .invoke_instance_power(tonic::Request::new(::rpc::forge::InstancePowerRequest {
            instance_id: tinstance.id.into(),
            apply_updates_on_reboot: true,
            boot_with_custom_ipxe: false,
            operation: 0,
        }))
        .await
        .unwrap();

    let current_instance = tinstance.rpc_instance().await;
    assert!(current_instance.status().inner().update.is_some());

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        &dpu.reprovision_requested.as_ref().unwrap().initiator,
        "AdminCli"
    );

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    mh.network_configured(&env).await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    mh.network_configured(&env).await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert!(matches!(
        dpu.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::BootingWithDiscoveryImage { .. }
        }
    ));

    let pxe = host_interface.get_pxe_instructions(host_arch).await;
    assert!(pxe.pxe_script.contains("scout.efi"));

    _ = forge_agent_control(&env, current_instance.inner().machine_id.unwrap()).await;
    // Since DPU reprovisioning is started, we can't allow user to reboot host in between. It
    // should be prevented from cloud itself.
    assert!(
        env.api
            .invoke_instance_power(tonic::Request::new(::rpc::forge::InstancePowerRequest {
                instance_id: tinstance.id.into(),
                apply_updates_on_reboot: true,
                boot_with_custom_ipxe: false,
                operation: 0,
            }))
            .await
            .is_err()
    );

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB,
        })
    );

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Discovery(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Discovery as i32
    );
    mh.dpu().discovery_completed().await;

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::PoweringOffHost)
    );

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Assigned/Reprovision/PoweringOffHost")
    );

    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    for state in [
        ReprovisionState::PowerDown,
        ReprovisionState::VerifyFirmareVersions,
        ReprovisionState::WaitingForNetworkConfig,
    ] {
        let dpu = mh.dpu().next_iteration_machine(&env).await;
        assert_eq!(
            dpu.current_state(),
            &mh.new_dpu_assigned_reprovision_state(state)
        );
    }

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Assigned/Reprovision/WaitingForNetworkConfig")
    );
    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Noop as i32
    );
    mh.network_configured(&env).await;

    // Repair host boot setup before returning the assigned host to service.
    let dpu_machine = mh.dpu();
    let dpu = assert_dpu_reprovision_host_boot_repair(
        &env,
        &dpu_machine,
        reprovision_host_boot_repair_states(&mh, ReprovisionHostBootRepairShape::AssignedSingleDpu),
    )
    .await;
    assert!(matches!(
        dpu.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Ready
        }
    ));

    let pxe = host_interface.get_pxe_instructions(host_arch).await;
    assert!(pxe.pxe_script.contains("exit"));
}

#[crate::sqlx_test]
async fn test_dpu_for_set_but_clear_failed(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let mut txn = env.pool.txn_begin().await.unwrap();
    let dpu = mh.dpu().db_machine(&mut txn).await;
    assert!(dpu.reprovision_requested.is_none(),);

    mh.mark_machine_for_updates().await;
    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, true).await;
    let dpu = mh.dpu().db_machine(&mut txn).await;
    assert_eq!(dpu.reprovision_requested.unwrap().initiator, "AdminCli");

    let res = env
        .api
        .list_dpu_waiting_for_reprovisioning(tonic::Request::new(
            ::rpc::forge::DpuReprovisioningListRequest {},
        ))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(res.dpus.len(), 1);
    assert_eq!(res.dpus[0].id, Some(mh.dpu().id));

    db::machine::update_dpu_reprovision_start_time(&mh.dpu().id, &mut txn)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert!(
        env.api
            .trigger_dpu_reprovisioning(tonic::Request::new(
                ::rpc::forge::DpuReprovisioningRequest {
                    dpu_id: None,
                    machine_id: Some(mh.dpu().id.into()),
                    mode: rpc::forge::dpu_reprovisioning_request::Mode::Clear as i32,
                    initiator: ::rpc::forge::UpdateInitiator::AdminCli as i32,
                    update_firmware: true
                },
            ))
            .await
            .is_err()
    );

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert!(dpu.reprovision_requested.is_some(),);
}

#[crate::sqlx_test]
async fn test_reboot_retry(pool: sqlx::PgPool) {
    // The reconcile-heavy body builds a future too large for the test
    // thread's stack in debug builds; box it like its siblings above.
    Box::pin(test_reboot_retry_impl(pool)).await;
}

async fn test_reboot_retry_impl(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none(),);

    mh.mark_machine_for_updates().await;
    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, true).await;

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(dpu.reprovision_requested.unwrap().initiator, "AdminCli");
    let last_reboot_requested_time = dpu.status.last_reboot_requested.as_ref();
    for _ in 0..3 {
        env.run_machine_state_controller_iteration().await;
    }

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_ne!(
        dpu.status.last_reboot_requested.unwrap().time,
        last_reboot_requested_time.unwrap().time
    );

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    // no reboots should be forced during firmware update
    for _ in 1..5 {
        update_time_params(&env.pool, &dpu, 1, None).await;
        let dpu = mh.dpu().next_iteration_machine(&env).await;
        assert_eq!(
            dpu.current_state(),
            &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
        );
    }

    reboot_completed(&env, dpu.id).await;
    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    update_time_params(&env.pool, &dpu, 1, None).await;
    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    update_time_params(&env.pool, &dpu, 1, None).await;
    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    // Retry 1
    update_time_params(&env.pool, &dpu, 1, None).await;
    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert!(matches!(
        dpu.status.last_reboot_requested.as_ref().unwrap().mode,
        MachineLastRebootRequestedMode::Reboot
    ));

    // Retry 2
    update_time_params(&env.pool, &dpu, 2, None).await;
    let dpu_ = mh.dpu().db_machine(&env.pool).await;

    assert!(matches!(
        dpu_.status.last_reboot_requested.as_ref().unwrap().mode,
        MachineLastRebootRequestedMode::Reboot
    ));

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_ne!(
        dpu_.status.last_reboot_requested.as_ref().unwrap().time,
        dpu.status.last_reboot_requested.as_ref().unwrap().time
    );
    assert!(matches!(
        dpu.status.last_reboot_requested.as_ref().unwrap().mode,
        MachineLastRebootRequestedMode::Reboot
    ));

    // Retry 3
    update_time_params(&env.pool, &dpu, 3, None).await;
    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert!(matches!(
        dpu.status.last_reboot_requested.as_ref().unwrap().mode,
        MachineLastRebootRequestedMode::Reboot
    ));

    // Retry 4
    update_time_params(&env.pool, &dpu, 4, None).await;
    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert!(matches!(
        dpu.status.last_reboot_requested.as_ref().unwrap().mode,
        MachineLastRebootRequestedMode::PowerOff
    ));

    // Retry 5
    update_time_params(&env.pool, &dpu, 5, None).await;
    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert!(matches!(
        dpu.status.last_reboot_requested.as_ref().unwrap().mode,
        MachineLastRebootRequestedMode::PowerOn
    ));

    // Retry 6
    update_time_params(&env.pool, &dpu, 5, None).await;
    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert!(matches!(
        dpu.status.last_reboot_requested.as_ref().unwrap().mode,
        MachineLastRebootRequestedMode::Reboot
    ));
}

#[crate::sqlx_test]
async fn test_reboot_no_retry_during_firmware_update(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none(),);

    mh.mark_machine_for_updates().await;

    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, true).await;

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        &dpu.reprovision_requested.as_ref().unwrap().initiator,
        "AdminCli"
    );

    let last_reboot_requested_time = dpu.status.last_reboot_requested.as_ref();

    let handler = MachineStateHandlerBuilder::builder(env.api.instrumentation.clone())
        .hardware_models(env.config.get_firmware_config())
        .dpu_up_threshold(chrono::Duration::minutes(5))
        .dpu_nic_firmware_initial_update_enabled(true)
        .dpu_nic_firmware_reprovision_update_enabled(true)
        .reachability_params(env.reachability_params)
        .dpu_enable_secure_boot(true)
        .attestation_enabled(env.attestation_enabled)
        .power_options_config(env.config.power_manager_options.clone().into())
        .build();
    env.override_machine_state_controller_handler(handler).await;

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_ne!(
        dpu.status.last_reboot_requested.as_ref().unwrap().time,
        last_reboot_requested_time.unwrap().time
    );

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB
        })
    );

    env.run_machine_state_controller_iteration().await;

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    reboot_completed(&env, dpu.id).await;

    env.run_machine_state_controller_iteration().await;

    let host = mh.host().db_machine(&env.pool).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;
    let last_reboot_requested = host.status.last_reboot_requested.as_ref().unwrap();

    tracing::info!(?last_reboot_requested, "power request",);
    assert!(matches!(
        host.status.last_reboot_requested.as_ref().unwrap().mode,
        MachineLastRebootRequestedMode::Reboot
    ));

    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );
}

#[crate::sqlx_test]
async fn test_clear_with_function_call(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none(),);

    mh.mark_machine_for_updates().await;

    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, true).await;

    let mut txn = env.pool.txn_begin().await.unwrap();
    assert!(
        db::machine::clear_dpu_reprovisioning_request(&mut txn, &dpu.id, true)
            .await
            .is_ok()
    );
    txn.rollback().await.unwrap();
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::update_dpu_reprovision_start_time(&dpu.id, &mut txn)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let mut txn = env.pool.txn_begin().await.unwrap();
    assert!(
        db::machine::clear_dpu_reprovisioning_request(&mut txn, &dpu.id, true)
            .await
            .is_err()
    );
    txn.commit().await.unwrap();
}

#[crate::sqlx_test]
async fn test_clear_maintenance_when_reprov_is_set(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none(),);

    mh.mark_machine_for_updates().await;

    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, true).await;

    assert!(
        env.api
            .set_maintenance(tonic::Request::new(::rpc::forge::MaintenanceRequest {
                host_id: Some(mh.id.into()),
                operation: 1,
                reference: Some("no reference".to_string()),
            }))
            .await
            .is_err()
    );
}

#[crate::sqlx_test]
async fn test_dpu_reset(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host_config = env.managed_host_config();

    let mh = create_dpu_machine_in_waiting_for_network_install(&env, &host_config).await;

    let agent_control_response = mh.dpu().forge_agent_control().await;
    assert!(matches!(
        agent_control_response.action,
        Some(Action::Noop(_))
    ));
    assert_eq!(
        agent_control_response.legacy_action,
        rpc::forge_agent_control_response::LegacyAction::Noop as i32
    );

    env.run_machine_state_controller_iteration_until_state_matches(
        &mh.host().id,
        4,
        ManagedHostState::DPUInit {
            dpu_states: model::machine::DpuInitStates {
                states: HashMap::from([(mh.dpu_ids[0], DpuInitState::WaitingForNetworkConfig)]),
            },
        },
    )
    .await;
}

/// A predicted host is a host whose hardware Scout has not reported yet, the
/// usual state while its DPUs are first brought up. Restart must accept its ID,
/// as it accepts a discovered host's, or a failed reprovision there has no
/// recovery short of starting over with `Set`.
#[crate::sqlx_test]
async fn test_restart_dpu_reprov_by_predicted_host_id(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host_config = env.managed_host_config();
    let mh = create_dpu_machine_in_waiting_for_network_install(&env, &host_config).await;
    assert!(mh.host().id.machine_type().is_predicted_host());

    mh.mark_machine_for_updates().await;
    mh.host().trigger_dpu_reprovisioning(Mode::Set, false).await;
    let requested = mh
        .dpu()
        .db_machine(&env.pool)
        .await
        .reprovision_requested
        .expect("Set records a reprovision request");

    mh.host()
        .trigger_dpu_reprovisioning(Mode::Restart, true)
        .await;

    let restarted = mh
        .dpu()
        .db_machine(&env.pool)
        .await
        .reprovision_requested
        .expect("Restart keeps the reprovision request");
    assert_ne!(
        restarted.restart_reprovision_requested_at,
        requested.restart_reprovision_requested_at
    );
    assert!(restarted.update_firmware);

    let error = env
        .api
        .trigger_dpu_reprovisioning(tonic::Request::new(
            ::rpc::forge::DpuReprovisioningRequest {
                dpu_id: None,
                machine_id: Some(mh.dpu_ids[0].into()),
                mode: Mode::Restart as i32,
                initiator: ::rpc::forge::UpdateInitiator::AdminCli as i32,
                update_firmware: false,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert!(
        error.message().contains("only host_id is accepted"),
        "{error}"
    );
}

#[crate::sqlx_test]
async fn test_restart_dpu_reprov(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none(),);

    mh.mark_machine_for_updates().await;

    assert!(
        env.api
            .trigger_dpu_reprovisioning(tonic::Request::new(
                ::rpc::forge::DpuReprovisioningRequest {
                    dpu_id: None,
                    machine_id: Some(mh.id.into()),
                    mode: Mode::Restart as i32,
                    initiator: ::rpc::forge::UpdateInitiator::AdminCli as i32,
                    update_firmware: false,
                },
            ))
            .await
            .is_err()
    );

    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, true).await;

    for _ in 0..3 {
        env.run_machine_state_controller_iteration().await;
    }

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    let restart_time = dpu
        .reprovision_requested
        .as_ref()
        .unwrap()
        .restart_reprovision_requested_at;

    mh.host()
        .trigger_dpu_reprovisioning(Mode::Restart, true)
        .await;

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_ne!(
        restart_time,
        dpu.reprovision_requested
            .as_ref()
            .unwrap()
            .restart_reprovision_requested_at
    );

    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB
        }),
    );

    // change the mode
    mh.host()
        .trigger_dpu_reprovisioning(Mode::Restart, false)
        .await;

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_ne!(
        restart_time,
        dpu.reprovision_requested
            .as_ref()
            .unwrap()
            .restart_reprovision_requested_at
    );

    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB
        }),
    );
}

/// Restarts accepted during pending force deletion must restart active or failed DPU recovery
/// while retaining the original Instance and addresses; a queued request must not start new work.
/// An active sibling without a start timestamp must resume alongside the started DPU.
/// Accepted restarts must preserve the full queued sibling request, including `update_firmware` and
/// `restart_reprovision_requested_at`, so recovering active DPUs cannot rewrite work that pending
/// deletion will never admit.
/// Pending deletion rejects Set and queued-only Restart without changing the request, while Clear
/// remains available so operators can cancel queued work that deletion will never admit.
#[crate::sqlx_test]
async fn pending_force_delete_consumes_started_dpu_reprovision_restarts(pool: sqlx::PgPool) {
    struct Case {
        name: &'static str,
        started: bool,
        failed: bool,
        mixed_siblings: bool,
    }

    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    for case in [
        // Active recovery must consume the newer restart instead of polling its old substate.
        Case {
            name: "restart active recovery",
            started: true,
            failed: false,
            mixed_siblings: false,
        },
        // A failed recovery must leave Assigned/Failed so its DPU can restore cleanup receipts.
        Case {
            name: "restart failed recovery",
            started: true,
            failed: true,
            mixed_siblings: false,
        },
        // Pending force deletion must retain a queued request without starting ordinary work.
        Case {
            name: "retain unstarted request",
            started: false,
            failed: false,
            mixed_siblings: false,
        },
        // An unstamped active sibling must recover while a queued sibling stays unstarted and unchanged.
        Case {
            name: "restart active siblings and retain queued work",
            started: true,
            failed: false,
            mixed_siblings: true,
        },
    ] {
        let managed_host = if case.mixed_siblings {
            create_managed_host_multi_dpu(&env, 3).await
        } else {
            create_managed_host(&env).await
        };
        // Allocation reserves the addresses; `update_state` below supplies each scenario's state.
        let instance_id = env
            .api
            .allocate_instance(
                rpc::forge::InstanceAllocationRequest::builder(false)
                    .machine_id(managed_host.id)
                    .config(
                        rpc::forge::InstanceConfig::default_tenant_and_os()
                            .network(single_interface_network_config(segment_id)),
                    )
                    .tonic_request(),
            )
            .await
            .expect("allocate the recovery scenario's Instance")
            .into_inner()
            .id
            .expect("allocated Instance has an ID");
        managed_host.mark_machine_for_updates().await;
        managed_host
            .host()
            .trigger_dpu_reprovisioning(Mode::Set, false)
            .await;

        // Persist the same Admin desire, deleted Instance, and pending marker retained by graceful force-delete.
        let mut txn = env.db_txn().await;
        let prior_start = Utc::now();
        let failure = FailureDetails {
            cause: FailureCause::NVMECleanFailed {
                err: "DPU recovery failed".to_owned(),
            },
            source: FailureSource::Scout,
            failed_at: prior_start,
        };
        let initial_state = if case.failed {
            // Preserve the DPU failure that an accepted restart must clear before recovery resumes.
            db::machine::update_failure_details_by_machine_id(
                &managed_host.dpu_ids[0].into(),
                txn.as_mut(),
                failure.clone(),
            )
            .await
            .expect("persist the DPU failure");
            ManagedHostState::Assigned {
                instance_state: InstanceState::Failed {
                    machine_id: managed_host.dpu_ids[0].into(),
                    details: failure,
                },
            }
        } else if case.started {
            // Keep an unstamped active sibling and a queued NotUnderReprovision sibling in the mixed case.
            ManagedHostState::Assigned {
                instance_state: InstanceState::DPUReprovision {
                    dpu_states: model::machine::DpuReprovisionStates {
                        states: managed_host
                            .dpu_ids
                            .iter()
                            .enumerate()
                            .map(|(index, dpu_id)| {
                                (
                                    *dpu_id,
                                    if index < 2 {
                                        ReprovisionState::WaitingForNetworkInstall
                                    } else {
                                        ReprovisionState::NotUnderReprovision
                                    },
                                )
                            })
                            .collect(),
                    },
                },
            }
        } else {
            ManagedHostState::Assigned {
                instance_state: InstanceState::Ready,
            }
        };
        // Stamp only the first request to distinguish active and queued unstamped siblings.
        if case.started {
            db::machine::update_dpu_reprovision_explicit_start_time(
                &managed_host.dpu_ids[0],
                prior_start,
                txn.as_mut(),
            )
            .await
            .expect("mark the existing reprovision request started");
        }
        db::machine::update_state(txn.as_mut(), &managed_host.id, &initial_state)
            .await
            .expect("persist the recovery state");
        // Preserve the Tenant-to-Admin setup so a missing Admin write cannot pass on the default.
        let (mut tenant, network_config_version) =
            db::machine::get_network_config(txn.as_mut(), &managed_host.id)
                .await
                .expect("load the allocated host's network configuration")
                .take();
        tenant.use_admin_network = Some(false);
        assert_eq!(
            db::machine::try_update_network_config(
                txn.as_mut(),
                &managed_host.id,
                network_config_version,
                &tenant,
            )
            .await
            .expect("seed Tenant networking before the Admin request"),
            db::ConditionalWrite::Applied(()),
        );
        let host = managed_host.host().db_machine(&mut txn).await;
        assert_eq!(host.network_config.value.use_admin_network, Some(false));
        let mut admin = host.network_config.value.clone();
        admin.use_admin_network = Some(true);
        assert!(matches!(
            db::machine::try_update_network_config(
                txn.as_mut(),
                &managed_host.id.into(),
                host.network_config.version,
                &admin,
            )
            .await
            .expect("request Admin networking"),
            db::ConditionalWrite::Applied(())
        ));
        sqlx::query("UPDATE machines SET force_delete_requires_admin_ack = false WHERE id = $1")
            .bind(managed_host.id)
            .execute(txn.as_mut())
            .await
            .expect("persist pending force-delete intent even without the optional Admin wait");
        db::instance::mark_as_deleted(instance_id, txn.as_mut())
            .await
            .expect("soft-delete the retained Instance");
        let retained_addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
            txn.as_mut(),
            &instance_id,
            &segment_id,
        )
        .await
        .expect("load the allocated addresses")
        .into_iter()
        .map(|address| (address.address, address.prefix, address.vpc_id))
        .collect::<Vec<_>>();
        assert!(!retained_addresses.is_empty());
        // Retain the original request for the later no-write check.
        let original_request = managed_host
            .dpu()
            .db_machine(&mut txn)
            .await
            .reprovision_requested;
        // Read the queued sibling's complete request before Restart so later equality checks include metadata.
        let original_queued_request = if case.mixed_siblings {
            managed_host
                .dpu_n(2)
                .db_machine(&mut txn)
                .await
                .reprovision_requested
        } else {
            None
        };
        txn.commit()
            .await
            .expect("commit pending deletion and recovery");

        // Accept a newer operator restart only for the recovery that already started.
        if case.started {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            // Request firmware updates to distinguish accepted Restart writes from the queued request's false flag.
            managed_host
                .host()
                .trigger_dpu_reprovisioning(Mode::Restart, true)
                .await;
        } else {
            // Reuse the valid host target and update alert so both errors must identify pending intent.
            for mode in [
                // A new Set must not replace the queued request retained by pending deletion.
                Mode::Set,
                // An unstarted request cannot recover cleanup by accepting a Restart.
                Mode::Restart,
            ] {
                let rejected = env
                    .api
                    .trigger_dpu_reprovisioning(tonic::Request::new(
                        rpc::forge::DpuReprovisioningRequest {
                            machine_id: Some(managed_host.id.into()),
                            mode: mode as i32,
                            initiator: rpc::forge::UpdateInitiator::AdminCli as i32,
                            update_firmware: true, // Changes the original false value if a rejected mode writes.
                            ..Default::default()
                        },
                    ))
                    .await
                    .expect_err("pending deletion must reject new reprovisioning work");
                assert_eq!(rejected.code(), tonic::Code::FailedPrecondition);
                assert_eq!(
                    rejected.message(),
                    format!(
                        "host {} is pending force deletion; only started DPU recovery can be restarted",
                        managed_host.id,
                    ),
                );
            }
            // Reload once after both rejections to prove neither request changed the queued work.
            let retained_request =
                db::machine::find_one(&env.pool, &managed_host.dpu_ids[0], Default::default())
                    .await
                    .expect("find the DPU after rejected requests")
                    .expect("pending deletion retains the DPU")
                    .reprovision_requested;
            assert_eq!(retained_request, original_request);
        }
        // Reconcile after the operator request so only admitted DPU recovery can advance.
        env.run_machine_state_controller_iteration_no_requeue()
            .await;

        // Reload branch-owned state and start time to prove the restart ran through the pending marker.
        let mut txn = env.db_txn().await;
        let recovered = managed_host.snapshot(&mut txn).await;
        let expected_state = if case.started {
            ManagedHostState::Assigned {
                instance_state: InstanceState::DPUReprovision {
                    dpu_states: model::machine::DpuReprovisionStates {
                        states: managed_host
                            .dpu_ids
                            .iter()
                            .enumerate()
                            .map(|(index, dpu_id)| {
                                (
                                    *dpu_id,
                                    if index < 2 {
                                        ReprovisionState::InstallDpuOs {
                                            substate: InstallDpuOsState::InstallingBFB,
                                        }
                                    } else {
                                        ReprovisionState::NotUnderReprovision
                                    },
                                )
                            })
                            .collect(),
                    },
                },
            }
        } else {
            initial_state
        };
        assert_eq!(recovered.managed_state, expected_state, "{}", case.name);
        let requested_dpu = recovered
            .dpu_snapshots
            .iter()
            .find(|dpu| dpu.id == managed_host.dpu_ids[0])
            .expect("find the requested DPU independently of snapshot ordering");
        let request = requested_dpu
            .reprovision_requested
            .as_ref()
            .expect("retain the recovery request");
        if case.started {
            // Accepted recovery must receive the requested firmware flag as well as its new start time.
            assert!(request.update_firmware);
            assert!(
                request
                    .started_at
                    .is_some_and(|started| started > prior_start)
            );
        } else {
            assert!(request.started_at.is_none());
            // Verify the persisted outcome to prove pending deletion handled this pass.
            assert!(matches!(
                &recovered.host_snapshot.controller_state_outcome,
                Some(PersistentStateHandlerOutcome::Wait { reason, .. })
                    if reason == "Waiting for force-delete polling before releasing the Instance."
            ));
        }
        assert_eq!(
            requested_dpu.status.failure_details.cause,
            FailureCause::NoError,
        );
        // Both siblings began unstamped; only the persisted active substate permits recovery to restart.
        for sibling in recovered
            .dpu_snapshots
            .iter()
            .filter(|dpu| dpu.id != managed_host.dpu_ids[0])
        {
            let request = sibling
                .reprovision_requested
                .as_ref()
                .expect("retain the sibling request");
            if sibling.id == managed_host.dpu_ids[1] {
                // Active recovery must stamp the sibling even though its original request had no start time.
                // Its firmware flag also proves the RPC selected this active request.
                assert!(request.update_firmware);
                assert!(
                    request
                        .started_at
                        .is_some_and(|started| started > prior_start)
                );
            } else {
                // A queued sibling must remain unstarted even when both active DPUs restart.
                // Compare the full request so an unchanged start time cannot hide queued metadata writes.
                assert_eq!(Some(request), original_queued_request.as_ref());
            }
        }
        // Recovery must leave Admin desire, pending deletion, and every original Instance address intact.
        assert_eq!(
            recovered.host_snapshot.force_delete_requires_admin_ack,
            Some(false)
        );
        assert_eq!(
            recovered
                .host_snapshot
                .network_config
                .value
                .use_admin_network,
            Some(true),
        );
        let retained_instance = db::instance::find_by_id(txn.as_mut(), instance_id)
            .await
            .expect("find the retained Instance")
            .expect("the administrative poll still owns Instance deletion");
        assert_eq!(
            &retained_instance.machine_id,
            managed_host.id.as_host_machine_id()
        );
        assert!(retained_instance.deleted.is_some());
        let persisted_addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
            txn.as_mut(),
            &instance_id,
            &segment_id,
        )
        .await
        .expect("reload retained addresses")
        .into_iter()
        .map(|address| (address.address, address.prefix, address.vpc_id))
        .collect::<Vec<_>>();
        assert_eq!(persisted_addresses, retained_addresses, "{}", case.name);
        txn.commit()
            .await
            .expect("finish the persisted recovery check");

        if !case.started {
            // Clear must still cancel an unstarted request after the pending force-delete wait is proved.
            managed_host
                .host()
                .trigger_dpu_reprovisioning(Mode::Clear, false)
                .await;
            let cleared =
                db::machine::find_one(&env.pool, &managed_host.dpu_ids[0], Default::default())
                    .await
                    .expect("find the DPU after Clear")
                    .expect("pending deletion retains the DPU");
            assert!(cleared.reprovision_requested.is_none());
        }
    }
}

#[crate::sqlx_test]
async fn test_restart_dpu_reprov_unassigned_host_boot_failure(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let dpu_machine = mh.dpu();
    mh.mark_machine_for_updates().await;

    let failed_at = Utc::now();
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::machine::trigger_dpu_reprovisioning_request(&dpu_machine.id, &mut txn, "AdminCli", true)
        .await
        .unwrap();
    db::machine::update_dpu_reprovision_explicit_start_time(&dpu_machine.id, failed_at, &mut txn)
        .await
        .unwrap();
    db::machine::update_state(
        &mut txn,
        &mh.id,
        &ManagedHostState::Failed {
            machine_id: mh.id.into(),
            retry_count: 0,
            details: FailureDetails {
                cause: FailureCause::BiosSetupFailed {
                    err: "host boot repair exhausted retries".to_string(),
                },
                failed_at,
                source: FailureSource::StateMachineArea(StateMachineArea::MainFlow),
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // Restart detection is intentionally gated on a request newer than the failed state.
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    mh.host()
        .trigger_dpu_reprovisioning(Mode::Restart, true)
        .await;

    // The repair failure preserves the DPU request so operators can restart from top-level Failed.
    let redfish_timepoint = env.redfish_sim.timepoint();
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_reprovision_state(ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB
        }),
    );
    assert!(
        dpu.reprovision_requested
            .as_ref()
            .is_some_and(|request| request.started_at.is_some())
    );
    assert_eq!(
        env.redfish_sim
            .actions_since(&redfish_timepoint)
            .all_hosts(),
        vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)]
    );
}

#[crate::sqlx_test]
async fn test_dpu_for_reprovisioning_with_firmware_upgrade_multidpu_onedpu_reprov(
    pool: sqlx::PgPool,
) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host_multi_dpu(&env, 2).await;
    let dpus = mh.dpu_db_machines(&env.pool).await;
    assert!(dpus[0].reprovision_requested.is_none(),);

    let dpu0_interface = mh.dpu_n(0).first_interface(&env.pool).await;
    let dpu_arch = rpc::forge::MachineArchitecture::Arm;

    mh.mark_machine_for_updates().await;

    mh.dpu_n(0)
        .trigger_dpu_reprovisioning(Mode::Set, true)
        .await;

    let dpu = mh.dpu_n(0).db_machine(&env.pool).await;
    assert_eq!(
        &dpu.reprovision_requested.as_ref().unwrap().initiator,
        "AdminCli"
    );

    let last_reboot_requested_time = dpu.status.last_reboot_requested.as_ref();

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu_n(0).db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpus_reprovision_state(&[
            &ReprovisionState::InstallDpuOs {
                substate: InstallDpuOsState::InstallingBFB
            },
            &ReprovisionState::NotUnderReprovision,
        ])
    );

    env.run_machine_state_controller_iteration().await;

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu_n(0).db_machine(&env.pool).await;
    assert_ne!(
        dpu.status.last_reboot_requested.as_ref().unwrap().time,
        last_reboot_requested_time.unwrap().time
    );
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpus_reprovision_state(&[
            &ReprovisionState::WaitingForNetworkInstall,
            &ReprovisionState::NotUnderReprovision,
        ])
    );

    let pxe = dpu0_interface.get_pxe_instructions(dpu_arch).await;
    assert_ne!(pxe.pxe_script, "exit".to_string());

    let _response = mh.dpu_n(0).forge_agent_control().await;
    mh.dpu_n(0).discovery_completed().await;

    for state in [
        ReprovisionState::PoweringOffHost,
        ReprovisionState::PowerDown,
    ] {
        let dpu = mh.dpu_n(0).next_iteration_machine(&env).await;
        assert_eq!(
            dpu.current_state(),
            &mh.new_dpus_reprovision_state(&[&state, &state])
        );
    }

    for state in [
        ReprovisionState::VerifyFirmareVersions,
        ReprovisionState::WaitingForNetworkConfig,
    ] {
        let dpu = mh.dpu_n(0).next_iteration_machine(&env).await;
        assert_eq!(
            dpu.current_state(),
            &mh.new_dpus_reprovision_state(&[&state, &ReprovisionState::NotUnderReprovision])
        );
    }

    let pxe = dpu0_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Reprovisioning/WaitingForNetworkConfig")
    );

    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    let dpu = mh.dpu_n(0).next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpus_reprovision_state(&[
            &ReprovisionState::WaitingForNetworkConfig,
            &ReprovisionState::NotUnderReprovision
        ])
    );

    let pxe = dpu0_interface.get_pxe_instructions(dpu_arch).await;
    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    let response = mh.dpu_n(0).forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Noop as i32
    );
    mh.network_configured(&env).await;

    // Host boot repair is host-scoped, but reprovision ownership stays limited to the requested DPU.
    let dpu_machine = mh.dpu_n(0);
    let dpu = assert_dpu_reprovision_host_boot_repair(
        &env,
        &dpu_machine,
        reprovision_host_boot_repair_states(&mh, ReprovisionHostBootRepairShape::FirstDpuOnly),
    )
    .await;
    assert!(matches!(
        dpu.current_state(),
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered { .. },
        }
    ));

    let _response = mh.host().forge_agent_control().await;

    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert!(matches!(dpu.current_state(), &ManagedHostState::Ready));
}

#[crate::sqlx_test]
async fn test_dpu_for_reprovisioning_with_firmware_upgrade_multidpu_bothdpu(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host_multi_dpu(&env, 2).await;
    let dpus = mh.dpu_db_machines(&env.pool).await;
    assert!(dpus[0].reprovision_requested.is_none());

    let dpu0_interface = mh.dpu_n(0).first_interface(&env.pool).await;
    let dpu_arch = rpc::forge::MachineArchitecture::Arm;

    mh.mark_machine_for_updates().await;

    mh.dpu_n(0)
        .trigger_dpu_reprovisioning(Mode::Set, true)
        .await;
    mh.dpu_n(1)
        .trigger_dpu_reprovisioning(Mode::Set, true)
        .await;

    let dpu = mh.dpu_n(0).db_machine(&env.pool).await;
    assert_eq!(
        &dpu.reprovision_requested.as_ref().unwrap().initiator,
        "AdminCli"
    );

    let last_reboot_requested_time = dpu.status.last_reboot_requested.as_ref();

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu_n(0).db_machine(&env.pool).await;
    assert_ne!(
        dpu.status.last_reboot_requested.as_ref().unwrap().time,
        last_reboot_requested_time.unwrap().time
    );
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpus_reprovision_state(&[
            &ReprovisionState::InstallDpuOs {
                substate: InstallDpuOsState::InstallingBFB
            },
            &ReprovisionState::InstallDpuOs {
                substate: InstallDpuOsState::InstallingBFB
            }
        ]),
    );

    for _ in 0..5 {
        env.run_machine_state_controller_iteration().await;
    }

    let dpu = mh.dpu_n(0).db_machine(&env.pool).await;
    assert_ne!(
        dpu.status.last_reboot_requested.as_ref().unwrap().time,
        last_reboot_requested_time.unwrap().time
    );
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpus_reprovision_state(&[
            &ReprovisionState::WaitingForNetworkInstall,
            &ReprovisionState::WaitingForNetworkInstall
        ])
    );

    let pxe = dpu0_interface.get_pxe_instructions(dpu_arch).await;
    assert_ne!(pxe.pxe_script, "exit".to_string());

    mh.dpu_n(0).forge_agent_control().await;
    mh.dpu_n(1).forge_agent_control().await;
    mh.dpu_n(0).discovery_completed().await;
    mh.dpu_n(1).discovery_completed().await;

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu_n(0).db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpus_reprovision_state(&[
            &ReprovisionState::PoweringOffHost,
            &ReprovisionState::PoweringOffHost
        ])
    );

    let pxe = dpu0_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Reprovisioning/PoweringOffHost")
    );
    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu_n(0).db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpus_reprovision_state(&[
            &ReprovisionState::PowerDown,
            &ReprovisionState::PowerDown
        ])
    );

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let dpu = mh.dpu_n(0).db_machine(&env.pool).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpus_reprovision_state(&[
            &ReprovisionState::WaitingForNetworkConfig,
            &ReprovisionState::WaitingForNetworkConfig
        ])
    );

    let pxe = dpu0_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Reprovisioning/WaitingForNetworkConfig")
    );
    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    let response = mh.dpu_n(0).forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Noop as i32
    );
    mh.network_configured(&env).await;

    // Repair host boot setup across all reprovisioned DPUs.
    let dpu_machine = mh.dpu_n(0);
    let dpu = assert_dpu_reprovision_host_boot_repair(
        &env,
        &dpu_machine,
        reprovision_host_boot_repair_states(&mh, ReprovisionHostBootRepairShape::AllDpus),
    )
    .await;
    assert!(matches!(
        dpu.current_state(),
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered { .. },
        }
    ));

    mh.host().forge_agent_control().await;
    let dpu = dpu_machine.next_iteration_machine(&env).await;
    assert!(matches!(dpu.current_state(), &ManagedHostState::Ready));
}

#[test]
fn test_instance_reprov_restart_failed() {
    let args = sqlx::testing::TestArgs::new(concat!(
        module_path!(),
        "::test_instance_reprov_restart_failed"
    ));
    let test_fn: fn(sqlx::PgPool) -> _ = test_instance_reprov_restart_failed_impl;
    // Match Core's worker stack: driving the machine state handler through
    // reprovisioning in a debug build exceeds libtest's default.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || sqlx_testing::TestFn::run_test(test_fn, args))
        .unwrap()
        .join()
        .expect("instance reprovisioning test panicked");
}

async fn test_instance_reprov_restart_failed_impl(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host(&env).await;
    let tinstance = mh
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    let dpu_interface = mh.dpu().first_interface(&env.pool).await;
    let host_interface = mh.host().first_interface(&env.pool).await;
    let dpu_arch = MachineArchitecture::Arm;
    let host_arch = MachineArchitecture::X86;

    mh.mark_machine_for_updates().await;

    mh.dpu().trigger_dpu_reprovisioning(Mode::Set, false).await;
    env.api
        .invoke_instance_power(tonic::Request::new(::rpc::forge::InstancePowerRequest {
            instance_id: tinstance.id.into(),
            apply_updates_on_reboot: true,
            boot_with_custom_ipxe: false,
            operation: 0,
        }))
        .await
        .unwrap();

    let current_instance = tinstance.rpc_instance().await;
    assert!(current_instance.status().inner().update.is_some());

    let dpu = mh.dpu().db_machine(&env.pool).await;
    assert_eq!(
        &dpu.reprovision_requested.as_ref().unwrap().initiator,
        "AdminCli"
    );

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    mh.network_configured(&env).await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    mh.network_configured(&env).await;
    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let dpu = mh.dpu().db_machine(&env.pool).await;

    tracing::info!(
        machine_id = %dpu.id,
        dpu_state = %dpu.current_state(),
        "current DPU state",
    );

    assert!(matches!(
        dpu.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::BootingWithDiscoveryImage { .. }
        }
    ));

    let pxe = host_interface.get_pxe_instructions(host_arch).await;
    assert!(pxe.pxe_script.contains("scout.efi"));

    forge_agent_control(&env, current_instance.inner().machine_id.unwrap()).await;

    // Since DPU reprovisioning is started, we can't allow user to reboot host in between. It
    // should be prevented from cloud itself.
    assert!(
        env.api
            .invoke_instance_power(tonic::Request::new(::rpc::forge::InstancePowerRequest {
                instance_id: tinstance.id.into(),
                apply_updates_on_reboot: true,
                boot_with_custom_ipxe: false,
                operation: 0,
            }))
            .await
            .is_err()
    );

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB,
        })
    );

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Discovery(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Discovery as i32
    );
    mh.dpu().discovery_completed().await;

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::PoweringOffHost)
    );

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Assigned/Reprovision/PoweringOffHost")
    );
    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::PowerDown)
    );

    env.run_machine_state_controller_iteration().await;
    env.run_machine_state_controller_iteration().await;
    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::WaitingForNetworkConfig)
    );

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Assigned/Reprovision/WaitingForNetworkConfig")
    );
    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Noop as i32
    );

    let mut txn = env.pool.txn_begin().await.unwrap();
    let dpu = mh.dpu().db_machine(&mut txn).await;
    let failed_at = Utc::now();
    let deserialized = FailureDetails {
        cause: model::machine::FailureCause::NVMECleanFailed {
            err: "error1".to_string(),
        },
        source: model::machine::FailureSource::Scout,
        failed_at,
    };
    db::machine::update_failure_details(&dpu, &mut txn, deserialized)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Failed {
                details: FailureDetails {
                    cause: model::machine::FailureCause::NVMECleanFailed {
                        err: "error1".to_string()
                    },
                    source: model::machine::FailureSource::Scout,
                    failed_at
                },
                machine_id: dpu.id.into()
            }
        }
    );

    assert!(
        env.api
            .trigger_dpu_reprovisioning(tonic::Request::new(
                ::rpc::forge::DpuReprovisioningRequest {
                    dpu_id: None,
                    machine_id: Some(mh.id.into()),
                    mode: Mode::Restart as i32,
                    initiator: ::rpc::forge::UpdateInitiator::AdminCli as i32,
                    update_firmware: false,
                },
            ))
            .await
            .is_ok()
    );

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB,
        },)
    );

    env.run_machine_state_controller_iteration().await;

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::WaitingForNetworkInstall)
    );

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert!(pxe.pxe_script.contains("internal/aarch64/carbide.efi"));

    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Discovery(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Discovery as i32
    );
    mh.dpu().discovery_completed().await;

    let dpu = mh.dpu().next_iteration_machine(&env).await;
    assert_eq!(
        dpu.current_state(),
        &mh.new_dpu_assigned_reprovision_state(ReprovisionState::PoweringOffHost)
    );

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Assigned/Reprovision/PoweringOffHost")
    );
    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    for state in [
        ReprovisionState::PowerDown,
        ReprovisionState::VerifyFirmareVersions,
        ReprovisionState::WaitingForNetworkConfig,
    ] {
        let dpu = mh.dpu().next_iteration_machine(&env).await;
        assert_eq!(
            dpu.current_state(),
            &mh.new_dpu_assigned_reprovision_state(state)
        );
    }

    let pxe = dpu_interface.get_pxe_instructions(dpu_arch).await;
    assert!(
        pxe.pxe_script
            .contains("Current state: Assigned/Reprovision/WaitingForNetworkConfig")
    );
    assert!(pxe.pxe_script.contains(
        "This state assumes an OS is provisioned and will exit into the OS in 5 seconds."
    ));

    let response = mh.dpu().forge_agent_control().await;
    assert!(matches!(response.action, Some(Action::Noop(_))));
    assert_eq!(
        response.legacy_action,
        rpc::forge::forge_agent_control_response::LegacyAction::Noop as i32
    );
    mh.network_configured(&env).await;

    // Repair host boot setup before returning the assigned host to service.
    let dpu_machine = mh.dpu();
    let dpu = assert_dpu_reprovision_host_boot_repair(
        &env,
        &dpu_machine,
        reprovision_host_boot_repair_states(&mh, ReprovisionHostBootRepairShape::AssignedSingleDpu),
    )
    .await;
    assert!(matches!(
        dpu.current_state(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Ready
        }
    ));

    let pxe = host_interface.get_pxe_instructions(host_arch).await;
    assert!(pxe.pxe_script.contains("exit"));
}

#[crate::sqlx_test]
async fn test_dpu_for_reprovisioning_cannot_restart_if_not_started(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    mh.mark_machine_for_updates().await;

    let dpu = mh.dpu().db_machine(&env.pool).await;

    assert!(dpu.reprovision_requested.is_none(),);

    match env
        .api
        .trigger_dpu_reprovisioning(tonic::Request::new(
            ::rpc::forge::DpuReprovisioningRequest {
                dpu_id: None,
                machine_id: Some(mh.id.into()),
                mode: rpc::forge::dpu_reprovisioning_request::Mode::Restart as i32,
                initiator: ::rpc::forge::UpdateInitiator::AdminCli as i32,
                update_firmware: true,
            },
        ))
        .await
    {
        Ok(_) => panic!("Request to restart provisioning should have failed"),
        Err(e) => {
            assert!(matches!(e.code(), tonic::Code::InvalidArgument));
        }
    }
}

impl<ID: HostMachineIdSubtypeTrait> TestAnyManagedHost<ID> {
    pub(in crate::tests) async fn mark_machine_for_updates(&self) {
        self.api
            .insert_machine_health_report(tonic::Request::new(
                rpc::forge::InsertMachineHealthReportRequest {
                    machine_id: Some(self.id.into()),
                    health_report_entry: Some(rpc::forge::HealthReportEntry {
                        report: Some(
                            health_report::HealthReport {
                                source: "host-update".to_string(),
                                triggered_by: None,
                                observed_at: None,
                                successes: Vec::new(),
                                alerts: vec![health_report::HealthProbeAlert {
                                    id: "HostUpdateInProgress".parse().unwrap(),
                                    target: None,
                                    in_alert_since: None,
                                    message: "Update".to_string(),
                                    tenant_message: None,
                                    classifications: vec![
                                        health_report::HealthAlertClassification::prevent_allocations(),
                                    ],
                                }],
                            }
                            .into(),
                        ),
                        mode: rpc::forge::HealthReportApplyMode::Merge.into(),
                    }),
                },
            ))
            .await
            .unwrap();
    }
}
