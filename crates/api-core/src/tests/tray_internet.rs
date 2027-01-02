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

use carbide_uuid::instance::InstanceId;
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::public_ip::PublicIpId;
use carbide_uuid::vpc::VpcId;
use rpc::common::{RouteTarget, RouteTargets};
use rpc::forge::forge_server::Forge;
use rpc::forge::{
    CreateTenantRequest, GwObjectState, ManagedHostNetworkConfigRequest,
    ManagedHostNetworkConfigResponse, MarkDpuFencedRequest, Metadata, PublicIpCreationRequest,
    PublicIpDeletionRequest, PublicIpMapping, PublicIpState, PublicIpsByIdsRequest,
    VpcChangeRoutingProfileRequest, VpcRoutingProfileOverrides, VpcUpdateRequest,
    VpcVirtualizationType,
};
use tonic::{Code, Request};

use crate::cfg::file::{PublicIpPlacement, TrayInternetConfig};
use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::common::api_fixtures::instance::single_interface_network_config_with_vfs;
use crate::tests::common::api_fixtures::tenant::create_fixture_tenant;
use crate::tests::common::api_fixtures::{
    GwReport, TestEnv, TestEnvOverrides, TestManagedHost, create_managed_host,
    create_test_env_with_overrides, get_config, network_configured_with_gw_report,
    run_public_ip_controller,
};
use crate::tests::common::rpc_builder::VpcCreationRequest;

const PEER_ASN: u32 = 65200;

async fn tray_env(pool: sqlx::PgPool, link_pool: &str) -> TestEnv {
    tray_env_with_profiles(pool, link_pool, &["EXTERNAL"]).await
}

async fn tray_env_with_profiles(
    pool: sqlx::PgPool,
    link_pool: &str,
    internet_routing_profiles: &[&str],
) -> TestEnv {
    let mut config = get_config();
    config.public_ip_placement = PublicIpPlacement::Tray;
    config.internet_routing_profiles = internet_routing_profiles
        .iter()
        .map(ToString::to_string)
        .collect();
    config.tray_internet = Some(TrayInternetConfig {
        vlans: vec![2995, 2994],
        link_pool: link_pool.parse().unwrap(),
        peer_asn: PEER_ASN,
        uplink: "p0_if".to_string(),
        egress_pool: Some("198.51.100.128/25".parse().unwrap()),
    });
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_fnn_config(None),
    )
    .await;
    create_fixture_tenant(&env, FIXTURE_TENANT_ORG_ID)
        .await
        .unwrap();
    env
}

async fn fnn_segment(env: &TestEnv) -> (VpcId, NetworkSegmentId) {
    let segment_id = env
        .create_vpc_and_tenant_segment_with_vpc_details(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(VpcVirtualizationType::Fnn as i32)
                .metadata(Metadata {
                    name: "tray internet vpc".to_string(),
                    ..Default::default()
                })
                .rpc(),
        )
        .await;
    let vpc_id = db::vpc::find_by_segment(&env.pool, segment_id)
        .await
        .unwrap()
        .expect("segment must belong to a VPC")
        .id;
    (vpc_id, segment_id)
}

/// A second FNN VPC with no segment: its segment prefix would overlap the first one's.
async fn fnn_vpc(env: &TestEnv, name: &str) -> VpcId {
    env.api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(VpcVirtualizationType::Fnn as i32)
                .metadata(Metadata {
                    name: name.to_string(),
                    ..Default::default()
                })
                .tonic_request(),
        )
        .await
        .expect("VPC create")
        .into_inner()
        .id
        .expect("VPC id")
}

async fn dpu_config(env: &TestEnv, host: &TestManagedHost) -> ManagedHostNetworkConfigResponse {
    env.api
        .get_managed_host_network_config(Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(host.dpu().id),
        }))
        .await
        .unwrap()
        .into_inner()
}

async fn create_public_ip(
    env: &TestEnv,
    vpc_id: VpcId,
    address: &str,
    target: Option<InstanceId>,
) -> Result<PublicIpId, tonic::Status> {
    env.api
        .create_public_ip(Request::new(PublicIpCreationRequest {
            id: None,
            vpc_id: Some(vpc_id),
            address: address.to_string(),
            target_instance_id: target,
            release_with_instance: false,
            metadata: Some(Metadata {
                name: "tray public ip".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
        }))
        .await
        .map(|response| response.into_inner().id.expect("public IP id"))
}

async fn delete_public_ip(env: &TestEnv, id: PublicIpId) {
    env.api
        .delete_public_ip(Request::new(PublicIpDeletionRequest { id: Some(id) }))
        .await
        .unwrap();
}

async fn public_ip_state(env: &TestEnv, id: PublicIpId) -> PublicIpState {
    env.api
        .find_public_ips_by_ids(Request::new(PublicIpsByIdsRequest {
            public_ip_ids: vec![id],
        }))
        .await
        .unwrap()
        .into_inner()
        .public_ips[0]
        .status
        .as_ref()
        .unwrap()
        .state()
}

/// The instance's IPv4 address on the segment, the private side of its public IPs there.
async fn ipv4_on_segment(
    env: &TestEnv,
    instance_id: InstanceId,
    segment_id: NetworkSegmentId,
) -> String {
    db::instance::find_by_id(&env.pool, instance_id)
        .await
        .unwrap()
        .expect("instance")
        .config
        .network
        .interfaces
        .iter()
        .find(|interface| interface.network_segment_id == Some(segment_id))
        .and_then(|interface| interface.ip_addrs.values().find(|ip| ip.is_ipv4()))
        .expect("an IPv4 address")
        .to_string()
}

/// The public IP's state and the message that says why.
async fn public_ip_status(env: &TestEnv, id: PublicIpId) -> (PublicIpState, String) {
    let public_ip = env
        .api
        .find_public_ips_by_ids(Request::new(PublicIpsByIdsRequest {
            public_ip_ids: vec![id],
        }))
        .await
        .unwrap()
        .into_inner()
        .public_ips
        .remove(0);
    let status = public_ip.status.expect("status");
    (status.state(), status.message)
}

async fn mark_fenced(env: &TestEnv, host: &TestManagedHost) -> Result<(), tonic::Status> {
    env.api
        .mark_dpu_fenced(Request::new(MarkDpuFencedRequest {
            dpu_machine_id: Some(host.dpu().id.into()),
        }))
        .await
        .map(|_| ())
}

async fn public_ip_exists(env: &TestEnv, id: PublicIpId) -> bool {
    !env.api
        .find_public_ips_by_ids(Request::new(PublicIpsByIdsRequest {
            public_ip_ids: vec![id],
        }))
        .await
        .unwrap()
        .into_inner()
        .public_ips
        .is_empty()
}

fn reports(state: GwObjectState, message: &str) -> GwReport {
    GwReport {
        state,
        message: message.to_string(),
        applied_version: None,
    }
}

async fn link_count(env: &TestEnv) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM tray_internet_links")
        .fetch_one(&env.pool)
        .await
        .unwrap()
}

#[crate::sqlx_test]
async fn public_ips_are_sent_to_the_dpu_of_their_instance(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let other_host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    other_host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    assert!(dpu_config(&env, &host).await.tray_internet_links.is_empty());

    // An address reserved without a target needs no link.
    let reserved = create_public_ip(&env, vpc_id, "203.0.113.16/32", None).await?;
    assert_eq!(link_count(&env).await, 0);

    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;
    let config = dpu_config(&env, &host).await;
    let [link] = config.tray_internet_links.as_slice() else {
        panic!("the instance's DPU should have one internet link")
    };
    assert_eq!(link.vpc_id, vpc_id.to_string());
    assert_eq!(
        link.vni, config.tenant_interfaces[0].vpc_vni,
        "the link goes into the VRF of the instance's VPC"
    );
    assert_eq!(link.peer_asn, PEER_ASN);
    let slot = link.slot.as_ref().expect("the link's sub-interface");
    assert_eq!(slot.uplink, "p0_if");
    assert_eq!(slot.vlan_id, 2994, "the lowest VLAN of the list");
    assert_eq!(
        slot.address, "198.51.100.1/31",
        "the DPU on the odd address"
    );
    assert_eq!(slot.gateway, "198.51.100.0", "the leaf on the even one");
    let private_address = ipv4_on_segment(&env, instance.id, segment_id).await;
    assert_eq!(
        link.public_ips,
        vec![PublicIpMapping {
            id: Some(public_ip),
            public_address: "203.0.113.18".to_string(),
            private_address,
        }]
    );

    // No other DPU translates the address.
    assert!(
        dpu_config(&env, &other_host)
            .await
            .tray_internet_links
            .is_empty()
    );

    // The link stays while a public IP of the VPC targets the instance and goes with it.
    delete_public_ip(&env, reserved).await;
    assert_eq!(link_count(&env).await, 1);
    delete_public_ip(&env, public_ip).await;
    assert_eq!(link_count(&env).await, 0);
    assert!(dpu_config(&env, &host).await.tray_internet_links.is_empty());
    Ok(())
}

/// A VF can put a host in a second VPC while its physical interface stays in the first. A public
/// IP of the second VPC translates to the VF's address, in the second VPC's VRF.
#[crate::sqlx_test]
async fn a_public_ip_translates_to_the_instance_interface_in_its_vpc(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (_, _, pf_segment_id, vf_vpc, _, vf_segment_id) = env
        .create_vpc_and_peer_vpc_with_tenant_segments_for_tenants(
            FIXTURE_TENANT_ORG_ID,
            VpcVirtualizationType::Fnn,
            FIXTURE_TENANT_ORG_ID,
            VpcVirtualizationType::Fnn,
        )
        .await;
    let vf_vpc = vf_vpc.expect("second VPC");
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .network(single_interface_network_config_with_vfs(vec![
            pf_segment_id,
            vf_segment_id,
        ]))
        .build()
        .await;

    let public_ip = create_public_ip(&env, vf_vpc, "203.0.113.20/32", Some(instance.id)).await?;
    let config = dpu_config(&env, &host).await;
    let vf = config
        .tenant_interfaces
        .iter()
        .find(|interface| {
            interface.function_type == rpc::forge::InterfaceFunctionType::Virtual as i32
        })
        .expect("the VF");
    let [link] = config.tray_internet_links.as_slice() else {
        panic!("the instance's DPU should have one internet link")
    };
    assert_eq!(link.vpc_id, vf_vpc.to_string());
    assert_eq!(link.vni, vf.vpc_vni, "the link goes into the VF's VPC");
    assert_eq!(
        link.public_ips,
        vec![PublicIpMapping {
            id: Some(public_ip),
            public_address: "203.0.113.20".to_string(),
            private_address: ipv4_on_segment(&env, instance.id, vf_segment_id).await,
        }]
    );
    Ok(())
}

#[crate::sqlx_test]
async fn deleting_the_instance_frees_its_links(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.17/32", Some(instance.id)).await?;
    assert_eq!(link_count(&env).await, 1);

    host.delete_instance(&env, instance.id).await;
    assert_eq!(link_count(&env).await, 0);
    assert!(dpu_config(&env, &host).await.tray_internet_links.is_empty());
    // The address stays reserved, and deleting it later releases nothing more.
    assert_eq!(
        public_ip_state(&env, public_ip).await,
        PublicIpState::Pending
    );
    delete_public_ip(&env, public_ip).await;
    assert_eq!(link_count(&env).await, 0);
    Ok(())
}

#[crate::sqlx_test]
async fn a_public_ip_without_a_free_link_is_refused_and_not_kept(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // One /31 for the whole site.
    let env = tray_env(pool, "198.51.100.0/31").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let first_host = create_managed_host(&env).await;
    let second_host = create_managed_host(&env).await;
    let first = first_host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let second = second_host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    create_public_ip(&env, vpc_id, "203.0.113.17/32", Some(first.id)).await?;

    let error = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(second.id))
        .await
        .expect_err("the pool has no /31 left");
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    assert_eq!(link_count(&env).await, 1);
    let ids = db::public_ip::find_ids(&env.pool, Default::default()).await?;
    assert_eq!(ids.len(), 1, "the refused public IP was not kept");
    Ok(())
}

#[crate::sqlx_test]
async fn a_tray_dpu_gets_a_new_gw_config_version_with_every_change(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    // A DPU without links still gets a version, so it can report that it has none.
    let without_links = dpu_config(&env, &host).await.gw_config_version;
    assert!(without_links.is_some());
    assert_eq!(
        dpu_config(&env, &host).await.gw_config_version,
        without_links,
        "an unchanged config keeps its version"
    );

    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.17/32", Some(instance.id)).await?;
    let with_link = dpu_config(&env, &host).await.gw_config_version;
    assert!(with_link > without_links);

    // Back to no links, which is the first state again, under a version never sent before.
    delete_public_ip(&env, public_ip).await;
    let again_without = dpu_config(&env, &host).await;
    assert!(again_without.tray_internet_links.is_empty());
    assert!(again_without.gw_config_version > with_link);
    Ok(())
}

#[crate::sqlx_test]
async fn a_public_ip_cannot_take_a_link_or_egress_address(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, _) = fnn_segment(&env).await;
    for address in ["198.51.100.1/32", "198.51.100.200/32"] {
        let error = create_public_ip(&env, vpc_id, address, None)
            .await
            .expect_err(address);
        assert_eq!(error.code(), Code::InvalidArgument, "{address}: {error}");
    }
    Ok(())
}

#[crate::sqlx_test]
async fn a_public_ip_needs_a_vpc_whose_routing_can_take_an_internet_path(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // The fixture tenant's VPCs get the EXTERNAL profile.
    let env = tray_env_with_profiles(pool, "198.51.100.0/29", &["INTERNAL"]).await;
    let (vpc_id, _) = fnn_segment(&env).await;
    let error = create_public_ip(&env, vpc_id, "203.0.113.17/32", None)
        .await
        .expect_err("EXTERNAL is not an internet routing profile here");
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    assert!(
        error.message().contains("internet_routing_profiles"),
        "{error}"
    );
    Ok(())
}

#[crate::sqlx_test]
async fn a_vpc_with_a_public_ip_keeps_an_internet_routing_profile(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    // A tenant on INTERNAL can move its VPCs between EXTERNAL and INTERNAL.
    let tenant = "routing-change-tenant";
    env.api
        .create_tenant(Request::new(CreateTenantRequest {
            organization_id: tenant.to_string(),
            routing_profile_type: Some("INTERNAL".to_string()),
            metadata: Some(Metadata {
                name: tenant.to_string(),
                ..Default::default()
            }),
        }))
        .await?;
    let vpc = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(tenant)
                .network_virtualization_type(VpcVirtualizationType::Fnn as i32)
                .routing_profile_type("EXTERNAL".to_string())
                .metadata(Metadata {
                    name: "routing change vpc".to_string(),
                    ..Default::default()
                })
                .tonic_request(),
        )
        .await?
        .into_inner();
    let vpc_id = vpc.id.expect("VPC id");
    let public_ip = env
        .api
        .create_public_ip(Request::new(PublicIpCreationRequest {
            id: None,
            vpc_id: Some(vpc_id),
            address: "203.0.113.17/32".to_string(),
            target_instance_id: None,
            release_with_instance: false,
            metadata: Some(Metadata {
                name: "routing change public ip".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: tenant.to_string(),
        }))
        .await?
        .into_inner()
        .id
        .expect("public IP id");
    let to_internal = || {
        Request::new(VpcChangeRoutingProfileRequest {
            id: Some(vpc_id),
            if_version_match: Some(vpc.version.clone()),
            routing_profile_type: "INTERNAL".to_string(),
            vni: None,
        })
    };

    let error = env
        .api
        .change_vpc_routing_profile(to_internal())
        .await
        .expect_err("INTERNAL is not an internet routing profile");
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    assert!(
        error.message().contains("internet_routing_profiles"),
        "{error}"
    );

    // The VPC keeps the profile while the public IP is deleting.
    delete_public_ip(&env, public_ip).await;
    run_public_ip_controller(&env).await;
    let changed = env
        .api
        .change_vpc_routing_profile(to_internal())
        .await?
        .into_inner();
    assert_eq!(changed.routing_profile_type.as_deref(), Some("INTERNAL"));
    Ok(())
}

#[crate::sqlx_test]
async fn a_vpc_with_a_public_ip_cannot_override_its_route_target_imports(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, _) = fnn_segment(&env).await;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.17/32", None).await?;
    let import_a_route_target = || {
        Request::new(VpcUpdateRequest {
            id: Some(vpc_id),
            metadata: Some(Metadata {
                name: "tray internet vpc".to_string(),
                ..Default::default()
            }),
            routing_profile_overrides: Some(VpcRoutingProfileOverrides {
                route_target_imports: Some(RouteTargets {
                    values: vec![RouteTarget {
                        asn: 64512,
                        vni: Some(50000),
                        vni_self: false,
                    }],
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
    };

    let error = env
        .api
        .update_vpc(import_a_route_target())
        .await
        .expect_err("the import could bring a default");
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    assert!(error.message().contains("route-target imports"), "{error}");

    delete_public_ip(&env, public_ip).await;
    run_public_ip_controller(&env).await;
    env.api.update_vpc(import_a_route_target()).await?;
    Ok(())
}

#[crate::sqlx_test]
async fn a_public_ip_follows_what_its_dpu_reports(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let dpu = host.dpu().id;
    let reserved = create_public_ip(&env, vpc_id, "203.0.113.16/32", None).await?;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;

    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, reserved).await,
        (
            PublicIpState::Pending,
            "not attached to an instance".to_string()
        )
    );
    assert_eq!(
        public_ip_status(&env, public_ip).await,
        (
            PublicIpState::Pending,
            format!("DPU {dpu} has not reported it yet")
        )
    );

    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, public_ip).await,
        (PublicIpState::Ready, String::new())
    );

    network_configured_with_gw_report(
        &env,
        &dpu,
        reports(GwObjectState::Error, "nat rule rejected"),
    )
    .await;
    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, public_ip).await,
        (
            PublicIpState::Error,
            format!("DPU {dpu}: nat rule rejected")
        )
    );

    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Pending, "")).await;
    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, public_ip).await,
        (
            PublicIpState::Pending,
            format!("DPU {dpu} has not staged it yet")
        )
    );
    Ok(())
}

/// A report counts only against the GW config version Core sent last. One against an earlier
/// version describes rows that may lack the public IP.
#[crate::sqlx_test]
async fn a_report_against_an_earlier_version_is_not_stored(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let dpu = host.dpu().id;
    let earlier = dpu_config(&env, &host).await.gw_config_version;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;

    network_configured_with_gw_report(
        &env,
        &dpu,
        GwReport {
            applied_version: earlier,
            ..reports(GwObjectState::Ready, "")
        },
    )
    .await;
    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, public_ip).await,
        (
            PublicIpState::Pending,
            format!("DPU {dpu} has not reported it yet")
        )
    );
    Ok(())
}

#[crate::sqlx_test]
async fn a_quiet_dpu_leaves_the_state_and_says_since_when(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let dpu = host.dpu().id;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;
    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    run_public_ip_controller(&env).await;

    sqlx::query(
        "UPDATE dpu_gw_configs SET reported_at = '2026-12-20T09:14:05Z' WHERE dpu_machine_id = $1",
    )
    .bind(dpu)
    .execute(&env.pool)
    .await?;
    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, public_ip).await,
        (
            PublicIpState::Ready,
            format!("not confirmed since 2026-12-20T09:14:05Z: DPU {dpu} stopped reporting")
        )
    );
    Ok(())
}

#[crate::sqlx_test]
async fn a_public_ip_pending_too_long_says_so(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let dpu = host.dpu().id;
    let reserved = create_public_ip(&env, vpc_id, "203.0.113.16/32", None).await?;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;

    // Both pending and unchanged since well before the time limit.
    sqlx::query(
        "UPDATE public_ips SET controller_state_version = 'V1-T1666644937952268',
            version = 'V1-T1666644937952268'",
    )
    .execute(&env.pool)
    .await?;
    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, public_ip).await,
        (
            PublicIpState::Pending,
            format!("DPU {dpu} has not reported it yet, for longer than expected")
        )
    );
    // An address without a target has no time limit.
    assert_eq!(
        public_ip_status(&env, reserved).await.1,
        "not attached to an instance"
    );
    Ok(())
}

/// A deleted public IP reads deleting until its DPU applied a config without it. Its link keeps
/// the VLAN and /31 until then.
#[crate::sqlx_test]
async fn a_deleted_public_ip_waits_for_its_dpu_to_drop_the_address(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let dpu = host.dpu().id;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;
    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    let version = dpu_config(&env, &host).await.gw_config_version;

    delete_public_ip(&env, public_ip).await;
    assert_eq!(
        public_ip_state(&env, public_ip).await,
        PublicIpState::Deleting
    );
    // A second delete returns it as it is.
    delete_public_ip(&env, public_ip).await;
    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, public_ip).await,
        (
            PublicIpState::Deleting,
            format!("waiting for DPU {dpu} to drop 203.0.113.18")
        )
    );
    let config = dpu_config(&env, &host).await;
    assert!(config.tray_internet_links.is_empty());
    assert!(config.gw_config_version > version);
    assert_eq!(link_count(&env).await, 1, "the released link stays taken");

    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    run_public_ip_controller(&env).await;
    assert!(!public_ip_exists(&env, public_ip).await);
    assert_eq!(link_count(&env).await, 0);
    Ok(())
}

/// A DPU that never reported an applied GW config renders no public IP, so a delete does not
/// wait for it.
#[crate::sqlx_test]
async fn a_delete_does_not_wait_for_a_dpu_that_never_reported(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;
    dpu_config(&env, &host).await;

    delete_public_ip(&env, public_ip).await;
    assert_eq!(link_count(&env).await, 0);
    run_public_ip_controller(&env).await;
    assert!(!public_ip_exists(&env, public_ip).await);
    Ok(())
}

/// Another VPC cannot take a released address while the DPU may still translate it, nor for
/// the reuse delay after that.
#[crate::sqlx_test]
async fn a_released_address_goes_to_no_other_vpc_until_its_hold_ends(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let other_vpc_id = fnn_vpc(&env, "other vpc").await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let dpu = host.dpu().id;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;
    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    delete_public_ip(&env, public_ip).await;

    let refused = create_public_ip(&env, other_vpc_id, "203.0.113.18/32", None)
        .await
        .expect_err("the DPU may still translate the address");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused}");
    assert!(
        refused.message().contains(
            "address 203.0.113.18 was released a short while ago and cannot be taken yet"
        ),
        "{refused}"
    );

    // The DPU dropped it, and the reuse delay still applies.
    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    let refused = create_public_ip(&env, other_vpc_id, "203.0.113.18/32", None)
        .await
        .expect_err("released less than public_address_reuse_delay ago");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused}");

    sqlx::query("UPDATE public_address_holds SET released_at = now() - interval '10 minutes'")
        .execute(&env.pool)
        .await?;
    create_public_ip(&env, other_vpc_id, "203.0.113.18/32", None).await?;
    Ok(())
}

/// The VPC that released an address takes it back at once. The new public IP stays out of the
/// DPU's config until the DPU dropped the old one, so the two never translate at the same time.
#[crate::sqlx_test]
async fn the_vpc_that_released_an_address_takes_it_back_at_once(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let dpu = host.dpu().id;
    let released = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;
    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    delete_public_ip(&env, released).await;

    let retaken = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;
    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, retaken).await,
        (
            PublicIpState::Pending,
            format!("waiting for DPU {dpu} to drop the address")
        )
    );
    let config = dpu_config(&env, &host).await;
    let [link] = config.tray_internet_links.as_slice() else {
        panic!("the instance's DPU should have one internet link")
    };
    assert!(link.public_ips.is_empty());
    assert_eq!(
        link.slot
            .as_ref()
            .expect("the link's sub-interface")
            .vlan_id,
        2995,
        "the released link keeps VLAN 2994 until the DPU moved past it"
    );

    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    let config = dpu_config(&env, &host).await;
    assert_eq!(
        config.tray_internet_links[0]
            .public_ips
            .iter()
            .map(|mapping| mapping.id)
            .collect::<Vec<_>>(),
        vec![Some(retaken)]
    );
    run_public_ip_controller(&env).await;
    assert!(!public_ip_exists(&env, released).await);
    Ok(())
}

#[crate::sqlx_test]
async fn an_instance_delete_deletes_the_public_ips_released_with_it(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let dpu = host.dpu().id;
    let public_ip = env
        .api
        .create_public_ip(Request::new(PublicIpCreationRequest {
            id: None,
            vpc_id: Some(vpc_id),
            address: "203.0.113.18/32".to_string(),
            target_instance_id: Some(instance.id),
            release_with_instance: true,
            metadata: Some(Metadata {
                name: "released with its instance".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
        }))
        .await?
        .into_inner()
        .id
        .expect("public IP id");
    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;

    host.delete_instance(&env, instance.id).await;
    run_public_ip_controller(&env).await;
    assert_eq!(
        public_ip_status(&env, public_ip).await,
        (
            PublicIpState::Deleting,
            format!("waiting for DPU {dpu} to drop 203.0.113.18")
        )
    );
    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    run_public_ip_controller(&env).await;
    assert!(!public_ip_exists(&env, public_ip).await);
    Ok(())
}

/// A DPU that is powered off never reports again. Once the operator records it fenced, nothing
/// waits for it.
#[crate::sqlx_test]
async fn a_fenced_dpu_is_no_longer_waited_for(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = tray_env(pool, "198.51.100.0/29").await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let dpu = host.dpu().id;
    let public_ip = create_public_ip(&env, vpc_id, "203.0.113.18/32", Some(instance.id)).await?;
    network_configured_with_gw_report(&env, &dpu, reports(GwObjectState::Ready, "")).await;
    delete_public_ip(&env, public_ip).await;

    let refused = mark_fenced(&env, &host)
        .await
        .expect_err("the DPU reported a moment ago");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused}");
    assert!(refused.message().contains("reported at"), "{refused}");

    sqlx::query("UPDATE dpu_gw_configs SET reported_at = now() - interval '10 minutes'")
        .execute(&env.pool)
        .await?;
    mark_fenced(&env, &host).await?;
    run_public_ip_controller(&env).await;
    assert!(!public_ip_exists(&env, public_ip).await);
    assert_eq!(link_count(&env).await, 0);
    Ok(())
}
