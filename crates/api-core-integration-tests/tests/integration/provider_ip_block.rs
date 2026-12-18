// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_test_harness::prelude::*;
use pb::provider_prefix_selection::Value;
use rpc::forge as pb;
use tonic::{Code, Request};

fn id() -> rpc::common::Uuid {
    rpc::common::Uuid {
        value: uuid::Uuid::new_v4().to_string(),
    }
}

fn allocation(
    tenant: &str,
    source: &rpc::common::Uuid,
    selection: Value,
) -> pb::CreateProviderIpAllocationRequest {
    pb::CreateProviderIpAllocationRequest {
        allocation_id: Some(id()),
        tenant_organization_id: tenant.into(),
        grants: vec![pb::ProviderIpGrantRequest {
            id: Some(id()),
            source_id: Some(source.clone()),
            constraint_id: Some(id()),
            selection: Some(pb::ProviderPrefixSelection {
                value: Some(selection),
            }),
            ..Default::default()
        }],
    }
}

async fn tenant(api: &Api, name: &str) {
    api.create_tenant(Request::new(pb::CreateTenantRequest {
        organization_id: name.into(),
        metadata: Some(pb::Metadata {
            name: name.into(),
            ..Default::default()
        }),
        ..Default::default()
    }))
    .await
    .unwrap();
}

async fn tenant_vpc(api: &Api, owner: &str, name: &str) -> carbide_uuid::vpc::VpcId {
    api.create_vpc(Request::new(pb::VpcCreationRequest {
        tenant_organization_id: owner.into(),
        metadata: Some(pb::Metadata {
            name: name.into(),
            ..Default::default()
        }),
        ..Default::default()
    }))
    .await
    .unwrap()
    .into_inner()
    .id
    .unwrap()
}

async fn source(api: &Api, prefix: &str) -> rpc::common::Uuid {
    let source = id();
    api.register_provider_ip_source(Request::new(pb::RegisterProviderIpSourceRequest {
        id: Some(source.clone()),
        prefix: prefix.into(),
        routing_type: pb::ProviderIpRoutingType::DatacenterOnly as i32,
        site_prefix_id: None,
    }))
    .await
    .unwrap();
    source
}

#[sqlx_test]
async fn provider_ip_allocation_recovers_identity_and_retries_atomically(pool: sqlx::PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    let tenant = "allocation-owner";
    self::tenant(api, tenant).await;
    let source = source(api, "10.22.0.0/24").await;
    let mut request = allocation(tenant, &source, Value::PrefixLength(25));
    request.grants[0].constraint_type = pb::ProviderIpConstraintType::OnDemand.into();
    let mut self_grant = request.clone();
    self_grant.grants[0].id = Some(source.clone());
    let err = api
        .create_provider_ip_allocation(Request::new(self_grant))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(err.message().contains("its own source"));
    let spec = request.grants[0].clone();
    let grant = spec.id.clone().unwrap();
    let constraint = spec.constraint_id.clone().unwrap();
    let allocation = request.allocation_id.clone().unwrap();
    let mut invalid = request.clone();
    invalid.grants.push(pb::ProviderIpGrantRequest {
        id: Some(id()),
        source_id: Some(id()),
        constraint_id: Some(id()),
        ..spec
    });
    let missing = api
        .create_provider_ip_allocation(Request::new(invalid))
        .await
        .unwrap_err();
    assert_eq!(missing.code(), Code::NotFound);
    assert!(missing.metadata().contains_key("nico-error-code"));
    let filter = pb::ProviderIpBlockSearchFilter {
        allocation_id: Some(allocation.clone()),
        ..Default::default()
    };
    assert!(
        api.find_provider_ip_block_ids(Request::new(filter.clone()))
            .await
            .unwrap()
            .into_inner()
            .ids
            .is_empty()
    );

    let mut legacy = request.clone();
    legacy.grants[0].constraint_type = pb::ProviderIpConstraintType::Unspecified.into();
    let unclassified = api
        .create_provider_ip_allocation(Request::new(legacy))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        unclassified.blocks[0].constraint_type(),
        pb::ProviderIpConstraintType::Unspecified
    );
    let first = api
        .create_provider_ip_allocation(Request::new(request.clone()))
        .await
        .unwrap()
        .into_inner();
    let mut conflicting = request.clone();
    conflicting.grants[0].constraint_type = pb::ProviderIpConstraintType::Preemptible.into();
    assert_eq!(
        api.create_provider_ip_allocation(Request::new(conflicting))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    // An older client may retry without the classification. Preserve the recorded type.
    let mut old_client = request.clone();
    old_client.grants[0].constraint_type = pb::ProviderIpConstraintType::Unspecified.into();
    let old_retry = api
        .create_provider_ip_allocation(Request::new(old_client))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(old_retry, first);
    let mut unknown = request.clone();
    unknown.grants[0].constraint_type = 99;
    assert_eq!(
        api.create_provider_ip_allocation(Request::new(unknown))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    let retry = api
        .create_provider_ip_allocation(Request::new(request))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(retry, first);
    let ids = api
        .find_provider_ip_block_ids(Request::new(filter))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ids.ids, vec![grant.clone()]);
    let inventory = api
        .find_provider_ip_blocks_by_ids(Request::new(ids))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(inventory, first);
    let block = &inventory.blocks[0];
    assert_eq!(block.id.as_ref(), Some(&grant));
    assert_eq!(block.parent_id.as_ref(), Some(&source));
    assert_eq!(block.constraint_id.as_ref(), Some(&constraint));
    assert_eq!(block.allocation_id.as_ref(), Some(&allocation));
    assert_eq!(block.tenant_organization_id.as_deref(), Some(tenant));
    assert_eq!(block.prefix, "10.22.0.0/25");
    assert_eq!(
        block.constraint_type(),
        pb::ProviderIpConstraintType::OnDemand
    );
}

#[sqlx_test]
async fn provider_can_delegate_a_managed_grant_to_another_tenant(pool: PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    let parent_tenant = "source-owner";
    let child_tenant = "delegated-owner";
    tenant(api, parent_tenant).await;
    tenant(api, child_tenant).await;
    let root = source(api, "192.0.4.0/24").await;
    let mut parent_request = allocation(parent_tenant, &root, Value::PrefixLength(25));
    parent_request.grants[0].constraint_type = pb::ProviderIpConstraintType::Reserved.into();
    let parent = api
        .create_provider_ip_allocation(Request::new(parent_request))
        .await
        .unwrap()
        .into_inner()
        .blocks
        .remove(0);
    assert_eq!(
        parent.constraint_type(),
        pb::ProviderIpConstraintType::Reserved
    );
    let parent_id = parent.id.unwrap();
    let child = api
        .create_provider_ip_allocation(Request::new(allocation(
            child_tenant,
            &parent_id,
            Value::PrefixLength(26),
        )))
        .await
        .unwrap()
        .into_inner()
        .blocks
        .remove(0);
    assert_eq!(
        child.constraint_type(),
        pb::ProviderIpConstraintType::Unspecified
    );
    assert_eq!(child.parent_id, Some(parent_id.clone()));
    assert_eq!(child.tenant_organization_id.as_deref(), Some(child_tenant));
    assert_eq!(child.prefix, "192.0.4.0/26");

    let vpc = tenant_vpc(api, parent_tenant, "parent VPC").await;
    let conflict = api
        .create_vpc_prefix(Request::new(pb::VpcPrefixCreationRequest {
            vpc_id: Some(vpc),
            config: Some(pb::VpcPrefixConfig {
                prefix: parent.prefix.clone(),
            }),
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), Code::ResourceExhausted, "{conflict}");
    let next = api
        .create_vpc_prefix_from_ip_block(Request::new(pb::CreateVpcPrefixFromIpBlockRequest {
            vpc_prefix: Some(pb::VpcPrefixCreationRequest {
                vpc_id: Some(vpc),
                ..Default::default()
            }),
            grant_id: Some(parent_id),
            selection: Some(pb::ProviderPrefixSelection {
                value: Some(Value::PrefixLength(26)),
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(next.config.unwrap().prefix, "192.0.4.64/26");

    // Both grants have the same CIDR and tenant. The relationship identifies
    // which Allocation supplies the VPC Prefix.
    let delegated = allocation(
        child_tenant,
        child.id.as_ref().unwrap(),
        Value::PrefixLength(26),
    );
    let delegated_id = delegated.grants[0].id.clone().unwrap();
    api.create_provider_ip_allocation(Request::new(delegated))
        .await
        .unwrap();
    let child_vpc = tenant_vpc(api, child_tenant, "child VPC").await;
    let prefix = api
        .create_vpc_prefix(Request::new(pb::VpcPrefixCreationRequest {
            vpc_id: Some(child_vpc),
            config: Some(pb::VpcPrefixConfig {
                prefix: child.prefix,
            }),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    let bindings = api
        .find_provider_ip_block_ids(Request::new(pb::ProviderIpBlockSearchFilter {
            vpc_prefix_id: prefix.id,
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(bindings.ids, [delegated_id]);
}

#[sqlx_test]
async fn unattached_underlay_cannot_append_a_provider_grant(pool: PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    let owner = "grant-owner";
    tenant(api, owner).await;
    let cidr = "2001:db8:1234::/64";
    let root = source(api, cidr).await;
    api.create_provider_ip_allocation(Request::new(allocation(
        owner,
        &root,
        Value::PrefixLength(64),
    )))
    .await
    .unwrap();
    let underlay = harness
        .network_controller()
        .create_underlay_segment(&harness.test_domain().await)
        .await;
    let request = pb::AddNetworkSegmentPrefixRequest {
        network_segment_id: Some(underlay.id),
        prefix: cidr.into(),
        ..Default::default()
    };
    let error = api
        .add_network_segment_prefix(Request::new(request.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    assert!(
        error.message().contains("overlaps a provider grant"),
        "{error}"
    );
    let updated = api
        .add_network_segment_prefix(Request::new(pb::AddNetworkSegmentPrefixRequest {
            prefix: "2001:db8:1235::/64".into(),
            ..request
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(updated.config.unwrap().prefixes.len(), 2);
    let bindings = api
        .find_provider_ip_block_ids(Request::new(pb::ProviderIpBlockSearchFilter {
            network_segment_id: Some(underlay.id),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(bindings.ids.is_empty());
}

#[sqlx_test]
async fn allocated_subnet_and_vpc_prefix_share_space_and_recover_the_grant(pool: PgPool) {
    let pools = ResourcePoolBuilder::default()
        .with_vlan_ids(1, 10)
        .with_vnis(10001, 10010)
        .build();
    let harness = TestHarness::builder(pool)
        .with_api_builder_fn(|builder| {
            builder.with_site_fabric_prefixes(vec!["192.0.4.128/25".parse().unwrap()])
        })
        .with_resource_pools(pools)
        .build()
        .await;
    let api = harness.api();
    let owner = "ip-owner";
    tenant(api, owner).await;
    let vpc = Some(tenant_vpc(api, owner, "IP owner VPC").await);
    let root = source(api, "192.0.4.0/24").await;
    let request = allocation(owner, &root, Value::PrefixLength(24));
    let grant = request.grants[0].id.clone();
    api.create_provider_ip_allocation(Request::new(request.clone()))
        .await
        .unwrap();

    let create_segment = pb::CreateNetworkSegmentFromIpBlockRequest {
        segment: Some(pb::NetworkSegmentCreationRequest {
            id: Some(carbide_uuid::network::NetworkSegmentId::new()),
            vpc_id: vpc,
            name: "grant subnet".into(),
            ..Default::default()
        }),
        grant_id: grant.clone(),
        prefix_length: Some(30),
        reserve_first: 2,
    };
    for length in [7, 31, 32] {
        let err = api
            .create_network_segment_from_ip_block(Request::new(
                pb::CreateNetworkSegmentFromIpBlockRequest {
                    prefix_length: Some(length),
                    ..create_segment.clone()
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "/{length}: {err}");
        assert!(err.message().contains("8 through 30"), "/{length}: {err}");
    }
    let ipv6 = source(api, "2001:db8::/64").await;
    let ipv6_grant = api
        .create_provider_ip_allocation(Request::new(allocation(
            owner,
            &ipv6,
            Value::PrefixLength(64),
        )))
        .await
        .unwrap()
        .into_inner()
        .blocks
        .remove(0);
    let err = api
        .create_network_segment_from_ip_block(Request::new(
            pb::CreateNetworkSegmentFromIpBlockRequest {
                grant_id: ipv6_grant.id,
                ..create_segment.clone()
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err}");
    assert!(err.message().contains("requires an IPv4 grant"), "{err}");

    let segment = api
        .create_network_segment_from_ip_block(Request::new(create_segment.clone()))
        .await
        .unwrap()
        .into_inner();
    let subnet = &segment.config.as_ref().unwrap().prefixes[0];
    assert_eq!(subnet.prefix, "192.0.4.128/30");
    assert_eq!(subnet.gateway.as_deref(), Some("192.0.4.129"));
    assert_eq!(subnet.reserve_first, 2);

    let reserve = |selection| {
        Request::new(pb::CreateVpcPrefixFromIpBlockRequest {
            vpc_prefix: Some(pb::VpcPrefixCreationRequest {
                vpc_id: vpc,
                ..Default::default()
            }),
            grant_id: grant.clone(),
            selection: Some(pb::ProviderPrefixSelection {
                value: Some(selection),
            }),
        })
    };
    // A grant allocation requires free space even when the live Subnet is in the same VPC.
    let occupied = api
        .create_vpc_prefix_from_ip_block(reserve(Value::ExactPrefix("192.0.4.128/27".into())))
        .await
        .unwrap_err();
    assert_eq!(occupied.code(), Code::ResourceExhausted);
    let exact = api
        .create_vpc_prefix_from_ip_block(reserve(Value::ExactPrefix("192.0.4.160/27".into())))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(exact.config.unwrap().prefix, "192.0.4.160/27");
    let next = api
        .create_vpc_prefix_from_ip_block(reserve(Value::PrefixLength(26)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(next.config.unwrap().prefix, "192.0.4.192/26");

    for filter in [
        pb::ProviderIpBlockSearchFilter {
            network_segment_id: segment.id,
            ..Default::default()
        },
        pb::ProviderIpBlockSearchFilter {
            vpc_prefix_id: exact.id,
            ..Default::default()
        },
    ] {
        assert_eq!(
            api.find_provider_ip_block_ids(Request::new(filter))
                .await
                .unwrap()
                .into_inner()
                .ids,
            vec![grant.clone().unwrap()]
        );
    }

    api.delete_network_segment(Request::new(pb::NetworkSegmentDeletionRequest {
        id: segment.id,
    }))
    .await
    .unwrap();
    let error = api
        .create_vpc_prefix_from_ip_block(reserve(Value::ExactPrefix(subnet.prefix.clone())))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::ResourceExhausted);
    // Fill the remaining admissible /30s before checking duplicate-ID precedence.
    for cidr in ["192.0.4.132/30", "192.0.4.136/29", "192.0.4.144/28"] {
        api.create_vpc_prefix_from_ip_block(reserve(Value::ExactPrefix(cidr.into())))
            .await
            .unwrap();
    }
    let mut fresh = create_segment.clone();
    fresh.segment.as_mut().unwrap().id = Some(carbide_uuid::network::NetworkSegmentId::new());
    assert_eq!(
        api.create_network_segment_from_ip_block(Request::new(fresh))
            .await
            .unwrap_err()
            .code(),
        Code::ResourceExhausted
    );
    // Even after the segment is soft-deleted, a lost create reply must be
    // distinguishable from a new request for an exhausted prefix.
    assert_eq!(
        api.create_network_segment_from_ip_block(Request::new(create_segment))
            .await
            .unwrap_err()
            .code(),
        Code::AlreadyExists
    );
    let mut retry = reserve(Value::ExactPrefix("192.0.4.160/27".into())).into_inner();
    retry.vpc_prefix.as_mut().unwrap().id = exact.id;
    assert_eq!(
        api.create_vpc_prefix_from_ip_block(Request::new(retry))
            .await
            .unwrap_err()
            .code(),
        Code::AlreadyExists
    );
    let resize = pb::ResizeProviderIpGrantRequest {
        id: grant.clone(),
        tenant_organization_id: owner.into(),
        expected_prefix: "192.0.4.0/24".into(),
        prefix_length: Some(25),
    };
    assert_eq!(
        api.resize_provider_ip_grant(Request::new(resize))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    let delete = pb::DeleteProviderIpAllocationRequest {
        allocation_id: request.allocation_id,
        tenant_organization_id: owner.into(),
    };
    assert_eq!(
        api.delete_provider_ip_allocation(Request::new(delete))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
}

/// A replica can still allow the whole grant locally after reconciliation.
#[sqlx_test]
async fn grant_selection_respects_retiring_and_nested_operator_roots(pool: PgPool) {
    let pools = ResourcePoolBuilder::default()
        .with_vlan_ids(1, 10)
        .with_vnis(10001, 10010)
        .build();
    let harness = TestHarness::builder(pool)
        .with_resource_pools(pools)
        .with_api_builder_fn(|builder| {
            let mut config = carbide_test_harness::test_support::default_config::get();
            config.site_fabric_prefixes = vec!["192.0.6.0/24".parse().unwrap()];
            builder
                .with_site_fabric_prefixes(config.site_fabric_prefixes.clone())
                .with_runtime_config(config.into())
        })
        .build()
        .await;
    let api = harness.api();
    let owner = "operator-coverage-owner";
    tenant(api, owner).await;
    let vpc = Some(tenant_vpc(api, owner, "coverage").await);
    let root = source(api, "192.0.6.0/24").await;
    let grant = api
        .create_provider_ip_allocation(Request::new(allocation(
            owner,
            &root,
            Value::PrefixLength(24),
        )))
        .await
        .unwrap()
        .into_inner()
        .blocks
        .remove(0)
        .id;

    let mut txn = harness.db_txn().await;
    db::site_prefix::reconcile_configured(&mut txn, &["192.0.6.0/26".parse().unwrap()])
        .await
        .unwrap();
    db::site_prefix::reconcile_configured(
        &mut txn,
        &[
            "192.0.6.128/25".parse().unwrap(),
            "192.0.6.128/26".parse().unwrap(),
        ],
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();

    // .0 is retiring, .64 has no parent, and .128 has two parents.
    let request = pb::CreateVpcPrefixFromIpBlockRequest {
        vpc_prefix: Some(pb::VpcPrefixCreationRequest {
            vpc_id: vpc,
            ..Default::default()
        }),
        grant_id: grant.clone(),
        selection: Some(pb::ProviderPrefixSelection {
            value: Some(Value::PrefixLength(26)),
        }),
    };
    let prefix = api
        .create_vpc_prefix_from_ip_block(Request::new(request.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(prefix.config.unwrap().prefix, "192.0.6.192/26");
    assert!(prefix.site_prefix_id.is_some());
    assert_eq!(
        api.create_vpc_prefix_from_ip_block(Request::new(request))
            .await
            .unwrap_err()
            .code(),
        Code::ResourceExhausted
    );

    // A direct Subnet can use the nested range because either Ready root covers it.
    let subnet = api
        .create_network_segment_from_ip_block(Request::new(
            pb::CreateNetworkSegmentFromIpBlockRequest {
                segment: Some(pb::NetworkSegmentCreationRequest {
                    vpc_id: vpc,
                    name: "nested subnet".into(),
                    ..Default::default()
                }),
                grant_id: grant,
                prefix_length: Some(26),
                reserve_first: 0,
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(subnet.config.unwrap().prefixes[0].prefix, "192.0.6.128/26");
}

#[sqlx_test]
async fn rootless_grant_selection_requires_explicit_tenant_lineage_or_operator_coverage(
    pool: PgPool,
) {
    let harness = TestHarness::builder(pool)
        .with_api_builder_fn(|builder| builder.with_site_fabric_prefixes(vec![]))
        .build()
        .await;
    let api = harness.api();
    let owner = "rootless-grant-owner";
    tenant(api, owner).await;
    let vpc = tenant_vpc(api, owner, "rootless VPC").await;
    let cidr = "10.64.0.0/24";
    let root = source(api, cidr).await;
    let allocation = allocation(owner, &root, Value::PrefixLength(24));
    let grant = allocation.grants[0].id.clone();
    api.create_provider_ip_allocation(Request::new(allocation))
        .await
        .unwrap();
    api.create_site_prefix(Request::new(pb::SitePrefixCreationRequest {
        id: Some(carbide_uuid::site_prefix::SitePrefixId::new()),
        tenant_organization_id: owner.into(),
        prefix: cidr.into(),
        metadata: Some(pb::Metadata {
            name: "tenant range".into(),
            ..Default::default()
        }),
    }))
    .await
    .unwrap();
    let request = pb::CreateVpcPrefixFromIpBlockRequest {
        vpc_prefix: Some(pb::VpcPrefixCreationRequest {
            vpc_id: Some(vpc),
            ..Default::default()
        }),
        grant_id: grant,
        selection: Some(pb::ProviderPrefixSelection {
            value: Some(Value::PrefixLength(26)),
        }),
    };
    let error = api
        .create_vpc_prefix_from_ip_block(Request::new(request.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    assert!(error.message().contains("no eligible /26"), "{error}");

    // A unique Ready operator parent takes precedence over the tenant range.
    let mut txn = harness.db_txn().await;
    let covered = "10.64.0.192/26";
    db::site_prefix::reconcile_configured(&mut txn, &[covered.parse().unwrap()])
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let prefix = api
        .create_vpc_prefix_from_ip_block(Request::new(request))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(prefix.config.unwrap().prefix, covered);
    assert!(prefix.site_prefix_id.is_some());
}

#[sqlx_test]
async fn explicit_prefixes_recover_their_grant_and_enforce_ownership(pool: PgPool) {
    let pools = ResourcePoolBuilder::default()
        .with_vlan_ids(1, 10)
        .with_vnis(10001, 10010)
        .build();
    let harness = TestHarness::builder(pool)
        .with_resource_pools(pools)
        .build()
        .await;
    let api = harness.api();
    let owner = "grant-owner";
    let other = "other-owner";
    tenant(api, owner).await;
    tenant(api, other).await;
    let vpc = Some(tenant_vpc(api, owner, "grant VPC").await);
    let other_vpc = Some(tenant_vpc(api, other, "other VPC").await);
    let root = source(api, "192.0.4.0/24").await;
    let request = allocation(owner, &root, Value::PrefixLength(25));
    let grant = request.grants[0].id.clone().unwrap();
    api.create_provider_ip_allocation(Request::new(request))
        .await
        .unwrap();
    let prefix_request = |vpc_id, cidr: &str| {
        Request::new(pb::VpcPrefixCreationRequest {
            vpc_id,
            config: Some(pb::VpcPrefixConfig {
                prefix: cidr.into(),
            }),
            ..Default::default()
        })
    };
    let wider = api
        .create_vpc_prefix(prefix_request(vpc, "192.0.4.0/24"))
        .await
        .unwrap_err();
    assert_eq!(wider.code(), Code::InvalidArgument, "{wider}");
    assert!(
        wider
            .message()
            .contains("192.0.4.0/24 must be contained within 192.0.4.0/25"),
        "{wider}"
    );
    api.create_provider_ip_allocation(Request::new(allocation(
        other,
        &root,
        Value::PrefixLength(25),
    )))
    .await
    .unwrap();

    for (vpc_id, cidr, reason) in [
        (
            other_vpc,
            "192.0.4.0/26",
            "VPC and grant must belong to the same tenant",
        ),
        (vpc, "192.0.4.0/24", "prefix crosses provider grants"),
    ] {
        let error = api
            .create_vpc_prefix(prefix_request(vpc_id, cidr))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Code::FailedPrecondition, "{cidr}: {error}");
        assert!(error.message().contains(reason), "{cidr}: {error}");
    }
    let prefix = api
        .create_vpc_prefix(prefix_request(vpc, "192.0.4.0/26"))
        .await
        .unwrap()
        .into_inner();
    let segment = api
        .create_network_segment(Request::new(pb::NetworkSegmentCreationRequest {
            vpc_id: vpc,
            name: "explicit subnet".into(),
            prefixes: vec![pb::NetworkPrefix {
                prefix: "192.0.4.64/26".into(),
                gateway: Some("192.0.4.65".into()),
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    for filter in [
        pb::ProviderIpBlockSearchFilter {
            network_segment_id: segment.id,
            ..Default::default()
        },
        pb::ProviderIpBlockSearchFilter {
            vpc_prefix_id: prefix.id,
            ..Default::default()
        },
    ] {
        let ids = api
            .find_provider_ip_block_ids(Request::new(filter))
            .await
            .unwrap()
            .into_inner()
            .ids;
        assert_eq!(ids.as_slice(), std::slice::from_ref(&grant));
    }
}

#[sqlx_test]
async fn concurrent_ipv6_grants_resize_and_release_without_reusing_space(pool: PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    let owner = "v6-owner";
    tenant(api, owner).await;
    let root = source(api, "ffff:ffff:ffff:ffff:ffff:ffff:ffff:fffc/126").await;
    let a = allocation(owner, &root, Value::PrefixLength(127));
    let b = allocation(owner, &root, Value::PrefixLength(127));
    let (left, right) = tokio::join!(
        api.create_provider_ip_allocation(Request::new(a.clone())),
        api.create_provider_ip_allocation(Request::new(b.clone()))
    );
    let first = left.unwrap().into_inner().blocks.remove(0);
    let second = right.unwrap().into_inner().blocks.remove(0);
    assert_ne!(first.prefix, second.prefix);
    let err = api
        .create_provider_ip_allocation(Request::new(allocation(
            owner,
            &root,
            Value::PrefixLength(128),
        )))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(
        api.delete_provider_ip_source(Request::new(pb::DeleteProviderIpSourceRequest {
            id: Some(root.clone())
        }))
        .await
        .unwrap_err()
        .code(),
        Code::FailedPrecondition
    );
    let resized = api
        .resize_provider_ip_grant(Request::new(pb::ResizeProviderIpGrantRequest {
            id: first.id.clone(),
            tenant_organization_id: owner.into(),
            expected_prefix: first.prefix,
            prefix_length: Some(128),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resized.id, first.id);
    assert!(resized.prefix.ends_with("/128"));
    for request in [a, b] {
        let delete = pb::DeleteProviderIpAllocationRequest {
            allocation_id: request.allocation_id,
            tenant_organization_id: owner.into(),
        };
        api.delete_provider_ip_allocation(Request::new(delete.clone()))
            .await
            .unwrap();
        api.delete_provider_ip_allocation(Request::new(delete))
            .await
            .unwrap();
    }
    api.delete_provider_ip_source(Request::new(pb::DeleteProviderIpSourceRequest {
        id: Some(root),
    }))
    .await
    .unwrap();
}

#[sqlx_test]
async fn import_adopts_a_legacy_vpc_prefix_only_for_its_owner(pool: PgPool) {
    let pools = ResourcePoolBuilder::default()
        .with_vlan_ids(1, 10)
        .with_vnis(10001, 10010)
        .build();
    let harness = TestHarness::builder(pool)
        .with_resource_pools(pools)
        .build()
        .await;
    let api = harness.api();
    tenant(api, "legacy-owner").await;
    tenant(api, "other-owner").await;
    let vpc = Some(tenant_vpc(api, "legacy-owner", "legacy-vpc").await);
    let direct = api
        .create_network_segment(Request::new(pb::NetworkSegmentCreationRequest {
            vpc_id: vpc,
            name: "adopted subnet".into(),
            prefixes: vec![pb::NetworkPrefix {
                prefix: "192.1.4.64/28".into(),
                gateway: Some("192.1.4.65".into()),
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    let legacy = api
        .create_vpc_prefix(Request::new(pb::VpcPrefixCreationRequest {
            vpc_id: vpc,
            config: Some(pb::VpcPrefixConfig {
                prefix: "192.1.4.64/26".into(),
            }),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    let source = source(api, "192.1.4.0/24").await;
    let import = |owner| allocation(owner, &source, Value::ExactPrefix("192.1.4.0/25".into()));
    let occupied = api
        .create_provider_ip_allocation(Request::new(import("legacy-owner")))
        .await
        .unwrap_err();
    assert_eq!(occupied.code(), Code::ResourceExhausted);
    let mut wrong_owner = import("other-owner");
    wrong_owner.grants[0].existing_vpc_prefix_ids = vec![legacy.id.unwrap()];
    let wrong = api
        .import_provider_ip_allocations(Request::new(pb::ImportProviderIpAllocationsRequest {
            allocations: vec![wrong_owner],
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(wrong.code(), Code::FailedPrecondition);
    assert!(
        wrong.message().contains(&legacy.id.unwrap().to_string()),
        "{wrong}"
    );
    for (subnets, prefixes) in [
        (vec![direct.id.unwrap(); 2], vec![]),
        (vec![], vec![legacy.id.unwrap(); 2]),
    ] {
        let mut duplicate = import("legacy-owner");
        duplicate.grants[0].existing_subnet_ids = subnets;
        duplicate.grants[0].existing_vpc_prefix_ids = prefixes;
        let err = api
            .import_provider_ip_allocations(Request::new(pb::ImportProviderIpAllocationsRequest {
                allocations: vec![duplicate],
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument, "{err}");
    }
    let parent = import("other-owner");
    let parent_id = parent.grants[0].id.clone().unwrap();
    let mut leaf = allocation(
        "legacy-owner",
        &parent_id,
        Value::ExactPrefix("192.1.4.0/25".into()),
    );
    leaf.grants[0].existing_vpc_prefix_ids = vec![legacy.id.unwrap()];
    leaf.grants[0].existing_subnet_ids = vec![direct.id.unwrap()];
    let batch = pb::ImportProviderIpAllocationsRequest {
        allocations: vec![parent, leaf.clone()],
        ..Default::default()
    };
    let missing = carbide_uuid::vpc::VpcPrefixId::new();
    let mut invalid = batch.clone();
    invalid.allocations[1].grants[0]
        .existing_vpc_prefix_ids
        .push(missing);
    let err = api
        .import_provider_ip_allocations(Request::new(invalid))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(err.message().contains(&missing.to_string()));
    let leaf_id = leaf.grants[0].id.clone().unwrap();
    let missing_grants = api
        .find_provider_ip_blocks_by_ids(Request::new(pb::ProviderIpBlockIdList {
            ids: vec![parent_id.clone(), leaf_id.clone()],
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(missing_grants.blocks.is_empty());
    let subnet_filter = pb::ProviderIpBlockSearchFilter {
        network_segment_id: direct.id,
        ..Default::default()
    };
    assert!(
        api.find_provider_ip_block_ids(Request::new(subnet_filter.clone()))
            .await
            .unwrap()
            .into_inner()
            .ids
            .is_empty()
    );

    let restored = api
        .import_provider_ip_allocations(Request::new(batch.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        api.import_provider_ip_allocations(Request::new(batch))
            .await
            .unwrap()
            .into_inner(),
        restored
    );
    // Imported snapshots have an exact CIDR but no record of REST's create selector.
    let mut create = leaf.clone();
    create.grants[0].selection.as_mut().unwrap().value = Some(Value::PrefixLength(25));
    create.grants[0].existing_vpc_prefix_ids.clear();
    create.grants[0].existing_subnet_ids.clear();
    assert_eq!(
        api.create_provider_ip_allocation(Request::new(create))
            .await
            .unwrap()
            .into_inner()
            .blocks[0]
            .id,
        Some(leaf_id.clone())
    );
    let mut typed = pb::ImportProviderIpAllocationsRequest {
        allocations: vec![leaf.clone()],
        ..Default::default()
    };
    typed.allocations[0].grants[0].constraint_type =
        pb::ProviderIpConstraintType::Preemptible.into();
    let mut invalid = typed.clone();
    invalid.allocations[0].grants[0]
        .existing_vpc_prefix_ids
        .push(missing);
    let err = api
        .import_provider_ip_allocations(Request::new(invalid))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    assert!(err.message().contains(&missing.to_string()));
    let unchanged = api
        .find_provider_ip_blocks_by_ids(Request::new(pb::ProviderIpBlockIdList {
            ids: vec![leaf_id.clone()],
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        unchanged.blocks[0].constraint_type(),
        pb::ProviderIpConstraintType::Unspecified
    );
    for filter in [
        subnet_filter,
        pb::ProviderIpBlockSearchFilter {
            vpc_prefix_id: legacy.id,
            ..Default::default()
        },
    ] {
        assert_eq!(
            api.find_provider_ip_block_ids(Request::new(filter))
                .await
                .unwrap()
                .into_inner()
                .ids,
            vec![leaf_id.clone()]
        );
    }
    let completed = api
        .import_provider_ip_allocations(Request::new(typed.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        completed.blocks[0].constraint_type(),
        pb::ProviderIpConstraintType::Preemptible
    );
    typed.allocations[0].grants[0].constraint_type = pb::ProviderIpConstraintType::Reserved.into();
    let err = api
        .import_provider_ip_allocations(Request::new(typed))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    let persisted = api
        .find_provider_ip_blocks_by_ids(Request::new(pb::ProviderIpBlockIdList {
            ids: vec![leaf.grants[0].id.clone().unwrap()],
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(persisted.blocks, completed.blocks);
    let grant = restored
        .blocks
        .into_iter()
        .find(|b| b.id == leaf.grants[0].id)
        .unwrap();
    assert_eq!(grant.parent_id.as_ref(), Some(&parent_id));
    assert_eq!(
        grant.routing_type,
        pb::ProviderIpRoutingType::DatacenterOnly as i32
    );
    for filter in [
        pb::ProviderIpBlockSearchFilter {
            vpc_prefix_id: legacy.id,
            ..Default::default()
        },
        pb::ProviderIpBlockSearchFilter {
            network_segment_id: direct.id,
            ..Default::default()
        },
    ] {
        let ids = api
            .find_provider_ip_block_ids(Request::new(filter))
            .await
            .unwrap()
            .into_inner()
            .ids;
        assert_eq!(ids, vec![grant.id.clone().unwrap()]);
    }
    let next = api
        .create_vpc_prefix_from_ip_block(Request::new(pb::CreateVpcPrefixFromIpBlockRequest {
            vpc_prefix: Some(pb::VpcPrefixCreationRequest {
                vpc_id: vpc,
                ..Default::default()
            }),
            grant_id: grant.id,
            selection: Some(pb::ProviderPrefixSelection {
                value: Some(Value::PrefixLength(26)),
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(next.config.unwrap().prefix, "192.1.4.0/26");
}

#[sqlx_test]
async fn operator_adoption_preserves_grants_and_retirement_stops_new_allocations(pool: PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    let tenant_id = "operator-grant-tenant";
    tenant(api, tenant_id).await;
    let prefix = "10.36.0.0/24";
    let source_id = source(api, prefix).await;
    let initial = allocation(tenant_id, &source_id, Value::PrefixLength(26));
    let original = api
        .create_provider_ip_allocation(Request::new(initial.clone()))
        .await
        .unwrap()
        .into_inner();
    let mut txn = harness.db_txn().await;
    db::site_prefix::reconcile_configured(&mut txn, &[prefix.parse().unwrap()])
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let site = api
        .find_site_prefix_ids(Request::new(pb::SitePrefixSearchFilter::default()))
        .await
        .unwrap()
        .into_inner()
        .site_prefix_ids[0];
    let link = pb::RegisterProviderIpSourceRequest {
        id: Some(source_id.clone()),
        prefix: prefix.into(),
        routing_type: pb::ProviderIpRoutingType::DatacenterOnly as i32,
        site_prefix_id: Some(site),
    };
    let wrong = api
        .register_provider_ip_source(Request::new(pb::RegisterProviderIpSourceRequest {
            id: Some(id()),
            prefix: "10.37.0.0/24".into(),
            ..link.clone()
        }))
        .await
        .unwrap_err();
    assert_eq!(wrong.code(), Code::FailedPrecondition);
    let routing_error = api
        .register_provider_ip_source(Request::new(pb::RegisterProviderIpSourceRequest {
            routing_type: pb::ProviderIpRoutingType::Public as i32,
            ..link.clone()
        }))
        .await
        .unwrap_err();
    assert_eq!(routing_error.code(), Code::InvalidArgument);
    let adopted = api
        .register_provider_ip_source(Request::new(link))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(adopted.id, Some(source_id.clone()));
    assert_eq!(adopted.site_prefix_id, Some(site));
    let mut txn = harness.db_txn().await;
    let wider = "10.36.0.0/16";
    db::site_prefix::reconcile_configured(
        &mut txn,
        &[prefix.parse().unwrap(), wider.parse().unwrap()],
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let wider_site = api
        .find_site_prefix_ids(Request::new(pb::SitePrefixSearchFilter {
            prefix_match: Some(wider.into()),
            prefix_match_type: Some(pb::PrefixMatchType::PrefixExact as i32),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner()
        .site_prefix_ids[0];
    let vpc = tenant_vpc(api, tenant_id, "operator grant VPC").await;
    let error = api
        .create_vpc_prefix(Request::new(pb::VpcPrefixCreationRequest {
            vpc_id: Some(vpc),
            site_prefix_id: Some(wider_site),
            config: Some(pb::VpcPrefixConfig {
                prefix: "10.36.0.0/28".into(),
            }),
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition, "{error}");
    assert!(
        error
            .message()
            .contains("must use the provider source SitePrefix"),
        "{error}"
    );
    let mut txn = harness.db_txn().await;
    db::site_prefix::reconcile_configured(&mut txn, &[])
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let retry = api
        .create_provider_ip_allocation(Request::new(initial))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(retry, original);
    let err = api
        .create_provider_ip_allocation(Request::new(allocation(
            tenant_id,
            &source_id,
            Value::PrefixLength(26),
        )))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition);
    let retained = allocation(
        tenant_id,
        &source_id,
        Value::ExactPrefix("10.36.0.128/26".into()),
    );
    let imported = api
        .import_provider_ip_allocations(Request::new(pb::ImportProviderIpAllocationsRequest {
            allocations: vec![retained],
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(imported.blocks[0].prefix, "10.36.0.128/26");
}

#[sqlx_test]
async fn create_replay_uses_the_original_selection_after_resize(pool: PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    let owner = "resize-owner";
    tenant(api, owner).await;
    let root = source(api, "10.22.0.0/24").await;
    for (original, changed) in [
        (Value::PrefixLength(25), Value::PrefixLength(26)),
        (
            Value::ExactPrefix("10.22.0.128/25".into()),
            Value::ExactPrefix("10.22.0.64/26".into()),
        ),
    ] {
        let request = allocation(owner, &root, original);
        let grant = api
            .create_provider_ip_allocation(Request::new(request.clone()))
            .await
            .unwrap()
            .into_inner()
            .blocks
            .remove(0);
        let changed_kind = match request.grants[0]
            .selection
            .as_ref()
            .unwrap()
            .value
            .as_ref()
            .unwrap()
        {
            Value::PrefixLength(_) => Value::ExactPrefix(grant.prefix.clone()),
            Value::ExactPrefix(_) => Value::PrefixLength(25),
        };
        let mut altered = request.clone();
        altered.grants[0].selection.as_mut().unwrap().value = Some(changed_kind);
        assert_eq!(
            api.create_provider_ip_allocation(Request::new(altered))
                .await
                .unwrap_err()
                .code(),
            Code::FailedPrecondition
        );
        let resized = api
            .resize_provider_ip_grant(Request::new(pb::ResizeProviderIpGrantRequest {
                id: grant.id,
                tenant_organization_id: owner.into(),
                expected_prefix: grant.prefix,
                prefix_length: Some(26),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            api.create_provider_ip_allocation(Request::new(request.clone()))
                .await
                .unwrap()
                .into_inner()
                .blocks,
            std::slice::from_ref(&resized)
        );
        let mut snapshot = request.clone();
        snapshot.grants[0].selection.as_mut().unwrap().value =
            Some(Value::ExactPrefix(resized.prefix.clone()));
        assert_eq!(
            api.import_provider_ip_allocations(Request::new(
                pb::ImportProviderIpAllocationsRequest {
                    allocations: vec![snapshot],
                    ..Default::default()
                }
            ))
            .await
            .unwrap()
            .into_inner()
            .blocks,
            [resized]
        );
        let mut altered = request;
        altered.grants[0].selection.as_mut().unwrap().value = Some(changed);
        let error = api
            .create_provider_ip_allocation(Request::new(altered))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Code::FailedPrecondition);
        assert!(error.metadata().contains_key("nico-error-code"));
    }
}

#[sqlx_test]
async fn duplicate_allocation_in_an_import_fails_before_persisting_either_copy(pool: PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    let owner = "duplicate-owner";
    tenant(api, owner).await;
    let root = source(api, "10.22.0.0/24").await;
    let original = allocation(owner, &root, Value::ExactPrefix("10.22.0.0/25".into()));
    let id = original.grants[0].id.clone().unwrap();
    let mut typed = original.clone();
    typed.grants[0].constraint_type = pb::ProviderIpConstraintType::Reserved.into();
    let err = api
        .import_provider_ip_allocations(Request::new(pb::ImportProviderIpAllocationsRequest {
            allocations: vec![original, typed],
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(
        api.find_provider_ip_blocks_by_ids(Request::new(pb::ProviderIpBlockIdList {
            ids: vec![id]
        }))
        .await
        .unwrap()
        .into_inner()
        .blocks
        .is_empty()
    );
}

async fn draining_operator_root(
    harness: &TestHarness,
    prefix: &str,
) -> carbide_uuid::site_prefix::SitePrefixId {
    let mut txn = harness.db_txn().await;
    db::site_prefix::reconcile_configured(&mut txn, &[prefix.parse().unwrap()])
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let site = harness
        .api()
        .find_site_prefix_ids(Request::new(pb::SitePrefixSearchFilter {
            prefix_match: Some(prefix.into()),
            prefix_match_type: Some(pb::PrefixMatchType::PrefixExact as i32),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner()
        .site_prefix_ids[0];
    let mut txn = harness.db_txn().await;
    db::site_prefix::reconcile_configured(&mut txn, &[])
        .await
        .unwrap();
    txn.commit().await.unwrap();
    site
}

#[sqlx_test]
async fn import_registers_a_draining_root_with_its_first_retained_grant(pool: PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    let owner = "draining-owner";
    tenant(api, owner).await;
    let prefix = "10.36.0.0/24";
    let site = draining_operator_root(&harness, prefix).await;
    let root = id();
    let registration = pb::RegisterProviderIpSourceRequest {
        id: Some(root.clone()),
        prefix: prefix.into(),
        routing_type: pb::ProviderIpRoutingType::DatacenterOnly.into(),
        site_prefix_id: Some(site),
    };
    let req = allocation(owner, &root, Value::ExactPrefix("10.36.0.0/26".into()));
    let batch = pb::ImportProviderIpAllocationsRequest {
        sources: vec![registration.clone()],
        allocations: vec![req.clone()],
    };
    for invalid_sources in [
        vec![registration.clone(), registration.clone()],
        vec![pb::RegisterProviderIpSourceRequest {
            id: Some(id()),
            ..registration.clone()
        }],
    ] {
        let invalid = pb::ImportProviderIpAllocationsRequest {
            sources: invalid_sources,
            ..batch.clone()
        };
        let err = api
            .import_provider_ip_allocations(Request::new(invalid))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::InvalidArgument);
    }
    let mut invalid = batch.clone();
    invalid.allocations[0].grants[0]
        .existing_vpc_prefix_ids
        .push(carbide_uuid::vpc::VpcPrefixId::new());
    let error = api
        .import_provider_ip_allocations(Request::new(invalid))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    let read = pb::ProviderIpBlockIdList {
        ids: vec![root.clone(), req.grants[0].id.clone().unwrap()],
    };
    assert!(
        api.find_provider_ip_blocks_by_ids(Request::new(read))
            .await
            .unwrap()
            .into_inner()
            .blocks
            .is_empty()
    );
    assert_eq!(
        api.register_provider_ip_source(Request::new(registration.clone()))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    let imported = api
        .import_provider_ip_allocations(Request::new(batch.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(imported.blocks[0].parent_id, Some(root.clone()));
    let replay = api
        .register_provider_ip_source(Request::new(registration.clone()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(replay.id, Some(root));
    assert_eq!(replay.site_prefix_id, Some(site));
    assert_eq!(
        api.import_provider_ip_allocations(Request::new(batch))
            .await
            .unwrap()
            .into_inner(),
        imported
    );
    let mut txn = harness.db_txn().await;
    assert!(
        db::site_prefix::operator_managed_prefix_has_retained_children(&mut *txn, site)
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();
    api.delete_provider_ip_allocation(Request::new(pb::DeleteProviderIpAllocationRequest {
        allocation_id: req.allocation_id,
        tenant_organization_id: owner.into(),
    }))
    .await
    .unwrap();
    let mut txn = harness.db_txn().await;
    assert!(
        !db::site_prefix::operator_managed_prefix_has_retained_children(&mut *txn, site)
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();
    let retry = api
        .register_provider_ip_source(Request::new(registration))
        .await
        .unwrap_err();
    assert_eq!(retry.code(), Code::FailedPrecondition);
}

#[sqlx_test]
async fn overlapping_source_registration_reports_the_conflicting_prefix(pool: PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    source(api, "10.22.0.0/24").await;
    let attempted = id();
    let error = api
        .register_provider_ip_source(Request::new(pb::RegisterProviderIpSourceRequest {
            id: Some(attempted.clone()),
            prefix: "10.22.0.0/25".into(),
            routing_type: pb::ProviderIpRoutingType::DatacenterOnly.into(),
            site_prefix_id: None,
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(error.message().contains("10.22.0.0/25"), "{error}");
    assert!(error.metadata().contains_key("nico-error-code"));
    assert!(
        api.find_provider_ip_blocks_by_ids(Request::new(pb::ProviderIpBlockIdList {
            ids: vec![attempted]
        }))
        .await
        .unwrap()
        .into_inner()
        .blocks
        .is_empty()
    );
}

#[sqlx_test]
async fn first_link_of_granted_manual_source_retains_a_draining_root(pool: PgPool) {
    let harness = TestHarness::builder(pool).build().await;
    let api = harness.api();
    let owner = "manual-source-owner";
    tenant(api, owner).await;
    let prefix = "10.36.0.0/24";
    let root = source(api, prefix).await;
    api.create_provider_ip_allocation(Request::new(allocation(
        owner,
        &root,
        Value::PrefixLength(26),
    )))
    .await
    .unwrap();
    let site = draining_operator_root(&harness, prefix).await;
    api.register_provider_ip_source(Request::new(pb::RegisterProviderIpSourceRequest {
        id: Some(root.clone()),
        prefix: prefix.into(),
        routing_type: pb::ProviderIpRoutingType::DatacenterOnly.into(),
        site_prefix_id: Some(site),
    }))
    .await
    .unwrap();
    let read = api
        .find_provider_ip_blocks_by_ids(Request::new(pb::ProviderIpBlockIdList { ids: vec![root] }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(read.blocks[0].site_prefix_id, Some(site));
    let mut txn = harness.db_txn().await;
    assert!(
        db::site_prefix::operator_managed_prefix_has_retained_children(&mut *txn, site)
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();
}
