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

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use ::rpc::forge::forge_server::Forge;
use ::rpc::forge::{self as rpc, DecommissionManagedHostRequest};
use carbide_machine_controller::metrics::MachineMetrics;
use carbide_redfish::libredfish::test_support::RedfishSimAction;
use carbide_uuid::machine::HostMachineId;
use carbide_uuid::network::NetworkSegmentId;
use db::ConditionalWrite;
use libredfish::{PowerState, RedfishError, SystemPowerControl};
use model::bmc_suppression::{BmcSuppressionSource, BmcSuppressionSubsystem, NewBmcSuppression};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::dpa_interface::{DpaInterfaceControllerState, DpaInterfaceType, NewDpaInterface};
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{
    CleanupState, DecommissioningState, DeconfiguringDpuState, DeconfiguringHostState,
    MachineLastRebootRequestedMode, MachineMaintenanceOperation, ManagedHostState,
    SpdmMeasuringState,
};
use state_controller::db_write_batch::DbWriteBatch;
use state_controller::state_handler::{StateHandler, StateHandlerContext, StateHandlerError};
use tonic::{Code, Request};

use crate::tests::common::api_fixtures::instance::{
    default_os_config, default_tenant_config, single_interface_network_config,
};
use crate::tests::common::api_fixtures::{
    TestEnvOverrides, TestManagedHost, create_managed_host, create_test_env,
    create_test_env_with_overrides, get_config,
};
use crate::tests::common::postgres::wait_for_blocked_query;

#[crate::sqlx_test]
async fn dpu_bmc_reset_recovers_after_losing_reachability(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let host_id: HostMachineId = managed_host.id.into();
    let host_completed = HashSet::from([host_id.into()]);
    let mut txn = env.db_txn().await;
    let host_mac = managed_host
        .host()
        .db_machine(&mut txn)
        .await
        .status
        .bmc_info
        .mac
        .unwrap();
    let dpu = managed_host.dpu().db_machine(&mut txn).await;
    let dpu_mac = dpu.status.bmc_info.mac.unwrap();
    let dpu_bmc_ip = dpu.status.bmc_info.ip.unwrap().to_string();
    db::bmc_suppression::upsert(
        &mut txn,
        &NewBmcSuppression {
            bmc_mac_address: host_mac,
            subsystem: BmcSuppressionSubsystem::Dhcp,
            source: BmcSuppressionSource::Decommissioning,
            reason: "host BMC reset already completed".to_string(),
        },
    )
    .await
    .unwrap();
    db::machine::update_state(
        &mut txn,
        &host_id,
        &ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::FactoryResettingBmcs {
                completed: host_completed.clone(),
            },
        },
    )
    .await
    .unwrap();
    let initial_version = managed_host.host().db_machine(&mut txn).await.state.version;
    txn.commit().await.unwrap();

    struct Step {
        name: &'static str,
        unreachable: bool,
        fail_reset: bool,
        suppressed: bool,
        completed: bool,
        client_calls: usize,
        action: Option<RedfishSimAction>,
    }
    for step in [
        Step {
            name: "DPU BMC still recovering from the host power cycle",
            unreachable: true,
            fail_reset: false,
            suppressed: false,
            completed: false,
            client_calls: 1,
            action: None,
        },
        Step {
            name: "BMC answers the readiness check but its reset fails",
            unreachable: false,
            fail_reset: true,
            suppressed: true,
            completed: false,
            client_calls: 1,
            action: Some(RedfishSimAction::BmcResetToDefaultsFailed),
        },
        Step {
            name: "restore DHCP while the BMC is unreachable",
            unreachable: true,
            fail_reset: false,
            suppressed: false,
            completed: false,
            client_calls: 0,
            action: None,
        },
        Step {
            name: "retry succeeds after BMC connectivity recovers",
            unreachable: false,
            fail_reset: false,
            suppressed: true,
            completed: true,
            client_calls: 1,
            action: Some(RedfishSimAction::BmcResetToDefaults),
        },
    ] {
        if step.unreachable {
            env.redfish_sim
                .set_create_client_error("DPU BMC has no DHCP address");
        } else {
            env.redfish_sim.clear_create_client_error();
        }
        let reset_request = step
            .fail_reset
            .then(|| env.redfish_sim.intercept_next_bmc_factory_reset());
        let timepoint = env.redfish_sim.timepoint();
        let client_calls = env.redfish_sim.create_client_calls().len();
        tokio::time::timeout(Duration::from_secs(30), async {
            let observe_reset = async {
                if let Some(reset_request) = reset_request {
                    let request = reset_request.await.unwrap();
                    assert_eq!(request.host, dpu_bmc_ip);
                    // A separate connection must see suppression before the
                    // reset responds: it cannot remain in an open transaction.
                    assert!(
                        db::bmc_suppression::find(
                            &env.pool,
                            dpu_mac,
                            BmcSuppressionSubsystem::Dhcp,
                            BmcSuppressionSource::Decommissioning,
                        )
                        .await
                        .unwrap()
                        .is_some()
                    );
                    request
                        .respond
                        .send(Err(RedfishError::GenericError {
                            error: "transient timeout sending the factory-reset request"
                                .to_string(),
                        }))
                        .unwrap();
                }
            };
            tokio::join!(
                env.run_machine_state_controller_iteration_no_requeue(),
                observe_reset
            );
        })
        .await
        .expect("controller tick and reset observation should finish");

        let host = managed_host.host().db_machine(&env.pool).await;
        let mut expected_completed = host_completed.clone();
        if step.completed {
            expected_completed.insert(dpu.id.into());
            assert_ne!(host.state.version, initial_version, "{}", step.name);
        } else {
            // Recovery writes must not restart the lack-of-progress SLA clock.
            assert_eq!(host.state.version, initial_version, "{}", step.name);
        }
        assert_eq!(
            host.current_state(),
            &ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::FactoryResettingBmcs {
                    completed: expected_completed,
                },
            },
            "{}",
            step.name,
        );
        for (mac, suppressed) in [(host_mac, true), (dpu_mac, step.suppressed)] {
            assert_eq!(
                db::bmc_suppression::find(
                    &env.pool,
                    mac,
                    BmcSuppressionSubsystem::Dhcp,
                    BmcSuppressionSource::Decommissioning,
                )
                .await
                .unwrap()
                .is_some(),
                suppressed,
                "{}: suppression for {mac}",
                step.name,
            );
        }
        let actions = env.redfish_sim.actions_since(&timepoint);
        assert_eq!(
            actions.for_host(&dpu_bmc_ip),
            step.action.into_iter().collect::<Vec<_>>(),
            "{}",
            step.name
        );
        assert_eq!(
            env.redfish_sim.create_client_calls()[client_calls..]
                .iter()
                .filter(|call| call.host == dpu_bmc_ip)
                .count(),
            step.client_calls,
            "{}: Redfish client creation",
            step.name,
        );
    }
}

fn allocation_request(
    managed_host: &TestManagedHost,
    segment_id: NetworkSegmentId,
    allow_unhealthy_machine: bool,
) -> rpc::InstanceAllocationRequest {
    rpc::InstanceAllocationRequest {
        machine_id: Some(managed_host.id),
        config: Some(rpc::InstanceConfig {
            tenant: Some(default_tenant_config()),
            os: Some(default_os_config()),
            network: Some(single_interface_network_config(segment_id)),
            ..Default::default()
        }),
        metadata: Some(rpc::Metadata {
            name: "decommission-race-instance".to_string(),
            ..Default::default()
        }),
        allow_unhealthy_machine,
        ..Default::default()
    }
}

/// Queue both requests on the held Machine lock before allowing either to run.
async fn requests_in_machine_lock_order<F, S>(
    pool: &sqlx::PgPool,
    mut blocker: db::Transaction<'_>,
    first: F,
    second: S,
) -> (F::Output, S::Output)
where
    F: Future,
    S: Future,
{
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(90), async {
        let run_second = async {
            // Match the query prefix: pg_stat_activity can truncate the expanded
            // Machine query before its locking clause.
            let first_pid = wait_for_blocked_query(pool, blocker_pid, "SELECT row_to_json").await;
            let release = async {
                wait_for_blocked_query(pool, first_pid, "SELECT row_to_json").await;
                blocker.commit().await.unwrap();
            };
            let (result, ()) = tokio::join!(second, release);
            result
        };
        tokio::join!(first, run_second)
    })
    .await
    .expect("competing requests should finish after the Machine lock is released")
}

#[crate::sqlx_test]
async fn decommission_and_allocation_serialize_in_both_commit_orders(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;

    for (scenario, decommission_first) in [
        ("decommission commits first", true),
        ("allocation commits first", false),
    ] {
        let managed_host = create_managed_host(&env).await;
        let mut blocker = env.db_txn().await;
        let host = db::machine::find_one(
            &mut *blocker,
            &managed_host.id,
            MachineSearchConfig {
                for_update: true,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(host.current_state(), &ManagedHostState::Ready, "{scenario}");
        assert!(!host.decommission_requested, "{scenario}");
        assert!(
            db::instance::find_id_by_machine_id(&mut *blocker, managed_host.id.as_machine_id())
                .await
                .unwrap()
                .is_none(),
            "{scenario}",
        );

        // The losing allocation uses the override to prove decommission cannot
        // be bypassed by allowing unhealthy hosts.
        let allocation = env.api.allocate_instance(Request::new(allocation_request(
            &managed_host,
            segment_id,
            decommission_first,
        )));
        let decommission =
            env.api
                .decommission_managed_host(Request::new(DecommissionManagedHostRequest {
                    machine_id: Some(managed_host.id),
                }));
        let (allocated, decommissioned) = if decommission_first {
            let (decommissioned, allocated) =
                requests_in_machine_lock_order(&env.pool, blocker, decommission, allocation).await;
            (allocated, decommissioned)
        } else {
            requests_in_machine_lock_order(&env.pool, blocker, allocation, decommission).await
        };
        assert_ne!(allocated.is_ok(), decommissioned.is_ok(), "{scenario}");
        let instance_id = if decommission_first {
            decommissioned.expect(scenario);
            let error = allocated.expect_err(scenario);
            assert_eq!(error.code(), Code::FailedPrecondition, "{scenario}");
            assert!(
                error.message().contains("decommission"),
                "{scenario}: {error}"
            );
            None
        } else {
            let instance_id = allocated.expect(scenario).into_inner().id.unwrap();
            let error = decommissioned.expect_err(scenario);
            assert_eq!(error.code(), Code::FailedPrecondition, "{scenario}");
            assert!(error.message().contains("instance"), "{scenario}: {error}");
            Some(instance_id)
        };

        let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
        assert_eq!(
            snapshot.managed_state,
            ManagedHostState::Ready,
            "{scenario}"
        );
        assert_eq!(
            snapshot.instance.as_ref().map(|i| i.id),
            instance_id,
            "{scenario}"
        );
        assert_eq!(
            snapshot.host_snapshot.decommission_requested, decommission_first,
            "{scenario}",
        );

        // Check the controller's persisted decision without transition-driven
        // requeues advancing the same host again while other tasks finish.
        env.run_machine_state_controller_iteration_without_requeue()
            .await;

        let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
        let expected_state = if decommission_first {
            ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::SuppressingSiteExplorer,
            }
        } else {
            ManagedHostState::PreAssignedMeasuring {
                spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
            }
        };
        assert_eq!(snapshot.managed_state, expected_state, "{scenario}");
        assert_eq!(
            snapshot.instance.as_ref().map(|i| i.id),
            instance_id,
            "{scenario}"
        );
        assert!(!snapshot.host_snapshot.decommission_requested, "{scenario}");
    }
}

#[crate::sqlx_test]
async fn decommission_takes_over_maintenance_and_power_managed_ready(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.power_manager_options.enabled = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    for initial_state in [
        ManagedHostState::Maintenance {
            operation: MachineMaintenanceOperation::PowerOn,
            request: None,
        },
        ManagedHostState::Ready,
    ] {
        let managed_host = create_managed_host(&env).await;
        let host_id = managed_host.id.into();
        let mut txn = env.db_txn().await;
        if initial_state == ManagedHostState::Ready {
            // Desired Off normally holds Ready before the controller dispatches lifecycle work.
            let snapshot = managed_host.snapshot(&mut txn).await;
            let options = snapshot.host_snapshot.status.power_options.unwrap();
            db::power_options::update_desired_state(
                &host_id,
                model::power_manager::PowerState::Off,
                &options.desired_power_state_version,
                &mut txn,
            )
            .await
            .unwrap();
            txn.commit().await.unwrap();
            env.run_machine_state_controller_iteration_without_requeue()
                .await;
            let host = managed_host.host().db_machine(&env.pool).await;
            assert!(matches!(
                host.controller_state_outcome,
                Some(PersistentStateHandlerOutcome::Wait { reason, .. }) if reason.contains("power manager")
            ));
        } else {
            db::machine::update_state(&mut txn, &host_id, &initial_state)
                .await
                .unwrap();
            txn.commit().await.unwrap();
        }

        env.api
            .decommission_managed_host(Request::new(DecommissionManagedHostRequest {
                machine_id: Some(managed_host.id),
            }))
            .await
            .unwrap();
        env.run_machine_state_controller_iteration_without_requeue()
            .await;

        let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
        let expected = ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::SuppressingSiteExplorer,
        };
        assert_eq!(snapshot.managed_state, expected, "{initial_state}");
        assert_eq!(
            managed_host.dpu().db_machine(&env.pool).await.state.value,
            expected,
            "{initial_state}"
        );
        assert!(
            !snapshot.host_snapshot.decommission_requested,
            "{initial_state}"
        );
    }
}

#[crate::sqlx_test]
async fn decommission_starts_cleanup_after_host_and_dpu_failures(
    pool: sqlx::PgPool,
) -> eyre::Result<()> {
    use model::machine::{FailureCause, FailureDetails, FailureSource};

    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let mut txn = env.db_txn().await;
    for id in [managed_host.id.into(), managed_host.dpu().id.into()] {
        db::machine::update_failure_details_by_machine_id(
            &id,
            &mut txn,
            FailureDetails {
                cause: FailureCause::Discovery {
                    err: "discovery failed".into(),
                },
                failed_at: chrono::Utc::now(),
                source: FailureSource::Scout,
            },
        )
        .await?;
    }
    txn.commit().await?;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let host = managed_host.host().db_machine(&env.pool).await;
    assert!(matches!(host.state.value, ManagedHostState::Failed { .. }));

    env.api
        .decommission_managed_host(Request::new(DecommissionManagedHostRequest {
            machine_id: Some(managed_host.id),
        }))
        .await?;
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
    assert_eq!(
        snapshot.managed_state,
        ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::SuppressingSiteExplorer,
        }
    );

    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    for machine in [
        &snapshot.host_snapshot.status,
        &snapshot.dpu_snapshots[0].status,
    ] {
        assert_eq!(machine.failure_details.cause, FailureCause::NoError);
        assert!(
            db::bmc_suppression::find(
                &env.pool,
                machine.bmc_info.mac.unwrap(),
                BmcSuppressionSubsystem::SiteExplorer,
                BmcSuppressionSource::Decommissioning,
            )
            .await?
            .is_some()
        );
    }
    Ok(())
}

#[crate::sqlx_test]
async fn repeated_decommission_preserves_dpu_install_progress(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let state = ManagedHostState::Decommissioning {
        decommissioning_state: DecommissioningState::DeconfiguringDpus {
            dpu_states: HashMap::from([(
                managed_host.dpu().id,
                DeconfiguringDpuState::WaitForInstallComplete {
                    task_id: "JID_893866234996".into(),
                    console_log_cursor: None,
                },
            )]),
        },
    };
    let mut txn = env.db_txn().await;
    db::machine::update_state(&mut txn, &managed_host.id.into(), &state)
        .await
        .unwrap();
    let version = managed_host.host().db_machine(&mut txn).await.state.version;
    txn.commit().await.unwrap();

    env.api
        .decommission_managed_host(Request::new(DecommissionManagedHostRequest {
            machine_id: Some(managed_host.id),
        }))
        .await
        .unwrap();

    let host = managed_host.host().db_machine(&env.pool).await;
    assert_eq!(host.state.value, state);
    assert_eq!(host.state.version, version);
    assert!(!host.decommission_requested);
}

#[crate::sqlx_test]
async fn pending_decommission_is_deferred_while_an_instance_is_attached(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.bom_validation.enabled = false;
    config.machine_validation_config.enabled = false;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let managed_host = create_managed_host(&env).await;
    let instance_id = env
        .api
        .allocate_instance(Request::new(allocation_request(
            &managed_host,
            segment_id,
            false,
        )))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();

    let mut txn = env.db_txn().await;
    db::machine::set_decommission_requested(&mut txn, managed_host.id)
        .await
        .unwrap();
    let snapshot = managed_host.snapshot(&mut txn).await;
    assert_eq!(snapshot.managed_state, ManagedHostState::Ready);
    assert_eq!(snapshot.instance.as_ref().map(|i| i.id), Some(instance_id));
    assert!(snapshot.host_snapshot.decommission_requested);
    txn.commit().await.unwrap();

    // A second handler pass can skip measuring when SPDM is disabled.
    env.run_machine_state_controller_iteration_without_requeue()
        .await;

    let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
    assert_eq!(
        snapshot.managed_state,
        ManagedHostState::PreAssignedMeasuring {
            spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
        },
    );
    assert_eq!(snapshot.instance.as_ref().map(|i| i.id), Some(instance_id));
    assert!(snapshot.host_snapshot.decommission_requested);

    env.api
        .release_instance(Request::new(rpc::InstanceReleaseRequest {
            id: Some(instance_id),
            issue: None,
            is_repair_tenant: None,
            delete_attribution: None,
        }))
        .await
        .unwrap();

    // Drive release until the instance row is gone, checking the marker after each pass.
    for _ in 0..64 {
        managed_host.network_configured(&env).await;
        let mut txn = env.db_txn().await;
        let snapshot = managed_host.snapshot(&mut txn).await;
        db::machine::update_reboot_time(&snapshot.host_snapshot, &mut txn)
            .await
            .unwrap();
        if matches!(
            snapshot.managed_state,
            ManagedHostState::WaitingForCleanup {
                cleanup_state: CleanupState::HostCleanup { .. },
                ..
            }
        ) {
            db::machine::update_cleanup_time(&snapshot.host_snapshot, &mut txn)
                .await
                .unwrap();
        }
        txn.commit().await.unwrap();

        env.run_machine_state_controller_iteration_without_requeue()
            .await;

        let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
        assert!(
            snapshot.host_snapshot.decommission_requested,
            "release consumed the pending decommission in {:?}",
            snapshot.managed_state,
        );
        if snapshot.instance.is_none() {
            break;
        }
    }
    assert!(
        db::instance::find_by_id(&env.pool, instance_id)
            .await
            .unwrap()
            .is_none(),
    );

    env.run_machine_state_controller_iteration_without_requeue()
        .await;

    let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
    assert_eq!(
        snapshot.managed_state,
        ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::SuppressingSiteExplorer,
        },
    );
    assert!(snapshot.instance.is_none());
    assert!(!snapshot.host_snapshot.decommission_requested);
}

#[crate::sqlx_test]
async fn uefi_password_job_advances_to_completion_wait(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let host_id: HostMachineId = managed_host.id.into();
    let job_id = "JID_893866234996";

    for (name, job_state, iterations, expected_actions) in [
        (
            "scheduled job",
            libredfish::JobState::Scheduled,
            2,
            vec![RedfishSimAction::Power(
                libredfish::SystemPowerControl::ForceRestart,
            )],
        ),
        (
            "already-completed job",
            libredfish::JobState::Completed,
            1,
            vec![],
        ),
    ] {
        let mut txn = env.db_txn().await;
        db::machine::update_state(
            &mut txn,
            &host_id,
            &ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::DeconfiguringHost {
                    deconfiguring_state: DeconfiguringHostState::WaitForUefiPasswordJobScheduled {
                        job_id: job_id.to_string(),
                    },
                },
            },
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        env.redfish_sim.set_job_state_sequence(vec![job_state]);
        let redfish_timepoint = env.redfish_sim.timepoint();
        for _ in 0..iterations {
            env.run_machine_state_controller_iteration().await;
        }

        assert_eq!(
            env.redfish_sim
                .actions_since(&redfish_timepoint)
                .all_hosts(),
            expected_actions,
            "{name}",
        );
        assert_eq!(
            managed_host
                .host()
                .db_machine(&env.pool)
                .await
                .current_state(),
            &ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::DeconfiguringHost {
                    deconfiguring_state: DeconfiguringHostState::WaitForUefiPasswordJobCompletion {
                        job_id: job_id.to_string(),
                    },
                },
            },
            "{name}",
        );
    }
}

#[crate::sqlx_test]
async fn stale_supernic_unlock_rolls_back_before_a_fresh_iteration(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let host_id: HostMachineId = managed_host.id.into();
    let clearing = ManagedHostState::Decommissioning {
        decommissioning_state: DecommissioningState::DeconfiguringHost {
            deconfiguring_state: DeconfiguringHostState::ClearSuperNicLockdown,
        },
    };
    let mut txn = env.db_txn().await;
    db::machine::update_state(&mut txn, &host_id, &clearing)
        .await
        .unwrap();
    let first = db::dpa_interface::persist(
        NewDpaInterface {
            machine_id: host_id,
            mac_address: "00:11:22:33:44:55".parse().unwrap(),
            device_type: "SuperNIC".to_string(),
            pci_name: "0000:cc:00.0".to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        },
        &mut txn,
    )
    .await
    .unwrap();
    let second = db::dpa_interface::persist(
        NewDpaInterface {
            machine_id: host_id,
            mac_address: "00:11:22:33:44:66".parse().unwrap(),
            device_type: "SuperNIC".to_string(),
            pci_name: "0000:dd:00.0".to_string(),
            device_description: None,
            interface_type: DpaInterfaceType::Svpc,
            interface_name: None,
        },
        &mut txn,
    )
    .await
    .unwrap();
    // Multi-card writers lock by ID. Make the stale card the later write so
    // this still proves rollback of an earlier successful state update.
    let (first, second) = if first.id < second.id {
        (first, second)
    } else {
        (second, first)
    };
    let first_version = first.controller_state.version;
    let second_version = second.controller_state.version.increment();
    let card_ids = [first.id, second.id];
    let mut snapshot = managed_host.snapshot(&mut txn).await;
    // Match the controller's ID order: the first unlock precedes the stale one.
    snapshot.dpa_interface_snapshots = vec![first, second];
    txn.commit().await.unwrap();

    // Another writer advances the second card after we loaded the snapshot.
    let mut txn = env.db_txn().await;
    let applied = db::dpa_interface::try_update_controller_state(
        &mut txn,
        card_ids[1],
        snapshot.dpa_interface_snapshots[1].controller_state.version,
        second_version,
        &DpaInterfaceControllerState::Ready,
    )
    .await
    .unwrap();
    assert_eq!(applied, ConditionalWrite::Applied(()));
    txn.commit().await.unwrap();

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
    let result = env
        .machine_state_handler
        .handle_object_state(&host_id, &mut snapshot, &clearing, &mut ctx)
        .await;
    assert!(matches!(
        result,
        Err(StateHandlerError::IterationInvalidated { .. })
    ));

    for (id, expected_state, expected_version) in [
        (
            card_ids[0],
            DpaInterfaceControllerState::Provisioning,
            first_version,
        ),
        (
            card_ids[1],
            DpaInterfaceControllerState::Ready,
            second_version,
        ),
    ] {
        let card = db::dpa_interface::find_by_ids(&env.pool, &[id], false)
            .await
            .unwrap()
            .pop()
            .expect("SuperNIC exists");
        assert_eq!(card.controller_state.value, expected_state);
        assert_eq!(card.controller_state.version, expected_version);
    }

    env.run_machine_state_controller_iteration().await;

    let host = managed_host.host().db_machine(&env.pool).await;
    assert_eq!(
        host.current_state(),
        &ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::DeconfiguringHost {
                deconfiguring_state: DeconfiguringHostState::WaitForSuperNicLockdown,
            },
        }
    );
    for (id, previous_version) in card_ids.into_iter().zip([first_version, second_version]) {
        let card = db::dpa_interface::find_by_ids(&env.pool, &[id], false)
            .await
            .unwrap()
            .pop()
            .expect("SuperNIC exists");
        assert_eq!(
            card.controller_state.value,
            DpaInterfaceControllerState::Unlocking
        );
        assert_eq!(
            card.controller_state.version.version_nr(),
            previous_version.version_nr() + 1
        );
    }
}

#[crate::sqlx_test]
async fn decommission_requires_redfish_bfb_install_support(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let dpu_id = managed_host.dpu().id;

    sqlx::query(
        "UPDATE machine_topologies
         SET topology = jsonb_set(
             topology,
             '{bmc_info,firmware_version}',
             to_jsonb('BF-24.04-1'::text)
         )
         WHERE machine_id = $1",
    )
    .bind(dpu_id)
    .execute(&env.pool)
    .await
    .unwrap();

    let error = env
        .api
        .decommission_managed_host(Request::new(DecommissionManagedHostRequest {
            machine_id: Some(managed_host.id),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(error.message().contains(&dpu_id.to_string()));
    assert!(error.message().contains("BF-24.04-1"));
    assert!(
        error
            .message()
            .contains("dpus do not support bfb installation")
    );

    let host = managed_host.host().db_machine(&env.pool).await;
    assert!(!host.decommission_requested);

    sqlx::query(
        "UPDATE machine_topologies
         SET topology = jsonb_set(
             topology,
             '{bmc_info,firmware_version}',
             to_jsonb('BF-24.10-0'::text)
         )
         WHERE machine_id = $1",
    )
    .bind(dpu_id)
    .execute(&env.pool)
    .await
    .unwrap();

    env.api
        .decommission_managed_host(Request::new(DecommissionManagedHostRequest {
            machine_id: Some(managed_host.id),
        }))
        .await
        .unwrap();

    let host = managed_host.host().db_machine(&env.pool).await;
    assert!(host.decommission_requested);
}

// A BMC without an AC power cycle action leaves the host off and continues;
// any other power cycle error keeps the host in PowerCyclingHost.
#[crate::sqlx_test]
async fn power_cycling_host_continues_when_ac_powercycle_is_not_supported(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let host_id: HostMachineId = managed_host.id.into();
    env.redfish_sim.set_ac_powercycle_supported(true);

    for (name, error, expected_state, expected_mode) in [
        (
            "not supported",
            RedfishError::NotSupported("no AC power cycle action".to_string()),
            DecommissioningState::PoweringOnHost,
            Some(MachineLastRebootRequestedMode::PowerOff),
        ),
        (
            "other error",
            RedfishError::GenericError {
                error: "BMC request failed".to_string(),
            },
            DecommissioningState::PowerCyclingHost,
            None,
        ),
    ] {
        let mut txn = env.db_txn().await;
        db::machine::update_state(
            &mut txn,
            &host_id,
            &ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::PowerCyclingHost,
            },
        )
        .await
        .unwrap();
        let bmc_ip = managed_host
            .host()
            .db_machine(&mut txn)
            .await
            .status
            .bmc_info
            .ip
            .unwrap()
            .to_string();
        txn.commit().await.unwrap();

        env.redfish_sim.set_power_state(&bmc_ip, PowerState::On);
        env.redfish_sim
            .fail_next_power_action_with(SystemPowerControl::ACPowercycle, error);
        let redfish_timepoint = env.redfish_sim.timepoint();
        env.run_machine_state_controller_iteration().await;

        assert_eq!(
            env.redfish_sim
                .actions_since(&redfish_timepoint)
                .all_hosts(),
            vec![
                RedfishSimAction::Power(SystemPowerControl::ForceOff),
                RedfishSimAction::PowerFailed(SystemPowerControl::ACPowercycle),
            ],
            "{name}",
        );
        let host = managed_host.host().db_machine(&env.pool).await;
        assert_eq!(
            host.current_state(),
            &ManagedHostState::Decommissioning {
                decommissioning_state: expected_state,
            },
            "{name}",
        );
        if let Some(expected_mode) = expected_mode {
            assert_eq!(
                host.status.last_reboot_requested.as_ref().unwrap().mode,
                expected_mode,
                "{name}",
            );
        }
    }
}
