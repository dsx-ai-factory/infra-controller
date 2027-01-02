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
use carbide_uuid::vpc::VpcId;
use rpc::forge::forge_server::Forge;
use rpc::forge::{
    Metadata, PublicIpCreationRequest, PublicIpDeletionRequest, PublicIpState,
    PublicIpsByIdsRequest, VpcVirtualizationType,
};
use tonic::{Code, Request};

use crate::cfg::file::{PublicIpPlacement, TrayInternetConfig};
use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::common::api_fixtures::tenant::create_fixture_tenant;
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, create_managed_host, create_test_env_with_overrides, get_config,
    run_public_ip_controller,
};
use crate::tests::common::rpc_builder::{VpcCreationRequest, VpcDeletionRequest};

fn public_ip_request(
    vpc_id: VpcId,
    address: &str,
    target_instance_id: Option<InstanceId>,
    release_with_instance: bool,
) -> Request<PublicIpCreationRequest> {
    Request::new(PublicIpCreationRequest {
        id: None,
        vpc_id: Some(vpc_id),
        address: address.to_string(),
        target_instance_id,
        release_with_instance,
        metadata: Some(Metadata {
            name: "public-ip".to_string(),
            ..Default::default()
        }),
        tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
    })
}

/// A site that translates public IPs on the target's DPU, which needs no GW DPUs.
async fn public_ip_env(pool: sqlx::PgPool, public_ip_pool: Option<&str>) -> TestEnv {
    let mut config = get_config();
    config.public_ip_pool = public_ip_pool.map(|pool| pool.parse().unwrap());
    config.public_ip_placement = PublicIpPlacement::Tray;
    config.internet_routing_profiles = vec!["EXTERNAL".to_string()];
    config.tray_internet = Some(TrayInternetConfig {
        vlans: vec![2994, 2995],
        link_pool: "198.51.100.0/28".parse().unwrap(),
        peer_asn: 65200,
        uplink: "p0_if".to_string(),
        egress_pool: None,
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
                    name: "public ip vpc".to_string(),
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

async fn create_vpc(env: &TestEnv, name: &str) -> Result<VpcId, tonic::Status> {
    Ok(env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(VpcVirtualizationType::Fnn as i32)
                .metadata(Metadata {
                    name: name.to_string(),
                    ..Default::default()
                })
                .tonic_request(),
        )
        .await?
        .into_inner()
        .id
        .expect("VPC must have an ID"))
}

#[crate::sqlx_test]
async fn public_ip_attaches_only_to_an_instance_in_its_vpc(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = public_ip_env(pool, None).await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let other_vpc_id = create_vpc(&env, "other vpc").await?;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    let error = env
        .api
        .create_public_ip(public_ip_request(
            other_vpc_id,
            "203.0.113.10/32",
            Some(instance.id),
            false,
        ))
        .await
        .expect_err("the instance has no interface in the other VPC");
    assert_eq!(error.code(), Code::InvalidArgument, "{error}");

    let created = env
        .api
        .create_public_ip(public_ip_request(
            vpc_id,
            "203.0.113.10/32",
            Some(instance.id),
            false,
        ))
        .await?
        .into_inner();
    assert_eq!(
        created.config.and_then(|config| config.target_instance_id),
        Some(instance.id)
    );

    // Both would translate the same private address.
    let error = env
        .api
        .create_public_ip(public_ip_request(
            vpc_id,
            "203.0.113.11/32",
            Some(instance.id),
            false,
        ))
        .await
        .expect_err("another public IP in the VPC targets the instance");
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    Ok(())
}

#[crate::sqlx_test]
async fn a_public_ip_needs_its_vpc_and_target_owned_by_the_caller(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const OTHER_TENANT: &str = "public-ip-other-tenant";

    let env = public_ip_env(pool, None).await;
    create_fixture_tenant(&env, OTHER_TENANT).await?;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let other_tenants_instance = host
        .instance_builer(&env)
        .tenant_org(OTHER_TENANT)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    let mut request = public_ip_request(vpc_id, "203.0.113.10/32", None, false);
    request.get_mut().tenant_organization_id = OTHER_TENANT.to_string();
    let error = env
        .api
        .create_public_ip(request)
        .await
        .expect_err("the VPC belongs to another tenant");
    assert_eq!(error.code(), Code::InvalidArgument, "{error}");
    assert!(
        error.message().contains("is not owned by tenant"),
        "{error}"
    );

    let error = env
        .api
        .create_public_ip(public_ip_request(
            vpc_id,
            "203.0.113.10/32",
            Some(other_tenants_instance.id),
            false,
        ))
        .await
        .expect_err("the instance belongs to another tenant");
    assert_eq!(error.code(), Code::InvalidArgument, "{error}");
    assert!(
        error.message().contains("is not owned by tenant"),
        "{error}"
    );
    Ok(())
}

#[crate::sqlx_test]
async fn a_public_ip_without_an_address_comes_from_the_pool_and_can_go_with_its_instance(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = public_ip_env(pool, Some("203.0.113.16/30")).await;
    let (vpc_id, segment_id) = fnn_segment(&env).await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    // The pool never gives its first or last address.
    let first = env
        .api
        .create_public_ip(public_ip_request(vpc_id, "", Some(instance.id), true))
        .await?
        .into_inner();
    let config = first.config.expect("config");
    assert_eq!(config.address, "203.0.113.17/32");
    assert!(config.release_with_instance);
    // An address given in the request still works, and the pool steps over it.
    let reservation = env
        .api
        .create_public_ip(public_ip_request(vpc_id, "203.0.113.18/32", None, false))
        .await?
        .into_inner();
    let status = reservation.status.expect("status");
    assert_eq!(status.state(), PublicIpState::Pending);
    assert_eq!(status.message, "not attached to an instance");
    let exhausted = env
        .api
        .create_public_ip(public_ip_request(vpc_id, "", None, false))
        .await
        .expect_err("the pool has two usable addresses");
    assert_eq!(exhausted.code(), Code::ResourceExhausted, "{exhausted}");

    let mut txn = env.db_txn().await;
    db::instance::delete(instance.id, txn.as_mut()).await?;
    txn.commit().await?;
    let find_first = || {
        Request::new(PublicIpsByIdsRequest {
            public_ip_ids: vec![first.id.expect("id")],
        })
    };
    let deleting = env
        .api
        .find_public_ips_by_ids(find_first())
        .await?
        .into_inner();
    assert_eq!(
        deleting.public_ips[0]
            .status
            .as_ref()
            .expect("status")
            .state(),
        PublicIpState::Deleting
    );
    run_public_ip_controller(&env).await;
    let left = env
        .api
        .find_public_ips_by_ids(find_first())
        .await?
        .into_inner()
        .public_ips;
    assert!(left.is_empty(), "{left:?}");
    // The pool gives the address again once the reuse delay has passed.
    let held = env
        .api
        .create_public_ip(public_ip_request(vpc_id, "", None, false))
        .await
        .expect_err("released less than public_address_reuse_delay ago");
    assert_eq!(held.code(), Code::ResourceExhausted, "{held}");
    sqlx::query("UPDATE public_address_holds SET released_at = now() - interval '10 minutes'")
        .execute(&env.pool)
        .await?;
    let again = env
        .api
        .create_public_ip(public_ip_request(vpc_id, "", None, false))
        .await?
        .into_inner();
    assert_eq!(again.config.expect("config").address, "203.0.113.17/32");
    Ok(())
}

#[crate::sqlx_test]
async fn public_ip_requests_that_cannot_be_served_are_refused(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = public_ip_env(pool, None).await;
    let vpc_id = create_vpc(&env, "no pool").await?;

    for (scenario, request) in [
        (
            "no address at a site without a pool",
            public_ip_request(vpc_id, "", None, false),
        ),
        (
            "released with an instance it does not name",
            public_ip_request(vpc_id, "203.0.113.10/32", None, true),
        ),
        (
            "not a single host address",
            public_ip_request(vpc_id, "203.0.113.0/24", None, false),
        ),
        (
            "the NAT anchor",
            public_ip_request(vpc_id, "192.0.0.8/32", None, false),
        ),
    ] {
        let refused = env.api.create_public_ip(request).await.expect_err(scenario);
        assert_eq!(
            refused.code(),
            Code::InvalidArgument,
            "{scenario}: {refused}"
        );
    }

    env.api
        .create_public_ip(public_ip_request(vpc_id, "203.0.113.10/32", None, false))
        .await?;
    let refused = env
        .api
        .create_public_ip(public_ip_request(vpc_id, "203.0.113.10/32", None, false))
        .await
        .expect_err("the address is taken");
    assert_eq!(refused.code(), Code::AlreadyExists, "{refused}");
    Ok(())
}

#[crate::sqlx_test]
async fn a_vpc_is_not_deleted_while_it_has_public_ips(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = public_ip_env(pool, None).await;
    let vpc_id = create_vpc(&env, "vpc with a public IP").await?;
    let public_ip = env
        .api
        .create_public_ip(public_ip_request(vpc_id, "203.0.113.10/32", None, false))
        .await?
        .into_inner();

    let refused = env
        .api
        .delete_vpc(VpcDeletionRequest::builder().id(vpc_id).tonic_request())
        .await
        .expect_err("the VPC still has a public IP");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused}");
    assert!(refused.message().contains("public IPs"), "{refused}");

    let deleted = env
        .api
        .delete_public_ip(Request::new(PublicIpDeletionRequest { id: public_ip.id }))
        .await?
        .into_inner()
        .public_ip
        .expect("public IP");
    assert_eq!(
        deleted.status.expect("status").state(),
        PublicIpState::Deleting
    );
    // A DPU may still announce the address until the public IP is gone.
    let refused = env
        .api
        .delete_vpc(VpcDeletionRequest::builder().id(vpc_id).tonic_request())
        .await
        .expect_err("the public IP is still deleting");
    assert_eq!(refused.code(), Code::FailedPrecondition, "{refused}");
    run_public_ip_controller(&env).await;
    env.api
        .delete_vpc(VpcDeletionRequest::builder().id(vpc_id).tonic_request())
        .await?;
    Ok(())
}
