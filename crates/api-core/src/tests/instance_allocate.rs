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

use ::rpc::forge::ManagedHostNetworkConfigRequest;
use carbide_redfish::libredfish::test_support::RedfishSimAction;
use carbide_uuid::machine::StableHostMachineId;
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::vpc::VpcId;
use forge::forge_server::Forge;
use ipnetwork::IpNetwork;
use itertools::Itertools;
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{
    InstanceState, ManagedHostState, ManagedHostStateSnapshot, NetworkConfigUpdateState,
};
use model::nic_firmware::NicFirmwareProfileId;
use model::tenant::TenantOrganizationId;
use model::test_support::ManagedHostConfig;
use rpc::{Metadata, forge};

use crate::cfg::file::{FnnConfig, FnnRoutingProfileConfig, PrefixFilterPolicyEntry};
use crate::test_support::fixture_config::{FixtureDefault as _, ManagedHostConfigExt as _};
use crate::test_support::mac_address_pool::HOST_NON_DPU_MAC_ADDRESS_POOL;
use crate::test_support::network_segment::{FIXTURE_TENANT_ORG_ID, create_default_flat_vpc};
use crate::tests::common;
use crate::tests::common::api_fixtures;
use crate::tests::common::api_fixtures::instance::{
    default_os_config, default_tenant_config, single_interface_network_config,
};
use crate::tests::common::api_fixtures::network_segment::{
    FIXTURE_ADMIN_NETWORK_SEGMENT_GATEWAY, FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY,
    FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2, FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_3,
    FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS, FIXTURE_UNDERLAY_NETWORK_SEGMENT_GATEWAY,
    create_admin_network_segment, create_host_inband_network_segment, create_network_segment,
    create_tenant_network_segment, create_underlay_network_segment,
};
use crate::tests::common::api_fixtures::tenant::create_fixture_tenant;
use crate::tests::common::api_fixtures::{TestEnv, TestEnvOverrides, TestManagedHost};
use crate::tests::common::postgres::wait_for_blocked_query;
use crate::tests::common::rpc_builder::{DhcpDiscovery, VpcCreationRequest};

pub(super) const TENANT_FIRMWARE_DPA_MAC: &str = "02:11:22:33:44:55";

/// Build a valid ordinary request so tests can vary SPX intent without changing
/// the tenant, network, or OS prerequisites for allocation.
pub(super) fn tenant_firmware_allocation_request(
    host: &TestManagedHost,
    segment_id: NetworkSegmentId,
    tenant_organization_id: &str,
) -> forge::InstanceAllocationRequest {
    forge::InstanceAllocationRequest {
        machine_id: Some(host.host().id),
        config: Some(forge::InstanceConfig {
            tenant: Some(forge::TenantConfig {
                tenant_organization_id: tenant_organization_id.to_string(),
                ..default_tenant_config()
            }),
            os: Some(default_os_config()),
            network: Some(single_interface_network_config(segment_id)),
            ..Default::default()
        }),
        metadata: Some(Metadata {
            name: "tenant-firmware-instance".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Use the shared fixture tenant and MAC for single-tenant allocation and update proofs.
pub(super) async fn create_spx_allocation_request(
    env: &TestEnv,
    host: &TestManagedHost,
    segment_id: NetworkSegmentId,
) -> forge::InstanceAllocationRequest {
    create_spx_allocation_request_for_tenant(
        env,
        host,
        segment_id,
        FIXTURE_TENANT_ORG_ID,
        TENANT_FIRMWARE_DPA_MAC,
    )
    .await
}

/// Create a real DPA and tenant-owned partition so clearing the firmware guard
/// can prove the same request binds, including in multi-tenant batches.
pub(super) async fn create_spx_allocation_request_for_tenant(
    env: &TestEnv,
    host: &TestManagedHost,
    segment_id: NetworkSegmentId,
    tenant_organization_id: &str,
    mac_address: &str,
) -> forge::InstanceAllocationRequest {
    let device = "NVIDIA ConnectX-7";
    env.api
        .create_dpa_interface(tonic::Request::new(forge::DpaInterfaceCreationRequest {
            mac_addr: mac_address.to_string(),
            machine_id: Some(*host.host().id),
            device_type: "ConnectX7".to_string(),
            pci_name: "0000:cc:00.0".to_string(),
            device_description: Some(device.to_string()),
            interface_type: forge::DpaInterfaceType::Svpc.into(),
        }))
        .await
        .unwrap();
    let partition = env
        .api
        .create_spx_partition(tonic::Request::new(forge::SpxPartitionCreationRequest {
            metadata: Some(Metadata {
                name: "tenant-firmware-partition".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: tenant_organization_id.to_string(),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    let mut request = tenant_firmware_allocation_request(host, segment_id, tenant_organization_id);
    request.config.as_mut().unwrap().spxconfig = Some(forge::InstanceSpxConfig {
        spx_attachments: vec![forge::InstanceSpxAttachment {
            device: device.to_string(),
            device_instance: 0,
            spx_partition_id: partition.id,
            attachment_type: forge::SpxAttachmentType::Physical.into(),
            attachment_vf: None,
            attachment_ovs: None,
        }],
    });
    request
}

/// Change the fixture tenant's selection, creating its catalog prerequisites
/// as needed so allocation tests do not depend on operator API validation.
pub(super) async fn set_tenant_nic_firmware_profile(env: &TestEnv, profile_id: Option<&str>) {
    let tenant_id: TenantOrganizationId = FIXTURE_TENANT_ORG_ID.parse().unwrap();
    if db::tenant::find_nic_firmware_config(&env.pool, &tenant_id)
        .await
        .unwrap()
        .is_none()
    {
        create_fixture_tenant(env, FIXTURE_TENANT_ORG_ID)
            .await
            .unwrap();
    }
    let profile_id: Option<NicFirmwareProfileId> = profile_id.map(|id| id.parse().unwrap());
    if let Some(profile_id) = &profile_id
        && db::nic_firmware::find_by_ids(&env.pool, std::slice::from_ref(profile_id))
            .await
            .unwrap()
            .is_empty()
    {
        env.api
            .create_nic_firmware_profile(tonic::Request::new(
                forge::CreateNicFirmwareProfileRequest {
                    id: profile_id.to_string(),
                    config: Some(forge::NicFirmwareProfileConfig {
                        entries: vec![forge::NicFirmwareProfileEntry {
                            firmware: Some(rpc::protos::mlx_device::FirmwareSpec {
                                part_number: "MCX75310AAS-NEAT".to_string(),
                                psid: "MT_0000000838".to_string(),
                                version: "28.43.1014".to_string(),
                            }),
                            image: Some(forge::NicFirmwareArtifact {
                                url: "https://firmware.invalid/image.bin".to_string(),
                                sha256: "ab".repeat(32),
                            }),
                            device_config: None,
                            approach: forge::NicFirmwareApproach::Scout.into(),
                        }],
                    }),
                },
            ))
            .await
            .unwrap();
    }
    let mut txn = env.db_txn().await;
    let config = db::tenant::find_nic_firmware_config(txn.as_mut(), &tenant_id)
        .await
        .unwrap()
        .unwrap();
    db::tenant::set_nic_firmware_config(
        txn.as_mut(),
        &tenant_id,
        profile_id.as_ref(),
        config.version,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
}

/// Rejection hides the operator's profile ID; a retry captures machine profile
/// content and only the selected DPA row from a larger inventory.
#[crate::sqlx_test]
async fn tenant_nic_firmware_guarded_retry_captures_selected_spx_target(pool: sqlx::PgPool) {
    let env = api_fixtures::create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let host = api_fixtures::create_managed_host(&env).await;
    let request = create_spx_allocation_request(&env, &host, segment_id).await;
    env.api
        .create_dpa_interface(tonic::Request::new(forge::DpaInterfaceCreationRequest {
            mac_addr: "02:11:22:33:44:66".to_string(),
            machine_id: Some(*host.host().id),
            device_type: "ConnectX7".to_string(),
            pci_name: "0000:dd:00.0".to_string(),
            device_description: Some("NVIDIA ConnectX-7".to_string()),
            interface_type: forge::DpaInterfaceType::Svpc.into(),
        }))
        .await
        .unwrap();
    let profile_id = "spx-allocation-profile";
    set_tenant_nic_firmware_profile(&env, Some(profile_id)).await;

    let error = env
        .api
        .allocate_instance(tonic::Request::new(request.clone()))
        .await
        .expect_err("tenant firmware selection blocks SPX allocation");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("NIC firmware preparation"));
    assert!(!error.message().contains(profile_id));
    assert!(
        db::instance::find_id_by_machine_id(&env.pool, &host.host().id.into())
            .await
            .unwrap()
            .is_none()
    );

    // Reusing the request proves the partition and DPA can actually be bound.
    set_tenant_nic_firmware_profile(&env, None).await;
    let profile_id: NicFirmwareProfileId = profile_id.parse().unwrap();
    let profiles = db::nic_firmware::find_by_ids(&env.pool, std::slice::from_ref(&profile_id))
        .await
        .unwrap();
    let mut txn = env.db_txn().await;
    let machine = host.host().db_machine(&mut txn).await;
    db::nic_firmware::set_machine_config(
        txn.as_mut(),
        &machine.id,
        Some(&profile_id),
        None,
        machine.version,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    // Capture the persisted token: incrementing again would assign a new time.
    let selected_machine = host.host().db_machine(&env.pool).await;
    let allocated = env
        .api
        .allocate_instance(tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner();
    let persisted = db::instance::find_by_id(&env.pool, allocated.id.unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.config.spxconfig.spx_attachments.len(), 1);
    assert_eq!(
        persisted.config.spxconfig.spx_attachments[0]
            .mac_address
            .as_deref(),
        Some(TENANT_FIRMWARE_DPA_MAC)
    );
    let snapshot = persisted.nic_firmware_snapshot.unwrap();
    assert_eq!(snapshot.machine_profile_id, Some(profile_id));
    assert_eq!(snapshot.machine_config_version, selected_machine.version);
    assert_eq!(snapshot.profiles, profiles);
    assert_eq!(snapshot.tenant.unwrap().profile_id, None);
    assert_eq!(snapshot.targets.len(), 1);
    let target = &snapshot.targets[0];
    assert_eq!(
        target.attachment,
        persisted.config.spxconfig.spx_attachments[0]
    );
    assert_eq!(target.machine_id, *host.host().id);
    assert_eq!(target.mac_address.to_string(), TENANT_FIRMWARE_DPA_MAC);
    assert_eq!(target.pci_name, "0000:cc:00.0");
    assert!(target.observed_device.is_none());
    assert!(target.observed_at.is_none());
    assert!(!target.blocked_reason.is_empty());
    let interfaces =
        db::dpa_interface::find_by_machine_id(&env.pool, *host.host().id, Default::default())
            .await
            .unwrap();
    assert_eq!(interfaces.len(), 2);
    let selected = interfaces
        .iter()
        .find(|interface| interface.mac_address.to_string() == TENANT_FIRMWARE_DPA_MAC)
        .unwrap();
    assert_eq!(target.dpa_interface_id, selected.id);
}

/// With generic updates disabled, selecting a tenant profile still permits
/// ordinary allocations, including hosts with an unattached DPA.
#[crate::sqlx_test]
async fn tenant_nic_firmware_selection_allows_allocations_without_spx(pool: sqlx::PgPool) {
    let env = api_fixtures::create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    set_tenant_nic_firmware_profile(&env, Some("unused-tenant-profile")).await;
    let profile_id: NicFirmwareProfileId = "unused-tenant-profile".parse().unwrap();
    let profiles = db::nic_firmware::find_by_ids(&env.pool, &[profile_id])
        .await
        .unwrap();

    for (scenario, has_dpa) in [
        // A selected tenant can still allocate ordinary hosts.
        ("ordinary host", false),
        // The feature-off allocation also permits a discovered, unattached DPA.
        ("DPA without attachments", true),
    ] {
        let host = api_fixtures::create_managed_host(&env).await;
        let mut request = if has_dpa {
            create_spx_allocation_request(&env, &host, segment_id).await
        } else {
            tenant_firmware_allocation_request(&host, segment_id, FIXTURE_TENANT_ORG_ID)
        };
        request.config.as_mut().unwrap().spxconfig = None;
        let allocated = env
            .api
            .allocate_instance(tonic::Request::new(request))
            .await
            .expect(scenario)
            .into_inner();
        let persisted = db::instance::find_by_id(&env.pool, allocated.id.unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(
            persisted.config.spxconfig.spx_attachments.is_empty(),
            "{scenario}"
        );
        let snapshot = persisted.nic_firmware_snapshot.unwrap();
        assert!(!snapshot.check_before_handoff, "{scenario}");
        assert_eq!(snapshot.profiles, profiles, "{scenario}");
        assert_eq!(
            snapshot.tenant.as_ref().unwrap().profile_id,
            Some(profiles[0].id.clone()),
            "{scenario}"
        );
        assert!(snapshot.targets.is_empty(), "{scenario}");
    }
}

/// A selection committed while allocation waits for its Machine must be captured
/// by the final guard and roll back the newly inserted instance and addresses.
#[crate::sqlx_test]
async fn tenant_nic_firmware_selection_during_machine_lock_wait_rejects_allocation(
    pool: sqlx::PgPool,
) {
    let env = api_fixtures::create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let host = api_fixtures::create_managed_host(&env).await;
    let request = create_spx_allocation_request(&env, &host, segment_id).await;
    let tenant_id = FIXTURE_TENANT_ORG_ID.parse().unwrap();
    assert!(
        db::tenant::find_nic_firmware_config(&env.pool, &tenant_id)
            .await
            .unwrap()
            .is_none()
    );

    let mut blocker = env.db_txn().await;
    db::machine::find_one(
        blocker.as_mut(),
        &host.host().id,
        MachineSearchConfig {
            for_update: true,
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();

    // Waiting on the Machine proves allocation has already read tenant intent.
    // The final capture must still observe the selection committed during this wait.
    let selection = async {
        wait_for_blocked_query(&env.pool, blocker_pid, "SELECT row_to_json").await;
        set_tenant_nic_firmware_profile(&env, Some("later-tenant-profile")).await;
        blocker.commit().await.unwrap();
    };
    let (result, ()) = tokio::join!(
        env.api.allocate_instance(tonic::Request::new(request)),
        selection
    );
    let error = result.expect_err("captured tenant intent blocks SPX preparation");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("NIC firmware preparation"));
    assert!(!error.message().contains("later-tenant-profile"));
    assert!(
        db::instance::find_id_by_machine_id(&env.pool, &host.host().id.into())
            .await
            .unwrap()
            .is_none()
    );
    let address_count: i64 = sqlx::query_scalar("SELECT count(*) FROM instance_addresses")
        .fetch_one(&env.pool)
        .await
        .unwrap();
    assert_eq!(address_count, 0);
    let selected = db::tenant::find_nic_firmware_config(&env.pool, &tenant_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        selected.profile_id.unwrap().to_string(),
        "later-tenant-profile"
    );
}

#[derive(Debug, Default)]
struct TestEnvOptions {
    host_inband_segments_in_different_vpcs: bool,
}

fn stable_host_id(snapshot: &ManagedHostStateSnapshot) -> StableHostMachineId {
    snapshot
        .host_snapshot
        .id
        .try_into()
        .expect("ingested fixture host should have a stable ID")
}

/// Create a test_env for tests in this file, with:
/// - An admin network
/// - A DPU underlay network segment
/// - 2 tenant overlay networks
/// - 2 tenant HostInband networks
/// - 2 VPC's
async fn create_test_env_for_instance_allocation(
    pool: sqlx::PgPool,
    options: Option<TestEnvOptions>,
) -> TestEnv {
    let options = options.unwrap_or_default();
    let site_prefixes = vec![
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
        IpNetwork::new(
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2.network(),
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2.prefix(),
        )
        .unwrap(),
        IpNetwork::new(
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_3.network(),
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_3.prefix(),
        )
        .unwrap(),
        IpNetwork::new(
            FIXTURE_UNDERLAY_NETWORK_SEGMENT_GATEWAY.network(),
            FIXTURE_UNDERLAY_NETWORK_SEGMENT_GATEWAY.prefix(),
        )
        .unwrap(),
        IpNetwork::new(
            FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[0].network(),
            FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[0].prefix(),
        )
        .unwrap(),
        IpNetwork::new(
            FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[1].network(),
            FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[1].prefix(),
        )
        .unwrap(),
    ];

    let env = common::api_fixtures::create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            site_prefixes: Some(site_prefixes),
            create_network_segments: Some(false),
            ..Default::default()
        },
    )
    .await;

    let vpc_1 = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .metadata(Metadata {
                    name: "test vpc 1".to_string(),
                    ..Default::default()
                })
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();

    let vpc_2 = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .metadata(Metadata {
                    name: "test vpc 2".to_string(),
                    ..Default::default()
                })
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();

    // Create Flat VPCs for zero-DPU allocation. In the normal path the
    // HostInband segments are unbound and the instance address carries the
    // logical VPC. The "different VPCs" variant deliberately binds segments
    // to conflicting VPCs so allocation is rejected.
    let flat_vpc_1_id =
        common::api_fixtures::network_segment::create_default_flat_vpc(&env.api, "test flat vpc 1")
            .await;
    let flat_vpc_2_id =
        common::api_fixtures::network_segment::create_default_flat_vpc(&env.api, "test flat vpc 2")
            .await;

    create_underlay_network_segment(&env.api).await;
    create_admin_network_segment(&env.api).await;

    create_tenant_network_segment(
        &env.api,
        vpc_1.id,
        FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[0],
        "TENANT",
        true,
    )
    .await;

    create_tenant_network_segment(
        &env.api,
        vpc_2.id,
        FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[1],
        "TENANT_2",
        true,
    )
    .await;

    create_host_inband_network_segment(
        &env.api,
        options
            .host_inband_segments_in_different_vpcs
            .then_some(flat_vpc_1_id),
    )
    .await;
    // Second HostInband segment is normally unbound too, or bound to a
    // different Flat VPC if the test wants to assert allocation rejection.
    create_network_segment(
        &env.api,
        "HOST_INBAND_2",
        &format!(
            "{}/{}",
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2.network(),
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2.prefix()
        ),
        &FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2
            .ip()
            .to_string(),
        forge::NetworkSegmentType::HostInband,
        options
            .host_inband_segments_in_different_vpcs
            .then_some(flat_vpc_2_id),
        true,
    )
    .await;

    // Get the tenant segment into ready state
    env.run_network_segment_controller_iteration().await;
    env.run_network_segment_controller_iteration().await;

    env
}

async fn vpc_id_by_name(env: &TestEnv, name: &str) -> VpcId {
    let vpcs = db::vpc::find_by_name(&env.pool, name).await.unwrap();
    assert_eq!(vpcs.len(), 1, "expected exactly one VPC named {name}");
    vpcs[0].id
}

async fn default_flat_vpc_id(env: &TestEnv) -> VpcId {
    vpc_id_by_name(env, "test flat vpc 1").await
}

#[crate::sqlx_test]
async fn test_allocate_instance_rejects_interface_anycast_prefix_outside_vpc_profile(
    pool: sqlx::PgPool,
) {
    let profile_type = "ANYCAST_ALLOC_TEST";
    let tenant_org = "anycast-alloc-test";

    // Configure the operator-owned VPC profile with one allowed anycast prefix.
    let env = common::api_fixtures::create_test_env_with_overrides(
        pool,
        TestEnvOverrides::default().with_fnn_config(Some(FnnConfig {
            admin_vpc: None,
            common_internal_route_target: None,
            additional_route_target_imports: vec![],
            routing_profiles: HashMap::from([(
                profile_type.to_string(),
                FnnRoutingProfileConfig {
                    internal: Some(true),
                    access_tier: Some(0),
                    allowed_anycast_prefixes: Some(vec![PrefixFilterPolicyEntry {
                        prefix: "192.0.2.0/24".parse().unwrap(),
                    }]),
                    ..Default::default()
                },
            )]),
            use_vpc_vrf_loopback: false,
        })),
    )
    .await;

    // Create a tenant and FNN VPC that use that routing profile.
    env.api
        .create_tenant(tonic::Request::new(forge::CreateTenantRequest {
            organization_id: tenant_org.to_string(),
            routing_profile_type: Some(profile_type.to_string()),
            metadata: Some(forge::Metadata {
                name: tenant_org.to_string(),
                description: "".to_string(),
                labels: vec![],
            }),
        }))
        .await
        .unwrap();
    let segment_id = env
        .create_vpc_and_tenant_segment_with_vpc_details(
            VpcCreationRequest::builder(tenant_org)
                .metadata(Metadata {
                    name: "anycast allocation vpc".to_string(),
                    ..Default::default()
                })
                .network_virtualization_type(forge::VpcVirtualizationType::Fnn as i32)
                .routing_profile_type(profile_type.to_string())
                .rpc(),
        )
        .await;

    // Request an interface anycast prefix outside the owning VPC profile.
    let mut network_config =
        common::api_fixtures::instance::single_interface_network_config(segment_id);
    network_config.interfaces[0].routing_profile = Some(forge::InstanceInterfaceRoutingProfile {
        allowed_anycast_prefixes: vec![forge::PrefixFilterPolicyEntry {
            prefix: "198.51.100.0/24".to_string(),
        }],
    });

    // Allocate the instance and verify invalid tenant input is rejected before persistence.
    let mh = api_fixtures::create_managed_host(&env).await;
    let err = env
        .api
        .allocate_instance(tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(mh.host().id),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: tenant_org.to_string(),
                    tenant_keyset_ids: vec![],
                    hostname: None,
                }),
                os: Some(common::api_fixtures::instance::default_os_config()),
                network: Some(network_config),
                infiniband: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }))
        .await
        .expect_err("interface anycast prefix outside VPC profile should be rejected");

    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message()
            .contains("routing_profile.allowed_anycast_prefixes")
    );
}

/// Zero-DPU instance allocation that supplies explicit interfaces (instead
/// of `auto: true`) must be rejected. The requirement on zero-DPU hosts is
/// to send auto:true with empty interfaces, and we populate them. There's
/// no supported path for a tenant to configure interfaces on their own.
#[crate::sqlx_test]
async fn test_zero_dpu_instance_allocation_rejects_explicit_interfaces(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let config = ManagedHostConfig::zero_dpu();

    // Ingest zero DPU host
    let zero_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;

    let host_inband_segment = db::network_segment::find_by_name(&env.pool, "HOST_INBAND").await?;

    // Allocate an instance by explicitly specifying an interface that is on the HOST_INBAND network
    let instance = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                network_security_group_id: None,
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![forge::InstanceInterfaceConfig {
                        function_type: forge::InterfaceFunctionType::Physical as i32,
                        network_segment_id: Some(host_inband_segment.id),
                        network_details: None,
                        device: None,
                        device_instance: 0u32,
                        virtual_function_id: None,
                        ip_address: None,
                        ipv6_interface_config: None,
                        routing_profile: None,
                    }],
                    #[allow(deprecated)]
                    auto: false,
                    auto_config: None,
                }),
                infiniband: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    let err = instance.expect_err("zero-DPU allocation without auto: true must be rejected");
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "got: {err}");
    assert!(
        err.message().contains("auto"),
        "error should mention auto, got: {}",
        err.message()
    );
    Ok(())
}

/// The `auto: true` path: a zero-DPU host with one HostInband segment, allocated
/// with empty interfaces and `auto: true`. NICo resolves the segment from the
/// host snapshot and stores the resolved interface internally. What the caller
/// sees on the wire is stripped back to `{ auto: true, vpc_id, interfaces: [] }`,
/// while `instance.status.network.interfaces` reflects the resolved details.
/// Reusing the host's address leaves HostInband capacity unchanged.
#[crate::sqlx_test]
async fn test_zero_dpu_instance_allocation_auto(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let config = ManagedHostConfig::zero_dpu();
    let host_mac = config.non_dpu_macs[0];

    // Ingest zero DPU host
    let zero_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;
    let flat_vpc_id = default_flat_vpc_id(&env).await;

    let host_inband_segment = db::network_segment::find_by_name(&env.pool, "HOST_INBAND").await?;

    // Add a /64, but leave SLAAC EUI-64 inference off. Repeated
    // Information-Requests should still return host metadata without adding an
    // address that zero-DPU instance allocation can copy.
    sqlx::query(
        "INSERT INTO network_prefixes (segment_id, prefix, num_reserved)
         VALUES ($1, $2::cidr, 0)",
    )
    .bind(host_inband_segment.id)
    .bind("2001:db8:75::/64")
    .execute(&pool)
    .await?;
    let request = || {
        DhcpDiscovery::builder(host_mac, "2001:db8:75::1")
            .address_family(forge::AddressFamily::V6 as i32)
            .message_kind(forge::MessageKind::V6InfoRequest as i32)
            .duid(vec![0x01])
            .tonic_request()
    };
    for _ in 0..2 {
        let response = env.api.discover_dhcp(request()).await?.into_inner();
        assert_eq!(response.address, "");
        assert_eq!(response.prefix, "");
    }

    let interfaces = db::machine_interface::find_by_mac_address(&env.pool, host_mac).await?;
    assert_eq!(interfaces.len(), 1);
    assert_eq!(interfaces[0].addresses.len(), 1);
    assert!(interfaces[0].addresses[0].is_ipv4());

    let host_inband_prefix = host_inband_segment
        .prefixes
        .iter()
        .find(|prefix| prefix.prefix.is_ipv4())
        .expect("HostInband segment should have an IPv4 prefix");
    let count_request = || {
        tonic::Request::new(forge::NetworkSegmentsByIdsRequest {
            network_segments_ids: vec![host_inband_segment.id],
            include_history: false,
            include_num_free_ips: true,
        })
    };
    let segments = env
        .api
        .find_network_segments_by_ids(count_request())
        .await?
        .into_inner()
        .network_segments;
    assert_eq!(segments.len(), 1);
    let prefix = segments[0]
        .config
        .as_ref()
        .unwrap()
        .prefixes
        .iter()
        .find(|prefix| prefix.id == Some(host_inband_prefix.id))
        .expect("HostInband prefix should be returned");
    // The /24 excludes .0 through .2, the broadcast address, and one host lease.
    let free_before = (prefix.free_ip_count, prefix.free_ip_count_v2);
    assert_eq!(free_before, (251, Some(251)));

    let allocation_request = || {
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                network_security_group_id: None,
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![],
                    #[allow(deprecated)]
                    auto: true,
                    auto_config: Some(forge::InstanceNetworkAutoConfig {
                        vpc_id: Some(flat_vpc_id),
                    }),
                }),
                infiniband: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        })
    };

    // Keep the interface on the HostInband segment, but give it an address
    // outside every configured prefix.
    let update_address =
        "UPDATE machine_interface_addresses SET address = $1 WHERE interface_id = $2";
    let changed = sqlx::query(update_address)
        .bind(std::net::IpAddr::from([192, 0, 2, 3]))
        .bind(interfaces[0].id)
        .execute(&pool)
        .await?;
    assert_eq!(changed.rows_affected(), 1);

    let reported = env.find_machine(&zero_dpu_host.host_snapshot.id).await;
    let restrictions = reported[0]
        .status
        .as_ref()
        .unwrap()
        .instance_network_restrictions
        .as_ref()
        .unwrap();
    assert_eq!(
        restrictions.network_segment_ids,
        vec![host_inband_segment.id]
    );
    // The address change does not alter the host's segment or VPC binding.
    assert_eq!(
        restrictions.vpc_binding(),
        forge::HostVpcBindingType::VpcBindingAny
    );
    assert!(restrictions.bound_vpc_ids.is_empty());

    let error = crate::handlers::instance::allocate(env.api.as_ref(), allocation_request())
        .await
        .expect_err("no matching HostInband address must prevent instance allocation");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        error.message(),
        format!(
            "machine {} has no interface address in any prefix of HostInband network segment {}",
            stable_host_id(&zero_dpu_host),
            host_inband_segment.id,
        )
    );

    sqlx::query(update_address)
        .bind(interfaces[0].addresses[0])
        .bind(interfaces[0].id)
        .execute(&pool)
        .await?;

    // A second data NIC on the same segment must not become a second
    // auto-configured interface or be misreported as an unknown segment.
    let duplicate_interface_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO machine_interfaces (
            machine_id, segment_id, mac_address, primary_interface, hostname,
            association_type, interface_type)
         VALUES ($1, $2, '02:00:00:10:25:00', false, 'duplicate-inband', 'Machine', 'Data')
         RETURNING id",
    )
    .bind(zero_dpu_host.host_snapshot.id)
    .bind(host_inband_segment.id)
    .fetch_one(&pool)
    .await?;

    let segments = db::instance_network_config::batch_get_inband_segments_by_machine_ids(
        &pool,
        &[zero_dpu_host.host_snapshot.id],
    )
    .await?;
    assert_eq!(
        segments[&zero_dpu_host.host_snapshot.id],
        vec![host_inband_segment.id],
    );

    let error = crate::handlers::instance::allocate(env.api.as_ref(), allocation_request())
        .await
        .expect_err("two host NICs on one segment have ambiguous MAC/IP ownership");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert!(
        error.message().contains("multiple host interfaces"),
        "{error}"
    );
    assert!(
        error
            .message()
            .contains(&host_inband_segment.id.to_string()),
        "{error}"
    );
    assert!(
        error
            .message()
            .contains(&zero_dpu_host.host_snapshot.id.to_string()),
        "{error}"
    );
    let instance_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM instances WHERE machine_id = $1")
            .bind(zero_dpu_host.host_snapshot.id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(instance_count, 0, "failed allocation must roll back");

    sqlx::query("DELETE FROM machine_interfaces WHERE id = $1")
        .bind(duplicate_interface_id)
        .execute(&pool)
        .await?;

    // Enroll this otherwise immediately Ready allocation before the controller picks it up.
    let mut config = (*env.config).clone();
    config.firmware_global.nic_firmware_updates_enabled = true;
    let firmware_api = crate::test_support::builder::TestApiBuilder::new(
        env.pool.clone(),
        env.common_pools.clone(),
        env.api.work_lock_manager_handle.clone(),
    )
    .with_runtime_config(std::sync::Arc::new(config))
    .build();
    set_tenant_nic_firmware_profile(&env, Some("host-inband-tenant")).await;
    let instance = firmware_api
        .allocate_instance(allocation_request())
        .await
        .expect("zero-DPU instance allocation with auto: true should succeed")
        .into_inner();
    let instance_id = instance.id.expect("allocated instance should have an id");

    let rpc_machine: forge::Machine = env
        .find_machine(&zero_dpu_host.host_snapshot.id)
        .await
        .remove(0);

    let instance_network_restrictions = rpc_machine
        .status
        .as_ref()
        .unwrap()
        .instance_network_restrictions
        .clone()
        .unwrap();
    assert_eq!(
        instance_network_restrictions.network_segment_membership_type,
        forge::InstanceNetworkSegmentMembershipType::Static as i32,
        "Machine that was just ingested should have a static network membership type in its instance network restrictions, since it has zero DPUs",
    );
    assert_eq!(
        instance_network_restrictions.network_segment_ids,
        vec![host_inband_segment.id],
        "Machine that was just ingested should have instance network restrictions listing its network segment ID's",
    );
    assert_eq!(
        instance_network_restrictions.vpc_binding(),
        forge::HostVpcBindingType::VpcBindingAny,
    );
    assert!(instance_network_restrictions.bound_vpc_ids.is_empty());

    // The operator manages the network, so only the enrolled firmware check keeps
    // the tenant in Provisioning while the host is still Ready.
    let host = db::machine::find_one(&pool, &zero_dpu_host.host_snapshot.id, Default::default())
        .await?
        .unwrap();
    assert_eq!(host.state.value, ManagedHostState::Ready);
    let tenant_status = instance
        .status
        .as_ref()
        .and_then(|status| status.tenant.as_ref())
        .expect("allocated instance should include tenant status");
    assert_eq!(
        forge::TenantState::try_from(tenant_status.state).unwrap(),
        forge::TenantState::Provisioning
    );

    // On the wire: `auto: true` with empty interfaces. The resolved
    // interface lives in status, not config, which takes place as
    // part of `into_external_view()`.
    let network = instance.config.unwrap().network.unwrap();
    #[allow(deprecated)]
    let auto = network.auto;
    assert!(auto, "auto must round-trip back to the caller as true");
    assert_eq!(
        network.auto_config.as_ref().unwrap().vpc_id,
        Some(flat_vpc_id)
    );
    assert!(
        network.interfaces.is_empty(),
        "external view of an auto config must have empty interfaces, got: {:?}",
        network.interfaces
    );

    let status_interfaces = instance.status.unwrap().network.unwrap().interfaces;
    assert_eq!(
        status_interfaces.len(),
        1,
        "status should reflect one resolved interface for the single HostInband segment"
    );
    assert_eq!(status_interfaces[0].vpc_id, Some(flat_vpc_id));

    let addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
        &env.pool,
        &instance_id,
        &host_inband_segment.id,
    )
    .await?;
    let [address] = addresses.as_slice() else {
        panic!("zero-DPU allocation should persist one instance address")
    };
    assert_eq!(address.vpc_id, flat_vpc_id);
    assert!(address.address.is_ipv4());
    assert_eq!(address.prefix, host_inband_prefix.prefix);

    // The stored prefix describes the host's subnet. Allocating the instance
    // reuses its host lease and does not consume the rest of the subnet.
    let segments = env
        .api
        .find_network_segments_by_ids(count_request())
        .await?
        .into_inner()
        .network_segments;
    assert_eq!(segments.len(), 1);
    let prefix = segments[0]
        .config
        .as_ref()
        .unwrap()
        .prefixes
        .iter()
        .find(|prefix| prefix.id == Some(host_inband_prefix.id))
        .expect("HostInband prefix should be returned");
    assert_eq!((prefix.free_ip_count, prefix.free_ip_count_v2), free_before);

    env.run_network_segment_controller_iteration().await;
    assert!(
        env.test_meter
            .formatted_metrics("carbide_available_ips_count")
            .contains(&format!(
                "{{fresh=\"true\",name=\"HOST_INBAND\",prefix=\"{}\",type=\"host_inband\"}} 251",
                host_inband_prefix.prefix
            ))
    );
    Ok(())
}

/// Verifies a zero-DPU network update releases a VPC-bound HostInband
/// interface without trying to resolve nonexistent DPU loopback membership.
/// This matters because ordinary address cleanup must still complete for hosts
/// whose static networking has no DPU owner.
#[crate::sqlx_test]
async fn test_zero_dpu_network_update_releases_vpc_bound_host_interface(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Allocate the zero-DPU host through automatic network configuration, where
    // machine selection and VPC choice drive cleanup and remaining fields
    // satisfy the allocation contract.
    let env = create_test_env_for_instance_allocation(pool, None).await;
    let zero_dpu_host =
        api_fixtures::site_explorer::new_host(&env, ManagedHostConfig::zero_dpu()).await?;
    let flat_vpc_id = default_flat_vpc_id(&env).await;
    let host_inband_segment = db::network_segment::find_by_name(&env.pool, "HOST_INBAND").await?;
    let instance = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)), // Selects the host with no DPU owner.
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![],
                    #[allow(deprecated)]
                    auto: true, // Resolves host networking instead of accepting explicit interfaces.
                    auto_config: Some(forge::InstanceNetworkAutoConfig {
                        vpc_id: Some(flat_vpc_id), // Makes the resolved interface VPC-bound.
                    }),
                }),
                ..Default::default()
            }),
            instance_id: None,
            metadata: Some(Metadata {
                name: "zero-dpu-vpc-bound-release".to_string(),
                description: "tests/instance_allocate".to_string(),
                labels: vec![],
            }),
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await?
    .into_inner();
    let instance_id = instance.id.expect("allocated instance has an ID");
    // Without firmware enrollment, this same operator-managed network is Ready at allocation.
    let status = instance.status.as_ref().unwrap();
    assert_eq!(
        status.tenant.as_ref().unwrap().state(),
        forge::TenantState::Ready
    );

    // Bind the selected HostInband segment after allocation so cleanup resolves
    // VPC ownership without requiring a primary DPU.
    env.api
        .attach_network_segment_to_vpc(tonic::Request::new(
            forge::AttachNetworkSegmentToVpcRequest {
                network_segment_id: Some(host_inband_segment.id),
                vpc_id: Some(flat_vpc_id),
                allow_replace: false,
            },
        ))
        .await?;

    // Finish initial assignment before staging the update so the test exercises
    // network-update cleanup rather than provisioning.
    env.run_machine_state_controller_iteration_until_state_matches(
        &zero_dpu_host.host_snapshot.id,
        10,
        ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        },
    )
    .await;

    // Load the persisted internal config, whose resolved interface and address
    // are hidden by the external auto-network view.
    let mut txn = env.db_txn().await;
    let stored = db::instance::find_by_id(txn.as_mut(), instance_id)
        .await?
        .expect("allocated instance remains stored");
    let old_network = stored.config.network.clone();
    let [old_interface] = old_network.interfaces.as_slice() else {
        panic!("zero-DPU cleanup should start with one resolved interface")
    };
    let (network_prefix_id, expected_address) = old_interface
        .ip_addrs
        .iter()
        .exactly_one()
        .expect("the resolved HostInband interface should own one address");
    let expected_prefix = old_interface
        .interface_prefixes
        .get(network_prefix_id)
        .copied()
        .expect("the resolved address should have a normalized prefix");

    // Prove this update starts with the exact normalized address it must remove.
    let normalized_addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
        txn.as_mut(),
        &instance_id,
        &host_inband_segment.id,
    )
    .await?;
    let [normalized_address] = normalized_addresses.as_slice() else {
        panic!("zero-DPU cleanup should start with one normalized address")
    };
    assert_eq!(
        (
            normalized_address.instance_id,
            normalized_address.segment_id,
            normalized_address.vpc_id,
            normalized_address.address,
            normalized_address.prefix,
        ),
        (
            instance_id,
            host_inband_segment.id,
            flat_vpc_id,
            *expected_address,
            expected_prefix,
        ),
    );

    // Stage removal in the same transaction that proved its cleanup precondition.
    let mut new_network = old_network.clone();
    new_network.interfaces.clear();
    db::instance::trigger_update_network_config_request(
        &instance_id,
        &old_network,
        &new_network,
        &mut txn,
    )
    .await?;
    txn.commit().await?;

    // Advance through promotion, then execute the resource-release iteration.
    let release_old_resources = ManagedHostState::Assigned {
        instance_state: InstanceState::NetworkConfigUpdate {
            network_config_update_state: NetworkConfigUpdateState::ReleaseOldResources,
        },
    };
    env.run_machine_state_controller_iteration_until_state_matches(
        &zero_dpu_host.host_snapshot.id,
        4,
        release_old_resources,
    )
    .await;
    env.run_machine_state_controller_iteration().await;

    // Reload every persisted owner to prove cleanup completed instead of
    // retrying forever at DPU membership resolution.
    let stored = db::instance::find_by_id(&env.pool, instance_id)
        .await?
        .expect("updated instance remains stored");
    assert!(stored.update_network_config_request.is_none());
    assert!(stored.config.network.interfaces.is_empty());
    let mut txn = env.db_txn().await;
    assert!(
        db::instance_address::find_all_by_instance_id_and_segment_id(
            txn.as_mut(),
            &instance_id,
            &host_inband_segment.id,
        )
        .await?
        .is_empty()
    );
    assert!(matches!(
        db::managed_host::load_snapshot(
            txn.as_mut(),
            &zero_dpu_host.host_snapshot.id,
            Default::default(),
        )
        .await?
        .expect("zero-DPU host remains stored")
        .managed_state,
        ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        }
    ));

    Ok(())
}

#[crate::sqlx_test]
async fn test_zero_dpu_auto_update_rejects_host_inband_segment_bound_to_different_vpc(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let zero_dpu_host =
        api_fixtures::site_explorer::new_host(&env, ManagedHostConfig::zero_dpu()).await?;
    let flat_vpc_id = default_flat_vpc_id(&env).await;

    let host_inband_segment = db::network_segment::find_by_name(&env.pool, "HOST_INBAND").await?;

    let instance = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                network_security_group_id: None,
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![],
                    #[allow(deprecated)]
                    auto: true,
                    auto_config: Some(forge::InstanceNetworkAutoConfig {
                        vpc_id: Some(flat_vpc_id),
                    }),
                }),
                infiniband: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: Some(Metadata {
                name: "zero-dpu-auto-update".to_string(),
                ..Default::default()
            }),
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await
    .expect("initial zero-DPU auto allocation should succeed")
    .into_inner();

    let conflicting_vpc_id = vpc_id_by_name(&env, "test flat vpc 2").await;
    env.api
        .attach_network_segment_to_vpc(tonic::Request::new(
            forge::AttachNetworkSegmentToVpcRequest {
                network_segment_id: Some(host_inband_segment.id),
                vpc_id: Some(conflicting_vpc_id),
                allow_replace: false,
            },
        ))
        .await
        .expect("operator should be able to bind the HostInband segment after allocation");

    let reported = env.find_machine(&zero_dpu_host.host_snapshot.id).await;
    let restrictions = reported[0]
        .status
        .as_ref()
        .unwrap()
        .instance_network_restrictions
        .as_ref()
        .unwrap();
    assert_eq!(
        restrictions.vpc_binding(),
        forge::HostVpcBindingType::VpcBindingBound
    );
    assert_eq!(restrictions.bound_vpc_ids, vec![conflicting_vpc_id]);

    let result = env
        .api
        .update_instance_config(tonic::Request::new(forge::InstanceConfigUpdateRequest {
            instance_id: instance.id,
            if_version_match: None,
            config: instance.config,
            metadata: instance.metadata,
        }))
        .await;

    let err = result
        .expect_err("auto-network update must reject HostInband segments bound to a different VPC");
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert!(
        err.message()
            .contains("shared flat segments must be left unbound"),
        "unexpected error message: {}",
        err.message()
    );

    Ok(())
}

/// Zero-DPU instance allocation without `auto: true` (and without any network
/// config at all) is the previous "send nothing" path, which was mainly because
/// it worked, not because it was decided to be that way. Lets make sure it
/// doesn't work anymore by accident.
#[crate::sqlx_test]
async fn test_zero_dpu_instance_allocation_rejects_missing_auto(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let config = ManagedHostConfig::zero_dpu();

    let zero_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;

    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: None,
                infiniband: None,
                nvlink: None,
                spxconfig: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    let err = result
        .expect_err("zero-DPU allocation with no network config (no auto signal) must be rejected");
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "got: {err}");
    Ok(())
}

/// `auto: true` on a zero-DPU host also needs a logical Flat VPC ID. The
/// HostInband segment may be unbound, so the instance address needs this
/// request-level VPC to preserve tenant intent.
#[crate::sqlx_test]
async fn test_zero_dpu_instance_allocation_rejects_missing_vpc_id(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let config = ManagedHostConfig::zero_dpu();

    let zero_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;

    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![],
                    #[allow(deprecated)]
                    auto: true,
                    auto_config: Some(forge::InstanceNetworkAutoConfig { vpc_id: None }),
                }),
                infiniband: None,
                nvlink: None,
                spxconfig: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    let err = result.expect_err("zero-DPU auto allocation without VPC ID must be rejected");
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "got: {err}");
    assert!(
        err.message().contains("vpc_id"),
        "error should mention vpc_id, got: {}",
        err.message()
    );
    Ok(())
}

#[crate::sqlx_test]
async fn test_zero_dpu_instance_allocation_rejects_non_flat_vpc_id(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let config = ManagedHostConfig::zero_dpu();

    let zero_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;
    let etv_vpc_id = vpc_id_by_name(&env, "test vpc 1").await;

    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![],
                    #[allow(deprecated)]
                    auto: true,
                    auto_config: Some(forge::InstanceNetworkAutoConfig {
                        vpc_id: Some(etv_vpc_id),
                    }),
                }),
                infiniband: None,
                nvlink: None,
                spxconfig: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    let err = result.expect_err("zero-DPU auto allocation into non-Flat VPC must be rejected");
    assert_eq!(err.code(), tonic::Code::FailedPrecondition, "got: {err}");
    assert!(
        err.message().contains("flat"),
        "error should mention Flat VPC requirement, got: {}",
        err.message()
    );
    Ok(())
}

#[crate::sqlx_test]
async fn test_infrastructure_workload_allocation_is_rejected(pool: sqlx::PgPool) {
    let env = api_fixtures::create_test_env(pool).await;
    let tenant_segment = env.create_vpc_and_tenant_segment().await;
    let vpc_id = db::vpc::find_by_segment(&env.pool, tenant_segment)
        .await
        .unwrap()
        .unwrap()
        .id;
    let host = api_fixtures::create_managed_host(&env).await;

    for (segment_type, gateway) in [
        (
            forge::NetworkSegmentType::Admin,
            FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[1],
        ),
        (
            forge::NetworkSegmentType::Underlay,
            FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[2],
        ),
    ] {
        // Ready, VPC-bound targets isolate workload admission from the existing
        // parent checks. Dedicated prefixes have no physical address owners.
        let segment_id = create_network_segment(
            &env.api,
            &format!("unsupported workload {segment_type:?}"),
            &format!("{}/{}", gateway.network(), gateway.prefix()),
            &gateway.ip().to_string(),
            segment_type,
            Some(vpc_id),
            false,
        )
        .await;
        env.run_network_segment_controller_iteration().await;
        env.run_network_segment_controller_iteration().await;
        let error = env
            .api
            .allocate_instance(tonic::Request::new(forge::InstanceAllocationRequest {
                machine_id: Some(host.host().id),
                config: Some(forge::InstanceConfig {
                    tenant: Some(default_tenant_config()),
                    os: Some(default_os_config()),
                    network: Some(single_interface_network_config(segment_id)),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .expect_err("infrastructure workload allocation must fail");
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert!(
            error.message().contains(&format!(
                "network segment {segment_id} has type {segment_type:?}"
            )),
            "{error}"
        );
        assert!(
            db::instance::find_id_by_machine_id(&env.pool, &host.host().id.into())
                .await
                .unwrap()
                .is_none()
        );
        let address_counts: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM instance_addresses WHERE segment_id = $1),
                    (SELECT count(*) FROM machine_interface_addresses a
                     JOIN machine_interfaces i ON i.id = a.interface_id WHERE i.segment_id = $1)",
        )
        .bind(segment_id)
        .fetch_one(&env.pool)
        .await
        .unwrap();
        assert_eq!(address_counts, (0, 0));
        assert_eq!(
            db::vpc::find_by_segment(&env.pool, segment_id)
                .await
                .unwrap()
                .unwrap()
                .id,
            vpc_id
        );
    }
}

#[crate::sqlx_test]
async fn test_reject_single_dpu_instance_allocation_no_network_config(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;

    // Create single DPU host
    let single_dpu_host =
        api_fixtures::site_explorer::new_host(&env, ManagedHostConfig::default()).await?;

    // Create an instance on a host with DPUs, without specifying a network config, which is not allowed
    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&single_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: None,
                infiniband: None,
                nvlink: None,
                spxconfig: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    match result {
        Err(e) if e.code() == tonic::Code::InvalidArgument => {}
        _ => panic!(
            "Creating an instance on a dpu host without specifying a network segment should throw an error, got {result:?}"
        ),
    };

    Ok(())
}

#[crate::sqlx_test]
async fn test_reject_single_dpu_instance_allocation_host_inband_network_config(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;

    // Create single DPU host
    let single_dpu_host =
        api_fixtures::site_explorer::new_host(&env, ManagedHostConfig::default()).await?;

    let host_inband_segment = db::network_segment::find_by_name(&env.pool, "HOST_INBAND").await?;

    // Create an instance on a host with DPUs, but try to configure it on a host_inband network,
    // which is not allowed
    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&single_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![forge::InstanceInterfaceConfig {
                        function_type: forge::InterfaceFunctionType::Physical as i32,
                        network_segment_id: Some(host_inband_segment.id),
                        network_details: None,
                        device: None,
                        device_instance: 0u32,
                        virtual_function_id: None,
                        ip_address: None,
                        ipv6_interface_config: None,
                        routing_profile: None,
                    }],
                    #[allow(deprecated)]
                    auto: false,
                    auto_config: None,
                }),
                network_security_group_id: None,
                dpu_extension_services: None,
                infiniband: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    match result {
        // The rejection can come from two distinct gates:
        //   - InvalidArgument from segment-type rules
        //   - FailedPrecondition from the DPU-host-vs-Flat-VPC gate
        // Both are valid rejections of "DPU host instance referencing a
        // HostInband segment"; the test only cares that allocation fails.
        Err(e)
            if matches!(
                e.code(),
                tonic::Code::InvalidArgument | tonic::Code::FailedPrecondition
            ) => {}
        _ => panic!(
            "Creating an instance on a dpu host while specifying a host_inband network segment should throw an error, got {result:?}"
        ),
    };

    Ok(())
}

/// Make sure that if a host exists in two different network segments each with different VPC ID's,
/// we don't allow instance allocation.
#[crate::sqlx_test]
async fn test_reject_zero_dpu_instance_allocation_multiple_vpcs(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(
        pool.clone(),
        Some(TestEnvOptions {
            host_inband_segments_in_different_vpcs: true,
        }),
    )
    .await;

    let config = ManagedHostConfig {
        dpus: vec![],
        non_dpu_macs: vec![
            HOST_NON_DPU_MAC_ADDRESS_POOL.allocate(),
            HOST_NON_DPU_MAC_ADDRESS_POOL.allocate(),
        ],
        ..ManagedHostConfig::default()
    };

    // Ingest zero DPU host
    let zero_dpu_host = api_fixtures::site_explorer::new_mock_host(&env, config)
        .await?
        .discover_dhcp_host_secondary_iface(
            1,
            FIXTURE_HOST_INBAND_NETWORK_SEGMENT_GATEWAY_2
                .ip()
                .to_string(),
            |dhcp_result, _| {
                assert!(
                    dhcp_result.is_ok(),
                    "DHCP failed on second interface: {dhcp_result:?}"
                );
                Ok(())
            },
        )
        .await?
        .finish(|mock| async move {
            let machine_id = mock.discovered_machine_id().unwrap();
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

    let host_snapshot_rpc = env
        .find_machine(&zero_dpu_host.host_snapshot.id)
        .await
        .remove(0);

    let host_inband_segment = db::network_segment::find_by_name(&env.pool, "HOST_INBAND").await?;
    let host_inband_2_segment =
        db::network_segment::find_by_name(&env.pool, "HOST_INBAND_2").await?;

    let instance_network_restrictions = host_snapshot_rpc
        .status
        .as_ref()
        .unwrap()
        .instance_network_restrictions
        .clone()
        .unwrap();
    assert_eq!(
        instance_network_restrictions.network_segment_membership_type,
        forge::InstanceNetworkSegmentMembershipType::Static as i32,
        "Instance network segment membership should be Static since the host has zero DPUs"
    );
    assert_eq!(
        instance_network_restrictions.network_segment_ids.len(),
        2,
        "Instance network segment restrictions should show both network segment ID's"
    );
    assert!(
        instance_network_restrictions
            .network_segment_ids
            .iter()
            .contains(&host_inband_segment.id),
        "Machine that was just ingested should have instance network restrictions showing host_inband_segment {}",
        host_inband_segment.id,
    );
    assert!(
        instance_network_restrictions
            .network_segment_ids
            .iter()
            .contains(&host_inband_2_segment.id),
        "Machine that was just ingested should have instance network restrictions showing host_inband_2_segment {}",
        host_inband_2_segment.id,
    );
    let flat_vpc_id = default_flat_vpc_id(&env).await;
    assert_eq!(
        instance_network_restrictions.vpc_binding(),
        forge::HostVpcBindingType::VpcBindingBound,
    );
    let mut expected_vpc_ids = vec![flat_vpc_id, vpc_id_by_name(&env, "test flat vpc 2").await];
    expected_vpc_ids.sort_unstable();
    let mut bound_vpc_ids = instance_network_restrictions.bound_vpc_ids;
    bound_vpc_ids.sort_unstable();
    assert_eq!(bound_vpc_ids, expected_vpc_ids);

    // Allocate an auto-networked instance into the first Flat VPC. The second
    // HostInband segment is deliberately bound to a different Flat VPC, so
    // the shared-segment allocation path must reject the conflict.
    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                network_security_group_id: None,
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![],
                    #[allow(deprecated)]
                    auto: true,
                    auto_config: Some(forge::InstanceNetworkAutoConfig {
                        vpc_id: Some(flat_vpc_id),
                    }),
                }),
                infiniband: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    match result {
        Err(e) if e.code() == tonic::Code::FailedPrecondition => {}
        _ => panic!(
            "Creating an instance on a zero-dpu host that is a member of multiple VPC's should fail, got {result:?}"
        ),
    }

    Ok(())
}

// Create a machine with a single DPU, and create an instance on that machine.
// Call GetManagedHostNetworkConfig and make sure instance metadata matches
// expected results.
#[crate::sqlx_test]
async fn test_single_dpu_instance_allocation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;

    // Create single DPU host
    let single_dpu_host =
        api_fixtures::site_explorer::new_host(&env, ManagedHostConfig::default()).await?;

    let tenant_segment = db::network_segment::find_by_name(&env.pool, "TENANT").await?;

    // Create an instance on a host with DPUs, without specifying a network config, which is not allowed
    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&single_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![forge::InstanceInterfaceConfig {
                        function_type: forge::InterfaceFunctionType::Physical as i32,
                        network_segment_id: Some(tenant_segment.id),
                        network_details: None,
                        device: None,
                        device_instance: 0,
                        virtual_function_id: Some(0),
                        ip_address: None,
                        ipv6_interface_config: None,
                        routing_profile: None,
                    }],
                    #[allow(deprecated)]
                    auto: false,
                    auto_config: None,
                }),
                infiniband: None,
                nvlink: None,
                spxconfig: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await
    .expect("Instance allocation with no network config should have been successful")
    .into_inner();

    let instid = result.id.unwrap();
    let mid = result.machine_id.unwrap();

    let mut machine = env
        .api
        .find_machines_by_ids(tonic::Request::new(rpc::forge::MachinesByIdsRequest {
            machine_ids: vec![mid.into()],
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner()
        .machines
        .remove(0);

    let dpu_machine_id = machine
        .status
        .as_mut()
        .unwrap()
        .associated_dpu_machine_ids
        .remove(0)
        .into();

    let response = env
        .api
        .get_managed_host_network_config(tonic::Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id,
        }))
        .await
        .unwrap();

    let resp = response.into_inner();

    let inst = resp.instance.unwrap();

    assert_eq!(inst.machine_id, Some(mid));
    assert_eq!(inst.id, Some(instid));

    Ok(())
}

/// Make sure we take care of setting the boot order for zero DPU hosts.
/// This test ingests a zero-DPU host and drives things forward. We record
/// each Redfish `is_boot_order_setup` call, and then then assert at least
/// one such call was made. If something happens, we'll dump all recorded
/// Redfish actions to provide some feedback about where the state machine
/// left off/got stuck.
#[crate::sqlx_test]
async fn test_zero_dpu_host_verifies_boot_order_during_platform_configuration(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;

    let timepoint = env.redfish_sim.timepoint();

    // Ingest zero-DPU host. site-explorer runs it through the machine state
    // controller, which hits HostInit -> HostPlatformConfiguration, where
    // `CheckHostConfig` lives.
    let config = ManagedHostConfig::zero_dpu();
    let zero_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;

    // Advance the state controller until the host converges on Ready.
    // `new_host` itself drives most of the transitions through HostInit
    // (including SetBootOrder to CheckBootOrder, where `is_boot_order_setup`
    // is called).
    env.run_machine_state_controller_iteration_until_state_matches(
        &zero_dpu_host.host_snapshot.id,
        10,
        ManagedHostState::Ready,
    )
    .await;

    let actions = env.redfish_sim.actions_since(&timepoint);
    let all_actions = actions.all_hosts();

    assert!(
        all_actions
            .iter()
            .any(|a| matches!(a, RedfishSimAction::IsBootOrderSetup { .. })),
        "Expected at least one Redfish is_boot_order_setup call during the zero DPU host HostPlatformConfiguration flow. host id: {}. Recorded actions: {:?}",
        zero_dpu_host.host_snapshot.id,
        all_actions,
    );

    Ok(())
}

/// a zero-DPU host has no DPU to handle overlay/tenant networking, so an
/// instance allocation request that puts a non-DPU (zero-DPU) host NIC
/// interface on a tenant (DPU-managed) segment must be rejected up front.
#[crate::sqlx_test]
async fn test_reject_zero_dpu_instance_with_tenant_network_segment(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let config = ManagedHostConfig::zero_dpu();

    let zero_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;

    let tenant_segment = db::network_segment::find_by_name(&env.pool, "TENANT").await?;

    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                network_security_group_id: None,
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![forge::InstanceInterfaceConfig {
                        function_type: forge::InterfaceFunctionType::Physical as i32,
                        network_segment_id: Some(tenant_segment.id),
                        network_details: None,
                        device: None,
                        device_instance: 0u32,
                        virtual_function_id: None,
                        ip_address: None,
                        ipv6_interface_config: None,
                        routing_profile: None,
                    }],
                    #[allow(deprecated)]
                    auto: false,
                    auto_config: None,
                }),
                infiniband: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    match result {
        Err(e) if e.code() == tonic::Code::InvalidArgument => {}
        _ => panic!(
            "Expected zero-DPU host to reject tenant-segment instance allocation (no DPU to manage overlay networking), got: {result:?}"
        ),
    };

    Ok(())
}

// Extension services run on the DPU agent; on a zero-DPU host there's no DPU
// to schedule them on, so the allocation should be rejected up front (rather
// than letting the instance get stuck reporting "Unknown" extension service
// status forever).
#[crate::sqlx_test]
async fn test_reject_zero_dpu_instance_with_extension_services(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let config = ManagedHostConfig::zero_dpu();

    let zero_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;

    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                network_security_group_id: None,
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: None,
                infiniband: None,
                dpu_extension_services: Some(forge::InstanceDpuExtensionServicesConfig {
                    service_configs: vec![forge::InstanceDpuExtensionServiceConfig {
                        service_id: "test-service".to_string(),
                        version: "1.0.0".to_string(),
                        service_vpc_ids: vec![],
                    }],
                }),
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    match result {
        Err(e) if e.code() == tonic::Code::InvalidArgument => {}
        _ => panic!(
            "Expected zero-DPU host to reject instance allocation with dpu_extension_services (no DPU to schedule them on), got: {result:?}"
        ),
    };

    Ok(())
}

/// `auto: true` combined with a non-empty `interfaces` list is structurally
/// invalid: auto is mutually exclusive with caller-supplied interfaces.
#[crate::sqlx_test]
async fn test_instance_allocation_rejects_auto_with_explicit_interfaces(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let vpc_id = create_default_flat_vpc(&env.api, "flat-vpc").await;
    let config = ManagedHostConfig::zero_dpu();

    let zero_dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;
    let host_inband_segment = db::network_segment::find_by_name(&env.pool, "HOST_INBAND").await?;

    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&zero_dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                network_security_group_id: None,
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![forge::InstanceInterfaceConfig {
                        function_type: forge::InterfaceFunctionType::Physical as i32,
                        network_segment_id: Some(host_inband_segment.id),
                        network_details: None,
                        device: None,
                        device_instance: 0u32,
                        virtual_function_id: None,
                        ip_address: None,
                        ipv6_interface_config: None,
                        routing_profile: None,
                    }],
                    #[allow(deprecated)]
                    auto: true,
                    auto_config: Some(forge::InstanceNetworkAutoConfig {
                        vpc_id: Some(vpc_id),
                    }),
                }),
                infiniband: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    let err = result.expect_err("auto: true + non-empty interfaces must be rejected");
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "got: {err}");
    assert!(
        err.message().contains("auto"),
        "error should mention auto, got: {}",
        err.message()
    );
    Ok(())
}

/// `auto: true` is rejected on a host that has DPUs. The auto-resolution path
/// is specifically for zero-DPU hosts; DPU-managed hosts are expected to
/// enumerate their tenant overlay interfaces explicitly.
#[crate::sqlx_test]
async fn test_instance_allocation_rejects_auto_on_dpu_host(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env_for_instance_allocation(pool.clone(), None).await;
    let vpc_id = create_default_flat_vpc(&env.api, "flat-vpc").await;
    // Default ManagedHostConfig has one DPU.
    let config = ManagedHostConfig::default().with_dpu_count(1);

    let dpu_host = api_fixtures::site_explorer::new_host(&env, config).await?;

    let result = crate::handlers::instance::allocate(
        env.api.as_ref(),
        tonic::Request::new(forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(&dpu_host)),
            instance_type_id: None,
            config: Some(forge::InstanceConfig {
                tenant: Some(forge::TenantConfig {
                    tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                    hostname: None,
                    tenant_keyset_ids: vec![],
                }),
                network_security_group_id: None,
                os: Some(forge::InstanceOperatingSystemConfig {
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                    user_data: None,
                    variant: Some(forge::instance_operating_system_config::Variant::Ipxe(
                        forge::InlineIpxe {
                            ipxe_script: "exit".to_string(),
                        },
                    )),
                }),
                network: Some(forge::InstanceNetworkConfig {
                    interfaces: vec![],
                    #[allow(deprecated)]
                    auto: true,
                    auto_config: Some(forge::InstanceNetworkAutoConfig {
                        vpc_id: Some(vpc_id),
                    }),
                }),
                infiniband: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: None,
            metadata: None,
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }),
    )
    .await;

    let err = result.expect_err("auto: true on a DPU host must be rejected");
    assert_eq!(err.code(), tonic::Code::InvalidArgument, "got: {err}");
    assert!(
        err.message().contains("DPU") || err.message().contains("zero-DPU"),
        "error should mention DPU semantics, got: {}",
        err.message()
    );
    Ok(())
}
