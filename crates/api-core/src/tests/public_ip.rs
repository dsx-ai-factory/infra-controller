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
use rpc::forge::{Metadata, PublicIpCreationRequest, PublicIpTarget};
use tonic::{Code, Request};

use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::common::api_fixtures::{create_managed_host, create_test_env};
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
