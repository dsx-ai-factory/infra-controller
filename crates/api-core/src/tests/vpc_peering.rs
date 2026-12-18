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

use carbide_uuid::machine::{DpuMachineId, MachineId};
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::vpc::{VpcId, VpcPrefixId};
use carbide_uuid::vpc_peering::VpcPeeringId;
use config_version::ConfigVersion;
use db::TransactionVending as _;
use futures_util::{FutureExt, TryFutureExt};
use model::metadata::Metadata;
use model::vpc_prefix::{DeleteVpcPrefix, NewVpcPrefix, VpcPrefixConfig};
use rpc::forge::forge_server::Forge;
use rpc::forge::{
    ManagedHostNetworkConfigRequest, VpcPeeringCreationRequest, VpcPeeringDeletionRequest,
    VpcPeeringList, VpcPeeringSearchFilter, VpcPeeringsByIdsRequest, VpcVirtualizationType,
};
use sqlx::PgPool;
use tonic::{IntoRequest, Request, Response, Status};
use uuid::Uuid;

use super::common::api_fixtures::{self, TestEnv, TestManagedHost};
use crate::cfg::file::VpcPeeringPolicy;
use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::common::api_fixtures::instance::default_tenant_config;
use crate::tests::common::api_fixtures::network_segment::{
    FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS, create_tenant_network_segment,
};
use crate::tests::common::api_fixtures::tenant::create_fixture_tenant;
use crate::tests::common::api_fixtures::{
    TestEnvOverrides, create_managed_host, create_test_env, create_test_env_with_overrides,
};
use crate::tests::common::postgres::wait_for_blocked_query;
use crate::tests::common::rpc_builder::VpcCreationRequest;

mod deletion;

/// Builds the production deletion handler for explicitly driven iterations.
pub(super) fn deletion_controller(
    env: &TestEnv,
) -> state_controller::controller::StateController<crate::vpc_peering_controller::VpcPeeringDeletion>
{
    state_controller::controller::StateController::builder()
        .database(
            env.pool.clone(),
            env.api.work_lock_manager_handle.clone(),
            &env.api.instrumentation,
        )
        .processor_id("vpc-peering-deletion-test".to_string())
        .services(std::sync::Arc::new(env.pool.clone()))
        .state_handler(std::sync::Arc::new(
            crate::vpc_peering_controller::VpcPeeringDeletion,
        ))
        .build_for_manual_iterations(tokio_util::sync::CancellationToken::new())
        .unwrap()
}

/// Simulates every receiver DPU applying its current network configuration.
async fn acknowledge_peering_receivers(env: &TestEnv, id: VpcPeeringId) {
    let peering = db::vpc_peering::find_by_ids(&env.pool, vec![id])
        .await
        .unwrap()
        .pop()
        .unwrap();
    let receivers = db::vpc_peering::find_receivers(&mut env.db_reader(), &peering)
        .await
        .unwrap();
    for host in receivers {
        for dpu in host.host_snapshot.associated_dpu_machine_ids() {
            api_fixtures::network_configured_with_health(env, &dpu, None).await;
        }
    }
}

async fn create_test_vpcs(
    env: &TestEnv,
    count: i32,
    vtype: Option<VpcVirtualizationType>,
) -> Result<DpuMachineId, Box<dyn std::error::Error>> {
    let default_tenant = default_tenant_config();
    let tenant_organization_id =
        if matches!(vtype, Some(VpcVirtualizationType::Fnn)) && env.config.fnn.is_some() {
            create_fixture_tenant(env, default_tenant.tenant_organization_id.clone()).await?;
            default_tenant.tenant_organization_id
        } else {
            String::new()
        };

    let mut first_segment_id = None;
    for i in 0..count {
        let name = format!("test vpc {}", i + 1); // start from 1 for readability

        let vpc = match vtype {
            Some(vtype) => env
                .api
                .create_vpc(
                    VpcCreationRequest::builder(tenant_organization_id.clone())
                        .metadata(Metadata {
                            name,
                            ..Default::default()
                        })
                        .network_virtualization_type(vtype)
                        .tonic_request(),
                )
                .await
                .unwrap()
                .into_inner(),
            None => env
                .api
                .create_vpc(
                    VpcCreationRequest::builder("")
                        .metadata(Metadata {
                            name,
                            ..Default::default()
                        })
                        .tonic_request(),
                )
                .await
                .unwrap()
                .into_inner(),
        };

        let vpc_id = vpc.id.expect("Expected vpc_id to be present");
        let segment_id = create_tenant_network_segment(
            &env.api,
            Some(vpc_id),
            FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[i as usize],
            &format!("TENANT{}", i + 1),
            true,
        )
        .await;

        if i == 0 {
            first_segment_id = Some(segment_id);
        }

        env.run_network_segment_controller_iteration().await;
    }

    // Create an instance on the first VPC
    let mh = create_managed_host(env).await;
    let instance_network = rpc::InstanceNetworkConfig {
        interfaces: vec![rpc::InstanceInterfaceConfig {
            function_type: rpc::InterfaceFunctionType::Physical as i32,
            network_segment_id: Some(
                first_segment_id.expect("Expected first segment id to be present"),
            ),
            network_details: None,
            device: None,
            device_instance: 0,
            virtual_function_id: None,
            ip_address: None,
            ipv6_interface_config: None,
            routing_profile: None,
            roce_config: None,
        }],
        #[allow(deprecated)]
        auto: false,
        auto_config: None,
    };
    mh.instance_builer(env)
        .network(instance_network)
        .build()
        .await;

    Ok(mh.dpu().id)
}

async fn release_instances_from_vpcs(
    env: &TestEnv,
    vpc_ids: &[VpcId],
) -> Result<(), Box<dyn std::error::Error>> {
    let instance_ids = futures_util::future::join_all(vpc_ids.iter().map(|vpc_id| {
        async move {
            env.api
                .find_instance_ids(
                    rpc::forge::InstanceSearchFilter {
                        vpc_id: Some(vpc_id.to_string()),
                        ..Default::default()
                    }
                    .into_request(),
                )
                .map_ok(|r| r.into_inner().instance_ids)
                .await
                .unwrap()
        }
        .boxed()
    }))
    .await
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();

    if instance_ids.is_empty() {
        return Ok(());
    }

    let instances = env
        .api
        .find_instances_by_ids(rpc::forge::InstancesByIdsRequest { instance_ids }.into_request())
        .await
        .expect("searching for instances should succeed")
        .into_inner()
        .instances;

    let mut machines: HashMap<MachineId, rpc::forge::Machine> = env
        .api
        .find_machines_by_ids(
            rpc::forge::MachinesByIdsRequest {
                machine_ids: instances
                    .iter()
                    .filter_map(|i| i.machine_id)
                    .map(Into::into)
                    .collect(),
                include_history: false,
            }
            .into_request(),
        )
        .await
        .expect("Finding machines should succeed")
        .into_inner()
        .machines
        .into_iter()
        .map(|m| (m.id.unwrap(), m))
        .collect();

    futures_util::future::join_all(instances.into_iter().map(|i| {
        let machine = machines
            .remove(&i.machine_id.unwrap())
            .expect("Should have found machine for instance");
        async move {
            TestManagedHost::from_rpc_machine(&machine, env.api.clone())
                .delete_instance(env, i.id.unwrap())
                .await
        }
        .boxed()
    }))
    .await;

    Ok(())
}

async fn find_vpc_id_by_name(
    env: &TestEnv,
    vpc_name: &str,
) -> Result<VpcId, Box<dyn std::error::Error>> {
    let vpc_id = db::vpc::find_by_name(&env.pool, vpc_name)
        .await?
        .into_iter()
        .next()
        .unwrap()
        .id;
    Ok(vpc_id)
}

async fn get_vpc_peerings(
    env: &TestEnv,
    vpc_id: VpcId,
) -> Result<Response<VpcPeeringList>, Status> {
    let find_ids_request = Request::new(VpcPeeringSearchFilter {
        vpc_id: Some(vpc_id),
    });
    let ids = env
        .api
        .find_vpc_peering_ids(find_ids_request)
        .await?
        .into_inner()
        .vpc_peering_ids;

    let find_by_ids_request = Request::new(VpcPeeringsByIdsRequest {
        vpc_peering_ids: ids,
    });
    env.api.find_vpc_peerings_by_ids(find_by_ids_request).await
}

#[crate::sqlx_test]

async fn test_create_vpc_peering(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;

    create_test_vpcs(&env, 2, None).await?;

    let vpc_id_1 = find_vpc_id_by_name(&env, "test vpc 1").await?;
    let vpc_id_2 = find_vpc_id_by_name(&env, "test vpc 2").await?;

    let vpc_peering_request = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_2),
        id: None,
    });

    let response = env.api.create_vpc_peering(vpc_peering_request).await;

    assert!(response.is_ok());

    Ok(())
}

async fn create_peering_overlap_fixture(
    pool: PgPool,
    gate_enabled: bool,
    existing_policy: Option<VpcPeeringPolicy>,
    source_type: VpcVirtualizationType,
) -> Result<(TestEnv, Vec<rpc::forge::Vpc>), Box<dyn std::error::Error>> {
    let mut config = crate::test_support::default_config::get();
    config.tenant_prefix_overlap_enabled = gate_enabled;
    config.vpc_peering_policy = Some(VpcPeeringPolicy::Mixed);
    config.vpc_peering_policy_on_existing = existing_policy;
    let mut overrides = TestEnvOverrides::with_config(config);
    if source_type == VpcVirtualizationType::Fnn {
        overrides = overrides.with_fnn_config(None);
    }
    overrides.site_prefixes = Some(vec!["10.0.0.0/8".parse()?]);
    overrides.create_network_segments = Some(false);
    let env = create_test_env_with_overrides(pool, overrides).await;
    let mut vpcs = Vec::new();
    for (index, (name, virtualization_type)) in [
        ("receiver", VpcVirtualizationType::EthernetVirtualizer),
        ("segment source", source_type),
        ("retained prefix source", source_type),
    ]
    .into_iter()
    .enumerate()
    {
        let tenant_id = format!("tenant-{index}");
        create_fixture_tenant(&env, tenant_id.clone()).await?;
        vpcs.push(
            env.api
                .create_vpc(
                    VpcCreationRequest::builder(tenant_id)
                        .metadata(Metadata {
                            name: name.to_string(),
                            ..Default::default()
                        })
                        .network_virtualization_type(virtualization_type)
                        .tonic_request(),
                )
                .await?
                .into_inner(),
        );
    }
    let segment_source_id = vpcs[1].id.unwrap();
    create_tenant_network_segment(
        &env.api,
        Some(segment_source_id),
        "10.120.1.1/24".parse()?,
        "direct segment prefix",
        false,
    )
    .await;
    Ok((env, vpcs))
}

/// A VPC prefix precedes a direct segment prefix even when sorting all CIDRs
/// together would put the segment first.
#[crate::sqlx_test]
async fn peering_prefixes_keep_vpc_prefixes_before_segment_prefixes(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, vpcs) =
        create_peering_overlap_fixture(pool, false, None, VpcVirtualizationType::Fnn).await?;
    let source = vpcs[1].id.unwrap();
    env.api
        .create_vpc_prefix(Request::new(rpc::forge::VpcPrefixCreationRequest {
            vpc_id: Some(source),
            config: Some(rpc::forge::VpcPrefixConfig {
                prefix: "10.160.0.0/24".into(),
            }),
            metadata: Some(rpc::forge::Metadata {
                name: "peer prefix".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await?;
    let prefixes =
        db::vpc_peering::get_prefixes_by_vpcs(&mut env.api.db_reader(), &vec![source]).await?;
    assert_eq!(prefixes, ["10.160.0.0/24", "10.120.1.0/24"]);
    Ok(())
}

async fn retain_peering_overlap_prefix(
    txn: &mut sqlx::PgConnection,
    source: &rpc::forge::Vpc,
) -> Result<VpcPrefixId, Box<dyn std::error::Error>> {
    // Separate table constraints permit this mixed-table fixture. Normal
    // prefix creation rejects it; no global exclusion is removed for the test.
    let retained_prefix_id = VpcPrefixId::new();
    let source_version: ConfigVersion = source.version.parse()?;
    let root = db::site_prefix::create_tenant_managed(
        model::site_prefix::NewTenantManagedSitePrefix {
            id: carbide_uuid::site_prefix::SitePrefixId::new(),
            tenant_organization_id: source
                .config
                .as_ref()
                .unwrap()
                .tenant_organization_id
                .parse()?,
            prefix: "10.120.0.0/16".parse()?,
            metadata: Metadata::new_with_default_name(),
        },
        10,
        txn,
    )
    .await?
    .site_prefix;
    db::vpc_prefix::persist(
        NewVpcPrefix {
            id: retained_prefix_id,
            site_prefix_id: Some(root.id),
            vpc_id: source.id.unwrap(),
            overlap_vpc_id: None,
            config: VpcPrefixConfig {
                prefix: "10.120.1.0/24".parse()?,
            },
            metadata: Metadata {
                name: "retained source prefix".to_string(),
                ..Default::default()
            },
        },
        source_version,
        txn,
    )
    .await?;
    let source_version = sqlx::query_scalar("SELECT version FROM vpcs WHERE id = $1")
        .bind(source.id.unwrap())
        .fetch_one(&mut *txn)
        .await?;
    db::vpc_prefix::mark_as_deleted(
        &DeleteVpcPrefix {
            id: retained_prefix_id,
        },
        source_version,
        txn,
    )
    .await?;
    Ok(retained_prefix_id)
}

#[crate::sqlx_test]
async fn vpc_peering_rejects_direct_and_sibling_retained_prefixes(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, vpcs) = create_peering_overlap_fixture(
        pool,
        true,
        None,
        VpcVirtualizationType::EthernetVirtualizer,
    )
    .await?;
    let receiver_id = vpcs[0].id.unwrap();
    let segment_source_id = vpcs[1].id.unwrap();
    let retained_source_id = vpcs[2].id.unwrap();
    env.api
        .create_vpc_peering(Request::new(VpcPeeringCreationRequest {
            id: None,
            vpc_id: Some(receiver_id),
            peer_vpc_id: Some(segment_source_id),
        }))
        .await?;

    let mut txn = env.pool.txn_begin().await?;
    db::tenant_prefix_overlap::lock_checks(&mut txn).await?;
    let blocker_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *txn)
        .await?;
    let retained_prefix_id = retain_peering_overlap_prefix(&mut txn, &vpcs[2]).await?;

    // The public peering request must wait for the prefix transaction, then
    // reject the retained prefix that was not visible before that commit.
    let direct_id = VpcPeeringId::new();
    let direct_create = env
        .api
        .create_vpc_peering(Request::new(VpcPeeringCreationRequest {
            id: Some(direct_id),
            vpc_id: Some(segment_source_id),
            peer_vpc_id: Some(retained_source_id),
        }));
    let commit_prefix = async {
        wait_for_blocked_query(&env.pool, blocker_pid, "tenant_prefix_overlap:checks").await;
        txn.commit().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let (direct_result, commit_result) = tokio::join!(direct_create, commit_prefix);
    commit_result?;

    let sibling_id = VpcPeeringId::new();
    let sibling_result = env
        .api
        .create_vpc_peering(Request::new(VpcPeeringCreationRequest {
            id: Some(sibling_id),
            vpc_id: Some(receiver_id),
            peer_vpc_id: Some(retained_source_id),
        }))
        .await;

    for (scenario, peering_id, result) in [
        (
            "direct receiver waits for prefix commit",
            direct_id,
            direct_result,
        ),
        (
            "receiver already imports an overlapping sibling",
            sibling_id,
            sibling_result,
        ),
    ] {
        let error = result.expect_err(scenario);
        assert_eq!(error.code(), tonic::Code::InvalidArgument, "{scenario}");
        assert_eq!(
            error.message(),
            "the requested prefix overlaps address space that is not eligible for reuse",
            "{scenario}"
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM vpc_peerings WHERE id = $1")
            .bind(peering_id)
            .fetch_one(&env.pool)
            .await?;
        assert_eq!(count, 0, "{scenario}: rejected peering must roll back");
    }
    let retained: bool =
        sqlx::query_scalar("SELECT deleted IS NOT NULL FROM network_vpc_prefixes WHERE id = $1")
            .bind(retained_prefix_id)
            .fetch_one(&env.pool)
            .await?;
    assert!(retained);
    Ok(())
}

#[crate::sqlx_test]
async fn vpc_peering_overlap_gate_off_freezes_new_duplicate_source(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let (env, vpcs) = create_peering_overlap_fixture(
        pool,
        false,
        None,
        VpcVirtualizationType::EthernetVirtualizer,
    )
    .await?;
    let receiver_id = vpcs[0].id.unwrap();
    let source_id = vpcs[1].id.unwrap();
    let peering_id = VpcPeeringId::new();
    let request = VpcPeeringCreationRequest {
        id: Some(peering_id),
        vpc_id: Some(receiver_id),
        peer_vpc_id: Some(source_id),
    };
    env.api
        .create_vpc_peering(Request::new(request.clone()))
        .await?;
    env.api
        .delete_vpc_peering(Request::new(VpcPeeringDeletionRequest {
            id: Some(peering_id),
        }))
        .await?;
    deletion_controller(&env)
        .run_single_iteration_ext(false)
        .await;

    let mut txn = env.pool.txn_begin().await?;
    retain_peering_overlap_prefix(&mut txn, &vpcs[2]).await?;
    txn.commit().await?;
    // The other copy is not a peer. Gate-off still prohibits gaining the
    // source's duplicate address space, not just importing both copies.
    let error = env
        .api
        .create_vpc_peering(Request::new(request))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    assert_eq!(
        error.message(),
        "the requested prefix overlaps address space that is not eligible for reuse",
        "{error}"
    );
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM vpc_peerings WHERE id = $1")
        .bind(peering_id)
        .fetch_one(&env.pool)
        .await?;
    assert_eq!(count, 0);
    Ok(())
}

/// Verifies an ETV receiver cannot become FNN when `exclusive` would activate
/// legacy peerings whose imported VNIs expose overlapping address space.
#[crate::sqlx_test]
async fn active_peerings_block_receiver_vpc_type_changes(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Build two FNN sources with the same retained prefix while their legacy
    // ETV receiver does not import either VNI.
    let (env, vpcs) = create_peering_overlap_fixture(
        pool,
        true,
        Some(VpcPeeringPolicy::Exclusive),
        VpcVirtualizationType::Fnn,
    )
    .await?;
    let receiver_id = vpcs[0].id.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    retain_peering_overlap_prefix(&mut txn, &vpcs[2]).await?;

    // Reconstruct legacy ETV/FNN rows that current creation admission rejects.
    // They import no peer VNIs while the receiver is ETV, but both become
    // active under `exclusive` if the receiver changes to FNN.
    for source in &vpcs[1..] {
        db::vpc_peering::create(
            &mut txn,
            receiver_id,
            source.id.unwrap(),
            VpcPeeringId::new(),
        )
        .await?;
    }
    txn.commit().await?;

    // Becoming FNN would activate both imports, so admission must reject the
    // change before the receiver exposes duplicate routes.
    let error = env
        .api
        .update_vpc_virtualization(Request::new(rpc::forge::VpcUpdateVirtualizationRequest {
            id: Some(receiver_id),
            if_version_match: None,
            network_virtualization_type: Some(VpcVirtualizationType::Fnn as i32),
        }))
        .await
        .expect_err("active peerings must not expose overlapping peer VNIs");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        error.message(),
        "the requested prefix overlaps address space that is not eligible for reuse"
    );

    // Read through the public API to prove the rejected update left the
    // receiver on ETV rather than trusting the mutation response alone.
    let persisted = env
        .api
        .find_vpcs_by_ids(Request::new(rpc::forge::VpcsByIdsRequest {
            vpc_ids: vec![receiver_id],
        }))
        .await?
        .into_inner()
        .vpcs
        .pop()
        .expect("receiver VPC must remain persisted");
    assert_eq!(
        persisted
            .config
            .expect("receiver VPC config must be populated")
            .network_virtualization_type,
        Some(VpcVirtualizationType::EthernetVirtualizer as i32)
    );
    Ok(())
}

/// Verifies stored peerings do not block an ETV receiver from becoming FNN
/// when the effective existing-peering policy keeps every import inactive.
#[crate::sqlx_test]
async fn inactive_peerings_do_not_block_vpc_type_changes(
    pool: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Use the same overlapping FNN sources as the rejection case so `none` is
    // the only reason this type change remains safe.
    let (env, vpcs) = create_peering_overlap_fixture(
        pool,
        true,
        Some(VpcPeeringPolicy::None),
        VpcVirtualizationType::Fnn,
    )
    .await?;
    let receiver_id = vpcs[0].id.unwrap();
    let mut txn = env.pool.txn_begin().await?;
    retain_peering_overlap_prefix(&mut txn, &vpcs[2]).await?;
    txn.commit().await?;

    // Preserve legacy cross-virtualizer rows without going through creation
    // admission. The explicit `none` policy keeps every peer import inactive,
    // so changing the receiver type cannot expose the overlapping sources.
    let mut txn = env.pool.txn_begin().await?;
    for source in &vpcs[1..] {
        db::vpc_peering::create(
            &mut txn,
            receiver_id,
            source.id.unwrap(),
            VpcPeeringId::new(),
        )
        .await?;
    }
    txn.commit().await?;

    // The mutation must succeed, and a subsequent public find must show FNN.
    // This proves inactive legacy rows neither expand nor block address space.
    env.api
        .update_vpc_virtualization(Request::new(rpc::forge::VpcUpdateVirtualizationRequest {
            id: Some(receiver_id),
            if_version_match: None,
            network_virtualization_type: Some(VpcVirtualizationType::Fnn as i32),
        }))
        .await
        .expect("inactive peerings must not expand the receiver's address space");
    let persisted = env
        .api
        .find_vpcs_by_ids(Request::new(rpc::forge::VpcsByIdsRequest {
            vpc_ids: vec![receiver_id],
        }))
        .await?
        .into_inner()
        .vpcs
        .pop()
        .expect("receiver VPC must remain persisted");
    assert_eq!(
        persisted
            .config
            .expect("persisted VPC config must be populated")
            .network_virtualization_type,
        Some(VpcVirtualizationType::Fnn as i32)
    );
    Ok(())
}

#[crate::sqlx_test]
// Test creation, get, and deletion of vpc_peer
async fn test_vpc_peering_full(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    create_test_vpcs(&env, 3, None).await?;

    let vpc_id_1 = find_vpc_id_by_name(&env, "test vpc 1").await?;
    let vpc_id_2 = find_vpc_id_by_name(&env, "test vpc 2").await?;
    let vpc_id_3 = find_vpc_id_by_name(&env, "test vpc 3").await?;

    let id = Some(VpcPeeringId::from(Uuid::new_v4()));
    let vpc_peering_request_12 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_2),
        id,
    });
    let response_12 = env.api.create_vpc_peering(vpc_peering_request_12).await;
    assert!(response_12.is_ok());
    let vpc_peering_12_id = response_12.unwrap().into_inner().id;

    // Recreate should fail
    let vpc_peering_request_12 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_2),
        id: None,
    });
    let response_12 = env.api.create_vpc_peering(vpc_peering_request_12).await;
    assert!(response_12.is_err());

    // This should fail because the id is already in use
    let vpc_peering_request_same_id = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_3),
        peer_vpc_id: Some(vpc_id_1),
        id,
    });
    let response_same_id = env
        .api
        .create_vpc_peering(vpc_peering_request_same_id)
        .await;
    assert!(response_same_id.is_err());
    println!("response_same_id: {:?}", response_same_id);

    let vpc_peering_request_13 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_3),
        id: None,
    });
    let response_13 = env.api.create_vpc_peering(vpc_peering_request_13).await;
    assert!(response_13.is_ok());
    let vpc_peering_13_id = response_13.unwrap().into_inner().id;

    let get_response = get_vpc_peerings(&env, vpc_id_1).await;
    assert!(get_response.is_ok());
    let vpc_peering_list = get_response.unwrap().into_inner();
    assert_eq!(vpc_peering_list.vpc_peerings.len(), 2);

    let vpc_peering_delete_request = Request::new(VpcPeeringDeletionRequest {
        id: vpc_peering_12_id,
    });
    let delete_response = env.api.delete_vpc_peering(vpc_peering_delete_request).await;
    assert!(delete_response.is_ok());

    acknowledge_peering_receivers(&env, vpc_peering_12_id.unwrap()).await;
    deletion_controller(&env)
        .run_single_iteration_ext(false)
        .await;

    let get_response = get_vpc_peerings(&env, vpc_id_1).await;
    assert!(get_response.is_ok());
    let vpc_peering_list = get_response.unwrap().into_inner();
    assert_eq!(vpc_peering_list.vpc_peerings.len(), 1);

    let vpc_peering_delete_request = Request::new(VpcPeeringDeletionRequest {
        id: vpc_peering_13_id,
    });
    let delete_response = env.api.delete_vpc_peering(vpc_peering_delete_request).await;
    assert!(delete_response.is_ok());

    acknowledge_peering_receivers(&env, vpc_peering_13_id.unwrap()).await;
    deletion_controller(&env)
        .run_single_iteration_ext(false)
        .await;

    let get_response = get_vpc_peerings(&env, vpc_id_1).await;
    assert!(get_response.is_ok());
    let vpc_peering_list = get_response.unwrap().into_inner();
    assert_eq!(vpc_peering_list.vpc_peerings.len(), 0);

    // Recreate
    let vpc_peering_request_12 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_2),
        id: None,
    });
    let response_12 = env.api.create_vpc_peering(vpc_peering_request_12).await;
    assert!(response_12.is_ok());

    let vpc_peering_request_13 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_3),
        id: None,
    });
    env.api
        .create_vpc_peering(vpc_peering_request_13)
        .await
        .ok();

    let vpc_peering_list = get_vpc_peerings(&env, vpc_id_1).await.unwrap().into_inner();
    assert_eq!(vpc_peering_list.vpc_peerings.len(), 2);

    release_instances_from_vpcs(&env, &[vpc_id_1, vpc_id_2, vpc_id_3]).await?;

    for peering in vpc_peering_list.vpc_peerings {
        env.api
            .delete_vpc_peering(Request::new(VpcPeeringDeletionRequest { id: peering.id }))
            .await?;
    }
    deletion_controller(&env)
        .run_single_iteration_ext(false)
        .await;

    let vpc_delete_response = env
        .api
        .delete_vpc(tonic::Request::new(rpc::forge::VpcDeletionRequest {
            id: Some(vpc_id_1),
        }))
        .await;
    assert!(vpc_delete_response.is_ok());

    let get_response = get_vpc_peerings(&env, vpc_id_1).await;
    assert!(get_response.is_ok());

    let vpc_peering_list = get_response.unwrap().into_inner();
    assert_eq!(vpc_peering_list.vpc_peerings.len(), 0);

    Ok(())
}

#[crate::sqlx_test]
// Test creation, get, and deletion of vpc_peering
async fn test_vpc_peering_constraint(pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    create_test_vpcs(&env, 3, None).await?;

    let vpc_id_1 = find_vpc_id_by_name(&env, "test vpc 1").await?;
    let vpc_id_2 = find_vpc_id_by_name(&env, "test vpc 2").await?;

    let vpc_peering_request_12 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_2),
        id: Some(VpcPeeringId::from(Uuid::new_v4())),
    });
    let response_12 = env.api.create_vpc_peering(vpc_peering_request_12).await;
    assert!(response_12.is_ok());

    // Create should fail for same pair of VPC in different order
    let vpc_peering_request_21 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_2),
        peer_vpc_id: Some(vpc_id_1),
        id: None,
    });
    let response_21 = env.api.create_vpc_peering(vpc_peering_request_21).await;
    assert!(response_21.is_err());

    let fake_vpc_id: VpcId = "deadbeef-dead-beef-dead-beefdeadbeef".parse().unwrap();

    // Create should fail if two VPC ids provided are identical
    let dup_vpc_id_request = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_1),
        id: None,
    });
    let response = env.api.create_vpc_peering(dup_vpc_id_request).await;
    assert!(response.is_err());

    // Test foreign key constraint: create should fail if either VPC id does not exist in 'vpcs' table
    let fake_vpc_id_request = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(fake_vpc_id),
        id: None,
    });
    let response = env.api.create_vpc_peering(fake_vpc_id_request).await;
    assert!(response.is_err());

    Ok(())
}

async fn create_vpc_peering(
    env: &TestEnv,
    vtype1: VpcVirtualizationType,
    vtype2: VpcVirtualizationType,
) -> Result<(VpcId, VpcId, u32, u32, DpuMachineId), Box<dyn std::error::Error>> {
    let default_tenant = default_tenant_config();
    let peer_tenant_organization_id = "Tenant2";
    let use_fixture_tenants = env.config.fnn.is_some()
        && (vtype1 == VpcVirtualizationType::Fnn || vtype2 == VpcVirtualizationType::Fnn);

    if use_fixture_tenants {
        create_fixture_tenant(env, default_tenant.tenant_organization_id.clone()).await?;
        create_fixture_tenant(env, peer_tenant_organization_id).await?;
    }

    let (vpc_id, vpc_vni, segment_id, peer_vpc_id, peer_vpc_vni, _peer_segment_id) =
        if use_fixture_tenants {
            env.create_vpc_and_peer_vpc_with_tenant_segments_for_tenants(
                &default_tenant.tenant_organization_id,
                vtype1,
                peer_tenant_organization_id,
                vtype2,
            )
            .await
        } else {
            env.create_vpc_and_peer_vpc_with_tenant_segments(vtype1, vtype2)
                .await
        };
    let vpc_id = vpc_id.expect("Expected vpc_id to be Some, but was None");
    let peer_vpc_id = peer_vpc_id.expect("Expected peer_vpc_id to be Some, but was None");
    let vpc_vni = vpc_vni.expect("Expected vpc_vni to be Some, but was None");
    let peer_vpc_vni = peer_vpc_vni.expect("Expected vpc_vni to be Some, but was None");

    // Creating VPC peering between two VPCs
    let vpc_peering_request = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id),
        peer_vpc_id: Some(peer_vpc_id),
        id: None,
    });
    let _ = env.api.create_vpc_peering(vpc_peering_request).await?;

    let dpu_machine_id = allocate_instance_on_segment(env, segment_id).await;

    Ok((vpc_id, peer_vpc_id, vpc_vni, peer_vpc_vni, dpu_machine_id))
}

/// Attaches a tenant instance to the chosen segment so DPU configuration tests
/// exercise the VPC's effective peering policy on an active tenant interface.
async fn allocate_instance_on_segment(env: &TestEnv, segment_id: NetworkSegmentId) -> DpuMachineId {
    // A managed host supplies the real DPU identity used by the config request.
    let mh = create_managed_host(env).await;

    // Add an instance
    let instance_network = rpc::InstanceNetworkConfig {
        interfaces: vec![rpc::InstanceInterfaceConfig {
            function_type: rpc::InterfaceFunctionType::Physical as i32,
            network_segment_id: Some(segment_id),
            network_details: None,
            device: None,
            device_instance: 0,
            virtual_function_id: None,
            ip_address: None,
            ipv6_interface_config: None,
            routing_profile: None,
            roce_config: None,
        }],
        #[allow(deprecated)]
        auto: false,
        auto_config: None,
    };

    // Persist the attachment before returning the DPU that must render it.
    mh.instance_builer(env)
        .network(instance_network)
        .build()
        .await;

    mh.dpu().id
}

#[crate::sqlx_test]
async fn test_vpc_peering_network_config(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env =
        create_test_env_with_overrides(pool, TestEnvOverrides::default().with_fnn_config(None))
            .await;
    let (_, _, _, peer_vpc_vni, dpu_machine_id) =
        create_vpc_peering(&env, VpcVirtualizationType::Fnn, VpcVirtualizationType::Fnn).await?;

    let response = env
        .api
        .get_managed_host_network_config(tonic::Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(dpu_machine_id),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.tenant_interfaces.len(), 1);
    assert_eq!(response.tenant_interfaces[0].vpc_peer_prefixes.len(), 1);
    assert_eq!(response.tenant_interfaces[0].vpc_peer_vnis.len(), 1);
    assert_eq!(response.tenant_interfaces[0].vpc_peer_vnis[0], peer_vpc_vni);

    Ok(())
}

/// Verifies an existing-peering override disables both prefix and VNI imports,
/// so stored compatible peerings cannot bypass the operator's disabled policy.
#[crate::sqlx_test]
async fn existing_policy_none_disables_fnn_peer_imports(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Permit peering creation while disabling activation of the stored row.
    let mut config = crate::test_support::default_config::get();
    config.vpc_peering_policy_on_existing = Some(VpcPeeringPolicy::None);
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_fnn_config(None),
    )
    .await;

    // A real FNN peering and attached instance exercise public DPU response wiring.
    let (_, _, _, _, dpu_machine_id) =
        create_vpc_peering(&env, VpcVirtualizationType::Fnn, VpcVirtualizationType::Fnn).await?;
    let response = env
        .api
        .get_managed_host_network_config(Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(dpu_machine_id),
        }))
        .await?
        .into_inner();
    // The authoritative empty lists must disable imports without losing the interface.
    assert_eq!(response.tenant_interfaces.len(), 1);
    assert!(response.vpc_peer_vnis_authoritative);
    assert!(response.tenant_interfaces[0].vpc_peer_prefixes.is_empty());
    assert!(response.tenant_interfaces[0].vpc_peer_vnis.is_empty());

    Ok(())
}

/// Verifies incompatible FNN/ETV creation uses the capability error contract,
/// including when site policy could otherwise produce a different rejection.
async fn assert_fnn_etv_peering_is_invalid(
    env: &TestEnv,
) -> Result<(), Box<dyn std::error::Error>> {
    // Exercise public creation so the assertion protects validation precedence.
    let error = create_vpc_peering(
        env,
        VpcVirtualizationType::Fnn,
        VpcVirtualizationType::EthernetVirtualizer,
    )
    .await
    .expect_err("incompatible virtualization types cannot be peered");
    // Check the gRPC classification rather than only the formatted error chain.
    let status = error
        .downcast_ref::<Status>()
        .expect("peering rejection must be a gRPC status");
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(
        status.message().contains("cannot be peered"),
        "unexpected error: {status}"
    );
    Ok(())
}

/// Verifies deprecated Mixed policy cannot bypass the FNN/ETV compatibility boundary.
#[crate::sqlx_test]
async fn mixed_policy_rejects_fnn_etv_peering(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Deprecated Mixed must use the same compatibility boundary as Exclusive.
    let mut config = crate::test_support::default_config::get();
    config.vpc_peering_policy = Some(VpcPeeringPolicy::Mixed);
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_fnn_config(None),
    )
    .await;

    // An incompatible pair must fail before it can become a stored peering.
    assert_fnn_etv_peering_is_invalid(&env).await?;

    Ok(())
}

/// Verifies capability rejection takes precedence over disabled site policy,
/// preserving InvalidArgument for an intrinsically incompatible VPC pair.
#[crate::sqlx_test]
async fn disabled_policy_rejects_fnn_etv_peering_as_invalid(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Make both rejection reasons applicable so their precedence is observable.
    let mut config = crate::test_support::default_config::get();
    config.vpc_peering_policy = Some(VpcPeeringPolicy::None);
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_fnn_config(None),
    )
    .await;

    // The incompatible-pair error must win over the disabled-policy precondition.
    assert_fnn_etv_peering_is_invalid(&env).await?;

    Ok(())
}

/// Verifies a disabled site rejects an otherwise compatible peering as a precondition failure.
#[crate::sqlx_test]
async fn disabled_policy_rejects_compatible_peering_as_failed_precondition(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Use a compatible pair so only the disabled site policy can reject it.
    let mut config = crate::test_support::default_config::get();
    config.vpc_peering_policy = Some(VpcPeeringPolicy::None);
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    create_test_vpcs(&env, 2, None).await?;

    // Public creation must report a policy precondition, not a capability error.
    let error = env
        .api
        .create_vpc_peering(Request::new(VpcPeeringCreationRequest {
            vpc_id: Some(find_vpc_id_by_name(&env, "test vpc 1").await?),
            peer_vpc_id: Some(find_vpc_id_by_name(&env, "test vpc 2").await?),
            id: None,
        }))
        .await
        .expect_err("disabled peering must reject a compatible pair");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);

    Ok(())
}

/// Verifies retained Mixed FNN/ETV peerings contribute no active route imports,
/// so old admission rules cannot bypass the current compatibility boundary.
#[crate::sqlx_test]
async fn deprecated_mixed_policy_does_not_activate_existing_fnn_etv_peering(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep both policy settings on the deprecated value to exercise compatibility.
    let mut config = crate::test_support::default_config::get();
    config.vpc_peering_policy = Some(VpcPeeringPolicy::Mixed);
    config.vpc_peering_policy_on_existing = Some(VpcPeeringPolicy::Mixed);
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_fnn_config(None),
    )
    .await;

    // Build both virtualization types before inserting the legacy peering row.
    let first_tenant = default_tenant_config().tenant_organization_id;
    let second_tenant = "Tenant2";
    create_fixture_tenant(&env, first_tenant.clone()).await?;
    create_fixture_tenant(&env, second_tenant).await?;
    let (fnn_vpc_id, _, fnn_segment_id, etv_vpc_id, _, _) = env
        .create_vpc_and_peer_vpc_with_tenant_segments_for_tenants(
            &first_tenant,
            VpcVirtualizationType::Fnn,
            second_tenant,
            VpcVirtualizationType::EthernetVirtualizer,
        )
        .await;

    // Simulate a row retained from a release where Mixed admitted this pair.
    let mut txn = env.pool.txn_begin().await?;
    db::vpc_peering::create(
        &mut txn,
        fnn_vpc_id.unwrap(),
        etv_vpc_id.unwrap(),
        VpcPeeringId::new(),
    )
    .await?;
    txn.commit().await?;

    // Render a real tenant interface to prove the retained row stays inactive.
    let dpu_machine_id = allocate_instance_on_segment(&env, fnn_segment_id).await;
    let response = env
        .api
        .get_managed_host_network_config(Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(dpu_machine_id),
        }))
        .await?
        .into_inner();
    // Neither the legacy prefix list nor the current VNI list may reactivate it.
    assert_eq!(response.tenant_interfaces.len(), 1);
    assert!(response.tenant_interfaces[0].vpc_peer_prefixes.is_empty());
    assert!(response.tenant_interfaces[0].vpc_peer_vnis.is_empty());

    Ok(())
}

#[crate::sqlx_test]
async fn test_vpc_peering_network_config_exclusive_etv(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = api_fixtures::create_test_env(pool).await;

    let (_, _, _, _, dpu_machine_id) = create_vpc_peering(
        &env,
        VpcVirtualizationType::EthernetVirtualizer,
        VpcVirtualizationType::EthernetVirtualizer,
    )
    .await?;

    let response = env
        .api
        .get_managed_host_network_config(tonic::Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(dpu_machine_id),
        }))
        .await
        .unwrap()
        .into_inner();

    assert_eq!(response.tenant_interfaces.len(), 1);
    assert_eq!(response.tenant_interfaces[0].vpc_peer_prefixes.len(), 1);
    assert_eq!(response.tenant_interfaces[0].vpc_peer_vnis.len(), 0);

    Ok(())
}

/// ETV permission removal must be acknowledged before its peer VPC releases a VNI.
#[crate::sqlx_test]
async fn etv_peering_removal_must_finish_before_vpc_deletion(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = api_fixtures::create_test_env(pool).await;
    let (vpc_id, peer_vpc_id, _, peer_vni, dpu_machine_id) = create_vpc_peering(
        &env,
        VpcVirtualizationType::EthernetVirtualizer,
        VpcVirtualizationType::EthernetVirtualizer,
    )
    .await?;

    let get_response = get_vpc_peerings(&env, vpc_id).await;
    assert!(get_response.is_ok());
    let vpc_peering_list = get_response.unwrap().into_inner();
    assert_eq!(vpc_peering_list.vpc_peerings.len(), 1);
    let peering_id = vpc_peering_list.vpc_peerings[0].id.unwrap();

    let response = env
        .api
        .get_managed_host_network_config(tonic::Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(dpu_machine_id),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.tenant_interfaces.len(), 1);
    assert_eq!(response.tenant_interfaces[0].vpc_peer_prefixes.len(), 1);
    assert_eq!(response.tenant_interfaces[0].vpc_peer_vnis.len(), 0);

    let vpc_delete_response = env
        .api
        .delete_vpc(tonic::Request::new(rpc::forge::VpcDeletionRequest {
            id: Some(peer_vpc_id),
        }))
        .await;
    let error = vpc_delete_response.expect_err("the receiver still imports this VPC");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("delete its peerings"));

    let mut txn = env.pool.txn_begin().await?;
    assert_eq!(
        db::resource_pool::find_owned_allocation(
            &env.common_pools.ethernet.pool_vpc_vni,
            &mut txn,
            model::resource_pool::OwnerType::Vpc,
            &peer_vpc_id.to_string(),
        )
        .await?,
        Some(i32::try_from(peer_vni)?)
    );
    txn.commit().await?;

    env.api
        .delete_vpc_peering(Request::new(VpcPeeringDeletionRequest {
            id: Some(peering_id),
        }))
        .await?;
    deletion_controller(&env)
        .run_single_iteration_ext(false)
        .await;

    let get_response = get_vpc_peerings(&env, vpc_id).await;
    assert!(get_response.is_ok());
    let vpc_peering_list = get_response.unwrap().into_inner();
    assert_eq!(vpc_peering_list.vpc_peerings.len(), 1);
    assert_eq!(
        vpc_peering_list.vpc_peerings[0].state(),
        rpc::forge::VpcPeeringState::Deleting
    );
    deletion::stored_wait(&env, peering_id).await;

    let response = env
        .api
        .get_managed_host_network_config(tonic::Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(dpu_machine_id),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.tenant_interfaces.len(), 1);
    assert_eq!(response.tenant_interfaces[0].vpc_peer_prefixes.len(), 0);
    assert_eq!(response.tenant_interfaces[0].vpc_peer_vnis.len(), 0);

    api_fixtures::network_configured_with_health(&env, &dpu_machine_id, None).await;
    deletion_controller(&env)
        .run_single_iteration_ext(false)
        .await;
    assert!(
        get_vpc_peerings(&env, vpc_id)
            .await?
            .into_inner()
            .vpc_peerings
            .is_empty()
    );
    env.api
        .delete_vpc(Request::new(rpc::forge::VpcDeletionRequest {
            id: Some(peer_vpc_id),
        }))
        .await?;
    let mut txn = env.pool.txn_begin().await?;
    assert!(
        db::resource_pool::find_owned_allocation(
            &env.common_pools.ethernet.pool_vpc_vni,
            &mut txn,
            model::resource_pool::OwnerType::Vpc,
            &peer_vpc_id.to_string(),
        )
        .await?
        .is_none()
    );
    txn.commit().await?;

    Ok(())
}

#[crate::sqlx_test]
async fn test_vpc_peering_network_config_ordered_peerings(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env =
        create_test_env_with_overrides(pool, TestEnvOverrides::default().with_fnn_config(None))
            .await;

    let dpu_machine_id = create_test_vpcs(&env, 4, Some(VpcVirtualizationType::Fnn)).await?;
    let vpc_id_1 = find_vpc_id_by_name(&env, "test vpc 1").await?;
    let vpc_id_2 = find_vpc_id_by_name(&env, "test vpc 2").await?;
    let vpc_id_3 = find_vpc_id_by_name(&env, "test vpc 3").await?;
    let vpc_id_4 = find_vpc_id_by_name(&env, "test vpc 4").await?;

    let peer_vpc_vni_2 = db::vpc::find_by_name(&env.pool, "test vpc 2")
        .await?
        .into_iter()
        .next()
        .and_then(|vpc| vpc.status.vni)
        .expect("Expected peer vpc 2 vni to be present") as u32;
    let peer_vpc_vni_3 = db::vpc::find_by_name(&env.pool, "test vpc 3")
        .await?
        .into_iter()
        .next()
        .and_then(|vpc| vpc.status.vni)
        .expect("Expected peer vpc 3 vni to be present") as u32;
    let peer_vpc_vni_4 = db::vpc::find_by_name(&env.pool, "test vpc 4")
        .await?
        .into_iter()
        .next()
        .and_then(|vpc| vpc.status.vni)
        .expect("Expected peer vpc 4 vni to be present") as u32;

    // Create VPC Peering between VPC 1 and VPC 2
    let vpc_peering_request_12 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_2),
        id: None,
    });
    let _ = env.api.create_vpc_peering(vpc_peering_request_12).await?;

    // Create VPC Peering between VPC 1 and VPC 3
    let vpc_peering_request_13 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_3),
        id: None,
    });
    let _ = env.api.create_vpc_peering(vpc_peering_request_13).await?;

    // Create VPC Peering between VPC 1 and VPC 4
    let vpc_peering_request_14 = Request::new(VpcPeeringCreationRequest {
        vpc_id: Some(vpc_id_1),
        peer_vpc_id: Some(vpc_id_4),
        id: None,
    });
    let _ = env.api.create_vpc_peering(vpc_peering_request_14).await?;

    let response = env
        .api
        .get_managed_host_network_config(tonic::Request::new(ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(dpu_machine_id),
        }))
        .await?
        .into_inner();

    assert_eq!(response.tenant_interfaces.len(), 1);
    let peer_vnis = &response.tenant_interfaces[0].vpc_peer_vnis;
    assert_eq!(peer_vnis.len(), 3);
    assert!(peer_vnis.contains(&peer_vpc_vni_2));
    assert!(peer_vnis.contains(&peer_vpc_vni_3));
    assert!(peer_vnis.contains(&peer_vpc_vni_4));

    let mut expected_peer_vnis = peer_vnis.clone();
    expected_peer_vnis.sort_unstable();
    assert_eq!(*peer_vnis, expected_peer_vnis);

    let peer_prefixes = &response.tenant_interfaces[0].vpc_peer_prefixes;
    assert_eq!(peer_prefixes.len(), 3);
    let mut expected_peer_prefixes = peer_prefixes.clone();
    expected_peer_prefixes.sort_unstable();
    assert_eq!(*peer_prefixes, expected_peer_prefixes);

    Ok(())
}

#[crate::sqlx_test]
async fn flat_vpc_can_peer_with_etv_under_exclusive_policy(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Flat VPCs short-circuit the ETV<->FNN exclusion under Exclusive policy
    // because Flat VPCs do not own a Carbide-managed data plane.
    let env = api_fixtures::create_test_env(pool).await;

    let (_, etv_vpc) = api_fixtures::vpc::create_vpc(
        &env,
        "etv".to_string(),
        Some(FIXTURE_TENANT_ORG_ID.to_string()),
        None,
    )
    .await;
    let (_, flat_vpc) = api_fixtures::vpc::create_flat_vpc(
        &env,
        "flat".to_string(),
        Some(FIXTURE_TENANT_ORG_ID.to_string()),
    )
    .await;

    env.api
        .create_vpc_peering(Request::new(VpcPeeringCreationRequest {
            vpc_id: etv_vpc.id,
            peer_vpc_id: flat_vpc.id,
            id: None,
        }))
        .await
        .expect("Flat <-> ETV peering must be allowed under Exclusive policy");

    // The create returning Ok only says the RPC didn't error. Read the peering back --
    // and from *both* sides, because `find_vpc_peering_ids` filters on a single
    // `vpc_id` while the row stores an ordered (vpc_id, peer_vpc_id) pair, so whether
    // the flat side sees its own peering is a separate question.
    let peerings = get_vpc_peerings(&env, etv_vpc.id.unwrap())
        .await?
        .into_inner()
        .vpc_peerings;
    assert_eq!(peerings.len(), 1);
    // The stored row does not preserve the order the peering was created in, so assert
    // the pair connects the two VPCs without assuming which side landed in `vpc_id`.
    let pair = (peerings[0].vpc_id, peerings[0].peer_vpc_id);
    assert!(
        pair == (etv_vpc.id, flat_vpc.id) || pair == (flat_vpc.id, etv_vpc.id),
        "peering should connect the two VPCs, got {pair:?}"
    );

    let from_flat = get_vpc_peerings(&env, flat_vpc.id.unwrap())
        .await?
        .into_inner()
        .vpc_peerings;
    assert_eq!(
        from_flat.len(),
        1,
        "the flat side should see the peering too"
    );
    let pair = (from_flat[0].vpc_id, from_flat[0].peer_vpc_id);
    assert!(
        pair == (etv_vpc.id, flat_vpc.id) || pair == (flat_vpc.id, etv_vpc.id),
        "the reverse lookup should name the same pair, got {pair:?}"
    );

    Ok(())
}

#[crate::sqlx_test]
async fn flat_vpc_can_peer_with_fnn_under_exclusive_policy(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Same short-circuit as the ETV case, but on the FNN side: Flat VPCs are
    // peer-policy-neutral.
    let env =
        create_test_env_with_overrides(pool, TestEnvOverrides::default().with_fnn_config(None))
            .await;

    // Register the tenant required by the FNN side of the peering.
    create_fixture_tenant(&env, FIXTURE_TENANT_ORG_ID).await?;

    let fnn_vpc = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .metadata(Metadata {
                    name: "fnn".to_string(),
                    ..Default::default()
                })
                .network_virtualization_type(VpcVirtualizationType::Fnn)
                .tonic_request(),
        )
        .await?
        .into_inner();
    let (_, flat_vpc) = api_fixtures::vpc::create_flat_vpc(
        &env,
        "flat".to_string(),
        Some(FIXTURE_TENANT_ORG_ID.to_string()),
    )
    .await;

    env.api
        .create_vpc_peering(Request::new(VpcPeeringCreationRequest {
            vpc_id: fnn_vpc.id,
            peer_vpc_id: flat_vpc.id,
            id: None,
        }))
        .await
        .expect("Flat <-> FNN peering must be allowed under Exclusive policy");

    // The create returning Ok only says the RPC didn't error. Read the peering back --
    // and from *both* sides, because `find_vpc_peering_ids` filters on a single
    // `vpc_id` while the row stores an ordered (vpc_id, peer_vpc_id) pair, so whether
    // the flat side sees its own peering is a separate question.
    let peerings = get_vpc_peerings(&env, fnn_vpc.id.unwrap())
        .await?
        .into_inner()
        .vpc_peerings;
    assert_eq!(peerings.len(), 1);
    // The stored row does not preserve the order the peering was created in, so assert
    // the pair connects the two VPCs without assuming which side landed in `vpc_id`.
    let pair = (peerings[0].vpc_id, peerings[0].peer_vpc_id);
    assert!(
        pair == (fnn_vpc.id, flat_vpc.id) || pair == (flat_vpc.id, fnn_vpc.id),
        "peering should connect the two VPCs, got {pair:?}"
    );

    let from_flat = get_vpc_peerings(&env, flat_vpc.id.unwrap())
        .await?
        .into_inner()
        .vpc_peerings;
    assert_eq!(
        from_flat.len(),
        1,
        "the flat side should see the peering too"
    );
    let pair = (from_flat[0].vpc_id, from_flat[0].peer_vpc_id);
    assert!(
        pair == (fnn_vpc.id, flat_vpc.id) || pair == (flat_vpc.id, fnn_vpc.id),
        "the reverse lookup should name the same pair, got {pair:?}"
    );

    Ok(())
}

#[crate::sqlx_test]
async fn flat_vpc_can_peer_with_flat_under_exclusive_policy(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Flat <-> Flat is structurally identical: no overlay state to mediate.
    let env = api_fixtures::create_test_env(pool).await;

    let (_, flat_a) = api_fixtures::vpc::create_flat_vpc(
        &env,
        "flat-a".to_string(),
        Some(FIXTURE_TENANT_ORG_ID.to_string()),
    )
    .await;
    let (_, flat_b) = api_fixtures::vpc::create_flat_vpc(
        &env,
        "flat-b".to_string(),
        Some(FIXTURE_TENANT_ORG_ID.to_string()),
    )
    .await;

    env.api
        .create_vpc_peering(Request::new(VpcPeeringCreationRequest {
            vpc_id: flat_a.id,
            peer_vpc_id: flat_b.id,
            id: None,
        }))
        .await
        .expect("Flat <-> Flat peering must be allowed under Exclusive policy");

    // The create returning Ok only says the RPC didn't error. Read the peering back --
    // and from *both* sides, because `find_vpc_peering_ids` filters on a single
    // `vpc_id` while the row stores an ordered (vpc_id, peer_vpc_id) pair, so whether
    // the flat side sees its own peering is a separate question.
    let peerings = get_vpc_peerings(&env, flat_a.id.unwrap())
        .await?
        .into_inner()
        .vpc_peerings;
    assert_eq!(peerings.len(), 1);
    // The stored row does not preserve the order the peering was created in, so assert
    // the pair connects the two VPCs without assuming which side landed in `vpc_id`.
    let pair = (peerings[0].vpc_id, peerings[0].peer_vpc_id);
    assert!(
        pair == (flat_a.id, flat_b.id) || pair == (flat_b.id, flat_a.id),
        "peering should connect the two VPCs, got {pair:?}"
    );

    let from_peer = get_vpc_peerings(&env, flat_b.id.unwrap())
        .await?
        .into_inner()
        .vpc_peerings;
    assert_eq!(from_peer.len(), 1, "the peer side should see it too");
    let pair = (from_peer[0].vpc_id, from_peer[0].peer_vpc_id);
    assert!(
        pair == (flat_a.id, flat_b.id) || pair == (flat_b.id, flat_a.id),
        "the reverse lookup should name the same pair, got {pair:?}"
    );

    Ok(())
}
