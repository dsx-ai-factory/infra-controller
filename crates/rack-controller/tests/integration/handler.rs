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

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use carbide_instrument::testing::{CapturedLog, capture_logs_async};
use carbide_rack_controller::config::ScaleUpFabricManagerApiVersion;
use carbide_rack_controller::context::RackStateHandlerContextObjects;
use carbide_rack_controller::firmware_object::FirmwareObjectFetcher;
use carbide_rack_controller::handler::RackStateHandler;
use carbide_rack_controller::metrics::RackMetrics;
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialReader, CredentialWriter, Credentials,
};
use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
use carbide_test_harness::test_support::fixture_config::{
    FixtureDefault as _, ManagedHostConfigExt as _,
};
use carbide_test_harness::test_support::mac_address_pool::EXPECTED_SWITCH_NVOS_MAC_ADDRESS_POOL;
use carbide_test_harness::test_support::switch::attach_switches_with_nvos_credentials as attach_switches;
use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSource, MachineType};
use carbide_uuid::rack::{RackId, RackProfileId};
use carbide_uuid::switch::SwitchId;
use component_manager::config::SwitchMtlsService;
use component_manager::mock::MockNvSwitchManager;
use db::db_read::DbReader;
use db::{
    ObjectColumnFilter, TransactionVending as _, expected_rack as db_expected_rack,
    rack as db_rack, switch as db_switch,
};
use health_report::HealthAlertClassification;
use librms::RackManagerError;
use librms::protos::{rack_manager as rms, rack_manager_v2 as rms_v2};
use model::address_selection_strategy::AddressSelectionStrategy;
use model::expected_machine::ExpectedMachineData;
use model::expected_rack::ExpectedRack;
use model::machine::{LoadSnapshotOptions, MachineMaintenanceOperation};
use model::rack::{
    ConfigureNmxClusterState, FirmwareProgressState, FirmwareUpgradeDeviceStatus,
    FirmwareUpgradeJob, FirmwareUpgradeState, MaintenanceActivity, MaintenanceScope,
    NvosPasswordUpdateState, NvosUpdateJob, NvosUpdateState, NvosUpdateSwitchStatus, Rack,
    RackConfig, RackErrorRecoveryPolicy, RackFirmwareUpgradeState, RackFirmwareUpgradeStatus,
    RackMaintenanceState, RackPowerState, RackState, RackValidationState, SwitchNvosUpdateState,
    SwitchNvosUpdateStatus,
};
use model::rack_type::{
    RackCapabilitiesSet, RackCapabilityCompute, RackCapabilityPowerShelf, RackCapabilitySwitch,
    RackFirmwareObjectConfig, RackHardwareClass, RackHardwareTopology, RackHardwareType,
    RackProductFamily, RackProfile, RackProfileConfig,
};
use model::switch::{CONTROL_PLANE_STATE_CONFIGURED, FabricManagerState, FabricManagerStatus};
use model::test_support::ManagedHostConfig;
use rpc::forge::forge_server::Forge;
use state_controller::db_write_batch::DbWriteBatch;
use state_controller::state_handler::{StateHandler, StateHandlerContext, StateHandlerOutcome};
use tonic::Request;

use crate::env::{TestEnv, TestEnvOverrides, create_test_env_with_overrides, get_config, new_host};
use crate::fixtures::switch::expected_switch_configs;

#[derive(Debug)]
struct StaticFirmwareObjectFetcher {
    response: Mutex<Result<String, String>>,
    requested_urls: Mutex<Vec<String>>,
    requested_timeouts: Mutex<Vec<std::time::Duration>>,
}

#[async_trait]
impl FirmwareObjectFetcher for StaticFirmwareObjectFetcher {
    async fn fetch(&self, url: &str, timeout: std::time::Duration) -> Result<String, String> {
        self.requested_urls.lock().unwrap().push(url.to_string());
        self.requested_timeouts.lock().unwrap().push(timeout);
        self.response.lock().unwrap().clone()
    }
}

fn test_capabilities() -> RackCapabilitiesSet {
    RackCapabilitiesSet {
        compute: RackCapabilityCompute {
            name: None,
            count: 2,
            vendor: Some("NVIDIA".to_string()),
            slot_ids: None,
            attributes: Default::default(),
        },
        switch: RackCapabilitySwitch {
            name: None,
            count: 1,
            vendor: Some("NVIDIA".to_string()),
            slot_ids: None,
            attributes: Default::default(),
        },
        power_shelf: RackCapabilityPowerShelf {
            name: None,
            count: 1,
            vendor: Some("LiteOn".to_string()),
            slot_ids: None,
            attributes: Default::default(),
        },
    }
}

fn simple_capabilities() -> RackCapabilitiesSet {
    RackCapabilitiesSet {
        compute: RackCapabilityCompute {
            name: None,
            count: 2,
            vendor: Some("NVIDIA".to_string()),
            slot_ids: None,
            attributes: Default::default(),
        },
        switch: RackCapabilitySwitch {
            name: None,
            count: 0,
            vendor: Some("NVIDIA".to_string()),
            slot_ids: None,
            attributes: Default::default(),
        },
        power_shelf: RackCapabilityPowerShelf {
            name: None,
            count: 0,
            vendor: Some("LiteOn".to_string()),
            slot_ids: None,
            attributes: Default::default(),
        },
    }
}

fn single_capabilities() -> RackCapabilitiesSet {
    RackCapabilitiesSet {
        compute: RackCapabilityCompute {
            name: None,
            count: 1,
            vendor: Some("NVIDIA".to_string()),
            slot_ids: None,
            attributes: Default::default(),
        },
        switch: RackCapabilitySwitch {
            name: None,
            count: 0,
            vendor: Some("NVIDIA".to_string()),
            slot_ids: None,
            attributes: Default::default(),
        },
        power_shelf: RackCapabilityPowerShelf {
            name: None,
            count: 0,
            vendor: Some("LiteOn".to_string()),
            slot_ids: None,
            attributes: Default::default(),
        },
    }
}

pub(crate) fn config_with_rack_profiles() -> carbide_test_harness::CarbideConfig {
    let mut config = get_config();
    config.rack_profiles = RackProfileConfig {
        rack_profiles: [
            (
                "NVL72".to_string(),
                RackProfile {
                    product_family: Some(RackProductFamily::Gb200),
                    rack_hardware_topology: Some(RackHardwareTopology::Gb200Nvl72r1C2g4Topology),
                    rack_capabilities: test_capabilities(),
                    ..Default::default()
                },
            ),
            (
                "Simple".to_string(),
                RackProfile {
                    product_family: Some(RackProductFamily::Gb200),
                    firmware_object: None,
                    rack_hardware_topology: Some(RackHardwareTopology::Gb200Nvl72r1C2g4Topology),
                    rack_hardware_type: Some(RackHardwareType::any()),
                    rack_hardware_class: Some(RackHardwareClass::Prod),
                    attributes: Default::default(),
                    rack_capabilities: simple_capabilities(),
                },
            ),
            (
                "Single".to_string(),
                RackProfile {
                    product_family: Some(RackProductFamily::Gb200),
                    firmware_object: None,
                    rack_hardware_topology: Some(RackHardwareTopology::Gb200Nvl72r1C2g4Topology),
                    rack_hardware_type: Some(RackHardwareType::any()),
                    rack_hardware_class: Some(RackHardwareClass::Prod),
                    attributes: Default::default(),
                    rack_capabilities: single_capabilities(),
                },
            ),
            ("Empty".to_string(), RackProfile::default()),
        ]
        .into_iter()
        .collect(),
    };
    config
}

fn config_with_switch_profile() -> carbide_test_harness::CarbideConfig {
    let mut config = config_with_rack_profiles();
    config.rack_profiles.rack_profiles.insert(
        "SwitchOnly".to_string(),
        RackProfile {
            product_family: Some(RackProductFamily::Gb200),
            rack_hardware_topology: Some(RackHardwareTopology::Gb200Nvl72r1C2g4Topology),
            rack_hardware_type: Some(RackHardwareType::any()),
            rack_hardware_class: Some(RackHardwareClass::Prod),
            rack_capabilities: RackCapabilitiesSet {
                compute: RackCapabilityCompute {
                    count: 0,
                    vendor: Some("NVIDIA".to_string()),
                    ..Default::default()
                },
                switch: RackCapabilitySwitch {
                    count: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        },
    );
    config
}

fn config_with_nmx_cluster_profile() -> carbide_test_harness::CarbideConfig {
    let mut config = config_with_rack_profiles();
    config.rack_profiles.rack_profiles.insert(
        "NmxCluster".to_string(),
        RackProfile {
            product_family: Some(RackProductFamily::Gb200),
            rack_hardware_topology: Some(RackHardwareTopology::Gb200Nvl72r1C2g4Topology),
            rack_capabilities: test_capabilities(),
            ..Default::default()
        },
    );
    config
}

async fn create_single_compute_rack(
    env: &TestEnv,
    pool: &sqlx::PgPool,
) -> Result<(RackId, Box<model::machine::ManagedHostStateSnapshot>), Box<dyn std::error::Error>> {
    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Single")),
        &RackConfig::default(),
        None,
    )
    .await?;
    drop(txn);

    let host = new_host(
        env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    )
    .await?;

    Ok((rack_id, host))
}

async fn set_machine_host_reprovision_state(
    pool: &sqlx::PgPool,
    machine_id: &MachineId,
    reprovision_state: model::machine::HostReprovisionState,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = pool.txn_begin().await?;
    let machine = db::machine::find_one(
        txn.as_mut(),
        machine_id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine should exist");
    db::machine::advance(
        &machine,
        txn.as_mut(),
        &model::machine::ManagedHostState::HostReprovision {
            reprovision_state,
            retry_count: 0,
        },
        None,
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

async fn set_machine_power_states(
    pool: &sqlx::PgPool,
    machine_id: &HostMachineId,
    desired_power_state: model::power_manager::PowerState,
    actual_power_state: model::power_manager::PowerState,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = pool.txn_begin().await?;
    let power_options = db::power_options::get_by_ids(&[*machine_id], txn.as_mut())
        .await?
        .pop()
        .expect("machine should have power options");
    let mut power_options = db::power_options::update_desired_state(
        machine_id,
        desired_power_state,
        &power_options.desired_power_state_version,
        txn.as_mut(),
    )
    .await?;
    power_options.last_fetched_power_state = actual_power_state;
    db::power_options::persist(&power_options, txn.as_mut()).await?;
    txn.commit().await?;
    Ok(())
}

fn waiting_for_rack_firmware_upgrade_state() -> model::machine::HostReprovisionState {
    model::machine::HostReprovisionState::WaitingForRackFirmwareUpgrade
}

fn failed_rack_firmware_upgrade_state() -> model::machine::HostReprovisionState {
    model::machine::HostReprovisionState::FailedFirmwareUpgrade {
        firmware_type: model::firmware::FirmwareComponentType::Bmc,
        report_time: Some(chrono::Utc::now()),
        reason: Some("upgrade failed".to_string()),
    }
}

fn completed_rack_firmware_upgrade_state() -> model::machine::HostReprovisionState {
    model::machine::HostReprovisionState::CheckingFirmwareRepeatV2 {
        firmware_type: None,
        firmware_number: None,
    }
}

async fn create_two_compute_rack(
    env: &TestEnv,
    pool: &sqlx::PgPool,
) -> Result<
    (
        RackId,
        Box<model::machine::ManagedHostStateSnapshot>,
        Box<model::machine::ManagedHostStateSnapshot>,
    ),
    Box<dyn std::error::Error>,
> {
    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Simple")),
        &RackConfig::default(),
        None,
    )
    .await?;
    drop(txn);

    let host_a = new_host(
        env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    )
    .await?;
    let host_b = new_host(
        env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    )
    .await?;

    Ok((rack_id, host_a, host_b))
}

#[sqlx_test]
async fn test_rack_firmware_health_lifecycle(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config_with_rack_profiles()),
    )
    .await;
    let (rack_id, host_a, host_b) = create_two_compute_rack(&env, &pool).await?;
    let addresses = [
        host_a.host_snapshot.status.bmc_info.ip.unwrap(),
        host_b.host_snapshot.status.bmc_info.ip.unwrap(),
    ];
    for (address, version) in addresses.into_iter().zip(["1", "2"]) {
        let mut connection = pool.acquire().await?;
        let endpoint = db::explored_endpoints::find_by_ips(connection.as_mut(), vec![address])
            .await?
            .pop()
            .unwrap();
        let mut report = endpoint.report;
        report.service = vec![model::site_explorer::Service {
            id: "UpdateService".to_string(),
            inventories: ["BMC", "BIOS"]
                .into_iter()
                .map(|id| model::site_explorer::Inventory {
                    id: id.to_string(),
                    version: Some(version.to_string()),
                    ..Default::default()
                })
                .collect(),
        }];
        let result = db::explored_endpoints::try_update(
            address,
            endpoint.report_version,
            &report,
            false,
            connection.as_mut(),
        )
        .await?;
        assert!(matches!(result, db::ConditionalWrite::Applied(())));
    }
    run_rack_handler_and_apply_writes(&env, &pool, &rack_id, RackState::Created).await?;
    let first = get_db_rack(&env.pool, &rack_id).await;
    let report = &first.health_reports.merges["rack-firmware"];
    assert_eq!(report.alerts.len(), 2);
    assert_eq!(report.alerts[0].id.as_str(), "RackFirmwareMismatch");
    assert_eq!(
        report.alerts[0].classifications,
        vec![HealthAlertClassification::hardware()]
    );
    assert!(report.alerts[0].in_alert_since.is_some());
    let host = db::managed_host::load_snapshot(
        &mut env.db_reader(),
        &host_a.host_snapshot.id,
        LoadSnapshotOptions::default(),
    )
    .await?
    .unwrap();
    assert!(
        !host
            .aggregate_health
            .alerts
            .iter()
            .any(|alert| alert.id.as_str() == "RackFirmwareMismatch")
    );
    assert_eq!(host.is_usable_as_instance(false), Ok(()));
    for (bmc_version, bios_version, waiting, expected_components) in [
        ("2", "2", false, 2),
        ("1", "2", false, 1),
        ("1", "1", true, 1),
        ("1", "1", false, 0),
    ] {
        let mut connection = pool.acquire().await?;
        let endpoint = db::explored_endpoints::find_by_ips(connection.as_mut(), vec![addresses[1]])
            .await?
            .pop()
            .unwrap();
        let mut updated_report = endpoint.report;
        updated_report.service[0].inventories[0].version = Some(bmc_version.to_string());
        updated_report.service[0].inventories[1].version = Some(bios_version.to_string());
        let result = db::explored_endpoints::try_update(
            addresses[1],
            endpoint.report_version,
            &updated_report,
            waiting,
            connection.as_mut(),
        )
        .await?;
        assert!(matches!(result, db::ConditionalWrite::Applied(())));
        drop(connection);
        run_rack_handler_and_apply_writes(&env, &pool, &rack_id, RackState::Created).await?;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        if expected_components > 0 {
            let evidence = &rack.health_reports.merges["rack-firmware"].alerts;
            assert_eq!(evidence.len(), expected_components);
            for alert in evidence {
                assert_eq!(
                    alert.in_alert_since,
                    report
                        .alerts
                        .iter()
                        .find(|previous| previous.target == alert.target)
                        .unwrap()
                        .in_alert_since
                );
            }
        } else {
            assert!(!rack.health_reports.merges.contains_key("rack-firmware"));
        }
        let response = env
            .api
            .find_racks_by_ids(Request::new(rpc::forge::RacksByIdsRequest {
                rack_ids: vec![rack_id.clone()],
            }))
            .await?
            .into_inner();
        let health = response.racks[0]
            .status
            .as_ref()
            .unwrap()
            .health
            .as_ref()
            .unwrap();
        let alerts = health
            .alerts
            .iter()
            .filter(|alert| alert.id == "RackFirmwareMismatch")
            .collect::<Vec<_>>();
        assert_eq!(alerts.len(), usize::from(expected_components > 0));
        if let Some(alert) = alerts.first() {
            assert!(alert.target.is_none());
            assert!(
                alert
                    .message
                    .contains(&format!("{expected_components} rack component(s)"))
            );
            assert!(alert.message.contains("BIOS"));
            assert_eq!(alert.message.contains("for BMC:"), expected_components == 2);
            for (device_id, address) in [
                (host_a.host_snapshot.id, addresses[0]),
                (host_b.host_snapshot.id, addresses[1]),
            ] {
                assert!(
                    alert
                        .message
                        .contains(&format!("{device_id} (bmc ip: {address})"))
                );
            }
        }
    }
    Ok(())
}

async fn attach_switches_with_nvos_credentials(
    env: &TestEnv,
    rack_id: &RackId,
    count: usize,
) -> Result<Vec<SwitchId>, Box<dyn std::error::Error>> {
    let configs = expected_switch_configs();
    let mut expected_switches = Vec::with_capacity(configs.len());
    for config in configs {
        let expected_switch = env.test_harness.create_expected_switch(config.into()).await;
        expected_switches.push(expected_switch.db_record(&env.pool).await);
    }
    attach_switches(env.api.as_ref(), rack_id, expected_switches, count).await
}

async fn attach_switch_with_nvos_credentials(
    env: &TestEnv,
    rack_id: &RackId,
) -> Result<SwitchId, Box<dyn std::error::Error>> {
    let mut switch_ids = attach_switches_with_nvos_credentials(env, rack_id, 1).await?;
    switch_ids
        .pop()
        .ok_or_else(|| eyre::eyre!("expected one switch fixture").into())
}

pub(crate) fn new_rack_id() -> RackId {
    RackId::new(uuid::Uuid::new_v4().to_string())
}

async fn create_ready_rack_with_switch(
    env: &TestEnv,
    pool: &sqlx::PgPool,
) -> Result<(RackId, SwitchId), Box<dyn std::error::Error>> {
    let (rack_id, mut switch_ids) = create_ready_rack_with_switches(env, pool, 1).await?;

    let switch_id = switch_ids
        .pop()
        .ok_or_else(|| eyre::eyre!("expected one switch fixture"))?;

    Ok((rack_id, switch_id))
}

async fn create_ready_rack_with_switches(
    env: &TestEnv,
    pool: &sqlx::PgPool,
    count: usize,
) -> Result<(RackId, Vec<SwitchId>), Box<dyn std::error::Error>> {
    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("NVL72")),
        &RackConfig::default(),
        None,
    )
    .await?;
    drop(txn);

    let switch_ids = attach_switches_with_nvos_credentials(env, &rack_id, count).await?;

    let mut txn = pool.txn_begin().await?;
    let rack = get_db_rack(txn.as_mut(), &rack_id).await;
    let updated = db_rack::try_update_controller_state(
        txn.as_mut(),
        &rack_id,
        rack.controller_state.version,
        rack.controller_state.version.increment(),
        &RackState::Ready,
    )
    .await?;
    assert_eq!(updated, db::ConditionalWrite::Applied(()));
    txn.commit().await?;

    Ok((rack_id, switch_ids))
}

async fn create_expected_rack(pool: &sqlx::PgPool, rack_id: &RackId, rack_profile_id: &str) {
    let mut txn = pool.acquire().await.unwrap();
    let er = ExpectedRack {
        rack_group_id: None,
        rack_id: rack_id.clone(),
        rack_profile_id: RackProfileId::new(rack_profile_id),
        ..Default::default()
    };
    db_expected_rack::create(&mut txn, &er).await.unwrap();
}

pub(crate) fn new_machine_id(seed: u8) -> MachineId {
    let mut hash = [0u8; 32];
    hash[0] = seed;
    MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        hash,
        MachineType::Host,
    )
}

/// test_expected_no_definition_stays_parked pins the first thing `handle_created` does:
/// with no rack profile to resolve, it parks in `Created` instead of advancing.
///
/// The rack is created with `None` for the profile id deliberately. Hand it a known
/// profile and `resolve_capabilities` succeeds, so the handler falls through to the
/// device-count check and waits for an entirely different reason -- which left the
/// unresolved-profile branch untested until this test was pointed at it.
#[sqlx_test]
async fn test_expected_no_definition_stays_parked(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = config_with_rack_profiles();
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;

    db_rack::create(&mut txn, &rack_id, None, &RackConfig::default(), None).await?;

    let mut rack = get_db_rack(txn.as_mut(), &rack_id).await;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let outcome = handler
        .handle_object_state(&rack_id, &mut rack, &RackState::Created, &mut ctx)
        .await?;

    // Match the reason, not just the variant. The device-count check further down
    // `handle_created` also returns `Wait`, so a bare `Wait { .. }` would keep passing if
    // an unresolvable profile ever started resolving -- which is the whole thing this test
    // is here to catch. (`StateHandlerOutcome` has no `Debug`, since it holds a
    // `db::Transaction`, so pull the reason out rather than formatting the outcome.)
    let reason = match &outcome {
        StateHandlerOutcome::Wait { reason, .. } => reason.as_str(),
        _ => panic!("expected the handler to wait, not advance"),
    };
    assert_eq!(
        reason, "no or unknown rack_profile_id",
        "Rack with an unresolvable rack_profile_id should wait on the profile, not on device counts"
    );

    Ok(())
}

/// A rack without its expected switches stays in Created.
#[sqlx_test]
async fn test_created_waits_for_missing_switches(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = config_with_rack_profiles();
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;

    // No switches have been discovered for this rack.
    let mut rack = db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("NVL72")),
        &RackConfig::default(),
        None,
    )
    .await?;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let outcome = handler
        .handle_object_state(&rack_id, &mut rack, &RackState::Created, &mut ctx)
        .await?;

    assert!(
        matches!(
            outcome,
            StateHandlerOutcome::Wait { ref reason, .. }
                if reason == "waiting for switches: switch=0/1"
        ),
        "Rack without its expected switches should wait in Created"
    );

    Ok(())
}

#[sqlx_test]
async fn test_missing_compute_component_health_tracks_host_inventory(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_rack_profiles();
    config.rack_profiles.rack_profiles.insert(
        "ComputeOnly".to_string(),
        RackProfile {
            product_family: Some(RackProductFamily::Gb200),
            rack_hardware_topology: Some(RackHardwareTopology::Gb200Nvl72r1C2g4Topology),
            rack_hardware_type: Some(RackHardwareType::any()),
            rack_hardware_class: Some(RackHardwareClass::Prod),
            rack_capabilities: RackCapabilitiesSet {
                compute: RackCapabilityCompute {
                    count: 2,
                    vendor: Some("NVIDIA".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let env =
        create_test_env_with_overrides(pool.clone(), TestEnvOverrides::with_config(config)).await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("ComputeOnly")),
        &RackConfig::default(),
        None,
    )
    .await?;
    for host_count in 1..=2 {
        let host = new_host(
            &env,
            ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
                rack_id: Some(rack_id.clone()),
                ..Default::default()
            }),
        )
        .await?;
        assert!(!host.dpu_snapshots.is_empty());
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        if host_count == 1 {
            let report = &rack.health_reports.merges["rack-component-inventory"];
            let [alert] = report.alerts.as_slice() else {
                panic!("expected one compute shortage alert");
            };
            assert_eq!(alert.target.as_deref(), Some("compute"));
            assert_eq!(
                alert.message,
                "Rack component count is below the rack profile: expected 2, found 1, missing 1"
            );
            assert!(matches!(
                rack.controller_state.value,
                RackState::Discovering
            ));
        } else {
            assert!(
                !rack
                    .health_reports
                    .merges
                    .contains_key("rack-component-inventory")
            );
            assert!(matches!(
                rack.controller_state.value,
                RackState::Maintenance { .. }
            ));
            assert!(rack.config.ingestion_in_progress);
        }
        let host = db::managed_host::load_snapshot(
            &mut env.db_reader(),
            &host.host_snapshot.id,
            LoadSnapshotOptions::default(),
        )
        .await?
        .expect("host snapshot should exist");
        assert!(!host.aggregate_health.alerts.iter().any(|alert| {
            alert.id.as_str() == "MissingRackComponent"
                && alert.target.as_deref() == Some("compute")
        }));
        assert_eq!(host.is_usable_as_instance(false), Ok(()));
    }
    Ok(())
}

#[sqlx_test]
async fn test_missing_component_health_is_persisted_only_on_rack(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config_with_switch_profile()),
    )
    .await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("SwitchOnly")),
        &RackConfig::default(),
        None,
    )
    .await?;
    let host = new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    )
    .await?;

    run_rack_handler_and_apply_writes(&env, &pool, &rack_id, RackState::Created).await?;

    let rack = get_db_rack(&env.pool, &rack_id).await;
    let report = rack
        .health_reports
        .merges
        .get("rack-component-inventory")
        .expect("missing component report should be persisted");
    let [alert] = report.alerts.as_slice() else {
        panic!("expected one missing component alert");
    };
    assert_eq!(alert.id.as_str(), "MissingRackComponent");
    assert_eq!(alert.target.as_deref(), Some("switch"));
    assert_eq!(
        alert.message,
        "Rack component count is below the rack profile: expected 1, found 0, missing 1"
    );
    assert_eq!(
        alert.classifications,
        vec![HealthAlertClassification::hardware()]
    );

    let host = db::managed_host::load_snapshot(
        &mut env.db_reader(),
        &host.host_snapshot.id,
        LoadSnapshotOptions::default(),
    )
    .await?
    .expect("host snapshot should exist");
    assert!(!host.aggregate_health.alerts.iter().any(|alert| {
        alert.id.as_str() == "MissingRackComponent" && alert.target.as_deref() == Some("switch")
    }));
    assert_eq!(host.is_usable_as_instance(false), Ok(()));

    let racks = env
        .api
        .find_racks_by_ids(Request::new(rpc::forge::RacksByIdsRequest {
            rack_ids: vec![rack_id.clone()],
        }))
        .await?
        .into_inner();
    let rack_health = racks.racks[0]
        .status
        .as_ref()
        .unwrap()
        .health
        .as_ref()
        .unwrap();
    assert!(
        rack_health
            .alerts
            .iter()
            .any(|alert| alert.id == "MissingRackComponent")
    );
    let machines = env
        .api
        .find_machines_by_ids(Request::new(rpc::forge::MachinesByIdsRequest {
            machine_ids: vec![host.host_snapshot.id.into()],
            include_history: false,
        }))
        .await?
        .into_inner();
    let host_health = machines.machines[0]
        .status
        .as_ref()
        .unwrap()
        .health
        .as_ref()
        .unwrap();
    assert!(
        !host_health
            .alerts
            .iter()
            .any(|alert| alert.id == "MissingRackComponent")
    );

    // Reconcile a persisted report from the allocation-blocking implementation.
    let mut previous_report = report.clone();
    previous_report.alerts[0]
        .classifications
        .push(HealthAlertClassification::prevent_allocations());
    db_rack::insert_health_report(
        pool.acquire().await?.as_mut(),
        &rack_id,
        health_report::HealthReportApplyMode::Merge,
        &previous_report,
    )
    .await?;
    run_rack_handler_and_apply_writes(&env, &pool, &rack_id, RackState::Created).await?;
    let updated = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        updated.health_reports.merges["rack-component-inventory"].alerts, report.alerts,
        "reconciliation must remove the old classification without resetting alert age"
    );
    let host = db::managed_host::load_snapshot(
        &mut env.db_reader(),
        &host.host_snapshot.id,
        LoadSnapshotOptions::default(),
    )
    .await?
    .expect("host snapshot should exist");
    assert_eq!(host.is_usable_as_instance(false), Ok(()));

    Ok(())
}

#[sqlx_test]
async fn test_missing_component_health_clears_after_recovery(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config_with_switch_profile()),
    )
    .await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("SwitchOnly")),
        &RackConfig::default(),
        None,
    )
    .await?;

    run_rack_handler_and_apply_writes(&env, &pool, &rack_id, RackState::Created).await?;
    let first = get_db_rack(&env.pool, &rack_id).await;
    let first_alert_since = first.health_reports.merges["rack-component-inventory"].alerts[0]
        .in_alert_since
        .expect("alert timestamp should be set");

    run_rack_handler_and_apply_writes(&env, &pool, &rack_id, RackState::Created).await?;
    let repeated = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        repeated.health_reports.merges["rack-component-inventory"].alerts[0].in_alert_since,
        Some(first_alert_since),
        "repeated observations should retain the first alert timestamp"
    );

    attach_switch_with_nvos_credentials(&env, &rack_id).await?;
    run_rack_handler_and_apply_writes(&env, &pool, &rack_id, RackState::Created).await?;
    let recovered = get_db_rack(&env.pool, &rack_id).await;
    assert!(
        !recovered
            .health_reports
            .merges
            .contains_key("rack-component-inventory"),
        "component recovery should clear the controller-owned health report"
    );

    Ok(())
}

#[sqlx_test]
async fn test_component_health_preserves_unresolved_profile(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config_with_switch_profile()),
    )
    .await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("SwitchOnly")),
        &RackConfig::default(),
        None,
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let initial = get_db_rack(&env.pool, &rack_id).await;
    let report = &initial.health_reports.merges["rack-component-inventory"];

    for profile in [Some("UnknownProfile"), None] {
        sqlx::query("UPDATE racks SET rack_profile_id = $1 WHERE id = $2")
            .bind(profile)
            .bind(&rack_id)
            .execute(&pool)
            .await?;
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert_eq!(
            &rack.health_reports.merges["rack-component-inventory"], report,
            "unresolved profile {profile:?} must preserve the existing report"
        );
    }

    sqlx::query("UPDATE racks SET rack_profile_id = 'SwitchOnly' WHERE id = $1")
        .bind(&rack_id)
        .execute(&pool)
        .await?;
    attach_switch_with_nvos_credentials(&env, &rack_id).await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(
        !rack
            .health_reports
            .merges
            .contains_key("rack-component-inventory")
    );
    assert!(matches!(
        rack.controller_state.value,
        RackState::Discovering
    ));
    Ok(())
}

#[sqlx_test]
async fn test_component_health_waits_for_successful_handler(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let fetcher = Arc::new(StaticFirmwareObjectFetcher {
        response: Mutex::new(Err("temporary firmware fetch failure".to_string())),
        requested_urls: Mutex::new(Vec::new()),
        requested_timeouts: Mutex::new(Vec::new()),
    });
    let mut config = config_with_switch_profile();
    config
        .rack_profiles
        .rack_profiles
        .get_mut("SwitchOnly")
        .unwrap()
        .firmware_object = Some(RackFirmwareObjectConfig {
        url: url::Url::parse("https://firmware.example.invalid/sot.json")?,
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(5),
    });
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            firmware_object_fetcher: Some(fetcher.clone()),
            ..Default::default()
        },
    )
    .await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("SwitchOnly")),
        &RackConfig::default(),
        None,
    )
    .await?;
    let maintenance = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::NVOSUpdate {
            nvos_update: NvosUpdateState::Start,
        },
    };
    for (iteration, recovered) in [false, true].into_iter().enumerate() {
        if recovered {
            attach_switch_with_nvos_credentials(&env, &rack_id).await?;
        }
        crate::fixtures::rack::set_rack_controller_state(
            pool.acquire().await?.as_mut(),
            &rack_id,
            maintenance.clone(),
        )
        .await?;
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert_eq!(rack.controller_state.value, maintenance);
        assert!(matches!(
            rack.controller_state_outcome,
            Some(model::controller_outcome::PersistentStateHandlerOutcome::Error { ref err, .. })
                if err.contains("temporary firmware fetch failure")
        ));
        assert_eq!(fetcher.requested_urls.lock().unwrap().len(), iteration + 1);
        assert_eq!(
            rack.health_reports
                .merges
                .contains_key("rack-component-inventory"),
            recovered,
            "failed handlers must not persist report creation or removal",
        );
        let history_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM rack_health_history WHERE object_id = $1")
                .bind(rack_id.as_str())
                .fetch_one(&pool)
                .await?;
        assert_eq!(history_count, iteration as i64);

        crate::fixtures::rack::set_rack_controller_state(
            pool.acquire().await?.as_mut(),
            &rack_id,
            RackState::Created,
        )
        .await?;
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert_eq!(
            rack.health_reports
                .merges
                .contains_key("rack-component-inventory"),
            !recovered,
            "a subsequent successful handler must reconcile the report",
        );
        let histories = db::health_history::find_by_object_ids(
            &pool,
            db::health_history::HealthHistoryTableId::Rack,
            std::slice::from_ref(&rack_id),
            None,
            None,
        )
        .await?;
        assert_eq!(
            histories[&rack_id.to_string()][0]
                .health
                .alerts
                .iter()
                .any(|alert| alert.id.as_str() == "MissingRackComponent"),
            !recovered,
            "history must agree with the report after a successful handler",
        );
    }
    Ok(())
}

#[sqlx_test]
async fn test_ready_rack_reports_deleted_component(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config_with_switch_profile()),
    )
    .await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("SwitchOnly")),
        &RackConfig::default(),
        None,
    )
    .await?;
    let switch_id = attach_switch_with_nvos_credentials(&env, &rack_id).await?;
    sqlx::query("UPDATE switches SET deleted = now() WHERE id = $1")
        .bind(switch_id)
        .execute(pool.acquire().await?.as_mut())
        .await?;

    run_rack_handler_and_apply_writes(&env, &pool, &rack_id, RackState::Ready).await?;

    let rack = get_db_rack(&env.pool, &rack_id).await;
    let report = &rack.health_reports.merges["rack-component-inventory"];
    assert_eq!(report.alerts.len(), 1);
    assert_eq!(report.alerts[0].target.as_deref(), Some("switch"));

    Ok(())
}

/// test_expected_zero_topology_transitions_to_discovering verifies that a rack
/// with zero expected devices in topology immediately transitions to Discovering.
#[sqlx_test]
async fn test_expected_zero_topology_transitions_to_discovering(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = config_with_rack_profiles();
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;

    // Create the rack with the "Empty" profile, which expects zero devices.
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig::default(),
        None,
    )
    .await?;

    drop(txn);

    create_expected_rack(&pool, &rack_id, "Empty").await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let outcome = handler
        .handle_object_state(&rack_id, &mut rack, &RackState::Created, &mut ctx)
        .await?;

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => {
            assert!(
                matches!(next_state, RackState::Discovering),
                "Zero-device topology should transition to Discovering, got {:?}",
                next_state
            );
        }
        other => panic!(
            "Expected Transition to Discovering, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    Ok(())
}

/// Extra switches satisfy both discovery thresholds rather than requiring an
/// exact count match.
#[sqlx_test]
async fn test_expected_more_discovered_than_expected_transitions(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_rack_profiles();
    config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .rack_capabilities
        .switch
        .count = 1;
    let env =
        create_test_env_with_overrides(pool.clone(), TestEnvOverrides::with_config(config)).await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("Single")),
        &RackConfig::default(),
        None,
    )
    .await?;
    let switch_ids = attach_switches_with_nvos_credentials(&env, &rack_id, 2).await?;

    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, RackState::Discovering);

    for switch_id in switch_ids {
        set_switch_state(
            pool.acquire().await?.as_mut(),
            &switch_id,
            model::switch::SwitchControllerState::Ready,
        )
        .await;
    }
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance { .. }
    ));
    assert!(rack.config.ingestion_in_progress);
    Ok(())
}

/// Discovering waits for ready switches even when compute and power shelves
/// are not used as ingestion gates.
#[sqlx_test]
async fn test_discovering_waits_for_missing_switches(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = config_with_rack_profiles();
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;

    // No ready switches are registered.
    let mut rack = db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("NVL72")),
        &RackConfig::default(),
        None,
    )
    .await?;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    // The ready switch count still gates ingestion.
    let outcome = handler
        .handle_object_state(&rack_id, &mut rack, &RackState::Discovering, &mut ctx)
        .await?;
    assert!(
        matches!(
            outcome,
            StateHandlerOutcome::Wait { ref reason, .. }
                if reason == "waiting for switches ready: switch=0/1"
        ),
        "Discovering should wait when switches are missing, got {:?}",
        std::mem::discriminant(&outcome)
    );

    Ok(())
}

/// Missing compute and power shelves remain visible in health while switches
/// alone control the persisted ingestion transitions.
#[sqlx_test]
async fn test_ingestion_ignores_compute_and_power_shelf_counts(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config_with_rack_profiles()),
    )
    .await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("NVL72")),
        &RackConfig::default(),
        None,
    )
    .await?;
    let _replacement = Box::pin(new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    ))
    .await?;
    let switch_id = attach_switch_with_nvos_credentials(&env, &rack_id).await?;

    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, RackState::Discovering);
    assert!(!rack.config.ingestion_in_progress);

    // The switch is present but still in its initial state.
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, RackState::Discovering);
    assert!(!rack.config.ingestion_in_progress);
    assert!(matches!(
        rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
            if reason == "waiting for switches ready: switch=0/1"
    ));

    db_rack::update_firmware_upgrade_job(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&FirmwareUpgradeJob {
            job_id: Some("previous-cycle".into()),
            ..Default::default()
        }),
    )
    .await?;
    set_switch_state(
        pool.acquire().await?.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Ready,
    )
    .await;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade: FirmwareUpgradeState::Start,
            },
        }
    );
    assert!(rack.config.ingestion_in_progress);
    assert!(rack.firmware_upgrade_job.is_none());
    let report = &rack.health_reports.merges["rack-component-inventory"];
    assert_eq!(
        report
            .alerts
            .iter()
            .map(|alert| alert.target.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("compute"), Some("power_shelf")]
    );
    crate::fixtures::rack::set_rack_controller_state(
        pool.acquire().await?.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::Completed,
        },
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        rack.controller_state.value,
        RackState::Validating {
            validating_state: RackValidationState::Pending
        }
    );
    assert!(!rack.config.ingestion_in_progress);
    Ok(())
}

/// test_discovering_empty_rack_transitions_to_maintenance verifies that a
/// rack in Discovering state with no devices transitions to Maintenance.
#[sqlx_test]
async fn test_discovering_empty_rack_transitions_to_maintenance(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = config_with_rack_profiles();
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;

    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig::default(),
        None,
    )
    .await?;

    let cfg = RackConfig::default();
    db_rack::update(&mut txn, &rack_id, &cfg).await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let mut outcome = handler
        .handle_object_state(&rack_id, &mut rack, &RackState::Discovering, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }
    assert!(
        get_db_rack(&env.pool, &rack_id)
            .await
            .config
            .ingestion_in_progress
    );

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => {
            assert!(
                matches!(next_state, RackState::Maintenance { .. }),
                "Empty rack in Discovering should transition to Maintenance, got {:?}",
                next_state
            );
        }
        other => panic!(
            "Expected Transition to Maintenance, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    Ok(())
}

/// A rack whose maintenance failed waits in Error without re-logging the failure.
#[sqlx_test]
async fn test_error_state_does_nothing(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;

    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;
    set_switch_state(
        pool.acquire().await?.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Ready,
    )
    .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let error_state = RackState::Error {
        certificate_failure: None,
        cause: "test error".to_string(),
        recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
    };
    let (outcome, logs) = capture_logs_async(handler.handle_object_state(
        &rack_id,
        &mut rack,
        &error_state,
        &mut ctx,
    ))
    .await;
    let outcome = outcome?;

    assert!(
        matches!(outcome, StateHandlerOutcome::Wait { .. }),
        "Error state should wait"
    );
    assert_no_warn_or_error_logs(&logs);

    Ok(())
}

/// test_maintenance_completed_transitions_to_validation verifies that
/// Maintenance::Completed transitions to Validation(Pending).
#[sqlx_test]
async fn test_maintenance_completed_transitions_to_validation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig {
            ingestion_in_progress: true,
            ..Default::default()
        },
        None,
    )
    .await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let maintenance_state = RackState::Maintenance {
        maintenance_state: model::rack::RackMaintenanceState::Completed,
    };
    let mut outcome = handler
        .handle_object_state(&rack_id, &mut rack, &maintenance_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }
    assert!(
        !get_db_rack(&env.pool, &rack_id)
            .await
            .config
            .ingestion_in_progress
    );

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => {
            assert!(
                matches!(
                    next_state,
                    RackState::Validating {
                        validating_state: RackValidationState::Pending,
                    }
                ),
                "Maintenance::Completed should transition to Validating(Pending), got {:?}",
                next_state
            );
        }
        other => panic!(
            "Expected Transition, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    Ok(())
}

#[sqlx_test]
async fn test_compute_restart_rejects_desired_off_host_outside_scope(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host_a, host_b) = Box::pin(create_two_compute_rack(&env, &pool)).await?;
    let off_id = host_b.host_snapshot.id;
    set_machine_power_states(
        &pool,
        &off_id,
        model::power_manager::PowerState::Off,
        model::power_manager::PowerState::On,
    )
    .await?;
    let mut txn = pool.txn_begin().await?;
    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope {
                machine_ids: vec![host_a.host_snapshot.id],
                activities: vec![MaintenanceActivity::PowerSequence],
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await?;
    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: None,
            },
        },
    )
    .await?;
    txn.commit().await?;

    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(rack.controller_state.value,
        RackState::Error { ref cause, recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired, .. }
            if cause.contains("desired power state is Off") && cause.contains(&off_id.to_string())
    ));
    assert!(rack.config.maintenance_requested.is_none());
    for machine_id in [host_a.host_snapshot.id, off_id] {
        let machine = db::machine::find_one(&pool, &machine_id, Default::default())
            .await?
            .unwrap();
        assert!(machine.machine_maintenance_requested.is_none());
    }
    let options = db::power_options::get_by_ids(&[off_id], &pool).await?;
    assert_eq!(
        options[0].desired_power_state,
        model::power_manager::PowerState::Off
    );

    // Correcting desired power alone must not silently restart maintenance.
    set_machine_power_states(
        &pool,
        &off_id,
        model::power_manager::PowerState::On,
        model::power_manager::PowerState::On,
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let resumed = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(resumed.controller_state.value, rack.controller_state.value);
    assert_eq!(
        resumed.controller_state.version,
        rack.controller_state.version
    );
    Ok(())
}

#[sqlx_test]
async fn test_nmx_configuration_skips_empty_inventory_and_rejects_invalid_topology(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_rack_profiles();
    let profile = config
        .rack_profiles
        .rack_profiles
        .get_mut("Simple")
        .unwrap();
    profile.rack_hardware_topology = None;
    profile.rack_capabilities.switch.count = 2;
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host_a, host_b) = create_two_compute_rack(&env, &pool).await?;
    for (scenario, switch_count) in [("no switches", 0), ("invalid topology", 2)] {
        if switch_count > 0 {
            attach_switches_with_nvos_credentials(&env, &rack_id, switch_count).await?;
        }
        let mut txn = pool.txn_begin().await?;
        db_rack::update(
            txn.as_mut(),
            &rack_id,
            &RackConfig {
                maintenance_requested: Some(MaintenanceScope {
                    activities: vec![MaintenanceActivity::ConfigureNmxCluster],
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await?;
        crate::fixtures::rack::set_rack_controller_state(
            txn.as_mut(),
            &rack_id,
            RackState::Maintenance {
                maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                    configure_nmx_cluster: ConfigureNmxClusterState::Start,
                },
            },
        )
        .await?;
        txn.commit().await?;
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        if switch_count == 0 {
            assert_eq!(
                rack.controller_state.value,
                RackState::Maintenance {
                    maintenance_state: RackMaintenanceState::Completed,
                },
                "{scenario}"
            );
        } else {
            assert!(
                matches!(rack.controller_state.value,
                    RackState::Error { ref cause, .. } if cause.contains("rack_hardware_topology")
                ),
                "{scenario}"
            );
        }
        for id in [host_a.host_snapshot.id, host_b.host_snapshot.id] {
            let host = db::machine::find_one(&pool, &id, Default::default())
                .await?
                .unwrap();
            assert!(host.machine_maintenance_requested.is_none(), "{scenario}");
        }
        assert!(
            env.rms_sim
                .submitted_configure_switch_certificate_requests()
                .await
                .is_empty(),
            "{scenario}"
        );
    }
    Ok(())
}

#[sqlx_test]
async fn test_compute_hosts_restart_before_nmx_without_overwriting_pending_request(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep the large controller workflow's future out of the SQLx harness frame.
    Box::pin(compute_hosts_restart_before_nmx_workflow(pool)).await
}

async fn compute_hosts_restart_before_nmx_workflow(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_rack_profiles();
    config
        .rack_profiles
        .rack_profiles
        .get_mut("Simple")
        .unwrap()
        .rack_capabilities
        .switch
        .count = 2;
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host_a, host_b) = Box::pin(create_two_compute_rack(&env, &pool)).await?;
    let machine_ids = [host_a.host_snapshot.id, host_b.host_snapshot.id];

    let switch_ids = Box::pin(attach_switches_with_nvos_credentials(&env, &rack_id, 2)).await?;

    // A previously booted, Ready host must report a new boot for this batch.
    env.api
        .reboot_completed(tonic::Request::new(
            rpc::forge::MachineRebootCompletedRequest {
                machine_id: Some(machine_ids[0].into()),
            },
        ))
        .await?;

    let mut txn = pool.txn_begin().await?;
    db::machine::set_machine_maintenance_requested(
        txn.as_mut(),
        machine_ids[0],
        "operator",
        MachineMaintenanceOperation::PowerOn,
    )
    .await?;
    // Explicit power sequencing precedes NMX-C and cannot overwrite an operator request.
    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope {
                activities: vec![
                    MaintenanceActivity::ConfigureNmxCluster,
                    MaintenanceActivity::PowerSequence,
                ],
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await?;
    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: None,
            },
        },
    )
    .await?;
    txn.commit().await?;

    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: None,
            },
        }
    ));
    let configured_state = rack.controller_state.clone();
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, configured_state.value);
    assert_eq!(rack.controller_state.version, configured_state.version);
    assert!(matches!(
        rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
            if reason.contains("unavailable machines") && reason.contains(&machine_ids[0].to_string())
    ));
    let machine_a = db::machine::find_one(
        &pool,
        &machine_ids[0],
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine A should exist");
    let machine_b = db::machine::find_one(
        &pool,
        &machine_ids[1],
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine B should exist");
    assert_eq!(
        machine_a
            .machine_maintenance_requested
            .as_ref()
            .expect("operator request should remain")
            .initiator,
        "operator"
    );
    assert!(machine_b.machine_maintenance_requested.is_none());

    let operator_request = machine_a
        .machine_maintenance_requested
        .expect("operator request should remain");
    let mut txn = pool.txn_begin().await?;
    assert_eq!(
        db::machine::clear_machine_maintenance_requested(
            txn.as_mut(),
            machine_ids[0],
            &operator_request,
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;

    // Allocation can commit before the machine controller leaves Ready. Put it
    // on the last lock target to prove earlier claims roll back with the batch.
    let allocated_id = *machine_ids.iter().max().unwrap();
    sqlx::query("INSERT INTO instances (machine_id) VALUES ($1)")
        .bind(allocated_id)
        .execute(&pool)
        .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, configured_state.value);
    assert_eq!(rack.controller_state.version, configured_state.version);
    assert!(matches!(
        rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
            if reason.contains("no longer eligible") && reason.contains(&allocated_id.to_string())
    ));
    for machine_id in machine_ids {
        let machine = db::machine::find_one(&pool, &machine_id, Default::default())
            .await?
            .unwrap();
        assert!(machine.machine_maintenance_requested.is_none());
    }
    sqlx::query("DELETE FROM instances WHERE machine_id = $1")
        .bind(allocated_id)
        .execute(&pool)
        .await?;

    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: Some(_),
            },
        }
    ));
    assert_eq!(
        env.rms_sim
            .submitted_configure_switch_certificate_requests()
            .await
            .len(),
        0,
        "switch certificates must not be submitted before the reboot barrier"
    );

    let restart_state = rack.controller_state.clone();
    if let RackState::Maintenance {
        maintenance_state:
            RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: Some(targets),
            },
    } = &restart_state.value
    {
        assert_eq!(targets.len(), 2);
        for machine_id in machine_ids {
            assert!(targets.contains(&machine_id));
        }
    }

    // Simulate successful power-control calls: these clear requests but do not
    // prove that the hosts have booted.
    let mut txn = pool.txn_begin().await?;
    for machine_id in machine_ids {
        let machine = db::machine::find_one(
            txn.as_mut(),
            &machine_id,
            model::machine::machine_search_config::MachineSearchConfig::default(),
        )
        .await?
        .expect("restart target should exist");
        let request = machine
            .machine_maintenance_requested
            .expect("rack restart request should be pending");
        assert_eq!(request.initiator, format!("rack-{rack_id}"));
        assert_eq!(request.operation, MachineMaintenanceOperation::Reboot);
        assert_eq!(
            db::machine::clear_machine_maintenance_requested(txn.as_mut(), machine_id, &request,)
                .await?,
            db::ConditionalWrite::Applied(())
        );
    }

    txn.commit().await?;

    // Missing, stale, and boundary-equal reports cannot satisfy the barrier.
    // Reload the persisted state/version on each pass to exercise resume behavior.
    for reboot_time in [
        None,
        Some(restart_state.version.timestamp() - chrono::Duration::seconds(1)),
        Some(restart_state.version.timestamp()),
    ] {
        sqlx::query("UPDATE machines SET last_reboot_time = $1 WHERE id = $2")
            .bind(reboot_time)
            .bind(machine_ids[1])
            .execute(&pool)
            .await?;
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert_eq!(rack.controller_state.value, restart_state.value);
        assert_eq!(rack.controller_state.version, restart_state.version);
    }

    // Boot configuration may start after Reset has completed. Reboot reports
    // must release the rack barrier without waiting for the host to become Ready.
    let boot_configuring = model::machine::ManagedHostState::BootConfiguring {
        desired_version: config_version::ConfigVersion::initial(),
        desired_boot_interface: model::machine_boot_interface::MachineBootInterfaceTarget::MacOnly(
            "02:00:00:00:00:01".parse()?,
        ),
        post_lock_verification_retry_count: 0,
        boot_config_state: model::machine::ReadyBootConfigState::Prepare,
    };
    let mut txn = pool.txn_begin().await?;
    db::machine::update_state(txn.as_mut(), &machine_ids[1], &boot_configuring).await?;
    txn.commit().await?;

    for (index, machine_id) in machine_ids.into_iter().enumerate() {
        env.api
            .reboot_completed(tonic::Request::new(
                rpc::forge::MachineRebootCompletedRequest {
                    machine_id: Some(machine_id.into()),
                },
            ))
            .await?;
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        if index == 0 {
            assert_eq!(rack.controller_state.value, restart_state.value);
            assert_eq!(rack.controller_state.version, restart_state.version);
        } else {
            assert!(matches!(
                rack.controller_state.value,
                RackState::Maintenance {
                    maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                        configure_nmx_cluster: ConfigureNmxClusterState::Start,
                    },
                }
            ));
        }
    }

    let configured_state = get_db_rack(&env.pool, &rack_id).await.controller_state;
    let mut responses = Vec::new();
    for id in [Some(rack_id.to_string()), None] {
        responses.push(
            env.api
                .get_rack(Request::new(rpc::forge::GetRackRequest { id }))
                .await?
                .into_inner()
                .rack,
        );
    }
    responses.push(
        env.api
            .find_racks_by_ids(Request::new(rpc::forge::RacksByIdsRequest {
                rack_ids: vec![rack_id.clone()],
            }))
            .await?
            .into_inner()
            .racks,
    );
    for response in responses {
        let public_rack = response
            .into_iter()
            .find(|rack| rack.id.as_ref() == Some(&rack_id))
            .unwrap();
        assert_eq!(
            public_rack.rack_state,
            "Maintenance(ConfigureNmxCluster(Start))"
        );
        assert_eq!(
            serde_json::from_str::<RackState>(
                &public_rack.status.unwrap().lifecycle.unwrap().state
            )?,
            configured_state.value
        );
    }
    queue_configure_nmx_cluster_v2_success(
        &env,
        &switch_ids,
        switch_ids[0],
        switch_ids[1],
        &RackHardwareTopology::Gb200Nvl72r1C2g4Topology.to_string(),
        true,
    )
    .await;
    Box::pin(run_configure_nmx_cluster_v2_workflow(&env, &rack_id, true)).await?;
    for machine_id in machine_ids {
        let machine = db::machine::find_one(&pool, &machine_id, Default::default())
            .await?
            .unwrap();
        assert!(machine.machine_maintenance_requested.is_none());
    }
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Validating {
            validating_state: RackValidationState::Pending,
        }
    ));
    let machine = db::machine::find_one(&pool, &machine_ids[1], Default::default())
        .await?
        .unwrap();
    assert_eq!(machine.state.value, boot_configuring);

    Ok(())
}

#[sqlx_test]
async fn test_existing_nmx_job_completes_without_inserting_resets(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host_a, host_b) = create_two_compute_rack(&env, &pool).await?;
    env.rms_sim
        .queue_get_configure_switch_certificate_job_status_response(Ok(
            rms::GetConfigureSwitchCertificateJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                state: "completed".to_string(),
                ..Default::default()
            },
        ))
        .await;
    let mut txn = pool.txn_begin().await?;
    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope {
                activities: vec![MaintenanceActivity::ConfigureNmxCluster],
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await?;
    // This asynchronous state is already persisted by main before this change.
    let predecessor_state: RackState = serde_json::from_value(serde_json::json!({
        "state": "maintenance",
        "maintenance_state": {"ConfigureNmxCluster": {"configure_nmx_cluster": {
            "WaitForPrimarySwitchCertificateJob": {"job_id": "legacy-primary-cert-job"}
        }}}
    }))?;
    crate::fixtures::rack::set_rack_controller_state(txn.as_mut(), &rack_id, predecessor_state)
        .await?;
    txn.commit().await?;

    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::Completed,
        }
    );
    for id in [host_a.host_snapshot.id, host_b.host_snapshot.id] {
        let host = db::machine::find_one(&pool, &id, Default::default())
            .await?
            .unwrap();
        assert!(host.machine_maintenance_requested.is_none());
    }
    Ok(())
}

#[sqlx_test]
async fn test_legacy_power_reset_submits_and_resumes_batch(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host_a, host_b) = create_two_compute_rack(&env, &pool).await?;
    // This is the exact PowerReset shape written before restart targets existed.
    let legacy = serde_json::from_value(serde_json::json!({
        "PowerSequence": { "rack_power": "PowerReset" }
    }))?;
    let mut txn = pool.txn_begin().await?;
    db::machine::update_state(
        txn.as_mut(),
        &host_b.host_snapshot.id,
        &model::machine::ManagedHostState::Failed {
            details: model::machine::FailureDetails {
                cause: model::machine::FailureCause::UnhandledState {
                    err: "test failure".into(),
                },
                failed_at: chrono::Utc::now(),
                source: model::machine::FailureSource::StateMachine,
            },
            machine_id: host_b.host_snapshot.id.into(),
            retry_count: 0,
        },
    )
    .await?;
    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: legacy,
        },
    )
    .await?;
    txn.commit().await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    let expected_ids = vec![host_a.host_snapshot.id, host_b.host_snapshot.id];
    let RackState::Maintenance {
        maintenance_state:
            RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: Some(ref targets),
            },
    } = rack.controller_state.value
    else {
        panic!("expected submitted PowerReset");
    };
    assert_eq!(targets.len(), expected_ids.len());
    let mut requests = Vec::new();
    for id in &expected_ids {
        assert!(targets.contains(id));
        let machine = db::machine::find_one(&pool, id, Default::default())
            .await?
            .unwrap();
        let request = machine.machine_maintenance_requested.unwrap();
        assert_eq!(request.operation, MachineMaintenanceOperation::Reboot);
        requests.push(request);
    }
    // A saved batch can contain a Reset queued before graceful reboots were
    // introduced. Resume it without rejecting or rewriting that operation.
    requests[0].operation = MachineMaintenanceOperation::Reset { graceful: false };
    assert_eq!(
        sqlx::query("UPDATE machines SET machine_maintenance_requested = $1 WHERE id = $2")
            .bind(sqlx::types::Json(&requests[0]))
            .bind(expected_ids[0])
            .execute(&pool)
            .await?
            .rows_affected(),
        1
    );
    let mut responses = Vec::new();
    for id in [Some(rack_id.to_string()), None] {
        responses.push(
            env.api
                .get_rack(Request::new(rpc::forge::GetRackRequest { id }))
                .await?
                .into_inner()
                .rack,
        );
    }
    responses.push(
        env.api
            .find_racks_by_ids(Request::new(rpc::forge::RacksByIdsRequest {
                rack_ids: vec![rack_id.clone()],
            }))
            .await?
            .into_inner()
            .racks,
    );
    for response in responses {
        let public_rack = response
            .into_iter()
            .find(|r| r.id.as_ref() == Some(&rack_id))
            .unwrap();
        assert_eq!(
            public_rack.rack_state,
            "Maintenance(PowerSequence(PowerReset))"
        );
        let lifecycle = public_rack.status.unwrap().lifecycle.unwrap();
        assert_eq!(
            serde_json::from_str::<RackState>(&lifecycle.state)?,
            rack.controller_state.value
        );
    }
    env.run_rack_controller_iteration().await;
    let resumed = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(resumed.controller_state.value, rack.controller_state.value);
    assert_eq!(
        resumed.controller_state.version,
        rack.controller_state.version
    );
    for (id, request) in expected_ids.iter().zip(requests) {
        let machine = db::machine::find_one(&pool, id, Default::default())
            .await?
            .unwrap();
        assert_eq!(machine.machine_maintenance_requested, Some(request));
    }
    Ok(())
}

#[sqlx_test]
async fn test_terminate_compute_restarts_uses_saved_targets(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host_a, host_b) = create_two_compute_rack(&env, &pool).await?;
    let ids = vec![host_a.host_snapshot.id, host_b.host_snapshot.id];
    let mut txn = pool.txn_begin().await?;
    db::machine::update_state(
        txn.as_mut(),
        &ids[1],
        &model::machine::ManagedHostState::Failed {
            details: model::machine::FailureDetails {
                cause: model::machine::FailureCause::UnhandledState {
                    err: "test failure".into(),
                },
                failed_at: chrono::Utc::now(),
                source: model::machine::FailureSource::StateMachine,
            },
            machine_id: ids[1].into(),
            retry_count: 0,
        },
    )
    .await?;
    for id in &ids {
        db::machine::set_machine_maintenance_requested(
            txn.as_mut(),
            *id,
            &format!("rack-{rack_id}"),
            MachineMaintenanceOperation::Reboot,
        )
        .await?;
    }
    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: Some(ids.clone()),
            },
        },
    )
    .await?;
    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope {
                machine_ids: vec![ids[0]],
                ..Default::default()
            }),
            maintenance_termination_requested: true,
            ..Default::default()
        },
    )
    .await?;
    // The second target is outside both the original scope and current membership.
    sqlx::query("UPDATE machines SET rack_id = NULL WHERE id = $1")
        .bind(ids[1])
        .execute(txn.as_mut())
        .await?;
    txn.commit().await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Error { .. }
    ));
    assert!(rack.config.maintenance_requested.is_none());
    assert!(!rack.config.maintenance_termination_requested);
    for id in ids {
        let machine = db::machine::find_one(&pool, &id, Default::default())
            .await?
            .unwrap();
        assert!(machine.machine_maintenance_requested.is_none());
    }
    Ok(())
}

/// test_ready_with_no_labels_stays_ready verifies that Ready with no
/// validation metadata labels on machines stays in Ready (do_nothing).
#[sqlx_test]
async fn test_ready_with_no_labels_stays_ready(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig::default(),
        None,
    )
    .await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let ready_state = RackState::Ready;
    let outcome = handler
        .handle_object_state(&rack_id, &mut rack, &ready_state, &mut ctx)
        .await?;

    assert!(
        matches!(
            outcome,
            StateHandlerOutcome::Wait { .. } | StateHandlerOutcome::DoNothing { .. }
        ),
        "Ready with no labels should wait or do nothing, got {:?}",
        std::mem::discriminant(&outcome)
    );

    Ok(())
}

/// test_firmware_upgrade_start_skips_without_json verifies that
/// Maintenance::FirmwareUpgrade(Start) skips firmware flashing when no
/// firmware object JSON source is configured for rack maintenance.
#[sqlx_test]
async fn test_firmware_upgrade_start_skips_without_json(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host) = create_single_compute_rack(&env, &pool).await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::Start,
        },
    };
    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => {
            assert!(
                matches!(
                    next_state,
                    RackState::Maintenance {
                        maintenance_state: RackMaintenanceState::NVOSUpdate {
                            nvos_update: NvosUpdateState::Start,
                        },
                    }
                ),
                "FirmwareUpgrade(Start) should skip firmware without JSON and advance to the next requested activity, got {:?}",
                next_state
            );
        }
        other => panic!(
            "Expected Transition, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    let requests = env.rms_sim.submitted_apply_firmware_object_requests().await;
    assert!(
        requests.is_empty(),
        "firmware apply should not be submitted without a firmware object JSON source"
    );

    let machine = db::machine::find_one(
        &pool,
        &host.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine should exist");
    assert!(machine.host_reprovision_requested.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_ingestion_transitions_to_firmware_upgrade_and_submits_rack_profile_firmware_object(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const FIRMWARE_OBJECT_URL: &str =
        "https://firmware.example.invalid/sot/single-rack-ingestion.json";

    const CONFIG_JSON: &str = r#"{"Id":"single-rack-ingestion"}"#;

    let firmware_object_fetcher = Arc::new(StaticFirmwareObjectFetcher {
        response: Mutex::new(Err("temporary SOT host failure".to_string())),
        requested_urls: Mutex::new(Vec::new()),
        requested_timeouts: Mutex::new(Vec::new()),
    });

    let mut config = config_with_rack_profiles();

    let compute = &mut config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .rack_capabilities
        .compute;
    compute.count = 3;
    compute.name = Some("GB200".to_string());

    let switch = &mut config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .rack_capabilities
        .switch;

    switch.count = 2;
    switch.name = Some("NVLinkSwitch".to_string());
    config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .rack_capabilities
        .power_shelf
        .count = 1;

    config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .firmware_object = Some(RackFirmwareObjectConfig {
        url: url::Url::parse(FIRMWARE_OBJECT_URL).unwrap(),
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(17),
    });

    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            firmware_object_fetcher: Some(firmware_object_fetcher.clone()),
            ..Default::default()
        },
    )
    .await;

    let (rack_id, host) = create_single_compute_rack(&env, &pool).await?;
    let unfinished = Box::pin(new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    ))
    .await?;
    set_machine_host_reprovision_state(
        &pool,
        &unfinished.host_snapshot.id,
        model::machine::HostReprovisionState::CheckingFirmware,
    )
    .await?;
    // An unfinished host without topology must not block the ready batch's loader.
    sqlx::query("DELETE FROM machine_topologies WHERE machine_id = $1")
        .bind(unfinished.host_snapshot.id)
        .execute(&pool)
        .await?;
    let off = Box::pin(new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    ))
    .await?;
    set_machine_power_states(
        &pool,
        &off.host_snapshot.id,
        model::power_manager::PowerState::Off,
        model::power_manager::PowerState::On,
    )
    .await?;
    let initial_switches = attach_switches_with_nvos_credentials(&env, &rack_id, 2).await?;
    let extra_switch = initial_switches[0];
    set_switch_state(
        pool.acquire().await?.as_mut(),
        &extra_switch,
        model::switch::SwitchControllerState::Ready,
    )
    .await;
    let shelf = create_test_power_shelf(pool.acquire().await?.as_mut(), &rack_id, 0xd1).await;
    set_power_shelf_state(
        pool.acquire().await?.as_mut(),
        &shelf,
        model::power_shelf::PowerShelfControllerState::Ready,
    )
    .await;
    let machine_id = host.host_snapshot.id.to_string();
    let switch_id = initial_switches[1];
    set_switch_state(
        pool.acquire().await?.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Ready,
    )
    .await;
    let switch_id = switch_id.to_string();

    env.rms_sim
        .queue_apply_firmware_object_response(rms::ApplyFirmwareObjectResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                message: "accepted".to_string(),
                job_id: "parent-job".to_string(),
                stats: Some(rms::NodeOperationStats {
                    total_nodes: 2,
                    successful_nodes: 2,
                    failed_nodes: 0,
                }),
                ..Default::default()
            }),
            object_id: "single-rack-ingestion".to_string(),
            jobs: vec![
                rms::NodeFirmwareJobInfo {
                    node_id: machine_id.clone(),
                    job_id: "compute-child-job".to_string(),
                },
                rms::NodeFirmwareJobInfo {
                    node_id: switch_id.clone(),
                    job_id: "switch-child-job".to_string(),
                },
            ],
        })
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let handler = RackStateHandler::default();

    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();

    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let mut ingestion_outcome = handler
        .handle_object_state(&rack_id, &mut rack, &RackState::Discovering, &mut ctx)
        .await?;
    if let Some(txn) = ingestion_outcome.take_transaction() {
        txn.commit().await?;
    }
    assert!(
        get_db_rack(&env.pool, &rack_id)
            .await
            .config
            .ingestion_in_progress
    );
    let StateHandlerOutcome::Transition {
        next_state: firmware_state,
        ..
    } = ingestion_outcome
    else {
        panic!("ready ingestion inventory should transition to firmware maintenance");
    };
    assert!(matches!(
        firmware_state,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade: FirmwareUpgradeState::Start,
            },
        }
    ));
    set_switch_state(
        pool.acquire().await?.as_mut(),
        &extra_switch,
        model::switch::SwitchControllerState::Error {
            cause: "unrelated discovery failure".into(),
            resume_bring_up: false,
        },
    )
    .await;

    let error = match handler
        .handle_object_state(&rack_id, &mut rack, &firmware_state, &mut ctx)
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("SOT fetch failure should keep the state retryable"),
    };
    assert!(error.to_string().contains("temporary SOT host failure"));
    assert!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .is_empty()
    );

    *firmware_object_fetcher.response.lock().unwrap() = Ok("[]".to_string());

    let error = match handler
        .handle_object_state(&rack_id, &mut rack, &firmware_state, &mut ctx)
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("non-object SOT JSON should be rejected"),
    };
    assert!(
        error
            .to_string()
            .contains("configured SOT firmware object is not a JSON object")
    );
    assert!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .is_empty()
    );

    *firmware_object_fetcher.response.lock().unwrap() = Ok(CONFIG_JSON.to_string());

    let mut outcome = handler
        .handle_object_state(&rack_id, &mut rack, &firmware_state, &mut ctx)
        .await?;

    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert!(matches!(
        outcome,
        StateHandlerOutcome::Transition {
            next_state: RackState::Maintenance {
                maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                    rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
                },
            },
            ..
        }
    ));

    assert_eq!(
        *firmware_object_fetcher.requested_urls.lock().unwrap(),
        vec![
            FIRMWARE_OBJECT_URL.to_string(),
            FIRMWARE_OBJECT_URL.to_string(),
            FIRMWARE_OBJECT_URL.to_string(),
        ]
    );

    assert_eq!(
        *firmware_object_fetcher.requested_timeouts.lock().unwrap(),
        vec![
            std::time::Duration::from_secs(17),
            std::time::Duration::from_secs(17),
            std::time::Duration::from_secs(17),
        ]
    );

    let requests = env.rms_sim.submitted_apply_firmware_object_requests().await;

    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].config_json, CONFIG_JSON);

    let requested_node_ids = requests[0]
        .nodes
        .as_ref()
        .unwrap()
        .nodes
        .iter()
        .map(|node| node.node_id.as_str())
        .collect::<std::collections::HashSet<_>>();

    assert_eq!(
        requested_node_ids,
        std::collections::HashSet::from([machine_id.as_str(), switch_id.as_str()])
    );

    assert_eq!(
        requests[0].access_token.as_deref(),
        Some(carbide_rack::firmware_object::RMS_NOAUTH_ACCESS_TOKEN)
    );

    assert!(requests[0].component_filters.is_empty());
    assert!(!requests[0].force_update);

    let durable = get_db_rack(&env.pool, &rack_id).await;
    let job = durable.firmware_upgrade_job.unwrap();
    assert_eq!(job.ingestion_power_shelf_ids, Some(vec![shelf]));
    assert_eq!(job.machines.len(), 1);
    assert_eq!(job.machines[0].node_id, machine_id);
    assert_eq!(job.switches.len(), 1);
    assert_eq!(job.switches[0].node_id, switch_id);
    let off = db::machine::find_one(&pool, &off.host_snapshot.id, Default::default())
        .await?
        .unwrap();
    assert!(matches!(
        off.state.value,
        model::machine::ManagedHostState::Ready
    ));
    assert!(off.host_reprovision_requested.is_none());
    assert!(off.machine_maintenance_requested.is_none());
    assert!(off.rack_fw_details.is_none());
    let power_options = db::power_options::get_by_ids(&[off.id], pool.acquire().await?.as_mut())
        .await?
        .pop()
        .unwrap();
    assert_eq!(
        power_options.desired_power_state,
        model::power_manager::PowerState::Off
    );
    let unfinished = db::machine::find_one(&pool, &unfinished.host_snapshot.id, Default::default())
        .await?
        .unwrap();
    assert!(unfinished.host_reprovision_requested.is_none());
    let machine = db::machine::find_one(
        &pool,
        &host.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine should exist");

    assert!(machine.host_reprovision_requested.is_some());

    Ok(())
}

#[sqlx_test]
async fn test_ingestion_firmware_start_waits_when_all_compute_is_desired_off(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_rack_profiles();
    config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .firmware_object = Some(RackFirmwareObjectConfig {
        url: url::Url::parse("https://firmware.example.invalid/ingestion.json")?,
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(10),
    });
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            firmware_object_fetcher: Some(Arc::new(StaticFirmwareObjectFetcher {
                response: Mutex::new(Ok(r#"{"Id":"ingestion"}"#.to_string())),
                requested_urls: Mutex::new(Vec::new()),
                requested_timeouts: Mutex::new(Vec::new()),
            })),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, off) = create_single_compute_rack(&env, &pool).await?;
    set_machine_power_states(
        &pool,
        &off.host_snapshot.id,
        model::power_manager::PowerState::Off,
        model::power_manager::PowerState::On,
    )
    .await?;
    let mut txn = pool.begin().await?;
    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            ingestion_in_progress: true,
            ..Default::default()
        },
    )
    .await?;
    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade: FirmwareUpgradeState::Start,
            },
        },
    )
    .await?;
    txn.commit().await?;

    for _ in 0..2 {
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert_eq!(
            rack.controller_state.value,
            RackState::Maintenance {
                maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                    rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
                },
            }
        );
        assert!(rack.config.ingestion_in_progress);
        let job = rack.firmware_upgrade_job.unwrap();
        assert!(job.started_at.is_some());
        assert!(job.completed_at.is_none());
        assert_ne!(job.status, Some(FirmwareProgressState::Completed));
        assert!(job.machines.is_empty());
        assert!(job.switches.is_empty());
        let machine = db::machine::find_one(&pool, &off.host_snapshot.id, Default::default())
            .await?
            .unwrap();
        assert!(matches!(
            machine.state.value,
            model::machine::ManagedHostState::Ready
        ));
        assert!(machine.host_reprovision_requested.is_none());
        assert!(machine.machine_maintenance_requested.is_none());
        assert!(machine.rack_fw_details.is_none());
        let power_options =
            db::power_options::get_by_ids(&[off.host_snapshot.id], pool.acquire().await?.as_mut())
                .await?
                .pop()
                .unwrap();
        assert_eq!(
            power_options.desired_power_state,
            model::power_manager::PowerState::Off
        );
        assert!(
            env.rms_sim
                .submitted_apply_firmware_object_requests()
                .await
                .is_empty()
        );
    }
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
        if reason.contains("pending=1") && reason.contains(&format!(
            "excluded because desired power state is Off: [{}]",
            off.host_snapshot.id
        ))
    ));
    Ok(())
}

/// A failed admitted device does not finish the ingestion firmware job while a
/// desired-off host still awaits admission.
#[sqlx_test]
async fn test_ingestion_firmware_failure_stays_open_while_desired_off_host_waits(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_rack_profiles();
    let profile = config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap();
    profile.rack_capabilities.compute.count = 2;
    profile.firmware_object = Some(RackFirmwareObjectConfig {
        url: url::Url::parse("https://firmware.example.invalid/ingestion.json")?,
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(10),
    });
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            firmware_object_fetcher: Some(Arc::new(StaticFirmwareObjectFetcher {
                response: Mutex::new(Ok(r#"{"Id":"ingestion"}"#.to_string())),
                requested_urls: Mutex::new(Vec::new()),
                requested_timeouts: Mutex::new(Vec::new()),
            })),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, admitted) = create_single_compute_rack(&env, &pool).await?;
    let off = Box::pin(new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    ))
    .await?;
    set_machine_power_states(
        &pool,
        &off.host_snapshot.id,
        model::power_manager::PowerState::Off,
        model::power_manager::PowerState::On,
    )
    .await?;
    let waiting = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    };
    let mut txn = pool.begin().await?;
    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            ingestion_in_progress: true,
            ..Default::default()
        },
    )
    .await?;
    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade: FirmwareUpgradeState::Start,
            },
        },
    )
    .await?;
    txn.commit().await?;
    queue_ingestion_firmware_batch(&env, "admitted", &admitted.host_snapshot.id.to_string()).await;
    env.run_rack_controller_iteration().await;
    assert_eq!(
        get_db_rack(&env.pool, &rack_id)
            .await
            .controller_state
            .value,
        waiting
    );

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "admitted-child".to_string(),
            execution_state: rms::JobExecutionState::Failed as i32,
            ..Default::default()
        })
        .await;
    set_machine_host_reprovision_state(
        &pool,
        &admitted.host_snapshot.id,
        failed_rack_firmware_upgrade_state(),
    )
    .await?;
    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, waiting);
    assert!(matches!(rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
        if reason.contains("failed=1") && reason.contains("pending=1/2")
            && reason.contains(&off.host_snapshot.id.to_string())
    ));
    let job = rack.firmware_upgrade_job.unwrap();
    assert_eq!(job.status, Some(FirmwareProgressState::InProgress));
    assert!(job.completed_at.is_none());
    assert_eq!(job.machines.len(), 1);
    assert_eq!(job.machines[0].status, FirmwareProgressState::Failed);
    Ok(())
}

#[sqlx_test]
async fn test_firmware_upgrade_start_rejects_desired_off_machine_before_rms_submission(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            compute_tray_use_state_controller: Some(true),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host, other) = create_two_compute_rack(&env, &pool).await?;
    let mut ids = [host.host_snapshot.id, other.host_snapshot.id];
    ids.sort();
    for id in &ids {
        set_machine_power_states(
            &pool,
            id,
            model::power_manager::PowerState::Off,
            model::power_manager::PowerState::On,
        )
        .await?;
    }

    let config = RackConfig {
        maintenance_requested: Some(MaintenanceScope {
            machine_ids: vec![ids[1], ids[0]],
            activities: vec![MaintenanceActivity::FirmwareUpgrade {
                firmware_version: Some(r#"{"Id":"fw-json"}"#.to_string()),
                components: vec!["BMC".to_string()],
                force_update: false,
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut txn = pool.acquire().await?;
    db_rack::update(txn.as_mut(), &rack_id, &config).await?;
    drop(txn);
    env.api
        .credential_manager()
        .set_credentials(
            &CredentialKey::RackMaintenanceAccessToken {
                rack_id: rack_id.clone(),
            },
            &Credentials::UsernamePassword {
                username: "access_token".to_string(),
                password: "token".to_string(),
            },
        )
        .await
        .map_err(|error| eyre::eyre!("failed to set maintenance access token: {}", error))?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };
    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::Start,
        },
    };

    let mut outcome = handler
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    let StateHandlerOutcome::Transition {
        next_state: RackState::Error { cause, .. },
        ..
    } = outcome
    else {
        panic!("desired-Off target should fail rack firmware start");
    };
    assert!(
        cause.ends_with(&format!(
            "desired power state is Off: {}, {}",
            ids[0], ids[1]
        )),
        "{cause}"
    );
    assert!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .is_empty()
    );

    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(rack.config.maintenance_requested.is_none());
    let failed = rack
        .firmware_upgrade_job
        .as_ref()
        .expect("retain pre-dispatch failure");
    let mut retained_ids: Vec<_> = failed.machines.iter().map(|m| m.node_id.clone()).collect();
    retained_ids.sort();
    assert_eq!(retained_ids, ids.map(|id| id.to_string()));
    for machine in &failed.machines {
        assert_eq!(machine.status, model::rack::FirmwareProgressState::Failed);
        assert!(machine.job_id.is_none());
    }
    let mac = host.host_snapshot.status.bmc_info.mac.unwrap();
    db::direct_dispatch_rms_job::save(
        &pool,
        mac,
        db::direct_dispatch_rms_job::RmsJobKind::FirmwareObject,
        "old-direct",
    )
    .await?;
    sqlx::query(
        "UPDATE direct_dispatch_rms_jobs SET created = now() - interval '1 day' WHERE bmc_mac = $1",
    )
    .bind(mac)
    .execute(&pool)
    .await?;
    let statuses = env
        .api
        .get_component_firmware_status(tonic::Request::new(
            rpc::forge::GetComponentFirmwareStatusRequest {
                target: Some(
                    rpc::forge::get_component_firmware_status_request::Target::MachineIds(
                        rpc::common::HostMachineIdList {
                            machine_ids: vec![host.host_snapshot.id],
                        },
                    ),
                ),
                ..Default::default()
            },
        ))
        .await?
        .into_inner()
        .statuses;
    assert_eq!(
        statuses[0].state,
        rpc::forge::FirmwareUpdateState::FwStateFailed as i32
    );
    assert!(statuses[0].target_version.is_empty());
    assert!(
        statuses[0]
            .result
            .as_ref()
            .unwrap()
            .error
            .contains("desired power state is Off")
    );

    for id in ids {
        let machine = db::machine::find_one(&pool, &id, Default::default())
            .await?
            .expect("machine should exist");
        assert!(machine.host_reprovision_requested.is_none());
    }
    let token = env
        .test_credential_manager
        .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
            rack_id: rack_id.clone(),
        })
        .await
        .map_err(|error| eyre::eyre!("failed to get maintenance access token: {}", error))?;
    assert!(token.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_firmware_upgrade_start_submits_json_and_deletes_access_token(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let firmware_object_fetcher = Arc::new(StaticFirmwareObjectFetcher {
        response: Mutex::new(Err(
            "explicit firmware request must not fetch the profile URL".to_string(),
        )),
        requested_urls: Mutex::new(Vec::new()),
        requested_timeouts: Mutex::new(Vec::new()),
    });
    let mut config = config_with_rack_profiles();
    config
        .rack_profiles
        .rack_profiles
        .get_mut("NVL72")
        .unwrap()
        .firmware_object = Some(RackFirmwareObjectConfig {
        url: url::Url::parse("https://firmware.example.invalid/sot/nvl72.json").unwrap(),
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(11),
    });

    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            firmware_object_fetcher: Some(firmware_object_fetcher.clone()),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;
    let switch_id_string = switch_id.to_string();

    env.api
        .on_demand_rack_maintenance(Request::new(rpc::forge::RackMaintenanceOnDemandRequest {
            rack_id: Some(rack_id.clone()),
            scope: Some(rpc::forge::RackMaintenanceScope {
                machine_ids: vec![],
                switch_ids: vec![switch_id_string.clone()],
                power_shelf_ids: vec![],
                activities: vec![rpc::forge::MaintenanceActivityConfig {
                    activity: Some(
                        rpc::forge::maintenance_activity_config::Activity::FirmwareUpgrade(
                            rpc::forge::FirmwareUpgradeActivity {
                                firmware_version: r#"{"Id":"fw-json"}"#.to_string(),
                                components: vec!["BMC".to_string()],
                                access_token: Some("token".to_string()),
                                force_update: true,
                            },
                        ),
                    ),
                }],
            }),
        }))
        .await?;
    env.rms_sim
        .queue_apply_firmware_object_response(rms::ApplyFirmwareObjectResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                message: "accepted".to_string(),
                job_id: "parent-job".to_string(),
                stats: Some(rms::NodeOperationStats {
                    total_nodes: 1,
                    successful_nodes: 1,
                    failed_nodes: 0,
                }),
                ..Default::default()
            }),
            object_id: "fw-json".to_string(),
            jobs: vec![rms::NodeFirmwareJobInfo {
                node_id: switch_id_string.clone(),
                job_id: "child-job".to_string(),
            }],
        })
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::Start,
        },
    };
    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert!(
        matches!(
            outcome,
            StateHandlerOutcome::Transition {
                next_state: RackState::Maintenance {
                    maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                        rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
                    },
                },
                ..
            }
        ),
        "expected FirmwareUpgrade(WaitForComplete), got {:?}",
        std::mem::discriminant(&outcome),
    );
    let requests = env.rms_sim.submitted_apply_firmware_object_requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].config_json, r#"{"Id":"fw-json"}"#);
    assert_eq!(requests[0].access_token.as_deref(), Some("token"));
    assert_eq!(requests[0].firmware_type, "prod");
    assert!(requests[0].force_update);
    assert_eq!(requests[0].nodes.as_ref().unwrap().nodes.len(), 1);
    assert!(
        firmware_object_fetcher
            .requested_urls
            .lock()
            .unwrap()
            .is_empty()
    );

    let token_after = env
        .test_credential_manager
        .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
            rack_id: rack_id.clone(),
        })
        .await
        .expect("credential lookup should succeed");
    assert!(token_after.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_firmware_upgrade_start_missing_profile_deletes_access_token(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(&mut txn, &rack_id, None, &RackConfig::default(), None).await?;
    drop(txn);

    let switch_id = attach_switch_with_nvos_credentials(&env, &rack_id).await?;
    let config = RackConfig {
        maintenance_requested: Some(MaintenanceScope {
            switch_ids: vec![switch_id],
            activities: vec![MaintenanceActivity::FirmwareUpgrade {
                firmware_version: Some(r#"{"Id":"fw-json"}"#.to_string()),
                components: vec!["BMC".to_string()],
                force_update: false,
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut txn = pool.acquire().await?;
    db_rack::update(&mut txn, &rack_id, &config).await?;
    drop(txn);

    env.api
        .credential_manager()
        .set_credentials(
            &CredentialKey::RackMaintenanceAccessToken {
                rack_id: rack_id.clone(),
            },
            &Credentials::UsernamePassword {
                username: "access_token".to_string(),
                password: "token".to_string(),
            },
        )
        .await
        .map_err(|error| eyre::eyre!("failed to set maintenance access token: {}", error))?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::Start,
        },
    };
    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert!(
        matches!(
            outcome,
            StateHandlerOutcome::Transition {
                next_state: RackState::Error { .. },
                ..
            }
        ),
        "expected missing rack profile to transition to Error"
    );
    let token_after = env
        .test_credential_manager
        .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
            rack_id: rack_id.clone(),
        })
        .await
        .map_err(|error| eyre::eyre!("failed to get maintenance access token: {}", error))?;

    assert!(token_after.is_none());

    Ok(())
}

/// A machine that cannot consume its rack reprovision request because desired
/// power is Off fails the rack job without clearing requests already owned by
/// active device reprovisioning state machines.
#[sqlx_test]
async fn test_firmware_upgrade_wait_for_complete_recovers_power_blocked_machine(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, blocked_host, active_host) = create_two_compute_rack(&env, &pool).await?;
    set_machine_power_states(
        &pool,
        &blocked_host.host_snapshot.id,
        model::power_manager::PowerState::Off,
        model::power_manager::PowerState::Off,
    )
    .await?;

    let scope = MaintenanceScope {
        machine_ids: vec![blocked_host.host_snapshot.id, active_host.host_snapshot.id],
        activities: vec![MaintenanceActivity::FirmwareUpgrade {
            firmware_version: Some(r#"{"Id":"fw-json"}"#.to_string()),
            components: vec!["BMC".to_string()],
            force_update: false,
        }],
        ..Default::default()
    };
    let job = FirmwareUpgradeJob {
        job_id: Some("parent-job".to_string()),
        status: Some(FirmwareProgressState::InProgress),
        started_at: Some(chrono::Utc::now()),
        ..Default::default()
    };
    let initiator = format!("rack-{rack_id}");
    let mut txn = pool.txn_begin().await?;
    let config = RackConfig {
        maintenance_requested: Some(scope),
        ..Default::default()
    };
    db_rack::update(txn.as_mut(), &rack_id, &config).await?;
    db_rack::update_firmware_upgrade_job(txn.as_mut(), &rack_id, Some(&job)).await?;
    db::host_machine_update::trigger_host_reprovisioning_request(
        txn.as_mut(),
        &initiator,
        &blocked_host.host_snapshot.id,
    )
    .await?;
    db::host_machine_update::trigger_host_reprovisioning_request(
        txn.as_mut(),
        &initiator,
        &active_host.host_snapshot.id,
    )
    .await?;
    txn.commit().await?;
    env.api
        .credential_manager()
        .set_credentials(
            &CredentialKey::RackMaintenanceAccessToken {
                rack_id: rack_id.clone(),
            },
            &Credentials::UsernamePassword {
                username: "access_token".to_string(),
                password: "token".to_string(),
            },
        )
        .await
        .map_err(|error| eyre::eyre!("failed to set maintenance access token: {}", error))?;
    set_machine_host_reprovision_state(
        &pool,
        &active_host.host_snapshot.id,
        waiting_for_rack_firmware_upgrade_state(),
    )
    .await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };
    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    };

    let (outcome, logs) =
        capture_logs_async(handler.handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx))
            .await;
    let mut outcome = outcome?;

    let StateHandlerOutcome::Transition {
        next_state: RackState::Error { cause, .. },
        ..
    } = &outcome
    else {
        panic!("power-blocked rack firmware job should transition to Error");
    };
    assert_logged_error_transition(&logs, cause);
    assert!(cause.contains(&blocked_host.host_snapshot.id.to_string()));
    assert!(!cause.contains(&active_host.host_snapshot.id.to_string()));

    let rack_before_transition = get_db_rack(&env.pool, &rack_id).await;
    assert!(
        rack_before_transition
            .config
            .maintenance_requested
            .is_some()
    );
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(rack.config.maintenance_requested.is_none());
    let job = rack
        .firmware_upgrade_job
        .expect("failed firmware job should be retained");
    assert_eq!(job.status, Some(FirmwareProgressState::Failed));
    assert!(job.completed_at.is_some());

    let blocked_machine = db::machine::find_one(
        &pool,
        &blocked_host.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("blocked machine should exist");
    assert!(blocked_machine.host_reprovision_requested.is_none());
    let active_machine = db::machine::find_one(
        &pool,
        &active_host.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("active machine should exist");
    assert!(active_machine.host_reprovision_requested.is_some());
    let token = env
        .test_credential_manager
        .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
            rack_id: rack_id.clone(),
        })
        .await
        .map_err(|error| eyre::eyre!("failed to get maintenance access token: {}", error))?;
    assert!(token.is_none());

    Ok(())
}

// This multi-device fixture exceeds the default test-thread stack. Keep the
// larger stack local to this test, as in the firmware completion test below.
#[test]
fn test_rack_maintenance_termination_unwinds_all_scoped_device_state() {
    let mut args = ::sqlx::testing::TestArgs::new(concat!(
        module_path!(),
        "::test_rack_maintenance_termination_unwinds_all_scoped_device_state"
    ));
    args.fixtures(Box::leak(Box::new(vec![])));

    let test_fn: fn(sqlx::PgPool) -> _ =
        test_rack_maintenance_termination_unwinds_all_scoped_device_state_body;

    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            sqlx_testing::TestFn::run_test(test_fn, args)
                .expect("rack maintenance termination test failed")
        })
        .expect("failed to spawn the rack maintenance termination test thread")
        .join()
        .expect("rack maintenance termination test thread panicked");
}

async fn test_rack_maintenance_termination_unwinds_all_scoped_device_state_body(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    // Keep the two-host fixture future off libtest's default thread stack.
    let (rack_id, ready_host, active_host) = Box::pin(create_two_compute_rack(&env, &pool)).await?;
    let switch_id = attach_switch_with_nvos_credentials(&env, &rack_id).await?;
    let initiator = format!("rack-{rack_id}");
    let now = chrono::Utc::now();
    let maintenance_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    };

    let mut txn = pool.txn_begin().await?;
    let power_shelf_id = create_test_power_shelf(txn.as_mut(), &rack_id, 0xb1).await;
    set_switch_state(
        txn.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Ready,
    )
    .await;
    set_power_shelf_state(
        txn.as_mut(),
        &power_shelf_id,
        model::power_shelf::PowerShelfControllerState::Ready,
    )
    .await;

    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        maintenance_state.clone(),
    )
    .await?;
    let config = RackConfig {
        maintenance_requested: Some(MaintenanceScope::default()),
        maintenance_termination_requested: true,
        ..Default::default()
    };
    db_rack::update(txn.as_mut(), &rack_id, &config).await?;
    db_rack::update_firmware_upgrade_job(
        txn.as_mut(),
        &rack_id,
        Some(&FirmwareUpgradeJob {
            status: Some(FirmwareProgressState::InProgress),
            started_at: Some(now),
            ..Default::default()
        }),
    )
    .await?;
    db_rack::update_nvos_update_job(
        txn.as_mut(),
        &rack_id,
        Some(&model::rack::NvosUpdateJob {
            status: Some("completed".to_string()),
            started_at: Some(now),
            completed_at: Some(now),
            ..Default::default()
        }),
    )
    .await?;

    for machine_id in [ready_host.host_snapshot.id, active_host.host_snapshot.id] {
        db::host_machine_update::trigger_host_reprovisioning_request(
            txn.as_mut(),
            &initiator,
            &machine_id,
        )
        .await?;
        db::machine::update_rack_fw_details(
            txn.as_mut(),
            &machine_id,
            Some(&RackFirmwareUpgradeStatus {
                task_id: "firmware-job".to_string(),
                status: RackFirmwareUpgradeState::InProgress,
                started_at: Some(now),
                ended_at: None,
            }),
        )
        .await?;
    }
    db_switch::set_switch_reprovisioning_requested(txn.as_mut(), switch_id, &initiator, vec![])
        .await?;
    db_switch::update_firmware_upgrade_status(
        txn.as_mut(),
        switch_id,
        Some(&RackFirmwareUpgradeStatus {
            task_id: "firmware-job".to_string(),
            status: RackFirmwareUpgradeState::InProgress,
            started_at: Some(now),
            ended_at: None,
        }),
    )
    .await?;
    db::power_shelf::set_power_shelf_reprovisioning_requested(
        txn.as_mut(),
        power_shelf_id,
        &initiator,
        vec![],
    )
    .await?;
    db::power_shelf::update_firmware_upgrade_status(
        txn.as_mut(),
        power_shelf_id,
        Some(&RackFirmwareUpgradeStatus {
            task_id: "firmware-job".to_string(),
            status: RackFirmwareUpgradeState::InProgress,
            started_at: Some(now),
            ended_at: None,
        }),
    )
    .await?;
    txn.commit().await?;

    set_machine_host_reprovision_state(
        &pool,
        &active_host.host_snapshot.id,
        waiting_for_rack_firmware_upgrade_state(),
    )
    .await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };
    let mut outcome = handler
        .handle_object_state(&rack_id, &mut rack, &maintenance_state, &mut ctx)
        .await?;
    let StateHandlerOutcome::Transition {
        next_state: RackState::Error { cause, .. },
        ..
    } = &outcome
    else {
        panic!("termination should transition rack maintenance to Error");
    };
    assert!(cause.contains("terminated by operator"));
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(rack.config.maintenance_requested.is_none());
    assert!(!rack.config.maintenance_termination_requested);
    assert_eq!(
        rack.firmware_upgrade_job.unwrap().status,
        Some(FirmwareProgressState::Failed)
    );
    assert_eq!(
        rack.nvos_update_job.unwrap().status.as_deref(),
        Some("completed")
    );

    let ready_machine = db::machine::find_one(
        &pool,
        &ready_host.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .unwrap();
    assert!(ready_machine.host_reprovision_requested.is_none());
    assert!(ready_machine.rack_fw_details.is_none());
    let active_machine = db::machine::find_one(
        &pool,
        &active_host.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .unwrap();
    assert!(active_machine.host_reprovision_requested.is_some());
    assert!(active_machine.rack_fw_details.is_none());

    let switch = db_switch::find_by_id(&pool, &switch_id).await?.unwrap();
    assert!(switch.switch_reprovisioning_requested.is_none());
    assert!(switch.firmware_upgrade_status.is_none());
    assert!(switch.nvos_update_status.is_none());
    let power_shelf = db::power_shelf::find_by_id(&pool, &power_shelf_id)
        .await?
        .unwrap();
    assert!(power_shelf.power_shelf_reprovisioning_requested.is_none());
    assert!(power_shelf.firmware_upgrade_status.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_rack_maintenance_termination_fails_current_nvos_job(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;
    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;
    let now = chrono::Utc::now();
    let initiator = format!("rack-{rack_id}");
    let maintenance_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::NVOSUpdate {
            nvos_update: NvosUpdateState::WaitForComplete,
        },
    };
    let mut txn = pool.txn_begin().await?;
    set_switch_state(
        txn.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Ready,
    )
    .await;
    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        maintenance_state.clone(),
    )
    .await?;
    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope {
                switch_ids: vec![switch_id],
                activities: vec![MaintenanceActivity::NvosUpdate {
                    config_json: r#"{"Id":"nvos"}"#.to_string(),
                }],
                ..Default::default()
            }),
            maintenance_termination_requested: true,
            ..Default::default()
        },
    )
    .await?;
    db_rack::update_nvos_update_job(
        txn.as_mut(),
        &rack_id,
        Some(&model::rack::NvosUpdateJob {
            status: Some("in_progress".to_string()),
            started_at: Some(now),
            ..Default::default()
        }),
    )
    .await?;
    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        &initiator,
        vec![MaintenanceActivity::NvosUpdate {
            config_json: r#"{"Id":"nvos"}"#.to_string(),
        }],
    )
    .await?;
    db_switch::update_nvos_update_status(
        txn.as_mut(),
        switch_id,
        Some(&SwitchNvosUpdateStatus {
            task_id: "nvos-job".to_string(),
            firmware_id: "nvos".to_string(),
            image_filename: "nvos.img".to_string(),
            status: SwitchNvosUpdateState::InProgress,
            started_at: Some(now),
            ended_at: None,
        }),
    )
    .await?;
    txn.commit().await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };
    let mut outcome = handler
        .handle_object_state(&rack_id, &mut rack, &maintenance_state, &mut ctx)
        .await?;
    assert!(matches!(
        outcome,
        StateHandlerOutcome::Transition {
            next_state: RackState::Error { .. },
            ..
        }
    ));
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        rack.nvos_update_job.unwrap().status.as_deref(),
        Some("failed")
    );
    let switch = db_switch::find_by_id(&pool, &switch_id).await?.unwrap();
    assert!(switch.switch_reprovisioning_requested.is_none());
    assert!(switch.nvos_update_status.is_none());

    Ok(())
}

async fn queue_ingestion_firmware_batch(env: &TestEnv, batch: &str, node_id: &str) {
    env.rms_sim
        .queue_apply_firmware_object_response(rms::ApplyFirmwareObjectResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: batch.to_string(),
                ..Default::default()
            }),
            object_id: "ingestion".to_string(),
            jobs: vec![rms::NodeFirmwareJobInfo {
                node_id: node_id.to_string(),
                job_id: format!("{batch}-child"),
            }],
        })
        .await;
}

/// A late compute host stays pending until ready, is submitted once, and keeps
/// its child job and timestamps across controller reloads and retries.
// This multi-host controller fixture needs the same local stack allowance as
// the firmware completion and maintenance termination fixtures below.
#[test]
fn test_ingestion_reconciles_late_compute_firmware() {
    let mut args = ::sqlx::testing::TestArgs::new(concat!(
        module_path!(),
        "::test_ingestion_reconciles_late_compute_firmware"
    ));
    args.fixtures(Box::leak(Box::new(vec![])));
    let test_fn: fn(sqlx::PgPool) -> _ = test_ingestion_reconciles_late_compute_firmware_body;
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            sqlx_testing::TestFn::run_test(test_fn, args)
                .expect("late compute firmware reconciliation test failed")
        })
        .expect("failed to spawn late compute firmware test thread")
        .join()
        .expect("late compute firmware test thread panicked");
}

async fn test_ingestion_reconciles_late_compute_firmware_body(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_rack_profiles();
    config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .rack_capabilities
        .compute
        .count = 3;
    config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .firmware_object = Some(RackFirmwareObjectConfig {
        url: url::Url::parse("https://firmware.example.invalid/ingestion.json")?,
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(10),
    });
    let fetcher = Arc::new(StaticFirmwareObjectFetcher {
        response: Mutex::new(Ok(r#"{"Id":"ingestion"}"#.to_string())),
        requested_urls: Mutex::new(Vec::new()),
        requested_timeouts: Mutex::new(Vec::new()),
    });
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            firmware_object_fetcher: Some(fetcher),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, original) = create_single_compute_rack(&env, &pool).await?;
    let start = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::Start,
        },
    };
    let waiting = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    };
    let mut conn = pool.acquire().await?;
    db_rack::update(
        conn.as_mut(),
        &rack_id,
        &RackConfig {
            ingestion_in_progress: true,
            ..Default::default()
        },
    )
    .await?;
    crate::fixtures::rack::set_rack_controller_state(conn.as_mut(), &rack_id, start).await?;
    drop(conn);
    set_machine_host_reprovision_state(
        &pool,
        &original.host_snapshot.id,
        model::machine::HostReprovisionState::CheckingFirmware,
    )
    .await?;
    queue_ingestion_firmware_batch(&env, "original", &original.host_snapshot.id.to_string()).await;
    env.run_rack_controller_iteration().await;
    let empty = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(empty.controller_state.value, waiting);
    assert!(empty.firmware_upgrade_job.unwrap().machines.is_empty());
    assert!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .is_empty()
    );
    db::machine::update_state(
        pool.acquire().await?.as_mut(),
        &original.host_snapshot.id,
        &model::machine::ManagedHostState::Ready,
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, waiting);
    let mut original_job = rack.firmware_upgrade_job.unwrap();
    // Persist the predecessor's MAC-only device representation as well.
    original_job.machines[0].node_id.clear();
    db_rack::update_firmware_upgrade_job(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&original_job),
    )
    .await?;

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "original-child".to_string(),
            execution_state: rms::JobExecutionState::Running as i32,
            ..Default::default()
        })
        .await;
    set_machine_host_reprovision_state(
        &pool,
        &original.host_snapshot.id,
        completed_rack_firmware_upgrade_state(),
    )
    .await?;

    let late = new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    )
    .await?;
    set_machine_host_reprovision_state(
        &pool,
        &late.host_snapshot.id,
        model::machine::HostReprovisionState::CheckingFirmware,
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, waiting);
    assert!(matches!(rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
        if reason.contains(&late.host_snapshot.id.to_string()) && reason.contains("pending=1")
    ));
    assert_eq!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .len(),
        1
    );

    // An unrelated failure before admission must remain retryable rather than
    // being attributed to the rack firmware job.
    db::machine::update_state(
        pool.acquire().await?.as_mut(),
        &late.host_snapshot.id,
        &model::machine::ManagedHostState::Failed {
            details: model::machine::FailureDetails {
                cause: model::machine::FailureCause::UnhandledState {
                    err: "late host discovery failure".into(),
                },
                failed_at: chrono::Utc::now(),
                source: model::machine::FailureSource::StateMachine,
            },
            machine_id: late.host_snapshot.id.into(),
            retry_count: 0,
        },
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, waiting);
    assert!(matches!(rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
        if reason.contains("failed=0") && reason.contains(&late.host_snapshot.id.to_string())
    ));
    assert_eq!(rack.firmware_upgrade_job.unwrap().machines.len(), 1);

    let mut conn = pool.acquire().await?;
    let machine = db::machine::find_one(
        conn.as_mut(),
        &late.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .unwrap();
    db::machine::advance(
        &machine,
        conn.as_mut(),
        &model::machine::ManagedHostState::Ready,
        None,
    )
    .await?;
    drop(conn);
    set_machine_power_states(
        &pool,
        &late.host_snapshot.id,
        model::power_manager::PowerState::Off,
        model::power_manager::PowerState::On,
    )
    .await?;
    let eligible_late = Box::pin(new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    ))
    .await?;
    queue_ingestion_firmware_batch(
        &env,
        "eligible-late",
        &eligible_late.host_snapshot.id.to_string(),
    )
    .await;
    let original_before =
        db::machine::find_one(&pool, &original.host_snapshot.id, Default::default())
            .await?
            .unwrap();
    assert_eq!(
        original_before.rack_fw_details.unwrap().status,
        RackFirmwareUpgradeState::InProgress
    );

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "original-child".to_string(),
            execution_state: rms::JobExecutionState::Completed as i32,
            ..Default::default()
        })
        .await;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, waiting);
    assert!(matches!(rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
        if reason.contains("completed=1") && reason.contains("pending=2")
            && reason.contains(&late.host_snapshot.id.to_string())
    ));
    let requests = env.rms_sim.submitted_apply_firmware_object_requests().await;
    assert_eq!(requests.len(), 2);
    let nodes = &requests[1].nodes.as_ref().unwrap().nodes;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, eligible_late.host_snapshot.id.to_string());
    let job = rack.firmware_upgrade_job.unwrap();
    assert_eq!(job.status, Some(FirmwareProgressState::InProgress));
    assert!(job.completed_at.is_none());
    assert_eq!(job.machines.len(), 2);
    assert_eq!(job.machines[0].status, FirmwareProgressState::Completed);
    assert_eq!(
        job.machines[1].node_id,
        eligible_late.host_snapshot.id.to_string()
    );
    let excluded = db::machine::find_one(&pool, &late.host_snapshot.id, Default::default())
        .await?
        .unwrap();
    assert!(excluded.host_reprovision_requested.is_none());
    assert!(excluded.machine_maintenance_requested.is_none());
    assert!(excluded.rack_fw_details.is_none());
    let power_options =
        db::power_options::get_by_ids(&[late.host_snapshot.id], pool.acquire().await?.as_mut())
            .await?
            .pop()
            .unwrap();
    assert_eq!(
        power_options.desired_power_state,
        model::power_manager::PowerState::Off
    );
    // Admitting the eligible peer must retain newly polled completion.
    let original_after =
        db::machine::find_one(&pool, &original.host_snapshot.id, Default::default())
            .await?
            .unwrap();
    let original_status = original_after.rack_fw_details.unwrap();
    assert_eq!(original_status.status, RackFirmwareUpgradeState::Completed);
    assert!(
        original_status.is_current_for(
            original_after
                .host_reprovision_requested
                .unwrap()
                .requested_at
        )
    );
    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "eligible-late-child".to_string(),
            execution_state: rms::JobExecutionState::Completed as i32,
            ..Default::default()
        })
        .await;
    set_machine_host_reprovision_state(
        &pool,
        &eligible_late.host_snapshot.id,
        completed_rack_firmware_upgrade_state(),
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, waiting);
    assert!(matches!(rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
        if reason.contains("completed=2") && reason.contains("pending=1")
            && reason.contains(&late.host_snapshot.id.to_string())
    ));
    let job = rack.firmware_upgrade_job.unwrap();
    assert_eq!(job.status, Some(FirmwareProgressState::InProgress));
    assert!(job.completed_at.is_none());
    assert_eq!(job.machines.len(), 2);
    assert_eq!(job.machines[0].job_id.as_deref(), Some("original-child"));
    assert_eq!(
        job.machines[1].job_id.as_deref(),
        Some("eligible-late-child")
    );
    assert!(
        job.machines
            .iter()
            .all(|device| device.status == FirmwareProgressState::Completed)
    );
    assert_eq!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .len(),
        2
    );
    set_machine_power_states(
        &pool,
        &late.host_snapshot.id,
        model::power_manager::PowerState::On,
        model::power_manager::PowerState::On,
    )
    .await?;

    env.rms_sim
        .queue_apply_firmware_object_response(rms::ApplyFirmwareObjectResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Failure as i32,
                message: "temporary dispatch failure".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, waiting);
    assert!(matches!(rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Error { ref err, .. })
        if err.contains("temporary dispatch failure")
    ));
    let job = rack.firmware_upgrade_job.unwrap();
    // A failed admission must not leave the aggregate completed while the host waits.
    assert_eq!(job.status, Some(FirmwareProgressState::InProgress));
    assert!(job.completed_at.is_none());
    assert_eq!(job.machines.len(), 2);
    assert!(
        job.machines
            .iter()
            .all(|device| device.status == FirmwareProgressState::Completed)
    );
    let machine = db::machine::find_one(
        &pool,
        &late.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .unwrap();
    assert!(machine.host_reprovision_requested.is_none());

    queue_ingestion_firmware_batch(&env, "late", &late.host_snapshot.id.to_string()).await;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, waiting);
    let job = rack.firmware_upgrade_job.unwrap();
    assert_eq!(job.job_id.as_deref(), Some("original"));
    assert_eq!(job.batch_job_ids, vec!["original", "eligible-late", "late"]);
    assert_eq!(job.machines.len(), 3);
    assert_eq!(job.machines[0].job_id.as_deref(), Some("original-child"));
    assert_eq!(
        job.machines[1].job_id.as_deref(),
        Some("eligible-late-child")
    );
    assert_eq!(job.machines[2].job_id.as_deref(), Some("late-child"));
    assert!(job.completed_at.is_none());
    let requests = env.rms_sim.submitted_apply_firmware_object_requests().await;
    assert_eq!(requests.len(), 4); // original, eligible peer, rejected late dispatch, accepted retry
    let nodes = &requests[3].nodes.as_ref().unwrap().nodes;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, late.host_snapshot.id.to_string());
    let machine = db::machine::find_one(
        &pool,
        &late.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .unwrap();
    let requested_at = machine.host_reprovision_requested.unwrap().requested_at;
    let status = machine.rack_fw_details.unwrap();
    assert!(status.is_current_for(requested_at));
    let admitted_at = status.started_at;

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "late-child".to_string(),
            execution_state: rms::JobExecutionState::Running as i32,
            ..Default::default()
        })
        .await;
    // Each iteration reloads the durable rack job and constructs fresh handlers.
    env.run_rack_controller_iteration().await;
    assert_eq!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .len(),
        4
    );
    let machine = db::machine::find_one(
        &pool,
        &late.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .unwrap();
    let status = machine.rack_fw_details.unwrap();
    assert_eq!(status.task_id, "late-child");
    assert_eq!(status.status, RackFirmwareUpgradeState::InProgress);
    assert_eq!(status.started_at, admitted_at);
    assert!(status.is_current_for(requested_at));

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "late-child".to_string(),
            execution_state: rms::JobExecutionState::Completed as i32,
            ..Default::default()
        })
        .await;
    set_machine_host_reprovision_state(
        &pool,
        &late.host_snapshot.id,
        completed_rack_firmware_upgrade_state(),
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::Start,
            },
        }
    );
    assert!(
        !rack
            .firmware_upgrade_job
            .as_ref()
            .unwrap()
            .return_to_completed
    );
    assert!(
        rack.firmware_upgrade_job
            .unwrap()
            .machines
            .iter()
            .all(|device| device.status == FirmwareProgressState::Completed)
    );
    Ok(())
}

/// Admission is checked once more before automatic maintenance clears its
/// ingestion flag, including recovery after a newly accepted batch was persisted.
#[sqlx_test]
async fn test_ingestion_reopens_firmware_for_compute_arriving_during_later_maintenance(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    Box::pin(ingestion_reopens_firmware_workflow(pool)).await
}

async fn ingestion_reopens_firmware_workflow(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_rack_profiles();
    let capabilities = &mut config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .rack_capabilities;
    capabilities.compute.count = 3;
    capabilities.switch.count = 1;
    capabilities.power_shelf.count = 2;
    config
        .rack_profiles
        .rack_profiles
        .get_mut("Single")
        .unwrap()
        .firmware_object = Some(RackFirmwareObjectConfig {
        url: url::Url::parse("https://firmware.example.invalid/ingestion.json")?,
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(10),
    });
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            firmware_object_fetcher: Some(Arc::new(StaticFirmwareObjectFetcher {
                response: Mutex::new(Ok(r#"{"Id":"ingestion"}"#.to_string())),
                requested_urls: Mutex::new(Vec::new()),
                requested_timeouts: Mutex::new(Vec::new()),
            })),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, late) = create_single_compute_rack(&env, &pool).await?;
    set_machine_power_states(
        &pool,
        &late.host_snapshot.id,
        model::power_manager::PowerState::Off,
        model::power_manager::PowerState::On,
    )
    .await?;
    let completed = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::Completed,
    };
    let mut txn = pool.txn_begin().await?;
    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            ingestion_in_progress: true,
            ..Default::default()
        },
    )
    .await?;
    db_rack::update_firmware_upgrade_job(
        txn.as_mut(),
        &rack_id,
        Some(&FirmwareUpgradeJob {
            status: Some(FirmwareProgressState::Completed),
            completed_at: Some(chrono::Utc::now()),
            ..Default::default()
        }),
    )
    .await?;
    crate::fixtures::rack::set_rack_controller_state(txn.as_mut(), &rack_id, completed.clone())
        .await?;
    txn.commit().await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
            }
        }
    ));
    assert!(rack.config.ingestion_in_progress);
    let job = rack.firmware_upgrade_job.unwrap();
    assert!(job.return_to_completed);
    assert_eq!(job.status, Some(FirmwareProgressState::InProgress));
    assert!(job.completed_at.is_none());
    assert!(job.machines.is_empty());
    assert!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .is_empty()
    );
    let excluded = db::machine::find_one(&pool, &late.host_snapshot.id, Default::default())
        .await?
        .unwrap();
    assert!(excluded.host_reprovision_requested.is_none());
    assert!(excluded.machine_maintenance_requested.is_none());
    assert!(excluded.rack_fw_details.is_none());
    let power_options =
        db::power_options::get_by_ids(&[late.host_snapshot.id], pool.acquire().await?.as_mut())
            .await?
            .pop()
            .unwrap();
    assert_eq!(
        power_options.desired_power_state,
        model::power_manager::PowerState::Off
    );

    set_machine_power_states(
        &pool,
        &late.host_snapshot.id,
        model::power_manager::PowerState::On,
        model::power_manager::PowerState::On,
    )
    .await?;
    queue_ingestion_firmware_batch(&env, "late", &late.host_snapshot.id.to_string()).await;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    let job = rack.firmware_upgrade_job.unwrap();
    assert!(job.return_to_completed);
    assert_eq!(job.machines.len(), 1);
    assert_eq!(job.machines[0].job_id.as_deref(), Some("late-child"));

    // Recover from an interruption between committing the new batch and the
    // controller's state transition out of Completed.
    crate::fixtures::rack::set_rack_controller_state(
        pool.acquire().await?.as_mut(),
        &rack_id,
        completed.clone(),
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::FirmwareUpgrade { .. }
        }
    ));
    assert!(rack.config.ingestion_in_progress);
    assert_eq!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .len(),
        1
    );
    assert!(
        rack.firmware_upgrade_job
            .as_ref()
            .unwrap()
            .return_to_completed
    );

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "late-child".to_string(),
            execution_state: rms::JobExecutionState::Running as i32,
            ..Default::default()
        })
        .await;

    // A host already serving a tenant never joins the supplemental job and
    // must not hold either firmware completion or final admission open.
    let assigned = Box::pin(new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    ))
    .await?;
    db::machine::update_state(
        pool.acquire().await?.as_mut(),
        &assigned.host_snapshot.id,
        &model::machine::ManagedHostState::Assigned {
            instance_state: model::machine::InstanceState::Ready,
        },
    )
    .await?;

    // Another arrival during supplemental firmware joins the same continuation.
    let later = Box::pin(new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    ))
    .await?;
    queue_ingestion_firmware_batch(&env, "later", &later.host_snapshot.id.to_string()).await;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    let job = rack.firmware_upgrade_job.unwrap();
    assert!(job.return_to_completed);
    assert_eq!(job.machines.len(), 2);
    assert_eq!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .len(),
        2
    );

    let late_switch = attach_switch_with_nvos_credentials(&env, &rack_id).await?;
    set_switch_state(
        pool.acquire().await?.as_mut(),
        &late_switch,
        model::switch::SwitchControllerState::Error {
            cause: "late switch provisioning failed".into(),
            resume_bring_up: false,
        },
    )
    .await;
    let late_shelf = create_test_power_shelf(pool.acquire().await?.as_mut(), &rack_id, 0xe1).await;
    set_power_shelf_state(
        pool.acquire().await?.as_mut(),
        &late_shelf,
        model::power_shelf::PowerShelfControllerState::Error {
            cause: "late shelf provisioning failed".into(),
        },
    )
    .await;
    let foreign_shelf =
        create_test_power_shelf(pool.acquire().await?.as_mut(), &rack_id, 0xe2).await;
    set_power_shelf_state(
        pool.acquire().await?.as_mut(),
        &foreign_shelf,
        model::power_shelf::PowerShelfControllerState::Ready,
    )
    .await;
    db::power_shelf::set_power_shelf_reprovisioning_requested(
        pool.acquire().await?.as_mut(),
        foreign_shelf,
        "another-operation",
        vec![],
    )
    .await?;
    for (host_id, child) in [
        (late.host_snapshot.id, "late-child"),
        (later.host_snapshot.id, "later-child"),
    ] {
        env.rms_sim
            .set_firmware_job_status(rms::JobStatus {
                job_id: child.to_string(),
                execution_state: rms::JobExecutionState::Completed as i32,
                ..Default::default()
            })
            .await;
        set_machine_host_reprovision_state(
            &pool,
            &host_id,
            completed_rack_firmware_upgrade_state(),
        )
        .await?;
    }
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, completed);
    assert!(rack.config.ingestion_in_progress);
    assert!(
        rack.firmware_upgrade_job
            .as_ref()
            .unwrap()
            .return_to_completed
    );
    assert_eq!(
        rack.firmware_upgrade_job.unwrap().status,
        Some(FirmwareProgressState::Completed)
    );
    assert!(rack.nvos_update_job.is_none());
    let shelves = db::power_shelf::find_by(
        &pool,
        ObjectColumnFilter::List(db::power_shelf::IdColumn, &[late_shelf, foreign_shelf]),
    )
    .await?;
    assert!(
        shelves
            .iter()
            .all(|shelf| shelf.firmware_upgrade_status.is_none())
    );

    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        rack.controller_state.value,
        RackState::Validating {
            validating_state: RackValidationState::Pending,
        }
    );
    assert!(!rack.config.ingestion_in_progress);
    assert!(rack.nvos_update_job.is_none());
    let assigned = db::machine::find_one(&pool, &assigned.host_snapshot.id, Default::default())
        .await?
        .unwrap();
    assert!(matches!(
        assigned.state.value,
        model::machine::ManagedHostState::Assigned { .. }
    ));
    assert!(assigned.host_reprovision_requested.is_none());
    assert!(assigned.rack_fw_details.is_none());
    for host_id in [late.host_snapshot.id, later.host_snapshot.id] {
        let machine = db::machine::find_one(&pool, &host_id, Default::default())
            .await?
            .unwrap();
        assert!(machine.machine_maintenance_requested.is_none());
    }
    assert!(
        env.rms_sim
            .submitted_configure_switch_certificate_requests()
            .await
            .is_empty()
    );
    assert!(
        env.rms_sim
            .submitted_configure_scale_up_fabric_manager_v2_requests()
            .await
            .is_empty()
    );
    assert_eq!(
        env.rms_sim
            .submitted_apply_firmware_object_requests()
            .await
            .len(),
        2
    );
    Ok(())
}

/// test_firmware_upgrade_wait_for_complete_waits_while_jobs_running verifies
/// that WaitForComplete remains in a wait state while machines are still in
/// WaitingForRackFirmwareUpgrade and writes in-progress rack firmware status
/// back to the machine from RMS.
#[sqlx_test]
async fn test_firmware_upgrade_wait_for_complete_waits_while_jobs_running(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host) = create_single_compute_rack(&env, &pool).await?;
    set_machine_host_reprovision_state(
        &pool,
        &host.host_snapshot.id,
        waiting_for_rack_firmware_upgrade_state(),
    )
    .await?;

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "child-job-1".to_string(),
            execution_state: rms::JobExecutionState::Running as i32,
            state_description: "running".to_string(),
            node_id: Some(host.host_snapshot.id.to_string()),
            ..Default::default()
        })
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    rack.firmware_upgrade_job = Some(FirmwareUpgradeJob {
        job_id: Some("batch-job-1".to_string()),
        status: Some(FirmwareProgressState::InProgress),
        started_at: Some(chrono::Utc::now()),
        batch_job_ids: vec!["batch-job-1".to_string()],
        machines: vec![FirmwareUpgradeDeviceStatus {
            node_id: host.host_snapshot.id.to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            status: FirmwareProgressState::InProgress,
            job_id: Some("child-job-1".to_string()),
            parent_job_id: Some("batch-job-1".to_string()),
            error_message: None,
        }],
        ..Default::default()
    });

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    };
    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    let StateHandlerOutcome::Wait { reason, .. } = outcome else {
        panic!("Expected Wait while machine controller is still WaitingForRackFirmwareUpgrade");
    };
    assert!(reason.contains(&host.host_snapshot.id.to_string()));
    assert!(reason.contains("pending=1"));

    let machine = db::machine::find_one(
        &pool,
        &host.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine should exist");
    let rack_fw_details = machine
        .rack_fw_details
        .expect("machine should have rack firmware status");
    assert_eq!(rack_fw_details.status, RackFirmwareUpgradeState::InProgress);
    assert!(rack_fw_details.ended_at.is_none());

    Ok(())
}

/// test_firmware_upgrade_wait_for_complete_transitions_to_error_on_job_failure
/// verifies that a machine left WaitingForRackFirmwareUpgrade in
/// FailedFirmwareUpgrade moves the rack into Error.
#[sqlx_test]
async fn test_firmware_upgrade_wait_for_complete_transitions_to_error_on_job_failure(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host) = create_single_compute_rack(&env, &pool).await?;
    set_machine_host_reprovision_state(
        &pool,
        &host.host_snapshot.id,
        failed_rack_firmware_upgrade_state(),
    )
    .await?;

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "child-job-1".to_string(),
            execution_state: rms::JobExecutionState::Failed as i32,
            state_description: "failed".to_string(),
            node_id: Some(host.host_snapshot.id.to_string()),
            error_message: "upgrade failed".to_string(),
            ..Default::default()
        })
        .await;

    let scope = MaintenanceScope {
        machine_ids: vec![host.host_snapshot.id],
        activities: vec![MaintenanceActivity::FirmwareUpgrade {
            firmware_version: Some(r#"{"Id":"fw-json"}"#.to_string()),
            components: vec!["BMC".to_string()],
            force_update: false,
        }],
        ..Default::default()
    };
    let job = FirmwareUpgradeJob {
        job_id: Some("batch-job-1".to_string()),
        status: Some(FirmwareProgressState::InProgress),
        started_at: Some(chrono::Utc::now()),
        batch_job_ids: vec!["batch-job-1".to_string()],
        machines: vec![FirmwareUpgradeDeviceStatus {
            node_id: host.host_snapshot.id.to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            status: FirmwareProgressState::InProgress,
            job_id: Some("child-job-1".to_string()),
            parent_job_id: Some("batch-job-1".to_string()),
            error_message: None,
        }],
        ..Default::default()
    };
    let mut txn = pool.txn_begin().await?;
    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(scope),
            ..Default::default()
        },
    )
    .await?;
    db_rack::update_firmware_upgrade_job(txn.as_mut(), &rack_id, Some(&job)).await?;
    txn.commit().await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    };
    let (outcome, logs) = capture_logs_async(
        handler_instance.handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx),
    )
    .await;
    let mut outcome = outcome?;
    match &outcome {
        StateHandlerOutcome::Transition {
            next_state:
                RackState::Error {
                    cause,
                    recovery_policy,
                    ..
                },
            ..
        } => {
            assert_logged_error_transition(&logs, cause);
            assert_eq!(
                cause,
                &format!(
                    "firmware upgrade failed: 1/1 devices failed; failed devices: [{}]",
                    host.host_snapshot.id
                )
            );
            assert_eq!(
                *recovery_policy,
                model::rack::RackErrorRecoveryPolicy::MaintenanceRequestRequired
            );
        }
        StateHandlerOutcome::Transition { next_state, .. } => {
            panic!("Expected rack to transition to Error, got {next_state:?}")
        }
        other => panic!(
            "Expected Transition to Error, got {:?}",
            std::mem::discriminant(other)
        ),
    }

    let rack_before_transition = get_db_rack(&env.pool, &rack_id).await;
    assert!(
        rack_before_transition
            .config
            .maintenance_requested
            .is_some()
    );
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(rack.config.maintenance_requested.is_none());
    assert_eq!(
        rack.firmware_upgrade_job.unwrap().status,
        Some(FirmwareProgressState::Failed)
    );

    let machine = db::machine::find_one(
        &pool,
        &host.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine should exist");
    let rack_fw_details = machine
        .rack_fw_details
        .expect("machine should have rack firmware status");
    assert!(matches!(
        rack_fw_details.status,
        RackFirmwareUpgradeState::Failed { .. }
    ));
    assert!(rack_fw_details.ended_at.is_some());

    Ok(())
}

/// test_firmware_upgrade_wait_for_complete_waits_for_all_nodes_to_be_terminal_before_error
/// verifies that the rack keeps waiting while any tracked machine is still in
/// WaitingForRackFirmwareUpgrade, then errors only after every machine has left
/// that wait state and at least one failed.
///
/// Expanded by hand instead of using `#[sqlx_test]` so the body runs on
/// a thread with a larger stack. This large future does not fit the default
/// test-thread stack. Same shape as the measurement test
/// in carbide-api-core's `tests::instance`.
#[test]
fn test_firmware_upgrade_wait_for_complete_waits_for_all_nodes_to_be_terminal_before_error() {
    let mut args = ::sqlx::testing::TestArgs::new(concat!(
        module_path!(),
        "::test_firmware_upgrade_wait_for_complete_waits_for_all_nodes_to_be_terminal_before_error"
    ));
    args.fixtures(Box::leak(Box::new(vec![])));

    let test_fn: fn(sqlx::PgPool) -> _ =
        test_firmware_upgrade_wait_for_complete_waits_for_all_nodes_to_be_terminal_before_error_body;

    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            sqlx_testing::TestFn::run_test(test_fn, args)
                .expect("firmware upgrade wait-for-complete test failed")
        })
        .expect("failed to spawn the firmware upgrade test thread")
        .join()
        .expect("firmware upgrade test thread panicked");
}

async fn test_firmware_upgrade_wait_for_complete_waits_for_all_nodes_to_be_terminal_before_error_body(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host_a, host_b) = create_two_compute_rack(&env, &pool).await?;
    set_machine_host_reprovision_state(
        &pool,
        &host_a.host_snapshot.id,
        waiting_for_rack_firmware_upgrade_state(),
    )
    .await?;
    set_machine_host_reprovision_state(
        &pool,
        &host_b.host_snapshot.id,
        waiting_for_rack_firmware_upgrade_state(),
    )
    .await?;

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "child-job-1".to_string(),
            execution_state: rms::JobExecutionState::Failed as i32,
            state_description: "failed".to_string(),
            node_id: Some(host_a.host_snapshot.id.to_string()),
            error_message: "upgrade failed".to_string(),
            ..Default::default()
        })
        .await;

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "child-job-2".to_string(),
            execution_state: rms::JobExecutionState::Running as i32,
            state_description: "running".to_string(),
            node_id: Some(host_b.host_snapshot.id.to_string()),
            ..Default::default()
        })
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    rack.firmware_upgrade_job = Some(FirmwareUpgradeJob {
        job_id: Some("batch-job-1".to_string()),
        status: Some(FirmwareProgressState::InProgress),
        started_at: Some(chrono::Utc::now()),
        batch_job_ids: vec!["batch-job-1".to_string()],
        machines: vec![
            FirmwareUpgradeDeviceStatus {
                node_id: host_a.host_snapshot.id.to_string(),
                mac: "00:11:22:33:44:55".to_string(),
                bmc_ip: "192.0.2.10".to_string(),
                status: FirmwareProgressState::InProgress,
                job_id: Some("child-job-1".to_string()),
                parent_job_id: Some("batch-job-1".to_string()),
                error_message: None,
            },
            FirmwareUpgradeDeviceStatus {
                node_id: host_b.host_snapshot.id.to_string(),
                mac: "00:11:22:33:44:66".to_string(),
                bmc_ip: "192.0.2.11".to_string(),
                status: FirmwareProgressState::InProgress,
                job_id: Some("child-job-2".to_string()),
                parent_job_id: Some("batch-job-1".to_string()),
                error_message: None,
            },
        ],
        ..Default::default()
    });

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    };
    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert!(
        matches!(outcome, StateHandlerOutcome::Wait { .. }),
        "Expected Wait while some tracked machines are still WaitingForRackFirmwareUpgrade"
    );

    let machine_a = db::machine::find_one(
        &pool,
        &host_a.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine A should exist");
    let machine_b = db::machine::find_one(
        &pool,
        &host_b.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine B should exist");
    assert!(matches!(
        machine_a
            .rack_fw_details
            .as_ref()
            .expect("machine A rack fw details")
            .status,
        RackFirmwareUpgradeState::Failed { .. }
    ));
    assert_eq!(
        machine_b
            .rack_fw_details
            .as_ref()
            .expect("machine B rack fw details")
            .status,
        RackFirmwareUpgradeState::InProgress
    );

    set_machine_host_reprovision_state(
        &pool,
        &host_a.host_snapshot.id,
        failed_rack_firmware_upgrade_state(),
    )
    .await?;
    set_machine_host_reprovision_state(
        &pool,
        &host_b.host_snapshot.id,
        waiting_for_rack_firmware_upgrade_state(),
    )
    .await?;

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: "child-job-2".to_string(),
            execution_state: rms::JobExecutionState::Completed as i32,
            state_description: "completed".to_string(),
            node_id: Some(host_b.host_snapshot.id.to_string()),
            ..Default::default()
        })
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert!(
        matches!(outcome, StateHandlerOutcome::Wait { .. }),
        "Expected Wait while machine B is still WaitingForRackFirmwareUpgrade"
    );

    set_machine_host_reprovision_state(
        &pool,
        &host_b.host_snapshot.id,
        completed_rack_firmware_upgrade_state(),
    )
    .await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    match outcome {
        StateHandlerOutcome::Transition {
            next_state: RackState::Error { cause, .. },
            ..
        } => {
            assert_eq!(
                cause,
                format!(
                    "firmware upgrade failed: 1/2 devices failed; failed devices: [{}]",
                    host_a.host_snapshot.id
                )
            );
        }
        other => panic!(
            "Expected Transition to Error, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    let machine_b = db::machine::find_one(
        &pool,
        &host_b.host_snapshot.id,
        model::machine::machine_search_config::MachineSearchConfig::default(),
    )
    .await?
    .expect("machine B should exist");
    assert_eq!(
        machine_b
            .rack_fw_details
            .as_ref()
            .expect("machine B rack fw details")
            .status,
        RackFirmwareUpgradeState::Completed
    );

    Ok(())
}

/// test_firmware_upgrade_wait_for_complete_retries_when_job_lookup_fails
/// verifies that a NOT_FOUND lookup failure from GetJobStatus does
/// not mark the device failed and instead keeps the rack waiting while the
/// machine remains in WaitingForRackFirmwareUpgrade.
#[sqlx_test]
async fn test_firmware_upgrade_wait_for_complete_retries_when_job_lookup_fails(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host) = create_single_compute_rack(&env, &pool).await?;
    set_machine_host_reprovision_state(
        &pool,
        &host.host_snapshot.id,
        waiting_for_rack_firmware_upgrade_state(),
    )
    .await?;

    env.rms_sim
        .queue_get_job_status_response(Err(
            tonic::Status::not_found("job not found: child-job-1").into()
        ))
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    rack.firmware_upgrade_job = Some(FirmwareUpgradeJob {
        job_id: Some("batch-job-1".to_string()),
        status: Some(FirmwareProgressState::InProgress),
        started_at: Some(chrono::Utc::now()),
        batch_job_ids: vec!["batch-job-1".to_string()],
        machines: vec![FirmwareUpgradeDeviceStatus {
            node_id: host.host_snapshot.id.to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            status: FirmwareProgressState::InProgress,
            job_id: Some("child-job-1".to_string()),
            parent_job_id: Some("batch-job-1".to_string()),
            error_message: None,
        }],
        ..Default::default()
    });

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    };
    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert!(
        matches!(outcome, StateHandlerOutcome::Wait { .. }),
        "Expected Wait while RMS job lookup is unavailable"
    );

    let persisted_rack = get_db_rack(&env.pool, &rack_id).await;
    let job = persisted_rack
        .firmware_upgrade_job
        .expect("rack firmware job should still be persisted");
    assert_eq!(job.status, Some(FirmwareProgressState::InProgress));
    assert_eq!(job.machines[0].status, FirmwareProgressState::InProgress);
    assert_eq!(
        job.machines[0].error_message.as_deref(),
        Some("job not found: child-job-1")
    );

    Ok(())
}

/// test_firmware_upgrade_wait_for_complete_retries_on_transient_poll_error
/// verifies that transport-level polling failures do not immediately fail the
/// rack upgrade while machines remain in WaitingForRackFirmwareUpgrade.
#[sqlx_test]
async fn test_firmware_upgrade_wait_for_complete_retries_on_transient_poll_error(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, host) = create_single_compute_rack(&env, &pool).await?;
    set_machine_host_reprovision_state(
        &pool,
        &host.host_snapshot.id,
        waiting_for_rack_firmware_upgrade_state(),
    )
    .await?;
    env.rms_sim
        .set_firmware_job_error("child-job-1", "mock transport failure")
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    rack.firmware_upgrade_job = Some(FirmwareUpgradeJob {
        job_id: Some("batch-job-1".to_string()),
        status: Some(FirmwareProgressState::InProgress),
        started_at: Some(chrono::Utc::now()),
        batch_job_ids: vec!["batch-job-1".to_string()],
        machines: vec![FirmwareUpgradeDeviceStatus {
            node_id: host.host_snapshot.id.to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            status: FirmwareProgressState::InProgress,
            job_id: Some("child-job-1".to_string()),
            parent_job_id: Some("batch-job-1".to_string()),
            error_message: None,
        }],
        ..Default::default()
    });

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let fw_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
        },
    };
    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &fw_state, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert!(
        matches!(outcome, StateHandlerOutcome::Wait { .. }),
        "Expected Wait while RMS polling has a transport error"
    );

    let persisted_rack = get_db_rack(&env.pool, &rack_id).await;
    let job = persisted_rack
        .firmware_upgrade_job
        .expect("rack firmware job should still be persisted");
    assert_eq!(job.status, Some(FirmwareProgressState::InProgress));
    assert_eq!(job.machines[0].status, FirmwareProgressState::InProgress);
    assert!(
        job.machines[0]
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("mock transport failure"))
    );

    Ok(())
}

#[sqlx_test]
async fn test_firmware_completion_enters_profile_driven_nvos_for_default_scope(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_rack_profiles();

    let profile = config
        .rack_profiles
        .rack_profiles
        .get_mut("NVL72")
        .expect("NVL72 profile");

    profile.firmware_object = Some(RackFirmwareObjectConfig {
        url: url::Url::parse("https://firmware.example.invalid/sot/nvl72.json")?,
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(30),
    });

    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await;

    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;
    let started_at = chrono::Utc::now();
    let job_id = "switch-firmware-job";

    let firmware_job = FirmwareUpgradeJob {
        job_id: Some("rack-firmware-job".to_string()),
        status: Some(FirmwareProgressState::InProgress),
        started_at: Some(started_at),
        batch_job_ids: vec!["rack-firmware-job".to_string()],
        switches: vec![FirmwareUpgradeDeviceStatus {
            node_id: switch_id.to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            status: FirmwareProgressState::InProgress,
            job_id: Some(job_id.to_string()),
            parent_job_id: Some("rack-firmware-job".to_string()),
            error_message: None,
        }],
        ..Default::default()
    };

    let mut txn = pool.txn_begin().await?;

    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope::default()),
            ..Default::default()
        },
    )
    .await?;

    db_rack::update_firmware_upgrade_job(txn.as_mut(), &rack_id, Some(&firmware_job)).await?;

    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
            },
        },
    )
    .await?;

    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        &format!("rack-{rack_id}"),
        Vec::new(),
    )
    .await?;

    set_switch_state(
        txn.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        },
    )
    .await;

    txn.commit().await?;

    env.rms_sim
        .set_firmware_job_status(rms::JobStatus {
            job_id: job_id.to_string(),
            execution_state: rms::JobExecutionState::Completed as i32,
            state_description: "completed".to_string(),
            node_id: Some(switch_id.to_string()),
            ..Default::default()
        })
        .await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::Start,
            },
        }
    ));

    assert_eq!(
        rack.firmware_upgrade_job
            .expect("completed firmware job should remain persisted")
            .status,
        Some(FirmwareProgressState::Completed)
    );

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert!(matches!(
        switch.controller_state.value,
        model::switch::SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        }
    ));

    Ok(())
}

#[sqlx_test]
async fn test_profile_driven_nvos_start_retries_fetch_and_uses_noauth(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const FIRMWARE_OBJECT_URL: &str = "https://firmware.example.invalid/sot/nvl72.json";
    const CONFIG_JSON: &str = r#"{"Id":"nvl72-complete"}"#;

    let firmware_object_fetcher = Arc::new(StaticFirmwareObjectFetcher {
        response: Mutex::new(Err("temporary NVOS SOT fetch failure".to_string())),
        requested_urls: Mutex::new(Vec::new()),
        requested_timeouts: Mutex::new(Vec::new()),
    });

    let mut config = config_with_rack_profiles();

    let profile = config
        .rack_profiles
        .rack_profiles
        .get_mut("NVL72")
        .expect("NVL72 profile");

    profile.firmware_object = Some(RackFirmwareObjectConfig {
        url: url::Url::parse(FIRMWARE_OBJECT_URL)?,
        access_token_credential: None,
        fetch_timeout: std::time::Duration::from_secs(19),
    });

    profile.rack_hardware_type = Some(RackHardwareType::from("gb200"));
    profile.rack_hardware_class = Some(RackHardwareClass::Prod);

    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config)),
            firmware_object_fetcher: Some(firmware_object_fetcher.clone()),
            ..Default::default()
        },
    )
    .await;

    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;

    let mut txn = pool.txn_begin().await?;

    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope::default()),
            ..Default::default()
        },
    )
    .await?;

    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::Start,
            },
        },
    )
    .await?;

    txn.commit().await?;

    let stale_token = Credentials::UsernamePassword {
        username: "access_token".to_string(),
        password: "stale-explicit-token".to_string(),
    };

    env.test_credential_manager
        .set_credentials(
            &CredentialKey::RackMaintenanceAccessToken {
                rack_id: rack_id.clone(),
            },
            &stale_token,
        )
        .await
        .expect("stale maintenance credential should be stored");

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::Start,
            },
        }
    ));

    assert!(
        env.rms_sim
            .submitted_apply_switch_system_image_requests()
            .await
            .is_empty()
    );

    *firmware_object_fetcher.response.lock().unwrap() = Ok(CONFIG_JSON.to_string());
    env.rms_sim
        .queue_apply_switch_system_image_response(rms::ApplySwitchSystemImageResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                message: "accepted".to_string(),
                job_id: "nvos-parent-job".to_string(),
                ..Default::default()
            }),
            jobs: vec![rms::SwitchSystemImageUpdateJobInfo {
                node_id: switch_id.to_string(),
                job_id: "nvos-child-job".to_string(),
            }],
            object_id: "nvl72-complete".to_string(),
            image_filename: "nvos.img".to_string(),
        })
        .await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::WaitForComplete,
            },
        }
    ));

    assert_eq!(
        rack.nvos_update_job
            .expect("accepted NVOS job should be persisted")
            .job_id
            .as_deref(),
        Some("nvos-parent-job")
    );

    let requests = env
        .rms_sim
        .submitted_apply_switch_system_image_requests()
        .await;

    let [request] = requests.as_slice() else {
        panic!("expected one ApplySwitchSystemImage request");
    };

    assert_eq!(request.config_json, CONFIG_JSON);

    assert_eq!(
        request.access_token.as_deref(),
        Some(carbide_rack::firmware_object::RMS_NOAUTH_ACCESS_TOKEN)
    );

    assert_eq!(request.hardware_type, "gb200");
    assert_eq!(request.software_type, "prod");
    let nodes = &request.nodes.as_ref().expect("NVOS request nodes").nodes;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, switch_id.to_string());

    assert_eq!(
        *firmware_object_fetcher.requested_urls.lock().unwrap(),
        vec![
            FIRMWARE_OBJECT_URL.to_string(),
            FIRMWARE_OBJECT_URL.to_string()
        ]
    );

    assert_eq!(
        *firmware_object_fetcher.requested_timeouts.lock().unwrap(),
        vec![
            std::time::Duration::from_secs(19),
            std::time::Duration::from_secs(19),
        ]
    );

    assert_eq!(
        env.test_credential_manager
            .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
                rack_id: rack_id.clone(),
            })
            .await
            .expect("stale maintenance credential lookup should succeed"),
        Some(stale_token)
    );

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert!(switch.nvos_update_status.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_explicit_nvos_with_no_selected_switches_cleans_token_and_advances(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let firmware_object_fetcher = Arc::new(StaticFirmwareObjectFetcher {
        response: Mutex::new(Err(
            "zero-switch scope must not fetch profile SOT".to_string()
        )),
        requested_urls: Mutex::new(Vec::new()),
        requested_timeouts: Mutex::new(Vec::new()),
    });

    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            firmware_object_fetcher: Some(firmware_object_fetcher.clone()),
            ..Default::default()
        },
    )
    .await;

    let (rack_id, host) = create_single_compute_rack(&env, &pool).await?;

    let scope = MaintenanceScope {
        requested_at: Some(chrono::Utc::now()),
        machine_ids: vec![host.host_snapshot.id],
        activities: vec![MaintenanceActivity::NvosUpdate {
            config_json: r#"{"Id":"nvos"}"#.to_string(),
        }],
        ..Default::default()
    };

    let mut txn = pool.txn_begin().await?;
    db_rack::update_nvos_update_job(
        txn.as_mut(),
        &rack_id,
        Some(&NvosUpdateJob {
            job_id: Some("preceding-nvos".into()),
            status: Some("failed".into()),
            ..Default::default()
        }),
    )
    .await?;

    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(scope),
            ..Default::default()
        },
    )
    .await?;

    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::Start,
            },
        },
    )
    .await?;

    txn.commit().await?;

    env.test_credential_manager
        .set_credentials(
            &CredentialKey::RackMaintenanceAccessToken {
                rack_id: rack_id.clone(),
            },
            &Credentials::UsernamePassword {
                username: "access_token".to_string(),
                password: "token".to_string(),
            },
        )
        .await
        .expect("maintenance credential should be stored");

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        rack.nvos_update_job.as_ref().unwrap().job_id.as_deref(),
        Some("preceding-nvos")
    );

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::Completed,
        }
    ));

    assert!(
        env.test_credential_manager
            .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
                rack_id: rack_id.clone(),
            })
            .await
            .expect("maintenance credential lookup should succeed")
            .is_none()
    );

    assert!(
        env.rms_sim
            .submitted_apply_switch_system_image_requests()
            .await
            .is_empty()
    );

    assert!(
        firmware_object_fetcher
            .requested_urls
            .lock()
            .unwrap()
            .is_empty()
    );

    Ok(())
}

#[sqlx_test]
async fn test_profile_sot_removal_errors_when_switch_waits_for_nvos(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;

    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;

    let mut txn = pool.txn_begin().await?;
    let requested_at = chrono::Utc::now();

    db_rack::update(
        txn.as_mut(),
        &rack_id,
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope {
                requested_at: Some(requested_at),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await?;

    db_rack::update_firmware_upgrade_job(
        txn.as_mut(),
        &rack_id,
        Some(&FirmwareUpgradeJob {
            firmware_id: Some("fw-current".into()),
            started_at: Some(requested_at),
            ..Default::default()
        }),
    )
    .await?;
    db_rack::update_nvos_update_job(
        txn.as_mut(),
        &rack_id,
        Some(&NvosUpdateJob {
            job_id: Some("old-nvos-job".into()),
            firmware_id: "fw-old".into(),
            ..Default::default()
        }),
    )
    .await?;

    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::Start,
            },
        },
    )
    .await?;

    db_switch::set_switch_reprovisioning_requested(
        txn.as_mut(),
        switch_id,
        &format!("rack-{rack_id}"),
        Vec::new(),
    )
    .await?;

    set_switch_state(
        txn.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        },
    )
    .await;

    txn.commit().await?;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    let RackState::Error { cause, .. } = rack.controller_state.value else {
        panic!("missing profile SOT should fail an enrolled NVOS phase");
    };

    assert!(cause.contains("firmware object is unavailable"));
    assert!(rack.config.maintenance_requested.is_none());
    assert!(
        rack.nvos_update_job
            .as_ref()
            .unwrap()
            .request
            .as_ref()
            .unwrap()
            .failure
            .is_some()
    );

    assert!(
        env.rms_sim
            .submitted_apply_switch_system_image_requests()
            .await
            .is_empty()
    );

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert!(matches!(
        switch.controller_state.value,
        model::switch::SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
        }
    ));

    let retained = rack.nvos_update_job.as_ref().unwrap();
    assert!(retained.job_id.is_none());
    assert!(retained.firmware_id.is_empty());
    assert_eq!(
        retained.request.as_ref().unwrap().target_version.as_deref(),
        Some("fw-current")
    );
    // A later compute-only job replaces the rack hardware job, not this result.
    db_rack::update_firmware_upgrade_job(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&FirmwareUpgradeJob {
            firmware_id: Some("later-compute-firmware".into()),
            started_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            ..Default::default()
        }),
    )
    .await?;

    let status = env
        .api
        .get_component_firmware_status(Request::new(
            rpc::forge::GetComponentFirmwareStatusRequest {
                credential_overrides: None,
                target: Some(
                    rpc::forge::get_component_firmware_status_request::Target::SwitchIds(
                        rpc::forge::SwitchIdList {
                            ids: vec![switch_id],
                        },
                    ),
                ),
            },
        ))
        .await?
        .into_inner();
    assert_eq!(
        status.statuses[0].state,
        rpc::forge::FirmwareUpdateState::FwStateFailed as i32
    );
    assert_eq!(status.statuses[0].target_version, "fw-current");
    Ok(())
}

/// A retryable RMS rejection preserves the access token so the next
/// `NVOSUpdate(Start)` iteration can resubmit the request.
#[sqlx_test]
async fn test_nvos_update_start_retries_rejection_with_access_token(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_nmx_cluster_profile())),
            ..Default::default()
        },
    )
    .await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;

    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("NmxCluster")),
        &RackConfig::default(),
        None,
    )
    .await?;

    drop(txn);

    let switch_id = attach_switch_with_nvos_credentials(&env, &rack_id).await?;

    let unresolved = SwitchId::from(uuid::Uuid::new_v4());
    db_switch::create(
        pool.acquire().await?.as_mut(),
        &model::switch::NewSwitch {
            id: unresolved,
            config: model::switch::SwitchConfig {
                name: "unresolved-switch".into(),
                enable_nmxc: false,
                fabric_manager_config: None,
            },
            bmc_mac_address: None,
            metadata: None,
            rack_id: Some(rack_id.clone()),
            slot_number: Some(1),
            tray_index: Some(1),
        },
    )
    .await?;

    let requested_at = chrono::Utc::now();
    let config = RackConfig {
        maintenance_requested: Some(MaintenanceScope {
            requested_at: Some(requested_at),
            switch_ids: vec![switch_id, unresolved],
            activities: vec![
                MaintenanceActivity::FirmwareUpgrade {
                    firmware_version: None,
                    components: vec![],
                    force_update: false,
                },
                MaintenanceActivity::NvosUpdate {
                    config_json: r#"{"Id":"fw-nvos-default"}"#.to_string(),
                },
            ],
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut txn = pool.acquire().await?;
    db_rack::update(&mut txn, &rack_id, &config).await?;
    db_rack::update_firmware_upgrade_job(
        &mut txn,
        &rack_id,
        Some(&FirmwareUpgradeJob {
            firmware_id: Some("fw-hardware".into()),
            started_at: Some(requested_at),
            ..Default::default()
        }),
    )
    .await?;

    crate::fixtures::rack::set_rack_controller_state(
        &mut txn,
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::Start,
            },
        },
    )
    .await?;

    drop(txn);

    env.api
        .credential_manager()
        .set_credentials(
            &CredentialKey::RackMaintenanceAccessToken {
                rack_id: rack_id.clone(),
            },
            &Credentials::UsernamePassword {
                username: "access_token".to_string(),
                password: "token".to_string(),
            },
        )
        .await
        .map_err(|error| eyre::eyre!("failed to set maintenance access token: {}", error))?;

    env.rms_sim
        .queue_apply_switch_system_image_response(
            librms::protos::rack_manager::ApplySwitchSystemImageResponse {
                response: Some(librms::protos::rack_manager::NodeBatchResponse {
                    status: librms::protos::rack_manager::ReturnCode::Failure as i32,
                    message: "RMS temporarily rejected the NVOS update".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await;

    env.rms_sim
        .queue_apply_switch_system_image_response(
            librms::protos::rack_manager::ApplySwitchSystemImageResponse {
                response: Some(librms::protos::rack_manager::NodeBatchResponse {
                    status: librms::protos::rack_manager::ReturnCode::Success as i32,
                    job_id: "nvos-job-1".to_string(),
                    ..Default::default()
                }),
                object_id: "fw-nvos-default".into(),
                ..Default::default()
            },
        )
        .await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::Start,
            },
        }
    ));

    assert!(rack.nvos_update_job.is_none());

    let token = env
        .api
        .credential_manager()
        .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
            rack_id: rack_id.clone(),
        })
        .await
        .map_err(|error| eyre::eyre!("failed to get maintenance access token: {}", error))?
        .expect("retryable submission should preserve the access token");

    assert_eq!(
        token,
        Credentials::UsernamePassword {
            username: "access_token".to_string(),
            password: "token".to_string(),
        }
    );

    let requests = env
        .rms_sim
        .submitted_apply_switch_system_image_requests()
        .await;

    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].config_json, r#"{"Id":"fw-nvos-default"}"#);
    assert_eq!(requests[0].access_token.as_deref(), Some("token"));

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(rack.nvos_update_job.is_some());
    let retained = rack.nvos_update_job.as_ref().unwrap();
    assert_eq!(retained.firmware_id, "fw-nvos-default");
    assert_eq!(
        retained.request.as_ref().unwrap().target_version.as_deref(),
        Some("fw-hardware")
    );
    assert_eq!(
        rack.nvos_update_job
            .as_ref()
            .unwrap()
            .request
            .as_ref()
            .unwrap()
            .switch_ids,
        vec![switch_id]
    );

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::WaitForComplete,
            },
        }
    ));

    assert!(
        env.api
            .credential_manager()
            .get_credentials(&CredentialKey::RackMaintenanceAccessToken {
                rack_id: rack_id.clone(),
            })
            .await
            .map_err(|error| eyre::eyre!("failed to get maintenance access token: {}", error))?
            .is_none()
    );

    let requests = env
        .rms_sim
        .submitted_apply_switch_system_image_requests()
        .await;

    assert_eq!(requests.len(), 2);

    assert!(
        requests
            .iter()
            .all(|request| request.access_token.as_deref() == Some("token"))
    );

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    assert!(switch.switch_reprovisioning_requested.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_nvos_update_recovery_moves_to_error_when_profile_is_missing(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;
    let rack_id = new_rack_id();
    let switch_id = SwitchId::from(uuid::Uuid::new_v4());

    let job = NvosUpdateJob {
        job_id: Some("parent-job".to_string()),
        firmware_id: "fw-nvos-default".to_string(),
        image_filename: "nvos.img".to_string(),
        status: Some("in_progress".to_string()),
        started_at: Some(chrono::Utc::now()),
        switches: vec![NvosUpdateSwitchStatus {
            node_id: switch_id.to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            nvos_ip: "192.0.2.20".to_string(),
            status: "in_progress".to_string(),
            job_id: Some("nvos-job-1".to_string()),
            error_message: None,
            ..Default::default()
        }],
        ..Default::default()
    };

    let config = RackConfig {
        maintenance_requested: Some(MaintenanceScope {
            switch_ids: vec![switch_id],
            activities: vec![MaintenanceActivity::NvosUpdate {
                config_json: r#"{"Id":"fw-nvos-default"}"#.to_string(),
            }],
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut txn = pool.txn_begin().await?;

    db_rack::create(
        txn.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("RemovedProfile")),
        &config,
        None,
    )
    .await?;

    db_rack::update_nvos_update_job(txn.as_mut(), &rack_id, Some(&job)).await?;

    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::WaitForComplete,
            },
        },
    )
    .await?;

    txn.commit().await?;

    env.rms_sim
        .set_switch_system_image_job_status(rms::GetSwitchSystemImageJobStatusResponse {
            status: rms::ReturnCode::Success as i32,
            job_id: "nvos-job-1".to_string(),
            state: "completed".to_string(),
            node_id: switch_id.to_string(),
            ..Default::default()
        })
        .await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(rack.config.maintenance_requested.is_none());

    let RackState::Error { cause, .. } = &rack.controller_state.value else {
        panic!("missing profile should fail NVOS password recovery");
    };

    assert_eq!(
        cause,
        "rack profile is missing or unknown; cannot recover NVOS credentials"
    );

    let persisted_job = rack
        .nvos_update_job
        .expect("terminal NVOS job should be persisted with the rack error");

    assert_eq!(persisted_job.status.as_deref(), Some("completed"));
    assert!(persisted_job.completed_at.is_some());

    Ok(())
}

#[sqlx_test]
async fn test_compute_reset_policy_after_nvos(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;
    let configure = RackMaintenanceState::ConfigureNmxCluster {
        configure_nmx_cluster: ConfigureNmxClusterState::Start,
    };
    let reset = RackMaintenanceState::PowerSequence {
        rack_power: RackPowerState::PowerReset,
        restart_machine_ids: None,
    };
    let nvos = MaintenanceActivity::NvosUpdate {
        config_json: "{}".into(),
    };
    let nmx = MaintenanceActivity::ConfigureNmxCluster;
    let power = MaintenanceActivity::PowerSequence;
    // One shared fixture exercises the real persisted success/skip boundary,
    // including old rows and an on-demand request overriding an ingestion flag.
    for (scenario, ingestion, activities, success, expected) in [
        ("ingestion success", true, None, true, reset.clone()),
        ("ingestion skip", true, None, false, configure.clone()),
        (
            "on-demand NVOS only",
            false,
            Some(vec![nvos.clone()]),
            true,
            RackMaintenanceState::Completed,
        ),
        (
            "on-demand NVOS and NMX",
            false,
            Some(vec![nvos.clone(), nmx.clone()]),
            true,
            configure.clone(),
        ),
        (
            "explicit power before NMX",
            false,
            Some(vec![nvos, power, nmx]),
            true,
            reset.clone(),
        ),
        (
            "on-demand default overrides ingestion",
            true,
            Some(vec![]),
            true,
            configure.clone(),
        ),
        (
            "predecessor without ingestion marker",
            false,
            None,
            true,
            configure,
        ),
    ] {
        let config = RackConfig {
            ingestion_in_progress: ingestion,
            maintenance_requested: activities.map(|activities| MaintenanceScope {
                requested_at: Some(chrono::Utc::now()),
                activities,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut txn = pool.txn_begin().await?;
        db_rack::update(txn.as_mut(), &rack_id, &config).await?;
        let job = NvosUpdateJob {
            job_id: Some("policy-parent".into()),
            status: Some("in_progress".into()),
            switches: vec![NvosUpdateSwitchStatus {
                node_id: switch_id.to_string(),
                mac: "02:00:00:00:00:01".into(),
                job_id: Some("policy-nvos".into()),
                status: "in_progress".into(),
                password_update: NvosPasswordUpdateState::Completed,
                ..Default::default()
            }],
            ..Default::default()
        };
        db_rack::update_nvos_update_job(txn.as_mut(), &rack_id, Some(&job)).await?;
        crate::fixtures::rack::set_rack_controller_state(
            txn.as_mut(),
            &rack_id,
            RackState::Maintenance {
                maintenance_state: RackMaintenanceState::NVOSUpdate {
                    nvos_update: if success {
                        NvosUpdateState::WaitForComplete
                    } else {
                        NvosUpdateState::Start
                    },
                },
            },
        )
        .await?;
        txn.commit().await?;
        env.rms_sim
            .set_switch_system_image_job_status(rms::GetSwitchSystemImageJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "policy-nvos".into(),
                state: "completed".into(),
                node_id: switch_id.to_string(),
                ..Default::default()
            })
            .await;
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert_eq!(
            rack.controller_state.value,
            RackState::Maintenance {
                maintenance_state: expected.clone()
            },
            "{scenario}"
        );
        assert_eq!(rack.config.ingestion_in_progress, ingestion, "{scenario}");
        if rack.config.maintenance_requested.is_some() {
            assert!(
                rack.nvos_update_job.as_ref().unwrap().request.is_some(),
                "{scenario}"
            );
        }
        if success {
            assert_eq!(
                rack.nvos_update_job.unwrap().status.as_deref(),
                Some("completed"),
                "{scenario}"
            );
        } else {
            // Skipping must not mistake a saved job from another cycle for success.
            assert_eq!(
                rack.nvos_update_job.unwrap().status.as_deref(),
                Some("in_progress"),
                "{scenario}"
            );
        }
        if expected == reset {
            // The success boundary was committed before admission. Resuming it
            // queues the batch without returning to RMS or repeating the update.
            env.run_rack_controller_iteration().await;
            let rack = get_db_rack(&env.pool, &rack_id).await;
            assert!(
                matches!(rack.controller_state.value,
                RackState::Maintenance { maintenance_state: RackMaintenanceState::PowerSequence {
                    rack_power: RackPowerState::PowerReset, restart_machine_ids: Some(ref ids),
                }} if ids.is_empty()),
                "{scenario}"
            );
        }
    }
    Ok(())
}

#[sqlx_test]
async fn test_nvos_update_recovers_password_after_rms_restart(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;

    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;

    let switch = db_switch::find_by_id(&pool, &switch_id).await?.unwrap();

    let started_at = chrono::Utc::now();
    let job_id = "nvos-job-1";

    let config = RackConfig {
        maintenance_requested: Some(MaintenanceScope {
            switch_ids: vec![switch_id],
            activities: vec![MaintenanceActivity::NvosUpdate {
                config_json: r#"{"Id":"fw-nvos-default"}"#.to_string(),
            }],
            ..Default::default()
        }),
        ..Default::default()
    };

    let job = NvosUpdateJob {
        job_id: Some("parent-job".to_string()),
        firmware_id: "fw-nvos-default".to_string(),
        image_filename: "nvos.img".to_string(),
        status: Some("in_progress".to_string()),
        started_at: Some(started_at),
        switches: vec![NvosUpdateSwitchStatus {
            node_id: switch_id.to_string(),
            mac: switch.bmc_mac_address.unwrap().to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            nvos_ip: "192.0.2.20".to_string(),
            status: "in_progress".to_string(),
            job_id: Some(job_id.to_string()),
            error_message: None,
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut txn = pool.txn_begin().await?;
    db_rack::update(txn.as_mut(), &rack_id, &config).await?;
    db_rack::update_nvos_update_job(txn.as_mut(), &rack_id, Some(&job)).await?;
    txn.commit().await?;

    env.rms_sim
        .set_switch_system_image_job_status(rms::GetSwitchSystemImageJobStatusResponse {
            status: rms::ReturnCode::Success as i32,
            job_id: job_id.to_string(),
            state: "completed".to_string(),
            node_id: switch_id.to_string(),
            ..Default::default()
        })
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let handler_instance = RackStateHandler::default();

    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();

    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let nvos_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::NVOSUpdate {
            nvos_update: NvosUpdateState::WaitForComplete,
        },
    };

    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &nvos_state, &mut ctx)
        .await?;

    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert!(matches!(outcome, StateHandlerOutcome::Wait { .. }));

    let persisted_rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        &persisted_rack.nvos_update_job.as_ref().unwrap().switches[0].password_update,
        model::rack::NvosPasswordUpdateState::InProgress { job_id }
            if job_id == "rms-sim-password-update"
    ));

    env.rms_sim
        .queue_get_job_status_response(Err(librms::RackManagerError::ApiInvocationError(
            tonic::Status::not_found("password job was lost"),
        )))
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &nvos_state, &mut ctx)
        .await?;

    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert_eq!(
        get_db_rack(&env.pool, &rack_id)
            .await
            .nvos_update_job
            .unwrap()
            .switches[0]
            .password_update,
        model::rack::NvosPasswordUpdateState::NotStarted
    );

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &nvos_state, &mut ctx)
        .await?;

    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    env.rms_sim
        .queue_get_job_status_response(Ok(rms::GetJobStatusResponse {
            job_states: vec![rms::JobStatus {
                job_id: "rms-sim-password-update".into(),
                execution_state: rms::JobExecutionState::Completed as i32,
                ..Default::default()
            }],
        }))
        .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &nvos_state, &mut ctx)
        .await?;

    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }

    assert!(matches!(
        outcome,
        StateHandlerOutcome::Transition {
            next_state: RackState::Maintenance {
                maintenance_state: RackMaintenanceState::Completed,
            },
            ..
        }
    ));

    let persisted_rack = get_db_rack(&env.pool, &rack_id).await;

    let persisted_job = persisted_rack
        .nvos_update_job
        .expect("completed NVOS job should be persisted");

    assert_eq!(persisted_job.status.as_deref(), Some("completed"));
    assert!(persisted_job.completed_at.is_some());

    assert_eq!(
        persisted_job.switches[0].password_update,
        model::rack::NvosPasswordUpdateState::Completed
    );

    let switch = db_switch::find_by_id(&pool, &switch_id)
        .await?
        .expect("switch should exist");

    let switch_status = switch
        .nvos_update_status
        .expect("completed switch NVOS status should be persisted");

    assert_eq!(switch_status.task_id, job_id);

    assert!(matches!(
        switch_status.status,
        SwitchNvosUpdateState::Completed
    ));

    Ok(())
}

#[sqlx_test]
async fn test_nvos_update_waits_for_all_images_before_failure_and_starts_password_recovery(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;

    let (rack_id, switch_ids) = create_ready_rack_with_switches(&env, &pool, 2).await?;
    let mut switches = Vec::with_capacity(switch_ids.len());

    for (index, switch_id) in switch_ids.iter().enumerate() {
        let switch = db_switch::find_by_id(&pool, switch_id)
            .await?
            .expect("switch should exist");

        switches.push(NvosUpdateSwitchStatus {
            node_id: switch_id.to_string(),
            mac: switch
                .bmc_mac_address
                .expect("switch should have a BMC MAC address")
                .to_string(),
            nvos_ip: format!("192.0.2.{}", index + 20),
            status: if index == 0 { "failed" } else { "in_progress" }.to_string(),
            job_id: Some(format!("nvos-job-{index}")),
            error_message: (index == 0).then(|| "image installation failed".to_string()),
            ..Default::default()
        });
    }

    let config = RackConfig {
        maintenance_requested: Some(MaintenanceScope {
            requested_at: Some(chrono::Utc::now()),
            ..Default::default()
        }),
        ..Default::default()
    };

    let job = NvosUpdateJob {
        switches,
        ..Default::default()
    };

    let mut txn = pool.txn_begin().await?;
    db_rack::update(txn.as_mut(), &rack_id, &config).await?;
    db_rack::update_nvos_update_job(txn.as_mut(), &rack_id, Some(&job)).await?;

    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::WaitForComplete,
            },
        },
    )
    .await?;

    txn.commit().await?;

    env.rms_sim
        .set_switch_system_image_job_status(rms::GetSwitchSystemImageJobStatusResponse {
            status: rms::ReturnCode::Success as i32,
            job_id: "nvos-job-1".to_string(),
            state: "in_progress".to_string(),
            node_id: switch_ids[1].to_string(),
            ..Default::default()
        })
        .await;

    env.run_rack_controller_iteration().await;

    env.rms_sim
        .set_switch_system_image_job_status(rms::GetSwitchSystemImageJobStatusResponse {
            status: rms::ReturnCode::Success as i32,
            job_id: "nvos-job-1".to_string(),
            state: "completed".to_string(),
            node_id: switch_ids[1].to_string(),
            ..Default::default()
        })
        .await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::WaitForComplete,
            },
        }
    ));

    assert!(
        rack.nvos_update_job
            .as_ref()
            .expect("NVOS update job should remain persisted during password recovery")
            .all_switches()
            .all(|switch| matches!(
                switch.password_update,
                NvosPasswordUpdateState::InProgress { .. }
            ))
    );

    // Once both password jobs complete, only the failed image's switch belongs
    // in the persisted rack error, not its successfully updated peer.
    for switch in rack.nvos_update_job.as_ref().unwrap().all_switches() {
        let NvosPasswordUpdateState::InProgress { job_id } = &switch.password_update else {
            panic!("expected a password recovery job");
        };
        env.rms_sim
            .queue_get_job_status_response(Ok(rms::GetJobStatusResponse {
                job_states: vec![rms::JobStatus {
                    job_id: job_id.clone(),
                    execution_state: rms::JobExecutionState::Completed as i32,
                    ..Default::default()
                }],
            }))
            .await;
    }
    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;
    let RackState::Error {
        cause,
        recovery_policy,
        ..
    } = &rack.controller_state.value
    else {
        panic!("failed NVOS image should transition the rack to Error");
    };
    assert_eq!(
        cause,
        &format!(
            "NVOS update failed: 1/2 switches failed; failed switches: [{}]",
            switch_ids[0]
        )
    );
    assert_eq!(
        *recovery_policy,
        model::rack::RackErrorRecoveryPolicy::MaintenanceRequestRequired
    );
    assert!(rack.config.maintenance_requested.is_none());
    assert!(
        rack.nvos_update_job
            .as_ref()
            .unwrap()
            .request
            .as_ref()
            .unwrap()
            .failure
            .is_some()
    );

    let statuses = env
        .api
        .get_component_firmware_status(Request::new(
            rpc::forge::GetComponentFirmwareStatusRequest {
                credential_overrides: None,
                target: Some(
                    rpc::forge::get_component_firmware_status_request::Target::SwitchIds(
                        rpc::forge::SwitchIdList {
                            ids: switch_ids.clone(),
                        },
                    ),
                ),
            },
        ))
        .await?
        .into_inner()
        .statuses;
    assert_eq!(statuses.len(), 2);
    for (id, expected) in [
        (
            switch_ids[0],
            rpc::forge::FirmwareUpdateState::FwStateFailed,
        ),
        (
            switch_ids[1],
            rpc::forge::FirmwareUpdateState::FwStateCompleted,
        ),
    ] {
        let id = id.to_string();
        let status = statuses
            .iter()
            .find(|status| {
                status
                    .result
                    .as_ref()
                    .and_then(|result| result.component_id.as_deref())
                    == Some(id.as_str())
            })
            .unwrap();
        assert_eq!(status.state, expected as i32);
    }

    let response = env
        .api
        .get_rack(Request::new(rpc::forge::GetRackRequest {
            id: Some(rack_id.to_string()),
        }))
        .await?
        .into_inner();
    let public_rack = response
        .rack
        .into_iter()
        .find(|rack| rack.id.as_ref() == Some(&rack_id))
        .unwrap();
    assert_eq!(
        serde_json::from_str::<RackState>(&public_rack.status.unwrap().lifecycle.unwrap().state)?,
        rack.controller_state.value
    );

    Ok(())
}

#[sqlx_test]
async fn test_nvos_update_failed_password_recovery_enters_error_without_resubmission(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;

    let (rack_id, switch_ids) = create_ready_rack_with_switches(&env, &pool, 3).await?;
    let switch_id = switch_ids[1];
    let password_job_id = "password-job-1";

    let config = RackConfig {
        maintenance_requested: Some(MaintenanceScope {
            requested_at: Some(chrono::Utc::now()),
            ..Default::default()
        }),
        ..Default::default()
    };

    let job = NvosUpdateJob {
        // The third inventory switch was not part of the submitted job.
        switches: switch_ids
            .iter()
            .take(2)
            .enumerate()
            .map(|(index, id)| NvosUpdateSwitchStatus {
                node_id: id.to_string(),
                status: "completed".into(),
                password_update: NvosPasswordUpdateState::InProgress {
                    job_id: if index == 0 {
                        "completed-peer".into()
                    } else {
                        password_job_id.into()
                    },
                },
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };

    let mut txn = pool.txn_begin().await?;
    db_rack::update(txn.as_mut(), &rack_id, &config).await?;
    db_rack::update_nvos_update_job(txn.as_mut(), &rack_id, Some(&job)).await?;

    crate::fixtures::rack::set_rack_controller_state(
        txn.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::NVOSUpdate {
                nvos_update: NvosUpdateState::WaitForComplete,
            },
        },
    )
    .await?;

    txn.commit().await?;

    env.rms_sim
        .queue_get_job_status_response(Ok(rms::GetJobStatusResponse {
            job_states: vec![rms::JobStatus {
                job_id: "completed-peer".into(),
                execution_state: rms::JobExecutionState::Completed as i32,
                ..Default::default()
            }],
        }))
        .await;
    env.rms_sim
        .queue_get_job_status_response(Ok(rms::GetJobStatusResponse {
            job_states: vec![rms::JobStatus {
                job_id: password_job_id.to_string(),
                execution_state: rms::JobExecutionState::Failed as i32,
                ..Default::default()
            }],
        }))
        .await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    let RackState::Error { cause, .. } = rack.controller_state.value else {
        panic!("failed NVOS password recovery should transition the rack to Error");
    };

    assert_eq!(
        cause,
        format!("NVOS password recovery job {password_job_id} failed for switch {switch_id}")
    );

    assert!(rack.config.maintenance_requested.is_none());
    assert!(
        rack.nvos_update_job
            .as_ref()
            .unwrap()
            .request
            .as_ref()
            .unwrap()
            .failure
            .is_some()
    );

    assert_eq!(
        rack.nvos_update_job
            .as_ref()
            .unwrap()
            .request
            .as_ref()
            .unwrap()
            .switch_ids,
        switch_ids[..2]
    );
    let unsubmitted = db_switch::find_by_id(pool.acquire().await?.as_mut(), &switch_ids[2])
        .await?
        .unwrap();
    assert!(unsubmitted.nvos_update_status.is_none());

    let peer = db_switch::find_by_id(pool.acquire().await?.as_mut(), &switch_ids[0])
        .await?
        .unwrap();
    assert!(matches!(
        peer.nvos_update_status.unwrap().status,
        SwitchNvosUpdateState::Completed
    ));
    assert!(matches!(
        rack.nvos_update_job.as_ref().unwrap().switches[0].password_update,
        NvosPasswordUpdateState::Completed
    ));
    let completed = env
        .api
        .get_component_firmware_status(Request::new(
            rpc::forge::GetComponentFirmwareStatusRequest {
                credential_overrides: None,
                target: Some(
                    rpc::forge::get_component_firmware_status_request::Target::SwitchIds(
                        rpc::forge::SwitchIdList {
                            ids: vec![switch_ids[0]],
                        },
                    ),
                ),
            },
        ))
        .await?
        .into_inner();
    assert_eq!(
        completed.statuses[0].state,
        rpc::forge::FirmwareUpdateState::FwStateCompleted as i32
    );
    let status = env
        .api
        .get_component_firmware_status(Request::new(
            rpc::forge::GetComponentFirmwareStatusRequest {
                credential_overrides: None,
                target: Some(
                    rpc::forge::get_component_firmware_status_request::Target::SwitchIds(
                        rpc::forge::SwitchIdList {
                            ids: vec![switch_id],
                        },
                    ),
                ),
            },
        ))
        .await?
        .into_inner();
    assert_eq!(
        status.statuses[0].state,
        rpc::forge::FirmwareUpdateState::FwStateFailed as i32
    );
    Ok(())
}

async fn queue_configure_nmx_cluster_v2_success(
    env: &TestEnv,
    switch_ids: &[SwitchId],
    secondary_switch_id: SwitchId,
    primary_switch_id: SwitchId,
    topology_type: &str,
    primary_telemetry_configured: bool,
) {
    env.rms_sim
        .queue_configure_scale_up_fabric_manager_v2_response(Ok(
            rms_v2::ConfigureScaleUpFabricManagerResponse {
                selected_fabrics: Vec::new(),
                job_id: "configure-scale-up-fabric-job".to_string(),
            },
        ))
        .await;

    env.rms_sim
        .queue_configure_switch_certificate_response(Ok(rms::ConfigureSwitchCertificateResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "configure-switch-certificate-job".to_string(),
                ..Default::default()
            }),
            jobs: Vec::new(),
        }))
        .await;

    if primary_telemetry_configured {
        env.rms_sim
            .queue_configure_switch_certificate_response(Ok(
                rms::ConfigureSwitchCertificateResponse {
                    response: Some(rms::NodeBatchResponse {
                        status: rms::ReturnCode::Success as i32,
                        job_id: "configure-primary-switch-certificate-job".to_string(),
                        ..Default::default()
                    }),
                    jobs: Vec::new(),
                },
            ))
            .await;
    }

    env.rms_sim
        .queue_get_configure_switch_certificate_job_status_response(Ok(
            rms::GetConfigureSwitchCertificateJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                state: "completed".to_string(),
                ..Default::default()
            },
        ))
        .await;

    if primary_telemetry_configured {
        env.rms_sim
            .queue_get_configure_switch_certificate_job_status_response(Ok(
                rms::GetConfigureSwitchCertificateJobStatusResponse {
                    status: rms::ReturnCode::Success as i32,
                    state: "completed".to_string(),
                    ..Default::default()
                },
            ))
            .await;
    }

    env.rms_sim
        .queue_get_job_status_response(Ok(rms::GetJobStatusResponse {
            job_states: vec![rms::JobStatus {
                job_id: "configure-scale-up-fabric-job".to_string(),
                execution_state: rms::JobExecutionState::Completed as i32,
                state_description: "completed".to_string(),
                ..Default::default()
            }],
        }))
        .await;

    env.rms_sim
        .queue_get_scale_up_fabric_status_response(Ok(rms::GetScaleUpFabricStatusResponse {
            status: rms::ReturnCode::Success as i32,
            fabric_status: Some(rms::ScaleUpFabricStatus {
                topology_type: topology_type.to_string(),
                switches: vec![
                    rms::ScaleUpFabricSwitchStatus {
                        node_id: secondary_switch_id.to_string(),
                        enabled: false,
                        fabric_manager_status: "ok".to_string(),
                        ..Default::default()
                    },
                    rms::ScaleUpFabricSwitchStatus {
                        node_id: primary_switch_id.to_string(),
                        enabled: true,
                        fabric_manager_status: "ok".to_string(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            error_message: String::new(),
        }))
        .await;

    let fabric_manager_status_json =
        format!(r#"{{"status":"ok","addition-info":"{CONTROL_PLANE_STATE_CONFIGURED}"}}"#);

    env.rms_sim
        .queue_batch_get_scale_up_fabric_service_status_response(Ok(
            rms::BatchGetScaleUpFabricServiceStatusResponse {
                status: rms::ReturnCode::Success as i32,
                service_statuses: switch_ids
                    .iter()
                    .map(|switch_id| {
                        (
                            switch_id.to_string(),
                            rms::ScaleUpFabricServiceStatusEntry {
                                status_json: fabric_manager_status_json.clone(),
                                error_message: String::new(),
                            },
                        )
                    })
                    .collect(),
                ..Default::default()
            },
        ))
        .await;
}

async fn create_configure_nmx_cluster_test_rack(
    pool: &sqlx::PgPool,
    mut overrides: TestEnvOverrides,
) -> Result<(TestEnv, RackId, Vec<SwitchId>), Box<dyn std::error::Error>> {
    overrides
        .config
        .get_or_insert_with(|| Box::new(config_with_nmx_cluster_profile()));

    let env = create_test_env_with_overrides(pool.clone(), overrides).await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;

    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("NmxCluster")),
        &RackConfig::default(),
        None,
    )
    .await?;

    drop(txn);

    let switch_ids = attach_switches_with_nvos_credentials(&env, &rack_id, 2).await?;

    let [_, selected_switch_id] = switch_ids.as_slice() else {
        return Err(eyre::eyre!("expected exactly two switch fixtures").into());
    };

    let rack_config = RackConfig {
        maintenance_requested: Some(MaintenanceScope {
            switch_ids: vec![*selected_switch_id],
            activities: vec![MaintenanceActivity::ConfigureNmxCluster],
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut txn = pool.acquire().await?;
    db_rack::update(&mut txn, &rack_id, &rack_config).await?;

    crate::fixtures::rack::set_rack_controller_state(
        &mut txn,
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                // These tests exercise configuration after the reboot barrier.
                configure_nmx_cluster: ConfigureNmxClusterState::Start,
            },
        },
    )
    .await?;

    drop(txn);

    Ok((env, rack_id, switch_ids))
}

async fn run_configure_nmx_cluster_v2_workflow(
    env: &TestEnv,
    rack_id: &RackId,
    primary_telemetry_configured: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    env.run_rack_controller_iteration().await;

    assert_persisted_switch_certificate_job(env, rack_id).await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster:
                    ConfigureNmxClusterState::WaitForScaleUpFabricManagerJob {
                        ref job_id,
                    },
            },
        } if job_id == "configure-scale-up-fabric-job"
    ));

    env.run_rack_controller_iteration().await;

    if primary_telemetry_configured {
        let rack = get_db_rack(&env.pool, rack_id).await;

        assert!(matches!(
            rack.controller_state.value,
            RackState::Maintenance {
                maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                    configure_nmx_cluster:
                        ConfigureNmxClusterState::WaitForPrimarySwitchCertificateJob {
                            ref job_id,
                        },
                },
            } if job_id == "configure-primary-switch-certificate-job"
        ));

        env.run_rack_controller_iteration().await;
    }

    let job_poll_count = env.rms_sim.submitted_get_job_status_requests().await.len();
    // Configuration success must not re-query completed jobs or queue another Reset.
    env.rms_sim
        .queue_get_job_status_response(Ok(rms::GetJobStatusResponse::default()))
        .await;
    let rack = get_db_rack(&env.pool, rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::Completed,
        }
    ));
    env.run_rack_controller_iteration().await;
    assert_eq!(
        env.rms_sim.submitted_get_job_status_requests().await.len(),
        job_poll_count,
        "configuration success must not re-query or resubmit the V2 job"
    );

    let rack = get_db_rack(&env.pool, rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Validating {
            validating_state: RackValidationState::Pending,
        }
    ));

    Ok(())
}

async fn assert_persisted_switch_certificate_job(env: &TestEnv, rack_id: &RackId) {
    let rack = get_db_rack(&env.pool, rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster:
                    ConfigureNmxClusterState::WaitForSwitchCertificateJob {
                        ref job_id,
                    },
            },
        } if job_id == "configure-switch-certificate-job"
    ));
}

fn assert_node_set_contains_switches(nodes: Option<&rms::NodeSet>, switch_ids: &[SwitchId]) {
    let nodes = nodes
        .expect("RMS request should include a node set")
        .nodes
        .as_slice();

    assert_eq!(nodes.len(), switch_ids.len());

    assert!(switch_ids.iter().all(|switch_id| {
        nodes
            .iter()
            .any(|node| node.node_id == switch_id.to_string())
    }));
}

async fn assert_configure_nmx_cluster_v2_results(
    env: &TestEnv,
    pool: &sqlx::PgPool,
    switch_ids: &[SwitchId],
    secondary_switch_id: SwitchId,
    primary_switch_id: SwitchId,
    topology_type: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let certificate_requests = env
        .rms_sim
        .submitted_configure_switch_certificate_requests()
        .await;

    let [rack_certificate_request, primary_certificate_request] = certificate_requests.as_slice()
    else {
        return Err(eyre::eyre!("expected exactly two certificate requests").into());
    };

    assert_eq!(
        rack_certificate_request.services,
        vec![
            rms::SwitchService::NvueApi as i32,
            rms::SwitchService::ScaleUpFabricTelemetryInterface as i32,
        ]
    );

    assert_node_set_contains_switches(rack_certificate_request.nodes.as_ref(), switch_ids);

    assert!(
        rack_certificate_request
            .nodes
            .as_ref()
            .expect("certificate request should include nodes")
            .nodes
            .iter()
            .all(|node| node.bmc_endpoint.is_none())
    );

    assert_eq!(
        primary_certificate_request.services,
        vec![rms::SwitchService::ScaleUpFabricTelemetry as i32]
    );

    assert_node_set_contains_switches(
        primary_certificate_request.nodes.as_ref(),
        &[primary_switch_id],
    );

    assert!(
        env.rms_sim
            .submitted_batch_set_scale_up_fabric_state_requests()
            .await
            .is_empty()
    );

    assert!(
        env.rms_sim
            .submitted_batch_get_node_device_info_requests()
            .await
            .is_empty()
    );

    let configure_requests = env
        .rms_sim
        .submitted_configure_scale_up_fabric_manager_v2_requests()
        .await;

    let [configure_request] = configure_requests.as_slice() else {
        return Err(eyre::eyre!("expected exactly one V2 configure request").into());
    };

    let desired = configure_request
        .config
        .as_ref()
        .ok_or_else(|| eyre::eyre!("configure request should include desired fabric config"))?;

    assert_eq!(desired.topology_type, topology_type);
    assert!(desired.extra_static_configs.is_empty());
    assert_eq!(configure_request.primary_switch_node_id, None);
    assert_eq!(configure_request.domain, None);
    assert!(configure_request.layout.is_none());

    assert_node_set_contains_switches(configure_request.nodes.as_ref(), switch_ids);

    let job_status_requests = env.rms_sim.submitted_get_job_status_requests().await;

    let [job_status_request] = job_status_requests.as_slice() else {
        return Err(eyre::eyre!("expected exactly one job status request").into());
    };

    assert_eq!(job_status_request.job_id, "configure-scale-up-fabric-job");
    assert!(!job_status_request.include_child_job_states);

    let status_requests = env
        .rms_sim
        .submitted_get_scale_up_fabric_status_requests()
        .await;

    let [status_request] = status_requests.as_slice() else {
        return Err(eyre::eyre!("expected exactly one fabric status request").into());
    };

    assert_eq!(status_request.domain, None);

    assert_node_set_contains_switches(status_request.nodes.as_ref(), switch_ids);

    let fabric_manager_status_requests = env
        .rms_sim
        .submitted_batch_get_scale_up_fabric_service_status_requests()
        .await;

    let [fabric_manager_status_request] = fabric_manager_status_requests.as_slice() else {
        return Err(eyre::eyre!("expected exactly one fabric manager status request").into());
    };

    assert_node_set_contains_switches(fabric_manager_status_request.nodes.as_ref(), switch_ids);

    let primary_switch = db_switch::find_by_id(pool, &primary_switch_id)
        .await?
        .expect("primary switch should exist");

    let secondary_switch = db_switch::find_by_id(pool, &secondary_switch_id)
        .await?
        .expect("secondary switch should exist");

    assert!(primary_switch.is_primary);
    assert!(!secondary_switch.is_primary);

    let expected_fabric_manager_status = FabricManagerStatus {
        fabric_manager_state: FabricManagerState::Ok,
        addition_info: Some(CONTROL_PLANE_STATE_CONFIGURED.to_string()),
        reason: None,
        error_message: None,
    };

    assert_eq!(
        primary_switch.fabric_manager_status.as_ref(),
        Some(&expected_fabric_manager_status)
    );

    assert_eq!(
        secondary_switch.fabric_manager_status.as_ref(),
        Some(&expected_fabric_manager_status)
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_v1_config_rotates_certificates_through_v2_workflow(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_nmx_cluster_profile();
    config.rms.scale_up_fabric_manager_api_version = ScaleUpFabricManagerApiVersion::V1;
    config.switch_state_controller.switch_mtls_services = SwitchMtlsService::default_services();

    let (env, rack_id, switch_ids) = create_configure_nmx_cluster_test_rack(
        &pool,
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await?;

    let [secondary_switch_id, primary_switch_id] = switch_ids.as_slice() else {
        return Err(eyre::eyre!("expected exactly two switch fixtures").into());
    };

    let secondary_switch_id = *secondary_switch_id;
    let primary_switch_id = *primary_switch_id;
    let topology_type = RackHardwareTopology::Gb200Nvl72r1C2g4Topology.to_string();

    let mut txn = pool.acquire().await?;
    db_switch::set_primary_switch_for_rack(&mut txn, &rack_id, &secondary_switch_id).await?;
    drop(txn);

    queue_configure_nmx_cluster_v2_success(
        &env,
        &switch_ids,
        secondary_switch_id,
        primary_switch_id,
        &topology_type,
        true,
    )
    .await;

    run_configure_nmx_cluster_v2_workflow(&env, &rack_id, true).await?;

    assert_configure_nmx_cluster_v2_results(
        &env,
        &pool,
        &switch_ids,
        secondary_switch_id,
        primary_switch_id,
        &topology_type,
    )
    .await
}

#[sqlx_test]
async fn test_configure_nmx_cluster_requires_primary_nvos_credentials_for_telemetry_after_v2(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_nmx_cluster_profile();
    config.switch_state_controller.switch_mtls_services =
        vec![SwitchMtlsService::ScaleUpFabricTelemetry];

    let (env, rack_id, switch_ids) = create_configure_nmx_cluster_test_rack(
        &pool,
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await?;

    let [secondary_switch_id, primary_switch_id] = switch_ids.as_slice() else {
        return Err(eyre::eyre!("expected exactly two switch fixtures").into());
    };

    let topology_type = RackHardwareTopology::Gb200Nvl72r1C2g4Topology.to_string();

    queue_configure_nmx_cluster_v2_success(
        &env,
        &switch_ids,
        *secondary_switch_id,
        *primary_switch_id,
        &topology_type,
        true,
    )
    .await;

    env.run_rack_controller_iteration().await;
    assert_persisted_switch_certificate_job(&env, &rack_id).await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster: ConfigureNmxClusterState::WaitForScaleUpFabricManagerJob { .. },
            },
        }
    ));

    let primary_switch = db_switch::find_by_id(&pool, primary_switch_id)
        .await?
        .ok_or_else(|| eyre::eyre!("expected primary switch {}", primary_switch_id))?;

    let bmc_mac_address = primary_switch.bmc_mac_address.ok_or_else(|| {
        eyre::eyre!(
            "expected primary switch {} to have a BMC MAC",
            primary_switch_id
        )
    })?;

    env.api
        .credential_manager()
        .delete_credentials(&CredentialKey::SwitchNvosAdmin { bmc_mac_address })
        .await
        .map_err(eyre::Report::from)?;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Error { ref cause, .. }
            if cause.contains(&format!("switch {primary_switch_id} is missing NVOS credentials"))
    ));

    let certificate_requests = env
        .rms_sim
        .submitted_configure_switch_certificate_requests()
        .await;

    assert_eq!(certificate_requests.len(), 1);

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_default_binds_primary_telemetry_after_v2(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = config_with_nmx_cluster_profile();

    config
        .rack_state_controller
        .nmx_cluster_switch_mtls_services = vec![
        SwitchMtlsService::ScaleUpFabricTelemetry,
        SwitchMtlsService::ScaleUpFabricTelemetryInterface,
    ];

    let (env, rack_id, switch_ids) = create_configure_nmx_cluster_test_rack(
        &pool,
        TestEnvOverrides {
            config: Some(Box::new(config)),
            ..Default::default()
        },
    )
    .await?;

    let [secondary_switch_id, primary_switch_id] = switch_ids.as_slice() else {
        return Err(eyre::eyre!("expected exactly two switch fixtures").into());
    };

    let topology_type = RackHardwareTopology::Gb200Nvl72r1C2g4Topology.to_string();

    queue_configure_nmx_cluster_v2_success(
        &env,
        &switch_ids,
        *secondary_switch_id,
        *primary_switch_id,
        &topology_type,
        true,
    )
    .await;

    run_configure_nmx_cluster_v2_workflow(&env, &rack_id, true).await?;

    let certificate_requests = env
        .rms_sim
        .submitted_configure_switch_certificate_requests()
        .await;

    let [rack_certificate_request, primary_certificate_request] = certificate_requests.as_slice()
    else {
        return Err(eyre::eyre!("expected exactly two certificate requests").into());
    };

    assert_eq!(
        rack_certificate_request.services,
        vec![rms::SwitchService::NvueApi as i32]
    );

    assert!(rack_certificate_request.test_hello);

    assert_eq!(
        primary_certificate_request.services,
        vec![rms::SwitchService::ScaleUpFabricTelemetry as i32]
    );

    assert!(!primary_certificate_request.test_hello);

    assert_node_set_contains_switches(
        primary_certificate_request.nodes.as_ref(),
        &[*primary_switch_id],
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_failed_v2_job_requires_new_maintenance_request(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, rack_id, _) =
        create_configure_nmx_cluster_test_rack(&pool, TestEnvOverrides::default()).await?;

    env.rms_sim
        .queue_configure_switch_certificate_response(Ok(rms::ConfigureSwitchCertificateResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "configure-switch-certificate-job".to_string(),
                ..Default::default()
            }),
            jobs: Vec::new(),
        }))
        .await;

    env.rms_sim
        .queue_get_configure_switch_certificate_job_status_response(Ok(
            rms::GetConfigureSwitchCertificateJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "configure-switch-certificate-job".to_string(),
                state: "completed".to_string(),
                ..Default::default()
            },
        ))
        .await;

    env.rms_sim
        .queue_configure_scale_up_fabric_manager_v2_response(Ok(
            rms_v2::ConfigureScaleUpFabricManagerResponse {
                selected_fabrics: Vec::new(),
                job_id: "failed-fabric-job".to_string(),
            },
        ))
        .await;

    env.rms_sim
        .queue_get_job_status_response(Ok(rms::GetJobStatusResponse {
            job_states: vec![rms::JobStatus {
                job_id: "failed-fabric-job".to_string(),
                execution_state: rms::JobExecutionState::Failed as i32,
                error_message: "nmx-controller failed to start".to_string(),
                ..Default::default()
            }],
        }))
        .await;

    env.run_rack_controller_iteration().await;
    env.run_rack_controller_iteration().await;
    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(rack.config.maintenance_requested.is_none());

    assert!(matches!(
        rack.controller_state.value,
        RackState::Error {
            certificate_failure: None,
            ref cause,
            recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
        } if cause == "ConfigureScaleUpFabricManager job failed-fabric-job failed: nmx-controller failed to start"
    ));

    assert_eq!(
        env.rms_sim
            .submitted_configure_switch_certificate_requests()
            .await
            .len(),
        1
    );

    assert_eq!(
        env.rms_sim
            .submitted_configure_scale_up_fabric_manager_v2_requests()
            .await
            .len(),
        1
    );

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Error {
            recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
            ..
        }
    ));

    assert_eq!(
        env.rms_sim
            .submitted_configure_scale_up_fabric_manager_v2_requests()
            .await
            .len(),
        1
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_partial_certificate_submission_does_not_retry_or_start_v2(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, rack_id, _) =
        create_configure_nmx_cluster_test_rack(&pool, TestEnvOverrides::default()).await?;

    env.rms_sim
        .queue_configure_switch_certificate_response(Ok(rms::ConfigureSwitchCertificateResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Failure as i32,
                job_id: "partial-certificate-job".to_string(),
                message: "certificate batch rejected: switch enrollment incomplete".to_string(),
                node_results: vec![
                    rms::NodeOperationResult {
                        node_id: "switch-a".into(),
                        status: rms::ReturnCode::Failure as i32,
                        error_message: "authentication failed on switch-a".into(),
                    },
                    rms::NodeOperationResult {
                        node_id: "switch-b".into(),
                        status: rms::ReturnCode::Failure as i32,
                        error_message: "connection timed out".into(),
                    },
                ],
                ..Default::default()
            }),
            jobs: Vec::new(),
        }))
        .await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Error {
            certificate_failure: Some(ref failure),
            ref cause,
            recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
        }
            if failure.node_failures.len() == 2
                && failure.job_id.as_deref() == Some("partial-certificate-job")
                && failure.node_failures[0].message == "authentication failed on switch-a"
                && failure.node_failures[1].message == "connection timed out"
                && cause.contains("certificate batch rejected: switch enrollment incomplete")
                && cause.contains("partial-certificate-job")
    ));

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Error {
            recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
            ..
        }
    ));

    assert_eq!(
        env.rms_sim
            .submitted_configure_switch_certificate_requests()
            .await
            .len(),
        1
    );

    assert!(
        env.rms_sim
            .submitted_configure_scale_up_fabric_manager_v2_requests()
            .await
            .is_empty()
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_waits_when_component_manager_is_missing_while_polling(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, rack_id, _) = create_configure_nmx_cluster_test_rack(
        &pool,
        TestEnvOverrides {
            rack_component_manager_enabled: Some(false),
            ..Default::default()
        },
    )
    .await?;

    let mut txn = pool.acquire().await?;

    crate::fixtures::rack::set_rack_controller_state(
        &mut txn,
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster: ConfigureNmxClusterState::WaitForSwitchCertificateJob {
                    job_id: "configure-switch-certificate-job".to_string(),
                },
            },
        },
    )
    .await?;

    drop(txn);

    env.run_rack_controller_iteration().await;

    assert_persisted_switch_certificate_job(&env, &rack_id).await;

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_retries_certificate_batch_rejected_before_dispatch(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let switch_manager = MockNvSwitchManager::default().with_certificate_batch_rejected_once();

    let (env, rack_id, _) = create_configure_nmx_cluster_test_rack(
        &pool,
        TestEnvOverrides {
            nv_switch_manager: Some(Arc::new(switch_manager.clone())),
            ..Default::default()
        },
    )
    .await?;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster: ConfigureNmxClusterState::Start,
            },
        }
    ));

    assert_eq!(switch_manager.certificate_batch_attempts(), 1);

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster:
                    ConfigureNmxClusterState::WaitForSwitchCertificateJob {
                        ref job_id,
                    },
            },
        } if job_id == "mock-switch-cert-batch-job"
    ));

    assert_eq!(switch_manager.certificate_batch_attempts(), 2);

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_stops_when_certificate_job_is_missing(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, rack_id, _) =
        create_configure_nmx_cluster_test_rack(&pool, TestEnvOverrides::default()).await?;

    env.rms_sim
        .queue_configure_switch_certificate_response(Ok(rms::ConfigureSwitchCertificateResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "configure-switch-certificate-job".to_string(),
                ..Default::default()
            }),
            jobs: Vec::new(),
        }))
        .await;

    env.run_rack_controller_iteration().await;

    assert_persisted_switch_certificate_job(&env, &rack_id).await;

    env.rms_sim
        .queue_get_configure_switch_certificate_job_status_response(Ok(
            rms::GetConfigureSwitchCertificateJobStatusResponse {
                status: rms::ReturnCode::Failure as i32,
                message: "job not found".to_string(),
                ..Default::default()
            },
        ))
        .await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Error { ref cause, .. }
            if cause.contains("configure-switch-certificate-job")
                && cause.contains("job not found")
    ));

    assert!(
        env.rms_sim
            .submitted_configure_scale_up_fabric_manager_v2_requests()
            .await
            .is_empty()
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_waits_for_certificate_job_and_stops_on_failure(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, rack_id, _) =
        create_configure_nmx_cluster_test_rack(&pool, TestEnvOverrides::default()).await?;

    env.rms_sim
        .queue_configure_switch_certificate_response(Ok(rms::ConfigureSwitchCertificateResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "configure-switch-certificate-job".to_string(),
                ..Default::default()
            }),
            jobs: Vec::new(),
        }))
        .await;

    env.run_rack_controller_iteration().await;

    assert_persisted_switch_certificate_job(&env, &rack_id).await;

    env.rms_sim
        .queue_get_configure_switch_certificate_job_status_response(Ok(
            rms::GetConfigureSwitchCertificateJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                state: "in_progress".to_string(),
                ..Default::default()
            },
        ))
        .await;

    env.run_rack_controller_iteration().await;

    assert_persisted_switch_certificate_job(&env, &rack_id).await;

    env.rms_sim
        .queue_get_configure_switch_certificate_job_status_response(Err(
            RackManagerError::ApiInvocationError(tonic::Status::unavailable(
                "certificate job status temporarily unavailable",
            )),
        ))
        .await;

    env.run_rack_controller_iteration().await;

    assert_persisted_switch_certificate_job(&env, &rack_id).await;

    env.rms_sim
        .queue_get_configure_switch_certificate_job_status_response(Ok(
            rms::GetConfigureSwitchCertificateJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                state: "failed".into(),
                ..Default::default()
            },
        ))
        .await;
    env.rms_sim
        .queue_get_job_status_response(Err(RackManagerError::ApiInvocationError(
            tonic::Status::unavailable("diagnostic lookup interrupted"),
        )))
        .await;
    env.run_rack_controller_iteration().await;
    assert_persisted_switch_certificate_job(&env, &rack_id).await;

    env.rms_sim
        .queue_get_job_status_response(Ok(rms::GetJobStatusResponse {
            job_states: vec![
                rms::JobStatus {
                    job_id: "configure-switch-certificate-job".into(),
                    child_job_ids: vec!["child-a".into(), "child-b".into()],
                    execution_state: rms::JobExecutionState::Failed as i32,
                    ..Default::default()
                },
                rms::JobStatus {
                    job_id: "child-a".into(),
                    node_id: Some("switch-a".into()),
                    execution_state: rms::JobExecutionState::Failed as i32,
                    error_code: rms::JobError::Timeout as i32,
                    error_message: "certificate installation timed out on switch-a".into(),
                    ..Default::default()
                },
                rms::JobStatus {
                    job_id: "child-b".into(),
                    node_id: Some("switch-b".into()),
                    execution_state: rms::JobExecutionState::Failed as i32,
                    error_code: rms::JobError::Unauthenticated as i32,
                    error_message: "authentication failed on switch-b".into(),
                    ..Default::default()
                },
            ],
        }))
        .await;

    env.rms_sim
        .queue_get_configure_switch_certificate_job_status_response(Ok(
            rms::GetConfigureSwitchCertificateJobStatusResponse {
                status: rms::ReturnCode::Success as i32,
                state: "failed".to_string(),
                error_message: "certificate install failed: NVOS service did not restart"
                    .to_string(),
                ..Default::default()
            },
        ))
        .await;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Error { ref cause, .. }
            if cause.contains("certificate install failed: NVOS service did not restart")
    ));

    let RackState::Error {
        certificate_failure: Some(ref failure),
        recovery_policy,
        ..
    } = rack.controller_state.value
    else {
        panic!("certificate diagnostics must survive the database round trip");
    };
    assert_eq!(
        recovery_policy,
        RackErrorRecoveryPolicy::MaintenanceRequestRequired
    );
    assert!(rack.config.maintenance_requested.is_none());
    assert_eq!(failure.node_failures.len(), 2);
    assert_eq!(failure.node_failures[0].node_id, "switch-a");
    assert_eq!(
        failure.node_failures[0].message,
        "certificate installation timed out on switch-a"
    );
    assert_eq!(failure.node_failures[1].node_id, "switch-b");
    assert_eq!(
        failure.node_failures[1].message,
        "authentication failed on switch-b"
    );
    let expected_failure = serde_json::to_value(failure)?;
    let response = env
        .api
        .find_racks_by_ids(tonic::Request::new(rpc::forge::RacksByIdsRequest {
            rack_ids: vec![rack_id.clone()],
        }))
        .await?
        .into_inner();
    let lifecycle = response.racks[0]
        .status
        .as_ref()
        .unwrap()
        .lifecycle
        .as_ref()
        .unwrap();
    let public_state: serde_json::Value = serde_json::from_str(&lifecycle.state)?;
    assert_eq!(public_state["certificate_failure"], expected_failure);
    let history = env
        .api
        .find_rack_state_histories(tonic::Request::new(rpc::forge::RackStateHistoriesRequest {
            rack_ids: vec![rack_id.clone()],
        }))
        .await?
        .into_inner();
    assert!(history.histories[&rack_id.to_string()].records.iter().any(|record| {
        serde_json::from_str::<serde_json::Value>(&record.state).unwrap()["certificate_failure"] == expected_failure
    }));
    assert_eq!(
        env.rms_sim
            .submitted_configure_switch_certificate_requests()
            .await
            .len(),
        1
    );
    let diagnostic_requests = env.rms_sim.submitted_get_job_status_requests().await;
    assert_eq!(diagnostic_requests.len(), 2);
    assert!(
        diagnostic_requests
            .iter()
            .all(|request| request.include_child_job_states)
    );

    assert!(
        env.rms_sim
            .submitted_configure_scale_up_fabric_manager_v2_requests()
            .await
            .is_empty()
    );

    let status_requests = env
        .rms_sim
        .submitted_get_configure_switch_certificate_job_status_requests()
        .await;

    assert_eq!(status_requests.len(), 4);

    assert!(
        status_requests
            .iter()
            .all(|request| { request.job_id == "configure-switch-certificate-job" })
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_requires_nvos_credentials_before_rotation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, rack_id, switch_ids) =
        create_configure_nmx_cluster_test_rack(&pool, TestEnvOverrides::default()).await?;

    let switch_id = switch_ids
        .first()
        .ok_or_else(|| eyre::eyre!("expected at least one switch fixture"))?;

    let switch = db_switch::find_by_id(&pool, switch_id)
        .await?
        .ok_or_else(|| eyre::eyre!("expected switch {}", switch_id))?;

    let bmc_mac_address = switch
        .bmc_mac_address
        .ok_or_else(|| eyre::eyre!("expected switch {} to have a BMC MAC", switch_id))?;

    env.api
        .credential_manager()
        .delete_credentials(&CredentialKey::SwitchNvosAdmin { bmc_mac_address })
        .await
        .map_err(eyre::Report::from)?;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Error { ref cause, .. } if cause.contains("missing NVOS credentials")
    ));

    assert!(
        env.rms_sim
            .submitted_configure_switch_certificate_requests()
            .await
            .is_empty()
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_dual_port_certificates_match_v2_endpoints(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, rack_id, switch_ids) =
        create_configure_nmx_cluster_test_rack(&pool, TestEnvOverrides::default()).await?;

    let [secondary_switch_id, primary_switch_id] = switch_ids.as_slice() else {
        return Err(eyre::eyre!("expected exactly two switch fixtures").into());
    };

    let mut txn = pool.txn_begin().await?;

    let expected = db_switch::find_switch_endpoints_by_ids(txn.as_mut(), &[*primary_switch_id])
        .await?
        .pop()
        .expect("seeded switch endpoint");

    let extra_nvos_mac = EXPECTED_SWITCH_NVOS_MAC_ADDRESS_POOL.allocate();

    // Add a second, non-primary NVOS port so the switch is dual-port. Ports live
    // in their own table; the seeded port stays the primary.
    sqlx::query(
        "INSERT INTO expected_switch_nvos_interfaces (mac_address, bmc_mac_address, is_primary)
         VALUES ($1, $2, false)",
    )
    .bind(extra_nvos_mac)
    .bind(expected.bmc_mac)
    .execute(txn.as_mut())
    .await?;

    let network_segments = db::network_segment::admin(txn.as_mut()).await?;

    db::machine_interface::create(
        txn.as_mut(),
        &network_segments,
        &extra_nvos_mac,
        false,
        AddressSelectionStrategy::NextAvailableIp,
        None,
    )
    .await?;

    txn.commit().await?;

    let topology_type = RackHardwareTopology::Gb200Nvl72r1C2g4Topology.to_string();

    queue_configure_nmx_cluster_v2_success(
        &env,
        &switch_ids,
        *secondary_switch_id,
        *primary_switch_id,
        &topology_type,
        true,
    )
    .await;

    run_configure_nmx_cluster_v2_workflow(&env, &rack_id, true).await?;

    let certificate_requests = env
        .rms_sim
        .submitted_configure_switch_certificate_requests()
        .await;

    let fabric_requests = env
        .rms_sim
        .submitted_configure_scale_up_fabric_manager_v2_requests()
        .await;

    assert_eq!(certificate_requests.len(), 2);
    assert_eq!(fabric_requests.len(), 1);

    assert_node_set_contains_switches(certificate_requests[0].nodes.as_ref(), &switch_ids);

    assert_node_set_contains_switches(
        certificate_requests[1].nodes.as_ref(),
        &[*primary_switch_id],
    );

    assert_node_set_contains_switches(fabric_requests[0].nodes.as_ref(), &switch_ids);

    let fabric_nodes = &fabric_requests[0].nodes.as_ref().expect("V2 nodes").nodes;

    for node in certificate_requests.iter().flat_map(|request| {
        request
            .nodes
            .as_ref()
            .expect("certificate nodes")
            .nodes
            .iter()
    }) {
        let certificate_interface = node
            .host_endpoint
            .as_ref()
            .and_then(|endpoint| endpoint.interface.as_ref())
            .expect("certificate NVOS interface");

        let fabric_node = fabric_nodes
            .iter()
            .find(|candidate| candidate.node_id == node.node_id)
            .expect("matching V2 node");

        let fabric_interface = fabric_node
            .host_endpoint
            .as_ref()
            .and_then(|endpoint| endpoint.interface.as_ref())
            .expect("V2 NVOS interface");

        assert_eq!(certificate_interface, fabric_interface);

        if node.node_id == primary_switch_id.to_string() {
            assert_eq!(
                certificate_interface.mac_address,
                expected.nvos_mac.expect("seeded NVOS MAC").to_string()
            );

            assert_eq!(
                certificate_interface.ip_address,
                expected.nvos_ip.expect("seeded NVOS IP").to_string()
            );

            assert_eq!(certificate_interface.host_name, expected.nvos_hostname);
        }
    }

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_requires_usable_nvos_endpoint_before_rotation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, rack_id, switch_ids) =
        create_configure_nmx_cluster_test_rack(&pool, TestEnvOverrides::default()).await?;

    let mut txn = pool.txn_begin().await?;

    sqlx::query(
        "DELETE FROM machine_interface_addresses WHERE interface_id IN (
        SELECT mi.id FROM machine_interfaces mi
        JOIN expected_switch_nvos_interfaces esi ON mi.mac_address = esi.mac_address
        JOIN switches s ON s.bmc_mac_address = esi.bmc_mac_address WHERE s.id = $1)",
    )
    .bind(switch_ids[0])
    .execute(txn.as_mut())
    .await?;

    txn.commit().await?;
    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(rack.controller_state.value, RackState::Error {
        certificate_failure: None,
        ref cause, recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
    } if cause.contains("no usable NVOS endpoint")));

    assert!(rack.config.maintenance_requested.is_none());

    assert!(
        env.rms_sim
            .submitted_configure_switch_certificate_requests()
            .await
            .is_empty()
    );

    assert!(
        env.rms_sim
            .submitted_configure_scale_up_fabric_manager_v2_requests()
            .await
            .is_empty()
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_certificate_submission_does_not_require_bmc_endpoint_data(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, rack_id, switch_ids) =
        create_configure_nmx_cluster_test_rack(&pool, TestEnvOverrides::default()).await?;

    let mut txn = pool.txn_begin().await?;
    let mut bmc_mac_addresses = Vec::with_capacity(switch_ids.len());

    for switch_id in &switch_ids {
        let switch = db_switch::find_by_id(txn.as_mut(), switch_id)
            .await?
            .ok_or_else(|| eyre::eyre!("expected switch {}", switch_id))?;

        let bmc_mac_address = switch
            .bmc_mac_address
            .ok_or_else(|| eyre::eyre!("expected switch {} to have a BMC MAC", switch_id))?;

        let bmc_interfaces =
            db::machine_interface::find_by_mac_address(txn.as_mut(), bmc_mac_address).await?;

        let bmc_interface = bmc_interfaces
            .first()
            .ok_or_else(|| eyre::eyre!("expected switch {} to have a BMC interface", switch_id))?;

        db::machine_interface_address::delete(txn.as_mut(), &bmc_interface.id).await?;
        bmc_mac_addresses.push(bmc_mac_address);
    }

    txn.commit().await?;

    for bmc_mac_address in bmc_mac_addresses {
        env.api
            .credential_manager()
            .delete_credentials(&CredentialKey::BmcCredentials {
                credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
            })
            .await
            .map_err(eyre::Report::from)?;
    }

    env.rms_sim
        .queue_configure_switch_certificate_response(Ok(rms::ConfigureSwitchCertificateResponse {
            response: Some(rms::NodeBatchResponse {
                status: rms::ReturnCode::Success as i32,
                job_id: "configure-switch-certificate-job".to_string(),
                ..Default::default()
            }),
            jobs: Vec::new(),
        }))
        .await;

    env.run_rack_controller_iteration().await;

    assert_persisted_switch_certificate_job(&env, &rack_id).await;

    let requests = env
        .rms_sim
        .submitted_configure_switch_certificate_requests()
        .await;

    let [request] = requests.as_slice() else {
        return Err(eyre::eyre!("expected exactly one certificate request").into());
    };

    assert_node_set_contains_switches(request.nodes.as_ref(), &switch_ids);

    assert_eq!(request.services, vec![rms::SwitchService::NvueApi as i32]);

    assert!(
        request
            .nodes
            .as_ref()
            .expect("certificate request should include nodes")
            .nodes
            .iter()
            .all(|node| node.bmc_endpoint.is_none())
    );

    assert!(
        env.rms_sim
            .submitted_configure_scale_up_fabric_manager_v2_requests()
            .await
            .is_empty()
    );

    Ok(())
}

#[sqlx_test]
async fn test_configure_nmx_cluster_unknown_profile_stops_before_certificate_submission(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_nmx_cluster_profile())),
            ..Default::default()
        },
    )
    .await;

    let rack_id = new_rack_id();
    let missing_profile_id = RackProfileId::new("RemovedNmxCluster");
    let mut txn = pool.acquire().await?;

    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&missing_profile_id),
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope {
                activities: vec![MaintenanceActivity::ConfigureNmxCluster],
                ..Default::default()
            }),
            ..Default::default()
        },
        None,
    )
    .await?;

    let start = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
            configure_nmx_cluster: ConfigureNmxClusterState::Start,
        },
    };

    crate::fixtures::rack::set_rack_controller_state(&mut txn, &rack_id, start).await?;

    drop(txn);

    attach_switches_with_nvos_credentials(&env, &rack_id, 2).await?;

    env.run_rack_controller_iteration().await;

    let rack = get_db_rack(&env.pool, &rack_id).await;

    assert!(matches!(
        rack.controller_state.value,
        RackState::Error { ref cause, .. } if cause.contains("rack profile is missing or unknown")
    ));

    assert!(
        env.rms_sim
            .submitted_configure_switch_certificate_requests()
            .await
            .is_empty()
    );

    assert!(
        env.rms_sim
            .submitted_configure_scale_up_fabric_manager_v2_requests()
            .await
            .is_empty()
    );

    Ok(())
}

/// Verifies that a rack persisted in a `ConfigureNmxCluster` sub-state this
/// version does not run transitions to `Error` rather than resuming, and that
/// `maintenance_requested` is cleared so the rack does not loop back into
/// maintenance.
#[sqlx_test]
async fn test_configure_nmx_cluster_retired_sub_state_transitions_to_error(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;

    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig {
            maintenance_requested: Some(MaintenanceScope::default()),
            ..Default::default()
        },
        None,
    )
    .await?;

    drop(txn);

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler_instance = RackStateHandler::default();

    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();

    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let retired_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
            configure_nmx_cluster: ConfigureNmxClusterState::WaitForFabricStatus,
        },
    };

    let outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &retired_state, &mut ctx)
        .await?;

    let StateHandlerOutcome::Transition { next_state, .. } = outcome else {
        panic!("expected a transition out of a retired sub-state");
    };

    let RackState::Error { cause, .. } = &next_state else {
        panic!("expected Error, got {next_state:?}");
    };

    assert!(
        cause.contains("WaitForFabricStatus"),
        "cause should name the retired sub-state, got {cause}"
    );

    assert!(
        rack.config.maintenance_requested.is_none(),
        "maintenance_requested should be cleared so the rack does not re-enter maintenance"
    );

    Ok(())
}

/// test_configure_nmx_cluster_transitions_to_completed verifies that
/// Maintenance::ConfigureNmxCluster transitions to Maintenance::Completed.
#[sqlx_test]
async fn test_configure_nmx_cluster_transitions_to_completed(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig::default(),
        None,
    )
    .await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let nmx_state = RackState::Maintenance {
        maintenance_state: RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PoweringOn,
            restart_machine_ids: None,
        },
    };
    let outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &nmx_state, &mut ctx)
        .await?;

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => {
            assert!(
                matches!(
                    next_state,
                    RackState::Maintenance {
                        maintenance_state: RackMaintenanceState::Completed,
                    }
                ),
                "ConfigureNmxCluster should transition to Completed, got {:?}",
                next_state
            );
        }
        other => panic!(
            "Expected Transition, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    Ok(())
}

/// test_ready_topology_changed_transitions_to_discovering verifies that
/// Ready with topology_changed=true transitions back to Discovering.
#[sqlx_test]
async fn test_ready_topology_changed_transitions_to_discovering(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig::default(),
        None,
    )
    .await?;

    let cfg = RackConfig {
        topology_changed: true,
        ..Default::default()
    };
    db_rack::update(&mut txn, &rack_id, &cfg).await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &RackState::Ready, &mut ctx)
        .await?;

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => {
            assert!(
                matches!(next_state, RackState::Discovering),
                "Ready with topology_changed should transition to Discovering, got {:?}",
                next_state
            );
        }
        other => panic!(
            "Expected Transition to Discovering, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    Ok(())
}

/// test_ready_reprovision_requested_transitions_to_maintenance verifies that
/// Ready with reprovision_requested=true transitions back to Maintenance.
#[sqlx_test]
async fn test_ready_reprovision_requested_transitions_to_maintenance(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig::default(),
        None,
    )
    .await?;

    let cfg = RackConfig {
        ingestion_in_progress: true,
        reprovision_requested: true,
        ..Default::default()
    };
    db_rack::update(&mut txn, &rack_id, &cfg).await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let mut outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &RackState::Ready, &mut ctx)
        .await?;
    if let Some(txn) = outcome.take_transaction() {
        txn.commit().await?;
    }
    assert!(
        !get_db_rack(&env.pool, &rack_id)
            .await
            .config
            .ingestion_in_progress
    );

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => {
            assert!(
                matches!(next_state, RackState::Maintenance { .. }),
                "Ready with reprovision_requested should transition to Maintenance, got {:?}",
                next_state
            );
        }
        other => panic!(
            "Expected Transition to Maintenance, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    Ok(())
}

/// test_validation_failed_transitions_to_error verifies that
/// Validation(Failed) transitions to Error state.
#[sqlx_test]
async fn test_validation_failed_transitions_to_error(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;

    let rack_id = new_rack_id();
    let mut txn = pool.acquire().await?;
    db_rack::create(
        &mut txn,
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig::default(),
        None,
    )
    .await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler_instance = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let failed_state = RackState::Validating {
        validating_state: RackValidationState::Failed {
            run_id: "test-run".to_string(),
        },
    };
    let outcome = handler_instance
        .handle_object_state(&rack_id, &mut rack, &failed_state, &mut ctx)
        .await?;

    assert!(
        matches!(outcome, StateHandlerOutcome::DoNothing { .. }),
        "Validation(Failed) should wait for intervention, got {:?}",
        std::mem::discriminant(&outcome)
    );

    Ok(())
}

async fn set_switch_state(
    txn: &mut sqlx::PgConnection,
    switch_id: &SwitchId,
    state: model::switch::SwitchControllerState,
) {
    sqlx::query("UPDATE switches SET controller_state = $1 WHERE id = $2")
        .bind(serde_json::to_value(state).unwrap())
        .bind(switch_id)
        .execute(txn)
        .await
        .expect("update switch controller_state");
}

async fn set_power_shelf_state(
    txn: &mut sqlx::PgConnection,
    power_shelf_id: &carbide_uuid::power_shelf::PowerShelfId,
    state: model::power_shelf::PowerShelfControllerState,
) {
    sqlx::query("UPDATE power_shelves SET controller_state = $1 WHERE id = $2")
        .bind(serde_json::to_value(state).unwrap())
        .bind(power_shelf_id)
        .execute(txn)
        .await
        .expect("update power_shelf controller_state");
}

async fn create_test_power_shelf(
    txn: &mut sqlx::PgConnection,
    rack_id: &RackId,
    seed: u8,
) -> carbide_uuid::power_shelf::PowerShelfId {
    use carbide_uuid::power_shelf::PowerShelfId;
    let mut bytes = [0u8; 16];
    bytes[0] = seed;
    let power_shelf_id = PowerShelfId::from(uuid::Uuid::from_bytes(bytes));
    let new_power_shelf = model::power_shelf::NewPowerShelf {
        id: power_shelf_id,
        config: model::power_shelf::PowerShelfConfig {
            name: format!("ps-{}", seed),
            capacity: Some(6000),
            voltage: Some(480),
        },
        bmc_mac_address: None,
        metadata: None,
        rack_id: Some(rack_id.clone()),
    };
    db::power_shelf::create(txn, &new_power_shelf)
        .await
        .expect("create power shelf");
    power_shelf_id
}

/// Ready rack moves to Error when one of its switches enters Error.
#[sqlx_test]
async fn test_ready_with_failed_switch_transitions_to_error(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;
    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;

    set_switch_state(
        pool.acquire().await?.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Error {
            cause: "synthetic switch failure".to_string(),
            resume_bring_up: false,
        },
    )
    .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let outcome = handler
        .handle_object_state(&rack_id, &mut rack, &RackState::Ready, &mut ctx)
        .await?;

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => match next_state {
            RackState::Error {
                certificate_failure: None,
                cause,
                recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
            } => {
                assert_eq!(
                    cause,
                    format!(
                        "component(s) reported terminal failure: 1 switch(es) in Error: [{switch_id}]"
                    )
                );
            }
            other => panic!("Expected Transition to Error, got {:?}", other),
        },
        other => panic!(
            "Expected Transition to Error, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    Ok(())
}

/// Ready rack moves to Error when an attached power shelf enters Error.
#[sqlx_test]
async fn test_ready_with_failed_power_shelf_transitions_to_error(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;

    let rack_id = new_rack_id();
    let power_shelf_id;
    {
        let mut txn = pool.txn_begin().await?;
        db_rack::create(
            txn.as_mut(),
            &rack_id,
            Some(&RackProfileId::new("Empty")),
            &RackConfig::default(),
            None,
        )
        .await?;
        power_shelf_id = create_test_power_shelf(txn.as_mut(), &rack_id, 0xa1).await;
        set_power_shelf_state(
            txn.as_mut(),
            &power_shelf_id,
            model::power_shelf::PowerShelfControllerState::Error {
                cause: "synthetic power shelf failure".to_string(),
            },
        )
        .await;
        let rack = get_db_rack(txn.as_mut(), &rack_id).await;
        let updated = db_rack::try_update_controller_state(
            txn.as_mut(),
            &rack_id,
            rack.controller_state.version,
            rack.controller_state.version.increment(),
            &RackState::Ready,
        )
        .await?;
        assert_eq!(updated, db::ConditionalWrite::Applied(()));
        txn.commit().await?;
    }

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let outcome = handler
        .handle_object_state(&rack_id, &mut rack, &RackState::Ready, &mut ctx)
        .await?;

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => match next_state {
            RackState::Error {
                certificate_failure: None,
                cause,
                recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
            } => {
                assert_eq!(
                    cause,
                    format!(
                        "component(s) reported terminal failure: 1 power shelf/shelves in Error: [{power_shelf_id}]"
                    )
                );
            }
            other => panic!("Expected Transition to Error, got {:?}", other),
        },
        other => panic!(
            "Expected Transition to Error, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    Ok(())
}

/// Ready rack with all healthy components stays in Ready.
#[sqlx_test]
async fn test_ready_with_all_healthy_components_waits(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;
    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;

    set_switch_state(
        pool.acquire().await?.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Ready,
    )
    .await;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let outcome = handler
        .handle_object_state(&rack_id, &mut rack, &RackState::Ready, &mut ctx)
        .await?;

    assert!(
        matches!(
            outcome,
            StateHandlerOutcome::Wait { .. } | StateHandlerOutcome::DoNothing { .. }
        ),
        "Ready with healthy components should wait, got {:?}",
        std::mem::discriminant(&outcome)
    );

    Ok(())
}

async fn check_public_rack_state(
    env: &TestEnv,
    rack_id: &RackId,
    expected: &RackState,
) -> Result<(), Box<dyn std::error::Error>> {
    let detail = env
        .api
        .get_rack(Request::new(rpc::forge::GetRackRequest {
            id: Some(rack_id.to_string()),
        }))
        .await?
        .into_inner();
    let list = env
        .api
        .get_rack(Request::new(rpc::forge::GetRackRequest { id: None }))
        .await?
        .into_inner();
    let by_ids = env
        .api
        .find_racks_by_ids(Request::new(rpc::forge::RacksByIdsRequest {
            rack_ids: vec![rack_id.clone()],
        }))
        .await?
        .into_inner();
    let listed = list
        .rack
        .iter()
        .find(|rack| rack.id.as_ref() == Some(rack_id))
        .unwrap();
    for rack in [&detail.rack[0], listed, &by_ids.racks[0]] {
        assert_eq!(rack.rack_state, expected.to_string());
        let lifecycle = rack.status.as_ref().unwrap().lifecycle.as_ref().unwrap();
        assert_eq!(
            serde_json::from_str::<RackState>(&lifecycle.state)?,
            *expected
        );
    }
    Ok(())
}

/// Refresh persisted failures as machines fail and recover, without rewriting unchanged state.
#[sqlx_test]
async fn test_component_error_refreshes_machine_failures(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::machine::{FailureCause, FailureDetails, FailureSource, ManagedHostState};

    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config_with_rack_profiles()),
    )
    .await;
    let (rack_id, host_a, host_b) = create_two_compute_rack(&env, &pool).await?;
    crate::fixtures::rack::set_rack_controller_state(
        pool.acquire().await?.as_mut(),
        &rack_id,
        RackState::Ready,
    )
    .await?;

    for (scenario, failed) in [
        ("first machine fails", [true, false]),
        ("second machine fails", [true, true]),
        ("unchanged failures", [true, true]),
        ("first machine recovers", [false, true]),
        ("all machines recover", [false, false]),
    ] {
        let previous = get_db_rack(env.db_reader().as_mut(), &rack_id).await;
        let mut failed_ids = Vec::new();
        for (host, failed) in [&host_a, &host_b].into_iter().zip(failed) {
            let id = host.host_snapshot.id;
            let state = if failed {
                failed_ids.push(id.to_string());
                ManagedHostState::Failed {
                    machine_id: id.into(),
                    retry_count: 0,
                    details: FailureDetails {
                        cause: FailureCause::MachineValidation {
                            err: "DcgmFullLong is failed".to_string(),
                        },
                        source: FailureSource::Scout,
                        failed_at: chrono::Utc::now(),
                    },
                }
            } else {
                ManagedHostState::Ready
            };
            db::machine::update_state(pool.acquire().await?.as_mut(), &id, &state).await?;
        }
        failed_ids.sort_unstable();
        let expected = if failed_ids.is_empty() {
            RackState::Ready
        } else {
            RackState::Error {
                cause: format!(
                    "component(s) reported terminal failure: {} machine(s) in Failed: [{}]",
                    failed_ids.len(),
                    failed_ids.join(", "),
                ),
                certificate_failure: None,
                recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
            }
        };

        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(env.db_reader().as_mut(), &rack_id).await;
        assert_eq!(rack.controller_state.value, expected, "{scenario}");
        assert_eq!(
            rack.controller_state.version == previous.controller_state.version,
            previous.controller_state.value == expected,
            "{scenario}: only changed failures should advance the state version",
        );
        check_public_rack_state(&env, &rack_id, &expected).await?;
    }

    Ok(())
}

/// Reconcile and reload both directions without changing an assigned machine.
#[sqlx_test]
async fn test_component_error_recovers_with_assigned_machine(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::machine::{InstanceState, ManagedHostState};
    use model::power_shelf::PowerShelfControllerState;
    use model::switch::{InitializingState, SwitchControllerState};

    let mut config = config_with_rack_profiles();
    config
        .rack_profiles
        .rack_profiles
        .get_mut("NVL72")
        .unwrap()
        .rack_capabilities
        .compute
        .count = 1;
    let env =
        create_test_env_with_overrides(pool.clone(), TestEnvOverrides::with_config(config)).await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("NVL72")),
        &RackConfig::default(),
        None,
    )
    .await?;
    let host = new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    )
    .await?;
    let switch_id = attach_switch_with_nvos_credentials(&env, &rack_id).await?;
    let mut conn = pool.acquire().await?;
    let power_shelf_id = create_test_power_shelf(conn.as_mut(), &rack_id, 0xa1).await;
    set_switch_state(conn.as_mut(), &switch_id, SwitchControllerState::Ready).await;
    set_power_shelf_state(
        conn.as_mut(),
        &power_shelf_id,
        PowerShelfControllerState::Ready,
    )
    .await;
    drop(conn);
    crate::fixtures::rack::set_rack_controller_state(
        pool.acquire().await?.as_mut(),
        &rack_id,
        RackState::Ready,
    )
    .await?;
    let assigned = ManagedHostState::Assigned {
        instance_state: InstanceState::Ready,
    };
    db::machine::advance(
        &host.host_snapshot,
        pool.acquire().await?.as_mut(),
        &assigned,
        None,
    )
    .await?;

    sqlx::query("UPDATE racks SET controller_state = $1 WHERE id = $2")
        .bind(sqlx::types::Json(serde_json::json!({
            "state": "error",
            "cause": "prior component failure"
        })))
        .bind(&rack_id)
        .execute(&pool)
        .await?;
    env.run_rack_controller_iteration().await;
    assert_eq!(
        get_db_rack(&env.pool, &rack_id)
            .await
            .controller_state
            .value,
        RackState::Ready,
        "a persisted legacy error must recover while the machine remains assigned"
    );

    for (scenario, fail_switch) in [("switch", true), ("power shelf", false)] {
        let mut conn = pool.acquire().await?;
        set_switch_state(conn.as_mut(), &switch_id, SwitchControllerState::Ready).await;
        if fail_switch {
            set_switch_state(
                conn.as_mut(),
                &switch_id,
                SwitchControllerState::Error {
                    cause: "synthetic failure".to_string(),
                    resume_bring_up: false,
                },
            )
            .await;
        } else {
            set_power_shelf_state(
                conn.as_mut(),
                &power_shelf_id,
                PowerShelfControllerState::Error {
                    cause: "synthetic failure".to_string(),
                },
            )
            .await;
        }
        drop(conn);
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert!(
            matches!(rack.controller_state.value, RackState::Error {
            recovery_policy: RackErrorRecoveryPolicy::ComponentsReady, ref cause, ..
        } if cause.contains(scenario)),
            "{scenario}: persist the component failure"
        );

        check_public_rack_state(&env, &rack_id, &rack.controller_state.value).await?;
        let history = env
            .api
            .find_rack_state_histories(Request::new(rpc::forge::RackStateHistoriesRequest {
                rack_ids: vec![rack_id.clone()],
            }))
            .await?
            .into_inner();
        assert!(
            history.histories[&rack_id.to_string()]
                .records
                .iter()
                .any(|record| {
                    matches!(
                        serde_json::from_str::<RackState>(&record.state).unwrap(),
                        RackState::Error {
                            recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
                            ..
                        }
                    )
                })
        );

        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert!(
            matches!(rack.controller_state.value, RackState::Error { .. }),
            "{scenario}: an active failure must prevent recovery"
        );

        // Recovery must check the whole rack, not just the original failing device.
        let mut conn = pool.acquire().await?;
        if fail_switch {
            set_switch_state(conn.as_mut(), &switch_id, SwitchControllerState::Ready).await;
            set_power_shelf_state(
                conn.as_mut(),
                &power_shelf_id,
                PowerShelfControllerState::Error {
                    cause: "another failure".to_string(),
                },
            )
            .await;
        } else {
            set_power_shelf_state(
                conn.as_mut(),
                &power_shelf_id,
                PowerShelfControllerState::Ready,
            )
            .await;
            set_switch_state(
                conn.as_mut(),
                &switch_id,
                SwitchControllerState::Error {
                    cause: "another failure".to_string(),
                    resume_bring_up: false,
                },
            )
            .await;
        }
        drop(conn);
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert!(
            matches!(rack.controller_state.value, RackState::Error { .. }),
            "{scenario}: another component failure must prevent recovery"
        );

        let mut conn = pool.acquire().await?;
        set_switch_state(
            conn.as_mut(),
            &switch_id,
            SwitchControllerState::Initializing {
                initializing_state: InitializingState::WaitForOsMachineInterface,
            },
        )
        .await;
        set_power_shelf_state(
            conn.as_mut(),
            &power_shelf_id,
            PowerShelfControllerState::Ready,
        )
        .await;
        drop(conn);
        if fail_switch {
            let failed = ManagedHostState::Failed {
                machine_id: host.host_snapshot.id.into(),
                retry_count: 0,
                details: model::machine::FailureDetails {
                    cause: model::machine::FailureCause::UnhandledState {
                        err: "synthetic failure".to_string(),
                    },
                    source: model::machine::FailureSource::StateMachine,
                    failed_at: chrono::Utc::now(),
                },
            };
            let mut conn = pool.acquire().await?;
            let machine = db::machine::find_one(
                conn.as_mut(),
                &host.host_snapshot.id,
                model::machine::machine_search_config::MachineSearchConfig::default(),
            )
            .await?
            .unwrap();
            db::machine::advance(&machine, conn.as_mut(), &failed, None).await?;
            drop(conn);
            env.run_rack_controller_iteration().await;
            assert!(
                matches!(
                    get_db_rack(&env.pool, &rack_id)
                        .await
                        .controller_state
                        .value,
                    RackState::Error { .. }
                ),
                "a failed machine must prevent recovery"
            );
            let mut conn = pool.acquire().await?;
            let machine = db::machine::find_one(
                conn.as_mut(),
                &host.host_snapshot.id,
                model::machine::machine_search_config::MachineSearchConfig::default(),
            )
            .await?
            .unwrap();
            db::machine::advance(&machine, conn.as_mut(), &assigned, None).await?;
        }
        env.run_rack_controller_iteration().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert_eq!(
            rack.controller_state.value,
            RackState::Ready,
            "{scenario}: no terminal failure remains, even while a switch initializes"
        );
        check_public_rack_state(&env, &rack_id, &RackState::Ready).await?;
        let machine = db::machine::find_one(
            &env.pool,
            &host.host_snapshot.id,
            model::machine::machine_search_config::MachineSearchConfig::default(),
        )
        .await?
        .unwrap();
        assert_eq!(
            machine.state.value, assigned,
            "{scenario}: preserve the assigned workload state"
        );
        env.run_rack_controller_iteration().await;
        assert_eq!(
            get_db_rack(&env.pool, &rack_id)
                .await
                .controller_state
                .value,
            RackState::Ready,
            "{scenario}: the same recovery condition must keep the rack Ready"
        );
    }
    Ok(())
}

/// An empty rack has no terminal failure blocking automatic error recovery.
#[sqlx_test]
async fn test_empty_rack_error_recovers(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config_with_rack_profiles()),
    )
    .await;
    let rack_id = new_rack_id();
    db_rack::create(
        pool.acquire().await?.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("Empty")),
        &RackConfig::default(),
        None,
    )
    .await?;
    crate::fixtures::rack::set_rack_controller_state(
        pool.acquire().await?.as_mut(),
        &rack_id,
        RackState::Error {
            certificate_failure: None,
            cause: "prior failure".to_string(),
            recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
        },
    )
    .await?;
    env.run_rack_controller_iteration().await;
    assert_eq!(
        get_db_rack(&env.pool, &rack_id)
            .await
            .controller_state
            .value,
        RackState::Ready,
    );
    Ok(())
}

/// Rack in Error transitions back to Ready once every component is Ready.
#[sqlx_test]
async fn test_error_recovers_to_ready_when_all_components_ready(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(pool.clone(), TestEnvOverrides::default()).await;
    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;

    set_switch_state(
        pool.acquire().await?.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Ready,
    )
    .await;
    crate::fixtures::rack::set_rack_controller_state(
        pool.acquire().await?.as_mut(),
        &rack_id,
        RackState::Error {
            certificate_failure: None,
            cause: "synthetic prior failure".to_string(),
            recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
        },
    )
    .await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let error_state = rack.controller_state.value.clone();

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let outcome = handler
        .handle_object_state(&rack_id, &mut rack, &error_state, &mut ctx)
        .await?;

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => {
            assert!(
                matches!(next_state, RackState::Ready),
                "Error with all-Ready components should transition to Ready, got {:?}",
                next_state
            );
        }
        other => panic!(
            "Expected Transition to Ready, got {:?}",
            std::mem::discriminant(&other)
        ),
    }

    Ok(())
}

/// Initializing components do not block recovery when no terminal failure remains.
#[sqlx_test]
async fn test_error_recovers_while_switch_initializes(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, switch_id) = create_ready_rack_with_switch(&env, &pool).await?;

    set_switch_state(
        pool.acquire().await?.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Initializing {
            initializing_state: model::switch::InitializingState::WaitForOsMachineInterface,
        },
    )
    .await;
    crate::fixtures::rack::set_rack_controller_state(
        pool.acquire().await?.as_mut(),
        &rack_id,
        RackState::Error {
            certificate_failure: None,
            cause: "synthetic prior failure".to_string(),
            recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
        },
    )
    .await?;

    let mut rack = get_db_rack(&env.pool, &rack_id).await;
    let error_state = rack.controller_state.value.clone();

    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let (outcome, logs) = capture_logs_async(handler.handle_object_state(
        &rack_id,
        &mut rack,
        &error_state,
        &mut ctx,
    ))
    .await;
    let outcome = outcome?;

    assert!(
        matches!(
            outcome,
            StateHandlerOutcome::Transition {
                next_state: RackState::Ready,
                ..
            }
        ),
        "Error without terminal failures should recover, got {:?}",
        std::mem::discriminant(&outcome)
    );
    assert_no_warn_or_error_logs(&logs);

    Ok(())
}

/// Asserts a steady-state iteration emitted nothing at WARN or ERROR from the
/// rack controller, so a persisted failure is not re-reported every controller
/// iteration. Other targets are ignored, such as SQLx's slow-statement WARN.
fn assert_no_warn_or_error_logs(logs: &[CapturedLog]) {
    let loud: Vec<_> = logs
        .iter()
        .filter(|log| log.target.split("::").next() == Some("carbide_rack_controller"))
        .filter(|log| matches!(log.level, tracing::Level::WARN | tracing::Level::ERROR))
        .collect();
    assert!(loud.is_empty(), "unexpected WARN/ERROR logs: {loud:?}");
}

/// Asserts the transition into Error logged its cause exactly once at WARN.
fn assert_logged_error_transition(logs: &[CapturedLog], cause: &str) {
    let transitions: Vec<_> = logs
        .iter()
        .filter(|log| log.message == "Rack maintenance failed, transitioning to Error")
        .collect();
    assert_eq!(transitions.len(), 1, "{logs:?}");
    assert_eq!(transitions[0].level, tracing::Level::WARN);
    assert_eq!(transitions[0].field("cause"), Some(cause));
}

async fn get_db_rack(db: impl DbReader<'_>, rack_id: &RackId) -> Box<Rack> {
    Box::new(
        db_rack::find_by(db, ObjectColumnFilter::One(db_rack::IdColumn, rack_id))
            .await
            .unwrap()
            .pop()
            .unwrap(),
    )
}

async fn run_rack_handler_and_apply_writes(
    env: &TestEnv,
    pool: &sqlx::PgPool,
    rack_id: &RackId,
    controller_state: RackState,
) -> Result<Box<Rack>, Box<dyn std::error::Error>> {
    let mut rack = get_db_rack(&env.pool, rack_id).await;
    let handler = RackStateHandler::default();
    let mut services = env.rack_state_handler_services();
    let mut metrics = RackMetrics::default();
    let mut db_writes = DbWriteBatch::default();
    let mut ctx = StateHandlerContext::<RackStateHandlerContextObjects> {
        deadline: tokio::time::Instant::now()
            + state_controller::config::IterationConfig::default().max_object_handling_time,
        services: &mut services,
        metrics: &mut metrics,
        pending_db_writes: &mut db_writes,
    };

    let mut outcome = handler
        .handle_object_state(rack_id, &mut rack, &controller_state, &mut ctx)
        .await?;
    let mut txn = match outcome.take_transaction() {
        Some(txn) => txn,
        None => pool.txn_begin().await?,
    };
    db_writes.apply_all(&mut txn).await?;
    txn.commit().await?;

    Ok(rack)
}

#[sqlx_test]
async fn test_ingestion_restart_releases_removed_saved_targets(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    Box::pin(ingestion_restart_removed_targets_workflow(pool)).await
}

async fn ingestion_restart_removed_targets_workflow(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    for (case, remove_all) in [("one target removed", false), ("all targets removed", true)] {
        let (rack_id, removed, remaining) = Box::pin(create_two_compute_rack(&env, &pool)).await?;
        db_rack::update(
            pool.acquire().await?.as_mut(),
            &rack_id,
            &RackConfig {
                ingestion_in_progress: true,
                ..Default::default()
            },
        )
        .await?;
        crate::fixtures::rack::set_rack_controller_state(
            pool.acquire().await?.as_mut(),
            &rack_id,
            RackState::Maintenance {
                maintenance_state: RackMaintenanceState::PowerSequence {
                    rack_power: RackPowerState::PowerReset,
                    restart_machine_ids: None,
                },
            },
        )
        .await?;
        env.run_rack_controller_iteration().await;
        let saved = get_db_rack(&env.pool, &rack_id).await;
        assert!(
            matches!(
                &saved.controller_state.value,
                RackState::Maintenance {
                    maintenance_state: RackMaintenanceState::PowerSequence {
                        restart_machine_ids: Some(ids), ..
                    }
                } if ids.len() == 2 && ids.contains(&removed.host_snapshot.id)
                    && ids.contains(&remaining.host_snapshot.id)
            ),
            "{case}"
        );
        let original_request =
            db::machine::find_one(&pool, &remaining.host_snapshot.id, Default::default())
                .await?
                .unwrap()
                .machine_maintenance_requested
                .unwrap();

        let arrival = Box::pin(new_host(
            &env,
            ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
                rack_id: Some(rack_id.clone()),
                ..Default::default()
            }),
        ))
        .await?;
        // Exercise actual deletion, not just an incomplete machine snapshot.
        db::machine::force_cleanup(
            pool.acquire().await?.as_mut(),
            &removed.host_snapshot.id.into(),
        )
        .await?;
        env.run_rack_controller_iteration().await;
        let waiting = get_db_rack(&env.pool, &rack_id).await;
        assert_eq!(
            waiting.controller_state.value, saved.controller_state.value,
            "{case}"
        );
        assert_eq!(
            waiting.controller_state.version, saved.controller_state.version,
            "{case}"
        );
        let remaining_machine =
            db::machine::find_one(&pool, &remaining.host_snapshot.id, Default::default())
                .await?
                .unwrap();
        assert_eq!(
            remaining_machine.machine_maintenance_requested,
            Some(original_request.clone()),
            "{case}"
        );

        if remove_all {
            // Also cover a target moved out of this rack, leaving no live targets.
            sqlx::query("UPDATE machines SET rack_id = NULL WHERE id = $1")
                .bind(remaining.host_snapshot.id)
                .execute(&pool)
                .await?;
        } else {
            assert_eq!(
                db::machine::clear_machine_maintenance_requested(
                    pool.acquire().await?.as_mut(),
                    remaining.host_snapshot.id,
                    &original_request,
                )
                .await?,
                db::ConditionalWrite::Applied(()),
                "{case}"
            );
            env.api
                .reboot_completed(tonic::Request::new(
                    rpc::forge::MachineRebootCompletedRequest {
                        machine_id: Some(remaining.host_snapshot.id.into()),
                    },
                ))
                .await?;
        }
        env.run_rack_controller_iteration_no_requeue().await;
        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert!(
            matches!(
                rack.controller_state.value,
                RackState::Maintenance {
                    maintenance_state: RackMaintenanceState::ConfigureNmxCluster { .. }
                }
            ),
            "{case}"
        );
        let arrival = db::machine::find_one(&pool, &arrival.host_snapshot.id, Default::default())
            .await?
            .unwrap();
        assert!(arrival.machine_maintenance_requested.is_none(), "{case}");
    }
    Ok(())
}

#[sqlx_test]
async fn test_ingestion_restart_uses_only_eligible_saved_targets(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    Box::pin(ingestion_restart_saved_targets_workflow(pool)).await
}

async fn ingestion_restart_saved_targets_workflow(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            config: Some(Box::new(config_with_rack_profiles())),
            ..Default::default()
        },
    )
    .await;
    let (rack_id, ready, off) = Box::pin(create_two_compute_rack(&env, &pool)).await?;
    set_machine_power_states(
        &pool,
        &off.host_snapshot.id,
        model::power_manager::PowerState::Off,
        model::power_manager::PowerState::On,
    )
    .await?;
    let assigned = Box::pin(new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    ))
    .await?;
    db::machine::update_state(
        pool.acquire().await?.as_mut(),
        &assigned.host_snapshot.id,
        &model::machine::ManagedHostState::Assigned {
            instance_state: model::machine::InstanceState::Ready,
        },
    )
    .await?;
    db_rack::update(
        pool.acquire().await?.as_mut(),
        &rack_id,
        &RackConfig {
            ingestion_in_progress: true,
            ..Default::default()
        },
    )
    .await?;
    crate::fixtures::rack::set_rack_controller_state(
        pool.acquire().await?.as_mut(),
        &rack_id,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: None,
            },
        },
    )
    .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: Some(vec![ready.host_snapshot.id])
            }
        }
    );
    let target = db::machine::find_one(&pool, &ready.host_snapshot.id, Default::default())
        .await?
        .unwrap();
    let request = target.machine_maintenance_requested.unwrap();
    match db::machine::clear_machine_maintenance_requested(
        pool.acquire().await?.as_mut(),
        ready.host_snapshot.id,
        &request,
    )
    .await?
    {
        db::ConditionalWrite::Applied(()) | db::ConditionalWrite::NotApplied(_) => {}
    }
    env.api
        .reboot_completed(tonic::Request::new(
            rpc::forge::MachineRebootCompletedRequest {
                machine_id: Some(ready.host_snapshot.id.into()),
            },
        ))
        .await?;
    let arrival = Box::pin(new_host(
        &env,
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        }),
    ))
    .await?;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert!(matches!(
        rack.controller_state.value,
        RackState::Maintenance {
            maintenance_state: RackMaintenanceState::ConfigureNmxCluster { .. }
        }
    ));
    for host in [
        off.host_snapshot.id,
        assigned.host_snapshot.id,
        arrival.host_snapshot.id,
    ] {
        let machine = db::machine::find_one(&pool, &host, Default::default())
            .await?
            .unwrap();
        assert!(machine.machine_maintenance_requested.is_none());
    }
    Ok(())
}
