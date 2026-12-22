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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use carbide_instrument::testing::{MetricsCapture, capture_logs_on_current_thread};
use carbide_site_explorer::config::SiteExplorerConfig;
use carbide_site_explorer::test_support::TestSiteExplorer;
use carbide_test_harness::network::segment::TestNetworkSegment;
use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::fixture_config::{
    DpuConfigExt as _, FixtureDefault as _, ManagedHostConfigExt as _,
};
use carbide_uuid::machine::{HostMachineId, MachineId, MachineInterfaceId, StableHostMachineId};
use carbide_uuid::rack::{RackId, RackProfileId};
use component_manager::TestMachineInfoProvider;
use db::db_read::PgPoolReader;
use db::test_support::postgres::{
    count_blocked_queries, wait_for_blocked_queries, wait_for_blocked_query,
};
use db::{ObjectFilter, TransactionVending as _};
use mac_address::MacAddress;
use model::expected_machine::{ExpectedMachineData, HostDpuPolicy};
use model::expected_rack::ExpectedRack;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{CURRENT_STATE_MODEL_VERSION, MachineInterfaceSnapshot, ManagedHostState};
use model::machine_boot_interface::{MachineBootInterface, MachineBootInterfaceTarget};
use model::network_segment::NetworkSegmentType;
use model::predicted_machine_interface::NewPredictedMachineInterface;
use model::rack::RackConfig;
use model::site_explorer::{
    Chassis, EndpointExplorationReport, EndpointType, ExploredManagedHost, PreingestionState,
};
use model::test_support::{DpuConfig, ManagedHostConfig};
use rpc::forge::forge_server::Forge;
use rpc::{DiscoveryData, DiscoveryInfo, MachineDiscoveryInfo};
use tonic::Request;

use super::machine_fixtures::{
    Env, ExploredHostFixture, TEST_MACHINE_INFO_RACK_PROFILE_ID, discover_bmc, expected_machine,
    explored_host_fixture, machine_creator, machine_creator_config, machine_creator_with_dpf,
    machine_creator_with_info_provider,
};

// Serializes tests that drain `admin_lock_admission` permits with tests that
// wait for several creations behind a database gate. Each can retain permits
// the other needs until `wait_for_blocked_queries` times out.
static ADMIN_LOCK_ADMISSION_TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn assert_no_machines_created(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let machines = db::machine::find(
        pool,
        ObjectFilter::<MachineId>::All,
        MachineSearchConfig {
            include_predicted_host: true,
            ..Default::default()
        },
    )
    .await?;

    assert_eq!(
        machines.len(),
        0,
        "expected no machine rows after machine-information preflight failure, got {machines:#?}"
    );
    Ok(())
}

#[sqlx_test]
async fn test_machine_creator_machine_info_errors_for_rack_without_profile(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let provider = Arc::new(TestMachineInfoProvider::default());
    let creator = machine_creator_with_info_provider(&env, provider.clone());
    let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());

    let mut txn = env.pool.txn_begin().await?;
    db::rack::create(txn.as_mut(), &rack_id, None, &RackConfig::default(), None).await?;
    txn.commit().await?;

    let managed_host =
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        });
    let mut fixture = explored_host_fixture(&env, &managed_host).await;

    let result = creator
        .create_managed_host(
            &fixture.host,
            &mut fixture.host_report,
            Some(&expected_machine(&managed_host)),
            &env.pool,
        )
        .await;

    let Err(error) = result else {
        return Err(std::io::Error::other("expected missing rack profile error").into());
    };

    assert!(error.to_string().contains("has no rack_profile_id"));
    assert_eq!(provider.call_count(), 0);
    assert_no_machines_created(&env.pool).await?;

    Ok(())
}

#[sqlx_test]
async fn test_machine_creator_machine_info_errors_for_unknown_profile(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let provider = Arc::new(TestMachineInfoProvider::default());
    let creator = machine_creator_with_info_provider(&env, provider.clone());
    let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());

    let mut txn = env.pool.txn_begin().await?;
    db::rack::create(
        txn.as_mut(),
        &rack_id,
        Some(&RackProfileId::new("Unknown")),
        &RackConfig::default(),
        None,
    )
    .await?;
    txn.commit().await?;

    let managed_host =
        ManagedHostConfig::default().with_expected_machine_data(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        });
    let mut fixture = explored_host_fixture(&env, &managed_host).await;

    let result = creator
        .create_managed_host(
            &fixture.host,
            &mut fixture.host_report,
            Some(&expected_machine(&managed_host)),
            &env.pool,
        )
        .await;

    let Err(error) = result else {
        return Err(std::io::Error::other("expected unknown rack profile error").into());
    };

    assert!(error.to_string().contains("is not configured"));
    assert_eq!(provider.call_count(), 0);
    assert_no_machines_created(&env.pool).await?;

    Ok(())
}

async fn dhcp_discover_dpu_oob_iface(
    api: &Api,
    segment: TestNetworkSegment,
    mac_address: MacAddress,
) {
    api.discover_dhcp(
        rpc::forge::DhcpDiscovery::builder(mac_address, segment.relay_address)
            .vendor_string("bluefield")
            .tonic_request(),
    )
    .await
    .expect("DPU OOB DHCP discovery should succeed");
}

#[sqlx_test]
async fn test_zero_dpu_rediscovery_after_stable_registration(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let _admission_test_guard = ADMIN_LOCK_ADMISSION_TEST_SERIAL.lock().await;
    let test_harness = TestHarness::builder(pool.clone())
        .with_sitewide_bmc_credentials()
        .build()
        .await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    let host_inband_segment = network_controller.create_host_inband_segment(&domain).await;
    let env = Env {
        pool,
        underlay_segment,
        test_harness,
    };
    let creator = machine_creator(&env, machine_creator_config());
    let mock_host = ManagedHostConfig {
        dpus: vec![],
        expected_machine_data: Some(ExpectedMachineData {
            dpu_policy: HostDpuPolicy::Ignore,
            ..Default::default()
        }),
        ..ManagedHostConfig::default()
    };
    let inband_mac = mock_host.dhcp_mac_address();
    let expected = expected_machine(&mock_host);
    let mut fixture = explored_host_fixture(&env, &mock_host).await;
    assert!(
        creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected),
                &env.pool,
            )
            .await?
    );
    let dhcp_response = env
        .api()
        .discover_dhcp(
            rpc::forge::DhcpDiscovery::builder(inband_mac, host_inband_segment.relay_address)
                .vendor_string("Bluefield")
                .tonic_request(),
        )
        .await?
        .into_inner();
    let predicted_id = dhcp_response.machine_id.expect("host prediction promoted");
    let stable_id = StableHostMachineId::try_from(model::machine::machine_id::from_hardware_info(
        &model::hardware_info::HardwareInfo::from(&mock_host),
    )?)?;
    let mut txn = env.pool.txn_begin().await?;
    db::machine::try_sync_stable_id_with_current_machine_id_for_host(
        txn.as_mut(),
        Some(predicted_id.try_into()?),
        &stable_id,
    )
    .await?;
    assert_eq!(
        db::machine_topology::find_machine_id_by_bmc_mac::<HostMachineId>(
            txn.as_mut(),
            mock_host.bmc_mac_address,
        )
        .await?,
        Some(stable_id.into()),
    );
    // Model an ingested host without boot metadata so rediscovery must persist reconciliation.
    sqlx::query("DELETE FROM machine_boot_interfaces WHERE machine_id = $1")
        .bind(stable_id)
        .execute(txn.as_mut())
        .await?;
    txn.commit().await?;

    assert!(
        !creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected),
                &env.pool,
            )
            .await?,
        "rediscovery must reuse the stable host",
    );
    assert!(
        db::machine_desired_boot_interface::get(&env.pool, &stable_id)
            .await?
            .is_none(),
        "repeated creation must leave the existing host's boot target to the reconciler"
    );
    let mut txn = env.pool.txn_begin().await?;
    let mut expected = expected;
    expected.data.serial_number = mock_host.serial.clone();
    db::expected_machine::create(txn.as_mut(), expected).await?;
    db::explored_endpoints::insert(
        fixture.host.host_bmc_ip,
        &fixture.host_report,
        false,
        txn.as_mut(),
    )
    .await?;
    db::explored_endpoints::set_preingestion_complete(fixture.host.host_bmc_ip, txn.as_mut())
        .await?;
    db::explored_endpoints::request_exploration_for_addresses(
        &[fixture.host.host_bmc_ip],
        txn.as_mut(),
    )
    .await?;
    txn.commit().await?;
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            create_machines: Arc::new(false.into()),
            explorations_per_run: 0,
            ..Default::default()
        },
    );
    explorer.insert_endpoint_result(fixture.host.host_bmc_ip, Ok(fixture.host_report.clone()));
    let permits = hold_every_admin_lock_admission_permit().await;
    tokio::time::timeout(Duration::from_secs(30), explorer.run_single_iteration())
        .await
        .expect("stable zero-DPU reconciliation must not wait for admin admission")?;
    drop(permits);
    let desired = db::machine_desired_boot_interface::get(&env.pool, &stable_id)
        .await?
        .expect("rediscovery should initialize the stable host's boot target");
    assert_eq!(
        desired.value,
        MachineBootInterfaceTarget::Pair(MachineBootInterface {
            mac_address: inband_mac,
            interface_id: "NIC.Embedded.1-1-1".to_string(),
        }),
    );
    let machines = db::machine::find(
        &env.pool,
        ObjectFilter::<MachineId>::All,
        MachineSearchConfig {
            include_predicted_host: true,
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0].id, stable_id.into());
    Ok(())
}

/// A reported MAC belonging to another BMC must prevent both creation and refresh,
/// whether ownership is still predicted or has already been promoted by DHCP.
#[sqlx_test]
async fn test_zero_dpu_rejects_interfaces_of_another_bmc(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let test_harness = TestHarness::builder(pool.clone()).build().await;
    let domain = test_harness.test_domain().await;
    let network_controller = test_harness.network_controller();
    let underlay_segment = network_controller.create_underlay_segment(&domain).await;
    let host_inband_segment = network_controller.create_host_inband_segment(&domain).await;
    let env = Env {
        pool,
        underlay_segment,
        test_harness,
    };
    let creator = machine_creator(&env, machine_creator_config());
    let owner = ManagedHostConfig::zero_dpu();
    let shared_mac = owner.non_dpu_macs[0];
    let mut owner_fixture = explored_host_fixture(&env, &owner).await;
    assert!(
        creator
            .create_managed_host(
                &owner_fixture.host,
                &mut owner_fixture.host_report,
                Some(&expected_machine(&owner)),
                &env.pool,
            )
            .await?
    );
    let owner_machine_id: HostMachineId =
        db::predicted_machine_interface::find_by_mac_address(&env.pool, shared_mac)
            .await?
            .expect("initial creation should predict the owner's NIC")
            .machine_id
            .try_into()?;

    let candidate = ManagedHostConfig::zero_dpu();
    let extra_mac = candidate.non_dpu_macs[0];
    let candidate = ManagedHostConfig {
        non_dpu_macs: vec![shared_mac, extra_mac],
        ..candidate
    };
    let mut candidate_fixture = explored_host_fixture(&env, &candidate).await;

    for (scenario, promote_interface) in [("pending prediction", false), ("leased interface", true)]
    {
        if promote_interface {
            env.api()
                .discover_dhcp(
                    rpc::forge::DhcpDiscovery::builder(
                        shared_mac,
                        host_inband_segment.relay_address,
                    )
                    .vendor_string("Bluefield")
                    .tonic_request(),
                )
                .await?;
        }

        // Missing boot metadata makes an accidental refresh of the owner observable.
        sqlx::query("DELETE FROM machine_boot_interfaces WHERE machine_id = $1")
            .bind(owner_machine_id)
            .execute(&env.pool)
            .await?;
        assert!(
            !creator
                .create_managed_host(
                    &candidate_fixture.host,
                    &mut candidate_fixture.host_report,
                    Some(&expected_machine(&candidate)),
                    &env.pool,
                )
                .await?,
            "{scenario}: the conflicting report must not create a host",
        );

        assert!(
            db::machine_desired_boot_interface::get(&env.pool, &owner_machine_id)
                .await?
                .is_none(),
            "{scenario}: the conflicting report must not refresh the owner's boot target",
        );
        assert!(
            db::predicted_machine_interface::find_by_mac_address(&env.pool, extra_mac)
                .await?
                .is_none(),
            "{scenario}: the conflicting report must not add its other NIC",
        );
        assert!(
            db::machine_topology::find_machine_id_by_bmc_mac::<HostMachineId>(
                &env.pool,
                candidate.bmc_mac_address,
            )
            .await?
            .is_none(),
            "{scenario}: the conflicting BMC must remain unassociated",
        );
    }

    Ok(())
}

#[sqlx_test]
async fn test_mi_attach_dpu_if_mi_exists_during_machine_creation(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());

    let mock_host = ManagedHostConfig::default();
    let mock_dpu = mock_host.dpus.first().unwrap();

    // Create MI now.
    dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, mock_dpu.oob_mac_address).await;

    let mut fixture = explored_host_fixture(&env, &mock_host).await;

    // Machine interface should not have any machine id associated with it right now.
    let mi =
        db::machine_interface::find_by_mac_address(&env.pool, mock_dpu.oob_mac_address).await?;
    assert!(mi[0].attached_dpu_machine_id.is_none());
    assert!(mi[0].machine_id.is_none());

    assert!(
        creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected_machine(&mock_host)),
                &env.pool,
            )
            .await?
    );

    // At this point, create_managed_host must have updated the associated machine id in
    // machine_interfaces table.
    let mi =
        db::machine_interface::find_by_mac_address(&env.pool, mock_dpu.oob_mac_address).await?;
    assert!(mi[0].attached_dpu_machine_id.is_some());
    assert!(mi[0].machine_id.is_some());

    Ok(())
}

#[sqlx_test]
async fn test_dpu_interface_predictions_apply_when_dhcp_follows_machine_creation(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());
    let mock_host = ManagedHostConfig::default();
    let mock_dpu = mock_host.dpus.first().unwrap();
    let mut fixture = explored_host_fixture(&env, &mock_host).await;
    let dpu_machine_id = fixture.dpu_machine_ids[&0];

    // The DPU machine exists before its first DHCP request, so there is no real interface yet.
    let mi = db::machine_interface::find_by_machine_ids(&env.pool, &[dpu_machine_id]).await?;
    assert!(mi.is_empty());

    assert!(
        creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected_machine(&mock_host)),
                &env.pool,
            )
            .await?
    );

    // Site Explorer cannot associate an interface that does not exist yet, but it must leave a
    // trusted MAC claim for DHCP to promote without waiting for another exploration sweep.
    let machine = db::machine::find_one(
        &env.pool,
        &dpu_machine_id,
        MachineSearchConfig {
            include_dpus: true,
            ..MachineSearchConfig::default()
        },
    )
    .await?;
    assert!(machine.is_some());

    let mi = db::machine_interface::find_by_machine_ids(&env.pool, &[dpu_machine_id]).await?;
    assert!(mi.is_empty());
    let prediction =
        db::predicted_machine_interface::find_by_mac_address(&env.pool, mock_dpu.oob_mac_address)
            .await?
            .expect("DPU OOB prediction should exist");
    assert_eq!(prediction.machine_id, dpu_machine_id.into());
    assert_eq!(
        prediction.expected_network_segment_type,
        model::network_segment::NetworkSegmentType::Underlay
    );
    assert!(prediction.primary_interface);

    // DHCP must consume the trusted prediction and create an already-owned interface.
    dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, mock_dpu.oob_mac_address).await;

    let interfaces =
        db::machine_interface::find_by_mac_address(&env.pool, mock_dpu.oob_mac_address).await?;
    let [interface] = interfaces.as_slice() else {
        panic!("expected one promoted DPU OOB interface, got {interfaces:#?}");
    };
    assert_eq!(interface.machine_id, Some(dpu_machine_id.into()));
    assert_eq!(interface.attached_dpu_machine_id, Some(dpu_machine_id));
    assert!(interface.primary_interface);
    assert!(
        db::predicted_machine_interface::find_by_mac_address(&env.pool, mock_dpu.oob_mac_address,)
            .await?
            .is_none()
    );

    let topologies =
        db::machine_topology::find_by_machine_ids(&env.pool, &[dpu_machine_id]).await?;
    let topology = &topologies[&dpu_machine_id][0];
    let discovery_info = DiscoveryInfo::try_from(topology.topology().discovery_data.info.clone())?;
    let interface_id = interface.id;

    let response = env
        .api()
        .discover_machine(Request::new(MachineDiscoveryInfo {
            machine_interface_id: Some(interface_id),
            discovery_data: Some(DiscoveryData::Info(discovery_info)),
            create_machine: true,
            ..Default::default()
        }))
        .await?
        .into_inner();
    assert_eq!(response.machine_id, Some(dpu_machine_id.into()));

    Ok(())
}

#[sqlx_test]
async fn test_dpu_interface_predictions_apply_when_dhcp_follows_multi_dpu_machine_creation(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const NUM_DPUS: usize = 2;

    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());
    let mock_host = ManagedHostConfig::default().with_dpu_count(NUM_DPUS);
    let mut fixture = explored_host_fixture(&env, &mock_host).await;

    assert!(
        creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected_machine(&mock_host)),
                &env.pool,
            )
            .await?
    );

    for dpu in &mock_host.dpus {
        dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, dpu.oob_mac_address).await;
    }

    for (dpu_index, dpu) in mock_host.dpus.iter().enumerate() {
        let dpu_index = dpu_index.try_into().expect("DPU index should fit into u8");
        let interfaces =
            db::machine_interface::find_by_mac_address(&env.pool, dpu.oob_mac_address).await?;
        assert_eq!(interfaces.len(), 1);
        assert_eq!(
            interfaces[0].machine_id,
            Some(fixture.dpu_machine_ids[&dpu_index].into())
        );
        assert_eq!(
            interfaces[0].attached_dpu_machine_id,
            Some(fixture.dpu_machine_ids[&dpu_index])
        );
    }

    Ok(())
}

/// Creating a multi-DPU host takes the admin segment locks in the allocators'
/// mode, before it writes a row: another shared holder lets the creation
/// through, an exclusive holder makes it wait. The admin address reconcile
/// that follows the commit leaves one addressed primary and addressless
/// dormant links either way.
#[sqlx_test]
async fn test_machine_creator_takes_admin_segment_locks_in_allocation_mode(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const NUM_DPUS: usize = 2;

    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());

    // A shared holder (another IPv4 allocator) does not delay creation.
    let shared_host = ManagedHostConfig::default().with_dpu_count(NUM_DPUS);
    let mut fixture = explored_host_fixture(&env, &shared_host).await;
    let mut gate = env.pool.txn_begin().await?;
    let admin_segment_ids =
        db::network_segment::list_segment_ids(gate.as_mut(), Some(NetworkSegmentType::Admin))
            .await?;
    db::machine_interface::lock_network_segments_shared(gate.as_mut(), &admin_segment_ids).await?;
    let created = tokio::time::timeout(
        Duration::from_secs(30),
        creator.create_managed_host(
            &fixture.host,
            &mut fixture.host_report,
            Some(&expected_machine(&shared_host)),
            &env.pool,
        ),
    )
    .await
    .expect("creation must not wait on a shared admin segment holder")?;
    assert!(created);
    gate.rollback().await?;
    assert_host_links_reconciled(&env.pool, &shared_host, NUM_DPUS).await?;

    // An exclusive holder makes creation wait for the segments, then it completes.
    let gated_host = ManagedHostConfig::default().with_dpu_count(NUM_DPUS);
    let mut fixture = explored_host_fixture(&env, &gated_host).await;
    let mut gate = env.pool.txn_begin().await?;
    db::machine_interface::lock_all_admin_segments(gate.as_mut()).await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await?;
    let expected = expected_machine(&gated_host);
    let creation = creator.create_managed_host(
        &fixture.host,
        &mut fixture.host_report,
        Some(&expected),
        &env.pool,
    );
    tokio::pin!(creation);
    let mut observer = PgPoolReader::from(env.pool.clone());
    let creation_pid = tokio::select! {
        result = &mut creation => {
            panic!("creation finished while the admin segments were held exclusively: {result:?}")
        }
        blocked = wait_for_blocked_query(&mut observer, gate_pid, "pg_advisory_xact_lock_shared(") => blocked,
    };
    // The request is shared and precedes the first row write: Postgres
    // assigns a transaction id on the first write, and no host link exists.
    let (wrote_nothing, pending_mode): (bool, String) = sqlx::query_as(
        "SELECT activity.backend_xid IS NULL, lock.mode \
         FROM pg_stat_activity activity \
         JOIN pg_locks lock ON lock.pid = activity.pid \
         WHERE activity.pid = $1 AND lock.locktype = 'advisory' AND NOT lock.granted",
    )
    .bind(creation_pid)
    .fetch_one(&env.pool)
    .await?;
    assert!(
        wrote_nothing,
        "the lock request must precede the first row write"
    );
    assert_eq!(pending_mode, "ShareLock");
    assert!(host_links(&env.pool, &gated_host).await?.is_empty());
    gate.rollback().await?;
    assert!(creation.await?);
    assert_host_links_reconciled(&env.pool, &gated_host, NUM_DPUS).await?;

    Ok(())
}

/// A zero-DPU host allocates no admin address, so its creation takes no admin segment lock and
/// completes while an exclusive holder has them. A preleased MAC-only declaration retains
/// ExpectedMachine networking attribution so the final creation step cannot erase an actual
/// explicit choice.
#[sqlx_test]
async fn test_zero_dpu_host_creation_does_not_wait_on_admin_segment_locks(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());
    // Add capacity for HostInband after the fixture's Underlay and Admin segments consume the default pools.
    db::resource_pool::populate(
        &env.api().common_pools().ethernet.pool_vlan_id,
        &mut *env.pool.acquire().await?,
        vec![3],
        true,
    )
    .await?;
    db::resource_pool::populate(
        &env.api().common_pools().ethernet.pool_vni,
        &mut *env.pool.acquire().await?,
        vec![10003],
        true,
    )
    .await?;
    // Prelease one declared NIC without a report ID so ownership, rather than report selection, establishes networking intent.
    let domain = env.test_harness.test_domain().await;
    let host_inband_segment = env
        .test_harness
        .network_controller()
        .create_host_inband_segment(&domain)
        .await;
    let declared_mac = MacAddress::new([2, 0, 0, 0, 0xfa, 1]);
    let lease = env
        .api()
        .discover_dhcp(
            rpc::forge::DhcpDiscovery::builder(declared_mac, host_inband_segment.relay_address)
                .tonic_request(),
        )
        .await?
        .into_inner();
    let interface_id = lease.machine_interface_id.expect("preleased NIC");
    let host = ManagedHostConfig {
        dpus: vec![],
        non_dpu_macs: vec![declared_mac],
        ..ManagedHostConfig::default()
    }
    .with_expected_machine_data(ExpectedMachineData {
        dpu_policy: HostDpuPolicy::Ignore,
        interfaces: vec![model::expected_machine::ExpectedInterface {
            mac_address: Some(declared_mac), // Select this owned NIC explicitly for networking.
            primary: Some(true),
            ..Default::default()
        }],
        ..Default::default()
    });
    let mut fixture = explored_host_fixture(&env, &host).await;
    // Remove only the declared NIC's report ID to exercise adoption from its MAC-only declaration.
    for interface in fixture
        .host_report
        .systems
        .iter_mut()
        .flat_map(|system| &mut system.ethernet_interfaces)
    {
        if interface.mac_address == Some(declared_mac) {
            interface.id = None;
        }
    }
    assert!(
        fixture
            .host_report
            .find_interface_id_for_mac(declared_mac)
            .is_none()
    );

    // Create under the existing Admin-segment gate to retain the zero-DPU lock guarantee.
    let mut gate = env.pool.txn_begin().await?;
    db::machine_interface::lock_all_admin_segments(gate.as_mut()).await?;
    // Allow for database work under CI contention. The gate stays held until
    // creation completes, so taking an admin segment lock still times out.
    let created = tokio::time::timeout(
        Duration::from_secs(120),
        creator.create_managed_host(
            &fixture.host,
            &mut fixture.host_report,
            Some(&expected_machine(&host)),
            &env.pool,
        ),
    )
    .await
    .expect("zero-DPU creation must not wait on the admin segment locks")?;
    assert!(created);
    gate.rollback().await?;

    // Reload the adopted NIC and host so final creation cannot hide an attribution overwrite in its return value.
    let mut read = env.pool.txn_begin().await?;
    let primary = db::machine_interface::find_one(read.as_mut(), interface_id).await?;
    assert!(primary.primary_interface);
    assert!(primary.attached_dpu_machine_id.is_none());
    let machine_id = primary.machine_id.expect("adopted NIC host");
    let created_host = db::machine::find_one(
        read.as_mut(),
        &machine_id,
        MachineSearchConfig {
            include_predicted_host: true,
            ..Default::default()
        },
    )
    .await?
    .expect("created predicted host");
    let selection = created_host
        .config
        .primary_interface_selection
        .expect("declared networking decision");
    assert_eq!(
        selection.source,
        model::machine_boot_interface::InterfaceSelectionSource::ExpectedMachine
    );
    assert!(selection.updated_at.is_some());
    read.commit().await?;

    Ok(())
}

/// Repeated creation leaves existing DPU interfaces unchanged. The independent reconciler restores
/// OOB ownership without waiting on admin segment locks when the host's admin addresses already
/// satisfy their invariant. Fresh reported IDs initialize an absent desired target directly,
/// avoiding an unnecessary pending boot generation.
#[sqlx_test]
async fn test_existing_dpu_host_is_left_to_the_reconciler(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const NUM_DPUS: usize = 2;

    let env = Env::new(pool).await;
    let host = ManagedHostConfig::default().with_dpu_count(NUM_DPUS);
    let (_, mut fixtures) =
        ingest_hosts_then_disable_creation(&env, std::slice::from_ref(&host)).await?;
    // Enable BMC-scoped publication after legacy ingestion so bulk ID writes cannot mask ordering.
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            bf4_host_pf_alignment_enabled: true,
            explorations_per_run: 0,
            create_machines: Arc::new(false.into()),
            ..Default::default()
        },
    );
    let fixture = &mut fixtures[0];
    let oob_mac = host.dpus[0].oob_mac_address;
    dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, oob_mac).await;
    unlink_machine_interface(&env.pool, oob_mac).await?;
    assert_host_links_reconciled(&env.pool, &host, NUM_DPUS).await?;

    // Model a stable predecessor host without desired metadata while a fresh report changes its owned NIC's ID.
    let primary = host_links(&env.pool, &host)
        .await?
        .into_iter()
        .find(|interface| interface.primary_interface)
        .expect("host primary");
    let predicted_id = primary.machine_id.expect("host owner");
    let stable_id = StableHostMachineId::try_from(model::machine::machine_id::from_hardware_info(
        &model::hardware_info::HardwareInfo::from(&host),
    )?)?;
    let host_id: HostMachineId = stable_id.into();
    let fresh_id = "NIC.Refreshed.Primary";
    let previous_id = fixture
        .host_report
        .find_interface_id_for_mac(primary.mac_address)
        .expect("reported primary ID")
        .to_string();
    assert_ne!(previous_id, fresh_id);
    fixture
        .host_report
        .systems
        .iter_mut()
        .flat_map(|system| &mut system.ethernet_interfaces)
        .find(|interface| interface.mac_address == Some(primary.mac_address))
        .expect("reported primary NIC")
        .id = Some(fresh_id.to_string());
    explorer.insert_endpoints(vec![(
        fixture.host.host_bmc_ip,
        fixture.host_report.clone(),
    )]);
    let mut setup = env.pool.txn_begin().await?;
    // Seed the report's original ID to model the predecessor's captured interface.
    db::machine_interface::set_boot_interface_id(primary.mac_address, &previous_id, setup.as_mut())
        .await?;
    db::machine::try_sync_stable_id_with_current_machine_id_for_host(
        setup.as_mut(),
        Some(predicted_id.try_into()?),
        &stable_id,
    )
    .await?;
    db::machine::update_state(
        setup.as_mut(),
        &host_id,
        &model::machine::ManagedHostState::Ready,
    )
    .await?;
    sqlx::query("DELETE FROM machine_boot_interfaces WHERE machine_id = $1")
        .bind(host_id)
        .execute(setup.as_mut())
        .await?;
    setup.commit().await?;

    // Reload the seeded ID before reconciliation to prove the stale value is persisted.
    assert_eq!(
        db::machine_interface::find_one(&env.pool, primary.id)
            .await?
            .boot_interface_id,
        Some(previous_id)
    );

    // Hold Admin segment locks while repeated creation leaves existing OOB ownership and desired intent untouched.
    let mut gate = env.pool.txn_begin().await?;
    db::machine_interface::lock_all_admin_segments(gate.as_mut()).await?;
    let creator = machine_creator(&env, machine_creator_config());
    let created = tokio::time::timeout(
        Duration::from_secs(30),
        creator.create_managed_host(
            &fixture.host,
            &mut fixture.host_report,
            Some(&expected_machine(&host)),
            &env.pool,
        ),
    )
    .await
    .expect("repeated creation must not wait on the admin segment locks")?;
    assert!(!created);
    assert_eq!(
        interface_machine_id(&env.pool, oob_mac).await?,
        None,
        "the creator must leave existing DPU interfaces to the reconciler"
    );

    // Probe and reconcile with those locks still held, publishing fresh IDs before initializing desired intent.
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(
        &[fixture.host.host_bmc_ip],
        txn.as_mut(),
    )
    .await?;
    txn.commit().await?;
    tokio::time::timeout(Duration::from_secs(30), explorer.run_single_iteration())
        .await
        .expect("a reconciled host must not wait on the admin segment locks")?;
    assert_eq!(
        interface_machine_id(&env.pool, oob_mac).await?,
        Some(fixture.dpu_machine_ids[&0].into())
    );
    gate.rollback().await?;

    // Reload the host after the full dispatch to distinguish direct initialization from an obsolete-ID replacement.
    let refreshed = db::machine::find_one(&env.pool, &host_id, MachineSearchConfig::default())
        .await?
        .expect("reconciled host");
    let desired = refreshed
        .config
        .desired_boot_interface
        .as_ref()
        .expect("initialized desired intent");
    assert_eq!(desired.value.mac_address(), primary.mac_address);
    assert_eq!(desired.value.interface_id(), Some(fresh_id));
    assert_eq!(desired.version.version_nr(), 1);
    let verified = refreshed
        .status
        .boot_interface_status_observation
        .as_ref()
        .expect("assumed baseline");
    assert!(verified.assumed);
    assert_eq!(verified.config_version, desired.version);
    assert!(refreshed.pending_boot_interface_config_version().is_none());

    Ok(())
}

/// OOB reconciliation commits independently of a failed admin address pass.
/// A host without a primary interface is a permanent error: count it without
/// scheduling an exploration that cannot fix it.
#[sqlx_test]
async fn test_host_reconciler_counts_a_failed_admin_address_reconcile(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const NUM_DPUS: usize = 2;

    let env = Env::new(pool).await;
    let host = ManagedHostConfig::default().with_dpu_count(NUM_DPUS);
    let (explorer, fixtures) =
        ingest_hosts_then_disable_creation(&env, std::slice::from_ref(&host)).await?;
    let fixture = &fixtures[0];
    let oob_mac = host.dpus[0].oob_mac_address;
    dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, oob_mac).await;
    unlink_machine_interface(&env.pool, oob_mac).await?;
    let links = host_links(&env.pool, &host).await?;
    let primary = links
        .iter()
        .find(|link| link.primary_interface)
        .expect("one host link is the primary");
    let host_bmc_ip = fixture.host.host_bmc_ip;
    let mut txn = env.pool.txn_begin().await?;
    db::machine_interface::set_primary_interface(&primary.id, false, txn.as_mut()).await?;
    db::explored_endpoints::request_exploration_for_addresses(&[host_bmc_ip], txn.as_mut()).await?;
    txn.commit().await?;

    let metrics = MetricsCapture::for_registry(env.test_harness.test_meter.registry());
    explorer.run_single_iteration().await?;
    assert_eq!(
        interface_machine_id(&env.pool, oob_mac).await?,
        Some(fixture.dpu_machine_ids[&0].into()),
        "the OOB ownership transaction must survive a failed admin address pass"
    );
    assert_eq!(
        metrics.counter_delta(
            "carbide_site_explorer_host_admin_address_reconcile_failures_total",
            &[]
        ),
        1.0
    );
    assert_eq!(
        metrics.counter_delta(
            "carbide_host_reconciliation_failures_total",
            &[("phase", "explored_hosts")]
        ),
        0.0,
        "admin address failures use their own counter"
    );
    assert!(
        !exploration_requested(&env.pool, host_bmc_ip).await?,
        "a reconcile failure that a retry cannot fix must not flag the host BMC for exploration"
    );

    Ok(())
}

/// Zero-DPU reconciliation must reject persisted DPU attachments, whether the
/// report matched a DPU host or temporarily omitted its DPU inventory.
#[sqlx_test]
async fn test_zero_dpu_reconciliation_checks_persisted_dpu_attachments(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let host = ManagedHostConfig::default();
    let (explorer, fixtures) =
        ingest_hosts_then_disable_creation(&env, std::slice::from_ref(&host)).await?;
    let fixture = &fixtures[0];
    let original_links = host_links(&env.pool, &host).await?;
    let [original_link] = original_links.as_slice() else {
        panic!("the fixture has one DPU-backed host interface")
    };
    for (scenario, omit_dpu_inventory, suffix) in [
        ("complete DPU inventory", false, 0x93),
        ("missing DPU inventory", true, 0x94),
    ] {
        let additional_mac = MacAddress::new([0x02, 0, 0, 0, 0, suffix]);
        let mut report = fixture.host_report.clone();
        if omit_dpu_inventory {
            report.chassis.clear();
            for system in &mut report.systems {
                system.pcie_devices.clear();
            }
        }
        report.systems[0].ethernet_interfaces = vec![
            model::site_explorer::EthernetInterface {
                mac_address: Some(original_link.mac_address),
                id: original_link.boot_interface_id.clone(),
                ..Default::default()
            },
            model::site_explorer::EthernetInterface {
                mac_address: Some(additional_mac),
                id: Some("NIC.Additional.1".to_string()),
                ..Default::default()
            },
        ];
        explorer.insert_endpoint_result(fixture.host.host_bmc_ip, Ok(report));
        let mut txn = env.pool.txn_begin().await?;
        db::explored_endpoints::request_exploration_for_addresses(
            &[fixture.host.host_bmc_ip],
            txn.as_mut(),
        )
        .await?;
        txn.commit().await?;

        let identified = explorer.run_single_iteration().await?;
        let observed_dpu_count = identified
            .iter()
            .find(|(host, _)| host.host_bmc_ip == fixture.host.host_bmc_ip)
            .map_or(0, |(host, _)| host.dpus.len());
        assert_eq!(
            observed_dpu_count,
            usize::from(!omit_dpu_inventory),
            "{scenario}"
        );
        assert!(
            db::predicted_machine_interface::find_by_mac_address(&env.pool, additional_mac)
                .await?
                .is_none(),
            "{scenario}: a DPU-backed host must not adopt zero-DPU interface predictions"
        );
        let link = db::machine_interface::find_one(&env.pool, original_link.id).await?;
        assert_eq!(link.machine_id, original_link.machine_id, "{scenario}");
        assert_eq!(
            link.attached_dpu_machine_id, original_link.attached_dpu_machine_id,
            "{scenario}"
        );
        assert_eq!(
            link.primary_interface, original_link.primary_interface,
            "{scenario}"
        );
        assert_eq!(link.addresses, original_link.addresses, "{scenario}");
    }
    Ok(())
}

/// Whether the explored endpoint at `address` is flagged for exploration.
async fn exploration_requested(
    pool: &PgPool,
    address: IpAddr,
) -> Result<bool, Box<dyn std::error::Error>> {
    Ok(sqlx::query_scalar(
        "SELECT exploration_requested FROM explored_endpoints WHERE address = $1",
    )
    .bind(address)
    .fetch_one(pool)
    .await?)
}

/// The host-side links of every DPU of `host`.
async fn host_links(
    pool: &PgPool,
    host: &ManagedHostConfig,
) -> Result<Vec<MachineInterfaceSnapshot>, Box<dyn std::error::Error>> {
    let mut host_links = Vec::new();
    for dpu in &host.dpus {
        host_links
            .extend(db::machine_interface::find_by_mac_address(pool, dpu.host_mac_address).await?);
    }
    Ok(host_links)
}

/// Every DPU of `host` has a host-side link, exactly one of them is the
/// addressed primary, and the others hold no address.
async fn assert_host_links_reconciled(
    pool: &PgPool,
    host: &ManagedHostConfig,
    dpu_count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let host_links = host_links(pool, host).await?;
    assert_eq!(host_links.len(), dpu_count);
    assert!(host_links.iter().all(|link| link.machine_id.is_some()));
    let (primary, dormant): (Vec<_>, Vec<_>) =
        host_links.iter().partition(|link| link.primary_interface);
    assert_eq!(primary.len(), 1);
    assert!(!primary[0].addresses.is_empty());
    assert_eq!(dormant.len(), dpu_count - 1);
    assert!(dormant.iter().all(|link| link.addresses.is_empty()));
    Ok(())
}

/// Host reconciliation skips an ingested host unless its host or DPU BMC was
/// explored this run, or a BMC lost its machine. OOB ownership witnesses the
/// independent reconciler transaction.
#[sqlx_test]
async fn test_site_explorer_skips_ingested_hosts_not_explored_this_run(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let hosts = [ManagedHostConfig::default(), ManagedHostConfig::default()].map(|host| {
        let serial_number = host.serial.clone();
        host.with_expected_machine_data(ExpectedMachineData {
            serial_number,
            ..Default::default()
        })
    });
    let [host_a, host_b] = &hosts;
    let oob_mac_a = host_a.get_and_assert_single_dpu().oob_mac_address;
    let oob_mac_b = host_b.get_and_assert_single_dpu().oob_mac_address;

    let mut fixtures = Vec::new();
    for host in &hosts {
        // The OOB interface exists before creation, so creation links it.
        let dpu = host.get_and_assert_single_dpu();
        dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, dpu.oob_mac_address).await;
        fixtures.push(explored_host_fixture(&env, host).await);
    }

    let mut endpoints = Vec::new();
    let mut txn = env.pool.txn_begin().await?;
    for (host, fixture) in hosts.iter().zip(&fixtures) {
        db::expected_machine::create(txn.as_mut(), expected_machine(host)).await?;
        endpoints.push((fixture.host.host_bmc_ip, fixture.host_report.clone()));
        for dpu in &fixture.host.dpus {
            endpoints.push((dpu.bmc_ip, (*dpu.report).clone()));
        }
    }
    for (ip, report) in &endpoints {
        db::explored_endpoints::insert(*ip, report, false, txn.as_mut()).await?;
        db::explored_endpoints::set_preingestion_complete(*ip, txn.as_mut()).await?;
    }
    txn.commit().await?;

    // Nothing is explored unless requested, so `explored_this_run` holds
    // exactly the requested hosts.
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            create_machines: Arc::new(true.into()),
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);

    // Neither host has a machine yet, so both enter the transaction.
    explorer.run_single_iteration().await?;
    assert!(interface_machine_id(&env.pool, oob_mac_a).await?.is_some());
    assert!(interface_machine_id(&env.pool, oob_mac_b).await?.is_some());

    unlink_machine_interface(&env.pool, oob_mac_a).await?;
    unlink_machine_interface(&env.pool, oob_mac_b).await?;
    let host_a_bmc_ip = fixtures[0].host.host_bmc_ip;
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(&[host_a_bmc_ip], txn.as_mut())
        .await?;
    txn.commit().await?;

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
        vec![host_a_bmc_ip],
        "only the requested host BMC must be explored"
    );
    assert!(
        interface_machine_id(&env.pool, oob_mac_a).await?.is_some(),
        "a host explored this run must enter the reconciler transaction"
    );
    assert!(
        interface_machine_id(&env.pool, oob_mac_b).await?.is_none(),
        "a host with every BMC linked to a machine and not explored this run must be skipped"
    );

    // A BMC without a machine readmits the host without an exploration.
    unlink_machine_interface(
        &env.pool,
        host_b.get_and_assert_single_dpu().bmc_mac_address,
    )
    .await?;
    explorer.run_single_iteration().await?;
    assert!(
        interface_machine_id(&env.pool, oob_mac_b).await?.is_some(),
        "a host whose DPU BMC lost its machine must enter the transaction unexplored"
    );

    Ok(())
}

/// With `create_machines` off, an ingested host explored this run still has
/// its admin addresses reconciled, so the exploration a failed reconcile
/// requested on the host's BMC endpoint makes the repair it left: the admin
/// address moves from the dormant link back to the primary and the host's
/// network config version advances. An ingested host not explored this run
/// is left as it is.
#[sqlx_test]
async fn test_explored_host_admin_addresses_are_reconciled_without_create_machines(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const NUM_DPUS: usize = 2;

    let env = Env::new(pool).await;
    let hosts = [ManagedHostConfig::default(), ManagedHostConfig::default()]
        .map(|host| host.with_dpu_count(NUM_DPUS));
    let (explorer, fixtures) = ingest_hosts_then_disable_creation(&env, &hosts).await?;

    // Leave both hosts as a failed reconcile does, with the admin address on
    // the dormant link, and flag only the first host's BMC as it does.
    let mut pending = Vec::new();
    for host in &hosts {
        pending.push(leave_admin_address_on_dormant_link(&env.pool, host).await?);
    }
    let Ok([requested, unexplored]) = <[_; 2]>::try_from(pending) else {
        panic!("two hosts were left needing a repair")
    };
    let requested_bmc_ip = fixtures[0].host.host_bmc_ip;
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(&[requested_bmc_ip], txn.as_mut())
        .await?;
    txn.commit().await?;

    let metrics = MetricsCapture::for_registry(env.test_harness.test_meter.registry());
    explorer.run_single_iteration().await?;
    assert_eq!(
        metrics.counter_delta(
            "carbide_site_explorer_host_admin_address_reconcile_failures_total",
            &[]
        ),
        0.0
    );
    assert!(
        !exploration_requested(&env.pool, requested_bmc_ip).await?,
        "the exploration consumes the request"
    );

    let dormant = db::machine_interface::find_one(&env.pool, requested.dormant_link_id).await?;
    assert!(dormant.addresses.is_empty(), "{dormant:?}");
    assert_host_links_reconciled(&env.pool, &hosts[0], NUM_DPUS).await?;
    assert_eq!(
        network_config_version(&env.pool, &requested.host_machine_id).await?,
        requested.version_before + 1,
        "the repaired admin config is republished"
    );

    let dormant = db::machine_interface::find_one(&env.pool, unexplored.dormant_link_id).await?;
    assert_eq!(dormant.addresses, vec![unexplored.admin_ip], "{dormant:?}");
    assert_eq!(
        network_config_version(&env.pool, &unexplored.host_machine_id).await?,
        unexplored.version_before,
        "a host not explored this run is not reconciled"
    );

    Ok(())
}

/// Creation policy cannot gate OOB ownership or admin address reconciliation for an existing host.
/// A DPU-only probe also notifies the owning host. Cached or unsuccessfully reprobed BMC identity
/// must not adopt a replacement IP owner or prevent unrelated OOB and Admin repairs from
/// committing. A successful DPU-only probe can associate the same replacement interface.
#[sqlx_test]
async fn test_host_reconciliation_is_independent_of_creation_policy(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    for (scenario_index, (scenario, creation_enabled, remove_expected, probe_dpu, probe_fails)) in [
        // A cached DPU report must not associate its former BMC IP's replacement owner while creation is disabled.
        ("cached BMC identity", false, false, false, false),
        // An attempted but failed DPU probe must not strengthen the same cached report into BMC association authority.
        ("failed BMC reprobe", false, false, true, true),
        // A fresh DPU-only observation must associate the same otherwise eligible replacement BMC.
        ("fresh BMC identity", false, false, true, false),
        // A successful DPU-only probe still reaches the existing host when its declaration no longer exists.
        ("expected machine removed", true, true, true, false),
    ]
    .into_iter()
    .enumerate()
    {
        let host = ingestible_host(ExpectedMachineData::default()).with_dpu_count(2);
        for dpu in &host.dpus {
            dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, dpu.oob_mac_address).await;
        }
        let creation = Arc::new(AtomicBool::new(true));
        let explorer = super::env::test_site_explorer(
            &env.test_harness,
            SiteExplorerConfig {
                bf4_host_pf_alignment_enabled: true, // Exercise BMC adoption in each row.
                explorations_per_run: 0,
                create_machines: creation.clone(),
                ..Default::default()
            },
        );
        let (fixtures, endpoints) =
            register_ingestible_hosts(&env, std::slice::from_ref(&host)).await?;
        let fixture = &fixtures[0];
        explorer.insert_endpoints(endpoints);
        explorer.run_single_iteration().await?;
        let pending = leave_admin_address_on_dormant_link(&env.pool, &host).await?;
        let unrecorded_bmc = if !creation_enabled {
            // Recreate API-first absence of recorded BMC identity while retaining the original cached report.
            let bmc = db::machine_interface::find_by_ip(&env.pool, fixture.host.dpus[0].bmc_ip)
                .await?
                .expect("DPU BMC lease");
            let mut setup = env.pool.txn_begin().await?;
            sqlx::query("UPDATE machine_topologies SET topology = jsonb_set(topology, '{bmc_info}', '{}'::jsonb) WHERE machine_id = $1")
                .bind(bmc.machine_id.expect("DPU BMC owner")).execute(setup.as_mut()).await?;
            sqlx::query("UPDATE machine_interfaces SET machine_id = NULL, association_type = 'None' WHERE id = $1")
                .bind(bmc.id).execute(setup.as_mut()).await?;
            setup.commit().await?;

            // Move the report's IP to another unowned interface before Explorer builds its next interface index.
            let scenario_index = u8::try_from(scenario_index).expect("small scenario table");
            let replacement = env
                .api()
                .discover_dhcp(
                    rpc::forge::DhcpDiscovery::builder(
                        MacAddress::new([2, 0, 0xfe, 0x91, 0, scenario_index]),
                        env.underlay_segment.relay_address,
                    )
                    .tonic_request(),
                )
                .await?
                .into_inner();
            let replacement_id = replacement
                .machine_interface_id
                .expect("replacement BMC interface");
            let IpAddr::V4(original_ip) = fixture.host.dpus[0].bmc_ip else {
                panic!("IPv4 BMC fixture")
            };
            let [a, b, c, _] = original_ip.octets();
            let spare_ip = std::net::Ipv4Addr::new(a, b, c, 200 + scenario_index);
            env.api()
                .assign_static_address(Request::new(rpc::forge::AssignStaticAddressRequest {
                    interface_id: Some(bmc.id),
                    ip_address: spare_ip.to_string(),
                }))
                .await?;
            env.api()
                .assign_static_address(Request::new(rpc::forge::AssignStaticAddressRequest {
                    interface_id: Some(replacement_id),
                    ip_address: original_ip.to_string(),
                }))
                .await?;
            Some(replacement_id)
        } else {
            None
        };
        for dpu in &host.dpus {
            unlink_machine_interface(&env.pool, dpu.oob_mac_address).await?;
        }
        let probe_ip = if probe_dpu {
            fixture.host.dpus[0].bmc_ip
        } else {
            fixture.host.host_bmc_ip
        };
        if probe_fails {
            // A failed probe retains cached facts but must not count as a successfully refreshed report.
            explorer.insert_endpoint_result(
                probe_ip,
                Err(
                    model::site_explorer::EndpointExplorationError::ConnectionRefused {
                        details: "replacement BMC is unavailable".to_string(),
                    },
                ),
            );
        }
        creation.store(creation_enabled, Ordering::Relaxed);
        let mut txn = env.pool.txn_begin().await?;
        if remove_expected {
            db::expected_machine::delete_by_mac(txn.as_mut(), host.bmc_mac_address).await?;
        }
        db::explored_endpoints::request_exploration_for_addresses(&[probe_ip], txn.as_mut())
            .await?;
        txn.commit().await?;
        let machine_count_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM machines")
            .fetch_one(&env.pool)
            .await?;

        explorer.run_single_iteration().await?;

        for (index, dpu) in host.dpus.iter().enumerate() {
            let dpu_id = fixture.dpu_machine_ids[&(index as u8)];
            let interfaces =
                db::machine_interface::find_by_mac_address(&env.pool, dpu.oob_mac_address).await?;
            assert_eq!(interfaces.len(), 1, "{scenario}");
            assert_eq!(interfaces[0].machine_id, Some(dpu_id.into()), "{scenario}");
            assert_eq!(
                interfaces[0].attached_dpu_machine_id,
                Some(dpu_id),
                "{scenario}"
            );
        }
        assert_host_links_reconciled(&env.pool, &host, 2).await?;
        if let Some(interface_id) = unrecorded_bmc {
            // Unrelated repairs commit, but only an accepted fresh DPU probe can associate the
            // replacement BMC.
            let observed_bmc = db::machine_interface::find_one(&env.pool, interface_id).await?;
            assert_eq!(
                observed_bmc.machine_id,
                (probe_dpu && !probe_fails).then_some(fixture.dpu_machine_ids[&0].into()),
                "{scenario}"
            );
            assert_eq!(observed_bmc.addresses, vec![fixture.host.dpus[0].bmc_ip]);
        }
        assert_eq!(
            network_config_version(&env.pool, &pending.host_machine_id).await?,
            pending.version_before + 1,
            "{scenario}: republish the repaired admin config"
        );
        let machine_count_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM machines")
            .fetch_one(&env.pool)
            .await?;
        assert_eq!(machine_count_before, machine_count_after, "{scenario}");
        assert_eq!(
            explorer
                .endpoint_explorer()
                .explore_endpoint_calls
                .lock()
                .unwrap()
                .iter()
                .map(|call| call.ip_address)
                .collect::<Vec<_>>(),
            vec![probe_ip],
            "{scenario}: reconcile after exactly the requested probe"
        );
    }

    Ok(())
}

/// A later DPU's conflicting prediction rolls back earlier OOB changes and
/// prevents admin reconciliation. A later notification retries the whole host.
#[sqlx_test]
async fn test_host_reconciler_rolls_back_conflicting_oob_ownership(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let host = ManagedHostConfig::default().with_dpu_count(2);
    let (explorer, fixtures) =
        ingest_hosts_then_disable_creation(&env, std::slice::from_ref(&host)).await?;
    let fixture = &fixtures[0];
    let identified = explorer.run_single_iteration().await?;
    let (observed, _) = identified
        .iter()
        .find(|(host, _)| host.host_bmc_ip == fixture.host.host_bmc_ip)
        .expect("the fixture host is identified");
    let first_index = fixture
        .host
        .dpus
        .iter()
        .position(|dpu| dpu.bmc_ip == observed.dpus[0].bmc_ip)
        .expect("the first observed DPU belongs to the fixture");
    let second_index = 1 - first_index;
    let first_dpu_id = fixture.dpu_machine_ids[&(first_index as u8)];
    let second_dpu_id = fixture.dpu_machine_ids[&(second_index as u8)];
    let first_oob_mac = host.dpus[first_index].oob_mac_address;
    let second_oob_mac = host.dpus[second_index].oob_mac_address;
    dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, first_oob_mac).await;
    unlink_machine_interface(&env.pool, first_oob_mac).await?;
    let pending = leave_admin_address_on_dormant_link(&env.pool, &host).await?;

    let mut txn = env.pool.txn_begin().await?;
    let prediction =
        db::predicted_machine_interface::find_by_mac_address(txn.as_mut(), second_oob_mac)
            .await?
            .expect("creation predicted the second DPU's OOB interface");
    db::predicted_machine_interface::delete(&prediction, txn.as_mut()).await?;
    let conflicting_prediction = db::predicted_machine_interface::create(
        NewPredictedMachineInterface {
            machine_id: &first_dpu_id,
            mac_address: second_oob_mac,
            expected_network_segment_type: NetworkSegmentType::Underlay,
            boot_interface_id: None,
            primary_interface: true,
        },
        txn.as_mut(),
    )
    .await?;
    db::explored_endpoints::request_exploration_for_addresses(
        &[fixture.host.host_bmc_ip],
        txn.as_mut(),
    )
    .await?;
    txn.commit().await?;

    let metrics = MetricsCapture::for_registry(env.test_harness.test_meter.registry());
    explorer.run_single_iteration().await?;

    assert_eq!(
        metrics.counter_delta(
            "carbide_host_reconciliation_failures_total",
            &[("phase", "explored_hosts")]
        ),
        1.0,
        "a rolled-back host attempt must still count as a reconciliation failure"
    );

    assert_eq!(
        interface_machine_id(&env.pool, first_oob_mac).await?,
        None,
        "the later conflict must roll back the first DPU's ownership update"
    );
    let dormant = db::machine_interface::find_one(&env.pool, pending.dormant_link_id).await?;
    assert_eq!(dormant.addresses, vec![pending.admin_ip]);
    assert_eq!(
        network_config_version(&env.pool, &pending.host_machine_id).await?,
        pending.version_before,
        "admin reconciliation must wait for successful OOB reconciliation"
    );
    let mut txn = env.pool.txn_begin().await?;
    let prediction =
        db::predicted_machine_interface::find_by_mac_address(txn.as_mut(), second_oob_mac)
            .await?
            .expect("the conflicting prediction is preserved");
    assert_eq!(prediction.id, conflicting_prediction.id);
    assert_eq!(prediction.machine_id, conflicting_prediction.machine_id);
    db::predicted_machine_interface::delete(&prediction, txn.as_mut()).await?;
    db::explored_endpoints::request_exploration_for_addresses(
        &[fixture.host.host_bmc_ip],
        txn.as_mut(),
    )
    .await?;
    txn.commit().await?;

    explorer.run_single_iteration().await?;

    assert_eq!(
        interface_machine_id(&env.pool, first_oob_mac).await?,
        Some(first_dpu_id.into())
    );
    let prediction =
        db::predicted_machine_interface::find_by_mac_address(&env.pool, second_oob_mac)
            .await?
            .expect("the retry must recreate the missing OOB prediction");
    assert_eq!(prediction.machine_id, second_dpu_id.into());
    assert_host_links_reconciled(&env.pool, &host, 2).await?;
    assert_eq!(
        network_config_version(&env.pool, &pending.host_machine_id).await?,
        pending.version_before + 1
    );
    assert_eq!(
        metrics.counter_delta(
            "carbide_host_reconciliation_failures_total",
            &[("phase", "explored_hosts")]
        ),
        1.0,
        "a successful retry must not add a failure"
    );

    Ok(())
}

/// The admin address pass holds the admin-lock admission permit around each
/// reconcile, as every flow that may wait on the admin segment locks does:
/// with every permit held, the pass makes no repair until one is released.
#[sqlx_test]
async fn test_explored_host_admin_address_pass_waits_for_admission(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const NUM_DPUS: usize = 2;

    let _admission_test_guard = ADMIN_LOCK_ADMISSION_TEST_SERIAL.lock().await;
    let env = Env::new(pool).await;
    let hosts = [ManagedHostConfig::default().with_dpu_count(NUM_DPUS)];
    let (explorer, fixtures) = ingest_hosts_then_disable_creation(&env, &hosts).await?;
    let pending = leave_admin_address_on_dormant_link(&env.pool, &hosts[0]).await?;
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(
        &[fixtures[0].host.host_bmc_ip],
        txn.as_mut(),
    )
    .await?;
    txn.commit().await?;

    let permits = hold_every_admin_lock_admission_permit().await;
    let iteration = explorer.run_single_iteration();
    tokio::pin!(iteration);
    assert!(
        tokio::time::timeout(Duration::from_millis(250), &mut iteration)
            .await
            .is_err(),
        "the pass must wait for an admission permit"
    );
    let dormant = db::machine_interface::find_one(&env.pool, pending.dormant_link_id).await?;
    assert_eq!(
        dormant.addresses,
        vec![pending.admin_ip],
        "no repair is made without a permit"
    );

    drop(permits);
    tokio::time::timeout(Duration::from_secs(30), iteration).await??;
    let dormant = db::machine_interface::find_one(&env.pool, pending.dormant_link_id).await?;
    assert!(dormant.addresses.is_empty(), "{dormant:?}");
    assert_eq!(
        network_config_version(&env.pool, &pending.host_machine_id).await?,
        pending.version_before + 1
    );

    Ok(())
}

/// The host reconciler abandons an admin address repair still running at
/// `machine_creation_timeout`. The iteration ends while the admin segment
/// locks the repair waits for stay held, and counts one failed reconciliation.
#[sqlx_test]
async fn test_host_reconciler_abandons_a_stuck_admin_address_repair_at_the_deadline(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const NUM_DPUS: usize = 2;
    const TIMEOUT: Duration = Duration::from_secs(2);

    let env = Env::new(pool).await;
    let hosts = [ManagedHostConfig::default().with_dpu_count(NUM_DPUS)];
    let (_, fixtures) = ingest_hosts_then_disable_creation(&env, &hosts).await?;
    let pending = leave_admin_address_on_dormant_link(&env.pool, &hosts[0]).await?;
    // A second explorer, so the short deadline applies to the repair alone.
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            create_machines: Arc::new(AtomicBool::new(false)),
            machine_creation_timeout: TIMEOUT,
            ..Default::default()
        },
    );
    let host = &fixtures[0].host;
    let mut endpoints = vec![(host.host_bmc_ip, fixtures[0].host_report.clone())];
    endpoints.extend(
        host.dpus
            .iter()
            .map(|dpu| (dpu.bmc_ip, (*dpu.report).clone())),
    );
    explorer.insert_endpoints(endpoints);
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(&[host.host_bmc_ip], txn.as_mut())
        .await?;
    txn.commit().await?;

    // The repair waits for the admin segment locks behind this holder.
    let mut gate = env.pool.txn_begin().await?;
    db::machine_interface::lock_all_admin_segments(gate.as_mut()).await?;
    let metrics = MetricsCapture::for_registry(env.test_harness.test_meter.registry());
    let start = Instant::now();
    tokio::time::timeout(Duration::from_secs(60), explorer.run_single_iteration())
        .await
        .expect("the iteration ends although the repair never returns")?;
    assert!(
        start.elapsed() >= TIMEOUT,
        "the repair waits behind the locks until the deadline"
    );
    assert_eq!(
        metrics.counter_delta(
            "carbide_site_explorer_host_admin_address_reconcile_failures_total",
            &[]
        ),
        1.0
    );
    gate.rollback().await?;
    let dormant = db::machine_interface::find_one(&env.pool, pending.dormant_link_id).await?;
    assert_eq!(
        dormant.addresses,
        vec![pending.admin_ip],
        "the abandoned repair changed nothing"
    );

    Ok(())
}

/// Predicted zero-DPU refresh waits without a connection and rechecks interface
/// ownership after admission, before adopting any newly reported NIC.
#[sqlx_test]
async fn test_predicted_zero_dpu_refresh_rechecks_ownership_after_admission(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let _admission_test_guard = ADMIN_LOCK_ADMISSION_TEST_SERIAL.lock().await;
    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());
    let hosts = [ManagedHostConfig::zero_dpu(), ManagedHostConfig::zero_dpu()];
    let mut fixtures = Vec::new();
    for host in &hosts {
        let mut fixture = explored_host_fixture(&env, host).await;
        assert!(
            creator
                .create_managed_host(
                    &fixture.host,
                    &mut fixture.host_report,
                    Some(&expected_machine(host)),
                    &env.pool,
                )
                .await?
        );
        fixtures.push(fixture);
    }
    let fixture = &fixtures[0];
    let original_mac = hosts[0].non_dpu_macs[0];
    let mut txn = env.pool.txn_begin().await?;
    let original_prediction =
        db::predicted_machine_interface::find_by_mac_address(txn.as_mut(), original_mac)
            .await?
            .expect("creation predicted the first host's NIC");
    let other_machine_id = db::predicted_machine_interface::find_by_mac_address(
        txn.as_mut(),
        hosts[1].non_dpu_macs[0],
    )
    .await?
    .expect("creation predicted the second host's NIC")
    .machine_id;
    let mut expected = expected_machine(&hosts[0]);
    expected.data.serial_number = hosts[0].serial.clone();
    db::expected_machine::create(txn.as_mut(), expected).await?;
    db::explored_endpoints::insert(
        fixture.host.host_bmc_ip,
        &fixture.host_report,
        false,
        txn.as_mut(),
    )
    .await?;
    db::explored_endpoints::set_preingestion_complete(fixture.host.host_bmc_ip, txn.as_mut())
        .await?;
    txn.commit().await?;
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            create_machines: Arc::new(false.into()),
            explorations_per_run: 0,
            ..Default::default()
        },
    );

    for (scenario, transfer_ownership, suffix) in [
        ("unchanged ownership", false, 0x95),
        ("ownership changed while waiting", true, 0x96),
    ] {
        let additional_mac = MacAddress::new([0x02, 0, 0, 0, 0, suffix]);
        let mut report = fixture.host_report.clone();
        report.systems[0]
            .ethernet_interfaces
            .push(model::site_explorer::EthernetInterface {
                mac_address: Some(additional_mac),
                id: Some("NIC.Additional.1".to_string()),
                ..Default::default()
            });
        explorer.insert_endpoint_result(fixture.host.host_bmc_ip, Ok(report));
        let mut txn = env.pool.txn_begin().await?;
        db::explored_endpoints::request_exploration_for_addresses(
            &[fixture.host.host_bmc_ip],
            txn.as_mut(),
        )
        .await?;
        txn.commit().await?;

        let permits = hold_every_admin_lock_admission_permit().await;
        let iteration = explorer.run_single_iteration();
        tokio::pin!(iteration);
        // Keep polling the iteration until it reaches the held admission gate.
        tokio::select! {
            biased;
            result = &mut iteration => {
                result?;
                panic!("{scenario}: iteration completed before admission");
            }
            result = tokio::time::timeout(
                Duration::from_secs(30),
                explorer.wait_for_predicted_host_admission_request(),
            ) => {
                result.unwrap_or_else(|_| panic!("{scenario}: iteration did not reach admission"));
            }
        }
        let idle_transactions: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND state = 'idle in transaction'",
        )
        .fetch_one(&env.pool)
        .await?;
        assert_eq!(
            idle_transactions, 0,
            "{scenario}: waiting must release the transaction"
        );
        if transfer_ownership {
            sqlx::query(
                "UPDATE predicted_machine_interfaces \
                 SET machine_id = $1, primary_interface = false WHERE id = $2",
            )
            .bind(other_machine_id)
            .bind(original_prediction.id)
            .execute(&env.pool)
            .await?;
        }
        drop(permits);
        tokio::time::timeout(Duration::from_secs(30), iteration).await??;

        let prediction =
            db::predicted_machine_interface::find_by_mac_address(&env.pool, additional_mac).await?;
        if transfer_ownership {
            assert!(
                prediction.is_none(),
                "{scenario}: stale ownership must prevent adoption"
            );
        } else {
            assert_eq!(
                prediction
                    .expect("the new NIC must be adopted after admission")
                    .machine_id,
                original_prediction.machine_id,
                "{scenario}"
            );
        }
    }
    Ok(())
}

/// Every permit of the admin-lock admission gate.
async fn hold_every_admin_lock_admission_permit() -> Vec<tokio::sync::OwnedSemaphorePermit> {
    let permits = db::machine_interface::admin_lock_admission_permits();
    let mut held = Vec::with_capacity(permits);
    for _ in 0..permits {
        held.push(db::machine_interface::admin_lock_admission().await);
    }
    held
}

/// Ingests `hosts` with `create_machines` on, then turns it off and returns
/// the explorer and the hosts' fixtures. Nothing is explored unless requested,
/// so `explored_this_run` holds exactly the requested endpoints.
async fn ingest_hosts_then_disable_creation(
    env: &Env,
    hosts: &[ManagedHostConfig],
) -> Result<(TestSiteExplorer, Vec<ExploredHostFixture>), Box<dyn std::error::Error>> {
    let mut fixtures = Vec::new();
    for host in hosts {
        fixtures.push(explored_host_fixture(env, host).await);
    }
    let mut endpoints = Vec::new();
    let mut txn = env.pool.txn_begin().await?;
    for (host, fixture) in hosts.iter().zip(&fixtures) {
        let host = host
            .clone()
            .with_expected_machine_data(ExpectedMachineData {
                serial_number: host.serial.clone(),
                ..Default::default()
            });
        db::expected_machine::create(txn.as_mut(), expected_machine(&host)).await?;
        endpoints.push((fixture.host.host_bmc_ip, fixture.host_report.clone()));
        for dpu in &fixture.host.dpus {
            endpoints.push((dpu.bmc_ip, (*dpu.report).clone()));
        }
    }
    for (ip, report) in &endpoints {
        db::explored_endpoints::insert(*ip, report, false, txn.as_mut()).await?;
        db::explored_endpoints::set_preingestion_complete(*ip, txn.as_mut()).await?;
    }
    txn.commit().await?;

    let create_machines = Arc::new(AtomicBool::new(true));
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            create_machines: create_machines.clone(),
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);
    explorer.run_single_iteration().await?;
    create_machines.store(false, Ordering::Relaxed);
    Ok((explorer, fixtures))
}

/// A reconciled two-DPU host left needing an admin address repair.
struct PendingAdminRepair {
    host_machine_id: MachineId,
    dormant_link_id: MachineInterfaceId,
    /// The host's admin address, now on the dormant link.
    admin_ip: IpAddr,
    version_before: u64,
}

/// Moves the host's admin address from its primary link to its dormant link:
/// the state a host is left in when its admin address was leased through a
/// link that is now dormant.
async fn leave_admin_address_on_dormant_link(
    pool: &PgPool,
    host: &ManagedHostConfig,
) -> Result<PendingAdminRepair, Box<dyn std::error::Error>> {
    let (primary, dormant): (Vec<_>, Vec<_>) = host_links(pool, host)
        .await?
        .into_iter()
        .partition(|link| link.primary_interface);
    let ([primary], [dormant]) = (primary.as_slice(), dormant.as_slice()) else {
        panic!("a two-DPU host has one primary and one dormant link")
    };
    let host_machine_id = primary.machine_id.expect("a host link belongs to the host");
    let &[admin_ip] = primary.addresses.as_slice() else {
        panic!("the primary link holds the host's admin address: {primary:?}")
    };
    assert!(dormant.addresses.is_empty(), "{dormant:?}");
    sqlx::query("UPDATE machine_interface_addresses SET interface_id = $1 WHERE interface_id = $2")
        .bind(dormant.id)
        .bind(primary.id)
        .execute(pool)
        .await?;
    Ok(PendingAdminRepair {
        host_machine_id,
        dormant_link_id: dormant.id,
        admin_ip,
        version_before: network_config_version(pool, &host_machine_id).await?,
    })
}

/// The network config version of `machine_id` as stored.
async fn network_config_version(
    pool: &PgPool,
    machine_id: &MachineId,
) -> Result<u64, Box<dyn std::error::Error>> {
    Ok(db::machine::get_network_config(pool, machine_id)
        .await?
        .version
        .version_nr())
}

/// A host whose expected machine record carries its serial, so one iteration
/// identifies it from its explored endpoints.
fn ingestible_host(expected_machine_data: ExpectedMachineData) -> ManagedHostConfig {
    let host = ManagedHostConfig::default();
    let serial_number = host.serial.clone();
    host.with_expected_machine_data(ExpectedMachineData {
        serial_number,
        ..expected_machine_data
    })
}

type IngestibleHosts = (
    Vec<ExploredHostFixture>,
    Vec<(IpAddr, EndpointExplorationReport)>,
);

/// Registers `hosts` as expected machines with preingestion-complete explored
/// endpoints, and returns the fixtures with the endpoint reports to seed the
/// mock explorer with.
async fn register_ingestible_hosts(
    env: &Env,
    hosts: &[ManagedHostConfig],
) -> Result<IngestibleHosts, Box<dyn std::error::Error>> {
    let mut fixtures = Vec::new();
    for host in hosts {
        fixtures.push(explored_host_fixture(env, host).await);
    }
    let mut endpoints = Vec::new();
    let mut txn = env.pool.txn_begin().await?;
    for (host, fixture) in hosts.iter().zip(&fixtures) {
        db::expected_machine::create(txn.as_mut(), expected_machine(host)).await?;
        endpoints.push((fixture.host.host_bmc_ip, fixture.host_report.clone()));
        for dpu in &fixture.host.dpus {
            endpoints.push((dpu.bmc_ip, (*dpu.report).clone()));
        }
    }
    for (ip, report) in &endpoints {
        db::explored_endpoints::insert(*ip, report, false, txn.as_mut()).await?;
        db::explored_endpoints::set_preingestion_complete(*ip, txn.as_mut()).await?;
    }
    txn.commit().await?;
    Ok((fixtures, endpoints))
}

/// Immediate identification of an owned BMC alias must preserve the ingested
/// host/DPU identities and avoid reconfiguring a DPU already in its target mode.
#[sqlx_test]
async fn test_ingested_host_ipv6_alias_preserves_inventory_and_settled_dpu_mode(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::allocation_type::AllocationType;
    use model::site_explorer::{BlueFieldOperatingMode, PreingestionState};

    let env = Env::new(pool).await;
    let host = ingestible_host(ExpectedMachineData::default());
    let (fixtures, endpoints) =
        register_ingestible_hosts(&env, std::slice::from_ref(&host)).await?;
    let fixture = &fixtures[0];
    let dpu = &fixture.host.dpus[0];
    // This BF3 already reports the default target mode. Discovery of a second
    // host BMC address must not request a mode change or a host power cycle.
    assert_eq!(
        dpu.report.systems[0].attributes.nic_mode,
        Some(BlueFieldOperatingMode::Dpu)
    );
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 1,
            create_machines: Arc::new(true.into()),
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);
    explorer.run_single_iteration().await?;

    let search = MachineSearchConfig {
        include_predicted_host: true,
        ..Default::default()
    };
    let mut machine_ids =
        db::machine::find(&env.pool, ObjectFilter::<MachineId>::All, search.clone())
            .await?
            .into_iter()
            .map(|machine| machine.id)
            .collect::<Vec<_>>();
    machine_ids.sort();
    assert_eq!(machine_ids.len(), 2, "the host and DPU were ingested");
    let bmc_macs = [host.bmc_mac_address, host.dpus[0].bmc_mac_address];
    let mut bmc_interfaces = Vec::new();
    for mac in bmc_macs {
        let mut interfaces = db::machine_interface::find_by_mac_address(&env.pool, mac).await?;
        assert_eq!(interfaces.len(), 1);
        assert!(interfaces[0].machine_id.is_some());
        bmc_interfaces.push(interfaces.remove(0));
    }
    let host_machine_id = bmc_interfaces[0].machine_id.expect("host BMC has an owner");
    assert_eq!(bmc_interfaces[1].machine_id, dpu.report.machine_id);
    let topology = db::machine_topology::find_latest_by_machine_ids(&env.pool, &[host_machine_id])
        .await?
        .remove(&host_machine_id)
        .expect("ingestion saved the host topology");
    let mock = explorer.endpoint_explorer();
    let mode_requests = mock.set_nic_mode_calls.lock().unwrap().len();
    let power_requests = mock.redfish_power_control_calls.lock().unwrap().len();
    assert_eq!(mode_requests, 0, "the DPU already matches its target mode");

    // Add only an address: the existing BMC interface and its machine owner
    // are the evidence that lets the alias bypass preingestion immediately.
    let alias: IpAddr = "2001:db8::8734".parse()?;
    let mut txn = env.pool.txn_begin().await?;
    db::machine_interface_address::insert(
        txn.as_mut(),
        bmc_interfaces[0].id,
        alias,
        AllocationType::Dhcp,
    )
    .await?;
    txn.commit().await?;
    explorer.insert_endpoints(vec![(alias, fixture.host_report.clone())]);
    let identified = explorer.run_single_iteration().await?;

    // Changing how Explorer reaches the BMC does not select IPv6 for host boot.
    assert_eq!(
        mock.explore_endpoint_calls
            .lock()
            .unwrap()
            .iter()
            .find(|call| call.ip_address == alias)
            .map(|call| call.boot_address_family),
        Some(bmc_platform::IpAddressFamily::Ipv4)
    );
    let discovered = db::explored_endpoints::find_all_by_ip(alias, &env.pool).await?;
    assert_eq!(discovered.len(), 1);
    assert_eq!(
        discovered[0].preingestion_state,
        PreingestionState::Complete
    );
    assert_eq!(discovered[0].report.systems, fixture.host_report.systems);
    let topology_after =
        db::machine_topology::find_latest_by_machine_ids(&env.pool, &[host_machine_id])
            .await?
            .remove(&host_machine_id)
            .expect("the host topology remains saved");
    let (aliased_host, _) = identified
        .iter()
        .find(|(host, _)| host.host_bmc_ip == alias)
        .expect("the alias reached host identification in the same iteration");
    assert_eq!(aliased_host.dpus.len(), 1);
    assert_eq!(aliased_host.dpus[0].bmc_ip, dpu.bmc_ip);

    let mut machine_ids_after =
        db::machine::find(&env.pool, ObjectFilter::<MachineId>::All, search)
            .await?
            .into_iter()
            .map(|machine| machine.id)
            .collect::<Vec<_>>();
    machine_ids_after.sort();
    assert_eq!(machine_ids_after, machine_ids);
    for (mac, before) in bmc_macs.into_iter().zip(&bmc_interfaces) {
        let after = db::machine_interface::find_by_mac_address(&env.pool, mac).await?;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].id, before.id);
        assert_eq!(after[0].machine_id, before.machine_id);
        assert_eq!(
            after[0].attached_dpu_machine_id,
            before.attached_dpu_machine_id
        );
        if mac == host.bmc_mac_address {
            let mut addresses = after[0].addresses.clone();
            addresses.sort();
            let mut expected = vec![fixture.host.host_bmc_ip, alias];
            expected.sort();
            assert_eq!(addresses, expected);
        } else {
            assert_eq!(after[0].addresses, before.addresses);
        }
    }
    assert_eq!(topology_after.machine_id, topology.machine_id);
    assert_eq!(topology_after.created, topology.created);
    let bmc_before = topology.topology.bmc_info;
    let bmc_after = topology_after.topology.bmc_info;
    assert_eq!(
        bmc_after.machine_interface_id,
        bmc_before.machine_interface_id
    );
    assert_eq!(bmc_after.mac, bmc_before.mac);
    assert_eq!(bmc_after.ip, bmc_before.ip);
    assert_eq!(bmc_after.port, bmc_before.port);
    assert_eq!(mock.set_nic_mode_calls.lock().unwrap().len(), mode_requests);
    assert_eq!(
        mock.redfish_power_control_calls.lock().unwrap().len(),
        power_requests
    );
    Ok(())
}

/// The identify phase trusts the stored power state of an uningested host
/// whose probe produced a report in this iteration and reads it live only for
/// the host whose stored report is older.
#[sqlx_test]
async fn test_identify_skips_the_live_power_read_for_endpoints_explored_this_run(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let hosts = [
        ingestible_host(ExpectedMachineData::default()),
        ingestible_host(ExpectedMachineData::default()),
    ];
    let (fixtures, endpoints) = register_ingestible_hosts(&env, &hosts).await?;
    let refreshed_bmc_ip = fixtures[0].host.host_bmc_ip;
    let stale_bmc_ip = fixtures[1].host.host_bmc_ip;

    // Nothing is explored unless requested, so only this host's stored
    // report is from the iteration below.
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(&[refreshed_bmc_ip], txn.as_mut())
        .await?;
    txn.commit().await?;

    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            create_machines: Arc::new(false.into()),
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);
    explorer.run_single_iteration().await?;

    let live_power_reads = explorer
        .endpoint_explorer()
        .redfish_get_power_state_calls
        .lock()
        .unwrap()
        .iter()
        .map(|address| address.ip())
        .collect::<Vec<_>>();
    assert_eq!(
        live_power_reads,
        vec![stale_bmc_ip],
        "only the host whose report was not refreshed this iteration is read live"
    );

    Ok(())
}

/// Hosts of `fixtures` whose BMC belongs to a machine.
async fn ingested_host_count(
    pool: &PgPool,
    fixtures: &[ExploredHostFixture],
) -> Result<usize, Box<dyn std::error::Error>> {
    let ingested = db::machine_topology::find_all_ingested_bmc_ips(pool).await?;
    Ok(fixtures
        .iter()
        .filter(|fixture| ingested.contains(&fixture.host.host_bmc_ip))
        .count())
}

/// `machines_created_per_run` holds exactly under concurrency: in-flight
/// creations count against the cap, so no host beyond it is created.
#[sqlx_test]
async fn test_create_machines_respects_the_per_run_cap_under_concurrency(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let hosts = (0..6)
        .map(|_| ingestible_host(ExpectedMachineData::default()))
        .collect::<Vec<_>>();
    let (fixtures, endpoints) = register_ingestible_hosts(&env, &hosts).await?;

    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machines_created_per_run: 4,
            machine_creation_concurrency: 3,
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);
    explorer.run_single_iteration().await?;

    assert_eq!(
        ingested_host_count(&env.pool, &fixtures).await?,
        4,
        "exactly the cap is created; the other hosts wait for the next iteration"
    );

    Ok(())
}

/// With the admin segments held exclusively, exactly the effective creation
/// concurrency of creations (`machine_creation_concurrency`, clamped below
/// the admission permits) wait on the shared segment lock while the other
/// hosts stay queued in memory. Releasing the segments lets every host
/// through.
#[sqlx_test]
async fn test_create_machines_bounds_in_flight_creations_by_the_configured_concurrency(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const CONCURRENCY: usize = 3;
    const SHARED_LOCK_REQUEST: &str = "pg_advisory_xact_lock_shared(";

    let _admission_test_guard = ADMIN_LOCK_ADMISSION_TEST_SERIAL.lock().await;
    let env = Env::new(pool).await;
    // Mirrors `creation_concurrency` in the machine creator.
    let expected_in_flight = CONCURRENCY.min(
        db::machine_interface::admin_lock_admission_permits()
            .saturating_sub(1)
            .max(1),
    );
    let hosts = (0..5)
        .map(|_| ingestible_host(ExpectedMachineData::default()))
        .collect::<Vec<_>>();
    let (fixtures, endpoints) = register_ingestible_hosts(&env, &hosts).await?;
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machine_creation_concurrency: CONCURRENCY as u64,
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);

    let mut gate = env.pool.txn_begin().await?;
    db::machine_interface::lock_all_admin_segments(gate.as_mut()).await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await?;

    let iteration = explorer.run_single_iteration();
    tokio::pin!(iteration);
    let mut observer = PgPoolReader::from(env.pool.clone());
    let blocked = tokio::select! {
        result = &mut iteration => {
            panic!(
                "the iteration finished while the admin segments were held exclusively: {:?}",
                result.map(|hosts| hosts.len())
            )
        }
        blocked = wait_for_blocked_queries(&mut observer, gate_pid, SHARED_LOCK_REQUEST, expected_in_flight) => blocked,
    };
    assert_eq!(blocked, expected_in_flight);
    // The other hosts wait in memory: nothing more queues on the segments
    // while the iteration keeps running, and no host has a machine yet.
    tokio::select! {
        result = &mut iteration => {
            panic!(
                "the iteration finished while the admin segments were held exclusively: {:?}",
                result.map(|hosts| hosts.len())
            )
        }
        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
    }
    assert_eq!(
        count_blocked_queries(&env.pool, gate_pid, SHARED_LOCK_REQUEST).await,
        expected_in_flight
    );
    assert_eq!(ingested_host_count(&env.pool, &fixtures).await?, 0);

    gate.rollback().await?;
    iteration.await?;
    assert_eq!(
        ingested_host_count(&env.pool, &fixtures).await?,
        hosts.len()
    );

    Ok(())
}

/// Concurrent hosts of one new rack share the rack row created before their
/// dispatch instead of racing to insert it in their own transactions.
#[sqlx_test]
async fn test_concurrent_hosts_of_one_new_rack_share_one_rack_row(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let rack_id = RackId::new(uuid::Uuid::new_v4().to_string());
    let mut txn = env.pool.txn_begin().await?;
    db::expected_rack::create(
        txn.as_mut(),
        &ExpectedRack {
            rack_group_id: None,
            rack_id: rack_id.clone(),
            rack_profile_id: RackProfileId::new(TEST_MACHINE_INFO_RACK_PROFILE_ID),
            metadata: Default::default(),
        },
    )
    .await?;
    txn.commit().await?;
    let hosts = (0..3)
        .map(|_| {
            ingestible_host(ExpectedMachineData {
                rack_id: Some(rack_id.clone()),
                ..Default::default()
            })
        })
        .collect::<Vec<_>>();
    let (fixtures, endpoints) = register_ingestible_hosts(&env, &hosts).await?;

    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machine_creation_concurrency: 3,
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);
    explorer.run_single_iteration().await?;

    assert_eq!(
        ingested_host_count(&env.pool, &fixtures).await?,
        hosts.len(),
        "every host of the rack is created in one iteration"
    );
    let rack_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM racks WHERE id = $1")
        .bind(&rack_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(rack_rows, 1);

    Ok(())
}

/// A failed rack pre-creation does not stop the iteration: no host is
/// dispatched before it returns, the hosts are dispatched anyway afterwards,
/// and they create the rack in their own transactions.
#[sqlx_test]
async fn test_create_machines_continues_when_the_rack_pre_creation_fails(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let rack_a = RackId::new(format!("rack-a-{}", uuid::Uuid::new_v4()));
    let rack_b = RackId::new(format!("rack-b-{}", uuid::Uuid::new_v4()));
    create_expected_racks(&env.pool, &[&rack_a, &rack_b]).await?;
    let rack_host = |rack_id: &RackId| {
        ingestible_host(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        })
    };
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machine_creation_concurrency: 3,
            ..Default::default()
        },
    );
    let (rack_a_hosts, endpoints) = register_ingestible_hosts(
        &env,
        &[rack_host(&rack_a), rack_host(&rack_a), rack_host(&rack_a)],
    )
    .await?;
    explorer.insert_endpoints(endpoints);
    let (rack_b_hosts, endpoints) = register_ingestible_hosts(&env, &[rack_host(&rack_b)]).await?;
    explorer.insert_endpoints(endpoints);

    // Rack B's row is inserted but not committed: the pre-creation
    // transaction blocks on it and fails when it commits, which also rolls
    // back rack A's row and leaves it to the host transactions.
    let mut gate = env.pool.txn_begin().await?;
    let expected_rack_b = db::expected_rack::find_by_rack_id(gate.as_mut(), &rack_b)
        .await?
        .expect("expected rack B is registered");
    db::rack::create_from_expected(gate.as_mut(), &expected_rack_b, &RackConfig::default()).await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await?;

    let iteration = explorer.run_single_iteration();
    tokio::pin!(iteration);
    let mut observer = PgPoolReader::from(env.pool.clone());
    tokio::select! {
        result = &mut iteration => {
            panic!(
                "the iteration finished while the rack row was held uncommitted: {:?}",
                result.map(|hosts| hosts.len())
            )
        }
        _ = wait_for_blocked_query(&mut observer, gate_pid, "INSERT INTO racks") => {}
    }
    assert_eq!(
        ingested_host_count(&env.pool, &rack_a_hosts).await?,
        0,
        "no host is dispatched before the pre-creation returns"
    );
    gate.commit().await?;
    tokio::time::timeout(Duration::from_secs(120), iteration)
        .await
        .expect("the iteration finishes after the failed rack pre-creation")?;

    assert_eq!(ingested_host_count(&env.pool, &rack_b_hosts).await?, 1);
    assert!(
        ingested_host_count(&env.pool, &rack_a_hosts).await? >= 1,
        "a host of rack A creates the rack in its own transaction"
    );
    for rack_id in [&rack_a, &rack_b] {
        let rack_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM racks WHERE id = $1")
            .bind(rack_id)
            .fetch_one(&env.pool)
            .await?;
        assert_eq!(rack_rows, 1, "one row for rack {rack_id}");
    }

    explorer.run_single_iteration().await?;
    assert_eq!(
        ingested_host_count(&env.pool, &rack_a_hosts).await?,
        rack_a_hosts.len(),
        "a host that lost the rack insert is created in the next run"
    );

    Ok(())
}

/// A failed creation attempt frees its cap slot: with one creation per run,
/// the host after the one whose attempt failed is created in the same
/// iteration.
#[sqlx_test]
async fn test_create_machines_moves_on_after_a_failed_attempt_within_the_cap(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let rack_a = RackId::new(format!("rack-a-{}", uuid::Uuid::new_v4()));
    let rack_b = RackId::new(format!("rack-b-{}", uuid::Uuid::new_v4()));
    create_expected_racks(&env.pool, &[&rack_a, &rack_b]).await?;
    let rack_host = |rack_id: &RackId| {
        ingestible_host(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        })
    };
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machines_created_per_run: 1,
            machine_creation_concurrency: 1,
            ..Default::default()
        },
    );

    // Rack A's host sorts first. Its DPU report carries no machine id, so its
    // creation transaction fails before it writes anything.
    let (failing_host, endpoints) = register_ingestible_hosts(&env, &[rack_host(&rack_a)]).await?;
    explorer.insert_endpoints(endpoints);
    let dpu_bmc_ip = failing_host[0].host.dpus[0].bmc_ip;
    let dpu_endpoint = db::explored_endpoints::find_by_ips(&env.pool, vec![dpu_bmc_ip])
        .await?
        .pop()
        .expect("the DPU endpoint is registered");
    let mut dpu_report = dpu_endpoint.report.clone();
    dpu_report.machine_id = None;
    let mut txn = env.pool.txn_begin().await?;
    let write = db::explored_endpoints::try_update(
        dpu_bmc_ip,
        dpu_endpoint.report_version,
        &dpu_report,
        false,
        txn.as_mut(),
    )
    .await?;
    assert_eq!(write, db::ConditionalWrite::Applied(()));
    txn.commit().await?;
    let (healthy_host, endpoints) = register_ingestible_hosts(&env, &[rack_host(&rack_b)]).await?;
    explorer.insert_endpoints(endpoints);

    let metrics = MetricsCapture::for_registry(env.test_harness.test_meter.registry());
    explorer.run_single_iteration().await?;

    assert_eq!(
        metrics.histogram_count_delta(
            "carbide_site_explorer_managed_host_creation_latency_milliseconds",
            &[("outcome", "failed")]
        ),
        1
    );
    assert_eq!(ingested_host_count(&env.pool, &failing_host).await?, 0);
    assert_eq!(
        ingested_host_count(&env.pool, &healthy_host).await?,
        1,
        "the failed attempt frees its cap slot for the next host"
    );

    Ok(())
}

/// Opens a transaction that has inserted, but not committed, the machine row
/// of `fixture`'s first DPU. The host's creation transaction waits on its own
/// insert of that row until the returned transaction ends.
async fn hold_dpu_machine_row(
    pool: &PgPool,
    fixture: &ExploredHostFixture,
) -> Result<db::Transaction<'static>, Box<dyn std::error::Error>> {
    let mut gate = pool.txn_begin().await?;
    db::machine::create(
        gate.as_mut(),
        None,
        &fixture.dpu_machine_ids[&0].into(),
        ManagedHostState::Created,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    Ok(gate)
}

/// Waits until at most `expected` connections of `pool` are checked out.
async fn wait_for_checked_out_connections(pool: &PgPool, expected: usize) {
    let checked_out = || (pool.size() as usize).saturating_sub(pool.num_idle());
    for _ in 0..100 {
        if checked_out() <= expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "{} connections are still checked out, expected at most {expected}",
        checked_out()
    );
}

/// A creation whose statement never returns is abandoned at
/// `machine_creation_timeout`. The attempt fails with its transaction stage
/// counted, its admission permit is free again, and its database session no
/// longer counts against the pool. The iteration then creates the next host
/// and ends, and a later iteration creates the abandoned host.
#[sqlx_test]
async fn test_create_machines_abandons_a_stuck_creation_at_the_deadline(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // The creation that is not stuck must finish inside it.
    const TIMEOUT: Duration = Duration::from_secs(10);

    let _admission_test_guard = ADMIN_LOCK_ADMISSION_TEST_SERIAL.lock().await;
    let env = Env::new(pool).await;
    let rack_a = RackId::new(format!("rack-a-{}", uuid::Uuid::new_v4()));
    let rack_b = RackId::new(format!("rack-b-{}", uuid::Uuid::new_v4()));
    create_expected_racks(&env.pool, &[&rack_a, &rack_b]).await?;
    let rack_host = |rack_id: &RackId| {
        ingestible_host(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        })
    };
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machine_creation_concurrency: 1,
            machine_creation_timeout: TIMEOUT,
            ..Default::default()
        },
    );
    // Rack A's host sorts first, so the other host is dispatched only once
    // its attempt has ended.
    let (stuck_host, stuck_endpoints) =
        register_ingestible_hosts(&env, &[rack_host(&rack_a)]).await?;
    explorer.insert_endpoints(stuck_endpoints.clone());
    let (next_host, endpoints) = register_ingestible_hosts(&env, &[rack_host(&rack_b)]).await?;
    explorer.insert_endpoints(endpoints);
    let gate = hold_dpu_machine_row(&env.pool, &stuck_host[0]).await?;

    let metrics = MetricsCapture::for_registry(env.test_harness.test_meter.registry());
    let start = Instant::now();
    tokio::time::timeout(Duration::from_secs(120), explorer.run_single_iteration())
        .await
        .expect("the iteration ends although a creation never returns")?;

    assert!(
        start.elapsed() >= TIMEOUT,
        "the creation waits behind the gate until the deadline"
    );
    assert_eq!(
        metrics.histogram_count_delta(
            "carbide_site_explorer_managed_host_creation_latency_milliseconds",
            &[("outcome", "failed")]
        ),
        1
    );
    assert_eq!(
        metrics.histogram_count_delta(
            "carbide_site_explorer_managed_host_creation_stage_latency_milliseconds",
            &[("stage", "transaction")]
        ),
        2,
        "the abandoned transaction is counted like the finished one"
    );
    assert_eq!(ingested_host_count(&env.pool, &stuck_host).await?, 0);
    assert_eq!(
        ingested_host_count(&env.pool, &next_host).await?,
        1,
        "the host after the abandoned one is created in the same iteration"
    );
    // The server still runs the abandoned statement behind the gate, yet the
    // gate's own connection is the only one the pool has checked out.
    wait_for_checked_out_connections(&env.pool, 1).await;
    drop(
        tokio::time::timeout(
            Duration::from_secs(30),
            hold_every_admin_lock_admission_permit(),
        )
        .await
        .expect("the abandoned attempt released its admission permit"),
    );

    gate.rollback().await?;
    // A second explorer, so the retry runs under the default deadline.
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            ..Default::default()
        },
    );
    explorer.insert_endpoints(stuck_endpoints);
    explorer.run_single_iteration().await?;
    assert_eq!(
        ingested_host_count(&env.pool, &stuck_host).await?,
        1,
        "a later iteration creates the abandoned host"
    );

    Ok(())
}

/// Creates the expected rack rows for `rack_ids`.
async fn create_expected_racks(
    pool: &PgPool,
    rack_ids: &[&RackId],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = pool.txn_begin().await?;
    for rack_id in rack_ids {
        db::expected_rack::create(
            txn.as_mut(),
            &ExpectedRack {
                rack_group_id: None,
                rack_id: (*rack_id).clone(),
                rack_profile_id: RackProfileId::new(TEST_MACHINE_INFO_RACK_PROFILE_ID),
                metadata: Default::default(),
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(())
}

/// Hosts are created in rack order: with one creation per run, the host that
/// completes a rack is created before any host of a rack with no machine yet,
/// whatever order the identify phase produced.
#[sqlx_test]
async fn test_create_machines_completes_the_closest_rack_first(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let rack_a = RackId::new(format!("rack-a-{}", uuid::Uuid::new_v4()));
    let rack_b = RackId::new(format!("rack-b-{}", uuid::Uuid::new_v4()));
    create_expected_racks(&env.pool, &[&rack_a, &rack_b]).await?;
    let rack_host = |rack_id: &RackId| {
        ingestible_host(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        })
    };

    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machines_created_per_run: 1,
            ..Default::default()
        },
    );

    // Rack A's first host is the only candidate of the first run, so rack A
    // is one host from complete when the second run identifies the rest.
    let (rack_a_first, endpoints) = register_ingestible_hosts(&env, &[rack_host(&rack_a)]).await?;
    explorer.insert_endpoints(endpoints);
    explorer.run_single_iteration().await?;
    assert_eq!(ingested_host_count(&env.pool, &rack_a_first).await?, 1);

    let (rack_b_hosts, endpoints) =
        register_ingestible_hosts(&env, &[rack_host(&rack_b), rack_host(&rack_b)]).await?;
    explorer.insert_endpoints(endpoints);
    let (rack_a_second, endpoints) = register_ingestible_hosts(&env, &[rack_host(&rack_a)]).await?;
    explorer.insert_endpoints(endpoints);
    explorer.run_single_iteration().await?;

    assert_eq!(
        ingested_host_count(&env.pool, &rack_a_second).await?,
        1,
        "the host that completes rack A is created first"
    );
    assert_eq!(
        ingested_host_count(&env.pool, &rack_b_hosts).await?,
        0,
        "rack B's hosts wait for the next run"
    );
    let rack_fill = env
        .test_harness
        .test_meter
        .parsed_metrics("carbide_site_explorer_rack_host_fill_count");
    for (kind, count) in [
        ("expected", "2"),
        ("all_hosts_ingested", "0"),
        ("completable_this_run", "2"),
    ] {
        assert!(
            rack_fill.iter().any(|(attributes, value)| {
                attributes.contains(&format!("kind=\"{kind}\"")) && value == count
            }),
            "expected kind {kind} = {count} in {rack_fill:?}"
        );
    }

    Ok(())
}

/// A repair takes no cap slot: with one creation per run, an ingested host
/// explored this run is repaired in the same iteration whose cap the first new
/// host spends, while the second new host waits.
#[sqlx_test]
async fn test_host_reconciliation_is_independent_of_the_creation_cap(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const NUM_DPUS: usize = 2;

    let env = Env::new(pool).await;
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machines_created_per_run: 1,
            machine_creation_concurrency: 1,
            ..Default::default()
        },
    );

    // The OOB interface exists before creation, so creation links it.
    let ingested_host = ingestible_host(ExpectedMachineData::default()).with_dpu_count(NUM_DPUS);
    let oob_mac = ingested_host.dpus[0].oob_mac_address;
    dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, oob_mac).await;
    let (ingested, endpoints) =
        register_ingestible_hosts(&env, std::slice::from_ref(&ingested_host)).await?;
    explorer.insert_endpoints(endpoints);
    explorer.run_single_iteration().await?;
    assert!(interface_machine_id(&env.pool, oob_mac).await?.is_some());

    // Unlink the OOB interface, move the admin address to the dormant link,
    // and request the host BMC's exploration so the next run revisits the host.
    unlink_machine_interface(&env.pool, oob_mac).await?;
    let repair = leave_admin_address_on_dormant_link(&env.pool, &ingested_host).await?;
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::request_exploration_for_addresses(
        &[ingested[0].host.host_bmc_ip],
        txn.as_mut(),
    )
    .await?;
    txn.commit().await?;

    // Rack A's host sorts first, so it takes the one cap slot.
    let rack_a = RackId::new(format!("rack-a-{}", uuid::Uuid::new_v4()));
    let rack_b = RackId::new(format!("rack-b-{}", uuid::Uuid::new_v4()));
    create_expected_racks(&env.pool, &[&rack_a, &rack_b]).await?;
    let rack_host = |rack_id: &RackId| {
        ingestible_host(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        })
    };
    let (rack_a_host, endpoints) = register_ingestible_hosts(&env, &[rack_host(&rack_a)]).await?;
    explorer.insert_endpoints(endpoints);
    let (rack_b_host, endpoints) = register_ingestible_hosts(&env, &[rack_host(&rack_b)]).await?;
    explorer.insert_endpoints(endpoints);

    explorer.run_single_iteration().await?;

    assert_eq!(ingested_host_count(&env.pool, &rack_a_host).await?, 1);
    assert_eq!(
        ingested_host_count(&env.pool, &rack_b_host).await?,
        0,
        "the cap admits one new host"
    );
    assert!(
        interface_machine_id(&env.pool, oob_mac).await?.is_some(),
        "the repair runs once the cap is spent"
    );
    let dormant = db::machine_interface::find_one(&env.pool, repair.dormant_link_id).await?;
    assert!(dormant.addresses.is_empty(), "{dormant:?}");
    assert_host_links_reconciled(&env.pool, &ingested_host, NUM_DPUS).await?;
    assert_eq!(
        network_config_version(&env.pool, &repair.host_machine_id).await?,
        repair.version_before + 1,
        "the repaired admin config is republished"
    );

    Ok(())
}

/// Registers an expected switch whose explored endpoint has completed
/// preingestion, so the next switch pass creates it.
async fn register_ingestible_switch(
    env: &Env,
    serial_number: &str,
    bmc_mac_address: MacAddress,
) -> Result<IpAddr, Box<dyn std::error::Error>> {
    let bmc_ip = discover_bmc(
        env.api(),
        env.underlay_segment,
        bmc_mac_address,
        "NVIDIA/OOB",
    )
    .await;
    let report = super::env::explored_managed_switch_fixture(bmc_mac_address, Some(serial_number));
    let mut txn = env.pool.txn_begin().await?;
    db::expected_switch::create(
        &mut txn,
        super::env::expected_switch_fixture(bmc_mac_address, bmc_mac_address, serial_number),
    )
    .await?;
    db::explored_endpoints::insert(bmc_ip, &report, false, txn.as_mut()).await?;
    db::explored_endpoints::set_preingestion_complete(bmc_ip, txn.as_mut()).await?;
    txn.commit().await?;
    Ok(bmc_ip)
}

async fn switch_count(pool: &PgPool) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM switches")
        .fetch_one(pool)
        .await?)
}

async fn register_ingestible_power_shelf(
    env: &Env,
    serial_number: &str,
    bmc_mac_address: MacAddress,
) -> Result<IpAddr, Box<dyn std::error::Error>> {
    let bmc_ip = discover_bmc(
        env.api(),
        env.underlay_segment,
        bmc_mac_address,
        "NVIDIA/OOB",
    )
    .await;
    let mut txn = env.pool.txn_begin().await?;
    db::expected_power_shelf::create(
        &mut txn,
        model::expected_power_shelf::ExpectedPowerShelf {
            bmc_mac_address,
            serial_number: serial_number.to_string(),
            metadata: model::metadata::Metadata {
                name: serial_number.to_string(),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await?;
    db::explored_endpoints::insert(
        bmc_ip,
        &EndpointExplorationReport {
            endpoint_type: EndpointType::Bmc,
            chassis: vec![Chassis {
                id: "powershelf".to_string(),
                serial_number: Some(serial_number.to_string()),
                ..Default::default()
            }],
            ..Default::default()
        },
        false,
        &mut txn,
    )
    .await?;
    db::explored_endpoints::set_preingestion_complete(bmc_ip, &mut txn).await?;
    txn.commit().await?;
    Ok(bmc_ip)
}

async fn power_shelf_count(pool: &PgPool) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM power_shelves")
        .fetch_one(pool)
        .await?)
}

/// Runs the action after the shared report read, while the first host insert
/// is blocked, then lets the iteration finish.
async fn during_host_creation(
    env: &Env,
    explorer: &TestSiteExplorer,
    action: impl AsyncFnOnce() -> Result<(), Box<dyn std::error::Error>>,
) -> Result<usize, Box<dyn std::error::Error>> {
    let mut gate = env.pool.txn_begin().await?;
    sqlx::query("LOCK TABLE machines IN SHARE MODE")
        .execute(gate.as_mut())
        .await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await?;
    let iteration = explorer.run_single_iteration();
    tokio::pin!(iteration);
    let mut observer = PgPoolReader::from(env.pool.clone());
    tokio::select! {
        result = &mut iteration => panic!("iteration bypassed the machine insert gate: {result:?}"),
        _ = wait_for_blocked_query(&mut observer, gate_pid, "INSERT INTO machines(") => {}
    }

    action().await?;
    gate.rollback().await?;
    let hosts = tokio::time::timeout(Duration::from_secs(30), iteration).await??;
    Ok(hosts.len())
}

async fn complete_devices_during_host_creation(
    env: &Env,
    explorer: &TestSiteExplorer,
    addresses: &[IpAddr],
) -> Result<usize, Box<dyn std::error::Error>> {
    let _admission_test_guard = ADMIN_LOCK_ADMISSION_TEST_SERIAL.lock().await;
    let before = db::explored_endpoints::find_by_ips(&env.pool, addresses.to_vec()).await?;
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_for_addresses(
        addresses,
        PreingestionState::Initial,
        &mut txn,
    )
    .await?;
    txn.commit().await?;

    during_host_creation(env, explorer, async || {
        let mut txn = env.pool.txn_begin().await?;
        for address in addresses {
            db::explored_endpoints::set_preingestion_complete(*address, txn.as_mut()).await?;
        }
        txn.commit().await?;
        let completed = db::explored_endpoints::find_by_ips(&env.pool, addresses.to_vec()).await?;
        assert_eq!(completed.len(), addresses.len());
        for endpoint in completed {
            assert_eq!(endpoint.preingestion_state, PreingestionState::Complete);
            assert_eq!(
                endpoint.report_version,
                before
                    .iter()
                    .find(|old| old.address == endpoint.address)
                    .unwrap()
                    .report_version,
                "readiness changes independently of the report version"
            );
        }
        Ok(())
    })
    .await
}

#[sqlx_test]
async fn test_switch_creation_uses_report_refreshed_during_host_creation(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let _admission_test_guard = ADMIN_LOCK_ADMISSION_TEST_SERIAL.lock().await;
    let env = Env::new(pool).await;
    let hosts = [ingestible_host(ExpectedMachineData::default())];
    let (fixtures, endpoints) = register_ingestible_hosts(&env, &hosts).await?;
    let bmc_mac = "B8:3F:D2:90:97:C0".parse()?;
    let switch_ip = register_ingestible_switch(&env, "SW-OLD", bmc_mac).await?;
    let refreshed_report =
        super::env::explored_managed_switch_fixture(bmc_mac, Some("SW-REFRESHED"));
    let refreshed_id = refreshed_report.clone().generate_switch_id()?.unwrap();
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            switch_and_power_shelf_pass_interval: Duration::ZERO,
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);

    let identified_host_count = during_host_creation(&env, &explorer, async || {
        explorer.insert_endpoint_result(switch_ip, Ok(refreshed_report));
        // RefreshEndpointReport does not take the iteration work lock, so an
        // operator can replace a completed report during host creation.
        let refreshed = tokio::time::timeout(
            Duration::from_secs(30),
            explorer
                .endpoint_exploration_service()
                .refresh_endpoint_report(switch_ip, env.api().instrumentation()),
        )
        .await??;
        assert_eq!(
            refreshed.report.clone().generate_switch_id()?,
            Some(refreshed_id)
        );
        assert_eq!(
            refreshed.preingestion_state,
            model::site_explorer::PreingestionState::Complete
        );
        Ok(())
    })
    .await?;
    assert_eq!(identified_host_count, fixtures.len());
    assert!(
        explorer
            .endpoint_explorer()
            .redfish_get_power_state_calls
            .lock()
            .unwrap()
            .iter()
            .all(|address| address.ip() != switch_ip),
        "switch reports must not enter host power checks"
    );
    assert_eq!(ingested_host_count(&env.pool, &fixtures).await?, 1);
    assert_eq!(
        db::switch::find_ids(&env.pool, Default::default()).await?,
        vec![refreshed_id],
        "creation must use the report already refreshed before its final pass"
    );
    Ok(())
}

/// Without an intermediate pass, devices absent from the completed candidate
/// list are picked up by the next iteration's post-probe read.
#[sqlx_test]
async fn test_device_readiness_after_the_shared_read_waits_for_the_next_iteration(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let hosts = [ingestible_host(ExpectedMachineData::default())];
    let (fixtures, endpoints) = register_ingestible_hosts(&env, &hosts).await?;
    let switch_ip =
        register_ingestible_switch(&env, "SW-LATE", "B8:3F:D2:90:97:C0".parse()?).await?;
    let shelf_ip =
        register_ingestible_power_shelf(&env, "PS-LATE", "B8:3F:D2:90:97:C2".parse()?).await?;
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            switch_and_power_shelf_pass_interval: Duration::ZERO,
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);

    assert_eq!(
        complete_devices_during_host_creation(&env, &explorer, &[switch_ip, shelf_ip]).await?,
        fixtures.len()
    );

    assert_eq!(ingested_host_count(&env.pool, &fixtures).await?, 1);
    assert_eq!(switch_count(&env.pool).await?, 0);
    assert_eq!(power_shelf_count(&env.pool).await?, 0);
    explorer.run_single_iteration().await?;
    assert_eq!(switch_count(&env.pool).await?, 1);
    assert_eq!(power_shelf_count(&env.pool).await?, 1);
    Ok(())
}

#[sqlx_test]
async fn test_selected_devices_accept_aliases_completed_during_host_creation(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::allocation_type::AllocationType;

    let env = Env::new(pool).await;
    let hosts = [ingestible_host(ExpectedMachineData::default())];
    let (fixtures, endpoints) = register_ingestible_hosts(&env, &hosts).await?;
    let switch_mac = "B8:3F:D2:90:97:C0".parse()?;
    let shelf_mac = "B8:3F:D2:90:97:C2".parse()?;
    let switch_ip = register_ingestible_switch(&env, "SW-ALIAS-LATE", switch_mac).await?;
    let shelf_ip = register_ingestible_power_shelf(&env, "PS-ALIAS-LATE", shelf_mac).await?;
    let switch_alias: IpAddr = "2001:db8::97c0".parse()?;
    let shelf_alias: IpAddr = "2001:db8::97c2".parse()?;

    // Each device has one completed candidate before the shared read. Its
    // second address will complete only after host creation has started.
    let mut txn = env.pool.txn_begin().await?;
    for (bmc_mac, address, alias) in [
        (switch_mac, switch_ip, switch_alias),
        (shelf_mac, shelf_ip, shelf_alias),
    ] {
        let interfaces = db::machine_interface::find_by_mac_address(&mut *txn, bmc_mac).await?;
        let interface = interfaces.first().expect("DHCP created the BMC interface");
        db::machine_interface_address::insert(&mut txn, interface.id, alias, AllocationType::Dhcp)
            .await?;
        let reports = db::explored_endpoints::find_by_ips(&mut *txn, vec![address]).await?;
        let report = &reports.first().expect("the candidate report exists").report;
        db::explored_endpoints::insert(alias, report, false, &mut txn).await?;
    }
    txn.commit().await?;

    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            switch_and_power_shelf_pass_interval: Duration::ZERO,
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);

    assert_eq!(
        complete_devices_during_host_creation(&env, &explorer, &[switch_alias, shelf_alias])
            .await?,
        fixtures.len()
    );
    assert_eq!(ingested_host_count(&env.pool, &fixtures).await?, 1);
    assert_eq!(
        switch_count(&env.pool).await?,
        1,
        "the selected switch is created after its alias completes in the same iteration"
    );
    assert_eq!(
        power_shelf_count(&env.pool).await?,
        1,
        "the selected shelf is created after its alias completes in the same iteration"
    );
    Ok(())
}

/// The switch and power shelf pass runs between host creations once the
/// interval has elapsed, so devices that completed preingestion are created
/// while hosts are still being created, and each per-run cap holds
/// across the passes of one run.
#[sqlx_test]
async fn test_create_machines_runs_device_passes_between_hosts(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let hosts = (0..3)
        .map(|_| ingestible_host(ExpectedMachineData::default()))
        .collect::<Vec<_>>();
    let (fixtures, endpoints) = register_ingestible_hosts(&env, &hosts).await?;
    let switch_ips = [
        register_ingestible_switch(&env, "SW-SN-001", "B8:3F:D2:90:97:C0".parse()?).await?,
        register_ingestible_switch(&env, "SW-SN-002", "B8:3F:D2:90:97:C2".parse()?).await?,
    ];
    let shelf_ips = [
        register_ingestible_power_shelf(&env, "PS-SN-001", "B8:3F:D2:90:97:C4".parse()?).await?,
        register_ingestible_power_shelf(&env, "PS-SN-002", "B8:3F:D2:90:97:C6".parse()?).await?,
    ];

    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machine_creation_concurrency: 1,
            switches_created_per_run: 1,
            power_shelves_created_per_run: 1,
            switch_and_power_shelf_pass_interval: Duration::from_nanos(1),
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);
    let (capture_guard, read_logs) = capture_logs_on_current_thread();
    assert_eq!(
        complete_devices_during_host_creation(&env, &explorer, &[switch_ips, shelf_ips].concat())
            .await?,
        fixtures.len()
    );
    drop(capture_guard);
    let logs = read_logs();

    // These records are emitted after creation commits. The switch must be
    // created between hosts, before the end-of-run pass can create it.
    let creations = logs
        .iter()
        .filter_map(|log| match log.message.as_str() {
            "Created managed host from explored endpoint" => Some("host"),
            "Created managed switch from explored endpoint" => Some("switch"),
            "Created power shelf" => Some("power shelf"),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(creations, ["host", "power shelf", "switch", "host", "host"]);

    assert_eq!(
        ingested_host_count(&env.pool, &fixtures).await?,
        hosts.len()
    );
    // One pass after each host that left another host to create, then the
    // end-of-run pass.
    let create_switches_passes = env
        .test_harness
        .test_meter
        .parsed_metrics("carbide_site_explorer_phase_latency_milliseconds_count")
        .into_iter()
        .find(|(attributes, _)| attributes.contains("phase=\"create_switches\""))
        .map(|(_, count)| count);
    assert_eq!(
        create_switches_passes.as_deref(),
        Some("3"),
        "two passes between the three hosts plus the end-of-run pass"
    );
    assert_eq!(
        switch_count(&env.pool).await?,
        1,
        "the per-run switch cap holds across the passes of one run"
    );
    assert_eq!(
        power_shelf_count(&env.pool).await?,
        1,
        "the per-run shelf cap holds across the passes of one run"
    );

    explorer.run_single_iteration().await?;
    assert_eq!(
        switch_count(&env.pool).await?,
        2,
        "the next run creates the remaining switch"
    );
    assert_eq!(power_shelf_count(&env.pool).await?, 2);

    Ok(())
}

/// Once a periodic pass has run, the final pass must read again. Complete
/// these devices while the last host is blocked, after the periodic selection.
#[sqlx_test]
async fn test_final_device_pass_reads_fresh_after_a_periodic_pass(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let _admission_test_guard = ADMIN_LOCK_ADMISSION_TEST_SERIAL.lock().await;
    let env = Env::new(pool).await;
    let rack_a = RackId::new(format!("rack-a-{}", uuid::Uuid::new_v4()));
    let rack_b = RackId::new(format!("rack-b-{}", uuid::Uuid::new_v4()));
    create_expected_racks(&env.pool, &[&rack_a, &rack_b]).await?;
    let hosts = [&rack_a, &rack_b].map(|rack_id| {
        ingestible_host(ExpectedMachineData {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        })
    });
    let (fixtures, endpoints) = register_ingestible_hosts(&env, &hosts).await?;
    let switch_mac = "B8:3F:D2:90:97:C0".parse()?;
    let shelf_mac = "B8:3F:D2:90:97:C2".parse()?;
    let switch_ip = register_ingestible_switch(&env, "SW-FINAL", switch_mac).await?;
    let shelf_ip = register_ingestible_power_shelf(&env, "PS-FINAL", shelf_mac).await?;
    let addresses = [switch_ip, shelf_ip];
    let mut txn = env.pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_for_addresses(
        &addresses,
        PreingestionState::Initial,
        &mut txn,
    )
    .await?;
    txn.commit().await?;

    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            machine_creation_concurrency: 1,
            switch_and_power_shelf_pass_interval: Duration::from_nanos(1),
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);
    let mut gate = hold_dpu_machine_row(&env.pool, &fixtures[1]).await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await?;
    let iteration = explorer.run_single_iteration();
    tokio::pin!(iteration);
    let mut observer = PgPoolReader::from(env.pool.clone());
    tokio::select! {
        result = &mut iteration => panic!("iteration bypassed the last host gate: {result:?}"),
        _ = wait_for_blocked_query(&mut observer, gate_pid, "INSERT INTO machines(") => {}
    }
    assert_eq!(ingested_host_count(&env.pool, &fixtures[..1]).await?, 1);
    assert_eq!(switch_count(&env.pool).await?, 0);
    assert_eq!(power_shelf_count(&env.pool).await?, 0);

    let mut txn = env.pool.txn_begin().await?;
    for address in addresses {
        db::explored_endpoints::set_preingestion_complete(address, &mut txn).await?;
    }
    txn.commit().await?;
    gate.rollback().await?;
    let identified_hosts = tokio::time::timeout(Duration::from_secs(30), iteration).await??;
    assert_eq!(identified_hosts.len(), fixtures.len());
    assert_eq!(ingested_host_count(&env.pool, &fixtures).await?, 2);
    let expected_switch_id =
        super::env::explored_managed_switch_fixture(switch_mac, Some("SW-FINAL"))
            .generate_switch_id()?
            .unwrap();
    assert_eq!(
        db::switch::find_ids(&env.pool, Default::default()).await?,
        vec![expected_switch_id]
    );
    let shelf = db::power_shelf::find_by_bmc_mac_address(&env.pool, shelf_mac)
        .await?
        .expect("the final pass creates the newly ready shelf");
    assert_eq!(
        shelf.id,
        model::power_shelf::power_shelf_id::from_hardware_info(
            "PS-FINAL",
            "NVIDIA",
            "PowerShelf",
            carbide_uuid::power_shelf::PowerShelfIdSource::ProductBoardChassisSerial,
            carbide_uuid::power_shelf::PowerShelfType::Rack,
        )?
    );
    let device_passes = env
        .test_harness
        .test_meter
        .parsed_metrics("carbide_site_explorer_phase_latency_milliseconds_count")
        .into_iter()
        .find(|(attributes, _)| attributes.contains("phase=\"create_switches\""))
        .map(|(_, count)| count);
    assert_eq!(
        device_passes.as_deref(),
        Some("2"),
        "one periodic pass and the final pass"
    );
    Ok(())
}

async fn interface_machine_id(
    pool: &PgPool,
    mac_address: MacAddress,
) -> Result<Option<MachineId>, Box<dyn std::error::Error>> {
    let interfaces = db::machine_interface::find_by_mac_address(pool, mac_address).await?;
    let [interface] = interfaces.as_slice() else {
        panic!("expected one interface for {mac_address}, got {interfaces:#?}");
    };
    Ok(interface.machine_id)
}

/// Detaches an interface from its machine, as if it had never been linked.
async fn unlink_machine_interface(
    pool: &PgPool,
    mac_address: MacAddress,
) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query(
        "UPDATE machine_interfaces
         SET machine_id = NULL, attached_dpu_machine_id = NULL, association_type = 'None'
         WHERE mac_address = $1",
    )
    .bind(mac_address)
    .execute(pool)
    .await?;
    Ok(())
}

#[sqlx_test]
async fn test_machine_creator_rejects_partial_dpu_machine_set(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const NUM_DPUS: usize = 2;

    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());
    let mock_host = ManagedHostConfig::default().with_dpu_count(NUM_DPUS);
    let mut fixture = explored_host_fixture(&env, &mock_host).await;

    // Ingest an earlier report containing only the first DPU so that both its machine and its
    // host association exist. The complete report below should then be rejected as a partial set.
    let partial_host = ExploredManagedHost {
        host_bmc_ip: fixture.host.host_bmc_ip,
        dpus: vec![fixture.host.dpus[0].clone()],
    };
    let mut partial_host_report = fixture.host_report.clone();
    assert!(
        creator
            .create_managed_host(
                &partial_host,
                &mut partial_host_report,
                Some(&expected_machine(&mock_host)),
                &env.pool,
            )
            .await?
    );

    creator
        .create_managed_host(
            &fixture.host,
            &mut fixture.host_report,
            Some(&expected_machine(&mock_host)),
            &env.pool,
        )
        .await
        .expect_err("a partial DPU machine set should be rejected");

    assert!(
        db::machine::find_one(
            &env.pool,
            &fixture.dpu_machine_ids[&1],
            MachineSearchConfig::default(),
        )
        .await?
        .is_none()
    );

    Ok(())
}

#[sqlx_test]
async fn test_machine_creator_creates_managed_host_with_dpf_disabled(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());

    let mock_dpu = DpuConfig::with_serial("MT2328XZ185R".to_string());
    let mock_host = ManagedHostConfig {
        expected_machine_data: Some(ExpectedMachineData {
            dpf_enabled: Some(false),
            ..Default::default()
        }),
        ..ManagedHostConfig::default().with_dpus(vec![mock_dpu.clone()])
    };
    let mut fixture = explored_host_fixture(&env, &mock_host).await;

    assert!(
        creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected_machine(&mock_host)),
                &env.pool,
            )
            .await?
    );

    let machines = db::machine::find(
        &env.pool,
        ObjectFilter::<MachineId>::All,
        MachineSearchConfig {
            include_predicted_host: true,
            ..Default::default()
        },
    )
    .await?;

    assert_eq!(machines.len(), 2);
    for machine in machines {
        if machine.is_dpu() {
            // DPU has no expected-machine entry, so it always defaults to `true`.
            assert!(machine.config.dpf.enabled);
        } else {
            // Host has expected-machine entry with `dpf_enabled: Some(false)`.
            assert!(!machine.config.dpf.enabled);
        }
    }

    Ok(())
}

#[sqlx_test]
async fn test_machine_creator_creates_managed_host_with_dpf_enabled(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let creator = machine_creator_with_dpf(&env, machine_creator_config(), true);

    let mock_dpu = DpuConfig::with_serial("MT2328XZ185R".to_string());
    let mock_host = ManagedHostConfig {
        expected_machine_data: Some(ExpectedMachineData {
            dpf_enabled: Some(true),
            ..Default::default()
        }),
        ..ManagedHostConfig::default().with_dpus(vec![mock_dpu.clone()])
    };
    let mut fixture = explored_host_fixture(&env, &mock_host).await;

    assert!(
        creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected_machine(&mock_host)),
                &env.pool,
            )
            .await?
    );

    let machines = db::machine::find(
        &env.pool,
        ObjectFilter::<MachineId>::All,
        MachineSearchConfig {
            include_predicted_host: true,
            ..Default::default()
        },
    )
    .await?;

    assert_eq!(machines.len(), 2);
    for machine in machines {
        assert!(machine.config.dpf.enabled);
        if !machine.is_dpu() {
            assert!(machine.config.dpf.used_for_ingestion);
        }
    }

    Ok(())
}

/// `create_managed_host` must refuse to create a Managed Host when no
/// `expected_machines` entry is supplied.
#[sqlx_test]
async fn test_machine_creator_rejects_unexpected_host(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());

    let mock_host = ManagedHostConfig::default();
    let mut fixture = explored_host_fixture(&env, &mock_host).await;

    assert!(
        !creator
            .create_managed_host(&fixture.host, &mut fixture.host_report, None, &env.pool,)
            .await?
    );

    let machines = db::machine::find(
        &env.pool,
        ObjectFilter::<MachineId>::All,
        MachineSearchConfig {
            include_predicted_host: true,
            ..Default::default()
        },
    )
    .await?;
    assert_eq!(
        machines.len(),
        0,
        "expected no Machine rows for an unexpected host, got {machines:#?}"
    );

    Ok(())
}

#[sqlx_test]
async fn test_zero_dpu_loopback_reservations_follow_host_policy(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::expected_machine::DpuLoopbackReservation;
    use model::resource_pool::ResourcePoolEntryState;

    let env = Env::new(pool).await;
    let common_pools = env.api().common_pools();
    let loopback_pool = common_pools.ethernet.pool_loopback_ip.as_ref();

    for (scenario, policy, site_policy, suffix, should_create) in [
        ("managed", HostDpuPolicy::Manage, None, 30, false),
        ("host Nic", HostDpuPolicy::Nic, None, 31, true),
        ("host Ignore", HostDpuPolicy::Ignore, None, 32, true),
        (
            "inherited Nic",
            HostDpuPolicy::Manage,
            Some(HostDpuPolicy::Nic),
            33,
            true,
        ),
        (
            "inherited Ignore",
            HostDpuPolicy::Manage,
            Some(HostDpuPolicy::Ignore),
            34,
            true,
        ),
    ] {
        let creator = machine_creator(
            &env,
            SiteExplorerConfig {
                dpu_policy: site_policy,
                ..machine_creator_config()
            },
        );
        let reservation = DpuLoopbackReservation {
            dpu_oob_net0_mac_address: DpuConfig::default().oob_mac_address,
            loopback_ipv4: Some(std::net::Ipv4Addr::new(192, 0, 2, suffix)),
            loopback_ipv6: None,
        };
        let host = ManagedHostConfig {
            dpus: vec![],
            ..ManagedHostConfig::default()
        }
        .with_expected_machine_data(ExpectedMachineData {
            dpu_policy: policy,
            serial_number: format!("LOOPBACK-POLICY-{suffix}"),
            interfaces: reservation.interfaces().collect(),
            ..Default::default()
        });
        let expected = expected_machine(&host);
        let address = IpAddr::V4(reservation.loopback_ipv4.unwrap());
        let mut txn = env.pool.txn_begin().await?;
        db::resource_pool::populate(loopback_pool, &mut txn, vec![address], false).await?;
        db::expected_machine::create(&mut txn, expected.clone()).await?;
        txn.commit().await?;
        let mut fixture = explored_host_fixture(&env, &host).await;

        let result = creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected),
                &env.pool,
            )
            .await;
        if should_create {
            assert!(result?, "{scenario} should allow zero-DPU ingestion");
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("DPU loopback declarations exist but discovery reported no DPUs"),
                "{scenario} must reject unmatched reservations"
            );
        }

        let host_id = db::machine_topology::find_machine_id_by_bmc_mac::<HostMachineId>(
            &env.pool,
            host.bmc_mac_address,
        )
        .await?;
        assert_eq!(host_id.is_some(), should_create, "{scenario}");
        if let Some(host_id) = host_id {
            assert!(
                db::machine::find_one(
                    &env.pool,
                    &host_id,
                    MachineSearchConfig {
                        include_predicted_host: true,
                        ..Default::default()
                    },
                )
                .await?
                .is_some(),
                "{scenario} must persist the host"
            );
        }
        assert_eq!(
            db::expected_dpu_loopback_reservation::find_for_machine(
                &env.pool,
                host.bmc_mac_address,
            )
            .await?,
            vec![reservation],
            "{scenario} must preserve reservation intent"
        );
        assert!(matches!(
            db::resource_pool::find_value_in_pool(loopback_pool, &env.pool, &address)
                .await?
                .unwrap()
                .state,
            ResourcePoolEntryState::Free
        ));
    }
    Ok(())
}

#[sqlx_test]
async fn test_machine_creator_applies_multi_dpu_loopback_reservations(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use model::expected_machine::{DpuLoopbackReservation, ExpectedMachine};
    use model::hardware_info::HardwareInfo;
    use model::machine::machine_id::from_hardware_info;

    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());

    let dpu_a = DpuConfig::with_serial("SER-DPU-A".to_string());
    let dpu_b = DpuConfig::with_serial("SER-DPU-B".to_string());
    let mock_host = ManagedHostConfig::default().with_dpus(vec![dpu_b.clone(), dpu_a.clone()]);
    let mut fixture = explored_host_fixture(&env, &mock_host).await;

    // Reservable (non-auto-assign) addresses, one IPv4 + one IPv6 per DPU.
    let a_v4 = Ipv4Addr::new(172, 30, 0, 10);
    let a_v6: Ipv6Addr = "2001:db8:1::a".parse()?;
    let b_v4 = Ipv4Addr::new(172, 30, 0, 11);
    let b_v6: Ipv6Addr = "2001:db8:1::b".parse()?;
    let common_pools = env.api().common_pools();
    let mut txn = env.pool.txn_begin().await?;
    db::resource_pool::populate(
        common_pools.ethernet.pool_loopback_ip.as_ref(),
        &mut txn,
        vec![IpAddr::V4(a_v4), IpAddr::V4(b_v4)],
        false,
    )
    .await?;
    db::resource_pool::populate(
        common_pools.ethernet.pool_loopback_ip_v6.as_ref(),
        &mut txn,
        vec![a_v6, b_v6],
        false,
    )
    .await?;

    // Persist the host expected machine with a reservation per DPU OS/admin MAC. Site
    // Explorer resolves them from the database, not the passed-in snapshot.
    db::expected_machine::create(
        &mut txn,
        ExpectedMachine {
            id: None,
            bmc_mac_address: mock_host.bmc_mac_address,
            data: ExpectedMachineData {
                interfaces: [
                    DpuLoopbackReservation {
                        dpu_oob_net0_mac_address: dpu_a.oob_mac_address,
                        loopback_ipv4: Some(a_v4),
                        loopback_ipv6: Some(a_v6),
                    },
                    DpuLoopbackReservation {
                        dpu_oob_net0_mac_address: dpu_b.oob_mac_address,
                        loopback_ipv4: Some(b_v4),
                        loopback_ipv6: Some(b_v6),
                    },
                ]
                .iter()
                .flat_map(DpuLoopbackReservation::interfaces)
                .collect(),
                ..Default::default()
            },
        },
    )
    .await?;
    txn.commit().await?;

    let saved_dpus = fixture.host.dpus.clone();
    // No OS/admin MAC, a later-only match, and a MAC selected by both DPUs
    // must all defer creation.
    for (first_oob_mac, diagnostic) in [
        (None, "selected OS/admin MACs: []"),
        (Some(dpu_a.bmc_mac_address), "0 matching DPUs"),
        (
            Some(dpu_a.oob_mac_address.min(dpu_b.oob_mac_address)),
            "2 matching DPUs",
        ),
    ] {
        fixture.host.dpus = saved_dpus.clone();
        for dpu in &mut fixture.host.dpus {
            let report = Arc::make_mut(&mut dpu.report);
            for system in &mut report.systems {
                if first_oob_mac.is_none() {
                    system.ethernet_interfaces.clear();
                    continue;
                }
                system.ethernet_interfaces.insert(
                    0,
                    model::site_explorer::EthernetInterface {
                        id: Some("oob_duplicate".to_string()),
                        mac_address: first_oob_mac,
                        ..Default::default()
                    },
                );
            }
        }
        let error = creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected_machine(&mock_host)),
                &env.pool,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{error}");
        assert!(
            db::machine::find_one(
                &env.pool,
                &from_hardware_info(&HardwareInfo::from(&dpu_a))?,
                MachineSearchConfig {
                    include_dpus: true,
                    ..Default::default()
                }
            )
            .await?
            .is_none()
        );
    }
    fixture.host.dpus = saved_dpus;
    let trailing_mac: MacAddress = "02:00:00:00:00:fe".parse()?;
    Arc::make_mut(&mut fixture.host.dpus[0].report).systems[0]
        .ethernet_interfaces
        .push(model::site_explorer::EthernetInterface {
            id: Some("oob_net1".to_string()),
            mac_address: Some(trailing_mac),
            ..Default::default()
        });

    assert!(
        creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected_machine(&mock_host)),
                &env.pool,
            )
            .await?
    );

    // Each DPU machine holds the pair selected by its OS/admin MAC.
    let search = MachineSearchConfig {
        include_dpus: true,
        ..Default::default()
    };
    for (dpu, expected_v4, expected_v6) in [(&dpu_a, a_v4, a_v6), (&dpu_b, b_v4, b_v6)] {
        let dpu_id = from_hardware_info(&HardwareInfo::from(dpu))?;
        let prediction =
            db::predicted_machine_interface::find_by_mac_address(&env.pool, dpu.oob_mac_address)
                .await?
                .expect("creation predicts each selected OS/admin MAC");
        assert_eq!(prediction.machine_id, dpu_id);
        let machine = db::machine::find_one(&env.pool, &dpu_id, search.clone())
            .await?
            .unwrap_or_else(|| panic!("DPU {} must exist", dpu.serial));
        assert_eq!(
            machine.network_config.loopback_ip,
            Some(IpAddr::V4(expected_v4)),
            "DPU {} must receive its reserved IPv4 loopback",
            dpu.serial,
        );
        assert_eq!(
            machine.network_config.loopback_ip_v6,
            Some(expected_v6),
            "DPU {} must receive its reserved IPv6 loopback",
            dpu.serial,
        );
    }
    assert!(
        db::predicted_machine_interface::find_by_mac_address(&env.pool, trailing_mac)
            .await?
            .is_none(),
        "a later OOB MAC must not be claimed instead of or alongside the selected MAC",
    );

    // Future ingestion declarations must neither readdress existing DPUs nor
    // prevent the ordinary repair of their interface ownership.
    let future_address = Ipv4Addr::new(172, 30, 0, 12);
    let mut txn = env.pool.txn_begin().await?;
    db::resource_pool::populate(
        common_pools.ethernet.pool_loopback_ip.as_ref(),
        &mut txn,
        vec![IpAddr::V4(future_address)],
        false,
    )
    .await?;
    let mut expected =
        db::expected_machine::find_by_bmc_mac_address(&mut *txn, mock_host.bmc_mac_address)
            .await?
            .expect("reservation host exists");
    expected
        .data
        .interfaces
        .retain(|interface| !interface.role.is_dpu_loopback());
    expected.data.interfaces.extend(
        DpuLoopbackReservation {
            dpu_oob_net0_mac_address: DpuConfig::default().oob_mac_address,
            loopback_ipv4: Some(future_address),
            loopback_ipv6: None,
        }
        .interfaces(),
    );
    expected.data.replace_dpu_loopbacks = true;
    db::expected_machine::update(&mut txn, &expected).await?;
    let prediction =
        db::predicted_machine_interface::find_by_mac_address(&mut txn, dpu_a.oob_mac_address)
            .await?
            .expect("creation records DPU OS interface ownership");
    db::predicted_machine_interface::delete(&prediction, &mut txn).await?;
    txn.commit().await?;

    assert!(
        !creator
            .create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected_machine(&mock_host)),
                &env.pool,
            )
            .await?,
        "creation skips an ingested host without consuming future declarations"
    );
    let mut endpoints = vec![(fixture.host.host_bmc_ip, fixture.host_report.clone())];
    endpoints.extend(
        fixture
            .host
            .dpus
            .iter()
            .map(|dpu| (dpu.bmc_ip, (*dpu.report).clone())),
    );
    let mut txn = env.pool.txn_begin().await?;
    assert!(
        db::predicted_machine_interface::find_by_mac_address(&mut txn, dpu_a.oob_mac_address)
            .await?
            .is_none(),
        "creation leaves existing DPU ownership to the independent reconciler"
    );
    for (address, report) in &endpoints {
        db::explored_endpoints::insert(*address, report, false, &mut txn).await?;
        db::explored_endpoints::set_preingestion_complete(*address, &mut txn).await?;
    }
    db::explored_endpoints::request_exploration_for_addresses(
        &[fixture.host.host_bmc_ip],
        &mut txn,
    )
    .await?;
    txn.commit().await?;
    let explorer = super::env::test_site_explorer(
        &env.test_harness,
        SiteExplorerConfig {
            explorations_per_run: 0,
            create_machines: Arc::new(false.into()),
            ..Default::default()
        },
    );
    explorer.insert_endpoints(endpoints);
    explorer.run_single_iteration().await?;

    assert_eq!(
        db::predicted_machine_interface::find_by_mac_address(&env.pool, dpu_a.oob_mac_address)
            .await?
            .expect("repair restores DPU OS interface ownership")
            .machine_id,
        from_hardware_info(&HardwareInfo::from(&dpu_a))?,
    );
    for (dpu, expected_v4, expected_v6) in [(&dpu_a, a_v4, a_v6), (&dpu_b, b_v4, b_v6)] {
        let machine = db::machine::find_one(
            &env.pool,
            &from_hardware_info(&HardwareInfo::from(dpu))?,
            search.clone(),
        )
        .await?
        .expect("repair preserves both DPUs");
        assert_eq!(
            machine.network_config.loopback_ip,
            Some(IpAddr::V4(expected_v4))
        );
        assert_eq!(machine.network_config.loopback_ip_v6, Some(expected_v6));
    }
    assert!(matches!(
        db::resource_pool::find_value_in_pool(
            common_pools.ethernet.pool_loopback_ip.as_ref(),
            &env.pool,
            &IpAddr::V4(future_address),
        )
        .await?
        .expect("future reserved address remains in the pool")
        .state,
        model::resource_pool::ResourcePoolEntryState::Free
    ));

    Ok(())
}

#[sqlx_test]
async fn test_dpu_loopback_reservation_requires_ownership_at_creation(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::expected_machine::DpuLoopbackReservation;
    use model::hardware_info::HardwareInfo;
    use model::machine::machine_id::from_hardware_info;
    use model::resource_pool::ResourcePoolEntryState;

    let env = Env::new(pool).await;
    let creator = machine_creator(&env, machine_creator_config());
    let host = ManagedHostConfig::default();
    let mut fixture = explored_host_fixture(&env, &host).await;
    let mac = host.dpus[0].oob_mac_address;
    let mut expected = expected_machine(&host);
    let address = "2001:db8:1::a".parse()?;
    expected.data.interfaces.extend(
        DpuLoopbackReservation {
            dpu_oob_net0_mac_address: mac,
            loopback_ipv4: None,
            loopback_ipv6: Some(address),
        }
        .interfaces(),
    );
    let pool_v6 = env
        .api()
        .common_pools()
        .ethernet
        .pool_loopback_ip_v6
        .as_ref();
    let foreign_dpu = from_hardware_info(&HardwareInfo::from(&DpuConfig::with_serial(
        "FOREIGN-DPU".to_string(),
    )))?;
    dhcp_discover_dpu_oob_iface(env.api(), env.underlay_segment, mac).await;
    let mut txn = env.pool.txn_begin().await?;
    db::expected_machine::create(&mut txn, expected.clone()).await?;
    db::resource_pool::populate(pool_v6, &mut txn, vec![address], false).await?;
    db::machine::create(
        &mut txn,
        None,
        &foreign_dpu,
        ManagedHostState::Created,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    assert!(
        db::machine_interface::ensure_dpu_oob_interface_ownership(&mut txn, &foreign_dpu, mac)
            .await?
    );
    txn.commit().await?;

    let error = creator
        .create_managed_host(
            &fixture.host,
            &mut fixture.host_report,
            Some(&expected),
            &env.pool,
        )
        .await
        .expect_err("the report MAC already belongs to a different DPU");
    assert!(
        error
            .to_string()
            .contains(&format!("cannot verify ownership of loopback MAC {mac}"))
    );
    let interfaces = db::machine_interface::find_by_mac_address(&env.pool, mac).await?;
    assert_eq!(interfaces.len(), 1);
    assert_eq!(interfaces[0].machine_id, Some(foreign_dpu));
    // IPv6 attaches during DPU insertion, before the ownership check.
    assert!(
        db::machine::find_one(
            &env.pool,
            &fixture.dpu_machine_ids[&0],
            MachineSearchConfig {
                include_dpus: true,
                ..Default::default()
            },
        )
        .await?
        .is_none()
    );
    assert!(matches!(
        db::resource_pool::find_value_in_pool(pool_v6, &env.pool, &address)
            .await?
            .expect("the IPv6 reservation remains in the pool")
            .state,
        ResourcePoolEntryState::Free
    ));
    Ok(())
}

/// Preparation must recheck the complete host reservation set, including a
/// sibling declaration added or removed while allocation preparation waits.
#[sqlx_test]
async fn test_machine_creator_retries_changed_loopback_reservation_set(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::net::Ipv4Addr;

    use model::expected_machine::DpuLoopbackReservation;
    use model::resource_pool::{OwnerType, ResourcePoolEntryState};

    let env = Env::new(pool).await;
    // Four preparations plus the gate occupy the fixture's five connections.
    // Keep lock observations and intent edits on a separate connection.
    let control = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(env.pool.connect_options().as_ref().clone())
        .await?;
    let creator = machine_creator(&env, machine_creator_config());
    let common_pools = env.api().common_pools();
    let loopback_pool = common_pools.ethernet.pool_loopback_ip.as_ref();

    for (change, initially_reserved, address_suffix) in
        [("added", false, 40), ("removed", true, 42)]
    {
        let host = ManagedHostConfig::default().with_dpu_count(2);
        let mut fixture = explored_host_fixture(&env, &host).await;
        let a_address = Ipv4Addr::new(172, 30, 0, address_suffix);
        let b_address = Ipv4Addr::new(172, 30, 0, address_suffix + 1);
        let reservations = [
            DpuLoopbackReservation {
                dpu_oob_net0_mac_address: host.dpus[0].oob_mac_address,
                loopback_ipv4: Some(a_address),
                loopback_ipv6: None,
            },
            DpuLoopbackReservation {
                dpu_oob_net0_mac_address: host.dpus[1].oob_mac_address,
                loopback_ipv4: Some(b_address),
                loopback_ipv6: None,
            },
        ];
        let initial = &reservations[..if initially_reserved { 2 } else { 1 }];
        let replacement = &reservations[..if initially_reserved { 1 } else { 2 }];
        let mut expected = expected_machine(&host);
        expected.data.interfaces = initial
            .iter()
            .flat_map(DpuLoopbackReservation::interfaces)
            .collect();
        let mut txn = env.pool.txn_begin().await?;
        db::resource_pool::populate(
            loopback_pool,
            &mut txn,
            vec![IpAddr::V4(a_address), IpAddr::V4(b_address)],
            false,
        )
        .await?;
        db::expected_machine::create(&mut txn, expected.clone()).await?;
        txn.commit().await?;

        let error = {
            // Both ownership lookups happen after capturing host intent. The
            // database gate proves the edit commits during preparation.
            let mut gate = env.pool.txn_begin().await?;
            sqlx::query("LOCK TABLE resource_pool IN ACCESS EXCLUSIVE MODE")
                .execute(&mut *gate)
                .await?;
            let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut *gate)
                .await?;
            let creation = creator.create_managed_host(
                &fixture.host,
                &mut fixture.host_report,
                Some(&expected),
                &env.pool,
            );
            tokio::pin!(creation);
            let mut observer = PgPoolReader::from(control.clone());
            tokio::select! {
                result = &mut creation => panic!("creation bypassed the preparation gate: {result:?}"),
                _ = wait_for_blocked_queries(&mut observer, gate_pid, "SELECT value FROM resource_pool", 2) => {},
            }
            let mut writer = control.txn_begin().await?;
            let mut updated = expected.clone();
            updated.data.interfaces = replacement
                .iter()
                .flat_map(DpuLoopbackReservation::interfaces)
                .collect();
            updated.data.replace_dpu_loopbacks = true;
            db::expected_machine::update(&mut writer, &updated).await?;
            writer.commit().await?;
            gate.commit().await?;

            tokio::time::timeout(Duration::from_secs(10), creation)
                .await?
                .expect_err("changed host intent must defer creation")
        };
        assert!(
            error
                .to_string()
                .contains("DPU loopback declarations changed during preparation; retry creation"),
            "{change}: {error}"
        );
        for machine_id in fixture.dpu_machine_ids.values() {
            assert!(
                db::machine::find_one(&env.pool, machine_id, MachineSearchConfig::default())
                    .await?
                    .is_none(),
                "{change}: failed creation must not persist either DPU"
            );
        }
        assert!(host_links(&env.pool, &host).await?.is_empty());
        for address in [a_address, b_address] {
            assert!(matches!(
                db::resource_pool::find_value_in_pool(
                    loopback_pool,
                    &env.pool,
                    &IpAddr::V4(address),
                )
                .await?
                .expect("reserved address remains in the pool")
                .state,
                ResourcePoolEntryState::Free
            ));
        }

        assert!(
            creator
                .create_managed_host(
                    &fixture.host,
                    &mut fixture.host_report,
                    Some(&expected),
                    &env.pool,
                )
                .await?,
            "{change}: retry must consume the current reservation set"
        );
        for (index, address, reserved) in
            [(0, a_address, true), (1, b_address, !initially_reserved)]
        {
            let machine_id = fixture.dpu_machine_ids[&index];
            let machine =
                db::machine::find_one(&env.pool, &machine_id, MachineSearchConfig::default())
                    .await?
                    .expect("retry creates both DPUs");
            let allocated = machine
                .network_config
                .loopback_ip
                .expect("each DPU receives a loopback");
            let expected_state = if reserved {
                assert_eq!(allocated, IpAddr::V4(address), "{change}");
                ResourcePoolEntryState::Allocated {
                    owner: machine_id.to_string(),
                    owner_type: OwnerType::Machine.to_string(),
                }
            } else {
                assert_ne!(allocated, IpAddr::V4(address), "{change}");
                ResourcePoolEntryState::Free
            };
            assert_eq!(
                db::resource_pool::find_value_in_pool(
                    loopback_pool,
                    &env.pool,
                    &IpAddr::V4(address),
                )
                .await?
                .expect("reserved address remains in the pool")
                .state,
                expected_state,
                "{change}: retry must allocate only current intent"
            );
        }
    }
    control.close().await;
    Ok(())
}
