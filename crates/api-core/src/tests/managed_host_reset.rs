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
    CleanupContext, CleanupState, DecommissioningState, DpuDiscoveringState, FailureCause,
    FailureDetails, FailureSource, ManagedHostState, ResetState, StateMachineArea,
};
use model::resource_pool::allocation::AllocationState;
use model::resource_pool::common::VPC_DPU_LOOPBACK;
use rpc::forge::forge_server::Forge;
use rpc::forge::managed_host_reset_request::Mode;
use rpc::forge::{ManagedHostResetListRequest, ManagedHostResetRequest, UpdateInitiator};
use state_controller::CheckApplied as _;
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

/// Expectations for the initial provisioning flow, shared by every env below.
fn provisioning_mock() -> MockDpfOperations {
    let mut mock = MockDpfOperations::new();
    mock.expect_register_dpu_device()
        .returning(|_, _, _| Ok(()));
    mock.expect_set_dpu_node_host_machine_id()
        .returning(|_, _| Ok(()));
    mock.expect_register_dpu_node().returning(|_| Ok(()));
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
    env_with_dpf_mock(pool, reset_controller_mock(crs)).await
}

/// DPF teardown and credential cleanup needed to re-enter provisioning.
fn reset_controller_mock(crs: DpfCrs) -> MockDpfOperations {
    let mut mock = provisioning_mock();
    mock.expect_force_delete_host().returning(|_, _| Ok(()));
    mock.expect_delete_host_bmc_credential_secrets()
        .returning(|_, _| Ok(true));
    mock.expect_snapshot_host()
        .returning(move |_| Ok(host_dpf_snapshot(crs)));

    mock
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

async fn env_with_dpf_mock(pool: sqlx::PgPool, mut mock: MockDpfOperations) -> TestEnv {
    // Provisioning can release several times on its way to Ready. Tests that
    // need to count those calls install their expectation before this default.
    mock.expect_release_maintenance_hold().returning(|_| Ok(()));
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

/// A controller pass that read a queued reset must leave it unstarted when force-delete intent
/// commits before its start write, preserving the existing controller state instead of admitting
/// teardown.
#[crate::sqlx_test]
async fn queued_reset_does_not_start_after_force_delete_intent_commits(pool: sqlx::PgPool) {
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
        // Release the row only after the real handler has chosen reset from its stale snapshot.
        db::test_support::postgres::wait_for_blocked_query(
            &mut env.db_reader(),
            blocker_pid,
            "jsonb_set(reset_requested, '{started_at}'",
        )
        .await;
        force_delete
            .commit()
            .await
            .expect("publish force-delete intent");
    };

    // Run one pass so a later fresh snapshot cannot hide a stale Reset transition.
    timeout(TEST_TIMEOUT, async {
        tokio::join!(
            env.run_machine_state_controller_iteration_no_requeue(),
            commit_force_delete,
        );
    })
    .await
    .expect("the stale reset pass must finish after force-delete intent commits");

    // Reload controller state and reset to prove rejected admission committed neither teardown nor its start time.
    let mut txn = env.db_txn().await;
    let retained = managed_host.host().db_machine(&mut txn).await;
    assert_eq!(retained.state.value, ManagedHostState::Ready);
    assert_eq!(retained.state.version, queued_host.state.version);
    assert_eq!(retained.force_delete_requires_admin_ack, Some(false));
    let retained_reset = retained
        .reset_requested
        .expect("force deletion retains the queued reset for operator withdrawal");
    assert_eq!(retained_reset.requested_at, queued_reset.requested_at);
    assert!(retained_reset.started_at.is_none());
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
    let mut txn = env.db_txn().await;
    db::machine::update_managed_host_reset_start_time(&mut txn, &host_id)
        .await
        .unwrap()
        .check_applied()
        .expect("the queued reset can start before force deletion");
    txn.commit().await.unwrap();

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

    let mut txn = env.db_txn().await;
    db::machine::update_managed_host_reset_start_time(&mut txn, &host_id)
        .await
        .unwrap()
        .check_applied()
        .expect("the queued reset can start before force deletion");
    let host = managed_host.host().db_machine(&mut txn).await;
    let deleting_crs = ManagedHostState::Reset {
        reset_state: ResetState::DeletingCrs,
    };
    assert!(
        db::machine::advance(&host, &mut txn, &deleting_crs, None)
            .await
            .unwrap()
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

#[crate::sqlx_test]
async fn decommission_clears_only_a_started_reset(pool: sqlx::PgPool) {
    let env = reset_controller_env(pool, DpfCrs::Present { dpu_count: 1 }).await;
    for reset_started in [false, true] {
        let host = dpf_ingested_host(&env).await;
        if reset_started {
            enter_deleting_crs(&env, &host).await;
        } else {
            host.mark_machine_for_updates().await;
            env.api
                .trigger_managed_host_reset(reset_request(host.id.into(), Mode::Set))
                .await
                .unwrap();
        }
        let reset = host
            .host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .unwrap();
        assert_eq!(reset.started_at.is_some(), reset_started);

        env.api
            .decommission_managed_host(Request::new(rpc::forge::DecommissionManagedHostRequest {
                machine_id: Some(host.id),
            }))
            .await
            .unwrap();
        env.run_machine_state_controller_iteration_without_requeue()
            .await;

        let after = host.host().db_machine(&env.pool).await;
        assert_eq!(
            after.state.value,
            ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::SuppressingSiteExplorer,
            }
        );
        assert_eq!(
            after
                .reset_requested
                .map(|request| (request.requested_at, request.started_at)),
            (!reset_started).then_some((reset.requested_at, None))
        );
    }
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
/// cleanup failure must retain the reset request. Re-ingestion must carry any
/// earlier tenant write into the host's firmware check.
#[crate::sqlx_test]
async fn reset_waits_for_bmc_credential_secrets_before_reingestion(pool: sqlx::PgPool) {
    use model::machine::MachineState;
    use model::machine::nic_firmware::initial::InitialNicFirmwareStage;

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
    // A reset can already have removed the tenant when the controller restarts.
    // The provider image and the tenant's write survive without a saved readiness check.
    assert!(!env.config.firmware_global.nic_firmware_updates_enabled);
    let id = *managed_host.id;
    let provider =
        model::test_support::nic_firmware::verified_card("reset-card-guid", "ConnectX-7");
    let mut txn = env.db_txn().await;
    let mut expected = db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        assert!(baseline.initial_preparation.is_none());
        baseline.remember_current([provider.clone()]);
        baseline.record_submission("tenant-write", &provider.identity, &provider.firmware, &[]);
        baseline.clone()
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();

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
    assert_eq!(
        db::nic_firmware::baseline::find(&env.pool, id)
            .await
            .unwrap()
            .as_ref(),
        Some(&expected)
    );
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
    expected.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
        cards: vec![provider.identity],
        submitted: Vec::new(),
    });
    assert_eq!(
        db::nic_firmware::baseline::find(&env.pool, id)
            .await
            .unwrap(),
        Some(expected)
    );

    // Resume after hardware discovery with no newer NIC evidence. The ordinary
    // Ready transition must wait for verification of the retained provider card.
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: true,
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    env.run_machine_state_controller_iteration_until_state_condition(&id, 5, |machine| {
        matches!(machine.current_state(), ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } if preparation.diagnostic.as_deref() == Some("waiting for verification of previously updated NICs")
            && preparation.targets.is_empty())
    })
    .await;
}

/// Reset releases a combined maintenance slot before the first NIC admission so
/// re-ingestion can enroll the host under its ordinary firmware policy.
#[crate::sqlx_test]
async fn reset_releases_unsubmitted_combined_nic_reservation(pool: sqlx::PgPool) {
    use model::machine::MachineState;
    use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
    use model::machine::nic_firmware::initial::InitialNicFirmwareStage;

    let env = dpf_test_env(pool).await;
    let host = dpf_ingested_host(&env).await;
    let id = *host.id;
    host.mark_machine_for_updates().await;

    // The terminal DPU reboot has cleared its requests. The NIC check still
    // owns the slot while Discovered waits for Scout, and has never admitted a card.
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::Discovered {
                skip_reboot_wait: false,
            },
        },
    )
    .await
    .unwrap();
    let history = db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        // A legacy write predates this window and still needs its own recovery evidence.
        baseline.remember_current([model::test_support::nic_firmware::verified_card(
            "0011223344556677",
            "ConnectX-7",
        )]);
        baseline.record_cx7_write();
        let history = baseline.clone();
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
        baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
            cards: Vec::new(),
            submitted: Vec::new(),
        });
        history
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.api
        .trigger_managed_host_reset(reset_request(id.into(), Mode::Set))
        .await
        .unwrap();
    // A queued Reset can still be withdrawn. Its slot is released when teardown starts.
    assert!(
        db::nic_firmware::idle::in_progress(&env.pool)
            .await
            .unwrap()
            .contains(&id)
    );
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    let resetting = host.host().db_machine(&env.pool).await;
    assert_eq!(
        resetting.state.value,
        ManagedHostState::Reset {
            reset_state: ResetState::DeletingInstance
        }
    );
    assert!(resetting.reset_requested.unwrap().started_at.is_some());
    assert_eq!(
        db::nic_firmware::baseline::find(&env.pool, id)
            .await
            .unwrap(),
        Some(history)
    );
}

/// A reset accepted after a NIC flash must re-provision the DPU even when
/// NodeEffect records a service notification and the host still owns its NIC slot.
#[crate::sqlx_test]
async fn reset_reingestion_releases_the_provisioning_hold_during_idle_nic_recovery(
    pool: sqlx::PgPool,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
    use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
    use model::machine::{DpfState, DpuInitState, MachineState};
    use model::machine_pending_action::{MachinePendingActionActor, MachinePendingActionKind};

    let releases = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&releases);
    let mut mock = reset_controller_mock(DpfCrs::Gone);
    mock.expect_release_maintenance_hold().returning(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let env = env_with_dpf_mock(pool, mock).await;
    let host = dpf_ingested_host(&env).await;
    let id = *host.id;
    let dpu = host.dpu_ids[0];
    host.mark_machine_for_updates().await;

    // A completed flash has a verified card but still owes a fresh check after
    // rediscovery. Reset may take over here without discarding that obligation.
    let card = model::test_support::nic_firmware::verified_card("reset-card-guid", "ConnectX-7");
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        &mut txn,
        &id,
        &ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        },
    )
    .await
    .unwrap();
    let retained = db::nic_firmware::baseline::update(&mut txn, id, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
        baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
            cards: vec![card.identity.clone()],
            submitted: vec![card.selector.clone()],
        });
        baseline.remember_current([card]);
        baseline.clone()
    })
    .await
    .unwrap();
    txn.commit().await.unwrap();

    env.api
        .trigger_managed_host_reset(reset_request(id.into(), Mode::Set))
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_until_state_condition_with_requeue(
        &id,
        16,
        false,
        |machine| {
            matches!(machine.current_state(), ManagedHostState::DPUInit { dpu_states }
            if matches!(dpu_states.states.get(&dpu), Some(DpuInitState::DpfStates {
                state: DpfState::WaitingForReady { .. }
            })))
        },
    )
    .await;
    assert!(
        host.host()
            .db_machine(&env.pool)
            .await
            .reset_requested
            .is_none()
    );

    // The watcher records this action for any NodeEffect, including the hold
    // owned by provisioning. Its ordinary release must still run exactly once.
    let before = releases.load(Ordering::SeqCst);
    let action = db::machine_pending_action::request(
        &mut env.pool.acquire().await.unwrap(),
        &id,
        MachinePendingActionKind::DpuServiceSync,
    )
    .await
    .unwrap();
    env.run_machine_state_controller_iteration_without_requeue()
        .await;
    assert!(
        matches!(host_state(&env, &host).await, ManagedHostState::DPUInit { dpu_states }
        if matches!(dpu_states.states.get(&dpu), Some(DpuInitState::DpfStates {
            state: DpfState::DeviceReady
        })))
    );
    assert_eq!(releases.load(Ordering::SeqCst), before + 1);
    let history = db::machine_pending_action::find_all_for_machine(&env.pool, &id)
        .await
        .unwrap();
    let completed = history
        .iter()
        .find(|record| record.requested_at == action.requested_at)
        .unwrap();
    assert_eq!(
        completed.completed_by,
        Some(MachinePendingActionActor::Automatic)
    );
    assert!(completed.completed_at.is_some());
    assert_eq!(
        db::nic_firmware::baseline::find(&env.pool, id)
            .await
            .unwrap(),
        Some(retained)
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
