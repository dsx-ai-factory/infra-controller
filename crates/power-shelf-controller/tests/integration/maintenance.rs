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

//! Power-shelf maintenance admission, completion, retry, and request
//! replacement. Controller iterations prove persistence and RMS dispatch;
//! direct handler tests cover the endpoint and credential preconditions.

use std::sync::Arc;

use carbide_power_shelf_controller::context::PowerShelfStateHandlerServices;
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialWriter, Credentials,
};
use carbide_secrets::test_support::credentials::TestCredentialManager;
use carbide_test_harness::prelude::*;
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::rack::{RackId, RackProfileId};
use component_manager::compute_tray_manager::Backend as ComputeBackend;
use component_manager::config::ComponentManagerConfig;
use component_manager::nv_switch_manager::Backend as NvSwitchBackend;
use component_manager::power_shelf_manager::Backend as PowerShelfBackend;
use db::{
    TransactionVending as _, expected_power_shelf as db_expected_power_shelf,
    power_shelf as db_power_shelf,
};
use librms::RackManagerError;
use librms::protos::rack_manager as rms;
use mac_address::MacAddress;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::expected_power_shelf::ExpectedPowerShelf;
use model::metadata::Metadata;
use model::power_shelf::{PowerShelf, PowerShelfControllerState, PowerShelfMaintenanceOperation};
use model::test_support::{TEST_RMS_RACK_PROFILE_ID, power_shelf_config};
use rpc::common::SystemPowerControl;
use rpc::forge::component_power_control_request::Target;
use rpc::forge::forge_server::Forge;
use rpc::forge::{ComponentPowerControlRequest, PowerShelfIdList};
use sqlx::PgConnection;
use state_controller::state_handler::StateHandlerOutcome;
use tonic::Request;

use crate::common::{
    ControllerEnv, extract_transition, load_power_shelf, run_handler, seed_pmc_endpoint,
    set_power_shelf_controller_state, try_run_handler,
};

const TEST_BMC_USER: &str = "root";
const TEST_BMC_PASSWORD: &str = "password";

#[sqlx_test]
async fn preserves_replacement_maintenance_after_power_completion(pool: PgPool) {
    let env = ControllerEnv::new(pool.clone()).await;
    let shelf_id = create_dispatchable_power_shelf(&env, "replacement maintenance").await;

    // A request arriving during dispatch survives completion and replaces a
    // failed operation before another RMS attempt.
    for succeeds in [true, false] {
        request_power_shelf_maintenance_via_cm(
            &env,
            &shelf_id,
            PowerShelfMaintenanceOperation::PowerOn,
        )
        .await;
        env.run_controller_iteration().await;
        let entered = load_power_shelf(&pool, &shelf_id).await;
        let original = entered.power_shelf_maintenance_requested.clone().unwrap();
        assert_eq!(
            entered.controller_state.value,
            PowerShelfControllerState::Maintenance {
                operation: original.operation,
                request: Some(original.clone())
            }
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
            tokio::join!(env.run_controller_iteration(), async {
                arrival.await.unwrap();
                request_power_shelf_maintenance_via_cm(
                    &env,
                    &shelf_id,
                    PowerShelfMaintenanceOperation::PowerOff { graceful: true },
                )
                .await;
                release.send(()).unwrap();
            });
        })
        .await
        .expect("blocked power call and replacement request should finish");

        let completed = load_power_shelf(&pool, &shelf_id).await;
        if succeeds {
            assert_eq!(
                completed.controller_state.value,
                PowerShelfControllerState::Ready
            );
        } else {
            assert_failed_attempt(&entered, &completed, "injected power response");
        }
        let replacement = completed.power_shelf_maintenance_requested.unwrap();
        assert_ne!(original, replacement);
        assert_eq!(
            replacement.operation,
            PowerShelfMaintenanceOperation::PowerOff { graceful: true }
        );
        let dispatched = env
            .rms_sim
            .submitted_batch_set_power_state_requests()
            .await
            .len();

        env.run_controller_iteration().await;
        assert_eq!(
            load_power_shelf(&pool, &shelf_id)
                .await
                .controller_state
                .value,
            PowerShelfControllerState::Maintenance {
                operation: replacement.operation,
                request: Some(replacement)
            }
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
        env.run_controller_iteration().await;
        let completed = load_power_shelf(&pool, &shelf_id).await;
        assert_eq!(
            completed.controller_state.value,
            PowerShelfControllerState::Ready
        );
        assert!(completed.power_shelf_maintenance_requested.is_none());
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
async fn power_on_retries_after_rms_transport_failure(pool: PgPool) {
    let env = ControllerEnv::new(pool.clone()).await;
    let shelf_id = create_dispatchable_power_shelf(&env, "transport retry").await;
    request_power_shelf_maintenance_via_cm(
        &env,
        &shelf_id,
        PowerShelfMaintenanceOperation::PowerOn,
    )
    .await;
    env.run_controller_iteration().await;
    let entered = load_power_shelf(&pool, &shelf_id).await;
    let request = entered.power_shelf_maintenance_requested.clone().unwrap();

    env.rms_sim
        .queue_batch_set_power_state_response(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("injected RMS outage"),
        )))
        .await;
    env.run_controller_iteration().await;
    let failed = load_power_shelf(&pool, &shelf_id).await;
    assert_failed_attempt(&entered, &failed, "injected RMS outage");
    assert_eq!(failed.power_shelf_maintenance_requested, Some(request));

    queue_power_success(&env).await;
    env.run_controller_iteration().await;
    let completed = load_power_shelf(&pool, &shelf_id).await;
    assert_eq!(
        completed.controller_state.value,
        PowerShelfControllerState::Ready
    );
    assert!(completed.power_shelf_maintenance_requested.is_none());

    env.run_controller_iteration().await;
    let operations: Vec<i32> = env
        .rms_sim
        .submitted_batch_set_power_state_requests()
        .await
        .iter()
        .map(|request| request.operation)
        .collect();
    assert_eq!(operations, vec![rms::PowerOperation::On as i32; 2]);
}

/// A legacy state did not record its request, so a failure retries the saved
/// operation instead of guessing that the pending request replaced it. Its
/// completion leaves that request pending, so it runs exactly once more.
#[sqlx_test]
async fn legacy_maintenance_retries_then_repeats_pending_request_once(pool: PgPool) {
    let env = ControllerEnv::new(pool.clone()).await;
    let shelf_id = create_dispatchable_power_shelf(&env, "legacy maintenance").await;
    request_power_shelf_maintenance_via_cm(
        &env,
        &shelf_id,
        PowerShelfMaintenanceOperation::PowerOff { graceful: true },
    )
    .await;
    let pending = load_power_shelf(&pool, &shelf_id)
        .await
        .power_shelf_maintenance_requested
        .unwrap();
    let mut txn = pool.txn_begin().await.unwrap();
    set_power_shelf_controller_state(
        &mut txn,
        &shelf_id,
        PowerShelfControllerState::Maintenance {
            operation: PowerShelfMaintenanceOperation::PowerOn,
            request: None,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let entered = load_power_shelf(&pool, &shelf_id).await;

    env.rms_sim
        .queue_batch_set_power_state_response(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("injected RMS outage"),
        )))
        .await;
    env.run_controller_iteration().await;
    let failed = load_power_shelf(&pool, &shelf_id).await;
    assert_failed_attempt(&entered, &failed, "injected RMS outage");
    assert_eq!(
        failed.power_shelf_maintenance_requested,
        Some(pending.clone())
    );

    queue_power_success(&env).await;
    env.run_controller_iteration().await;
    let completed = load_power_shelf(&pool, &shelf_id).await;
    assert_eq!(
        completed.controller_state.value,
        PowerShelfControllerState::Ready
    );
    assert_eq!(
        completed.power_shelf_maintenance_requested,
        Some(pending.clone())
    );

    env.run_controller_iteration().await;
    assert_eq!(
        load_power_shelf(&pool, &shelf_id)
            .await
            .controller_state
            .value,
        PowerShelfControllerState::Maintenance {
            operation: pending.operation,
            request: Some(pending)
        }
    );
    queue_power_success(&env).await;
    env.run_controller_iteration().await;
    env.run_controller_iteration().await;
    let settled = load_power_shelf(&pool, &shelf_id).await;
    assert_eq!(
        settled.controller_state.value,
        PowerShelfControllerState::Ready
    );
    assert!(settled.power_shelf_maintenance_requested.is_none());
    let operations: Vec<i32> = env
        .rms_sim
        .submitted_batch_set_power_state_requests()
        .await
        .iter()
        .map(|request| request.operation)
        .collect();
    assert_eq!(
        operations,
        vec![
            rms::PowerOperation::On as i32,
            rms::PowerOperation::On as i32,
            rms::PowerOperation::Off as i32,
        ]
    );
}

/// Create a Ready shelf in an RMS-backed rack with a resolvable PMC endpoint
/// and BMC credentials, so maintenance reaches RMS.
async fn create_dispatchable_power_shelf(env: &ControllerEnv, name: &str) -> PowerShelfId {
    let shelf_id = env
        .harness
        .create_power_shelf(power_shelf_config(name))
        .await
        .id;
    let rack = env
        .harness
        .create_rack(RackProfileId::new(TEST_RMS_RACK_PROFILE_ID))
        .await;
    let bmc_mac = seed_pmc_endpoint(&env.pool, shelf_id).await.unwrap();
    let mut txn = env.pool.txn_begin().await.unwrap();
    set_power_shelf_rack_and_bmc(&mut txn, &shelf_id, Some(&rack.id), Some(bmc_mac)).await;
    set_power_shelf_controller_state(&mut txn, &shelf_id, PowerShelfControllerState::Ready)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    env.credential_manager
        .set_credentials(
            &CredentialKey::BmcCredentials {
                credential_type: BmcCredentialType::BmcRoot {
                    bmc_mac_address: bmc_mac,
                },
            },
            &Credentials::UsernamePassword {
                username: TEST_BMC_USER.into(),
                password: TEST_BMC_PASSWORD.into(),
            },
        )
        .await
        .unwrap();
    shelf_id
}

async fn queue_power_success(env: &ControllerEnv) {
    env.rms_sim
        .queue_batch_set_power_state_response(Ok(rms::BatchSetPowerStateResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                ..Default::default()
            }),
        }))
        .await;
}

/// A failed attempt keeps the saved maintenance state for retry and persists
/// an error outcome that names the failure.
fn assert_failed_attempt(entered: &PowerShelf, failed: &PowerShelf, message: &str) {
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

fn cm_power_action(operation: PowerShelfMaintenanceOperation) -> SystemPowerControl {
    match operation {
        PowerShelfMaintenanceOperation::PowerOn => SystemPowerControl::On,
        PowerShelfMaintenanceOperation::PowerOff { graceful: true } => {
            SystemPowerControl::GracefulShutdown
        }
        PowerShelfMaintenanceOperation::PowerOff { graceful: false } => {
            SystemPowerControl::ForceOff
        }
    }
}

async fn commit_and_extract_transition(
    mut outcome: StateHandlerOutcome<PowerShelfControllerState>,
) -> Option<PowerShelfControllerState> {
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await.unwrap();
    }
    extract_transition(outcome)
}

async fn request_power_shelf_maintenance_via_cm(
    env: &ControllerEnv,
    power_shelf_id: &PowerShelfId,
    operation: PowerShelfMaintenanceOperation,
) {
    let response = env
        .harness
        .api()
        .component_power_control(Request::new(ComponentPowerControlRequest {
            target: Some(Target::PowerShelfIds(PowerShelfIdList {
                ids: vec![*power_shelf_id],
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

/// Build a `PowerShelfStateHandlerServices` whose `component_manager` may be
/// cleared (to exercise the "component manager not configured" path) while
/// preserving the rest of the test environment's services.
fn services_with_component_manager(
    env: &ControllerEnv,
    component_manager: Option<Arc<component_manager::component_manager::ComponentManager>>,
) -> PowerShelfStateHandlerServices {
    PowerShelfStateHandlerServices {
        instrumentation: env.harness.api().instrumentation().clone(),
        db_pool: env.pool.clone(),
        component_manager,
        // Force a credential manager that always resolves BMC creds via the
        // site-wide fallback. This avoids relying on whatever the test-env
        // happens to be seeded with for BMC creds.
        credential_manager: Arc::new(TestCredentialManager::new(Credentials::UsernamePassword {
            username: TEST_BMC_USER.into(),
            password: TEST_BMC_PASSWORD.into(),
        })),
        per_object_metrics_registry: env.per_object_metrics_registry.clone(),
        rack_firmware_reprovisioning_enabled: false,
        bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
        bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
            db::credential_rotation::CredentialRotationType::Bmc,
        ),
        bmc_rotation_enabled: false,
    }
}

async fn build_test_component_manager(
    env: &ControllerEnv,
    rms_client: Option<Arc<dyn librms::RmsApi>>,
) -> Option<Arc<component_manager::component_manager::ComponentManager>> {
    let config = ComponentManagerConfig {
        nv_switch_backend: NvSwitchBackend::Mock,
        power_shelf_backend: if rms_client.is_some() {
            PowerShelfBackend::Rms
        } else {
            PowerShelfBackend::Mock
        },
        compute_tray_backend: ComputeBackend::Mock,
        power_shelf_use_state_controller: true,
        ..Default::default()
    };
    let component_manager = component_manager::component_manager::build_component_manager(
        &config,
        env.rack_profiles.clone(),
        rms_client,
        None,
        Some(env.pool.clone()),
        None,
        None,
        carbide_instrument::Instrumentation::noop(),
    )
    .await
    .expect("test component manager should build");

    Some(Arc::new(component_manager))
}

/// Drive a power shelf into `Maintenance { operation }` with a maintenance
/// request set, exactly as if the gRPC handler had just persisted one.
async fn enter_maintenance(
    txn: &mut PgConnection,
    power_shelf_id: &PowerShelfId,
    operation: PowerShelfMaintenanceOperation,
) {
    db_power_shelf::set_power_shelf_maintenance_requested(
        txn,
        *power_shelf_id,
        "test-initiator",
        operation,
    )
    .await
    .unwrap();
    let request = db_power_shelf::find_by_id(&mut *txn, power_shelf_id)
        .await
        .unwrap()
        .unwrap()
        .power_shelf_maintenance_requested;
    set_power_shelf_controller_state(
        txn,
        power_shelf_id,
        PowerShelfControllerState::Maintenance { operation, request },
    )
    .await
    .unwrap();
}

/// Set the power shelf's BMC MAC and rack association directly. The
/// shared power shelf fixture leaves both as `None`, but the
/// handler's `batch_set_power_state` path needs both before it
/// will even attempt the BMC IP lookup.
///
/// `power_shelves.bmc_mac_address` is a FK into `expected_power_shelves`,
/// so when a `bmc_mac` is requested we first seed a matching expected row.
async fn set_power_shelf_rack_and_bmc(
    txn: &mut PgConnection,
    power_shelf_id: &PowerShelfId,
    rack_id: Option<&RackId>,
    bmc_mac: Option<MacAddress>,
) {
    if let Some(mac) = bmc_mac {
        db_expected_power_shelf::create(
            txn,
            ExpectedPowerShelf {
                expected_power_shelf_id: None,
                bmc_mac_address: mac,
                bmc_username: TEST_BMC_USER.into(),
                bmc_password: TEST_BMC_PASSWORD.into(),
                serial_number: format!("EPS-{mac}"),
                bmc_ip_address: None,
                metadata: Metadata::default(),
                rack_id: None,
                bmc_retain_credentials: None,
            },
        )
        .await
        .unwrap();
    }

    sqlx::query("UPDATE power_shelves SET rack_id = $1, bmc_mac_address = $2 WHERE id = $3")
        .bind(rack_id)
        .bind(bmc_mac)
        .bind(power_shelf_id)
        .execute(txn)
        .await
        .unwrap();
}

// ── PowerOn ─────────────────────────────────────────────────────────────────

#[sqlx_test]
async fn ready_transitions_to_maintenance_when_request_is_set_via_component_power_control(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let power_shelf_id = env
        .harness
        .create_power_shelf(power_shelf_config("CM power-off"))
        .await
        .id;

    request_power_shelf_maintenance_via_cm(
        &env,
        &power_shelf_id,
        PowerShelfMaintenanceOperation::PowerOff { graceful: false },
    )
    .await;

    {
        let mut txn = pool.acquire().await?;
        set_power_shelf_controller_state(
            txn.as_mut(),
            &power_shelf_id,
            PowerShelfControllerState::Ready,
        )
        .await?;
    }

    let mut shelf = load_power_shelf(&pool, &power_shelf_id).await;
    let mut services = services_with_component_manager(
        &env,
        build_test_component_manager(&env, env.rms_sim.as_rms_client()).await,
    );
    let outcome = run_handler(&mut services, &mut shelf).await;

    assert!(matches!(
        outcome,
        StateHandlerOutcome::Transition {
            next_state: PowerShelfControllerState::Maintenance {
                operation: PowerShelfMaintenanceOperation::PowerOff { graceful: false },
                ..
            },
            ..
        }
    ));

    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum MissingPrecondition {
    ComponentManager,
    RackAssociation,
    BmcMac,
    /// The shelf has a rack and BMC MAC, but no machine interface resolves
    /// its BMC IP.
    BmcIp,
}

/// Unmet dispatch preconditions fail the attempt before RMS is called and
/// leave the request pending for retry. The PowerOff row proves the failure
/// names the operation that was attempted.
#[sqlx_test]
async fn unmet_preconditions_retain_request_without_calling_rms(pool: sqlx::PgPool) {
    let env = ControllerEnv::new(pool.clone()).await;
    let cases = [
        (
            PowerShelfMaintenanceOperation::PowerOn,
            MissingPrecondition::ComponentManager,
            "(PowerOn): component manager not configured",
        ),
        (
            PowerShelfMaintenanceOperation::PowerOn,
            MissingPrecondition::RackAssociation,
            "(PowerOn): power shelf has no rack association",
        ),
        (
            PowerShelfMaintenanceOperation::PowerOn,
            MissingPrecondition::BmcMac,
            "has no BMC MAC address recorded",
        ),
        (
            PowerShelfMaintenanceOperation::PowerOn,
            MissingPrecondition::BmcIp,
            "no BMC IP found for power shelf",
        ),
        (
            PowerShelfMaintenanceOperation::PowerOff { graceful: true },
            MissingPrecondition::ComponentManager,
            "(PowerOff): component manager not configured",
        ),
    ];

    for (index, (operation, missing, expected)) in cases.into_iter().enumerate() {
        let power_shelf_id = env
            .harness
            .create_power_shelf(power_shelf_config(&format!("{operation:?} {missing:?}")))
            .await
            .id;
        let rack_id = env
            .harness
            .create_rack(RackProfileId::new(TEST_RMS_RACK_PROFILE_ID))
            .await
            .id;
        let bmc_mac = MacAddress::new([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, index as u8]);
        let mut txn = pool.txn_begin().await.unwrap();
        set_power_shelf_rack_and_bmc(
            &mut txn,
            &power_shelf_id,
            (!matches!(missing, MissingPrecondition::RackAssociation)).then_some(&rack_id),
            (!matches!(missing, MissingPrecondition::BmcMac)).then_some(bmc_mac),
        )
        .await;
        enter_maintenance(&mut txn, &power_shelf_id, operation).await;
        txn.commit().await.unwrap();
        let entered = load_power_shelf(&pool, &power_shelf_id).await;

        let component_manager = match missing {
            MissingPrecondition::ComponentManager => None,
            _ => build_test_component_manager(&env, env.rms_sim.as_rms_client()).await,
        };
        let mut services = services_with_component_manager(&env, component_manager);
        let mut shelf = entered.clone();
        let error = match try_run_handler(&mut services, &mut shelf).await {
            Ok(_) => panic!("{missing:?}: expected a retryable failure"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains(&format!("PowerShelf {power_shelf_id} maintenance"))
                && error.contains(expected),
            "{missing:?}: {error}"
        );
        assert_eq!(
            load_power_shelf(&pool, &power_shelf_id)
                .await
                .power_shelf_maintenance_requested,
            entered.power_shelf_maintenance_requested,
            "{missing:?}"
        );
    }

    assert!(
        env.rms_sim
            .submitted_batch_set_power_state_requests()
            .await
            .is_empty(),
        "RMS must not be called while a dispatch precondition is unmet"
    );
}

// ── Sanity: non-Maintenance state never reaches the by-device-list path ────

/// `Ready` should never invoke `batch_set_power_state`. This guards
/// against accidentally wiring the maintenance dispatch into other states.
#[sqlx_test]
async fn ready_state_does_not_invoke_rms_set_power_state(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let power_shelf_id = env
        .harness
        .create_power_shelf(power_shelf_config("Ready no-rms-call"))
        .await
        .id;
    {
        let mut txn = pool.acquire().await?;
        set_power_shelf_controller_state(
            txn.as_mut(),
            &power_shelf_id,
            PowerShelfControllerState::Ready,
        )
        .await
        .unwrap();
    }

    let mut services = services_with_component_manager(
        &env,
        build_test_component_manager(&env, env.rms_sim.as_rms_client()).await,
    );
    let mut shelf = load_power_shelf(&pool, &power_shelf_id).await;
    let outcome = run_handler(&mut services, &mut shelf).await;
    // We don't care about the outcome here, just that no by-device-list
    // call was made.
    let _ = commit_and_extract_transition(outcome).await;

    let calls = env.rms_sim.submitted_batch_set_power_state_requests().await;
    assert!(
        calls.is_empty(),
        "Ready state must not call batch_set_power_state"
    );

    Ok(())
}
