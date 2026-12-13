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

use std::collections::HashSet;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use ::rpc::forge::forge_server::Forge;
use ::rpc::forge::{
    AdminForceDeleteMachineRequest, IbPartitionStatus, InstancesByIdsRequest, TenantState,
};
use carbide_dpf::DpuDeploymentType;
use carbide_ib_fabric::config::IBFabricConfig;
use carbide_ib_fabric::ib::{self, GetPartitionOptions, IBFabricManager};
use carbide_machine_controller::dpf::{DpfOperations, MockDpfOperations};
use carbide_resource_pool::PoolDefinitionSource;
use carbide_resource_pool::grpc::GrpcResourcePoolError;
use carbide_resource_pool::remote::RemoteResourcePoolError;
use carbide_test_support::Outcome::Yields;
use carbide_test_support::{Case, check_cases_async};
use carbide_uuid::infiniband::IBPartitionId;
use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::{MachineId, MachineIdSubtypeTrait, MachineType};
use carbide_uuid::vpc::VpcPrefixId;
use common::api_fixtures::dpu::create_dpu_machine;
use common::api_fixtures::host::host_discover_dhcp;
use common::api_fixtures::ib_partition::{DEFAULT_TENANT, create_ib_partition};
use common::api_fixtures::instance::{create_instance_with_ib_config, seed_service_vpc_endpoint};
use common::api_fixtures::tpm_attestation::EK_CERT_SERIALIZED;
use common::api_fixtures::vpc::create_vpc;
use common::api_fixtures::{
    TestEnv, TestEnvOverrides, create_managed_host, create_managed_host_multi_dpu,
    create_managed_host_with_dpf, create_test_env, create_test_env_with_overrides, get_config,
    get_instance_type_fixture_id, network_configured_with_health,
};
use config_version::ConfigVersion;
use db::TransactionVending as _;
use model::address_selection_strategy::AddressSelectionStrategy;
use model::hardware_info::TpmEkCertificate;
use model::ib::{DEFAULT_IB_FABRIC_NAME, IbMembership};
use model::ib_partition::PartitionKey;
use model::instance::NewInstance;
use model::instance::config::InstanceConfig;
use model::instance::config::extension_services::InstanceExtensionServicesConfig;
use model::instance::config::infiniband::InstanceInfinibandConfig;
use model::instance::config::network::{InstanceNetworkConfig, NetworkDetails};
use model::instance::config::nvlink::InstanceNvLinkConfig;
use model::instance::config::spx::InstanceSpxConfig;
use model::instance::config::tenant_config::TenantConfig;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{InstanceState, ManagedHostState};
use model::machine_interface::InterfaceType;
use model::machine_interface_address::MachineInterfaceAssociation;
use model::metadata::Metadata;
use model::os::{InlineIpxe, OperatingSystem, OperatingSystemVariant};
use model::resource_pool::allocation::AllocationState;
use model::resource_pool::common::{FNN_ASN, LOOPBACK_IP, VPC_DPU_LOOPBACK};
use model::resource_pool::{OwnerType, ResourcePoolDef, ResourcePoolEntryState, ResourcePoolType};
use model::site_explorer::EndpointExplorationReport;
use model::tenant::TenantOrganizationId;
use sqlx::{PgConnection, Row};
use tonic::Request;

use crate::api::Api;
use crate::attestation as attest;
use crate::tests::common;
use crate::tests::common::resource_pool::RemotePoolFixture;
use crate::tests::dpf::phase_observation;

async fn get_partition_status(api: &Api, ib_partition_id: IBPartitionId) -> IbPartitionStatus {
    let segment = api
        .find_ib_partitions_by_ids(Request::new(rpc::forge::IbPartitionsByIdsRequest {
            ib_partition_ids: vec![ib_partition_id],
            include_history: false,
        }))
        .await
        .unwrap()
        .into_inner()
        .ib_partitions
        .remove(0);

    segment.status.unwrap()
}

/// Force deletion must return each VPC's own grant, including when the provider is down at deletion.
#[crate::sqlx_test]
async fn force_delete_releases_vpc_dpu_loopbacks_through_their_provider(
    database: sqlx::PgPool,
) -> eyre::Result<()> {
    let mut fixture = RemotePoolFixture::start_ipv4_pool(database, VPC_DPU_LOOPBACK).await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let env = &fixture.env;
    let dpu_id = create_dpu_machine(env, &env.managed_host_config()).await;
    // Force deletion also releases the Admin grant that regular host cleanup keeps.
    crate::db_init::create_admin_vpc(&env.api, Some(65_000)).await?;
    let admin = db::network_segment::admin(&env.pool).await?[0]
        .config
        .vpc_id
        .expect("Admin VPC");
    let (tenant, _) = create_vpc(env, "tenant-loopback".into(), None, None).await;
    let associations = [
        fixture.attach_vpc_loopback(dpu_id, admin).await?,
        fixture.attach_vpc_loopback(dpu_id, tenant).await?,
    ];

    // Reject the second intent in either deletion order. The first intent and both
    // deleted associations must roll back together.
    sqlx::query(
        "CREATE UNIQUE INDEX reject_loopback_release ON resource_pool_allocations (state)
         WHERE state = 'release_requested'",
    )
    .execute(&env.pool)
    .await?;
    let error = env
        .api
        .admin_force_delete_machine(Request::new(force_delete_request(&dpu_id)))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    let source = std::error::Error::source(&error).expect("in-process database diagnostic");
    assert!(
        source.to_string().contains("reject_loopback_release"),
        "{source}"
    );
    for (association, saved) in &associations {
        assert_eq!(
            db::vpc_dpu_loopback::find(&env.pool, &dpu_id, &association.vpc_id)
                .await?
                .as_ref(),
            Some(association)
        );
        assert_eq!(
            db::resource_pool::remote::load(&env.pool, saved.allocation_id)
                .await?
                .as_ref(),
            Some(saved)
        );
    }
    sqlx::query("DROP INDEX reject_loopback_release")
        .execute(&env.pool)
        .await?;

    // Deletion commits its release requests before recovery contacts the provider.
    fixture
        .provider
        .release_unavailable
        .store(true, Ordering::SeqCst);
    let recoveries = fixture.provider.recoveries.load(Ordering::SeqCst);
    assert!(force_delete(env, dpu_id.as_machine_id()).await.all_done);
    assert_eq!(
        fixture.provider.recoveries.load(Ordering::SeqCst),
        recoveries
    );
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.provider.local.provisioned_count(), 2);
    for (association, original) in &associations {
        assert!(
            db::vpc_dpu_loopback::find(&env.pool, &dpu_id, &association.vpc_id)
                .await?
                .is_none()
        );
        let queued = db::resource_pool::remote::load(&env.pool, original.allocation_id)
            .await?
            .expect("queued release");
        assert_eq!(queued.allocation_id, original.allocation_id);
        assert_eq!(queued.source, original.source);
        assert_eq!(queued.state, AllocationState::ReleaseRequested);
    }
    let remote = fixture.remote(VPC_DPU_LOOPBACK);
    let id = associations[0].1.allocation_id;
    let before = db::resource_pool::remote::load(&env.pool, id)
        .await?
        .expect("queued grant");
    let error = remote
        .reconcile(id, &fixture.cancel)
        .await
        .expect_err("provider release is unavailable");
    let RemoteResourcePoolError::Provider(GrpcResourcePoolError::Rpc(status)) = error else {
        panic!("expected the injected provider failure: {error:?}");
    };
    assert_eq!(status.code(), tonic::Code::Unavailable);
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 1);
    assert_eq!(
        db::resource_pool::remote::load(&env.pool, id).await?,
        Some(before)
    );
    assert_eq!(fixture.provider.local.provisioned_count(), 2);

    // A later pass retries the saved handles and releases both reservations.
    fixture
        .provider
        .release_unavailable
        .store(false, Ordering::SeqCst);
    for (_, original) in &associations {
        remote
            .reconcile(original.allocation_id, &fixture.cancel)
            .await?;
        let released = db::resource_pool::remote::load(&env.pool, original.allocation_id)
            .await?
            .expect("completed release");
        assert_eq!(released.state, AllocationState::Released);
        assert_eq!(released.allocation_id, original.allocation_id);
    }
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    assert_eq!(fixture.provider.releases.load(Ordering::SeqCst), 3);
    fixture.stop().await
}

#[crate::sqlx_test]
async fn test_admin_force_delete_dpu_only(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::resource_pool::define(
        &mut txn,
        model::resource_pool::common::LOOPBACK_IP_V6,
        &ResourcePoolDef {
            pool_type: ResourcePoolType::Ipv6,
            prefix: Some("2001:db8::/125".to_string()),
            ranges: vec![],
            delegate_prefix_len: None,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    let initial_loopback_v6_pool_stats = db::resource_pool::stats(
        &env.pool,
        env.common_pools.ethernet.pool_loopback_ip_v6.name(),
    )
    .await
    .unwrap();

    let host_config = env.managed_host_config();
    let dpu_machine_id = create_dpu_machine(&env, &host_config).await;
    let (vpc_id, _) = create_vpc(&env, "force-delete loopback".to_string(), None, None).await;
    let (old_vpc, _) = create_vpc(&env, "stale loopback".into(), None, None).await;

    let mut txn = env.pool.txn_begin().await.unwrap();
    let dpu_machine = db::machine::find_one(
        txn.as_mut(),
        &dpu_machine_id,
        MachineSearchConfig::default(),
    )
    .await
    .unwrap()
    .unwrap();
    let vpc_loopback = db::vpc_dpu_loopback::get_or_allocate_loopback_ip_for_vpc(
        &env.common_pools,
        &mut txn,
        &dpu_machine_id,
        &vpc_id,
        None,
        &env.api.instrumentation,
    )
    .await
    .expect("allocate VPC loopback");
    // An old association can refer to an address since allocated to another DPU.
    let pool = &env.common_pools.ethernet.pool_vpc_dpu_loopback_ip;
    let other_address =
        db::resource_pool::allocate(pool, &mut txn, OwnerType::Machine, "other-dpu", None)
            .await
            .unwrap();
    db::vpc_dpu_loopback::persist(
        model::vpc::VpcDpuLoopback::new(dpu_machine_id, old_vpc, other_address),
        &mut txn,
    )
    .await
    .unwrap();
    let allocations = [
        (
            LOOPBACK_IP,
            dpu_machine
                .network_config
                .loopback_ip
                .expect("DPU IPv4 loopback")
                .to_string(),
        ),
        (FNN_ASN, dpu_machine.asn.expect("DPU ASN").to_string()),
        (VPC_DPU_LOOPBACK, vpc_loopback.to_string()),
    ];
    assert!(dpu_machine.network_config.loopback_ip_v6.is_some());
    let allocated_loopback_v6_pool_stats = db::resource_pool::stats(
        txn.as_mut(),
        env.common_pools.ethernet.pool_loopback_ip_v6.name(),
    )
    .await
    .unwrap();
    assert_eq!(
        allocated_loopback_v6_pool_stats.used,
        initial_loopback_v6_pool_stats.used + 1
    );
    assert!(
        !db::state_history::find_by_object_ids(
            &mut txn,
            db::state_history::StateHistoryTableId::Machine,
            &[dpu_machine_id],
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(
        !db::machine_topology::find_by_machine_ids(&mut txn, &[dpu_machine_id])
            .await
            .unwrap()
            .is_empty()
    );

    // Ownership still identifies the ASN and IPv6 reservations after their
    // persisted fields have been cleared from the force-delete snapshot.
    sqlx::query(
        "UPDATE machines
        SET asn = NULL, network_config = jsonb_set(
             network_config,
             '{loopback_ip_v6}',
             'null'::jsonb
         )
         WHERE id = $1",
    )
    .bind(dpu_machine_id)
    .execute(txn.as_mut())
    .await
    .unwrap();
    let network_config = db::machine::get_network_config(txn.as_mut(), &dpu_machine_id)
        .await
        .unwrap();
    assert_eq!(network_config.value.loopback_ip_v6, None);

    let host = db::machine::find_host_by_dpu_machine_id(&mut txn, &dpu_machine_id)
        .await
        .unwrap()
        .unwrap();

    txn.commit().await.unwrap();

    let db_pool = &env.pool;
    let allocation_state = |(name, value): (String, String)| async move {
        let entry = db::resource_pool::find_value(db_pool, &value)
            .await
            .expect("find allocation")
            .into_iter()
            .find(|entry| entry.pool_name == name)
            .expect("allocation must remain in its pool");
        Ok::<_, ()>(entry.state.0)
    };
    check_cases_async(
        allocations.iter().map(|(name, value)| Case {
            scenario: name,
            input: (name.to_string(), value.clone()),
            expect: Yields(ResourcePoolEntryState::Allocated {
                owner: dpu_machine_id.to_string(),
                owner_type: OwnerType::Machine.to_string(),
            }),
        }),
        &allocation_state,
    )
    .await;

    let response = force_delete(&env, &dpu_machine_id).await;
    validate_delete_response(&response, Some(&host.id), &dpu_machine_id);
    assert_eq!(
        response.dpu_machine_interface_id,
        dpu_machine.status.interfaces[0].id.to_string()
    );

    assert!(response.all_done, "DPU must be deleted");
    let other = db::resource_pool::find_value_in_pool(pool, &env.pool, &other_address)
        .await
        .unwrap()
        .expect("the other DPU's reservation");
    assert_eq!(
        other.state,
        ResourcePoolEntryState::Allocated {
            owner: "other-dpu".into(),
            owner_type: OwnerType::Machine.to_string()
        }
    );

    // Validate that the DPU is gone
    validate_machine_deletion(&env, &dpu_machine_id, None).await;

    check_cases_async(
        allocations.into_iter().map(|(name, value)| Case {
            scenario: name,
            input: (name.to_string(), value),
            expect: Yields(ResourcePoolEntryState::Free),
        }),
        allocation_state,
    )
    .await;
    assert!(
        db::vpc_dpu_loopback::find(&env.pool, &dpu_machine_id, &vpc_id)
            .await
            .expect("find deleted VPC loopback")
            .is_none()
    );
    let released_loopback_v6_pool_stats = db::resource_pool::stats(
        &env.pool,
        env.common_pools.ethernet.pool_loopback_ip_v6.name(),
    )
    .await
    .unwrap();
    assert_eq!(
        released_loopback_v6_pool_stats,
        initial_loopback_v6_pool_stats
    );
}

#[crate::sqlx_test]
async fn test_admin_force_delete_dpu_and_host_by_dpu_machine_id(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let (host_machine_id, dpu_machine_id) = create_managed_host(&env).await.into();

    let response = force_delete(&env, &dpu_machine_id).await;
    validate_delete_response(&response, Some(&host_machine_id), &dpu_machine_id);
    assert!(response.all_done, "Host must be deleted");

    for id in [host_machine_id.into(), dpu_machine_id.into()] {
        validate_machine_deletion(&env, &id, None).await;
    }

    let retry_response = force_delete(&env, &dpu_machine_id).await;
    assert!(
        retry_response.all_done,
        "Core force deletion must remain idempotent when the target is already absent"
    );
}

async fn is_ek_cert_status_entry_present(txn: &mut PgConnection) -> bool {
    let query = "SELECT COUNT(1)::integer from ek_cert_verification_status;";
    let all_ek_cert_status_count: i32 = sqlx::query(query)
        .fetch_one(txn)
        .await
        .expect("Could not get ek cert statuses")
        .try_get("count")
        .expect("Could not get ek cert status count");

    all_ek_cert_status_count > 0
}

#[crate::sqlx_test]
async fn test_admin_force_delete_dpu_and_host_by_host_machine_id(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let (host_machine_id, dpu_machine_id) = create_managed_host(&env).await.into();

    let bmc_addrs = vec![
        IpAddr::from_str(
            env.find_machine(&host_machine_id)
                .await
                .first()
                .unwrap()
                .bmc
                .as_ref()
                .unwrap()
                .ip
                .as_ref()
                .unwrap(),
        )
        .unwrap(),
        IpAddr::from_str(
            env.find_machine(&dpu_machine_id)
                .await
                .first()
                .unwrap()
                .bmc
                .as_ref()
                .unwrap()
                .ip
                .as_ref()
                .unwrap(),
        )
        .unwrap(),
    ];

    let mut txn = env.pool.txn_begin().await.unwrap();

    // create entry in ek_cert_verification_status table
    let ek_cert = TpmEkCertificate::from(EK_CERT_SERIALIZED.to_vec());

    attest::match_insert_new_ek_cert_status_against_ca(&mut txn, &ek_cert, &host_machine_id)
        .await
        .expect("Could not insert EK status");

    // Fake some explored endpoints
    for addr in &bmc_addrs {
        db::explored_endpoints::insert(*addr, &Default::default(), false, &mut txn)
            .await
            .unwrap();
    }

    assert!(
        !db::explored_endpoints::find_all_by_ip(bmc_addrs[0], &mut txn)
            .await
            .unwrap()
            .is_empty()
    );

    txn.commit().await.unwrap();

    let mut txn = env.pool.txn_begin().await.unwrap();
    assert!(
        is_ek_cert_status_entry_present(&mut txn).await,
        "FAILURE: EK cert status entry should have been created"
    );

    let response = force_delete(&env, &host_machine_id).await;
    validate_delete_response(&response, Some(&host_machine_id), &dpu_machine_id);

    assert!(env.find_machine(&host_machine_id).await.is_empty());
    assert!(env.find_machine(&dpu_machine_id).await.is_empty());

    assert!(response.all_done, "Host and DPU must be deleted");
    assert!(
        !is_ek_cert_status_entry_present(&mut txn).await,
        "FAILURE: EK cert status entry should have been deleted"
    );

    // Everything should be gone now
    for id in [host_machine_id.into(), dpu_machine_id.into()] {
        validate_machine_deletion(&env, &id, Some(&bmc_addrs)).await;
    }
}

#[crate::sqlx_test]
async fn test_admin_force_delete_dpu_and_partially_discovered_host(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let host_config = env.managed_host_config();
    let dpu_machine_id = create_dpu_machine(&env, &host_config).await;
    let host_machine_interface_id = host_discover_dhcp(&env, &host_config, &dpu_machine_id).await;

    // The MachineInterface for the host should now exist and be linked to the DPU
    let mut ifaces = env
        .api
        .find_interfaces(tonic::Request::new(rpc::forge::InterfaceSearchQuery {
            id: Some(host_machine_interface_id),
            ip: None,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ifaces.interfaces.len(), 1);
    let iface = ifaces.interfaces.remove(0);
    assert_eq!(iface.attached_dpu_machine_id, Some(dpu_machine_id));

    let host = db::machine::find_host_by_dpu_machine_id(&env.pool, &dpu_machine_id)
        .await
        .unwrap()
        .unwrap();

    let response = force_delete(&env, &dpu_machine_id).await;
    validate_delete_response(&response, Some(&host.id), &dpu_machine_id);
    assert!(response.all_done, "DPU must be deleted");

    validate_machine_deletion(&env, &dpu_machine_id, None).await;

    // The MachineInterface for the host should still exist
    let mut ifaces = env
        .api
        .find_interfaces(tonic::Request::new(rpc::forge::InterfaceSearchQuery {
            id: Some(host_machine_interface_id),
            ip: None,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ifaces.interfaces.len(), 1);
    let iface = ifaces.interfaces.remove(0);
    assert_eq!(iface.attached_dpu_machine_id, None);
}

/// The persisted fate of a marked host-interface address after a force-delete.
struct MarkedAddressFate {
    mac: mac_address::MacAddress,
    address: IpAddr,
    allocation_type: model::allocation_type::AllocationType,
    /// Reservations owning the address after teardown (parked rows).
    parked: Vec<db::machine_interface_address::ReservedAddress>,
    /// Rows referencing the address at all, parked or active.
    rows_remaining: i64,
}

/// Marks a host-interface address for preservation, force-deletes the host with
/// `release_preserved_addresses`, and reports what the RPC's teardown left
/// persisted for that address.
async fn force_delete_marked_host_address(
    env: &TestEnv,
    release_preserved_addresses: bool,
) -> MarkedAddressFate {
    let host = create_managed_host(env).await;

    let mut txn = env.pool.txn_begin().await.unwrap();
    let machine = db::machine::find_one(txn.as_mut(), &host.id, MachineSearchConfig::default())
        .await
        .unwrap()
        .unwrap();
    let interface = &machine.status.interfaces[0];
    let interface_id = interface.id;
    let mac = interface.mac_address;
    // Mark the interface's existing IPv4 address (an interface holds at most one
    // address per family) for preservation.
    let existing = db::machine_interface_address::find_for_interface(txn.as_mut(), interface_id)
        .await
        .unwrap();
    let existing = existing
        .into_iter()
        .find(|a| a.address.is_ipv4())
        .expect("host interface fixture has an IPv4 address");
    let address = existing.address;
    let allocation_type = existing.allocation_type;
    assert!(
        db::machine_interface_address::mark_reserved(
            txn.as_mut(),
            interface_id,
            carbide_network::ip::IpAddressFamily::Ipv4,
        )
        .await
        .unwrap(),
        "the interface's IPv4 address should be marked for preservation"
    );
    txn.commit().await.unwrap();

    let response = host
        .api
        .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
            allow_delete_with_instance_type: false,
            allow_delete_with_instance: false,
            host_query: host.id.to_string(),
            delete_interfaces: true,
            delete_bmc_interfaces: true,
            delete_bmc_credentials: false,
            allow_delete_with_orphaned_dpf_crds: false,
            delete_bmc_suppressions: false,
            delete_retained_boot_interfaces: false,
            release_preserved_addresses,
            wait_for_instance_dpu: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(response.all_done);

    let mut txn = env.pool.txn_begin().await.unwrap();
    let parked =
        db::machine_interface_address::find_reserved(txn.as_mut(), Some(mac), Some(address))
            .await
            .unwrap();
    let rows_remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM machine_interface_addresses WHERE address = $1")
            .bind(address)
            .fetch_one(txn.as_mut())
            .await
            .unwrap();
    txn.commit().await.unwrap();

    MarkedAddressFate {
        mac,
        address,
        allocation_type,
        parked,
        rows_remaining,
    }
}

/// Default force-delete parks a marked interface address as a MAC-owned
/// reservation; the RPC's `release_preserved_addresses` flag instead removes it
/// outright. Proves the flag reaches interface teardown, which the DB-helper
/// test cannot show.
#[crate::sqlx_test]
async fn force_delete_parks_marked_address_unless_release_requested(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;

    // Default: the marked address survives as a parked reservation owned by the
    // interface's MAC.
    let parked_fate = force_delete_marked_host_address(&env, false).await;
    assert_eq!(
        parked_fate.parked,
        vec![db::machine_interface_address::ReservedAddress {
            address: parked_fate.address,
            reserved_by_mac: parked_fate.mac,
            allocation_type: parked_fate.allocation_type,
        }]
    );
    assert_eq!(parked_fate.rows_remaining, 1);

    // Explicit release: the marked address is deleted, leaving no reservation.
    let released_fate = force_delete_marked_host_address(&env, true).await;
    assert!(released_fate.parked.is_empty());
    assert_eq!(released_fate.rows_remaining, 0);
}

/// Multi-endpoint exploration persistence and force-delete must acquire
/// `explored_endpoints` rows in the same ascending address order. The fixture
/// allocates DPU BMC addresses before the host BMC address, so the old
/// host-first force-delete order formed an inverse-order cycle here.
#[crate::sqlx_test]
async fn test_admin_force_delete_orders_endpoint_locks_by_address(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host_multi_dpu(&env, 2).await;

    let host_machine =
        db::machine::find_one(&env.pool, &managed_host.id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();
    let dpu_machines = db::machine::find_dpus_by_host_machine_id(&env.pool, &managed_host.id)
        .await
        .unwrap();

    let host_address = host_machine
        .status
        .bmc_info
        .ip
        .expect("managed host fixture has a BMC ip");
    let mut endpoint_addresses = dpu_machines
        .iter()
        .filter_map(|machine| machine.status.bmc_info.ip)
        .chain(std::iter::once(host_address))
        .collect::<Vec<_>>();
    endpoint_addresses.sort_unstable();
    assert_eq!(endpoint_addresses.len(), 3);
    assert_ne!(
        endpoint_addresses[0], host_address,
        "fixture must put a DPU endpoint below the host endpoint"
    );

    // Simulate site-explorer taking the lowest endpoint row first.
    let mut exploration_txn = env.pool.txn_begin().await.unwrap();
    sqlx::query("UPDATE explored_endpoints SET address = address WHERE address = $1")
        .bind(endpoint_addresses[0])
        .execute(exploration_txn.as_mut())
        .await
        .unwrap();

    let api = managed_host.api.clone();
    let host_id = managed_host.id;
    let force_delete_task = tokio::spawn(async move {
        api.admin_force_delete_machine(tonic::Request::new(AdminForceDeleteMachineRequest {
            host_query: host_id.to_string(),
            delete_interfaces: false,
            delete_bmc_interfaces: false,
            delete_bmc_credentials: false,
            allow_delete_with_orphaned_dpf_crds: false,
            delete_bmc_suppressions: false,
            delete_retained_boot_interfaces: false,
            allow_delete_with_instance_type: false,
            allow_delete_with_instance: false,
            release_preserved_addresses: false,
            wait_for_instance_dpu: false,
        }))
        .await
    });
    wait_until_blocked_on(&env.pool, "explored_endpoints").await;

    // Continue site-explorer's updates in canonical order. Force-delete must
    // be waiting on the first row without holding any higher-address endpoint.
    for address in endpoint_addresses.iter().skip(1) {
        sqlx::query("UPDATE explored_endpoints SET address = address WHERE address = $1")
            .bind(address)
            .execute(exploration_txn.as_mut())
            .await
            .expect("ascending endpoint update must not deadlock against force-delete");
    }
    exploration_txn.commit().await.unwrap();

    let response = force_delete_task
        .await
        .unwrap()
        .expect("force delete completes once exploration commits")
        .into_inner();
    assert!(response.all_done);
    for machine_id in managed_host
        .dpu_ids
        .iter()
        .copied()
        .map(MachineId::from)
        .chain(std::iter::once(managed_host.id.into()))
    {
        validate_machine_deletion(&env, &machine_id, None).await;
    }
}

/// Site Explorer updates a machine topology before its explored endpoint.
/// Force-delete must take those locks in the same order: otherwise it can
/// hold the endpoint while waiting for the topology, forming a cycle when
/// Site Explorer proceeds to the endpoint.
#[crate::sqlx_test]
async fn test_admin_force_delete_orders_topology_before_endpoint(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;

    let machine =
        db::machine::find_one(&env.pool, &managed_host.id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();
    let bmc_ip = machine
        .status
        .bmc_info
        .ip
        .expect("managed host fixture has a BMC ip");

    // Simulate Site Explorer's firmware refresh holding the topology row.
    let mut exploration_txn = env.pool.txn_begin().await.unwrap();
    sqlx::query("UPDATE machine_topologies SET machine_id = machine_id WHERE machine_id = $1")
        .bind(managed_host.id)
        .execute(exploration_txn.as_mut())
        .await
        .unwrap();

    let api = managed_host.api.clone();
    let host_id = managed_host.id;
    let force_delete_task = tokio::spawn(async move {
        api.admin_force_delete_machine(tonic::Request::new(AdminForceDeleteMachineRequest {
            host_query: host_id.to_string(),
            delete_interfaces: false,
            delete_bmc_interfaces: false,
            delete_bmc_credentials: false,
            allow_delete_with_orphaned_dpf_crds: false,
            delete_bmc_suppressions: false,
            delete_retained_boot_interfaces: false,
            allow_delete_with_instance_type: false,
            allow_delete_with_instance: false,
            release_preserved_addresses: false,
            wait_for_instance_dpu: false,
        }))
        .await
    });
    wait_until_blocked_on_any(&env.pool, &["machine_topologies", "cleanup_machine_by_id"]).await;

    // With canonical topology -> endpoint ordering, force-delete is still
    // waiting for the topology and has not locked the endpoint.
    sqlx::query("UPDATE explored_endpoints SET address = address WHERE address = $1")
        .bind(bmc_ip)
        .execute(exploration_txn.as_mut())
        .await
        .expect("endpoint update must not deadlock against force-delete");
    exploration_txn.commit().await.unwrap();

    let response = force_delete_task
        .await
        .unwrap()
        .expect("force delete completes once exploration commits")
        .into_inner();
    assert!(response.all_done);
    validate_machine_deletion(&env, &managed_host.id, None).await;
}

/// Two requests capture the same machine snapshots. Between their cleanup
/// commits, another machine acquires an interface and BMC address. The delayed
/// cleanup must leave the replacement interfaces and discovery records intact.
#[crate::sqlx_test]
async fn test_admin_force_delete_preserves_reassigned_resources(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let original = create_managed_host(&env).await;
    let replacement = create_managed_host(&env).await;
    let replacement_host_id: MachineId = replacement.id.into();
    let replacement_dpu_id: MachineId = replacement.dpu_ids[0].into();
    let original_host =
        db::machine::find_one(&env.pool, &original.id, MachineSearchConfig::default())
            .await
            .unwrap()
            .unwrap();
    let original_dpu = db::machine::find_one(
        &env.pool,
        &original.dpu_ids[0],
        MachineSearchConfig::default(),
    )
    .await
    .unwrap()
    .unwrap();
    let replacement_host = db::machine::find_one(
        &env.pool,
        &replacement_host_id,
        MachineSearchConfig::default(),
    )
    .await
    .unwrap()
    .unwrap();
    let host_ip = original_host.status.bmc_info.ip.unwrap();
    let dpu_ip = original_dpu.status.bmc_info.ip.unwrap();
    let host_interface_id = original_host.status.interfaces[0].id;
    let dpu_interface_id = original_dpu.status.interfaces[0].id;
    // Queue first cleanup, replacement, then delayed cleanup on the same
    // advisory lock. Reaching this lock proves each RPC committed admission.
    let mut gate = env.pool.txn_begin().await.unwrap();
    db::machine_interface::lock_all_admin_segments(&mut gate)
        .await
        .unwrap();
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(gate.as_mut())
        .await
        .unwrap();
    let mut first_request = force_delete_request(&original.id);
    first_request.delete_bmc_interfaces = true;
    let first_call = env
        .api
        .admin_force_delete_machine(Request::new(first_request));
    tokio::pin!(first_call);
    let first_pid = tokio::select! {
        result = &mut first_call => panic!("first cleanup passed the gate: {result:?}"),
        pid = wait_for_advisory_waiter(&env.pool, gate_pid, None) => pid,
    };

    let mut replacement_txn = env.pool.txn_begin().await.unwrap();
    let replacement_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(replacement_txn.as_mut())
        .await
        .unwrap();
    let reassign = async {
        db::machine_interface::lock_all_admin_segments(&mut replacement_txn)
            .await
            .unwrap();
        assert!(env.find_machine(&original.id).await.is_empty());

        // The first request detached this interface. The replacement already
        // has a primary interface, so attach this one as a secondary.
        sqlx::query("UPDATE machine_interfaces SET primary_interface = false WHERE id = $1")
            .bind(host_interface_id)
            .execute(replacement_txn.as_mut())
            .await
            .unwrap();
        db::machine_interface::associate_interface_with_machine(
            &host_interface_id,
            MachineInterfaceAssociation::Machine(replacement_host_id),
            &mut replacement_txn,
        )
        .await
        .unwrap();

        // Move the replacement BMC to the freed address, with its own MAC
        // and a new interface ID. Leave the old DPU BMC address unassociated.
        db::machine_interface::delete(
            &replacement_host
                .status
                .bmc_info
                .machine_interface_id
                .unwrap(),
            &mut replacement_txn,
            false,
        )
        .await
        .unwrap();
        let segment = db::network_segment::for_static_address(&mut replacement_txn, host_ip)
            .await
            .unwrap();
        let bmc_interface = db::machine_interface::create_with_type(
            &mut replacement_txn,
            &[segment],
            &replacement_host.status.bmc_info.mac.unwrap(),
            false,
            AddressSelectionStrategy::StaticAddress(host_ip),
            InterfaceType::Bmc,
            None,
        )
        .await
        .unwrap();
        db::machine_interface::associate_bmc_interface(
            &bmc_interface.id,
            MachineInterfaceAssociation::Machine(replacement_host_id),
            &mut replacement_txn,
        )
        .await
        .unwrap();
        for (address, machine_id) in [(host_ip, replacement_host_id), (dpu_ip, replacement_dpu_id)]
        {
            db::explored_endpoints::insert(
                address,
                &EndpointExplorationReport {
                    machine_id: Some(machine_id),
                    ..Default::default()
                },
                false,
                &mut replacement_txn,
            )
            .await
            .unwrap();
        }
        replacement_txn.commit().await.unwrap();
        bmc_interface.id
    };
    tokio::pin!(reassign);
    tokio::select! {
        result = &mut first_call => panic!("first cleanup passed the gate: {result:?}"),
        _ = &mut reassign => panic!("replacement passed the first cleanup"),
        _ = wait_for_advisory_waiter(&env.pool, first_pid, Some(replacement_pid)) => {},
    }

    let mut delayed_request = force_delete_request(&original.id);
    delayed_request.delete_interfaces = true;
    delayed_request.delete_bmc_interfaces = true;
    let delayed_call = env
        .api
        .admin_force_delete_machine(Request::new(delayed_request));
    tokio::pin!(delayed_call);
    tokio::select! {
        result = &mut first_call => panic!("first cleanup passed the gate: {result:?}"),
        _ = &mut reassign => panic!("replacement passed the first cleanup"),
        result = &mut delayed_call => panic!("delayed cleanup passed replacement: {result:?}"),
        _ = wait_for_advisory_waiter(&env.pool, replacement_pid, None) => {},
    }
    gate.commit().await.unwrap();
    let (first_response, bmc_interface_id, delayed_response) =
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::join!(first_call, reassign, delayed_call)
        })
        .await
        .expect("both cleanups and replacement must complete in queue order");
    let first_response = first_response.unwrap().into_inner();
    assert!(first_response.all_done);
    assert!(first_response.host_bmc_interface_deleted);
    assert!(first_response.dpu_bmc_interface_deleted);
    let delayed_response = delayed_response.unwrap().into_inner();
    assert!(delayed_response.all_done);
    assert!(delayed_response.host_interfaces_deleted);
    assert!(delayed_response.dpu_interfaces_deleted);
    assert!(!delayed_response.host_bmc_interface_deleted);
    assert!(!delayed_response.dpu_bmc_interface_deleted);

    let bmc_interface = db::machine_interface::find_by_ip(&env.pool, host_ip)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bmc_interface.id, bmc_interface_id);
    assert_ne!(
        Some(bmc_interface.id),
        original_host.status.bmc_info.machine_interface_id
    );
    assert_eq!(bmc_interface.machine_id, Some(replacement_host_id));
    assert_eq!(
        Some(bmc_interface.mac_address),
        replacement_host.status.bmc_info.mac
    );
    for (interface_id, expected_owner) in [
        (host_interface_id, Some(replacement_host_id)),
        (dpu_interface_id, None),
    ] {
        let interface = db::machine_interface::find_one(&env.pool, interface_id)
            .await
            .unwrap();
        assert_eq!(interface.machine_id, expected_owner);
    }
    assert!(
        db::machine_interface::find_by_ip(&env.pool, dpu_ip)
            .await
            .unwrap()
            .is_none()
    );
    // No interface proves ownership at the DPU address. Its new exploration
    // report must survive that uncertainty, not be treated as the old DPU.
    let endpoints = db::explored_endpoints::find_by_ips(&env.pool, vec![host_ip, dpu_ip])
        .await
        .unwrap();
    assert_eq!(endpoints.len(), 2);
    for (address, machine_id) in [(host_ip, replacement_host_id), (dpu_ip, replacement_dpu_id)] {
        let endpoint = endpoints
            .iter()
            .find(|endpoint| endpoint.address == address)
            .unwrap();
        assert_eq!(endpoint.report.machine_id, Some(machine_id));
    }
    assert!(env.find_machine(&original.id).await.is_empty());
    assert!(env.find_machine(&original.dpu_ids[0]).await.is_empty());
}

/// `wait_for_advisory_waiter` observes a specific database lock queue edge,
/// including a waiter blocked behind an earlier waiter rather than its holder.
async fn wait_for_advisory_waiter(
    pool: &sqlx::PgPool,
    blocker_pid: i32,
    waiter_pid: Option<i32>,
) -> i32 {
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let pid = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'
                   AND $1 = ANY(pg_blocking_pids(pid))
                   AND ($2::integer IS NULL OR pid = $2)
                   AND strpos(query, 'pg_advisory_xact_lock') > 0",
            )
            .bind(blocker_pid)
            .bind(waiter_pid)
            .fetch_optional(pool)
            .await
            .unwrap();
            if let Some(pid) = pid {
                return pid;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("expected advisory lock queue edge did not appear")
}

/// Polls `pg_stat_activity` until some backend in this test's database sits
/// in a lock wait on a query that names `relation`. The `datname` filter
/// keeps parallel per-test databases on the shared server out of the match,
/// and the monitor query receives the relation as a bind parameter, so it
/// never matches its own text. The generous cap covers the force-delete
/// RPC's pre-transaction work (Redfish attempts against the fixture BMC)
/// on slow CI runners.
async fn wait_until_blocked_on(pool: &sqlx::PgPool, relation: &str) {
    wait_until_blocked_on_any(pool, &[relation]).await;
}

async fn wait_until_blocked_on_any(pool: &sqlx::PgPool, queries: &[&str]) {
    for _ in 0..600 {
        let waiting_queries: Vec<String> = sqlx::query_scalar(
            "SELECT query FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        if waiting_queries
            .iter()
            .any(|query| queries.iter().any(|needle| query.contains(needle)))
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("force delete never blocked on any of {queries:?}");
}

async fn force_delete(
    env: &TestEnv,
    machine_id: &MachineId,
) -> rpc::forge::AdminForceDeleteMachineResponse {
    env.api
        .admin_force_delete_machine(Request::new(force_delete_request(machine_id)))
        .await
        .unwrap()
        .into_inner()
}

async fn force_delete_with_network_ack(
    env: &TestEnv,
    machine_id: &MachineId,
) -> Result<tonic::Response<rpc::forge::AdminForceDeleteMachineResponse>, tonic::Status> {
    let response = env
        .api
        .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
            wait_for_instance_dpu: true,
            ..force_delete_request(machine_id)
        }))
        .await?;
    if response.get_ref().all_done {
        return Ok(response);
    }

    let snapshot =
        db::managed_host::load_snapshot(&mut env.db_reader(), machine_id, Default::default())
            .await
            .unwrap()
            .unwrap();
    let dpu_ids = snapshot.host_snapshot.associated_dpu_machine_ids();
    for dpu_id in dpu_ids {
        network_configured_with_health(env, &dpu_id, None).await;
    }
    env.api
        .admin_force_delete_machine(Request::new(force_delete_request(machine_id)))
        .await
}

// Lifecycle fixtures authorize Instance cleanup; denial tests pass explicit requests.
fn force_delete_request(machine_id: &impl std::fmt::Display) -> AdminForceDeleteMachineRequest {
    AdminForceDeleteMachineRequest {
        host_query: machine_id.to_string(),
        delete_interfaces: false,
        delete_bmc_interfaces: false,
        delete_bmc_credentials: false,
        allow_delete_with_orphaned_dpf_crds: false,
        delete_bmc_suppressions: false,
        delete_retained_boot_interfaces: false,
        allow_delete_with_instance_type: false,
        allow_delete_with_instance: true,
        release_preserved_addresses: false,
        wait_for_instance_dpu: false,
    }
}

/// Builds a DPF-enabled environment whose caller controls host-deletion outcomes so retry and
/// orphan policies share identical managed-host setup.
async fn dpf_force_delete_test_env(pool: sqlx::PgPool, mut mock: MockDpfOperations) -> TestEnv {
    mock.expect_delete_host_bmc_credential_secrets()
        .returning(|_, _| Ok(true));
    // Supply DPF ingestion responses while leaving host-deletion behavior under caller control.
    mock.expect_get_service_versions_for_dpu().returning(|_| {
        Ok(vec![carbide_dpf::DpuServiceVersion {
            name: "test-service".to_string(),
            version: "test-version".to_string(),
            url: "https://example.com/test-service".to_string(),
        }])
    });
    mock.expect_register_dpu_device()
        .returning(|_, _, _| Ok(()));
    mock.expect_set_dpu_node_host_machine_id()
        .returning(|_, _| Ok(()));
    mock.expect_register_dpu_node().returning(|_| Ok(()));
    mock.expect_release_maintenance_hold().returning(|_| Ok(()));
    mock.expect_is_reboot_required().returning(|_| Ok(false));
    mock.expect_deployment_type_for_dpu()
        .returning(|__, _| Ok(DpuDeploymentType::Bf3));
    mock.expect_verify_node_labels().returning(|_, _| Ok(true));
    mock.expect_get_dpu_phase_observation()
        .returning(|_, _| Ok(phase_observation(carbide_dpf::DpuPhase::Ready)));

    // Enable the BF3 deployment required for the managed host to use DPF ingestion.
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

    let dpf_sdk: Arc<dyn DpfOperations> = Arc::new(mock);
    create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_dpf_sdk(dpf_sdk),
    )
    .await
}

/// Returns pending for retained service VPC endpoints while committing Instance termination and
/// exact IB retirement, so graceful cleanup retains its Instance and late UFM binds remain
/// removable. An initial Admin wait survives a retry that omits it while service endpoints remain.
#[crate::sqlx_test]
async fn force_delete_retires_ib_while_service_vpc_cleanup_is_pending(pool: sqlx::PgPool) {
    // Enable IB for the membership under test; the retained fixture supplies normal host networking.
    let mut config = get_config();
    config.ib_config = Some(IBFabricConfig {
        enabled: true,
        ..Default::default()
    });
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let (ib_partition_id, ib_partition) = create_ib_partition(
        &env,
        "pending_force_delete".to_string(),
        DEFAULT_TENANT.to_string(),
    )
    .await;
    let managed_host = create_managed_host(&env).await;
    let (instance, allocated_instance) = create_instance_with_ib_config(
        &env,
        &managed_host,
        rpc::forge::InstanceInfinibandConfig {
            ib_interfaces: vec![rpc::forge::InstanceIbInterfaceConfig {
                function_type: rpc::forge::InterfaceFunctionType::Physical as i32,
                virtual_function_id: None,
                ib_partition_id: Some(ib_partition_id), // Retire this exact allocated partition.
                device: "MT2910 Family [ConnectX-7]".to_string(),
                vendor: None,
                device_instance: 1,
            }],
        },
        segment_id,
    )
    .await;
    let endpoint =
        seed_service_vpc_endpoint(&env, instance.id, managed_host.dpu_ids[0], segment_id).await;
    let retired_membership = IbMembership {
        fabric: DEFAULT_IB_FABRIC_NAME.to_string(),
        pkey: ib_partition
            .status
            .expect("allocated partition has status")
            .pkey
            .expect("allocated partition has a PKey")
            .parse()
            .expect("allocated partition has a valid PKey"),
        guid: allocated_instance.status().infiniband().ib_interfaces[0]
            .guid
            .clone()
            .expect("allocated physical IB interface has a GUID"),
    };

    // Both calls must retain cleanup work without exposing terminal ForceDeletion.
    for (attempt, wait_for_instance_dpu) in [
        // The first request must publish service removal and IB retirement together with the Admin wait.
        ("initial request", true),
        // A retry must preserve the same Instance, endpoint, and Admin wait while cleanup is incomplete.
        ("retry", false),
    ] {
        let pending = env
            .api
            .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
                wait_for_instance_dpu,
                ..force_delete_request(&managed_host.id)
            }))
            .await
            .expect(attempt)
            .into_inner();
        assert!(!pending.all_done, "{attempt}");
        assert_eq!(pending.instance_id, instance.id.to_string(), "{attempt}");

        // Reload committed state to prove termination retains the original Instance and endpoint.
        let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
        assert_eq!(
            snapshot.managed_state,
            ManagedHostState::Assigned {
                instance_state: InstanceState::Ready,
            },
            "{attempt}"
        );
        assert_eq!(
            snapshot.host_snapshot.force_delete_requires_admin_ack,
            Some(true),
            "{attempt}"
        );
        assert!(snapshot.use_admin_network(), "{attempt}");
        let persisted = snapshot.instance.expect("instance remains assigned");
        assert!(persisted.deleted.is_some(), "{attempt}");
        assert!(
            persisted
                .config
                .extension_services
                .service_configs
                .iter()
                .all(|attachment| attachment.removed.is_some()),
            "{attempt}"
        );
        assert_eq!(
            persisted.config.network.service_interfaces,
            vec![endpoint.clone()],
            "{attempt}"
        );

        // Protect against a late UFM bind before any later poll can remove the Instance configuration.
        assert!(
            retired_membership_is_recorded(&env.pool, &retired_membership).await,
            "{attempt} must already retain the exact IB membership"
        );
    }
}

/// Rejects a pre-existing Tenant network write after graceful force deletion starts on Admin,
/// preserving the retained Instance and primary-DPU receipt even when both captured versions match.
#[crate::sqlx_test]
async fn force_delete_pending_rejects_tenant_network_with_current_version(pool: sqlx::PgPool) {
    // Keep OVS restart handling enabled so repeated pending polls must preserve its acknowledged state.
    let mut config = get_config();
    config.dpu_config.restart_ovs_on_use_admin_network_change = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let managed_host = create_managed_host(&env).await;
    let instance = managed_host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    // Place allocation before Tenant promotion and report Admin so force deletion has a receipt to preserve.
    let mut txn = env.db_txn().await;
    let tenant = managed_host.snapshot(&mut txn).await;
    let mut admin = tenant.host_snapshot.network_config.value.clone();
    admin.use_admin_network = Some(true);
    assert_eq!(
        db::machine::try_update_network_config(
            txn.as_mut(),
            &managed_host.id,
            tenant.host_snapshot.network_config.version,
            &admin,
        )
        .await
        .expect("request Admin networking"),
        db::ConditionalWrite::Applied(()),
    );
    db::machine::update_state(
        txn.as_mut(),
        &managed_host.id.into(),
        &ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForNetworkSegmentToBeReady,
        },
    )
    .await
    .expect("place the host before Tenant promotion");
    txn.commit().await.expect("commit Admin allocation state");
    managed_host.network_configured(&env).await;

    // Retain a service endpoint so force deletion takes graceful cleanup rather than ForceDeletion.
    let endpoint =
        seed_service_vpc_endpoint(&env, instance.id, managed_host.dpu_ids[0], segment_id).await;
    // Capture the versions and receipt before force deletion publishes pending intent.
    let mut txn = env.db_txn().await;
    let acknowledged_admin = managed_host.snapshot(&mut txn).await;
    assert!(acknowledged_admin.use_admin_network());
    assert!(acknowledged_admin.managed_host_network_config_version_synced());
    assert!(
        acknowledged_admin
            .host_snapshot
            .force_delete_requires_admin_ack
            .is_none()
    );
    txn.commit().await.expect("capture the pre-force snapshot");
    // Retain the allocation handler's Tenant request from before pending intent is published.
    let mut stale_tenant = acknowledged_admin
        .host_snapshot
        .network_config
        .value
        .clone();
    stale_tenant.use_admin_network = Some(false);

    for attempt in [
        // Initial force deletion must reject the captured Tenant write while preserving Admin.
        "initial request",
        // Polling must retain the same Admin version and receipt without reopening Tenant writes.
        "retry",
    ] {
        let pending = env
            .api
            .admin_force_delete_machine(Request::new(force_delete_request(&managed_host.id)))
            .await
            .expect(attempt)
            .into_inner();
        assert!(!pending.all_done, "{attempt}");

        // Prove the actual Tenant writer rejects intent rather than a changed network version.
        let mut txn = env.db_txn().await;
        let pending_snapshot = managed_host.snapshot(&mut txn).await;
        assert_eq!(
            pending_snapshot.host_snapshot.network_config.version,
            acknowledged_admin.host_snapshot.network_config.version,
            "{attempt}",
        );
        assert_eq!(
            db::machine::try_update_network_config(
                txn.as_mut(),
                &managed_host.id,
                acknowledged_admin.host_snapshot.network_config.version,
                &stale_tenant,
            )
            .await
            .expect("attempt the stale Tenant promotion"),
            db::ConditionalWrite::NotApplied(db::machine::MachineNetworkConfigNotCurrent),
            "{attempt}",
        );
        txn.commit()
            .await
            .expect("commit the rejected-write transaction");

        // Reload persisted state so rejection cannot hide Tenant publication or receipt churn.
        let mut txn = env.db_txn().await;
        let retained = managed_host.snapshot(&mut txn).await;
        assert_eq!(
            retained.host_snapshot.network_config.value,
            acknowledged_admin.host_snapshot.network_config.value
        );
        assert_eq!(
            retained.host_snapshot.network_config.version,
            acknowledged_admin.host_snapshot.network_config.version
        );
        assert_eq!(
            retained.host_snapshot.state.value,
            acknowledged_admin.host_snapshot.state.value
        );
        assert_eq!(
            retained.host_snapshot.state.version,
            acknowledged_admin.host_snapshot.state.version
        );
        assert_eq!(
            retained.host_snapshot.force_delete_requires_admin_ack,
            Some(false)
        );
        assert_eq!(
            retained.dpu_snapshots[0].network_config.value,
            acknowledged_admin.dpu_snapshots[0].network_config.value
        );
        assert_eq!(
            retained.dpu_snapshots[0].network_config.version,
            acknowledged_admin.dpu_snapshots[0].network_config.version
        );
        assert_eq!(
            retained.dpu_snapshots[0].network_status_observation,
            acknowledged_admin.dpu_snapshots[0].network_status_observation
        );
        let persisted = retained
            .instance
            .expect("pending force deletion retains the Instance");
        assert_eq!(persisted.id, instance.id);
        assert!(persisted.deleted.is_some());
        assert_eq!(
            persisted.config.network.service_interfaces,
            vec![endpoint.clone()]
        );
        txn.commit()
            .await
            .expect("finish the persisted-state check");
    }
}

/// Verifies explicit orphan consent remains request-scoped through Admin acknowledgement,
/// preserving every Core-owned service-network record when a polling retry omits consent and
/// removing them without a tenant configuration update only after consent is repeated.
#[crate::sqlx_test]
async fn force_delete_orphan_override_removes_service_vpc_ownership_after_admin_ack(
    pool: sqlx::PgPool,
) {
    // Use distinct host and service segments so only service-endpoint cleanup can retire the latter.
    let env = create_test_env(pool).await;
    let (host_segment_id, service_segment_id) = env.create_vpc_and_dual_tenant_segment().await;
    let managed_host = create_managed_host(&env).await;
    let instance = managed_host
        .instance_builer(&env)
        .single_interface_network_config(host_segment_id)
        .build()
        .await;
    let endpoint = seed_service_vpc_endpoint(
        &env,
        instance.id,
        managed_host.dpu_ids[0],
        service_segment_id,
    )
    .await;

    // Persist the normalized address and exact DPU/VPC loopback so the override must release them
    // and mark the service segment instead of only deleting the Instance JSON.
    let service_address: IpAddr = "192.0.2.1".parse().unwrap();
    let mut txn = env.db_txn().await;
    sqlx::query(
        "INSERT INTO instance_addresses \
            (instance_id, address, prefix, segment_id, vpc_id) \
         VALUES ($1, $2, '192.0.2.0/31'::cidr, $3, $4)",
    )
    .bind(instance.id)
    .bind(service_address)
    .bind(service_segment_id)
    .bind(endpoint.vpc_id)
    .execute(txn.as_mut())
    .await
    .unwrap();
    let service_loopback = db::vpc_dpu_loopback::get_or_allocate_loopback_ip_for_vpc(
        &env.common_pools,
        &mut txn,
        &endpoint.dpu_id,
        &endpoint.vpc_id,
        None,
        &env.api.instrumentation,
    )
    .await
    .unwrap();
    assert_eq!(
        db::instance_address::find_all_by_instance_id_and_segment_id(
            txn.as_mut(),
            &instance.id,
            &service_segment_id,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|address| address.address)
        .collect::<Vec<_>>(),
        vec![service_address],
    );
    txn.commit().await.unwrap();

    let orphan_request = || AdminForceDeleteMachineRequest {
        allow_delete_with_orphaned_dpf_crds: true,
        wait_for_instance_dpu: true,
        ..force_delete_request(&managed_host.id)
    };

    // The first request publishes Admin but retains all ownership until the DPU acknowledges it.
    let waiting = env
        .api
        .admin_force_delete_machine(Request::new(orphan_request()))
        .await
        .unwrap()
        .into_inner();
    assert!(!waiting.all_done);
    let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
    assert_eq!(snapshot.managed_state, ManagedHostState::ForceDeletion);
    assert!(snapshot.use_admin_network());
    assert!(!snapshot.managed_host_network_config_version_synced());
    let retained = snapshot
        .instance
        .expect("Admin wait must retain the Instance");
    assert_eq!(
        retained.config.network.service_interfaces,
        vec![endpoint.clone()],
    );
    assert_eq!(
        db::instance_address::find_all_by_instance_id_and_segment_id(
            &env.pool,
            &instance.id,
            &service_segment_id,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|address| address.address)
        .collect::<Vec<_>>(),
        vec![service_address],
    );
    assert!(
        db::vpc_dpu_loopback::find(&env.pool, &endpoint.dpu_id, &endpoint.vpc_id)
            .await
            .unwrap()
            .is_some(),
    );

    // Acknowledging Admin satisfies the independently persisted wait requirement.
    network_configured_with_health(&env, &managed_host.dpu_ids[0], None).await;

    // The refusal must also precede admission of the selected or an unrelated busy DPU.
    let mut busy_dpu = env.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM machines WHERE id = $1 FOR NO KEY UPDATE")
        .bind(managed_host.dpu_ids[0])
        .execute(busy_dpu.as_mut())
        .await
        .unwrap();
    for query in [
        managed_host.id.to_string(),
        managed_host.dpu_ids[0].to_string(),
    ] {
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            env.api
                .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
                    host_query: query,
                    wait_for_instance_dpu: true,
                    ..force_delete_request(&managed_host.id)
                })),
        )
        .await
        .expect("orphan consent refusal must not wait for the DPU")
        .expect_err("orphan consent must be repeated on every polling request");
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            error.message(),
            format!(
                "instance {} retains service VPC endpoints; wait for observed service-network cleanup before force deletion",
                instance.id
            ),
        );

        // Reload every ownership record to prove the rejected request remained fail-closed.
        let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
        assert_eq!(snapshot.managed_state, ManagedHostState::ForceDeletion);
        assert!(snapshot.use_admin_network());
        assert!(snapshot.managed_host_network_config_version_synced());
        assert_eq!(
            snapshot
                .instance
                .expect("rejected polling request must retain the Instance")
                .config
                .network
                .service_interfaces,
            vec![endpoint.clone()],
        );
        assert_eq!(
            db::instance_address::find_all_by_instance_id_and_segment_id(
                &env.pool,
                &instance.id,
                &service_segment_id,
            )
            .await
            .unwrap()
            .into_iter()
            .map(|address| address.address)
            .collect::<Vec<_>>(),
            vec![service_address],
        );
        let retained_loopback =
            db::vpc_dpu_loopback::find(&env.pool, &endpoint.dpu_id, &endpoint.vpc_id)
                .await
                .unwrap()
                .expect("rejected polling request must retain the DPU/VPC loopback");
        assert_eq!(retained_loopback.loopback_ip, service_loopback);
        let loopback_allocation =
            db::resource_pool::find_value(&env.pool, &service_loopback.to_string())
                .await
                .unwrap()
                .into_iter()
                .find(|entry| entry.pool_name == VPC_DPU_LOOPBACK)
                .expect("service loopback remains represented in its pool");
        assert_eq!(
            loopback_allocation.state.0,
            ResourcePoolEntryState::Allocated {
                owner: endpoint.dpu_id.to_string(),
                owner_type: OwnerType::Machine.to_string(),
            },
        );
    }

    busy_dpu.rollback().await.unwrap();

    // Repeating orphan consent allows the acknowledged force deletion to complete.
    let completed = env
        .api
        .admin_force_delete_machine(Request::new(orphan_request()))
        .await
        .unwrap()
        .into_inner();
    assert!(completed.all_done);
    assert!(
        db::instance::find_by_id(&env.pool, instance.id)
            .await
            .unwrap()
            .is_none(),
    );
    let mut txn = env.db_txn().await;
    assert!(
        db::instance_address::find_all_by_instance_id_and_segment_id(
            txn.as_mut(),
            &instance.id,
            &service_segment_id,
        )
        .await
        .unwrap()
        .is_empty(),
    );
    assert!(
        db::vpc_dpu_loopback::find(&mut txn, &endpoint.dpu_id, &endpoint.vpc_id)
            .await
            .unwrap()
            .is_none(),
    );
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT deleted IS NOT NULL FROM network_segments WHERE id = $1",
        )
        .bind(service_segment_id)
        .fetch_one(txn.as_mut())
        .await
        .unwrap(),
    );
    txn.commit().await.unwrap();
    let service_loopback_value = service_loopback.to_string();
    let loopback_allocation = db::resource_pool::find_value(&env.pool, &service_loopback_value)
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.pool_name == VPC_DPU_LOOPBACK)
        .expect("service loopback remains represented in its pool");
    assert_eq!(loopback_allocation.state.0, ResourcePoolEntryState::Free);
    for machine_id in [managed_host.id.into(), managed_host.dpu_ids[0].into()] {
        validate_machine_deletion(&env, &machine_id, None).await;
    }
}

/// Verifies the post-ForceDeletion reread rejects an endpoint committed by a
/// pre-existing Instance writer, because observed service-network cleanup must
/// retain a live Instance even after the Machine transition commits.
#[crate::sqlx_test]
async fn force_delete_rejects_endpoint_committed_after_state_transition(pool: sqlx::PgPool) {
    // Create a coherent attachment and endpoint, then retain only the attachment
    // so the early Machine-level guard observes no committed membership.
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let managed_host = create_managed_host(&env).await;
    let instance = managed_host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let endpoint =
        seed_service_vpc_endpoint(&env, instance.id, managed_host.dpu_ids[0], segment_id).await;
    let mut baseline_txn = env.db_txn().await;
    let seeded = db::instance::find_by_id(baseline_txn.as_mut(), instance.id)
        .await
        .unwrap()
        .expect("seeded Instance remains stored");
    let mut network_without_endpoint = seeded.config.network.clone();
    network_without_endpoint.service_interfaces.clear();
    db::instance::update_network_config(
        baseline_txn.as_mut(),
        instance.id,
        seeded.network_config_version,
        &network_without_endpoint,
        false,
    )
    .await
    .unwrap();
    baseline_txn.commit().await.unwrap();

    // Lock the Instance and stage the endpoint without committing it. Force-delete
    // can pass its unlocked early read but must wait at the post-transition reread.
    let mut writer_txn = env.db_txn().await;
    db::instance::find_by_id_for_update(writer_txn.as_mut(), instance.id)
        .await
        .unwrap()
        .expect("fixture Instance must exist to be locked");
    let current = db::instance::find_by_id(writer_txn.as_mut(), instance.id)
        .await
        .unwrap()
        .expect("locked Instance remains stored");
    assert!(
        current.config.network.service_interfaces.is_empty(),
        "the committed baseline must not trip the early endpoint guard",
    );
    let mut network_with_endpoint = current.config.network.clone();
    network_with_endpoint
        .service_interfaces
        .push(endpoint.clone());
    db::instance::update_network_config(
        writer_txn.as_mut(),
        instance.id,
        current.network_config_version,
        &network_with_endpoint,
        false,
    )
    .await
    .unwrap();

    // Start through the public RPC and wait until ForceDeletion has committed and
    // the late guard is blocked acquiring the writer-owned Instance row.
    let api = managed_host.api.clone();
    let host_id = managed_host.id;
    let force_delete_task = tokio::spawn(async move {
        api.admin_force_delete_machine(Request::new(force_delete_request(&host_id)))
            .await
    });
    wait_until_blocked_on(&env.pool, "FOR UPDATE OF i").await;

    // Publish the endpoint into the late reread, which must stop before marking
    // the Instance deleted or starting ownership cleanup.
    writer_txn.commit().await.unwrap();
    let error = force_delete_task
        .await
        .expect("force-delete task must complete")
        .expect_err("the post-transition endpoint guard must reject force-delete");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        format!(
            "instance {} retains service VPC endpoints; wait for observed service-network cleanup before force deletion",
            instance.id,
        ),
    );

    // Reload persisted state. ForceDeletion proves the early guard passed, while
    // a live Instance proves the late guard ran before the deletion marker.
    let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
    assert_eq!(
        snapshot.managed_state,
        ManagedHostState::ForceDeletion,
        "the Machine transition must commit before the guarded Instance reread",
    );
    let persisted = snapshot
        .instance
        .expect("the late guard must retain the Instance");
    assert!(
        persisted.deleted.is_none(),
        "the late guard must stop before marking the Instance deleted",
    );
    assert_eq!(
        persisted.config.network.service_interfaces,
        vec![endpoint],
        "the concurrent endpoint must remain owned by the live Instance",
    );
}

/// Test-only function that locks one address so force-delete pauses after
/// marking the Instance but before physically deleting it.
async fn lock_instance_address(txn: &mut PgConnection, instance_id: InstanceId) {
    let address_id: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM instance_addresses
         WHERE instance_id = $1
         ORDER BY id
         LIMIT 1
         FOR UPDATE",
    )
    .bind(instance_id)
    .fetch_optional(txn)
    .await
    .unwrap();
    assert!(
        address_id.is_some(),
        "fixture Instance must have an address to gate cleanup",
    );
}

async fn retired_membership_is_recorded(pool: &sqlx::PgPool, membership: &IbMembership) -> bool {
    db::retired_ib_membership::find_recorded_candidates(pool, std::slice::from_ref(membership))
        .await
        .unwrap()
        == vec![membership.clone()]
}

fn validate_delete_response<H, D>(
    response: &rpc::forge::AdminForceDeleteMachineResponse,
    host_machine_id: Option<&H>,
    dpu_machine_id: &D,
) where
    H: MachineIdSubtypeTrait,
    D: MachineIdSubtypeTrait,
{
    assert_eq!(response.dpu_machine_id, dpu_machine_id.to_string());
    assert_eq!(
        response.managed_host_machine_id,
        host_machine_id.map(|id| id.to_string()).unwrap_or_default()
    );
    assert!(!response.dpu_bmc_ip.is_empty());
    if let Some(host_machine_id) = host_machine_id {
        if host_machine_id.machine_type() == MachineType::Host {
            assert!(!response.managed_host_bmc_ip.is_empty());
        }
    } else {
        assert!(response.managed_host_bmc_ip.is_empty());
    }
}

fn validate_delete_response_multi_dpu<H, D>(
    response: &rpc::forge::AdminForceDeleteMachineResponse,
    host_machine_id: Option<&H>,
    dpu_machine_ids: &[D],
) where
    H: MachineIdSubtypeTrait,
    D: MachineIdSubtypeTrait,
{
    assert_eq!(
        response
            .dpu_machine_ids
            .iter()
            .map(|i| i.to_owned())
            .collect::<HashSet<_>>(),
        dpu_machine_ids
            .iter()
            .map(|i| i.to_string())
            .collect::<HashSet<_>>()
    );
    assert_eq!(
        response.managed_host_machine_id,
        host_machine_id.map(|id| id.to_string()).unwrap_or_default()
    );
    assert!(!response.dpu_bmc_ip.is_empty());
    if let Some(host_machine_id) = host_machine_id {
        if host_machine_id.machine_type() == MachineType::Host {
            assert!(!response.managed_host_bmc_ip.is_empty());
        }
    } else {
        assert!(response.managed_host_bmc_ip.is_empty());
    }
}

/// Validates that the Machine has been fully deleted
async fn validate_machine_deletion(
    env: &TestEnv,
    machine_id: &MachineId,
    bmc_addrs: Option<&Vec<IpAddr>>,
) {
    // The machine should be now be gone in the API
    let response = env.find_machine(machine_id).await;
    assert!(response.is_empty());

    // And it should also be gone on the DB layer
    assert!(
        db::machine::find_one(&env.pool, machine_id, MachineSearchConfig::default())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db::machine_topology::find_by_machine_ids(&env.pool, &[*machine_id])
            .await
            .unwrap()
            .is_empty()
    );

    // The history should remain in table.
    assert!(
        !db::state_history::find_by_object_ids(
            &env.pool,
            db::state_history::StateHistoryTableId::Machine,
            &[*machine_id],
        )
        .await
        .unwrap()
        .is_empty()
    );

    if let Some(bmc_addrs) = bmc_addrs {
        for bmc_addr in bmc_addrs {
            assert!(
                db::explored_endpoints::find_all_by_ip(*bmc_addr, &env.pool)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

/// A preparation deadline while state-history retention is busy leaves Machine state and
/// pending intent unchanged. A later request can delete the host after retention ends.
#[crate::sqlx_test]
async fn force_delete_history_deadline_preserves_machines(pool: sqlx::PgPool) {
    // Capture the host and DPU state before an independent transaction takes the host history advisory.
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let mut txn = env.db_txn().await;
    let original = managed_host.snapshot(&mut txn).await;
    txn.rollback().await.expect("finish the baseline read");
    let mut history_guard = env.db_txn().await;
    assert!(
        db::machine::try_lock_machine_state_history(
            history_guard.as_mut(),
            &managed_host.id.into(),
        )
        .await
        .expect("hold the host history advisory")
    );

    // Establish the actual history wait before expiring the request clock.
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(history_guard.as_mut())
        .await
        .unwrap();
    let mut request = Request::new(force_delete_request(&managed_host.id));
    request.set_timeout(std::time::Duration::from_secs(300));
    let delete = futures_util::future::maybe_done(env.api.admin_force_delete_machine(request));
    tokio::pin!(delete);
    machine_preparation::pending_at(
        delete.as_mut(),
        &env.pool,
        pid,
        "SELECT pg_advisory_xact_lock",
    )
    .await;
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(301)).await;
    tokio::time::resume();
    tokio::time::timeout(std::time::Duration::from_secs(15), &mut delete)
        .await
        .unwrap();
    let error = delete.as_mut().take_output().unwrap().unwrap_err();
    assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
    assert_eq!(
        error.message(),
        "force-delete machine database preparation deadline exceeded"
    );

    // Reload while the advisory is held to verify host state, networking, pending intent, and DPU state.
    let mut txn = env.db_txn().await;
    let retained = managed_host.snapshot(&mut txn).await;
    assert_eq!(
        retained.host_snapshot.state.value,
        original.host_snapshot.state.value
    );
    assert_eq!(
        retained.host_snapshot.state.version,
        original.host_snapshot.state.version
    );
    assert_eq!(
        retained.host_snapshot.network_config.value,
        original.host_snapshot.network_config.value
    );
    assert_eq!(
        retained.host_snapshot.network_config.version,
        original.host_snapshot.network_config.version
    );
    assert_eq!(
        retained.host_snapshot.force_delete_requires_admin_ack,
        original.host_snapshot.force_delete_requires_admin_ack
    );
    assert_eq!(retained.dpu_snapshots.len(), original.dpu_snapshots.len());
    for (retained_dpu, original_dpu) in retained.dpu_snapshots.iter().zip(&original.dpu_snapshots) {
        assert_eq!(retained_dpu.id, original_dpu.id);
        assert_eq!(retained_dpu.state.value, original_dpu.state.value);
        assert_eq!(retained_dpu.state.version, original_dpu.state.version);
    }
    txn.rollback()
        .await
        .expect("finish the retained-state check");

    // Releasing retention must make the same public request usable without repairing partial deletion.
    history_guard
        .rollback()
        .await
        .expect("release the history advisory");
    let completed = force_delete(&env, &managed_host.id.into()).await;
    assert!(completed.all_done);
    assert!(env.find_machine(&managed_host.id.into()).await.is_empty());
}

/// Allocation locks the host Machine before inserting its Instance. If
/// force-delete waits behind that lock, it must read membership after the wait
/// and reject deletion without the explicit Instance override.
#[crate::sqlx_test]
async fn test_admin_force_delete_rejects_instance_committed_before_machine_lock(
    pool: sqlx::PgPool,
) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let instance_id = InstanceId::new();
    let ids = managed_host
        .dpu_ids
        .iter()
        .copied()
        .map(MachineId::from)
        .chain([managed_host.id.into()])
        .collect::<Vec<_>>();
    let history_before = machine_preparation::histories(&env.pool, &ids).await;

    // Model allocation's Machine -> Instance lock/write order. This
    // transaction owns the host `machines` row while no `instances` row is
    // visible, then persists the Instance before releasing the Machine.
    let mut allocation_txn = env.pool.txn_begin().await.unwrap();
    let locked_machine = db::machine::find_one(
        allocation_txn.as_mut(),
        &managed_host.id,
        MachineSearchConfig {
            for_update: true,
            ..MachineSearchConfig::default()
        },
    )
    .await
    .unwrap();
    assert!(
        locked_machine.is_some(),
        "fixture host must exist to be locked",
    );
    assert!(
        db::instance::find_id_by_machine_id(allocation_txn.as_mut(), &managed_host.id)
            .await
            .unwrap()
            .is_none(),
        "fixture host must not have an Instance before concurrent allocation",
    );

    // Force-delete cannot read authoritative Instance membership until it owns
    // the same Machine row lock as allocation.
    let api = managed_host.api.clone();
    let host_id = managed_host.id;
    let force_delete_task = tokio::spawn(async move {
        api.admin_force_delete_machine(tonic::Request::new(AdminForceDeleteMachineRequest {
            host_query: host_id.to_string(),
            delete_interfaces: false,
            delete_bmc_interfaces: false,
            delete_bmc_credentials: false,
            allow_delete_with_orphaned_dpf_crds: false,
            delete_bmc_suppressions: false,
            delete_retained_boot_interfaces: false,
            allow_delete_with_instance_type: false,
            allow_delete_with_instance: false,
            release_preserved_addresses: false,
            wait_for_instance_dpu: false,
        }))
        .await
    });
    wait_until_blocked_on(
        &env.pool,
        "SELECT id FROM machines WHERE id = $1 FOR UPDATE",
    )
    .await;

    let config = InstanceConfig {
        tenant: TenantConfig {
            tenant_organization_id: TenantOrganizationId::try_from("force-delete-race".to_string())
                .unwrap(),
            tenant_keyset_ids: Vec::new(),
            hostname: None,
        },
        os: OperatingSystem {
            user_data: None,
            variant: OperatingSystemVariant::Ipxe(InlineIpxe {
                ipxe_script: "#!ipxe".to_string(),
            }),
            phone_home_enabled: false,
            run_provisioning_instructions_on_every_boot: false,
        },
        network: InstanceNetworkConfig::default(),
        infiniband: InstanceInfinibandConfig::default(),
        network_security_group_id: None,
        extension_services: InstanceExtensionServicesConfig::default(),
        nvlink: InstanceNvLinkConfig::default(),
        spxconfig: InstanceSpxConfig::default(),
        power_profile: None,
    };
    let version = ConfigVersion::initial();
    db::instance::batch_persist(
        vec![NewInstance {
            instance_id,
            machine_id: managed_host.id.into(),
            instance_type_id: None,
            config: &config,
            metadata: Metadata::default(),
            config_version: version,
            network_config_version: version,
            ib_config_version: version,
            extension_services_config_version: version,
            nvlink_config_version: version,
            spx_config_version: version,
        }],
        allocation_txn.as_mut(),
    )
    .await
    .unwrap();
    allocation_txn.commit().await.unwrap();

    let error = force_delete_task
        .await
        .unwrap()
        .expect_err("force-delete must reject the Instance committed while it waited");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(
        error
            .message()
            .contains("attached instance must be removed")
    );
    assert_eq!(
        machine_preparation::histories(&env.pool, &ids).await,
        history_before
    );
    assert!(
        db::instance::find_by_id(&env.pool, instance_id)
            .await
            .unwrap()
            .is_some(),
        "the rejected force-delete must retain the concurrent Instance"
    );
    for machine_id in managed_host
        .dpu_ids
        .iter()
        .copied()
        .map(MachineId::from)
        .chain(std::iter::once(managed_host.id.into()))
    {
        assert_eq!(
            db::machine::find_one(&env.pool, &machine_id, Default::default())
                .await
                .unwrap()
                .unwrap()
                .state
                .value,
            ManagedHostState::Ready
        );
        assert_eq!(
            env.find_machine(&machine_id).await.len(),
            1,
            "the rejected force-delete must retain Machine {machine_id}"
        );
    }
}

#[crate::sqlx_test]
async fn test_admin_force_delete_rereads_config_committed_before_marker(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let [segment_id, generated_segment_id] = env
        .create_vpc_and_tenant_segments(2)
        .await
        .try_into()
        .unwrap();
    let managed_host = create_managed_host(&env).await;
    let instance = managed_host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    let mut writer_txn = env.pool.txn_begin().await.unwrap();
    db::instance::find_by_id_for_update(writer_txn.as_mut(), instance.id)
        .await
        .unwrap()
        .expect("fixture Instance must exist to be locked");
    let initial = db::instance::find_by_id(writer_txn.as_mut(), instance.id)
        .await
        .unwrap()
        .unwrap();
    let mut updated_metadata = initial.metadata.clone();
    updated_metadata.description = "committed before force-delete".to_string();
    // Hold the Instance lock while force-delete captures its initial config.
    // Commit the final config writes only once deletion reaches the marker lock.
    let mut requested_network = initial.config.network.clone();
    let interface = &mut requested_network.interfaces[0];
    interface.network_details = Some(NetworkDetails::VpcPrefixId(VpcPrefixId::new()));
    interface.network_segment_id = Some(generated_segment_id);
    let mut address_guard = env.pool.txn_begin().await.unwrap();
    lock_instance_address(address_guard.as_mut(), instance.id).await;

    let machine_id = managed_host.id.into();
    let force_delete = force_delete_with_network_ack(&env, &machine_id);
    let orchestrate = async {
        wait_until_blocked_on(&env.pool, "FOR UPDATE OF i").await;
        db::instance::trigger_update_network_config_request(
            &instance.id,
            &initial.config.network,
            &requested_network,
            &mut writer_txn,
        )
        .await
        .unwrap();
        db::instance::update_config(
            writer_txn.as_mut(),
            instance.id,
            initial.config_version,
            initial.config.clone(),
            updated_metadata.clone(),
        )
        .await
        .unwrap();
        writer_txn.commit().await.unwrap();

        wait_until_blocked_on(&env.pool, "SELECT id FROM instance_addresses").await;
        let marked = db::instance::find_by_id(&env.pool, instance.id)
            .await
            .unwrap()
            .expect("address gate must keep the marked Instance available");
        assert!(marked.deleted.is_some());
        assert_eq!(
            marked
                .update_network_config_request
                .as_ref()
                .expect("the pending network update committed before the marker must be captured")
                .new_config,
            requested_network,
        );
        assert_eq!(marked.metadata, updated_metadata);
        assert_eq!(
            marked.config_version.version_nr(),
            initial.config_version.version_nr() + 1,
        );

        address_guard.commit().await.unwrap();
    };

    let (response, ()) = tokio::join!(force_delete, orchestrate);
    let response = response.unwrap().into_inner();
    validate_delete_response(&response, Some(&managed_host.id), &managed_host.dpu().id);
    for machine_id in [managed_host.id.into(), managed_host.dpu().id.into()] {
        validate_machine_deletion(&env, &machine_id, None).await;
    }
    let generated_segment_is_deleted: bool =
        sqlx::query_scalar("SELECT deleted IS NOT NULL FROM network_segments WHERE id = $1")
            .bind(generated_segment_id)
            .fetch_one(&env.pool)
            .await
            .unwrap();
    assert!(
        generated_segment_is_deleted,
        "force-delete must clean resources from the configuration committed before the marker",
    );
}

#[crate::sqlx_test]
async fn test_admin_force_delete_marker_rejects_started_config_update(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let managed_host = create_managed_host(&env).await;
    let instance = managed_host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    let mut stale_writer_txn = env.pool.txn_begin().await.unwrap();
    let initial = db::instance::find_by_id(stale_writer_txn.as_mut(), instance.id)
        .await
        .unwrap()
        .unwrap();
    let initial_metadata = initial.metadata.clone();
    let mut rejected_metadata = initial_metadata.clone();
    rejected_metadata.description = "must not commit after force-delete".to_string();

    let mut address_guard = env.pool.txn_begin().await.unwrap();
    lock_instance_address(address_guard.as_mut(), instance.id).await;

    let machine_id = managed_host.id.into();
    let force_delete = force_delete_with_network_ack(&env, &machine_id);
    let orchestrate = async {
        wait_until_blocked_on(&env.pool, "SELECT id FROM instance_addresses").await;

        let error = db::instance::update_config(
            stale_writer_txn.as_mut(),
            instance.id,
            initial.config_version,
            initial.config.clone(),
            rejected_metadata,
        )
        .await
        .expect_err("a config update whose terminal write runs after the marker must not commit");
        assert!(
            matches!(error, db::DatabaseError::FailedPrecondition(_)),
            "unexpected config update error: {error:?}",
        );
        stale_writer_txn.rollback().await.unwrap();

        let marked = db::instance::find_by_id(&env.pool, instance.id)
            .await
            .unwrap()
            .expect("address gate must keep the marked Instance available");
        assert!(marked.deleted.is_some());
        assert_eq!(marked.metadata, initial_metadata);
        assert_eq!(marked.config_version, initial.config_version);

        address_guard.commit().await.unwrap();
    };

    let (response, ()) = tokio::join!(force_delete, orchestrate);
    let response = response.unwrap().into_inner();
    validate_delete_response(&response, Some(&managed_host.id), &managed_host.dpu().id);
    for machine_id in [managed_host.id.into(), managed_host.dpu().id.into()] {
        validate_machine_deletion(&env, &machine_id, None).await;
    }
}

#[crate::sqlx_test]
async fn test_admin_force_delete_host_with_ib_instance(pool: sqlx::PgPool) {
    let mut config = common::api_fixtures::get_config();
    config.ib_config = Some(IBFabricConfig {
        enabled: true,
        ..Default::default()
    });

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config),
    )
    .await;

    let segment_id = env.create_vpc_and_tenant_segment().await;
    let (ib_partition_id, ib_partition) = create_ib_partition(
        &env,
        "test_ib_partition".to_string(),
        DEFAULT_TENANT.to_string(),
    )
    .await;

    env.run_ib_partition_controller_iteration().await;

    let ib_partition_status = get_partition_status(&env.api, ib_partition_id).await;
    assert_eq!(
        TenantState::try_from(ib_partition_status.state).unwrap(),
        TenantState::Ready
    );
    assert_eq!(
        ib_partition.status.clone().unwrap().state,
        ib_partition_status.state
    );
    assert_eq!(
        ib_partition.status.clone().unwrap().pkey,
        ib_partition_status.pkey
    );
    assert!(ib_partition_status.pkey.is_some());
    assert!(ib_partition_status.mtu.is_none());
    assert!(ib_partition_status.rate_limit.is_none());
    assert!(ib_partition_status.service_level.is_none());

    let mh = create_managed_host(&env).await;

    env.run_machine_state_controller_iteration().await;

    let mut txn = env
        .pool
        .clone()
        .txn_begin()
        .await
        .expect("Unable to create transaction on database pool");

    let machine = mh.host().db_machine(&mut txn).await;
    txn.commit().await.unwrap();

    let ib_fabric = env
        .ib_fabric_manager
        .new_client(DEFAULT_IB_FABRIC_NAME)
        .await
        .unwrap();

    assert_eq!(machine.current_state(), &ManagedHostState::Ready);
    assert!(!machine.is_dpu());
    assert!(machine.status.hardware_info.as_ref().is_some());
    assert_eq!(
        machine
            .status
            .hardware_info
            .as_ref()
            .unwrap()
            .infiniband_interfaces
            .len(),
        6
    );
    assert!(
        machine
            .status
            .infiniband_status_observation
            .as_ref()
            .is_some()
    );
    assert_eq!(
        machine
            .status
            .infiniband_status_observation
            .as_ref()
            .unwrap()
            .ib_interfaces
            .len(),
        6
    );
    assert_eq!(ib_fabric.find_ib_port(None).await.unwrap().len(), 6);

    let ib_config = rpc::forge::InstanceInfinibandConfig {
        ib_interfaces: vec![rpc::forge::InstanceIbInterfaceConfig {
            function_type: rpc::forge::InterfaceFunctionType::Physical as i32,
            virtual_function_id: None,
            ib_partition_id: Some(ib_partition_id),
            device: "MT2910 Family [ConnectX-7]".to_string(),
            vendor: None,
            device_instance: 1,
        }],
    };

    let (tinstance, instance) =
        create_instance_with_ib_config(&env, &mh, ib_config, segment_id).await;

    let mut txn = env
        .pool
        .clone()
        .txn_begin()
        .await
        .expect("Unable to create transaction on database pool");
    assert!(matches!(
        mh.host().db_machine(&mut txn).await.current_state(),
        ManagedHostState::Assigned {
            instance_state: InstanceState::Ready
        }
    ));
    txn.commit().await.unwrap();

    let check_instance = tinstance.rpc_instance().await;
    assert_eq!(check_instance.machine_id(), mh.id);
    assert_eq!(check_instance.status().tenant(), rpc::TenantState::Ready);
    assert_eq!(instance, check_instance);

    let ib_config = check_instance.config().infiniband();
    assert_eq!(ib_config.ib_interfaces.len(), 1);

    let ib_status = check_instance.status().infiniband();
    assert_eq!(ib_status.ib_interfaces.len(), 1);

    // one ib port in UFM
    let hex_pkey = ib_partition.status.clone().unwrap().pkey.unwrap();
    let pkey: u16 = u16::from_str_radix(hex_pkey.strip_prefix("0x").unwrap(), 16)
        .expect("Failed to parse string to integer");
    let guid = ib_status.ib_interfaces[0].guid.clone().unwrap();
    let guids = HashSet::from_iter([guid.clone()]);
    let filter = ib::Filter {
        guids: Some(guids.clone()),
        pkey: Some(pkey),
        state: Some(model::ib::IBPortState::Active),
    };
    assert_eq!(ib_fabric.find_ib_port(Some(filter)).await.unwrap().len(), 1);

    let retired_membership = IbMembership {
        fabric: DEFAULT_IB_FABRIC_NAME.to_string(),
        pkey: PartitionKey::try_from(pkey).unwrap(),
        guid,
    };
    let ib_network = ib_fabric
        .get_ib_network(
            pkey,
            GetPartitionOptions {
                include_guids_data: false,
                include_qos_conf: true,
            },
        )
        .await
        .unwrap();

    let mock_fabric = env.ib_fabric_manager.get_mock_manager();
    mock_fabric.set_unbind_failure(true);
    let mut request = force_delete_request(&mh.id);
    request.allow_delete_with_instance = true;
    let error = env
        .api
        .admin_force_delete_machine(Request::new(request))
        .await
        .expect_err("the simulated UFM failure must stop force-delete");
    assert!(error.message().contains("simulated UFM unbind failure"));
    let retained_instance = db::instance::find_by_id(&env.pool, tinstance.id)
        .await
        .unwrap()
        .expect("UFM failure must not delete the Instance");
    let deleted_at = retained_instance
        .deleted
        .expect("force-delete must mark the Instance before calling UFM");
    assert!(
        retired_membership_is_recorded(&env.pool, &retired_membership).await,
        "force-delete must commit the retired membership before calling UFM"
    );

    let mut request = force_delete_request(&mh.id);
    request.allow_delete_with_instance = true;
    let repeated_error = env
        .api
        .admin_force_delete_machine(Request::new(request))
        .await
        .expect_err("the repeated UFM failure must stop the retry");
    assert!(
        repeated_error
            .message()
            .contains("simulated UFM unbind failure")
    );
    let retained_after_retry = db::instance::find_by_id(&env.pool, tinstance.id)
        .await
        .unwrap()
        .expect("a repeated UFM failure must retain the Instance");
    assert_eq!(
        retained_after_retry.deleted.as_ref(),
        Some(&deleted_at),
        "a retry must preserve the original deletion timestamp",
    );

    mock_fabric.set_unbind_failure(false);

    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        let mut instance_guard = env.pool.txn_begin().await.unwrap();
        db::instance::find_by_id_for_update(instance_guard.as_mut(), tinstance.id)
            .await
            .unwrap()
            .expect("the failed cleanup must retain the Instance");
        assert_eq!(
            sqlx::query_scalar::<_, Option<bool>>(
                "SELECT force_delete_requires_admin_ack FROM machines WHERE id = $1",
            )
            .bind(mh.id)
            .fetch_one(instance_guard.as_mut())
            .await
            .unwrap(),
            Some(false),
        );
        let addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
            instance_guard.as_mut(),
            &tinstance.id,
            &segment_id,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|address| (address.address, address.prefix, address.vpc_id))
        .collect::<HashSet<_>>();
        assert!(!addresses.is_empty());

        // Pause the default request after it commits admission. A later
        // opt-in must still prevent this request from deleting the Instance.
        let deleting = env
            .api
            .admin_force_delete_machine(Request::new(force_delete_request(&mh.id)));
        tokio::pin!(deleting);
        tokio::select! {
            result = &mut deleting => panic!("default request passed the Instance lock: {result:?}"),
            _ = wait_until_blocked_on(&env.pool, "FOR UPDATE OF i") => {},
        }

        // The first routing lock has been released. Queue the opt-in ahead
        // of the default request's final cleanup transaction.
        let mut routing_guard = env.pool.txn_begin().await.unwrap();
        db::tenant_prefix_overlap::lock_checks(&mut routing_guard)
            .await
            .unwrap();
        let routing_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(routing_guard.as_mut())
            .await
            .unwrap();
        let opting_in = env.api.admin_force_delete_machine(Request::new(
            AdminForceDeleteMachineRequest {
                wait_for_instance_dpu: true,
                ..force_delete_request(&mh.id)
            },
        ));
        tokio::pin!(opting_in);
        let opt_in_pid = tokio::select! {
            result = &mut deleting => panic!("default request passed the Instance lock: {result:?}"),
            result = &mut opting_in => panic!("opt-in request passed the routing lock: {result:?}"),
            pid = wait_for_advisory_waiter(&env.pool, routing_pid, None) => pid,
        };

        // Let UFM cleanup finish, then verify its final transaction waits
        // behind the opt-in before releasing the routing lock.
        instance_guard.commit().await.unwrap();
        tokio::select! {
            result = &mut deleting => panic!("default cleanup passed the queued opt-in: {result:?}"),
            result = &mut opting_in => panic!("opt-in request passed the routing lock: {result:?}"),
            _ = wait_for_advisory_waiter(&env.pool, opt_in_pid, None) => {},
        }
        routing_guard.commit().await.unwrap();
        let (deleting, opting_in) = tokio::join!(deleting, opting_in);
        for (request, response) in [("default", deleting), ("opt-in", opting_in)] {
            assert!(
                !response.unwrap().into_inner().all_done,
                "{request} request must wait for the Admin acknowledgement",
            );
        }

        let mut txn = env.pool.txn_begin().await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, Option<bool>>(
                "SELECT force_delete_requires_admin_ack FROM machines WHERE id = $1",
            )
            .bind(mh.id)
            .fetch_one(txn.as_mut())
            .await
            .unwrap(),
            Some(true),
        );
        let snapshot = mh.snapshot(&mut txn).await;
        assert_eq!(snapshot.managed_state, ManagedHostState::ForceDeletion);
        assert!(snapshot.use_admin_network());
        assert!(!snapshot.managed_host_network_config_version_synced());
        assert_eq!(snapshot.dpu_snapshots.len(), mh.dpu_ids.len());
        let retained = snapshot.instance.as_ref().unwrap();
        assert_eq!(retained.id, tinstance.id);
        assert_eq!(retained.deleted.as_ref(), Some(&deleted_at));
        let retained_addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
            txn.as_mut(),
            &tinstance.id,
            &segment_id,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|address| (address.address, address.prefix, address.vpc_id))
        .collect::<HashSet<_>>();
        assert_eq!(retained_addresses, addresses);
        txn.commit().await.unwrap();

        mh.network_configured(&env).await;
    })
    .await
    .expect("concurrent force-delete requests must retain the Instance until Admin is acknowledged");

    let response = force_delete(&env, &mh.id).await;
    validate_delete_response(&response, Some(&mh.id), &mh.dpu().id);

    // after host deleted, ib port should be removed from UFM
    let filter = ib::Filter {
        guids: Some(guids.iter().cloned().collect()),
        pkey: Some(pkey),
        state: Some(model::ib::IBPortState::Active),
    };
    assert_eq!(ib_fabric.find_ib_port(Some(filter)).await.unwrap().len(), 0);

    assert!(env.find_machine(&mh.id).await.is_empty());
    assert!(env.find_machine(&mh.dpu().id).await.is_empty());

    assert_eq!(response.ufm_unregistrations, 1);
    assert!(response.all_done, "Host and DPU must be deleted");
    assert!(
        retired_membership_is_recorded(&env.pool, &retired_membership).await,
        "successful retry must keep the exact retired membership"
    );

    // Model a bind from an older monitor pass completing after force-delete.
    // The durable record must let a later pass remove it again.
    ib_fabric
        .bind_ib_ports(ib_network, vec![retired_membership.guid.clone()])
        .await
        .unwrap();
    env.run_ib_fabric_monitor_iteration().await;
    let filter = ib::Filter {
        guids: Some(guids),
        pkey: Some(pkey),
        state: Some(model::ib::IBPortState::Active),
    };
    assert_eq!(ib_fabric.find_ib_port(Some(filter)).await.unwrap().len(), 0);
    assert!(
        retired_membership_is_recorded(&env.pool, &retired_membership).await,
        "monitor cleanup must keep the exact retired membership"
    );

    // Everything should be gone now
    for id in [mh.id.into(), mh.dpu().id.into()] {
        validate_machine_deletion(&env, &id, None).await;
    }
}

#[crate::sqlx_test]
async fn test_admin_force_delete_managed_host_multi_dpu(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host_multi_dpu(&env, 2).await;
    let host_machine = mh.host().rpc_machine().await;
    let dpu_ids = host_machine
        .status
        .as_ref()
        .unwrap()
        .associated_dpu_machine_ids
        .clone();
    assert_eq!(
        dpu_ids.len(),
        2,
        "Should have gotten 2 DPUs from the managed host we created"
    );

    assert!(
        env.api
            .find_machines_by_ids(tonic::Request::new(rpc::forge::MachinesByIdsRequest {
                machine_ids: dpu_ids.iter().copied().map(Into::into).collect(),
                ..Default::default()
            }))
            .await
            .is_ok_and(|response| response.into_inner().machines.len() == 2),
        "Expected to find 2 dpu machines when looking up by ID"
    );

    // Delete the *host* machine
    let response = force_delete(&env, &mh.host().id).await;

    validate_delete_response_multi_dpu(&response, Some(&mh.host().id), dpu_ids.as_slice());

    validate_machine_deletion(&env, &mh.host().id, None).await;
    for id in &dpu_ids {
        validate_machine_deletion(&env, id, None).await;
    }
}

/// Default cleanup and a fresh request without an Instance do not require an
/// acknowledgement, even when the DPU is offline with tenant networking requested.
#[crate::sqlx_test]
async fn force_delete_without_an_instance_wait_requirement_cleans_up_offline(pool: sqlx::PgPool) {
    struct CleanupCase {
        delete_instance_first: bool,
        wait_for_instance_dpu: bool,
    }

    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let cases = [
        Case {
            scenario: "an assigned host does not wait unless requested",
            input: CleanupCase {
                delete_instance_first: false,
                wait_for_instance_dpu: false,
            },
            expect: Yields(true),
        },
        Case {
            scenario: "an opted-in request without an Instance ignores leftover tenant intent",
            input: CleanupCase {
                delete_instance_first: true,
                wait_for_instance_dpu: true,
            },
            expect: Yields(true),
        },
    ];

    check_cases_async(cases, |case| {
        let env = &env;
        async move {
            let managed_host = create_managed_host(env).await;
            let instance = managed_host
                .instance_builer(env)
                .single_interface_network_config(segment_id)
                .build()
                .await;
            let mut txn = env.pool.txn_begin().await.unwrap();
            if case.delete_instance_first {
                db::instance::delete(instance.id, txn.as_mut())
                    .await
                    .unwrap();
            }
            sqlx::query("UPDATE machines SET network_status_observation = NULL WHERE id = $1")
                .bind(managed_host.dpu_ids[0])
                .execute(txn.as_mut())
                .await
                .unwrap();
            let snapshot = managed_host.snapshot(&mut txn).await;
            assert_eq!(snapshot.instance.is_none(), case.delete_instance_first);
            assert!(!snapshot.use_admin_network());
            assert!(!snapshot.managed_host_network_config_version_synced());
            txn.commit().await.unwrap();

            let response = env
                .api
                .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
                    wait_for_instance_dpu: case.wait_for_instance_dpu,
                    ..force_delete_request(&managed_host.id)
                }))
                .await
                .unwrap()
                .into_inner();
            assert!(
                db::instance::find_by_id(&env.pool, instance.id)
                    .await
                    .unwrap()
                    .is_none()
            );
            for machine_id in [managed_host.id.into(), managed_host.dpu_ids[0].into()] {
                validate_machine_deletion(env, &machine_id, None).await;
            }
            Ok::<_, ()>(response.all_done)
        }
    })
    .await;
}

/// An opted-in deletion retains every receiver until Admin is acknowledged and
/// rechecks that acknowledgement under the routing lock before releasing resources.
/// Busy pending polls stay responsive, while free rows still expose another owner.
#[crate::sqlx_test]
async fn force_delete_retains_instance_until_every_dpu_acknowledges_admin(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.dpu_config.restart_ovs_on_use_admin_network_change = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let managed_host = create_managed_host_multi_dpu(&env, 2).await;
    let other_host = create_managed_host(&env).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let instance = managed_host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let mut txn = env.pool.txn_begin().await.unwrap();
    let tenant_snapshot = managed_host.snapshot(&mut txn).await;
    assert!(!tenant_snapshot.use_admin_network());
    assert!(tenant_snapshot.managed_host_network_config_version_synced());
    let addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
        txn.as_mut(),
        &instance.id,
        &segment_id,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|address| (address.address, address.prefix, address.vpc_id))
    .collect::<Vec<_>>();
    assert!(!addresses.is_empty());
    txn.commit().await.unwrap();

    // A request naming one DPU still protects the host's entire topology.
    let waiting = env
        .api
        .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
            wait_for_instance_dpu: true,
            ..force_delete_request(&managed_host.dpu_ids[0])
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(!waiting.all_done);
    assert_eq!(waiting.instance_id, instance.id.to_string());
    let mut txn = env.pool.txn_begin().await.unwrap();
    let admin_snapshot = managed_host.snapshot(&mut txn).await;
    let admin_version = admin_snapshot.host_snapshot.network_config.version;
    assert!(admin_snapshot.use_admin_network());
    assert_ne!(
        admin_version,
        tenant_snapshot.host_snapshot.network_config.version
    );
    let primary_dpu = admin_snapshot
        .host_snapshot
        .status
        .interfaces
        .iter()
        .find(|interface| interface.primary_interface)
        .unwrap()
        .attached_dpu_machine_id
        .unwrap();
    for dpu in &admin_snapshot.dpu_snapshots {
        assert_eq!(
            dpu.network_config
                .use_admin_network_changed
                .unwrap_or(false),
            dpu.id == primary_dpu,
        );
    }
    txn.commit().await.unwrap();

    // Only the first request opts in. Retries cannot cancel its recorded wait.
    for acknowledged_dpus in [0, 1] {
        if acknowledged_dpus == 1 {
            network_configured_with_health(&env, &managed_host.dpu_ids[0], None).await;
            sqlx::query("UPDATE machines SET network_status_observation = NULL WHERE id = $1")
                .bind(managed_host.dpu_ids[1])
                .execute(&env.pool)
                .await
                .unwrap();
        }
        // Pending acknowledgement needs neither DPU writes nor state history.
        // The second poll keeps DPU rows free while only their interfaces are
        // busy, so a row-lock fallback cannot hide unnecessary interface waits.
        let mut history_blocker = env.pool.begin().await.unwrap();
        for id in managed_host
            .dpu_ids
            .iter()
            .copied()
            .map(MachineId::from)
            .chain([managed_host.id.into()])
        {
            db::machine::lock_machine_state_history(history_blocker.as_mut(), &id)
                .await
                .unwrap();
        }
        if acknowledged_dpus == 0 {
            for id in &managed_host.dpu_ids {
                sqlx::query("SELECT id FROM machines WHERE id = $1 FOR NO KEY UPDATE")
                    .bind(id)
                    .execute(history_blocker.as_mut())
                    .await
                    .unwrap();
            }
        } else {
            let interfaces: Vec<uuid::Uuid> = sqlx::query_scalar(
                "SELECT id FROM machine_interfaces WHERE machine_id = ANY($1)
                 AND attached_dpu_machine_id = ANY($1) FOR UPDATE",
            )
            .bind(&managed_host.dpu_ids)
            .fetch_all(history_blocker.as_mut())
            .await
            .unwrap();
            assert!(!interfaces.is_empty());
        }
        let mut request = Request::new(force_delete_request(&managed_host.id));
        request.set_timeout(std::time::Duration::from_secs(5));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            env.api.admin_force_delete_machine(request),
        )
        .await;
        history_blocker.rollback().await.unwrap();
        let waiting = result
            .expect("pending acknowledgement must not wait for DPU rows, interfaces or history")
            .unwrap()
            .into_inner();
        assert!(!waiting.all_done);
        let mut txn = env.pool.txn_begin().await.unwrap();
        let snapshot = managed_host.snapshot(&mut txn).await;
        assert_eq!(snapshot.managed_state, ManagedHostState::ForceDeletion);
        assert_eq!(snapshot.host_snapshot.network_config.version, admin_version);
        assert!(!snapshot.managed_host_network_config_version_synced());
        assert_eq!(
            sqlx::query_scalar::<_, Option<bool>>(
                "SELECT force_delete_requires_admin_ack FROM machines WHERE id = $1",
            )
            .bind(managed_host.id)
            .fetch_one(txn.as_mut())
            .await
            .unwrap(),
            Some(true),
        );
        assert_eq!(snapshot.dpu_snapshots.len(), 2);
        let retained = snapshot.instance.as_ref().unwrap();
        assert_eq!(retained.id, instance.id);
        assert!(retained.deleted.is_none());
        let retained_addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
            txn.as_mut(),
            &instance.id,
            &segment_id,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|address| (address.address, address.prefix, address.vpc_id))
        .collect::<Vec<_>>();
        assert_eq!(retained_addresses, addresses);
        for machine_id in managed_host
            .dpu_ids
            .iter()
            .copied()
            .map(MachineId::from)
            .chain([managed_host.id.into()])
        {
            let history = db::state_history::for_object(
                txn.as_mut(),
                db::state_history::StateHistoryTableId::Machine,
                &machine_id,
            )
            .await
            .unwrap();
            assert_eq!(
                history
                    .iter()
                    .filter(|record| {
                        serde_json::from_str::<ManagedHostState>(&record.state).unwrap()
                            == ManagedHostState::ForceDeletion
                    })
                    .count(),
                1,
                "polling must not duplicate ForceDeletion history for {machine_id}",
            );
        }
        txn.commit().await.unwrap();
        for dpu_id in &managed_host.dpu_ids {
            let config = env
                .api
                .get_managed_host_network_config(Request::new(
                    rpc::forge::ManagedHostNetworkConfigRequest {
                        dpu_machine_id: Some(*dpu_id),
                    },
                ))
                .await
                .unwrap()
                .into_inner();
            assert!(config.use_admin_network);
            assert!(config.tenant_interfaces.is_empty());
            assert_eq!(
                config.managed_host_config_version,
                admin_version.to_string()
            );
        }
    }

    // A committed conflict must be diagnosed even before the final Admin
    // acknowledgement. All rows are free, so the pending shortcut cannot hide it.
    let other_snapshot = other_host.snapshot(&mut env.db_reader()).await;
    let other_link = other_snapshot
        .host_snapshot
        .status
        .interfaces
        .iter()
        .find(|interface| {
            interface.attached_dpu_machine_id == Some(other_host.dpu_ids[0])
                && interface.interface_type != InterfaceType::Bmc
        })
        .unwrap();
    sqlx::query("UPDATE machine_interfaces SET attached_dpu_machine_id = $1 WHERE id = $2")
        .bind(managed_host.dpu_ids[1])
        .bind(other_link.id)
        .execute(&env.pool)
        .await
        .unwrap();
    // Read stored rows and history before repair so a refusal cannot hide a
    // partial controller/network update or an early Instance deletion.
    let target_ids: Vec<MachineId> = managed_host
        .dpu_ids
        .iter()
        .copied()
        .map(MachineId::from)
        .chain([managed_host.id.into()])
        .collect();
    let persisted_state = || async {
        let machines: Vec<serde_json::Value> =
            sqlx::query_scalar("SELECT to_jsonb(m) FROM machines m WHERE id = ANY($1) ORDER BY id")
                .bind(&target_ids)
                .fetch_all(&env.pool)
                .await
                .unwrap();
        let history = machine_preparation::histories(&env.pool, &target_ids).await;
        let retained_instance: serde_json::Value =
            sqlx::query_scalar("SELECT to_jsonb(i) FROM instances i WHERE id = $1")
                .bind(instance.id)
                .fetch_one(&env.pool)
                .await
                .unwrap();
        (machines, history, retained_instance)
    };
    let before_refusal = persisted_state().await;
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        env.api
            .admin_force_delete_machine(Request::new(force_delete_request(&managed_host.id))),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(
        error
            .message()
            .contains(&format!("belongs to another machine {}", other_host.id))
    );
    assert_eq!(persisted_state().await, before_refusal);
    assert_eq!(
        db::machine_interface::find_one(&env.pool, other_link.id)
            .await
            .unwrap()
            .attached_dpu_machine_id,
        Some(managed_host.dpu_ids[1]),
    );
    sqlx::query("UPDATE machine_interfaces SET attached_dpu_machine_id = $1 WHERE id = $2")
        .bind(other_host.dpu_ids[0])
        .bind(other_link.id)
        .execute(&env.pool)
        .await
        .unwrap();

    network_configured_with_health(&env, &managed_host.dpu_ids[1], None).await;
    let mut address_guard = env.pool.txn_begin().await.unwrap();
    lock_instance_address(address_guard.as_mut(), instance.id).await;
    let deletion = env
        .api
        .admin_force_delete_machine(Request::new(force_delete_request(&managed_host.id)));
    let change_network = async {
        wait_until_blocked_on(&env.pool, "SELECT id FROM instance_addresses").await;
        // The final transaction already owns the routing lock while it waits
        // for the addresses; another routing writer must wait behind it.
        let competing_writer = async {
            let mut txn = env.pool.txn_begin().await.unwrap();
            db::tenant_prefix_overlap::lock_checks(&mut txn)
                .await
                .expect("routing writer acquires the lock after deletion finishes");
            txn.commit().await.unwrap();
        };
        let invalidate_ack = async {
            wait_until_blocked_on(&env.pool, "pg_advisory_xact_lock").await;
            // Machine-side writers can change the version without the routing
            // lock. The final acknowledgement check must catch that change.
            let mut txn = env.pool.txn_begin().await.unwrap();
            assert!(matches!(
                db::machine::try_update_network_config(
                    txn.as_mut(),
                    &managed_host.id,
                    admin_version,
                    &admin_snapshot.host_snapshot.network_config.value,
                )
                .await
                .unwrap(),
                db::ConditionalWrite::Applied(()),
            ));
            address_guard.commit().await.unwrap();
            // Keep the version update open so cleanup must lock the host
            // before checking its acknowledgement and committing removal.
            let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(txn.as_mut())
                .await
                .unwrap();
            common::postgres::wait_for_blocked_query(
                &env.pool,
                writer_pid,
                "SELECT force_delete_requires_admin_ack IS NOT NULL",
            )
            .await;
            txn.commit().await.unwrap();
        };
        tokio::join!(competing_writer, invalidate_ack);
    };
    let (result, ()) = tokio::join!(deletion, change_network);
    assert!(!result.unwrap().into_inner().all_done);
    let retained = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert!(retained.deleted.is_some());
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
    assert_eq!(retained_addresses, addresses);
    managed_host.network_configured(&env).await;

    let response = env
        .api
        .admin_force_delete_machine(Request::new(force_delete_request(&managed_host.id)))
        .await
        .unwrap()
        .into_inner();
    assert!(response.all_done);
    assert_eq!(response.instance_id, instance.id.to_string());
    assert!(
        db::instance::find_by_id(&env.pool, instance.id)
            .await
            .unwrap()
            .is_none()
    );
    for machine_id in managed_host
        .dpu_ids
        .iter()
        .copied()
        .map(MachineId::from)
        .chain([managed_host.id.into()])
    {
        validate_machine_deletion(&env, &machine_id, None).await;
    }
}

/// Once requested, the Admin wait survives a missing Instance and an existing
/// failure between retries and machine-controller iterations.
#[crate::sqlx_test]
async fn force_delete_keeps_requested_wait_after_the_instance_disappears(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let managed_host = create_managed_host(&env).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let instance = managed_host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let mut txn = env.pool.txn_begin().await.unwrap();
    let failure = model::machine::FailureDetails {
        cause: model::machine::FailureCause::NVMECleanFailed {
            err: "failed before force deletion".to_string(),
        },
        source: model::machine::FailureSource::Scout,
        failed_at: chrono::Utc::now(),
    };
    let host = managed_host.host().db_machine(&mut txn).await;
    db::machine::update_failure_details(&host, &mut txn, failure.clone())
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let waiting = env
        .api
        .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
            wait_for_instance_dpu: true,
            ..force_delete_request(&managed_host.id)
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(!waiting.all_done);
    assert_eq!(waiting.instance_id, instance.id.to_string());
    let mut txn = env.pool.txn_begin().await.unwrap();
    db::instance::delete(instance.id, txn.as_mut())
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let mut requested_version = None;
    let mut state_version = None;
    for _ in 0..2 {
        let waiting = env
            .api
            .admin_force_delete_machine(Request::new(force_delete_request(&managed_host.id)))
            .await
            .unwrap()
            .into_inner();
        assert!(!waiting.all_done);
        env.run_machine_state_controller_iteration().await;
        let snapshot = managed_host.snapshot(&mut env.db_reader()).await;
        assert!(snapshot.instance.is_none());
        assert!(snapshot.use_admin_network());
        assert_eq!(snapshot.managed_state, ManagedHostState::ForceDeletion);
        assert_eq!(snapshot.dpu_snapshots.len(), 1);
        assert!(!snapshot.managed_host_network_config_version_synced());
        let version = snapshot.host_snapshot.network_config.version;
        assert_eq!(*requested_version.get_or_insert(version), version);
        let version = snapshot.host_snapshot.state.version;
        assert_eq!(*state_version.get_or_insert(version), version);
        assert_eq!(snapshot.host_snapshot.status.failure_details, failure);
        let history = db::state_history::for_object(
            &env.pool,
            db::state_history::StateHistoryTableId::Machine,
            &MachineId::from(managed_host.id),
        )
        .await
        .unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|record| {
                    serde_json::from_str::<ManagedHostState>(&record.state).unwrap()
                        == ManagedHostState::ForceDeletion
                })
                .count(),
            1,
            "the controller and retries must preserve the first ForceDeletion transition",
        );
    }
    managed_host.network_configured(&env).await;
    let response = env
        .api
        .admin_force_delete_machine(Request::new(force_delete_request(&managed_host.id)))
        .await
        .unwrap()
        .into_inner();
    assert!(response.all_done);
    for machine_id in [managed_host.id.into(), managed_host.dpu_ids[0].into()] {
        validate_machine_deletion(&env, &machine_id, None).await;
    }
}

#[crate::sqlx_test]
async fn test_admin_force_delete_dpu_from_managed_host_multi_dpu(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let mh = create_managed_host_multi_dpu(&env, 2).await;
    let dpu_0_id = mh.dpu_n(0).id;
    let rpc_dpu_ids = mh
        .dpu_ids
        .clone()
        .into_iter()
        .map(Into::into)
        .collect::<Vec<carbide_uuid::machine::MachineId>>();
    assert_eq!(
        mh.dpu_ids.len(),
        2,
        "Should have gotten 2 DPUs from the managed host we created"
    );

    assert!(
        env.api
            .find_machines_by_ids(tonic::Request::new(rpc::forge::MachinesByIdsRequest {
                machine_ids: rpc_dpu_ids.clone(),
                ..Default::default()
            }))
            .await
            .is_ok_and(|response| response.into_inner().machines.len() == 2),
        "Expected to find 2 dpu machines when looking up by ID"
    );

    // Delete one of the *dpu* machines, which should cascade and delete the host and other DPU machines
    let response = force_delete(&env, &dpu_0_id).await;

    validate_delete_response_multi_dpu(&response, Some(&mh.host().id), &rpc_dpu_ids);

    for id in mh
        .dpu_ids
        .iter()
        .copied()
        .map(MachineId::from)
        .chain([mh.id.into()])
    {
        validate_machine_deletion(&env, &id, None).await;
    }
}

// test_admin_force_delete_tenant_state verifies that an instance containing a host machine in a ForceDeletion state will have a TenantState of Terminating.
#[crate::sqlx_test]
async fn test_admin_force_delete_tenant_state(pool: sqlx::PgPool) {
    // 1) setup
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host(&env).await;

    let tinstance = mh
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    // 2) mock force-delete

    // Set `ManagedHostState::ForceDeletion` directly so this test isolates its
    // mapping to `TenantState::Terminating` from the RPC's network
    // acknowledgement workflow.

    let mut txn: db::Transaction<'_> = env.pool.txn_begin().await.unwrap();

    let host_machine = mh.host().db_machine(&mut txn).await;

    db::machine::advance(
        &host_machine,
        &mut txn,
        &ManagedHostState::ForceDeletion,
        None,
    )
    .await
    .unwrap();

    txn.commit().await.unwrap();

    // 3) verify instance's tenant state is rpc::forge::TenantState::Terminating
    let request_instances = tonic::Request::new(InstancesByIdsRequest {
        instance_ids: vec![tinstance.id],
    });
    let mut instance_list = env
        .api
        .find_instances_by_ids(request_instances)
        .await
        .map(|response| response.into_inner())
        .unwrap();

    assert_eq!(instance_list.instances.len(), 1);
    let instance = instance_list.instances.pop().unwrap();

    let current_tenant_state = instance
        .status
        .as_ref()
        .unwrap()
        .tenant
        .as_ref()
        .unwrap()
        .state();
    let expected_tenant_state = rpc::forge::TenantState::Terminating;
    assert_eq!(
        current_tenant_state, expected_tenant_state,
        "The instance has a tenant state of {current_tenant_state:#?} instead of {expected_tenant_state:#?}"
    );
}

#[crate::sqlx_test]
async fn test_admin_force_delete_with_instance_type(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;

    let instance_type_id = get_instance_type_fixture_id(&env).await;

    let (tmp_machine_id, _) = create_managed_host(&env).await.into();

    // Associate the machine with the instance type
    let _ = env
        .api
        .associate_machines_with_instance_type(tonic::Request::new(
            rpc::forge::AssociateMachinesWithInstanceTypeRequest {
                instance_type_id: instance_type_id.clone(),
                machine_ids: vec![tmp_machine_id.to_string()],
            },
        ))
        .await
        .unwrap();

    let mut request = force_delete_request(&tmp_machine_id);
    request.allow_delete_with_instance = false;

    // The default request should fail because the machine is associated with
    // an instance type.
    let error = env
        .api
        .admin_force_delete_machine(tonic::Request::new(request.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);

    let retained_machines = env.find_machine(&tmp_machine_id).await;
    assert_eq!(retained_machines.len(), 1);
    assert_eq!(
        retained_machines[0]
            .config
            .as_ref()
            .unwrap()
            .instance_type_id,
        Some(instance_type_id.to_string())
    );

    // An explicit override should remove the associated machine.
    request.allow_delete_with_instance_type = true;
    let response = env
        .api
        .admin_force_delete_machine(tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner();
    assert!(
        response.all_done,
        "the machine should delete when the instance type override is set"
    );
    assert!(env.find_machine(&tmp_machine_id).await.is_empty());
}

#[crate::sqlx_test]
async fn test_admin_force_delete_with_dpf_keeps_reconciled_credential(pool: sqlx::PgPool) {
    use carbide_secrets::credentials::{
        BmcCredentialType, CredentialKey, CredentialReader, CredentialWriter, Credentials,
    };

    let mut mock = MockDpfOperations::new();
    mock.expect_force_delete_host().returning(|_, _| Ok(()));
    let env = dpf_force_delete_test_env(pool, mock).await;
    let mh = create_managed_host_with_dpf(&env).await;
    let mut txn = env.db_txn().await;
    let snapshot = mh.snapshot(&mut txn).await;
    let device_mac = snapshot.dpu_snapshots[0].status.bmc_info.mac.unwrap();
    db::dpf_bmc_rotation::insert(
        txn.as_mut(),
        &db::dpf_bmc_rotation::Recovery {
            device_mac,
            operation_id: uuid::Uuid::new_v4(),
            host_machine_id: mh.id.to_string(),
            host_dpf_id: snapshot.host_snapshot.dpf_id().unwrap(),
            previous_version: Some(0),
            target_version: 1,
            patch_pending: false,
            detached: false,
        },
    )
    .await
    .unwrap();
    db::dpf_bmc_rotation::record_applied_version(txn.as_mut(), device_mac, Some(1))
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let key = CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::BmcRoot {
            bmc_mac_address: device_mac,
        },
    };
    let reconciled = Credentials::new("root".to_string(), "test-password".to_string());
    env.test_credential_manager
        .set_credentials(&key, &reconciled)
        .await
        .unwrap();

    let mut request = force_delete_request(&mh.id);
    request.delete_bmc_credentials = true;
    let deleted = env
        .api
        .admin_force_delete_machine(Request::new(request))
        .await
        .unwrap()
        .into_inner();
    assert!(deleted.all_done);
    assert_eq!(
        env.test_credential_manager
            .get_credentials(&key)
            .await
            .unwrap(),
        Some(reconciled)
    );
    assert!(
        db::dpf_bmc_rotation::get(&env.pool, device_mac)
            .await
            .unwrap()
            .is_some_and(|recovery| recovery.detached && !recovery.patch_pending)
    );
}

/// An interrupted DPF cleanup of an Admin-only host remains retryable without
/// its offline DPU. Both calls use BMC MAC-derived CR names within the SDK limit.
#[crate::sqlx_test]
async fn test_admin_force_delete_with_dpf_retries_offline_admin_cleanup(pool: sqlx::PgPool) {
    use model::bmc_suppression::{
        BmcSuppressionSource, BmcSuppressionSubsystem, NewBmcSuppression,
    };

    type DpfCallLog = Vec<(String, Vec<String>)>;
    let captured_calls: Arc<std::sync::Mutex<DpfCallLog>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));

    let mut mock = MockDpfOperations::new();
    let cap = captured_calls.clone();
    mock.expect_force_delete_host()
        .returning(move |node_name, device_names| {
            let mut calls = cap.lock().unwrap();
            calls.push((node_name.to_string(), device_names.to_vec()));
            if calls.len() == 1 {
                Err(carbide_dpf::DpfError::InvalidState(
                    "injected cleanup failure".to_string(),
                ))
            } else {
                Ok(())
            }
        });
    let cap = captured_calls.clone();
    mock.expect_delete_host_bmc_credential_secrets()
        .returning(move |_, _| Ok(cap.lock().unwrap().len() >= 3));
    let env = dpf_force_delete_test_env(pool, mock).await;

    let mh = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        create_managed_host_with_dpf(&env),
    )
    .await
    .expect("timed out during initial provisioning");
    let host_id = mh.id;

    // Remove the DPU receipt before either request so both exercise offline Admin cleanup without
    // a later network acknowledgement.
    sqlx::query("UPDATE machines SET network_status_observation = NULL WHERE id = $1")
        .bind(mh.dpu_ids[0])
        .execute(&env.pool)
        .await
        .unwrap();
    let mut txn = env.pool.txn_begin().await.unwrap();
    let snapshot = mh.snapshot(&mut txn).await;
    assert!(snapshot.instance.is_none());
    assert!(snapshot.use_admin_network());
    assert!(!snapshot.managed_host_network_config_version_synced());
    let bmc_macs = [
        snapshot.host_snapshot.status.bmc_info.mac.unwrap(),
        snapshot.dpu_snapshots[0].status.bmc_info.mac.unwrap(),
    ];
    let operation_id = uuid::Uuid::new_v4();
    db::dpf_bmc_rotation::insert(
        txn.as_mut(),
        &db::dpf_bmc_rotation::Recovery {
            device_mac: bmc_macs[1],
            operation_id,
            host_machine_id: host_id.to_string(),
            host_dpf_id: snapshot.host_snapshot.dpf_id().unwrap(),
            previous_version: Some(0),
            target_version: 1,
            patch_pending: false,
            detached: false,
        },
    )
    .await
    .unwrap();
    db::dpf_bmc_rotation::set_patch_pending(txn.as_mut(), bmc_macs[1], operation_id, true)
        .await
        .unwrap();
    for bmc_mac_address in bmc_macs {
        for source in [
            BmcSuppressionSource::DpfProvisioning,
            BmcSuppressionSource::Decommissioning,
        ] {
            db::bmc_suppression::upsert(
                txn.as_mut(),
                &NewBmcSuppression {
                    bmc_mac_address,
                    subsystem: BmcSuppressionSubsystem::SiteExplorer,
                    source,
                    reason: "test".to_string(),
                },
            )
            .await
            .unwrap();
        }
    }
    txn.commit().await.unwrap();

    // Trigger DPF cleanup after confirming Admin remains unsynchronized; the first failure must
    // leave the committed ForceDeletion transition retryable.
    let error = env
        .api
        .admin_force_delete_machine(Request::new(force_delete_request(&host_id)))
        .await
        .expect_err("the first DPF cleanup fails after ForceDeletion commits");
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(error.message().contains("injected cleanup failure"));

    // Reload after the external cleanup failure to prove ForceDeletion committed without
    // restoring the missing DPU receipt.
    let snapshot = mh.snapshot(&mut env.db_reader()).await;
    assert_eq!(snapshot.managed_state, ManagedHostState::ForceDeletion);
    assert!(!snapshot.managed_host_network_config_version_synced());

    for mac in bmc_macs {
        assert_eq!(
            db::bmc_suppression::find_for_bmc(
                &env.pool,
                mac,
                BmcSuppressionSubsystem::SiteExplorer
            )
            .await
            .unwrap(),
            vec![BmcSuppressionSource::Decommissioning],
            "only the provisioning suppression must clear for {mac}, even when DPF cleanup fails",
        );
    }

    // Accepted Secret deletion does not permit Core cleanup while finalizers remain.
    let pending = env
        .api
        .admin_force_delete_machine(Request::new(force_delete_request(&host_id)))
        .await
        .unwrap()
        .into_inner();
    assert!(!pending.all_done);
    let mut txn = env.db_txn().await;
    assert_eq!(
        mh.snapshot(&mut txn).await.managed_state,
        ManagedHostState::ForceDeletion
    );
    txn.commit().await.unwrap();

    // Retry with the same missing observation once credential cleanup is complete.
    let mut request = force_delete_request(&host_id);
    request.delete_bmc_credentials = true;
    let response = env
        .api
        .admin_force_delete_machine(Request::new(request))
        .await
        .expect("retry must preserve offline Admin cleanup")
        .into_inner();
    assert!(response.all_done);
    let recovery = db::dpf_bmc_rotation::get(&env.pool, bmc_macs[1])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovery.operation_id, operation_id);
    assert!(recovery.detached);
    assert!(
        recovery.patch_pending,
        "force-delete must preserve an uncertain credential change"
    );
    for machine_id in [host_id.into(), mh.dpu_ids[0].into()] {
        validate_machine_deletion(&env, &machine_id, None).await;
    }

    let calls = captured_calls.lock().unwrap().clone();
    assert_eq!(
        calls.len(),
        3,
        "cleanup must retry through Secret deletion completion"
    );
    assert_eq!(calls[0], calls[1]);
    assert_eq!(calls[1], calls[2]);

    let (node_id, device_ids) = &calls[0];

    // BMC MAC -> dpf_id formats as `xx-xx-xx-xx-xx-xx` (17 chars). The SDK adds
    // a `node-` prefix to form the CR name, so the id itself must leave room
    // for that prefix within the 48-char DPUNode CRD limit.
    let mac_re = regex::Regex::new(r"^[0-9a-f]{2}(-[0-9a-f]{2}){5}$").unwrap();
    assert!(
        mac_re.is_match(node_id),
        "node_id should be a BMC MAC-derived id (xx-xx-xx-xx-xx-xx), got: {node_id}",
    );
    assert!(
        format!("node-{node_id}").len() <= 48,
        "node CR name must be <= 48 chars for DPUNode CRD, got {} chars",
        format!("node-{node_id}").len(),
    );

    for id in device_ids {
        assert!(
            mac_re.is_match(id),
            "dpu device id should be a MAC-derived id (xx-xx-xx-xx-xx-xx), got: {id}",
        );
        assert!(
            format!("device-{id}").len() <= 48,
            "device CR name must be <= 48 chars, got {} chars",
            format!("device-{id}").len(),
        );
    }
}

/// Verifies explicit orphan consent completes Machine deletion after DPF cleanup fails, preserving
/// a remediation path when retrying the external operation cannot recover the host.
#[crate::sqlx_test]
async fn force_delete_orphan_override_continues_after_dpf_cleanup_failure(pool: sqlx::PgPool) {
    // Inject a persistent DPF deletion failure that only explicit orphan consent may bypass.
    let mut mock = MockDpfOperations::new();
    mock.expect_force_delete_host().times(1).returning(|_, _| {
        Err(carbide_dpf::DpfError::InvalidState(
            "injected persistent cleanup failure".to_string(),
        ))
    });
    let env = dpf_force_delete_test_env(pool, mock).await;

    // Provision a DPF-ingested host so force-delete reaches the injected external cleanup failure.
    let managed_host = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        create_managed_host_with_dpf(&env),
    )
    .await
    .expect("timed out during initial provisioning");

    // The override acknowledges the failed DPF removal and completes Core cleanup in one request.
    let response = env
        .api
        .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
            allow_delete_with_orphaned_dpf_crds: true,
            ..force_delete_request(&managed_host.id)
        }))
        .await
        .expect("orphan consent must bypass the DPF cleanup failure")
        .into_inner();
    assert!(response.all_done);
    for machine_id in [managed_host.id.into(), managed_host.dpu_ids[0].into()] {
        validate_machine_deletion(&env, &machine_id, None).await;
    }
}

/// `delete_interfaces` keeps each deleted interface's boot pair alive in
/// `retained_boot_interfaces`: the vendor-named Redfish interface id is the
/// one piece a re-ingested machine can't always rediscover on its own
/// (after a DPU-to-NIC mode flip the BMC can report the id without its
/// MAC), so the pair is recorded at the only moment it's guaranteed
/// complete -- deletion.
#[crate::sqlx_test]
async fn test_admin_force_delete_retains_boot_interface_ids(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let (host_machine_id, _dpu_machine_id) = create_managed_host(&env).await.into();

    // Record a boot interface id on the host's interface row, as
    // site-explorer would during exploration.
    let mut txn = env.pool.txn_begin().await.unwrap();
    let host_machine = db::machine::find_one(
        txn.as_mut(),
        &host_machine_id,
        MachineSearchConfig::default(),
    )
    .await
    .unwrap()
    .unwrap();
    let boot_mac = host_machine.status.interfaces[0].mac_address;
    db::machine_interface::set_boot_interface_id(boot_mac, "NIC.Slot.5-1", txn.as_mut())
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let response = env
        .api
        .admin_force_delete_machine(tonic::Request::new(AdminForceDeleteMachineRequest {
            host_query: host_machine_id.to_string(),
            delete_interfaces: true,
            delete_bmc_interfaces: false,
            delete_bmc_credentials: false,
            allow_delete_with_orphaned_dpf_crds: false,
            delete_bmc_suppressions: false,
            delete_retained_boot_interfaces: false,
            allow_delete_with_instance_type: false,
            allow_delete_with_instance: false,
            release_preserved_addresses: false,
            wait_for_instance_dpu: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(response.all_done, "host must be deleted");
    assert!(response.host_interfaces_deleted);

    // The interface row is gone...
    assert!(
        db::machine_interface::find_by_mac_address(&env.pool, boot_mac)
            .await
            .unwrap()
            .is_empty()
    );
    // ...and its boot pair survives in retention, ready for the re-ingest.
    assert_eq!(
        db::retained_boot_interface::find_by_mac(&env.pool, boot_mac, None)
            .await
            .unwrap()
            .as_deref(),
        Some("NIC.Slot.5-1"),
    );
}

/// Clearing suppressions and retained boot pairs is opt-in so the default
/// force-delete path still leaves rediscovery suppressions and boot-target
/// memory intact. With both flags set (plus interface deletes), the wipe
/// matches a permanent removal that expects a clean rediscovery.
#[crate::sqlx_test]
async fn test_admin_force_delete_clears_suppressions_and_retained_boot(pool: sqlx::PgPool) {
    use model::bmc_suppression::{
        BmcSuppressionSource, BmcSuppressionSubsystem, NewBmcSuppression,
    };

    let env = create_test_env(pool).await;
    let (host_machine_id, _dpu_machine_id) = create_managed_host(&env).await.into();

    let mut txn = env.pool.txn_begin().await.unwrap();
    let host_machine = db::machine::find_one(
        txn.as_mut(),
        &host_machine_id,
        MachineSearchConfig::default(),
    )
    .await
    .unwrap()
    .unwrap();
    let boot_mac = host_machine.status.interfaces[0].mac_address;
    let bmc_mac = host_machine.status.bmc_info.mac.expect("host has BMC MAC");
    db::machine_interface::set_boot_interface_id(boot_mac, "NIC.Slot.5-1", txn.as_mut())
        .await
        .unwrap();
    db::bmc_suppression::upsert(
        txn.as_mut(),
        &NewBmcSuppression {
            bmc_mac_address: bmc_mac,
            subsystem: BmcSuppressionSubsystem::SiteExplorer,
            source: BmcSuppressionSource::Decommissioning,
            reason: "test".to_string(),
        },
    )
    .await
    .unwrap();
    db::bmc_suppression::upsert(
        txn.as_mut(),
        &NewBmcSuppression {
            bmc_mac_address: bmc_mac,
            subsystem: BmcSuppressionSubsystem::Dhcp,
            source: BmcSuppressionSource::Decommissioning,
            reason: "test".to_string(),
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    let response = env
        .api
        .admin_force_delete_machine(tonic::Request::new(AdminForceDeleteMachineRequest {
            host_query: host_machine_id.to_string(),
            delete_interfaces: true,
            delete_bmc_interfaces: true,
            delete_bmc_credentials: false,
            allow_delete_with_orphaned_dpf_crds: false,
            delete_bmc_suppressions: true,
            delete_retained_boot_interfaces: true,
            allow_delete_with_instance_type: false,
            allow_delete_with_instance: false,
            release_preserved_addresses: false,
            wait_for_instance_dpu: false,
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(response.all_done);
    assert!(response.host_interfaces_deleted);

    assert!(
        !db::bmc_suppression::is_suppressed(
            &env.pool,
            bmc_mac,
            BmcSuppressionSubsystem::SiteExplorer
        )
        .await
        .unwrap()
    );
    assert!(
        !db::bmc_suppression::is_suppressed(&env.pool, bmc_mac, BmcSuppressionSubsystem::Dhcp)
            .await
            .unwrap()
    );
    assert!(
        db::retained_boot_interface::find_by_mac(&env.pool, boot_mac, None)
            .await
            .unwrap()
            .is_none()
    );
}

/// Exercises the listener's real router while retaining fixture visibility in tests.
pub(crate) async fn check_force_delete_admission_timeout(
    pool: sqlx::PgPool,
    router_factory: fn(
        Arc<Api>,
        Option<&Arc<crate::admission::ApiAdmissionControl>>,
    ) -> axum::Router,
) {
    use std::time::Duration;

    use ::rpc::forge::AdminForceDeleteMachineRequest;
    use ::rpc::forge::forge_client::ForgeClient;
    use db::test_support::postgres::wait_for_blocked_query;
    use futures_util::future::maybe_done;
    use model::machine::ManagedHostState;
    use tokio::time::timeout;

    use crate::admission::ApiAdmissionControl;
    use crate::cfg::file::ApiAdmissionControlConfig;

    let env = create_test_env(pool).await;
    for after_commit in [false, true] {
        let host = create_managed_host(&env).await;
        let before = db::machine::find_one(&env.pool, &host.id, Default::default())
            .await
            .unwrap()
            .unwrap();
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(env.pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let api = Arc::new(
            crate::test_support::builder::TestApiBuilder::new(
                limited.clone(),
                env.common_pools.clone(),
                env.api.work_lock_manager_handle.clone(),
            )
            .build(),
        );
        let mut gate = env.pool.begin().await.unwrap();
        let query = if after_commit {
            let statement = format!(
                "CREATE FUNCTION pause_routed_cleanup() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN PERFORM pg_advisory_xact_lock(8909, 3); RETURN OLD; END; $$;
                 CREATE TRIGGER pause_routed_cleanup BEFORE DELETE ON machines
                 FOR EACH ROW WHEN (OLD.id = '{}') EXECUTE FUNCTION pause_routed_cleanup();",
                host.id,
            );
            sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                .execute(&env.pool)
                .await
                .unwrap();
            sqlx::query("SELECT pg_advisory_xact_lock(8909, 3)")
                .execute(gate.as_mut())
                .await
                .unwrap();
            "call cleanup_machine_by_id"
        } else {
            sqlx::query("SELECT id FROM machines WHERE id = $1 FOR NO KEY UPDATE")
                .bind(host.dpu_ids[0])
                .execute(gate.as_mut())
                .await
                .unwrap();
            "SELECT id FROM machines WHERE id = $1 FOR UPDATE"
        };
        let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await
            .unwrap();
        let meter = carbide_utils::test_support::test_meter::TestMeter::default();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let mut tasks = tokio::task::JoinSet::new();
        let control = ApiAdmissionControl::from_config(
            &ApiAdmissionControlConfig {
                max_execution_time: Duration::from_secs(30),
                ..Default::default()
            },
            &meter.meter(),
            carbide_instrument::Instrumentation::new(meter.meter()),
            shutdown.clone(),
            &mut tasks,
        )
        .unwrap()
        .unwrap();
        let router = router_factory(api, Some(&control)).layer(crate::api::grpc_receipt_layer());
        let mut client = ForgeClient::new(router);
        let mut request = tonic::Request::new(AdminForceDeleteMachineRequest {
            host_query: host.id.to_string(),
            ..Default::default()
        });
        request.set_timeout(Duration::from_secs(300));
        let (error, blocked_pid) = {
            let call = maybe_done(client.admin_force_delete_machine(request));
            tokio::pin!(call);
            let mut reader = db::db_read::PgPoolReader::from(env.pool.clone());
            let blocked_pid = tokio::select! {
                _ = &mut call => panic!("force deletion completed before the database gate"),
                waited = timeout(Duration::from_secs(15), wait_for_blocked_query(&mut reader, gate_pid, query)) => waited.expect("expected database gate"),
            };
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(31)).await;
            tokio::time::resume();
            timeout(Duration::from_secs(15), &mut call).await.unwrap();
            let error = call.as_mut().take_output().unwrap().unwrap_err();
            (error, blocked_pid)
        };
        assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
        assert!(!error.metadata().contains_key("nico-error-code"));
        let saved = db::machine::find_one(&env.pool, &host.id, Default::default())
            .await
            .unwrap()
            .unwrap();
        if after_commit {
            assert_eq!(saved.state.value, ManagedHostState::ForceDeletion);
            assert_eq!(
                saved.state.version.version_nr(),
                before.state.version.version_nr() + 1
            );
        } else {
            assert_eq!(saved.state.value, before.state.value);
            assert_eq!(saved.state.version, before.state.version);
            assert_eq!(limited.size(), 0);
            let healthy: i32 = timeout(
                Duration::from_secs(15),
                sqlx::query_scalar("SELECT 1").fetch_one(&limited),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(healthy, 1);
        }
        gate.rollback().await.unwrap();
        if after_commit {
            timeout(Duration::from_secs(15), async {
                loop {
                    let settled: bool = sqlx::query_scalar(
                        "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND xact_start IS NOT NULL)",
                    )
                    .bind(blocked_pid)
                    .fetch_one(&env.pool)
                    .await
                    .unwrap();
                    if settled { break; }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("cancelled cleanup transaction must settle");
            let retained = db::machine::find_one(&env.pool, &host.id, Default::default())
                .await
                .unwrap()
                .expect("cancelled cleanup must retain the committed preparation");
            assert_eq!(retained.state.value, saved.state.value);
            assert_eq!(retained.state.version, saved.state.version);
            let completed = timeout(
                Duration::from_secs(15),
                client.admin_force_delete_machine(Request::new(force_delete_request(&host.id))),
            )
            .await
            .unwrap()
            .unwrap()
            .into_inner();
            assert!(completed.all_done);
            for id in [MachineId::from(host.id), host.dpu_ids[0].into()] {
                assert!(
                    db::machine::find_one(&env.pool, &id, Default::default())
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        }
        shutdown.cancel();
        tasks.shutdown().await;
        limited.close().await;
    }
}

mod machine_preparation {
    use std::time::{Duration, SystemTime};

    use carbide_uuid::machine::{DpuMachineId, HostMachineId, MachineInterfaceId};
    use carbide_uuid::network::NetworkSegmentId;
    use futures_util::future::maybe_done;
    use mac_address::MacAddress;
    use tokio::time::timeout;

    use super::*;
    use crate::tests::common::api_fixtures::TestManagedHost;
    use crate::tests::common::api_fixtures::instance::single_interface_network_config;
    use crate::tests::common::rpc_builder::InstanceConfigExt;

    const COMPLETION: Duration = Duration::from_secs(15);
    const STRONG_WAIT: &str = "SELECT id FROM machines WHERE id = $1 FOR UPDATE";
    const NONKEY_WAIT: &str = "SELECT id FROM machines WHERE id = $1 FOR NO KEY UPDATE";
    const INTERFACE_WAIT: &str = "SELECT id FROM machine_interfaces WHERE id = $1 FOR UPDATE";

    pub(super) use crate::tests::common::postgres::pending_at;

    pub(super) async fn histories(pool: &sqlx::PgPool, ids: &[MachineId]) -> serde_json::Value {
        let mut read = pool.begin().await.unwrap();
        let history = db::state_history::find_by_object_ids(
            read.as_mut(),
            db::state_history::StateHistoryTableId::Machine,
            ids,
        )
        .await
        .unwrap();
        read.rollback().await.unwrap();
        serde_json::to_value(history).unwrap()
    }

    async fn owned_interface_addresses(
        pool: &sqlx::PgPool,
        ids: &[MachineId],
    ) -> Vec<serde_json::Value> {
        sqlx::query_scalar(
            "SELECT to_jsonb(a) FROM machine_interface_addresses a
             JOIN machine_interfaces i ON i.id = a.interface_id
             WHERE i.machine_id = ANY($1) ORDER BY a.address",
        )
        .bind(ids)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn assert_released(
        pool: &sqlx::PgPool,
        row_ids: &[MachineId],
        history_ids: &[MachineId],
        interface_ids: &[MachineInterfaceId],
    ) {
        let mut probe = pool.begin().await.unwrap();
        assert!(sqlx::query_scalar::<_, bool>(
            "SELECT pg_try_advisory_xact_lock(hashtextextended('tenant_prefix_overlap:checks', 0))",
        )
        .fetch_one(probe.as_mut())
        .await
        .unwrap());
        for id in row_ids {
            assert!(
                db::machine::try_lock_by_id_for_no_key_update(probe.as_mut(), id)
                    .await
                    .unwrap(),
                "Machine lock retained for {id}"
            );
        }
        for id in history_ids {
            assert!(
                db::machine::try_lock_machine_state_history(probe.as_mut(), id)
                    .await
                    .unwrap(),
                "history lock retained for {id}"
            );
        }
        for id in interface_ids {
            assert_eq!(
                sqlx::query_scalar::<_, MachineInterfaceId>(
                    "SELECT id FROM machine_interfaces WHERE id = $1 FOR UPDATE SKIP LOCKED",
                )
                .bind(id)
                .fetch_optional(probe.as_mut())
                .await
                .unwrap(),
                Some(*id)
            );
        }
        probe.rollback().await.unwrap();
    }

    async fn assigned(env: &TestEnv, segment: NetworkSegmentId) -> (TestManagedHost, InstanceId) {
        let host = create_managed_host(env).await;
        let instance = host
            .instance_builer(env)
            .single_interface_network_config(segment)
            .build()
            .await
            .id;
        for dpu in &host.dpu_ids {
            network_configured_with_health(env, dpu, None).await;
        }
        (host, instance)
    }

    async fn gate_write(
        pool: &sqlx::PgPool,
        id: MachineId,
        columns: &str,
    ) -> (sqlx::PgTransaction<'static>, i32) {
        // The column list is test-owned; only a typed Machine ID enters the DDL.
        let statement = format!(
            "CREATE FUNCTION pause_machine_preparation() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_advisory_xact_lock(8909, 1); RETURN NEW; END; $$;
             CREATE TRIGGER pause_machine_preparation BEFORE UPDATE OF {columns} ON machines
             FOR EACH ROW WHEN (OLD.id = '{id}') EXECUTE FUNCTION pause_machine_preparation();",
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .execute(pool)
            .await
            .unwrap();
        let mut gate = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(8909, 1)")
            .execute(gate.as_mut())
            .await
            .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await
            .unwrap();
        (gate, pid)
    }

    async fn remove_gate(pool: &sqlx::PgPool) {
        sqlx::raw_sql(
            "DROP TRIGGER pause_machine_preparation ON machines;
                       DROP FUNCTION pause_machine_preparation();",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    /// Missing type consent must not wait on a retained Instance or the queried DPU.
    #[crate::sqlx_test]
    async fn force_delete_denies_type_consent_before_dependency_waits(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let (host_segment, service_segment) = env.create_vpc_and_dual_tenant_segment().await;
        let (host, instance_id) = assigned(&env, host_segment).await;
        seed_service_vpc_endpoint(&env, instance_id, host.dpu_ids[0], service_segment).await;
        let type_id = get_instance_type_fixture_id(&env)
            .await
            .parse::<carbide_uuid::instance_type::InstanceTypeId>()
            .unwrap();
        let mut setup = env.pool.begin().await.unwrap();
        let before = host.snapshot(setup.as_mut()).await;
        assert_eq!(
            db::machine::associate_machines_with_instance_type(
                setup.as_mut(),
                &type_id,
                &[(host.id.as_host_machine_id(), &before.host_snapshot.version)],
            )
            .await
            .unwrap(),
            vec![MachineId::from(host.id)]
        );
        setup.commit().await.unwrap();
        let ids = [MachineId::from(host.id), host.dpu_ids[0].into()];
        let history_before = histories(&env.pool, &ids).await;
        for (query, lock_query, locked_id) in [
            (
                host.dpu_ids[0].to_string(),
                "SELECT id FROM machine_interfaces WHERE id::text = $1 FOR UPDATE",
                before.host_snapshot.status.interfaces[0].id.to_string(),
            ),
            (
                host.id.to_string(),
                "SELECT id FROM instances WHERE id::text = $1 FOR UPDATE",
                instance_id.to_string(),
            ),
            (
                host.dpu_ids[0].to_string(),
                "SELECT id FROM machines WHERE id::text = $1 FOR NO KEY UPDATE",
                host.dpu_ids[0].to_string(),
            ),
        ] {
            let mut blocker = env.pool.begin().await.unwrap();
            sqlx::query(lock_query)
                .bind(locked_id)
                .execute(blocker.as_mut())
                .await
                .unwrap();
            let result = timeout(
                COMPLETION,
                env.api
                    .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
                        host_query: query,
                        ..force_delete_request(&host.id)
                    })),
            )
            .await;
            blocker.rollback().await.unwrap();
            let error = result
                .expect("type-consent refusal must not wait for the dependency")
                .unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert_eq!(
                error.message(),
                format!(
                    "association with instance type must be removed before deleting machine {}",
                    host.id
                )
            );
            let saved = db::machine::find_one(&env.pool, &host.id, Default::default())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(saved.config.instance_type_id.as_ref(), Some(&type_id));
            assert_eq!(saved.state.value, before.managed_state);
            assert_eq!(saved.state.version, before.host_snapshot.state.version);
            assert_eq!(histories(&env.pool, &ids).await, history_before);
        }
    }

    #[crate::sqlx_test]
    async fn force_delete_does_not_wait_on_interfaces_to_refuse_an_instance(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let segment = env.create_vpc_and_tenant_segment().await;
        let (host, instance_id) = assigned(&env, segment).await;
        let before = host.snapshot(&mut env.db_reader()).await;
        assert!(before.host_snapshot.config.instance_type_id.is_none());
        assert!(
            db::instance::find_service_vpc_memberships(&env.pool, instance_id)
                .await
                .unwrap()
                .is_empty()
        );
        let interface_id = before.host_snapshot.status.interfaces[0].id;
        let ids = [MachineId::from(host.id), host.dpu_ids[0].into()];
        let history_before = histories(&env.pool, &ids).await;
        let mut blocker = env.pool.begin().await.unwrap();
        sqlx::query(INTERFACE_WAIT)
            .bind(interface_id)
            .execute(blocker.as_mut())
            .await
            .unwrap();

        let mut results = Vec::new();
        for query in [
            host.id.to_string(),
            host.dpu_ids[0].to_string(),
            before.host_snapshot.status.interfaces[0]
                .mac_address
                .to_string(),
        ] {
            let mut request = Request::new(AdminForceDeleteMachineRequest {
                host_query: query.clone(),
                ..Default::default()
            });
            request.set_timeout(Duration::from_secs(5));
            results.push((
                query,
                timeout(COMPLETION, env.api.admin_force_delete_machine(request)).await,
            ));
        }
        blocker.rollback().await.unwrap();
        for (query, result) in results {
            let error = result
                .expect("instance refusal must finish with the interface locked")
                .unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition, "{query}");
            assert_eq!(
                error.message(),
                format!(
                    "attached instance must be removed before deleting machine {}",
                    host.id
                )
            );
        }
        let after = host.snapshot(&mut env.db_reader()).await;
        assert_eq!(
            after.host_snapshot.state.value,
            before.host_snapshot.state.value
        );
        assert_eq!(
            after.host_snapshot.state.version,
            before.host_snapshot.state.version
        );
        assert_eq!(
            after.host_snapshot.network_config.version,
            before.host_snapshot.network_config.version
        );
        assert_eq!(after.instance.unwrap().id, instance_id);
        assert_eq!(histories(&env.pool, &ids).await, history_before);
    }

    #[crate::sqlx_test]
    async fn force_delete_does_not_wait_on_dpus_when_service_removal_is_pending(
        pool: sqlx::PgPool,
    ) {
        let env = create_test_env(pool).await;
        let [segment, service_segment] = env
            .create_vpc_and_tenant_segments(2)
            .await
            .try_into()
            .unwrap();
        let (host, instance_id) = assigned(&env, segment).await;
        let endpoint =
            seed_service_vpc_endpoint(&env, instance_id, host.dpu_ids[0], service_segment).await;
        let response = env
            .api
            .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
                wait_for_instance_dpu: true,
                ..force_delete_request(&host.id)
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!response.all_done);
        let before = host.snapshot(&mut env.db_reader()).await;
        assert!(before.use_admin_network());
        let instance_before = before.instance.as_ref().unwrap();
        assert!(instance_before.deleted.is_some());
        let attachment = instance_before
            .config
            .extension_services
            .service_configs
            .iter()
            .find(|attachment| attachment.id == Some(endpoint.attachment_id))
            .unwrap();
        assert!(attachment.removed.is_some());
        let ids = [MachineId::from(host.id), host.dpu_ids[0].into()];
        let history_before = histories(&env.pool, &ids).await;
        let mut blocker = env.pool.begin().await.unwrap();
        sqlx::query(NONKEY_WAIT)
            .bind(host.dpu_ids[0])
            .execute(blocker.as_mut())
            .await
            .unwrap();

        let mut request = Request::new(force_delete_request(&host.id));
        request.set_timeout(Duration::from_secs(5));
        let result = timeout(COMPLETION, env.api.admin_force_delete_machine(request)).await;
        blocker.rollback().await.unwrap();
        let response = result
            .expect("pending service removal must finish with the DPU locked")
            .unwrap()
            .into_inner();
        assert!(!response.all_done);
        assert_eq!(response.instance_id, instance_id.to_string());
        let after = host.snapshot(&mut env.db_reader()).await;
        assert_eq!(
            after.host_snapshot.state.value,
            before.host_snapshot.state.value
        );
        assert_eq!(
            after.host_snapshot.state.version,
            before.host_snapshot.state.version
        );
        assert_eq!(
            after.host_snapshot.network_config.version,
            before.host_snapshot.network_config.version
        );
        assert_eq!(
            after.host_snapshot.force_delete_requires_admin_ack,
            Some(true)
        );
        let instance_after = after.instance.unwrap();
        assert_eq!(instance_after.id, instance_id);
        assert_eq!(
            instance_after.network_config_version,
            instance_before.network_config_version
        );
        assert_eq!(
            instance_after.extension_services_config_version,
            instance_before.extension_services_config_version
        );
        assert_eq!(
            serde_json::to_value(&instance_after.config.extension_services).unwrap(),
            serde_json::to_value(&instance_before.config.extension_services).unwrap(),
        );
        assert_eq!(
            instance_after.config.network.service_interfaces,
            vec![endpoint]
        );
        assert_eq!(histories(&env.pool, &ids).await, history_before);
    }

    /// Host refusals precede DPU admission for both direct and attached-DPU queries.
    #[crate::sqlx_test]
    async fn force_delete_denies_host_consent_while_an_attached_dpu_is_busy(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let segment = env.create_vpc_and_tenant_segment().await;
        let (host, instance_id) = assigned(&env, segment).await;
        assert!(
            db::instance::find_service_vpc_memberships(&env.pool, instance_id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(env.api.dpf_sdk.is_none());
        let mut setup = env.pool.begin().await.unwrap();
        db::machine::mark_machine_ingestion_done_with_dpf(setup.as_mut(), &host.id.into())
            .await
            .unwrap();
        setup.commit().await.unwrap();
        let ids = [MachineId::from(host.id), host.dpu_ids[0].into()];
        let before = histories(&env.pool, &ids).await;
        let mut read = env.pool.begin().await.unwrap();
        let snapshot = host.snapshot(read.as_mut()).await;
        read.rollback().await.unwrap();
        let mut blocker = env.pool.begin().await.unwrap();
        sqlx::query(NONKEY_WAIT)
            .bind(host.dpu_ids[0])
            .execute(blocker.as_mut())
            .await
            .unwrap();
        for (query, allow_delete_with_instance, expected) in [
            (
                host.id.to_string(),
                false,
                format!(
                    "attached instance must be removed before deleting machine {}",
                    host.id
                ),
            ),
            (
                host.id.to_string(),
                true,
                format!(
                    "failed force-delete host {}: DPF was used for ingestion but DPF is not configured. use --allow-delete-with-orphaned-dpf-crds to proceed, though this will require manual cleanup of DPF CRDs",
                    host.id
                ),
            ),
            (
                host.dpu_ids[0].to_string(),
                false,
                format!(
                    "attached instance must be removed before deleting machine {}",
                    host.id
                ),
            ),
            (
                host.dpu_ids[0].to_string(),
                true,
                format!(
                    "failed force-delete host {}: DPF was used for ingestion but DPF is not configured. use --allow-delete-with-orphaned-dpf-crds to proceed, though this will require manual cleanup of DPF CRDs",
                    host.id
                ),
            ),
        ] {
            if query == host.dpu_ids[0].to_string() && allow_delete_with_instance {
                // The DPF refusal must also precede a busy host interface.
                sqlx::query(INTERFACE_WAIT)
                    .bind(snapshot.host_snapshot.status.interfaces[0].id)
                    .execute(blocker.as_mut())
                    .await
                    .unwrap();
            }
            let error = timeout(
                COMPLETION,
                env.api
                    .admin_force_delete_machine(Request::new(AdminForceDeleteMachineRequest {
                        host_query: query,
                        allow_delete_with_instance,
                        ..force_delete_request(&host.id)
                    })),
            )
            .await
            .expect("consent denial must not wait for the DPU")
            .unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert_eq!(error.message(), expected);
            assert_eq!(histories(&env.pool, &ids).await, before);
            let mut read = env.pool.begin().await.unwrap();
            let saved = host.snapshot(read.as_mut()).await;
            assert_eq!(
                saved.host_snapshot.state.value,
                snapshot.host_snapshot.state.value
            );
            assert_eq!(
                saved.host_snapshot.state.version,
                snapshot.host_snapshot.state.version
            );
            assert_eq!(
                saved.dpu_snapshots[0].state.value,
                snapshot.dpu_snapshots[0].state.value
            );
            assert_eq!(
                saved.dpu_snapshots[0].state.version,
                snapshot.dpu_snapshots[0].state.version
            );
            assert_eq!(saved.instance.as_ref().unwrap().id, instance_id);
            read.rollback().await.unwrap();
        }
        blocker.rollback().await.unwrap();
    }

    #[crate::sqlx_test]
    async fn force_delete_and_controller_state_persistence_preserve_history_order(
        pool: sqlx::PgPool,
    ) {
        let env = create_test_env(pool).await;
        let segment = env.create_vpc_and_tenant_segment().await;
        for controller_first in [true, false] {
            let (host, instance) = assigned(&env, segment).await;
            let mut writer = env.pool.begin().await.unwrap();
            let before = host.snapshot(writer.as_mut()).await;
            let writer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(writer.as_mut())
                .await
                .unwrap();
            let gate = if controller_first {
                assert!(
                    db::machine::try_lock_machine_state_history(writer.as_mut(), &host.id.into())
                        .await
                        .unwrap()
                );
                None
            } else {
                Some(gate_write(&env.pool, host.dpu_ids[0].into(), "network_config_version").await)
            };
            let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
                AdminForceDeleteMachineRequest {
                    wait_for_instance_dpu: true,
                    ..force_delete_request(&host.id)
                },
            )));
            tokio::pin!(delete);
            let delete_pid = if let Some((_, gate_pid)) = &gate {
                pending_at(delete.as_mut(), &env.pool, *gate_pid, "WITH locked_group").await
            } else {
                let pid = pending_at(
                    delete.as_mut(),
                    &env.pool,
                    writer_pid,
                    "SELECT pg_advisory_xact_lock",
                )
                .await;
                assert_released(&env.pool, &[host.id.into()], &[], &[]).await;
                pid
            };
            let expected = before.host_snapshot.state.version;
            let next = expected.increment();
            let failed = ManagedHostState::Assigned {
                instance_state: InstanceState::Failed {
                    details: model::machine::FailureDetails {
                        cause: model::machine::FailureCause::NVMECleanFailed {
                            err: "force-delete history competitor".into(),
                        },
                        source: model::machine::FailureSource::Scout,
                        failed_at: chrono::Utc::now(),
                    },
                    machine_id: host.id.into(),
                },
            };
            let state = failed.clone();
            let host_id: HostMachineId = host.id.into();
            let controller = maybe_done(async move {
                let applied = db::machine::try_update_controller_state(
                    writer.as_mut(),
                    &host_id,
                    expected,
                    next,
                    &state,
                )
                .await
                .unwrap();
                writer.commit().await.unwrap();
                applied
            });
            tokio::pin!(controller);
            if !controller_first {
                pending_at(
                    controller.as_mut(),
                    &env.pool,
                    delete_pid,
                    "machine_state_history",
                )
                .await;
            }
            if let Some((gate, _)) = gate {
                gate.rollback().await.unwrap();
            }
            timeout(COMPLETION, async {
                tokio::join!(&mut delete, &mut controller);
            })
            .await
            .expect("both real writers complete without cancellation");
            let applied = controller.as_mut().take_output().unwrap();
            assert_eq!(
                applied,
                if controller_first {
                    db::ConditionalWrite::Applied(())
                } else {
                    db::ConditionalWrite::NotApplied(db::ControllerStateNotCurrent)
                }
            );
            let response = delete.as_mut().take_output().unwrap().unwrap().into_inner();
            assert!(!response.all_done);
            assert_eq!(response.instance_id, instance.to_string());
            let mut read = env.pool.begin().await.unwrap();
            let after = host.snapshot(read.as_mut()).await;
            assert_eq!(after.managed_state, ManagedHostState::ForceDeletion);
            assert!(after.use_admin_network());
            assert_eq!(
                after.host_snapshot.state.version.version_nr(),
                expected.version_nr() + 1 + u64::from(controller_first)
            );
            for id in host
                .dpu_ids
                .iter()
                .copied()
                .map(MachineId::from)
                .chain([host.id.into()])
            {
                let history = db::state_history::for_object(
                    read.as_mut(),
                    db::state_history::StateHistoryTableId::Machine,
                    &id,
                )
                .await
                .unwrap();
                assert_eq!(
                    history
                        .iter()
                        .filter(
                            |entry| serde_json::from_str::<ManagedHostState>(&entry.state).unwrap()
                                == ManagedHostState::ForceDeletion
                        )
                        .count(),
                    1
                );
                assert_eq!(
                    history
                        .iter()
                        .filter(
                            |entry| serde_json::from_str::<ManagedHostState>(&entry.state).unwrap()
                                == failed
                        )
                        .count(),
                    usize::from(controller_first)
                );
            }
            assert_eq!(after.instance.unwrap().id, instance);
            assert!(
                after
                    .dpu_snapshots
                    .iter()
                    .all(|dpu| dpu.state.value == ManagedHostState::ForceDeletion)
            );
            read.rollback().await.unwrap();
            if !controller_first {
                remove_gate(&env.pool).await;
            }
        }
    }

    #[crate::sqlx_test]
    async fn force_delete_and_dpu_network_status_release_opposing_prefixes(pool: sqlx::PgPool) {
        #[derive(Clone, Copy, Debug)]
        enum First {
            Report,
            Delete,
            BmcPeerReport,
        }
        let env = create_test_env(pool).await;
        crate::db_init::store_initial_dpu_agent_upgrade_policy(&env.pool, None)
            .await
            .unwrap();
        let segment = env.create_vpc_and_tenant_segment().await;
        for first in [First::Report, First::Delete, First::BmcPeerReport] {
            let (host, instance) = assigned(&env, segment).await;
            let mut setup = env.pool.begin().await.unwrap();
            let before = host.snapshot(setup.as_mut()).await;
            let state_dpu = host.dpu_ids[0];
            let link = before
                .host_snapshot
                .status
                .interfaces
                .iter()
                .find(|interface| interface.attached_dpu_machine_id == Some(state_dpu))
                .unwrap();
            let reporter = if matches!(first, First::BmcPeerReport) {
                let id = DpuMachineId::try_from(MachineId::new(
                    carbide_uuid::machine::MachineIdSource::ProductBoardChassisSerial,
                    [0xbb; 32],
                    MachineType::Dpu,
                ))
                .unwrap();
                db::machine::create(
                    setup.as_mut(),
                    None,
                    &id.into(),
                    ManagedHostState::Ready,
                    None,
                    model::machine::CURRENT_STATE_MODEL_VERSION,
                )
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO machine_interfaces
                    (machine_id, attached_dpu_machine_id, association_type, interface_type,
                     segment_id, mac_address, primary_interface, hostname)
                    VALUES ($1, $2, 'Machine', 'Bmc', $3, '02:89:09:00:00:bb', false, 'peer')",
                )
                .bind(host.id)
                .bind(id)
                .bind(link.segment_id)
                .execute(setup.as_mut())
                .await
                .unwrap();
                id
            } else {
                state_dpu
            };
            let report_version = db::machine::get_network_config(setup.as_mut(), &reporter.into())
                .await
                .unwrap()
                .version;
            let interfaces: Vec<MachineInterfaceId> = sqlx::query_scalar(
                "SELECT id FROM machine_interfaces WHERE machine_id = $1 ORDER BY id",
            )
            .bind(host.id)
            .fetch_all(setup.as_mut())
            .await
            .unwrap();
            setup.commit().await.unwrap();
            let ids = [MachineId::from(host.id), state_dpu.into()];
            let history_before = histories(&env.pool, &ids).await;
            let (gate, gate_pid) = gate_write(
                &env.pool,
                reporter.into(),
                "network_status_observation, controller_state",
            )
            .await;
            let sent = SystemTime::now() + Duration::from_secs(60);
            let observed: chrono::DateTime<chrono::Utc> = sent.into();
            let dhcp_at = chrono::DateTime::from_timestamp(observed.timestamp() + 1, 0).unwrap();
            let report = maybe_done(env.api.record_dpu_network_status(Request::new(
                rpc::forge::DpuNetworkStatus {
                    dpu_machine_id: Some(reporter),
                    dpu_agent_version: Some(
                        common::api_fixtures::dpu::TEST_DPU_AGENT_VERSION.into(),
                    ),
                    observed_at: Some(sent.into()),
                    network_config_version: Some(report_version.to_string()),
                    dpu_health: Some(rpc::health::HealthReport {
                        source: "forge-dpu-agent".into(),
                        ..Default::default()
                    }),
                    last_dhcp_requests: vec![rpc::forge::LastDhcpRequest {
                        host_interface_id: Some(link.id),
                        timestamp: dhcp_at.to_rfc3339(),
                    }],
                    ..Default::default()
                },
            )));
            let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
                AdminForceDeleteMachineRequest {
                    wait_for_instance_dpu: true,
                    ..force_delete_request(&host.id)
                },
            )));
            tokio::pin!(report, delete);
            if matches!(first, First::Delete) {
                let pid = pending_at(
                    delete.as_mut(),
                    &env.pool,
                    gate_pid,
                    "UPDATE machines SET controller_state_version",
                )
                .await;
                pending_at(
                    report.as_mut(),
                    &env.pool,
                    pid,
                    "UPDATE machines SET network_status_observation",
                )
                .await;
            } else {
                let pid = pending_at(
                    report.as_mut(),
                    &env.pool,
                    gate_pid,
                    "UPDATE machines SET network_status_observation",
                )
                .await;
                pending_at(
                    delete.as_mut(),
                    &env.pool,
                    pid,
                    if matches!(first, First::BmcPeerReport) {
                        NONKEY_WAIT
                    } else {
                        STRONG_WAIT
                    },
                )
                .await;
                let released_rows = if matches!(first, First::BmcPeerReport) {
                    vec![host.id.into(), state_dpu.into()]
                } else {
                    vec![host.id.into()]
                };
                assert_released(&env.pool, &released_rows, &ids, &interfaces).await;
                assert_eq!(histories(&env.pool, &ids).await, history_before);
                let mut read = env.pool.begin().await.unwrap();
                let saved = host.snapshot(read.as_mut()).await;
                assert_eq!(saved.managed_state, before.managed_state);
                assert_eq!(
                    saved.host_snapshot.state.version,
                    before.host_snapshot.state.version
                );
                assert_eq!(
                    saved.host_snapshot.network_config.version,
                    before.host_snapshot.network_config.version
                );
                read.rollback().await.unwrap();
            }
            gate.rollback().await.unwrap();
            timeout(COMPLETION, async {
                tokio::join!(&mut report, &mut delete);
            })
            .await
            .expect("report and deletion complete without backend cancellation");
            let result = report.as_mut().take_output().unwrap();
            if matches!(first, First::BmcPeerReport) {
                assert_eq!(result.unwrap_err().code(), tonic::Code::NotFound);
            } else {
                result.unwrap();
            }
            assert!(
                !delete
                    .as_mut()
                    .take_output()
                    .unwrap()
                    .unwrap()
                    .get_ref()
                    .all_done
            );
            remove_gate(&env.pool).await;
            let mut read = env.pool.begin().await.unwrap();
            let saved = host.snapshot(read.as_mut()).await;
            assert_eq!(saved.managed_state, ManagedHostState::ForceDeletion);
            assert_eq!(saved.instance.unwrap().id, instance);
            let reporter = db::machine::find_one(read.as_mut(), &reporter, Default::default())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                reporter.network_status_observation.unwrap().observed_at,
                observed
            );
            assert_eq!(
                db::machine_interface::find_one(read.as_mut(), link.id)
                    .await
                    .unwrap()
                    .last_dhcp,
                Some(dhcp_at)
            );
            if matches!(first, First::BmcPeerReport) {
                assert_eq!(reporter.state.value, ManagedHostState::Ready);
                assert_eq!(
                    reporter.network_config.version,
                    saved.host_snapshot.network_config.version
                );
            }
            read.rollback().await.unwrap();
        }
    }

    #[crate::sqlx_test]
    async fn force_delete_rechecks_type_after_releasing_the_host_wait(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let host = create_managed_host(&env).await;
        let type_id = get_instance_type_fixture_id(&env)
            .await
            .parse::<carbide_uuid::instance_type::InstanceTypeId>()
            .unwrap();
        let ids = host
            .dpu_ids
            .iter()
            .copied()
            .map(MachineId::from)
            .chain([host.id.into()])
            .collect::<Vec<_>>();
        let history_before = histories(&env.pool, &ids).await;
        let mut writer = env.pool.begin().await.unwrap();
        let before = host.snapshot(writer.as_mut()).await;
        sqlx::query("SELECT id FROM machines WHERE id = $1 FOR NO KEY UPDATE")
            .bind(host.id)
            .execute(writer.as_mut())
            .await
            .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(writer.as_mut())
            .await
            .unwrap();
        let delete = maybe_done(
            env.api
                .admin_force_delete_machine(Request::new(force_delete_request(&host.id))),
        );
        tokio::pin!(delete);
        pending_at(delete.as_mut(), &env.pool, pid, STRONG_WAIT).await;
        assert_released(&env.pool, &[], &ids, &[]).await;
        assert_eq!(
            db::machine::associate_machines_with_instance_type(
                writer.as_mut(),
                &type_id,
                &[(host.id.as_host_machine_id(), &before.host_snapshot.version)]
            )
            .await
            .unwrap(),
            vec![MachineId::from(host.id)]
        );
        writer.commit().await.unwrap();
        timeout(COMPLETION, &mut delete).await.unwrap();
        let error = delete.as_mut().take_output().unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(error.message().contains("association with instance type"));
        let saved = db::machine::find_one(&env.pool, &host.id, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.config.instance_type_id, Some(type_id));
        assert_eq!(saved.state.value, before.managed_state);
        assert_eq!(histories(&env.pool, &ids).await, history_before);
    }

    /// Interface classification must remain stable through preparation. If a
    /// BMC reference becomes a host attachment afterward, final cleanup refuses
    /// that new owner and remains retryable after its association is repaired.
    #[crate::sqlx_test]
    async fn force_delete_fences_orphan_interface_classification_through_cleanup(
        pool: sqlx::PgPool,
    ) {
        let env = create_test_env(pool).await;
        let segment = env.create_vpc_and_tenant_segment().await;
        for producer_first in [true, false] {
            let (host, instance) = assigned(&env, segment).await;
            let dpu = host.dpu_ids[0];
            let mut setup = env.pool.begin().await.unwrap();
            let before = host.snapshot(setup.as_mut()).await;
            let link = before
                .host_snapshot
                .status
                .interfaces
                .iter()
                .find(|interface| interface.attached_dpu_machine_id == Some(dpu))
                .unwrap();
            let address = *link.addresses.iter().find(|ip| ip.is_ipv4()).unwrap();
            db::machine_interface::preallocate_bmc_machine_interface(
                setup.as_mut(),
                link.mac_address,
                address,
                None,
            )
            .await
            .unwrap();
            setup.commit().await.unwrap();
            assert!(
                db::machine::find_host_by_dpu_machine_id(
                    &mut *env.pool.acquire().await.unwrap(),
                    &dpu
                )
                .await
                .unwrap()
                .is_none()
            );
            let ids = [MachineId::from(host.id), dpu.into()];
            let history_before = histories(&env.pool, &ids).await;
            let host_addresses = owned_interface_addresses(&env.pool, &[host.id.into()]).await;
            assert!(
                !host_addresses.is_empty(),
                "host address preservation has a positive baseline"
            );
            let all_addresses = owned_interface_addresses(&env.pool, &ids).await;
            assert!(
                !all_addresses.is_empty(),
                "fixture owns interface addresses"
            );
            let cleanup_gate = if producer_first {
                None
            } else {
                let mut gate = env.pool.txn_begin().await.unwrap();
                db::machine_interface::lock_all_admin_segments(&mut gate)
                    .await
                    .unwrap();
                Some(gate)
            };
            let mut writer = env.pool.begin().await.unwrap();
            let writer_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(writer.as_mut())
                .await
                .unwrap();
            let gate = if producer_first {
                db::machine_interface::preallocate_machine_interface(
                    writer.as_mut(),
                    link.mac_address,
                    address,
                    None,
                )
                .await
                .unwrap();
                None
            } else {
                Some(gate_write(&env.pool, dpu.into(), "controller_state").await)
            };
            let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
                AdminForceDeleteMachineRequest {
                    allow_delete_with_instance: false,
                    ..force_delete_request(&dpu)
                },
            )));
            tokio::pin!(delete);
            if producer_first {
                pending_at(delete.as_mut(), &env.pool, writer_pid, INTERFACE_WAIT).await;
                assert_released(&env.pool, &[dpu.into()], &[dpu.into()], &[]).await;
                assert_eq!(histories(&env.pool, &ids).await, history_before);
                writer.commit().await.unwrap();
                timeout(COMPLETION, &mut delete).await.unwrap();
                let error = delete.as_mut().take_output().unwrap().unwrap_err();
                assert_eq!(error.code(), tonic::Code::FailedPrecondition);
                assert!(
                    error
                        .message()
                        .contains("attached instance must be removed")
                );
                assert_eq!(histories(&env.pool, &ids).await, history_before);
                assert_eq!(
                    owned_interface_addresses(&env.pool, &ids).await,
                    all_addresses
                );
            } else {
                let (gate, gate_pid) = gate.unwrap();
                let delete_pid = pending_at(
                    delete.as_mut(),
                    &env.pool,
                    gate_pid,
                    "UPDATE machines SET controller_state_version",
                )
                .await;
                let producer = maybe_done(async move {
                    db::machine_interface::preallocate_machine_interface(
                        writer.as_mut(),
                        link.mac_address,
                        address,
                        None,
                    )
                    .await
                    .unwrap();
                    writer.commit().await.unwrap();
                });
                tokio::pin!(producer);
                pending_at(
                    producer.as_mut(),
                    &env.pool,
                    delete_pid,
                    "SELECT segment_id FROM machine_interfaces WHERE id = $1 FOR UPDATE",
                )
                .await;
                assert_eq!(histories(&env.pool, &ids).await, history_before);
                gate.rollback().await.unwrap();
                tokio::select! {
                    _ = &mut delete => panic!("deletion passed the cleanup gate"),
                    result = timeout(COMPLETION, &mut producer) => result.unwrap(),
                }
                cleanup_gate.unwrap().rollback().await.unwrap();
                timeout(COMPLETION, &mut delete).await.unwrap();
                let error = delete.as_mut().take_output().unwrap().unwrap_err();
                assert_eq!(error.code(), tonic::Code::FailedPrecondition);
                assert!(
                    error
                        .message()
                        .contains(&format!("belongs to another machine {}", host.id))
                );
                assert_eq!(
                    db::machine::find_one(&env.pool, &dpu, Default::default())
                        .await
                        .unwrap()
                        .unwrap()
                        .state
                        .value,
                    ManagedHostState::ForceDeletion
                );
                let saved_link = db::machine_interface::find_one(&env.pool, link.id)
                    .await
                    .unwrap();
                assert_eq!(saved_link.attached_dpu_machine_id, Some(dpu));
                assert_eq!(saved_link.interface_type, InterfaceType::Data);
                remove_gate(&env.pool).await;
                // Repair the conflicting association, then resume the committed
                // orphan deletion without deleting this host or its Instance.
                sqlx::query(
                    "UPDATE machine_interfaces SET attached_dpu_machine_id = NULL WHERE id = $1",
                )
                .bind(link.id)
                .execute(&env.pool)
                .await
                .unwrap();
                let response = env
                    .api
                    .admin_force_delete_machine(Request::new(force_delete_request(&dpu)))
                    .await
                    .unwrap()
                    .into_inner();
                assert!(response.all_done);
                assert!(response.managed_host_machine_id.is_empty());
                assert!(
                    db::machine::find_one(&env.pool, &dpu, Default::default())
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            let saved = db::machine::find_one(&env.pool, &host.id, Default::default())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(saved.state.value, before.managed_state);
            assert_eq!(saved.state.version, before.host_snapshot.state.version);
            assert_eq!(
                owned_interface_addresses(&env.pool, &[host.id.into()]).await,
                host_addresses
            );
            assert!(
                db::instance::find_by_id(&env.pool, instance)
                    .await
                    .unwrap()
                    .is_some()
            );
            let current_link = db::machine_interface::find_one(&env.pool, link.id)
                .await
                .unwrap();
            assert_eq!(current_link.machine_id, Some(host.id.into()));
            assert_eq!(current_link.interface_type, InterfaceType::Data);
            assert_eq!(
                current_link.attached_dpu_machine_id,
                producer_first.then_some(dpu)
            );
        }
    }

    /// Real Discovery must serialize its same-host rebind with preparation in
    /// either order. If it replaces a queried DPU during the wait, only that old
    /// DPU is deleted; the host, replacement and Instance keep their ownership.
    #[crate::sqlx_test]
    async fn force_delete_admits_the_current_discovery_cohort(pool: sqlx::PgPool) {
        use model::hardware_info::HardwareInfo;
        use model::resource_pool::common::LOOPBACK_IP_V6;
        use model::resource_pool::{ResourcePoolDef, ResourcePoolType};

        use crate::tests::common::api_fixtures::dpu::dpu_discover_dhcp;

        #[derive(Clone, Copy)]
        enum Schedule {
            DeleteFirst,
            DiscoveryFirst,
            QueriedDpuReplaced,
        }
        let env = create_test_env(pool).await;
        let mut setup = env.pool.begin().await.unwrap();
        db::resource_pool::define(
            setup.as_mut(),
            LOOPBACK_IP_V6,
            &ResourcePoolDef {
                pool_type: ResourcePoolType::Ipv6,
                prefix: Some("2001:db8::/124".to_string()),
                ranges: vec![],
                delegate_prefix_len: None,
            },
        )
        .await
        .unwrap();
        setup.commit().await.unwrap();
        let segment = env.create_vpc_and_tenant_segment().await;
        for schedule in [
            Schedule::DeleteFirst,
            Schedule::DiscoveryFirst,
            Schedule::QueriedDpuReplaced,
        ] {
            let (host, instance_id) = assigned(&env, segment).await;
            let original = host.dpu_ids[0];
            let before = host.snapshot(&mut env.db_reader()).await;
            let link = before
                .host_snapshot
                .status
                .interfaces
                .iter()
                .find(|interface| interface.attached_dpu_machine_id == Some(original))
                .unwrap();
            let standalone = env.managed_host_config();
            let replacement = create_dpu_machine(&env, &standalone).await;
            // Site exploration also creates a predicted host. Detach that
            // fixture link so the scheduled Discovery call performs the rebind.
            let detached = sqlx::query(
                "UPDATE machine_interfaces SET attached_dpu_machine_id = NULL
                 WHERE attached_dpu_machine_id = $1 AND machine_id != $1
                   AND interface_type != 'Bmc'",
            )
            .bind(replacement)
            .execute(&env.pool)
            .await
            .unwrap();
            assert_eq!(detached.rows_affected(), 1);
            let mut config = standalone.get_and_assert_single_dpu().clone();
            config.host_mac_address = link.mac_address;
            let oob = dpu_discover_dhcp(&env, &config.oob_mac_address.to_string()).await;
            let hardware = HardwareInfo::from(&config);
            assert_eq!(
                model::machine::machine_id::from_hardware_info(&hardware).unwrap(),
                replacement.into()
            );
            assert!(
                db::machine::lookup_host_id_and_state_by_dpu_machine_id(
                    &mut env.db_reader(),
                    &replacement
                )
                .await
                .unwrap()
                .is_none()
            );
            let discovery = maybe_done(env.api.discover_machine(Request::new(
                rpc::forge::MachineDiscoveryInfo {
                    machine_interface_id: Some(oob),
                    create_machine: false,
                    discovery_data: Some(rpc::DiscoveryData::Info(
                        rpc::DiscoveryInfo::try_from(hardware).unwrap(),
                    )),
                    ..Default::default()
                },
            )));
            let queried = matches!(schedule, Schedule::QueriedDpuReplaced);
            let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
                AdminForceDeleteMachineRequest {
                    host_query: if queried {
                        original.to_string()
                    } else {
                        host.id.to_string()
                    },
                    wait_for_instance_dpu: true,
                    allow_delete_with_instance: !queried,
                    ..Default::default()
                },
            )));
            tokio::pin!(discovery, delete);
            let mut preserved = None;
            let mut external = None;
            match schedule {
                Schedule::DeleteFirst => {
                    let (gate, pid) =
                        gate_write(&env.pool, original.into(), "controller_state").await;
                    let deleting = pending_at(
                        delete.as_mut(),
                        &env.pool,
                        pid,
                        "UPDATE machines SET controller_state_version",
                    )
                    .await;
                    // The Preserved guard locks the interface before association.
                    // Observe that first wait while deletion still holds the row.
                    pending_at(
                        discovery.as_mut(),
                        &env.pool,
                        deleting,
                        "SELECT segment_id FROM machine_interfaces WHERE id = $1 FOR UPDATE",
                    )
                    .await;
                    gate.rollback().await.unwrap();
                    timeout(COMPLETION, async {
                        tokio::join!(&mut delete, &mut discovery);
                    })
                    .await
                    .unwrap();
                    remove_gate(&env.pool).await;
                }
                Schedule::DiscoveryFirst => {
                    // Pause after Discovery owns the changed interface, before its commit.
                    let ddl = format!("CREATE FUNCTION pause_rebind() RETURNS trigger LANGUAGE plpgsql AS $$
                        BEGIN PERFORM pg_advisory_xact_lock(8909, 8); RETURN NEW; END; $$;
                        CREATE TRIGGER pause_rebind AFTER UPDATE OF attached_dpu_machine_id ON machine_interfaces
                        FOR EACH ROW WHEN (NEW.id = '{}') EXECUTE FUNCTION pause_rebind();", link.id);
                    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
                        .execute(&env.pool)
                        .await
                        .unwrap();
                    let mut gate = env.pool.begin().await.unwrap();
                    sqlx::query("SELECT pg_advisory_xact_lock(8909, 8)")
                        .execute(gate.as_mut())
                        .await
                        .unwrap();
                    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                        .fetch_one(gate.as_mut())
                        .await
                        .unwrap();
                    let discovering = pending_at(
                        discovery.as_mut(),
                        &env.pool,
                        pid,
                        "UPDATE machine_interfaces SET attached_dpu_machine_id",
                    )
                    .await;
                    pending_at(delete.as_mut(), &env.pool, discovering, INTERFACE_WAIT).await;
                    assert_released(
                        &env.pool,
                        &[host.id.into()],
                        &[host.id.into(), original.into()],
                        &[],
                    )
                    .await;
                    gate.rollback().await.unwrap();
                    timeout(COMPLETION, async {
                        tokio::join!(&mut discovery, &mut delete);
                    })
                    .await
                    .unwrap();
                    sqlx::raw_sql("DROP TRIGGER pause_rebind ON machine_interfaces; DROP FUNCTION pause_rebind();")
                        .execute(&env.pool).await.unwrap();
                }
                Schedule::QueriedDpuReplaced => {
                    let mut gate = env.pool.begin().await.unwrap();
                    sqlx::query(STRONG_WAIT)
                        .bind(host.id)
                        .execute(gate.as_mut())
                        .await
                        .unwrap();
                    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                        .fetch_one(gate.as_mut())
                        .await
                        .unwrap();
                    pending_at(delete.as_mut(), &env.pool, pid, STRONG_WAIT).await;
                    timeout(COMPLETION, &mut discovery).await.unwrap();
                    let checkpoint = host.snapshot(&mut env.db_reader()).await;
                    assert_eq!(checkpoint.dpu_snapshots[0].id, replacement);
                    let rows: Vec<serde_json::Value> = sqlx::query_scalar(
                        "SELECT to_jsonb(m) FROM machines m WHERE id = ANY($1) ORDER BY id",
                    )
                    .bind([MachineId::from(host.id), replacement.into()])
                    .fetch_all(&env.pool)
                    .await
                    .unwrap();
                    let instance: serde_json::Value =
                        sqlx::query_scalar("SELECT to_jsonb(i) FROM instances i WHERE id = $1")
                            .bind(instance_id)
                            .fetch_one(&env.pool)
                            .await
                            .unwrap();
                    preserved = Some((
                        rows,
                        instance,
                        owned_interface_addresses(&env.pool, &[host.id.into(), replacement.into()])
                            .await,
                    ));
                    let ip = before.dpu_snapshots[0]
                        .network_config
                        .loopback_ip_v6
                        .expect("original DPU owns IPv6");
                    let owner: serde_json::Value = sqlx::query_scalar(
                        "SELECT state FROM resource_pool WHERE name = $1 AND value = $2",
                    )
                    .bind(LOOPBACK_IP_V6)
                    .bind(ip.to_string())
                    .fetch_one(&env.pool)
                    .await
                    .unwrap();
                    assert_eq!(
                        owner,
                        serde_json::to_value(
                            model::resource_pool::ResourcePoolEntryState::Allocated {
                                owner: original.to_string(),
                                owner_type: model::resource_pool::OwnerType::Machine.to_string(),
                            }
                        )
                        .unwrap()
                    );
                    external = Some((
                        env.redfish_sim.timepoint(),
                        env.redfish_sim.create_client_calls(),
                    ));
                    gate.rollback().await.unwrap();
                    timeout(COMPLETION, &mut delete).await.unwrap();
                }
            }
            assert_eq!(
                discovery
                    .as_mut()
                    .take_output()
                    .unwrap()
                    .unwrap()
                    .get_ref()
                    .machine_id,
                Some(replacement.into())
            );
            let response = delete.as_mut().take_output().unwrap().unwrap().into_inner();
            let after = host.snapshot(&mut env.db_reader()).await;
            assert_eq!(after.dpu_snapshots[0].id, replacement);
            if let Some((rows, instance, addresses)) = preserved {
                assert!(response.all_done);
                assert!(response.managed_host_machine_id.is_empty());
                assert_eq!(response.dpu_machine_ids, vec![original.to_string()]);
                assert!(
                    db::machine::find_one(&env.pool, &original, Default::default())
                        .await
                        .unwrap()
                        .is_none()
                );
                assert!(
                    db::machine_topology::find_by_machine_ids(&mut env.db_reader(), &[original])
                        .await
                        .unwrap()
                        .is_empty()
                );
                let retained: Vec<serde_json::Value> = sqlx::query_scalar(
                    "SELECT to_jsonb(m) FROM machines m WHERE id = ANY($1) ORDER BY id",
                )
                .bind([MachineId::from(host.id), replacement.into()])
                .fetch_all(&env.pool)
                .await
                .unwrap();
                assert_eq!(retained, rows);
                let retained: serde_json::Value =
                    sqlx::query_scalar("SELECT to_jsonb(i) FROM instances i WHERE id = $1")
                        .bind(instance_id)
                        .fetch_one(&env.pool)
                        .await
                        .unwrap();
                assert_eq!(retained, instance);
                assert_eq!(
                    owned_interface_addresses(&env.pool, &[host.id.into(), replacement.into()])
                        .await,
                    addresses
                );
                let still_owned: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM resource_pool WHERE name = $1 AND state = $2)",
                )
                .bind(LOOPBACK_IP_V6)
                .bind(sqlx::types::Json(
                    model::resource_pool::ResourcePoolEntryState::Allocated {
                        owner: original.to_string(),
                        owner_type: model::resource_pool::OwnerType::Machine.to_string(),
                    },
                ))
                .fetch_one(&env.pool)
                .await
                .unwrap();
                assert!(!still_owned);
                let (timepoint, clients) = external.unwrap();
                assert!(
                    env.redfish_sim
                        .actions_since(&timepoint)
                        .all_hosts()
                        .is_empty()
                );
                assert_eq!(env.redfish_sim.create_client_calls(), clients);
            } else {
                assert!(!response.all_done);
                let admitted = if matches!(schedule, Schedule::DeleteFirst) {
                    original
                } else {
                    replacement
                };
                assert_eq!(response.dpu_machine_ids, vec![admitted.to_string()]);
                assert_eq!(after.managed_state, ManagedHostState::ForceDeletion);
                let admitted = db::machine::find_one(&env.pool, &admitted, Default::default())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(admitted.state.value, ManagedHostState::ForceDeletion);
                // Discovery's policy for replacing a terminal DPU remains tracked in #8788.
                if matches!(schedule, Schedule::DiscoveryFirst) {
                    let untouched = db::machine::find_one(&env.pool, &original, Default::default())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(untouched.state.value, before.dpu_snapshots[0].state.value);
                }
            }
        }
    }

    /// Authenticated cross-host Discovery must serialize with deletion. A committed
    /// second owner prevents deletion even with Instance consent; a late conflict
    /// must also survive the separate cleanup transaction and remain repairable.
    #[crate::sqlx_test]
    async fn force_delete_preserves_another_hosts_dpu_link(pool: sqlx::PgPool) {
        use carbide_authn::middleware::ConnectionAttributes;
        use model::hardware_info::HardwareInfo;
        use model::resource_pool::common::LOOPBACK_IP_V6;

        use crate::test_support::builder::TestApiBuilder;
        use crate::tests::common::api_fixtures::create_managed_host_with_config;
        use crate::tests::common::api_fixtures::dpu::dpu_discover_dhcp;

        #[derive(Clone, Copy)]
        enum Schedule {
            // Discovery waits for preparation, then sees committed ForceDeletion.
            DeleteFirst,
            // Discovery commits while deletion waits; no deletion writes may follow.
            DiscoveryFirst,
            // A reference commits after cleanup scans interfaces; its busy
            // classification refuses cleanup, then rollback permits a plain retry.
            CleanupConflict,
            // A BMC reference must be admitted during preparation and rechecked
            // if it becomes a host attachment before the separate cleanup.
            OwnershipChanges,
        }
        // Compare persisted state, versions and configuration together, including
        // columns a snapshot might omit.
        async fn machine_rows(pool: &sqlx::PgPool, ids: &[MachineId]) -> Vec<serde_json::Value> {
            sqlx::query_scalar("SELECT to_jsonb(m) FROM machines m WHERE id = ANY($1) ORDER BY id")
                .bind(ids)
                .fetch_all(pool)
                .await
                .unwrap()
        }
        // Verify loopback and ASN reservations themselves, not only Machine config.
        async fn pool_allocations(
            pool: &sqlx::PgPool,
            dpu: DpuMachineId,
        ) -> Vec<serde_json::Value> {
            sqlx::query_scalar(
                "SELECT to_jsonb(r) FROM resource_pool r WHERE state->>'owner' = $1
                 ORDER BY name, value",
            )
            .bind(dpu.to_string())
            .fetch_all(pool)
            .await
            .unwrap()
        }
        let env = create_test_env(pool).await;
        let mut setup = env.pool.begin().await.unwrap();
        db::resource_pool::define(
            setup.as_mut(),
            LOOPBACK_IP_V6,
            &ResourcePoolDef {
                pool_type: ResourcePoolType::Ipv6,
                prefix: Some("2001:db8::/120".to_string()),
                ranges: vec![],
                delegate_prefix_len: None,
            },
        )
        .await
        .unwrap();
        setup.commit().await.unwrap();
        let segment = env.create_vpc_and_tenant_segment().await;
        let mut secure_config = get_config();
        secure_config.allow_insecure_discovery = false;
        let secure_api = TestApiBuilder::new(
            env.pool.clone(),
            env.api.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .with_runtime_config(Arc::new(secure_config))
        .build();

        for schedule in [
            Schedule::DeleteFirst,
            Schedule::DiscoveryFirst,
            Schedule::CleanupConflict,
            Schedule::OwnershipChanges,
        ] {
            let config = env.managed_host_config();
            let first = create_managed_host_with_config(&env, config.clone()).await;
            let (second, instance_id) = assigned(&env, segment).await;
            let dpu = first.dpu_ids[0];
            let before = first.snapshot(&mut env.db_reader()).await;
            assert!(before.dpu_snapshots[0].network_config.loopback_ip.is_some());
            assert!(
                before.dpu_snapshots[0]
                    .network_config
                    .loopback_ip_v6
                    .is_some()
            );
            assert!(before.dpu_snapshots[0].asn.is_some());
            let second_before = second.snapshot(&mut env.db_reader()).await;
            let link = second_before
                .host_snapshot
                .status
                .interfaces
                .iter()
                .find(|interface| interface.attached_dpu_machine_id == Some(second.dpu_ids[0]))
                .unwrap();
            let ids = [MachineId::from(first.id), dpu.into()];
            let history_before = histories(&env.pool, &ids).await;
            let rows_before = machine_rows(&env.pool, &ids).await;
            let protected_ids = [MachineId::from(second.id), second.dpu_ids[0].into()];
            let protected_history = histories(&env.pool, &protected_ids).await;
            let protected_rows = machine_rows(&env.pool, &protected_ids).await;
            let allocations_before = pool_allocations(&env.pool, dpu).await;
            // A retry of committed ForceDeletion must not append another transition.
            let mut prepared_history_to_preserve = None;
            let protected_allocations = pool_allocations(&env.pool, second.dpu_ids[0]).await;
            assert!(
                allocations_before.len() >= 3,
                "IPv4, IPv6 and ASN are reserved"
            );
            assert!(protected_allocations.len() >= 3);
            let instance_before: serde_json::Value =
                sqlx::query_scalar("SELECT to_jsonb(i) FROM instances i WHERE id = $1")
                    .bind(instance_id)
                    .fetch_one(&env.pool)
                    .await
                    .unwrap();

            // Only the reported factory MAC changes. Existing loopbacks and ASN
            // let Discovery finish without an unrelated DPU configuration write.
            let mut reported = config.get_and_assert_single_dpu().clone();
            reported.host_mac_address = link.mac_address;
            let caller = dpu_discover_dhcp(&env, &reported.oob_mac_address.to_string()).await;
            let caller = db::machine_interface::find_one(&env.pool, caller)
                .await
                .unwrap();
            assert_eq!(caller.machine_id, Some(dpu.into()));
            let hardware = HardwareInfo::from(&reported);
            assert_eq!(
                model::machine::machine_id::from_hardware_info(&hardware).unwrap(),
                dpu.into()
            );
            let mut request = Request::new(rpc::forge::MachineDiscoveryInfo {
                create_machine: false,
                discovery_data: Some(rpc::DiscoveryData::Info(
                    rpc::DiscoveryInfo::try_from(hardware).unwrap(),
                )),
                ..Default::default()
            });
            request
                .extensions_mut()
                .insert(Arc::new(ConnectionAttributes {
                    peer_address: std::net::SocketAddr::from((caller.addresses[0], 0)),
                    peer_certificates: vec![],
                }));
            let discovery = maybe_done(secure_api.discover_machine(request));
            let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
                AdminForceDeleteMachineRequest {
                    // Consent does not extend the target to another host.
                    allow_delete_with_instance: matches!(schedule, Schedule::DiscoveryFirst),
                    allow_delete_with_instance_type: matches!(schedule, Schedule::DiscoveryFirst),
                    ..force_delete_request(&first.id)
                },
            )));
            tokio::pin!(discovery, delete);
            match schedule {
                Schedule::DiscoveryFirst => {
                    let ddl = format!("CREATE FUNCTION pause_cross_host_discovery() RETURNS trigger LANGUAGE plpgsql AS $$
                        BEGIN PERFORM pg_advisory_xact_lock(10066, 1); RETURN NEW; END; $$;
                        CREATE TRIGGER pause_cross_host_discovery AFTER UPDATE OF attached_dpu_machine_id ON machine_interfaces
                        FOR EACH ROW WHEN (NEW.id = '{}') EXECUTE FUNCTION pause_cross_host_discovery();", link.id);
                    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
                        .execute(&env.pool)
                        .await
                        .unwrap();
                    let mut gate = env.pool.begin().await.unwrap();
                    sqlx::query("SELECT pg_advisory_xact_lock(10066, 1)")
                        .execute(gate.as_mut())
                        .await
                        .unwrap();
                    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                        .fetch_one(gate.as_mut())
                        .await
                        .unwrap();
                    let discovering = pending_at(
                        discovery.as_mut(),
                        &env.pool,
                        pid,
                        "UPDATE machine_interfaces SET attached_dpu_machine_id",
                    )
                    .await;
                    pending_at(delete.as_mut(), &env.pool, discovering, STRONG_WAIT).await;
                    assert_released(&env.pool, &[first.id.into()], &ids, &[]).await;
                    assert_eq!(machine_rows(&env.pool, &ids).await, rows_before);
                    assert_eq!(histories(&env.pool, &ids).await, history_before);
                    gate.rollback().await.unwrap();
                    timeout(COMPLETION, async {
                        tokio::join!(&mut discovery, &mut delete);
                    })
                    .await
                    .unwrap();
                    sqlx::raw_sql("DROP TRIGGER pause_cross_host_discovery ON machine_interfaces; DROP FUNCTION pause_cross_host_discovery();")
                        .execute(&env.pool).await.unwrap();
                    assert_eq!(
                        discovery
                            .as_mut()
                            .take_output()
                            .unwrap()
                            .unwrap()
                            .get_ref()
                            .machine_id,
                        Some(dpu.into())
                    );
                    let hosts: Vec<MachineId> = sqlx::query_scalar(
                        "SELECT DISTINCT machine_id FROM machine_interfaces
                         WHERE attached_dpu_machine_id = $1 AND machine_id != $1 ORDER BY machine_id",
                    ).bind(dpu).fetch_all(&env.pool).await.unwrap();
                    assert_eq!(hosts.len(), 2);
                    assert!(hosts.contains(first.id.as_machine_id()));
                    assert!(hosts.contains(second.id.as_machine_id()));
                    let error = delete.as_mut().take_output().unwrap().unwrap_err();
                    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
                    assert!(error.message().contains(&second.id.to_string()));
                    assert_eq!(machine_rows(&env.pool, &ids).await, rows_before);
                    assert_eq!(histories(&env.pool, &ids).await, history_before);
                    assert_eq!(pool_allocations(&env.pool, dpu).await, allocations_before);
                }
                Schedule::DeleteFirst | Schedule::CleanupConflict | Schedule::OwnershipChanges => {
                    // Hold only the final cleanup admission. Preparation commits
                    // before this wait, leaving Discovery free to observe its state.
                    let mut cleanup_gate = env.pool.txn_begin().await.unwrap();
                    db::machine_interface::lock_all_admin_segments(&mut cleanup_gate)
                        .await
                        .unwrap();
                    let cleanup_blocker = sqlx::query_scalar("SELECT pg_backend_pid()")
                        .fetch_one(cleanup_gate.as_mut())
                        .await
                        .unwrap();
                    if matches!(schedule, Schedule::DeleteFirst) {
                        let (gate, pid) =
                            gate_write(&env.pool, dpu.into(), "controller_state").await;
                        let deleting = pending_at(
                            delete.as_mut(),
                            &env.pool,
                            pid,
                            "UPDATE machines SET controller_state_version",
                        )
                        .await;
                        pending_at(discovery.as_mut(), &env.pool, deleting, "FOR UPDATE OF mi")
                            .await;
                        gate.rollback().await.unwrap();
                        tokio::select! {
                            _ = &mut delete => panic!("deletion passed the cleanup gate"),
                            result = timeout(COMPLETION, &mut discovery) => result.unwrap(),
                        }
                        remove_gate(&env.pool).await;
                    }
                    if matches!(schedule, Schedule::OwnershipChanges) {
                        // Keep the DPU FK unchanged while a foreign BMC row is
                        // reclassified. A strong DPU lock alone cannot exclude it.
                        sqlx::query(
                            "UPDATE machine_interfaces SET attached_dpu_machine_id = $1,
                             interface_type = 'Bmc' WHERE id = $2",
                        )
                        .bind(dpu)
                        .bind(link.id)
                        .execute(&env.pool)
                        .await
                        .unwrap();
                        let mut writer = env.pool.begin().await.unwrap();
                        let writer_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                            .fetch_one(writer.as_mut())
                            .await
                            .unwrap();
                        sqlx::query(
                            "UPDATE machine_interfaces SET interface_type = 'Data' WHERE id = $1",
                        )
                        .bind(link.id)
                        .execute(writer.as_mut())
                        .await
                        .unwrap();
                        pending_at(delete.as_mut(), &env.pool, writer_pid, INTERFACE_WAIT).await;
                        assert_released(&env.pool, &ids, &ids, &[]).await;
                        assert_eq!(machine_rows(&env.pool, &ids).await, rows_before);
                        assert_eq!(histories(&env.pool, &ids).await, history_before);
                        writer.rollback().await.unwrap();
                    }
                    tokio::select! {
                        _ = &mut delete => panic!("deletion passed the cleanup gate"),
                        result = timeout(COMPLETION, wait_for_advisory_waiter(&env.pool, cleanup_blocker, None)) => { result.unwrap(); },
                    }
                    let prepared = first.snapshot(&mut env.db_reader()).await;
                    let prepared_rows = machine_rows(&env.pool, &ids).await;
                    assert_eq!(
                        prepared.host_snapshot.state.value,
                        ManagedHostState::ForceDeletion
                    );
                    assert_eq!(
                        prepared.dpu_snapshots[0].state.value,
                        ManagedHostState::ForceDeletion
                    );
                    assert_ne!(
                        prepared.dpu_snapshots[0].state.version,
                        before.dpu_snapshots[0].state.version
                    );
                    for (id, version) in [
                        (
                            MachineId::from(first.id),
                            prepared.host_snapshot.state.version,
                        ),
                        (
                            MachineId::from(dpu),
                            prepared.dpu_snapshots[0].state.version,
                        ),
                    ] {
                        let mut read = env.pool.begin().await.unwrap();
                        let history = db::state_history::for_object(
                            read.as_mut(),
                            db::state_history::StateHistoryTableId::Machine,
                            &id,
                        )
                        .await
                        .unwrap();
                        let terminal = history
                            .iter()
                            .filter(|entry| {
                                serde_json::from_str::<ManagedHostState>(&entry.state).unwrap()
                                    == ManagedHostState::ForceDeletion
                            })
                            .collect::<Vec<_>>();
                        assert_eq!(terminal.len(), 1);
                        assert_eq!(terminal[0].state_version, version);
                    }
                    let prepared_history = histories(&env.pool, &ids).await;
                    if matches!(
                        schedule,
                        Schedule::CleanupConflict | Schedule::OwnershipChanges
                    ) {
                        prepared_history_to_preserve = Some(prepared_history.clone());
                    }
                    if matches!(schedule, Schedule::DeleteFirst) {
                        let error = discovery.as_mut().take_output().unwrap().unwrap_err();
                        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
                        assert!(
                            error
                                .message()
                                .contains(&format!("machine {dpu} is being force deleted"))
                        );
                        assert_eq!(
                            db::machine_interface::find_one(&env.pool, link.id)
                                .await
                                .unwrap()
                                .attached_dpu_machine_id,
                            Some(second.dpu_ids[0])
                        );
                    }
                    if matches!(schedule, Schedule::CleanupConflict) {
                        // The existing interface scan cannot see this uncommitted
                        // reference. Keep the DPU busy while it commits, then hold
                        // only the interface's classification past DPU admission.
                        let mut dpu_gate = env.pool.begin().await.unwrap();
                        sqlx::query(NONKEY_WAIT)
                            .bind(dpu)
                            .execute(dpu_gate.as_mut())
                            .await
                            .unwrap();
                        let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                            .fetch_one(dpu_gate.as_mut())
                            .await
                            .unwrap();
                        let mut attachment = env.pool.begin().await.unwrap();
                        sqlx::query(
                            "UPDATE machine_interfaces SET attached_dpu_machine_id = $1,
                             interface_type = 'Bmc' WHERE id = $2",
                        )
                        .bind(dpu)
                        .bind(link.id)
                        .execute(attachment.as_mut())
                        .await
                        .unwrap();
                        cleanup_gate.rollback().await.unwrap();
                        pending_at(
                            delete.as_mut(),
                            &env.pool,
                            gate_pid,
                            "SELECT created, controller_state = $2::jsonb",
                        )
                        .await;
                        attachment.commit().await.unwrap();
                        let mut classification = env.pool.begin().await.unwrap();
                        sqlx::query(
                            "UPDATE machine_interfaces SET interface_type = 'Data' WHERE id = $1",
                        )
                        .bind(link.id)
                        .execute(classification.as_mut())
                        .await
                        .unwrap();
                        dpu_gate.rollback().await.unwrap();
                        timeout(COMPLETION, &mut delete).await.unwrap();
                        let error = delete.as_mut().take_output().unwrap().unwrap_err();
                        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
                        assert!(error.message().contains("interfaces changed or are busy"));
                        assert_eq!(machine_rows(&env.pool, &ids).await, prepared_rows);
                        assert_eq!(histories(&env.pool, &ids).await, prepared_history);
                        assert_eq!(pool_allocations(&env.pool, dpu).await, allocations_before);
                        // Clear only the contention. The BMC reference remains
                        // attached; a normal retry must retain that foreign row.
                        classification.rollback().await.unwrap();
                        let retained = db::machine_interface::find_one(&env.pool, link.id)
                            .await
                            .unwrap();
                        assert_eq!(retained.machine_id, Some(second.id.into()));
                        assert_eq!(retained.interface_type, InterfaceType::Bmc);
                        assert_eq!(retained.attached_dpu_machine_id, Some(dpu));
                        let response = timeout(
                            COMPLETION,
                            env.api
                                .admin_force_delete_machine(Request::new(force_delete_request(
                                    &first.id,
                                ))),
                        )
                        .await
                        .unwrap()
                        .unwrap()
                        .into_inner();
                        assert!(response.all_done);
                    } else if matches!(schedule, Schedule::OwnershipChanges) {
                        // Commit an unlocked foreign owner before final cleanup.
                        // This must fail its ownership check, not its busy-row probe.
                        sqlx::query(
                            "UPDATE machine_interfaces SET interface_type = 'Data' WHERE id = $1",
                        )
                        .bind(link.id)
                        .execute(&env.pool)
                        .await
                        .unwrap();
                        cleanup_gate.rollback().await.unwrap();
                        timeout(COMPLETION, &mut delete).await.unwrap();
                        let error = delete.as_mut().take_output().unwrap().unwrap_err();
                        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
                        assert!(
                            error
                                .message()
                                .contains(&format!("belongs to another machine {}", second.id))
                        );
                        assert_eq!(machine_rows(&env.pool, &ids).await, prepared_rows);
                        assert_eq!(histories(&env.pool, &ids).await, prepared_history);
                        assert_eq!(pool_allocations(&env.pool, dpu).await, allocations_before);
                        // An unrepaired retry must refuse before external work.
                        let timepoint = env.redfish_sim.timepoint();
                        let clients = env.redfish_sim.create_client_calls();
                        let history = histories(&env.pool, &ids).await;
                        let error = timeout(
                            COMPLETION,
                            env.api
                                .admin_force_delete_machine(Request::new(force_delete_request(
                                    &first.id,
                                ))),
                        )
                        .await
                        .unwrap()
                        .unwrap_err();
                        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
                        assert!(
                            error
                                .message()
                                .contains(&format!("belongs to another machine {}", second.id))
                        );
                        assert_eq!(histories(&env.pool, &ids).await, history);
                        assert!(
                            env.redfish_sim
                                .actions_since(&timepoint)
                                .all_hosts()
                                .is_empty()
                        );
                        assert_eq!(env.redfish_sim.create_client_calls(), clients);
                    } else {
                        cleanup_gate.rollback().await.unwrap();
                        timeout(COMPLETION, &mut delete).await.unwrap();
                        assert!(
                            delete
                                .as_mut()
                                .take_output()
                                .unwrap()
                                .unwrap()
                                .get_ref()
                                .all_done
                        );
                    }
                }
            }
            let retained = db::machine_interface::find_one(&env.pool, link.id)
                .await
                .unwrap();
            assert_eq!(retained.machine_id, Some(second.id.into()));
            assert_eq!(
                retained.attached_dpu_machine_id,
                match schedule {
                    Schedule::DeleteFirst => Some(second.dpu_ids[0]),
                    Schedule::CleanupConflict => None,
                    Schedule::DiscoveryFirst | Schedule::OwnershipChanges => Some(dpu),
                }
            );
            assert_eq!(
                retained.interface_type,
                if matches!(schedule, Schedule::CleanupConflict) {
                    InterfaceType::Bmc
                } else {
                    InterfaceType::Data
                }
            );
            assert_eq!(
                machine_rows(&env.pool, &protected_ids).await,
                protected_rows
            );
            assert_eq!(
                histories(&env.pool, &protected_ids).await,
                protected_history
            );
            let instance_after: serde_json::Value =
                sqlx::query_scalar("SELECT to_jsonb(i) FROM instances i WHERE id = $1")
                    .bind(instance_id)
                    .fetch_one(&env.pool)
                    .await
                    .unwrap();
            assert_eq!(instance_after, instance_before);
            assert_eq!(
                pool_allocations(&env.pool, second.dpu_ids[0]).await,
                protected_allocations
            );
            if matches!(
                schedule,
                Schedule::DiscoveryFirst | Schedule::OwnershipChanges
            ) {
                // Reconciliation removes the conflicting reference; ordinary retry
                // then completes without dropping the second host's resources.
                sqlx::query(
                    "UPDATE machine_interfaces SET attached_dpu_machine_id = $1 WHERE id = $2",
                )
                .bind(second.dpu_ids[0])
                .bind(link.id)
                .execute(&env.pool)
                .await
                .unwrap();
                let retried = timeout(
                    COMPLETION,
                    env.api
                        .admin_force_delete_machine(Request::new(force_delete_request(&first.id))),
                )
                .await
                .unwrap()
                .unwrap()
                .into_inner();
                assert!(retried.all_done);
                assert_eq!(
                    db::machine_interface::find_one(&env.pool, link.id)
                        .await
                        .unwrap()
                        .attached_dpu_machine_id,
                    Some(second.dpu_ids[0])
                );
            }
            if let Some(prepared_history) = prepared_history_to_preserve {
                assert_eq!(histories(&env.pool, &ids).await, prepared_history);
            }
            for id in ids {
                assert!(
                    db::machine::find_one(&env.pool, &id, Default::default())
                        .await
                        .unwrap()
                        .is_none()
                );
            }
            assert!(pool_allocations(&env.pool, dpu).await.is_empty());
            assert_eq!(
                machine_rows(&env.pool, &protected_ids).await,
                protected_rows
            );
            assert_eq!(
                histories(&env.pool, &protected_ids).await,
                protected_history
            );
            let instance_after: serde_json::Value =
                sqlx::query_scalar("SELECT to_jsonb(i) FROM instances i WHERE id = $1")
                    .bind(instance_id)
                    .fetch_one(&env.pool)
                    .await
                    .unwrap();
            assert_eq!(instance_after, instance_before);
            assert_eq!(
                pool_allocations(&env.pool, second.dpu_ids[0]).await,
                protected_allocations
            );
        }
    }

    // Service termination writes shared selectors after locking current and retained DPUs.
    // A retained endpoint is outside the live group; KEY SHARE catches a missed strong-lock upgrade.
    #[crate::sqlx_test]
    async fn graceful_removal_rolls_back_before_waiting_for_instance_or_dpu(pool: sqlx::PgPool) {
        #[derive(Clone, Copy)]
        enum Busy {
            Instance,
            BmcPeer,
            RetainedEndpoint,
            AttachedUpgrade,
            TerminatingBmcPeer,
            TerminatingAttached,
        }
        let env = create_test_env(pool).await;
        let [segment, service_segment] = env
            .create_vpc_and_tenant_segments(2)
            .await
            .try_into()
            .unwrap();
        for (index, busy) in [
            Busy::Instance,
            Busy::BmcPeer,
            Busy::RetainedEndpoint,
            Busy::AttachedUpgrade,
            Busy::TerminatingBmcPeer,
            Busy::TerminatingAttached,
        ]
        .into_iter()
        .enumerate()
        {
            let already_terminating =
                matches!(busy, Busy::TerminatingBmcPeer | Busy::TerminatingAttached);
            let host = create_managed_host(&env).await;
            let instance_id = env
                .api
                .allocate_instance(
                    rpc::forge::InstanceAllocationRequest::builder(false)
                        .machine_id(host.id)
                        .config(
                            rpc::forge::InstanceConfig::default_tenant_and_os()
                                .network(single_interface_network_config(segment)),
                        )
                        .tonic_request(),
                )
                .await
                .expect("allocate the rollback scenario's Instance")
                .into_inner()
                .id
                .expect("allocated Instance has an ID");

            // Seed `Assigned/Ready` without provisioning the Instance. Tenant networking makes
            // graceful removal lock the host's network-group peers before switching to Admin.
            let mut setup = env.pool.begin().await.unwrap();
            let (mut tenant, network_config_version) =
                db::machine::get_network_config(setup.as_mut(), &host.id)
                    .await
                    .expect("load the allocated host's network configuration")
                    .take();
            tenant.use_admin_network = Some(false);
            assert_eq!(
                db::machine::try_update_network_config(
                    setup.as_mut(),
                    &host.id,
                    network_config_version,
                    &tenant,
                )
                .await
                .expect("request Tenant networking"),
                db::ConditionalWrite::Applied(()),
            );
            let ready = ManagedHostState::Assigned {
                instance_state: InstanceState::Ready,
            };
            db::machine::update_state(setup.as_mut(), &host.id, &ready)
                .await
                .expect("set the rollback scenario's starting state");
            setup.commit().await.unwrap();
            host.network_configured(&env).await;

            let mut setup = env.pool.begin().await.unwrap();
            let before = host.snapshot(setup.as_mut()).await;
            assert_eq!(before.managed_state, ready);
            assert!(!before.use_admin_network());
            assert!(before.managed_host_network_config_version_synced());
            let instance = before
                .instance
                .as_ref()
                .expect("load the allocated Instance");
            assert_eq!(instance.id, instance_id);
            assert!(instance.deleted.is_none());
            let peer = if matches!(busy, Busy::Instance) {
                None
            } else if matches!(busy, Busy::AttachedUpgrade | Busy::TerminatingAttached) {
                Some(host.dpu_ids[0].into())
            } else {
                let peer = MachineId::new(
                    carbide_uuid::machine::MachineIdSource::ProductBoardChassisSerial,
                    [0xe9 + index as u8; 32],
                    MachineType::Dpu,
                );
                db::machine::create(
                    setup.as_mut(),
                    None,
                    &peer,
                    ManagedHostState::Ready,
                    None,
                    model::machine::CURRENT_STATE_MODEL_VERSION,
                )
                .await
                .unwrap();
                if matches!(busy, Busy::BmcPeer | Busy::TerminatingBmcPeer) {
                    // This peer belongs to Admin networking, but not the state-transition cohort.
                    sqlx::query(
                        "INSERT INTO machine_interfaces
                         (machine_id, attached_dpu_machine_id, association_type, interface_type,
                          segment_id, mac_address, primary_interface, hostname)
                         VALUES ($1, $2, 'Machine', 'Bmc', $3, $4, false, 'service-peer')",
                    )
                    .bind(host.id)
                    .bind(peer)
                    .bind(service_segment)
                    .bind(MacAddress::new([2, 0x89, 9, 0, 0, 0xe9 + index as u8]))
                    .execute(setup.as_mut())
                    .await
                    .unwrap();
                }
                Some(peer)
            };
            let interfaces: Vec<MachineInterfaceId> = sqlx::query_scalar(
                "SELECT id FROM machine_interfaces WHERE machine_id = $1 ORDER BY id",
            )
            .bind(host.id)
            .fetch_all(setup.as_mut())
            .await
            .unwrap();
            setup.commit().await.unwrap();
            let endpoint_dpu = if matches!(busy, Busy::RetainedEndpoint) {
                DpuMachineId::try_from(peer.unwrap()).unwrap()
            } else {
                host.dpu_ids[0]
            };
            seed_service_vpc_endpoint(&env, instance_id, endpoint_dpu, service_segment).await;
            if already_terminating {
                let mut setup = env.pool.begin().await.unwrap();
                assert!(
                    db::instance::terminate_service_vpc_attachments(
                        setup.as_mut(),
                        instance_id,
                        chrono::Utc::now()
                    )
                    .await
                    .unwrap()
                );
                setup.commit().await.unwrap();
            }

            let ids = [MachineId::from(host.id), host.dpu_ids[0].into()];
            let before_history = histories(&env.pool, &ids).await;
            let before_instance: serde_json::Value =
                sqlx::query_scalar("SELECT to_jsonb(i) FROM instances i WHERE id = $1")
                    .bind(instance_id)
                    .fetch_one(&env.pool)
                    .await
                    .unwrap();
            let mut blocker = env.pool.begin().await.unwrap();
            let wait_query = if let Some(peer) = peer {
                let lock = if matches!(busy, Busy::RetainedEndpoint | Busy::AttachedUpgrade) {
                    "SELECT id FROM machines WHERE id = $1 FOR KEY SHARE"
                } else {
                    NONKEY_WAIT
                };
                sqlx::query(lock)
                    .bind(peer)
                    .execute(blocker.as_mut())
                    .await
                    .unwrap();
                if already_terminating {
                    NONKEY_WAIT
                } else {
                    STRONG_WAIT
                }
            } else {
                sqlx::query("SELECT id FROM instances WHERE id = $1 FOR UPDATE")
                    .bind(instance_id)
                    .execute(blocker.as_mut())
                    .await
                    .unwrap();
                "SELECT id FROM instances WHERE id = $1 FOR UPDATE"
            };
            if already_terminating {
                // Neither graceful removal nor Admin polling writes state history.
                for id in &ids {
                    db::machine::lock_machine_state_history(blocker.as_mut(), id)
                        .await
                        .unwrap();
                }
            }
            let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(blocker.as_mut())
                .await
                .unwrap();
            let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
                AdminForceDeleteMachineRequest {
                    wait_for_instance_dpu: true,
                    ..force_delete_request(&host.id)
                },
            )));
            tokio::pin!(delete);
            pending_at(delete.as_mut(), &env.pool, pid, wait_query).await;
            let histories_to_probe = if already_terminating {
                &[][..]
            } else {
                &ids[..]
            };
            let machines_to_probe = if matches!(busy, Busy::TerminatingAttached) {
                // The blocker still owns the DPU; only deletion's host lock can be probed.
                &ids[..1]
            } else {
                &ids[..]
            };
            assert_released(
                &env.pool,
                machines_to_probe,
                histories_to_probe,
                &interfaces,
            )
            .await;
            if !matches!(busy, Busy::Instance) {
                let mut probe = env.pool.begin().await.unwrap();
                assert!(
                    db::instance::try_lock_force_delete_instance(probe.as_mut(), instance_id)
                        .await
                        .unwrap(),
                    "rejected attempt retained its Instance lock"
                );
                probe.rollback().await.unwrap();
            }
            assert_eq!(histories(&env.pool, &ids).await, before_history);
            let saved_instance: serde_json::Value =
                sqlx::query_scalar("SELECT to_jsonb(i) FROM instances i WHERE id = $1")
                    .bind(instance_id)
                    .fetch_one(&env.pool)
                    .await
                    .unwrap();
            assert_eq!(
                saved_instance, before_instance,
                "no partial graceful removal"
            );
            blocker.rollback().await.unwrap();
            timeout(COMPLETION, &mut delete).await.unwrap();
            let response = delete.as_mut().take_output().unwrap().unwrap().into_inner();
            assert!(!response.all_done);
            assert_eq!(response.instance_id, instance_id.to_string());
            let mut read = env.pool.begin().await.unwrap();
            let saved = host.snapshot(read.as_mut()).await;
            assert_eq!(saved.managed_state, before.managed_state);
            assert!(saved.use_admin_network());
            assert!(saved.instance.unwrap().deleted.is_some());
            assert_eq!(
                saved.host_snapshot.force_delete_requires_admin_ack,
                Some(true)
            );
            read.rollback().await.unwrap();
            assert_eq!(histories(&env.pool, &ids).await, before_history);
        }
    }

    #[crate::sqlx_test]
    async fn force_delete_deadline_includes_initial_pool_acquisition(pool: sqlx::PgPool) {
        let env = create_test_env(pool.clone()).await;
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(30))
            .connect_with(pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let api = crate::test_support::builder::TestApiBuilder::new(
            limited.clone(),
            env.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .build();
        // Invalid flags retain their error even if the request arrived expired.
        let mut invalid = Request::new(AdminForceDeleteMachineRequest {
            release_preserved_addresses: true,
            ..Default::default()
        });
        invalid.set_timeout(Duration::ZERO);
        assert_eq!(
            api.admin_force_delete_machine(invalid)
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
        let held = limited.acquire().await.unwrap();
        let mut request = Request::new(force_delete_request(
            &"fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30",
        ));
        request.set_timeout(Duration::from_millis(100));
        let result = timeout(COMPLETION, api.admin_force_delete_machine(request)).await;
        drop(held);
        let error = result
            .expect("request expiry precedes pool acquire timeout")
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
        assert_eq!(
            error.message(),
            "force-delete machine database preparation deadline exceeded"
        );
        assert_eq!(
            error.metadata().get("nico-error-code").unwrap(),
            "NICO-API-504"
        );
        limited.close().await;
    }

    #[crate::sqlx_test]
    async fn force_delete_deadline_releases_a_rejected_machine_prefix(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let host = create_managed_host(&env).await;
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(env.pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let api = crate::test_support::builder::TestApiBuilder::new(
            limited.clone(),
            env.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .build();
        let ids = [MachineId::from(host.id), host.dpu_ids[0].into()];
        let history_before = histories(&env.pool, &ids).await;
        let mut gate = env.pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM machines WHERE id = $1 FOR NO KEY UPDATE")
            .bind(host.dpu_ids[0])
            .execute(gate.as_mut())
            .await
            .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await
            .unwrap();
        let mut request = Request::new(force_delete_request(&host.id));
        request.set_timeout(Duration::from_secs(300));
        let delete = maybe_done(api.admin_force_delete_machine(request));
        tokio::pin!(delete);
        pending_at(delete.as_mut(), &env.pool, pid, STRONG_WAIT).await;
        assert_released(&env.pool, &[host.id.into()], &ids, &[]).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(301)).await;
        tokio::time::resume();
        timeout(COMPLETION, &mut delete).await.unwrap();
        let error = delete.as_mut().take_output().unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
        // Keep the blocker held: cancellation must release local capacity without
        // waiting for the server query or SQLx rollback cleanup to finish.
        assert_eq!(limited.size(), 0);
        let healthy: i32 = timeout(
            COMPLETION,
            sqlx::query_scalar("SELECT 1").fetch_one(&limited),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(healthy, 1);
        gate.rollback().await.unwrap();
        // Server cleanup can lag local pool release; wait for its row to clear.
        timeout(
            COMPLETION,
            db::machine::wait_for_force_delete_lock(
                &env.pool,
                &db::machine::ForceDeleteLock::Machine(host.dpu_ids[0].into()),
                COMPLETION,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(histories(&env.pool, &ids).await, history_before);
        assert_released(&env.pool, &ids, &ids, &[]).await;
        let response = timeout(
            COMPLETION,
            env.api
                .admin_force_delete_machine(Request::new(force_delete_request(&host.id))),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            response.get_ref().all_done,
            "a later invocation can retry after expiry"
        );
        limited.close().await;
    }

    /// Discovery's primary-key rename must not be mistaken for completed deletion.
    /// Use its production rename helper while the literal predicted ID is selected.
    #[crate::sqlx_test]
    async fn force_delete_does_not_report_a_promoted_host_as_deleted(pool: sqlx::PgPool) {
        use carbide_uuid::machine::{PredictedHostMachineId, StableHostMachineId};

        let env = create_test_env(pool).await;
        let config = env.managed_host_config();
        let dpu = create_dpu_machine(&env, &config).await;
        let interface = host_discover_dhcp(&env, &config, &dpu).await;
        let interface = db::machine_interface::find_one(&env.pool, interface)
            .await
            .unwrap();
        let predicted = PredictedHostMachineId::try_from(interface.machine_id.unwrap()).unwrap();
        let stable = StableHostMachineId::try_from(MachineId::new(
            carbide_uuid::machine::MachineIdSource::ProductBoardChassisSerial,
            [0xf7; 32],
            MachineType::Host,
        ))
        .unwrap();
        let mut discovery = env.pool.begin().await.unwrap();
        db::machine::lock_rows_for_stable_id_sync(discovery.as_mut(), &predicted)
            .await
            .unwrap();
        db::machine::try_sync_stable_id_with_current_machine_id_for_host(
            discovery.as_mut(),
            Some(HostMachineId::from(predicted)),
            &stable,
        )
        .await
        .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(discovery.as_mut())
            .await
            .unwrap();
        let delete = maybe_done(
            env.api
                .admin_force_delete_machine(Request::new(force_delete_request(&predicted))),
        );
        tokio::pin!(delete);
        pending_at(delete.as_mut(), &env.pool, pid, STRONG_WAIT).await;
        discovery.commit().await.unwrap();
        timeout(COMPLETION, &mut delete).await.unwrap();
        let error = delete.as_mut().take_output().unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::NotFound);
        let host = db::machine::find_one(&env.pool, &stable, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(host.state.value, ManagedHostState::ForceDeletion);
        let dpus = db::machine::find_dpus_by_host_machine_id(&mut env.db_reader(), &host.id.into())
            .await
            .unwrap();
        assert_eq!(dpus.iter().map(|dpu| dpu.id).collect::<Vec<_>>(), vec![dpu]);
        assert_ne!(dpus[0].state.value, ManagedHostState::ForceDeletion);
    }

    /// A deferred trigger blocks COMMIT itself, after all preparation writes.
    /// Expiry must discard the uncertain connection and never enter cleanup,
    /// whether PostgreSQL ultimately commits or rolls back the abandoned work.
    #[crate::sqlx_test]
    async fn force_delete_cancelled_commit_discards_session_without_cleanup(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let host = create_managed_host(&env).await;
        let before = host.snapshot(&mut env.db_reader()).await;
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(env.pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let api = crate::test_support::builder::TestApiBuilder::new(
            limited.clone(),
            env.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .with_redfish_pool(env.api.direct_redfish_pool.clone())
        .build();
        let ddl = format!(
            "CREATE FUNCTION pause_preparation_commit() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_advisory_xact_lock(8909, 4); RETURN NEW; END; $$;
             CREATE CONSTRAINT TRIGGER pause_preparation_commit AFTER UPDATE ON machines
             DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.id = '{}')
             EXECUTE FUNCTION pause_preparation_commit();",
            host.id,
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
            .execute(&env.pool)
            .await
            .unwrap();
        let mut gate = env.pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(8909, 4)")
            .execute(gate.as_mut())
            .await
            .unwrap();
        let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await
            .unwrap();
        let clients_before = env.redfish_sim.create_client_calls();
        let delete = maybe_done(
            api.admin_force_delete_machine(Request::new(force_delete_request(&host.id))),
        );
        tokio::pin!(delete);
        let commit_pid = pending_at(delete.as_mut(), &env.pool, gate_pid, "COMMIT").await;
        let during = host.snapshot(&mut env.db_reader()).await;
        assert_eq!(during.managed_state, before.managed_state);
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(301)).await;
        tokio::time::resume();
        timeout(COMPLETION, &mut delete).await.unwrap();
        assert_eq!(
            delete.as_mut().take_output().unwrap().unwrap_err().code(),
            tonic::Code::DeadlineExceeded
        );
        assert_eq!(
            limited.size(),
            0,
            "uncertain COMMIT cannot return its session to the pool"
        );
        let replacement: i32 = timeout(
            COMPLETION,
            sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&limited),
        )
        .await
        .unwrap()
        .unwrap();
        assert_ne!(replacement, commit_pid);
        gate.rollback().await.unwrap();
        // Wait for the abandoned transaction to end before checking persistence.
        db::machine::wait_for_force_delete_lock(
            &env.pool,
            &db::machine::ForceDeleteLock::Machine(host.id.into()),
            COMPLETION,
        )
        .await
        .unwrap();
        let after = host.snapshot(&mut env.db_reader()).await;
        assert_eq!(
            after.host_snapshot.status.interfaces.len(),
            before.host_snapshot.status.interfaces.len()
        );
        assert_eq!(after.dpu_snapshots.len(), before.dpu_snapshots.len());
        assert_eq!(env.redfish_sim.create_client_calls(), clients_before);
        limited.close().await;
    }

    /// The preparation timer cannot interrupt committed cleanup. A second RPC
    /// that selected the row during cleanup must retry to an empty success.
    #[crate::sqlx_test]
    async fn force_delete_preparation_deadline_excludes_committed_cleanup(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let host = create_managed_host(&env).await;
        let statement = format!(
            "CREATE FUNCTION pause_committed_cleanup() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_advisory_xact_lock(8909, 2); RETURN OLD; END; $$;
             CREATE TRIGGER pause_committed_cleanup BEFORE DELETE ON machines
             FOR EACH ROW WHEN (OLD.id = '{}') EXECUTE FUNCTION pause_committed_cleanup();",
            host.id
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .execute(&env.pool)
            .await
            .unwrap();
        let mut gate = env.pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(8909, 2)")
            .execute(gate.as_mut())
            .await
            .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await
            .unwrap();
        let mut request = Request::new(force_delete_request(&host.id));
        request.set_timeout(Duration::from_secs(300));
        let delete = maybe_done(env.api.admin_force_delete_machine(request));
        tokio::pin!(delete);
        let cleanup_pid = pending_at(
            delete.as_mut(),
            &env.pool,
            pid,
            "call cleanup_machine_by_id",
        )
        .await;
        let saved = db::machine::find_one(&env.pool, &host.id, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.state.value, ManagedHostState::ForceDeletion);
        // Expire only after the SQL gate proves that preparation committed.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(301)).await;
        tokio::time::resume();
        tokio::select! {
            _ = &mut delete => panic!("preparation expiry interrupted committed cleanup"),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {},
        }
        let retry = maybe_done(
            env.api
                .admin_force_delete_machine(Request::new(force_delete_request(&host.id))),
        );
        tokio::pin!(retry);
        pending_at(retry.as_mut(), &env.pool, cleanup_pid, STRONG_WAIT).await;
        gate.rollback().await.unwrap();
        timeout(COMPLETION, &mut delete).await.unwrap();
        assert!(
            delete
                .as_mut()
                .take_output()
                .unwrap()
                .unwrap()
                .get_ref()
                .all_done
        );
        timeout(COMPLETION, &mut retry).await.unwrap();
        let retried = retry.as_mut().take_output().unwrap().unwrap().into_inner();
        assert!(retried.all_done);
        assert!(retried.managed_host_machine_id.is_empty());
        assert!(retried.dpu_machine_ids.is_empty());
        assert!(
            db::machine::find_one(&env.pool, &host.id, Default::default())
                .await
                .unwrap()
                .is_none()
        );
    }
    /// The interface writer commits between selection and successful admission,
    /// without making any row try-lock fail. Both mutable aliases and DPU-to-host
    /// resolution must reject the old selection and check the new host's consent.
    #[crate::sqlx_test]
    async fn force_delete_rechecks_selection_after_an_uncontended_admission(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let segment = env.create_vpc_and_tenant_segment().await;
        for query_by_mac in [true, false] {
            let old = if query_by_mac {
                assigned(&env, segment).await.0
            } else {
                create_managed_host(&env).await
            };
            let (new, _) = assigned(&env, segment).await;
            let mut read = env.pool.begin().await.unwrap();
            let snapshot = old.snapshot(read.as_mut()).await;
            let link = snapshot
                .host_snapshot
                .status
                .interfaces
                .iter()
                .find(|interface| interface.attached_dpu_machine_id == Some(old.dpu_ids[0]))
                .unwrap();
            let query = if query_by_mac {
                link.mac_address.to_string()
            } else {
                old.dpu_ids[0].to_string()
            };
            let interface_id = link.id;
            read.rollback().await.unwrap();
            let ids = [
                old.id.into(),
                new.id.into(),
                old.dpu_ids[0].into(),
                new.dpu_ids[0].into(),
            ];
            let before = histories(&env.pool, &ids).await;
            let mut gate = env.pool.begin().await.unwrap();
            sqlx::query("LOCK TABLE instances IN ACCESS EXCLUSIVE MODE")
                .execute(gate.as_mut())
                .await
                .unwrap();
            let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(gate.as_mut())
                .await
                .unwrap();
            let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
                AdminForceDeleteMachineRequest {
                    host_query: query,
                    allow_delete_with_instance: false,
                    ..Default::default()
                },
            )));
            tokio::pin!(delete);
            pending_at(delete.as_mut(), &env.pool, pid, "SELECT id FROM instances").await;
            sqlx::query("UPDATE machine_interfaces SET machine_id = $2, primary_interface = false WHERE id = $1")
                .bind(interface_id).bind(new.id).execute(&env.pool).await.unwrap();
            gate.rollback().await.unwrap();
            timeout(COMPLETION, &mut delete).await.unwrap();
            let error = delete.as_mut().take_output().unwrap().unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert_eq!(
                error.message(),
                format!(
                    "attached instance must be removed before deleting machine {}",
                    new.id
                )
            );
            assert_eq!(histories(&env.pool, &ids).await, before);
            assert_released(&env.pool, &ids, &ids, &[interface_id]).await;
        }
    }

    /// An address on the queried DPU changes during the host consent read. The
    /// admission or Instance refusal must reselect the current target.
    #[crate::sqlx_test]
    async fn force_delete_rechecks_dpu_address_after_consent_read(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let segment = env.create_vpc_and_tenant_segment().await;
        // Seed both cases before moving an address used by fixture discovery.
        let unassigned = create_managed_host(&env).await;
        let (with_instance, _) = assigned(&env, segment).await;
        let (first_target, _) = assigned(&env, segment).await;
        let (second_target, _) = assigned(&env, segment).await;
        for (old, new) in [(unassigned, first_target), (with_instance, second_target)] {
            let (old_interface, address): (MachineInterfaceId, IpAddr) = sqlx::query_as(
                "SELECT i.id, a.address FROM machine_interfaces i
                 JOIN machine_interface_addresses a ON a.interface_id = i.id
                 WHERE i.machine_id = $1 AND i.interface_type != 'Bmc'
                 ORDER BY a.address LIMIT 1",
            )
            .bind(old.dpu_ids[0])
            .fetch_one(&env.pool)
            .await
            .unwrap();
            let new_interface: MachineInterfaceId = sqlx::query_scalar(
                "SELECT id FROM machine_interfaces
                 WHERE machine_id = $1 AND interface_type != 'Bmc' ORDER BY id LIMIT 1",
            )
            .bind(new.dpu_ids[0])
            .fetch_one(&env.pool)
            .await
            .unwrap();
            let ids = [
                old.id.into(),
                new.id.into(),
                old.dpu_ids[0].into(),
                new.dpu_ids[0].into(),
            ];
            let before = histories(&env.pool, &ids).await;
            assert_eq!(
                db::machine::find_by_query(&env.pool, &address.to_string())
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                old.dpu_ids[0].into()
            );
            let mut gate = env.pool.begin().await.unwrap();
            sqlx::query("LOCK TABLE instances IN ACCESS EXCLUSIVE MODE")
                .execute(gate.as_mut())
                .await
                .unwrap();
            let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(gate.as_mut())
                .await
                .unwrap();
            let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
                AdminForceDeleteMachineRequest {
                    host_query: address.to_string(),
                    allow_delete_with_instance: false,
                    // Skip the earlier graceful-membership preflight so the gate
                    // catches host consent after the initial selection.
                    allow_delete_with_orphaned_dpf_crds: true,
                    ..Default::default()
                },
            )));
            tokio::pin!(delete);
            pending_at(
                delete.as_mut(),
                &env.pool,
                gate_pid,
                "SELECT id from instances",
            )
            .await;
            let mut reassign = env.pool.begin().await.unwrap();
            sqlx::query(
                "DELETE FROM machine_interface_addresses
                 WHERE interface_id = $1 AND family(address) = family($2::inet)",
            )
            .bind(new_interface)
            .bind(address)
            .execute(reassign.as_mut())
            .await
            .unwrap();
            let changed = sqlx::query("UPDATE machine_interface_addresses SET interface_id = $1 WHERE interface_id = $2 AND address = $3")
                .bind(new_interface)
                .bind(old_interface)
                .bind(address)
                .execute(reassign.as_mut())
                .await
                .unwrap();
            assert_eq!(changed.rows_affected(), 1);
            reassign.commit().await.unwrap();
            gate.rollback().await.unwrap();
            timeout(COMPLETION, &mut delete).await.unwrap();
            let error = delete.as_mut().take_output().unwrap().unwrap_err();
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert_eq!(
                error.message(),
                format!(
                    "attached instance must be removed before deleting machine {}",
                    new.id
                )
            );
            assert_eq!(histories(&env.pool, &ids).await, before);
            assert_released(&env.pool, &ids, &ids, &[old_interface, new_interface]).await;
        }
    }

    /// A changed DPU alias must be reselected before refusing its former host's type.
    #[crate::sqlx_test]
    async fn force_delete_host_type_denial_rechecks_a_moved_dpu_alias(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let segment = env.create_vpc_and_tenant_segment().await;
        let old = create_managed_host(&env).await;
        let (new, _) = assigned(&env, segment).await;
        let type_id = get_instance_type_fixture_id(&env)
            .await
            .parse::<carbide_uuid::instance_type::InstanceTypeId>()
            .unwrap();
        let mut setup = env.pool.begin().await.unwrap();
        let snapshot = old.snapshot(setup.as_mut()).await;
        assert_eq!(
            db::machine::associate_machines_with_instance_type(
                setup.as_mut(),
                &type_id,
                &[(old.id.as_host_machine_id(), &snapshot.host_snapshot.version)],
            )
            .await
            .unwrap(),
            vec![MachineId::from(old.id)]
        );
        setup.commit().await.unwrap();
        let (interface, mac): (MachineInterfaceId, MacAddress) = sqlx::query_as(
            "SELECT id, mac_address FROM machine_interfaces
             WHERE machine_id = $1 AND interface_type != 'Bmc' ORDER BY id LIMIT 1",
        )
        .bind(old.dpu_ids[0])
        .fetch_one(&env.pool)
        .await
        .unwrap();
        let ids = [
            old.id.into(),
            new.id.into(),
            old.dpu_ids[0].into(),
            new.dpu_ids[0].into(),
        ];
        let before = histories(&env.pool, &ids).await;
        let mut gate = env.pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE instances IN ACCESS EXCLUSIVE MODE")
            .execute(gate.as_mut())
            .await
            .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await
            .unwrap();
        let call = maybe_done(env.api.admin_force_delete_machine(Request::new(
            AdminForceDeleteMachineRequest {
                host_query: mac.to_string(),
                ..Default::default()
            },
        )));
        tokio::pin!(call);
        pending_at(call.as_mut(), &env.pool, pid, "SELECT id FROM instances").await;
        sqlx::query("UPDATE machine_interfaces SET machine_id = $2, primary_interface = false WHERE id = $1")
            .bind(interface).bind(new.dpu_ids[0]).execute(&env.pool).await.unwrap();
        gate.rollback().await.unwrap();
        timeout(COMPLETION, &mut call).await.unwrap();
        let error = call.as_mut().take_output().unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            error.message(),
            format!(
                "attached instance must be removed before deleting machine {}",
                new.id
            )
        );
        assert_eq!(histories(&env.pool, &ids).await, before);
        assert_released(&env.pool, &ids, &ids, &[interface]).await;
    }

    /// A failed rollback must not replace the database error that rejected preparation.
    #[crate::sqlx_test]
    async fn force_delete_retains_query_error_after_backend_termination(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let host = create_managed_host(&env).await;
        let ids = [host.id.into(), host.dpu_ids[0].into()];
        let before = histories(&env.pool, &ids).await;
        let original = db::machine::find_one(&env.pool, &host.id, Default::default())
            .await
            .unwrap()
            .unwrap();
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(env.pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let api = crate::test_support::builder::TestApiBuilder::new(
            limited.clone(),
            env.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .build();
        let (gate, pid) = gate_write(&env.pool, host.id.into(), "controller_state").await;
        let call = maybe_done(carbide_instrument::testing::capture_logs_async(
            api.admin_force_delete_machine(Request::new(force_delete_request(&host.id))),
        ));
        tokio::pin!(call);
        let backend = pending_at(
            call.as_mut(),
            &env.pool,
            pid,
            "UPDATE machines SET controller_state_version",
        )
        .await;
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT pg_terminate_backend($1)")
                .bind(backend)
                .fetch_one(&env.pool)
                .await
                .unwrap()
        );
        let finished = timeout(COMPLETION, &mut call).await;
        gate.rollback().await.unwrap();
        finished.unwrap();
        let (result, logs) = call.as_mut().take_output().unwrap();
        let error = result.unwrap_err();
        assert_eq!(error.code(), tonic::Code::Internal);
        let retained = std::error::Error::source(&error)
            .unwrap()
            .source()
            .unwrap()
            .downcast_ref::<db::DatabaseError>()
            .unwrap();
        let db::DatabaseError::Sqlx(annotated) = retained else {
            panic!("expected the original query error: {retained:?}");
        };
        assert_eq!(
            annotated
                .source
                .as_database_error()
                .unwrap()
                .code()
                .as_deref(),
            Some("57P01"),
            "preserve the administrator-termination error"
        );
        assert!(
            retained
                .to_string()
                .contains("query=update machines state.")
        );
        assert!(
            logs.iter().any(|log| log.message
                == "Force-delete preparation rollback failed after an attempt error")
        );
        assert_eq!(
            limited.size(),
            0,
            "failed rollback must discard its session"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i32>("SELECT 1")
                .fetch_one(&limited)
                .await
                .unwrap(),
            1
        );
        let saved = db::machine::find_one(&env.pool, &host.id, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.state.value, original.state.value);
        assert_eq!(saved.state.version, original.state.version);
        assert_eq!(histories(&env.pool, &ids).await, before);
        limited.close().await;
    }

    /// A Machine write can already have appended history when its UPDATE waits.
    /// Expiry must discard that transaction and leave the persisted state intact.
    #[crate::sqlx_test]
    async fn force_delete_expiry_rolls_back_staged_history(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let host = create_managed_host(&env).await;
        let ids = [host.id.into(), host.dpu_ids[0].into()];
        let before = histories(&env.pool, &ids).await;
        let original = db::machine::find_one(&env.pool, &host.id, Default::default())
            .await
            .unwrap()
            .unwrap();
        let limited = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with(env.pool.connect_options().as_ref().clone())
            .await
            .unwrap();
        let api = crate::test_support::builder::TestApiBuilder::new(
            limited.clone(),
            env.common_pools.clone(),
            env.api.work_lock_manager_handle.clone(),
        )
        .build();
        let (gate, pid) = gate_write(&env.pool, host.id.into(), "controller_state").await;
        let mut request = Request::new(force_delete_request(&host.id));
        request.set_timeout(Duration::from_secs(300));
        let delete = maybe_done(api.admin_force_delete_machine(request));
        tokio::pin!(delete);
        pending_at(
            delete.as_mut(),
            &env.pool,
            pid,
            "UPDATE machines SET controller_state_version",
        )
        .await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(301)).await;
        tokio::time::resume();
        timeout(COMPLETION, &mut delete).await.unwrap();
        assert_eq!(
            delete.as_mut().take_output().unwrap().unwrap_err().code(),
            tonic::Code::DeadlineExceeded
        );
        assert_eq!(limited.size(), 0);
        let healthy: i32 = timeout(
            COMPLETION,
            sqlx::query_scalar("SELECT 1").fetch_one(&limited),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(healthy, 1);
        assert_eq!(histories(&env.pool, &ids).await, before);
        gate.rollback().await.unwrap();
        timeout(
            COMPLETION,
            db::machine::wait_for_force_delete_lock(
                &env.pool,
                &db::machine::ForceDeleteLock::Machine(host.id.into()),
                COMPLETION,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        remove_gate(&env.pool).await;
        let saved = db::machine::find_one(&env.pool, &host.id, Default::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.state.value, original.state.value);
        assert_eq!(saved.state.version, original.state.version);
        assert_eq!(histories(&env.pool, &ids).await, before);
        assert_released(&env.pool, &ids, &ids, &[]).await;
        let result = timeout(
            COMPLETION,
            env.api
                .admin_force_delete_machine(Request::new(force_delete_request(&host.id))),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.get_ref().all_done);
        limited.close().await;
    }
    /// A retained endpoint can reference a missing DPU. Recreating that row
    /// after admission must not introduce a second blocking Machine scan while
    /// the service write already owns Instance and host locks.
    #[crate::sqlx_test]
    async fn graceful_removal_does_not_rescan_late_retained_dpus(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let [segment, service_segment] = env
            .create_vpc_and_tenant_segments(2)
            .await
            .try_into()
            .unwrap();
        let (host, instance_id) = assigned(&env, segment).await;
        let retained = MachineId::new(
            carbide_uuid::machine::MachineIdSource::ProductBoardChassisSerial,
            [0xf4; 32],
            MachineType::Dpu,
        );
        let endpoint = seed_service_vpc_endpoint(
            &env,
            instance_id,
            DpuMachineId::try_from(retained).unwrap(),
            service_segment,
        )
        .await;
        let statement = format!(
            "CREATE FUNCTION pause_service_termination() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN PERFORM pg_advisory_xact_lock(8909, 5); RETURN NEW; END; $$;
             CREATE TRIGGER pause_service_termination BEFORE UPDATE OF extension_services_config ON instances
             FOR EACH ROW WHEN (OLD.id = '{instance_id}') EXECUTE FUNCTION pause_service_termination();"
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
            .execute(&env.pool)
            .await
            .unwrap();
        let mut gate = env.pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(8909, 5)")
            .execute(gate.as_mut())
            .await
            .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await
            .unwrap();
        let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
            AdminForceDeleteMachineRequest {
                wait_for_instance_dpu: true,
                ..force_delete_request(&host.id)
            },
        )));
        tokio::pin!(delete);
        pending_at(delete.as_mut(), &env.pool, pid, "UPDATE instances").await;
        let mut setup = env.pool.begin().await.unwrap();
        db::machine::create(
            setup.as_mut(),
            None,
            &retained,
            ManagedHostState::Ready,
            None,
            model::machine::CURRENT_STATE_MODEL_VERSION,
        )
        .await
        .unwrap();
        setup.commit().await.unwrap();
        let mut blocker = env.pool.begin().await.unwrap();
        db::machine::lock_by_id_for_update(blocker.as_mut(), &retained)
            .await
            .unwrap();
        gate.rollback().await.unwrap();
        timeout(COMPLETION, &mut delete)
            .await
            .expect("no second Machine scan waits for the new retained row");
        let response = delete.as_mut().take_output().unwrap().unwrap().into_inner();
        assert!(!response.all_done);
        let mut read = env.pool.begin().await.unwrap();
        let saved = host.snapshot(read.as_mut()).await;
        assert!(saved.use_admin_network());
        let instance = saved.instance.unwrap();
        assert!(instance.deleted.is_some());
        let attachment = instance
            .config
            .extension_services
            .service_configs
            .iter()
            .find(|attachment| attachment.id == Some(endpoint.attachment_id))
            .expect("graceful removal retains the seeded attachment");
        assert!(attachment.removed.is_some());
        read.rollback().await.unwrap();
        blocker.rollback().await.unwrap();
        sqlx::raw_sql("DROP TRIGGER pause_service_termination ON instances; DROP FUNCTION pause_service_termination();")
            .execute(&env.pool).await.unwrap();
    }
    /// Contention on the later DPU's history must release the already admitted
    /// host, earlier DPU/history and all interfaces before waiting in isolation.
    #[crate::sqlx_test]
    async fn force_delete_releases_earlier_dpus_before_waiting_for_later_history(
        pool: sqlx::PgPool,
    ) {
        let env = create_test_env(pool).await;
        let host = create_managed_host_multi_dpu(&env, 2).await;
        let mut dpus = host.dpu_ids.clone();
        dpus.sort_unstable();
        let ids = [host.id.into(), dpus[0].into(), dpus[1].into()];
        let before = histories(&env.pool, &ids).await;
        assert!(ids.iter().all(|id| {
            before[id.to_string()]
                .as_array()
                .is_some_and(|history| !history.is_empty())
        }));
        let interfaces: Vec<MachineInterfaceId> = sqlx::query_scalar(
            "SELECT id FROM machine_interfaces WHERE machine_id = $1 ORDER BY id",
        )
        .bind(host.id)
        .fetch_all(&env.pool)
        .await
        .unwrap();
        let mut first_blocker = env.pool.begin().await.unwrap();
        db::machine::lock_machine_state_history(first_blocker.as_mut(), &ids[1])
            .await
            .unwrap();
        let first_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(first_blocker.as_mut())
            .await
            .unwrap();
        let mut blocker = env.pool.begin().await.unwrap();
        db::machine::lock_machine_state_history(blocker.as_mut(), &ids[2])
            .await
            .unwrap();
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(blocker.as_mut())
            .await
            .unwrap();
        let delete = maybe_done(
            env.api
                .admin_force_delete_machine(Request::new(force_delete_request(&host.id))),
        );
        tokio::pin!(delete);
        pending_at(
            delete.as_mut(),
            &env.pool,
            first_pid,
            "SELECT pg_advisory_xact_lock",
        )
        .await;
        assert_released(&env.pool, &ids, &ids[..1], &interfaces).await;
        first_blocker.rollback().await.unwrap();
        pending_at(
            delete.as_mut(),
            &env.pool,
            pid,
            "SELECT pg_advisory_xact_lock",
        )
        .await;
        assert_released(&env.pool, &ids, &ids[..2], &interfaces).await;
        assert_eq!(histories(&env.pool, &ids).await, before);
        blocker.rollback().await.unwrap();
        timeout(COMPLETION, &mut delete).await.unwrap();
        let response = delete.as_mut().take_output().unwrap().unwrap().into_inner();
        assert!(response.all_done);
        for id in &ids {
            assert!(
                db::machine::find_one(&env.pool, id, Default::default())
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    /// An existing-interface lock alone does not fence a brand-new attachment.
    /// The strong host lock must block its owner-FK insertion through commit.
    #[crate::sqlx_test]
    async fn force_delete_fences_new_host_interface_references(pool: sqlx::PgPool) {
        let env = create_test_env(pool).await;
        let segment = env.create_vpc_and_tenant_segment().await;
        let (host, _) = assigned(&env, segment).await;
        let mut read = env.pool.begin().await.unwrap();
        let snapshot = host.snapshot(read.as_mut()).await;
        let existing = snapshot.host_snapshot.status.interfaces[0].id;
        read.rollback().await.unwrap();
        let (gate, gate_pid) = gate_write(&env.pool, host.id.into(), "controller_state").await;
        let delete = maybe_done(env.api.admin_force_delete_machine(Request::new(
            AdminForceDeleteMachineRequest {
                wait_for_instance_dpu: true,
                ..force_delete_request(&host.id)
            },
        )));
        tokio::pin!(delete);
        let delete_pid = pending_at(
            delete.as_mut(),
            &env.pool,
            gate_pid,
            "UPDATE machines SET controller_state_version",
        )
        .await;
        let insert = maybe_done(async {
            let mut writer = env.pool.begin().await.unwrap();
            let inserted: MachineInterfaceId = sqlx::query_scalar(
                "INSERT INTO machine_interfaces
                 (machine_id, association_type, interface_type, segment_id, mac_address, primary_interface, hostname)
                 SELECT machine_id, 'Machine', 'Data', segment_id, '02:89:09:00:00:f7'::macaddr, false, 'late-host-interface'
                 FROM machine_interfaces WHERE id = $1 RETURNING id",
            ).bind(existing).fetch_one(writer.as_mut()).await.unwrap();
            writer.commit().await.unwrap();
            inserted
        });
        tokio::pin!(insert);
        pending_at(
            insert.as_mut(),
            &env.pool,
            delete_pid,
            "INSERT INTO machine_interfaces",
        )
        .await;
        gate.rollback().await.unwrap();
        timeout(COMPLETION, async {
            tokio::join!(&mut delete, &mut insert);
        })
        .await
        .unwrap();
        assert!(
            !delete
                .as_mut()
                .take_output()
                .unwrap()
                .unwrap()
                .get_ref()
                .all_done
        );
        let inserted = insert.as_mut().take_output().unwrap();
        let mut read = env.pool.begin().await.unwrap();
        let saved = host.snapshot(read.as_mut()).await;
        assert_eq!(
            saved.host_snapshot.state.value,
            ManagedHostState::ForceDeletion
        );
        assert!(
            saved
                .host_snapshot
                .status
                .interfaces
                .iter()
                .any(|interface| interface.id == inserted)
        );
        read.rollback().await.unwrap();
        remove_gate(&env.pool).await;
    }
}
