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

use carbide_machine_controller::io::MachineStateControllerIO;
use carbide_machine_controller::metrics::MachineMetrics;
use carbide_uuid::network::{NetworkPrefixId, NetworkSegmentId};
use carbide_uuid::site_prefix::SitePrefixId;
use carbide_uuid::vpc::{VpcId, VpcPrefixId};
use common::api_fixtures::instance::{
    TestInstance, default_os_config, default_tenant_config, single_interface_network_config,
};
use common::api_fixtures::tenant::create_fixture_tenant;
use common::api_fixtures::{
    TestEnv, TestEnvOverrides, TestManagedHost, create_managed_host,
    create_managed_host_with_config, create_test_env, create_test_env_with_host_inband,
    create_test_env_with_overrides, get_config,
};
use config_version::ConfigVersion;
use db::TransactionVending as _;
use mac_address::MacAddress;
use model::instance::config::extension_services::{
    InstanceExtensionServiceConfig, InstanceExtensionServicesConfig,
};
use model::instance::config::network::{
    InstanceServiceInterfaceConfig, InstanceVpcLocalInterfaceConfig,
};
use model::machine::{InstanceState, ManagedHostState, NetworkConfigUpdateState};
use model::test_support::ManagedHostConfig;
use rpc::forge::forge_server::Forge;
use rpc::forge::instance_interface_config::NetworkDetails;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use state_controller::db_write_batch::DbWriteBatch;
use state_controller::io::StateControllerIO;
use state_controller::state_handler::{StateHandler, StateHandlerContext, StateHandlerOutcome};
use tonic::Request;

use crate::cfg::file::{FnnConfig, FnnRoutingProfileConfig, PrefixFilterPolicyEntry};
use crate::test_support::fixture_config::{FixtureDefault as _, ManagedHostConfigExt as _};
use crate::test_support::metadata;
use crate::test_support::network_segment::FIXTURE_TENANT_ORG_ID;
use crate::tests::common::api_fixtures::instance::advance_created_instance_into_ready_state;
use crate::tests::common::api_fixtures::{create_managed_host_multi_dpu, get_vpc_fixture_id};
use crate::tests::common::rpc_builder::{
    InstanceAllocationRequest, InstanceConfigExt as _, InstanceConfigUpdateRequest,
    VpcCreationRequest,
};
use crate::tests::common::{self};
use crate::tests::instance_allocate::{
    TENANT_FIRMWARE_DPA_MAC, create_spx_allocation_request, set_tenant_nic_firmware_profile,
};

/// Returns tenant config matching the shared VPC fixture so update tests reach
/// prefix behavior rather than fail ownership validation.
fn fixture_tenant_config() -> rpc::TenantConfig {
    rpc::TenantConfig {
        tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
        ..default_tenant_config()
    }
}

struct InstanceOverlapFixture {
    env: TestEnv,
    segment_id: NetworkSegmentId,
    stateless_nsg_id: String,
    stateful_nsg_id: String,
}

async fn create_instance_overlap_fixture(
    pool: sqlx::PgPool,
    gate_enabled: bool,
) -> InstanceOverlapFixture {
    let mut config = common::api_fixtures::get_config();
    config.tenant_prefix_overlap_enabled = gate_enabled;
    config.default_tenant_routing_profile_type = "INSTANCE_OVERLAP".to_string();
    config.vpc_isolation_behavior = crate::cfg::file::VpcIsolationBehaviorType::MutualIsolation;
    config.vpc_peering_policy = Some(crate::cfg::file::VpcPeeringPolicy::Exclusive);
    // Duplicate tenant prefixes are eligible only when the rendered FNN
    // blackhole set covers their address space.
    config.site_fabric_null_routes = Some(vec!["10.0.0.0/8".parse().unwrap()]);
    let fnn = FnnConfig {
        admin_vpc: None,
        common_internal_route_target: None,
        additional_route_target_imports: vec![],
        routing_profiles: HashMap::from([(
            "INSTANCE_OVERLAP".to_string(),
            FnnRoutingProfileConfig {
                internal: Some(true),
                tenant_prefix_overlap_eligible: true,
                ..Default::default()
            },
        )]),
        use_vpc_vrf_loopback: false,
    };
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides {
            site_prefixes: Some(Vec::new()),
            ..TestEnvOverrides::with_config(config).with_fnn_config(Some(fnn))
        },
    )
    .await;
    create_fixture_tenant(&env, FIXTURE_TENANT_ORG_ID)
        .await
        .unwrap();
    let stateless_nsg_id = create_instance_overlap_nsg(&env, false).await;
    let stateful_nsg_id = create_instance_overlap_nsg(&env, true).await;
    let mut vpc_request = VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
        .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn)
        .routing_profile_type("INSTANCE_OVERLAP".to_string())
        .metadata(rpc::forge::Metadata {
            name: "instance overlap".to_string(),
            ..Default::default()
        })
        .rpc();
    vpc_request.network_security_group_id = Some(stateful_nsg_id.clone());
    let vpc = env
        .api
        .create_vpc(Request::new(vpc_request))
        .await
        .unwrap()
        .into_inner();
    let segment_id = common::api_fixtures::network_segment::create_tenant_network_segment(
        &env.api,
        vpc.id,
        "10.119.1.1/24".parse().unwrap(),
        "TENANT",
        true,
    )
    .await;
    env.run_network_segment_controller_iteration().await;
    env.run_network_segment_controller_iteration().await;
    InstanceOverlapFixture {
        env,
        segment_id,
        stateless_nsg_id,
        stateful_nsg_id,
    }
}

async fn create_instance_overlap_nsg(env: &TestEnv, stateful_egress: bool) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    env.api
        .create_network_security_group(Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some(id.clone()),
                tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
                metadata: Some(rpc::forge::Metadata {
                    name: id.clone(),
                    ..Default::default()
                }),
                network_security_group_attributes: Some(
                    rpc::forge::NetworkSecurityGroupAttributes {
                        stateful_egress,
                        rules: vec![],
                    },
                ),
            },
        ))
        .await
        .unwrap();
    id
}

fn instance_overlap_config(fixture: &InstanceOverlapFixture) -> rpc::forge::InstanceConfig {
    rpc::forge::InstanceConfig {
        tenant: Some(fixture_tenant_config()),
        os: Some(default_os_config()),
        network: Some(single_interface_network_config(fixture.segment_id)),
        network_security_group_id: Some(fixture.stateless_nsg_id.clone()),
        ..Default::default()
    }
}

async fn create_instance_overlap_prefix_pair(env: &TestEnv, first_vpc: VpcId) -> VpcId {
    let second_vpc = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn)
                .routing_profile_type("INSTANCE_OVERLAP".to_string())
                .metadata(rpc::forge::Metadata {
                    name: "isolated prefix copy".to_string(),
                    ..Default::default()
                })
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let root = env
        .api
        .create_site_prefix(Request::new(rpc::forge::SitePrefixCreationRequest {
            id: Some(SitePrefixId::new()),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
            prefix: "10.117.0.0/16".to_string(),
            metadata: Some(rpc::forge::Metadata {
                name: "stored overlap root".to_string(),
                ..Default::default()
            }),
        }))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    sqlx::query("UPDATE site_prefixes SET lifecycle_state = 'ready' WHERE id = $1")
        .bind(root)
        .execute(&env.pool)
        .await
        .unwrap();
    for vpc_id in [first_vpc, second_vpc] {
        env.api
            .create_vpc_prefix(Request::new(rpc::forge::VpcPrefixCreationRequest {
                id: Some(VpcPrefixId::new()),
                vpc_id: Some(vpc_id),
                site_prefix_id: Some(root),
                prefix: String::new(),
                config: Some(rpc::forge::VpcPrefixConfig {
                    prefix: "10.117.1.0/24".to_string(),
                }),
                metadata: Some(rpc::forge::Metadata {
                    name: "stored overlap prefix".to_string(),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap();
    }
    let scopes: Vec<VpcId> = sqlx::query_scalar(
        "SELECT overlap_vpc_id FROM network_vpc_prefixes WHERE site_prefix_id = $1 ORDER BY overlap_vpc_id",
    )
    .bind(root)
    .fetch_all(&env.pool)
    .await
    .unwrap();
    let mut expected = vec![first_vpc, second_vpc];
    expected.sort_unstable();
    assert_eq!(scopes, expected);
    second_vpc
}

/// Verifies single and batch allocation accept inherited stateful NSGs while
/// preserving explicit overrides, because routing owns overlap isolation.
#[crate::sqlx_test]
async fn instance_overlap_allocation_accepts_stateful_nsg(pool: sqlx::PgPool) {
    // The VPC supplies a stateful NSG while the request helper supplies a stateless override.
    let fixture = create_instance_overlap_fixture(pool, true).await;
    let env = &fixture.env;
    let first = create_managed_host(env).await;
    let second = create_managed_host(env).await;
    let third = create_managed_host(env).await;
    let make_request = |host: &TestManagedHost| rpc::forge::InstanceAllocationRequest {
        instance_id: Some(carbide_uuid::instance::InstanceId::new()),
        machine_id: Some(host.host().id),
        config: Some(instance_overlap_config(&fixture)),
        metadata: Some(rpc::forge::Metadata {
            name: "overlap allocation".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    // Single allocation must accept the VPC's stateful policy without copying
    // that inherited attachment into the instance's explicit NSG field.
    let mut inherited = make_request(&first);
    inherited.config.as_mut().unwrap().network_security_group_id = None;
    let inherited_id = inherited.instance_id.unwrap();
    env.api
        .allocate_instance(Request::new(inherited))
        .await
        .unwrap();
    let persisted = db::instance::find_by_id(&env.pool, inherited_id)
        .await
        .unwrap()
        .unwrap();
    assert!(persisted.config.network_security_group_id.is_none());

    // Batch allocation must preserve both attachment sources in one request.
    let explicit = make_request(&second);
    let mut inherited = make_request(&third);
    inherited.config.as_mut().unwrap().network_security_group_id = None;
    let expected = [
        // The explicit instance policy remains attached independently of the VPC.
        (explicit.instance_id.unwrap(), true),
        // An omitted instance policy continues to inherit the VPC's stateful NSG.
        (inherited.instance_id.unwrap(), false),
    ];
    env.api
        .allocate_instances(Request::new(rpc::forge::BatchInstanceAllocationRequest {
            instance_requests: vec![explicit, inherited],
        }))
        .await
        .unwrap();
    // Reload every batch member to prove its attachment and network persisted.
    for (id, has_explicit_nsg) in expected {
        let persisted = db::instance::find_by_id(&env.pool, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            persisted.config.network_security_group_id.is_some(),
            has_explicit_nsg
        );
        assert_eq!(
            persisted.config.network.interfaces[0].network_segment_id,
            Some(fixture.segment_id)
        );
    }
}

/// Verifies an NSG-only update changes policy without staging a replacement
/// network, so independent ACL changes do not trigger network reconfiguration.
#[crate::sqlx_test]
async fn instance_overlap_nsg_update_does_not_stage_network_change(pool: sqlx::PgPool) {
    // Start with an explicit stateless override above the VPC's stateful policy.
    let fixture = create_instance_overlap_fixture(pool, true).await;
    let env = &fixture.env;
    let host = create_managed_host(env).await;
    let instance = host
        .instance_builer(env)
        .config(instance_overlap_config(&fixture))
        .build()
        .await;
    let before = instance.rpc_instance().await.into_inner();
    // Compare against the resolved persisted network, not the unresolved RPC
    // request shape returned to the caller.
    let expected_network = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap()
        .config
        .network;
    // Removing the override changes the effective NSG but leaves interfaces intact.
    let mut config = before.config.clone().unwrap();
    config.network_security_group_id = None;
    env.api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: before.id,
            if_version_match: None,
            config: Some(config),
            metadata: before.metadata.clone(),
        }))
        .await
        .unwrap();
    // Internal network staging fields require a DB reload after the public update.
    let persisted = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(persisted.config_version.to_string(), before.config_version);
    assert_eq!(persisted.config.network, expected_network);
    assert_eq!(
        persisted.network_config_version.to_string(),
        before.network_config_version
    );
    assert!(persisted.update_network_config_request.is_none());
    assert!(persisted.config.network_security_group_id.is_none());
}

#[crate::sqlx_test]
async fn instance_overlap_prefix_writer_checks_waiting_and_pending_attachments(pool: sqlx::PgPool) {
    use model::instance::config::network::InstanceNetworkConfigUpdate;
    use model::machine::{InstanceState, ManagedHostState};

    use crate::tests::common::api_fixtures::instance::single_interface_network_config_with_vfs;
    use crate::tests::common::postgres::wait_for_blocked_query;

    let fixture = create_instance_overlap_fixture(pool, true).await;
    let env = &fixture.env;
    let first_vpc = db::vpc::find_by_segment(&env.pool, fixture.segment_id)
        .await
        .unwrap()
        .unwrap();
    let second_vpc = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn)
                .routing_profile_type("INSTANCE_OVERLAP".to_string())
                .metadata(rpc::forge::Metadata {
                    name: "second Instance VPC".to_string(),
                    ..Default::default()
                })
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let second_segment = common::api_fixtures::network_segment::create_tenant_network_segment(
        &env.api,
        Some(second_vpc),
        common::api_fixtures::network_segment::FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[1],
        "second Instance network",
        true,
    )
    .await;
    env.run_network_segment_controller_iteration().await;
    env.run_network_segment_controller_iteration().await;
    let root_id = env
        .api
        .create_site_prefix(Request::new(rpc::forge::SitePrefixCreationRequest {
            id: Some(carbide_uuid::site_prefix::SitePrefixId::new()),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
            prefix: "10.117.0.0/16".to_string(),
            metadata: Some(rpc::forge::Metadata {
                name: "Instance overlap root".to_string(),
                ..Default::default()
            }),
        }))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    sqlx::query("UPDATE site_prefixes SET lifecycle_state = 'ready' WHERE id = $1")
        .bind(root_id)
        .execute(&env.pool)
        .await
        .unwrap();
    let prefix_request = |vpc_id| rpc::forge::VpcPrefixCreationRequest {
        id: Some(VpcPrefixId::new()),
        vpc_id: Some(vpc_id),
        site_prefix_id: Some(root_id),
        prefix: String::new(),
        config: Some(rpc::forge::VpcPrefixConfig {
            prefix: "10.117.1.0/24".to_string(),
        }),
        metadata: Some(rpc::forge::Metadata {
            name: "Instance overlap prefix".to_string(),
            ..Default::default()
        }),
    };
    env.api
        .create_vpc_prefix(Request::new(prefix_request(first_vpc.id)))
        .await
        .unwrap();

    // The interfaces use different prefixes, but each imports its VPC's full
    // address space. A later prefix must not make those two VPCs overlap.
    let host = create_managed_host(env).await;
    let mut config = instance_overlap_config(&fixture);
    config.network = Some(single_interface_network_config_with_vfs(vec![
        fixture.segment_id,
        second_segment,
    ]));
    let instance_id = env
        .api
        .allocate_instance(Request::new(rpc::forge::InstanceAllocationRequest {
            machine_id: Some(host.host().id),
            config: Some(config),
            metadata: Some(rpc::forge::Metadata {
                name: "waiting Instance".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    env.run_machine_state_controller_iteration_until_state_matches(
        &host.host().id,
        10,
        ManagedHostState::Assigned {
            instance_state: InstanceState::WaitingForNetworkSegmentToBeReady,
        },
    )
    .await;
    let original = db::instance::find_by_id(&env.pool, instance_id)
        .await
        .unwrap()
        .unwrap();
    let both_networks = original.config.network.clone();
    let mut first_network = both_networks.clone();
    // Interface persistence order is not a contract; select the retained VPC
    // explicitly so this case proves the intended attachment boundary.
    first_network
        .interfaces
        .retain(|interface| interface.network_segment_id == Some(fixture.segment_id));
    let expected_error =
        "the requested prefix overlaps address space that is not eligible for reuse";
    let candidate_version = db::vpc::find_by_segment(&env.pool, second_segment)
        .await
        .unwrap()
        .unwrap()
        .version;

    for (name, network, pending) in [
        ("waiting Instance", both_networks.clone(), None),
        (
            "pending old network",
            first_network.clone(),
            Some(InstanceNetworkConfigUpdate {
                old_config: both_networks.clone(),
                new_config: first_network.clone(),
            }),
        ),
        (
            "pending new network",
            first_network.clone(),
            Some(InstanceNetworkConfigUpdate {
                old_config: first_network.clone(),
                new_config: both_networks.clone(),
            }),
        ),
    ] {
        sqlx::query("UPDATE instances SET network_config = $1, update_network_config_request = $2 WHERE id = $3")
            .bind(sqlx::types::Json(&network))
            .bind(pending.as_ref().map(sqlx::types::Json))
            .bind(instance_id).execute(&env.pool).await.unwrap();
        let request = prefix_request(second_vpc);
        let prefix_id = request.id.unwrap();
        let error = env
            .api
            .create_vpc_prefix(Request::new(request))
            .await
            .expect_err(name);
        assert_eq!(error.code(), tonic::Code::InvalidArgument, "{name}");
        assert_eq!(error.message(), expected_error, "{name}");
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM network_vpc_prefixes WHERE id = $1")
                .bind(prefix_id)
                .fetch_one(&env.pool)
                .await
                .unwrap();
        assert_eq!(count, 0, "{name}");
        let persisted = db::instance::find_by_id(&env.pool, instance_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.config.network, network, "{name}");
        assert_eq!(persisted.update_network_config_request, pending, "{name}");
        assert_eq!(persisted.config_version, original.config_version, "{name}");
    }

    // Stage a newly retained interface while the prefix request waits. It
    // must read the committed update, not the earlier single-VPC network.
    sqlx::query("UPDATE instances SET network_config = $1, update_network_config_request = NULL WHERE id = $2")
        .bind(sqlx::types::Json(&first_network))
        .bind(instance_id).execute(&env.pool).await.unwrap();
    let mut attachment = env.db_txn().await;
    db::tenant_prefix_overlap::lock_checks(&mut attachment)
        .await
        .unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(attachment.as_mut())
        .await
        .unwrap();
    let request = prefix_request(second_vpc);
    let prefix_id = request.id.unwrap();
    let api = env.api.clone();
    let waiting = tokio::spawn(async move { api.create_vpc_prefix(Request::new(request)).await });
    wait_for_blocked_query(&env.pool, blocker_pid, "tenant_prefix_overlap:checks").await;
    db::instance::trigger_update_network_config_request(
        &instance_id,
        &first_network,
        &both_networks,
        &mut attachment,
    )
    .await
    .unwrap();
    attachment.commit().await.unwrap();
    let error = waiting
        .await
        .unwrap()
        .expect_err("prefix must recheck the new attachment");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), expected_error);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM network_vpc_prefixes WHERE id = $1")
        .bind(prefix_id)
        .fetch_one(&env.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        db::vpc::find_by_segment(&env.pool, second_segment)
            .await
            .unwrap()
            .unwrap()
            .version,
        candidate_version
    );
    let persisted = db::instance::find_by_id(&env.pool, instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.config.network, first_network);
    assert_eq!(
        persisted.update_network_config_request,
        Some(InstanceNetworkConfigUpdate {
            old_config: first_network.clone(),
            new_config: both_networks,
        })
    );

    // Once only one VPC remains attached, the second copy must persist. A
    // database rejection can no longer conceal an unnecessary Instance check.
    sqlx::query("UPDATE instances SET update_network_config_request = NULL WHERE id = $1")
        .bind(instance_id)
        .execute(&env.pool)
        .await
        .unwrap();
    let request = prefix_request(second_vpc);
    let prefix_id = request.id.unwrap();
    assert_eq!(
        env.api
            .create_vpc_prefix(Request::new(request))
            .await
            .unwrap()
            .into_inner()
            .id,
        Some(prefix_id)
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM network_vpc_prefixes WHERE id = $1")
        .bind(prefix_id)
        .fetch_one(&env.pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let persisted = db::instance::find_by_id(&env.pool, instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.config.network, first_network);
    assert!(persisted.update_network_config_request.is_none());
}

/// Stored duplicate prefixes remain renderable with stateful NSGs. Policy
/// updates reject unsafe routing even without Instances, while startup and DPU
/// configuration also reject unsafe retained routing.
#[crate::sqlx_test]
async fn instance_overlap_stored_pairs_validate_startup_and_dpu_config(pool: sqlx::PgPool) {
    // Establish an active stateless baseline before changing only persisted NSG policy.
    let fixture = create_instance_overlap_fixture(pool, true).await;
    let env = &fixture.env;
    let first_vpc = db::vpc::find_by_segment(&env.pool, fixture.segment_id)
        .await
        .unwrap()
        .unwrap();
    let second_vpc_id = create_instance_overlap_prefix_pair(env, first_vpc.id).await;
    let host = create_managed_host(env).await;
    let instance = host
        .instance_builer(env)
        .config(instance_overlap_config(&fixture))
        .build()
        .await;
    let original = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    let request = || {
        Request::new(rpc::forge::ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(host.dpu().id),
        })
    };
    // Both configuration serving and startup must first accept the baseline.
    let baseline = env
        .api
        .get_managed_host_network_config(request())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(baseline.tenant_interfaces.len(), 1);
    assert!(
        !baseline.tenant_interfaces[0]
            .network_security_group
            .as_ref()
            .unwrap()
            .stateful_egress
    );
    crate::handlers::tenant_prefix_overlap::validate_retained_state(&env.api)
        .await
        .unwrap();

    // Model a stateful saved policy and prove routing isolation remains valid
    // for both startup validation and tenant DPU rendering.
    sqlx::query("UPDATE network_security_groups SET stateful_egress = true WHERE id = $1")
        .bind(&fixture.stateless_nsg_id)
        .execute(&env.pool)
        .await
        .unwrap();
    let rendered = env
        .api
        .get_managed_host_network_config(request())
        .await
        .unwrap()
        .into_inner();
    assert!(
        rendered.tenant_interfaces[0]
            .network_security_group
            .as_ref()
            .unwrap()
            .stateful_egress
    );
    crate::handlers::tenant_prefix_overlap::validate_retained_state(&env.api)
        .await
        .unwrap();
    // Read-only validation and rendering must not rewrite the instance configuration.
    let persisted = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.config.network, original.config.network);
    assert_eq!(
        persisted.config.network_security_group_id,
        original.config.network_security_group_id
    );
    assert_eq!(persisted.config_version, original.config_version);

    // A separate receiver imports one copy safely. Importing the second copy
    // must fail even though the receiver owns neither overlapping prefix.
    let receiver_vpc_id = VpcId::new();
    let receiver_segment = env
        .create_vpc_and_tenant_segments_with_vpc_details(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .id(receiver_vpc_id)
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn)
                .routing_profile_type("INSTANCE_OVERLAP".to_string())
                .metadata(rpc::forge::Metadata {
                    name: "sibling receiver".to_string(),
                    ..Default::default()
                })
                .rpc(),
            1,
        )
        .await[0];
    let receiver_host = create_managed_host(env).await;
    let mut receiver_config = instance_overlap_config(&fixture);
    receiver_config.network = Some(single_interface_network_config(receiver_segment));
    let _receiver_instance = receiver_host
        .instance_builer(env)
        .config(receiver_config)
        .build()
        .await;
    env.api
        .create_vpc_peering(Request::new(rpc::forge::VpcPeeringCreationRequest {
            id: None,
            vpc_id: Some(receiver_vpc_id),
            peer_vpc_id: Some(first_vpc.id),
        }))
        .await
        .unwrap();
    env.api
        .get_managed_host_network_config(Request::new(
            rpc::forge::ManagedHostNetworkConfigRequest {
                dpu_machine_id: Some(receiver_host.dpu().id),
            },
        ))
        .await
        .unwrap();

    let second_vpc = db::vpc::find_by(
        &env.pool,
        db::ObjectColumnFilter::One(db::vpc::IdColumn, &second_vpc_id),
    )
    .await
    .unwrap()
    .pop()
    .unwrap();
    // The second VPC's prefixes still affect the first VPC's isolation even
    // though no Instance uses the second VPC.
    assert!(
        db::instance::find_ids(
            &env.pool,
            model::instance::InstanceSearchFilter {
                vpc_id: Some(second_vpc_id.to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .is_empty()
    );
    let error = env
        .api
        .update_vpc(Request::new(rpc::forge::VpcUpdateRequest {
            id: Some(second_vpc_id),
            if_version_match: Some(second_vpc.version.to_string()),
            metadata: Some(second_vpc.metadata.clone().into()),
            routing_profile_overrides: Some(rpc::forge::VpcRoutingProfileOverrides {
                leak_default_route_from_underlay: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        "the requested policy is not safe for tenant prefix reuse"
    );
    let unchanged_vpc = db::vpc::find_by(
        &env.pool,
        db::ObjectColumnFilter::One(db::vpc::IdColumn, &second_vpc_id),
    )
    .await
    .unwrap()
    .pop()
    .unwrap();
    assert_eq!(unchanged_vpc, second_vpc);
    crate::handlers::tenant_prefix_overlap::validate_retained_state(&env.api)
        .await
        .unwrap();
    env.api
        .get_managed_host_network_config(request())
        .await
        .unwrap();

    enum RetainedFailure {
        PairPolicy,
        VniOwnership,
        Peer(VpcId),
    }
    for (name, failure, dpu_id) in [
        (
            "retained pair policy",
            RetainedFailure::PairPolicy,
            host.dpu().id,
        ),
        (
            "VNI ownership",
            RetainedFailure::VniOwnership,
            host.dpu().id,
        ),
        (
            "direct receiver",
            RetainedFailure::Peer(first_vpc.id),
            host.dpu().id,
        ),
        (
            "sibling receiver",
            RetainedFailure::Peer(receiver_vpc_id),
            receiver_host.dpu().id,
        ),
    ] {
        let peering_id = carbide_uuid::vpc_peering::VpcPeeringId::new();
        // Model state retained across a configuration change or an older
        // writer. Public admission must not be bypassed to create the pair.
        let mut txn = env.pool.txn_begin().await.unwrap();
        match failure {
            RetainedFailure::PairPolicy => {
                sqlx::query("UPDATE vpcs SET routing_profile_overrides = $1 WHERE id = $2")
                    .bind(sqlx::types::Json(model::vpc::VpcRoutingProfileOverrides {
                        leak_default_route_from_underlay: Some(true),
                        ..Default::default()
                    }))
                    .bind(second_vpc_id)
                    .execute(&mut *txn)
                    .await
                    .unwrap();
            }
            RetainedFailure::VniOwnership => {
                sqlx::query("UPDATE vpcs SET status = $1 WHERE id = $2")
                    .bind(sqlx::types::Json(model::vpc::VpcStatus {
                        vni: Some(second_vpc.status.vni.unwrap() + 100000),
                    }))
                    .bind(second_vpc_id)
                    .execute(&mut *txn)
                    .await
                    .unwrap();
            }
            RetainedFailure::Peer(receiver) => {
                db::vpc_peering::create(&mut txn, receiver, second_vpc_id, peering_id)
                    .await
                    .unwrap();
            }
        }
        txn.commit().await.unwrap();

        let startup_error: tonic::Status =
            crate::handlers::tenant_prefix_overlap::validate_retained_state(&env.api)
                .await
                .expect_err(name)
                .into();
        let serving_error = env
            .api
            .get_managed_host_network_config(Request::new(
                rpc::forge::ManagedHostNetworkConfigRequest {
                    dpu_machine_id: Some(dpu_id),
                },
            ))
            .await
            .expect_err(name);
        for error in [startup_error, serving_error] {
            assert_eq!(
                error.code(),
                tonic::Code::InvalidArgument,
                "{name}: {error}"
            );
            assert_eq!(
                error.message(),
                "the requested prefix overlaps address space that is not eligible for reuse",
                "{name}"
            );
        }

        sqlx::query("UPDATE vpcs SET routing_profile_overrides = $1, status = $2 WHERE id = $3")
            .bind(
                second_vpc
                    .config
                    .routing_profile_overrides
                    .as_ref()
                    .map(sqlx::types::Json),
            )
            .bind(sqlx::types::Json(&second_vpc.status))
            .bind(second_vpc_id)
            .execute(&env.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM vpc_peerings WHERE id = $1")
            .bind(peering_id)
            .execute(&env.pool)
            .await
            .unwrap();
    }
    crate::handlers::tenant_prefix_overlap::validate_retained_state(&env.api)
        .await
        .unwrap();
}

#[crate::sqlx_test]
async fn instance_overlap_peering_rejects_combined_networks_with_stored_copies(pool: sqlx::PgPool) {
    use crate::tests::common::api_fixtures::instance::single_interface_network_config_with_vfs;

    let fixture = create_instance_overlap_fixture(pool, true).await;
    let env = &fixture.env;
    let first_vpc = db::vpc::find_by_segment(&env.pool, fixture.segment_id)
        .await
        .unwrap()
        .unwrap();
    let second_vpc = create_instance_overlap_prefix_pair(env, first_vpc.id).await;
    let receiver_vpc = VpcId::new();
    let receiver_segment = env
        .create_vpc_and_tenant_segments_with_vpc_details(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .id(receiver_vpc)
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn)
                .routing_profile_type("INSTANCE_OVERLAP".to_string())
                .metadata(rpc::forge::Metadata {
                    name: "second Instance receiver".to_string(),
                    ..Default::default()
                })
                .rpc(),
            1,
        )
        .await[0];
    let host = create_managed_host(env).await;
    let mut config = instance_overlap_config(&fixture);
    config.network = Some(single_interface_network_config_with_vfs(vec![
        fixture.segment_id,
        receiver_segment,
    ]));
    let instance = host.instance_builer(env).config(config).build().await;
    let before = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();

    // Neither peering endpoint imports both copies. The conflict exists only
    // in the union of the Instance's first and second network interfaces.
    let peering_id = carbide_uuid::vpc_peering::VpcPeeringId::new();
    let error = env
        .api
        .create_vpc_peering(Request::new(rpc::forge::VpcPeeringCreationRequest {
            id: Some(peering_id),
            vpc_id: Some(receiver_vpc),
            peer_vpc_id: Some(second_vpc),
        }))
        .await
        .expect_err("peering must not connect both prefix copies to one Instance");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        error.message(),
        "the requested prefix overlaps address space that is not eligible for reuse"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM vpc_peerings WHERE id = $1")
        .bind(peering_id)
        .fetch_one(&env.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    let after = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.config.network, before.config.network);
    assert_eq!(after.network_config_version, before.network_config_version);
    assert_eq!(
        after.update_network_config_request,
        before.update_network_config_request
    );
}

#[crate::sqlx_test]
async fn instance_overlap_gate_off_preserves_rootless_admin_transition(pool: sqlx::PgPool) {
    use model::site_prefix::{NewTenantManagedSitePrefix, SitePrefixLifecycleState};
    use model::vpc_prefix::{NewVpcPrefix, VpcPrefixConfig};

    let fixture = create_instance_overlap_fixture(pool, false).await;
    let env = &fixture.env;
    let vpc_id = db::vpc::find_by_name(&env.pool, "instance overlap")
        .await
        .unwrap()
        .pop()
        .unwrap()
        .id;
    let prefix = env
        .api
        .create_vpc_prefix(Request::new(rpc::forge::VpcPrefixCreationRequest {
            id: Some(VpcPrefixId::new()),
            prefix: String::new(),
            vpc_id: Some(vpc_id),
            config: Some(rpc::forge::VpcPrefixConfig {
                prefix: "192.0.2.0/24".to_string(),
            }),
            metadata: Some(rpc::forge::Metadata {
                name: "legacy rootless prefix".to_string(),
                ..Default::default()
            }),
            site_prefix_id: None,
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(prefix.site_prefix_id.is_none());

    let host = create_managed_host(env).await;
    let instance = host
        .instance_builer(env)
        .config(instance_overlap_config(&fixture))
        .build()
        .await;
    let original = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    let request = || {
        Request::new(rpc::forge::ManagedHostNetworkConfigRequest {
            dpu_machine_id: Some(host.dpu().id),
        })
    };
    let before = env
        .api
        .get_managed_host_network_config(request())
        .await
        .unwrap()
        .into_inner();
    assert!(!before.use_admin_network);
    assert_eq!(before.tenant_interfaces.len(), 1);

    crate::db_init::create_admin_vpc(&env.api, Some(10_000))
        .await
        .unwrap();
    crate::handlers::tenant_prefix_overlap::validate_retained_state(&env.api)
        .await
        .unwrap();
    let after = env
        .api
        .get_managed_host_network_config(request())
        .await
        .unwrap()
        .into_inner();
    assert!(!after.use_admin_network);
    assert_eq!(after.tenant_interfaces, before.tenant_interfaces);
    let persisted = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.config.network, original.config.network);
    assert_eq!(persisted.config_version, original.config_version);
    assert!(persisted.update_network_config_request.is_none());

    // An operator-managed parent and an unrelated tenant-managed child on the same VPC
    // must not turn the legacy collision into a tenant-managed overlap pair.
    let mut txn = env.db_txn().await;
    db::tenant_prefix_overlap::lock_checks(&mut txn)
        .await
        .unwrap();
    db::site_prefix::reconcile_configured(&mut txn, &["192.0.2.0/24".parse().unwrap()])
        .await
        .unwrap();
    let backfill = db::site_prefix::backfill_vpc_prefix_site_prefix_lineage(&mut txn)
        .await
        .unwrap();
    assert_eq!(backfill.assigned_vpc_prefix_ids, vec![prefix.id.unwrap()]);
    let root = db::site_prefix::create_tenant_managed(
        NewTenantManagedSitePrefix {
            id: SitePrefixId::new(),
            prefix: "10.250.0.0/16".parse().unwrap(),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.parse().unwrap(),
            metadata: model::metadata::Metadata {
                name: "unrelated tenant root".to_string(),
                ..Default::default()
            },
        },
        env.config.max_site_prefixes_per_tenant,
        &mut txn,
    )
    .await
    .unwrap()
    .site_prefix;
    sqlx::query("UPDATE site_prefixes SET lifecycle_state = $1 WHERE id = $2")
        .bind(SitePrefixLifecycleState::Ready)
        .bind(root.id)
        .execute(txn.as_mut())
        .await
        .unwrap();
    let version = sqlx::query_scalar("SELECT version FROM vpcs WHERE id = $1")
        .bind(vpc_id)
        .fetch_one(txn.as_mut())
        .await
        .unwrap();
    db::vpc_prefix::persist(
        NewVpcPrefix {
            id: VpcPrefixId::new(),
            site_prefix_id: Some(root.id),
            vpc_id,
            overlap_vpc_id: None,
            config: VpcPrefixConfig {
                prefix: "10.250.1.0/24".parse().unwrap(),
            },
            metadata: model::metadata::Metadata {
                name: "unrelated tenant prefix".to_string(),
                ..Default::default()
            },
        },
        version,
        &mut txn,
    )
    .await
    .unwrap();
    assert!(
        db::tenant_prefix_overlap::find_duplicate_vpc_ids(txn.as_mut(), false)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !db::tenant_prefix_overlap::vpcs_use_duplicate_space(txn.as_mut(), &[vpc_id])
            .await
            .unwrap()
    );
    let admin_vpc_id = db::vpc::find_by_name(txn.as_mut(), "admin")
        .await
        .unwrap()
        .pop()
        .unwrap()
        .id;
    let mut expected = vec![vpc_id, admin_vpc_id];
    expected.sort_unstable();
    assert_eq!(
        db::tenant_prefix_overlap::find_duplicate_vpc_ids(txn.as_mut(), true)
            .await
            .unwrap(),
        expected
    );
    txn.rollback().await.unwrap();
}

async fn create_deleting_instance_overlap_source(env: &TestEnv) -> NetworkSegmentId {
    use common::api_fixtures::network_segment::{
        FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS, create_tenant_network_segment,
    };
    use model::site_prefix::{NewTenantManagedSitePrefix, SitePrefixLifecycleState};
    use model::vpc_prefix::{DeleteVpcPrefix, NewVpcPrefix, VpcPrefixConfig};

    let other_vpc = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(FIXTURE_TENANT_ORG_ID)
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn)
                .routing_profile_type("INSTANCE_OVERLAP".to_string())
                .metadata(rpc::forge::Metadata {
                    name: "retained source".to_string(),
                    ..Default::default()
                })
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();
    let other_segment = create_tenant_network_segment(
        &env.api,
        other_vpc.id,
        FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[1],
        "other source",
        true,
    )
    .await;
    env.run_network_segment_controller_iteration().await;
    env.run_network_segment_controller_iteration().await;

    // A direct segment and a VpcPrefix use separate exclusions. Seed the
    // retained conflict without dropping either deployed constraint.
    let mut txn = env.db_txn().await;
    db::tenant_prefix_overlap::lock_checks(&mut txn)
        .await
        .unwrap();
    let prefix = "10.119.1.0/24".parse().unwrap();
    let root = db::site_prefix::create_tenant_managed(
        NewTenantManagedSitePrefix {
            id: SitePrefixId::new(),
            prefix,
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.parse().unwrap(),
            metadata: model::metadata::Metadata {
                name: "draining root".to_string(),
                ..Default::default()
            },
        },
        env.config.max_site_prefixes_per_tenant,
        &mut txn,
    )
    .await
    .unwrap()
    .site_prefix;
    sqlx::query("UPDATE site_prefixes SET lifecycle_state = $1 WHERE id = $2")
        .bind(SitePrefixLifecycleState::Deleting)
        .bind(root.id)
        .execute(txn.as_mut())
        .await
        .unwrap();
    let other_id = other_vpc.id.unwrap();
    let version = sqlx::query_scalar("SELECT version FROM vpcs WHERE id = $1")
        .bind(other_id)
        .fetch_one(txn.as_mut())
        .await
        .unwrap();
    let retained_prefix_id = VpcPrefixId::new();
    db::vpc_prefix::persist(
        NewVpcPrefix {
            id: retained_prefix_id,
            site_prefix_id: Some(root.id),
            vpc_id: other_id,
            overlap_vpc_id: None,
            config: VpcPrefixConfig { prefix },
            metadata: model::metadata::Metadata {
                name: "draining prefix".to_string(),
                ..Default::default()
            },
        },
        version,
        &mut txn,
    )
    .await
    .unwrap();
    let version = sqlx::query_scalar("SELECT version FROM vpcs WHERE id = $1")
        .bind(other_id)
        .fetch_one(txn.as_mut())
        .await
        .unwrap();
    db::vpc_prefix::mark_as_deleted(
        &DeleteVpcPrefix {
            id: retained_prefix_id,
        },
        version,
        &mut txn,
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    other_segment
}

#[crate::sqlx_test]
async fn instance_overlap_retains_current_and_pending_sources(pool: sqlx::PgPool) {
    use model::instance::config::network::InstanceNetworkConfigUpdate;

    // With the gate enabled, only the receiver's retained union can reject
    // these conflicts; the gate-off freeze cannot mask a missing source.
    let fixture = create_instance_overlap_fixture(pool, true).await;
    let env = &fixture.env;
    let host = create_managed_host(env).await;
    let instance = host
        .instance_builer(env)
        .config(instance_overlap_config(&fixture))
        .build()
        .await;
    let before = instance.rpc_instance().await.into_inner();
    let stored = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    let other_segment = create_deleting_instance_overlap_source(env).await;
    let overlap_message =
        "the requested prefix overlaps address space that is not eligible for reuse";

    let other_network: model::instance::config::network::InstanceNetworkConfig =
        single_interface_network_config(other_segment)
            .try_into()
            .unwrap();
    for (name, pending, invalid_segment, expected_error) in [
        ("repeated current source", None, false, None),
        (
            "pending new source",
            Some(InstanceNetworkConfigUpdate {
                old_config: stored.config.network.clone(),
                new_config: other_network.clone(),
            }),
            false,
            Some((tonic::Code::InvalidArgument, overlap_message)),
        ),
        (
            "pending old source",
            Some(InstanceNetworkConfigUpdate {
                old_config: other_network.clone(),
                new_config: stored.config.network.clone(),
            }),
            false,
            Some((tonic::Code::InvalidArgument, overlap_message)),
        ),
        (
            "missing segment",
            None,
            true,
            Some((
                tonic::Code::FailedPrecondition,
                "the requested policy is not safe for tenant prefix reuse",
            )),
        ),
    ] {
        let mut retained = stored.clone();
        retained.update_network_config_request = pending;
        let mut candidate = stored.config.clone();
        if invalid_segment {
            candidate.network.interfaces[0].network_segment_id = Some(NetworkSegmentId::new());
        }
        let mut txn = env.db_txn().await;
        db::tenant_prefix_overlap::lock_checks(&mut txn)
            .await
            .unwrap();
        let result = crate::handlers::tenant_prefix_overlap::validate_instance_network(
            &env.api,
            &mut txn,
            &candidate,
            Some(&retained),
        )
        .await
        .map_err(tonic::Status::from);
        match expected_error {
            Some((code, message)) => {
                let error = result.expect_err(name);
                assert_eq!(error.code(), code, "{name}");
                assert_eq!(error.message(), message, "{name}");
            }
            None => result.expect(name),
        }
        txn.rollback().await.unwrap();
    }

    let mut config = before.config.clone().unwrap();
    config.network = Some(single_interface_network_config(other_segment));
    let error = env
        .api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: before.id,
            if_version_match: None,
            config: Some(config),
            metadata: before.metadata.clone(),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(error.message(), overlap_message);
    let persisted = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted.network_config_version,
        stored.network_config_version
    );
    assert_eq!(persisted.config.network, stored.config.network);
    assert!(persisted.update_network_config_request.is_none());
}

#[crate::sqlx_test]
async fn instance_overlap_gate_off_freezes_duplicate_dependent_expansion(pool: sqlx::PgPool) {
    let fixture = create_instance_overlap_fixture(pool, false).await;
    let env = &fixture.env;
    let host = create_managed_host(env).await;
    let instance = host
        .instance_builer(env)
        .config(instance_overlap_config(&fixture))
        .build()
        .await;
    let before = instance.rpc_instance().await.into_inner();
    create_deleting_instance_overlap_source(env).await;

    let error = env
        .api
        .get_managed_host_network_config(Request::new(
            rpc::forge::ManagedHostNetworkConfigRequest {
                dpu_machine_id: Some(host.dpu().id),
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        error.message(),
        "the requested prefix overlaps address space that is not eligible for reuse"
    );

    // The conflicting VPC is not imported by this allocation. Gate-off must
    // still freeze a new receiver while its deleting prefix exists.
    let new_host = create_managed_host(env).await;
    let new_id = carbide_uuid::instance::InstanceId::new();
    let error = env
        .api
        .allocate_instance(Request::new(rpc::forge::InstanceAllocationRequest {
            instance_id: Some(new_id),
            machine_id: Some(new_host.host().id),
            config: Some(instance_overlap_config(&fixture)),
            metadata: before.metadata.clone(),
            ..Default::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        error.message(),
        "the requested prefix overlaps address space that is not eligible for reuse"
    );
    assert!(
        db::instance::find_by_id(&env.pool, new_id)
            .await
            .unwrap()
            .is_none()
    );
}

/// Verifies an instance NSG attachment can commit while overlap admission is
/// locked, because changing ACL policy no longer expands routed address space.
#[crate::sqlx_test]
async fn instance_overlap_nsg_attachment_bypasses_overlap_lock(pool: sqlx::PgPool) {
    use std::time::Duration;

    // Attach an active instance whose NSG can change without changing its network.
    let fixture = create_instance_overlap_fixture(pool, true).await;
    let env = &fixture.env;
    let host = create_managed_host(env).await;
    let instance = host
        .instance_builer(env)
        .config(instance_overlap_config(&fixture))
        .build()
        .await;
    let before = instance.rpc_instance().await.into_inner();
    let mut config = before.config.clone().unwrap();
    config.network_security_group_id = Some(fixture.stateful_nsg_id.clone());
    // Hold the overlap lock and require the NSG-only mutation to finish without it.
    let mut blocker = env.db_txn().await;
    db::tenant_prefix_overlap::lock_checks(&mut blocker)
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        env.api
            .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
                instance_id: before.id,
                if_version_match: None,
                config: Some(config),
                metadata: before.metadata,
            })),
    )
    .await
    .expect("NSG attachment must bypass the overlap lock")
    .unwrap();
    blocker.rollback().await.unwrap();
    // Reload after completion to prove the unblocked request committed its policy.
    let persisted = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted
            .config
            .network_security_group_id
            .unwrap()
            .to_string(),
        fixture.stateful_nsg_id
    );
}

/// Verifies a network-expanding update keeps its original optimistic version
/// while waiting, so a concurrent metadata update cannot be silently replaced.
#[crate::sqlx_test]
async fn instance_network_expansion_wait_preserves_version_and_metadata_bypasses_lock(
    pool: sqlx::PgPool,
) {
    use std::time::Duration;

    use crate::tests::common::api_fixtures::instance::single_interface_network_config_with_vfs;
    use crate::tests::common::api_fixtures::network_segment::{
        FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS, create_tenant_network_segment,
    };
    use crate::tests::common::postgres::wait_for_blocked_query;

    // Add a second ready segment so the first request expands the network and
    // must acquire the overlap lock before it can stage the replacement.
    let fixture = create_instance_overlap_fixture(pool, true).await;
    let env = &fixture.env;
    let vpc = db::vpc::find_by_segment(&env.pool, fixture.segment_id)
        .await
        .unwrap()
        .unwrap();
    let second_segment = create_tenant_network_segment(
        &env.api,
        Some(vpc.id),
        FIXTURE_TENANT_NETWORK_SEGMENT_GATEWAYS[1],
        "expanded Instance network",
        true,
    )
    .await;
    env.run_network_segment_controller_iteration().await;
    env.run_network_segment_controller_iteration().await;

    let host = create_managed_host(env).await;
    let instance = host
        .instance_builer(env)
        .config(instance_overlap_config(&fixture))
        .build()
        .await;
    let before = instance.rpc_instance().await.into_inner();
    let original_config = before.config.clone().unwrap();
    let mut expanded_config = original_config.clone();
    expanded_config.network = Some(single_interface_network_config_with_vfs(vec![
        fixture.segment_id,
        second_segment,
    ]));

    // Hold the overlap lock until the expansion is observably waiting. This
    // proves the later version comparison uses the request-start snapshot.
    let mut blocker = env.db_txn().await;
    db::tenant_prefix_overlap::lock_checks(&mut blocker)
        .await
        .unwrap();
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(blocker.as_mut())
        .await
        .unwrap();
    let api = env.api.clone();
    let instance_id = before.id;
    let waiting_metadata = before.metadata.clone();
    let waiting = tokio::spawn(async move {
        api.update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id,
            if_version_match: None,
            config: Some(expanded_config),
            metadata: waiting_metadata,
        }))
        .await
    });
    wait_for_blocked_query(&env.pool, blocker_pid, "tenant_prefix_overlap:checks").await;

    // A metadata-only update does not expand the network, so it must bypass
    // the overlap lock and advance the Instance version first.
    let mut metadata = before.metadata.clone().unwrap();
    metadata.description = "metadata committed during overlap wait".to_string();
    let updated = tokio::time::timeout(
        Duration::from_secs(10),
        env.api
            .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
                instance_id: before.id,
                if_version_match: None,
                config: Some(original_config),
                metadata: Some(metadata.clone()),
            })),
    )
    .await
    .expect("metadata update must bypass the overlap lock")
    .unwrap()
    .into_inner();
    assert_eq!(
        updated.metadata.as_ref().unwrap().description,
        metadata.description
    );
    blocker.commit().await.unwrap();

    // The waiting update must fail against its original version, preserving
    // both the concurrent metadata and the original one-interface network.
    let error = waiting.await.unwrap().unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains(&before.config_version));
    let persisted = instance.rpc_instance().await.into_inner();
    assert_eq!(persisted.config_version, updated.config_version);
    assert_eq!(
        persisted.metadata.unwrap().description,
        metadata.description
    );
    assert_eq!(
        persisted.config.unwrap().network.unwrap().interfaces.len(),
        1
    );
}

/// Compares an expected instance configuration with the actual instance configuration
///
/// We can't directly call `assert_eq` since carbide will fill in details into various fields
/// that are not expected
fn assert_config_equals(
    actual: &rpc::forge::InstanceConfig,
    expected: &rpc::forge::InstanceConfig,
) {
    let mut expected = expected.clone();
    let mut actual = actual.clone();
    if let Some(network) = &mut expected.network {
        network.interfaces.iter_mut().for_each(|x| {
            if let Some(NetworkDetails::VpcPrefixId(_)) = x.network_details {
                x.network_segment_id = None;
            }
        });
    }
    if let Some(network) = &mut actual.network {
        network.interfaces.iter_mut().for_each(|x| {
            if let Some(NetworkDetails::VpcPrefixId(_)) = x.network_details {
                x.network_segment_id = None;
            }
        });
    }
    assert_eq!(expected, actual);
}

/// Compares instance metadata for equality
///
/// Since metadata is transmitted as an unordered list, using `assert_eq!` won't
/// provide expected results
fn assert_metadata_equals(actual: &rpc::forge::Metadata, expected: &rpc::forge::Metadata) {
    let mut actual = actual.clone();
    let mut expected = expected.clone();
    actual.labels.sort_by(|l1, l2| l1.key.cmp(&l2.key));
    expected.labels.sort_by(|l1, l2| l1.key.cmp(&l2.key));
    assert_eq!(actual, expected);
}

/// Legacy allocations without a snapshot retain the live tenant preparation
/// guard, including its unchanged-intent and clear-all exceptions.
#[crate::sqlx_test]
async fn tenant_nic_firmware_selection_guards_legacy_spx_config_updates(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let host = create_managed_host(&env).await;
    let profile_id = "spx-config-update-profile";

    // Reach Ready before discovering the DPA, then represent an allocation
    // created before snapshot capture existed.
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    sqlx::query("UPDATE instances SET nic_firmware_snapshot = NULL WHERE id = $1")
        .bind(instance.id)
        .execute(&env.pool)
        .await
        .unwrap();
    set_tenant_nic_firmware_profile(&env, Some(profile_id)).await;
    let allocation = create_spx_allocation_request(&env, &host, segment_id).await;
    let requested_spx = allocation.config.unwrap().spxconfig.unwrap();
    let before = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert!(before.config.spxconfig.spx_attachments.is_empty());
    assert!(before.nic_firmware_snapshot.is_none());
    let initial = instance.rpc_instance().await.into_inner();
    let mut requested_config = initial.config.unwrap();
    requested_config.spxconfig = Some(requested_spx);
    let add_attachment = rpc::forge::InstanceConfigUpdateRequest {
        instance_id: Some(instance.id),
        if_version_match: Some(before.config_version.to_string()),
        config: Some(requested_config),
        metadata: initial.metadata,
    };

    let error = env
        .api
        .update_instance_config(Request::new(add_attachment.clone()))
        .await
        .expect_err("tenant firmware selection blocks attachment addition");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("NIC firmware preparation"));
    assert!(!error.message().contains(profile_id));
    let rejected = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rejected.config.spxconfig, before.config.spxconfig);
    assert_eq!(rejected.spx_config_version, before.spx_config_version);
    assert_eq!(rejected.config_version, before.config_version);

    // The same request must bind successfully once the requirement is cleared;
    // an invalid partition or device must not account for the rejection above.
    set_tenant_nic_firmware_profile(&env, None).await;
    let attached = env
        .api
        .update_instance_config(Request::new(add_attachment))
        .await
        .expect("attach SPX after clearing the tenant selection")
        .into_inner();
    let bound = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bound.config.spxconfig.spx_attachments.len(), 1);
    assert_eq!(
        bound.config.spxconfig.spx_attachments[0]
            .mac_address
            .as_deref(),
        Some(TENANT_FIRMWARE_DPA_MAC)
    );
    assert_eq!(
        bound.spx_config_version.version_nr(),
        before.spx_config_version.version_nr() + 1
    );
    assert_eq!(
        bound.config_version.version_nr(),
        before.config_version.version_nr() + 1
    );

    // An already attached device must not bypass preparation by selecting a
    // different partition owned by the same tenant.
    set_tenant_nic_firmware_profile(&env, Some(profile_id)).await;
    let replacement_partition_id = env
        .api
        .create_spx_partition(Request::new(rpc::forge::SpxPartitionCreationRequest {
            metadata: Some(rpc::forge::Metadata {
                name: "replacement-spx-partition".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
            ..Default::default()
        }))
        .await
        .expect("create another partition owned by the instance tenant")
        .into_inner()
        .id
        .unwrap();
    assert_ne!(
        replacement_partition_id,
        bound.config.spxconfig.spx_attachments[0].spx_partition_id
    );
    let mut replacement_config = attached.config.clone().unwrap();
    replacement_config
        .spxconfig
        .as_mut()
        .unwrap()
        .spx_attachments[0]
        .spx_partition_id = Some(replacement_partition_id);
    let replace_attachment = rpc::forge::InstanceConfigUpdateRequest {
        instance_id: Some(instance.id),
        if_version_match: Some(bound.config_version.to_string()),
        config: Some(replacement_config),
        metadata: attached.metadata,
    };
    let error = env
        .api
        .update_instance_config(Request::new(replace_attachment.clone()))
        .await
        .expect_err("tenant firmware selection blocks attachment replacement");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("NIC firmware preparation"));
    assert!(!error.message().contains(profile_id));
    let rejected = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rejected.config.spxconfig, bound.config.spxconfig);
    assert_eq!(rejected.spx_config_version, bound.spx_config_version);
    assert_eq!(rejected.config_version, bound.config_version);

    // Retry the exact replacement after clearing the requirement to prove the
    // partition change is valid and still binds the same DPA row.
    set_tenant_nic_firmware_profile(&env, None).await;
    let replacement_response = env
        .api
        .update_instance_config(Request::new(replace_attachment))
        .await
        .expect("replace SPX partition after clearing the tenant selection")
        .into_inner();
    let replaced = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replaced.config.spxconfig.spx_attachments.len(), 1);
    assert_eq!(
        replaced.config.spxconfig.spx_attachments[0].spx_partition_id,
        replacement_partition_id
    );
    assert_eq!(
        replaced.config.spxconfig.spx_attachments[0]
            .mac_address
            .as_deref(),
        Some(TENANT_FIRMWARE_DPA_MAC)
    );
    assert_eq!(
        replaced.spx_config_version.version_nr(),
        bound.spx_config_version.version_nr() + 1
    );
    assert_eq!(
        replaced.config_version.version_nr(),
        bound.config_version.version_nr() + 1
    );

    // A later operator selection must allow full config replacements that keep
    // the existing attachment intent, including Core's persisted MAC binding.
    set_tenant_nic_firmware_profile(&env, Some(profile_id)).await;
    let mut metadata = replacement_response.metadata.unwrap();
    metadata.description = "updated after the tenant selected firmware".to_string();
    let updated = env
        .api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance.id),
            if_version_match: Some(replaced.config_version.to_string()),
            config: replacement_response.config,
            metadata: Some(metadata.clone()),
        }))
        .await
        .expect("unchanged SPX intent permits a full config replacement")
        .into_inner();
    let preserved = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(preserved.config.spxconfig, replaced.config.spxconfig);
    assert_eq!(preserved.spx_config_version, replaced.spx_config_version);
    assert_eq!(preserved.metadata.description, metadata.description);
    assert_eq!(
        preserved.nic_firmware_snapshot,
        before.nic_firmware_snapshot
    );
    assert_eq!(
        preserved.config_version.version_nr(),
        replaced.config_version.version_nr() + 1
    );

    // Removing attachments remains available while preparation is required.
    let mut cleared_config = updated.config.unwrap();
    cleared_config.spxconfig = Some(rpc::forge::InstanceSpxConfig {
        spx_attachments: vec![],
    });
    env.api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance.id),
            if_version_match: Some(preserved.config_version.to_string()),
            config: Some(cleared_config),
            metadata: updated.metadata,
        }))
        .await
        .expect("tenant firmware selection permits clearing SPX attachments");
    let cleared = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert!(cleared.config.spxconfig.spx_attachments.is_empty());
    assert_eq!(cleared.nic_firmware_snapshot, before.nic_firmware_snapshot);
    assert_eq!(
        cleared.spx_config_version.version_nr(),
        preserved.spx_config_version.version_nr() + 1
    );
    assert_eq!(
        cleared.config_version.version_nr(),
        preserved.config_version.version_nr() + 1
    );
}

/// Clearing a live tenant selection cannot erase the requirement captured by an
/// existing allocation, even if that allocation initially had no attachments.
#[crate::sqlx_test]
async fn frozen_nic_firmware_requirement_prevents_later_attachment(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let host = create_managed_host(&env).await;
    set_tenant_nic_firmware_profile(&env, Some("captured-before-attachment")).await;
    let instance = host
        .instance_builer(&env)
        .tenant_org(FIXTURE_TENANT_ORG_ID)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let allocation = create_spx_allocation_request(&env, &host, segment_id).await;
    let before = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    let frozen = before.nic_firmware_snapshot.as_ref().unwrap();
    assert!(frozen.targets.is_empty());
    assert_eq!(
        frozen
            .tenant
            .as_ref()
            .unwrap()
            .profile_id
            .as_ref()
            .unwrap()
            .to_string(),
        "captured-before-attachment"
    );

    // This removes the existing live-selection guard from the rejection path.
    // Only the allocation's saved requirement can prevent the new attachment.
    set_tenant_nic_firmware_profile(&env, None).await;
    let current = instance.rpc_instance().await.into_inner();
    let mut requested = current.config.unwrap();
    requested.spxconfig = allocation.config.unwrap().spxconfig;
    let error = env
        .api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance.id),
            if_version_match: Some(before.config_version.to_string()),
            config: Some(requested),
            metadata: current.metadata,
        }))
        .await
        .expect_err("captured requirement still applies after the live setting is cleared");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("frozen NIC firmware requirement"));
    let after = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.config.spxconfig, before.config.spxconfig);
    assert_eq!(after.spx_config_version, before.spx_config_version);
    assert_eq!(after.config_version, before.config_version);
    assert_eq!(after.nic_firmware_snapshot, before.nic_firmware_snapshot);

    let current = instance.rpc_instance().await.into_inner();
    let mut metadata = current.metadata.unwrap();
    metadata.description = "metadata-only update with a frozen requirement".to_string();
    env.api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance.id),
            if_version_match: Some(after.config_version.to_string()),
            config: current.config,
            metadata: Some(metadata.clone()),
        }))
        .await
        .expect("captured requirement permits a metadata-only update");
    let updated = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&updated.config).unwrap(),
        serde_json::to_value(&before.config).unwrap()
    );
    assert_eq!(updated.spx_config_version, before.spx_config_version);
    assert_eq!(updated.nic_firmware_snapshot, before.nic_firmware_snapshot);
    assert_eq!(updated.metadata.description, metadata.description);
    assert_eq!(
        updated.config_version.version_nr(),
        after.config_version.version_nr() + 1
    );
}

/// Frozen absence governs later SPX edits despite a live tenant selection, and
/// retained binding evidence still rejects drift after partial or full removal.
#[crate::sqlx_test]
async fn frozen_nic_firmware_binding_survives_spx_clear_and_inventory_drift(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let host = create_managed_host(&env).await;
    let request = create_spx_allocation_request(&env, &host, segment_id).await;
    let added_mac = "02:11:22:33:44:66";
    env.api
        .create_dpa_interface(Request::new(rpc::forge::DpaInterfaceCreationRequest {
            mac_addr: added_mac.to_string(),
            machine_id: Some(*host.host().id),
            device_type: "ConnectX7".to_string(),
            pci_name: "0000:dd:00.0".to_string(),
            device_description: Some("NVIDIA ConnectX-7".to_string()),
            interface_type: rpc::forge::DpaInterfaceType::Svpc.into(),
        }))
        .await
        .unwrap();
    let pci_name = "0000:cc:00.0";
    let observed = rpc::protos::mlx_device::MlxDeviceInfo {
        pci_name: pci_name.to_string(),
        device_type: "ConnectX7".to_string(),
        psid: "MT_0000000838".to_string(),
        device_description: "NVIDIA ConnectX-7".to_string(),
        part_number: "MCX75310AAS-NEAT".to_string(),
        fw_version_current: "28.43.1014".to_string(),
        base_mac: TENANT_FIRMWARE_DPA_MAC.to_string(),
        base_guid: Some("0011223344556677".to_string()),
        ..Default::default()
    }
    .try_into()
    .expect("valid DPA device report");
    let mut txn = env.db_txn().await;
    db::dpa_interface::update_device_info(txn.as_mut(), *host.host().id, pci_name, &observed)
        .await
        .unwrap();
    let observed_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT device_info_ts FROM dpa_interfaces WHERE machine_id = $1 AND pci_name = $2",
    )
    .bind(host.host().id)
    .bind(pci_name)
    .fetch_one(txn.as_mut())
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let allocated = env
        .api
        .allocate_instance(Request::new(request))
        .await
        .unwrap()
        .into_inner();
    let instance_id = allocated.id.unwrap();

    // Exercise the public configuration writer in its supported state.
    let mut txn = env.db_txn().await;
    db::machine::update_state(
        txn.as_mut(),
        &host.host().id,
        &ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        },
    )
    .await
    .unwrap();
    txn.commit().await.unwrap();
    let before = db::instance::find_by_id(&env.pool, instance_id)
        .await
        .unwrap()
        .unwrap();
    let frozen = before.nic_firmware_snapshot.as_ref().unwrap();
    assert!(frozen.tenant.is_none());
    assert_eq!(frozen.targets.len(), 1);
    assert_eq!(
        frozen.targets[0].mac_address.to_string(),
        TENANT_FIRMWARE_DPA_MAC
    );
    assert!(!frozen.targets[0].blocked_reason.is_empty());
    assert_eq!(frozen.targets[0].observed_device.as_ref(), Some(&observed));
    assert_eq!(frozen.targets[0].observed_at, Some(observed_at));

    // The live selection cannot replace captured absence. The additional target
    // keeps its baseline; neither it nor a new firmware requirement is frozen.
    set_tenant_nic_firmware_profile(&env, Some("selected-after-allocation")).await;
    let partition = env
        .api
        .create_spx_partition(Request::new(rpc::forge::SpxPartitionCreationRequest {
            metadata: Some(rpc::forge::Metadata {
                name: "same-binding-partition".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let mut addition = allocated.config.clone().unwrap();
    let attachments = &mut addition.spxconfig.as_mut().unwrap().spx_attachments;
    let mut additional_attachment = attachments[0].clone();
    additional_attachment.device_instance = 1;
    attachments.push(additional_attachment);
    let mut partition_change = addition.clone();
    partition_change.spxconfig.as_mut().unwrap().spx_attachments[0].spx_partition_id =
        Some(partition);
    let mut partial_removal = partition_change.clone();
    partial_removal
        .spxconfig
        .as_mut()
        .unwrap()
        .spx_attachments
        .retain(|attachment| attachment.device_instance == 0);

    let mut expected_addition = before.config.spxconfig.clone();
    let mut additional_attachment = expected_addition.spx_attachments[0].clone();
    additional_attachment.device_instance = 1;
    additional_attachment.mac_address = Some(added_mac.to_string());
    expected_addition
        .spx_attachments
        .insert(0, additional_attachment);
    let mut expected_partition_change = expected_addition.clone();
    expected_partition_change.spx_attachments[1].spx_partition_id = partition;
    let mut expected_partial_removal = expected_partition_change.clone();
    expected_partial_removal.spx_attachments.remove(0);

    let mut current = before.clone();
    for (name, config, expected) in [
        // Captured absence, not the later live selection, governs new selectors.
        ("baseline-only addition", addition, expected_addition),
        // A partition change retains the original target's DPA binding.
        (
            "same-binding partition change",
            partition_change,
            expected_partition_change,
        ),
        // Removal stays valid even when another attachment remains requested.
        ("partial removal", partial_removal, expected_partial_removal),
    ] {
        env.api
            .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(instance_id),
                if_version_match: Some(current.config_version.to_string()),
                config: Some(config),
                metadata: allocated.metadata.clone(),
            }))
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let updated = db::instance::find_by_id(&env.pool, instance_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.config.spxconfig, expected, "{name}");
        assert_eq!(
            updated.nic_firmware_snapshot, before.nic_firmware_snapshot,
            "{name}"
        );
        assert_eq!(
            updated.config_version.version_nr(),
            current.config_version.version_nr() + 1,
            "{name}"
        );
        assert_eq!(
            updated.spx_config_version.version_nr(),
            current.spx_config_version.version_nr() + 1,
            "{name}"
        );
        current = updated;
    }

    // Sorting now puts a different DPA at device_instance 0. The ordinary mapper
    // can bind it, so the frozen-binding guard must distinguish the two rows.
    env.api
        .create_dpa_interface(Request::new(rpc::forge::DpaInterfaceCreationRequest {
            mac_addr: "02:11:22:33:44:77".to_string(),
            machine_id: Some(*host.host().id),
            device_type: "ConnectX7".to_string(),
            pci_name: "0000:aa:00.0".to_string(),
            device_description: Some("NVIDIA ConnectX-7".to_string()),
            interface_type: rpc::forge::DpaInterfaceType::Svpc.into(),
        }))
        .await
        .unwrap();
    let partition = env
        .api
        .create_spx_partition(Request::new(rpc::forge::SpxPartitionCreationRequest {
            metadata: Some(rpc::forge::Metadata {
                name: "binding-drift-partition".to_string(),
                ..Default::default()
            }),
            tenant_organization_id: FIXTURE_TENANT_ORG_ID.to_string(),
            ..Default::default()
        }))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();
    let mut replacement = allocated.config.unwrap();
    replacement.spxconfig.as_mut().unwrap().spx_attachments[0].spx_partition_id = Some(partition);
    let error = env
        .api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance_id),
            if_version_match: Some(current.config_version.to_string()),
            config: Some(replacement.clone()),
            metadata: allocated.metadata.clone(),
        }))
        .await
        .expect_err("partition edit must not silently choose a different DPA row");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(
        error
            .message()
            .contains("frozen NIC firmware target binding")
    );
    let rejected = db::instance::find_by_id(&env.pool, instance_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rejected.config.spxconfig, current.config.spxconfig);
    assert_eq!(rejected.config_version, current.config_version);
    assert_eq!(rejected.spx_config_version, current.spx_config_version);
    assert_eq!(rejected.nic_firmware_snapshot, before.nic_firmware_snapshot);

    // Removal is still possible, but it does not discard the evidence needed
    // to detect the same remapping on a later reattachment.
    let mut empty = replacement.clone();
    empty.spxconfig.as_mut().unwrap().spx_attachments.clear();
    env.api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance_id),
            if_version_match: Some(current.config_version.to_string()),
            config: Some(empty),
            metadata: allocated.metadata.clone(),
        }))
        .await
        .unwrap();
    let cleared = db::instance::find_by_id(&env.pool, instance_id)
        .await
        .unwrap()
        .unwrap();
    assert!(cleared.config.spxconfig.spx_attachments.is_empty());
    assert_eq!(cleared.nic_firmware_snapshot, before.nic_firmware_snapshot);
    assert_eq!(
        cleared.config_version.version_nr(),
        current.config_version.version_nr() + 1
    );
    assert_eq!(
        cleared.spx_config_version.version_nr(),
        current.spx_config_version.version_nr() + 1
    );
    let error = env
        .api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance_id),
            if_version_match: Some(cleared.config_version.to_string()),
            config: Some(replacement),
            metadata: allocated.metadata,
        }))
        .await
        .expect_err("clearing attachments must not permit changed frozen binding on reattachment");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        "invalid value: SPX attachment for device NVIDIA ConnectX-7 instance 0 would change its frozen NIC firmware target binding"
    );
    let final_instance = db::instance::find_by_id(&env.pool, instance_id)
        .await
        .unwrap()
        .unwrap();
    assert!(final_instance.config.spxconfig.spx_attachments.is_empty());
    assert_eq!(final_instance.config_version, cleared.config_version);
    assert_eq!(
        final_instance.spx_config_version,
        cleared.spx_config_version
    );
    assert_eq!(
        final_instance.nic_firmware_snapshot,
        before.nic_firmware_snapshot
    );
}

#[crate::sqlx_test]
async fn test_update_instance_config(_: PgPoolOptions, options: PgConnectOptions) {
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host(&env).await;

    let initial_os = rpc::forge::InstanceOperatingSystemConfig {
        phone_home_enabled: false,
        run_provisioning_instructions_on_every_boot: false,
        user_data: Some("SomeRandomData1".to_string()),
        variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(
            rpc::forge::InlineIpxe {
                ipxe_script: "SomeRandomiPxe1".to_string(),
            },
        )),
    };

    let initial_config = rpc::InstanceConfig {
        tenant: Some(default_tenant_config()),
        os: Some(initial_os.clone()),
        network: Some(single_interface_network_config(segment_id)),
        infiniband: None,
        network_security_group_id: None,
        dpu_extension_services: None,
        nvlink: None,
        spxconfig: None,
        power_profile: Some("baseline".to_string()),
    };

    let initial_metadata = rpc::Metadata {
        name: "Name1".to_string(),
        description: "Desc1".to_string(),
        labels: vec![],
    };

    let tinstance = mh
        .instance_builer(&env)
        .config(initial_config.clone())
        .metadata(initial_metadata.clone())
        .build()
        .await;

    let instance = tinstance.rpc_instance().await;

    assert_eq!(
        instance.status().configs_synced(),
        rpc::forge::SyncState::Synced
    );

    assert_eq!(instance.status().tenant(), rpc::forge::TenantState::Ready);

    assert_config_equals(instance.config().inner(), &initial_config);
    assert_metadata_equals(instance.metadata(), &initial_metadata);
    let initial_config_version = instance.config_version();
    assert_eq!(initial_config_version.version_nr(), 1);

    let updated_os_1 = rpc::forge::InstanceOperatingSystemConfig {
        phone_home_enabled: true,
        run_provisioning_instructions_on_every_boot: true,
        user_data: Some("SomeRandomData2".to_string()),
        variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(
            rpc::forge::InlineIpxe {
                ipxe_script: "SomeRandomiPxe2".to_string(),
            },
        )),
    };
    let mut updated_config_1 = initial_config.clone();
    updated_config_1.os = Some(updated_os_1);
    updated_config_1.power_profile = Some("balanced".to_string());
    updated_config_1.tenant.as_mut().unwrap().tenant_keyset_ids =
        vec!["a".to_string(), "b".to_string()];
    let updated_metadata_1 = rpc::Metadata {
        name: "Name2".to_string(),
        description: "Desc2".to_string(),
        labels: vec![rpc::forge::Label {
            key: "Key1".to_string(),
            value: None,
        }],
    };

    let instance = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(updated_config_1.clone()),
                metadata: Some(updated_metadata_1.clone()),
            },
        ))
        .await
        .unwrap()
        .into_inner();

    assert_config_equals(instance.config.as_ref().unwrap(), &updated_config_1);
    assert_metadata_equals(instance.metadata.as_ref().unwrap(), &updated_metadata_1);
    let updated_config_version = instance.config_version.parse::<ConfigVersion>().unwrap();
    assert_eq!(updated_config_version.version_nr(), 2);

    assert_eq!(
        instance.status.as_ref().unwrap().configs_synced(),
        rpc::forge::SyncState::Pending
    );

    assert_eq!(
        instance
            .status
            .as_ref()
            .unwrap()
            .tenant
            .as_ref()
            .unwrap()
            .state(),
        rpc::forge::TenantState::Provisioning
    );

    // Phone home to transition from provisioning to configuring state
    let mut phone_home_req = tonic::Request::new(rpc::forge::InstancePhoneHomeLastContactRequest {
        instance_id: Some(tinstance.id),
    });
    let mut auth_context = crate::auth::AuthContext::default();
    auth_context
        .principals
        .push(carbide_authn::middleware::Principal::SpiffeMachineIdentifier(mh.id.to_string()));
    phone_home_req.extensions_mut().insert(auth_context);
    env.api
        .update_instance_phone_home_last_contact(phone_home_req)
        .await
        .unwrap();

    // Find our instance details again, which should now
    // be updated.
    let instance = tinstance.rpc_instance().await;

    // Post-phone-home, sync should still be pending, but state Configuring.
    assert_eq!(
        instance.status().configs_synced(),
        rpc::forge::SyncState::Pending
    );

    // And we should be ready from the tenant's perspective.
    assert_eq!(
        instance.status().tenant(),
        rpc::forge::TenantState::Configuring
    );

    // Update the network
    mh.network_configured(&env).await;

    // Find our instance details again, which should now
    // be updated.
    let instance = tinstance.rpc_instance().await;

    // Post-configure, we should now be synced.
    assert_eq!(
        instance.status().configs_synced(),
        rpc::forge::SyncState::Synced
    );

    // And we should be ready from the tenant's perspective.
    assert_eq!(instance.status().tenant(), rpc::forge::TenantState::Ready);

    let updated_os_2 = rpc::forge::InstanceOperatingSystemConfig {
        phone_home_enabled: false,
        run_provisioning_instructions_on_every_boot: false,
        user_data: Some("SomeRandomData3".to_string()),
        variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(
            rpc::forge::InlineIpxe {
                ipxe_script: "SomeRandomiPxe3".to_string(),
            },
        )),
    };
    let mut updated_config_2 = initial_config.clone();
    updated_config_2.os = Some(updated_os_2);
    updated_config_2.power_profile = None;
    updated_config_2.tenant.as_mut().unwrap().tenant_keyset_ids = vec!["c".to_string()];
    let updated_metadata_2 = rpc::Metadata {
        name: "Name12".to_string(),
        description: "".to_string(),
        labels: vec![
            rpc::forge::Label {
                key: "Key11".to_string(),
                value: Some("Value11".to_string()),
            },
            rpc::forge::Label {
                key: "Key12".to_string(),
                value: None,
            },
        ],
    };

    // Start a conditional update first that specifies the wrong last version.
    // This should fail.
    let status = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: Some(initial_config_version.version_string()),
                config: Some(updated_config_2.clone()),
                metadata: Some(updated_metadata_2.clone()),
            },
        ))
        .await
        .expect_err("RPC call should fail with PreconditionFailed error");
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        status.message(),
        format!(
            "an object of type instance was intended to be modified did not have the expected version {}",
            initial_config_version.version_string()
        ),
        "Message is {}",
        status.message()
    );

    // Using the correct current version should allow the update
    let instance = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: Some(updated_config_version.version_string()),
                config: Some(updated_config_2.clone()),
                metadata: Some(updated_metadata_2.clone()),
            },
        ))
        .await
        .unwrap()
        .into_inner();

    let mut expected_config_2 = updated_config_2.clone();
    expected_config_2.power_profile = Some("balanced".to_string());
    assert_config_equals(instance.config.as_ref().unwrap(), &expected_config_2);
    assert_metadata_equals(instance.metadata.as_ref().unwrap(), &updated_metadata_2);
    let updated_config_version = instance.config_version.parse::<ConfigVersion>().unwrap();
    assert_eq!(updated_config_version.version_nr(), 3);

    let mut clear_power_profile_config = expected_config_2.clone();
    clear_power_profile_config.power_profile = Some(String::new());
    let instance = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: Some(updated_config_version.version_string()),
                config: Some(clear_power_profile_config),
                metadata: Some(updated_metadata_2.clone()),
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(instance.config.unwrap().power_profile, None);
    assert_eq!(
        instance
            .config_version
            .parse::<ConfigVersion>()
            .unwrap()
            .version_nr(),
        4
    );

    // Try to update a non-existing instance
    let unknown_instance = uuid::Uuid::new_v4();
    let status = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(unknown_instance.into()),
                if_version_match: None,
                config: Some(updated_config_2.clone()),
                metadata: Some(updated_metadata_2.clone()),
            },
        ))
        .await
        .expect_err("RPC call should fail with NotFound error");
    assert_eq!(status.code(), tonic::Code::NotFound);
    assert_eq!(
        status.message(),
        format!("instance not found: {unknown_instance}"),
        "Message is {}",
        status.message()
    );
}

#[crate::sqlx_test]
async fn test_infrastructure_workload_update_preserves_legacy_cleanup(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let (original_segment, replacement_segment) = env.create_vpc_and_dual_tenant_segment().await;
    let host = create_managed_host(&env).await;
    let instance = host
        .instance_builer(&env)
        .single_interface_network_config(original_segment)
        .build()
        .await;
    let original = instance.rpc_instance().await;
    let original_addresses = db::instance_address::find_by_segment_id(&env.pool, &original_segment)
        .await
        .unwrap();
    assert_eq!(original_addresses.len(), 1);
    let original_address = original_addresses[0].address;
    sqlx::query("UPDATE network_segments SET network_segment_type = $2 WHERE id = $1")
        .bind(replacement_segment)
        .bind(model::network_segment::NetworkSegmentType::Underlay)
        .execute(&env.pool)
        .await
        .unwrap();

    let mut requested = original.config().inner().clone();
    requested.network = Some(single_interface_network_config(replacement_segment));
    let error = env
        .api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance.id),
            if_version_match: None,
            config: Some(requested),
            metadata: Some(original.metadata().clone()),
        }))
        .await
        .expect_err("replacement infrastructure attachment must fail");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert!(
        error.message().contains(&format!(
            "network segment {replacement_segment} has type Underlay"
        )),
        "{error}"
    );
    let retained = instance.db_instance(&env.pool).await;
    assert!(retained.update_network_config_request.is_none());
    let [retained_interface] = retained.config.network.interfaces.as_slice() else {
        panic!("rejection must retain exactly the original interface");
    };
    assert_eq!(
        retained_interface.network_segment_id,
        Some(original_segment)
    );
    let retained_addresses = db::instance_address::find_by_segment_id(&env.pool, &original_segment)
        .await
        .unwrap();
    assert_eq!(retained_addresses.len(), 1);
    assert_eq!(retained_addresses[0].instance_id, instance.id);
    assert_eq!(retained_addresses[0].address, original_address);
    let rejected_counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM instance_addresses WHERE segment_id = $1),
                (SELECT count(*) FROM machine_interface_addresses a
                 JOIN machine_interfaces i ON i.id = a.interface_id WHERE i.segment_id = $1)",
    )
    .bind(replacement_segment)
    .fetch_one(&env.pool)
    .await
    .unwrap();
    assert_eq!(rejected_counts, (0, 0));

    // Retyping a valid allocation seeds a stored infrastructure binding without
    // admitting a new one. Restore Tenant on the replacement for normal cleanup.
    for (segment_id, segment_type) in [
        (
            original_segment,
            model::network_segment::NetworkSegmentType::Admin,
        ),
        (
            replacement_segment,
            model::network_segment::NetworkSegmentType::Tenant,
        ),
    ] {
        sqlx::query("UPDATE network_segments SET network_segment_type = $2 WHERE id = $1")
            .bind(segment_id)
            .bind(segment_type)
            .execute(&env.pool)
            .await
            .unwrap();
    }
    let inspected = instance.rpc_instance().await;
    let [inspected_interface] = inspected.config().network().interfaces.as_slice() else {
        panic!("inspection must expose exactly the stored infrastructure binding");
    };
    assert_eq!(
        inspected_interface.network_segment_id,
        Some(original_segment)
    );
    let [inspected_status] = inspected.status().network().interfaces.as_slice() else {
        panic!("inspection must expose the applied interface");
    };
    assert_eq!(inspected_status.addresses, [original_address.to_string()]);
    let mut removal = inspected.config().inner().clone();
    removal.network = Some(single_interface_network_config(replacement_segment));
    env.api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance.id),
            if_version_match: None,
            config: Some(removal),
            metadata: Some(inspected.metadata().clone()),
        }))
        .await
        .expect("legacy infrastructure binding can be replaced with Tenant");
    env.run_machine_state_controller_iteration_network_config_return_to_ready(&host, false)
        .await;
    let completed = instance.db_instance(&env.pool).await;
    assert!(completed.update_network_config_request.is_none());
    let [completed_interface] = completed.config.network.interfaces.as_slice() else {
        panic!("cleanup must retain exactly the replacement interface");
    };
    assert_eq!(
        completed_interface.network_segment_id,
        Some(replacement_segment)
    );
    assert_eq!(
        db::instance_address::count_by_segment_id(&env.pool, &original_segment)
            .await
            .unwrap(),
        0
    );
    let replacement_addresses =
        db::instance_address::find_by_segment_id(&env.pool, &replacement_segment)
            .await
            .unwrap();
    let [replacement_address] = replacement_addresses.as_slice() else {
        panic!("replacement must own exactly one address");
    };
    assert_eq!(replacement_address.instance_id, instance.id);
    assert_eq!(
        completed_interface
            .ip_addrs
            .values()
            .copied()
            .collect::<Vec<_>>(),
        [replacement_address.address]
    );
}

#[crate::sqlx_test]
async fn test_infrastructure_workload_retains_slaac_binding_during_sibling_removal(
    pool: sqlx::PgPool,
) {
    let env =
        create_test_env_with_overrides(pool, TestEnvOverrides::default().with_fnn_config(None))
            .await;
    let tenant = default_tenant_config();
    create_fixture_tenant(&env, tenant.tenant_organization_id.clone())
        .await
        .unwrap();
    let fixture = create_fnn_vpc_prefix_fixture(
        &env,
        &tenant.tenant_organization_id,
        "retained SLAAC VPC",
        "retained SLAAC prefix",
        "fd42:2403:9::/62",
        true,
    )
    .await;
    let mut network =
        single_vpc_interface_network(NetworkDetails::VpcPrefixId(fixture.vpc_prefix_id));
    let mut sibling = network.interfaces[0].clone();
    sibling.function_type = rpc::InterfaceFunctionType::Virtual as i32;
    sibling.virtual_function_id = Some(1);
    network.interfaces.push(sibling);
    let host = create_managed_host(&env).await;
    let instance = host.instance_builer(&env).network(network).build().await;
    let initial = instance.db_instance(&env.pool).await;
    assert_eq!(initial.config.network.interfaces.len(), 2);
    let physical = initial
        .config
        .network
        .interfaces
        .iter()
        .find(|interface| {
            matches!(
                interface.function_id,
                model::instance::config::network::InterfaceFunctionId::Physical { .. }
            )
        })
        .unwrap();
    assert!(physical.ip_addrs.is_empty());
    assert_eq!(physical.interface_prefixes.len(), 1);
    let retained_segment = physical.network_segment_id.unwrap();
    let retained_prefixes = physical.interface_prefixes.clone();
    let removed_segment = initial
        .config
        .network
        .interfaces
        .iter()
        .find(|interface| interface.network_segment_id != Some(retained_segment))
        .unwrap()
        .network_segment_id
        .unwrap();

    // Both interfaces were admitted as Tenant. Retype the stored physical
    // binding to represent history without exercising infrastructure admission.
    sqlx::query("UPDATE network_segments SET network_segment_type = $2 WHERE id = $1")
        .bind(retained_segment)
        .bind(model::network_segment::NetworkSegmentType::Admin)
        .execute(&env.pool)
        .await
        .unwrap();
    let inspected = instance.rpc_instance().await;
    assert_eq!(inspected.config().network().interfaces.len(), 2);
    let status = inspected
        .status()
        .network()
        .interfaces
        .iter()
        .find(|interface| interface.virtual_function_id.is_none())
        .unwrap();
    assert!(status.addresses.is_empty());
    assert_eq!(
        status.prefixes,
        retained_prefixes
            .values()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    );
    let mut requested = inspected.config().inner().clone();
    requested
        .network
        .as_mut()
        .unwrap()
        .interfaces
        .retain(|interface| interface.network_segment_id == Some(retained_segment));
    env.api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance.id),
            if_version_match: None,
            config: Some(requested),
            metadata: Some(inspected.metadata().clone()),
        }))
        .await
        .expect("removing a sibling must preserve the stored SLAAC binding");
    let staged = instance.db_instance(&env.pool).await;
    let pending = staged.update_network_config_request.as_ref().unwrap();
    let [staged_interface] = pending.new_config.interfaces.as_slice() else {
        panic!("only the retained SLAAC binding must be staged");
    };
    assert_eq!(staged_interface.network_segment_id, Some(retained_segment));
    assert_eq!(staged_interface.interface_prefixes, retained_prefixes);
    assert!(staged_interface.ip_addrs.is_empty());

    env.run_machine_state_controller_iteration_network_config_return_to_ready(&host, false)
        .await;
    let completed = instance.db_instance(&env.pool).await;
    assert!(completed.update_network_config_request.is_none());
    let [retained_interface] = completed.config.network.interfaces.as_slice() else {
        panic!("cleanup must retain exactly the original SLAAC binding");
    };
    assert_eq!(
        retained_interface.network_segment_id,
        Some(retained_segment)
    );
    assert_eq!(retained_interface.interface_prefixes, retained_prefixes);
    assert!(retained_interface.ip_addrs.is_empty());
    assert!(
        db::instance_address::segment_has_allocations(&env.pool, &retained_segment)
            .await
            .unwrap()
    );
    assert!(
        !db::instance_address::segment_has_allocations(&env.pool, &removed_segment)
            .await
            .unwrap()
    );
}

/// Verifies release finishes an already staged host edit before termination,
/// because rejecting a deleted instance during promotion would strand its resources.
#[crate::sqlx_test]
async fn test_pending_host_network_update_finishes_after_instance_release(pool: sqlx::PgPool) {
    use model::machine::{
        FactoryResetBmcState, HostPlatformConfigurationState, InstanceState, ManagedHostState,
        NetworkConfigUpdateState,
    };

    // A ready instance and two ready segments isolate release during pending promotion.
    let env = create_test_env(pool).await;
    let (old_segment, new_segment) = env.create_vpc_and_dual_tenant_segment().await;
    let managed_host = create_managed_host(&env).await;
    let host_id = managed_host.host().id;
    let instance = managed_host
        .instance_builer(&env)
        .single_interface_network_config(old_segment)
        .build()
        .await;
    let original = instance.rpc_instance().await;
    let original_network_version = original.network_config_version();

    // Stage through the public API without driving the controller before release.
    let mut requested_config = original.config().inner().clone();
    requested_config.network = Some(single_interface_network_config(new_segment));
    let response = env
        .api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(instance.id),
            if_version_match: Some(original.config_version().to_string()),
            config: Some(requested_config),
            metadata: Some(original.metadata().clone()),
        }))
        .await
        .expect("stage host network update")
        .into_inner();
    assert_eq!(
        response.network_config_version,
        original_network_version.to_string(),
    );
    let staged = instance.rpc_instance().await;
    assert_eq!(
        staged.status().network().configs_synced(),
        rpc::SyncState::Pending,
    );

    // Release leaves the pending host work intact, so promotion must accept its deletion mark.
    env.api
        .release_instance(Request::new(rpc::forge::InstanceReleaseRequest {
            id: Some(instance.id),
            issue: None,
            is_repair_tenant: None,
            delete_attribution: None,
        }))
        .await
        .expect("release instance with pending host update");
    let released = instance.rpc_instance().await;
    assert_eq!(released.status().tenant(), rpc::TenantState::Terminating);
    let released = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .expect("read released instance")
        .expect("released instance exists");
    let deletion_requested = released.deleted.expect("release persists deletion mark");
    assert!(released.update_network_config_request.is_some());

    // Persisting the promoted fields proves the controller did not reject the deleted row.
    env.run_machine_state_controller_iteration_until_state_matches(
        &host_id,
        10,
        ManagedHostState::Assigned {
            instance_state: InstanceState::NetworkConfigUpdate {
                network_config_update_state: NetworkConfigUpdateState::WaitingForConfigSynced,
            },
        },
    )
    .await;
    let promoted = instance.rpc_instance().await;
    assert_eq!(
        promoted.config().network().interfaces[0].network_segment_id,
        Some(new_segment),
    );
    let persisted = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .expect("read promoted instance")
        .expect("promoted instance exists");
    assert_eq!(
        persisted.network_config_version.version_nr(),
        original_network_version.version_nr() + 1,
    );
    assert_eq!(persisted.deleted, Some(deletion_requested));

    // Acknowledge the promoted generation so cleanup can retire the old host resources.
    managed_host.network_configured(&env).await;
    env.run_machine_state_controller_iteration_until_state_matches(
        &host_id,
        10,
        ManagedHostState::Assigned {
            instance_state: InstanceState::Ready,
        },
    )
    .await;
    let completed = db::instance::find_by_id(&env.pool, instance.id)
        .await
        .expect("read completed host update")
        .expect("instance remains until termination cleanup");
    assert!(completed.update_network_config_request.is_none());
    assert_eq!(
        completed.network_config_version,
        persisted.network_config_version
    );
    assert_eq!(completed.deleted, Some(deletion_requested));

    // The next Ready pass must enter deletion, rather than restart a pending host update.
    env.run_machine_state_controller_iteration_until_state_matches(
        &host_id,
        10,
        ManagedHostState::Assigned {
            instance_state: InstanceState::HostPlatformConfiguration {
                platform_config_state: HostPlatformConfigurationState::FactoryResetBmc {
                    reset_state: FactoryResetBmcState::CheckPreconditions,
                },
            },
        },
    )
    .await;
}

/// Verifies host promotion preserves newer active and terminating endpoints,
/// because pending host snapshots must neither erase service state nor resurrect
/// obsolete endpoints retained by an older writer. The first scenario captures
/// an iteration before the service mutation to catch promotion using stale endpoints.
///
/// The legacy pending-request fixture creates this situation:
///
/// 1. The live instance has two service endpoints, belonging to active and terminating
///    attachments, and a VPC-local interface record of the active attachment.
/// 2. The pending host edit contains a different endpoint and record whose attachment IDs are
///    absent from the live attachments.
/// 3. The full controller promotes the host edit.
/// 4. The test asserts that the live endpoints and record survive unchanged and the obsolete
///    ones are excluded.
#[crate::sqlx_test]
async fn test_pending_host_network_promotion_preserves_live_service_interfaces(pool: sqlx::PgPool) {
    // Both rows stage a public host edit; each exercises a different stale snapshot boundary.
    // Enable DPF registration for the IPv4 and IPv6 endpoint fixtures.
    let mut config = get_config();
    config.dpf.enabled = true;
    config.dpu_config.service_vpc_slot_count = 2;
    config.dpu_config.max_active_service_vpc_interfaces_per_dpu = 2;
    config
        .dpf
        .deployments
        .bf3
        .service_vpc_enabled_address_families = [
        model::extension_service::ServiceVpcAddressFamily::Ipv4,
        model::extension_service::ServiceVpcAddressFamily::Ipv6,
    ]
    .into_iter()
    .collect();
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    create_fixture_tenant(&env, "best_org")
        .await
        .expect("create service tenant");
    let (old_segment, new_segment) = env.create_vpc_and_dual_tenant_segment().await;
    let controller_io = MachineStateControllerIO {
        host_health: env.config.host_health,
        sla_config: model::machine::slas::MachineSlaConfig::new(
            env.config.machine_state_controller.failure_retry_time,
        ),
    };
    /// Names the stale source so each case selects an explicit promotion flow.
    enum PromotionCase {
        StaleIterationSnapshot,
        LegacyPendingRequest,
    }
    let cases = [
        // New host and iteration snapshots predate attachment creation and have no endpoint authority.
        (
            "request and iteration predate service change",
            PromotionCase::StaleIterationSnapshot,
        ),
        // Older whole-JSON writers can leave endpoints whose attachment IDs are absent
        // from live state.
        (
            "legacy request contains obsolete endpoints",
            PromotionCase::LegacyPendingRequest,
        ),
    ];
    for (scenario, promotion_case) in cases {
        // Capture a caller-owned host replacement while no service endpoint exists.
        let mut host_config = ManagedHostConfig::default();
        host_config.expected_machine_data = Some(model::expected_machine::ExpectedMachineData {
            dpf_enabled: Some(false), // Complete fixture ingestion without external DPF provisioning.
            ..Default::default()
        });
        let managed_host = create_managed_host_with_config(&env, host_config).await;
        let host_id = managed_host.host().id;
        let instance = managed_host
            .instance_builer(&env)
            .single_interface_network_config(old_segment)
            .build()
            .await;
        let original = instance.rpc_instance().await;
        let original_network_version = original.network_config_version();
        let mut requested_config = original.config().inner().clone();
        requested_config.network = Some(single_interface_network_config(new_segment));
        let response = env
            .api
            .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(instance.id),
                if_version_match: Some(original.config_version().to_string()),
                config: Some(requested_config),
                metadata: Some(original.metadata().clone()),
            }))
            .await
            .expect(scenario)
            .into_inner();
        assert_eq!(
            response.network_config_version,
            original_network_version.to_string()
        );

        // Re-read staged work to establish empty endpoint snapshots before the later service mutation.
        let staged = db::instance::find_by_id(&env.pool, instance.id)
            .await
            .expect("read staged instance")
            .expect("staged instance exists");
        let pending = staged
            .update_network_config_request
            .as_ref()
            .expect("pending host request");
        assert!(
            pending.old_config.service_interfaces.is_empty(),
            "{scenario}"
        );
        assert!(
            pending.new_config.service_interfaces.is_empty(),
            "{scenario}"
        );

        // Keep the legacy case on the full controller; capture the other case's promotion snapshot.
        let promotion_snapshot = if matches!(promotion_case, PromotionCase::LegacyPendingRequest) {
            None
        } else {
            env.run_machine_state_controller_iteration_until_state_matches(
                &host_id,
                10,
                ManagedHostState::Assigned {
                    instance_state: InstanceState::NetworkConfigUpdate {
                        network_config_update_state:
                            NetworkConfigUpdateState::WaitingForNetworkSegmentToBeReady,
                    },
                },
            )
            .await;
            let snapshot = controller_io
                .load_object_state(&mut env.db_reader(), &host_id)
                .await
                .expect("load promotion snapshot")
                .expect("managed host exists");
            let captured_instance = snapshot.instance.as_ref().expect("assigned instance");
            assert_eq!(captured_instance.id, instance.id);
            assert!(
                captured_instance
                    .config
                    .network
                    .service_interfaces
                    .is_empty()
            );
            assert_eq!(
                captured_instance.network_config_version,
                staged.network_config_version,
            );
            Some(snapshot)
        };

        // Register DPF Helm services before persisting endpoints so reconciliation can resolve each
        // service and its placement policy without changing the deliberately captured host request.
        let mut services = InstanceExtensionServicesConfig::default();
        for (role, family, removed) in [
            // Active endpoints must survive even though the host request predates their creation.
            ("active", rpc::forge::ServiceVpcAddressFamily::Ipv4, None),
            // Termination retains its endpoints until service cleanup has observed removal.
            (
                "terminating",
                rpc::forge::ServiceVpcAddressFamily::Ipv6,
                Some(chrono::Utc::now()),
            ),
        ] {
            let service = super::instance::create_networked_dpf_service_with_target_and_family(
                &env,
                &format!("host-promotion-{}-{role}", instance.id),
                rpc::forge::DpuExtensionServiceDpuTarget::All,
                family,
            )
            .await
            .expect("register service for promotion fixture");
            // Record Ready directly to isolate promotion from DPUService reconciliation.
            super::instance::mark_networked_dpf_service_ready(
                &env,
                service.service_id.parse().expect("registered service ID"),
            )
            .await
            .expect("record Ready registration before seeding endpoints");
            services
                .service_configs
                .push(InstanceExtensionServiceConfig {
                    id: Some(uuid::Uuid::new_v4()),
                    dpu_target: Some(model::extension_service::DpuTarget::All),
                    service_id: service.service_id.parse().expect("registered service ID"),
                    version: service
                        .latest_version_info
                        .expect("registered service has a version")
                        .version
                        .parse()
                        .expect("registered service version"),
                    removed, // Preserve the distinct active and terminating attachment roles.
                });
        }
        // Endpoint identities and both link families must survive verbatim; other fields
        // provide well-formed allocation records without exercising service allocation.
        let live_interfaces = services
            .service_configs
            .iter()
            .zip(["192.0.2.0/31", "2001:db8::/127"])
            .enumerate()
            .map(
                |(slot, (attachment, prefix))| InstanceServiceInterfaceConfig {
                    attachment_id: attachment.id.expect("identified attachment"),
                    interface_ordinal: 0,
                    dpu_id: managed_host.dpu_ids[0],
                    slot_index: slot as u32,
                    vpc_id: VpcId::new(),
                    vpc_prefix_id: VpcPrefixId::new(),
                    network_segment_id: NetworkSegmentId::new(),
                    network_prefix_id: NetworkPrefixId::new(),
                    link_prefix: prefix.parse().expect("canonical service prefix"),
                    mac_address: MacAddress::new([0x02, 0, 0, 0, 0, slot as u8 + 1]),
                    internal_uuid: uuid::Uuid::new_v4(),
                },
            )
            .collect::<Vec<_>>();
        let mut live_network = staged.config.network.clone();
        live_network.service_interfaces = live_interfaces.clone();
        // The active attachment's VPC-local record is server-owned state of the same kind.
        let live_vpc_local_interfaces = vec![InstanceVpcLocalInterfaceConfig {
            attachment_id: live_interfaces[0].attachment_id,
            interface_ordinal: 0,
            dpu_id: managed_host.dpu_ids[0],
            slot_index: 0,
            vpc_id: VpcId::new(),
            mac_address: MacAddress::new([0x02, 0, 0, 0, 0, 3]),
            internal_uuid: uuid::Uuid::new_v4(),
        }];
        live_network.vpc_local_interfaces = live_vpc_local_interfaces.clone();
        // Seed both lifecycles atomically to isolate host ownership. Record DPF ingestion after
        // capturing the host request and any earlier controller snapshot to match the registered service type.
        let mut txn = env.db_txn().await;
        db::machine::mark_machine_ingestion_done_with_dpf(txn.as_mut(), &managed_host.id)
            .await
            .expect("record DPF ingestion for typed service attachments");
        assert_eq!(
            db::instance::update_extension_services_config(
                txn.as_mut(),
                instance.id,
                staged.extension_services_config_version,
                &staged.config.extension_services,
                &services,
                true,
            )
            .await
            .expect("persist later attachments"),
            db::ConditionalWrite::Applied(()),
        );
        db::instance::update_network_config(
            txn.as_mut(),
            instance.id,
            staged.network_config_version,
            &live_network,
            true,
        )
        .await
        .expect("persist later service endpoints");

        // A legacy pending replacement can still reference an attachment absent from live state.
        if matches!(promotion_case, PromotionCase::LegacyPendingRequest) {
            let mut obsolete = live_interfaces[0].clone();
            obsolete.attachment_id = uuid::Uuid::new_v4();
            obsolete.internal_uuid = uuid::Uuid::new_v4();
            obsolete.vpc_id = VpcId::new();
            let mut pending = pending.clone();
            pending.new_config.service_interfaces = vec![obsolete];
            let mut obsolete_vpc_local = live_vpc_local_interfaces[0].clone();
            obsolete_vpc_local.attachment_id = uuid::Uuid::new_v4();
            obsolete_vpc_local.internal_uuid = uuid::Uuid::new_v4();
            pending.new_config.vpc_local_interfaces = vec![obsolete_vpc_local];
            sqlx::query("UPDATE instances SET update_network_config_request = $1 WHERE id = $2")
                .bind(sqlx::types::Json(pending))
                .bind(instance.id)
                .execute(txn.as_mut())
                .await
                .expect("persist legacy pending snapshot");
        }
        txn.commit().await.expect("commit later service state");

        // Stop after promotion so synchronization and cleanup cannot hide endpoint loss.
        let promoted_state = ManagedHostState::Assigned {
            instance_state: InstanceState::NetworkConfigUpdate {
                network_config_update_state: NetworkConfigUpdateState::WaitingForConfigSynced,
            },
        };
        if let Some(mut snapshot) = promotion_snapshot {
            // Find the committed service state before resuming the deliberately stale snapshot.
            let live = db::instance::find_by_id(&env.pool, instance.id)
                .await
                .expect("read service mutation")
                .expect("instance exists after service mutation");
            assert_eq!(live.config.network.service_interfaces, live_interfaces);
            assert_eq!(
                live.network_config_version.version_nr(),
                staged.network_config_version.version_nr() + 1,
            );

            // Resume the production handler so promotion must reread the instance under lock.
            let controller_state = snapshot.host_snapshot.state.clone();
            let mut handler_services = env.machine_state_handler_services();
            let mut metrics = MachineMetrics::default();
            let mut pending_db_writes = DbWriteBatch::new();
            let mut ctx = StateHandlerContext {
                deadline: tokio::time::Instant::now()
                    + handler_services
                        .site_config
                        .machine_state_controller
                        .controller
                        .max_object_handling_time,
                services: &mut handler_services,
                metrics: &mut metrics,
                pending_db_writes: &mut pending_db_writes,
            };
            let mut outcome = env
                .machine_state_handler
                .handle_object_state(&host_id, &mut snapshot, &controller_state.value, &mut ctx)
                .await
                .expect("promote captured controller snapshot");
            assert!(
                matches!(&outcome, StateHandlerOutcome::Transition { next_state, .. }
                    if next_state == &promoted_state),
                "{scenario}: promotion must return the synchronization transition",
            );

            // Commit the handler's writes and returned transition together, as the processor does.
            let mut txn = outcome.take_transaction().expect("promotion transaction");
            pending_db_writes
                .apply_all(&mut txn)
                .await
                .expect("apply promotion writes");
            assert_eq!(
                controller_io
                    .persist_controller_state(
                        &mut txn,
                        &host_id,
                        controller_state.version,
                        controller_state.version.increment(),
                        &promoted_state,
                    )
                    .await
                    .expect("persist promotion transition"),
                db::ConditionalWrite::Applied(()),
            );
            txn.commit().await.expect("commit resumed promotion");

            // Reload the machine to prove the transition persisted with its network write.
            let host = managed_host.host().db_machine(&env.pool).await;
            assert_eq!(host.current_state(), &promoted_state);
        } else {
            // The legacy request still exercises the full controller's promotion wiring.
            env.run_machine_state_controller_iteration_until_state_matches(
                &host_id,
                10,
                promoted_state,
            )
            .await;
        }

        // A find call and persisted fields prove promotion used live endpoints and generations.
        let promoted = instance.rpc_instance().await;
        assert_eq!(
            promoted.config().network().interfaces[0].network_segment_id,
            Some(new_segment),
            "{scenario}",
        );
        let persisted = db::instance::find_by_id(&env.pool, instance.id)
            .await
            .expect("read promoted instance")
            .expect("promoted instance exists");
        assert_eq!(
            persisted.config.network.service_interfaces, live_interfaces,
            "{scenario}"
        );
        assert_eq!(
            persisted.config.network.vpc_local_interfaces, live_vpc_local_interfaces,
            "{scenario}"
        );
        assert_eq!(
            persisted.network_config_version.version_nr(),
            original_network_version.version_nr() + 2,
            "{scenario}",
        );
        assert_eq!(
            persisted.extension_services_config_version.version_nr(),
            staged.extension_services_config_version.version_nr() + 1,
            "{scenario}",
        );
        assert_eq!(
            persisted.config.extension_services.service_configs, services.service_configs,
            "{scenario}"
        );
        assert!(
            persisted.update_network_config_request.is_some(),
            "{scenario}"
        );
    }
}

#[crate::sqlx_test]
async fn test_update_instance_config_restores_deprecated_auto_config(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_test_support::Outcome::FailsWith;
    use carbide_test_support::{Case, check_cases_async};

    let env = create_test_env_with_host_inband(pool).await;
    let (flat_vpc_id, _) =
        common::api_fixtures::vpc::create_flat_vpc(&env, "legacy-auto-update".to_string(), None)
            .await;
    let (different_flat_vpc_id, _) =
        common::api_fixtures::vpc::create_flat_vpc(&env, "different-auto-update".to_string(), None)
            .await;

    env.run_network_segment_controller_iteration().await;
    env.run_network_segment_controller_iteration().await;

    let managed_host = create_managed_host_with_config(&env, ManagedHostConfig::zero_dpu()).await;
    let host_inband_segment = db::network_segment::find_by_name(&env.pool, "HOST_INBAND").await?;
    assert!(
        host_inband_segment.config.vpc_id.is_none(),
        "the compatibility path must not depend on a segment VPC binding"
    );

    let initial_metadata = rpc::Metadata {
        name: "legacy-auto-update".to_string(),
        description: "initial metadata".to_string(),
        labels: vec![],
    };
    let instance = env
        .api
        .allocate_instance(
            InstanceAllocationRequest::builder(false)
                .machine_id(managed_host.id)
                .config(rpc::InstanceConfig::default_tenant_and_os().network(
                    rpc::InstanceNetworkConfig {
                        interfaces: vec![],
                        #[allow(deprecated)]
                        auto: true,
                        auto_config: Some(rpc::forge::InstanceNetworkAutoConfig {
                            vpc_id: Some(flat_vpc_id),
                        }),
                    },
                ))
                .metadata(initial_metadata)
                .tonic_request(),
        )
        .await?
        .into_inner();

    let mut legacy_config = instance
        .config
        .clone()
        .expect("instance config must be set");
    let legacy_network = legacy_config
        .network
        .as_mut()
        .expect("instance network config must be set");
    #[allow(deprecated)]
    {
        legacy_network.auto = true;
    }
    legacy_network.auto_config = None;

    let mut updated_metadata = instance
        .metadata
        .clone()
        .expect("instance metadata must be set");
    updated_metadata.description = "updated through the legacy wire format".to_string();
    let updated = env
        .api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: instance.id,
            if_version_match: None,
            config: Some(legacy_config),
            metadata: Some(updated_metadata.clone()),
        }))
        .await?
        .into_inner();

    assert_eq!(updated.metadata.as_ref(), Some(&updated_metadata));
    let updated_network = updated
        .config
        .as_ref()
        .and_then(|config| config.network.as_ref())
        .expect("updated instance network config must be set");
    #[allow(deprecated)]
    let updated_auto = updated_network.auto;
    assert!(updated_auto, "automatic networking must remain enabled");
    assert_eq!(
        updated_network
            .auto_config
            .as_ref()
            .and_then(|config| config.vpc_id),
        Some(flat_vpc_id),
        "the stored VPC must survive a legacy update"
    );
    assert!(
        updated_network.interfaces.is_empty(),
        "resolved HostInband interfaces must remain internal"
    );

    let mut disable_auto = updated_network.clone();
    #[allow(deprecated)]
    {
        disable_auto.auto = false;
    }
    disable_auto.auto_config = None;

    let mut explicit_interface = updated_network.clone();
    explicit_interface.auto_config = None;
    explicit_interface.interfaces = vec![rpc::InstanceInterfaceConfig {
        function_type: rpc::InterfaceFunctionType::Physical as i32,
        network_segment_id: Some(host_inband_segment.id),
        network_details: None,
        device: None,
        device_instance: 0,
        virtual_function_id: None,
        ip_address: None,
        ipv6_interface_config: None,
        routing_profile: None,
    }];

    let mut different_auto_config = updated_network.clone();
    different_auto_config.auto_config = Some(rpc::forge::InstanceNetworkAutoConfig {
        vpc_id: Some(different_flat_vpc_id),
    });

    let mut incomplete_auto_config = updated_network.clone();
    incomplete_auto_config.auto_config =
        Some(rpc::forge::InstanceNetworkAutoConfig { vpc_id: None });

    struct RejectInput {
        network: rpc::InstanceNetworkConfig,
        expected_message: &'static str,
    }

    check_cases_async(
        [
            Case {
                scenario: "deprecated auto=false cannot disable automatic networking",
                input: RejectInput {
                    network: disable_auto,
                    expected_message: "cannot change `InstanceNetworkConfig.auto_config`",
                },
                expect: FailsWith((tonic::Code::InvalidArgument, true)),
            },
            Case {
                scenario: "deprecated auto with explicit interfaces remains invalid",
                input: RejectInput {
                    network: explicit_interface,
                    expected_message: "cannot change `InstanceNetworkConfig.auto_config`",
                },
                expect: FailsWith((tonic::Code::InvalidArgument, true)),
            },
            Case {
                scenario: "an explicit different auto_config remains authoritative",
                input: RejectInput {
                    network: different_auto_config,
                    expected_message: "cannot change `InstanceNetworkConfig.auto_config`",
                },
                expect: FailsWith((tonic::Code::InvalidArgument, true)),
            },
            Case {
                scenario: "a present but incomplete auto_config remains a conversion error",
                input: RejectInput {
                    network: incomplete_auto_config,
                    expected_message: "vpc_id",
                },
                expect: FailsWith((tonic::Code::InvalidArgument, true)),
            },
        ],
        |RejectInput {
             network,
             expected_message,
         }| {
            let env = &env;
            let updated = &updated;
            async move {
                let mut rejected_config =
                    updated.config.clone().expect("instance config must be set");
                rejected_config.network = Some(network);
                env.api
                    .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
                        instance_id: updated.id,
                        if_version_match: None,
                        config: Some(rejected_config),
                        metadata: updated.metadata.clone(),
                    }))
                    .await
                    .map(|_| ())
                    .map_err(|err| (err.code(), err.message().contains(expected_message)))
            }
        },
    )
    .await;

    Ok(())
}

#[crate::sqlx_test]
async fn test_reject_invalid_instance_config_updates(_: PgPoolOptions, options: PgConnectOptions) {
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host(&env).await;

    let initial_os = rpc::forge::InstanceOperatingSystemConfig {
        phone_home_enabled: false,
        run_provisioning_instructions_on_every_boot: false,
        user_data: Some("SomeRandomData1".to_string()),
        variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(
            rpc::forge::InlineIpxe {
                ipxe_script: "SomeRandomiPxe1".to_string(),
            },
        )),
    };

    let valid_config = rpc::InstanceConfig {
        tenant: Some(default_tenant_config()),
        os: Some(initial_os.clone()),
        network: Some(single_interface_network_config(segment_id)),
        infiniband: None,
        network_security_group_id: None,
        dpu_extension_services: None,
        nvlink: None,
        spxconfig: None,
        power_profile: None,
    };

    let initial_metadata = rpc::Metadata {
        name: "Name1".to_string(),
        description: "Desc1".to_string(),
        labels: vec![],
    };

    let tinstance = mh
        .instance_builer(&env)
        .config(valid_config.clone())
        .metadata(initial_metadata.clone())
        .build()
        .await;

    // Try to update to an invalid OS
    let invalid_os = rpc::forge::InstanceOperatingSystemConfig {
        phone_home_enabled: true,
        run_provisioning_instructions_on_every_boot: false,
        user_data: Some("SomeRandomData2".to_string()),
        variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(
            rpc::forge::InlineIpxe {
                ipxe_script: "".to_string(),
            },
        )),
    };
    let mut invalid_os_config = valid_config.clone();
    invalid_os_config.os = Some(invalid_os);
    let err = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(invalid_os_config),
                metadata: Some(initial_metadata.clone()),
            },
        ))
        .await
        .expect_err("Invalid OS should not be accepted");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        err.message(),
        "invalid value: InlineIpxe::ipxe_script is empty"
    );

    // The tenant of an instance can not be updated
    let mut config_with_updated_tenant = valid_config.clone();
    config_with_updated_tenant
        .tenant
        .as_mut()
        .unwrap()
        .tenant_organization_id = "new_tenant".to_string();
    let err = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(config_with_updated_tenant),
                metadata: Some(initial_metadata.clone()),
            },
        ))
        .await
        .expect_err("New tenant should not be accepted");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        err.message(),
        "configuration value cannot be modified: TenantConfig::tenant_organization_id"
    );

    // A deprecated auto request cannot turn an explicitly networked instance into an auto one.
    let mut deprecated_auto_config = valid_config.clone();
    let deprecated_auto_network = deprecated_auto_config
        .network
        .as_mut()
        .expect("network config must be set");
    deprecated_auto_network.interfaces.clear();
    #[allow(deprecated)]
    {
        deprecated_auto_network.auto = true;
    }
    deprecated_auto_network.auto_config = None;
    let err = env
        .api
        .update_instance_config(Request::new(rpc::forge::InstanceConfigUpdateRequest {
            instance_id: Some(tinstance.id),
            if_version_match: None,
            config: Some(deprecated_auto_config),
            metadata: Some(initial_metadata.clone()),
        }))
        .await
        .expect_err("deprecated auto must not enable automatic networking");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message()
            .contains("deprecated `InstanceNetworkConfig.auto`"),
        "unexpected error: {err}"
    );

    // Requesting IPs is not allowed with network segments.
    let mut config_with_bad_updated_interfaces = valid_config.clone();
    config_with_bad_updated_interfaces
        .network
        .as_mut()
        .unwrap()
        .interfaces = vec![rpc::forge::InstanceInterfaceConfig {
        function_type: rpc::forge::InterfaceFunctionType::Physical as _,
        network_segment_id: Some(NetworkSegmentId::new()),
        network_details: None,
        device: None,
        device_instance: 0u32,
        virtual_function_id: None,
        ip_address: Some("192.168.0.1".to_string()),
        ipv6_interface_config: None,
        routing_profile: None,
    }];

    let err = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(config_with_bad_updated_interfaces),
                metadata: Some(initial_metadata.clone()),
            },
        ))
        .await
        .expect_err("IP request with network segment should not be allowed");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message()
            .contains("explicit IP requests are only supported for VPC prefixes")
    );

    // The network configuration of an instance can not be updated
    let mut config_with_updated_network = valid_config.clone();
    config_with_updated_network
        .network
        .as_mut()
        .unwrap()
        .interfaces
        .clear();

    // instance network config update is allowed now.
    config_with_updated_network
        .network
        .as_mut()
        .unwrap()
        .interfaces
        .push(rpc::forge::InstanceInterfaceConfig {
            function_type: rpc::forge::InterfaceFunctionType::Virtual as _,
            network_segment_id: Some(NetworkSegmentId::new()),
            network_details: None,
            device: None,
            device_instance: 0u32,
            virtual_function_id: None,
            ip_address: None,
            ipv6_interface_config: None,
            routing_profile: None,
        });
    let err = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(config_with_updated_network),
                metadata: Some(initial_metadata.clone()),
            },
        ))
        .await
        .expect_err("New network configuration should not be accepted");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message()
            .starts_with("invalid value: Missing Physical Function")
    );

    // Try to update to duplicated tenant keyset IDs
    let mut duplicated_keysets_config = valid_config.clone();
    duplicated_keysets_config
        .tenant
        .as_mut()
        .unwrap()
        .tenant_keyset_ids = vec!["a".to_string(), "b".to_string(), "a".to_string()];
    let err = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(duplicated_keysets_config),
                metadata: Some(initial_metadata.clone()),
            },
        ))
        .await
        .expect_err("Duplicate keyset IDs should not be accepted");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert_eq!(err.message(), "duplicate tenant KeySet ID found: a");

    // Try to update to over max tenant keyset IDs
    let mut maxed_keysets_config = valid_config.clone();
    maxed_keysets_config
        .tenant
        .as_mut()
        .unwrap()
        .tenant_keyset_ids = vec![
        "a".to_string(),
        "b".to_string(),
        "c".to_string(),
        "d".to_string(),
        "e".to_string(),
        "f".to_string(),
        "g".to_string(),
        "h".to_string(),
        "i".to_string(),
        "j".to_string(),
        "k".to_string(),
    ];
    let err = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(maxed_keysets_config),
                metadata: Some(initial_metadata.clone()),
            },
        ))
        .await
        .expect_err("Over max keyset config should not be accepted");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        err.message(),
        "more than 10 tenant KeySet IDs are not allowed"
    );

    // Try to update to invalid metadata
    for (invalid_metadata, expected_err) in metadata::invalid_metadata_testcases(true) {
        let err = env
            .api
            .update_instance_config(tonic::Request::new(
                rpc::forge::InstanceConfigUpdateRequest {
                    instance_id: Some(tinstance.id),
                    if_version_match: None,
                    config: Some(valid_config.clone()),
                    metadata: Some(invalid_metadata.clone()),
                },
            ))
            .await
            .expect_err(&format!(
                "Invalid metadata of type should not be accepted: {invalid_metadata:?}"
            ));
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(
            err.message().contains(&expected_err),
            "Testcase: {:?}\nMessage is \"{}\".\nMessage should contain: \"{}\"",
            invalid_metadata,
            err.message(),
            expected_err
        );
    }
}

#[crate::sqlx_test]
async fn test_update_instance_config_rejects_interface_anycast_prefix_outside_vpc_profile(
    _: PgPoolOptions,
    options: PgConnectOptions,
) {
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let profile_type = "ANYCAST_UPDATE_TEST";
    let tenant_org = "anycast-update-test";

    // Configure the operator-owned VPC profile with one allowed anycast prefix.
    let env = create_test_env_with_overrides(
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
        .create_tenant(tonic::Request::new(rpc::forge::CreateTenantRequest {
            organization_id: tenant_org.to_string(),
            routing_profile_type: Some(profile_type.to_string()),
            metadata: Some(rpc::forge::Metadata {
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
                .metadata(rpc::forge::Metadata {
                    name: "anycast update vpc".to_string(),
                    ..Default::default()
                })
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn as i32)
                .routing_profile_type(profile_type.to_string())
                .rpc(),
        )
        .await;

    // Allocate a ready instance before requesting the invalid routing-profile update.
    let mh = create_managed_host(&env).await;
    let tinstance = mh
        .instance_builer(&env)
        .tenant_org(tenant_org)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    let instance = tinstance.rpc_instance().await;

    // Request an interface anycast prefix outside the owning VPC profile.
    let mut network_config = single_interface_network_config(segment_id);
    network_config.interfaces[0].routing_profile =
        Some(rpc::forge::InstanceInterfaceRoutingProfile {
            allowed_anycast_prefixes: vec![rpc::forge::PrefixFilterPolicyEntry {
                prefix: "198.51.100.0/24".to_string(),
            }],
        });

    // Update the instance and verify invalid tenant input is rejected before queuing work.
    let err = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                if_version_match: None,
                config: Some(rpc::InstanceConfig {
                    tenant: Some(rpc::TenantConfig {
                        tenant_organization_id: tenant_org.to_string(),
                        tenant_keyset_ids: vec![],
                        hostname: None,
                    }),
                    os: Some(common::api_fixtures::instance::default_os_config()),
                    network: Some(network_config),
                    infiniband: None,
                    nvlink: None,
                    spxconfig: None,
                    network_security_group_id: None,
                    dpu_extension_services: None,
                    power_profile: None,
                }),
                instance_id: instance.rpc_id(),
                metadata: Some(rpc::forge::Metadata {
                    name: "newinstance".to_string(),
                    description: "desc".to_string(),
                    labels: vec![],
                }),
            },
        ))
        .await
        .expect_err("interface anycast prefix outside VPC profile should be rejected");

    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(
        err.message()
            .contains("routing_profile.allowed_anycast_prefixes")
    );
}

#[crate::sqlx_test]
async fn test_update_instance_config_vpc_prefix_no_network_update(
    _: PgPoolOptions,
    options: PgConnectOptions,
) {
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let env = create_test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host(&env).await;

    let initial_os = rpc::forge::InstanceOperatingSystemConfig {
        phone_home_enabled: false,
        run_provisioning_instructions_on_every_boot: false,
        user_data: Some("SomeRandomData1".to_string()),
        variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(
            rpc::forge::InlineIpxe {
                ipxe_script: "SomeRandomiPxe1".to_string(),
            },
        )),
    };
    let ip_prefix = "192.1.4.0/25";
    let vpc_id = get_vpc_fixture_id(&env).await;
    let new_vpc_prefix = rpc::forge::VpcPrefixCreationRequest {
        id: None,
        prefix: String::new(),
        vpc_id: Some(vpc_id),
        site_prefix_id: None,
        config: Some(rpc::forge::VpcPrefixConfig {
            prefix: ip_prefix.into(),
        }),
        metadata: Some(rpc::forge::Metadata {
            name: "Test VPC prefix".into(),
            description: String::from("some description"),
            labels: vec![rpc::forge::Label {
                key: "example_key".into(),
                value: Some("example_value".into()),
            }],
        }),
    };
    let request = Request::new(new_vpc_prefix);
    let response = env
        .api
        .create_vpc_prefix(request)
        .await
        .unwrap()
        .into_inner();

    let mut network = single_interface_network_config(segment_id);
    network.interfaces.iter_mut().for_each(|x| {
        x.network_segment_id = None;
        x.network_details = response.id.map(NetworkDetails::VpcPrefixId);
    });
    let initial_config = rpc::InstanceConfig {
        tenant: Some(fixture_tenant_config()),
        os: Some(initial_os.clone()),
        network: Some(network.clone()),
        infiniband: None,
        network_security_group_id: None,
        dpu_extension_services: None,
        nvlink: None,
        spxconfig: None,
        power_profile: None,
    };

    let initial_metadata = rpc::Metadata {
        name: "Name1".to_string(),
        description: "Desc1".to_string(),
        labels: vec![],
    };

    let tinstance = mh
        .instance_builer(&env)
        .config(initial_config.clone())
        .metadata(initial_metadata.clone())
        .build()
        .await;

    let instance = tinstance.rpc_instance().await;

    assert_eq!(
        instance.status().configs_synced(),
        rpc::forge::SyncState::Synced
    );

    assert_eq!(instance.status().tenant(), rpc::forge::TenantState::Ready);

    assert_config_equals(instance.config().inner(), &initial_config);
    assert_metadata_equals(instance.metadata(), &initial_metadata);
    let initial_config_version = instance.config_version();
    assert_eq!(initial_config_version.version_nr(), 1);

    let mut updated_config_1 = initial_config.clone();
    updated_config_1.network = Some(network);
    let updated_metadata_1 = rpc::Metadata {
        name: "Name2".to_string(),
        description: "Desc2".to_string(),
        labels: vec![rpc::forge::Label {
            key: "Key1".to_string(),
            value: None,
        }],
    };

    let instance = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(updated_config_1.clone()),
                metadata: Some(updated_metadata_1.clone()),
            },
        ))
        .await
        .unwrap()
        .into_inner();

    assert_config_equals(instance.config.as_ref().unwrap(), &updated_config_1);
    assert_metadata_equals(instance.metadata.as_ref().unwrap(), &updated_metadata_1);
    let updated_config_version = instance.config_version.parse::<ConfigVersion>().unwrap();
    assert_eq!(updated_config_version.version_nr(), 2);

    assert_eq!(
        instance.status.as_ref().unwrap().configs_synced(),
        rpc::forge::SyncState::Pending
    );

    // SyncState::Synced means network config update is not applicable.
    let instance = tinstance.rpc_instance().await;

    assert_eq!(
        instance.status().network().configs_synced(),
        rpc::forge::SyncState::Synced
    );
}

/// Pairs an eligible FNN VPC with its prefix so selector intent can be compared
/// with the expected resolved allocation.
#[derive(Clone, Copy)]
struct VpcPrefixFixture {
    vpc_id: VpcId,
    vpc_prefix_id: VpcPrefixId,
}

/// Active resources expected to survive replacing an explicitly selected
/// prefix with equivalent automatic VPC intent.
struct ActiveVpcResources {
    network_segment_id: NetworkSegmentId,
    addresses: Vec<String>,
    internal_interface: model::instance::config::network::InstanceInterfaceConfig,
}

/// Creates an FNN VPC with the requested prefix capacity so update scenarios
/// reach selector behavior rather than fail its eligibility check.
async fn create_fnn_vpc_prefix_fixture(
    env: &TestEnv,
    tenant_organization_id: &str,
    vpc_name: &str,
    vpc_prefix_name: &str,
    prefix: &str,
    slaac_enabled: bool,
) -> VpcPrefixFixture {
    // Automatic selection accepts only FNN VPCs.
    let vpc_id = env
        .api
        .create_vpc(
            VpcCreationRequest::builder(tenant_organization_id)
                .metadata(rpc::Metadata {
                    name: vpc_name.to_string(),
                    ..Default::default()
                })
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn as i32)
                .slaac_enabled(slaac_enabled)
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();

    let prefix = prefix.parse::<ipnetwork::IpNetwork>().unwrap();
    let vpc_prefix_id = if prefix.is_ipv6() {
        // Persist IPv6 prefixes directly so tests of the update policy are
        // independent of the fixture for Site fabric prefixes and its IPv4-only
        // containment policy.
        let mut txn = env.db_txn().await;
        let vpc = db::vpc::find_by(
            txn.as_mut(),
            db::ObjectColumnFilter::One(db::vpc::IdColumn, &vpc_id),
        )
        .await
        .unwrap()
        .pop()
        .unwrap();
        let vpc_prefix_id = db::vpc_prefix::persist(
            model::vpc_prefix::NewVpcPrefix {
                id: uuid::Uuid::new_v4().into(),
                site_prefix_id: None,
                vpc_id,
                overlap_vpc_id: None,
                config: model::vpc_prefix::VpcPrefixConfig { prefix },
                metadata: model::metadata::Metadata {
                    name: vpc_prefix_name.to_string(),
                    ..Default::default()
                },
            },
            vpc.version,
            &mut txn,
        )
        .await
        .unwrap()
        .id;
        txn.commit().await.unwrap();
        vpc_prefix_id
    } else {
        env.api
            .create_vpc_prefix(Request::new(rpc::forge::VpcPrefixCreationRequest {
                id: None,
                prefix: String::new(),
                vpc_id: Some(vpc_id),
                site_prefix_id: None,
                config: Some(rpc::forge::VpcPrefixConfig {
                    prefix: prefix.to_string(),
                }),
                metadata: Some(rpc::Metadata {
                    name: vpc_prefix_name.to_string(),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner()
            .id
            .unwrap()
    };

    VpcPrefixFixture {
        vpc_id,
        vpc_prefix_id,
    }
}

/// Builds one physical interface so update scenarios can vary only the caller's
/// VPC or prefix intent.
fn single_vpc_interface_network(network_details: NetworkDetails) -> rpc::InstanceNetworkConfig {
    rpc::InstanceNetworkConfig {
        interfaces: vec![rpc::InstanceInterfaceConfig {
            function_type: rpc::InterfaceFunctionType::Physical as i32,
            network_segment_id: None,
            network_details: Some(network_details),
            device: None,
            device_instance: 0,
            virtual_function_id: None,
            ip_address: None,
            ipv6_interface_config: None,
            routing_profile: None,
        }],
        #[allow(deprecated)]
        auto: false,
        auto_config: None,
    }
}

/// Captures the explicit allocation baseline so later stages can prove an
/// intent-only update does not churn its segment or addresses.
async fn observe_active_vpc_resources(
    env: &TestEnv,
    tinstance: &TestInstance<'_, '_>,
    fixture: VpcPrefixFixture,
) -> ActiveVpcResources {
    // Verify the public projection exposes explicit intent and its resolved prefix.
    let initial = tinstance.rpc_instance().await;
    let initial_interface = &initial.config().network().interfaces[0];
    let network_segment_id = initial_interface.network_segment_id.unwrap();
    assert_eq!(
        initial_interface.network_details,
        Some(NetworkDetails::VpcPrefixId(fixture.vpc_prefix_id)),
    );
    let initial_status_interface = &initial.status().network().interfaces[0];
    assert_eq!(
        initial_status_interface
            .resolved_vpc_prefixes
            .as_ref()
            .unwrap()
            .ipv4_vpc_prefix_id,
        Some(fixture.vpc_prefix_id),
    );
    let addresses = initial_status_interface.addresses.clone();
    assert!(!addresses.is_empty());

    // Preserve internal allocation state that is not fully exposed through RPC.
    let initial_snapshot = tinstance.db_instance(&env.pool).await;
    let internal_interface = initial_snapshot.config.network.interfaces[0].clone();

    ActiveVpcResources {
        network_segment_id,
        addresses,
        internal_interface,
    }
}

/// Stages automatic intent while retaining the explicit RPC projection because
/// pending intent must not become publicly active before controller promotion.
async fn stage_automatic_vpc_update(
    env: &TestEnv,
    tinstance: &TestInstance<'_, '_>,
    config: &rpc::InstanceConfig,
    metadata: &rpc::Metadata,
    fixture: VpcPrefixFixture,
    active: &ActiveVpcResources,
) {
    // Submit the complete replacement configuration with automatic intent.
    let response = env
        .api
        .update_instance_config(
            InstanceConfigUpdateRequest::builder()
                .instance_id(tinstance.id)
                .config(config.clone())
                .metadata(metadata.clone())
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();

    // Until controller promotion, the response continues exposing active resources.
    let response_interface = &response
        .config
        .as_ref()
        .unwrap()
        .network
        .as_ref()
        .unwrap()
        .interfaces[0];
    assert_eq!(
        response_interface.network_details,
        Some(NetworkDetails::VpcPrefixId(fixture.vpc_prefix_id)),
    );
    assert_eq!(
        response_interface.network_segment_id,
        Some(active.network_segment_id),
    );
    let response_status_interface = &response
        .status
        .as_ref()
        .unwrap()
        .network
        .as_ref()
        .unwrap()
        .interfaces[0];
    assert_eq!(
        response_status_interface
            .resolved_vpc_prefixes
            .as_ref()
            .unwrap()
            .ipv4_vpc_prefix_id,
        Some(fixture.vpc_prefix_id),
    );
}

/// Verifies a pending re-read retains active allocation identity but withholds
/// addresses because staged networking remains unsynchronized.
async fn assert_pending_inventory_reuses_active_resources(
    tinstance: &TestInstance<'_, '_>,
    fixture: VpcPrefixFixture,
    active: &ActiveVpcResources,
) {
    // Re-read before controller promotion, while automatic intent remains staged.
    let pending = tinstance.rpc_instance().await;
    let pending_interface = &pending.config().network().interfaces[0];
    assert_eq!(
        pending_interface.network_details,
        Some(NetworkDetails::VpcPrefixId(fixture.vpc_prefix_id)),
    );
    assert_eq!(
        pending_interface.network_segment_id,
        Some(active.network_segment_id),
    );
    assert_eq!(
        pending.status().network().interfaces[0]
            .resolved_vpc_prefixes
            .as_ref()
            .unwrap()
            .ipv4_vpc_prefix_id,
        Some(fixture.vpc_prefix_id),
    );

    // Pending status reports unsynchronized networking and withholds addresses.
    let pending_status = pending.status().network();
    assert_eq!(pending_status.configs_synced(), rpc::SyncState::Pending);
    assert!(pending_status.interfaces[0].addresses.is_empty());
}

/// Verifies the staged request carries automatic intent while reusing active
/// allocations because the explicit prefix already satisfies the same VPC selector.
async fn assert_staged_automatic_vpc_request(
    env: &TestEnv,
    tinstance: &TestInstance<'_, '_>,
    fixture: VpcPrefixFixture,
    active: &ActiveVpcResources,
) {
    // Pending automatic intent is hidden from RPC until promotion, so inspect it internally.
    let pending_snapshot = tinstance.db_instance(&env.pool).await;
    let pending_request = pending_snapshot
        .update_network_config_request
        .as_ref()
        .unwrap();

    // The staged selector must retain every active network allocation.
    let staged_interface = &pending_request.new_config.interfaces[0];
    let staged_selection = staged_interface.vpc_selection.as_ref().unwrap();
    assert_eq!(staged_selection.vpc_id, fixture.vpc_id);
    assert_eq!(
        staged_selection.family_mode,
        model::instance::config::network::InstanceInterfaceIpFamilyMode::Ipv4Only,
    );
    assert_eq!(
        staged_interface.generated_network_segment_id(),
        Some(active.network_segment_id),
    );
    assert_eq!(
        staged_interface
            .resolved_vpc_prefixes()
            .unwrap()
            .ipv4_vpc_prefix_id,
        Some(fixture.vpc_prefix_id),
    );
    assert_eq!(
        staged_interface.ip_addrs,
        active.internal_interface.ip_addrs,
    );
}

/// Promotes the selector without allocation churn because the active explicit
/// prefix already satisfies the automatic VPC intent.
async fn promote_automatic_vpc_request(
    env: &TestEnv,
    mh: &TestManagedHost,
    tinstance: &TestInstance<'_, '_>,
    fixture: VpcPrefixFixture,
    active: &ActiveVpcResources,
) -> ConfigVersion {
    // The generated segment is reused, so no network segment controller iteration is required.
    env.run_machine_state_controller_iteration_network_config_return_to_ready(mh, false)
        .await;

    // After DPU synchronization returns the instance to Ready, RPC exposes the selector.
    let promoted = tinstance.rpc_instance().await;
    let promoted_network_version = promoted.network_config_version();
    let promoted_interface = &promoted.config().network().interfaces[0];
    let promoted_selection = match promoted_interface.network_details.as_ref() {
        Some(NetworkDetails::Vpc(selection)) => selection,
        other => panic!("expected automatic VPC intent after promotion, got {other:?}"),
    };
    assert_eq!(promoted_selection.vpc_id, Some(fixture.vpc_id));
    assert_eq!(
        promoted_selection.family_mode,
        rpc::forge::InstanceInterfaceIpFamilyMode::Ipv4Only as i32,
    );
    assert_eq!(
        promoted_interface.network_segment_id,
        Some(active.network_segment_id),
    );
    let promoted_status_interface = &promoted.status().network().interfaces[0];
    assert_eq!(promoted_status_interface.addresses, active.addresses);
    assert_eq!(
        promoted_status_interface
            .resolved_vpc_prefixes
            .as_ref()
            .unwrap()
            .ipv4_vpc_prefix_id,
        Some(fixture.vpc_prefix_id),
    );

    promoted_network_version
}

/// Resubmits the selector without changing version or segment because the
/// complete network configuration is already active.
async fn repeat_automatic_vpc_update(
    env: &TestEnv,
    tinstance: &TestInstance<'_, '_>,
    config: &rpc::InstanceConfig,
    metadata: &rpc::Metadata,
    active: &ActiveVpcResources,
    promoted_network_version: &ConfigVersion,
) {
    // Submit the same complete configuration after promotion.
    let repeated = env
        .api
        .update_instance_config(
            InstanceConfigUpdateRequest::builder()
                .instance_id(tinstance.id)
                .config(config.clone())
                .metadata(metadata.clone())
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();

    // A network no-op preserves the network version and generated segment.
    assert_eq!(
        repeated.network_config_version,
        promoted_network_version.to_string(),
    );
    let repeated_interface = &repeated
        .config
        .as_ref()
        .unwrap()
        .network
        .as_ref()
        .unwrap()
        .interfaces[0];
    assert_eq!(
        repeated_interface.network_segment_id,
        Some(active.network_segment_id),
    );
}

/// Confirms replay creates no staged work or allocation churn because the
/// identical selector and resolved resources are already active.
async fn assert_repeated_update_reuses_active_resources(
    env: &TestEnv,
    tinstance: &TestInstance<'_, '_>,
    fixture: VpcPrefixFixture,
    active: &ActiveVpcResources,
    promoted_network_version: &ConfigVersion,
) {
    // An identical update must leave no controller work or allocation changes.
    let repeated_snapshot = tinstance.db_instance(&env.pool).await;
    assert!(repeated_snapshot.update_network_config_request.is_none());
    assert_eq!(
        &repeated_snapshot.network_config_version,
        promoted_network_version,
    );
    let repeated_interface = &repeated_snapshot.config.network.interfaces[0];
    assert_eq!(
        repeated_interface.generated_network_segment_id(),
        Some(active.network_segment_id),
    );
    assert_eq!(
        repeated_interface
            .resolved_vpc_prefixes()
            .unwrap()
            .ipv4_vpc_prefix_id,
        Some(fixture.vpc_prefix_id),
    );
    assert_eq!(
        repeated_interface.ip_addrs,
        active.internal_interface.ip_addrs,
    );

    // The reused segment must remain active and bound to the original prefix.
    let reused_segments = db::network_segment::find_by(
        &mut env.db_reader(),
        db::ObjectColumnFilter::One(db::network_segment::IdColumn, &active.network_segment_id),
        Default::default(),
    )
    .await
    .unwrap();
    let [reused_segment] = reused_segments.as_slice() else {
        panic!("expected the reused generated network segment to remain present");
    };
    assert!(!reused_segment.is_marked_as_deleted());
    assert_eq!(reused_segment.prefixes.len(), 1);
    assert_eq!(
        reused_segment.prefixes[0].vpc_prefix_id,
        Some(fixture.vpc_prefix_id),
    );
}

/// Verifies equivalent explicit-to-automatic intent promotes without
/// reallocation, then confirms replay remains a network no-op.
#[crate::sqlx_test]
async fn test_update_explicit_vpc_prefix_to_automatic_vpc_reuses_active_resources(
    _: PgPoolOptions,
    options: PgConnectOptions,
) {
    // Create one eligible FNN VPC and allocate a ready instance from its explicit prefix.
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let tenant = default_tenant_config();
    let env =
        create_test_env_with_overrides(pool, TestEnvOverrides::default().with_fnn_config(None))
            .await;
    create_fixture_tenant(&env, tenant.tenant_organization_id.clone())
        .await
        .unwrap();
    let fixture = create_fnn_vpc_prefix_fixture(
        &env,
        tenant.tenant_organization_id.as_str(),
        "explicit-to-automatic-vpc",
        "explicit-to-automatic-prefix",
        "192.1.4.0/25",
        false,
    )
    .await;
    let mh = create_managed_host(&env).await;
    let metadata = rpc::Metadata {
        name: "explicit-to-automatic-instance".to_string(),
        description: "tests/instance_config_update".to_string(),
        labels: Vec::new(),
    };
    let initial_network =
        single_vpc_interface_network(NetworkDetails::VpcPrefixId(fixture.vpc_prefix_id));
    let initial_config = rpc::InstanceConfig {
        tenant: Some(tenant),
        os: Some(default_os_config()),
        network: Some(initial_network),
        infiniband: None,
        network_security_group_id: None,
        dpu_extension_services: None,
        nvlink: None,
        spxconfig: None,
        power_profile: None,
    };
    let tinstance = mh
        .instance_builer(&env)
        .config(initial_config.clone())
        .metadata(metadata.clone())
        .build()
        .await;

    // Capture the active segment and addresses that the selector transition must reuse.
    let active = observe_active_vpc_resources(&env, &tinstance, fixture).await;

    // Change only caller intent to automatic selection of the same VPC.
    let automatic_network = single_vpc_interface_network(NetworkDetails::Vpc(
        rpc::forge::InstanceInterfaceVpcSelection {
            vpc_id: Some(fixture.vpc_id),
            family_mode: rpc::forge::InstanceInterfaceIpFamilyMode::Ipv4Only as i32,
        },
    ));
    let mut automatic_config = initial_config;
    automatic_config.network = Some(automatic_network);

    // Verify the selector is staged while RPC still exposes the active explicit allocation.
    stage_automatic_vpc_update(
        &env,
        &tinstance,
        &automatic_config,
        &metadata,
        fixture,
        &active,
    )
    .await;
    assert_pending_inventory_reuses_active_resources(&tinstance, fixture, &active).await;
    assert_staged_automatic_vpc_request(&env, &tinstance, fixture, &active).await;

    // Promote the selector, then repeat the complete update to verify network no-op reuse.
    let promoted_network_version =
        promote_automatic_vpc_request(&env, &mh, &tinstance, fixture, &active).await;
    repeat_automatic_vpc_update(
        &env,
        &tinstance,
        &automatic_config,
        &metadata,
        &active,
        &promoted_network_version,
    )
    .await;
    assert_repeated_update_reuses_active_resources(
        &env,
        &tinstance,
        fixture,
        &active,
        &promoted_network_version,
    )
    .await;
}

/// Existing resources must not erase a newly requested address before validating the family of an
/// explicitly selected prefix and the SLAAC policy.
#[crate::sqlx_test]
async fn test_update_slaac_vpc_rejects_explicit_ipv6_before_resource_reuse(
    _: PgPoolOptions,
    options: PgConnectOptions,
) {
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let tenant = default_tenant_config();
    let env =
        create_test_env_with_overrides(pool, TestEnvOverrides::default().with_fnn_config(None))
            .await;
    create_fixture_tenant(&env, tenant.tenant_organization_id.clone())
        .await
        .unwrap();
    let ipv6_fixture = create_fnn_vpc_prefix_fixture(
        &env,
        tenant.tenant_organization_id.as_str(),
        "SLAAC update validation VPC",
        "SLAAC update IPv6 prefix",
        // The IPv6 primary and dual-stack instances each need a SLAAC /64.
        "fd42:2403:1::/62",
        true,
    )
    .await;
    let ipv4_prefix_id = env
        .api
        .create_vpc_prefix(Request::new(rpc::forge::VpcPrefixCreationRequest {
            id: None,
            prefix: String::new(),
            vpc_id: Some(ipv6_fixture.vpc_id),
            site_prefix_id: None,
            config: Some(rpc::forge::VpcPrefixConfig {
                // The IPv4 primary and dual-stack instances each need a /31 linknet.
                prefix: "192.1.4.0/28".to_string(),
            }),
            metadata: Some(rpc::Metadata {
                name: "SLAAC update IPv4 prefix".to_string(),
                ..Default::default()
            }),
        }))
        .await
        .unwrap()
        .into_inner()
        .id
        .unwrap();

    // Foreign ownership is allowed, but SLAAC must reject the explicit address
    // before the /126 prefix fails the /64 capacity check.
    let foreign_tenant_organization_id = "slaac-update-foreign-tenant";
    create_fixture_tenant(&env, foreign_tenant_organization_id)
        .await
        .unwrap();
    let foreign_fixture = create_fnn_vpc_prefix_fixture(
        &env,
        foreign_tenant_organization_id,
        "Foreign SLAAC update validation VPC",
        "Foreign SLAAC update IPv6 prefix",
        "fd42:2403:2::/126",
        true,
    )
    .await;

    enum RequestedAddressTarget {
        Primary,
        DualStackSidecar,
        ForeignPrimary,
    }

    struct UpdateCase {
        scenario: &'static str,
        requested_address: &'static str,
        target: RequestedAddressTarget,
        expected_error_fragments: &'static [&'static str],
    }

    struct FixtureCases {
        scenario: &'static str,
        initial_network: rpc::InstanceNetworkConfig,
        cases: Vec<UpdateCase>,
    }

    let ipv6_primary =
        single_vpc_interface_network(NetworkDetails::VpcPrefixId(ipv6_fixture.vpc_prefix_id));
    let ipv4_primary = single_vpc_interface_network(NetworkDetails::VpcPrefixId(ipv4_prefix_id));
    let mut dual_stack = ipv4_primary.clone();
    dual_stack.interfaces[0].ipv6_interface_config =
        Some(rpc::forge::InstanceInterfaceIpv6Config {
            vpc_prefix_id: Some(ipv6_fixture.vpc_prefix_id),
            ip_address: None,
        });

    // Primary requests exercise validation before resource reuse; sidecar requests
    // exercise allocation. Each rejection must leave the committed config unchanged,
    // so requests with the same initial network can reuse one Ready instance.
    for (fixture_index, fixture) in [
        FixtureCases {
            scenario: "IPv6 primary prefix",
            initial_network: ipv6_primary,
            cases: vec![
                UpdateCase {
                    scenario: "IPv6-only primary prefix",
                    requested_address: "fd42:2403:1::1",
                    target: RequestedAddressTarget::Primary,
                    expected_error_fragments: &["requested IPv6 address", "has SLAAC enabled"],
                },
                UpdateCase {
                    scenario: "IPv4 request against an IPv6 primary prefix",
                    requested_address: "192.0.2.1",
                    target: RequestedAddressTarget::Primary,
                    expected_error_fragments: &[
                        "requested IP address",
                        "does not match VPC prefix",
                    ],
                },
            ],
        },
        FixtureCases {
            scenario: "dual-stack IPv6 sidecar",
            initial_network: dual_stack,
            cases: vec![UpdateCase {
                scenario: "dual-stack IPv6 sidecar",
                requested_address: "fd42:2403:1::3",
                target: RequestedAddressTarget::DualStackSidecar,
                expected_error_fragments: &["requested IPv6 address", "has SLAAC enabled"],
            }],
        },
        FixtureCases {
            scenario: "IPv4 primary prefix",
            initial_network: ipv4_primary,
            cases: vec![
                UpdateCase {
                    scenario: "IPv6 request against an IPv4 primary prefix",
                    requested_address: "fd42:2403:1::2",
                    target: RequestedAddressTarget::Primary,
                    expected_error_fragments: &[
                        "requested IP address",
                        "does not match VPC prefix",
                    ],
                },
                UpdateCase {
                    scenario: "foreign SLAAC VPC must reject an explicit IPv6 address",
                    requested_address: "fd42:2403:2::1",
                    target: RequestedAddressTarget::ForeignPrimary,
                    expected_error_fragments: &["has SLAAC enabled"],
                },
            ],
        },
    ]
    .into_iter()
    .enumerate()
    {
        let managed_host = create_managed_host(&env).await;
        let metadata = rpc::Metadata {
            name: format!("SLAAC update validation {fixture_index}"),
            description: fixture.scenario.to_string(),
            labels: Vec::new(),
        };
        let initial_config = rpc::InstanceConfig {
            tenant: Some(tenant.clone()),
            os: Some(default_os_config()),
            network: Some(fixture.initial_network),
            infiniband: None,
            network_security_group_id: None,
            dpu_extension_services: None,
            nvlink: None,
            spxconfig: None,
            power_profile: None,
        };
        let instance = managed_host
            .instance_builer(&env)
            .config(initial_config.clone())
            .metadata(metadata.clone())
            .build()
            .await;

        for case in fixture.cases {
            let before = instance.db_instance(&env.pool).await;
            assert!(
                before.update_network_config_request.is_none(),
                "{} started with a pending network update",
                case.scenario,
            );

            let mut requested_config = initial_config.clone();
            let requested_network = requested_config.network.as_mut().unwrap();
            match case.target {
                RequestedAddressTarget::Primary => {
                    requested_network.interfaces[0].ip_address =
                        Some(case.requested_address.to_string());
                }
                RequestedAddressTarget::DualStackSidecar => {
                    requested_network.interfaces[0]
                        .ipv6_interface_config
                        .as_mut()
                        .unwrap()
                        .ip_address = Some(case.requested_address.to_string());
                }
                RequestedAddressTarget::ForeignPrimary => {
                    *requested_network = single_vpc_interface_network(NetworkDetails::VpcPrefixId(
                        foreign_fixture.vpc_prefix_id,
                    ));
                    requested_network.interfaces[0].ip_address =
                        Some(case.requested_address.to_string());
                }
            }

            let error = env
                .api
                .update_instance_config(
                    InstanceConfigUpdateRequest::builder()
                        .instance_id(instance.id)
                        .config(requested_config)
                        .metadata(metadata.clone())
                        .tonic_request(),
                )
                .await
                .expect_err(case.scenario);
            assert_eq!(
                error.code(),
                tonic::Code::InvalidArgument,
                "{}",
                case.scenario
            );
            for &expected_fragment in case.expected_error_fragments {
                assert!(
                    error.message().contains(expected_fragment),
                    "{} error is missing {expected_fragment:?}: {error}",
                    case.scenario,
                );
            }

            let after = instance.db_instance(&env.pool).await;
            assert_eq!(
                serde_json::to_value(&after.config).unwrap(),
                serde_json::to_value(&before.config).unwrap(),
                "{} changed config",
                case.scenario,
            );
            assert_eq!(
                after.config_version, before.config_version,
                "{} changed config version",
                case.scenario,
            );
            assert_eq!(
                after.network_config_version, before.network_config_version,
                "{} changed network config version",
                case.scenario,
            );
            assert!(
                after.update_network_config_request.is_none(),
                "{} staged a pending network update",
                case.scenario,
            );
        }
    }
}

/// Verifies adding and removing a foreign Prefix VF preserves Instance ownership
/// and frees its generated resources after reconciliation, avoiding cross-tenant leaks.
#[crate::sqlx_test]
async fn test_cross_tenant_vpc_prefix_update_releases_resources(pool: sqlx::PgPool) {
    const VPC_OWNER: &str = "foreign-prefix-owner";

    // Allocate the provider's primary interface separately from the customer's VPC.
    let env =
        create_test_env_with_overrides(pool, TestEnvOverrides::default().with_fnn_config(None))
            .await;
    let tenant = default_tenant_config();
    for tenant_id in [tenant.tenant_organization_id.as_str(), VPC_OWNER] {
        create_fixture_tenant(&env, tenant_id).await.unwrap();
    }
    let own = create_fnn_vpc_prefix_fixture(
        &env,
        &tenant.tenant_organization_id,
        "provider-vpc",
        "provider-prefix",
        "192.1.4.0/25",
        false,
    )
    .await;
    let foreign = create_fnn_vpc_prefix_fixture(
        &env,
        VPC_OWNER,
        "customer-vpc",
        "customer-prefix",
        "192.1.4.128/25",
        false,
    )
    .await;
    let mh = create_managed_host(&env).await;
    let metadata = rpc::Metadata {
        name: "cross-tenant-prefix-update".to_string(),
        ..Default::default()
    };
    let initial_config = rpc::InstanceConfig {
        tenant: Some(tenant.clone()),
        os: Some(default_os_config()),
        network: Some(single_vpc_interface_network(NetworkDetails::VpcPrefixId(
            own.vpc_prefix_id,
        ))),
        ..Default::default()
    };
    let instance = mh
        .instance_builer(&env)
        .config(initial_config.clone())
        .metadata(metadata.clone())
        .build()
        .await;
    let primary_segment = instance.rpc_instance().await.config().network().interfaces[0]
        .network_segment_id
        .unwrap();

    // Include a requested address to exercise the update validator as well as allocation.
    let mut attached_config = initial_config.clone();
    let mut vf = single_vpc_interface_network(NetworkDetails::VpcPrefixId(foreign.vpc_prefix_id))
        .interfaces
        .remove(0);
    vf.function_type = rpc::InterfaceFunctionType::Virtual as i32;
    vf.virtual_function_id = Some(1);
    vf.ip_address = Some("192.1.4.129".to_string());
    attached_config
        .network
        .as_mut()
        .unwrap()
        .interfaces
        .push(vf);
    env.api
        .update_instance_config(
            InstanceConfigUpdateRequest::builder()
                .instance_id(instance.id)
                .config(attached_config)
                .metadata(metadata.clone())
                .tonic_request(),
        )
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_network_config_return_to_ready(&mh, true)
        .await;

    // Re-read active state to prove the foreign attachment reached the selected VPC.
    let active = instance.rpc_instance().await;
    assert_eq!(
        active.config().tenant().tenant_organization_id,
        tenant.tenant_organization_id
    );
    assert_eq!(
        active.config().network().interfaces[0].network_segment_id,
        Some(primary_segment)
    );
    let foreign_segment = active.config().network().interfaces[1]
        .network_segment_id
        .unwrap();
    assert_eq!(
        active.status().network().interfaces[1].addresses,
        vec!["192.1.4.129".to_string()]
    );
    let segment = db::network_segment::find_by(
        &mut env.db_reader(),
        db::ObjectColumnFilter::One(db::network_segment::IdColumn, &foreign_segment),
        model::network_segment::NetworkSegmentSearchConfig::default(),
    )
    .await
    .unwrap()
    .pop()
    .unwrap();
    assert_eq!(segment.config.vpc_id, Some(foreign.vpc_id));
    assert_eq!(
        segment.prefixes[0].vpc_prefix_id,
        Some(foreign.vpc_prefix_id)
    );
    assert_eq!(
        db::instance_address::count_by_segment_id(&env.pool, &foreign_segment)
            .await
            .unwrap(),
        1
    );

    // Remove only the foreign VF through the public update and synchronize cleanup.
    env.api
        .update_instance_config(
            InstanceConfigUpdateRequest::builder()
                .instance_id(instance.id)
                .config(initial_config)
                .metadata(metadata)
                .tonic_request(),
        )
        .await
        .unwrap();
    env.run_machine_state_controller_iteration_network_config_return_to_ready(&mh, false)
        .await;

    // The primary allocation survives while the foreign segment is retired and its address freed.
    let remaining = instance.rpc_instance().await;
    assert_eq!(remaining.config().network().interfaces.len(), 1);
    assert_eq!(
        remaining.config().network().interfaces[0].network_segment_id,
        Some(primary_segment)
    );
    let retired = db::network_segment::find_by(
        &mut env.db_reader(),
        db::ObjectColumnFilter::One(db::network_segment::IdColumn, &foreign_segment),
        model::network_segment::NetworkSegmentSearchConfig::default(),
    )
    .await
    .unwrap()
    .pop()
    .unwrap();
    assert!(retired.is_marked_as_deleted());
    assert_eq!(
        db::instance_address::count_by_segment_id(&env.pool, &foreign_segment)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        db::instance_address::count_by_segment_id(&env.pool, &primary_segment)
            .await
            .unwrap(),
        1
    );
    assert!(
        instance
            .db_instance(&env.pool)
            .await
            .update_network_config_request
            .is_none()
    );
}

/// Verifies VPC replacement, VF removal, and instance deletion release generated
/// resources so allocations cannot leak across lifecycle changes.

#[crate::sqlx_test]
async fn test_update_instance_config_vpc_prefix_network_update_multidpu(
    _: PgPoolOptions,
    options: PgConnectOptions,
) {
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let env = create_test_env(pool).await;
    let _segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host_multi_dpu(&env, 2).await;

    let initial_os = rpc::forge::InstanceOperatingSystemConfig {
        phone_home_enabled: false,
        run_provisioning_instructions_on_every_boot: false,
        user_data: Some("SomeRandomData1".to_string()),
        variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(
            rpc::forge::InlineIpxe {
                ipxe_script: "SomeRandomiPxe1".to_string(),
            },
        )),
    };
    let ip_prefix = "192.1.4.0/25";
    let vpc_id = get_vpc_fixture_id(&env).await;
    let new_vpc_prefix = rpc::forge::VpcPrefixCreationRequest {
        id: None,
        prefix: String::new(),
        vpc_id: Some(vpc_id),
        site_prefix_id: None,
        config: Some(rpc::forge::VpcPrefixConfig {
            prefix: ip_prefix.into(),
        }),
        metadata: Some(rpc::forge::Metadata {
            name: "Test VPC prefix".into(),
            description: String::from("some description"),
            labels: vec![rpc::forge::Label {
                key: "example_key".into(),
                value: Some("example_value".into()),
            }],
        }),
    };
    let request = Request::new(new_vpc_prefix);
    let response = env
        .api
        .create_vpc_prefix(request)
        .await
        .unwrap()
        .into_inner();

    let network = rpc::InstanceNetworkConfig {
        interfaces: vec![rpc::InstanceInterfaceConfig {
            function_type: rpc::InterfaceFunctionType::Physical as i32,
            network_segment_id: None,
            network_details: response.id.map(NetworkDetails::VpcPrefixId),
            device: Some("DPU1".to_string()),
            device_instance: 0,
            virtual_function_id: None,
            ip_address: None,
            ipv6_interface_config: None,
            routing_profile: None,
        }],
        #[allow(deprecated)]
        auto: false,
        auto_config: None,
    };

    let initial_config = rpc::InstanceConfig {
        tenant: Some(fixture_tenant_config()),
        os: Some(initial_os.clone()),
        network: Some(network.clone()),
        infiniband: None,
        network_security_group_id: None,
        dpu_extension_services: None,
        nvlink: None,
        spxconfig: None,
        power_profile: None,
    };

    let initial_metadata = rpc::Metadata {
        name: "Name1".to_string(),
        description: "Desc1".to_string(),
        labels: vec![],
    };

    let tinstance = mh
        .instance_builer(&env)
        .config(initial_config.clone())
        .metadata(initial_metadata.clone())
        .build()
        .await;

    let instance = tinstance.rpc_instance().await;

    assert_eq!(
        instance.status().configs_synced(),
        rpc::forge::SyncState::Synced
    );

    assert_eq!(instance.status().tenant(), rpc::forge::TenantState::Ready);

    assert_config_equals(instance.config().inner(), &initial_config);
    assert_metadata_equals(instance.metadata(), &initial_metadata);
    let initial_config_version = instance.config_version();
    assert_eq!(initial_config_version.version_nr(), 1);

    let network = rpc::InstanceNetworkConfig {
        interfaces: vec![
            rpc::InstanceInterfaceConfig {
                function_type: rpc::InterfaceFunctionType::Physical as i32,
                network_segment_id: None,
                network_details: response.id.map(NetworkDetails::VpcPrefixId),
                device: Some("DPU1".to_string()),
                device_instance: 0,
                virtual_function_id: None,
                ip_address: None,
                ipv6_interface_config: None,
                routing_profile: None,
            },
            rpc::InstanceInterfaceConfig {
                function_type: rpc::InterfaceFunctionType::Physical as i32,
                network_segment_id: None,
                network_details: response.id.map(NetworkDetails::VpcPrefixId),
                device: Some("DPU1".to_string()),
                device_instance: 1,
                virtual_function_id: None,
                ip_address: None,
                ipv6_interface_config: None,
                routing_profile: None,
            },
        ],
        #[allow(deprecated)]
        auto: false,
        auto_config: None,
    };
    let mut updated_config_1 = initial_config.clone();
    updated_config_1.network = Some(network);
    let updated_metadata_1 = rpc::Metadata {
        name: "Name2".to_string(),
        description: "Desc2".to_string(),
        labels: vec![rpc::forge::Label {
            key: "Key1".to_string(),
            value: None,
        }],
    };

    let instance = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(updated_config_1.clone()),
                metadata: Some(updated_metadata_1.clone()),
            },
        ))
        .await
        .unwrap()
        .into_inner();

    assert_metadata_equals(instance.metadata.as_ref().unwrap(), &updated_metadata_1);
    let updated_config_version = instance.config_version.parse::<ConfigVersion>().unwrap();
    assert_eq!(updated_config_version.version_nr(), 2);

    assert_eq!(
        instance.status.as_ref().unwrap().configs_synced(),
        rpc::forge::SyncState::Pending
    );

    // SyncState::Synced means network config update is not applicable.
    let instance = tinstance.rpc_instance().await;

    assert_eq!(
        instance.status().network().configs_synced(),
        rpc::forge::SyncState::Pending
    );
}

#[crate::sqlx_test]
async fn test_update_instance_config_vpc_prefix_network_update_different_prefix_explicit_ip(
    _: PgPoolOptions,
    options: PgConnectOptions,
) {
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let env = create_test_env(pool).await;
    let _segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host_multi_dpu(&env, 2).await;

    let initial_os = rpc::forge::InstanceOperatingSystemConfig {
        phone_home_enabled: false,
        run_provisioning_instructions_on_every_boot: false,
        user_data: Some("SomeRandomData1".to_string()),
        variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(
            rpc::forge::InlineIpxe {
                ipxe_script: "SomeRandomiPxe1".to_string(),
            },
        )),
    };

    // Create a VPC prefix
    let ip_prefix = "192.1.4.0/25";
    let vpc_id = get_vpc_fixture_id(&env).await;
    let new_vpc_prefix = rpc::forge::VpcPrefixCreationRequest {
        id: None,
        prefix: String::new(),
        vpc_id: Some(vpc_id),
        site_prefix_id: None,
        config: Some(rpc::forge::VpcPrefixConfig {
            prefix: ip_prefix.into(),
        }),
        metadata: Some(rpc::forge::Metadata {
            name: "Test VPC prefix".into(),
            description: String::from("some description"),
            labels: vec![rpc::forge::Label {
                key: "example_key".into(),
                value: Some("example_value".into()),
            }],
        }),
    };
    let request = Request::new(new_vpc_prefix);
    let vpc_prefix_1 = env
        .api
        .create_vpc_prefix(request)
        .await
        .unwrap()
        .into_inner();

    // Create an instance with the first VPC prefix
    // but request some random IP.
    // This should fail.
    env.api
        .allocate_instance(
            InstanceAllocationRequest::builder(false)
                .machine_id(mh.id)
                .config(rpc::InstanceConfig {
                    tenant: Some(fixture_tenant_config()),
                    os: Some(initial_os.clone()),
                    network: Some(rpc::InstanceNetworkConfig {
                        interfaces: vec![rpc::InstanceInterfaceConfig {
                            function_type: rpc::InterfaceFunctionType::Physical as i32,
                            network_segment_id: None,
                            network_details: vpc_prefix_1.id.map(NetworkDetails::VpcPrefixId),
                            device: Some("DPU1".to_string()),
                            device_instance: 0,
                            virtual_function_id: None,
                            ip_address: Some("5.5.5.1".to_string()),
                            ipv6_interface_config: None,
                            routing_profile: None,
                        }],
                        #[allow(deprecated)]
                        auto: false,
                        auto_config: None,
                    }),
                    infiniband: None,
                    network_security_group_id: None,
                    dpu_extension_services: None,
                    nvlink: None,
                    spxconfig: None,
                    power_profile: None,
                })
                .metadata(rpc::Metadata {
                    name: "test_instance".to_string(),
                    description: "tests/instance".to_string(),
                    labels: Vec::new(),
                })
                .tonic_request(),
        )
        .await
        .unwrap_err();

    // Create an instance with the first VPC prefix
    // but request the DPU side of a /31
    // This should fail.
    env.api
        .allocate_instance(
            InstanceAllocationRequest::builder(false)
                .machine_id(mh.id)
                .config(rpc::InstanceConfig {
                    tenant: Some(fixture_tenant_config()),
                    os: Some(initial_os.clone()),
                    network: Some(rpc::InstanceNetworkConfig {
                        interfaces: vec![rpc::InstanceInterfaceConfig {
                            function_type: rpc::InterfaceFunctionType::Physical as i32,
                            network_segment_id: None,
                            network_details: vpc_prefix_1.id.map(NetworkDetails::VpcPrefixId),
                            device: Some("DPU1".to_string()),
                            device_instance: 0,
                            virtual_function_id: None,
                            ip_address: Some("192.1.4.0".to_string()),
                            ipv6_interface_config: None,
                            routing_profile: None,
                        }],
                        #[allow(deprecated)]
                        auto: false,
                        auto_config: None,
                    }),
                    infiniband: None,
                    network_security_group_id: None,
                    dpu_extension_services: None,
                    nvlink: None,
                    spxconfig: None,
                    power_profile: None,
                })
                .metadata(rpc::Metadata {
                    name: "test_instance".to_string(),
                    description: "tests/instance".to_string(),
                    labels: Vec::new(),
                })
                .tonic_request(),
        )
        .await
        .unwrap_err();

    let expected_ip = "192.1.4.1";
    // Create an instance with the first VPC prefix
    // and request the host side of a /31
    // This should pass.
    let instance = env
        .api
        .allocate_instance(
            InstanceAllocationRequest::builder(false)
                .machine_id(mh.id)
                .config(rpc::InstanceConfig {
                    tenant: Some(fixture_tenant_config()),
                    os: Some(initial_os.clone()),
                    network: Some(rpc::InstanceNetworkConfig {
                        interfaces: vec![rpc::InstanceInterfaceConfig {
                            function_type: rpc::InterfaceFunctionType::Physical as i32,
                            network_segment_id: None,
                            network_details: vpc_prefix_1.id.map(NetworkDetails::VpcPrefixId),
                            device: Some("DPU1".to_string()),
                            device_instance: 0,
                            virtual_function_id: None,
                            ip_address: Some(expected_ip.to_string()),
                            ipv6_interface_config: None,
                            routing_profile: None,
                        }],
                        #[allow(deprecated)]
                        auto: false,
                        auto_config: None,
                    }),
                    infiniband: None,
                    network_security_group_id: None,
                    dpu_extension_services: None,
                    nvlink: None,
                    spxconfig: None,
                    power_profile: None,
                })
                .metadata(rpc::Metadata {
                    name: "test_instance".to_string(),
                    description: "tests/instance".to_string(),
                    labels: Vec::new(),
                })
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();

    // Move the instance to ready state
    advance_created_instance_into_ready_state(&env, &mh).await;

    // Look up our instance again to get a fresh snapshot.
    let instance = env
        .api
        .find_instances_by_ids(tonic::Request::new(rpc::forge::InstancesByIdsRequest {
            instance_ids: vec![instance.id.unwrap()],
        }))
        .await
        .unwrap()
        .into_inner()
        .instances
        .pop()
        .unwrap();

    // Check that we're fully synced and ready.
    assert_eq!(
        instance
            .status
            .as_ref()
            .map(|s| s.configs_synced())
            .unwrap(),
        rpc::forge::SyncState::Synced
    );

    let state = instance
        .status
        .as_ref()
        .and_then(|s| s.clone().tenant.as_ref().map(|t| t.state))
        .unwrap();

    assert_eq!(state, rpc::forge::TenantState::Ready as i32);

    // Check that we actually stored the requested IP.
    assert_eq!(
        instance
            .config
            .and_then(|c| c
                .network
                .and_then(|n| n.interfaces.first().and_then(|i| i.ip_address.clone())))
            .unwrap(),
        expected_ip.to_string()
    );

    // Check that we allocated and pretended to configure the requested IP on the DPU.
    assert_eq!(
        instance.status.unwrap().network.unwrap().interfaces[0].addresses[0],
        expected_ip.to_string()
    );

    // Create an additional VPC prefix

    let ip_prefix1 = "192.0.5.0/25";
    let new_vpc_prefix1 = rpc::forge::VpcPrefixCreationRequest {
        id: None,
        prefix: String::new(),
        vpc_id: Some(vpc_id),
        site_prefix_id: None,
        config: Some(rpc::forge::VpcPrefixConfig {
            prefix: ip_prefix1.into(),
        }),
        metadata: Some(rpc::forge::Metadata {
            name: "Test VPC prefix1".into(),
            description: String::from("some description"),
            labels: vec![rpc::forge::Label {
                key: "example_key".into(),
                value: Some("example_value".into()),
            }],
        }),
    };

    let request = Request::new(new_vpc_prefix1);
    let vpc_prefix_2 = env
        .api
        .create_vpc_prefix(request)
        .await
        .unwrap()
        .into_inner();

    let instance_id = instance.id.unwrap();

    // Update the instance to add a new interface config for the second DPU
    // but try to request some random IPs for both interfaces.
    // This should fail.
    let err = env
        .api
        .update_instance_config(
            InstanceConfigUpdateRequest::builder()
                .instance_id(instance_id)
                .config(rpc::InstanceConfig {
                    tenant: Some(fixture_tenant_config()),
                    os: Some(initial_os.clone()),
                    network: Some(rpc::InstanceNetworkConfig {
                        interfaces: vec![
                            rpc::InstanceInterfaceConfig {
                                function_type: rpc::InterfaceFunctionType::Physical as i32,
                                network_segment_id: None,
                                network_details: vpc_prefix_2.id.map(NetworkDetails::VpcPrefixId),
                                device: Some("DPU1".to_string()),
                                device_instance: 0,
                                virtual_function_id: None,
                                ip_address: Some("5.5.5.5".to_string()),
                                ipv6_interface_config: None,
                                routing_profile: None,
                            },
                            rpc::InstanceInterfaceConfig {
                                function_type: rpc::InterfaceFunctionType::Physical as i32,
                                network_segment_id: None,
                                network_details: vpc_prefix_2.id.map(NetworkDetails::VpcPrefixId),
                                device: Some("DPU1".to_string()),
                                device_instance: 1,
                                virtual_function_id: None,
                                ip_address: Some("6.6.6.7".to_string()),
                                ipv6_interface_config: None,
                                routing_profile: None,
                            },
                        ],
                        #[allow(deprecated)]
                        auto: false,
                        auto_config: None,
                    }),
                    infiniband: None,
                    network_security_group_id: None,
                    dpu_extension_services: None,
                    nvlink: None,
                    spxconfig: None,
                    power_profile: None,
                })
                .metadata(rpc::Metadata {
                    name: "test_instance".to_string(),
                    description: "tests/instance".to_string(),
                    labels: Vec::new(),
                })
                .tonic_request(),
        )
        .await
        .unwrap_err();
    assert!(err.message().contains("is not contained within"));

    let expected_ip = "192.0.5.11";
    let expected_ip2 = "192.0.5.1";

    // Update the instance to add a new interface config for the second DPU
    // but try to request the same IP for both interfaces.
    // This should fail.
    let err = env
        .api
        .update_instance_config(
            InstanceConfigUpdateRequest::builder()
                .instance_id(instance_id)
                .config(rpc::InstanceConfig {
                    tenant: Some(fixture_tenant_config()),
                    os: Some(initial_os.clone()),
                    network: Some(rpc::InstanceNetworkConfig {
                        interfaces: vec![
                            rpc::InstanceInterfaceConfig {
                                function_type: rpc::InterfaceFunctionType::Physical as i32,
                                network_segment_id: None,
                                network_details: vpc_prefix_2.id.map(NetworkDetails::VpcPrefixId),
                                device: Some("DPU1".to_string()),
                                device_instance: 0,
                                virtual_function_id: None,
                                ip_address: Some(expected_ip.to_string()),
                                ipv6_interface_config: None,
                                routing_profile: None,
                            },
                            rpc::InstanceInterfaceConfig {
                                function_type: rpc::InterfaceFunctionType::Physical as i32,
                                network_segment_id: None,
                                network_details: vpc_prefix_2.id.map(NetworkDetails::VpcPrefixId),
                                device: Some("DPU1".to_string()),
                                device_instance: 1,
                                virtual_function_id: None,
                                ip_address: Some(expected_ip.to_string()),
                                ipv6_interface_config: None,
                                routing_profile: None,
                            },
                        ],
                        #[allow(deprecated)]
                        auto: false,
                        auto_config: None,
                    }),
                    infiniband: None,
                    network_security_group_id: None,
                    dpu_extension_services: None,
                    nvlink: None,
                    spxconfig: None,
                    power_profile: None,
                })
                .metadata(rpc::Metadata {
                    name: "test_instance".to_string(),
                    description: "tests/instance".to_string(),
                    labels: Vec::new(),
                })
                .tonic_request(),
        )
        .await
        .unwrap_err();

    assert!(err.message().contains("prefix already exists"));

    // Update the instance to add a new interface config for the second DPU
    // and try to send in a new IP for the first DPU.
    // This should pass.
    // TODO:  Ideally, this should test the first interface getting a new IP from the
    //        prefix it originally had, but an issue prevents it.  See copy_existing_resources
    //        in crates/api-model/src/instance/config/network.rs
    env.api
        .update_instance_config(
            InstanceConfigUpdateRequest::builder()
                .instance_id(instance_id)
                .config(rpc::InstanceConfig {
                    tenant: Some(fixture_tenant_config()),
                    os: Some(initial_os.clone()),
                    network: Some(rpc::InstanceNetworkConfig {
                        interfaces: vec![
                            rpc::InstanceInterfaceConfig {
                                function_type: rpc::InterfaceFunctionType::Physical as i32,
                                network_segment_id: None,
                                network_details: vpc_prefix_2.id.map(NetworkDetails::VpcPrefixId),
                                device: Some("DPU1".to_string()),
                                device_instance: 0,
                                virtual_function_id: None,
                                ip_address: Some(expected_ip.to_string()),
                                ipv6_interface_config: None,
                                routing_profile: None,
                            },
                            rpc::InstanceInterfaceConfig {
                                function_type: rpc::InterfaceFunctionType::Physical as i32,
                                network_segment_id: None,
                                network_details: vpc_prefix_2.id.map(NetworkDetails::VpcPrefixId),
                                device: Some("DPU1".to_string()),
                                device_instance: 1,
                                virtual_function_id: None,
                                ip_address: Some(expected_ip2.to_string()),
                                ipv6_interface_config: None,
                                routing_profile: None,
                            },
                        ],
                        #[allow(deprecated)]
                        auto: false,
                        auto_config: None,
                    }),
                    infiniband: None,
                    network_security_group_id: None,
                    dpu_extension_services: None,
                    nvlink: None,
                    spxconfig: None,
                    power_profile: None,
                })
                .metadata(rpc::Metadata {
                    name: "test_instance".to_string(),
                    description: "tests/instance".to_string(),
                    labels: Vec::new(),
                })
                .tonic_request(),
        )
        .await
        .unwrap()
        .into_inner();

    // Move the instance to ready state after the network config update.
    env.run_machine_state_controller_iteration_network_config_return_to_ready(&mh, true)
        .await;

    // Look up our instance again to get a fresh snapshot.
    let instance = env
        .api
        .find_instances_by_ids(tonic::Request::new(rpc::forge::InstancesByIdsRequest {
            instance_ids: vec![instance_id],
        }))
        .await
        .unwrap()
        .into_inner()
        .instances
        .pop()
        .unwrap();

    // Check that we're fully synced and ready.
    assert_eq!(
        instance
            .status
            .as_ref()
            .map(|s| s.configs_synced())
            .unwrap(),
        rpc::forge::SyncState::Synced
    );

    let state = instance
        .status
        .as_ref()
        .and_then(|s| s.clone().tenant.as_ref().map(|t| t.state))
        .unwrap();

    assert_eq!(state, rpc::forge::TenantState::Ready as i32);

    // Check that we still correctly stored the requested IP for the first interface
    assert_eq!(
        instance
            .config
            .as_ref()
            .and_then(|c| c
                .network
                .as_ref()
                .and_then(|n| n.interfaces.first().and_then(|i| i.ip_address.clone())))
            .unwrap(),
        expected_ip.to_string()
    );

    // Check that we actually stored the requested IP for the second interface
    assert_eq!(
        instance
            .config
            .as_ref()
            .and_then(|c| c
                .network
                .as_ref()
                .and_then(|n| n.interfaces.last().and_then(|i| i.ip_address.clone())))
            .unwrap(),
        expected_ip2.to_string()
    );

    // Check that we still have the IP we expect for the first interface.
    assert_eq!(
        instance
            .status
            .as_ref()
            .and_then(|s| s
                .network
                .as_ref()
                .and_then(|n| n.interfaces.first().map(|i| i.addresses[0].clone())))
            .unwrap(),
        expected_ip.to_string()
    );

    // Check that we actually _received_ the requested IP on the second interface.
    assert_eq!(
        instance
            .status
            .as_ref()
            .and_then(|s| s
                .network
                .as_ref()
                .and_then(|n| n.interfaces.last().map(|i| i.addresses[0].clone())))
            .unwrap(),
        expected_ip2.to_string()
    );
}

/// Interfaces that select their DPU by machine ID are placed on that DPU, on a
/// host with two DPUs, without any device locator.
#[crate::sqlx_test]
async fn test_update_instance_config_select_dpu_by_machine_id_multidpu(
    _: PgPoolOptions,
    options: PgConnectOptions,
) {
    let pool = PgPoolOptions::new().connect_with(options).await.unwrap();
    let env = create_test_env(pool).await;
    let _segment_id = env.create_vpc_and_tenant_segment().await;
    let mh = create_managed_host_multi_dpu(&env, 2).await;
    let dpu0 = mh.dpus[0].id;
    let dpu1 = mh.dpus[1].id;

    let vpc_id = get_vpc_fixture_id(&env).await;
    let prefix = env
        .api
        .create_vpc_prefix(Request::new(rpc::forge::VpcPrefixCreationRequest {
            id: None,
            prefix: String::new(),
            vpc_id: Some(vpc_id),
            site_prefix_id: None,
            config: Some(rpc::forge::VpcPrefixConfig {
                prefix: "192.1.6.0/25".into(),
            }),
            metadata: Some(rpc::forge::Metadata {
                name: "DPU selector prefix".into(),
                description: String::new(),
                labels: vec![],
            }),
        }))
        .await
        .unwrap()
        .into_inner();

    let physical_on = |dpu| rpc::InstanceInterfaceConfig {
        function_type: rpc::InterfaceFunctionType::Physical as i32,
        network_details: prefix.id.map(NetworkDetails::VpcPrefixId),
        dpu_machine_id: Some(dpu),
        ..Default::default()
    };
    let network_on = |interfaces| rpc::InstanceNetworkConfig {
        interfaces,
        #[allow(deprecated)]
        auto: false,
        auto_config: None,
    };

    let initial_config = rpc::InstanceConfig {
        tenant: Some(fixture_tenant_config()),
        os: Some(rpc::forge::InstanceOperatingSystemConfig {
            phone_home_enabled: false,
            run_provisioning_instructions_on_every_boot: false,
            user_data: None,
            variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(
                rpc::forge::InlineIpxe {
                    ipxe_script: "SomeRandomiPxe1".to_string(),
                },
            )),
        }),
        network: Some(network_on(vec![physical_on(dpu0)])),
        ..Default::default()
    };
    let tinstance = mh
        .instance_builer(&env)
        .config(initial_config.clone())
        .build()
        .await;
    let instance = tinstance.rpc_instance().await;
    assert_eq!(
        instance
            .config()
            .inner()
            .network
            .as_ref()
            .unwrap()
            .interfaces[0]
            .dpu_machine_id,
        Some(dpu0),
        "the stored config keeps the selected DPU"
    );

    // Add a PF on the second DPU, selected by its machine ID.
    let mut two_dpus = initial_config.clone();
    two_dpus.network = Some(network_on(vec![physical_on(dpu0), physical_on(dpu1)]));
    let updated = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(two_dpus),
                metadata: None,
            },
        ))
        .await
        .unwrap()
        .into_inner();
    let selected: Vec<_> = updated
        .config
        .as_ref()
        .unwrap()
        .network
        .as_ref()
        .unwrap()
        .interfaces
        .iter()
        .map(|iface| iface.dpu_machine_id)
        .collect();
    assert_eq!(selected, vec![Some(dpu0), Some(dpu1)]);
    assert_eq!(
        updated.status.as_ref().unwrap().configs_synced(),
        rpc::forge::SyncState::Pending
    );

    // A DPU machine ID cannot be combined with a device locator.
    let mut mixed = initial_config.clone();
    let mut with_device = physical_on(dpu1);
    with_device.device = Some("DPU1".to_string());
    with_device.device_instance = 1;
    mixed.network = Some(network_on(vec![physical_on(dpu0), with_device]));
    let error = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(mixed),
                metadata: None,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");

    // A DPU of another host is rejected.
    let other = create_managed_host_multi_dpu(&env, 1).await;
    let mut foreign = initial_config.clone();
    foreign.network = Some(network_on(vec![physical_on(other.dpus[0].id)]));
    let error = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                instance_id: Some(tinstance.id),
                if_version_match: None,
                config: Some(foreign),
                metadata: None,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    assert!(error.message().contains("not attached to host"), "{error}");
}
