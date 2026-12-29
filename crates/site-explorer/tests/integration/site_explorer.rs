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
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bmc_explorer::test_support::generate_managed_host_reports;
use bmc_mock::HardwareType;
use bmc_platform::{PowerState as BmcPowerState, ResetType};
use carbide_instrument::testing::capture_logs_on_current_thread;
use carbide_redfish::libredfish::test_support::RedfishSim;
use carbide_secrets::SecretsError;
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialManager, CredentialReader, CredentialWriter,
    Credentials, DpfBmcRotationCandidate,
};
use carbide_secrets::test_support::credentials::TestCredentialManager;
use carbide_site_explorer::EndpointExplorationServiceError;
use carbide_site_explorer::config::SiteExplorerConfig;
use carbide_site_explorer::test_support::MockBmcRootReader;
use carbide_test_harness::network::segment::TestNetworkSegment;
use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::SitewideRootReader;
use carbide_test_harness::test_support::fixture_config::{
    DpuConfigExt as _, FixtureDefault as _, ManagedHostConfigExt as _,
};
use carbide_uuid::machine::{MachineId, MachineType};
use db::explored_endpoints::EndpointReportNotCurrent;
use db::sku::CURRENT_SKU_VERSION;
use db::work_lock_manager::{self, AcquireLockError, WorkerId};
use db::{ConditionalWrite, ObjectFilter, TransactionVending as _, dpf_bmc_rotation as recovery};
use itertools::Itertools;
use mac_address::MacAddress;
use model::allocation_type::AllocationType;
use model::bmc_suppression::{BmcSuppressionSource, BmcSuppressionSubsystem, NewBmcSuppression};
use model::expected_machine::{
    ExpectedInterface, ExpectedMachine, ExpectedMachineData, HostDpuPolicy,
};
use model::hardware_info::{DmiData, HardwareInfo};
use model::machine::machine_id::from_hardware_info_with_type;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{
    AnyMachine, CURRENT_STATE_MODEL_VERSION, LoadSnapshotOptions, ManagedHostState,
};
use model::machine_boot_interface::{
    BootInterfaceSelectionSource, MachineBootInterface, MachineBootInterfaceTarget,
};
use model::metadata::Metadata;
use model::site_explorer::{
    BlueFieldOperatingMode, Chassis, ChassisAssembly, ComponentIntegrityEntry, ComputerSystem,
    EndpointExplorationError, EndpointExplorationReport, EndpointType, ExploredDpu,
    ExploredManagedHost, InitialBmcResetPhase, Inventory, NetworkAdapter, PowerState,
    PreingestionState, Service, UefiDevicePath,
};
use model::test_support::{DpuConfig, ManagedHostConfig};
use rpc::forge::GetSiteExplorationRequest;
use rpc::site_explorer::ExploredDpu as RpcExploredDpu;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tonic::Request;

use crate::env::Env;

fn bmc_root_key(mac: MacAddress) -> CredentialKey {
    CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::BmcRoot {
            bmc_mac_address: mac,
        },
    }
}

async fn credential_test_env(
    pool: PgPool,
) -> Result<(Env, Arc<TestCredentialManager>, Arc<RedfishSim>), Box<dyn std::error::Error>> {
    let credentials = Arc::new(TestCredentialManager::default());
    credentials
        .set_credentials(
            &CredentialKey::BmcCredentials {
                credential_type: BmcCredentialType::SiteWideRoot,
            },
            &Credentials::new("", "test-sitewide-password"),
        )
        .await
        .expect("test credential store operation");
    let (env, sim) = credential_env_with_manager(pool, credentials.clone()).await;
    Ok((env, credentials, sim))
}

async fn credential_env_with_manager(
    pool: PgPool,
    credentials: Arc<dyn CredentialManager>,
) -> (Env, Arc<RedfishSim>) {
    let sim = Arc::new(RedfishSim::default());
    sim.set_service_root_product(Some("BlueField-3 DPU".to_string()));
    sim.seed_user("root", "0penBmc");
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .with_api_builder_fn({
            let sim = sim.clone();
            move |b| {
                b.with_credential_manager(credentials)
                    .with_redfish_pool(sim)
            }
        })
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let underlay_segment = test_harness
        .network_controller()
        .create_underlay_segment(&domain)
        .await;
    (
        Env {
            pool,
            underlay_segment,
            test_harness,
        },
        sim,
    )
}

#[sqlx_test]
async fn reconciliation_shares_one_sitewide_root_snapshot_per_iteration(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use db::credential_rotation::{
        CredentialRotationType, device_rotation_status, set_next_target_version,
    };

    let reader = Arc::new(SitewideRootReader::default());
    let store = reader.store.clone();
    let (env, _) = credential_env_with_manager(pool, reader.manager()).await;
    let explorer = env
        .test_harness
        .site_explorer_builder(SiteExplorerConfig::default())
        .with_credential_reader(env.api().credential_manager().clone())
        .build();
    let mock = explorer.endpoint_explorer();

    let mut first = vec![
        env.new_machine("02:00:00:00:15:01", "Vendor"),
        env.new_machine("02:00:00:00:15:02", "Vendor"),
    ];
    first.discover_dhcp(env.api()).await?;
    let before = reader.read_count();
    explorer.run_single_iteration().await?;
    assert_eq!(reader.read_count() - before, 1);

    // Leave v0 readable so a stale lookup would enroll the new BMC with the wrong password.
    store
        .set_credentials(
            &CredentialKey::BmcCredentials {
                credential_type: BmcCredentialType::site_wide_root(1),
            },
            &Credentials::new("", "rotated-sitewide-password"),
        )
        .await
        .expect("stage the next site-wide BMC credential");
    let mut txn = env.pool.txn_begin().await?;
    let rotation = set_next_target_version(
        txn.as_mut(),
        CredentialRotationType::Bmc,
        0,
        serde_json::json!({}),
    )
    .await?;
    assert!(matches!(rotation, ConditionalWrite::Applied(_)));
    txn.commit().await?;

    for bmc in &first {
        mock.insert_endpoint_result(bmc.ip.parse()?, Ok(EndpointExplorationReport::default()));
    }
    let mut next = env.new_machine("02:00:00:00:15:03", "Vendor");
    next.discover_dhcp(env.api()).await?;
    let before = reader.read_count();
    explorer.run_single_iteration().await?;
    assert_eq!(reader.read_count() - before, 1);

    for (mac, version, password) in [
        (first[0].mac, 0, "test-sitewide-bmc-password"),
        (first[1].mac, 0, "test-sitewide-bmc-password"),
        (next.mac, 1, "rotated-sitewide-password"),
    ] {
        assert_eq!(
            store.get_credentials(&bmc_root_key(mac)).await.unwrap(),
            Some(Credentials::new("root", password)),
        );
        let enrolled = device_rotation_status(&env.pool, CredentialRotationType::Bmc, mac)
            .await?
            .expect("BMC must be enrolled");
        assert_eq!(enrolled.current_version, Some(version), "{mac}");
    }
    Ok(())
}

#[sqlx_test]
async fn periodic_plan_loads_selected_bmc_credentials_once_with_bounded_concurrency(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, credentials, sim) = credential_test_env(pool).await?;
    sim.set_enforce_auth(true);
    let mut bmcs = vec![
        env.new_machine("02:00:00:00:10:01", "Vendor"),
        env.new_machine("02:00:00:00:10:02", "Vendor"),
        env.new_machine("02:00:00:00:10:03", "Vendor"),
        env.new_machine("02:00:00:00:10:04", "Vendor"),
    ];
    bmcs.discover_dhcp(env.api()).await?;
    let alias = "2001:db8::10".parse()?;
    let missing_alias = "2001:db8::11".parse()?;
    let selected = [
        bmcs[0].ip.parse()?,
        alias,
        bmcs[1].ip.parse()?,
        missing_alias,
        bmcs[2].ip.parse()?,
    ];
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        ..Default::default()
    };
    let mut txn = env.pool.txn_begin().await?;
    for (mac, alias) in [(bmcs[0].mac, alias), (bmcs[1].mac, missing_alias)] {
        let interfaces = db::machine_interface::find_by_mac_address(txn.as_mut(), mac).await?;
        db::machine_interface_address::insert(
            txn.as_mut(),
            interfaces[0].id,
            alias,
            AllocationType::Dhcp,
        )
        .await?;
    }
    for address in selected {
        db::explored_endpoints::insert(address, &report, false, txn.as_mut()).await?;
    }
    db::explored_endpoints::request_exploration_for_addresses(&selected, txn.as_mut()).await?;
    txn.commit().await?;
    let [stored_mac, missing_mac, failing_mac] = [bmcs[0].mac, bmcs[1].mac, bmcs[2].mac];
    credentials
        .set_credentials(
            &bmc_root_key(stored_mac),
            &Credentials::new("root", "stored-password"),
        )
        .await
        .expect("test credential store operation");
    let vault_failure = || SecretsError::GenericError(eyre::eyre!("injected vault failure"));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (started, mut loads) = mpsc::unbounded_channel();
    let reader = MockBmcRootReader::new({
        let (active, peak, release, credentials) = (
            active.clone(),
            peak.clone(),
            release.clone(),
            credentials.clone(),
        );
        move |mac| {
            assert!(
                [stored_mac, missing_mac, failing_mac].contains(&mac),
                "loaded an endpoint outside the selected plan"
            );
            let (active, peak, release, credentials, started) = (
                active.clone(),
                peak.clone(),
                release.clone(),
                credentials.clone(),
                started.clone(),
            );
            Box::pin(async move {
                peak.fetch_max(
                    active.fetch_add(1, Ordering::Relaxed) + 1,
                    Ordering::Relaxed,
                );
                started.send(mac).unwrap();
                release.acquire().await.unwrap().forget();
                let result = if mac == failing_mac {
                    Err(vault_failure())
                } else {
                    credentials.get_credentials(&bmc_root_key(mac)).await
                };
                active.fetch_sub(1, Ordering::Relaxed);
                result
            })
        }
    });
    let explorer = env
        .test_harness
        .site_explorer_builder(SiteExplorerConfig {
            explorations_per_run: 0,
            concurrent_explorations: 2,
            ..Default::default()
        })
        .with_credential_reader(reader)
        .build();
    let mock = explorer.endpoint_explorer();
    mock.insert_endpoints(selected.map(|address| (address, report.clone())).to_vec());
    let release_loads = async {
        let first = loads.recv().await.unwrap();
        let second = loads.recv().await.unwrap();
        assert_eq!(mock.explore_endpoint_call_count(), 0);
        assert!(sim.create_client_calls().is_empty());
        release.add_permits(1);
        let third = loads.recv().await.unwrap();
        release.add_permits(2);
        [first, second, third]
    };
    let (iteration, observed) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(explorer.run_single_iteration(), release_loads)
    })
    .await?;
    iteration?;
    assert_eq!(peak.load(Ordering::Relaxed), 2);
    assert_eq!(
        observed.into_iter().sorted().collect::<Vec<_>>(),
        [stored_mac, missing_mac, failing_mac]
    );
    assert!(
        loads.try_recv().is_err(),
        "an alias or reconciliation must not reload root credentials"
    );
    let probed = mock
        .explore_endpoint_calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.ip_address)
        .sorted()
        .collect::<Vec<_>>();
    assert_eq!(probed, selected[..2]);
    assert!(
        sim.create_client_calls()
            .iter()
            .all(|call| call.host == selected[2].to_string())
    );
    assert!(!sim.auth_attempts().is_empty());
    // A second initialization of this MAC would try the now-stale factory
    // password again, even if it reused the same representative address.
    assert!(sim.auth_attempts().iter().all(|attempt| attempt.authorized));
    assert_eq!(
        credentials
            .get_credentials(&bmc_root_key(missing_mac))
            .await
            .expect("test credential store operation"),
        Some(Credentials::new("root", "test-sitewide-password"))
    );
    assert_eq!(
        sim.user_password("root").as_deref(),
        Some("test-sitewide-password")
    );
    let reports = db::explored_endpoints::find_all(&env.pool).await?;
    for address in &selected[2..4] {
        let endpoint = reports
            .iter()
            .find(|report| report.address == *address)
            .unwrap();
        assert!(endpoint.exploration_requested);
        assert_eq!(endpoint.report_version.version_nr(), 1);
        assert!(endpoint.report.last_exploration_error.is_none());
    }
    let failed = reports
        .iter()
        .find(|report| report.address == selected[4])
        .unwrap();
    assert_eq!(
        failed.report.last_exploration_error.as_ref(),
        Some(&EndpointExplorationError::SecretsEngineError {
            cause: vault_failure().to_string(),
        })
    );
    assert!(!failed.exploration_requested);

    // The same loader now reads the credential persisted by real reconciliation.
    // Leave its synchronization gate open for subsequent iterations.
    release.add_permits(10);
    let redfish_calls = sim.create_client_calls();
    explorer.run_single_iteration().await?;
    assert_eq!(loads.try_recv()?, missing_mac);
    assert!(loads.try_recv().is_err());
    assert_eq!(sim.create_client_calls(), redfish_calls);
    let probed = mock.explore_endpoint_calls.lock().unwrap()[2..]
        .iter()
        .map(|call| call.ip_address)
        .sorted()
        .collect::<Vec<_>>();
    assert_eq!(probed, selected[2..4]);
    let reports = db::explored_endpoints::find_all(&env.pool).await?;
    for address in &selected[2..4] {
        let endpoint = reports
            .iter()
            .find(|report| report.address == *address)
            .unwrap();
        assert!(!endpoint.exploration_requested);
        assert_eq!(endpoint.report_version.version_nr(), 2);
    }

    // Recovery has its own round-robin counter. Its first batch must report the
    // missing drain check on IPv4 even though credential setup already ran.
    let mut txn = env.pool.txn_begin().await?;
    let host = model::test_support::machine_snapshot::host_machine_id();
    let operation_id = uuid::Uuid::new_v4();
    db::dpf_bmc_rotation::insert(
        txn.as_mut(),
        &db::dpf_bmc_rotation::Recovery {
            device_mac: missing_mac,
            operation_id,
            host_machine_id: host.to_string(),
            host_dpf_id: "02-00-00-00-00-10".to_string(),
            previous_version: Some(0),
            target_version: 1,
            patch_pending: false,
            detached: false,
        },
    )
    .await?;
    db::dpf_bmc_rotation::detach(txn.as_mut(), &host, &[missing_mac]).await?;
    db::explored_endpoints::request_exploration_for_addresses(&selected[2..4], txn.as_mut())
        .await?;
    txn.commit().await?;
    explorer.run_single_iteration().await?;
    assert_eq!(mock.explore_endpoint_call_count(), 4);
    assert_eq!(sim.create_client_calls(), redfish_calls);
    let pending = db::dpf_bmc_rotation::get(&env.pool, missing_mac)
        .await?
        .unwrap();
    assert_eq!(pending.operation_id, operation_id);
    let reports = db::explored_endpoints::find_all(&env.pool).await?;
    let failed = reports.iter().find(|e| e.address == selected[2]).unwrap();
    assert!(
        matches!(&failed.report.last_exploration_error, Some(EndpointExplorationError::Other { details }) if details.contains("drained"))
    );
    assert!(!failed.exploration_requested);
    let waiting = reports.iter().find(|e| e.address == missing_alias).unwrap();
    assert!(waiting.exploration_requested);
    assert_eq!(waiting.report_version.version_nr(), 2);
    assert!(waiting.report.last_exploration_error.is_none());
    Ok(())
}

#[sqlx_test]
async fn credential_reconciliation_batches_rotate_aliases_and_share_probe_concurrency(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, credentials, sim) = credential_test_env(pool).await?;
    let explorer = env
        .test_harness
        .site_explorer_builder(SiteExplorerConfig {
            explorations_per_run: 0,
            concurrent_explorations: 2,
            ..Default::default()
        })
        .with_credential_reader(credentials.clone())
        .build();
    let mock = explorer.endpoint_explorer();
    // Empty iterations must not contact a BMC or advance round-robin selection.
    explorer.run_single_iteration().await?;
    assert!(sim.create_client_calls().is_empty());
    let mut bmcs = vec![
        env.new_machine("02:00:00:00:12:01", "Vendor"),
        env.new_machine("02:00:00:00:12:02", "Vendor"),
        env.new_machine("02:00:00:00:12:03", "Vendor"),
    ];
    bmcs.discover_dhcp(env.api()).await?;
    let [first_mac, ready_mac, second_mac] = [bmcs[0].mac, bmcs[1].mac, bmcs[2].mac];
    let [first_ipv4, first_ipv6, second_ipv4, second_ipv6, ready]: [IpAddr; 5] = [
        bmcs[0].ip.parse()?,
        "2001:db8::12".parse()?,
        bmcs[2].ip.parse()?,
        "2001:db8::13".parse()?,
        bmcs[1].ip.parse()?,
    ];
    let addresses = [first_ipv4, first_ipv6, second_ipv4, second_ipv6, ready];
    let initial = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        ..Default::default()
    };
    let mut txn = env.pool.txn_begin().await?;
    for (mac, ip) in [(first_mac, first_ipv6), (second_mac, second_ipv6)] {
        let interfaces = db::machine_interface::find_by_mac_address(txn.as_mut(), mac).await?;
        db::machine_interface_address::insert(
            txn.as_mut(),
            interfaces[0].id,
            ip,
            AllocationType::Dhcp,
        )
        .await?;
    }
    for ip in addresses {
        db::explored_endpoints::insert(ip, &initial, false, txn.as_mut()).await?;
    }
    db::explored_endpoints::request_exploration_for_addresses(&addresses, txn.as_mut()).await?;
    txn.commit().await?;
    mock.insert_endpoints(addresses.map(|address| (address, initial.clone())).to_vec());
    credentials
        .set_credentials(
            &bmc_root_key(ready_mac),
            &Credentials::new("root", "initialized"),
        )
        .await
        .expect("test credential store operation");
    // Keep both devices uninitialized across batches and exercise real write-failure persistence.
    credentials.set_set_credentials_failure(true);
    let (paused, resume) = sim.pause_next_client_creation();
    let inventory = mock.block_next_exploration();
    let (iteration, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(explorer.run_single_iteration(), async {
            paused.await.unwrap();
            inventory.wait_until_started().await;
            assert_eq!(mock.explore_endpoint_call_count(), 1);
            // The first credential operation and inventory hold both permits;
            // no call for the second MAC can have started.
            let calls = sim.create_client_calls();
            assert!(!calls.is_empty());
            assert!(calls.iter().all(|call| call.host == first_ipv4.to_string()));
            drop(resume);
            inventory.release();
        })
    })
    .await?;
    iteration?;
    let targets = sim
        .create_client_calls()
        .into_iter()
        .map(|call| call.host)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        targets,
        [first_ipv4.to_string(), second_ipv4.to_string()]
            .into_iter()
            .collect()
    );
    let reports = db::explored_endpoints::find_all(&env.pool).await?;
    for endpoint in reports
        .iter()
        .filter(|e| e.address == first_ipv4 || e.address == second_ipv4)
    {
        assert!(matches!(
            endpoint.report.last_exploration_error,
            Some(EndpointExplorationError::SetCredentials { .. })
        ));
        assert!(!endpoint.exploration_requested);
    }
    for endpoint in reports
        .iter()
        .filter(|e| e.address == first_ipv6 || e.address == second_ipv6)
    {
        assert!(endpoint.report.last_exploration_error.is_none());
        assert!(endpoint.exploration_requested);
        assert_eq!(endpoint.report_version.version_nr(), 1);
    }
    let before = sim.create_client_calls().len();
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(&addresses[..4], txn.as_mut())
        .await?;
    txn.commit().await?;
    explorer.run_single_iteration().await?;
    let targets = sim.create_client_calls()[before..]
        .iter()
        .map(|call| call.host.clone())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        targets,
        [first_ipv6.to_string(), second_ipv6.to_string()]
            .into_iter()
            .collect()
    );
    assert_eq!(mock.explore_endpoint_call_count(), 1);
    for mac in [first_mac, second_mac] {
        assert_eq!(
            credentials
                .get_credentials(&bmc_root_key(mac))
                .await
                .expect("test credential store operation"),
            None
        );
    }

    credentials.set_set_credentials_failure(false);
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(&addresses[..4], txn.as_mut())
        .await?;
    txn.commit().await?;
    explorer.run_single_iteration().await?;
    for mac in [first_mac, second_mac] {
        assert_eq!(
            credentials
                .get_credentials(&bmc_root_key(mac))
                .await
                .expect("test credential store operation"),
            Some(Credentials::new("root", "test-sitewide-password"))
        );
    }
    assert_eq!(
        mock.explore_endpoint_call_count(),
        1,
        "successful credential writes must defer inventory"
    );
    let calls = sim.create_client_calls();
    explorer.run_single_iteration().await?;
    assert_eq!(sim.create_client_calls(), calls);
    let probed = mock.explore_endpoint_calls.lock().unwrap()[1..]
        .iter()
        .map(|call| call.ip_address)
        .sorted()
        .collect::<Vec<_>>();
    assert_eq!(
        probed,
        addresses[..4].iter().copied().sorted().collect::<Vec<_>>()
    );
    Ok(())
}

#[sqlx_test]
async fn credential_reconciliation_and_inventory_follow_plan_order(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, credentials, sim) = credential_test_env(pool).await?;
    let mut bmcs = vec![
        env.new_machine("02:00:00:00:13:01", "Vendor"),
        env.new_machine("02:00:00:00:13:02", "Vendor"),
    ];
    bmcs.discover_dhcp(env.api()).await?;
    let missing_mac = bmcs[0].mac;
    let missing: IpAddr = bmcs[0].ip.parse()?;
    let alias: IpAddr = "2001:db8::14".parse()?;
    let ready: IpAddr = bmcs[1].ip.parse()?;
    let initial = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        ..Default::default()
    };
    let mut txn = env.pool.txn_begin().await?;
    let interfaces = db::machine_interface::find_by_mac_address(txn.as_mut(), missing_mac).await?;
    db::machine_interface_address::insert(
        txn.as_mut(),
        interfaces[0].id,
        alias,
        AllocationType::Dhcp,
    )
    .await?;
    for address in [missing, alias, ready] {
        db::explored_endpoints::insert(address, &initial, false, txn.as_mut()).await?;
    }
    txn.commit().await?;
    credentials
        .set_credentials(
            &bmc_root_key(bmcs[1].mac),
            &Credentials::new("root", "initialized"),
        )
        .await
        .expect("test credential store operation");
    credentials.set_set_credentials_failure(true);
    for priority_reconciliation in [false, true] {
        let explorer = env
            .test_harness
            .site_explorer_builder(SiteExplorerConfig {
                explorations_per_run: 3,
                concurrent_explorations: 1,
                ..Default::default()
            })
            .with_credential_reader(credentials.clone())
            .build();
        let mock = explorer.endpoint_explorer();
        mock.insert_endpoints(vec![(ready, initial.clone())]);
        let mut txn = env.pool.txn_begin().await?;
        for endpoint in db::explored_endpoints::find_all(txn.as_mut()).await? {
            assert_eq!(
                db::explored_endpoints::try_update(
                    endpoint.address,
                    endpoint.report_version,
                    &initial,
                    false,
                    txn.as_mut(),
                )
                .await?,
                ConditionalWrite::Applied(()),
            );
        }
        // The routine inventory report is explicitly older than representative IPv4.
        // Using the representative's own position would admit inventory first even
        // when this MAC's IPv6 alias occupies the priority tier.
        for (address, version) in [(ready, "V1-T1"), (missing, "V1-T2")] {
            sqlx::query("UPDATE explored_endpoints SET version=$1 WHERE address=$2")
                .bind(version.parse::<config_version::ConfigVersion>()?)
                .bind(address)
                .execute(txn.as_mut())
                .await?;
        }
        db::explored_endpoints::request_exploration_for_addresses(
            &[if priority_reconciliation {
                alias
            } else {
                ready
            }],
            txn.as_mut(),
        )
        .await?;
        txn.commit().await?;
        let before = sim.create_client_calls();
        let (paused, resume) = sim.pause_next_client_creation();
        let inventory = mock.block_next_exploration();
        let (iteration, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(explorer.run_single_iteration(), async {
                if priority_reconciliation {
                    paused.await.unwrap();
                    assert_eq!(mock.explore_endpoint_call_count(), 0);
                    drop(resume);
                    inventory.wait_until_started().await;
                    inventory.release();
                } else {
                    inventory.wait_until_started().await;
                    assert_eq!(sim.create_client_calls(), before);
                    inventory.release();
                    paused.await.unwrap();
                    drop(resume);
                }
            })
        })
        .await?;
        iteration?;
        let calls = sim.create_client_calls();
        assert!(calls.len() > before.len());
        assert!(
            calls[before.len()..]
                .iter()
                .all(|call| call.host == missing.to_string())
        );
        assert_eq!(mock.explore_endpoint_call_count(), 1);
    }
    Ok(())
}

const DPF_TARGET_PASSWORD: &str = "pending-password";

/// A force-deleted DPU with a routine IPv4 report and a requested IPv6 alias.
async fn pending_dpf_bmc(
    env: &Env,
    last_error: Option<EndpointExplorationError>,
) -> Result<(MacAddress, IpAddr, IpAddr), Box<dyn std::error::Error>> {
    let mut bmc = env.new_machine("02:00:00:00:15:01", "Vendor");
    bmc.discover_dhcp(env.api()).await?;
    let address = bmc.ip.parse()?;
    let alias = "2001:db8::15".parse()?;
    let mut txn = env.pool.txn_begin().await?;
    let interfaces = db::machine_interface::find_by_mac_address(txn.as_mut(), bmc.mac).await?;
    db::machine_interface_address::insert(
        txn.as_mut(),
        interfaces[0].id,
        alias,
        AllocationType::Dhcp,
    )
    .await?;
    for (ip, error) in [(address, last_error), (alias, None)] {
        let report = EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            last_exploration_error: error,
            ..Default::default()
        };
        db::explored_endpoints::insert(ip, &report, false, &mut txn).await?;
    }
    db::explored_endpoints::request_exploration_for_addresses(&[alias], &mut txn).await?;

    let host = model::test_support::machine_snapshot::host_machine_id();
    let operation_id = uuid::Uuid::new_v4();
    recovery::insert(
        &mut txn,
        &recovery::Recovery {
            device_mac: bmc.mac,
            operation_id,
            host_machine_id: host.to_string(),
            host_dpf_id: "02-00-00-00-15-10".to_string(),
            previous_version: Some(2),
            target_version: 3,
            patch_pending: false,
            detached: false,
        },
    )
    .await?;
    recovery::set_patch_pending(&mut txn, bmc.mac, operation_id, true).await?;
    recovery::detach(&mut txn, &host, &[bmc.mac]).await?;
    txn.commit().await?;
    let target = CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::DpfBmcRotation {
            operation_id: *operation_id.as_bytes(),
            candidate: DpfBmcRotationCandidate::Target,
        },
    };
    env.api()
        .credential_manager()
        .set_credentials(&target, &Credentials::new("root", DPF_TARGET_PASSWORD))
        .await
        .unwrap();
    Ok((bmc.mac, address, alias))
}

#[sqlx_test]
async fn periodic_dpf_recovery_defers_inventory_for_both_aliases_until_after_cleanup(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, store, sim) = credential_test_env(pool).await?;
    let (mac, address, alias) = pending_dpf_bmc(&env, None).await?;
    sim.set_enforce_auth(true);
    sim.seed_user("root", DPF_TARGET_PASSWORD);
    let reader = MockBmcRootReader::new({
        let store = store.clone();
        move |selected| {
            assert_eq!(selected, mac);
            let store = store.clone();
            Box::pin(async move { store.get_credentials(&bmc_root_key(selected)).await })
        }
    });
    let explorer = env
        .test_harness
        .site_explorer_builder(SiteExplorerConfig::default())
        .with_credential_reader(reader)
        .with_dpf_recovery(sim.clone(), Box::new(|_, _| Box::pin(async { Ok(true) })))
        .build();
    let mock = explorer.endpoint_explorer();
    let root = bmc_root_key(mac);
    let reports = async || {
        let mut endpoints = db::explored_endpoints::find_all(&env.pool).await.unwrap();
        endpoints.sort_unstable_by_key(|endpoint| endpoint.address);
        endpoints
    };

    // A refresh must see the same endpoint guard while recovery verifies the password.
    assert!(store.get_credentials(&root).await.unwrap().is_none());
    let (paused, resume) = sim.pause_next_client_creation();
    let (iteration, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(explorer.run_single_iteration(), async {
            paused.await.unwrap();
            let result = explorer
                .endpoint_exploration_service()
                .refresh_endpoint_report(address, env.api().instrumentation())
                .await;
            assert!(matches!(
                result,
                Err(EndpointExplorationServiceError::AlreadyInProgress(ip)) if ip == address
            ));
            drop(resume);
        })
    })
    .await?;
    iteration?;
    assert_eq!(
        store.get_credentials(&root).await.unwrap(),
        Some(Credentials::new("root", DPF_TARGET_PASSWORD))
    );
    // A second operation on the same MAC could already have cleared this row.
    assert!(!recovery::get(&env.pool, mac).await?.unwrap().patch_pending);
    let verified = reports().await;
    assert!(matches!(
        &verified[0].report.last_exploration_error,
        Some(EndpointExplorationError::Other { details })
            if details.contains("waiting to finish recovery cleanup")
    ));
    assert_eq!(verified.len(), 2);
    assert!(verified[1].exploration_requested);
    assert_eq!(verified[1].report_version.version_nr(), 1);

    // The root now exists. Cleanup still owns this MAC and emits no inventory report.
    let recovery_calls = sim.create_client_calls();
    explorer.run_single_iteration().await?;
    assert!(recovery::get(&env.pool, mac).await?.is_none());
    assert_eq!(reports().await, verified);
    assert_eq!(mock.explore_endpoint_call_count(), 0);

    explorer.insert_endpoints(vec![
        (address, Default::default()),
        (alias, Default::default()),
    ]);
    explorer.run_single_iteration().await?;
    assert_eq!(sim.create_client_calls(), recovery_calls);
    let calls = mock.explore_endpoint_calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|call| call.ip_address)
            .sorted()
            .collect_vec(),
        [address, alias]
    );
    Ok(())
}

#[sqlx_test]
async fn periodic_dpf_recovery_shares_plan_order_and_permits_with_inventory(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let (mac, address, _) = pending_dpf_bmc(&env, None).await?;
    let operation_id = recovery::get(&env.pool, mac).await?.unwrap().operation_id;
    let sim = Arc::new(RedfishSim::default());
    let mut other = env.new_machine("02:00:00:00:15:02", "Vendor");
    other.discover_dhcp(env.api()).await?;
    let inventory = other.ip.parse()?;

    // The unexplored competitor precedes the routine IPv4 representative, but
    // follows its requested IPv6 alias. Requesting the competitor puts it first.
    for (limit, request_inventory, remove_pending, version) in [
        (1, false, false, 2),
        (1, true, false, 3),
        (2, true, false, 4),
        (1, true, true, 4),
    ] {
        if request_inventory {
            let mut txn = env.pool.txn_begin().await?;
            db::explored_endpoints::request_exploration_for_addresses(&[inventory], &mut txn)
                .await?;
            txn.commit().await?;
        }
        let before = db::explored_endpoints::find_all_by_ip(address, &env.pool).await?;
        let (started, mut draining) = mpsc::unbounded_channel();
        let release = Arc::new(Semaphore::new(0));
        let explorer = env
            .test_harness
            .site_explorer_builder(SiteExplorerConfig {
                concurrent_explorations: limit,
                ..Default::default()
            })
            .with_dpf_recovery(
                sim.clone(),
                Box::new({
                    let release = release.clone();
                    move |_, _| {
                        started.send(()).unwrap();
                        let release = release.clone();
                        Box::pin(async move {
                            release.acquire().await.unwrap().forget();
                            Ok(false)
                        })
                    }
                }),
            )
            .build();
        let mock = explorer.endpoint_explorer();
        mock.insert_endpoints(vec![(inventory, Default::default())]);
        let probe = mock.block_next_exploration();
        let (iteration, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(explorer.run_single_iteration(), async {
                if limit == 2 {
                    probe.wait_until_started().await;
                    draining.recv().await.unwrap();
                } else if request_inventory {
                    probe.wait_until_started().await;
                    assert!(draining.is_empty());
                    if remove_pending {
                        // Another worker finishes cleanup while inventory holds the only permit.
                        let mut txn = env.pool.txn_begin().await.unwrap();
                        recovery::remove(&mut txn, mac, operation_id).await.unwrap();
                        txn.commit().await.unwrap();
                    }
                } else {
                    draining.recv().await.unwrap();
                    assert_eq!(mock.explore_endpoint_call_count(), 0);
                }
                release.add_permits(1);
                probe.release();
            })
        })
        .await?;
        iteration?;
        assert_eq!(mock.explore_endpoint_call_count(), 1);
        assert_eq!(
            mock.explore_endpoint_calls.lock().unwrap()[0].ip_address,
            inventory
        );
        assert!(sim.create_client_calls().is_empty());
        let failed = db::explored_endpoints::find_all_by_ip(address, &env.pool).await?;
        if remove_pending {
            assert!(draining.is_empty());
            assert!(recovery::get(&env.pool, mac).await?.is_none());
            assert_eq!(failed, before);
        }
        assert_eq!(failed[0].report_version.version_nr(), version);
        assert!(matches!(
            &failed[0].report.last_exploration_error,
            Some(EndpointExplorationError::Other { details })
                if details.contains("waiting for the old DPF resources to drain")
        ));
    }
    Ok(())
}

#[sqlx_test]
async fn periodic_dpf_recovery_and_setup_report_a_blocked_request_without_latching_the_alias(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, store, sim) = credential_test_env(pool).await?;
    sim.set_enforce_auth(true);
    let (mac, address, alias) = pending_dpf_bmc(
        &env,
        Some(EndpointExplorationError::Unauthorized {
            details: "original authentication failure".to_string(),
            response_body: None,
            response_code: None,
        }),
    )
    .await?;
    let explorer = env
        .test_harness
        .site_explorer_builder(SiteExplorerConfig::default())
        .with_credential_reader(store.clone())
        .with_dpf_recovery(sim.clone(), Box::new(|_, _| Box::pin(async { Ok(true) })))
        .build();
    let mock = explorer.endpoint_explorer();
    for (pending, version) in [(true, 2), (false, 3)] {
        if !pending {
            // Repeat the same request through credential setup after DPF releases the MAC.
            let row = recovery::get(&env.pool, mac).await?.unwrap();
            assert!(row.patch_pending);
            let mut txn = env.pool.txn_begin().await?;
            recovery::remove(&mut txn, mac, row.operation_id).await?;
            db::explored_endpoints::request_exploration_for_addresses(&[alias], &mut txn).await?;
            txn.commit().await?;
        }
        // Rotate from the latched IPv4 address to the requested IPv6 alias.
        explorer.run_single_iteration().await?;
        explorer.run_single_iteration().await?;
        let original = db::explored_endpoints::find_all_by_ip(address, &env.pool).await?;
        assert_eq!(original[0].report_version.version_nr(), version);
        assert_eq!(
            original[0].report.last_exploration_error,
            Some(EndpointExplorationError::AvoidLockout)
        );
        let requested = db::explored_endpoints::find_all_by_ip(alias, &env.pool).await?;
        assert_eq!(requested[0].report_version.version_nr(), version);
        assert!(!requested[0].exploration_requested);
        assert!(requested[0].waiting_for_explorer_refresh);
        assert!(requested[0].report.last_exploration_latency.is_some());
        assert!(matches!(
            &requested[0].report.last_exploration_error,
            Some(EndpointExplorationError::Other { details })
                if details.contains("authentication failure at selected alias")
                    && details.contains(&mac.to_string())
                    && details.contains(&address.to_string())
                    && details.contains(&alias.to_string())
        ));
    }
    assert_eq!(
        store.get_credentials(&bmc_root_key(mac)).await.unwrap(),
        None
    );
    assert!(sim.create_client_calls().is_empty());
    assert!(sim.auth_attempts().is_empty());
    assert_eq!(mock.explore_endpoint_call_count(), 0);
    Ok(())
}

#[sqlx_test]
async fn periodic_dpf_cleanup_preserves_a_latched_alias_without_authenticating(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let reader = Arc::new(SitewideRootReader::default());
    let store = reader.store.clone();
    let (env, sim) = credential_env_with_manager(pool, reader.manager()).await;
    let (mac, address, alias) =
        pending_dpf_bmc(&env, Some(EndpointExplorationError::AvoidLockout)).await?;
    let row = recovery::get(&env.pool, mac).await?.unwrap();
    let target = CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::DpfBmcRotation {
            operation_id: *row.operation_id.as_bytes(),
            candidate: DpfBmcRotationCandidate::Target,
        },
    };
    let mut txn = env.pool.txn_begin().await?;
    recovery::set_patch_pending(&mut txn, mac, row.operation_id, false).await?;
    sqlx::query("UPDATE explored_endpoints SET exploration_requested = false WHERE address = $1")
        .bind(alias)
        .execute(txn.as_mut())
        .await?;
    txn.commit().await?;

    sim.set_enforce_auth(true);
    let checks = AtomicUsize::new(0);
    let explorer = env
        .test_harness
        .site_explorer_builder(SiteExplorerConfig::default())
        .with_credential_reader(env.api().credential_manager().clone())
        .with_dpf_recovery(
            sim.clone(),
            Box::new(move |_, _| {
                let drained = checks.fetch_add(1, Ordering::Relaxed) >= 2;
                Box::pin(async move { Ok(drained) })
            }),
        )
        .build();
    let before = reader.read_count();
    // Waiting for drain on the original address must not clear its auth latch.
    explorer.run_single_iteration().await?;
    assert!(recovery::get(&env.pool, mac).await?.is_some());
    assert!(store.get_credentials(&target).await.unwrap().is_some());
    let original = db::explored_endpoints::find_all_by_ip(address, &env.pool).await?;
    assert_eq!(
        original[0].report.last_exploration_error,
        Some(EndpointExplorationError::AvoidLockout)
    );

    // A real drain failure on the unrequested alias must still be reported.
    explorer.run_single_iteration().await?;
    let other = db::explored_endpoints::find_all_by_ip(alias, &env.pool).await?;
    assert!(!other[0].exploration_requested);
    assert_eq!(other[0].report_version.version_nr(), 2);
    assert!(matches!(
        &other[0].report.last_exploration_error,
        Some(EndpointExplorationError::Other { details })
            if details.contains("waiting for the old DPF resources to drain")
    ));

    // The original address can now finish cleanup without a BMC login.
    explorer.run_single_iteration().await?;
    assert!(recovery::get(&env.pool, mac).await?.is_none());
    assert!(store.get_credentials(&target).await.unwrap().is_none());
    assert_eq!(
        db::explored_endpoints::find_all_by_ip(address, &env.pool).await?,
        original
    );
    assert_eq!(
        db::explored_endpoints::find_all_by_ip(alias, &env.pool).await?,
        other
    );
    assert!(sim.create_client_calls().is_empty());
    assert!(sim.auth_attempts().is_empty());
    assert_eq!(
        explorer.endpoint_explorer().explore_endpoint_call_count(),
        0
    );
    assert_eq!(reader.read_count(), before);
    Ok(())
}

#[sqlx_test]
async fn periodic_dpf_recovery_finishes_when_the_sitewide_password_is_missing(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_site_explorer::errors::SiteExplorerError;

    let (env, store, sim) = credential_test_env(pool).await?;
    let (mac, address, _) = pending_dpf_bmc(&env, None).await?;
    let mut other = env.new_machine("02:00:00:00:15:02", "Vendor");
    other.discover_dhcp(env.api()).await?;
    sim.set_enforce_auth(true);
    sim.seed_user("root", DPF_TARGET_PASSWORD);
    let explorer = env
        .test_harness
        .site_explorer_builder(SiteExplorerConfig::default())
        .with_credential_reader(store.clone())
        .with_dpf_recovery(sim.clone(), Box::new(|_, _| Box::pin(async { Ok(true) })))
        .build();
    let mock = explorer.endpoint_explorer();
    let sitewide = CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::SiteWideRoot,
    };
    store.delete_credentials(&sitewide).await.unwrap();
    // Verification saves the target in the first pass. Cleanup removes the row in the next.
    for pending in [Some(false), None] {
        assert!(matches!(
            explorer.run_single_iteration().await,
            Err(SiteExplorerError::EndpointExplorationError {
                action: "load_sitewide_bmc_password",
                err: EndpointExplorationError::MissingCredentials { key, .. },
            }) if key == sitewide.to_key_str().as_ref()
        ));
        assert_eq!(
            recovery::get(&env.pool, mac)
                .await?
                .map(|row| row.patch_pending),
            pending
        );
        assert_eq!(
            store.get_credentials(&bmc_root_key(mac)).await.unwrap(),
            Some(Credentials::new("root", DPF_TARGET_PASSWORD))
        );
    }
    let report = db::explored_endpoints::find_all_by_ip(address, &env.pool).await?;
    assert_eq!(report[0].report_version.version_nr(), 2);
    assert!(matches!(
        &report[0].report.last_exploration_error,
        Some(EndpointExplorationError::Other { details })
            if details.contains("waiting to finish recovery cleanup")
    ));
    assert!(
        store
            .get_credentials(&bmc_root_key(other.mac))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(mock.explore_endpoint_call_count(), 0);
    assert!(!sim.auth_attempts().is_empty());
    assert!(sim.auth_attempts().iter().all(|attempt| attempt.authorized));
    Ok(())
}

#[sqlx_test]
async fn periodic_dpf_lookup_failure_is_reported_per_endpoint_and_retried(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, store, sim) = credential_test_env(pool).await?;
    let mut bmcs = vec![
        env.new_machine("02:00:00:00:15:01", "Vendor"),
        env.new_machine("02:00:00:00:15:02", "Vendor"),
    ];
    bmcs.discover_dhcp(env.api()).await?;
    let explorer = env
        .test_harness
        .site_explorer_builder(SiteExplorerConfig::default())
        .with_credential_reader(env.api().credential_manager().clone())
        .build();
    for bmc in &bmcs {
        store
            .set_credentials(
                &bmc_root_key(bmc.mac),
                &Credentials::new("root", "stored-password"),
            )
            .await
            .unwrap();
        explorer.insert_endpoint_result(bmc.ip.parse()?, Ok(Default::default()));
    }
    let mock = explorer.endpoint_explorer();

    // Break both the batch read and individual lookups in this test database.
    sqlx::query("ALTER TABLE dpf_bmc_rotation_recovery RENAME TO unavailable_recovery")
        .execute(&env.pool)
        .await?;
    let iteration = explorer.run_single_iteration().await;
    sqlx::query("ALTER TABLE unavailable_recovery RENAME TO dpf_bmc_rotation_recovery")
        .execute(&env.pool)
        .await?;
    iteration?;
    assert_eq!(mock.explore_endpoint_call_count(), 0);
    assert!(sim.create_client_calls().is_empty());
    let failed = db::explored_endpoints::find_all(&env.pool).await?;
    assert_eq!(failed.len(), bmcs.len());
    for endpoint in failed {
        assert_eq!(endpoint.report_version.version_nr(), 1);
        assert!(matches!(
            endpoint.report.last_exploration_error,
            Some(EndpointExplorationError::Other { details })
                if details.contains("could not read recovery record")
        ));
    }

    explorer.run_single_iteration().await?;
    assert_eq!(mock.explore_endpoint_call_count(), 2);
    let retried = db::explored_endpoints::find_all(&env.pool).await?;
    assert_eq!(retried.len(), bmcs.len());
    for endpoint in retried {
        assert_eq!(endpoint.report_version.version_nr(), 2);
        assert!(endpoint.report.last_exploration_error.is_none());
    }
    Ok(())
}

#[sqlx_test]
async fn background_explorer_persists_fast_probe_while_slow_probe_runs(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let config = SiteExplorerConfig {
        run_interval: Duration::from_millis(100),
        concurrent_explorations: 2,
        ..SiteExplorerConfig::default()
    };
    let explorer = env.test_site_explorer(config);
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        ..Default::default()
    };

    let mut slow = env.new_machine("02:00:00:00:10:01", "Vendor");
    slow.discover_dhcp(env.api()).await?;
    let slow_address = slow.ip.parse()?;
    explorer.insert_endpoints(vec![(slow_address, report.clone())]);
    let blocker = explorer.endpoint_explorer().block_next_exploration();
    let mut tasks = JoinSet::new();
    let cancel = CancellationToken::new();
    let endpoint_explorer = explorer.endpoint_explorer().clone();
    explorer.start(&mut tasks, cancel.clone())?;
    blocker.wait_until_started().await;

    let mut fast = env.new_machine("02:00:00:00:10:02", "Vendor");
    fast.discover_dhcp(env.api()).await?;
    let fast_address = fast.ip.parse()?;
    endpoint_explorer.insert_endpoints(vec![(fast_address, report)]);

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if !db::explored_endpoints::find_all_by_ip(fast_address, &env.pool)
                .await?
                .is_empty()
            {
                return Ok::<_, db::DatabaseError>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    assert!(
        db::explored_endpoints::find_all_by_ip(slow_address, &env.pool)
            .await?
            .is_empty()
    );
    assert_eq!(
        endpoint_explorer
            .explore_endpoint_calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.ip_address == slow_address)
            .count(),
        1,
    );

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), tasks.join_next())
        .await?
        .expect("Site Explorer task did not start")?;
    Ok(())
}

#[sqlx_test]
async fn background_explorer_plans_with_committed_boot_interface_on_iteration_errors(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut bmc = env.new_machine("02:00:00:00:10:01", "Vendor");
    bmc.discover_dhcp(env.api()).await?;
    let address = bmc.ip.parse()?;
    let boot_mac = "02:00:00:00:20:01".parse()?;
    let host = ManagedHostConfig {
        dpus: vec![],
        non_dpu_macs: vec![boot_mac],
        ..ManagedHostConfig::default()
    };
    let machine_id = from_hardware_info_with_type(
        &HardwareInfo {
            dmi_data: Some(DmiData {
                product_serial: host.serial.clone(),
                ..Default::default()
            }),
            ..Default::default()
        },
        MachineType::Host,
    )?;

    let mut txn = env.pool.txn_begin().await?;
    db::machine::create(
        &mut txn,
        None,
        &machine_id,
        ManagedHostState::Ready,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    let interfaces = db::machine_interface::find_by_mac_address(txn.as_mut(), bmc.mac).await?;
    db::machine_interface::associate_bmc_interface(
        &interfaces[0].id,
        model::machine_interface_address::MachineInterfaceAssociation::Machine(machine_id),
        &mut txn,
    )
    .await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: bmc.mac,
            data: ExpectedMachineData {
                serial_number: host.serial.clone(),
                dpu_policy: HostDpuPolicy::Ignore,
                interfaces: vec![ExpectedInterface {
                    mac_address: Some(boot_mac),
                    primary: Some(true),
                    ..Default::default()
                }],
                ..Default::default()
            },
        },
    )
    .await?;
    let report = EndpointExplorationReport {
        // Give the audit a health report to write for the existing host.
        last_exploration_error: Some(EndpointExplorationError::AvoidLockout),
        ..host.into()
    };
    db::explored_endpoints::insert(address, &report, false, &mut txn).await?;
    db::explored_endpoints::set_preingestion_complete(address, &mut txn).await?;
    txn.commit().await?;

    sqlx::raw_sql(
        "CREATE FUNCTION fail_iteration_write() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'injected % write failure', TG_ARGV[0]; END;
         $$;",
    )
    .execute(&env.pool)
    .await?;
    let mut previous_run = None;
    for (create_trigger, drop_trigger, column, expected_boot_interface) in [
        (
            "CREATE TRIGGER fail_iteration_write BEFORE UPDATE OF boot_interface_id
             ON explored_endpoints FOR EACH STATEMENT
             EXECUTE FUNCTION fail_iteration_write('boot_interface_id')",
            "DROP TRIGGER fail_iteration_write ON explored_endpoints",
            "boot_interface_id",
            None,
        ),
        (
            "CREATE TRIGGER fail_iteration_write BEFORE UPDATE OF health_reports
             ON machines FOR EACH STATEMENT
             EXECUTE FUNCTION fail_iteration_write('health_reports')",
            "DROP TRIGGER fail_iteration_write ON machines",
            "health_reports",
            Some(MachineBootInterfaceTarget::Pair(MachineBootInterface {
                mac_address: boot_mac,
                interface_id: "NIC.Embedded.1-1-1".to_string(),
            })),
        ),
    ] {
        // Fail either boot interface persistence or the subsequent audit write.
        let message = format!("injected {column} write failure");
        sqlx::raw_sql(create_trigger).execute(&env.pool).await?;

        let explorer = env.test_site_explorer(SiteExplorerConfig {
            // Keep the first iteration's schedule in place throughout the test.
            run_interval: Duration::from_secs(60),
            create_machines: Arc::new(false.into()),
            ..Default::default()
        });
        explorer.insert_endpoints(vec![(address, report.clone())]);
        let endpoint_explorer = explorer.endpoint_explorer().clone();
        let blocker = endpoint_explorer.block_next_exploration();
        let mut tasks = JoinSet::new();
        let cancel = CancellationToken::new();
        explorer.start(&mut tasks, cancel.clone())?;

        let run = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(run) = db::site_explorer_run_status::fetch(&env.pool).await?
                    && previous_run.is_none_or(|previous| run.started_at > previous)
                {
                    return Ok::<_, db::DatabaseError>(run);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await??;
        assert!(!run.success);
        assert!(
            run.error
                .as_deref()
                .is_some_and(|error| error.contains(&message)),
            "expected {message}, got {:?}",
            run.error,
        );
        previous_run = Some(run.started_at);

        blocker.wait_until_started().await;
        let call = endpoint_explorer.explore_endpoint_calls.lock().unwrap()[0].clone();
        assert_eq!(call.ip_address, address);
        let persisted = db::explored_endpoints::find_all_by_ip(address, &env.pool).await?;
        assert_eq!(
            persisted[0].boot_interface_target(),
            expected_boot_interface
        );
        assert_eq!(
            call.boot_interface.map(MachineBootInterfaceTarget::from),
            expected_boot_interface,
            "{column} failure: the probe should use the committed boot interface",
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), tasks.join_next())
            .await?
            .expect("Site Explorer task did not start")?;
        sqlx::raw_sql(drop_trigger).execute(&env.pool).await?;
    }
    Ok(())
}

#[sqlx_test]
async fn background_explorer_keeps_work_lock_between_iterations(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep using the key that an older replica would request for one iteration.
    const WORK_KEY: &str = "SiteExplorer::run_single_iteration";
    let env = Env::new(pool).await;
    let config = SiteExplorerConfig {
        run_interval: Duration::from_millis(200),
        ..SiteExplorerConfig::default()
    };
    let enabled = config.enabled.clone();
    let explorer = env.test_site_explorer(config);
    let mut contender_tasks = JoinSet::new();
    let contender = work_lock_manager::start(
        &mut contender_tasks,
        env.pool.clone(),
        Default::default(),
        env.api().instrumentation().clone(),
    )
    .await?;

    let mut explorer_tasks = JoinSet::new();
    let cancel = CancellationToken::new();
    explorer.start(&mut explorer_tasks, cancel.clone())?;

    let wait_for_run = async |after: Option<chrono::DateTime<chrono::Utc>>| {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(run) = db::site_explorer_run_status::fetch(&env.pool)
                    .await
                    .unwrap()
                    && after.is_none_or(|after| run.started_at > after)
                {
                    assert!(run.success, "Site Explorer failed: {:?}", run.error);
                    return run.finished_at;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Site Explorer did not finish an iteration")
    };
    let worker_id = async || {
        sqlx::query_scalar::<_, WorkerId>("SELECT worker_id FROM work_locks WHERE work_key = $1")
            .bind(WORK_KEY)
            .fetch_one(&env.pool)
            .await
            .expect("Site Explorer did not hold the lock after the iteration")
    };

    let first_run = wait_for_run(None).await;
    let owner = worker_id().await;
    assert!(matches!(
        contender.try_acquire_lock(WORK_KEY.into()).await,
        Err(AcquireLockError::WorkAlreadyLocked(_))
    ));
    wait_for_run(Some(first_run)).await;
    assert_eq!(worker_id().await, owner, "the lease changed between runs");

    enabled.store(false, Ordering::Relaxed);
    let contender_lock = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match contender.try_acquire_lock(WORK_KEY.into()).await {
                Err(AcquireLockError::WorkAlreadyLocked(_)) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                result => break result,
            }
        }
    })
    .await??;
    contender_lock.release().await?;
    let resumed_at = chrono::Utc::now();
    enabled.store(true, Ordering::Relaxed);
    wait_for_run(Some(resumed_at)).await;

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), explorer_tasks.join_next())
        .await?
        .expect("Site Explorer task did not start")?;
    contender
        .try_acquire_lock(WORK_KEY.into())
        .await?
        .release()
        .await?;
    Ok(())
}

trait EnvExt {
    fn new_machine(&self, mac: &str, vendor: &str) -> FakeMachine;
}

impl EnvExt for Env {
    fn new_machine(&self, mac: &str, vendor: &str) -> FakeMachine {
        FakeMachine::new(self.underlay_segment, mac, vendor)
    }
}

trait DiscoverDhcp {
    async fn discover_dhcp(&mut self, api: &Api) -> Result<(), Box<dyn std::error::Error>>;
}

impl DiscoverDhcp for FakeMachine {
    async fn discover_dhcp(&mut self, api: &Api) -> Result<(), Box<dyn std::error::Error>> {
        let response = api
            .discover_dhcp(
                rpc::forge::DhcpDiscovery::builder(self.mac, self.segment.relay_address)
                    .vendor_string(&self.dhcp_vendor)
                    .tonic_request(),
            )
            .await?
            .into_inner();
        tracing::info!(
            mac_address = %self.mac,
            ip_address = %response.address,
            "DHCP assigned ip"
        );
        self.ip = response.address;
        Ok(())
    }
}

impl DiscoverDhcp for Vec<FakeMachine> {
    async fn discover_dhcp(&mut self, api: &Api) -> Result<(), Box<dyn std::error::Error>> {
        for machine in self.iter_mut() {
            machine.discover_dhcp(api).await?
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct FakeMachine {
    pub mac: MacAddress,
    pub dhcp_vendor: String,
    pub segment: TestNetworkSegment,
    pub ip: String,
}

impl FakeMachine {
    fn new(segment: TestNetworkSegment, mac: &str, vendor: &str) -> Self {
        Self {
            mac: mac.parse().unwrap(),
            dhcp_vendor: vendor.to_string(),
            segment,
            ip: String::new(),
        }
    }

    fn as_mock_dpu(&self) -> DpuConfig {
        DpuConfig {
            bmc_mac_address: self.mac,
            ..DpuConfig::default()
        }
    }

    fn as_mock_host(&self, dpus: Vec<DpuConfig>) -> ManagedHostConfig {
        ManagedHostConfig {
            bmc_mac_address: self.mac,
            dpus,
            ..ManagedHostConfig::default()
        }
    }
}

fn suppression_test_config(explorations_per_run: u64) -> SiteExplorerConfig {
    SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run,
        concurrent_explorations: 1,
        run_interval: Duration::from_secs(1),
        create_machines: Arc::new(false.into()),
        create_power_shelves: Arc::new(false.into()),
        create_switches: Arc::new(false.into()),
        ..Default::default()
    }
}

/// Exploration is the only writer of the attester inventory, so one pass has to
/// leave the endpoint's digest and the class's set behind together. Nothing
/// else fills either, which makes this wiring the only thing that can lose
/// them.
#[sqlx_test]
async fn exploration_records_the_attester_set_its_class_carries(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machine = env.new_machine("02:00:00:00:11:01", "Vendor1");
    machine.discover_dhcp(env.api()).await?;
    let address: IpAddr = machine.ip.parse()?;

    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        hardware_class: Some("nvidia_dgx-gb300".to_string()),
        component_integrities: Some(vec![
            component_integrity("ERoT_BMC_0", "SPDM"),
            component_integrity("TPM_0", "TPM"),
        ]),
        ..Default::default()
    };
    let expected = report.attester_set().expect("the report reported a set");

    let explorer = env.test_site_explorer(suppression_test_config(1));
    explorer.insert_endpoints(vec![(address, report)]);
    explorer.run_single_iteration().await?;

    let digest: Option<String> =
        sqlx::query_scalar("SELECT attester_digest FROM explored_endpoints WHERE address = $1")
            .bind(address)
            .fetch_one(&env.pool)
            .await?;
    assert_eq!(digest.as_deref(), Some(expected.digest.as_str()));

    let (class, ids): (String, serde_json::Value) =
        sqlx::query_as("SELECT hardware_class, attester_ids FROM hardware_class_attesters")
            .fetch_one(&env.pool)
            .await?;

    assert_eq!(class, "nvidia_dgx-gb300");
    assert_eq!(
        ids,
        serde_json::json!(["ERoT_BMC_0"]),
        "the set holds the attesters, so the TPM the BMC also listed is not in it"
    );

    Ok(())
}

fn component_integrity(id: &str, integrity_type: &str) -> ComponentIntegrityEntry {
    ComponentIntegrityEntry {
        id: id.to_string(),
        component_integrity_type: integrity_type.to_string(),
        component_integrity_enabled: true,
    }
}

fn suppression_input(
    bmc_mac_address: MacAddress,
    subsystem: BmcSuppressionSubsystem,
) -> NewBmcSuppression {
    NewBmcSuppression {
        bmc_mac_address,
        source: BmcSuppressionSource::Decommissioning,
        reason: "site explorer suppression test".to_string(),
        subsystem,
    }
}

fn cached_suppression_report(details: &str) -> EndpointExplorationReport {
    EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        last_exploration_error: Some(EndpointExplorationError::Unauthorized {
            details: details.to_string(),
            response_body: None,
            response_code: None,
        }),
        ..Default::default()
    }
}

#[sqlx_test]
async fn test_stale_endpoint_cleanup_preserves_power_shelves_without_interfaces(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let stale_ip = "192.0.2.10".parse()?;
    let shelf_ip = "192.0.2.11".parse()?;
    let bmc_report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        ..Default::default()
    };
    let shelf_report = EndpointExplorationReport {
        chassis: vec![Chassis {
            id: "powershelf".into(),
            ..Default::default()
        }],
        ..bmc_report.clone()
    };
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert(stale_ip, &bmc_report, false, &mut txn).await?;
    db::explored_endpoints::insert(shelf_ip, &shelf_report, false, &mut txn).await?;
    txn.commit().await?;

    let explorer = env.test_site_explorer(SiteExplorerConfig {
        explorations_per_run: 0,
        create_machines: Arc::new(false.into()),
        create_power_shelves: Arc::new(false.into()),
        ..Default::default()
    });
    explorer.run_single_iteration().await?;

    let retained = db::explored_endpoints::find_by_ips(&env.pool, vec![stale_ip, shelf_ip]).await?;
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].address, shelf_ip);
    assert_eq!(retained[0].report, shelf_report);
    Ok(())
}

#[sqlx_test]
async fn test_periodic_suppression_skips_every_candidate_class(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machines = vec![
        env.new_machine("02:00:00:00:10:01", "Vendor1"),
        env.new_machine("02:00:00:00:10:02", "Vendor2"),
        env.new_machine("02:00:00:00:10:03", "Vendor3"),
        env.new_machine("02:00:00:00:10:04", "Vendor4"),
    ];
    machines.discover_dhcp(env.api()).await?;

    let unexplored_ip: IpAddr = machines[0].ip.parse()?;
    let priority_ip: IpAddr = machines[1].ip.parse()?;
    let routine_ip: IpAddr = machines[2].ip.parse()?;
    let dhcp_only_ip: IpAddr = machines[3].ip.parse()?;
    let priority_report = cached_suppression_report("priority refresh");
    let routine_report = cached_suppression_report("routine refresh");

    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert(priority_ip, &priority_report, false, txn.as_mut()).await?;
    db::explored_endpoints::insert(routine_ip, &routine_report, false, txn.as_mut()).await?;
    db::explored_endpoints::request_exploration_for_addresses(&[priority_ip], txn.as_mut()).await?;
    for machine in &machines[..3] {
        db::bmc_suppression::upsert(
            txn.as_mut(),
            &suppression_input(machine.mac, BmcSuppressionSubsystem::SiteExplorer),
        )
        .await?;
    }
    db::bmc_suppression::upsert(
        txn.as_mut(),
        &suppression_input(machines[3].mac, BmcSuppressionSubsystem::Dhcp),
    )
    .await?;
    let priority_before = db::explored_endpoints::find_all_by_ip(priority_ip, txn.as_mut()).await?;
    let routine_before = db::explored_endpoints::find_all_by_ip(routine_ip, txn.as_mut()).await?;
    txn.commit().await?;
    assert_eq!(priority_before.len(), 1);
    assert!(priority_before[0].exploration_requested);
    assert_eq!(routine_before.len(), 1);
    assert!(!routine_before[0].exploration_requested);

    let explorer = env.test_site_explorer(suppression_test_config(10));
    explorer.insert_endpoints(vec![(
        dhcp_only_ip,
        EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            ..Default::default()
        },
    )]);
    explorer.run_single_iteration().await?;

    assert_eq!(
        explorer
            .endpoint_explorer()
            .explore_endpoint_calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.ip_address)
            .collect::<Vec<_>>(),
        vec![dhcp_only_ip]
    );

    assert!(
        db::explored_endpoints::find_all_by_ip(unexplored_ip, &env.pool)
            .await?
            .is_empty()
    );
    assert_eq!(
        db::explored_endpoints::find_all_by_ip(priority_ip, &env.pool).await?,
        priority_before
    );
    assert_eq!(
        db::explored_endpoints::find_all_by_ip(routine_ip, &env.pool).await?,
        routine_before
    );
    assert_eq!(
        db::explored_endpoints::find_all_by_ip(dhcp_only_ip, &env.pool)
            .await?
            .len(),
        1
    );
    for machine in &machines[..3] {
        assert!(
            db::bmc_suppression::find(
                &env.pool,
                machine.mac,
                BmcSuppressionSubsystem::SiteExplorer,
                BmcSuppressionSource::Decommissioning,
            )
            .await?
            .unwrap()
            .acknowledged_at
            .is_some()
        );
    }
    let dhcp_only_suppression = db::bmc_suppression::find(
        &env.pool,
        machines[3].mac,
        BmcSuppressionSubsystem::Dhcp,
        BmcSuppressionSource::Decommissioning,
    )
    .await?
    .unwrap();
    assert!(dhcp_only_suppression.acknowledged_at.is_none());

    Ok(())
}

#[sqlx_test]
async fn test_suppression_skips_cached_switch_and_power_shelf_ingestion(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut devices = vec![
        env.new_machine("02:00:00:00:10:11", "SwitchVendor"),
        env.new_machine("02:00:00:00:10:12", "PowerShelfVendor"),
    ];
    devices.discover_dhcp(env.api()).await?;
    let switch_ip: IpAddr = devices[0].ip.parse()?;
    let power_shelf_ip: IpAddr = devices[1].ip.parse()?;

    let switch_report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        chassis: vec![Chassis {
            id: "mgx_nvswitch_0".to_string(),
            manufacturer: Some("NVIDIA".to_string()),
            model: Some("Switch".to_string()),
            serial_number: Some("SUPPRESSED-SWITCH".to_string()),
            part_number: Some("SUPPRESSED-SWITCH".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let power_shelf_report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        chassis: vec![Chassis {
            id: "powershelf".to_string(),
            manufacturer: Some("NVIDIA".to_string()),
            model: Some("PowerShelf".to_string()),
            serial_number: Some("SUPPRESSED-POWER-SHELF".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut txn = env.pool.txn_begin().await?;
    db::expected_switch::create(
        &mut txn,
        model::expected_switch::ExpectedSwitch {
            expected_switch_id: None,
            bmc_mac_address: devices[0].mac,
            nvos_interfaces: Vec::new(),
            serial_number: "SUPPRESSED-SWITCH".to_string(),
            bmc_username: "admin".to_string(),
            bmc_password: "password".to_string(),
            nvos_username: None,
            nvos_password: None,
            bmc_ip_address: None,
            nvos_ip_address: None,
            metadata: Metadata {
                name: "Suppressed switch".to_string(),
                ..Default::default()
            },
            rack_id: None,
            bmc_retain_credentials: None,
        },
    )
    .await?;
    db::expected_power_shelf::create(
        &mut txn,
        model::expected_power_shelf::ExpectedPowerShelf {
            expected_power_shelf_id: None,
            bmc_mac_address: devices[1].mac,
            bmc_username: "admin".to_string(),
            bmc_password: "password".to_string(),
            serial_number: "SUPPRESSED-POWER-SHELF".to_string(),
            bmc_ip_address: None,
            metadata: Metadata {
                name: "Suppressed power shelf".to_string(),
                ..Default::default()
            },
            rack_id: None,
            bmc_retain_credentials: None,
        },
    )
    .await?;
    for (device, ip, report) in [
        (&devices[0], switch_ip, &switch_report),
        (&devices[1], power_shelf_ip, &power_shelf_report),
    ] {
        db::explored_endpoints::insert(ip, report, false, txn.as_mut()).await?;
        db::explored_endpoints::set_preingestion_complete(ip, &mut txn).await?;
        db::bmc_suppression::upsert(
            txn.as_mut(),
            &suppression_input(device.mac, BmcSuppressionSubsystem::SiteExplorer),
        )
        .await?;
    }
    txn.commit().await?;

    let explorer = env.test_site_explorer(SiteExplorerConfig {
        create_machines: Arc::new(false.into()),
        create_switches: Arc::new(true.into()),
        create_power_shelves: Arc::new(true.into()),
        switches_created_per_run: 1,
        power_shelves_created_per_run: 1,
        ..suppression_test_config(2)
    });
    let (capture_guard, read_logs) = capture_logs_on_current_thread();
    let result = explorer.run_single_iteration().await;
    drop(capture_guard);
    let logs = read_logs();
    result?;
    carbide_test_support::value_scenarios!(
        run = |(message, address): (&str, IpAddr)| logs.iter().any(|log| {
            log.message == message
                && log.field("bmc_ip_address") == Some(address.to_string().as_str())
        });
        "the suppressed devices reach their ingestion guards" {
            ("Skipping ingestion of suppressed switch", switch_ip) => true,
            ("Skipping ingestion of suppressed power shelf", power_shelf_ip) => true,
        }
    );

    assert!(
        db::switch::find_by_bmc_mac_address(&env.pool, devices[0].mac)
            .await?
            .is_none()
    );
    assert!(
        db::power_shelf::find_by_bmc_mac_address(&env.pool, devices[1].mac)
            .await?
            .is_none()
    );

    Ok(())
}

#[sqlx_test]
async fn test_suppressed_unexplored_endpoint_does_not_consume_budget_and_resumes(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machines = vec![
        env.new_machine("02:00:00:00:11:01", "Vendor1"),
        env.new_machine("02:00:00:00:11:02", "Vendor2"),
    ];
    machines.discover_dhcp(env.api()).await?;

    let suppressed_ip: IpAddr = machines[0].ip.parse()?;
    let routine_ip: IpAddr = machines[1].ip.parse()?;
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert(
        routine_ip,
        &cached_suppression_report("eligible routine refresh"),
        false,
        txn.as_mut(),
    )
    .await?;
    db::bmc_suppression::upsert(
        txn.as_mut(),
        &suppression_input(machines[0].mac, BmcSuppressionSubsystem::SiteExplorer),
    )
    .await?;
    let routine_before = db::explored_endpoints::find_all_by_ip(routine_ip, txn.as_mut()).await?;
    txn.commit().await?;
    assert_eq!(routine_before.len(), 1);

    let explorer = env.test_site_explorer(suppression_test_config(1));
    explorer.insert_endpoints(vec![
        (
            suppressed_ip,
            EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                ..Default::default()
            },
        ),
        (
            routine_ip,
            EndpointExplorationReport {
                endpoint_type: EndpointType::Bmc,
                ..Default::default()
            },
        ),
    ]);
    explorer.run_single_iteration().await?;

    assert_eq!(
        explorer
            .endpoint_explorer()
            .explore_endpoint_calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.ip_address)
            .collect::<Vec<_>>(),
        vec![routine_ip]
    );
    let mut txn = env.pool.txn_begin().await?;
    assert!(
        db::explored_endpoints::find_all_by_ip(suppressed_ip, txn.as_mut())
            .await?
            .is_empty()
    );
    let routine_after = db::explored_endpoints::find_all_by_ip(routine_ip, txn.as_mut()).await?;
    assert_eq!(routine_after.len(), 1);
    assert_eq!(
        routine_after[0].report_version.version_nr(),
        routine_before[0].report_version.version_nr() + 1
    );
    db::bmc_suppression::delete(
        txn.as_mut(),
        machines[0].mac,
        BmcSuppressionSubsystem::SiteExplorer,
        BmcSuppressionSource::Decommissioning,
    )
    .await?;
    txn.commit().await?;

    explorer
        .endpoint_explorer()
        .explore_endpoint_calls
        .lock()
        .unwrap()
        .clear();
    explorer.run_single_iteration().await?;

    assert_eq!(
        explorer
            .endpoint_explorer()
            .explore_endpoint_calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.ip_address)
            .collect::<Vec<_>>(),
        vec![suppressed_ip]
    );
    assert_eq!(
        db::explored_endpoints::find_all_by_ip(suppressed_ip, &env.pool)
            .await?
            .len(),
        1
    );

    Ok(())
}

/// A new address on an owned BMC skips preingestion even if its first probe
/// fails. Existing endpoints still preserve retries requested through the API.
#[sqlx_test]
async fn test_new_ipv6_address_of_managed_bmc_skips_preingestion(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::allocation_type::AllocationType;
    use model::machine_interface_address::MachineInterfaceAssociation;

    let env = Env::new(pool).await;
    // With automatic creation disabled, every new endpoint would be Complete
    // regardless of ownership, so keep the production ownership check enabled.
    let explorer = env.test_site_explorer(SiteExplorerConfig {
        create_machines: Arc::new(true.into()),
        ..suppression_test_config(1)
    });
    let cases = [
        // Successful first discovery must skip preingestion before any retry.
        (
            "healthy first probe",
            "02:00:00:00:13:03",
            "2001:db8::8734",
            None,
        ),
        // A failed probe still belongs to the managed BMC. A healthy refresh
        // must not expose it as Initial work.
        (
            "failed first probe",
            "02:00:00:00:13:05",
            "2001:db8::8735",
            Some(EndpointExplorationError::ConnectionRefused {
                details: "managed alias first probe failed".to_string(),
            }),
        ),
    ];
    for (case_index, (scenario, mac, ipv6, first_error)) in cases.into_iter().enumerate() {
        let mut bmc = env.new_machine(mac, "Vendor1");
        bmc.discover_dhcp(env.api()).await?;
        let ipv4: IpAddr = bmc.ip.parse()?;
        let ipv6: IpAddr = ipv6.parse()?;
        let hardware_info = HardwareInfo {
            dmi_data: Some(DmiData {
                product_serial: format!("managed-bmc-{mac}"),
                ..Default::default()
            }),
            ..Default::default()
        };
        let machine_id = from_hardware_info_with_type(&hardware_info, MachineType::Host)?;
        let report = EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            chassis: vec![Chassis {
                id: "managed-bmc".to_string(),
                serial_number: Some(format!("managed-bmc-{mac}")),
                ..Default::default()
            }],
            ..Default::default()
        };

        // Only the ownership predicate needs a Ready machine row; no topology or
        // DPU inventory is needed to prove the endpoint's initial stored state.
        let mut txn = env.pool.txn_begin().await?;
        db::machine::create(
            &mut txn,
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
        let interfaces = db::machine_interface::find_by_mac_address(txn.as_mut(), bmc.mac).await?;
        let interface_id = interfaces
            .first()
            .expect("DHCP created the BMC interface")
            .id;
        db::machine_interface::associate_bmc_interface(
            &interface_id,
            MachineInterfaceAssociation::Machine(machine_id),
            &mut txn,
        )
        .await?;
        db::explored_endpoints::insert(ipv4, &report, false, txn.as_mut()).await?;
        db::explored_endpoints::set_preingestion_complete(ipv4, txn.as_mut()).await?;
        let original = db::explored_endpoints::find_all_by_ip(ipv4, txn.as_mut())
            .await?
            .pop()
            .expect("the completed IPv4 endpoint was saved");
        db::machine_interface_address::insert(
            txn.as_mut(),
            interface_id,
            ipv6,
            AllocationType::Dhcp,
        )
        .await?;
        txn.commit().await?;

        explorer.insert_endpoints(vec![(ipv4, report.clone())]);
        if let Some(error) = &first_error {
            explorer.insert_endpoint_result(ipv6, Err(error.clone()));
        } else {
            explorer.insert_endpoints(vec![(ipv6, report.clone())]);
        }
        explorer.run_single_iteration().await?;

        let discovered = db::explored_endpoints::find_all_by_ip(ipv6, &env.pool).await?;
        let original_after = db::explored_endpoints::find_all_by_ip(ipv4, &env.pool).await?;
        let interfaces_after =
            db::machine_interface::find_by_mac_address(&env.pool, bmc.mac).await?;
        let preingestion =
            db::explored_endpoints::find_preingest_not_waiting_not_error(&env.pool).await?;

        assert_eq!(discovered.len(), 1);
        let endpoint = &discovered[0];
        if first_error.is_some() {
            assert_eq!(
                endpoint.report.endpoint_type,
                EndpointType::Unknown,
                "{scenario}"
            );
        } else {
            assert_eq!(
                endpoint.report.endpoint_type,
                EndpointType::Bmc,
                "{scenario}"
            );
            assert_eq!(endpoint.report.chassis, report.chassis, "{scenario}");
        }
        assert_eq!(
            endpoint.report.last_exploration_error, first_error,
            "{scenario}"
        );
        assert_eq!(
            endpoint.preingestion_state,
            PreingestionState::Complete,
            "{scenario}"
        );
        assert!(!preingestion.iter().any(|entry| entry.address == ipv6));
        assert_eq!(original_after, vec![original]);
        assert_eq!(interfaces_after.len(), 1);
        assert_eq!(interfaces_after[0].id, interface_id);
        assert_eq!(interfaces_after[0].machine_id, Some(machine_id));
        let owner = db::machine::find_one(&env.pool, &machine_id, MachineSearchConfig::default())
            .await?
            .expect("the BMC's original machine remains saved after discovery");
        assert_eq!(
            owner.current_state(),
            &ManagedHostState::Ready,
            "{scenario}"
        );
        let mut addresses = interfaces_after[0].addresses.clone();
        addresses.sort();
        assert_eq!(addresses, vec![ipv4, ipv6]);

        if first_error.is_some() {
            // Recover the same failed address without changing its completion state.
            explorer.insert_endpoints(vec![(ipv6, report.clone())]);
            env.api()
                .re_explore_endpoint(Request::new(rpc::forge::ReExploreEndpointRequest {
                    ip_address: ipv6.to_string(),
                    if_version_match: None,
                }))
                .await?;
            explorer.run_single_iteration().await?;
            let recovered = db::explored_endpoints::find_by_ips(&env.pool, vec![ipv6])
                .await?
                .pop()
                .expect("the recovered IPv6 endpoint remains saved");
            let preingestion =
                db::explored_endpoints::find_preingest_not_waiting_not_error(&env.pool).await?;
            assert_eq!(
                recovered.report_version.version_nr(),
                endpoint.report_version.version_nr() + 1
            );
            assert_eq!(recovered.report.endpoint_type, EndpointType::Bmc);
            assert_eq!(recovered.report.chassis, report.chassis);
            assert_eq!(recovered.report.last_exploration_error, None);
            assert_eq!(recovered.preingestion_state, PreingestionState::Complete);
            assert!(!preingestion.iter().any(|entry| entry.address == ipv6));
        } else {
            // Clearing an actual Failed state requests a retry through the public API.
            // Refresh must save the report without completing that existing retry.
            let mut txn = env.pool.txn_begin().await?;
            db::explored_endpoints::set_preingestion_failed(
                ipv6,
                "operator retry fixture".to_string(),
                txn.as_mut(),
            )
            .await?;
            txn.commit().await?;
            let failed = db::explored_endpoints::find_by_ips(&env.pool, vec![ipv6])
                .await?
                .pop()
                .expect("the failed endpoint remains saved");
            assert!(matches!(
                failed.preingestion_state,
                PreingestionState::Failed { .. }
            ));
            env.api()
                .clear_site_exploration_error(Request::new(
                    rpc::forge::ClearSiteExplorationErrorRequest {
                        ip_address: ipv6.to_string(),
                    },
                ))
                .await?;
            let cleared = db::explored_endpoints::find_by_ips(&env.pool, vec![ipv6])
                .await?
                .pop()
                .expect("the cleared endpoint remains saved");
            assert_eq!(cleared.preingestion_state, PreingestionState::Initial);
            env.api()
                .re_explore_endpoint(Request::new(rpc::forge::ReExploreEndpointRequest {
                    ip_address: ipv6.to_string(),
                    if_version_match: None,
                }))
                .await?;
            // Requested refreshes also leave routine capacity, which can probe IPv4.
            explorer.run_single_iteration().await?;

            let refreshed = db::explored_endpoints::find_all_by_ip(ipv6, &env.pool)
                .await?
                .pop()
                .expect("the managed IPv6 endpoint remains saved after refresh");
            let preingestion =
                db::explored_endpoints::find_preingest_not_waiting_not_error(&env.pool).await?;
            assert_eq!(
                refreshed.report_version.version_nr(),
                cleared.report_version.version_nr() + 1
            );
            assert!(!refreshed.exploration_requested);
            assert_eq!(refreshed.preingestion_state, PreingestionState::Initial);
            assert!(preingestion.iter().any(|entry| entry.address == ipv6));

            // Delete only the alias endpoint to re-enter first persistence with its
            // addresses and ownership intact. Reject Complete, not the initial INSERT.
            let mut txn = env.pool.txn_begin().await?;
            db::explored_endpoints::delete(txn.as_mut(), ipv6).await?;
            let sibling_before_fault =
                db::explored_endpoints::find_all_by_ip(ipv4, txn.as_mut()).await?;
            txn.commit().await?;
            sqlx::query(
                r#"
        ALTER TABLE explored_endpoints
        ADD CONSTRAINT reject_managed_alias_completion
        CHECK (address <> '2001:db8::8734'::inet OR preingestion_state->>'state' <> 'complete')
    "#,
            )
            .execute(&env.pool)
            .await?;
            let error = explorer
                .run_single_iteration()
                .await
                .expect_err("the alias completion write must fail");
            let carbide_site_explorer::errors::SiteExplorerError::DatabaseError(
                db::DatabaseError::Sqlx(query_error),
            ) = error
            else {
                panic!("expected the injected completion-write error, got {error:?}");
            };
            let database_error = query_error
                .source
                .as_database_error()
                .expect("the completion failure has a database source");
            assert_eq!(
                database_error.constraint(),
                Some("reject_managed_alias_completion")
            );
            assert!(
                db::explored_endpoints::find_by_ips(&env.pool, vec![ipv6])
                    .await?
                    .is_empty()
            );
            assert_eq!(
                db::explored_endpoints::find_by_ips(&env.pool, vec![ipv4]).await?,
                sibling_before_fault
            );
            let owner_after_fault =
                db::machine_interface::find_by_mac_address(&env.pool, bmc.mac).await?;
            assert_eq!(owner_after_fault.len(), 1);
            assert_eq!(owner_after_fault[0].id, interface_id);
            assert_eq!(owner_after_fault[0].machine_id, Some(machine_id));
            let mut addresses = owner_after_fault[0].addresses.clone();
            addresses.sort();
            assert_eq!(addresses, vec![ipv4, ipv6]);
            assert!(
                !db::explored_endpoints::find_preingest_not_waiting_not_error(&env.pool)
                    .await?
                    .iter()
                    .any(|entry| entry.address == ipv6)
            );
            sqlx::query(
                "ALTER TABLE explored_endpoints DROP CONSTRAINT reject_managed_alias_completion",
            )
            .execute(&env.pool)
            .await?;
            explorer.run_single_iteration().await?;
            let retried = db::explored_endpoints::find_by_ips(&env.pool, vec![ipv6])
                .await?
                .pop()
                .expect("the same alias is saved after the write recovers");
            assert_eq!(retried.report.chassis, report.chassis);
            assert_eq!(retried.preingestion_state, PreingestionState::Complete);
            assert!(
                !db::explored_endpoints::find_preingest_not_waiting_not_error(&env.pool)
                    .await?
                    .iter()
                    .any(|entry| entry.address == ipv6)
            );
        }

        let sibling = db::explored_endpoints::find_by_ips(&env.pool, vec![ipv4])
            .await?
            .pop()
            .expect("the IPv4 sibling remains saved after refresh");
        assert_eq!(
            sibling.preingestion_state,
            PreingestionState::Complete,
            "{scenario}"
        );
        let interfaces = db::machine_interface::find_by_mac_address(&env.pool, bmc.mac).await?;
        assert_eq!(interfaces.len(), 1, "{scenario}");
        assert_eq!(interfaces[0].id, interface_id, "{scenario}");
        assert_eq!(interfaces[0].machine_id, Some(machine_id), "{scenario}");
        assert_eq!(
            interfaces[0].interface_type,
            model::machine_interface::InterfaceType::Bmc,
            "{scenario}"
        );
        assert_eq!(
            interfaces[0].association_type,
            Some(model::machine_interface_address::InterfaceAssociationType::Machine),
            "{scenario}"
        );
        let mut addresses = interfaces[0].addresses.clone();
        addresses.sort();
        assert_eq!(addresses, vec![ipv4, ipv6], "{scenario}");
        let machines = db::machine::find(
            &env.pool,
            ObjectFilter::<MachineId>::All,
            MachineSearchConfig::default(),
        )
        .await?;
        assert_eq!(machines.len(), case_index + 1, "{scenario}");
        let owner = machines
            .iter()
            .find(|machine| machine.id == machine_id)
            .expect("the BMC's original machine remains saved");
        assert_eq!(
            owner.current_state(),
            &ManagedHostState::Ready,
            "{scenario}"
        );
    }

    Ok(())
}

/// The managed-BMC exception must still leave new, unowned BMCs eligible for
/// normal preingestion when automatic machine creation is enabled.
#[sqlx_test]
async fn test_unowned_bmc_first_discovery_remains_in_preingestion(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::allocation_type::AllocationType;

    let env = Env::new(pool).await;
    let mut bmc = env.new_machine("02:00:00:00:13:04", "Vendor1");
    bmc.discover_dhcp(env.api()).await?;
    let ipv4: IpAddr = bmc.ip.parse()?;
    let address: IpAddr = "2001:db8::8734".parse()?;
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        chassis: vec![Chassis {
            id: "managed-bmc".to_string(),
            serial_number: Some(format!("managed-bmc-{}", bmc.mac)),
            ..Default::default()
        }],
        ..Default::default()
    };
    // Match the managed fixture's family and completed sibling. Only ownership
    // differs, so neither IPv6 nor sibling completion alone may skip preingestion.
    let mut txn = env.pool.txn_begin().await?;
    let interfaces = db::machine_interface::find_by_mac_address(txn.as_mut(), bmc.mac).await?;
    let interface = interfaces
        .first()
        .expect("DHCP created the unowned BMC interface");
    assert_eq!(interface.machine_id, None);
    db::explored_endpoints::insert(ipv4, &report, false, txn.as_mut()).await?;
    db::explored_endpoints::set_preingestion_complete(ipv4, txn.as_mut()).await?;
    let original = db::explored_endpoints::find_all_by_ip(ipv4, txn.as_mut()).await?;
    db::machine_interface_address::insert(
        txn.as_mut(),
        interface.id,
        address,
        AllocationType::Dhcp,
    )
    .await?;
    txn.commit().await?;
    let explorer = env.test_site_explorer(SiteExplorerConfig {
        create_machines: Arc::new(true.into()),
        ..suppression_test_config(1)
    });
    explorer.insert_endpoints(vec![(address, report)]);
    explorer.run_single_iteration().await?;

    let discovered = db::explored_endpoints::find_all_by_ip(address, &env.pool).await?;
    let preingestion =
        db::explored_endpoints::find_preingest_not_waiting_not_error(&env.pool).await?;
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].report.endpoint_type, EndpointType::Bmc);
    assert_eq!(discovered[0].preingestion_state, PreingestionState::Initial);
    assert!(preingestion.iter().any(|entry| entry.address == address));
    assert_eq!(
        db::explored_endpoints::find_by_ips(&env.pool, vec![ipv4]).await?,
        original
    );
    let interfaces_after = db::machine_interface::find_by_mac_address(&env.pool, bmc.mac).await?;
    assert_eq!(interfaces_after.len(), 1);
    assert_eq!(interfaces_after[0].id, interface.id);
    assert_eq!(interfaces_after[0].machine_id, None);
    let mut addresses = interfaces_after[0].addresses.clone();
    addresses.sort();
    assert_eq!(addresses, vec![ipv4, address]);

    Ok(())
}

/// An expected BMC whose first probe fails must be retried before older routine
/// reports. Recovery must release that capacity so routine refresh can resume.
#[sqlx_test]
async fn test_failed_first_probe_is_retried_before_routine_refresh(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Use synthetic BMC identities and an older identified endpoint to expose the backlog.
    let env = Env::new(pool).await;
    let mut machines = vec![
        env.new_machine("02:00:00:00:13:01", "Vendor1"),
        env.new_machine("02:00:00:00:13:02", "Vendor2"),
    ];
    machines.discover_dhcp(env.api()).await?;
    let routine_ip: IpAddr = machines[0].ip.parse()?;
    let retry_ip: IpAddr = machines[1].ip.parse()?;
    let mut txn = env.pool.txn_begin().await?;
    // Declare the BMC so failed probes qualify for refresh-wait retries.
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: machines[1].mac,
            data: ExpectedMachineData {
                serial_number: "synthetic-first-probe-retry".to_string(),
                ..Default::default()
            },
        },
    )
    .await?;
    db::explored_endpoints::insert(
        routine_ip,
        &cached_suppression_report("synthetic later probe failure"),
        false,
        txn.as_mut(),
    )
    .await?;
    db::explored_endpoints::set_preingestion_complete(routine_ip, txn.as_mut()).await?;
    db::explored_endpoints::set_waiting_for_explorer_refresh(routine_ip, txn.as_mut()).await?;
    let routine_before = db::explored_endpoints::find_all_by_ip(routine_ip, txn.as_mut()).await?;
    txn.commit().await?;

    let explorer = env.test_site_explorer(suppression_test_config(1));
    let error = EndpointExplorationError::ConnectionRefused {
        details: "synthetic first probe failure".to_string(),
    };
    explorer.insert_endpoint_result(retry_ip, Err(error.clone()));
    explorer.insert_endpoints(vec![(
        routine_ip,
        EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            ..Default::default()
        },
    )]);

    // The unseen interface gets its first attempt; reload the actual persisted failure row.
    explorer.run_single_iteration().await?;
    let first_failure = db::explored_endpoints::find_all_by_ip(retry_ip, &env.pool).await?;
    assert_eq!(first_failure.len(), 1);
    assert_eq!(first_failure[0].report_version.version_nr(), 1);
    assert_eq!(first_failure[0].report.endpoint_type, EndpointType::Unknown);
    assert_eq!(
        first_failure[0].preingestion_state,
        PreingestionState::Initial
    );
    assert!(!first_failure[0].waiting_for_explorer_refresh);
    assert!(!first_failure[0].exploration_requested);
    assert_eq!(
        first_failure[0].report.last_exploration_error,
        Some(error.clone())
    );
    assert!(
        routine_before[0].report_version.timestamp() < first_failure[0].report_version.timestamp()
    );

    // A repeated failure must still be attempted before the older identified report.
    explorer.run_single_iteration().await?;
    let repeated_failure = db::explored_endpoints::find_all_by_ip(retry_ip, &env.pool).await?;
    let routine_after = db::explored_endpoints::find_all_by_ip(routine_ip, &env.pool).await?;
    assert_eq!(
        repeated_failure[0].report.endpoint_type,
        EndpointType::Unknown
    );
    assert_eq!(
        repeated_failure[0].report.last_exploration_error,
        Some(error)
    );
    assert!(repeated_failure[0].waiting_for_explorer_refresh);
    assert_eq!(
        repeated_failure[0].report_version.version_nr(),
        first_failure[0].report_version.version_nr() + 1
    );
    assert_eq!(
        routine_after[0].report_version,
        routine_before[0].report_version
    );

    // Restore reachability and verify that the saved report clears the failure and wait.
    explorer.insert_endpoints(vec![(
        retry_ip,
        EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            ..Default::default()
        },
    )]);
    explorer.run_single_iteration().await?;
    let recovered = db::explored_endpoints::find_all_by_ip(retry_ip, &env.pool).await?;
    assert_eq!(recovered[0].report.endpoint_type, EndpointType::Bmc);
    assert!(recovered[0].report.last_exploration_error.is_none());
    assert!(!recovered[0].waiting_for_explorer_refresh);
    assert_eq!(
        recovered[0].report_version.version_nr(),
        repeated_failure[0].report_version.version_nr() + 1
    );

    // After identification, the older routine report must regain the single available slot.
    explorer.run_single_iteration().await?;
    let retry_after = db::explored_endpoints::find_all_by_ip(retry_ip, &env.pool).await?;
    let routine_after = db::explored_endpoints::find_all_by_ip(routine_ip, &env.pool).await?;
    assert_eq!(retry_after[0].report_version, recovered[0].report_version);
    assert_eq!(
        routine_after[0].report_version.version_nr(),
        routine_before[0].report_version.version_nr() + 1
    );
    assert_eq!(
        explorer
            .endpoint_explorer()
            .explore_endpoint_calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.ip_address)
            .collect::<Vec<_>>(),
        vec![retry_ip, retry_ip, retry_ip, routine_ip],
        "first failure, failed retry, recovery, then routine refresh must each use one probe"
    );

    Ok(())
}

/// A BMC preingestion parked with `waiting_for_explorer_refresh` is probed
/// ahead of an older routine report inside the `explorations_per_run` budget,
/// while a parked endpoint that preingestion has completed is not.
#[sqlx_test]
async fn test_preingestion_refresh_wait_is_served_within_the_budget(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machines = vec![
        env.new_machine("02:00:00:00:12:01", "Vendor1"),
        env.new_machine("02:00:00:00:12:02", "Vendor2"),
        env.new_machine("02:00:00:00:12:03", "Vendor3"),
    ];
    machines.discover_dhcp(env.api()).await?;

    let routine_ip: IpAddr = machines[0].ip.parse()?;
    let completed_ip: IpAddr = machines[1].ip.parse()?;
    let parked_ip: IpAddr = machines[2].ip.parse()?;
    let report = cached_suppression_report("refresh wait tiering");

    let mut txn = env.pool.txn_begin().await?;
    // Inserted first, so the routine endpoint carries the oldest report.
    db::explored_endpoints::insert(routine_ip, &report, false, txn.as_mut()).await?;
    db::explored_endpoints::insert(completed_ip, &report, false, txn.as_mut()).await?;
    db::explored_endpoints::insert(parked_ip, &report, false, txn.as_mut()).await?;
    db::explored_endpoints::set_preingestion_complete(completed_ip, txn.as_mut()).await?;
    db::explored_endpoints::set_waiting_for_explorer_refresh(completed_ip, txn.as_mut()).await?;
    db::explored_endpoints::set_preingestion_initial_bmc_reset(
        parked_ip,
        InitialBmcResetPhase::WaitForExplorerRefresh,
        txn.as_mut(),
    )
    .await?;
    db::explored_endpoints::set_waiting_for_explorer_refresh(parked_ip, txn.as_mut()).await?;
    let parked_before = db::explored_endpoints::find_all_by_ip(parked_ip, txn.as_mut()).await?;
    let completed_before =
        db::explored_endpoints::find_all_by_ip(completed_ip, txn.as_mut()).await?;
    txn.commit().await?;
    assert!(parked_before[0].waiting_for_explorer_refresh);
    assert!(!parked_before[0].exploration_requested);

    let explorer = env.test_site_explorer(suppression_test_config(1));
    explorer.insert_endpoints(
        [routine_ip, completed_ip, parked_ip]
            .into_iter()
            .map(|ip| {
                (
                    ip,
                    EndpointExplorationReport {
                        endpoint_type: EndpointType::Bmc,
                        ..Default::default()
                    },
                )
            })
            .collect(),
    );
    explorer.run_single_iteration().await?;

    assert_eq!(
        explorer
            .endpoint_explorer()
            .explore_endpoint_calls
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.ip_address)
            .collect::<Vec<_>>(),
        vec![parked_ip],
        "the budget of one goes to the parked BMC, not the oldest routine report"
    );
    let parked_after = db::explored_endpoints::find_all_by_ip(parked_ip, &env.pool).await?;
    assert!(!parked_after[0].waiting_for_explorer_refresh);
    assert_eq!(
        parked_after[0].report_version.version_nr(),
        parked_before[0].report_version.version_nr() + 1
    );
    let completed_after = db::explored_endpoints::find_all_by_ip(completed_ip, &env.pool).await?;
    assert!(completed_after[0].waiting_for_explorer_refresh);
    assert_eq!(
        completed_after[0].report_version,
        completed_before[0].report_version
    );

    Ok(())
}

#[sqlx_test]
async fn test_suppression_is_acknowledged_before_credential_loading_failure(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, credentials, _) = credential_test_env(pool).await?;
    // Leave an unsuppressed endpoint eligible, so a missing snapshot must prevent a probe.
    let mut machine = env.new_machine("02:00:00:00:12:02", "Vendor");
    machine.discover_dhcp(env.api()).await?;
    let suppressed_mac: MacAddress = "02:00:00:00:12:01".parse()?;
    let mut txn = env.pool.txn_begin().await?;
    db::bmc_suppression::upsert(
        txn.as_mut(),
        &suppression_input(suppressed_mac, BmcSuppressionSubsystem::SiteExplorer),
    )
    .await?;
    txn.commit().await?;

    let explorer = env.test_site_explorer(suppression_test_config(1));
    credentials
        .delete_credentials(&CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::SiteWideRoot,
        })
        .await
        .expect("test credential store operation");
    explorer
        .run_single_iteration()
        .await
        .expect_err("credential loading should fail the iteration");

    assert_eq!(
        explorer.endpoint_explorer().explore_endpoint_call_count(),
        0
    );
    assert!(
        db::bmc_suppression::find(
            &env.pool,
            suppressed_mac,
            BmcSuppressionSubsystem::SiteExplorer,
            BmcSuppressionSource::Decommissioning,
        )
        .await?
        .unwrap()
        .acknowledged_at
        .is_some()
    );

    Ok(())
}

#[sqlx_test]
async fn test_suppression_acknowledgement_waits_for_in_flight_exploration(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machine = env.new_machine("02:00:00:00:12:11", "Vendor");
    machine.discover_dhcp(env.api()).await?;
    let bmc_ip: IpAddr = machine.ip.parse()?;
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        ..Default::default()
    };

    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert(bmc_ip, &report, false, txn.as_mut()).await?;
    txn.commit().await?;

    let explorer = env.test_site_explorer(suppression_test_config(1));
    explorer.insert_endpoints(vec![(bmc_ip, report)]);
    let blocker = explorer.endpoint_explorer().block_next_exploration();
    let service = explorer.endpoint_exploration_service();
    let instrumentation = env.api().instrumentation().clone();
    let refresh = tokio::spawn(async move {
        service
            .refresh_endpoint_report(bmc_ip, &instrumentation)
            .await
    });
    blocker.wait_until_started().await;

    let mut txn = env.pool.txn_begin().await?;
    db::bmc_suppression::upsert(
        txn.as_mut(),
        &suppression_input(machine.mac, BmcSuppressionSubsystem::SiteExplorer),
    )
    .await?;
    txn.commit().await?;

    explorer.run_single_iteration().await?;
    let suppression = db::bmc_suppression::find(
        &env.pool,
        machine.mac,
        BmcSuppressionSubsystem::SiteExplorer,
        BmcSuppressionSource::Decommissioning,
    )
    .await?
    .unwrap();
    assert!(
        suppression.acknowledged_at.is_none(),
        "suppression must remain pending while an endpoint probe holds the lock"
    );

    blocker.release();
    refresh.await??;
    explorer.run_single_iteration().await?;
    let suppression = db::bmc_suppression::find(
        &env.pool,
        machine.mac,
        BmcSuppressionSubsystem::SiteExplorer,
        BmcSuppressionSource::Decommissioning,
    )
    .await?
    .unwrap();
    assert!(
        suppression.acknowledged_at.is_some(),
        "suppression should be acknowledged after the in-flight probe releases its lock"
    );

    Ok(())
}

#[sqlx_test]
async fn test_exploration_failure_logs_error_once(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_instrument::testing::capture_logs_on_current_thread;
    use carbide_test_support::value_scenarios;
    use model::machine_interface_address::MachineInterfaceAssociation;

    let target_port = 8443;
    let env = Env::new(pool).await;
    let mut machines = vec![
        env.new_machine("02:00:00:00:15:01", "Vendor1"),
        env.new_machine("02:00:00:00:15:02", "Vendor2"),
    ];
    machines.discover_dhcp(env.api()).await?;

    let hardware_info = HardwareInfo {
        dmi_data: Some(DmiData {
            product_serial: "failure-log-host".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let machine_id = from_hardware_info_with_type(&hardware_info, MachineType::Host)?;
    let mut txn = env.pool.txn_begin().await?;
    db::machine::create(
        &mut txn,
        None,
        &machine_id,
        ManagedHostState::Ready,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    let interfaces =
        db::machine_interface::find_by_mac_address(txn.as_mut(), machines[0].mac).await?;
    db::machine_interface::associate_bmc_interface(
        &interfaces[0].id,
        MachineInterfaceAssociation::Machine(machine_id),
        &mut txn,
    )
    .await?;
    txn.commit().await?;

    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 2,
        concurrent_explorations: 1,
        override_target_port: Some(target_port),
        create_machines: Arc::new(false.into()),
        ..Default::default()
    });
    let error = EndpointExplorationError::ConnectionRefused {
        details: "simulated connection refusal".to_string(),
    };
    for machine in &machines {
        explorer.insert_endpoint_result(machine.ip.parse()?, Err(error.clone()));
    }

    // Keep pooled connections on the test runtime for the report reads below.
    let (guard, read_logs) = capture_logs_on_current_thread();
    explorer.run_single_iteration().await?;
    drop(guard);
    let logs = read_logs();
    for machine in &machines {
        let report = db::explored_endpoints::find_report_by_ip(&env.pool, machine.ip.parse()?)
            .await?
            .expect("the first failure must produce a stored report");
        assert_eq!(report.last_exploration_error.as_ref(), Some(&error));
        assert!(report.last_exploration_latency.is_some());
    }
    let expected_error = error.to_string();

    value_scenarios!(
        run = |index: usize| {
            let endpoint = format!("{}:{target_port}", machines[index].ip);
            assert!(logs.iter().any(|log| {
                log.message == "Endpoint is getting explored"
                    && log.field("bmc_ip_address") == Some(endpoint.as_str())
            }), "expected a probe to {endpoint}");
            let mut events = logs.iter().filter(|log| {
                log.message == "Failed to explore endpoint"
                    && log.field("endpoint") == Some(endpoint.as_str())
            });
            let log = events.next().expect("endpoint exploration must log its failure");
            assert!(events.next().is_none(), "expected one failure event per endpoint");
            (
                log.field("error"),
                log.field("text"),
                log.field("machine_state"),
            )
        };
        "with machine state" {
            0usize => (Some(expected_error.as_str()), None, Some("Ready")),
        }
        "without machine state" {
            1usize => (Some(expected_error.as_str()), None, None),
        }
    );
    Ok(())
}

#[sqlx_test]
async fn test_handle_redfish_error_powers_on_primary_machine_address(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::allocation_type::AllocationType;

    let env = Env::new(pool).await;
    let target_port = 8443;

    let mut machine = env.new_machine("6a:6b:6c:6d:6e:70", "Vendor1");
    machine.discover_dhcp(env.api()).await?;
    let bmc_ip: IpAddr = machine.ip.parse()?;
    let ipv6: IpAddr = "2001:db8::6e70".parse()?;

    let mut txn = env.pool.txn_begin().await?;
    let interface = db::machine_interface::find_by_ip(txn.as_mut(), bmc_ip)
        .await?
        .expect("DHCP created the BMC interface");
    db::machine_interface_address::insert(&mut txn, interface.id, ipv6, AllocationType::Dhcp)
        .await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: machine.mac,
            data: ExpectedMachineData {
                serial_number: "host-needs-power-on".to_string(),
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 2,
        concurrent_explorations: 1,
        override_target_port: Some(target_port),
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    let error = EndpointExplorationError::RedfishError {
        details: "transient redfish failure".to_string(),
        response_body: None,
        response_code: Some(500),
    };
    for address in [bmc_ip, ipv6] {
        explorer.insert_endpoint_result(address, Err(error.clone()));
        explorer
            .endpoint_explorer()
            .power_states
            .lock()
            .unwrap()
            .insert(address, BmcPowerState::Off);
    }

    explorer.run_single_iteration().await?;

    {
        let calls = explorer
            .endpoint_explorer()
            .redfish_power_control_calls
            .lock()
            .unwrap();
        assert_eq!(
            calls.as_slice(),
            &[(
                std::net::SocketAddr::new(bmc_ip, target_port),
                ResetType::On
            )]
        );
    }

    let endpoints = db::explored_endpoints::find_by_ips(&env.pool, vec![bmc_ip, ipv6]).await?;
    assert_eq!(endpoints.len(), 2);
    for endpoint in endpoints {
        assert_eq!(endpoint.preingestion_state, PreingestionState::Initial);
        assert_eq!(endpoint.report.last_exploration_error, Some(error.clone()));
        assert!(endpoint.last_redfish_bmc_reset.is_none());
        assert!(endpoint.last_ipmitool_bmc_reset.is_none());
    }
    Ok(())
}

#[sqlx_test]
async fn test_handle_redfish_error_resets_only_primary_bmc_address(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::allocation_type::AllocationType;

    let env = Env::new(pool).await;
    let mut machine = env.new_machine("02:00:00:00:15:03", "Vendor1");
    machine.discover_dhcp(env.api()).await?;
    let ipv4: IpAddr = machine.ip.parse()?;
    let ipv6: IpAddr = "2001:db8::1503".parse()?;
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        ..Default::default()
    };
    let mut txn = env.pool.txn_begin().await?;
    let interface = db::machine_interface::find_by_ip(txn.as_mut(), ipv4)
        .await?
        .expect("DHCP created the BMC interface");
    db::machine_interface_address::insert(&mut txn, interface.id, ipv6, AllocationType::Dhcp)
        .await?;
    for address in [ipv4, ipv6] {
        db::explored_endpoints::insert(address, &report, false, &mut txn).await?;
        db::explored_endpoints::set_preingestion_complete(address, &mut txn).await?;
    }
    txn.commit().await?;

    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 2,
        concurrent_explorations: 1,
        create_machines: Arc::new(false.into()),
        ..Default::default()
    });
    let error = EndpointExplorationError::RedfishError {
        details: "transient redfish failure".to_string(),
        response_body: None,
        response_code: Some(500),
    };
    for address in [ipv4, ipv6] {
        explorer.insert_endpoint_result(address, Err(error.clone()));
    }

    explorer.run_single_iteration().await?;

    let endpoints = db::explored_endpoints::find_by_ips(&env.pool, vec![ipv4, ipv6]).await?;
    assert_eq!(endpoints.len(), 2);
    for endpoint in endpoints {
        assert_eq!(endpoint.preingestion_state, PreingestionState::Complete);
        assert_eq!(endpoint.report.last_exploration_error, Some(error.clone()));
        assert_eq!(
            endpoint.last_redfish_bmc_reset.is_some(),
            endpoint.address == ipv4
        );
        assert!(endpoint.last_ipmitool_bmc_reset.is_none());
    }

    // IPv6 becomes the remediation address when it is the interface's only address.
    let mut txn = env.pool.txn_begin().await?;
    assert!(
        db::machine_interface_address::delete_by_interface_family(
            &mut txn,
            interface.id,
            carbide_network::ip::IpAddressFamily::Ipv4,
            AllocationType::Dhcp,
        )
        .await?
    );
    db::explored_endpoints::delete(&mut txn, ipv4).await?;
    txn.commit().await?;
    explorer.run_single_iteration().await?;

    let endpoints = db::explored_endpoints::find_by_ips(&env.pool, vec![ipv6]).await?;
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].preingestion_state, PreingestionState::Complete);
    assert!(endpoints[0].last_redfish_bmc_reset.is_some());
    assert!(endpoints[0].last_ipmitool_bmc_reset.is_none());
    assert!(
        explorer
            .endpoint_explorer()
            .redfish_power_control_calls
            .lock()
            .unwrap()
            .is_empty()
    );
    Ok(())
}

#[sqlx_test]
async fn test_rejected_exploration_error_skips_only_its_remediation(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machines = vec![
        env.new_machine("02:00:00:00:13:01", "Vendor1"),
        env.new_machine("02:00:00:00:13:02", "Vendor2"),
    ];
    machines.discover_dhcp(env.api()).await?;
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        model: Some("cached hardware model".to_string()),
        last_exploration_error: Some(EndpointExplorationError::AvoidLockout),
        last_exploration_latency: Some(Duration::from_secs(12)),
        ..Default::default()
    };
    let mut txn = env.pool.txn_begin().await?;
    for machine in &machines {
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: machine.mac,
                data: ExpectedMachineData {
                    serial_number: format!("host-{}", machine.mac),
                    ..Default::default()
                },
            },
        )
        .await?;
        db::explored_endpoints::insert(machine.ip.parse()?, &report, false, &mut txn).await?;
    }
    txn.commit().await?;

    let mut endpoints = db::explored_endpoints::find_all(&env.pool).await?;
    endpoints.sort_by_key(|endpoint| endpoint.address);
    assert_eq!(endpoints.len(), 2);
    let stale_endpoint = &endpoints[0];
    let sibling_endpoint = &endpoints[1];

    // Set `exploration_requested` to probe this endpoint first. The persistence
    // loop sorts by IP, so rejecting the first write must still allow the
    // sibling's update.
    let mut txn = env.pool.txn_begin().await?;
    assert_eq!(
        db::explored_endpoints::re_explore_if_version_matches(
            stale_endpoint.address,
            stale_endpoint.report_version,
            &mut txn,
        )
        .await?,
        ConditionalWrite::Applied(())
    );
    txn.commit().await?;

    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 2,
        concurrent_explorations: 1,
        create_machines: Arc::new(false.into()),
        ..Default::default()
    });
    let error = EndpointExplorationError::RedfishError {
        details: "transient redfish failure".to_string(),
        response_body: None,
        response_code: Some(500),
    };
    for endpoint in &endpoints {
        explorer.insert_endpoint_result(endpoint.address, Err(error.clone()));
        explorer
            .endpoint_explorer()
            .power_states
            .lock()
            .unwrap()
            .insert(endpoint.address, BmcPowerState::Off);
    }

    let blocker = explorer.endpoint_explorer().block_next_exploration();
    let clear_during_probe = async {
        blocker.wait_until_started().await;
        assert_eq!(
            explorer
                .endpoint_explorer()
                .explore_endpoint_calls
                .lock()
                .unwrap()[0]
                .ip_address,
            stale_endpoint.address,
        );
        env.api()
            .clear_site_exploration_error(Request::new(
                rpc::forge::ClearSiteExplorationErrorRequest {
                    ip_address: stale_endpoint.address.to_string(),
                },
            ))
            .await?;
        let cleared_endpoint =
            db::explored_endpoints::find_by_ips(&env.pool, vec![stale_endpoint.address])
                .await?
                .pop()
                .unwrap();
        blocker.release();
        Ok::<_, Box<dyn std::error::Error>>(cleared_endpoint)
    };
    let iteration = async {
        explorer.run_single_iteration().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (_, cleared_endpoint) = tokio::try_join!(iteration, clear_during_probe)?;

    let mut persisted = db::explored_endpoints::find_all(&env.pool).await?;
    persisted.sort_by_key(|endpoint| endpoint.address);
    assert_eq!(persisted.len(), 2);
    assert_eq!(cleared_endpoint.report.last_exploration_error, None);
    assert_eq!(
        cleared_endpoint.report_version.version_nr(),
        stale_endpoint.report_version.version_nr() + 1,
    );
    assert_eq!(persisted[0].report, cleared_endpoint.report);
    assert_eq!(persisted[0].report_version, cleared_endpoint.report_version);
    assert_eq!(persisted[1].report.last_exploration_error, Some(error));
    assert_eq!(persisted[1].report.model, report.model);
    assert_eq!(
        persisted[1].report_version.version_nr(),
        sibling_endpoint.report_version.version_nr() + 1,
    );
    assert_eq!(
        explorer
            .endpoint_explorer()
            .redfish_power_control_calls
            .lock()
            .unwrap()
            .as_slice(),
        &[(
            std::net::SocketAddr::new(sibling_endpoint.address, 443),
            ResetType::On,
        )],
    );

    let counts: HashMap<_, _> = env
        .test_harness
        .test_meter
        .parsed_metrics("carbide_site_explorer_update_explored_endpoints_count")
        .into_iter()
        .collect();
    assert_eq!(counts["{kind=\"endpoint_error_update_attempts\"}"], "2");
    assert_eq!(counts["{kind=\"redfish_remediation_candidates\"}"], "1");
    Ok(())
}

/// A probe report the database rejected as stale does not count as refreshed:
/// the identify phase reads the host's power state live instead of trusting
/// the stored report, which another writer replaced during the probe.
#[sqlx_test]
async fn test_rejected_report_is_not_treated_as_refreshed_for_ingestion(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machines = vec![env.new_machine("02:00:00:00:15:01", "Vendor1")];
    machines.discover_dhcp(env.api()).await?;
    let machine = &machines[0];
    let address: IpAddr = machine.ip.parse()?;
    let serial = format!("host-{}", machine.mac);
    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: machine.mac,
            data: ExpectedMachineData {
                serial_number: serial.clone(),
                ..Default::default()
            },
        },
    )
    .await?;
    // The stored report says the host is on, and the live host is off.
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        last_exploration_error: Some(EndpointExplorationError::AvoidLockout),
        systems: vec![ComputerSystem {
            id: "System_0".to_string(),
            serial_number: Some(serial),
            power_state: PowerState::On,
            ..Default::default()
        }],
        ..Default::default()
    };
    db::explored_endpoints::insert(address, &report, false, &mut txn).await?;
    db::explored_endpoints::set_preingestion_complete(address, &mut txn).await?;
    db::explored_endpoints::request_exploration_for_addresses(&[address], txn.as_mut()).await?;
    txn.commit().await?;
    let seeded = db::explored_endpoints::find_by_ips(&env.pool, vec![address])
        .await?
        .pop()
        .expect("the endpoint is registered");

    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 1,
        concurrent_explorations: 1,
        create_machines: Arc::new(false.into()),
        ..Default::default()
    });
    let mut probe_report = report.clone();
    probe_report.last_exploration_error = None;
    probe_report.systems[0].power_state = PowerState::Off;
    explorer.insert_endpoint_result(address, Ok(probe_report));
    explorer
        .endpoint_explorer()
        .power_states
        .lock()
        .unwrap()
        .insert(address, BmcPowerState::Off);

    // The operator's clear commits while the probe is in flight, so the
    // probe's report is rejected as stale.
    let blocker = explorer.endpoint_explorer().block_next_exploration();
    let clear_during_probe = async {
        blocker.wait_until_started().await;
        env.api()
            .clear_site_exploration_error(Request::new(
                rpc::forge::ClearSiteExplorationErrorRequest {
                    ip_address: address.to_string(),
                },
            ))
            .await?;
        blocker.release();
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let iteration = async {
        explorer.run_single_iteration().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    tokio::try_join!(iteration, clear_during_probe)?;

    let persisted = db::explored_endpoints::find_by_ips(&env.pool, vec![address])
        .await?
        .pop()
        .expect("the endpoint is still registered");
    assert_eq!(
        persisted.report_version.version_nr(),
        seeded.report_version.version_nr() + 1,
        "only the clear's write was accepted"
    );
    assert!(persisted.waiting_for_explorer_refresh);
    assert_eq!(persisted.report.last_exploration_error, None);
    assert_eq!(
        persisted.report.systems[0].power_state,
        PowerState::On,
        "the stored power state is the stale cached one"
    );
    assert_eq!(
        explorer
            .endpoint_explorer()
            .redfish_get_power_state_calls
            .lock()
            .unwrap()
            .as_slice(),
        &[std::net::SocketAddr::new(address, 443)],
        "the host's power state is read live"
    );
    assert_eq!(
        explorer
            .endpoint_explorer()
            .redfish_power_control_calls
            .lock()
            .unwrap()
            .as_slice(),
        &[(std::net::SocketAddr::new(address, 443), ResetType::On,)],
        "the live reading drives a power-on, not an ingestion"
    );
    Ok(())
}

/// Verifies GB200 firmware inventory fallbacks refresh topology when System_0 omits its BIOS version.
#[sqlx_test]
async fn test_site_explorer_uses_gb200_firmware_inventory_for_topology_versions(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machine = env.new_machine("02:00:00:00:15:01", "SyntheticVendor");
    machine.discover_dhcp(env.api()).await?;
    let address: IpAddr = machine.ip.parse()?;

    // Seed a discovered host whose topology still contains old firmware versions.
    let serial = "synthetic-host-serial";
    let hardware_info = HardwareInfo {
        dmi_data: Some(DmiData {
            product_serial: serial.to_string(),
            bios_version: "old-bios-version".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let machine_id = from_hardware_info_with_type(&hardware_info, MachineType::Host)?;
    let mut txn = env.pool.begin().await?;
    db::machine::create(
        &mut txn,
        None,
        &machine_id,
        ManagedHostState::Ready,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    db::machine_topology::create_or_update(&mut txn, &machine_id, &hardware_info).await?;
    db::machine_topology::update_firmware_version_by_machine_id(
        &mut txn,
        &machine_id,
        "old-bmc-version",
        "old-bios-version",
    )
    .await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: machine.mac,
            data: ExpectedMachineData {
                serial_number: serial.to_string(),
                ..Default::default()
            },
        },
    )
    .await?;

    // Register an earlier report so the endpoint is eligible for an explicit refresh.
    let prior_report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        machine_id: Some(machine_id),
        systems: vec![ComputerSystem {
            id: "System_0".to_string(),
            serial_number: Some(serial.to_string()),
            bios_version: Some("old-bios-version".to_string()),
            ..Default::default()
        }],
        service: vec![Service {
            id: "FirmwareInventory".to_string(),
            inventories: vec![Inventory {
                id: "BMC".to_string(),
                version: Some("old-bmc-version".to_string()),
                ..Default::default()
            }],
        }],
        ..Default::default()
    };
    db::explored_endpoints::insert(address, &prior_report, false, &mut txn).await?;
    db::explored_endpoints::request_exploration_for_addresses(&[address], txn.as_mut()).await?;
    txn.commit().await?;

    // Return GB200's layout: no System_0 BIOS and only firmware-inventory versions.
    let report = EndpointExplorationReport {
        endpoint_type: EndpointType::Bmc,
        machine_id: Some(machine_id),
        systems: vec![ComputerSystem {
            id: "System_0".to_string(),
            serial_number: Some(serial.to_string()),
            bios_version: None,
            ..Default::default()
        }],
        service: vec![Service {
            id: "FirmwareInventory".to_string(),
            inventories: vec![
                Inventory {
                    id: "FW_BMC_0".to_string(),
                    version: Some("new-bmc-version".to_string()),
                    ..Default::default()
                },
                Inventory {
                    id: "HGX_FW_CPU_0".to_string(),
                    version: Some("new-bios-version".to_string()),
                    ..Default::default()
                },
            ],
        }],
        ..Default::default()
    };
    assert!(report.versions.is_empty());
    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 1,
        concurrent_explorations: 1,
        create_machines: Arc::new(false.into()),
        ..Default::default()
    });
    explorer.insert_endpoint_result(address, Ok(report));
    explorer
        .endpoint_explorer()
        .power_states
        .lock()
        .unwrap()
        .insert(address, BmcPowerState::Off);
    explorer.run_single_iteration().await?;

    // Both topology versions must come from the GB200 firmware inventory entries.
    let topologies =
        db::machine_topology::find_latest_by_machine_ids(&env.pool, &[machine_id]).await?;
    let topology = &topologies[&machine_id].topology;
    assert_eq!(
        topology.bmc_info.firmware_version.as_deref(),
        Some("new-bmc-version")
    );
    assert_eq!(
        topology
            .discovery_data
            .info
            .dmi_data
            .as_ref()
            .unwrap()
            .bios_version,
        "new-bios-version"
    );

    Ok(())
}

#[sqlx_test]
async fn test_rejected_successful_report_preserves_only_accepted_topology(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machines = vec![
        env.new_machine("02:00:00:00:14:01", "Vendor1"),
        env.new_machine("02:00:00:00:14:02", "Vendor2"),
    ];
    machines.discover_dhcp(env.api()).await?;
    let mut txn = env.pool.txn_begin().await?;
    for machine in &machines {
        let serial = format!("host-{}", machine.mac);
        let hardware_info = HardwareInfo {
            dmi_data: Some(DmiData {
                product_serial: serial.clone(),
                bios_version: "old-bios".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let machine_id = from_hardware_info_with_type(&hardware_info, MachineType::Host)?;
        db::machine::create(
            &mut txn,
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
        // The report's machine_id identifies this topology for firmware writes.
        db::machine_topology::create_or_update(&mut txn, &machine_id, &hardware_info).await?;
        db::machine_topology::update_firmware_version_by_machine_id(
            &mut txn,
            &machine_id,
            "old-bmc",
            "old-bios",
        )
        .await?;
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: machine.mac,
                data: ExpectedMachineData {
                    serial_number: serial.clone(),
                    ..Default::default()
                },
            },
        )
        .await?;
        let report = EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            machine_id: Some(machine_id),
            model: Some("cached hardware model".to_string()),
            last_exploration_error: Some(EndpointExplorationError::AvoidLockout),
            systems: vec![ComputerSystem {
                id: "System_0".to_string(),
                serial_number: Some(serial),
                model: Some("cached hardware model".to_string()),
                bios_version: Some("old-bios".to_string()),
                ..Default::default()
            }],
            service: vec![Service {
                id: "FirmwareInventory".to_string(),
                inventories: vec![Inventory {
                    id: "BMC".to_string(),
                    version: Some("old-bmc".to_string()),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        db::explored_endpoints::insert(machine.ip.parse()?, &report, false, &mut txn).await?;
    }
    txn.commit().await?;

    let mut endpoints = db::explored_endpoints::find_all(&env.pool).await?;
    endpoints.sort_by_key(|endpoint| endpoint.address);
    assert_eq!(endpoints.len(), 2);
    let sibling_endpoint = &endpoints[0];
    let stale_endpoint = &endpoints[1];
    let machine_ids = endpoints
        .iter()
        .map(|endpoint| endpoint.report.machine_id.unwrap())
        .collect::<Vec<_>>();
    let mut txn = env.pool.txn_begin().await?;
    let original_topologies =
        db::machine_topology::find_latest_by_machine_ids(&mut txn, &machine_ids).await?;
    // Probe the stale endpoint first, but persist the sibling first (IP order).
    // Rejecting the stale report must not undo the sibling's accepted writes.
    db::explored_endpoints::request_exploration_for_addresses(
        &[stale_endpoint.address],
        txn.as_mut(),
    )
    .await?;
    txn.commit().await?;

    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 2,
        concurrent_explorations: 1,
        create_machines: Arc::new(false.into()),
        ..Default::default()
    });
    for endpoint in &endpoints {
        let mut report = endpoint.report.clone();
        report.last_exploration_error = None;
        report.systems[0].model = Some("updated hardware model".to_string());
        report.systems[0].bios_version = Some("new-bios".to_string());
        report.service[0].inventories[0].version = Some("new-bmc".to_string());
        explorer.insert_endpoint_result(endpoint.address, Ok(report));
        explorer
            .endpoint_explorer()
            .power_states
            .lock()
            .unwrap()
            .insert(endpoint.address, BmcPowerState::Off);
    }

    let blocker = explorer.endpoint_explorer().block_next_exploration();
    let clear_during_probe = async {
        blocker.wait_until_started().await;
        assert_eq!(
            explorer
                .endpoint_explorer()
                .explore_endpoint_calls
                .lock()
                .unwrap()[0]
                .ip_address,
            stale_endpoint.address,
        );
        env.api()
            .clear_site_exploration_error(Request::new(
                rpc::forge::ClearSiteExplorationErrorRequest {
                    ip_address: stale_endpoint.address.to_string(),
                },
            ))
            .await?;
        let cleared_endpoint =
            db::explored_endpoints::find_by_ips(&env.pool, vec![stale_endpoint.address])
                .await?
                .pop()
                .unwrap();
        blocker.release();
        Ok::<_, Box<dyn std::error::Error>>(cleared_endpoint)
    };
    let iteration = async {
        explorer.run_single_iteration().await?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (_, cleared_endpoint) = tokio::try_join!(iteration, clear_during_probe)?;

    let mut persisted = db::explored_endpoints::find_all(&env.pool).await?;
    persisted.sort_by_key(|endpoint| endpoint.address);
    assert_eq!(persisted.len(), 2);
    assert_eq!(cleared_endpoint.report.last_exploration_error, None);
    assert_eq!(
        cleared_endpoint.report_version.version_nr(),
        stale_endpoint.report_version.version_nr() + 1,
    );
    assert_eq!(persisted[1].report, cleared_endpoint.report);
    assert_eq!(persisted[1].report_version, cleared_endpoint.report_version);
    assert_eq!(
        persisted[0].report.model.as_deref(),
        Some("updated hardware model")
    );
    assert_eq!(
        persisted[0].report.observed_host_bmc_version(),
        Some("new-bmc")
    );
    assert_eq!(persisted[0].report.system_bios_version(), Some("new-bios"));
    assert_eq!(
        persisted[0].report_version.version_nr(),
        sibling_endpoint.report_version.version_nr() + 1,
    );
    let topologies =
        db::machine_topology::find_latest_by_machine_ids(&env.pool, &machine_ids).await?;
    assert_eq!(
        topologies[&machine_ids[1]].topology,
        original_topologies[&machine_ids[1]].topology
    );
    let sibling_topology = &topologies[&machine_ids[0]].topology;
    assert_eq!(
        sibling_topology.bmc_info.firmware_version.as_deref(),
        Some("new-bmc")
    );
    assert_eq!(
        sibling_topology
            .discovery_data
            .info
            .dmi_data
            .as_ref()
            .unwrap()
            .bios_version,
        "new-bios"
    );
    assert!(
        explorer
            .endpoint_explorer()
            .redfish_power_control_calls
            .lock()
            .unwrap()
            .is_empty(),
        "successful reports do not trigger error remediation"
    );
    Ok(())
}

/// Strict ingestion gate: a host whose BMC reports no DPU PCIe devices and
/// whose effective `HostDpuPolicy` resolves to `Manage` is skipped (with a
/// warning + a `NoDpuReportedByHost` pairing-blocker metric) rather than
/// ingested. Operators opt in to zero-DPU through `Nic` or `Ignore`.
#[sqlx_test]
async fn test_site_explorer_skips_unexpected_zero_dpu_host(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;

    let mut machine = env.new_machine("AA:AB:AC:AD:AA:11", "Vendor1");
    machine.discover_dhcp(env.api()).await?;

    // ExpectedMachine with the default `Manage` policy -- the host is expected
    // to have DPUs.
    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: machine.mac,
            data: ExpectedMachineData {
                serial_number: "host-expected-dpus-but-has-none".to_string(),
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    // BMC report with no PCIe devices / no chassis -- the gate sees
    // zero DPUs.
    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 1,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoint_results(vec![(
        machine.ip.parse().unwrap(),
        Ok(EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            vendor: Some(bmc_vendor::BMCVendor::Lenovo),
            systems: vec![ComputerSystem {
                serial_number: Some("0123456789".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        }),
    )]);
    let test_meter = &env.test_harness.test_meter;

    // First iteration populates `explored_endpoints`; second runs
    // `identify_managed_hosts` after preingestion is complete.
    explorer.run_single_iteration().await.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_complete(machine.ip.parse().unwrap(), &mut txn)
        .await?;
    txn.commit().await?;
    let identified = explorer.run_single_iteration().await.unwrap();

    // No managed host should have been identified.
    let explored_managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert!(
        explored_managed_hosts.is_empty(),
        "strict gate should refuse to ingest a zero-DPU host whose policy resolves to `Manage`, got {:?}",
        explored_managed_hosts,
    );

    assert_eq!(
        test_meter
            .formatted_metric("carbide_site_exploration_identified_managed_hosts_count")
            .unwrap(),
        "0"
    );

    // The pairing-blocker metric should have ticked for `NoDpuReportedByHost`.
    let blocker_metric = test_meter
        .formatted_metric("carbide_host_dpu_pairing_blockers_count")
        .expect("expected `carbide_host_dpu_pairing_blockers_count` to be emitted");
    assert!(
        blocker_metric.contains("no_dpu_reported_by_host"),
        "expected pairing-blocker metric to mention `no_dpu_reported_by_host`, got {blocker_metric}",
    );

    Ok(())
}

/// Companion to `test_site_explorer_skips_unexpected_zero_dpu_host`: when
/// the operator selects `HostDpuPolicy::Nic`, a host whose BMC reports
/// zero usable DPU PCIe devices (because anything that is a
/// BlueField has been stripped as "DPU in NIC mode") should be ingested as
/// a zero-DPU managed host -- the operator has already opted into "treat
/// as zero-DPU" semantics through the resolved policy.
#[sqlx_test]
async fn test_site_explorer_ingests_nic_mode_host_with_no_observed_dpus(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;

    let mut machine = env.new_machine("AA:AB:AC:AD:AA:22", "Vendor1");
    machine.discover_dhcp(env.api()).await?;

    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: machine.mac,
            data: ExpectedMachineData {
                serial_number: "host-nic-mode-no-observed-dpus".to_string(),
                dpu_policy: model::expected_machine::HostDpuPolicy::Nic,
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 1,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoint_results(vec![(
        machine.ip.parse().unwrap(),
        Ok(EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            vendor: Some(bmc_vendor::BMCVendor::Lenovo),
            systems: vec![ComputerSystem {
                serial_number: Some("0123456789".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        }),
    )]);

    explorer.run_single_iteration().await.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_complete(machine.ip.parse().unwrap(), &mut txn)
        .await?;
    txn.commit().await?;
    let identified = explorer.run_single_iteration().await.unwrap();

    let explored_managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert_eq!(
        explored_managed_hosts.len(),
        1,
        "Nic policy should let the host through the strict gate even with zero observed DPUs",
    );
    assert!(
        explored_managed_hosts[0].dpus.is_empty(),
        "Nic-policy hosts ingest with an empty `dpus` vector",
    );

    Ok(())
}

/// Third member of the zero-DPU triad (alongside the `Manage`-policy skip
/// test and the `Nic`-policy ingest test): a host with
/// `HostDpuPolicy::Ignore` ingests as a zero-DPU managed host. The `Ignore`
/// fast-path in `identify_managed_hosts` short-circuits before any
/// DPU PCIe enumeration, so this holds regardless of what the BMC reports.
#[sqlx_test]
async fn test_site_explorer_ingests_no_dpu_host(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;

    let mut machine = env.new_machine("AA:AB:AC:AD:AA:33", "Vendor1");
    machine.discover_dhcp(env.api()).await?;

    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: machine.mac,
            data: ExpectedMachineData {
                serial_number: "host-no-dpu-declared".to_string(),
                dpu_policy: model::expected_machine::HostDpuPolicy::Ignore,
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 1,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoint_results(vec![(
        machine.ip.parse().unwrap(),
        Ok(EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            vendor: Some(bmc_vendor::BMCVendor::Lenovo),
            systems: vec![ComputerSystem {
                serial_number: Some("0123456789".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        }),
    )]);

    explorer.run_single_iteration().await.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_complete(machine.ip.parse().unwrap(), &mut txn)
        .await?;
    txn.commit().await?;
    let identified = explorer.run_single_iteration().await.unwrap();

    let explored_managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert_eq!(
        explored_managed_hosts.len(),
        1,
        "Ignore policy should ingest the host as zero-DPU",
    );
    assert!(
        explored_managed_hosts[0].dpus.is_empty(),
        "Ignore hosts ingest with an empty `dpus` vector",
    );

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_unknown_vendor(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let underlay_segment = env.underlay_segment;

    let mut machine = env.new_machine("B8:3F:D2:90:97:A7", "Vendor1");
    machine.discover_dhcp(env.api()).await?;

    assert_eq!(
        db::machine_interface::count_by_segment_id(&env.pool, &underlay_segment.id)
            .await
            .unwrap(),
        1
    );

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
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
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoint_result(
        machine.ip.parse().unwrap(),
        Err(EndpointExplorationError::UnsupportedVendor {
            vendor: "Unknown".to_string(),
        }),
    );

    explorer.run_single_iteration().await.unwrap();
    // Since we configured a limit of 2 entries, we should have those 2 results now
    let explored = db::explored_endpoints::find_all(&env.pool).await.unwrap();
    assert_eq!(explored.len(), 1);
    let report = &explored[0];
    assert_eq!(report.report_version.version_nr(), 1);
    assert_eq!(
        report.report.last_exploration_error,
        Some(EndpointExplorationError::UnsupportedVendor {
            vendor: "Unknown".to_string(),
        })
    );

    let guard = explorer.endpoint_explorer().reports.lock().unwrap();
    let res = guard.get(&report.address).unwrap().as_ref();
    assert!(res.is_err());
    assert_eq!(
        res.unwrap_err(),
        report.report.last_exploration_error.as_ref().unwrap()
    );

    Ok(())
}

#[sqlx_test]
async fn test_expected_machine_device_type_metrics(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;

    let test_sku_gpu_id = format!("test-sku-gpu-{}", uuid::Uuid::new_v4());
    let test_sku_no_type_id = format!("test-sku-no-type-{}", uuid::Uuid::new_v4());
    const EXPECTED_MACHINE_1_MAC: &str = "AA:BB:CC:DD:EE:01";
    const EXPECTED_MACHINE_2_MAC: &str = "AA:BB:CC:DD:EE:02";
    const EXPECTED_MACHINE_3_MAC: &str = "AA:BB:CC:DD:EE:03";

    // Create fake machines with network interfaces so they can be discovered
    let mut machines = vec![
        env.new_machine(EXPECTED_MACHINE_1_MAC, "Vendor1"),
        env.new_machine(EXPECTED_MACHINE_2_MAC, "Vendor2"),
        env.new_machine(EXPECTED_MACHINE_3_MAC, "Vendor3"),
    ];
    machines.discover_dhcp(env.api()).await?;

    // Create test SKUs in database
    let mut txn = env.pool.txn_begin().await?;

    let test_sku_with_device_type = model::sku::Sku {
        schema_version: db::sku::CURRENT_SKU_VERSION,
        id: test_sku_gpu_id.clone(),
        description: "Test GPU SKU".to_string(),
        created: chrono::Utc::now(),
        updated: None,
        components: model::sku::SkuComponents {
            chassis: model::sku::SkuComponentChassis {
                vendor: format!("test_vendor_gpu_{}", uuid::Uuid::new_v4()),
                model: format!("test_model_gpu_{}", uuid::Uuid::new_v4()),
                architecture: "x86_64".to_string(),
            },
            cpus: vec![],
            gpus: vec![],
            memory: vec![],
            infiniband_devices: vec![],
            storage: vec![],
            tpm: None,
        },
        device_type: Some("gpu".to_string()),
    };

    let test_sku_without_device_type = model::sku::Sku {
        schema_version: db::sku::CURRENT_SKU_VERSION,
        id: test_sku_no_type_id.clone(),
        description: "Test SKU without device type".to_string(),
        created: chrono::Utc::now(),
        updated: None,
        components: model::sku::SkuComponents {
            chassis: model::sku::SkuComponentChassis {
                vendor: format!("test_vendor_no_type_{}", uuid::Uuid::new_v4()),
                model: format!("test_model_no_type_{}", uuid::Uuid::new_v4()),
                architecture: "x86_64".to_string(),
            },
            cpus: vec![],
            gpus: vec![],
            memory: vec![],
            infiniband_devices: vec![],
            storage: vec![],
            tpm: None,
        },
        device_type: None,
    };

    db::sku::create(&mut txn, &test_sku_with_device_type).await?;
    db::sku::create(&mut txn, &test_sku_without_device_type).await?;

    // Create expected machines with different SKU configurations
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: EXPECTED_MACHINE_1_MAC.parse().unwrap(),
            data: ExpectedMachineData {
                bmc_username: "user1".to_string(),
                bmc_password: "pass1".to_string(),
                serial_number: "serial1".to_string(),
                fallback_dpu_serial_numbers: vec![],
                metadata: Metadata::new_with_default_name(),
                sku_id: Some(test_sku_gpu_id.clone()),
                default_pause_ingestion_and_poweron: None,
                interfaces: vec![],
                rack_id: None,
                dpf_enabled: Some(true),
                bmc_ip_address: None,
                bmc_retain_credentials: None,
                dpu_policy: Default::default(),
                bmc_ip_allocation: Default::default(),
                host_lifecycle_profile: Default::default(),
                server_name: None,
                replace_dpu_loopbacks: false,
            },
        },
    )
    .await?;

    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: EXPECTED_MACHINE_2_MAC.parse().unwrap(),
            data: ExpectedMachineData {
                bmc_username: "user2".to_string(),
                bmc_password: "pass2".to_string(),
                serial_number: "serial2".to_string(),
                fallback_dpu_serial_numbers: vec![],
                metadata: Metadata::new_with_default_name(),
                sku_id: Some(test_sku_no_type_id.clone()),
                default_pause_ingestion_and_poweron: None,
                interfaces: vec![],
                rack_id: None,
                dpf_enabled: Some(true),
                bmc_ip_address: None,
                bmc_retain_credentials: None,
                dpu_policy: Default::default(),
                bmc_ip_allocation: Default::default(),
                host_lifecycle_profile: Default::default(),
                server_name: None,
                replace_dpu_loopbacks: false,
            },
        },
    )
    .await?;

    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: EXPECTED_MACHINE_3_MAC.parse().unwrap(),
            data: ExpectedMachineData {
                bmc_username: "user3".to_string(),
                bmc_password: "pass3".to_string(),
                serial_number: "serial3".to_string(),
                fallback_dpu_serial_numbers: vec![],
                metadata: Metadata::new_with_default_name(),
                sku_id: None, // No SKU
                default_pause_ingestion_and_poweron: None,
                interfaces: vec![],
                rack_id: None,
                dpf_enabled: Some(true),
                bmc_ip_address: None,
                bmc_retain_credentials: None,
                dpu_policy: Default::default(),
                bmc_ip_allocation: Default::default(),
                host_lifecycle_profile: Default::default(),
                server_name: None,
                replace_dpu_loopbacks: false,
            },
        },
    )
    .await?;

    txn.commit().await?;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 3, // Explore our 3 machines
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(false.into()),
        create_power_shelves: Arc::new(true.into()),
        power_shelves_created_per_run: 1,
        create_switches: Arc::new(true.into()),
        switches_created_per_run: 1,
        ..Default::default()
    };

    let explorer = env.test_site_explorer(explorer_config);
    // Mock exploration results for each machine
    explorer.insert_endpoint_results(vec![
        (
            machines[0].ip.parse().unwrap(),
            Ok(EndpointExplorationReport {
                component_integrities: None,
                component_integrity_unavailable: false,
                hardware_class: None,
                endpoint_type: EndpointType::Bmc,
                last_exploration_error: None,
                last_exploration_latency: Some(std::time::Duration::from_millis(100)),
                vendor: Some(bmc_vendor::BMCVendor::Dell),
                managers: vec![],
                systems: vec![],
                chassis: vec![],
                service: vec![],
                machine_id: None,
                versions: std::collections::HashMap::new(),
                model: Some("test-model".to_string()),
                machine_setup_status: None,
                secure_boot_status: None,
                lockdown_status: None,
                power_shelf_id: None,
                switch_id: None,
                ..Default::default()
            }),
        ),
        (
            machines[1].ip.parse().unwrap(),
            Ok(EndpointExplorationReport {
                component_integrities: None,
                component_integrity_unavailable: false,
                hardware_class: None,
                endpoint_type: EndpointType::Bmc,
                last_exploration_error: None,
                last_exploration_latency: Some(std::time::Duration::from_millis(100)),
                vendor: Some(bmc_vendor::BMCVendor::Nvidia),
                managers: vec![],
                systems: vec![],
                chassis: vec![],
                service: vec![],
                machine_id: None,
                versions: std::collections::HashMap::new(),
                model: Some("test-model".to_string()),
                machine_setup_status: None,
                secure_boot_status: None,
                lockdown_status: None,
                power_shelf_id: None,
                switch_id: None,
                ..Default::default()
            }),
        ),
        (
            machines[2].ip.parse().unwrap(),
            Ok(EndpointExplorationReport {
                component_integrities: None,
                component_integrity_unavailable: false,
                hardware_class: None,
                endpoint_type: EndpointType::Bmc,
                last_exploration_error: None,
                last_exploration_latency: Some(std::time::Duration::from_millis(100)),
                vendor: Some(bmc_vendor::BMCVendor::Supermicro),
                managers: vec![],
                systems: vec![],
                chassis: vec![],
                service: vec![],
                machine_id: None,
                versions: std::collections::HashMap::new(),
                model: Some("test-model".to_string()),
                machine_setup_status: None,
                secure_boot_status: None,
                lockdown_status: None,
                power_shelf_id: None,
                switch_id: None,
                ..Default::default()
            }),
        ),
    ]);
    let test_meter = &env.test_harness.test_meter;

    // Run site explorer to collect metrics
    explorer.run_single_iteration().await.unwrap();

    // Verify expected machines SKU count metrics
    let device_type_metrics: HashMap<String, String> = test_meter
        .parsed_metrics("carbide_site_exploration_expected_machines_sku_count")
        .into_iter()
        .collect();

    assert!(!device_type_metrics.is_empty());

    // Expected machines metrics are now recorded based on both SKU ID and device type
    // Now that we properly set device_type using update_metadata:
    // - 1 machine with GPU SKU -> sku_id=test_sku_gpu_id, device_type="gpu"
    // - 1 machine with no device_type SKU -> sku_id=test_sku_no_type_id, device_type="unknown"
    // - 1 machine with no SKU -> sku_id="unknown", device_type="unknown"

    // Check machine with GPU SKU
    let gpu_sku_key = format!("{{device_type=\"gpu\",sku_id=\"{test_sku_gpu_id}\"}}");
    assert_eq!(device_type_metrics.get(&gpu_sku_key).unwrap(), "1");

    // Check machine with SKU but no device type
    let no_type_sku_key = format!("{{device_type=\"unknown\",sku_id=\"{test_sku_no_type_id}\"}}");
    assert_eq!(device_type_metrics.get(&no_type_sku_key).unwrap(), "1");

    // Check machine with no SKU
    assert_eq!(
        device_type_metrics
            .get("{device_type=\"unknown\",sku_id=\"unknown\"}")
            .unwrap(),
        "1"
    );

    // Verify total count by summing all device types
    let total_count: u32 = device_type_metrics
        .values()
        .map(|v| v.parse::<u32>().unwrap())
        .sum();
    assert_eq!(total_count, 3);

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_default_pause_ingestion_and_poweron(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool.clone()).await;
    let underlay_segment = env.underlay_segment.id;

    let bmc_mac_address = "6a:6b:6c:6d:6e:6f".parse().unwrap();
    let mut txn = pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address,
            data: ExpectedMachineData {
                bmc_username: "ADMIN".into(),
                bmc_password: "Pwd2023x0x0x0x0x7".into(),
                serial_number: "VVG121GL".into(),
                dpu_policy: model::expected_machine::HostDpuPolicy::Ignore,
                default_pause_ingestion_and_poweron: Some(true),
                ..Default::default()
            },
        },
    )
    .await
    .unwrap();
    txn.commit().await?;

    let mut machines = vec![env.new_machine(&bmc_mac_address.to_string(), "Vendor1")];
    machines.discover_dhcp(env.api()).await?;

    assert_eq!(
        db::machine_interface::count_by_segment_id(&env.pool, &underlay_segment)
            .await
            .unwrap(),
        1
    );

    let alternate_bmc_mac: MacAddress = "6a:6b:6c:6d:6e:70".parse()?;
    let mut mock_host: EndpointExplorationReport = machines[0].as_mock_host(vec![]).into();
    mock_host.managers[0]
        .ethernet_interfaces
        .push(model::site_explorer::EthernetInterface {
            mac_address: Some(alternate_bmc_mac),
            ..Default::default()
        });

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 2,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoint_results(vec![(machines[0].ip.parse().unwrap(), Ok(mock_host))]);

    // check the ingestion state of the machine
    let response = env
        .api()
        .determine_machine_ingestion_state(tonic::Request::new(rpc::forge::BmcEndpointRequest {
            mac_address: Some("6a:6b:6c:6d:6e:6f".to_string()),
            ip_address: "".to_string(),
        }))
        .await?;
    assert_eq!(
        rpc::forge::MachineIngestionState::NotDiscovered,
        response.into_inner().machine_ingestion_state()
    );

    // run the exploration cycle
    explorer.run_single_iteration().await.unwrap();

    let explored = db::explored_endpoints::find_all(&env.pool).await.unwrap();
    assert_eq!(explored.len(), 1);
    assert!(explored[0].pause_ingestion_and_poweron);

    // make sure the machine has not been ingested
    let response = env
        .api()
        .determine_machine_ingestion_state(tonic::Request::new(rpc::forge::BmcEndpointRequest {
            mac_address: Some("6a:6b:6c:6d:6e:6f".to_string()),
            ip_address: "".to_string(),
        }))
        .await?;
    assert_eq!(
        rpc::forge::MachineIngestionState::WaitingForIngestion,
        response.into_inner().machine_ingestion_state()
    );

    // now that the explored endpoint has been added to the DB, mark it as preingestion complete
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_complete(explored[0].address, &mut txn)
        .await
        .unwrap();
    txn.commit().await?;

    // and run another exploration cycle
    let identified = explorer.run_single_iteration().await.unwrap();

    // make sure the machie still has not been ingested
    let response = env
        .api()
        .determine_machine_ingestion_state(tonic::Request::new(rpc::forge::BmcEndpointRequest {
            mac_address: Some("6a:6b:6c:6d:6e:6f".to_string()),
            ip_address: "".to_string(),
        }))
        .await?;
    assert_eq!(
        rpc::forge::MachineIngestionState::WaitingForIngestion,
        response.into_inner().machine_ingestion_state()
    );

    let machine_snapshots =
        db::managed_host::load_all(&env.pool, LoadSnapshotOptions::default()).await?;
    assert_eq!(machine_snapshots.len(), 0);
    let explored_managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert_eq!(explored_managed_hosts.len(), 0);

    // Clearing the pause should change the status before the next exploration pass.
    let _ = env
        .api()
        .allow_ingestion_and_power_on(tonic::Request::new(rpc::forge::BmcEndpointRequest {
            mac_address: Some("6a:6b:6c:6d:6e:6f".to_string()),
            ip_address: "".to_string(),
        }))
        .await?;

    let response = env
        .api()
        .determine_machine_ingestion_state(tonic::Request::new(rpc::forge::BmcEndpointRequest {
            mac_address: Some("6a:6b:6c:6d:6e:6f".to_string()),
            ip_address: "".to_string(),
        }))
        .await?;
    assert_eq!(
        rpc::forge::MachineIngestionState::IngestionMachineNotCreated,
        response.into_inner().machine_ingestion_state()
    );

    // run the exploration cycle
    let identified = explorer.run_single_iteration().await.unwrap();

    for mac in [bmc_mac_address, alternate_bmc_mac] {
        let response = env
            .api()
            .determine_machine_ingestion_state(tonic::Request::new(
                rpc::forge::BmcEndpointRequest {
                    mac_address: Some(mac.to_string()),
                    ip_address: "".to_string(),
                },
            ))
            .await?;
        assert_eq!(
            rpc::forge::MachineIngestionState::IngestionMachineCreated,
            response.into_inner().machine_ingestion_state(),
            "BMC MAC {mac}",
        );
    }

    let explored_managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert_eq!(explored_managed_hosts.len(), 1);
    let machine_snapshots =
        db::managed_host::load_all(&env.pool, LoadSnapshotOptions::default()).await?;
    assert_eq!(machine_snapshots.len(), 1);

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_main(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    let admin_segment = network_controller.create_admin_segment(&domain).await;
    let underlay_segment_id = underlay_segment.id;
    let admin_segment_id = admin_segment.id;
    let api = test_harness.api();

    // Let's create 3 machines on the underlay, and 1 on the admin network
    // The 1 on the admin network is not supposed to be searched. This is verified
    // by providing no mocked exploration data for this machine, which would lead
    // to a panic if the machine is queried
    let mut machines = vec![
        // machines[0] is a DPU belonging to machines[1]
        FakeMachine::new(underlay_segment, "B8:3F:D2:90:97:A6", "Vendor1"),
        // machines[1] has 1 dpu (machines[0])
        FakeMachine::new(underlay_segment, "AA:AB:AC:AD:AA:02", "Vendor2"),
        // machines[2] has no DPUs
        FakeMachine::new(underlay_segment, "AA:AB:AC:AD:AA:03", "Vendor3"),
        // machines[3] is not on the underlay network and should not be searched.
        FakeMachine::new(admin_segment, "AA:AB:AC:AD:BB:01", "VendorInvalidSegment"),
    ];
    machines.discover_dhcp(test_harness.api()).await?;

    assert_eq!(
        db::machine_interface::count_by_segment_id(&pool, &underlay_segment_id)
            .await
            .unwrap(),
        3
    );
    assert_eq!(
        db::machine_interface::count_by_segment_id(&pool, &admin_segment_id)
            .await
            .unwrap(),
        1
    );

    // Register `expected_machines` so site-explorer accepts these hosts: the
    // host with a DPU pair resolves to `HostDpuPolicy::Manage`, and the zero-DPU
    // host resolves to `HostDpuPolicy::Ignore` to pass the strict ingestion gate.
    let mut txn = pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: machines[1].mac,
            data: ExpectedMachineData {
                serial_number: "host-with-dpu".to_string(),
                ..Default::default()
            },
        },
    )
    .await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: machines[2].mac,
            data: ExpectedMachineData {
                serial_number: "host-with-no-dpu".to_string(),
                dpu_policy: model::expected_machine::HostDpuPolicy::Ignore,
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mock_dpu = machines[0].as_mock_dpu();

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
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
    let explorer = test_harness.test_site_explorer(explorer_config);
    explorer.insert_endpoint_results(vec![
        (machines[0].ip.parse().unwrap(), Ok(mock_dpu.clone().into())),
        (
            machines[1].ip.parse().unwrap(),
            Err(EndpointExplorationError::Unauthorized {
                details: "Not authorized".to_string(),
                response_body: None,
                response_code: None,
            }),
        ),
        (
            machines[2].ip.parse().unwrap(),
            Ok(EndpointExplorationReport {
                component_integrities: None,
                component_integrity_unavailable: false,
                hardware_class: None,
                endpoint_type: EndpointType::Bmc,
                last_exploration_error: None,
                last_exploration_latency: None,
                vendor: Some(bmc_vendor::BMCVendor::Lenovo),
                machine_id: None,
                managers: Vec::new(),
                systems: vec![ComputerSystem {
                    serial_number: Some("0123456789".to_string()),
                    ..Default::default()
                }],
                chassis: Vec::new(),
                service: Vec::new(),
                versions: HashMap::default(),
                model: None,
                machine_setup_status: None,
                secure_boot_status: None,
                lockdown_status: None,
                power_shelf_id: None,
                switch_id: None,
                ..Default::default()
            }),
        ),
    ]);
    let test_meter = &test_harness.test_meter;

    explorer.run_single_iteration().await.unwrap();
    {
        let calls = explorer
            .endpoint_explorer()
            .explore_endpoint_calls
            .lock()
            .unwrap();
        assert_eq!(calls.len(), 2);
    }
    // Since we configured a limit of 2 entries, we should have those 2 results now
    let explored = db::explored_endpoints::find_all(&pool).await.unwrap();
    assert_eq!(explored.len(), 2);

    for report in &explored {
        assert_eq!(report.report_version.version_nr(), 1);
        let guard = explorer.endpoint_explorer().reports.lock().unwrap();
        let res = guard.get(&report.address).unwrap().as_ref();
        if res.is_err() {
            assert_eq!(
                res.unwrap_err(),
                report.report.last_exploration_error.as_ref().unwrap()
            );
        } else {
            assert_eq!(res.unwrap().endpoint_type, report.report.endpoint_type);
            assert_eq!(res.unwrap().vendor, report.report.vendor);
            assert_eq!(res.unwrap().managers, report.report.managers);
            assert_eq!(res.unwrap().systems, report.report.systems);
            assert_eq!(res.unwrap().chassis, report.report.chassis);
            assert_eq!(res.unwrap().service, report.report.service);
        }
    }

    // Retrieve the report via gRPC
    let report = fetch_exploration_report(api).await;
    assert!(report.managed_hosts.is_empty());

    // We should also have metric entries
    assert_eq!(
        test_meter
            .formatted_metric("carbide_endpoint_explorations_count")
            .unwrap(),
        "2"
    );
    assert!(
        test_meter
            .formatted_metric("carbide_endpoint_exploration_success_count")
            .is_some()
    );
    // Each explored endpoint contributes a duration observation.
    assert_eq!(
        test_meter
            .formatted_metric("carbide_endpoint_exploration_duration_milliseconds_count")
            .as_deref(),
        Some("2")
    );
    assert_eq!(
        test_meter
            .formatted_metric("carbide_site_exploration_identified_managed_hosts_count")
            .unwrap(),
        "0"
    );
    assert_eq!(
        test_meter
            .formatted_metric("carbide_site_explorer_created_machines_count")
            .unwrap(),
        "0"
    );

    explorer.run_single_iteration().await.unwrap();
    {
        let calls = explorer
            .endpoint_explorer()
            .explore_endpoint_calls
            .lock()
            .unwrap();
        assert!(calls.len() > 2);
    }
    // Since we configured a limit of 2 entries, we should have those 2 results now
    let explored = db::explored_endpoints::find_all(&pool).await.unwrap();
    assert_eq!(explored.len(), 3);
    let mut versions = Vec::new();
    for report in &explored {
        versions.push(report.report_version.version_nr());
        let guard = explorer.endpoint_explorer().reports.lock().unwrap();
        let res = guard.get(&report.address).unwrap().as_ref();
        if res.is_err() {
            assert_eq!(
                res.unwrap_err(),
                report.report.last_exploration_error.as_ref().unwrap()
            );
        } else {
            assert_eq!(res.unwrap().endpoint_type, report.report.endpoint_type);
            assert_eq!(res.unwrap().vendor, report.report.vendor);
            assert_eq!(res.unwrap().managers, report.report.managers);
            assert_eq!(res.unwrap().systems, report.report.systems);
            assert_eq!(res.unwrap().chassis, report.report.chassis);
            assert_eq!(res.unwrap().service, report.report.service);
        }
    }
    versions.sort();
    assert_eq!(&versions, &[1, 1, 2]);

    // The on-demand report includes the explored zero-DPU host before ingestion.
    let report = fetch_exploration_report(api).await;
    assert_eq!(report.managed_hosts.len(), 1);
    assert_eq!(report.managed_hosts[0].host_bmc_ip, machines[2].ip);
    assert!(report.managed_hosts[0].dpus.is_empty());

    let dpu_state = api
        .determine_machine_ingestion_state(tonic::Request::new(rpc::forge::BmcEndpointRequest {
            mac_address: Some(machines[0].mac.to_string()),
            ip_address: String::new(),
        }))
        .await?
        .into_inner()
        .machine_ingestion_state();
    assert_eq!(dpu_state, rpc::forge::MachineIngestionState::NotDiscovered);

    assert_eq!(
        test_meter
            .formatted_metric("carbide_endpoint_explorations_count")
            .unwrap(),
        "2"
    );
    assert!(
        test_meter
            .formatted_metric("carbide_endpoint_exploration_success_count")
            .is_some()
    );
    assert_eq!(
        test_meter
            .formatted_metric("carbide_endpoint_exploration_duration_milliseconds_count")
            .as_deref(),
        Some("4")
    );
    assert_eq!(
        test_meter
            .formatted_metric("carbide_site_exploration_identified_managed_hosts_count")
            .unwrap(),
        "0"
    );
    assert_eq!(
        test_meter
            .formatted_metric("carbide_site_explorer_created_machines_count")
            .unwrap(),
        "0"
    );

    // Now make 1 previously existing endpoint unreachable and 1 previously unreachable
    // endpoint reachable and show the managed host.
    // Both changes should show up after 2 updates
    explorer.insert_endpoint_results(vec![
        (
            machines[0].ip.parse().unwrap(),
            Err(EndpointExplorationError::Unreachable {
                details: Some("test_unreachable_detail".to_string()),
            }),
        ),
        (
            machines[1].ip.parse().unwrap(),
            Ok(machines[1].as_mock_host(vec![mock_dpu.clone()]).into()),
        ),
    ]);

    // We don't want to test the preingestion stuff here, so fake that it all completed successfully.
    let mut txn = pool.txn_begin().await?;
    for addr in ["192.0.1.3", "192.0.1.4", "192.0.1.5"] {
        db::explored_endpoints::set_preingestion_complete(
            std::net::IpAddr::from_str(addr).unwrap(),
            &mut txn,
        )
        .await
        .unwrap();
    }
    txn.commit().await?;

    explorer.run_single_iteration().await.unwrap();
    explorer.run_single_iteration().await.unwrap();
    let explored = db::explored_endpoints::find_all(&pool).await.unwrap();
    assert_eq!(explored.len(), 3);
    let mut versions = Vec::new();
    for report in &explored {
        versions.push(report.report_version.version_nr());
        assert_eq!(report.report.endpoint_type, EndpointType::Bmc);
        match report.address.to_string() {
            a if a == machines[0].ip => {
                // The original successful report is retained, while only the latest
                // exploration failure details are updated.
                assert_eq!(report.report.vendor, Some(bmc_vendor::BMCVendor::Nvidia));
                assert_eq!(
                    report.report.last_exploration_error.clone().unwrap(),
                    EndpointExplorationError::Unreachable {
                        details: Some("test_unreachable_detail".to_string())
                    }
                );
                assert!(report.report.last_exploration_latency.is_some());
            }
            a if a == machines[1].ip => {
                assert_eq!(report.report.vendor, Some(bmc_vendor::BMCVendor::Dell));
                assert!(report.report.last_exploration_error.is_none());
            }
            a if a == machines[2].ip => {
                assert_eq!(report.report.vendor, Some(bmc_vendor::BMCVendor::Lenovo));
                assert!(report.report.last_exploration_error.is_none());
            }
            _ => panic!("No other endpoints should be discovered"),
        }
    }
    // Four iterations perform eight scans. The oldest-first scheduler does not
    // guarantee an even distribution, but every endpoint should be refreshed.
    assert_eq!(versions.iter().sum::<u64>(), 8);
    assert!(versions.iter().all(|version| *version >= 2));

    let report = fetch_exploration_report(api).await;
    assert_eq!(report.endpoints.len(), 3);
    let mut addresses: Vec<String> = report
        .endpoints
        .iter()
        .map(|ep| ep.address.clone())
        .collect();
    addresses.sort();
    let mut expected_addresses: Vec<String> = machines
        .iter()
        .filter(|m| m.segment.id == underlay_segment_id)
        .map(|m| m.ip.to_string())
        .collect();
    expected_addresses.sort();
    assert_eq!(addresses, expected_addresses);

    // We should now have two managed hosts: One with a single DPU, and one with no DPUs.
    assert_eq!(report.managed_hosts.len(), 2);
    let managed_host_1 = report
        .managed_hosts
        .iter()
        .find(|h| h.dpus.len() == 1)
        .expect("Should have found one managed host with a single DPU")
        .clone();
    let managed_host_2 = report
        .managed_hosts
        .iter()
        .find(|h| h.dpus.is_empty())
        .expect("Should have found one managed host with zero DPUs")
        .clone();

    assert_eq!(managed_host_1.host_bmc_ip, machines[1].ip);
    assert_eq!(
        managed_host_1.dpus,
        vec![RpcExploredDpu {
            bmc_ip: machines[0].ip.clone(),
            host_pf_mac_address: Some(mock_dpu.host_mac_address.to_string()),
        }]
    );

    assert_eq!(managed_host_2.host_bmc_ip, machines[2].ip);
    assert!(managed_host_2.dpus.is_empty());

    assert_eq!(
        test_meter
            .formatted_metric("carbide_site_exploration_identified_managed_hosts_count")
            .unwrap(),
        "2"
    );

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_audit_exploration_results(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool.clone()).await;
    let underlay_segment = env.underlay_segment.id;

    let mut txn = pool.txn_begin().await?;
    for (bmc_mac_address, serial_number, fallback_dpu_serial_numbers) in [
        ("0a:0b:0c:0d:0e:0f", "VVG121GG", vec![]),
        ("1a:1b:1c:1d:1e:1f", "VVG121GH", vec![]),
        ("2a:2b:2c:2d:2e:2f", "VVG121GI", vec![]),
        ("3a:3b:3c:3d:3e:3f", "VVG121GJ", vec!["dpu_serial1"]),
        (
            "4a:4b:4c:4d:4e:4f",
            "VVG121GK",
            vec!["dpu_serial2", "dpu_serial3"],
        ),
        ("5a:5b:5c:5d:5e:5f", "VVG121GL", vec![]),
    ] {
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: bmc_mac_address.parse().unwrap(),
                data: ExpectedMachineData {
                    bmc_username: "ADMIN".into(),
                    bmc_password: "Pwd2023x0x0x0x0x7".into(),
                    serial_number: serial_number.into(),
                    fallback_dpu_serial_numbers: fallback_dpu_serial_numbers
                        .into_iter()
                        .map(ToString::to_string)
                        .collect(),
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
    }
    txn.commit().await?;

    let mut machines = vec![
        // This will be our expected DPU, and it will have the
        // expected serial number, but we assume no DPUs are expected,
        // should it still shouldn't be counted as `expected`        .
        env.new_machine("5a:5b:5c:5d:5e:5f", "Vendor1"),
        // This will be expected but unauthorized, and the serial is mismatched
        env.new_machine("0a:0b:0c:0d:0e:0f", "Vendor3"),
        // This host will be expected but missing credentials, and the serial is mismatched
        env.new_machine("1a:1b:1c:1d:1e:1f", "Vendor3"),
        // This host will be expected, but the serial number will be mismatched.
        env.new_machine("2a:2b:2c:2d:2e:2f", "Vendor3"),
        // This will be expected, with a good serial number.
        // It will also have associated DPUs and should get a managed host.
        env.new_machine("3a:3b:3c:3d:3e:3f", "Vendor3"),
        // This host is not expected.
        env.new_machine("ab:cd:ef:ab:cd:ef", "Vendor3"),
        // This DPU is really not expected. (i.e. no DB entry)
        env.new_machine("ef:cd:ab:ef:cd:ab", "Vendor3"),
    ];

    machines.discover_dhcp(env.api()).await?;

    assert_eq!(
        db::machine_interface::count_by_segment_id(&env.pool, &underlay_segment)
            .await
            .unwrap(),
        7
    );

    // Only the site-selected enclosure assembly carries the expected serial for machines[4].
    let machine_4_host = ManagedHostConfig::default()
        .with_serial("BOARD-4".to_string())
        .with_dpus(vec![DpuConfig::with_serial("dpu_serial1".to_string())]);
    let mut host_report: EndpointExplorationReport = machine_4_host.clone().into();
    host_report.chassis.push(Chassis {
        id: "Enclosure".into(),
        serial_number: Some("BOARD-4".into()),
        assemblies: vec![ChassisAssembly {
            member_id: "0".into(),
            name: Some("Tray FRU".into()),
            model: None,
            serial_number: Some("VVG121GJ".into()),
        }],
        ..Default::default()
    });

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        admin_fnn_enabled: false,
        explorations_per_run: 7,
        exploration_timeouts_before_prevent_allocations: 1,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        machines_created_per_run: 1,
        machine_creation_concurrency: SiteExplorerConfig::default_machine_creation_concurrency(),
        switch_and_power_shelf_pass_interval:
            SiteExplorerConfig::default_switch_and_power_shelf_pass_interval(),
        machine_creation_timeout: SiteExplorerConfig::default_machine_creation_timeout(),
        override_target_ip: None,
        override_target_port: None,
        allow_changing_bmc_proxy: None,
        bmc_proxy: Arc::default(),
        reset_rate_limit: chrono::Duration::hours(1),
        admin_segment_type_non_dpu: Arc::new(false.into()),
        create_power_shelves: Arc::new(true.into()),
        power_shelves_created_per_run: 1,
        create_switches: Arc::new(true.into()),
        switches_created_per_run: 1,
        rotate_switch_nvos_credentials: Arc::new(false.into()),
        host_bluefield_rules: Default::default(),
        host_serial_rules: serde_json::from_value(serde_json::json!([{
            "id": "site-tray",
            "source": {"kind": "chassis_assembly", "chassis_id": {"prefix": "encl"}, "name": {"exact": "Tray FRU"}}
        }]))?,
        dpu_policy: None,
        deprecated_force_dpu_nic_mode: None,
        deprecated_explore_mode: None,
        explore_drive_firmware: false,
    };
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoints(vec![
        (
            machines[0].ip.parse().unwrap(),
            DpuConfig::with_serial("VVG121GL".to_string()).into(),
        ),
        (
            machines[1].ip.parse().unwrap(),
            EndpointExplorationReport {
                component_integrities: None,
                component_integrity_unavailable: false,
                hardware_class: None,
                endpoint_type: EndpointType::Bmc,
                // Pretend there was previously a successful exploration
                // but now something has gone wrong.
                last_exploration_error: Some(EndpointExplorationError::Unauthorized {
                    details: "Not authorized".to_string(),
                    response_body: None,
                    response_code: None,
                }),
                last_exploration_latency: None,
                vendor: Some(bmc_vendor::BMCVendor::Lenovo),
                machine_id: None,
                model: None,
                managers: Vec::new(),
                systems: Vec::new(),
                chassis: Vec::new(),
                service: Vec::new(),
                versions: HashMap::default(),
                machine_setup_status: None,
                secure_boot_status: None,
                lockdown_status: None,
                power_shelf_id: None,
                switch_id: None,
                ..Default::default()
            },
        ),
        (
            machines[2].ip.parse().unwrap(),
            EndpointExplorationReport {
                component_integrities: None,
                component_integrity_unavailable: false,
                hardware_class: None,
                endpoint_type: EndpointType::Bmc,
                // Pretend there was previously a successful exploration
                // but now something has gone wrong.
                last_exploration_error: Some(EndpointExplorationError::MissingCredentials {
                    key: "some_cred".to_string(),
                    cause: "it's not there!".to_string(),
                }),
                last_exploration_latency: None,
                vendor: Some(bmc_vendor::BMCVendor::Lenovo),
                machine_id: None,
                model: None,
                managers: Vec::new(),
                systems: Vec::new(),
                chassis: Vec::new(),
                service: Vec::new(),
                versions: HashMap::default(),
                machine_setup_status: None,
                secure_boot_status: None,
                lockdown_status: None,
                power_shelf_id: None,
                switch_id: None,
                ..Default::default()
            },
        ),
        (
            machines[3].ip.parse().unwrap(),
            EndpointExplorationReport {
                component_integrities: None,
                component_integrity_unavailable: false,
                hardware_class: None,
                endpoint_type: EndpointType::Bmc,
                last_exploration_error: None,
                last_exploration_latency: None,
                vendor: Some(bmc_vendor::BMCVendor::Lenovo),
                machine_id: None,
                model: None,
                managers: Vec::new(),
                systems: Vec::new(),
                chassis: Vec::new(),
                service: Vec::new(),
                versions: HashMap::default(),
                machine_setup_status: None,
                secure_boot_status: None,
                lockdown_status: None,
                power_shelf_id: None,
                switch_id: None,
                ..Default::default()
            },
        ),
        (machines[4].ip.parse().unwrap(), host_report),
        (
            machines[5].ip.parse().unwrap(),
            EndpointExplorationReport {
                component_integrities: None,
                component_integrity_unavailable: false,
                hardware_class: None,
                endpoint_type: EndpointType::Bmc,
                last_exploration_error: None,
                last_exploration_latency: None,
                vendor: Some(bmc_vendor::BMCVendor::Lenovo),
                machine_id: None,
                model: None,
                managers: Vec::new(),
                systems: Vec::new(),
                chassis: Vec::new(),
                service: Vec::new(),
                versions: HashMap::default(),
                machine_setup_status: None,
                secure_boot_status: None,
                lockdown_status: None,
                power_shelf_id: None,
                switch_id: None,
                ..Default::default()
            },
        ),
        (
            // This is the DPU from machines[4]
            machines[6].ip.parse().unwrap(),
            machine_4_host.dpus[0].clone().into(),
        ),
    ]);
    let test_meter = &env.test_harness.test_meter;

    explorer.run_single_iteration().await.unwrap();
    // carbide_endpoint_exploration_preingestions_incomplete_overall_count
    let m: HashMap<String, String> = test_meter
        .parsed_metrics("carbide_endpoint_exploration_preingestions_incomplete_overall_count")
        .into_iter()
        .collect();

    assert!(!m.is_empty());
    assert_eq!(
        m.get("{expectation=\"na\",machine_type=\"dpu\"}").unwrap(),
        "2"
    );
    assert_eq!(
        m.get("{expectation=\"expected\",machine_type=\"host\"}")
            .unwrap(),
        "4" // 2 normal + 2 previously explored but in an error state
    );
    assert_eq!(
        m.get("{expectation=\"unexpected\",machine_type=\"host\"}")
            .unwrap(),
        "1"
    );

    let mut txn = pool.txn_begin().await?;
    for final_octet in 2..10 {
        db::explored_endpoints::set_preingestion_complete(
            std::net::IpAddr::from(std::net::Ipv4Addr::new(192, 0, 1, final_octet)),
            &mut txn,
        )
        .await
        .unwrap();
    }
    txn.commit().await?;
    explorer.run_single_iteration().await.unwrap();

    let explored = db::explored_endpoints::find_all(&env.pool).await.unwrap();
    assert_eq!(explored.len(), 7);

    for report in &explored {
        assert_eq!(report.report_version.version_nr(), 2);
        let guard = explorer.endpoint_explorer().reports.lock().unwrap();
        let res = guard.get(&report.address).unwrap().as_ref();
        if res.is_err() {
            assert_eq!(
                res.unwrap_err(),
                report.report.last_exploration_error.as_ref().unwrap()
            );
        } else {
            assert_eq!(res.unwrap().endpoint_type, report.report.endpoint_type);
            assert_eq!(res.unwrap().vendor, report.report.vendor);
            assert_eq!(res.unwrap().managers, report.report.managers);
            assert_eq!(res.unwrap().systems, report.report.systems);
            assert_eq!(res.unwrap().chassis, report.report.chassis);
            assert_eq!(res.unwrap().service, report.report.service);
        }
    }

    // Retrieve the report via gRPC
    let report = fetch_exploration_report(env.api()).await;

    // We should have at least one managed host built by this point.
    assert!(!report.managed_hosts.is_empty());

    // Check for the expected metrics

    // carbide_endpoint_exploration_failures_overall_count
    let m: HashMap<String, String> = test_meter
        .parsed_metrics("carbide_endpoint_exploration_failures_overall_count")
        .into_iter()
        .collect();

    assert!(!m.is_empty());
    assert!(m.get("{failure=\"unauthorized\"}").unwrap() == "1");
    assert!(m.get("{failure=\"missing_credentials\"}").unwrap() == "1");

    // carbide_endpoint_exploration_preingestions_incomplete_overall_count
    let m: HashMap<String, String> = test_meter
        .parsed_metrics("carbide_endpoint_exploration_preingestions_incomplete_overall_count")
        .into_iter()
        .collect();
    // Everything should be done with preingestion now.
    assert!(m.is_empty());

    // carbide_endpoint_exploration_expected_serial_number_mismatches_overall_count
    let m: HashMap<String, String> = test_meter
        .parsed_metrics(
            "carbide_endpoint_exploration_expected_serial_number_mismatches_overall_count",
        )
        .into_iter()
        .collect();

    assert!(!m.is_empty());
    assert_eq!(m.get("{machine_type=\"host\"}").unwrap(), "3");

    // carbide_endpoint_exploration_machines_explored_overall_count
    let m: HashMap<String, String> = test_meter
        .parsed_metrics("carbide_endpoint_exploration_machines_explored_overall_count")
        .into_iter()
        .collect();

    assert!(!m.is_empty());
    assert_eq!(
        m.get("{expectation=\"na\",machine_type=\"dpu\"}").unwrap(),
        "2"
    );
    assert_eq!(
        m.get("{expectation=\"expected\",machine_type=\"host\"}")
            .unwrap(),
        "4"
    );
    assert_eq!(
        m.get("{expectation=\"unexpected\",machine_type=\"host\"}")
            .unwrap(),
        "1"
    );

    // carbide_endpoint_exploration_expected_machines_missing_overall_count
    assert_eq!(
        test_meter
            .formatted_metric(
                "carbide_endpoint_exploration_expected_machines_missing_overall_count"
            )
            .unwrap(),
        "1"
    );

    // carbide_endpoint_exploration_identified_managed_hosts_overall_count
    let m: HashMap<String, String> = test_meter
        .parsed_metrics("carbide_endpoint_exploration_identified_managed_hosts_overall_count")
        .into_iter()
        .collect();

    assert!(!m.is_empty());
    assert_eq!(m.get("{expectation=\"expected\"}").unwrap(), "1");

    Ok(())
}

#[sqlx_test]
async fn test_site_explorer_reexplore(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool.clone()).await;
    let underlay_segment = env.underlay_segment.id;

    let mut machines = vec![
        env.new_machine("B8:3F:D2:90:97:A6", "Vendor1"),
        env.new_machine("AA:AB:AC:AD:AA:02", "Vendor2"),
    ];

    machines.discover_dhcp(env.api()).await?;

    assert_eq!(
        db::machine_interface::count_by_segment_id(&env.pool, &underlay_segment)
            .await
            .unwrap(),
        2
    );

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 1,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(false.into()),
        create_power_shelves: Arc::new(true.into()),
        power_shelves_created_per_run: 1,
        create_switches: Arc::new(true.into()),
        switches_created_per_run: 1,
        ..Default::default()
    };

    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoint_results(vec![
        (
            machines[0].ip.parse().unwrap(),
            Ok(DpuConfig::default().into()),
        ),
        (
            machines[1].ip.parse().unwrap(),
            Err(EndpointExplorationError::Unauthorized {
                details: "Not authorized".to_string(),
                response_body: None,
                response_code: None,
            }),
        ),
    ]);

    explorer.run_single_iteration().await.unwrap();
    // Since we configured a limit of 1 entries, we should have 1 results now
    let explored = db::explored_endpoints::find_all(&env.pool).await.unwrap();
    assert_eq!(explored.len(), 1);
    let explored_ip = explored[0].address;

    for report in &explored {
        assert_eq!(report.report_version.version_nr(), 1);
        assert!(!report.exploration_requested);
    }

    // Re-exploring the first endpoint should prioritize it while preserving
    // routine capacity for another endpoint.
    env.api()
        .re_explore_endpoint(tonic::Request::new(rpc::forge::ReExploreEndpointRequest {
            ip_address: explored_ip.to_string(),
            if_version_match: None,
        }))
        .await
        .unwrap();

    // Calling the API should set the `exploration_requested` flag on the endpoint
    let explored = db::explored_endpoints::find_all(&env.pool).await.unwrap();
    for report in &explored {
        assert!(report.exploration_requested);
    }

    // The 2nd iteration updates the priority endpoint and still uses the
    // routine budget to discover another endpoint.
    explorer.run_single_iteration().await.unwrap();
    let explored = db::explored_endpoints::find_all(&env.pool).await.unwrap();
    assert_eq!(explored.len(), 2);

    let reexplored = explored
        .iter()
        .find(|report| report.address == explored_ip)
        .unwrap();
    assert_eq!(reexplored.report_version.version_nr(), 2);
    assert!(!reexplored.exploration_requested);
    let current_version = reexplored.report_version;

    // Using if_version_match with an incorrect version does nothing
    let unexpected_version = current_version.increment();
    let e = env
        .api()
        .re_explore_endpoint(tonic::Request::new(rpc::forge::ReExploreEndpointRequest {
            ip_address: explored_ip.to_string(),
            if_version_match: Some(unexpected_version.version_string()),
        }))
        .await
        .expect_err("Should fail due to invalid version");
    assert_eq!(e.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        e.message(),
        format!(
            "an object of type explored_endpoint was intended to be modified did not have the expected version {}",
            unexpected_version.version_string()
        )
    );

    let explored = db::explored_endpoints::find_all(&env.pool).await.unwrap();
    for report in &explored {
        assert!(!report.exploration_requested);
    }

    // Using if_version_match with correct version string does flag the endpoint again
    env.api()
        .re_explore_endpoint(tonic::Request::new(rpc::forge::ReExploreEndpointRequest {
            ip_address: explored_ip.to_string(),
            if_version_match: Some(current_version.version_string()),
        }))
        .await
        .unwrap()
        .into_inner();

    let explored = db::explored_endpoints::find_all(&env.pool).await.unwrap();
    let reexplored = explored
        .iter()
        .find(|report| report.address == explored_ip)
        .unwrap();
    assert!(reexplored.exploration_requested);

    // 3rd iteration still yields the same two known endpoints.
    explorer.run_single_iteration().await.unwrap();
    let explored = db::explored_endpoints::find_all(&env.pool).await.unwrap();
    assert_eq!(explored.len(), 2);

    Ok(())
}

// This regression intentionally keeps the exploration transaction open while
// awaiting the competing clear, so it can verify both row-lock orderings.
#[sqlx_test]
async fn test_site_explorer_clear_last_known_error(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let ip_address = "192.168.1.1";
    let bmc_ip: IpAddr = IpAddr::from_str(ip_address)?;
    let last_error = Some(EndpointExplorationError::Unauthorized {
        details: "Not authorized".to_string(),
        response_body: None,
        response_code: Some(401),
    });

    let mut dpu_report1: EndpointExplorationReport = DpuConfig {
        last_exploration_error: last_error.clone(),
        ..DpuConfig::default()
    }
    .into();
    dpu_report1.generate_machine_id(false)?;

    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert(bmc_ip, &dpu_report1, false, &mut txn).await?;
    txn.commit().await?;

    let nodes = db::explored_endpoints::find_all_by_ip(bmc_ip, &env.pool).await?;
    assert_eq!(nodes.len(), 1);
    let node = nodes.first().unwrap();
    assert_eq!(node.report.last_exploration_error, last_error);
    let old_version = node.report_version;

    env.api()
        .clear_site_exploration_error(Request::new(rpc::forge::ClearSiteExplorationErrorRequest {
            ip_address: ip_address.to_string(),
        }))
        .await
        .unwrap()
        .into_inner();

    let nodes = db::explored_endpoints::find_all_by_ip(bmc_ip, &env.pool).await?;
    assert_eq!(nodes.len(), 1);
    let node = nodes.first().unwrap();
    assert_eq!(node.report.last_exploration_error, None);
    assert_eq!(
        node.report_version.version_nr(),
        old_version.version_nr() + 1
    );

    let mut txn = env.pool.txn_begin().await?;
    let stale_write = db::explored_endpoints::try_update_last_exploration_error(
        bmc_ip,
        old_version,
        &EndpointExplorationError::AvoidLockout,
        Duration::from_secs(1),
        &mut txn,
    )
    .await?;
    txn.commit().await?;
    assert_eq!(
        stale_write,
        ConditionalWrite::NotApplied(EndpointReportNotCurrent),
        "a stale exploration result must not overwrite a cleared error"
    );

    let nodes = db::explored_endpoints::find_all_by_ip(bmc_ip, &env.pool).await?;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes.first().unwrap().report.last_exploration_error, None);

    // Exercise the inverse race: an exploration write acquires the row lock
    // first. The clear must wait for that write to commit, then clear the error
    // from the freshly persisted report.
    let version_before_race = nodes.first().unwrap().report_version;
    let mut exploration_txn = env.pool.txn_begin().await?;
    let exploration_write = db::explored_endpoints::try_update_last_exploration_error(
        bmc_ip,
        version_before_race,
        &EndpointExplorationError::AvoidLockout,
        Duration::from_secs(2),
        &mut exploration_txn,
    )
    .await?;
    assert_eq!(exploration_write, ConditionalWrite::Applied(()));

    let mut clear_txn = env.pool.txn_begin().await?;
    {
        let clear = db::explored_endpoints::clear_last_known_error(bmc_ip, &mut clear_txn);
        tokio::pin!(clear);
        tokio::select! {
            result = &mut clear => {
                panic!("clear unexpectedly completed while the exploration write held the row lock: {result:?}");
            }
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }

        exploration_txn.commit().await?;
        clear.await?;
    }
    clear_txn.commit().await?;

    let nodes = db::explored_endpoints::find_all_by_ip(bmc_ip, &env.pool).await?;
    assert_eq!(nodes.len(), 1);
    assert_eq!(
        nodes.first().unwrap().report.last_exploration_error,
        None,
        "the clear must retry after the exploration write wins the race"
    );

    Ok(())
}

/// Clearing the site exploration error should also lift a terminal preingestion
/// `Failed` state back to `Initial`, so an operator can retry preingestion
/// without force-deleting and rediscovering the endpoint.
#[sqlx_test]
async fn test_clear_error_resets_failed_preingestion(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut txn = env.pool.txn_begin().await?;
    let ip_address = "192.168.1.2";
    let bmc_ip: IpAddr = IpAddr::from_str(ip_address)?;

    let mut report: EndpointExplorationReport = DpuConfig::default().into();
    report.generate_machine_id(false)?;
    db::explored_endpoints::insert(bmc_ip, &report, false, &mut txn).await?;

    // Put the endpoint in the terminal Failed preingestion state, as a failed
    // BMC time sync would.
    db::explored_endpoints::set_preingestion_failed(
        bmc_ip,
        "BMC time synchronization failed after 3 reset attempts. Time difference exceeds 5 minutes threshold.".to_string(),
        &mut txn,
    )
    .await?;
    txn.commit().await?;

    env.api()
        .clear_site_exploration_error(Request::new(rpc::forge::ClearSiteExplorationErrorRequest {
            ip_address: ip_address.to_string(),
        }))
        .await
        .unwrap()
        .into_inner();

    let nodes = db::explored_endpoints::find_all_by_ip(bmc_ip, &env.pool).await?;
    assert_eq!(nodes.len(), 1);
    assert_eq!(
        nodes.first().unwrap().preingestion_state,
        PreingestionState::Initial,
        "clearing the error should reset a Failed preingestion to Initial"
    );

    Ok(())
}

#[sqlx_test]
async fn test_fallback_dpu_serial(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .with_resource_pools(ResourcePoolBuilder::default().build())
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    // Need to create admin segment because this test creates managed
    // host and check that it is created.
    network_controller.create_admin_segment(&domain).await;
    let api = test_harness.api();

    const HOST1_DPU_BMC_MAC: &str = "B8:3F:D2:90:97:A6";
    const HOST1_BMC_MAC: &str = "AA:AB:AC:AD:AA:02";
    const HOST1_DPU_SERIAL_NUMBER: &str = "host1_dpu_serial_number";

    let mut host1_dpu_bmc = FakeMachine::new(underlay_segment, HOST1_DPU_BMC_MAC, "NVIDIA/BF/BMC");

    let mut host1_bmc = FakeMachine::new(underlay_segment, HOST1_BMC_MAC, "Vendor2");

    // Create dhcp entries and machine_interface entries for the machines
    for machine in [&mut host1_dpu_bmc, &mut host1_bmc] {
        machine.discover_dhcp(api).await?;
    }
    // The host reports a serial that differs from its DPU BMC's serial.
    // The configured fallback must allow ingestion without changing inventory.
    let host1_dpu_report = DpuConfig {
        serial: HOST1_DPU_SERIAL_NUMBER.to_string(),
        bmc_mac_address: HOST1_DPU_BMC_MAC.parse()?,
        ..DpuConfig::default()
    };
    let host1_report: EndpointExplorationReport = ManagedHostConfig {
        bmc_mac_address: HOST1_BMC_MAC.parse()?,
        ..ManagedHostConfig::default()
    }
    .into();
    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        create_power_shelves: Arc::new(true.into()),
        power_shelves_created_per_run: 1,
        create_switches: Arc::new(true.into()),
        switches_created_per_run: 1,
        ..Default::default()
    };
    let explorer = test_harness.test_site_explorer(explorer_config);
    explorer.insert_endpoint_results(vec![
        (
            host1_dpu_bmc.ip.parse().unwrap(),
            Ok(host1_dpu_report.into()),
        ),
        (host1_bmc.ip.parse().unwrap(), Ok(host1_report)),
    ]);

    // Create expected_machine entry for host1 w.o fallback_dpu_serial_number
    let mut txn = pool.txn_begin().await?;

    // Create the SKU record first
    let test_sku = model::sku::Sku {
        schema_version: CURRENT_SKU_VERSION,
        id: "Sku1".to_string(),
        description: "Test SKU for site explorer test".to_string(),
        created: chrono::Utc::now(),
        updated: None,
        components: model::sku::SkuComponents {
            chassis: model::sku::SkuComponentChassis {
                vendor: "Vendor1".to_string(),
                model: "Chassis1".to_string(),
                architecture: "x86_64".to_string(),
            },
            cpus: vec![],
            gpus: vec![],
            memory: vec![],
            infiniband_devices: vec![],
            storage: vec![],
            tpm: None,
        },
        device_type: None, // This will result in "unknown" device type
    };
    db::sku::create(&mut txn, &test_sku).await?;

    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: HOST1_BMC_MAC.parse().unwrap(),
            data: ExpectedMachineData {
                bmc_username: "user1".to_string(),
                bmc_password: "pw".to_string(),
                serial_number: "host1".to_string(),
                fallback_dpu_serial_numbers: vec![],
                metadata: Metadata::new_with_default_name(),
                sku_id: Some("Sku1".to_string()),
                default_pause_ingestion_and_poweron: None,
                interfaces: vec![],
                rack_id: None,
                dpf_enabled: Some(true),
                bmc_ip_address: None,
                bmc_retain_credentials: None,
                dpu_policy: Default::default(),
                bmc_ip_allocation: Default::default(),
                host_lifecycle_profile: Default::default(),
                server_name: None,
                replace_dpu_loopbacks: false,
            },
        },
    )
    .await?;
    txn.commit().await?;

    // Run site explorer
    explorer.run_single_iteration().await.unwrap();
    let mut txn = pool.txn_begin().await?;
    let explored_endpoints = db::explored_endpoints::find_all(txn.as_mut())
        .await
        .unwrap();

    // Mark explored endpoints as pre-ingestion_complete
    for ee in &explored_endpoints {
        db::explored_endpoints::set_preingestion_complete(ee.address, &mut txn).await?;
    }
    txn.commit().await?;

    assert_eq!(explored_endpoints.len(), 2);

    let mut machines = db::machine::find(
        &pool,
        ObjectFilter::<MachineId>::All,
        MachineSearchConfig::default(),
    )
    .await
    .unwrap();

    assert_eq!(machines.len(), 0);

    // Now update expected_machine entry with fallback_dpu_serial
    let mut txn = pool.txn_begin().await?;
    let mut host1_expected_machine =
        db::expected_machine::find_by_bmc_mac_address(txn.as_mut(), HOST1_BMC_MAC.parse().unwrap())
            .await?
            .expect("Expected machine not found");
    host1_expected_machine.data = ExpectedMachineData {
        bmc_username: "user1".to_string(),
        bmc_password: "pw".to_string(),
        serial_number: "host1".to_string(),
        fallback_dpu_serial_numbers: vec![HOST1_DPU_SERIAL_NUMBER.to_string()],
        metadata: Metadata::new_with_default_name(),
        sku_id: None,
        default_pause_ingestion_and_poweron: None,
        interfaces: vec![],
        rack_id: None,
        dpf_enabled: Some(true),
        bmc_ip_address: None,
        bmc_retain_credentials: None,
        dpu_policy: Default::default(),
        bmc_ip_allocation: Default::default(),
        host_lifecycle_profile: Default::default(),
        server_name: None,
        replace_dpu_loopbacks: false,
    };
    db::expected_machine::update(&mut txn, &host1_expected_machine).await?;
    txn.commit().await?;

    let identified = explorer.run_single_iteration().await.unwrap();
    let explored_managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    machines = db::machine::find(
        &pool,
        ObjectFilter::<MachineId>::All,
        MachineSearchConfig::default(),
    )
    .await
    .unwrap();

    // We should see one explored_managed host && 2 machines
    assert_eq!(
        <Vec<ExploredManagedHost> as AsRef<Vec<ExploredManagedHost>>>::as_ref(
            &explored_managed_hosts
        )
        .len(),
        1
    );
    assert_eq!(
        <Vec<AnyMachine> as AsRef<Vec<AnyMachine>>>::as_ref(&machines).len(),
        2
    );

    // Make sure they are the machines we just created
    let mut bmc_ip_addresses = vec![explored_managed_hosts[0].host_bmc_ip.to_string()];
    for dpu in explored_managed_hosts[0].clone().dpus {
        bmc_ip_addresses.push(dpu.bmc_ip.to_string())
    }
    assert_eq!(bmc_ip_addresses.len(), 2);
    for bmc_ip in bmc_ip_addresses {
        assert!(
            <Vec<AnyMachine> as AsRef<Vec<AnyMachine>>>::as_ref(&machines)
                .iter()
                .any(|x| {
                    x.status
                        .bmc_info
                        .ip
                        .is_some_and(|ip| ip.to_string() == bmc_ip)
                })
        );
    }
    Ok(())
}

async fn fetch_exploration_report(api: &Api) -> rpc::site_explorer::SiteExplorationReport {
    api.get_site_exploration_report(tonic::Request::new(GetSiteExplorationRequest::default()))
        .await
        .unwrap()
        .into_inner()
}

#[sqlx_test]
async fn test_select_host_primary_interface(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut mock_dpus = (0..NUM_DPUS).map(|_| DpuConfig::default()).collect_vec();

    // Make the second DPU have the lower-numbered UEFI device path... we will assert later that
    // it's the primary DPU.
    mock_dpus[0].override_hosts_uefi_device_path = Some(
        UefiDevicePath::from_str("PciRoot(0x8)/Pci(0x2,0xa)/Pci(0x1,0x1)/MAC(A088C208545C,0x1)")
            .unwrap(),
    );
    mock_dpus[1].override_hosts_uefi_device_path = Some(
        UefiDevicePath::from_str("PciRoot(0x8)/Pci(0x2,0xa)/Pci(0x0,0x2)/MAC(A088C208545C,0x1)")
            .unwrap(),
    );

    let host_report: EndpointExplorationReport = ManagedHostConfig::default()
        .with_dpus(mock_dpus.clone())
        .into();

    const NUM_DPUS: usize = 2;

    let env = Env::new(pool).await;
    let mut explored_dpus = Vec::new();

    for (i, mock_dpu) in mock_dpus.iter().enumerate() {
        let oob_mac = mock_dpu.bmc_mac_address;
        let mut dpu_bmc = FakeMachine {
            mac: oob_mac,
            dhcp_vendor: "NVIDIA/BF/BMC".to_string(),
            segment: env.underlay_segment,
            ip: String::new(),
        };
        dpu_bmc.discover_dhcp(env.api()).await?;

        assert!(!dpu_bmc.ip.is_empty());
        let oob_interface = db::machine_interface::find_by_mac_address(&env.pool, oob_mac).await?;
        assert!(oob_interface[0].primary_interface);

        let mut dpu_report: EndpointExplorationReport = mock_dpu.clone().into();
        dpu_report.generate_machine_id(false)?;
        let dpu_report = Arc::new(dpu_report);
        explored_dpus.push(ExploredDpu {
            bmc_ip: IpAddr::from_str(format!("192.168.1.{i}").as_str())?,
            host_pf_mac_address: Some(mock_dpu.host_mac_address),
            host_chassis_id: None,
            report: dpu_report,
        });
    }

    // No declaration: the automatic pick stands -- the DPU host PF with the
    // lowest UEFI PCI path (the second mock DPU, given the paths set above).
    let expected_mac: MacAddress = mock_dpus[1].host_mac_address;
    let selection = host_report
        .select_host_primary_interface(&explored_dpus, None)
        .unwrap();
    assert_eq!(selection.mac_address, expected_mac);
    assert_eq!(
        selection.source,
        BootInterfaceSelectionSource::RedfishUefiPci
    );

    // Preserve the all-or-nothing PCI rule: one matching DPU interface without
    // a UEFI path disables PCI selection for the whole host, allowing the
    // provisional chassis or serial ordering to run.
    let mut incomplete_pci_report = host_report.clone();
    let missing_path_mac = mock_dpus[0].host_mac_address;
    incomplete_pci_report.systems[0]
        .ethernet_interfaces
        .iter_mut()
        .find(|interface| interface.mac_address == Some(missing_path_mac))
        .expect("fixture should include the first DPU host-PF")
        .uefi_device_path = None;
    assert_eq!(
        incomplete_pci_report.select_host_primary_interface(&explored_dpus, None),
        None,
    );

    // A declared primary on a DPU host-PF wins over the automatic pick -- here
    // the first DPU, which the PCI ordering would NOT have chosen.
    let declared_dpu_pf = mock_dpus[0].host_mac_address;
    assert_eq!(
        host_report.select_host_primary_interface(&explored_dpus, Some(declared_dpu_pf)),
        Some(model::site_explorer::HostPrimaryInterfaceSelection {
            mac_address: declared_dpu_pf,
            source: BootInterfaceSelectionSource::ExpectedMachine,
        }),
    );

    // The headline case: a declared *integrated* NIC -- which the DPU-only
    // automatic pick can never name -- becomes the explored default.
    let integrated_nic = host_report
        .systems
        .first()
        .unwrap()
        .ethernet_interfaces
        .iter()
        .filter_map(|e| e.mac_address)
        .find(|mac| {
            !explored_dpus
                .iter()
                .any(|d| d.host_pf_mac_address == Some(*mac))
        })
        .expect("the fixture host should have a non-DPU integrated NIC");
    assert_eq!(
        host_report.select_host_primary_interface(&explored_dpus, Some(integrated_nic)),
        Some(model::site_explorer::HostPrimaryInterfaceSelection {
            mac_address: integrated_nic,
            source: BootInterfaceSelectionSource::ExpectedMachine,
        }),
    );

    // A declared MAC absent from this report is ignored -- the automatic pick
    // stands.
    let absent_mac: MacAddress = "de:ad:be:ef:00:01".parse().unwrap();
    assert_eq!(
        host_report.select_host_primary_interface(&explored_dpus, Some(absent_mac)),
        Some(model::site_explorer::HostPrimaryInterfaceSelection {
            mac_address: expected_mac,
            source: BootInterfaceSelectionSource::RedfishUefiPci,
        }),
    );
    Ok(())
}

/// A serial match identifies a ready DPU even without its host part number.
#[sqlx_test]
async fn test_site_explorer_ingests_serial_matched_dpu_without_part_number(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::expected_machine::HostDpuPolicy;

    let env = Env::new(pool).await;
    let dpu = DpuConfig {
        nic_mode: Some(BlueFieldOperatingMode::Dpu),
        ..DpuConfig::default()
    };
    let host = ManagedHostConfig::default().with_dpus(vec![dpu.clone()]);
    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host.bmc_mac_address,
            data: ExpectedMachineData {
                serial_number: host.serial.clone(),
                dpu_policy: HostDpuPolicy::Manage,
                fallback_dpu_serial_numbers: vec![dpu.serial.clone()],
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mut host_bmc = env.new_machine(&host.bmc_mac_address.to_string(), "SomeVendor");
    let mut dpu_bmc = env.new_machine(&dpu.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    host_bmc.discover_dhcp(env.api()).await?;
    dpu_bmc.discover_dhcp(env.api()).await?;
    let host_ip: IpAddr = host_bmc.ip.parse()?;
    let dpu_ip: IpAddr = dpu_bmc.ip.parse()?;

    let mut host_report: EndpointExplorationReport = host.into();
    for system in &mut host_report.systems {
        for device in &mut system.pcie_devices {
            device.part_number = None;
        }
    }
    host_report.chassis.clear();
    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: Duration::from_secs(1),
        create_machines: Arc::new(false.into()),
        ..Default::default()
    });
    explorer.insert_endpoints(vec![(host_ip, host_report), (dpu_ip, dpu.into())]);
    explorer.run_single_iteration().await?;

    let preingestion =
        db::explored_endpoints::find_preingest_not_waiting_not_error(&env.pool).await?;
    for (kind, ip) in [("host", host_ip), ("DPU", dpu_ip)] {
        let endpoint = preingestion
            .iter()
            .find(|endpoint| endpoint.address == ip)
            .unwrap_or_else(|| {
                panic!(
                    "{kind} BMC must remain eligible for preingestion with create_machines=false"
                )
            });
        assert_eq!(
            endpoint.preingestion_state,
            PreingestionState::Initial,
            "{kind}"
        );
    }

    let mut txn = env.pool.txn_begin().await?;
    for ip in [host_ip, dpu_ip] {
        db::explored_endpoints::set_preingestion_complete(ip, &mut txn).await?;
    }
    txn.commit().await?;
    let identified = explorer.run_single_iteration().await?;

    let managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert_eq!(managed_hosts.len(), 1);
    assert_eq!(managed_hosts[0].host_bmc_ip, host_ip);
    assert_eq!(managed_hosts[0].dpus.len(), 1);
    assert_eq!(managed_hosts[0].dpus[0].bmc_ip, dpu_ip);
    assert!(
        explorer
            .endpoint_explorer()
            .set_nic_mode_calls
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        explorer
            .endpoint_explorer()
            .redfish_power_control_calls
            .lock()
            .unwrap()
            .is_empty()
    );

    Ok(())
}

/// A PCIe-matched DPU also listed in expected serials gets one configuration
/// attempt per iteration, even with an incomplete host inventory. A failed
/// attempt is retried on the next iteration; only a successful request triggers
/// the host reset, and ingestion waits.
#[sqlx_test]
async fn test_site_explorer_retries_matched_dpu_mode_on_next_iteration(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::expected_machine::{ExpectedMachine, ExpectedMachineData, HostDpuPolicy};
    use model::site_explorer::BlueFieldOperatingMode;

    let env = Env::new(pool).await;

    // DPU hardware reports DPU mode (so it looks like a "properly
    // configured" DPU to the BF3-DPU heuristic) -- the selected
    // `HostDpuPolicy::Nic` is what forces the correction to NIC mode.
    let dpu_config = DpuConfig {
        nic_mode: Some(BlueFieldOperatingMode::Dpu),
        ..DpuConfig::default()
    };
    let mock_host =
        model::test_support::ManagedHostConfig::default().with_dpus(vec![dpu_config.clone()]);
    let host_bmc_mac = mock_host.bmc_mac_address;

    // Seed an ExpectedMachine whose policy resolves to
    // `HostDpuPolicy::Nic` and matches the mock host's BMC MAC.
    // Site-explorer's per-host resolution will look this up by IP via the
    // expected-endpoint index after DHCP assigns the host its BMC IP.
    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host_bmc_mac,
            data: ExpectedMachineData {
                bmc_username: "ADMIN".to_string(),
                bmc_password: "PASS".to_string(),
                serial_number: "EM-866-NIC-OVERRIDE".to_string(),
                metadata: model::metadata::Metadata::new_with_default_name(),
                dpu_policy: HostDpuPolicy::Nic,
                fallback_dpu_serial_numbers: vec![dpu_config.serial.clone()],
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mut host_bmc = env.new_machine(&host_bmc_mac.to_string(), "SomeVendor");
    let mut dpu_bmc = env.new_machine(&dpu_config.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    host_bmc.discover_dhcp(env.api()).await?;
    dpu_bmc.discover_dhcp(env.api()).await?;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    let mut host_report: EndpointExplorationReport = mock_host.into();
    // Serial alone still matches the DPU. A failed configuration must still
    // block ingestion. This host supplies no chassis inventory as an alternative.
    for system in &mut host_report.systems {
        for device in &mut system.pcie_devices {
            device.part_number = None;
        }
    }
    host_report.chassis.clear();
    explorer.insert_endpoint_results(vec![
        (dpu_bmc.ip.parse().unwrap(), Ok(dpu_config.clone().into())),
        (host_bmc.ip.parse().unwrap(), Ok(host_report)),
    ]);

    // First iteration: initial endpoint exploration.
    explorer.run_single_iteration().await.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    for ip in [host_bmc.ip.parse()?, dpu_bmc.ip.parse()?] {
        db::explored_endpoints::set_preingestion_complete(ip, &mut txn).await?;
    }
    txn.commit().await?;
    explorer.endpoint_explorer().fail_next_set_nic_mode(
        EndpointExplorationError::ConnectionTimeout {
            details: "injected transient mode-setting failure".to_string(),
            consecutive_count: 1,
        },
    );
    // The expected-serial fallback must not retry the failed PCIe match.
    let identified = explorer.run_single_iteration().await.unwrap();

    let dpu_address = std::net::SocketAddr::new(dpu_bmc.ip.parse()?, 443);
    assert_eq!(
        *explorer
            .endpoint_explorer()
            .set_nic_mode_calls
            .lock()
            .unwrap(),
        vec![(dpu_address, BlueFieldOperatingMode::Nic)],
    );
    assert!(identified.is_empty());
    let host_endpoint = db::explored_endpoints::find_by_ips(&env.pool, vec![host_bmc.ip.parse()?])
        .await?
        .pop()
        .unwrap();
    assert!(host_endpoint.last_redfish_powercycle.is_none());
    assert!(
        explorer
            .endpoint_explorer()
            .redfish_power_control_calls
            .lock()
            .unwrap()
            .is_empty()
    );

    // The transient error is gone. Queue the mode change once and reset the
    // host, but keep waiting for a report that confirms the new mode.
    let identified = explorer.run_single_iteration().await.unwrap();
    assert_eq!(
        *explorer
            .endpoint_explorer()
            .set_nic_mode_calls
            .lock()
            .unwrap(),
        vec![(dpu_address, BlueFieldOperatingMode::Nic); 2],
    );
    assert!(identified.is_empty());
    let host_endpoint = db::explored_endpoints::find_by_ips(&env.pool, vec![host_bmc.ip.parse()?])
        .await?
        .pop()
        .unwrap();
    assert!(host_endpoint.last_redfish_powercycle.is_some());
    let host_address = std::net::SocketAddr::new(host_bmc.ip.parse()?, 443);
    assert_eq!(
        *explorer
            .endpoint_explorer()
            .redfish_power_control_calls
            .lock()
            .unwrap(),
        vec![(host_address, ResetType::PowerCycle)],
    );

    Ok(())
}

/// A queued `set_nic_mode` only takes effect after a host power cycle, and
/// site-explorer drives that power cycle itself for every vendor -- the
/// Redfish `ComputerSystem.Reset` action is standard across BMCs. This is
/// the non-Dell guard for that behavior: a Lenovo host whose DPU needs the
/// mode correction gets an automatic `PowerCycle` on its host BMC in the
/// same pass that issued `set_nic_mode`, rather than parking on a manual
/// power cycle.
#[sqlx_test]
async fn test_site_explorer_power_cycles_non_dell_host_to_apply_nic_mode(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;

    // DPU hardware reports DPU mode; the operator's `Nic` policy is what
    // forces the correction (and therefore the power cycle).
    let dpu_config = DpuConfig {
        nic_mode: Some(BlueFieldOperatingMode::Dpu),
        ..DpuConfig::default()
    };
    let mock_host = ManagedHostConfig {
        dpus: vec![dpu_config.clone()],
        vendor: Some(bmc_vendor::BMCVendor::Lenovo),
        ..ManagedHostConfig::default()
    };
    let host_bmc_mac = mock_host.bmc_mac_address;

    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host_bmc_mac,
            data: ExpectedMachineData {
                bmc_username: "ADMIN".to_string(),
                bmc_password: "PASS".to_string(),
                serial_number: "EM-866-NIC-POWERCYCLE".to_string(),
                metadata: Metadata::new_with_default_name(),
                dpu_policy: model::expected_machine::HostDpuPolicy::Nic,
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mut host_bmc = env.new_machine(&host_bmc_mac.to_string(), "SomeVendor");
    let mut dpu_bmc = env.new_machine(&dpu_config.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    host_bmc.discover_dhcp(env.api()).await?;
    dpu_bmc.discover_dhcp(env.api()).await?;

    let host_bmc_ip: IpAddr = host_bmc.ip.parse()?;
    let dpu_bmc_ip: IpAddr = dpu_bmc.ip.parse()?;
    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoints(
        mock_host
            .exploration_results(Some(host_bmc_ip), &[(0, dpu_bmc_ip)])?
            .into_endpoints(),
    );

    // First iteration: initial endpoint exploration.
    explorer.run_single_iteration().await.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_complete(host_bmc_ip, &mut txn).await?;
    db::explored_endpoints::set_preingestion_complete(dpu_bmc_ip, &mut txn).await?;
    txn.commit().await?;
    // Second iteration: the matching loop issues `set_nic_mode` and,
    // with the DPU now needing reconfiguration, power-cycles the host
    // so the queued mode change applies.
    explorer.run_single_iteration().await.unwrap();

    let nic_mode_calls = explorer
        .endpoint_explorer()
        .set_nic_mode_calls
        .lock()
        .unwrap();
    assert!(
        nic_mode_calls
            .iter()
            .any(|(_, mode)| *mode == BlueFieldOperatingMode::Nic),
        "expected set_nic_mode(Nic) before the power cycle; calls so far: {nic_mode_calls:?}"
    );

    let power_calls = explorer
        .endpoint_explorer()
        .redfish_power_control_calls
        .lock()
        .unwrap();
    assert!(
        power_calls
            .iter()
            .any(|(_, action)| matches!(action, ResetType::PowerCycle)),
        "expected an automatic host PowerCycle on the non-Dell (Lenovo) host to apply the queued NIC mode change; power calls so far: {power_calls:?}"
    );

    Ok(())
}

/// `PowerCycle` is implemented only by Dell and the DPU BMCs; other vendors --
/// and Vikings -- refuse it. When that happens, site-explorer falls back to a
/// cold `ACPowercycle` so the queued NIC-mode change still applies without an
/// operator, rather than parking immediately on `ManualPowerCycleRequired`.
#[sqlx_test]
async fn test_site_explorer_falls_back_to_ac_powercycle_when_powercycle_refused(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;

    // DPU reports DPU mode; the operator's `Nic` policy forces the
    // correction (and therefore the reset).
    let dpu_config = DpuConfig {
        nic_mode: Some(BlueFieldOperatingMode::Dpu),
        ..DpuConfig::default()
    };
    let mock_host = ManagedHostConfig {
        dpus: vec![dpu_config.clone()],
        vendor: Some(bmc_vendor::BMCVendor::Lenovo),
        ..ManagedHostConfig::default()
    };
    let host_bmc_mac = mock_host.bmc_mac_address;

    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host_bmc_mac,
            data: ExpectedMachineData {
                bmc_username: "ADMIN".to_string(),
                bmc_password: "PASS".to_string(),
                serial_number: "EM-2635-AC-FALLBACK".to_string(),
                metadata: Metadata::new_with_default_name(),
                dpu_policy: model::expected_machine::HostDpuPolicy::Nic,
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mut host_bmc = env.new_machine(&host_bmc_mac.to_string(), "SomeVendor");
    let mut dpu_bmc = env.new_machine(&dpu_config.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    host_bmc.discover_dhcp(env.api()).await?;
    dpu_bmc.discover_dhcp(env.api()).await?;

    let host_bmc_ip: IpAddr = host_bmc.ip.parse()?;
    let dpu_bmc_ip: IpAddr = dpu_bmc.ip.parse()?;
    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    // This vendor refuses `PowerCycle` (like a Viking); the reset must fall
    // back to the cold `ACPowercycle`.
    explorer
        .endpoint_explorer()
        .fail_power_control(ResetType::PowerCycle);
    explorer.insert_endpoints(
        mock_host
            .exploration_results(Some(host_bmc_ip), &[(0, dpu_bmc_ip)])?
            .into_endpoints(),
    );

    // First iteration: initial endpoint exploration.
    explorer.run_single_iteration().await.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_complete(host_bmc_ip, &mut txn).await?;
    db::explored_endpoints::set_preingestion_complete(dpu_bmc_ip, &mut txn).await?;
    txn.commit().await?;
    // Second iteration: matching issues `set_nic_mode`, then the reset path
    // tries `PowerCycle`, gets refused, and falls back to `ACPowercycle`.
    explorer.run_single_iteration().await.unwrap();

    let power_calls = explorer
        .endpoint_explorer()
        .redfish_power_control_calls
        .lock()
        .unwrap();
    // Scope the fallback-order check to the host under test so another
    // endpoint's power actions can't skew the `PowerCycle`-before-`ACPowercycle`
    // positions.
    let host_power_calls = power_calls
        .iter()
        .filter(|(addr, _)| addr.ip() == host_bmc_ip)
        .collect::<Vec<_>>();
    let powercycle_pos = host_power_calls
        .iter()
        .position(|(_, action)| matches!(action, ResetType::PowerCycle));
    let acpowercycle_pos = host_power_calls
        .iter()
        .position(|(_, action)| matches!(action, ResetType::FullPowerCycle));
    assert!(
        powercycle_pos.is_some(),
        "expected `PowerCycle` to be attempted; power calls so far: {power_calls:?}"
    );
    assert!(
        acpowercycle_pos.is_some(),
        "expected the `ACPowercycle` fallback after `PowerCycle` was refused; power calls so far: {power_calls:?}"
    );
    // A fallback is only correct if `PowerCycle` is the one tried first.
    assert!(
        powercycle_pos < acpowercycle_pos,
        "expected `PowerCycle` (at {powercycle_pos:?}) before the `ACPowercycle` fallback (at {acpowercycle_pos:?}); power calls: {power_calls:?}"
    );

    Ok(())
}

/// A ready expected DPU must not bypass a reported DPU mode change.
#[sqlx_test]
async fn test_site_explorer_resets_inventory_dpu_with_ready_fallback(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::expected_machine::HostDpuPolicy;

    let env = Env::new(pool).await;
    let inventory_dpu = DpuConfig {
        nic_mode: Some(BlueFieldOperatingMode::Nic),
        ..DpuConfig::default()
    };
    let fallback_dpu = DpuConfig::default();
    let host = ManagedHostConfig::default().with_dpus(vec![inventory_dpu.clone()]);
    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host.bmc_mac_address,
            data: ExpectedMachineData {
                serial_number: host.serial.clone(),
                dpu_policy: HostDpuPolicy::Manage,
                fallback_dpu_serial_numbers: vec![fallback_dpu.serial.clone()],
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mut host_bmc = env.new_machine(&host.bmc_mac_address.to_string(), "SomeVendor");
    let mut inventory_bmc =
        env.new_machine(&inventory_dpu.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    let mut fallback_bmc =
        env.new_machine(&fallback_dpu.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    host_bmc.discover_dhcp(env.api()).await?;
    inventory_bmc.discover_dhcp(env.api()).await?;
    fallback_bmc.discover_dhcp(env.api()).await?;
    let host_ip: IpAddr = host_bmc.ip.parse()?;
    let inventory_ip: IpAddr = inventory_bmc.ip.parse()?;
    let fallback_ip: IpAddr = fallback_bmc.ip.parse()?;
    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: Duration::from_secs(1),
        create_machines: Arc::new(false.into()),
        ..Default::default()
    });
    explorer.insert_endpoints(vec![
        (host_ip, host.into()),
        (inventory_ip, inventory_dpu.into()),
        (fallback_ip, fallback_dpu.into()),
    ]);
    explorer.run_single_iteration().await?;
    let mut txn = env.pool.txn_begin().await?;
    for ip in [host_ip, inventory_ip, fallback_ip] {
        db::explored_endpoints::set_preingestion_complete(ip, &mut txn).await?;
    }
    txn.commit().await?;
    let identified = explorer.run_single_iteration().await?;

    assert!(
        identified.is_empty(),
        "a ready fallback must not bypass a pending inventory mode change",
    );
    let endpoint_explorer = explorer.endpoint_explorer();
    assert_eq!(
        *endpoint_explorer.set_nic_mode_calls.lock().unwrap(),
        vec![(
            std::net::SocketAddr::new(inventory_ip, 443),
            BlueFieldOperatingMode::Dpu,
        )],
    );
    assert_eq!(
        *endpoint_explorer
            .redfish_power_control_calls
            .lock()
            .unwrap(),
        vec![(
            std::net::SocketAddr::new(host_ip, 443),
            ResetType::PowerCycle,
        )],
    );
    let host_endpoint = db::explored_endpoints::find_by_ips(&env.pool, vec![host_ip])
        .await?
        .pop()
        .unwrap();
    assert!(host_endpoint.last_redfish_powercycle.is_some());

    Ok(())
}

/// Every expected serial must be ready even when host inventory is fully matched.
#[sqlx_test]
async fn test_site_explorer_waits_for_all_fallback_dpus(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::expected_machine::HostDpuPolicy;

    let env = Env::new(pool).await;
    let ready_dpu = DpuConfig::default();
    let pending_dpu = DpuConfig {
        nic_mode: Some(BlueFieldOperatingMode::Nic),
        ..DpuConfig::default()
    };
    let host = ManagedHostConfig::default().with_dpus(vec![ready_dpu.clone()]);
    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host.bmc_mac_address,
            data: ExpectedMachineData {
                serial_number: host.serial.clone(),
                dpu_policy: HostDpuPolicy::Manage,
                fallback_dpu_serial_numbers: vec![
                    ready_dpu.serial.clone(),
                    pending_dpu.serial.clone(),
                ],
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mut host_bmc = env.new_machine(&host.bmc_mac_address.to_string(), "SomeVendor");
    let mut ready_bmc = env.new_machine(&ready_dpu.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    host_bmc.discover_dhcp(env.api()).await?;
    ready_bmc.discover_dhcp(env.api()).await?;
    let host_ip: IpAddr = host_bmc.ip.parse()?;
    let ready_ip: IpAddr = ready_bmc.ip.parse()?;
    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: Duration::from_secs(1),
        create_machines: Arc::new(false.into()),
        reset_rate_limit: chrono::Duration::hours(1),
        ..Default::default()
    });
    explorer.insert_endpoints(vec![(host_ip, host.into()), (ready_ip, ready_dpu.into())]);
    let endpoint_explorer = explorer.endpoint_explorer();
    explorer.run_single_iteration().await?;
    let mut txn = env.pool.txn_begin().await?;
    for ip in [host_ip, ready_ip] {
        db::explored_endpoints::set_preingestion_complete(ip, &mut txn).await?;
    }
    txn.commit().await?;

    // A fully matched PCIe/chassis inventory must still wait for another DPU
    // listed only in expected serials. The reported DPU is also in that list.
    let identified = explorer.run_single_iteration().await?;
    assert!(
        identified.is_empty(),
        "host must wait for the second fallback DPU to be discovered",
    );
    assert!(
        endpoint_explorer
            .set_nic_mode_calls
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(
        endpoint_explorer
            .redfish_power_control_calls
            .lock()
            .unwrap()
            .is_empty()
    );

    let mut pending_bmc =
        env.new_machine(&pending_dpu.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    pending_bmc.discover_dhcp(env.api()).await?;
    let pending_ip: IpAddr = pending_bmc.ip.parse()?;
    let pending_address = std::net::SocketAddr::new(pending_ip, 443);
    let host_address = std::net::SocketAddr::new(host_ip, 443);
    explorer.insert_endpoints(vec![(pending_ip, pending_dpu.clone().into())]);
    explorer.run_single_iteration().await?;
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_complete(pending_ip, &mut txn).await?;
    txn.commit().await?;
    endpoint_explorer.fail_next_set_nic_mode(EndpointExplorationError::ConnectionTimeout {
        details: "injected transient fallback mode-setting failure".to_string(),
        consecutive_count: 1,
    });

    let mut reset_at = None;
    for (scenario, attempts, resets) in [
        ("failed mode request", 1, 0),
        ("queued mode change", 2, 1),
        ("waiting within the reset rate limit", 3, 1),
    ] {
        let identified = explorer.run_single_iteration().await?;
        assert!(
            identified.is_empty(),
            "{scenario}: one ready DPU must not allow ingestion",
        );
        assert_eq!(
            *endpoint_explorer.set_nic_mode_calls.lock().unwrap(),
            vec![(pending_address, BlueFieldOperatingMode::Dpu); attempts],
            "{scenario}",
        );
        let host_endpoint = db::explored_endpoints::find_by_ips(&env.pool, vec![host_ip])
            .await?
            .pop()
            .unwrap();
        assert_eq!(
            host_endpoint.last_redfish_powercycle.is_some(),
            resets > 0,
            "{scenario}"
        );
        if reset_at.is_some() {
            assert_eq!(
                host_endpoint.last_redfish_powercycle, reset_at,
                "{scenario}"
            );
        }
        reset_at = host_endpoint.last_redfish_powercycle;
        assert_eq!(
            *endpoint_explorer
                .redfish_power_control_calls
                .lock()
                .unwrap(),
            vec![(host_address, ResetType::PowerCycle); resets],
            "{scenario}",
        );
    }

    explorer.insert_endpoints(vec![(
        pending_ip,
        DpuConfig {
            nic_mode: Some(BlueFieldOperatingMode::Dpu),
            ..pending_dpu
        }
        .into(),
    )]);
    let identified = explorer.run_single_iteration().await?;
    let managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert_eq!(managed_hosts.len(), 1);
    assert_eq!(managed_hosts[0].host_bmc_ip, host_ip);
    let mut actual_dpu_ips = managed_hosts[0]
        .dpus
        .iter()
        .map(|dpu| dpu.bmc_ip)
        .collect::<Vec<_>>();
    actual_dpu_ips.sort();
    let mut expected_dpu_ips = vec![ready_ip, pending_ip];
    expected_dpu_ips.sort();
    assert_eq!(actual_dpu_ips, expected_dpu_ips);
    assert_eq!(
        endpoint_explorer.set_nic_mode_calls.lock().unwrap().len(),
        3
    );

    Ok(())
}

/// Regression guard for the fallback-serial path (#2631): a DPU paired only
/// through `fallback_dpu_serial_numbers` must get the same NIC-mode enforcement
/// as a host-reported one. The host BMC here enumerates no DPU over PCIe -- the
/// usual reason the fallback exists (e.g. a GB200 that drops a DPU from its
/// inventory) -- so the only link is the operator-listed serial, and the DPU is
/// still reporting DPU mode against a `HostDpuPolicy::Nic` host.
///
/// Before the fix the fallback path trusted the match as already-configured: it
/// attached the DPU without a mode check, then dropped it to zero-DPU, so the
/// host registered under `Nic` while the BlueField stayed in DPU mode and
/// `set_nic_mode` was never issued. Now the flip is issued, the host is
/// power-cycled to apply it, and the host waits instead of settling this pass.
#[sqlx_test]
async fn test_site_explorer_enforces_nic_mode_on_fallback_serial_match(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::expected_machine::{ExpectedMachine, ExpectedMachineData, HostDpuPolicy};
    use model::site_explorer::BlueFieldOperatingMode;

    let env = Env::new(pool).await;

    const FALLBACK_DPU_SERIAL: &str = "fallback-only-dpu-serial";
    // DPU reports DPU mode; the host report carries no DPU device, so the
    // serial is the only thing that can pair them.
    let dpu_config = DpuConfig {
        nic_mode: Some(BlueFieldOperatingMode::Dpu),
        serial: FALLBACK_DPU_SERIAL.to_string(),
        ..DpuConfig::default()
    };
    let mock_host = ManagedHostConfig::default();
    let host_bmc_mac = mock_host.bmc_mac_address;

    // Operator selects `HostDpuPolicy::Nic` and lists the DPU's serial as
    // a pairing fallback.
    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host_bmc_mac,
            data: ExpectedMachineData {
                bmc_username: "ADMIN".to_string(),
                bmc_password: "PASS".to_string(),
                serial_number: "EM-2631-FALLBACK-NIC".to_string(),
                metadata: model::metadata::Metadata::new_with_default_name(),
                dpu_policy: HostDpuPolicy::Nic,
                fallback_dpu_serial_numbers: vec![FALLBACK_DPU_SERIAL.to_string()],
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mut host_bmc = env.new_machine(&host_bmc_mac.to_string(), "SomeVendor");
    let mut dpu_bmc = env.new_machine(&dpu_config.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    host_bmc.discover_dhcp(env.api()).await?;
    dpu_bmc.discover_dhcp(env.api()).await?;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoint_results(vec![
        (dpu_bmc.ip.parse().unwrap(), Ok(dpu_config.clone().into())),
        (host_bmc.ip.parse().unwrap(), Ok(mock_host.into())),
    ]);

    // First iteration: initial endpoint exploration.
    explorer.run_single_iteration().await.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    for ip in [host_bmc.ip.parse()?, dpu_bmc.ip.parse()?] {
        db::explored_endpoints::set_preingestion_complete(ip, &mut txn).await?;
    }
    txn.commit().await?;
    // Second iteration: per-host matching falls through to the fallback-serial
    // path, which must enforce the resolved `Nic` policy.
    let identified = explorer.run_single_iteration().await.unwrap();

    {
        let calls = explorer
            .endpoint_explorer()
            .set_nic_mode_calls
            .lock()
            .unwrap();
        assert!(
            calls
                .iter()
                .any(|(_, mode)| *mode == BlueFieldOperatingMode::Nic),
            "fallback-matched DPU on a Nic-policy host should get set_nic_mode(Nic); calls so far: {calls:?}"
        );
    }

    // The host must not settle as a zero-DPU managed host until the flip has
    // applied -- otherwise the database records a `Nic` host while the
    // BlueField is still physically in DPU mode.
    let explored_managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert!(
        explored_managed_hosts.is_empty(),
        "host should wait for the queued NIC-mode flip to apply, not register as zero-DPU this pass"
    );

    // The reset path fires even though the host BMC never enumerated the DPU
    // over PCIe (`expected_managed_dpus_total == 0`), so the queued flip can
    // actually apply.
    {
        let power_calls = explorer
            .endpoint_explorer()
            .redfish_power_control_calls
            .lock()
            .unwrap();
        assert!(
            power_calls
                .iter()
                .any(|(_, action)| matches!(action, ResetType::PowerCycle)),
            "host should be power-cycled to apply the queued NIC-mode flip; power calls so far: {power_calls:?}"
        );
    }

    Ok(())
}

/// Chassis and expected-only DPUs participate in matching and configuration
/// alongside PCIe matches, including a settled SuperNIC and a managed DPU.
#[sqlx_test]
async fn test_site_explorer_combines_dpu_matching_sources(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::expected_machine::HostDpuPolicy;

    enum AdditionalDpuSource {
        Chassis,
        ExpectedSerial,
    }

    struct Case {
        name: &'static str,
        source: AdditionalDpuSource,
        pcie_serial_matches: bool,
        host_dpu_policy: HostDpuPolicy,
        configure_additional_dpu: bool,
    }

    let env = Env::new(pool).await;
    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 20,
        concurrent_explorations: 1,
        run_interval: Duration::from_secs(1),
        create_machines: Arc::new(false.into()),
        ..Default::default()
    });
    let mut hosts = Vec::new();
    for case in [
        Case {
            name: "unmatched PCIe serial does not prevent chassis configuration",
            source: AdditionalDpuSource::Chassis,
            pcie_serial_matches: false,
            host_dpu_policy: HostDpuPolicy::Nic,
            configure_additional_dpu: true,
        },
        Case {
            name: "a settled PCIe SuperNIC does not hide a ready chassis DPU",
            source: AdditionalDpuSource::Chassis,
            pcie_serial_matches: true,
            host_dpu_policy: HostDpuPolicy::Manage,
            configure_additional_dpu: false,
        },
        Case {
            name: "a PCIe match does not prevent chassis configuration",
            source: AdditionalDpuSource::Chassis,
            pcie_serial_matches: true,
            host_dpu_policy: HostDpuPolicy::Nic,
            configure_additional_dpu: true,
        },
        Case {
            name: "a settled PCIe SuperNIC does not hide a ready expected-only DPU",
            source: AdditionalDpuSource::ExpectedSerial,
            pcie_serial_matches: true,
            host_dpu_policy: HostDpuPolicy::Manage,
            configure_additional_dpu: false,
        },
        Case {
            name: "a PCIe match does not prevent expected-only DPU configuration",
            source: AdditionalDpuSource::ExpectedSerial,
            pcie_serial_matches: true,
            host_dpu_policy: HostDpuPolicy::Nic,
            configure_additional_dpu: true,
        },
    ] {
        let pcie_dpu = DpuConfig {
            nic_mode: Some(BlueFieldOperatingMode::Nic),
            ..DpuConfig::default()
        };
        let additional_dpu = DpuConfig::default();
        let host = ManagedHostConfig::default().with_dpus(vec![pcie_dpu.clone()]);
        let mut txn = env.pool.txn_begin().await?;
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: host.bmc_mac_address,
                data: ExpectedMachineData {
                    bmc_username: "ADMIN".to_string(),
                    bmc_password: "PASS".to_string(),
                    serial_number: host.serial.clone(),
                    metadata: Metadata::new_with_default_name(),
                    dpu_policy: case.host_dpu_policy,
                    fallback_dpu_serial_numbers: match case.source {
                        AdditionalDpuSource::ExpectedSerial => vec![additional_dpu.serial.clone()],
                        AdditionalDpuSource::Chassis => Vec::new(),
                    },
                    ..Default::default()
                },
            },
        )
        .await?;
        txn.commit().await?;

        let mut host_bmc = env.new_machine(&host.bmc_mac_address.to_string(), "SomeVendor");
        let mut pcie_bmc = env.new_machine(&pcie_dpu.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
        let mut additional_bmc =
            env.new_machine(&additional_dpu.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
        host_bmc.discover_dhcp(env.api()).await?;
        pcie_bmc.discover_dhcp(env.api()).await?;
        additional_bmc.discover_dhcp(env.api()).await?;
        let host_ip: IpAddr = host_bmc.ip.parse()?;
        let pcie_ip: IpAddr = pcie_bmc.ip.parse()?;
        let additional_ip: IpAddr = additional_bmc.ip.parse()?;

        let mut host_report: EndpointExplorationReport = host.into();
        host_report.systems[0].pcie_devices[0].part_number = Some("900-9D3B4-00EN-EA0".to_string());
        if !case.pcie_serial_matches {
            host_report.systems[0].pcie_devices[0].serial_number =
                Some(format!("undiscovered-{}", pcie_dpu.serial));
        }
        // Chassis or expected serials supply a different DPU that must be
        // considered even when PCIe matched a discovered SuperNIC.
        host_report.chassis = match case.source {
            AdditionalDpuSource::ExpectedSerial => Vec::new(),
            AdditionalDpuSource::Chassis => vec![Chassis {
                id: "1".to_string(),
                network_adapters: vec![NetworkAdapter {
                    id: "BlueField".to_string(),
                    part_number: Some("900-9D3B6-00CV-A".to_string()),
                    serial_number: Some(additional_dpu.serial.clone()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        explorer.insert_endpoint_results(vec![
            (host_ip, Ok(host_report)),
            (pcie_ip, Ok(pcie_dpu.into())),
            (additional_ip, Ok(additional_dpu.into())),
        ]);
        hosts.push((case, host_ip, additional_ip));
    }

    // Complete preparation before testing DPU matching and configuration.
    explorer.run_single_iteration().await?;
    let endpoints = db::explored_endpoints::find_all(&env.pool).await?;
    let mut txn = env.pool.txn_begin().await?;
    for endpoint in endpoints {
        db::explored_endpoints::set_preingestion_complete(endpoint.address, &mut txn).await?;
    }
    txn.commit().await?;
    let identified = explorer.run_single_iteration().await?;

    let expected_mode_calls = hosts
        .iter()
        .filter(|(case, _, _)| case.configure_additional_dpu)
        .map(|(_, _, ip)| {
            (
                std::net::SocketAddr::new(*ip, 443),
                BlueFieldOperatingMode::Nic,
            )
        })
        .collect::<Vec<_>>();
    {
        let mode_calls = explorer
            .endpoint_explorer()
            .set_nic_mode_calls
            .lock()
            .unwrap();
        assert_eq!(mode_calls.len(), expected_mode_calls.len());
        for call in expected_mode_calls {
            assert!(
                mode_calls.contains(&call),
                "missing additional DPU configuration: {call:?}"
            );
        }
    }
    let managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    for (case, host_ip, additional_ip) in hosts {
        let host_endpoint = db::explored_endpoints::find_by_ips(&env.pool, vec![host_ip])
            .await?
            .pop()
            .unwrap();
        assert_eq!(
            host_endpoint.last_redfish_powercycle.is_some(),
            case.configure_additional_dpu,
            "{}: only a queued mode change should reset the host",
            case.name,
        );
        let managed_host = managed_hosts
            .iter()
            .find(|host| host.host_bmc_ip == host_ip);
        assert_eq!(
            managed_host.is_some(),
            !case.configure_additional_dpu,
            "{}: a queued mode change should keep the host waiting",
            case.name,
        );
        if let Some(managed_host) = managed_host {
            assert_eq!(
                managed_host.dpus.iter().map(|dpu| dpu.bmc_ip).collect_vec(),
                vec![additional_ip],
                "{}: attach the additional DPU and exclude the PCIe SuperNIC",
                case.name,
            );
        }
    }

    Ok(())
}

/// Some host BMCs (e.g. the AMI/Lenovo GB300 `HG635N_V2`) report the BlueField
/// as the chassis object itself -- model, part_number and serial_number live on
/// the chassis, while its nested network adapter carries an empty serial -- and
/// don't enumerate the DPU over PCIe at all. The host<->DPU serial match must
/// therefore consider the chassis identity, not just `chassis.network_adapters[]`.
///
/// Here the operator declares NO `fallback_dpu_serial_numbers` and the host
/// resolves to `HostDpuPolicy::Manage`, so the only thing that can pair the
/// host with its DPU is the chassis-reported serial. The host must pair (and
/// not fall through to the zero-DPU path).
#[sqlx_test]
async fn test_site_explorer_pairs_dpu_from_chassis_serial(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_chassis_pairing(
        pool,
        "900-9D3B6-00CN-PA0",
        Default::default(),
        BlueFieldOperatingMode::Dpu,
    )
    .await
}

#[sqlx_test]
async fn test_site_explorer_pairs_oem_dpu_with_site_rule(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use figment::providers::{Format, Toml};

    let config = figment::Figment::from(Toml::string(
        r#"
        [[site_explorer.host_bluefield_rules]]
        id = "site-oem-bf3"
        sources = ["chassis"]
        part_numbers = [{ exact = "OEM-BF3-A" }]
        product = "bluefield3_dpu"
        "#,
    ))
    .extract_inner("site_explorer")?;
    assert_chassis_pairing(pool, "OEM-BF3-A", config, BlueFieldOperatingMode::Nic).await
}

async fn assert_chassis_pairing(
    pool: PgPool,
    part_number: &str,
    config: SiteExplorerConfig,
    initial_mode: BlueFieldOperatingMode,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::expected_machine::{ExpectedMachine, ExpectedMachineData};

    let env = Env::new(pool).await;

    const CHASSIS_DPU_SERIAL: &str = "chassis-reported-dpu-serial";
    let dpu_config = DpuConfig {
        nic_mode: Some(initial_mode),
        serial: CHASSIS_DPU_SERIAL.to_string(),
        ..DpuConfig::default()
    };
    // A host with no DPU configs: its report carries no BlueField PCIe device or
    // network adapter, so the only BlueField is the chassis we push below.
    let mock_host = ManagedHostConfig::zero_dpu();
    let host_bmc_mac = mock_host.bmc_mac_address;

    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host_bmc_mac,
            data: ExpectedMachineData {
                bmc_username: "ADMIN".to_string(),
                bmc_password: "PASS".to_string(),
                serial_number: "EM-GB300-CHASSIS-SERIAL".to_string(),
                metadata: model::metadata::Metadata::new_with_default_name(),
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let mut host_report: EndpointExplorationReport = mock_host.into();
    host_report.chassis.push(Chassis {
        id: "Riser_Slot1_BlueField_3_SmartNIC_Main_Card".to_string(),
        manufacturer: Some("Nvidia".to_string()),
        model: Some("BlueField-3 SmartNIC Main Card".to_string()),
        part_number: Some(part_number.to_owned()),
        serial_number: Some(CHASSIS_DPU_SERIAL.to_string()),
        network_adapters: vec![NetworkAdapter {
            id: "Riser_Slot1_BlueField_3_SmartNIC_Main_Card".to_string(),
            serial_number: Some(String::new()),
            ..Default::default()
        }],
        ..Default::default()
    });

    let mut host_bmc = env.new_machine(&host_bmc_mac.to_string(), "SomeVendor");
    let mut dpu_bmc = env.new_machine(&dpu_config.bmc_mac_address.to_string(), "NVIDIA/BF/BMC");
    host_bmc.discover_dhcp(env.api()).await?;
    dpu_bmc.discover_dhcp(env.api()).await?;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..config
    };
    let explorer = env.test_site_explorer(explorer_config);
    let dpu_ip: IpAddr = dpu_bmc.ip.parse()?;
    let host_ip: IpAddr = host_bmc.ip.parse()?;
    explorer.insert_endpoints(vec![
        (dpu_ip, dpu_config.clone().into()),
        (host_ip, host_report),
    ]);

    // First iteration: initial endpoint exploration.
    explorer.run_single_iteration().await?;
    let mut txn = env.pool.txn_begin().await?;
    for ip in [host_ip, dpu_ip] {
        db::explored_endpoints::set_preingestion_complete(ip, &mut txn).await?;
    }
    txn.commit().await?;
    let mut identified = explorer.run_single_iteration().await?;

    if initial_mode == BlueFieldOperatingMode::Nic {
        let bmc = explorer.endpoint_explorer();
        assert_eq!(
            *bmc.set_nic_mode_calls.lock().unwrap(),
            vec![((dpu_ip, 443).into(), BlueFieldOperatingMode::Dpu)],
        );
        assert_eq!(
            *bmc.redfish_power_control_calls.lock().unwrap(),
            vec![((host_ip, 443).into(), ResetType::PowerCycle)],
        );
        assert!(identified.is_empty());

        // The next DPU report confirms the mode change after the host reset.
        let switched_dpu = DpuConfig {
            nic_mode: Some(BlueFieldOperatingMode::Dpu),
            ..dpu_config
        };
        explorer.insert_endpoints(vec![(dpu_ip, switched_dpu.into())]);
        identified = explorer.run_single_iteration().await?;
    }

    let explored_managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert_eq!(
        explored_managed_hosts.len(),
        1,
        "GB300 host should pair via its chassis-reported BlueField serial"
    );
    assert_eq!(
        explored_managed_hosts[0].dpus.len(),
        1,
        "the chassis-matched DPU should be attached to the host"
    );
    assert_eq!(explored_managed_hosts[0].dpus[0].bmc_ip, dpu_ip);

    Ok(())
}

/// A host can report one BlueField in PCIe, a network adapter, and a separate
/// chassis, including copies without part numbers. Ingest each distinct DPU once.
#[sqlx_test]
async fn test_site_explorer_deduplicates_inventory_serials_before_ingestion(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let domain = env
        .test_harness
        .create_test_domain("chassis-dedup.example.com")
        .await;
    env.test_harness
        .network_controller()
        .create_admin_segment(&domain)
        .await;
    let dpus = [
        DpuConfig {
            serial: "DPU-SERIAL-B".to_string(),
            ..DpuConfig::default()
        },
        DpuConfig {
            serial: "DPU-SERIAL-A".to_string(),
            ..DpuConfig::default()
        },
    ];
    // PCIe reports only one DPU. Chassis must supply the other DPU while
    // copies of the PCIe DPU are deduplicated across both sources.
    let mock_host = ManagedHostConfig::default().with_dpus(vec![dpus[0].clone()]);
    let host_bmc_mac = mock_host.bmc_mac_address;
    let mut host_report: EndpointExplorationReport = mock_host.clone().into();
    host_report.chassis = vec![
        Chassis {
            id: "1".to_string(),
            network_adapters: dpus
                .iter()
                .enumerate()
                .map(|(index, dpu)| NetworkAdapter {
                    id: (index + 1).to_string(),
                    part_number: (index != 0).then(|| "900-9D3B6-00CV-AA0".to_string()),
                    serial_number: Some(dpu.serial.clone()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        },
        Chassis {
            id: "SmartNIC_1".to_string(),
            part_number: Some("900-9D3B6-00CV-AA0".to_string()),
            serial_number: Some(dpus[0].serial.clone()),
            ..Default::default()
        },
        Chassis {
            id: "2".to_string(),
            network_adapters: vec![NetworkAdapter {
                id: "1".to_string(),
                serial_number: Some(dpus[1].serial.clone()),
                ..Default::default()
            }],
            ..Default::default()
        },
    ];

    let mut host_bmc = env.new_machine(&host_bmc_mac.to_string(), "SomeVendor");
    host_bmc.discover_dhcp(env.api()).await?;
    let host_bmc_ip: IpAddr = host_bmc.ip.parse()?;
    let mut dpu_bmcs = dpus
        .iter()
        .map(|dpu| env.new_machine(&dpu.bmc_mac_address.to_string(), "NVIDIA/BF/BMC"))
        .collect_vec();
    dpu_bmcs.discover_dhcp(env.api()).await?;

    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host_bmc_mac,
            data: ExpectedMachineData {
                bmc_username: "ADMIN".to_string(),
                bmc_password: "PASS".to_string(),
                serial_number: mock_host.serial,
                fallback_dpu_serial_numbers: dpus.iter().map(|dpu| dpu.serial.clone()).collect(),
                metadata: Metadata::new_with_default_name(),
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let explorer = env.test_site_explorer(SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    });
    let mut endpoint_results = vec![(host_bmc_ip, Ok(host_report))];
    let mut explored_dpus = Vec::new();
    for (dpu, bmc) in dpus.iter().zip(&dpu_bmcs) {
        let bmc_ip: IpAddr = bmc.ip.parse()?;
        let mut report: EndpointExplorationReport = dpu.clone().into();
        report.generate_machine_id(false)?;
        endpoint_results.push((bmc_ip, Ok(report.clone())));
        explored_dpus.push(ExploredDpu {
            bmc_ip,
            host_pf_mac_address: Some(dpu.host_mac_address),
            host_chassis_id: None,
            report: Arc::new(report),
        });
    }
    explorer.insert_endpoint_results(endpoint_results);
    explorer.run_single_iteration().await?;

    let mut txn = env.pool.txn_begin().await?;
    for ip in [
        host_bmc_ip,
        explored_dpus[0].bmc_ip,
        explored_dpus[1].bmc_ip,
    ] {
        db::explored_endpoints::set_preingestion_complete(ip, &mut txn).await?;
    }
    txn.commit().await?;
    let identified = explorer.run_single_iteration().await?;

    let hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].host_bmc_ip, host_bmc_ip);
    assert_eq!(
        hosts[0]
            .dpus
            .iter()
            .map(|dpu| dpu.bmc_ip)
            .sorted()
            .collect_vec(),
        explored_dpus
            .iter()
            .map(|dpu| dpu.bmc_ip)
            .sorted()
            .collect_vec(),
        "each distinct DPU must be identified once"
    );

    // Creation errors are logged by Site Explorer, so successful iteration
    // alone does not prove the machines were created and attached.
    let machines = db::machine::find(
        &env.pool,
        ObjectFilter::<MachineId>::All,
        MachineSearchConfig {
            include_predicted_host: true,
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(machines.len(), 3);
    let host = machines
        .iter()
        .find(|machine| machine.status.bmc_info.ip == Some(host_bmc_ip))
        .expect("the host machine must be created");
    let attached_dpus = host.associated_dpu_machine_ids();
    assert_eq!(attached_dpus.len(), 2);
    for dpu in &explored_dpus {
        let machine = machines
            .iter()
            .find(|machine| machine.status.bmc_info.ip == Some(dpu.bmc_ip))
            .expect("each distinct DPU machine must be created");
        assert!(
            attached_dpus
                .iter()
                .any(|id| MachineId::from(*id) == machine.id),
            "each distinct DPU must be attached to the host"
        );
    }

    Ok(())
}

/// Vera Rubin host BMCs report the attached BF4 as its own `BlueField_0`
/// chassis, with the usable pairing serial on that chassis object and no DPU
/// under `Systems[].PCIeDevices`. This is the shape from the real VR Redfish
/// dump, and it must pair without falling through to the zero-DPU gate.
#[sqlx_test]
async fn test_site_explorer_pairs_vr_bf4_from_bluefield_chassis(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;

    let reports = generate_managed_host_reports(HardwareType::NvidiaDgxVr).await?;
    let dpu = reports
        .dpus
        .first()
        .expect("NvidiaDgxVr should generate one DPU");
    let host_bmc_mac = reports.host.machine_info.bmc_mac_address;
    let dpu_bmc_mac = dpu.machine_info.bmc_mac_address;
    let host_serial = reports
        .host
        .report
        .systems
        .first()
        .and_then(|system| system.serial_number.clone())
        .expect("VR host report should include a system serial");
    let host_pf_mac = dpu
        .report
        .systems
        .first()
        .and_then(|system| system.base_mac)
        .expect("DPU report should include host PF base MAC")
        .to_mac();

    let mut host_bmc = env.new_machine(&host_bmc_mac.to_string(), "NVIDIA");
    let mut dpu_bmc = env.new_machine(&dpu_bmc_mac.to_string(), "NVIDIA/BF/BMC");
    host_bmc.discover_dhcp(env.api()).await?;
    dpu_bmc.discover_dhcp(env.api()).await?;
    let host_bmc_ip: IpAddr = host_bmc.ip.parse()?;
    let dpu_bmc_ip: IpAddr = dpu_bmc.ip.parse()?;

    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: host_bmc_mac,
            data: ExpectedMachineData {
                bmc_username: "ADMIN".to_string(),
                bmc_password: "PASS".to_string(),
                serial_number: host_serial,
                metadata: Metadata::new_with_default_name(),
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = env.test_site_explorer(explorer_config);
    explorer.insert_endpoint_results(vec![
        (dpu_bmc_ip, Ok(dpu.report.clone())),
        (host_bmc_ip, Ok(reports.host.report.clone())),
    ]);

    explorer.run_single_iteration().await.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    for ip in [host_bmc_ip, dpu_bmc_ip] {
        db::explored_endpoints::set_preingestion_complete(ip, &mut txn).await?;
    }
    txn.commit().await?;
    let identified = explorer.run_single_iteration().await.unwrap();

    let explored_managed_hosts = identified.into_iter().map(|(host, _)| host).collect_vec();
    assert_eq!(
        explored_managed_hosts.len(),
        1,
        "VR host should pair via BlueField_0 chassis serial"
    );
    let managed_host = &explored_managed_hosts[0];
    assert_eq!(managed_host.dpus.len(), 1);
    assert_eq!(managed_host.dpus[0].bmc_ip, dpu_bmc_ip);
    assert_eq!(
        managed_host.dpus[0].host_pf_mac_address,
        Some(host_pf_mac),
        "BF4 host-PF MAC should come from the DPU report base_mac"
    );
    if let Some(blocker_metric) = env
        .test_harness
        .test_meter
        .formatted_metric("carbide_host_dpu_pairing_blockers_count")
    {
        assert!(
            !blocker_metric.contains("no_dpu_reported_by_host"),
            "VR BF4 chassis pairing should not hit the zero-DPU blocker: {blocker_metric}"
        );
    }

    Ok(())
}

/// A managed host's DPU-facing `machine_interface` is created (via DHCP) with
/// just a MAC and no `boot_interface_id`. The exploration that ingests the host
/// then backfills the vendor-specific Redfish interface id onto that row, matched
/// by MAC, at which the primary interface ends up with a full `MachineBootInterface`.
/// This is the same backfill path any DHCP-derived interface takes (the capture is
/// keyed on MAC, not on how the row was created).
#[sqlx_test]
async fn test_site_explorer_backfills_boot_interface_id_onto_machine_interface(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool)
        .with_sitewide_bmc_credentials()
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    let admin_segment = network_controller.create_admin_segment(&domain).await;
    let explorer_config = SiteExplorerConfig {
        enabled: Arc::new(true.into()),
        retained_boot_interface_window: None,
        explorations_per_run: 10,
        concurrent_explorations: 1,
        run_interval: std::time::Duration::from_secs(1),
        create_machines: Arc::new(true.into()),
        ..Default::default()
    };
    let explorer = test_harness.test_site_explorer(explorer_config);

    let dpu = DpuConfig::default();
    let host_pf_mac = dpu.host_mac_address;
    let managed_host = ManagedHostConfig::default().with_dpus(vec![dpu]);
    let (created_host, _) = test_harness
        .managed_host_builder(&explorer, underlay_segment)
        .with_config(managed_host)
        .build()
        .await;

    // TestManagedHostBuilder runs initial endpoint exploration and marks
    // preingestion complete. Its second iteration creates the predicted host-PF
    // interface with the Redfish boot interface id from the endpoint report.
    created_host
        .host
        .dhcp_discover_primary_iface(admin_segment)
        .await;

    // Third iteration: the DHCP-created row is matched by MAC and receives
    // the boot interface id from the predicted interface.
    explorer.run_single_iteration().await.unwrap();

    let interfaces = db::machine_interface::find_by_machine_ids(
        &test_harness.api().database_connection,
        &[created_host.host.id],
    )
    .await?;
    let primary = interfaces
        .get(&created_host.host.id)
        .into_iter()
        .flatten()
        .find(|i| i.primary_interface)
        .expect("ingested host should have a primary machine_interface");

    // The primary row is the DPU host-PF interface (same factory MAC), now
    // holding both halves of the pair: its MAC plus the Redfish interface id the
    // host report named for it. The `ManagedHostConfig` fixture ids its DPU
    // interfaces "NIC.Slot.{index + 5}-1", so the first DPU is "NIC.Slot.5-1".
    assert_eq!(primary.mac_address, host_pf_mac);
    assert_eq!(
        primary.boot_interface_id.as_deref(),
        Some("NIC.Slot.5-1"),
        "exploration should backfill the Redfish interface id onto the machine_interface row",
    );

    Ok(())
}

#[sqlx_test]
async fn test_dpf_suppression_preserves_report_and_resumes(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let metrics = carbide_instrument::testing::MetricsCapture::for_registry(
        env.test_harness.test_meter.registry(),
    );
    let mut machines = vec![env.new_machine("02:00:00:00:10:31", "Vendor1")];
    machines.discover_dhcp(env.api()).await?;
    let address = machines[0].ip.parse()?;
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert(
        address,
        &cached_suppression_report("cached"),
        false,
        txn.as_mut(),
    )
    .await?;
    let mut input = suppression_input(machines[0].mac, BmcSuppressionSubsystem::SiteExplorer);
    input.source = BmcSuppressionSource::DpfProvisioning;
    db::bmc_suppression::upsert(txn.as_mut(), &input).await?;
    txn.commit().await?;
    let explorer = env.test_site_explorer(suppression_test_config(1));
    let queued = explorer
        .endpoint_exploration_service()
        .refresh_endpoint_report(address, env.api().instrumentation())
        .await?;
    assert!(queued.exploration_requested);
    let before = db::explored_endpoints::find_by_ips(&env.pool, vec![address]).await?;
    explorer.run_single_iteration().await?;
    assert!(
        explorer
            .endpoint_explorer()
            .explore_endpoint_calls
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        db::explored_endpoints::find_by_ips(&env.pool, vec![address]).await?,
        before
    );
    assert!(
        metrics.counter_delta(
            "carbide_site_explorer_dpf_explorations_deferred_total",
            &[("request", "periodic")],
        ) >= 1.0
    );
    let mut txn = env.pool.txn_begin().await?;
    db::bmc_suppression::delete(txn.as_mut(), machines[0].mac, input.subsystem, input.source)
        .await?;
    txn.commit().await?;
    explorer.insert_endpoints(vec![(address, EndpointExplorationReport::default())]);
    explorer.run_single_iteration().await?;
    assert_eq!(
        explorer
            .endpoint_explorer()
            .explore_endpoint_calls
            .lock()
            .unwrap()
            .len(),
        1
    );
    assert!(
        !db::explored_endpoints::find_by_ips(&env.pool, vec![address]).await?[0]
            .exploration_requested
    );
    Ok(())
}

#[sqlx_test]
async fn test_queued_refresh_survives_in_flight_exploration(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let mut machine = env.new_machine("02:00:00:00:10:32", "Vendor1");
    machine.discover_dhcp(env.api()).await?;
    let address = machine.ip.parse()?;
    let report = cached_suppression_report("cached");
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::insert(address, &report, false, txn.as_mut()).await?;
    txn.commit().await?;
    let explorer = Arc::new(env.test_site_explorer(suppression_test_config(1)));
    let mut input = suppression_input(machine.mac, BmcSuppressionSubsystem::SiteExplorer);
    input.source = BmcSuppressionSource::DpfProvisioning;

    // Success and failure persist reports through different database writes.
    for result in [
        Ok(report.clone()),
        Err(EndpointExplorationError::AvoidLockout),
    ] {
        explorer.insert_endpoint_results(vec![(address, result)]);
        let blocker = explorer.endpoint_explorer().block_next_exploration();
        let running_explorer = Arc::clone(&explorer);
        let in_flight = tokio::spawn(async move { running_explorer.run_single_iteration().await });
        blocker.wait_until_started().await;
        let mut txn = env.pool.txn_begin().await?;
        db::bmc_suppression::upsert(txn.as_mut(), &input).await?;
        txn.commit().await?;

        let queued = explorer
            .endpoint_exploration_service()
            .refresh_endpoint_report(address, env.api().instrumentation())
            .await?;
        assert!(queued.exploration_requested);
        blocker.release();
        in_flight.await??;
        explorer.run_single_iteration().await?;
        assert!(
            db::explored_endpoints::find_by_ips(&env.pool, vec![address]).await?[0]
                .exploration_requested
        );

        let mut txn = env.pool.txn_begin().await?;
        db::bmc_suppression::delete(txn.as_mut(), machine.mac, input.subsystem, input.source)
            .await?;
        txn.commit().await?;
        explorer.insert_endpoints(vec![(address, report.clone())]);
        explorer.run_single_iteration().await?;
        assert!(
            !db::explored_endpoints::find_by_ips(&env.pool, vec![address]).await?[0]
                .exploration_requested
        );
    }
    Ok(())
}
