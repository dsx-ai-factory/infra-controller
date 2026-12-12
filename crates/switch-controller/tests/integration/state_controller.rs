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

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use carbide_secrets::credentials::{CredentialKey, CredentialWriter, Credentials};
use carbide_secrets::test_support::credentials::TestCredentialManager;
use carbide_switch_controller::context::SwitchStateHandlerServices;
use carbide_switch_controller::handler::SwitchStateHandler;
use carbide_switch_controller::io::SwitchStateControllerIO;
use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
use carbide_uuid::rack::RackId;
use component_manager::compute_tray_manager::Backend as ComputeBackend;
use component_manager::config::ComponentManagerConfig;
use component_manager::mock::MockNvSwitchManager;
use component_manager::nv_switch_manager::{
    Backend as NvSwitchBackend, ConfigureSwitchCertificateJobStatus,
};
use component_manager::power_shelf_manager::Backend as PowerShelfBackend;
use db::{TransactionVending as _, rack as db_rack, switch as db_switch};
use librms::protos::rack_manager::SwitchService;
use model::allocation_type::AllocationType;
use model::component_manager::ConfigureSwitchCertificateState;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::rack::{RackConfig, RackErrorRecoveryPolicy, RackState};
use model::switch::{
    ConfigureCertificateState, ConfiguringState, InitializingState, SwitchControllerState,
    SwitchDecommissioningState,
};
use model::test_support::rms_rack_profiles;
use rpc::forge::forge_server::Forge;
use rpc::forge::{AdminForceDeleteSwitchRequest, DecommissionSwitchRequest};
use state_controller::config::IterationConfig;
use state_controller::controller::StateController;
use tokio_util::sync::CancellationToken;
use tonic::Request;

use crate::common::{
    ControllerEnv, configure_certificate_start_state, configure_certificate_wait_state,
    default_switch_mtls_services, mark_switch_as_deleted, new_switch, set_switch_controller_state,
    set_switch_rack_id, transition_switch_controller_state,
};

fn firmware_only_activities() -> Vec<model::rack::MaintenanceActivity> {
    vec![model::rack::MaintenanceActivity::FirmwareUpgrade {
        firmware_version: None,
        components: vec![],
        force_update: false,
    }]
}

fn nvos_and_nmxc_activities() -> Vec<model::rack::MaintenanceActivity> {
    vec![
        model::rack::MaintenanceActivity::FirmwareUpgrade {
            firmware_version: None,
            components: vec![],
            force_update: false,
        },
        model::rack::MaintenanceActivity::NvosUpdate {
            config_json: String::new(),
        },
        model::rack::MaintenanceActivity::ConfigureNmxCluster,
    ]
}

#[sqlx_test]
async fn initializing_requires_only_the_primary_nvos_port_to_be_associated(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, Some("primary-wait".to_string()), None).await?;

    let mut txn = pool.txn_begin().await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch exists");
    let bmc_mac = switch.bmc_mac_address.expect("switch has a BMC MAC");
    let mut expected = db::expected_switch::find_by_bmc_mac_address(txn.as_mut(), bmc_mac)
        .await?
        .expect("expected switch exists");
    let non_primary = expected.nvos_interfaces[0].mac_address;
    let primary = "02:00:00:ff:00:01".parse()?;
    expected.nvos_interfaces = vec![
        model::expected_switch::ExpectedNvosInterface {
            mac_address: primary,
            is_primary: true,
        },
        model::expected_switch::ExpectedNvosInterface {
            mac_address: non_primary,
            is_primary: false,
        },
    ];
    db::expected_switch::update(&mut txn, &expected).await?;
    set_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        SwitchControllerState::Initializing {
            initializing_state: InitializingState::WaitForOsMachineInterface,
        },
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let mut txn = pool.txn_begin().await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch exists");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Initializing {
            initializing_state: InitializingState::WaitForOsMachineInterface
        }
    ));
    let interfaces = db::machine_interface::find_by_mac_address(txn.as_mut(), non_primary).await?;
    assert_eq!(interfaces[0].switch_id, Some(switch_id));

    // Make the discovered port primary; the still-unknown secondary must not
    // prevent initialization from advancing.
    for interface in &mut expected.nvos_interfaces {
        interface.is_primary = interface.mac_address == non_primary;
    }
    db::expected_switch::update(&mut txn, &expected).await?;
    txn.commit().await?;
    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch exists");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::DisableMtls {
                disable_mtls: model::switch::DisableMtlsState::Start,
            },
        }
    ));
    Ok(())
}

#[sqlx_test]
async fn initializing_enters_error_when_a_multi_port_switch_has_no_primary(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, Some("missing-primary".to_string()), None).await?;

    let mut txn = pool.txn_begin().await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch exists");
    let bmc_mac = switch.bmc_mac_address.expect("switch has a BMC MAC");
    let mut expected = db::expected_switch::find_by_bmc_mac_address(txn.as_mut(), bmc_mac)
        .await?
        .expect("expected switch exists");
    expected.nvos_interfaces[0].is_primary = false;
    expected
        .nvos_interfaces
        .push(model::expected_switch::ExpectedNvosInterface {
            mac_address: "02:00:00:ff:00:02".parse()?,
            is_primary: false,
        });
    db::expected_switch::update(&mut txn, &expected).await?;
    set_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        SwitchControllerState::Initializing {
            initializing_state: InitializingState::WaitForOsMachineInterface,
        },
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch exists");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Error { ref cause, .. }
            if cause.contains("No primary NVOS port")
    ));
    Ok(())
}

/// Empty activities means all phases, matching rack `MaintenanceScope::should_run`.
fn all_phases_activities() -> Vec<model::rack::MaintenanceActivity> {
    vec![]
}

#[sqlx_test]
async fn decommission_request_enters_rms_workflow(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    set_switch_rack_id(txn.as_mut(), &switch_id, &"rack-id-1".into()).await?;
    transition_switch_controller_state(txn.as_mut(), &switch_id, SwitchControllerState::Ready)
        .await?;
    txn.commit().await?;

    env.api
        .decommission_switch(Request::new(DecommissionSwitchRequest {
            switch_id: Some(switch_id),
        }))
        .await?;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(switch.decommission_requested);

    env.run_switch_controller_iteration().await;
    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(!switch.decommission_requested);
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Decommissioning {
            decommissioning_state: SwitchDecommissioningState::SuppressingSiteExplorer,
        }
    ));
    let bmc_mac = switch
        .bmc_mac_address
        .expect("switch fixture should have a BMC MAC");

    env.run_switch_controller_iteration().await;
    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Decommissioning {
            decommissioning_state: SwitchDecommissioningState::SuppressingSiteExplorer,
        }
    ));
    let suppression = db::bmc_suppression::find(
        &pool,
        bmc_mac,
        model::bmc_suppression::BmcSuppressionSubsystem::SiteExplorer,
        model::bmc_suppression::BmcSuppressionSource::Decommissioning,
    )
    .await?
    .expect("Site Explorer suppression should be requested");
    assert!(suppression.acknowledged_at.is_none());

    let mut txn = pool.txn_begin().await?;
    assert!(
        db::bmc_suppression::acknowledge(
            txn.as_mut(),
            bmc_mac,
            model::bmc_suppression::BmcSuppressionSubsystem::SiteExplorer,
        )
        .await?
    );
    txn.commit().await?;

    env.run_switch_controller_iteration().await;
    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Decommissioning {
            decommissioning_state: SwitchDecommissioningState::FactoryResetNvos,
        }
    ));

    Ok(())
}

#[sqlx_test]
async fn force_delete_switch_clears_associated_mac_state(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let cases = [
        (new_switch(&env, None, None).await?, false, "2001:db8::10"),
        (new_switch(&env, None, None).await?, true, "2001:db8::11"),
    ];
    let unrelated_address: IpAddr = "192.0.2.100".parse()?;
    let mut txn = pool.txn_begin().await?;
    db::explored_endpoints::insert(unrelated_address, &Default::default(), false, &mut txn).await?;
    txn.commit().await?;

    for (switch_id, delete_interfaces, ipv6_address) in cases {
        let mut txn = pool.txn_begin().await?;
        let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
            .await?
            .expect("switch exists");
        let bmc_mac = switch.bmc_mac_address.expect("switch has a BMC MAC");
        let interface = db::machine_interface::find_by_mac_address(txn.as_mut(), bmc_mac)
            .await?
            .pop()
            .expect("switch has a BMC interface");
        let addresses = [interface.addresses[0], ipv6_address.parse()?];
        db::machine_interface_address::insert(
            txn.as_mut(),
            interface.id,
            addresses[1],
            AllocationType::Dhcp,
        )
        .await?;
        for address in addresses {
            db::explored_endpoints::insert(address, &Default::default(), false, &mut txn).await?;
        }
        txn.commit().await?;

        let response = env
            .api
            .admin_force_delete_switch(Request::new(AdminForceDeleteSwitchRequest {
                switch_id: Some(switch_id),
                delete_interfaces,
                delete_bmc_suppressions: true,
            }))
            .await?
            .into_inner();

        assert!(db_switch::find_by_id(&pool, &switch_id).await?.is_none());
        assert_eq!(
            response.interfaces_deleted,
            if delete_interfaces { 2 } else { 0 }
        );
        assert!(
            db::explored_endpoints::find_by_ips(&pool, addresses.to_vec())
                .await?
                .is_empty(),
            "all BMC aliases must be removed with delete_interfaces={delete_interfaces}"
        );
        assert_eq!(
            db::machine_interface::find_by_ip(&pool, addresses[0])
                .await?
                .is_none(),
            delete_interfaces,
        );
        assert_eq!(
            db::explored_endpoints::find_by_ips(&pool, vec![unrelated_address])
                .await?
                .len(),
            1,
        );
    }

    Ok(())
}

/// Builds a test component manager using RMS when a client is provided.
pub(super) async fn build_test_component_manager(
    env: &ControllerEnv,
    rms_client: Option<Arc<dyn librms::RmsApi>>,
) -> Option<Arc<component_manager::component_manager::ComponentManager>> {
    let config = ComponentManagerConfig {
        nv_switch_backend: if rms_client.is_some() {
            NvSwitchBackend::Rms
        } else {
            NvSwitchBackend::Mock
        },
        power_shelf_backend: PowerShelfBackend::Mock,
        compute_tray_backend: ComputeBackend::Mock,
        nv_switch_use_state_controller: true,
        ..Default::default()
    };
    let component_manager = component_manager::component_manager::build_component_manager(
        &config,
        rms_rack_profiles(),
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

/// Runs one switch controller iteration with the provided services.
pub(super) async fn run_switch_controller_with_services(
    pool: sqlx::PgPool,
    work_lock_manager_handle: db::work_lock_manager::WorkLockManagerHandle,
    services: SwitchStateHandlerServices,
) {
    let cancel_token = CancellationToken::new();
    let mut controller = StateController::<SwitchStateControllerIO>::builder()
        .iteration_config(IterationConfig {
            iteration_time: Duration::from_millis(50),
            processor_dispatch_interval: Duration::from_millis(10),
            ..Default::default()
        })
        .database(pool, work_lock_manager_handle, &services.instrumentation)
        .processor_id(uuid::Uuid::new_v4().to_string())
        .services(services.into())
        .state_handler(Arc::new(SwitchStateHandler::default()))
        .build_for_manual_iterations(cancel_token)
        .unwrap();
    // Keep intermediate-state assertions independent of task completion order.
    // Follow-up transitions run on the next explicit iteration.
    controller.run_single_iteration_ext(false).await;
}

/// Builds a component manager around the provided NVSwitch manager.
pub(super) fn mock_component_manager(
    nv_switch: Arc<dyn component_manager::nv_switch_manager::NvSwitchManager>,
) -> Arc<component_manager::component_manager::ComponentManager> {
    Arc::new(component_manager::component_manager::ComponentManager::new(
        nv_switch,
        Arc::new(component_manager::mock::MockPowerShelfManager),
        Arc::new(component_manager::mock::MockComputeTrayManager),
        false,
        false,
        false,
    ))
}

#[sqlx_test]
async fn test_configure_certificate_start_skips_without_rack_id(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        configure_certificate_start_state(),
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::RotateOsPassword,
        }
    ));
    assert!(switch.rack_id.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_configure_certificate_start_skips_without_component_manager(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;
    let rack_id = "rack-id-1".into();

    let mut txn = pool.txn_begin().await?;
    set_switch_rack_id(txn.as_mut(), &switch_id, &rack_id).await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        configure_certificate_start_state(),
    )
    .await?;
    txn.commit().await?;

    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        SwitchStateHandlerServices {
            instrumentation: env.api.instrumentation().clone(),
            db_pool: pool.clone(),
            component_manager: None,
            credential_manager: env.test_credential_manager.clone(),
            switch_mtls_services: default_switch_mtls_services(),
            per_object_metrics_registry: carbide_health_metrics::PerObjectMetricsRegistry::new(
                Vec::new(),
                std::time::Duration::from_secs(60),
            ),
            bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
            bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                db::credential_rotation::CredentialRotationType::Bmc,
            ),
            bmc_rotation_enabled: false,
            nvos_prober: crate::common::reachable_prober(),
        },
    )
    .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::RotateOsPassword,
        }
    ));

    Ok(())
}

#[sqlx_test]
async fn test_configure_certificate_start_transitions_to_wait_for_complete_with_rack_id(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;

    let switch_id = new_switch(&env, Some("Switch4".to_string()), None).await?;

    let bmc_mac_address = db_switch::find_switch_endpoints_by_ids(&pool, &[switch_id])
        .await?
        .first()
        .expect("switch endpoint row")
        .bmc_mac;

    let credential_key = CredentialKey::SwitchNvosAdmin { bmc_mac_address };

    let imported_credentials = Credentials::UsernamePassword {
        username: "nvos-admin".to_string(),
        password: "nvos-secret".to_string(),
    };

    env.test_credential_manager
        .set_credentials(&credential_key, &imported_credentials)
        .await
        .expect("failed to seed NVOS credentials");

    let mut txn = pool.txn_begin().await?;
    set_switch_rack_id(txn.as_mut(), &switch_id, &"rack-id-1".into()).await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        configure_certificate_start_state(),
    )
    .await?;
    txn.commit().await?;

    let mock_switch_manager = Arc::new(MockNvSwitchManager::default());

    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        SwitchStateHandlerServices {
            instrumentation: env.api.instrumentation().clone(),
            db_pool: pool.clone(),
            component_manager: Some(mock_component_manager(mock_switch_manager.clone())),
            credential_manager: env.test_credential_manager.clone(),
            switch_mtls_services: default_switch_mtls_services(),
            per_object_metrics_registry: carbide_health_metrics::PerObjectMetricsRegistry::new(
                Vec::new(),
                std::time::Duration::from_secs(60),
            ),
            bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
            bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                db::credential_rotation::CredentialRotationType::Bmc,
            ),
            bmc_rotation_enabled: false,
            nvos_prober: crate::common::reachable_prober(),
        },
    )
    .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::ConfigureCertificate {
                configure_certificate: ConfigureCertificateState::WaitForComplete {
                    ref job_id
                },
                ..
            },
        } if job_id == "mock-switch-cert-job"
    ));

    assert_eq!(switch.rack_id.as_ref(), Some(&"rack-id-1".into()));

    assert_eq!(
        mock_switch_manager.certificate_services(),
        vec![vec![
            SwitchService::NvueApi as i32,
            SwitchService::ScaleUpFabricTelemetryInterface as i32,
        ]]
    );

    assert_eq!(
        env.test_credential_manager
            .get_credentials_from_writer(&credential_key)
            .await
            .expect("failed to read imported NVOS credentials"),
        Some(imported_credentials)
    );

    Ok(())
}

#[sqlx_test]
async fn test_non_primary_with_only_cluster_services_skips_certificate_job(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, Some("Switch4".to_string()), None).await?;

    let mut txn = pool.txn_begin().await?;
    set_switch_rack_id(txn.as_mut(), &switch_id, &"rack-id-1".into()).await?;

    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        configure_certificate_start_state(),
    )
    .await?;

    txn.commit().await?;

    let mock_switch_manager = Arc::new(MockNvSwitchManager::default());

    let services = SwitchStateHandlerServices {
        instrumentation: env.api.instrumentation().clone(),
        db_pool: pool.clone(),
        component_manager: Some(mock_component_manager(mock_switch_manager.clone())),
        credential_manager: env.test_credential_manager.clone(),
        switch_mtls_services: vec![SwitchService::ScaleUpFabricManager as i32],
        per_object_metrics_registry: carbide_health_metrics::PerObjectMetricsRegistry::new(
            Vec::new(),
            Duration::from_secs(60),
        ),
        bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
        bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
            db::credential_rotation::CredentialRotationType::Bmc,
        ),
        bmc_rotation_enabled: false,
        nvos_prober: crate::common::reachable_prober(),
    };

    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        services.clone(),
    )
    .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert!(!switch.is_primary);

    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::RotateOsPassword,
        }
    ));

    let mut txn = pool.txn_begin().await?;

    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        SwitchControllerState::Maintenance {
            operation: model::switch::SwitchMaintenanceOperation::ReconfigureCertificate,
            request: None,
            configure_certificate: None,
        },
    )
    .await?;

    txn.commit().await?;

    run_switch_controller_with_services(pool.clone(), env.api.work_lock_manager_handle(), services)
        .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert_eq!(switch.controller_state.value, SwitchControllerState::Ready);
    assert!(mock_switch_manager.certificate_services().is_empty());

    Ok(())
}

#[sqlx_test]
async fn test_configure_certificate_start_seeds_expected_switch_credentials(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;

    let switch_id = new_switch(&env, Some("Switch4".to_string()), None).await?;

    let bmc_mac_address = db_switch::find_switch_endpoints_by_ids(&pool, &[switch_id])
        .await?
        .first()
        .expect("switch endpoint row")
        .bmc_mac;

    let credential_key = CredentialKey::SwitchNvosAdmin { bmc_mac_address };

    assert_eq!(
        env.test_credential_manager
            .get_credentials_from_writer(&credential_key)
            .await
            .expect("failed to check for existing NVOS credentials"),
        None
    );

    let mut txn = pool.txn_begin().await?;
    set_switch_rack_id(txn.as_mut(), &switch_id, &"rack-id-1".into()).await?;

    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        configure_certificate_start_state(),
    )
    .await?;

    txn.commit().await?;

    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        SwitchStateHandlerServices {
            instrumentation: env.api.instrumentation().clone(),
            db_pool: pool.clone(),
            component_manager: Some(mock_component_manager(Arc::new(
                MockNvSwitchManager::default(),
            ))),
            credential_manager: env.test_credential_manager.clone(),
            switch_mtls_services: default_switch_mtls_services(),
            per_object_metrics_registry: carbide_health_metrics::PerObjectMetricsRegistry::new(
                Vec::new(),
                std::time::Duration::from_secs(60),
            ),
            bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
            bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                db::credential_rotation::CredentialRotationType::Bmc,
            ),
            bmc_rotation_enabled: false,
            nvos_prober: crate::common::reachable_prober(),
        },
    )
    .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::ConfigureCertificate {
                configure_certificate: ConfigureCertificateState::WaitForComplete { .. },
                ..
            },
        }
    ));

    assert_eq!(
        env.test_credential_manager
            .get_credentials_from_writer(&credential_key)
            .await
            .expect("failed to read seeded NVOS credentials"),
        Some(Credentials::UsernamePassword {
            username: "nvos_admin1".to_string(),
            password: "nvos_pass1".to_string(),
        })
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_certificate_start_retries_after_credential_import(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let bmc_mac_address = db_switch::find_switch_endpoints_by_ids(&pool, &[switch_id])
        .await?
        .first()
        .expect("switch endpoint row")
        .bmc_mac;

    let credential_key = CredentialKey::SwitchNvosAdmin { bmc_mac_address };

    let mut txn = pool.txn_begin().await?;
    set_switch_rack_id(txn.as_mut(), &switch_id, &"rack-id-1".into()).await?;

    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        configure_certificate_start_state(),
    )
    .await?;

    txn.commit().await?;

    let services = || SwitchStateHandlerServices {
        instrumentation: env.api.instrumentation().clone(),
        db_pool: pool.clone(),
        component_manager: Some(mock_component_manager(Arc::new(
            MockNvSwitchManager::default(),
        ))),
        credential_manager: env.test_credential_manager.clone(),
        switch_mtls_services: default_switch_mtls_services(),
        per_object_metrics_registry: carbide_health_metrics::PerObjectMetricsRegistry::new(
            Vec::new(),
            std::time::Duration::from_secs(60),
        ),
        bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
        bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
            db::credential_rotation::CredentialRotationType::Bmc,
        ),
        bmc_rotation_enabled: false,
        nvos_prober: crate::common::reachable_prober(),
    };

    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        services(),
    )
    .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert_eq!(
        switch.controller_state.value,
        configure_certificate_start_state()
    );

    assert!(matches!(
        switch.controller_state_outcome.as_ref(),
        Some(PersistentStateHandlerOutcome::Wait { reason, .. })
            if reason == &format!("switch {switch_id}: waiting for NVOS admin credentials")
    ));

    env.test_credential_manager
        .set_credentials(
            &credential_key,
            &Credentials::UsernamePassword {
                username: "imported-admin".to_string(),
                password: "imported-secret".to_string(),
            },
        )
        .await
        .expect("failed to import NVOS credentials");

    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        services(),
    )
    .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::ConfigureCertificate {
                configure_certificate: ConfigureCertificateState::WaitForComplete { .. },
                ..
            },
        }
    ));

    Ok(())
}

#[sqlx_test]
async fn test_configure_certificate_wait_for_complete_transitions_to_rotate_os_password(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        configure_certificate_wait_state("mock-switch-cert-job"),
    )
    .await?;
    txn.commit().await?;

    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        SwitchStateHandlerServices {
            instrumentation: env.api.instrumentation().clone(),
            db_pool: pool.clone(),
            component_manager: Some(mock_component_manager(Arc::new(
                MockNvSwitchManager::default(),
            ))),
            credential_manager: env.test_credential_manager.clone(),
            switch_mtls_services: default_switch_mtls_services(),
            per_object_metrics_registry: carbide_health_metrics::PerObjectMetricsRegistry::new(
                Vec::new(),
                std::time::Duration::from_secs(60),
            ),
            bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
            bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                db::credential_rotation::CredentialRotationType::Bmc,
            ),
            bmc_rotation_enabled: false,
            nvos_prober: crate::common::reachable_prober(),
        },
    )
    .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::RotateOsPassword,
        }
    ));

    Ok(())
}

#[sqlx_test]
async fn test_configure_certificate_failure_retries_then_errors(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;

    // The ninth failure schedules another attempt; the tenth enters Error.
    for prior_failures in [8, 9] {
        let switch_id = new_switch(&env, None, None).await?;

        let mut txn = pool.txn_begin().await?;
        transition_switch_controller_state(
            txn.as_mut(),
            &switch_id,
            SwitchControllerState::Configuring {
                config_state: ConfiguringState::ConfigureCertificate {
                    configure_certificate: ConfigureCertificateState::WaitForComplete {
                        job_id: "mock-switch-cert-job".to_string(),
                    },
                    retry_count: prior_failures,
                    retry_at: None,
                    mtls_removed: false,
                    unknown_since: None,
                },
            },
        )
        .await?;
        txn.commit().await?;

        let failing_mock = MockNvSwitchManager::default().with_certificate_job_status(
            ConfigureSwitchCertificateJobStatus {
                failure: None,
                state: ConfigureSwitchCertificateState::Failed,
                error: Some("cert install failed".to_string()),
            },
        );
        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            SwitchStateHandlerServices {
                instrumentation: env.api.instrumentation().clone(),
                db_pool: pool.clone(),
                component_manager: Some(mock_component_manager(Arc::new(failing_mock))),
                credential_manager: env.test_credential_manager.clone(),
                switch_mtls_services: default_switch_mtls_services(),
                per_object_metrics_registry: carbide_health_metrics::PerObjectMetricsRegistry::new(
                    Vec::new(),
                    std::time::Duration::from_secs(60),
                ),
                bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
                bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                    db::credential_rotation::CredentialRotationType::Bmc,
                ),
                bmc_rotation_enabled: false,
                nvos_prober: crate::common::reachable_prober(),
            },
        )
        .await;

        let switch = db_switch::find_by_id(&pool, &switch_id)
            .await?
            .expect("switch should exist");
        if prior_failures == 8 {
            assert!(matches!(
                switch.controller_state.value,
                SwitchControllerState::Configuring {
                    config_state: ConfiguringState::ConfigureCertificate {
                        configure_certificate: ConfigureCertificateState::Start,
                        retry_count: 9,
                        retry_at: Some(retry_at),
                        mtls_removed: true,
                        unknown_since: None,
                    },
                } if retry_at > chrono::Utc::now()
            ));
        } else {
            assert!(matches!(
                switch.controller_state.value,
                SwitchControllerState::Error { ref cause, .. }
                    if cause.contains("cert install failed")
                        && cause.contains("after 10 attempts")
                        && cause.contains("mTLS restoration is incomplete")
            ));
        }
    }

    Ok(())
}

fn cert_services(
    env: &ControllerEnv,
    pool: &sqlx::PgPool,
    prober: Arc<dyn carbide_switch_controller::context::NvosProber>,
) -> SwitchStateHandlerServices {
    SwitchStateHandlerServices {
        instrumentation: env.api.instrumentation().clone(),
        db_pool: pool.clone(),
        component_manager: Some(mock_component_manager(Arc::new(
            MockNvSwitchManager::default(),
        ))),
        credential_manager: env.test_credential_manager.clone(),
        switch_mtls_services: default_switch_mtls_services(),
        per_object_metrics_registry: carbide_health_metrics::PerObjectMetricsRegistry::new(
            Vec::new(),
            std::time::Duration::from_secs(60),
        ),
        bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
        bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
            db::credential_rotation::CredentialRotationType::Bmc,
        ),
        bmc_rotation_enabled: false,
        nvos_prober: prober,
    }
}

#[sqlx_test]
async fn test_configure_certificate_restoration_is_never_skipped_without_component_manager(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;

    // Restoration is mandatory after a submitted job, and once removal succeeded
    // even before the first install attempt.
    for (retry_count, mtls_removed) in [(1, false), (0, true)] {
        let switch_id = new_switch(&env, None, None).await?;

        let mut txn = pool.txn_begin().await?;
        set_switch_rack_id(txn.as_mut(), &switch_id, &"rack-id-1".into()).await?;
        transition_switch_controller_state(
            txn.as_mut(),
            &switch_id,
            SwitchControllerState::Configuring {
                config_state: ConfiguringState::ConfigureCertificate {
                    configure_certificate: ConfigureCertificateState::Start,
                    retry_count,
                    retry_at: None,
                    mtls_removed,
                    unknown_since: None,
                },
            },
        )
        .await?;
        txn.commit().await?;

        let mut services = cert_services(&env, &pool, crate::common::reachable_prober());
        services.component_manager = None;
        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            services,
        )
        .await;

        let switch = db_switch::find_by_id(&pool, &switch_id)
            .await?
            .expect("switch should exist");
        assert!(
            matches!(
                switch.controller_state.value,
                SwitchControllerState::Error { ref cause, resume_bring_up: true }
                    if cause.contains("component manager not configured")
            ),
            "retry_count {retry_count}, mtls_removed {mtls_removed}: {:?}",
            switch.controller_state.value
        );
    }

    Ok(())
}

#[sqlx_test]
async fn test_unknown_certificate_job_status_keeps_job_id_then_errors(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const JOB_ID: &str = "mock-switch-cert-job";

    #[derive(Clone, Copy)]
    enum JobStatus {
        /// The component manager reports the job as in progress.
        Readable,
        /// No component manager is configured.
        Missing,
        /// The lookup fails with a backend error.
        LookupFails,
    }

    struct Case {
        scenario: &'static str,
        /// How long ago the status first became unreadable.
        unknown_for: Option<chrono::Duration>,
        status: JobStatus,
        check: fn(&SwitchControllerState) -> bool,
    }

    fn waiting_on_job(
        state: &SwitchControllerState,
    ) -> Option<Option<chrono::DateTime<chrono::Utc>>> {
        match state {
            SwitchControllerState::Configuring {
                config_state:
                    ConfiguringState::ConfigureCertificate {
                        configure_certificate: ConfigureCertificateState::WaitForComplete { job_id },
                        unknown_since,
                        ..
                    },
            } if job_id == JOB_ID => Some(*unknown_since),
            _ => None,
        }
    }

    let cases = [
        Case {
            scenario: "first unreadable poll keeps the job ID and starts the clock",
            unknown_for: None,
            status: JobStatus::Missing,
            check: |state| matches!(waiting_on_job(state), Some(Some(_))),
        },
        Case {
            scenario: "recent unreadable status keeps waiting on the same job",
            unknown_for: Some(chrono::Duration::minutes(1)),
            status: JobStatus::Missing,
            check: |state| matches!(waiting_on_job(state), Some(Some(_))),
        },
        Case {
            scenario: "status unreadable past the limit errors with the job ID",
            unknown_for: Some(chrono::Duration::hours(1)),
            status: JobStatus::Missing,
            check: |state| {
                matches!(
                    state,
                    SwitchControllerState::Error { cause, .. }
                        if cause.contains(JOB_ID) && cause.contains("unavailable")
                )
            },
        },
        Case {
            scenario: "failed lookup keeps the job ID and starts the clock",
            unknown_for: None,
            status: JobStatus::LookupFails,
            check: |state| matches!(waiting_on_job(state), Some(Some(_))),
        },
        Case {
            scenario: "failed lookup past the limit errors instead of retrying forever",
            unknown_for: Some(chrono::Duration::hours(1)),
            status: JobStatus::LookupFails,
            check: |state| {
                matches!(
                    state,
                    SwitchControllerState::Error { cause, .. }
                        if cause.contains(JOB_ID) && cause.contains("unavailable")
                )
            },
        },
        Case {
            scenario: "readable status resets the clock",
            unknown_for: Some(chrono::Duration::minutes(1)),
            status: JobStatus::Readable,
            check: |state| matches!(waiting_on_job(state), Some(None)),
        },
    ];

    let env = ControllerEnv::new(pool.clone()).await;

    for case in cases {
        let switch_id = new_switch(&env, None, None).await?;
        let unknown_since = case.unknown_for.map(|ago| chrono::Utc::now() - ago);
        let pending = SwitchControllerState::Configuring {
            config_state: ConfiguringState::ConfigureCertificate {
                configure_certificate: ConfigureCertificateState::WaitForComplete {
                    job_id: JOB_ID.to_string(),
                },
                retry_count: 0,
                retry_at: None,
                mtls_removed: true,
                unknown_since,
            },
        };

        let mut txn = pool.txn_begin().await?;
        transition_switch_controller_state(txn.as_mut(), &switch_id, pending).await?;
        txn.commit().await?;

        let mut services = cert_services(&env, &pool, crate::common::reachable_prober());
        services.component_manager = match case.status {
            JobStatus::Readable => Some(mock_component_manager(Arc::new(
                MockNvSwitchManager::default().with_certificate_job_status(
                    ConfigureSwitchCertificateJobStatus {
                        failure: None,
                        state: ConfigureSwitchCertificateState::InProgress,
                        error: None,
                    },
                ),
            ))),
            JobStatus::Missing => None,
            JobStatus::LookupFails => Some(mock_component_manager(Arc::new(
                MockNvSwitchManager::default().with_certificate_job_status_unavailable(),
            ))),
        };
        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            services,
        )
        .await;

        let switch = db_switch::find_by_id(&pool, &switch_id)
            .await?
            .expect("switch should exist");
        assert!(
            (case.check)(&switch.controller_state.value),
            "{}: got {:?}",
            case.scenario,
            switch.controller_state.value
        );
    }

    Ok(())
}

#[sqlx_test]
async fn test_rejected_submission_clears_nvos_unreachable_timer(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let bmc_mac_address = db_switch::find_switch_endpoints_by_ids(&pool, &[switch_id])
        .await?
        .first()
        .expect("switch endpoint row")
        .bmc_mac;
    env.test_credential_manager
        .set_credentials(
            &CredentialKey::SwitchNvosAdmin { bmc_mac_address },
            &Credentials::UsernamePassword {
                username: "admin".to_string(),
                password: "secret".to_string(),
            },
        )
        .await
        .expect("failed to set NVOS credentials");

    let mut txn = pool.txn_begin().await?;
    set_switch_rack_id(txn.as_mut(), &switch_id, &"rack-id-1".into()).await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::ConfigureCertificate {
                configure_certificate: ConfigureCertificateState::Start,
                retry_count: 0,
                retry_at: None,
                mtls_removed: true,
                unknown_since: Some(chrono::Utc::now() - chrono::Duration::minutes(14)),
            },
        },
    )
    .await?;
    txn.commit().await?;

    // NVOS answers but the component manager rejects the submission.
    let mut services = cert_services(&env, &pool, crate::common::reachable_prober());
    services.component_manager = Some(mock_component_manager(Arc::new(
        MockNvSwitchManager::default().with_certificate_submission_rejected(),
    )));
    run_switch_controller_with_services(pool.clone(), env.api.work_lock_manager_handle(), services)
        .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(
        matches!(
            switch.controller_state.value,
            SwitchControllerState::Configuring {
                config_state: ConfiguringState::ConfigureCertificate {
                    configure_certificate: ConfigureCertificateState::Start,
                    unknown_since: None,
                    retry_at: Some(_),
                    retry_count: 1,
                    mtls_removed: true,
                },
            }
        ),
        "got {:?}",
        switch.controller_state.value
    );

    // Repeated rejections are bounded: the tenth attempt ends in Error.
    let mut txn = pool.txn_begin().await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::ConfigureCertificate {
                configure_certificate: ConfigureCertificateState::Start,
                retry_count: 9,
                retry_at: None,
                mtls_removed: true,
                unknown_since: None,
            },
        },
    )
    .await?;
    txn.commit().await?;
    let mut services = cert_services(&env, &pool, crate::common::reachable_prober());
    services.component_manager = Some(mock_component_manager(Arc::new(
        MockNvSwitchManager::default().with_certificate_submission_rejected(),
    )));
    run_switch_controller_with_services(pool.clone(), env.api.work_lock_manager_handle(), services)
        .await;
    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(
        matches!(
            &switch.controller_state.value,
            SwitchControllerState::Error { cause, resume_bring_up: true }
                if cause.contains("submission failed after 10 attempts")
        ),
        "got {:?}",
        switch.controller_state.value
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_certificate_start_waits_for_nvos_reachable(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;
    let prober = crate::common::ScriptedNvosProber::new(false);

    let bmc_mac_address = db_switch::find_switch_endpoints_by_ids(&pool, &[switch_id])
        .await?
        .first()
        .expect("switch endpoint row")
        .bmc_mac;
    env.test_credential_manager
        .set_credentials(
            &CredentialKey::SwitchNvosAdmin { bmc_mac_address },
            &Credentials::UsernamePassword {
                username: "admin".to_string(),
                password: "secret".to_string(),
            },
        )
        .await
        .expect("failed to set NVOS credentials");

    let mut txn = pool.txn_begin().await?;
    set_switch_rack_id(txn.as_mut(), &switch_id, &"rack-id-1".into()).await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        configure_certificate_start_state(),
    )
    .await?;
    txn.commit().await?;

    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        cert_services(&env, &pool, prober.clone()),
    )
    .await;

    // First failed probe starts the unreachable clock.
    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::ConfigureCertificate {
                configure_certificate: ConfigureCertificateState::Start,
                unknown_since: Some(_),
                ..
            },
        }
    ));

    // Within the limit the switch keeps waiting.
    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        cert_services(&env, &pool, prober.clone()),
    )
    .await;
    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state_outcome.as_ref(),
        Some(PersistentStateHandlerOutcome::Wait { reason, .. })
            if reason.contains("waiting for NVOS to be reachable")
    ));

    // Past the limit it errors; then restore a fresh clock for the next phase.
    let unreachable_state = |ago: chrono::Duration| SwitchControllerState::Configuring {
        config_state: ConfiguringState::ConfigureCertificate {
            configure_certificate: ConfigureCertificateState::Start,
            retry_count: 0,
            retry_at: None,
            mtls_removed: true,
            unknown_since: Some(chrono::Utc::now() - ago),
        },
    };
    let mut txn = pool.txn_begin().await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        unreachable_state(chrono::Duration::minutes(16)),
    )
    .await?;
    txn.commit().await?;
    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        cert_services(&env, &pool, prober.clone()),
    )
    .await;
    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        &switch.controller_state.value,
        SwitchControllerState::Error { cause, resume_bring_up: true }
            if cause.contains("NVOS unreachable since")
                && cause.contains("mTLS restoration is incomplete")
    ));
    let mut txn = pool.txn_begin().await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        unreachable_state(chrono::Duration::minutes(1)),
    )
    .await?;
    txn.commit().await?;

    prober.set_reachable(true);
    run_switch_controller_with_services(
        pool.clone(),
        env.api.work_lock_manager_handle(),
        cert_services(&env, &pool, prober),
    )
    .await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::ConfigureCertificate {
                configure_certificate: ConfigureCertificateState::WaitForComplete { .. },
                ..
            },
        }
    ));

    Ok(())
}

#[sqlx_test]
async fn test_retry_certificate_waits_until_retry_at(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;

    for (retry_at, expect_resubmit) in [
        (chrono::Utc::now() + chrono::Duration::hours(1), false),
        (chrono::Utc::now() - chrono::Duration::seconds(1), true),
    ] {
        let switch_id = new_switch(&env, None, None).await?;
        let waiting = SwitchControllerState::Configuring {
            config_state: ConfiguringState::ConfigureCertificate {
                configure_certificate: ConfigureCertificateState::Start,
                retry_count: 3,
                retry_at: Some(retry_at),
                mtls_removed: true,
                unknown_since: None,
            },
        };

        let bmc_mac_address = db_switch::find_switch_endpoints_by_ids(&pool, &[switch_id])
            .await?
            .first()
            .expect("switch endpoint row")
            .bmc_mac;
        env.test_credential_manager
            .set_credentials(
                &CredentialKey::SwitchNvosAdmin { bmc_mac_address },
                &Credentials::UsernamePassword {
                    username: "admin".to_string(),
                    password: "secret".to_string(),
                },
            )
            .await
            .expect("failed to set NVOS credentials");

        let mut txn = pool.txn_begin().await?;
        set_switch_rack_id(txn.as_mut(), &switch_id, &"rack-id-1".into()).await?;
        transition_switch_controller_state(txn.as_mut(), &switch_id, waiting.clone()).await?;
        txn.commit().await?;

        run_switch_controller_with_services(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            cert_services(&env, &pool, crate::common::reachable_prober()),
        )
        .await;

        let switch = db_switch::find_by_id(&pool, &switch_id)
            .await?
            .expect("switch should exist");
        if expect_resubmit {
            // The job is resubmitted; retry_count carries over and the deadline clears.
            assert!(matches!(
                switch.controller_state.value,
                SwitchControllerState::Configuring {
                    config_state: ConfiguringState::ConfigureCertificate {
                        configure_certificate: ConfigureCertificateState::WaitForComplete { .. },
                        retry_count: 3,
                        retry_at: None,
                        mtls_removed: true,
                        unknown_since: None,
                    },
                }
            ));
        } else {
            assert_eq!(switch.controller_state.value, waiting);
        }
    }

    Ok(())
}

#[sqlx_test]
async fn test_rotate_os_password_transitions_to_fetch_info(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        SwitchControllerState::Configuring {
            config_state: ConfiguringState::RotateOsPassword,
        },
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::FetchInfo
    ));

    Ok(())
}

#[sqlx_test]
async fn test_switch_deletion_with_state_controller(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;

    // Create a switch
    let switch_id = new_switch(
        &env,
        Some("Switch1".to_string()),
        Some("Data Center A, Rack 1".to_string()),
    )
    .await?;

    // Start the state controller
    let switch_handler = Arc::new(SwitchStateHandler::default());
    const ITERATION_TIME: Duration = Duration::from_millis(50);

    let handler_services = Arc::new(SwitchStateHandlerServices {
        instrumentation: env.api.instrumentation().clone(),
        db_pool: pool.clone(),
        component_manager: None,
        credential_manager: Arc::new(TestCredentialManager::default()),
        switch_mtls_services: default_switch_mtls_services(),
        per_object_metrics_registry: carbide_health_metrics::PerObjectMetricsRegistry::new(
            Vec::new(),
            std::time::Duration::from_secs(60),
        ),
        bmc_connector: bmc_backend::BmcConnector::Libredfish(env.redfish_sim.clone()),
        bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
            db::credential_rotation::CredentialRotationType::Bmc,
        ),
        bmc_rotation_enabled: false,
        nvos_prober: crate::common::reachable_prober(),
    });

    let cancel_token = CancellationToken::new();
    let mut controller = StateController::<SwitchStateControllerIO>::builder()
        .iteration_config(IterationConfig {
            iteration_time: ITERATION_TIME,
            processor_dispatch_interval: Duration::from_millis(10),
            ..Default::default()
        })
        .database(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            env.api.instrumentation(),
        )
        .processor_id(uuid::Uuid::new_v4().to_string())
        .services(handler_services.clone())
        .state_handler(switch_handler.clone())
        .build_for_manual_iterations(cancel_token.clone())
        .unwrap();

    // Walk through state machine
    for _ in 0..20 {
        controller.run_single_iteration().await;
    }

    let switch = env
        .api
        .find_switches_by_ids(tonic::Request::new(rpc::forge::SwitchesByIdsRequest {
            switch_ids: vec![switch_id],
        }))
        .await?
        .into_inner()
        .switches
        .remove(0);
    assert_eq!(switch.controller_state, r#"{"state":"ready"}"#.to_string());

    // Mark the switch as deleted
    mark_switch_as_deleted(pool.acquire().await?.as_mut(), &switch_id).await?;

    // Walk through state machine
    for _ in 0..20 {
        controller.run_single_iteration().await;
    }

    // Verify that the DB object is gone
    let switches = env
        .api
        .find_switches_by_ids(tonic::Request::new(rpc::forge::SwitchesByIdsRequest {
            switch_ids: vec![switch_id],
        }))
        .await?
        .into_inner()
        .switches;
    assert!(switches.is_empty());

    Ok(())
}

/// Tests the entire Switch ControllerState transition flow: Initializing -> Configuring
/// (DisableMtls) -> Configuring (ConfigureCertificate) -> Configuring (RotateOsPassword) -> FetchInfo
/// -> Validating (ValidationComplete) -> BomValidating (BomValidationComplete) -> Ready.
/// state handler performs its transition.
#[sqlx_test]
async fn test_switch_entire_state_transition_flow(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;

    let switch_id = new_switch(
        &env,
        Some("Switch3".to_string()),
        Some("Data Center A, Rack 1".to_string()),
    )
    .await?;

    // Verify initial state is Initializing
    {
        let switch = db_switch::find_by_id(&pool, &switch_id).await?;
        let switch = switch.expect("switch should exist");
        assert!(
            matches!(
                switch.controller_state.value,
                SwitchControllerState::Created
            ),
            "initial state should be Created, got {:?}",
            switch.controller_state.value
        );
    }

    // Start the state controller with the real handler
    let switch_handler = Arc::new(SwitchStateHandler::default());
    const ITERATION_TIME: Duration = Duration::from_millis(50);

    let cancel_token = CancellationToken::new();
    let mut controller = StateController::<SwitchStateControllerIO>::builder()
        .iteration_config(IterationConfig {
            iteration_time: ITERATION_TIME,
            processor_dispatch_interval: Duration::from_millis(10),
            ..Default::default()
        })
        .database(
            pool.clone(),
            env.api.work_lock_manager_handle(),
            env.api.instrumentation(),
        )
        .processor_id(uuid::Uuid::new_v4().to_string())
        .services(
            SwitchStateHandlerServices {
                instrumentation: env.api.instrumentation().clone(),
                db_pool: pool.clone(),
                component_manager: build_test_component_manager(&env, env.rms_sim.as_rms_client())
                    .await,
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
            .into(),
        )
        .state_handler(switch_handler.clone())
        .build_for_manual_iterations(cancel_token.clone())
        .unwrap();

    // iterate a few times
    controller.run_single_iteration().await;
    controller.run_single_iteration().await;
    controller.run_single_iteration().await;
    controller.run_single_iteration().await;
    controller.run_single_iteration().await;
    controller.run_single_iteration().await;
    controller.run_single_iteration().await;
    controller.run_single_iteration().await;

    // Final assertion: state is Ready
    let switch = db_switch::find_by_id(&pool, &switch_id).await?;
    let switch = switch.expect("switch should exist");
    assert!(
        matches!(switch.controller_state.value, SwitchControllerState::Ready),
        "expected Ready, got {:?}",
        switch.controller_state.value
    );

    Ok(())
}

#[sqlx_test]
async fn test_switch_waiting_for_rack_firmware_upgrade_waits_for_terminal_status(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        "rack-test",
        nvos_and_nmxc_activities(),
    )
    .await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch should exist");
    let requested_at = switch
        .switch_reprovisioning_requested
        .as_ref()
        .expect("switch reprovision request should exist")
        .requested_at;
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForRackFirmwareUpgrade,
        },
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    db_switch::update_firmware_upgrade_status(
        txn.as_mut(),
        switch_id,
        Some(&model::rack::RackFirmwareUpgradeStatus {
            task_id: "rack-job".to_string(),
            status: model::rack::RackFirmwareUpgradeState::InProgress,
            started_at: Some(requested_at),
            ended_at: None,
        }),
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForRackFirmwareUpgrade,
        }
    ));
    assert!(switch.switch_reprovisioning_requested.is_some());

    Ok(())
}

#[sqlx_test]
async fn test_switch_waiting_for_rack_firmware_upgrade_transitions_to_waiting_for_nvos_on_completion(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        "rack-test",
        nvos_and_nmxc_activities(),
    )
    .await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch should exist");
    let requested_at = switch
        .switch_reprovisioning_requested
        .as_ref()
        .expect("switch reprovision request should exist")
        .requested_at;
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForRackFirmwareUpgrade,
        },
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    db_switch::update_firmware_upgrade_status(
        txn.as_mut(),
        switch_id,
        Some(&model::rack::RackFirmwareUpgradeStatus {
            task_id: "rack-job".to_string(),
            status: model::rack::RackFirmwareUpgradeState::Completed,
            started_at: Some(requested_at),
            ended_at: Some(chrono::Utc::now()),
        }),
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        }
    ));
    assert!(switch.switch_reprovisioning_requested.is_some());

    Ok(())
}

#[sqlx_test]
async fn test_rack_error_unwinds_switch_waiting_for_nvos(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let rack_id = RackId::new("rack-nvos-source-error");
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    let rack = db_rack::create(txn.as_mut(), &rack_id, None, &RackConfig::default(), None).await?;

    assert_eq!(
        db_rack::try_update_controller_state(
            txn.as_mut(),
            &rack_id,
            rack.controller_state.version,
            rack.controller_state.version.increment(),
            &RackState::Error {
                certificate_failure: None,
                cause: "profile SOT unavailable".to_string(),
                recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
            },
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );

    set_switch_rack_id(txn.as_mut(), &switch_id, &rack_id).await?;

    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        &format!("rack-{rack_id}"),
        all_phases_activities(),
    )
    .await?;

    transition_switch_controller_state(
        txn.as_mut(),
        &switch_id,
        SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        },
    )
    .await?;

    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Ready
    ));

    assert!(switch.switch_reprovisioning_requested.is_none());

    Ok(())
}

/// Empty activities must keep the same all-phases meaning as `should_run`, so
/// firmware completion advances to WaitingForNVOSUpgrade rather than skipping
/// NVOS for ConfigureNmxCluster.
#[sqlx_test]
async fn test_switch_waiting_for_rack_firmware_upgrade_next_state_by_activities(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_test_support::Check;
    use model::switch::ReProvisioningState;

    #[derive(Clone)]
    struct CaseInput {
        activities: Vec<model::rack::MaintenanceActivity>,
        /// Distinct expected-switch fixture name so each case gets a unique PK.
        switch_name: &'static str,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Expect {
        ReProvisioning(ReProvisioningState),
        Ready,
    }

    let env = ControllerEnv::new(pool.clone()).await;
    let cases = [
        Check {
            scenario: "empty activities advance to WaitingForNVOSUpgrade",
            input: CaseInput {
                activities: all_phases_activities(),
                switch_name: "Switch1",
            },
            expect: Expect::ReProvisioning(ReProvisioningState::WaitingForNVOSUpgrade),
        },
        Check {
            scenario: "explicit NVOS+NMXC advance to WaitingForNVOSUpgrade",
            input: CaseInput {
                activities: nvos_and_nmxc_activities(),
                switch_name: "Switch2",
            },
            expect: Expect::ReProvisioning(ReProvisioningState::WaitingForNVOSUpgrade),
        },
        Check {
            scenario: "firmware-only returns Ready",
            input: CaseInput {
                activities: firmware_only_activities(),
                switch_name: "Switch3",
            },
            expect: Expect::Ready,
        },
    ];

    for case in cases {
        let switch_id = new_switch(&env, Some(case.input.switch_name.to_string()), None).await?;

        let mut txn = pool.txn_begin().await?;
        db_switch::set_switch_reprovisioning_requested(
            txn.as_mut(),
            switch_id,
            "rack-test",
            case.input.activities.clone(),
        )
        .await?;
        let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
            .await?
            .expect("switch should exist");
        let requested_at = switch
            .switch_reprovisioning_requested
            .as_ref()
            .expect("switch reprovision request should exist")
            .requested_at;
        let updated = db_switch::try_update_controller_state(
            txn.as_mut(),
            switch_id,
            switch.controller_state.version,
            switch.controller_state.version.increment(),
            &SwitchControllerState::ReProvisioning {
                reprovisioning_state: ReProvisioningState::WaitingForRackFirmwareUpgrade,
            },
        )
        .await?;
        assert_eq!(updated, db::ConditionalWrite::Applied(()));
        db_switch::update_firmware_upgrade_status(
            txn.as_mut(),
            switch_id,
            Some(&model::rack::RackFirmwareUpgradeStatus {
                task_id: "rack-job".to_string(),
                status: model::rack::RackFirmwareUpgradeState::Completed,
                started_at: Some(requested_at),
                ended_at: Some(chrono::Utc::now()),
            }),
        )
        .await?;
        txn.commit().await?;

        env.run_switch_controller_iteration().await;

        let switch = db_switch::find_by_id(&pool, &switch_id)
            .await?
            .expect("switch should exist");
        let got = match &switch.controller_state.value {
            SwitchControllerState::Ready => Expect::Ready,
            SwitchControllerState::ReProvisioning {
                reprovisioning_state,
            } => Expect::ReProvisioning(reprovisioning_state.clone()),
            other => panic!("{}: unexpected controller state {:?}", case.scenario, other),
        };
        assert_eq!(got, case.expect, "{}", case.scenario);
        match case.expect {
            Expect::Ready => assert!(
                switch.switch_reprovisioning_requested.is_none(),
                "{}: request should be cleared",
                case.scenario
            ),
            Expect::ReProvisioning(_) => assert!(
                switch.switch_reprovisioning_requested.is_some(),
                "{}: request should remain",
                case.scenario
            ),
        }
    }

    Ok(())
}

#[sqlx_test]
async fn test_switch_waiting_for_rack_firmware_upgrade_returns_ready_for_firmware_only_request(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        "rack-test",
        firmware_only_activities(),
    )
    .await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch should exist");
    let requested_at = switch
        .switch_reprovisioning_requested
        .as_ref()
        .expect("switch reprovision request should exist")
        .requested_at;
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForRackFirmwareUpgrade,
        },
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    db_switch::update_firmware_upgrade_status(
        txn.as_mut(),
        switch_id,
        Some(&model::rack::RackFirmwareUpgradeStatus {
            task_id: "rack-job".to_string(),
            status: model::rack::RackFirmwareUpgradeState::Completed,
            started_at: Some(requested_at),
            ended_at: Some(chrono::Utc::now()),
        }),
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Ready,
    ));
    assert!(switch.switch_reprovisioning_requested.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_switch_waiting_for_rack_firmware_upgrade_accepts_completion_when_only_ended_at_is_current(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        "rack-test",
        nvos_and_nmxc_activities(),
    )
    .await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch should exist");
    let requested_at = switch
        .switch_reprovisioning_requested
        .as_ref()
        .expect("switch reprovision request should exist")
        .requested_at;
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForRackFirmwareUpgrade,
        },
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    db_switch::update_firmware_upgrade_status(
        txn.as_mut(),
        switch_id,
        Some(&model::rack::RackFirmwareUpgradeStatus {
            task_id: "rack-job".to_string(),
            status: model::rack::RackFirmwareUpgradeState::Completed,
            started_at: Some(requested_at - chrono::Duration::seconds(1)),
            ended_at: Some(requested_at + chrono::Duration::seconds(1)),
        }),
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        }
    ));
    assert!(switch.switch_reprovisioning_requested.is_some());

    Ok(())
}

#[sqlx_test]
async fn test_switch_ready_routes_rack_requests_to_waiting_for_rack_firmware_upgrade(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        "rack-test",
        nvos_and_nmxc_activities(),
    )
    .await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch should exist");
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::Ready,
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForRackFirmwareUpgrade,
        }
    ));

    Ok(())
}

#[sqlx_test]
async fn test_switch_waiting_for_nvos_upgrade_transitions_to_waiting_for_nmxc_on_completion(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        "rack-nvos-test",
        nvos_and_nmxc_activities(),
    )
    .await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch should exist");
    let requested_at = switch
        .switch_reprovisioning_requested
        .as_ref()
        .expect("switch reprovision request should exist")
        .requested_at;
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        },
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    db_switch::update_nvos_update_status(
        txn.as_mut(),
        switch_id,
        Some(&model::switch::SwitchNvosUpdateStatus {
            task_id: "nvos-job".to_string(),
            firmware_id: "fw-1".to_string(),
            image_filename: "nvos-image.bin".to_string(),
            status: model::switch::SwitchNvosUpdateState::Completed,
            started_at: Some(requested_at),
            ended_at: Some(chrono::Utc::now()),
        }),
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNMXCConfigure,
        }
    ));
    assert!(switch.switch_reprovisioning_requested.is_some());

    Ok(())
}

#[sqlx_test]
async fn test_switch_waiting_for_nvos_upgrade_waits_for_current_cycle_status(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        "rack-nvos-test",
        nvos_and_nmxc_activities(),
    )
    .await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch should exist");
    let requested_at = switch
        .switch_reprovisioning_requested
        .as_ref()
        .expect("switch reprovision request should exist")
        .requested_at;
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        },
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    db_switch::update_nvos_update_status(
        txn.as_mut(),
        switch_id,
        Some(&model::switch::SwitchNvosUpdateStatus {
            task_id: "old-nvos-job".to_string(),
            firmware_id: "old-fw".to_string(),
            image_filename: "old-nvos-image.bin".to_string(),
            status: model::switch::SwitchNvosUpdateState::Completed,
            started_at: Some(requested_at - chrono::Duration::seconds(10)),
            ended_at: Some(requested_at - chrono::Duration::seconds(1)),
        }),
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        }
    ));
    assert!(switch.switch_reprovisioning_requested.is_some());

    Ok(())
}

#[sqlx_test]
async fn test_switch_waiting_for_nvos_upgrade_transitions_to_error_on_failure(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        "rack-nvos-test",
        nvos_and_nmxc_activities(),
    )
    .await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch should exist");
    let requested_at = switch
        .switch_reprovisioning_requested
        .as_ref()
        .expect("switch reprovision request should exist")
        .requested_at;
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        },
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    db_switch::update_nvos_update_status(
        txn.as_mut(),
        switch_id,
        Some(&model::switch::SwitchNvosUpdateStatus {
            task_id: "nvos-job".to_string(),
            firmware_id: "fw-1".to_string(),
            image_filename: "nvos-image.bin".to_string(),
            status: model::switch::SwitchNvosUpdateState::Failed {
                cause: "image install failed".to_string(),
            },
            started_at: Some(requested_at),
            ended_at: Some(chrono::Utc::now()),
        }),
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Error { ref cause, .. } if cause == "image install failed"
    ));
    assert!(switch.switch_reprovisioning_requested.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_switch_waiting_for_nmxc_configure_returns_ready_when_fm_is_running(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = ControllerEnv::new(pool.clone()).await;
    let switch_id = new_switch(&env, None, None).await?;

    let mut txn = pool.txn_begin().await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        "rack-nmxc-test",
        nvos_and_nmxc_activities(),
    )
    .await?;
    let switch = db_switch::find_by_id(txn.as_mut(), &switch_id)
        .await?
        .expect("switch should exist");
    let updated = db_switch::try_update_controller_state(
        txn.as_mut(),
        switch_id,
        switch.controller_state.version,
        switch.controller_state.version.increment(),
        &SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNMXCConfigure,
        },
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    db_switch::update_fabric_manager_status(
        txn.as_mut(),
        switch_id,
        Some(&model::switch::FabricManagerStatus {
            fabric_manager_state: model::switch::FabricManagerState::Ok,
            addition_info: Some("CONTROL_PLANE_STATE_CONFIGURED".to_string()),
            reason: None,
            error_message: None,
        }),
    )
    .await?;
    txn.commit().await?;

    env.run_switch_controller_iteration().await;

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");
    assert!(matches!(
        switch.controller_state.value,
        SwitchControllerState::Ready
    ));
    assert!(switch.switch_reprovisioning_requested.is_none());

    Ok(())
}
