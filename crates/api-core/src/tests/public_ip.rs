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

use rpc::forge::forge_server::Forge;
use rpc::forge::{
    ManagedHostNetworkConfigRequest, ManagedHostNetworkConfigResponse, Metadata,
    PublicIpCreationRequest, PublicIpDeletionRequest, PublicIpTarget, PublicIpTranslation,
};
use tonic::{Code, Request};

use crate::cfg::file::InternetLinksConfig;
use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::common::api_fixtures::tenant::create_fixture_tenant;
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, TestManagedHost, create_managed_host, create_test_env,
    create_test_env_with_overrides, get_config,
};
use crate::tests::common::rpc_builder::VpcCreationRequest;

fn public_ip_request(
    vpc_id: carbide_uuid::vpc::VpcId,
    address: &str,
    target: PublicIpTarget,
) -> Request<PublicIpCreationRequest> {
    Request::new(PublicIpCreationRequest {
        id: None,
        vpc_id: Some(vpc_id),
        address: address.to_string(),
        target: Some(target),
        metadata: Some(Metadata {
            name: "public-ip".to_string(),
            ..Default::default()
        }),
    })
}

#[crate::sqlx_test]
async fn public_ip_attaches_only_to_an_address_the_instance_holds_in_the_vpc(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let other_vpc_id = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .metadata(Metadata {
                    name: "other vpc".to_string(),
                    ..Default::default()
                })
                .tonic_request(),
        )
        .await?
        .into_inner()
        .id
        .expect("VPC must have an ID");
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
        &env.pool,
        &instance.id,
        &segment_id,
    )
    .await?;
    let [held] = addresses.as_slice() else {
        panic!("instance should hold one address on the segment")
    };
    let target = PublicIpTarget {
        instance_id: Some(instance.id),
        private_address: held.address.to_string(),
    };

    let error = env
        .api
        .create_public_ip(public_ip_request(
            other_vpc_id,
            "203.0.113.10/32",
            target.clone(),
        ))
        .await
        .expect_err("the instance holds no address in the other VPC");
    assert_eq!(error.code(), Code::FailedPrecondition);

    let created = env
        .api
        .create_public_ip(public_ip_request(
            held.vpc_id,
            "203.0.113.10/32",
            target.clone(),
        ))
        .await?
        .into_inner();
    assert_eq!(
        created.config.and_then(|config| config.target),
        Some(target)
    );
    Ok(())
}

async fn dpu_network_config(
    env: &TestEnv,
    host: &TestManagedHost,
) -> ManagedHostNetworkConfigResponse {
    env.api
        .get_managed_host_network_config(Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(host.dpu().id),
        }))
        .await
        .unwrap()
        .into_inner()
}

async fn internet_link_count(env: &TestEnv) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM internet_links")
        .fetch_one(&env.pool)
        .await
        .unwrap()
}

#[crate::sqlx_test]
async fn an_attached_public_ip_is_sent_to_the_dpu_that_serves_its_instance(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = get_config();
    config.internet_links = Some(InternetLinksConfig {
        vlans: vec![3902, 3901],
        link_pool: "198.51.100.0/29".parse()?,
        peer_asn: 65200,
        uplink: "p0_if".to_string(),
    });
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_fnn_config(None),
    )
    .await;
    create_fixture_tenant(&env, FIXTURE_TENANT_ORG_ID).await?;
    let segment_id = env
        .create_vpc_and_tenant_segment_with_vpc_details(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn as i32)
                .metadata(Metadata {
                    name: "internet link vpc".to_string(),
                    ..Default::default()
                })
                .rpc(),
        )
        .await;
    let host = create_managed_host(&env).await;
    let other_host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    other_host
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let addresses = db::instance_address::find_all_by_instance_id_and_segment_id(
        &env.pool,
        &instance.id,
        &segment_id,
    )
    .await?;
    let [held] = addresses.as_slice() else {
        panic!("instance should hold one address on the segment")
    };
    let target = PublicIpTarget {
        instance_id: Some(instance.id),
        private_address: held.address.to_string(),
    };

    // A DPU has no link until a public IP is attached to its instance.
    assert!(
        dpu_network_config(&env, &host)
            .await
            .internet_links
            .is_empty()
    );
    assert_eq!(internet_link_count(&env).await, 0);

    let public_ip_id = env
        .api
        .create_public_ip(public_ip_request(
            held.vpc_id,
            "203.0.113.18/32",
            target.clone(),
        ))
        .await?
        .into_inner()
        .id
        .expect("public IP must have an ID");

    let config = dpu_network_config(&env, &host).await;
    let [link] = config.internet_links.as_slice() else {
        panic!("the instance's DPU should have one internet link")
    };
    assert_eq!(link.vpc_id, Some(held.vpc_id));
    assert_eq!(
        Some(link.vpc_vni),
        config.vpc_vni,
        "the link goes into the VRF of the instance's VPC"
    );
    assert_eq!(link.uplink, "p0_if");
    assert_eq!(link.vlan_id, 3901, "the lowest VLAN of the list");
    assert_eq!(link.local_address, "198.51.100.1/31");
    assert_eq!(link.peer_address, "198.51.100.0");
    assert_eq!(link.peer_asn, 65200);
    assert_eq!(
        link.public_ips,
        vec![PublicIpTranslation {
            public_ip_id: Some(public_ip_id),
            public_address: "203.0.113.18".to_string(),
            private_address: held.address.to_string(),
        }]
    );

    // No other DPU translates the address.
    assert!(
        dpu_network_config(&env, &other_host)
            .await
            .internet_links
            .is_empty()
    );

    // The link goes with the last public IP that needs it.
    env.api
        .delete_public_ip(Request::new(PublicIpDeletionRequest {
            id: Some(public_ip_id),
        }))
        .await?;
    assert!(
        dpu_network_config(&env, &host)
            .await
            .internet_links
            .is_empty()
    );
    assert_eq!(internet_link_count(&env).await, 0);

    // Releasing the instance frees a link its public IP still holds.
    env.api
        .create_public_ip(public_ip_request(held.vpc_id, "203.0.113.18/32", target))
        .await?;
    assert_eq!(internet_link_count(&env).await, 1);
    host.delete_instance(&env, instance.id).await;
    assert_eq!(internet_link_count(&env).await, 0);

    Ok(())
}
