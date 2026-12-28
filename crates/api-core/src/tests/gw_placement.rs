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
use carbide_uuid::public_ip::PublicIpId;
use carbide_uuid::vpc::VpcId;
use rpc::forge::forge_server::Forge;
use rpc::forge::{
    GwObjectState, GwSlotConfig as RpcGwSlotConfig, ManagedHostNetworkConfigRequest,
    ManagedHostNetworkConfigResponse, MarkDpuFencedRequest, Metadata, PublicIpCreationRequest,
    PublicIpDeletionRequest, VpcPrefixConfig, VpcPrefixCreationRequest, VpcVirtualizationType,
};
use tonic::{Code, Request};

use crate::cfg::file::{CarbideConfig, GwDpuConfig, GwSlotConfig};
use crate::handlers::gw_slot::apply_site_config;
use crate::test_support::network_segment::{
    FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS, FIXTURE_TENANT_ORG_ID, create_tenant_network_segment,
};
use crate::tests::common::api_fixtures::tenant::create_fixture_tenant;
use crate::tests::common::api_fixtures::{
    GwReport, TestEnv, TestEnvOverrides, TestManagedHost, create_managed_host,
    create_test_env_with_overrides, get_config, network_configured_with_gw_report,
};
use crate::tests::common::rpc_builder::VpcCreationRequest;

async fn gw_env(pool: sqlx::PgPool) -> TestEnv {
    let mut config = get_config();
    config.internet_routing_profiles = vec!["EXTERNAL".to_string()];
    config.public_ip_pool = Some("203.0.113.0/25".parse().unwrap());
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

/// Reopens Core with these GW DPUs.
async fn with_gw_dpus(env: &TestEnv, gw_dpus: Vec<GwDpuConfig>) -> TestEnv {
    let mut config: CarbideConfig = env.api.runtime_config.as_ref().clone();
    config.gw_dpus = gw_dpus;
    env.restart_with_config(config).await
}

fn gw_dpu(host: &TestManagedHost, group: &str, vlans: &[u16]) -> GwDpuConfig {
    GwDpuConfig {
        dpu_machine_id: host.dpu().id.into(),
        group: group.to_string(),
        internet_routes: vec!["0.0.0.0/0".parse().unwrap()],
        border_asn: Some(65100),
        internet_slots: vlans
            .iter()
            .map(|vlan_id| GwSlotConfig {
                uplink: "p0_if".to_string(),
                vlan_id: *vlan_id,
                address: "192.0.2.1/31".parse().unwrap(),
                gateway: "192.0.2.0".parse().unwrap(),
            })
            .collect(),
    }
}

/// An FNN VPC with a tenant segment on fixture prefix `prefix`, so that no two VPCs of a test
/// share address space.
async fn fnn_vpc(
    env: &TestEnv,
    name: &str,
    prefix: usize,
) -> (VpcId, carbide_uuid::network::NetworkSegmentId) {
    let vpc = env
        .api
        .create_vpc(Request::new(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(VpcVirtualizationType::Fnn as i32)
                .metadata(Metadata {
                    name: name.to_string(),
                    ..Default::default()
                })
                .rpc(),
        ))
        .await
        .unwrap()
        .into_inner();
    let segment_id = create_tenant_network_segment(
        &env.api,
        vpc.id,
        FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[prefix],
        "TENANT",
        true,
    )
    .await;
    env.run_network_segment_controller_iteration().await;
    env.run_network_segment_controller_iteration().await;
    (vpc.id.expect("VPC id"), segment_id)
}

async fn create_public_ip(
    env: &TestEnv,
    vpc_id: VpcId,
    target: Option<InstanceId>,
) -> Result<PublicIpId, tonic::Status> {
    env.api
        .create_public_ip(Request::new(PublicIpCreationRequest {
            id: None,
            vpc_id: Some(vpc_id),
            address: String::new(),
            target_instance_id: target,
            release_with_instance: false,
            metadata: Some(Metadata {
                name: "GW public ip".to_string(),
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

async fn dpu_config(env: &TestEnv, host: &TestManagedHost) -> ManagedHostNetworkConfigResponse {
    env.api
        .get_managed_host_network_config(Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(host.dpu().id),
        }))
        .await
        .unwrap()
        .into_inner()
}

/// The VPCs a GW DPU carries, each with the VLAN of its internet slot.
async fn carried(env: &TestEnv, host: &TestManagedHost) -> Vec<(String, u32)> {
    dpu_config(env, host)
        .await
        .gw_vpcs
        .into_iter()
        .map(|gw_vpc| {
            let slot = gw_vpc.internet_slot.expect("internet slot");
            (gw_vpc.vpc_id, slot.vlan_id)
        })
        .collect()
}

/// The VPCs a GW DPU carries, each with the VLAN of its L3 VNI.
async fn l3vni_vlans(env: &TestEnv, host: &TestManagedHost) -> Vec<(String, u32)> {
    dpu_config(env, host)
        .await
        .gw_vpcs
        .into_iter()
        .map(|gw_vpc| (gw_vpc.vpc_id, gw_vpc.l3vni_vlan))
        .collect()
}

#[crate::sqlx_test]
async fn a_vpc_holds_an_internet_slot_on_every_gw_dpu_of_the_group_with_fewest_vpcs(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = gw_env(pool).await;
    let (vpc_1, segment_1) = fnn_vpc(&env, "vpc 1", 0).await;
    let (vpc_2, _) = fnn_vpc(&env, "vpc 2", 1).await;
    let tenant_host = create_managed_host(&env).await;
    let instance = tenant_host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_1)
        .build()
        .await;
    let (a1, a2, b1, b2, c1) = (
        create_managed_host(&env).await,
        create_managed_host(&env).await,
        create_managed_host(&env).await,
        create_managed_host(&env).await,
        create_managed_host(&env).await,
    );
    let env = with_gw_dpus(
        &env,
        vec![
            gw_dpu(&b1, "b", &[3001, 3002]),
            gw_dpu(&b2, "b", &[3001, 3002]),
            gw_dpu(&a1, "a", &[3001, 3002]),
            gw_dpu(&a2, "a", &[3001, 3002]),
            gw_dpu(&c1, "0", &[]),
        ],
    )
    .await;

    // Both groups with internet slots are empty, so the first VPC goes to the first of them by
    // name. Group 0 comes first but lists no internet slots.
    let reservation = create_public_ip(&env, vpc_1, None).await?;
    let on_a = vec![(vpc_1.to_string(), 3001)];
    assert_eq!(carried(&env, &a1).await, on_a);
    assert_eq!(carried(&env, &a2).await, on_a);
    assert!(carried(&env, &b1).await.is_empty());
    assert!(carried(&env, &c1).await.is_empty());
    let slot = dpu_config(&env, &a1).await.gw_vpcs[0]
        .internet_slot
        .clone()
        .expect("internet slot");
    assert_eq!(
        slot,
        RpcGwSlotConfig {
            uplink: "p0_if".to_string(),
            vlan_id: 3001,
            address: "192.0.2.1/31".to_string(),
            gateway: "192.0.2.0".to_string(),
            routes: vec!["0.0.0.0/0".to_string()],
            border_asn: Some(65100),
        }
    );

    // The second goes to the group with fewer VPCs.
    create_public_ip(&env, vpc_2, None).await?;
    assert_eq!(carried(&env, &b1).await, vec![(vpc_2.to_string(), 3001)]);
    assert_eq!(carried(&env, &a1).await, on_a);

    // A later public IP of the VPC stays on its group, and a change to it leaves the other
    // group's version alone.
    let b1_version = dpu_config(&env, &b1).await.gw_config_version;
    let a1_version = dpu_config(&env, &a1).await.gw_config_version;
    let attached = create_public_ip(&env, vpc_1, Some(instance.id)).await?;
    let a1_config = dpu_config(&env, &a1).await;
    assert_eq!(a1_config.gw_vpcs.len(), 1);
    let [mapping] = a1_config.gw_vpcs[0].public_ips.as_slice() else {
        panic!("the GW DPUs translate the attached public IP")
    };
    assert_eq!(mapping.id, Some(attached));
    assert!(a1_config.gw_config_version > a1_version);
    assert_eq!(dpu_config(&env, &b1).await.gw_config_version, b1_version);

    // The slots go with the VPC's last public IP.
    delete_public_ip(&env, attached).await;
    assert_eq!(carried(&env, &a1).await, on_a);
    delete_public_ip(&env, reservation).await;
    assert!(carried(&env, &a1).await.is_empty());
    assert!(carried(&env, &a2).await.is_empty());
    assert!(
        db::gw_slot::find_for_vpc(&env.pool, vpc_1)
            .await?
            .is_empty()
    );
    Ok(())
}

#[crate::sqlx_test]
async fn a_vpc_keeps_the_lowest_free_l3vni_vlan_of_each_gw_dpu(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = gw_env(pool).await;
    let (vpc_1, _) = fnn_vpc(&env, "vpc 1", 0).await;
    let (vpc_2, _) = fnn_vpc(&env, "vpc 2", 1).await;
    let (vpc_3, _) = fnn_vpc(&env, "vpc 3", 2).await;
    let (a1, a2) = (
        create_managed_host(&env).await,
        create_managed_host(&env).await,
    );
    let env = with_gw_dpus(
        &env,
        vec![
            gw_dpu(&a1, "a", &[3001, 3002, 3003]),
            gw_dpu(&a2, "a", &[3001, 3002, 3003]),
        ],
    )
    .await;

    let first = create_public_ip(&env, vpc_1, None).await?;
    let second = create_public_ip(&env, vpc_2, None).await?;
    create_public_ip(&env, vpc_2, None).await?;
    let both = vec![(vpc_1.to_string(), 1000), (vpc_2.to_string(), 1001)];
    let mut sorted = both.clone();
    sorted.sort();
    for host in [&a1, &a2] {
        let mut on_host = l3vni_vlans(&env, host).await;
        on_host.sort();
        assert_eq!(on_host, sorted);
    }

    // A freed VLAN goes to the next VPC, and the other VPC keeps its own.
    delete_public_ip(&env, first).await;
    delete_public_ip(&env, second).await;
    create_public_ip(&env, vpc_3, None).await?;
    let mut on_a1 = l3vni_vlans(&env, &a1).await;
    on_a1.sort();
    let mut expected = vec![(vpc_2.to_string(), 1001), (vpc_3.to_string(), 1000)];
    expected.sort();
    assert_eq!(on_a1, expected);
    Ok(())
}

#[crate::sqlx_test]
async fn gw_placement_refuses_what_the_gw_dpus_cannot_carry(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = gw_env(pool).await;
    let (vpc_1, _) = fnn_vpc(&env, "vpc 1", 0).await;
    let (vpc_2, _) = fnn_vpc(&env, "vpc 2", 1).await;
    let (a1, a2) = (
        create_managed_host(&env).await,
        create_managed_host(&env).await,
    );

    let error = create_public_ip(&env, vpc_1, None)
        .await
        .expect_err("the site has no GW DPU");
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    let no_slots = with_gw_dpus(&env, vec![gw_dpu(&a1, "a", &[])]).await;
    let error = create_public_ip(&no_slots, vpc_1, None)
        .await
        .expect_err("no GW DPU lists internet slots");
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");

    let one_slot_each = with_gw_dpus(
        &env,
        vec![gw_dpu(&a1, "a", &[3001]), gw_dpu(&a2, "a", &[3001])],
    )
    .await;
    create_public_ip(&one_slot_each, vpc_1, None).await?;
    let error = create_public_ip(&one_slot_each, vpc_2, None)
        .await
        .expect_err("the group's GW DPUs have no free slot");
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    assert!(
        error.message().contains("has no free internet slot"),
        "{error}"
    );
    assert!(
        db::gw_slot::find_for_vpc(&env.pool, vpc_2)
            .await?
            .is_empty()
    );
    assert!(
        db::public_ip::find_ids(
            &env.pool,
            model::public_ip::PublicIpSearchFilter {
                vpc_id: Some(vpc_2),
                ..Default::default()
            }
        )
        .await?
        .is_empty(),
        "the refused public IP was not kept"
    );

    let mut config: CarbideConfig = one_slot_each.api.runtime_config.as_ref().clone();
    config.gw_dpus = vec![gw_dpu(&a1, "a", &[3001, 3002])];
    config.gw_max_vpcs_per_dpu = 1;
    let at_cap = one_slot_each.restart_with_config(config).await;
    let error = create_public_ip(&at_cap, vpc_2, None)
        .await
        .expect_err("every GW group is at gw_max_vpcs_per_dpu");
    assert_eq!(error.code(), Code::ResourceExhausted, "{error}");
    assert!(
        error.message().contains("a GW group must be added"),
        "{error}"
    );
    Ok(())
}

#[crate::sqlx_test]
async fn startup_gives_a_joining_gw_dpu_its_slots_and_refuses_a_group_change(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = gw_env(pool).await;
    let (vpc_1, _) = fnn_vpc(&env, "vpc 1", 0).await;
    let (a1, a2) = (
        create_managed_host(&env).await,
        create_managed_host(&env).await,
    );
    let one = with_gw_dpus(&env, vec![gw_dpu(&a1, "a", &[3001])]).await;
    create_public_ip(&one, vpc_1, None).await?;

    let joined = with_gw_dpus(
        &one,
        vec![gw_dpu(&a1, "a", &[3001]), gw_dpu(&a2, "a", &[3005])],
    )
    .await;
    apply_site_config(&joined.api).await?;
    assert_eq!(carried(&joined, &a2).await, vec![(vpc_1.to_string(), 3005)]);
    assert_eq!(
        l3vni_vlans(&joined, &a2).await,
        vec![(vpc_1.to_string(), 1000)]
    );

    let moved = with_gw_dpus(
        &joined,
        vec![gw_dpu(&a1, "b", &[3001]), gw_dpu(&a2, "a", &[3005])],
    )
    .await;
    let error = apply_site_config(&moved.api)
        .await
        .expect_err("a1 holds slots of group a");
    assert!(
        error.to_string().contains("holds slots of group a"),
        "{error}"
    );
    Ok(())
}

#[crate::sqlx_test]
async fn site_pools_stay_out_of_every_vpc(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = gw_env(pool).await;
    let (vpc_id, _) = fnn_vpc(&env, "vpc 1", 0).await;
    let error = env
        .api
        .create_vpc_prefix(Request::new(VpcPrefixCreationRequest {
            id: None,
            prefix: String::new(),
            vpc_id: Some(vpc_id),
            config: Some(VpcPrefixConfig {
                prefix: "203.0.113.0/24".to_string(),
            }),
            metadata: Some(Metadata {
                name: "over the public pool".to_string(),
                ..Default::default()
            }),
            site_prefix_id: None,
        }))
        .await
        .expect_err("the prefix covers the public IP pool");
    assert_eq!(error.code(), Code::InvalidArgument, "{error}");
    assert!(error.message().contains("public_ip_pool"), "{error}");
    Ok(())
}

/// The GW slots `host`'s DPU holds, released ones included.
async fn slot_count(env: &TestEnv, host: &TestManagedHost) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM gw_slot_assignments WHERE gw_dpu_machine_id = $1")
        .bind(host.dpu().id)
        .fetch_one(&env.pool)
        .await
        .unwrap()
}

async fn applied(env: &TestEnv, host: &TestManagedHost) {
    network_configured_with_gw_report(
        env,
        &host.dpu().id,
        GwReport {
            state: GwObjectState::Ready,
            message: String::new(),
            applied_version: None,
        },
    )
    .await;
}

/// A GW DPU taken out of the configuration keeps its slots until it applied a config without
/// them, so the VPC's addresses never move while it may still announce them.
#[crate::sqlx_test]
async fn a_gw_dpu_taken_out_of_the_configuration_keeps_its_slots_until_it_dropped_them(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = gw_env(pool).await;
    let (vpc_1, _) = fnn_vpc(&env, "vpc 1", 0).await;
    let (a1, a2) = (
        create_managed_host(&env).await,
        create_managed_host(&env).await,
    );
    let both = with_gw_dpus(
        &env,
        vec![gw_dpu(&a1, "a", &[3001]), gw_dpu(&a2, "a", &[3001])],
    )
    .await;
    create_public_ip(&both, vpc_1, None).await?;
    applied(&both, &a1).await;

    let refused = both
        .api
        .mark_dpu_fenced(Request::new(MarkDpuFencedRequest {
            dpu_machine_id: Some(a1.dpu().id.into()),
        }))
        .await
        .expect_err("a1 is still listed");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused}");
    assert!(refused.message().contains("listed in gw_dpus"), "{refused}");

    let left = with_gw_dpus(&both, vec![gw_dpu(&a2, "a", &[3001])]).await;
    apply_site_config(&left.api).await?;
    assert!(carried(&left, &a1).await.is_empty());
    assert_eq!(slot_count(&left, &a1).await, 1);

    applied(&left, &a1).await;
    assert_eq!(slot_count(&left, &a1).await, 0);
    assert_eq!(carried(&left, &a2).await, vec![(vpc_1.to_string(), 3001)]);
    Ok(())
}
