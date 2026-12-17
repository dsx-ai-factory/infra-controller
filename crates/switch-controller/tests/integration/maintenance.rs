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

//! Switch maintenance admission, completion, retry, and request replacement.

use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialWriter, Credentials,
};
use carbide_switch_controller::context::{
    SwitchStateHandlerContextObjects, SwitchStateHandlerServices,
};
use carbide_switch_controller::handler::SwitchStateHandler;
use carbide_switch_controller::metrics::SwitchMetrics;
use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
use carbide_uuid::rack::RackProfileId;
use carbide_uuid::switch::SwitchId;
use component_manager::mock::MockNvSwitchManager;
use component_manager::nv_switch_manager::ConfigureSwitchCertificateJobStatus;
use db::{TransactionVending as _, switch as db_switch};
use librms::RackManagerError;
use librms::protos::rack_manager as rms;
use model::component_manager::ConfigureSwitchCertificateState;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::switch::{
    ConfigureCertificateState, ConfiguringState, Switch, SwitchControllerState,
    SwitchMaintenanceOperation,
};
use model::test_support::TEST_RMS_RACK_PROFILE_ID;
use rpc::common::SystemPowerControl;
use rpc::forge::component_power_control_request::Target;
use rpc::forge::forge_server::Forge;
use rpc::forge::{ComponentPowerControlRequest, SwitchIdList, SwitchesByIdsRequest};
use state_controller::db_write_batch::DbWriteBatch;
use state_controller::state_handler::{StateHandler, StateHandlerContext, StateHandlerOutcome};
use tonic::Request;

use crate::common::{
    ControllerEnv, default_switch_mtls_services, new_switch, set_switch_controller_state,
    set_switch_rack_id,
};
use crate::state_controller::{
    build_test_component_manager, mock_component_manager, run_switch_controller_with_services,
};

fn cm_power_action(operation: SwitchMaintenanceOperation) -> SystemPowerControl {
    match operation {
        SwitchMaintenanceOperation::PowerOn => SystemPowerControl::On,
        SwitchMaintenanceOperation::PowerOff { graceful: true } => {
            SystemPowerControl::GracefulShutdown
        }
        SwitchMaintenanceOperation::PowerOff { graceful: false } => SystemPowerControl::ForceOff,
        SwitchMaintenanceOperation::Reset { graceful: false } => SystemPowerControl::ForceRestart,
        SwitchMaintenanceOperation::Reset { graceful: true } => SystemPowerControl::GracefulRestart,
        SwitchMaintenanceOperation::ReconfigureCertificate => SystemPowerControl::On,
    }
}

async fn request_switch_maintenance_via_cm(
    env: &ControllerEnv,
    switch_id: &SwitchId,
    operation: SwitchMaintenanceOperation,
) {
    let response = env
        .api
        .component_power_control(Request::new(ComponentPowerControlRequest {
            target: Some(Target::SwitchIds(SwitchIdList {
                ids: vec![*switch_id],
            })),
            action: cm_power_action(operation) as i32,
            bypass_state_controller: false,
            credential_overrides: None,
        }))
        .await
        .expect("component_power_control should succeed")
        .into_inner();
    assert_eq!(response.results.len(), 1);
    assert_eq!(
        response.results[0].status(),
        rpc::forge::ComponentManagerStatusCode::Success,
        "{:?}",
        response.results
    );
}

async fn load_switch(env: &ControllerEnv, id: &SwitchId) -> Switch {
    let switches = env
        .api
        .find_switches_by_ids(Request::new(SwitchesByIdsRequest {
            switch_ids: vec![*id],
        }))
        .await
        .expect("find_switches_by_ids should succeed")
        .into_inner()
        .switches;
    assert_eq!(switches.len(), 1, "switch should exist");

    // The state handler operates on the full model, including fields such as
    // `switch_maintenance_requested` that are not exposed on the RPC Switch.
    db_switch::find_by_id(&env.pool, id)
        .await
        .unwrap()
        .expect("switch should exist")
}

async fn run_handler(
    services: &mut SwitchStateHandlerServices,
    state: &mut Switch,
) -> StateHandlerOutcome<SwitchControllerState> {
    let handler = SwitchStateHandler::default();
    let mut metrics = SwitchMetrics::default();
    let mut writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<SwitchStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services,
        metrics: &mut metrics,
        pending_db_writes: &mut writes,
    };
    let controller_state = state.controller_state.value.clone();
    let switch_id = state.id;
    handler
        .handle_object_state(&switch_id, state, &controller_state, &mut ctx)
        .await
        .expect("state handler should not return an error result")
}

async fn commit_and_extract_transition(
    mut outcome: StateHandlerOutcome<SwitchControllerState>,
) -> Option<SwitchControllerState> {
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await.unwrap();
    }
    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => Some(next_state),
        _ => None,
    }
}

fn services_without_component_manager(env: &ControllerEnv) -> SwitchStateHandlerServices {
    SwitchStateHandlerServices {
        instrumentation: env.api.instrumentation().clone(),
        db_pool: env.pool.clone(),
        component_manager: None,
        credential_manager: env.test_credential_manager.clone(),
        switch_mtls_services: default_switch_mtls_services(),
        per_object_metrics_registry: env.per_object_metrics_registry.clone(),
        bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
        bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
            db::credential_rotation::CredentialRotationType::Bmc,
        ),
        bmc_rotation_enabled: false,
        nvos_prober: crate::common::reachable_prober(),
    }
}

async fn services_with_component_manager(env: &ControllerEnv) -> SwitchStateHandlerServices {
    SwitchStateHandlerServices {
        instrumentation: env.api.instrumentation().clone(),
        db_pool: env.pool.clone(),
        component_manager: build_test_component_manager(env, env.rms_sim.as_rms_client()).await,
        credential_manager: env.test_credential_manager.clone(),
        switch_mtls_services: default_switch_mtls_services(),
        per_object_metrics_registry: env.per_object_metrics_registry.clone(),
        bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
        bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
            db::credential_rotation::CredentialRotationType::Bmc,
        ),
        bmc_rotation_enabled: false,
        nvos_prober: crate::common::reachable_prober(),
    }
}

#[sqlx_test]
async fn ready_transitions_to_maintenance_when_request_is_set(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    request_switch_maintenance_via_cm(
        &env,
        &switch_id,
        SwitchMaintenanceOperation::PowerOff { graceful: false },
    )
    .await;

    {
        let mut txn = pool.acquire().await?;
        set_switch_controller_state(&mut txn, &switch_id, SwitchControllerState::Ready).await?;
    }

    let mut switch = load_switch(&env, &switch_id).await;
    let mut services = services_without_component_manager(&env);
    let outcome = run_handler(&mut services, &mut switch).await;

    assert!(matches!(
        outcome,
        StateHandlerOutcome::Transition {
            next_state: SwitchControllerState::Maintenance {
                operation: SwitchMaintenanceOperation::PowerOff { graceful: false },
                configure_certificate: None,
                ..
            },
            ..
        }
    ));

    Ok(())
}

/// `Ready` must not dispatch maintenance power operations while idling.
#[sqlx_test]
async fn ready_state_does_not_invoke_power_control(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    {
        let mut txn = pool.acquire().await?;
        set_switch_controller_state(&mut txn, &switch_id, SwitchControllerState::Ready).await?;
    }

    let mut services = services_with_component_manager(&env).await;
    let mut switch = load_switch(&env, &switch_id).await;
    let outcome = run_handler(&mut services, &mut switch).await;
    let _ = commit_and_extract_transition(outcome).await;

    let calls = env.rms_sim.submitted_batch_set_power_state_requests().await;
    assert!(
        calls.is_empty(),
        "Ready state must not call batch_set_power_state"
    );

    Ok(())
}

#[sqlx_test]
async fn reset_preserves_restart_intent_through_queue_and_controller_reload(pool: sqlx::PgPool) {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await.unwrap();
    let rack = env
        .harness
        .create_rack(RackProfileId::new(TEST_RMS_RACK_PROFILE_ID))
        .await;
    let bmc_mac_address = load_switch(&env, &switch_id).await.bmc_mac_address.unwrap();
    for key in [
        CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
        },
        CredentialKey::SwitchNvosAdmin { bmc_mac_address },
    ] {
        env.test_credential_manager
            .set_credentials(
                &key,
                &Credentials::UsernamePassword {
                    username: "admin".into(),
                    password: "password".into(),
                },
            )
            .await
            .unwrap();
    }
    let mut txn = pool.txn_begin().await.unwrap();
    set_switch_rack_id(&mut txn, &switch_id, &rack.id)
        .await
        .unwrap();
    set_switch_controller_state(&mut txn, &switch_id, SwitchControllerState::Ready)
        .await
        .unwrap();
    txn.commit().await.unwrap();

    for (graceful, expected) in [
        (true, rms::PowerOperation::GracefulRestart),
        (false, rms::PowerOperation::ForceRestart),
    ] {
        let operation = SwitchMaintenanceOperation::Reset { graceful };
        request_switch_maintenance_via_cm(&env, &switch_id, operation).await;
        if !graceful {
            // Persist a predecessor request directly, without using the new Rust serializer.
            sqlx::query("UPDATE switches SET switch_maintenance_requested = $1 WHERE id = $2")
                .bind(serde_json::json!({
                    "requested_at": "2026-10-01T00:00:00Z",
                    "initiator": "component-manager",
                    "operation": { "operation": "reset" }
                }))
                .bind(switch_id)
                .execute(&pool)
                .await
                .unwrap();
        }
        let queued = load_switch(&env, &switch_id).await;
        assert_eq!(queued.controller_state.value, SwitchControllerState::Ready);
        let request = queued.switch_maintenance_requested.unwrap();
        assert_eq!(request.operation, operation);

        if graceful {
            let rejected = env
                .api
                .component_power_control(Request::new(ComponentPowerControlRequest {
                    target: Some(Target::SwitchIds(SwitchIdList {
                        ids: vec![switch_id],
                    })),
                    action: SystemPowerControl::AcPowercycle as i32,
                    bypass_state_controller: false,
                    credential_overrides: None,
                }))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(rejected.results.len(), 1);
            assert_eq!(
                rejected.results[0].status,
                rpc::forge::ComponentManagerStatusCode::InternalError as i32
            );
            assert!(
                rejected.results[0]
                    .error
                    .contains("does not support AC power cycle")
            );
            let unchanged = load_switch(&env, &switch_id).await;
            assert_eq!(
                unchanged.switch_maintenance_requested,
                Some(request.clone())
            );
            assert_eq!(
                unchanged.controller_state.value,
                SwitchControllerState::Ready
            );
            assert!(
                env.rms_sim
                    .submitted_batch_set_power_state_requests()
                    .await
                    .is_empty()
            );
        }

        env.run_switch_controller_iteration().await;
        assert_eq!(
            load_switch(&env, &switch_id).await.controller_state.value,
            SwitchControllerState::maintenance_for_request(request)
        );
        env.rms_sim
            .queue_batch_set_power_state_response(Ok(rms::BatchSetPowerStateResponse {
                response: Some(rms::NodeBatchResponse {
                    status: rms::ReturnCode::Success as i32,
                    ..Default::default()
                }),
            }))
            .await;
        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            services_with_component_manager(&env).await,
        )
        .await;
        let completed = load_switch(&env, &switch_id).await;
        assert_eq!(
            completed.controller_state.value,
            SwitchControllerState::Ready
        );
        assert!(completed.switch_maintenance_requested.is_none());
        let calls = env.rms_sim.submitted_batch_set_power_state_requests().await;
        assert_eq!(calls.last().unwrap().operation, expected as i32);
        for _ in 0..2 {
            env.run_switch_controller_iteration().await;
        }
        assert_eq!(
            env.rms_sim
                .submitted_batch_set_power_state_requests()
                .await
                .len(),
            calls.len(),
            "completed reset must not be dispatched again"
        );
        assert_eq!(
            load_switch(&env, &switch_id).await.controller_state.value,
            SwitchControllerState::Ready
        );
    }
}

#[sqlx_test]
async fn preserves_replacement_maintenance_after_power_completion(pool: sqlx::PgPool) {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = create_dispatchable_switch(&env).await;

    // A request arriving during dispatch survives completion and replaces a
    // failed operation before another RMS attempt.
    for succeeds in [true, false] {
        request_switch_maintenance_via_cm(&env, &switch_id, SwitchMaintenanceOperation::PowerOn)
            .await;
        env.run_switch_controller_iteration().await;
        let entered = load_switch(&env, &switch_id).await;
        let original = entered.switch_maintenance_requested.clone().unwrap();
        assert_eq!(
            entered.controller_state.value,
            SwitchControllerState::maintenance_for_request(original.clone())
        );
        env.rms_sim
            .queue_batch_set_power_state_response(Ok(rms::BatchSetPowerStateResponse {
                response: Some(rms::NodeBatchResponse {
                    status: if succeeds {
                        rms::ReturnCode::Success
                    } else {
                        rms::ReturnCode::Failure
                    } as i32,
                    message: "injected power response".into(),
                    ..Default::default()
                }),
            }))
            .await;
        let (arrival, release) = env.rms_sim.block_next_batch_set_power_state().await;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(env.run_switch_controller_iteration(), async {
                arrival.await.unwrap();
                request_switch_maintenance_via_cm(
                    &env,
                    &switch_id,
                    SwitchMaintenanceOperation::PowerOff { graceful: true },
                )
                .await;
                release.send(()).unwrap();
            });
        })
        .await
        .expect("blocked power call and replacement request should finish");

        let completed = load_switch(&env, &switch_id).await;
        if succeeds {
            assert_eq!(
                completed.controller_state.value,
                SwitchControllerState::Ready
            );
        } else {
            assert_failed_attempt(&entered, &completed, "injected power response");
        }
        let replacement = completed.switch_maintenance_requested.unwrap();
        assert_ne!(original, replacement);
        assert_eq!(
            replacement.operation,
            SwitchMaintenanceOperation::PowerOff { graceful: true }
        );
        let dispatched = env
            .rms_sim
            .submitted_batch_set_power_state_requests()
            .await
            .len();

        env.run_switch_controller_iteration().await;
        assert_eq!(
            load_switch(&env, &switch_id).await.controller_state.value,
            SwitchControllerState::maintenance_for_request(replacement)
        );
        assert_eq!(
            env.rms_sim
                .submitted_batch_set_power_state_requests()
                .await
                .len(),
            dispatched,
            "superseded operation was dispatched again"
        );
        env.rms_sim
            .queue_batch_set_power_state_response(Ok(rms::BatchSetPowerStateResponse {
                response: Some(rms::NodeBatchResponse {
                    status: rms::ReturnCode::Success as i32,
                    ..Default::default()
                }),
            }))
            .await;
        env.run_switch_controller_iteration().await;
        let completed = load_switch(&env, &switch_id).await;
        assert_eq!(
            completed.controller_state.value,
            SwitchControllerState::Ready
        );
        assert!(completed.switch_maintenance_requested.is_none());
        let calls = env.rms_sim.submitted_batch_set_power_state_requests().await;
        assert_eq!(
            calls.last().unwrap().operation,
            rms::PowerOperation::Off as i32
        );
    }
}

/// The reported RMS outage: a transport failure leaves the admitted PowerOn
/// pending, and a later iteration dispatches it again once RMS responds.
#[sqlx_test]
async fn power_on_retries_after_rms_transport_failure(pool: sqlx::PgPool) {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = create_dispatchable_switch(&env).await;
    request_switch_maintenance_via_cm(&env, &switch_id, SwitchMaintenanceOperation::PowerOn).await;
    env.run_switch_controller_iteration().await;
    let entered = load_switch(&env, &switch_id).await;
    let request = entered.switch_maintenance_requested.clone().unwrap();

    env.rms_sim
        .queue_batch_set_power_state_response(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("injected RMS outage"),
        )))
        .await;
    env.run_switch_controller_iteration().await;
    let failed = load_switch(&env, &switch_id).await;
    assert_failed_attempt(&entered, &failed, "injected RMS outage");
    assert_eq!(failed.switch_maintenance_requested, Some(request));

    env.rms_sim
        .queue_batch_set_power_state_response(Ok(rms::BatchSetPowerStateResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                ..Default::default()
            }),
        }))
        .await;
    env.run_switch_controller_iteration().await;
    let completed = load_switch(&env, &switch_id).await;
    assert_eq!(
        completed.controller_state.value,
        SwitchControllerState::Ready
    );
    assert!(completed.switch_maintenance_requested.is_none());

    env.run_switch_controller_iteration().await;
    let operations: Vec<i32> = env
        .rms_sim
        .submitted_batch_set_power_state_requests()
        .await
        .iter()
        .map(|request| request.operation)
        .collect();
    assert_eq!(operations, vec![rms::PowerOperation::On as i32; 2]);
}

/// Create a Ready switch in an RMS-backed rack with BMC and NVOS credentials,
/// so maintenance reaches RMS.
async fn create_dispatchable_switch(env: &ControllerEnv) -> SwitchId {
    let switch_id = new_switch(env, None, None).await.unwrap();
    let rack = env
        .harness
        .create_rack(RackProfileId::new(TEST_RMS_RACK_PROFILE_ID))
        .await;
    let bmc_mac_address = load_switch(env, &switch_id).await.bmc_mac_address.unwrap();
    for key in [
        CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
        },
        CredentialKey::SwitchNvosAdmin { bmc_mac_address },
    ] {
        env.test_credential_manager
            .set_credentials(
                &key,
                &Credentials::UsernamePassword {
                    username: "admin".into(),
                    password: "password".into(),
                },
            )
            .await
            .unwrap();
    }
    let mut txn = env.pool.txn_begin().await.unwrap();
    set_switch_rack_id(&mut txn, &switch_id, &rack.id)
        .await
        .unwrap();
    set_switch_controller_state(&mut txn, &switch_id, SwitchControllerState::Ready)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    switch_id
}

/// A failed attempt keeps the saved maintenance state for retry and persists
/// an error outcome that names the failure.
fn assert_failed_attempt(entered: &Switch, failed: &Switch, message: &str) {
    assert_eq!(
        failed.controller_state.value,
        entered.controller_state.value
    );
    assert_eq!(
        failed.controller_state.version,
        entered.controller_state.version
    );
    let Some(PersistentStateHandlerOutcome::Error { err, .. }) = &failed.controller_state_outcome
    else {
        panic!(
            "failed attempt must persist an error outcome, got {:?}",
            failed.controller_state_outcome
        );
    };
    assert!(err.contains(message), "{err}");
}

#[sqlx_test]
async fn reconfigure_certificate_from_error_resumes_bring_up_only_when_marked(pool: sqlx::PgPool) {
    let env = ControllerEnv::new(pool.clone()).await;

    for resume_bring_up in [true, false] {
        let switch_id = new_switch(&env, None, None).await.unwrap();
        let mut txn = pool.txn_begin().await.unwrap();
        set_switch_rack_id(&mut txn, &switch_id, &"rack-id-1".into())
            .await
            .unwrap();
        set_switch_controller_state(
            &mut txn,
            &switch_id,
            SwitchControllerState::Error {
                cause: "NVOS unreachable".into(),
                resume_bring_up,
            },
        )
        .await
        .unwrap();
        db_switch::set_switch_maintenance_requested(
            &mut txn,
            switch_id,
            "certificate-test",
            SwitchMaintenanceOperation::ReconfigureCertificate,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();

        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            services_without_component_manager(&env),
        )
        .await;

        let switch = load_switch(&env, &switch_id).await;
        if resume_bring_up {
            // Bring-up restarts at the certificate step, so password rotation
            // and validation still follow; the request is consumed.
            assert!(
                matches!(
                    switch.controller_state.value,
                    SwitchControllerState::Configuring {
                        config_state: ConfiguringState::ConfigureCertificate {
                            configure_certificate: ConfigureCertificateState::Start,
                            mtls_removed: true,
                            ..
                        },
                    }
                ),
                "got {:?}",
                switch.controller_state.value
            );
            assert!(switch.switch_maintenance_requested.is_none());
        } else {
            assert!(
                matches!(
                    switch.controller_state.value,
                    SwitchControllerState::Maintenance {
                        operation: SwitchMaintenanceOperation::ReconfigureCertificate,
                        ..
                    }
                ),
                "got {:?}",
                switch.controller_state.value
            );
        }
    }
}

#[sqlx_test]
async fn certificate_completion_preserves_replacement_after_controller_reload(pool: sqlx::PgPool) {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, Some("Switch4".into()), None)
        .await
        .unwrap();
    let bmc_mac_address = load_switch(&env, &switch_id).await.bmc_mac_address.unwrap();
    for key in [
        CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
        },
        CredentialKey::SwitchNvosAdmin { bmc_mac_address },
    ] {
        env.test_credential_manager
            .set_credentials(
                &key,
                &Credentials::UsernamePassword {
                    username: "admin".into(),
                    password: "password".into(),
                },
            )
            .await
            .unwrap();
    }
    let services = |job_state| {
        let mut services = services_without_component_manager(&env);
        services.component_manager = Some(mock_component_manager(std::sync::Arc::new(
            MockNvSwitchManager::default().with_certificate_job_status(
                ConfigureSwitchCertificateJobStatus {
                    failure: None,
                    state: job_state,
                    error: Some("injected certificate failure".into()),
                },
            ),
        )));
        services
    };

    for (job_state, legacy) in [
        (ConfigureSwitchCertificateState::Completed, false),
        (ConfigureSwitchCertificateState::Failed, false),
        (ConfigureSwitchCertificateState::Completed, true),
    ] {
        let mut txn = pool.txn_begin().await.unwrap();
        set_switch_rack_id(&mut txn, &switch_id, &"rack-id-1".into())
            .await
            .unwrap();
        set_switch_controller_state(&mut txn, &switch_id, SwitchControllerState::Ready)
            .await
            .unwrap();
        db_switch::set_switch_maintenance_requested(
            &mut txn,
            switch_id,
            "certificate-test",
            SwitchMaintenanceOperation::ReconfigureCertificate,
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            services(job_state),
        )
        .await;
        let original = load_switch(&env, &switch_id)
            .await
            .switch_maintenance_requested
            .unwrap();
        // Replace pending work after admission, before the accepted certificate
        // operation submits and persists its returned job ID.
        request_switch_maintenance_via_cm(
            &env,
            &switch_id,
            SwitchMaintenanceOperation::PowerOff { graceful: true },
        )
        .await;
        let replacement = load_switch(&env, &switch_id)
            .await
            .switch_maintenance_requested
            .unwrap();
        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            services(job_state),
        )
        .await;
        let started = load_switch(&env, &switch_id).await;
        assert_eq!(
            started.switch_maintenance_requested,
            Some(replacement.clone())
        );
        assert_eq!(
            started.controller_state.value,
            SwitchControllerState::Maintenance {
                operation: SwitchMaintenanceOperation::ReconfigureCertificate,
                request: Some(original),
                configure_certificate: Some(ConfigureCertificateState::WaitForComplete {
                    job_id: "mock-switch-cert-job".into()
                }),
            }
        );
        if legacy {
            // This is the persisted representation before requests were saved
            // with certificate jobs. The current pending request cannot fill it in.
            sqlx::query(
                "UPDATE switches SET controller_state = controller_state - 'request' WHERE id = $1",
            )
            .bind(switch_id)
            .execute(&pool)
            .await
            .unwrap();
        }
        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            services(job_state),
        )
        .await;
        let completed = load_switch(&env, &switch_id).await;
        assert_eq!(
            completed.switch_maintenance_requested,
            Some(replacement.clone())
        );
        assert!(matches!(
            (job_state, completed.controller_state.value),
            (
                ConfigureSwitchCertificateState::Completed,
                SwitchControllerState::Ready
            ) | (
                ConfigureSwitchCertificateState::Failed,
                SwitchControllerState::Error { .. }
            )
        ));

        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            services(job_state),
        )
        .await;
        assert_eq!(
            load_switch(&env, &switch_id).await.controller_state.value,
            SwitchControllerState::maintenance_for_request(replacement)
        );
        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            services(job_state),
        )
        .await;
        let completed = load_switch(&env, &switch_id).await;
        assert_eq!(
            completed.controller_state.value,
            SwitchControllerState::Ready
        );
        assert!(completed.switch_maintenance_requested.is_none());
    }
}
