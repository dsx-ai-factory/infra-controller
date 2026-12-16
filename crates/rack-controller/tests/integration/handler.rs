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

use carbide_instrument::testing::{CapturedLog, capture_logs_async};
use carbide_rack_controller::context::RackStateHandlerContextObjects;
use carbide_rack_controller::handler::RackStateHandler;
use carbide_rack_controller::metrics::RackMetrics;
use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
use carbide_test_harness::test_support::fixture_config::{
    FixtureDefault as _, ManagedHostConfigExt as _,
};
use carbide_test_harness::test_support::switch::attach_switches_with_nvos_credentials as attach_switches;
use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
use carbide_uuid::rack::{RackId, RackProfileId};
use carbide_uuid::switch::SwitchId;
use db::db_read::DbReader;
use db::{
    ObjectColumnFilter, TransactionVending as _, expected_rack as db_expected_rack, rack as db_rack,
};
use health_report::HealthAlertClassification;
use model::expected_machine::ExpectedMachineData;
use model::expected_rack::ExpectedRack;
use model::machine::LoadSnapshotOptions;
use model::rack::{Rack, RackConfig, RackErrorRecoveryPolicy, RackMaintenanceState, RackState};
use model::rack_type::{
    RackCapabilitiesSet, RackCapabilityCompute, RackCapabilityPowerShelf, RackCapabilitySwitch,
    RackHardwareClass, RackHardwareTopology, RackHardwareType, RackProductFamily, RackProfile,
    RackProfileConfig,
};
use model::test_support::ManagedHostConfig;
use rpc::forge::forge_server::Forge;
use state_controller::db_write_batch::DbWriteBatch;
use state_controller::state_handler::{StateHandler, StateHandlerContext, StateHandlerOutcome};
use tonic::Request;

use crate::env::{TestEnv, TestEnvOverrides, create_test_env_with_overrides, get_config, new_host};
use crate::fixtures::switch::expected_switch_configs;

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
            assert_eq!(rack.controller_state.value, RackState::Ready);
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
    assert_eq!(rack.controller_state.value, RackState::Ready);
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
/// alone control the transition to Ready.
#[sqlx_test]
async fn test_discovery_ignores_compute_and_power_shelf_counts(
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

    // The switch is present but still in its initial state.
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, RackState::Discovering);
    assert!(matches!(
        rack.controller_state_outcome,
        Some(model::controller_outcome::PersistentStateHandlerOutcome::Wait { ref reason, .. })
            if reason == "waiting for switches ready: switch=0/1"
    ));

    set_switch_state(
        pool.acquire().await?.as_mut(),
        &switch_id,
        model::switch::SwitchControllerState::Ready,
    )
    .await;
    env.run_rack_controller_iteration().await;
    let rack = get_db_rack(&env.pool, &rack_id).await;
    assert_eq!(rack.controller_state.value, RackState::Ready);
    let report = &rack.health_reports.merges["rack-component-inventory"];
    assert_eq!(
        report
            .alerts
            .iter()
            .map(|alert| alert.target.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("compute"), Some("power_shelf")]
    );
    Ok(())
}

/// A rack persisted mid-workflow by an earlier release returns to Ready, since
/// its NVLink Domain owns maintenance and validation. Its request and the
/// termination latch, which blocks leaving Maintenance, are cleared.
#[sqlx_test]
async fn test_retired_rack_workflow_returns_to_ready(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides::with_config(config_with_rack_profiles()),
    )
    .await;
    for (retired, latched) in [
        (
            RackState::Maintenance {
                maintenance_state: RackMaintenanceState::Completed,
            },
            true,
        ),
        (
            RackState::Validating {
                validating_state: model::rack::RackValidationState::Pending,
            },
            false,
        ),
    ] {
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
            retired.clone(),
        )
        .await?;
        db_rack::update(
            pool.acquire().await?.as_mut(),
            &rack_id,
            &RackConfig {
                maintenance_requested: Some(Default::default()),
                maintenance_termination_requested: latched,
                ingestion_in_progress: true,
                ..Default::default()
            },
        )
        .await?;

        env.run_rack_controller_iteration().await;

        let rack = get_db_rack(&env.pool, &rack_id).await;
        assert_eq!(rack.controller_state.value, RackState::Ready, "{retired}");
        assert!(rack.config.maintenance_requested.is_none(), "{retired}");
        assert!(!rack.config.maintenance_termination_requested, "{retired}");
        assert!(!rack.config.ingestion_in_progress, "{retired}");
    }
    Ok(())
}

/// A rack in Discovering whose profile needs no switches transitions to Ready.
#[sqlx_test]
async fn test_discovering_empty_rack_transitions_to_ready(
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

    match outcome {
        StateHandlerOutcome::Transition { next_state, .. } => {
            assert_eq!(next_state, RackState::Ready);
        }
        other => panic!(
            "Expected Transition to Ready, got {:?}",
            std::mem::discriminant(&other)
        ),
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
