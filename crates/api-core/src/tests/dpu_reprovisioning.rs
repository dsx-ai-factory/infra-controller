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
use crate::tests::common::api_fixtures::instance::TestInstance;
use crate::tests::common::api_fixtures::rpc_instance::RpcInstance;
use crate::tests::common::api_fixtures::test_machine::TestMachineInterface;
use crate::tests::common::api_fixtures::test_managed_host::TestAnyManagedHost;
use crate::tests::common::api_fixtures::{
    TestEnv, TestMachine, TestManagedHost, create_managed_host, forge_agent_control,
    update_time_params,
};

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

async fn prepare_terminal_dpu_reprovision(
    env: &TestEnv,
    mh: &TestManagedHost,
) -> Box<model::machine::ManagedHostStateSnapshot> {
    use carbide_uuid::machine::AsMachineId;
    use state_controller::CheckApplied;

    assert!(!mh.dpu_ids.is_empty());
    env.api
        .modify_dpf_state(tonic::Request::new(rpc::forge::ModifyDpfStateRequest {
            machine_id: Some(mh.id.into()),
            dpf_enabled: false,
        }))
        .await
        .expect("fixture should disable DPF");
    mh.network_configured(env).await;

    let mut txn = env.db_txn().await;
    let previous = mh.snapshot(&mut txn).await;
    // Mark earlier reboot receipts verified so the generic restart check
    // cannot preempt the terminal reprovision operation.
    for (id, receipt) in std::iter::once((
        mh.id.to_machine_id(),
        previous.host_snapshot.status.last_reboot_requested,
    ))
    .chain(
        previous
            .dpu_snapshots
            .iter()
            .map(|dpu| (dpu.id.to_machine_id(), dpu.status.last_reboot_requested)),
    ) {
        if let Some(receipt) = receipt
            && receipt.restart_verified == Some(false)
        {
            db::machine::update_restart_verification_status(&id, receipt, Some(true), 0, &mut txn)
                .await
                .expect("fixture should verify its preceding reboot")
                .check_applied()
                .expect("fixture reboot receipt should still match");
        }
    }
    for dpu_id in &mh.dpu_ids {
        db::machine::trigger_dpu_reprovisioning_request(dpu_id, txn.as_mut(), "AdminCli", true)
            .await
            .expect("fixture should request DPU reprovisioning");
        db::machine::update_dpu_reprovision_start_time(dpu_id, txn.as_mut())
            .await
            .expect("fixture should start DPU reprovisioning");
        db::machine::approve_dpu_reprovision_request(dpu_id, txn.as_mut())
            .await
            .expect("fixture should approve DPU reprovisioning");
    }
    // Restart detection compares the request time with the state token.
    // Persist the terminal state after every request timestamp is set.
    db::machine::update_state(
        txn.as_mut(),
        &mh.id.into(),
        &mh.new_dpu_reprovision_state(ReprovisionState::RebootHost),
    )
    .await
    .expect("fixture should enter RebootHost");
    sqlx::query("UPDATE machines SET controller_state_outcome = NULL WHERE id = $1")
        .bind(mh.id)
        .execute(txn.as_mut())
        .await
        .expect("fixture should clear its preceding controller outcome");
    let snapshot = mh.snapshot(&mut txn).await;
    txn.commit().await.unwrap();

    let request = snapshot.dpu_snapshots[0]
        .reprovision_requested
        .as_ref()
        .expect("fixture should retain its complete reprovision request");
    for timestamp in [
        request.requested_at,
        request
            .started_at
            .expect("fixture request should be started"),
        request.restart_reprovision_requested_at,
    ] {
        assert!(timestamp < snapshot.host_snapshot.state.version.timestamp());
    }
    snapshot
}

/// Runs terminal reprovision against a public DPF update in both queue orders.
/// Request removal, successor state, and reboot bookkeeping must commit together
/// without repeating the accepted reboot while database completion waits.
#[crate::sqlx_test]
async fn terminal_reprovision_and_dpf_updates_do_not_deadlock(pool: sqlx::PgPool) {
    use carbide_uuid::machine::AsMachineId;
    use db::state_history::{StateHistoryTableId, find_by_object_ids};
    use futures_util::future::maybe_done;
    use model::controller_outcome::PersistentStateHandlerOutcome;
    use model::machine::Dpf;
    use tokio::time::{Duration as TimeoutDuration, timeout};

    use crate::tests::common::postgres::wait_for_blocked_query;
    use crate::tests::machine_states::{
        gate_controller_machine_write, remove_controller_machine_write_gate,
    };

    const RECEIPT_UPDATE: &str =
        "UPDATE machines SET last_reboot_requested=$1 WHERE id=$2 RETURNING id";

    const ISOLATED_HOST_WAIT: &str = "SELECT id FROM machines WHERE id = $1 FOR UPDATE";

    Box::pin(async move {
        let env = create_test_env(pool).await;
        let mh = create_managed_host(&env).await;
        assert_eq!(mh.dpu_ids.len(), 1);
        let machine_ids = [mh.id.to_machine_id(), mh.dpu_ids[0].to_machine_id()];
        let terminal_state = mh.new_dpu_reprovision_state(ReprovisionState::RebootHost);
        let successor = ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: false,
            },
        };

        for (case, dpf_first) in [
            ("terminal admitted, public DPF waits", false),
            ("public DPF before isolated terminal wait", true),
        ] {
            let before = prepare_terminal_dpu_reprovision(&env, &mh).await;
            let mut txn = env.db_txn().await;
            let history_before =
                find_by_object_ids(txn.as_mut(), StateHistoryTableId::Machine, &machine_ids)
                    .await
                    .expect("fixture state history should be readable");
            txn.commit().await.unwrap();

            let request = before.dpu_snapshots[0]
                .reprovision_requested
                .as_ref()
                .expect("fixture should retain its complete reprovision request");
            assert_eq!(request.initiator, "AdminCli", "{case}");
            assert!(request.update_firmware, "{case}");
            assert!(request.user_approval_received, "{case}");
            for timestamp in [
                request.requested_at,
                request.started_at.expect("fixture request should be started"),
                request.restart_reprovision_requested_at,
            ] {
                assert!(
                    timestamp < before.host_snapshot.state.version.timestamp(),
                    "{case}"
                );
            }
            assert_eq!(before.host_snapshot.state.value, terminal_state, "{case}");
            assert_eq!(before.dpu_snapshots[0].state.value, terminal_state, "{case}");
            assert_eq!(
                before.dpu_snapshots[0].state.version,
                before.host_snapshot.state.version,
                "{case}"
            );
            assert!(
                before.host_snapshot.controller_state_outcome.is_none(),
                "{case}"
            );
            let host_endpoint = before.host_snapshot.bmc_addr().unwrap().ip().to_string();
            env.redfish_sim
                .set_power_state(&host_endpoint, libredfish::PowerState::On);
            let redfish_timepoint = env.redfish_sim.timepoint();
            let operation_started_at = Utc::now();

            let mut gate = if dpf_first {
                let mut gate = env.pool.begin().await.unwrap();
                db::machine::lock_by_id_for_update(gate.as_mut(), &machine_ids[0])
                    .await
                    .expect("fixture should lock its host");
                gate
            } else {
                gate_controller_machine_write(&env.pool, machine_ids[0])
                    .await
                    .expect("fixture should gate its admitted host receipt")
            };
            let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(gate.as_mut())
                .await
                .unwrap();
            // `maybe_done` retains either result if it finishes during a failed
            // readiness check. Both real futures must still be joined.
            let iteration = maybe_done(env.run_machine_state_controller_iteration_no_requeue());
            let update = maybe_done(env.api.modify_dpf_state(tonic::Request::new(
                rpc::forge::ModifyDpfStateRequest {
                    machine_id: Some(mh.id.into()),
                    dpf_enabled: true,
                },
            )));
            tokio::pin!(iteration, update);
            let mut completion_pid = None;
            let mut update_pid = None;
            let mut completion_query = None;
            let readiness = timeout(TimeoutDuration::from_secs(25), async {
                if dpf_first {
                    update_pid = Some(tokio::select! {
                        () = &mut update => return Err(format!(
                            "DPF update passed the host gate: {:?}", update.as_mut().output_mut()
                        )),
                        pid = wait_for_blocked_query(&env.pool, gate_pid, "UPDATE machines set dpf =") => pid,
                    });
                    let pid = tokio::select! {
                        () = &mut update => return Err(format!(
                            "DPF update passed the host gate: {:?}", update.as_mut().output_mut()
                        )),
                        () = &mut iteration => return Err("controller did not reach terminal completion".to_string()),
                        pid = wait_for_blocked_query(&env.pool, update_pid.unwrap(), ISOLATED_HOST_WAIT) => pid,
                    };
                    completion_pid = Some(pid);
                    completion_query = Some(ISOLATED_HOST_WAIT);
                } else {
                    let pid = tokio::select! {
                        () = &mut iteration => return Err("controller did not reach its admitted receipt write".to_string()),
                        pid = wait_for_blocked_query(&env.pool, gate_pid, RECEIPT_UPDATE) => pid,
                    };
                    completion_pid = Some(pid);
                    completion_query = Some(RECEIPT_UPDATE);
                    update_pid = Some(tokio::select! {
                        () = &mut iteration => return Err("controller passed its receipt gate".to_string()),
                        () = &mut update => return Err(format!(
                            "DPF update passed the host gate: {:?}", update.as_mut().output_mut()
                        )),
                        pid = wait_for_blocked_query(&env.pool, pid, "UPDATE machines set dpf =") => pid,
                    });
                }
                Ok::<(), String>(())
            })
            .await
            .unwrap_or_else(|error| Err(format!("terminal lock readiness timed out: {error}")));
            tracing::info!(
                case,
                ?gate_pid,
                ?completion_pid,
                ?update_pid,
                ?completion_query,
                "Observed terminal reprovision lock ordering"
            );

            let accepted_actions = env
                .redfish_sim
                .actions_since(&redfish_timepoint)
                .all_hosts();
            let mut txn = env.db_txn().await;
            let waiting = mh.snapshot(&mut txn).await;
            let waiting_history =
                find_by_object_ids(txn.as_mut(), StateHistoryTableId::Machine, &machine_ids).await;
            txn.commit().await.unwrap();
            let history_released = if dpf_first {
                Some(db::machine::try_lock_machine_state_history(gate.as_mut(), &machine_ids[0]).await)
            } else {
                None
            };
            let gate_release = gate.commit().await;

            let completion_timed_out = {
                let joined = async { tokio::join!(&mut iteration, &mut update) };
                tokio::pin!(joined);
                if timeout(TimeoutDuration::from_secs(30), &mut joined)
                    .await
                    .is_ok()
                {
                    false
                } else {
                    // Failure cleanup only: cancel the two observed writers in
                    // this private database, then let the controller join its
                    // children before reporting the original failure.
                    let mut cancellation_results = Vec::new();
                    for pid in completion_pid.into_iter().chain(update_pid) {
                        cancellation_results.push((
                            pid,
                            sqlx::query_scalar::<_, bool>("SELECT pg_cancel_backend($1)")
                                .bind(pid)
                                .fetch_one(&env.pool)
                                .await,
                        ));
                    }
                    timeout(TimeoutDuration::from_secs(30), &mut joined)
                        .await
                        .unwrap_or_else(|error| {
                            panic!(
                                "{case}: writer cleanup did not settle: {error}; readiness: {readiness:?}; cancellations: {cancellation_results:?}"
                            )
                        });
                    true
                }
            };
            let trigger_cleanup = if dpf_first {
                Ok(())
            } else {
                remove_controller_machine_write_gate(&env.pool).await
            };
            let update_result = update
                .as_mut()
                .take_output()
                .expect("DPF future should be joined");
            assert!(
                !completion_timed_out,
                "{case}: terminal completion exceeded 30s; readiness: {readiness:?}; DPF: {update_result:?}"
            );
            gate_release.expect("database gate should release");
            if let Some(released) = history_released {
                assert!(released.expect("probe host history"), "isolated host wait must release history");
            }
            readiness.unwrap_or_else(|error| panic!("{case}: {error}"));
            trigger_cleanup.expect("joined terminal row should remove its test trigger");
            let operation_completed_at = Utc::now();
            update_result.unwrap_or_else(|error| panic!("{case}: public DPF update failed: {error}"));

            assert_eq!(
                accepted_actions,
                vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)],
                "{case}: terminal host reboot must be accepted before database completion"
            );
            assert_eq!(
                env.redfish_sim
                    .actions_since(&redfish_timepoint)
                    .all_hosts(),
                accepted_actions,
                "{case}: completion must retain the accepted reboot"
            );
            assert_eq!(
                env.redfish_sim
                    .actions_since(&redfish_timepoint)
                    .for_host(&host_endpoint),
                accepted_actions,
                "{case}: the accepted reboot must target the host"
            );
            assert_eq!(
                serde_json::to_value(waiting_history.expect("paused history should be readable")).unwrap(),
                serde_json::to_value(&history_before).unwrap(),
                "{case}: terminal history must remain invisible before commit"
            );
            for (waiting_state, previous_state) in [
                (&waiting.host_snapshot.state, &before.host_snapshot.state),
                (&waiting.dpu_snapshots[0].state, &before.dpu_snapshots[0].state),
            ] {
                assert_eq!(waiting_state.value, previous_state.value, "{case}");
                assert_eq!(waiting_state.version, previous_state.version, "{case}");
            }
            assert_eq!(
                waiting.dpu_snapshots[0].reprovision_requested.as_ref(),
                Some(request),
                "{case}: the exact completed request remains visible until commit"
            );
            assert_eq!(
                waiting.host_snapshot.status.last_reboot_requested,
                before.host_snapshot.status.last_reboot_requested,
                "{case}: accepted reboot metadata must commit with terminal state"
            );
            assert!(
                waiting.host_snapshot.controller_state_outcome.is_none(),
                "{case}"
            );
            assert_eq!(
                waiting.host_snapshot.config.dpf,
                before.host_snapshot.config.dpf,
                "{case}"
            );
            assert_eq!(
                waiting.dpu_snapshots[0].config.dpf,
                before.dpu_snapshots[0].config.dpf,
                "{case}"
            );

            let mut txn = env.db_txn().await;
            let after = mh.snapshot(&mut txn).await;
            let next_version = after.host_snapshot.state.version;
            assert_eq!(
                after.host_snapshot.state.value,
                successor,
                "{case}: controller failures must not look like a completed iteration: {:?}",
                after.host_snapshot.controller_state_outcome
            );
            assert_eq!(
                next_version.version_nr(),
                before.host_snapshot.state.version.version_nr() + 1,
                "{case}"
            );
            assert_eq!(after.dpu_snapshots.len(), 1, "{case}");
            let dpu = &after.dpu_snapshots[0];
            assert_eq!(dpu.id, mh.dpu_ids[0], "{case}");
            assert_eq!(dpu.state.value, successor, "{case}");
            assert_eq!(dpu.state.version, next_version, "{case}");
            assert_eq!(
                dpu.state.version.version_nr(),
                before.dpu_snapshots[0].state.version.version_nr() + 1,
                "{case}"
            );
            assert!(
                dpu.reprovision_requested.is_none(),
                "{case}: the captured completed request must be cleared"
            );
            assert!(
                matches!(
                    after.host_snapshot.controller_state_outcome,
                    Some(PersistentStateHandlerOutcome::Transition { .. })
                ),
                "{case}: terminal state and a new Transition must commit together: {:?}",
                after.host_snapshot.controller_state_outcome
            );
            assert_eq!(
                after.host_snapshot.config.dpf,
                Dpf {
                    enabled: true,
                    ..before.host_snapshot.config.dpf.clone()
                },
                "{case}"
            );
            assert_eq!(
                dpu.config.dpf,
                Dpf {
                    enabled: true,
                    ..before.dpu_snapshots[0].config.dpf.clone()
                },
                "{case}"
            );
            assert_eq!(
                dpu.status.last_reboot_requested,
                before.dpu_snapshots[0].status.last_reboot_requested,
                "{case}: ForceRestart of the host must preserve the DPU receipt"
            );

            let receipt = after
                .host_snapshot
                .status
                .last_reboot_requested
                .expect("terminal host reboot should persist its receipt");
            assert_eq!(receipt.mode, MachineLastRebootRequestedMode::Reboot, "{case}");
            assert_eq!(receipt.restart_verified, Some(false), "{case}");
            assert_eq!(receipt.verification_attempts, Some(0), "{case}");
            assert!(
                receipt.time >= operation_started_at && receipt.time <= operation_completed_at,
                "{case}: reboot receipt must belong to the observed invocation: {receipt:?}"
            );
            if let Some(previous_receipt) = before.host_snapshot.status.last_reboot_requested {
                assert!(
                    receipt.time > previous_receipt.time,
                    "{case}: terminal completion must record a new accepted reboot"
                );
            }

            let history_after =
                find_by_object_ids(txn.as_mut(), StateHistoryTableId::Machine, &machine_ids)
                    .await
                    .expect("completed state history should be readable");
            for id in &machine_ids {
                let previous = &history_before[&id.to_string()];
                let current = &history_after[&id.to_string()];
                assert_eq!(current.len(), previous.len() + 1, "{case}: {id}");
                assert_eq!(
                    serde_json::to_value(&current[..previous.len()]).unwrap(),
                    serde_json::to_value(previous).unwrap(),
                    "{case}: {id}: retained history must remain exact"
                );
                let latest = current.last().unwrap();
                assert_eq!(latest.state_version, next_version, "{case}: {id}");
                assert_eq!(
                    serde_json::from_str::<ManagedHostState>(&latest.state).unwrap(),
                    successor,
                    "{case}: {id}"
                );
            }
            txn.commit().await.unwrap();
        }
    })
    .await;
}

/// A DPU row wait must release the attempted cohort while the same invocation
/// keeps its accepted host reboot and commits the terminal transition.
#[crate::sqlx_test]
async fn terminal_reprovision_releases_locks_while_retaining_accepted_reboot(pool: sqlx::PgPool) {
    use carbide_uuid::machine::{AsMachineId, MachineInterfaceId};
    use db::state_history::{StateHistoryTableId, find_by_object_ids};
    use futures_util::future::maybe_done;
    use model::controller_outcome::PersistentStateHandlerOutcome;
    use model::machine::{HostReprovisionRequest, HostReprovisionState};
    use tokio::time::{Duration as TimeoutDuration, timeout};

    use crate::tests::common::postgres::wait_for_blocked_query;

    Box::pin(async move {
        let env = create_test_env(pool).await;
        let mh = create_managed_host(&env).await;
        let segment_id = env.create_vpc_and_tenant_segment().await;
        let instance = mh
            .instance_builer(&env)
            .single_interface_network_config(segment_id)
            .build()
            .await;
        prepare_terminal_dpu_reprovision(&env, &mh).await;
        let machine_ids = [mh.id.to_machine_id(), mh.dpu_ids[0].to_machine_id()];
        let mut txn = env.db_txn().await;
        let terminal_state = mh.new_dpu_assigned_reprovision_state(ReprovisionState::RebootHost);
        db::machine::update_state(txn.as_mut(), &mh.id.into(), &terminal_state)
            .await
            .expect("allocated fixture enters terminal DPU reprovision");
        let repeated_interface: MachineInterfaceId = sqlx::query_scalar(
            "INSERT INTO machine_interfaces
                 (machine_id, attached_dpu_machine_id, association_type, segment_id,
                  mac_address, primary_interface, hostname, interface_type)
             SELECT machine_id, attached_dpu_machine_id, association_type, segment_id,
                    '02:00:53:33:00:01'::macaddr, false, 'terminal-repeated', interface_type
             FROM machine_interfaces
             WHERE machine_id = $1 AND attached_dpu_machine_id = $2
               AND interface_type = 'Data'
             ORDER BY id LIMIT 1 RETURNING id",
        )
        .bind(mh.id)
        .bind(mh.dpu_ids[0])
        .fetch_one(txn.as_mut())
        .await
        .expect("the same DPU has a second nonprimary data attachment");
        let before = mh.snapshot(&mut txn).await;
        assert_eq!(before.dpu_snapshots.len(), 2);
        assert!(before.dpu_snapshots.iter().all(|dpu| dpu.id == mh.dpu_ids[0]));
        assert!(before.host_snapshot.status.interfaces.iter().any(|interface|
            interface.id == repeated_interface && !interface.primary_interface));
        assert!(before.host_snapshot.host_reprovision_requested.is_none());
        assert_eq!(before.host_snapshot.state.value, terminal_state);
        assert_eq!(before.instance.as_ref().unwrap().id, instance.id);
        let history_before =
            find_by_object_ids(txn.as_mut(), StateHistoryTableId::Machine, &machine_ids)
                .await
                .unwrap();
        let expected_interfaces = sqlx::query_scalar::<_, MachineInterfaceId>(
            "SELECT id FROM machine_interfaces WHERE machine_id = $1 ORDER BY id",
        )
        .bind(mh.id)
        .fetch_all(txn.as_mut())
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let host_endpoint = before.host_snapshot.bmc_addr().unwrap().ip().to_string();
        env.redfish_sim
            .set_power_state(&host_endpoint, libredfish::PowerState::On);
        let redfish_timepoint = env.redfish_sim.timepoint();
        let operation_started_at = Utc::now();

        let mut gate = env.db_txn().await;
        db::machine::lock_by_id_for_update(gate.as_mut(), &machine_ids[1])
            .await
            .unwrap();
        let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await
            .unwrap();
        let iteration = maybe_done(env.run_machine_state_controller_iteration_no_requeue());
        tokio::pin!(iteration);
        let readiness = timeout(TimeoutDuration::from_secs(25), async {
            tokio::select! {
                () = &mut iteration => Err("controller finished before its isolated DPU wait".to_string()),
                pid = wait_for_blocked_query(
                    &env.pool,
                    gate_pid,
                    "SELECT id FROM machines WHERE id = $1 FOR UPDATE",
                ) => Ok(pid),
            }
        })
        .await
        .unwrap_or_else(|error| Err(format!("isolated DPU wait timed out: {error}")));
        let completion_pid = readiness.as_ref().ok().copied();
        let accepted_actions = env
            .redfish_sim
            .actions_since(&redfish_timepoint)
            .all_hosts();

        // The DPU is the last row attempted in this one-DPU cohort. Its wait
        // must hold none of the host, interface, or history locks visited first.
        // Retain probe errors until the gate is released and children are joined.
        let mut probes = db::Transaction::begin_inner(gate.as_mut()).await.unwrap();
        let host_probe = sqlx::query("SELECT id FROM machines WHERE id = $1 FOR UPDATE NOWAIT")
            .bind(mh.id)
            .execute(probes.as_mut())
            .await;
        let interface_probe = sqlx::query_scalar::<_, MachineInterfaceId>(
            "SELECT id FROM machine_interfaces WHERE machine_id = $1 ORDER BY id FOR UPDATE NOWAIT",
        )
        .bind(mh.id)
        .fetch_all(probes.as_mut())
        .await;
        let mut history_probes = Vec::new();
        for id in machine_ids {
            let acquired =
                db::machine::try_lock_machine_state_history(probes.as_mut(), &id).await;
            history_probes.push((id, acquired));
        }
        let probe_release = probes.rollback().await;
        // Public Host Set must commit while only the DPU gate remains held.
        // Completion then chooses its successor from that committed request.
        let request_write = timeout(
            TimeoutDuration::from_secs(25),
            env.api.trigger_host_reprovisioning(tonic::Request::new(
                rpc::forge::HostReprovisioningRequest {
                    machine_id: Some(mh.id),
                    mode: rpc::forge::host_reprovisioning_request::Mode::Set as i32,
                    initiator: rpc::forge::UpdateInitiator::AdminCli as i32,
                },
            )),
        )
        .await;
        let written_request: Result<
            (config_version::ConfigVersion, sqlx::types::Json<HostReprovisionRequest>),
            sqlx::Error,
        > = sqlx::query_as(
            "SELECT controller_state_version, host_reprovisioning_requested
             FROM machines WHERE id = $1",
        )
        .bind(mh.id)
        .fetch_one(&env.pool)
        .await;
        let mut txn = env.db_txn().await;
        let waiting = mh.snapshot(&mut txn).await;
        txn.commit().await.unwrap();
        let gate_release = gate.commit().await;

        let completion_timed_out = if timeout(TimeoutDuration::from_secs(30), &mut iteration)
            .await
            .is_ok()
        {
            false
        } else {
            let mut cancellation = None;
            if let Some(pid) = completion_pid {
                cancellation = Some(
                    sqlx::query_scalar::<_, bool>("SELECT pg_cancel_backend($1)")
                        .bind(pid)
                        .fetch_one(&env.pool)
                        .await,
                );
            }
            timeout(TimeoutDuration::from_secs(30), &mut iteration)
                .await
                .unwrap_or_else(|error| {
                    panic!("controller cleanup did not settle: {error}; readiness: {readiness:?}; cancellation: {cancellation:?}")
                });
            true
        };
        let operation_completed_at = Utc::now();
        assert!(
            !completion_timed_out,
            "terminal completion exceeded 30s: {readiness:?}"
        );
        gate_release.expect("DPU gate and retained probes should release");
        readiness.unwrap_or_else(|error| panic!("{error}"));
        host_probe.expect("isolated DPU wait must release the host row");
        assert_eq!(
            interface_probe.expect("isolated DPU wait must release every host interface"),
            expected_interfaces
        );
        for (id, acquired) in history_probes {
            assert!(
                acquired.unwrap(),
                "isolated DPU wait must release history for {id}"
            );
        }
        probe_release.expect("release the prefix probes before public Host Set");
        request_write.expect("public Host Set must finish while the DPU gate is held")
            .expect("public Host Set stores its request");
        let (request_version, sqlx::types::Json(written_request)) =
            written_request.expect("read the committed public Host Set request");
        assert_eq!(request_version, before.host_snapshot.state.version);
        assert_eq!(written_request.initiator, "AdminCli");
        assert!(written_request.started_at.is_none());
        assert!(!written_request.user_approval_received);
        assert_eq!(written_request.request_reset, Some(false));
        assert!(
            written_request.requested_at >= operation_started_at
                && written_request.requested_at <= operation_completed_at
        );
        assert_eq!(
            accepted_actions,
            vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)]
        );
        assert_eq!(
            env.redfish_sim
                .actions_since(&redfish_timepoint)
                .all_hosts(),
            accepted_actions,
            "database retries must retain the accepted reboot"
        );
        assert_eq!(
            env.redfish_sim
                .actions_since(&redfish_timepoint)
                .for_host(&host_endpoint),
            accepted_actions
        );
        assert_eq!(
            waiting.dpu_snapshots[0].reprovision_requested,
            before.dpu_snapshots[0].reprovision_requested
        );
        assert_eq!(
            waiting.host_snapshot.status.last_reboot_requested,
            before.host_snapshot.status.last_reboot_requested
        );
        assert_eq!(
            serde_json::to_value(&waiting.host_snapshot.host_reprovision_requested).unwrap(),
            serde_json::to_value(Some(&written_request)).unwrap()
        );
        assert_eq!(waiting.host_snapshot.state.value, terminal_state);
        assert_eq!(
            waiting.host_snapshot.state.version,
            before.host_snapshot.state.version
        );

        let mut txn = env.db_txn().await;
        let after = mh.snapshot(&mut txn).await;
        let successor = ManagedHostState::Assigned {
            instance_state: InstanceState::HostReprovision {
                reprovision_state: HostReprovisionState::CheckingFirmwareV2 {
                    firmware_type: None,
                    firmware_number: None,
                },
            },
        };
        assert_eq!(
            serde_json::to_value(&after.host_snapshot.host_reprovision_requested).unwrap(),
            serde_json::to_value(Some(&written_request)).unwrap(),
            "terminal completion must retain the fresh Host Set request"
        );
        let retained_instance = after.instance.as_ref().expect("allocated Instance remains");
        assert_eq!(retained_instance.id, instance.id);
        assert_eq!(&retained_instance.machine_id, mh.id.as_host_machine_id());
        assert!(retained_instance.deleted.is_none());
        let next_version = after.host_snapshot.state.version;
        assert_eq!(
            after.host_snapshot.state.value,
            successor,
            "{:?}",
            after.host_snapshot.controller_state_outcome
        );
        assert_eq!(
            next_version.version_nr(),
            before.host_snapshot.state.version.version_nr() + 1
        );
        assert_eq!(after.dpu_snapshots.len(), 2);
        assert!(after.dpu_snapshots.iter().all(|dpu|
            dpu.id == mh.dpu_ids[0]
                && dpu.state.value == successor
                && dpu.state.version == next_version
                && dpu.reprovision_requested.is_none()));
        let dpu = &after.dpu_snapshots[0];
        assert_eq!(dpu.id, mh.dpu_ids[0]);
        assert_eq!(dpu.state.value, successor);
        assert_eq!(dpu.state.version, next_version);
        assert_eq!(
            dpu.state.version.version_nr(),
            before.dpu_snapshots[0].state.version.version_nr() + 1
        );
        assert!(dpu.reprovision_requested.is_none());
        assert!(matches!(
            after.host_snapshot.controller_state_outcome,
            Some(PersistentStateHandlerOutcome::Transition { .. })
        ));
        assert_eq!(
            dpu.status.last_reboot_requested,
            before.dpu_snapshots[0].status.last_reboot_requested
        );
        let receipt = after.host_snapshot.status.last_reboot_requested.unwrap();
        assert_eq!(receipt.mode, MachineLastRebootRequestedMode::Reboot);
        assert_eq!(receipt.restart_verified, Some(false));
        assert_eq!(receipt.verification_attempts, Some(0));
        assert!(receipt.time >= operation_started_at && receipt.time <= operation_completed_at);
        if let Some(previous) = before.host_snapshot.status.last_reboot_requested {
            assert!(receipt.time > previous.time);
        }
        let history_after =
            find_by_object_ids(txn.as_mut(), StateHistoryTableId::Machine, &machine_ids)
                .await
                .unwrap();
        for id in machine_ids {
            let previous = &history_before[&id.to_string()];
            let current = &history_after[&id.to_string()];
            assert_eq!(current.len(), previous.len() + 1, "{id}");
            assert_eq!(
                serde_json::to_value(&current[..previous.len()]).unwrap(),
                serde_json::to_value(previous).unwrap(),
                "{id}"
            );
            let latest = current.last().unwrap();
            assert_eq!(latest.state_version, next_version, "{id}");
            assert_eq!(
                serde_json::from_str::<ManagedHostState>(&latest.state).unwrap(),
                successor,
                "{id}"
            );
        }
        txn.commit().await.unwrap();
    })
    .await;
}

/// All captured requests authorize completion, including a sibling whose
/// request keeps the same timestamps but changes its firmware intent.
#[crate::sqlx_test]
async fn terminal_completion_rejects_changed_sibling_request_identity(pool: sqlx::PgPool) {
    use carbide_machine_controller::metrics::MachineMetrics;
    use state_controller::db_write_batch::DbWriteBatch;
    use state_controller::state_handler::{StateHandler, StateHandlerContext, StateHandlerError};

    let env = create_test_env(pool).await;
    let host = create_managed_host_multi_dpu(&env, 2).await;
    host.mark_machine_for_updates().await;
    let mut captured = prepare_terminal_dpu_reprovision(&env, &host).await;
    let selected_id = host.dpu_ids[0];
    // Admission must accept the same distinct set in either caller order.
    // Check this before changing a request so a spurious stale-set rejection
    // cannot make the later request-identity assertion pass.
    let mut reversed_ids = host.dpu_ids.clone();
    reversed_ids.sort_unstable();
    reversed_ids.reverse();
    let mut admission = env.db_txn().await;
    assert_eq!(
        db::machine::try_prepare_managed_host_transition(
            admission.as_mut(),
            &host.id.into(),
            captured.host_snapshot.state.version,
            &reversed_ids,
        )
        .await
        .unwrap(),
        db::machine::ManagedHostTransitionAdmission::Acquired
    );
    admission.rollback().await.unwrap();
    let sibling = captured
        .dpu_snapshots
        .iter()
        .find(|dpu| dpu.id != selected_id)
        .unwrap();
    let sibling_id = sibling.id;
    let mut replacement = sibling.reprovision_requested.clone().unwrap();
    replacement.update_firmware = !replacement.update_firmware;
    let machine_ids: [carbide_uuid::machine::MachineId; 3] =
        [host.id.into(), selected_id.into(), sibling_id.into()];
    sqlx::query("UPDATE machines SET reprovisioning_requested = $2 WHERE id = $1")
        .bind(sibling_id)
        .bind(sqlx::types::Json(&replacement))
        .execute(&env.pool)
        .await
        .unwrap();
    let before = db::state_history::find_by_object_ids(
        &mut env.db_reader(),
        db::state_history::StateHistoryTableId::Machine,
        &machine_ids,
    )
    .await
    .unwrap();
    let endpoint = captured.host_snapshot.bmc_addr().unwrap().ip().to_string();
    env.redfish_sim
        .set_power_state(&endpoint, libredfish::PowerState::On);
    let checkpoint = env.redfish_sim.timepoint();
    let mut services = env.machine_state_handler_services();
    let mut metrics = MachineMetrics::default();
    let mut writes = DbWriteBatch::new();
    let mut ctx = StateHandlerContext {
        deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(30),
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut writes,
    };
    let state = captured.managed_state.clone();
    let outcome = env
        .machine_state_handler
        .handle_object_state(&host.id.into(), &mut captured, &state, &mut ctx)
        .await;
    assert!(matches!(
        outcome,
        Err(StateHandlerError::IterationInvalidated { .. })
    ));
    drop(writes);
    let mut txn = env.db_txn().await;
    let after = host.snapshot(&mut txn).await;
    assert_eq!(
        after.host_snapshot.state.value,
        captured.host_snapshot.state.value
    );
    assert_eq!(
        after.host_snapshot.state.version,
        captured.host_snapshot.state.version
    );
    for dpu in &after.dpu_snapshots {
        let original = captured
            .dpu_snapshots
            .iter()
            .find(|old| old.id == dpu.id)
            .unwrap();
        let expected = if dpu.id == sibling_id {
            Some(&replacement)
        } else {
            original.reprovision_requested.as_ref()
        };
        assert_eq!(dpu.reprovision_requested.as_ref(), expected);
        assert_eq!(dpu.state.value, original.state.value);
        assert_eq!(dpu.state.version, original.state.version);
    }
    let after_history = db::state_history::find_by_object_ids(
        txn.as_mut(),
        db::state_history::StateHistoryTableId::Machine,
        &machine_ids,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    assert_eq!(
        serde_json::to_value(after_history).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    assert_eq!(
        env.redfish_sim.actions_since(&checkpoint).all_hosts(),
        vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)]
    );
}

/// Restart changes can revoke completion without changing the host token or
/// original request time. The winning full request and state must survive.
#[crate::sqlx_test]
async fn terminal_reprovision_rejects_restart_requested_while_completion_waits(pool: sqlx::PgPool) {
    use carbide_machine_controller::metrics::MachineMetrics;
    use carbide_uuid::machine::{AsMachineId, HostMachineId};
    use db::state_history::{StateHistoryTableId, find_by_object_ids};
    use futures_util::future::maybe_done;
    use state_controller::db_write_batch::DbWriteBatch;
    use state_controller::state_handler::{StateHandler, StateHandlerContext, StateHandlerError};
    use tokio::time::{Duration as TimeoutDuration, timeout};

    use crate::tests::common::postgres::wait_for_blocked_query;

    Box::pin(async move {
        let env = create_test_env(pool).await;
        let mh = create_managed_host(&env).await;
        mh.mark_machine_for_updates().await;
        let before = prepare_terminal_dpu_reprovision(&env, &mh).await;
        let captured_request = before.dpu_snapshots[0]
            .reprovision_requested
            .clone()
            .unwrap();
        let machine_ids = [mh.id.to_machine_id(), mh.dpu_ids[0].to_machine_id()];
        let mut txn = env.db_txn().await;
        let history_before =
            find_by_object_ids(txn.as_mut(), StateHistoryTableId::Machine, &machine_ids)
                .await
                .unwrap();
        txn.commit().await.unwrap();
        let host_endpoint = before.host_snapshot.bmc_addr().unwrap().ip().to_string();
        env.redfish_sim
            .set_power_state(&host_endpoint, libredfish::PowerState::On);
        let redfish_timepoint = env.redfish_sim.timepoint();

        let mut gate = env.db_txn().await;
        db::machine::lock_machine_state_history(gate.as_mut(), &machine_ids[1])
            .await
            .unwrap();
        let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await
            .unwrap();
        let host_id: HostMachineId = mh.id.into();
        let mut snapshot = before.clone();
        let captured_state = snapshot.managed_state.clone();
        let mut services = env.machine_state_handler_services();
        let mut metrics = MachineMetrics::default();
        let mut pending_db_writes = DbWriteBatch::new();
        let (result, readiness, accepted_actions, winning, winning_history) = {
            let mut ctx = StateHandlerContext {
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(30),
                services: &mut services,
                metrics: &mut metrics,
                pending_db_writes: &mut pending_db_writes,
            };
            let attempt = maybe_done(env.machine_state_handler.handle_object_state(
                &host_id,
                &mut snapshot,
                &captured_state,
                &mut ctx,
            ));
            tokio::pin!(attempt);
            let readiness = timeout(TimeoutDuration::from_secs(25), async {
                tokio::select! {
                    () = &mut attempt => Err("handler finished before its isolated DPU wait".to_string()),
                    pid = wait_for_blocked_query(
                        &env.pool,
                        gate_pid,
                        "SELECT pg_advisory_xact_lock",
                    ) => Ok(pid),
                }
            })
            .await
            .unwrap_or_else(|error| Err(format!("isolated DPU wait timed out: {error}")));
            let completion_pid = readiness.as_ref().ok().copied();
            let accepted_actions = env
                .redfish_sim
                .actions_since(&redfish_timepoint)
                .all_hosts();

            // Completion released its whole prefix before this history wait.
            // Public Restart can replace only the restart timestamp and commit.
            let restart = timeout(TimeoutDuration::from_secs(25), env.api.trigger_dpu_reprovisioning(tonic::Request::new(
                rpc::forge::DpuReprovisioningRequest {
                    machine_id: Some(mh.id.into()),
                    mode: Mode::Restart as i32,
                    update_firmware: captured_request.update_firmware,
                    ..Default::default()
                },
            ))).await;
            let winning = mh.snapshot(&mut gate).await;
            let winning_history =
                find_by_object_ids(gate.as_mut(), StateHistoryTableId::Machine, &machine_ids)
                    .await
                    .unwrap();
            let gate_release = gate.commit().await;
            let completion_timed_out = if timeout(TimeoutDuration::from_secs(30), &mut attempt)
                .await
                .is_ok()
            {
                false
            } else {
                let mut cancellation = None;
                if let Some(pid) = completion_pid {
                    cancellation = Some(
                        sqlx::query_scalar::<_, bool>("SELECT pg_cancel_backend($1)")
                            .bind(pid)
                            .fetch_one(&env.pool)
                            .await,
                    );
                }
                timeout(TimeoutDuration::from_secs(30), &mut attempt)
                    .await
                    .unwrap_or_else(|error| {
                        panic!("handler cleanup did not settle: {error}; readiness: {readiness:?}; cancellation: {cancellation:?}")
                    });
                true
            };
            let result = attempt
                .as_mut()
                .take_output()
                .expect("handler should be joined")
                .map(|outcome| outcome.to_string());
            assert!(
                !completion_timed_out,
                "terminal completion exceeded 30s: {readiness:?}; result: {result:?}"
            );
            gate_release.expect("Restart request should commit and release the DPU gate");
            restart.expect("public Restart must finish while completion waits on history")
                .expect("public Restart commits");
            (result, readiness, accepted_actions, winning, winning_history)
        };
        // The processor discards this unconsumed batch on invalidation. The
        // rejected completion must leave the persisted reboot receipt unchanged.
        drop(pending_db_writes);
        readiness.unwrap_or_else(|error| panic!("{error}"));
        assert!(
            matches!(result, Err(StateHandlerError::IterationInvalidated { .. })),
            "{result:?}"
        );
        assert_eq!(
            accepted_actions,
            vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)]
        );
        assert_eq!(
            env.redfish_sim
                .actions_since(&redfish_timepoint)
                .all_hosts(),
            accepted_actions
        );
        assert_eq!(
            env.redfish_sim
                .actions_since(&redfish_timepoint)
                .for_host(&host_endpoint),
            accepted_actions
        );
        let winning_request = winning.dpu_snapshots[0]
            .reprovision_requested
            .as_ref()
            .unwrap();
        assert_ne!(
            winning_request.restart_reprovision_requested_at,
            captured_request.restart_reprovision_requested_at
        );
        let mut expected_request = captured_request.clone();
        expected_request.restart_reprovision_requested_at =
            winning_request.restart_reprovision_requested_at;
        assert_eq!(
            winning_request,
            &expected_request,
            "Restart time must be the only changed field"
        );
        assert_eq!(
            winning.host_snapshot.state.version,
            before.host_snapshot.state.version
        );
        assert_eq!(
            winning.host_snapshot.state.value,
            before.host_snapshot.state.value
        );
        assert_eq!(
            winning.dpu_snapshots[0].state.version,
            before.dpu_snapshots[0].state.version
        );
        assert_eq!(
            winning.dpu_snapshots[0].state.value,
            before.dpu_snapshots[0].state.value
        );
        assert_eq!(
            serde_json::to_value(&winning_history).unwrap(),
            serde_json::to_value(&history_before).unwrap()
        );

        let mut txn = env.db_txn().await;
        let after = mh.snapshot(&mut txn).await;
        assert_eq!(
            after.host_snapshot.state.value,
            winning.host_snapshot.state.value
        );
        assert_eq!(
            after.host_snapshot.state.version,
            winning.host_snapshot.state.version
        );
        assert_eq!(
            after.host_snapshot.controller_state_outcome,
            winning.host_snapshot.controller_state_outcome
        );
        assert_eq!(
            after.host_snapshot.status.last_reboot_requested,
            before.host_snapshot.status.last_reboot_requested
        );
        assert_eq!(
            after.dpu_snapshots[0].state.value,
            winning.dpu_snapshots[0].state.value
        );
        assert_eq!(
            after.dpu_snapshots[0].state.version,
            winning.dpu_snapshots[0].state.version
        );
        assert_eq!(
            after.dpu_snapshots[0].controller_state_outcome,
            winning.dpu_snapshots[0].controller_state_outcome
        );
        assert_eq!(
            after.dpu_snapshots[0].reprovision_requested.as_ref(),
            Some(winning_request)
        );
        assert_eq!(
            after.dpu_snapshots[0].status.last_reboot_requested,
            before.dpu_snapshots[0].status.last_reboot_requested
        );
        let history_after =
            find_by_object_ids(txn.as_mut(), StateHistoryTableId::Machine, &machine_ids)
                .await
                .unwrap();
        assert_eq!(
            serde_json::to_value(history_after).unwrap(),
            serde_json::to_value(winning_history).unwrap()
        );
        txn.commit().await.unwrap();
    })
    .await;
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

/// A newer controller state preserves the DPU request and discards the queued
/// reboot receipt through the real framework's invalidation boundary.
#[crate::sqlx_test]
async fn terminal_reboot_discards_queued_writes_after_state_invalidation(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host = create_managed_host(&env).await;
    let dpu = host.dpu();

    // Seed a started request before RebootHost so the operator-restart check cannot preempt it.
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
    // A real state writer acquires history before the host and advances the version of both machines.
    assert_eq!(
        db::machine::try_update_controller_state(
            competing.as_mut(),
            &host.id,
            reboot_snapshot.state.version,
            reboot_snapshot.state.version.increment(),
            &rebooting,
        )
        .await
        .expect("stage competing controller state"),
        db::ConditionalWrite::Applied(()),
    );
    let reboot_timepoint = env.redfish_sim.timepoint();
    let complete_competing_writer = async {
        common::postgres::wait_for_blocked_query(&env.pool, blocker_pid, "pg_advisory_xact_lock")
            .await;

        // Confirm Redfish accepted the reboot before the competing writer finishes its DPU access.
        assert_eq!(
            env.redfish_sim.actions_since(&reboot_timepoint).all_hosts(),
            vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)],
        );
        competing
            .commit()
            .await
            .expect("commit competing host writer");
    };

    // Run the real controller through reboot, request clearing, queued writes, and state persistence.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            env.run_machine_state_controller_iteration_no_requeue(),
            complete_competing_writer,
        );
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
    // Only the competing state writer commits a version.
    assert_eq!(
        persisted_host.state.version.version_nr(),
        reboot_snapshot.state.version.version_nr() + 1,
    );
    // A stale reboot must preserve the competing version without clearing requests or applying queued writes.
    assert_eq!(persisted_host.current_state(), &rebooting);
    assert_eq!(persisted_dpu.reprovision_requested, pending_request,);
    assert!(persisted_host.status.last_reboot_requested.is_none(),);
    // Finishing or invalidating the contended iteration must not issue another reboot.
    assert_eq!(
        env.redfish_sim.actions_since(&reboot_timepoint).all_hosts(),
        vec![RedfishSimAction::Power(SystemPowerControl::ForceRestart)],
        "invalidation after an accepted reboot must not issue another reboot",
    );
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
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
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
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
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
        // The started request selects recovery; the normal Instance fixture supplies allocated addresses.
        let managed_host = if case.mixed_siblings {
            create_managed_host_multi_dpu(&env, 3).await
        } else {
            create_managed_host(&env).await
        };
        let instance = managed_host
            .instance_builer(&env)
            .single_interface_network_config(segment_id)
            .build()
            .await;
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
        let host = managed_host.host().db_machine(&mut txn).await;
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
        db::instance::mark_as_deleted(instance.id, txn.as_mut())
            .await
            .expect("soft-delete the retained Instance");
        let retained_addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
            txn.as_mut(),
            &instance.id,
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
        assert!(recovered.use_admin_network());
        let retained_instance = db::instance::find_by_id(txn.as_mut(), instance.id)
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
            &instance.id,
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
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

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
