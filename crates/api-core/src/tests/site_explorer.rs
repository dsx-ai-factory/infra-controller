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
use std::str::FromStr;
use std::sync::Arc;

use carbide_instrument::testing::MetricsCapture;
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_site_explorer::MachineCreator;
use carbide_site_explorer::config::SiteExplorerConfig;
use common::api_fixtures::TestEnv;
use db::{
    TransactionVending as _, {self},
};
use ipnetwork::IpNetwork;
use mac_address::MacAddress;
use model::bmc_suppression::{BmcSuppressionSource, BmcSuppressionSubsystem, NewBmcSuppression};
use model::hardware_info::HardwareInfo;
use model::machine::{MachineInterfaceSnapshot, ManagedHostStateSnapshot};
use model::machine_boot_interface::MachineBootInterfaceTarget;
use model::machine_interface::InterfaceType;
use model::machine_interface_address::InterfaceAssociationType;
use model::site_explorer::{
    Chassis, ComputerSystem, EndpointExplorationError, EndpointExplorationReport, EndpointType,
    ExploredDpu, ExploredEndpoint, ExploredManagedHost, MachineSetupStatus, Manager, PCIeDevice,
    ServiceRoot,
};
use model::test_support::{DpuConfig, HardwareInfoTemplate, ManagedHostConfig};
use rpc::forge::forge_server::Forge;
use rpc::{DiscoveryData, DiscoveryInfo, MachineDiscoveryInfo};
use sqlx::PgPool;
use tonic::Request;

use crate::sqlx_test;
use crate::test_support::fixture_config::{FixtureDefault as _, ManagedHostConfigExt as _};
use crate::tests::common;
use crate::tests::common::api_fixtures;
use crate::tests::common::api_fixtures::TestEnvOverrides;
use crate::tests::common::api_fixtures::network_segment::{
    FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY, FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY,
    create_host_inband_network_segment,
};
use crate::tests::common::api_fixtures::site_explorer::MockExploredHost;
use crate::tests::common::rpc_builder::DhcpDiscovery;

#[sqlx_test]
async fn mlx_inventory_loads_bf4_dpu_by_chassis_serial(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env =
        api_fixtures::create_test_env_with_overrides(pool, TestEnvOverrides::no_network_segments())
            .await;
    let host_ip: IpAddr = "192.0.2.20".parse()?;
    let dpu_ip: IpAddr = "192.0.2.50".parse()?;
    let serial = "BF4-CARD-123";
    let host = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        systems: vec![ComputerSystem {
            id: "Host".to_string(),
            pcie_devices: vec![PCIeDevice {
                description: None,
                firmware_version: None,
                gpu_vendor: None,
                id: Some("PCIe.Slot.1".to_string()),
                manufacturer: Some("Nvidia".to_string()),
                name: None,
                part_number: Some("900-9D4B4-CWAA-TSA".to_string()),
                serial_number: Some(serial.to_string()),
                status: None,
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let dpu = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        systems: vec![ComputerSystem {
            id: "BlueField_0".to_string(),
            serial_number: None,
            ..Default::default()
        }],
        chassis: vec![
            Chassis {
                id: "component".to_string(),
                serial_number: Some("unrelated-component".to_string()),
                ..Default::default()
            },
            Chassis {
                id: "BlueField_BMC_0".to_string(),
                serial_number: Some(serial.to_string()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert(host_ip, &host, false, &mut txn).await?;
    db::explored_endpoints::insert(dpu_ip, &dpu, false, &mut txn).await?;
    txn.commit().await?;

    for (scenario, host_ids) in [
        ("host page", vec![host_ip.to_string()]),
        (
            "mixed host and DPU page",
            vec![host_ip.to_string(), dpu_ip.to_string()],
        ),
    ] {
        let response = env
            .api
            .find_explored_mlx_devices_by_ids(Request::new(
                rpc::site_explorer::ExploredMlxDevicesByIdsRequest { host_ids },
            ))
            .await?
            .into_inner();
        let [device] = response.devices.as_slice() else {
            panic!(
                "{scenario}: expected one BF4 device, got {:?}",
                response.devices
            );
        };
        assert_eq!(device.host_bmc_ip, host_ip.to_string(), "{scenario}");
        assert_eq!(device.serial_number.as_deref(), Some(serial), "{scenario}");
        assert_eq!(device.dpu_bmc_ip, Some(dpu_ip.to_string()), "{scenario}");
        assert_eq!(device.nic_mode, None, "{scenario}");
    }

    let mut duplicate_claim = dpu;
    duplicate_claim.systems[0].serial_number = Some(serial.to_string());
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert("192.0.2.51".parse()?, &duplicate_claim, false, &mut txn)
        .await?;
    txn.commit().await?;
    let response = env
        .api
        .find_explored_mlx_devices_by_ids(Request::new(
            rpc::site_explorer::ExploredMlxDevicesByIdsRequest {
                host_ids: vec![host_ip.to_string(), dpu_ip.to_string()],
            },
        ))
        .await?
        .into_inner();
    let [device] = response.devices.as_slice() else {
        panic!("expected one BF4 device, got {:?}", response.devices);
    };
    assert_eq!(device.dpu_bmc_ip, None);
    assert_eq!(device.nic_mode, None);
    Ok(())
}

// Test that discover_machines will reject request of machine that was not created by site-explorer when create_machines = true
#[sqlx_test]
async fn test_disable_machine_creation_outside_site_explorer(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = common::api_fixtures::get_config();
    config.site_explorer = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        explorations_per_run: 2,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        create_power_shelves: Arc::new(true.into()),
        power_shelves_created_per_run: 1,
        create_switches: Arc::new(true.into()),
        switches_created_per_run: 1,
        ..Default::default()
    };
    let env = common::api_fixtures::create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config),
    )
    .await;
    let host_config = env.managed_host_config();

    let hardware_info = HardwareInfo::from(&host_config);
    let discovery_info = DiscoveryInfo::try_from(hardware_info.clone()).unwrap();
    let oob_mac = MacAddress::from_str("a0:88:c2:08:80:95")?;
    let response = env
        .api
        .discover_dhcp(
            DhcpDiscovery::builder(oob_mac, "192.0.1.1")
                .vendor_string("NVIDIA/OOB")
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();

    assert!(response.machine_interface_id.is_some());

    let _dm_response = env
        .api
        .discover_machine(Request::new(MachineDiscoveryInfo {
            machine_interface_id: response.machine_interface_id,
            discovery_data: Some(DiscoveryData::Info(discovery_info)),
            create_machine: true,
            ..Default::default()
        }))
        .await;

    // assert!(dm_response.is_err_and(|e| e.message().contains("was not discovered by site-explore")));

    Ok(())
}

/// The admin address reconcile runs in its own transaction after the
/// managed-host commit. When its network config bump loses to a concurrent
/// writer, it re-reads the winning config and swaps again: the row repairs
/// commit, the winning config is republished under the next version, the
/// explorer iteration still succeeds, no failure is counted, and the host BMC is
/// not flagged for exploration.
#[sqlx_test]
async fn admin_address_reconciliation_republishes_a_config_changed_under_it(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = api_fixtures::create_test_env(pool).await;
    let host_config = ManagedHostConfig::default();
    let mh = api_fixtures::create_managed_host_with_config(&env, host_config).await;
    let host_id = mh.host().id;
    let host_bmc_ip = host_bmc_ip(&env, &mh).await?;

    let mut txn = env.pool.txn_begin().await?;
    let interfaces = db::machine_interface::find_by_machine_ids(&mut txn, &[host_id]).await?;
    let primary = interfaces[&host_id]
        .iter()
        .find(|interface| interface.primary_interface)
        .unwrap();
    assert_eq!(primary.attached_dpu_machine_id, Some(mh.dpu().id));
    assert!(!primary.addresses.is_empty());

    // Leave the existing host needing an admin address and DNS metadata repair.
    sqlx::query("DELETE FROM machine_interface_addresses WHERE interface_id = $1")
        .bind(primary.id)
        .execute(&mut *txn)
        .await?;
    sqlx::query(
        "UPDATE machine_interfaces SET hostname = 'needs-reconciliation', domain_id = NULL
         WHERE id = $1",
    )
    .bind(primary.id)
    .execute(&mut *txn)
    .await?;
    let before = db::machine_interface::find_one(&mut *txn, primary.id).await?;
    assert!(before.addresses.is_empty());
    db::explored_endpoints::request_exploration_for_addresses(&[host_bmc_ip], txn.as_mut()).await?;
    txn.commit().await?;

    let mut writer = env.db_txn().await;
    let writer_pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM machines WHERE id = $1 FOR UPDATE")
            .bind(host_id)
            .fetch_one(&mut *writer)
            .await?;
    let network_config = db::machine::get_network_config(&mut *writer, &host_id).await?;
    let mut winning_config = network_config.value.clone();
    winning_config.use_admin_network = Some(!winning_config.use_admin_network.unwrap_or(true));

    let metrics = MetricsCapture::for_registry(env.test_meter.registry());
    // Keep the exploration future on the heap so this test fits within
    // libtest's default thread stack.
    let reconcile = Box::pin(env.site_explorer.run_single_iteration());
    let competing_write = async {
        // Reconciliation has repaired the address rows and read the old version.
        // Change the config before releasing the machine row it needs to update.
        common::postgres::wait_for_blocked_query(
            &env.pool,
            writer_pid,
            "UPDATE machines SET network_config_version",
        )
        .await;
        assert_eq!(
            db::machine::try_update_network_config(
                &mut writer,
                &host_id,
                network_config.version,
                &winning_config,
            )
            .await
            .unwrap(),
            db::ConditionalWrite::Applied(())
        );
        let winning_version = db::machine::get_network_config(&mut *writer, &host_id)
            .await
            .unwrap()
            .version;
        writer.commit().await.unwrap();
        winning_version
    };
    let (result, winning_version) =
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::join!(reconcile, competing_write)
        })
        .await
        .expect("admin address reconciliation should finish after the competing writer commits");
    result.expect("the explorer completes after the admin address reconcile");
    assert_eq!(
        metrics.counter_delta(
            "carbide_site_explorer_host_admin_address_reconcile_failures_total",
            &[]
        ),
        0.0,
        "a lost swap is retried, not counted as a failure"
    );
    assert!(
        !explored_endpoint(&env, host_bmc_ip)
            .await?
            .exploration_requested,
        "a retried network config swap must not flag the host BMC for exploration"
    );

    let after = db::machine_interface::find_one(&env.pool, primary.id).await?;
    assert!(!after.addresses.is_empty(), "the address repair commits");
    assert_ne!(
        after.hostname, before.hostname,
        "the hostname repair commits"
    );
    assert!(after.domain_id.is_some(), "the domain repair commits");
    let after_config = db::machine::get_network_config(&env.pool, &host_id).await?;
    assert_eq!(after_config.value, winning_config);
    assert_eq!(
        after_config.version.version_nr(),
        winning_version.version_nr() + 1,
        "the winning config is republished under the next version"
    );
    Ok(())
}

/// Boot repair must yield when a host network writer holds rows in the other
/// order, then retry without losing either the boot target or quarantine write.
#[sqlx_test]
async fn boot_target_repair_retries_after_a_concurrent_host_network_write(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    Box::pin(async move {
        let env = api_fixtures::create_test_env(pool).await;
        let config = ManagedHostConfig::default();
        let mh = api_fixtures::create_managed_host_with_config(&env, config.clone()).await;
        let host_id = mh.host().id;
        let boot_host_id: carbide_uuid::machine::HostMachineId = host_id.into();
        let dpu_id = mh.dpu().id;
        let mut txn = env.pool.txn_begin().await?;
        let desired = db::machine_desired_boot_interface::get(&mut *txn, &boot_host_id)
            .await?
            .expect("original desired boot target");
        // Leave an incomplete boot target so the real repair must take its
        // mutation path rather than returning early for a complete pair.
        sqlx::query("DELETE FROM machine_boot_interfaces WHERE machine_id = $1")
            .bind(host_id)
            .execute(&mut *txn)
            .await?;
        let before = db::machine::get_network_config(&mut *txn, &dpu_id).await?;
        txn.commit().await?;
        // Park the real host-first network writer on the DPU. It already owns
        // the host row at this point, reproducing the opposite lock order.
        let mut blocker = env.pool.txn_begin().await?;
        let blocker_pid: i32 =
            sqlx::query_scalar("SELECT pg_backend_pid() FROM machines WHERE id = $1 FOR UPDATE")
                .bind(dpu_id)
                .fetch_one(&mut *blocker)
                .await?;
        let quarantine = model::machine::network::ManagedHostQuarantineState {
            reason: Some("concurrent host network write".to_owned()),
            mode: model::machine::network::ManagedHostQuarantineMode::BlockAllTraffic,
        };
        let mut writer = Box::pin(async {
            let mut txn = env.pool.txn_begin().await?;
            db::machine::set_quarantine_state(&mut txn, &boot_host_id, quarantine.clone()).await?;
            txn.commit().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        });
        tokio::select! {
            result = &mut writer => panic!("the host writer passed the held DPU: {result:?}"),
            _ = common::postgres::wait_for_blocked_query(&env.pool, blocker_pid,
                "UPDATE machines") => {},
        }

        // This transaction already owns the DPU. Trying the busy host must
        // return promptly instead of closing a host-to-DPU wait cycle.
        assert!(
            !tokio::time::timeout(
                std::time::Duration::from_secs(1),
                db::machine::try_lock_group_for_update(&mut blocker, &host_id),
            )
            .await??
        );
        // Reconciliation is best-effort: the busy host is skipped without waiting.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Box::pin(env.site_explorer.run_single_iteration()),
        )
        .await??;
        assert!(
            db::machine_desired_boot_interface::get(&env.pool, &boot_host_id)
                .await?
                .is_none()
        );

        // A later Site Explorer iteration retries after contention clears.
        // Reload every changed field so success cannot hide a partial repair.
        blocker.rollback().await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut writer).await??;
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            Box::pin(env.site_explorer.run_single_iteration()),
        )
        .await??;
        assert_eq!(
            db::machine_desired_boot_interface::get(&env.pool, &boot_host_id)
                .await?
                .expect("repaired boot target")
                .value,
            desired.value
        );
        let host = db::machine::get_network_config(&env.pool, &host_id).await?;
        let dpu = db::machine::get_network_config(&env.pool, &dpu_id).await?;
        assert_eq!(host.value.quarantine_state, Some(quarantine.clone()));
        assert_eq!(host.version, dpu.version);
        assert_eq!(dpu.value.loopback_ip, before.value.loopback_ip);
        Ok(())
    })
    .await
}

/// An absent DPU's creation intent expires when another create/delete cycle
/// completes while Site Explorer waits for the existing allocation fence.
#[sqlx_test]
async fn site_explorer_rechecks_absent_identity_after_the_allocation_fence(
    pool: PgPool,
) -> eyre::Result<()> {
    Box::pin(async move {
        let env = api_fixtures::create_test_env(pool).await;
        let config = ManagedHostConfig::default();
        api_fixtures::site_explorer::register_expected_machine(&env, &config, Some(false)).await;
        let mock = MockExploredHost::new(&env, config.clone())
            .discover_dhcp_host_bmc(|result, _| { result?; Ok(()) }).await?
            .discover_dhcp_dpu_bmc(0, |result, _| { result?; Ok(()) }).await?;
        let host_bmc_ip = mock.host_bmc_ip.expect("host BMC lease");
        let dpu_bmc_ip = mock.dpu_bmc_ips[&0];
        drop(mock);
        let reports = config.exploration_results(Some(host_bmc_ip), &[(0, dpu_bmc_ip)])?;
        let mut host_report = reports.host_report.expect("host report").1;
        let dpu_report = reports.dpu_reports.into_iter().next().expect("DPU report");
        let dpu_id = dpu_report.report.machine_id.expect("DPU identity");
        let explored = ExploredManagedHost {
            host_bmc_ip,
            dpus: vec![ExploredDpu {
                bmc_ip: dpu_bmc_ip,
                host_pf_mac_address: Some(config.get_and_assert_single_dpu().host_mac_address),
                host_chassis_id: None,
                report: Arc::new(dpu_report.report),
            }],
        };
        let expected = db::expected_machine::find_by_bmc_mac_address(&env.pool, config.bmc_mac_address)
            .await?.expect("expected host");
        let before = db::resource_pool::stats(&env.pool, model::resource_pool::common::LOOPBACK_IP).await?;
        let creator = MachineCreator::new(
            env.pool.clone(), (&env.config.site_explorer).into(), env.api.resource_pool_registry.clone(),
            env.common_pools.clone(), Arc::new(env.config.rack_profiles.clone()), None, false,
            env.api.instrumentation.clone(),
        );
        // Hold deletion's fence after preparation captured an absent DPU.
        // The create/delete below must invalidate that earlier absence.
        let mut barrier = env.pool.txn_begin().await?;
        db::machine_interface::lock_all_admin_segments(&mut barrier).await?;
        let barrier_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *barrier).await?;
        let mut creation = Box::pin(creator.create_managed_host(&explored, &mut host_report, Some(&expected), &env.pool));
        tokio::select! {
            result = &mut creation => panic!("creation bypassed the allocation fence: {result:?}"),
            _ = common::postgres::wait_for_blocked_query(&env.pool, barrier_pid,
                "pg_advisory_xact_lock_shared") => {},
        }
        // The cleanup serialization is held by this fixture transaction. Real
        // create/cleanup helpers retain history even though no row survives.
        db::machine::create(&mut barrier, Some((&env.common_pools, &env.api.instrumentation)), &dpu_id,
            model::machine::ManagedHostState::Created, None, model::machine::CURRENT_STATE_MODEL_VERSION).await?;
        db::machine::force_cleanup(&mut barrier, &dpu_id).await?;
        barrier.commit().await?;
        let error = tokio::time::timeout(std::time::Duration::from_secs(10), &mut creation).await?
            .expect_err("intervening create/delete invalidates the absent identity");
        assert!(matches!(error, carbide_site_explorer::errors::SiteExplorerError::DatabaseError(
            db::DatabaseError::FailedPrecondition(ref message)) if message.contains("lifetime changed")));
        assert!(db::machine::find_one(&env.pool, &dpu_id, Default::default()).await?.is_none());
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM machines")
            .fetch_one(&env.pool).await?, 0, "a predicted host must not commit either");
        assert!(db::machine::MachineCreationIdentity::capture(&env.pool, &dpu_id).await?.created().is_none());
        // The rejected entity transaction must return its Integrated value.
        let after = db::resource_pool::stats(&env.pool, model::resource_pool::common::LOOPBACK_IP).await?;
        assert_eq!(after.used, before.used);
        assert_eq!(after.free, before.free);
        Ok(())
    }).await
}

#[sqlx_test]
async fn test_site_explorer_new_host_fixture(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            site_prefixes: Some(vec![
                IpNetwork::new(
                    FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY.network(),
                    FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY.prefix(),
                )
                .unwrap(),
                IpNetwork::new(
                    FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY.network(),
                    FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY.prefix(),
                )
                .unwrap(),
            ]),
            ..Default::default()
        },
    )
    .await;

    create_host_inband_network_segment(&env.api, None).await;

    let zero_dpu_host =
        api_fixtures::site_explorer::new_host(&env, ManagedHostConfig::zero_dpu()).await?;
    assert_eq!(zero_dpu_host.dpu_snapshots.len(), 0);

    let single_dpu_host =
        api_fixtures::site_explorer::new_host(&env, ManagedHostConfig::default()).await?;
    assert_eq!(single_dpu_host.dpu_snapshots.len(), 1);

    let config = ManagedHostConfig::default().with_dpu_count(2);
    let two_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;
    assert_eq!(two_dpu_host.dpu_snapshots.len(), 2);

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_fixtures_singledpu(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool).await;

    let mock_host = ManagedHostConfig::default();
    api_fixtures::site_explorer::register_expected_machine(&env, &mock_host, None).await;
    let mock_explored_host = MockExploredHost::new(&env, mock_host);

    let snapshot: ManagedHostStateSnapshot = mock_explored_host
        // Run host DHCP first
        .discover_dhcp_host_bmc(|result, _| {
            let response = result.unwrap().into_inner();
            assert!(response.machine_id.is_none()); // Should not have a machine-id for BMC
            Ok(())
        })
        .await?
        // Then DPU DHCP
        .discover_dhcp_dpu_bmc(0, |result, _| {
            let response = result.unwrap().into_inner();
            assert!(response.machine_id.is_none()); // Should not have a machine-id for BMC
            Ok(())
        })
        .await?
        // Place site explorer results into the mock site explorer
        .insert_site_exploration_results()?
        .run_site_explorer_iteration()
        .await
        .mark_preingestion_complete()
        .await?
        .run_site_explorer_iteration()
        .await
        // Get DHCP on the DPU interface
        .discover_dhcp_host_primary_iface(|result, _| {
            let response = result.unwrap().into_inner();
            assert!(response.machine_id.is_some());
            Ok(())
        })
        .await?
        // Run discovery
        .discover_machine(|result, _| {
            assert!(result.is_ok());
            Ok(())
        })
        .await?
        .run_site_explorer_iteration()
        .await
        .finish(|mock| async move {
            // Get the managed host snapshot from the database
            let machine_id = mock.machine_discovery_response.unwrap().machine_id.unwrap();
            Ok::<ManagedHostStateSnapshot, eyre::Report>(
                db::managed_host::load_snapshot(
                    &mut mock.test_env.db_reader(),
                    &machine_id,
                    Default::default(),
                )
                .await
                .transpose()
                .unwrap()?,
            )
        })
        .await?;

    assert_eq!(snapshot.dpu_snapshots.len(), 1);

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_fixtures_multidpu(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool).await;

    let mock_host = ManagedHostConfig {
        dpus: vec![DpuConfig::default(), DpuConfig::default()],
        ..ManagedHostConfig::default()
    };
    api_fixtures::site_explorer::register_expected_machine(&env, &mock_host, None).await;
    let mock_explored_host = MockExploredHost::new(&env, mock_host);

    let snapshot: ManagedHostStateSnapshot = mock_explored_host
        // Run host DHCP first
        .discover_dhcp_host_bmc(|result, _| {
            let response = result.unwrap().into_inner();
            assert!(response.machine_id.is_none()); // Should not have a machine-id for BMC
            Ok(())
        })
        .await?
        .discover_dhcp_dpu_bmc(0, |result, _| {
            let response = result.unwrap().into_inner();
            assert!(response.machine_id.is_none()); // Should not have a machine-id for BMC
            Ok(())
        })
        .await?
        .discover_dhcp_dpu_bmc(1, |result, _| {
            let response = result.unwrap().into_inner();
            assert!(response.machine_id.is_none()); // Should not have a machine-id for BMC
            Ok(())
        })
        .await?
        // Place site explorer results into the mock site explorer
        .insert_site_exploration_results()?
        .run_site_explorer_iteration()
        .await
        .mark_preingestion_complete()
        .await?
        .run_site_explorer_iteration()
        .await
        // Get DHCP on the DPU interface
        .discover_dhcp_host_primary_iface(|result, _| {
            let response = result.unwrap().into_inner();
            assert!(response.machine_id.is_some());
            Ok(())
        })
        .await?
        // Run discovery
        .discover_machine(|result, _| {
            assert!(result.is_ok());
            Ok(())
        })
        .await?
        .run_site_explorer_iteration()
        .await
        .finish(|mock| async move {
            // Get the managed host snapshot from the database
            let machine_id = mock.machine_discovery_response.unwrap().machine_id.unwrap();
            Ok::<ManagedHostStateSnapshot, eyre::Report>(
                db::managed_host::load_snapshot(
                    &mut mock.test_env.db_reader(),
                    &machine_id,
                    Default::default(),
                )
                .await
                .transpose()
                .unwrap()?,
            )
        })
        .await?;

    assert_eq!(snapshot.dpu_snapshots.len(), 2);

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_fixtures_zerodpu_site_explorer_before_host_dhcp(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            site_prefixes: Some(vec![
                IpNetwork::new(
                    FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY.network(),
                    FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY.prefix(),
                )
                .unwrap(),
                IpNetwork::new(
                    FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY.network(),
                    FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY.prefix(),
                )
                .unwrap(),
            ]),
            ..Default::default()
        },
    )
    .await;

    create_host_inband_network_segment(&env.api, None).await;

    let mock_host = ManagedHostConfig {
        dpus: vec![],
        ..ManagedHostConfig::default()
    };
    api_fixtures::site_explorer::register_expected_machine(&env, &mock_host, None).await;
    let inband_mac = *mock_host.non_dpu_macs.first().unwrap();
    let mock_explored_host = MockExploredHost::new(&env, mock_host);

    let mock_explored_host = mock_explored_host
        // Run host BMC DHCP first
        .discover_dhcp_host_bmc(|result, _| {
            let response = result.unwrap().into_inner();
            assert!(response.machine_id.is_none()); // Should not have a machine-id for BMC
            Ok(())
        })
        .await?
        // Place site explorer results into the mock site explorer
        .insert_site_exploration_results()?
        .run_site_explorer_iteration()
        .await
        .mark_preingestion_complete()
        .await?
        .run_site_explorer_iteration()
        .await;

    let predicted = db::predicted_machine_interface::find_by_mac_address(&pool, inband_mac)
        .await?
        .expect("the host should have a pending interface prediction");
    assert!(
        db::machine_interface::find_by_mac_address(&pool, inband_mac)
            .await?
            .is_empty()
    );

    let mock_explored_host = mock_explored_host
        .discover_dhcp_host_primary_iface(|result, _| {
            let response = result.unwrap().into_inner();
            assert_eq!(response.machine_id, Some(predicted.machine_id));
            Ok(())
        })
        .await?;

    let snapshot: ManagedHostStateSnapshot = mock_explored_host
        // Run discovery
        .discover_machine(|result, _| {
            assert!(result.is_ok());
            Ok(())
        })
        .await?
        .run_site_explorer_iteration()
        .await
        .finish(|mock| async move {
            // Get the managed host snapshot from the database
            let machine_id = mock.machine_discovery_response.unwrap().machine_id.unwrap();
            Ok::<ManagedHostStateSnapshot, eyre::Report>(
                db::managed_host::load_snapshot(
                    &mut mock.test_env.db_reader(),
                    &machine_id,
                    Default::default(),
                )
                .await
                .transpose()
                .unwrap()?,
            )
        })
        .await?;

    assert_eq!(snapshot.dpu_snapshots.len(), 0);

    Ok(())
}

#[sqlx_test]
async fn test_find_bmc_driver_selection_selects_from_the_latest_report(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let find = |ip: &str| {
        env.api
            .find_bmc_driver_selection(Request::new(rpc::forge::BmcEndpointRequest {
                ip_address: ip.to_string(),
                mac_address: None,
            }))
    };

    let error = find("192.0.2.1").await.expect_err("unknown endpoint");
    assert_eq!(error.code(), tonic::Code::NotFound);

    let unexplored = "192.0.2.2";
    let xcc3 = "192.0.2.3";
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert(
        IpAddr::from_str(unexplored)?,
        &EndpointExplorationReport::default(),
        false,
        &mut txn,
    )
    .await?;
    db::explored_endpoints::insert(
        IpAddr::from_str(xcc3)?,
        &EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: Some("Lenovo".to_string()),
                ..Default::default()
            }),
            managers: vec![Manager {
                id: "1".to_string(),
                model: Some("Lenovo XClarity Controller 3".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        },
        false,
        &mut txn,
    )
    .await?;
    txn.commit().await?;

    assert_eq!(
        find(unexplored).await?.into_inner(),
        rpc::forge::BmcDriverSelection::default(),
        "a report without the service root selects nothing"
    );

    let response = find(xcc3).await?.into_inner();
    let selection: serde_json::Value =
        serde_json::from_str(response.selection.as_deref().expect("selection"))?;
    assert_eq!(selection["drivers"]["boot_order"], "lenovo-xcc3-boot-order");
    let identity: serde_json::Value =
        serde_json::from_str(response.identity.as_deref().expect("identity"))?;
    assert_eq!(identity["service_root"]["vendor"], "Lenovo");

    Ok(())
}

#[sqlx_test]
async fn test_delete_explored_endpoint(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;

    // Delete an endpoint that doesn't exist
    let non_existent_ip = "192.168.1.100";
    let response = env
        .api
        .delete_explored_endpoint(Request::new(rpc::forge::DeleteExploredEndpointRequest {
            ip_address: non_existent_ip.to_string(),
        }))
        .await?
        .into_inner();

    assert!(!response.deleted);
    assert_eq!(
        response.message,
        Some(format!(
            "No explored endpoint found with IP {non_existent_ip}"
        ))
    );

    // Create an explored endpoint that's not part of a managed host
    let standalone_endpoint_ip = "192.168.1.50";
    let mut txn = env.pool.txn_begin().await?;

    db::explored_endpoints::insert(
        IpAddr::from_str(standalone_endpoint_ip)?,
        &EndpointExplorationReport::default(),
        false,
        &mut txn,
    )
    .await?;
    txn.commit().await?;

    // Verify the endpoint exists
    let endpoints = db::explored_endpoints::find_all_by_ip(
        IpAddr::from_str(standalone_endpoint_ip)?,
        &env.pool,
    )
    .await?;
    assert_eq!(endpoints.len(), 1);

    // Delete the standalone endpoint - should succeed
    let response = env
        .api
        .delete_explored_endpoint(Request::new(rpc::forge::DeleteExploredEndpointRequest {
            ip_address: standalone_endpoint_ip.to_string(),
        }))
        .await?
        .into_inner();

    assert!(response.deleted);
    assert_eq!(
        response.message,
        Some(format!(
            "Successfully deleted explored endpoint with IP {standalone_endpoint_ip}"
        ))
    );

    // Verify the endpoint was deleted
    let endpoints = db::explored_endpoints::find_all_by_ip(
        IpAddr::from_str(standalone_endpoint_ip)?,
        &env.pool,
    )
    .await?;
    assert_eq!(endpoints.len(), 0);

    // Create explored endpoints that are part of a managed host
    let mh = common::api_fixtures::create_managed_host(&env).await;

    // Get the machines to find their BMC IPs
    let host_machine = mh.host().db_machine(&env.pool).await;
    let dpu_machine = mh.dpu().db_machine(&env.pool).await;

    let host_ip = host_machine.status.bmc_info.ip.as_ref().unwrap();
    let dpu_ip = dpu_machine.status.bmc_info.ip.as_ref().unwrap();

    // Now try to delete the host endpoint - should fail because it's part of a machine
    let error = env
        .api
        .delete_explored_endpoint(Request::new(rpc::forge::DeleteExploredEndpointRequest {
            ip_address: host_ip.to_string(),
        }))
        .await
        .expect_err("Should fail with InvalidArgument error");

    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        error.message(),
        format!("cannot delete endpoint {host_ip} because an ingested device owns it")
    );

    // Try to delete the DPU endpoint - should also fail
    let error = env
        .api
        .delete_explored_endpoint(Request::new(rpc::forge::DeleteExploredEndpointRequest {
            ip_address: dpu_ip.to_string(),
        }))
        .await
        .expect_err("Should fail with InvalidArgument error");

    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        error.message(),
        format!("cannot delete endpoint {dpu_ip} because an ingested device owns it")
    );

    // Verify both endpoints still exist
    let host_endpoints = db::explored_endpoints::find_all_by_ip(*host_ip, &env.pool).await?;
    assert_eq!(host_endpoints.len(), 1);

    let dpu_endpoints = db::explored_endpoints::find_all_by_ip(*dpu_ip, &env.pool).await?;
    assert_eq!(dpu_endpoints.len(), 1);

    Ok(())
}

#[sqlx_test]
async fn test_get_machine_position_info(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let (_host_machine_id, dpu_machine_id) =
        common::api_fixtures::create_managed_host(&env).await.into();

    let dpu_machine = env.find_machine(&dpu_machine_id).await.remove(0);
    let bmc_ip: IpAddr = dpu_machine.bmc.as_ref().unwrap().ip().parse().unwrap();

    // Get the existing explored endpoint (created by create_managed_host) and update it with position info
    let mut txn = env.pool.txn_begin().await?;
    let existing = db::explored_endpoints::find_by_ips(txn.as_mut(), vec![bmc_ip])
        .await?
        .pop()
        .unwrap();
    let mut report = existing.report;
    report.chassis = vec![Chassis {
        id: "Chassis_0".to_string(),
        physical_slot_number: Some(5),
        compute_tray_index: Some(2),
        topology_id: Some(10),
        revision_id: Some(3),
        ..Default::default()
    }];
    assert_eq!(
        db::explored_endpoints::try_update(
            bmc_ip,
            existing.report_version,
            &report,
            false,
            &mut txn
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;

    // Call the API
    let response = env
        .api
        .get_machine_position_info(tonic::Request::new(rpc::forge::MachinePositionQuery {
            machine_ids: vec![dpu_machine_id.into()],
        }))
        .await?
        .into_inner();

    // Verify the response
    assert_eq!(response.machine_position_info.len(), 1);
    let info = &response.machine_position_info[0];
    assert_eq!(info.machine_id, Some(dpu_machine_id.into()));
    assert_eq!(info.physical_slot_number, Some(5));
    assert_eq!(info.compute_tray_index, Some(2));
    assert_eq!(info.topology_id, Some(10));
    assert_eq!(info.revision_id, Some(3));

    Ok(())
}

/// A GB200 host reports the distinct SKUs of the GPU chassis in its BMC's Site
/// Explorer report. A serial on two GPU chassis with different SKUs, as on real
/// GB200 trays, gives its GPU no SKU, while a serial whose chassis agree gives
/// its GPU that SKU.
#[sqlx_test]
async fn test_find_machines_by_ids_reports_gpu_skus_from_host_bmc_report(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = api_fixtures::create_test_env(pool).await;
    let host = api_fixtures::create_managed_host_with_hardware_info_template(
        &env,
        HardwareInfoTemplate::Custom(api_fixtures::host::GB200_COMPUTE_TRAY_1_INFO_JSON),
    )
    .await
    .host();

    let mut txn = env.pool.txn_begin().await?;
    let bmc_ip = host
        .bmc_ip(txn.as_mut())
        .await
        .expect("host should have a BMC IP");
    let existing = db::explored_endpoints::find_by_ips(txn.as_mut(), vec![bmc_ip])
        .await?
        .pop()
        .expect("host should have a Site Explorer report");
    let mut report = existing.report;
    report.chassis.extend(
        [
            ("HGX_GPU_0", "1654422005699", "0xF1050000"),
            ("HGX_GPU_1", "1654422005699", "0xF3050000"),
            ("HGX_GPU_2", "1754422005699", "0xF1050000"),
            ("HGX_GPU_3", "1754422005699", "0xF3050000"),
            ("HGX_GPU_4", "1854422005699", "0xF1050000"),
            ("HGX_GPU_5", "1854422005699", "0xF1050000"),
        ]
        .map(|(id, serial_number, sku)| Chassis {
            id: id.to_string(),
            model: Some("NVIDIA GB200".to_string()),
            serial_number: Some(serial_number.to_string()),
            sku: Some(sku.to_string()),
            ..Default::default()
        }),
    );
    assert_eq!(
        db::explored_endpoints::try_update(
            bmc_ip,
            existing.report_version,
            &report,
            existing.waiting_for_explorer_refresh,
            txn.as_mut(),
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;

    let machine = host.rpc_machine().await;
    let status = machine.status.as_ref().expect("host should have a status");
    assert_eq!(status.gpu_skus, vec!["0xF1050000", "0xF3050000"]);
    let gpus = &status
        .discovery_info
        .as_ref()
        .expect("host should have discovery info")
        .gpus;
    assert_eq!(
        gpus.iter()
            .map(|gpu| (gpu.serial.as_str(), gpu.sku.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("1654422005699", None),
            ("1754422005699", None),
            ("1854422005699", Some("0xF1050000")),
            ("1954422005699", None),
        ],
    );

    Ok(())
}

/// Test get_machine_position_info with a machine that has no explored endpoint
#[sqlx_test]
async fn test_get_machine_position_info_no_endpoint(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use rpc::forge::forge_server::Forge;

    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let (_host_machine_id, dpu_machine_id) =
        common::api_fixtures::create_managed_host(&env).await.into();

    // Don't create any explored endpoint - just query

    // Call the API
    let response = env
        .api
        .get_machine_position_info(tonic::Request::new(rpc::forge::MachinePositionQuery {
            machine_ids: vec![dpu_machine_id.into()],
        }))
        .await?
        .into_inner();

    // Machine should be in the response but with all None position info
    assert_eq!(response.machine_position_info.len(), 1);
    let info = &response.machine_position_info[0];
    assert_eq!(info.machine_id, Some(dpu_machine_id.into()));
    assert_eq!(info.physical_slot_number, None);
    assert_eq!(info.compute_tray_index, None);
    assert_eq!(info.topology_id, None);
    assert_eq!(info.revision_id, None);

    Ok(())
}

async fn host_bmc_ip(
    env: &TestEnv,
    mh: &api_fixtures::TestManagedHost,
) -> Result<IpAddr, Box<dyn std::error::Error>> {
    let bmc_ip = mh.host().bmc_ip(&env.pool).await.unwrap();
    Ok(bmc_ip)
}

async fn explored_endpoint(
    env: &TestEnv,
    bmc_ip: IpAddr,
) -> Result<model::site_explorer::ExploredEndpoint, Box<dyn std::error::Error>> {
    let endpoint = db::explored_endpoints::find_all_by_ip(bmc_ip, &env.pool)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| format!("expected endpoint {bmc_ip} to exist"))?;
    Ok(endpoint)
}

fn endpoint_explore_call_count(env: &TestEnv, bmc_ip: IpAddr) -> usize {
    env.endpoint_explorer
        .explore_endpoint_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.ip_address == bmc_ip)
        .count()
}

fn endpoint_explore_target(env: &TestEnv, bmc_ip: IpAddr) -> Option<BootInterfaceTarget> {
    env.endpoint_explorer
        .explore_endpoint_calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|call| call.ip_address == bmc_ip)
        .unwrap_or_else(|| panic!("expected endpoint {bmc_ip} to have been explored"))
        .boot_interface
        .clone()
}

fn boot_interface_target_cases(
    endpoint: &model::site_explorer::ExploredEndpoint,
) -> Vec<(&'static str, Option<BootInterfaceTarget>)> {
    let pair = endpoint
        .boot_interface()
        .expect("managed-host fixture should retain a complete boot-interface pair");
    let mac_address = pair.mac_address;

    vec![
        ("complete pair", Some(BootInterfaceTarget::Pair(pair))),
        (
            "legacy MAC only",
            Some(BootInterfaceTarget::MacOnly(mac_address)),
        ),
        ("no target", None),
    ]
}

async fn set_endpoint_boot_interface_target(
    env: &TestEnv,
    bmc_ip: IpAddr,
    target: Option<&BootInterfaceTarget>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (mac_address, interface_id) = match target {
        Some(BootInterfaceTarget::Pair(boot_interface)) => (
            Some(boot_interface.mac_address),
            Some(boot_interface.interface_id.as_str()),
        ),
        Some(BootInterfaceTarget::MacOnly(mac_address)) => (Some(*mac_address), None),
        None => (None, None),
    };

    let mut txn = env.pool.txn_begin().await?;
    sqlx::query(
        "UPDATE explored_endpoints
         SET boot_interface_mac = $1, boot_interface_id = $2
         WHERE address = $3",
    )
    .bind(mac_address)
    .bind(interface_id)
    .bind(bmc_ip)
    .execute(&mut *txn)
    .await?;
    txn.commit().await?;

    Ok(())
}

fn report_with_evaluated_boot_interface(
    mut report: EndpointExplorationReport,
    target: Option<&BootInterfaceTarget>,
) -> EndpointExplorationReport {
    report.machine_setup_status = Some(MachineSetupStatus {
        is_done: true,
        diffs: Vec::new(),
        evaluated_boot_interface: target.map(MachineBootInterfaceTarget::from),
    });
    report
}

async fn prepare_endpoint_exploration_case(
    env: &TestEnv,
    bmc_ip: IpAddr,
    target: Option<&BootInterfaceTarget>,
) -> Result<model::site_explorer::ExploredEndpoint, Box<dyn std::error::Error>> {
    set_endpoint_boot_interface_target(env, bmc_ip, target).await?;
    let endpoint = explored_endpoint(env, bmc_ip).await?;
    let report = report_with_evaluated_boot_interface(endpoint.report.clone(), target);
    env.endpoint_explorer
        .insert_endpoint_result(bmc_ip, Ok(report));
    env.endpoint_explorer
        .explore_endpoint_calls
        .lock()
        .unwrap()
        .clear();

    Ok(endpoint)
}

#[sqlx_test]
async fn test_manual_exploration_respects_site_explorer_suppression(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let metrics =
        carbide_instrument::testing::MetricsCapture::for_registry(env.test_meter.registry());
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;

    for (sources, paused_for_dpf) in [
        (&[BmcSuppressionSource::Decommissioning][..], false),
        (&[BmcSuppressionSource::DpfProvisioning][..], true),
        (
            &[
                BmcSuppressionSource::DpfProvisioning,
                BmcSuppressionSource::Decommissioning,
            ][..],
            true,
        ),
    ] {
        let mut txn = env.pool.txn_begin().await?;
        let bmc_interface = db::machine_interface::find_by_ip(txn.as_mut(), bmc_ip)
            .await?
            .ok_or_else(|| format!("expected BMC interface at {bmc_ip}"))?;
        for &source in sources {
            db::bmc_suppression::upsert(
                txn.as_mut(),
                &NewBmcSuppression {
                    bmc_mac_address: bmc_interface.mac_address,
                    reason: "manual refresh rejection test".to_string(),
                    subsystem: BmcSuppressionSubsystem::SiteExplorer,
                    source,
                },
            )
            .await?;
        }
        txn.commit().await?;

        let re_explore_error = env
            .api
            .re_explore_endpoint(Request::new(rpc::forge::ReExploreEndpointRequest {
                ip_address: bmc_ip.to_string(),
                if_version_match: None,
            }))
            .await
            .unwrap_err();
        assert_eq!(re_explore_error.code(), tonic::Code::FailedPrecondition);
        assert!(
            re_explore_error
                .message()
                .contains(&bmc_interface.mac_address.to_string())
        );
        assert!(
            !explored_endpoint(&env, bmc_ip).await?.exploration_requested,
            "a rejected re-exploration must not remain queued"
        );

        let calls_before_refresh = endpoint_explore_call_count(&env, bmc_ip);
        let mut before_refresh = explored_endpoint(&env, bmc_ip).await?;
        let concurrent_update = if paused_for_dpf && sources.len() == 1 {
            let mut txn = env.pool.txn_begin().await?;
            assert!(matches!(
                db::explored_endpoints::try_update(
                    bmc_ip,
                    before_refresh.report_version,
                    &before_refresh.report,
                    false,
                    txn.as_mut(),
                )
                .await?,
                db::ConditionalWrite::Applied(())
            ));
            before_refresh = db::explored_endpoints::find_all_by_ip(bmc_ip, txn.as_mut())
                .await?
                .remove(0);
            Some(txn)
        } else {
            None
        };
        let api = env.api.clone();
        let refresh = tokio::spawn(async move {
            api.refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
                ip_address: bmc_ip.to_string(),
            }))
            .await
        });
        if let Some(txn) = concurrent_update {
            // Let refresh read the older report, then commit a newer version
            // while its queue write waits for the endpoint row.
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let blocked: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                         WHERE datname = current_database() AND wait_event_type = 'Lock'
                         AND query LIKE '%UPDATE explored_endpoints SET exploration_requested%')",
                    )
                    .fetch_one(&env.pool)
                    .await?;
                    if blocked {
                        break Ok::<(), sqlx::Error>(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await??;
            txn.commit().await?;
        }
        let refresh = refresh.await?;
        if paused_for_dpf {
            let queued = refresh?.into_inner();
            assert!(queued.exploration_requested);
            assert_eq!(
                queued.report_version,
                before_refresh.report_version.to_string()
            );
            let persisted = explored_endpoint(&env, bmc_ip).await?;
            assert!(persisted.exploration_requested);
            assert_eq!(persisted.report, before_refresh.report);
            assert_eq!(persisted.report_version, before_refresh.report_version);
        } else {
            let error = refresh.unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert!(
                error
                    .message()
                    .contains(&bmc_interface.mac_address.to_string())
            );
            assert!(!explored_endpoint(&env, bmc_ip).await?.exploration_requested);
        }
        assert_eq!(
            endpoint_explore_call_count(&env, bmc_ip),
            calls_before_refresh,
            "suppressed refresh requests must not probe the BMC"
        );

        let status = env
            .api
            .find_explored_endpoints_by_ids(Request::new(
                rpc::site_explorer::ExploredEndpointsByIdsRequest {
                    endpoint_ids: vec![bmc_ip.to_string()],
                },
            ))
            .await?
            .into_inner();
        assert_eq!(
            status.endpoints[0].exploration_paused_for_dpf,
            paused_for_dpf
        );
        if paused_for_dpf {
            assert!(
                re_explore_error.message().contains(
                    "resumes automatically when all site explorer suppressions are cleared"
                )
            );
            for request in ["re_explore", "refresh"] {
                assert!(
                    metrics.counter_delta(
                        "carbide_site_explorer_dpf_explorations_deferred_total",
                        &[("request", request)],
                    ) >= 1.0
                );
            }
        }
        if sources.len() > 1 {
            let mut txn = env.pool.txn_begin().await?;
            db::bmc_suppression::delete(
                txn.as_mut(),
                bmc_interface.mac_address,
                BmcSuppressionSubsystem::SiteExplorer,
                BmcSuppressionSource::DpfProvisioning,
            )
            .await?;
            txn.commit().await?;
            let still_suppressed = env
                .api
                .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
                    ip_address: bmc_ip.to_string(),
                }))
                .await
                .unwrap_err();
            assert_eq!(still_suppressed.code(), tonic::Code::FailedPrecondition);
            assert!(
                still_suppressed
                    .message()
                    .contains("endpoint exploration is suppressed")
            );
        }
        let mut txn = env.pool.txn_begin().await?;
        for &source in sources {
            db::bmc_suppression::delete(
                txn.as_mut(),
                bmc_interface.mac_address,
                BmcSuppressionSubsystem::SiteExplorer,
                source,
            )
            .await?;
        }
        txn.commit().await?;
        env.api
            .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
                ip_address: bmc_ip.to_string(),
            }))
            .await?;
        assert!(!explored_endpoint(&env, bmc_ip).await?.exploration_requested);
        assert_eq!(
            endpoint_explore_call_count(&env, bmc_ip),
            calls_before_refresh + 1
        );
    }

    Ok(())
}

#[sqlx_test]
async fn test_refresh_endpoint_report_correlates_each_boot_interface_target(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;
    let initial = explored_endpoint(&env, bmc_ip).await?;
    for (scenario, target) in boot_interface_target_cases(&initial) {
        let baseline = prepare_endpoint_exploration_case(&env, bmc_ip, target.as_ref()).await?;
        let baseline_version = baseline.report_version;
        let expected_evaluated_target = target.as_ref().map(MachineBootInterfaceTarget::from);

        env.api
            .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
                ip_address: bmc_ip.to_string(),
            }))
            .await?;

        let refreshed = explored_endpoint(&env, bmc_ip).await?;
        assert!(
            refreshed.report_version.version_nr() > baseline_version.version_nr(),
            "{scenario}: refresh should bump report version from {} to a newer version, got {}",
            baseline_version.version_nr(),
            refreshed.report_version.version_nr()
        );
        assert_eq!(
            endpoint_explore_target(&env, bmc_ip),
            target,
            "{scenario}: explicit refresh should evaluate the target stored with the endpoint"
        );
        let status = refreshed
            .report
            .machine_setup_status
            .expect("mock report should include machine setup status");
        assert_eq!(
            status.evaluated_boot_interface, expected_evaluated_target,
            "{scenario}: the persisted status and evaluated target should come from the same report update"
        );
    }

    Ok(())
}

#[sqlx_test]
async fn test_ad_hoc_explore_uses_stored_boot_interface_target(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;
    let initial = explored_endpoint(&env, bmc_ip).await?;
    for (scenario, target) in boot_interface_target_cases(&initial) {
        prepare_endpoint_exploration_case(&env, bmc_ip, target.as_ref()).await?;

        let response = env
            .api
            .explore(Request::new(rpc::forge::BmcEndpointRequest {
                ip_address: bmc_ip.to_string(),
                mac_address: None,
            }))
            .await?
            .into_inner();

        assert_eq!(
            endpoint_explore_target(&env, bmc_ip),
            target,
            "{scenario}: ad-hoc exploration should evaluate the target stored with the endpoint"
        );
        assert_eq!(
            response
                .machine_setup_status
                .expect("returned setup observation")
                .evaluated_boot_interface,
            target
                .as_ref()
                .map(MachineBootInterfaceTarget::from)
                .map(Into::into),
            "{scenario}: ad-hoc exploration should return the correlated observation",
        );
    }

    Ok(())
}

#[sqlx_test]
async fn test_periodic_exploration_uses_stored_boot_interface_target(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;
    let initial = explored_endpoint(&env, bmc_ip).await?;
    for (scenario, target) in boot_interface_target_cases(&initial) {
        let expected_evaluated_target = target.as_ref().map(MachineBootInterfaceTarget::from);
        prepare_endpoint_exploration_case(&env, bmc_ip, target.as_ref()).await?;

        env.api
            .re_explore_endpoint(Request::new(rpc::forge::ReExploreEndpointRequest {
                ip_address: bmc_ip.to_string(),
                if_version_match: None,
            }))
            .await?;
        env.run_site_explorer_iteration().await;

        assert_eq!(
            endpoint_explore_target(&env, bmc_ip),
            target,
            "{scenario}: periodic exploration should evaluate the target stored with the endpoint"
        );
        let status = explored_endpoint(&env, bmc_ip)
            .await?
            .report
            .machine_setup_status
            .expect("mock report should include machine setup status");
        assert_eq!(
            status.evaluated_boot_interface, expected_evaluated_target,
            "{scenario}: periodic exploration should persist the correlated observation"
        );
    }

    Ok(())
}

/// Supplies the identities captured before ingestion so anonymous-lease tests
/// prove report attestation instead of accidentally using managed inventory.
fn attest_endpoint_boot_target(endpoint: &mut ExploredEndpoint, bmc: &MachineInterfaceSnapshot) {
    let boot = endpoint.boot_interface().expect("fixture boot pair");
    // Host exploration does not assign a machine ID to the report.
    endpoint.report.machine_id = None;
    endpoint.report.managers = vec![Manager {
        ethernet_interfaces: vec![model::site_explorer::EthernetInterface {
            mac_address: Some(bmc.mac_address),
            ..Default::default()
        }],
        ..Default::default()
    }];
    let nic = endpoint
        .report
        .systems
        .iter_mut()
        .flat_map(|system| &mut system.ethernet_interfaces)
        .find(|nic| nic.mac_address == Some(boot.mac_address))
        .expect("fixture contains the selected boot NIC");
    nic.id = Some(boot.interface_id);
}

/// Historical absence permits inventory fallback; contradictory identity must
/// veto it even when the retained NIC still appears in that inventory.
#[sqlx_test]
async fn test_retained_boot_target_validates_identity_before_inventory(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;
    let bmc = db::machine_interface::find_by_ip(&env.pool, bmc_ip)
        .await?
        .expect("managed BMC");
    assert_eq!(bmc.interface_type, InterfaceType::Bmc);
    let mut endpoint = explored_endpoint(&env, bmc_ip).await?;
    attest_endpoint_boot_target(&mut endpoint, &bmc);
    let pair = endpoint.boot_interface_target().expect("fixture boot pair");
    let mac_only = MachineBootInterfaceTarget::MacOnly(pair.mac_address());
    struct Case {
        name: &'static str,
        change: fn(&mut ExploredEndpoint, &mut MachineInterfaceSnapshot),
        expected: Option<MachineBootInterfaceTarget>,
    }
    for case in [
        // Inventory proves the MAC even without any report NIC evidence. Its
        // saved slot may itself have been inherited, so it cannot prove a pair.
        Case {
            name: "missing historical identity",
            change: |ep, _| {
                ep.report.machine_id = None;
                ep.report.managers.clear();
                ep.report.systems.clear();
                ep.report.chassis.clear();
            },
            expected: Some(mac_only.clone()),
        },
        // A report from another owner cannot be repaired by matching inventory.
        Case {
            name: "contradictory owner",
            change: |ep, _| {
                ep.report.machine_id = Some(carbide_uuid::machine::MachineId::new(
                    carbide_uuid::machine::MachineIdSource::Tpm,
                    [42; 32],
                    carbide_uuid::machine::MachineType::Host,
                ));
                ep.report.managers.clear();
            },
            expected: None,
        },
        // The right owner does not legitimize a different BMC's report.
        Case {
            name: "contradictory manager",
            change: |ep, _| {
                ep.report.managers[0].ethernet_interfaces[0].mac_address =
                    Some(MacAddress::new([2, 0, 0, 0, 0, 99]));
            },
            expected: None,
        },
        // Data is also used for an undeclared BMC before it is ingested.
        Case {
            name: "anonymous Data with attested pair",
            change: |_, iface| {
                iface.interface_type = InterfaceType::Data;
                iface.machine_id = None;
                iface.association_type = Some(InterfaceAssociationType::None);
            },
            expected: Some(pair.clone()),
        },
        // An empty manager MAC is a parser placeholder, not a competing BMC.
        Case {
            name: "zero manager uses MAC inventory",
            change: |ep, _| {
                ep.report.managers[0].ethernet_interfaces[0].mac_address =
                    Some(MacAddress::new([0; 6]));
            },
            expected: Some(mac_only.clone()),
        },
        // A matching BMC alone cannot attest an anonymous host's retained NIC.
        Case {
            name: "anonymous manager without boot NIC",
            change: |ep, iface| {
                iface.machine_id = None;
                iface.association_type = Some(InterfaceAssociationType::None);
                ep.report.systems.clear();
                ep.report.chassis.clear();
            },
            expected: None,
        },
        // A rack owner is not an anonymous host, even when manager MACs agree.
        Case {
            name: "switch owner",
            change: |_, iface| {
                iface.machine_id = None;
                iface.switch_id = Some(uuid::Uuid::new_v4().into());
                iface.association_type = Some(InterfaceAssociationType::Switch);
            },
            expected: None,
        },
        // Power shelves have the same host-target exclusion as switches.
        Case {
            name: "power shelf owner",
            change: |_, iface| {
                iface.machine_id = None;
                iface.power_shelf_id = Some(uuid::Uuid::new_v4().into());
                iface.association_type = Some(InterfaceAssociationType::PowerShelf);
            },
            expected: None,
        },
        // A managed data port cannot borrow its host's BMC boot check.
        Case {
            name: "managed Data",
            change: |_, iface| iface.interface_type = InterfaceType::Data,
            expected: None,
        },
        // Without an owner, no current-inventory fallback is available.
        Case {
            name: "anonymous without manager identity",
            change: |ep, iface| {
                iface.machine_id = None;
                iface.association_type = Some(InterfaceAssociationType::None);
                ep.report.managers.clear();
            },
            expected: None,
        },
        // A matching MAC does not authorize a slot ID absent from the report.
        Case {
            name: "report attests MAC but not slot",
            change: |ep, _| ep.boot_interface_id = Some("NIC.PreviousHost.9".into()),
            expected: Some(mac_only.clone()),
        },
        // The report can change before the saved selector and inventory IDs.
        Case {
            name: "report slot contradicts matching inventory",
            change: |ep, _| {
                for nic in ep
                    .report
                    .systems
                    .iter_mut()
                    .flat_map(|system| &mut system.ethernet_interfaces)
                {
                    if nic.mac_address == ep.boot_interface_mac {
                        nic.id = Some("NIC.NewSlot".into());
                    }
                }
            },
            expected: Some(mac_only.clone()),
        },
        // Adapter ports prove the anonymous host NIC's MAC, but provide no
        // vendor-native system-interface ID to validate the retained slot.
        Case {
            name: "anonymous adapter-only NIC",
            change: |ep, iface| {
                iface.machine_id = None;
                iface.association_type = Some(InterfaceAssociationType::None);
                ep.report.systems.clear();
                ep.report.chassis = vec![model::site_explorer::Chassis {
                    network_adapters: vec![model::site_explorer::NetworkAdapter {
                        port_mac_addresses: vec![ep.boot_interface_mac.expect("retained NIC")],
                        ..Default::default()
                    }],
                    ..Default::default()
                }];
            },
            expected: Some(mac_only.clone()),
        },
        // Trim the stored ID before comparing it with the report's native ID.
        Case {
            name: "padded retained slot",
            change: |ep, _| {
                ep.boot_interface_id = ep.boot_interface_id.as_ref().map(|id| format!(" {id}\t"))
            },
            expected: Some(pair.clone()),
        },
        // A repeated MAC must not make slot validation depend on report order.
        Case {
            name: "conflicting slot follows matching slot",
            change: |ep, _| {
                ep.report
                    .systems
                    .push(model::site_explorer::ComputerSystem {
                        ethernet_interfaces: vec![model::site_explorer::EthernetInterface {
                            mac_address: ep.boot_interface_mac,
                            id: Some("NIC.Conflicting".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    });
            },
            expected: Some(mac_only.clone()),
        },
        // Checking only the last matching MAC has the opposite ordering bug.
        Case {
            name: "conflicting slot precedes matching slot",
            change: |ep, _| {
                ep.report.systems.insert(
                    0,
                    model::site_explorer::ComputerSystem {
                        ethernet_interfaces: vec![model::site_explorer::EthernetInterface {
                            mac_address: ep.boot_interface_mac,
                            id: Some("NIC.Conflicting".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                );
            },
            expected: Some(mac_only.clone()),
        },
        // Matching one MAC/ID pair must not hide another NIC claiming that ID.
        Case {
            name: "slot also names another MAC",
            change: |ep, _| {
                ep.report
                    .systems
                    .push(model::site_explorer::ComputerSystem {
                        ethernet_interfaces: vec![model::site_explorer::EthernetInterface {
                            mac_address: Some(MacAddress::new([2, 0, 0, 0, 0, 98])),
                            id: ep.boot_interface_id.clone(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    });
            },
            expected: Some(mac_only.clone()),
        },
        // The same restriction applies when current inventory supplies identity.
        Case {
            name: "inventory attests MAC but not slot",
            change: |ep, _| {
                ep.report.managers.clear();
                ep.boot_interface_id = Some("NIC.PreviousHost.9".into());
            },
            expected: Some(mac_only.clone()),
        },
        // A report cannot assign its host NIC to a different current owner.
        Case {
            name: "report NIC without current owner inventory",
            change: |_, iface| {
                iface.machine_id = Some(carbide_uuid::machine::MachineId::new(
                    carbide_uuid::machine::MachineIdSource::Tpm,
                    [43; 32],
                    carbide_uuid::machine::MachineType::Host,
                ))
            },
            expected: None,
        },
        // Inventory for the host must actually contain the selected MAC.
        Case {
            name: "foreign boot NIC",
            change: |ep, _| {
                ep.report.managers.clear();
                ep.boot_interface_mac = Some(MacAddress::new([2, 0, 0, 0, 0, 98]));
            },
            expected: None,
        },
    ] {
        let mut saved = endpoint.clone();
        let mut current = bmc.clone();
        (case.change)(&mut saved, &mut current);
        assert_eq!(
            db::explored_endpoints::boot_target_for_probe(&env.pool, &saved, &current).await?,
            case.expected,
            "{}",
            case.name,
        );
    }

    // A different BMC address can refresh inventory while this address retains
    // its old report and selector. Inventory disagreement must veto that pair
    // without losing the proven MAC or borrowing inventory as positive ID proof.
    let mut refreshed_rows = 0;
    for query in [
        "UPDATE machine_interfaces SET boot_interface_id = 'NIC.NewSlot'
         WHERE machine_id = $1 AND mac_address = $2 AND interface_type != 'Bmc'",
        "UPDATE predicted_machine_interfaces SET boot_interface_id = 'NIC.NewSlot'
         WHERE machine_id = $1 AND mac_address = $2",
    ] {
        refreshed_rows += sqlx::query(query)
            .bind(bmc.machine_id.expect("managed owner"))
            .bind(pair.mac_address())
            .execute(&env.pool)
            .await?
            .rows_affected();
    }
    assert!(
        refreshed_rows > 0,
        "fixture must have current NIC inventory"
    );
    assert_eq!(
        db::explored_endpoints::boot_target_for_probe(&env.pool, &endpoint, &bmc).await?,
        Some(mac_only),
        "new inventory ID must veto the old report's otherwise matching pair",
    );
    Ok(())
}

/// Malformed caller input must retain its parse error even when assignment
/// lookup is unavailable; database failure must not mask request validation.
#[sqlx_test]
async fn test_explore_rejects_malformed_mac_before_database_access(pool: PgPool) {
    let env = common::api_fixtures::create_test_env(pool).await;
    env.pool.close().await;
    let invalid_mac = "not-a-mac";
    let expected: tonic::Status =
        crate::CarbideError::from(invalid_mac.parse::<MacAddress>().expect_err("invalid MAC"))
            .into();
    let error = env
        .api
        .explore(Request::new(rpc::forge::BmcEndpointRequest {
            ip_address: "192.0.2.1".into(),
            mac_address: Some(invalid_mac.into()),
        }))
        .await
        .expect_err("invalid MAC must fail before a closed-pool query");
    assert_eq!(error.code(), expected.code());
    assert_eq!(error.message(), expected.message());
}

/// All probe entry points must retain an identified anonymous BMC's check and
/// drop it after reassignment. Persist and reload both identities at this seam.
#[sqlx_test]
async fn test_exploration_validates_retained_target_after_endpoint_reassignment(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;
    let bmc = db::machine_interface::find_by_ip(&env.pool, bmc_ip)
        .await?
        .expect("managed BMC");
    let mut endpoint = explored_endpoint(&env, bmc_ip).await?;
    attest_endpoint_boot_target(&mut endpoint, &bmc);
    let pair = BootInterfaceTarget::Pair(endpoint.boot_interface().expect("fixture pair"));
    let mac_only = BootInterfaceTarget::MacOnly(endpoint.boot_interface_mac.expect("fixture MAC"));
    let saved_id = endpoint.boot_interface_id.as_deref().expect("fixture slot");
    let other_mac = MacAddress::new([2, 0, 0, 0, 0, 99]);

    for (name, current_mac, owner, slot, target) in [
        // Discovery knows the host before the Underlay lease is typed Bmc.
        (
            "same anonymous BMC",
            bmc.mac_address,
            None,
            saved_id,
            Some(&pair),
        ),
        // Each caller must pass the downgraded target, not the raw saved pair.
        (
            "anonymous BMC with stale slot",
            bmc.mac_address,
            None,
            "NIC.Stale",
            Some(&mac_only),
        ),
        // The IP now belongs to another BMC, but the old report remains.
        ("reassigned anonymous BMC", other_mac, None, saved_id, None),
        // Ad hoc validation must use the stored assignment, not its anonymous
        // probe argument, which would accept this matching manager report.
        (
            "managed data port",
            bmc.mac_address,
            bmc.machine_id,
            saved_id,
            None,
        ),
    ] {
        let mut txn = env.pool.txn_begin().await?;
        sqlx::query("UPDATE machine_interfaces SET interface_type = 'Data', machine_id = $3, association_type = $4, mac_address = $1 WHERE id = $2")
            .bind(current_mac)
            .bind(bmc.id)
            .bind(owner)
            .bind(if owner.is_some() { InterfaceAssociationType::Machine } else { InterfaceAssociationType::None })
            .execute(txn.as_mut())
            .await?;
        sqlx::query("UPDATE explored_endpoints SET boot_interface_id = $1 WHERE address = $2")
            .bind(slot)
            .bind(bmc_ip)
            .execute(txn.as_mut())
            .await?;
        let version = explored_endpoint(&env, bmc_ip).await?.report_version;
        assert_eq!(
            db::explored_endpoints::try_update(bmc_ip, version, &endpoint.report, false, &mut txn)
                .await?,
            db::ConditionalWrite::Applied(()),
        );
        txn.commit().await?;
        let current = db::machine_interface::find_by_ip(&env.pool, bmc_ip)
            .await?
            .expect("persisted anonymous lease");
        assert_eq!(
            (current.machine_id, current.mac_address),
            (owner, current_mac)
        );
        assert_eq!(current.interface_type, InterfaceType::Data);
        let saved = explored_endpoint(&env, bmc_ip).await?;
        assert_eq!(
            saved.report.machine_id, None,
            "host reports have no generated owner"
        );
        assert_eq!(saved.report.managers, endpoint.report.managers);
        env.endpoint_explorer.insert_endpoint_result(
            bmc_ip,
            Ok(report_with_evaluated_boot_interface(
                endpoint.report.clone(),
                target,
            )),
        );

        // The ad hoc path must compare the caller with this lease before lookup.
        let before = endpoint_explore_call_count(&env, bmc_ip);
        env.api
            .explore(Request::new(rpc::forge::BmcEndpointRequest {
                ip_address: bmc_ip.to_string(),
                mac_address: None,
            }))
            .await?;
        assert_eq!(
            endpoint_explore_call_count(&env, bmc_ip),
            before + 1,
            "{name}"
        );
        assert_eq!(
            endpoint_explore_target(&env, bmc_ip).as_ref(),
            target,
            "{name}"
        );

        // The mock records the actual argument; the canned payload separately
        // proves publication, not the explorer's construction of that payload.
        env.api
            .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
                ip_address: bmc_ip.to_string(),
            }))
            .await?;
        assert_eq!(
            endpoint_explore_call_count(&env, bmc_ip),
            before + 2,
            "{name}"
        );
        assert_eq!(
            endpoint_explore_target(&env, bmc_ip).as_ref(),
            target,
            "{name}"
        );
        let refreshed = explored_endpoint(&env, bmc_ip).await?;
        assert!(refreshed.report_version.version_nr() > saved.report_version.version_nr());
        assert_eq!(
            refreshed
                .report
                .machine_setup_status
                .as_ref()
                .expect("refreshed status")
                .evaluated_boot_interface,
            target.map(MachineBootInterfaceTarget::from)
        );

        if owner.is_some() {
            // Periodic discovery removes managed Data ports before probing.
            // Only the two explicit paths above reach validation for this case.
            continue;
        }

        // Use a distinct payload so a version bump cannot hide reuse of the
        // refresh report, then prove that periodic publication consumes the queue.
        let mut periodic_report =
            report_with_evaluated_boot_interface(endpoint.report.clone(), target);
        periodic_report.managers[0].firmware_version = Some("periodic-marker".into());
        env.endpoint_explorer
            .insert_endpoint_result(bmc_ip, Ok(periodic_report));
        env.api
            .re_explore_endpoint(Request::new(rpc::forge::ReExploreEndpointRequest {
                ip_address: bmc_ip.to_string(),
                if_version_match: None,
            }))
            .await?;
        assert!(explored_endpoint(&env, bmc_ip).await?.exploration_requested);
        env.run_site_explorer_iteration().await;
        assert_eq!(
            endpoint_explore_call_count(&env, bmc_ip),
            before + 3,
            "{name}"
        );
        assert_eq!(
            endpoint_explore_target(&env, bmc_ip).as_ref(),
            target,
            "{name}"
        );
        let periodic = explored_endpoint(&env, bmc_ip).await?;
        assert!(!periodic.exploration_requested);
        assert_eq!(
            periodic.report.managers[0].firmware_version.as_deref(),
            Some("periodic-marker")
        );
        assert!(periodic.report_version.version_nr() > refreshed.report_version.version_nr());
        assert_eq!(
            periodic
                .report
                .machine_setup_status
                .expect("periodic status")
                .evaluated_boot_interface,
            target.map(MachineBootInterfaceTarget::from)
        );

        if name == "same anonymous BMC" {
            // The lease and report agree here: only the caller-MAC guard can
            // reject reuse. A previous None call must not satisfy this assertion.
            let before = endpoint_explore_call_count(&env, bmc_ip);
            env.api
                .explore(Request::new(rpc::forge::BmcEndpointRequest {
                    ip_address: bmc_ip.to_string(),
                    mac_address: Some(other_mac.to_string()),
                }))
                .await?;
            assert_eq!(endpoint_explore_call_count(&env, bmc_ip), before + 1);
            assert_eq!(endpoint_explore_target(&env, bmc_ip), None);
        }
        if name == "reassigned anonymous BMC" {
            // Supplying the saved manager cannot override the new assignment.
            let before = endpoint_explore_call_count(&env, bmc_ip);
            env.api
                .explore(Request::new(rpc::forge::BmcEndpointRequest {
                    ip_address: bmc_ip.to_string(),
                    mac_address: Some(bmc.mac_address.to_string()),
                }))
                .await?;
            assert_eq!(endpoint_explore_call_count(&env, bmc_ip), before + 1);
            assert_eq!(endpoint_explore_target(&env, bmc_ip), None);
        }
    }

    // An explicit, attested manager remains usable when no assignment exists.
    sqlx::query("DELETE FROM machine_interface_addresses WHERE interface_id = $1")
        .bind(bmc.id)
        .execute(&env.pool)
        .await?;
    let before = endpoint_explore_call_count(&env, bmc_ip);
    env.api
        .explore(Request::new(rpc::forge::BmcEndpointRequest {
            ip_address: bmc_ip.to_string(),
            mac_address: Some(bmc.mac_address.to_string()),
        }))
        .await?;
    assert_eq!(endpoint_explore_call_count(&env, bmc_ip), before + 1);
    assert_eq!(endpoint_explore_target(&env, bmc_ip), Some(pair));
    Ok(())
}

/// A lookup failure is not an absent selector: explicit calls fail before the
/// probe, while periodic exploration preserves the request and retries it later.
#[sqlx_test]
async fn test_boot_target_lookup_failure_preserves_requests_until_recovery(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;
    let sibling_ip = mh.dpu().bmc_ip(&env.pool).await.expect("DPU BMC lease");
    let saved = explored_endpoint(&env, bmc_ip).await?;
    let mac = saved.boot_interface_mac.expect("retained host NIC");

    // Only the host needs inventory validation. Its sibling's absent selector
    // lets us prove that a lookup error does not prevent independent publication.
    set_endpoint_boot_interface_target(&env, sibling_ip, None).await?;
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(&[bmc_ip, sibling_ip], txn.as_mut())
        .await?;
    txn.commit().await?;
    let saved = explored_endpoint(&env, bmc_ip).await?;
    let sibling = explored_endpoint(&env, sibling_ip).await?;
    let before = endpoint_explore_call_count(&env, bmc_ip);
    let sibling_before = endpoint_explore_call_count(&env, sibling_ip);

    // Hide the lookup's policy column in this private database. Report writes
    // and ingestion's boot-ID updates still need the prediction table itself.
    sqlx::query("ALTER TABLE predicted_machine_interfaces RENAME COLUMN expected_network_segment_type TO unavailable_network_type")
        .execute(&env.pool)
        .await?;
    let ad_hoc = env
        .api
        .explore(Request::new(rpc::forge::BmcEndpointRequest {
            ip_address: bmc_ip.to_string(),
            mac_address: None,
        }))
        .await
        .expect_err("ad hoc lookup failure");
    let refresh = env
        .api
        .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: bmc_ip.to_string(),
        }))
        .await
        .expect_err("refresh lookup failure");
    for error in [ad_hoc, refresh] {
        assert_eq!(error.code(), tonic::Code::Internal);
        // Preserve the API's sanitization rather than exposing SQL details.
        assert_eq!(error.message(), "internal database error");
    }
    assert_eq!(endpoint_explore_call_count(&env, bmc_ip), before);
    assert_eq!(
        explored_endpoint(&env, bmc_ip).await?.report_version,
        saved.report_version
    );

    env.run_site_explorer_iteration().await;
    let skipped = explored_endpoint(&env, bmc_ip).await?;
    assert_eq!(skipped.report, saved.report);
    assert_eq!(skipped.report_version, saved.report_version);
    assert!(skipped.exploration_requested);
    assert_eq!(endpoint_explore_call_count(&env, bmc_ip), before);
    let completed = explored_endpoint(&env, sibling_ip).await?;
    assert!(completed.report_version.version_nr() > sibling.report_version.version_nr());
    assert!(!completed.exploration_requested);
    assert_eq!(
        endpoint_explore_call_count(&env, sibling_ip),
        sibling_before + 1
    );

    // Restore the same query dependency; the next iteration consumes the
    // original queued request without an operator submitting another one.
    sqlx::query("ALTER TABLE predicted_machine_interfaces RENAME COLUMN unavailable_network_type TO expected_network_segment_type")
        .execute(&env.pool)
        .await?;
    env.run_site_explorer_iteration().await;
    let recovered = explored_endpoint(&env, bmc_ip).await?;
    assert!(recovered.report_version.version_nr() > saved.report_version.version_nr());
    assert!(!recovered.exploration_requested);
    assert_eq!(endpoint_explore_call_count(&env, bmc_ip), before + 1);
    assert_eq!(
        endpoint_explore_target(&env, bmc_ip)
            .expect("recovered target")
            .mac_address(),
        mac
    );
    Ok(())
}

#[sqlx_test]
async fn test_refresh_endpoint_report_rejects_nonexistent_endpoint(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;

    let err = env
        .api
        .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: "99.99.99.99".to_string(),
        }))
        .await
        .unwrap_err();

    assert_eq!(err.code(), tonic::Code::NotFound);

    Ok(())
}

#[sqlx_test]
async fn test_refresh_endpoint_report_rejects_duplicate_refresh(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;
    let blocker = env.endpoint_explorer.block_next_exploration();
    let api = env.api.clone();
    let first_refresh = tokio::spawn(async move {
        api.refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: bmc_ip.to_string(),
        }))
        .await
    });
    blocker.wait_until_started().await;

    let err = env
        .api
        .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: bmc_ip.to_string(),
        }))
        .await
        .unwrap_err();

    blocker.release();
    first_refresh.await??;

    assert_eq!(err.code(), tonic::Code::AlreadyExists);
    assert!(
        err.message().contains(&bmc_ip.to_string()),
        "error should identify the locked endpoint"
    );

    Ok(())
}

#[sqlx_test]
async fn test_refresh_endpoint_report_lock_blocks_periodic_probe(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;

    env.api
        .re_explore_endpoint(Request::new(rpc::forge::ReExploreEndpointRequest {
            ip_address: bmc_ip.to_string(),
            if_version_match: None,
        }))
        .await?;

    let blocker = env.endpoint_explorer.block_next_exploration();
    let api = env.api.clone();
    let refresh = tokio::spawn(async move {
        api.refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: bmc_ip.to_string(),
        }))
        .await
    });
    blocker.wait_until_started().await;
    let calls_while_refreshing = endpoint_explore_call_count(&env, bmc_ip);

    env.run_site_explorer_iteration().await;

    assert_eq!(
        endpoint_explore_call_count(&env, bmc_ip),
        calls_while_refreshing,
        "periodic site explorer probe should be skipped while refresh lock is held"
    );

    blocker.release();
    refresh.await??;

    Ok(())
}

#[sqlx_test]
async fn test_refresh_endpoint_report_rejects_concurrent_report_update(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;
    let baseline = explored_endpoint(&env, bmc_ip).await?;

    let blocker = env.endpoint_explorer.block_next_exploration();
    let api = env.api.clone();
    let refresh = tokio::spawn(async move {
        api.refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: bmc_ip.to_string(),
        }))
        .await
    });
    blocker.wait_until_started().await;

    let mut concurrent_report = baseline.report.clone();
    concurrent_report.model = Some("concurrent update".to_string());
    let concurrent_target = MachineBootInterfaceTarget::MacOnly("02:00:00:00:00:77".parse()?);
    concurrent_report.machine_setup_status = Some(MachineSetupStatus {
        is_done: false,
        diffs: Vec::new(),
        evaluated_boot_interface: Some(concurrent_target.clone()),
    });
    let mut txn = env.pool.txn_begin().await?;
    assert_eq!(
        db::explored_endpoints::try_update(
            bmc_ip,
            baseline.report_version,
            &concurrent_report,
            baseline.waiting_for_explorer_refresh,
            &mut txn,
        )
        .await?,
        db::ConditionalWrite::Applied(()),
        "concurrent report update should succeed"
    );
    txn.commit().await?;
    let concurrent = explored_endpoint(&env, bmc_ip).await?;

    blocker.release();
    let error = refresh.await?.unwrap_err();

    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    let final_endpoint = explored_endpoint(&env, bmc_ip).await?;
    assert_eq!(
        final_endpoint.report_version, concurrent.report_version,
        "stale refresh must not overwrite the concurrent report"
    );
    assert_eq!(
        final_endpoint.report.model.as_deref(),
        Some("concurrent update")
    );
    assert_eq!(
        final_endpoint
            .report
            .machine_setup_status
            .and_then(|status| status.evaluated_boot_interface),
        Some(concurrent_target),
        "stale refresh must not replace the target correlated with the concurrent report"
    );

    Ok(())
}

#[sqlx_test]
async fn test_refresh_endpoint_report_failure_persists_error_and_bumps_version(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;
    let mut initial = explored_endpoint(&env, bmc_ip).await?;
    let preserved_target = initial
        .boot_interface_target()
        .expect("managed-host fixture should retain a boot-interface target");
    initial.report.machine_setup_status = Some(MachineSetupStatus {
        is_done: true,
        diffs: Vec::new(),
        evaluated_boot_interface: Some(preserved_target.clone()),
    });
    let mut txn = env.pool.txn_begin().await?;
    assert_eq!(
        db::explored_endpoints::try_update(
            bmc_ip,
            initial.report_version,
            &initial.report,
            initial.waiting_for_explorer_refresh,
            &mut txn,
        )
        .await?,
        db::ConditionalWrite::Applied(())
    );
    txn.commit().await?;
    let initial_version = explored_endpoint(&env, bmc_ip).await?.report_version;
    env.endpoint_explorer.insert_endpoint_result(
        bmc_ip,
        Err(EndpointExplorationError::Unreachable {
            details: Some("refresh failure".to_string()),
        }),
    );

    env.api
        .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: bmc_ip.to_string(),
        }))
        .await?;

    let refreshed = explored_endpoint(&env, bmc_ip).await?;
    assert!(
        refreshed.report_version.version_nr() > initial_version.version_nr(),
        "failed refresh should still bump report version"
    );
    assert!(
        refreshed.report.last_exploration_error.is_some(),
        "failed refresh should persist the exploration error"
    );
    assert_eq!(
        refreshed
            .report
            .machine_setup_status
            .and_then(|status| status.evaluated_boot_interface),
        Some(preserved_target),
        "failed refresh should preserve the last successful target-correlated observation"
    );

    Ok(())
}

#[sqlx_test]
async fn test_refresh_endpoint_report_clears_pending_requested_exploration(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let mh = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip = host_bmc_ip(&env, &mh).await?;

    env.api
        .re_explore_endpoint(Request::new(rpc::forge::ReExploreEndpointRequest {
            ip_address: bmc_ip.to_string(),
            if_version_match: None,
        }))
        .await?;
    assert!(explored_endpoint(&env, bmc_ip).await?.exploration_requested);

    env.api
        .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: bmc_ip.to_string(),
        }))
        .await?;

    assert!(
        !explored_endpoint(&env, bmc_ip).await?.exploration_requested,
        "refresh should clear the pending requested exploration so the endpoint is not immediately probed again as priority work"
    );

    Ok(())
}

#[sqlx_test]
async fn test_refresh_endpoint_report_lock_is_per_endpoint(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;
    let mh_a = common::api_fixtures::create_managed_host(&env).await;
    let mh_b = common::api_fixtures::create_managed_host(&env).await;
    let bmc_ip_a = host_bmc_ip(&env, &mh_a).await?;
    let bmc_ip_b = host_bmc_ip(&env, &mh_b).await?;
    let initial_version_b = explored_endpoint(&env, bmc_ip_b).await?.report_version;
    let blocker = env.endpoint_explorer.block_next_exploration();
    let api = env.api.clone();
    let refresh_a = tokio::spawn(async move {
        api.refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: bmc_ip_a.to_string(),
        }))
        .await
    });
    blocker.wait_until_started().await;

    env.api
        .refresh_endpoint_report(Request::new(rpc::forge::RefreshEndpointReportRequest {
            ip_address: bmc_ip_b.to_string(),
        }))
        .await?;

    let refreshed_b = explored_endpoint(&env, bmc_ip_b).await?;
    assert!(
        refreshed_b.report_version.version_nr() > initial_version_b.version_nr(),
        "lock for endpoint {bmc_ip_a} should not block refresh for endpoint {bmc_ip_b}"
    );

    blocker.release();
    refresh_a.await??;

    Ok(())
}

/// Retention recovery is centralized at row creation, so even a static
/// preallocation (a declared `fixed_ip` reservation) recovers a retained
/// boot interface id -- the pair must not depend on WHICH path recreates
/// the row after a force-delete.
#[sqlx_test]
async fn test_preallocated_interface_recovers_retained_boot_interface_id(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = common::api_fixtures::create_test_env(pool.clone()).await;

    let mac: MacAddress = "aa:55:66:77:88:99".parse()?;
    // An external static IP: preallocation homes it on the
    // static-assignments anchor segment, no fixture segment needed.
    let static_ip: std::net::IpAddr = "203.0.113.7".parse()?;

    // A prior row for this MAC was deleted with its boot pair retained.
    let mut txn = env.pool.txn_begin().await?;
    db::retained_boot_interface::upsert(txn.as_mut(), mac, "NIC.Static.1-1-1").await?;
    txn.commit().await?;

    // The static reservation recreates the row (the path a declared
    // fixed_ip takes via DHCP discover or site-explorer reconciliation).
    let mut txn = env.pool.txn_begin().await?;
    db::machine_interface::preallocate_machine_interface(txn.as_mut(), mac, static_ip, None)
        .await?;
    txn.commit().await?;

    let interfaces = db::machine_interface::find_by_mac_address(&env.pool, mac).await?;
    assert_eq!(interfaces.len(), 1);
    assert_eq!(
        interfaces[0].boot_interface_id.as_deref(),
        Some("NIC.Static.1-1-1"),
        "a preallocation-created row recovers the retained boot interface id"
    );
    assert!(
        db::retained_boot_interface::find_by_mac(&env.pool, mac, None)
            .await?
            .is_none(),
        "the retention record is consumed once applied"
    );

    Ok(())
}

/// The expiry sweep removes only records older than the configured window
/// -- and removes nothing when no window is set (records wait forever for
/// their machine to come back).
#[sqlx_test]
async fn test_retained_boot_interface_sweep_removes_only_expired_records(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let _env = common::api_fixtures::create_test_env(pool.clone()).await;

    let old_mac: MacAddress = "aa:bb:cc:00:00:01".parse()?;
    let recent_mac: MacAddress = "aa:bb:cc:00:00:02".parse()?;

    let mut txn = pool.txn_begin().await?;
    db::retained_boot_interface::upsert(txn.as_mut(), old_mac, "NIC.Old.1-1-1").await?;
    db::retained_boot_interface::upsert(txn.as_mut(), recent_mac, "NIC.Recent.1-1-1").await?;
    // Age one record past the window.
    sqlx::query(
        "UPDATE retained_boot_interfaces SET recorded_at = NOW() - INTERVAL '2 hours' \
         WHERE mac_address = $1",
    )
    .bind(old_mac)
    .execute(txn.as_mut())
    .await?;
    txn.commit().await?;

    // No window -> nothing is swept.
    let mut txn = pool.txn_begin().await?;
    assert_eq!(
        db::retained_boot_interface::delete_expired(txn.as_mut(), None).await?,
        0,
        "without a window the sweep must leave every record in place"
    );
    let swept =
        db::retained_boot_interface::delete_expired(txn.as_mut(), Some(chrono::Duration::hours(1)))
            .await?;
    assert_eq!(swept, 1, "only the aged-out record is swept");
    assert!(
        db::retained_boot_interface::find_by_mac(txn.as_mut(), old_mac, None)
            .await?
            .is_none(),
        "the aged-out record is gone"
    );
    assert_eq!(
        db::retained_boot_interface::find_by_mac(txn.as_mut(), recent_mac, None)
            .await?
            .as_deref(),
        Some("NIC.Recent.1-1-1"),
        "the in-window record survives the sweep"
    );
    txn.rollback().await?;

    Ok(())
}
