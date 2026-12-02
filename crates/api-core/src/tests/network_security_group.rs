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
use std::time::{Duration, SystemTime};

use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::{DpuMachineId, HostMachineId, StableHostMachineId};
use carbide_uuid::vpc::VpcId;
use config_version::ConfigVersion;
use model::instance::config::network::DeviceLocator;
use model::metadata::Metadata;
use model::test_support::{DpuConfig, ManagedHostConfig};
use rpc::forge::forge_server::Forge;
use rpc::health::HealthReport;
use tonic::Code;
use uuid::uuid;

use super::common::api_fixtures::TestEnv;
use crate::cfg::file::{
    FnnConfig, FnnRoutingProfileConfig, default_max_network_security_group_size,
};
use crate::test_support::fixture_config::FixtureDefault as _;
use crate::tests::common::api_fixtures::instance::{
    default_os_config, default_tenant_config, interface_network_config_with_devices,
    single_interface_network_config,
};
use crate::tests::common::api_fixtures::test_managed_host::TestManagedHost;
use crate::tests::common::api_fixtures::{
    TestEnvOverrides, create_managed_host, create_test_env, create_test_env_with_overrides,
    get_config, populate_network_security_groups, site_explorer,
};
use crate::tests::common::postgres::wait_for_blocked_query;
use crate::tests::common::rpc_builder::{VpcCreationRequest, VpcUpdateRequest};

mod service_vpc;

async fn update_network_status_observation(
    env: &TestEnv,
    instance_id: &InstanceId,
    good_network_security_group_id: &str,
    security_version: &str,
    dpu_machine_id: &DpuMachineId,
    source: rpc::forge::NetworkSecurityGroupSource,
    internal_uuid: &rpc::Uuid,
) {
    let _ = env
        .api
        .record_dpu_network_status(tonic::Request::new(rpc::forge::DpuNetworkStatus {
            instance_id: Some(*instance_id),
            observed_at: Some(SystemTime::now().into()),
            interfaces: vec![rpc::forge::InstanceInterfaceStatusObservation {
                gateways: vec!["10.180.125.1/27".to_string()],
                prefixes: vec![],
                addresses: vec!["10.180.125.5".to_string()],
                function_type: rpc::forge::InterfaceFunctionType::Physical.into(),
                mac_address: Some("A0:88:C2:4E:9B:78".to_string()),
                virtual_function_id: None,
                network_security_group: Some(rpc::forge::NetworkSecurityGroupStatus {
                    id: good_network_security_group_id.to_string(),
                    source: source.into(),
                    version: security_version.to_string(),
                }),
                internal_uuid: Some(internal_uuid.clone()),
            }],
            dpu_machine_id: Some(*dpu_machine_id),
            network_config_version: Some("V1-T1".to_string()),
            instance_network_config_version: Some("V1-T1".to_string()),
            network_config_error: None,
            dpu_agent_version: Some("V1-T1".to_string()),
            client_certificate_expiry_unix_epoch_secs: Some(10000000),
            dpu_health: Some(HealthReport {
                source: "dpu-agent".to_string(),
                triggered_by: None,
                observed_at: Some(SystemTime::now().into()),
                successes: vec![],
                alerts: vec![],
            }),
            instance_config_version: Some("V1-T1".to_string()),
            fabric_interfaces: vec![],
            last_dhcp_requests: vec![],
            dpu_extension_service_version: Some("V1-T1".to_string()),
            dpu_extension_services: vec![],
            astra_config_status: None,
            lldp: None,
            lldp_snapshot_fingerprint: None,
            service_vpc_network_observation: None,
        }))
        .await
        .unwrap();
}

fn stable_host_id(host_id: HostMachineId) -> StableHostMachineId {
    host_id
        .try_into()
        .expect("site-explorer fixture should produce a stable host ID")
}

#[crate::sqlx_test]
async fn test_network_security_group_create(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;

    let id = "can_i_see_some_id?";

    // Create tenant orgs
    let default_tenant_org = "Tenant1";
    let _ = env
        .api
        .create_tenant(tonic::Request::new(rpc::forge::CreateTenantRequest {
            organization_id: default_tenant_org.to_string(),
            routing_profile_type: None,
            metadata: Some(rpc::forge::Metadata {
                name: default_tenant_org.to_string(),
                description: "".to_string(),
                labels: vec![],
            }),
        }))
        .await
        .unwrap();

    let tenant_org2 = "create_nsg_tenant2";
    let _ = env
        .api
        .create_tenant(tonic::Request::new(rpc::forge::CreateTenantRequest {
            organization_id: tenant_org2.to_string(),
            routing_profile_type: None,
            metadata: Some(rpc::forge::Metadata {
                name: tenant_org2.to_string(),
                description: "".to_string(),
                labels: vec![],
            }),
        }))
        .await
        .unwrap();

    // Prepare some bad attributes for testing NSG size limits
    let too_many_src_ports = Some(rpc::forge::NetworkSecurityGroupAttributes {
        stateful_egress: false,
        rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
            id: Some("anything".to_string()),
            direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                .into(),
            ipv6: false,
            src_port_start: Some(80),
            src_port_end: Some(32768),
            dst_port_start: None,
            dst_port_end: None,
            protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
            action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
            priority: 9001,
            source_net: Some(
                rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
            destination_net: Some(
                rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
        }],
    });

    let too_many_dst_ports = Some(rpc::forge::NetworkSecurityGroupAttributes {
        stateful_egress: false,
        rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
            id: Some("anything".to_string()),
            direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                .into(),
            ipv6: false,
            src_port_start: None,
            src_port_end: None,
            dst_port_start: Some(80),
            dst_port_end: Some(32768),
            protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
            action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
            priority: 9001,
            source_net: Some(
                rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
            destination_net: Some(
                rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
        }],
    });

    let too_many_rules =
        Some(rpc::forge::NetworkSecurityGroupAttributes {
            stateful_egress: false,
            rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
            id: Some("anything".to_string()),
            direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                .into(),
            ipv6: false,
            src_port_start: Some(80),
            src_port_end: Some(80),
            dst_port_start: Some(80),
            dst_port_end: Some(80),
            protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
            action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
            priority: 9001,
            source_net: Some(
                rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
            destination_net: Some(
                rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
        }; (default_max_network_security_group_size()+1) as usize],
        });

    let duplicate_rule_ids =
        Some(rpc::forge::NetworkSecurityGroupAttributes {
            stateful_egress: false,
            rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                    .into(),
                ipv6: false,
                src_port_start: Some(80),
                src_port_end: Some(80),
                dst_port_start: Some(80),
                dst_port_end: Some(80),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                priority: 9001,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
            },rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                    .into(),
                ipv6: false,
                src_port_start: Some(80),
                src_port_end: Some(80),
                dst_port_start: Some(80),
                dst_port_end: Some(80),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                priority: 9001,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
            }],
        });

    // Prepare some attributes for creation and comparison later
    let network_security_group_attributes = Some(rpc::forge::NetworkSecurityGroupAttributes {
        stateful_egress: true,
        rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
            id: Some("anything".to_string()),
            direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                .into(),
            ipv6: false,
            src_port_start: Some(80),
            src_port_end: Some(80),
            dst_port_start: Some(90),
            dst_port_end: Some(90),
            protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
            action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
            priority: 9001,
            source_net: Some(
                rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
            destination_net: Some(
                rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
        }],
    });

    let metadata = Some(rpc::forge::Metadata {
        name: "the best NSG".to_string(),
        description: "".to_string(),
        labels: vec![],
    });

    // First, attempt to create a new NSG that's too big
    // because it will expand into too many rules.
    let _ = env
        .api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some(id.to_string()),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: too_many_src_ports,
            },
        ))
        .await
        .unwrap_err();

    let _ = env
        .api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some(id.to_string()),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: too_many_dst_ports,
            },
        ))
        .await
        .unwrap_err();

    // Then, attempt to create a new NSG that's too big because
    // it just has too many explicit rules.
    let _ = env
        .api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some(id.to_string()),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: too_many_rules,
            },
        ))
        .await
        .unwrap_err();

    // Then, attempt to create a new NSG that'has duplicate
    // rule IDs
    let _ = env
        .api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some(id.to_string()),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: duplicate_rule_ids,
            },
        ))
        .await
        .unwrap_err();

    // Next, successfully create a new NSG
    let forge_network_security_group = env
        .api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some(id.to_string()),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: network_security_group_attributes.clone(),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_group
        .unwrap();

    // Check that we're on our first version.
    let version: ConfigVersion = forge_network_security_group.version.parse()?;
    assert_eq!(version.version_nr(), 1);

    // Verify that the attributes we sent in are the attributes we got back out.
    assert_eq!(
        forge_network_security_group.attributes,
        network_security_group_attributes
    );

    //Verify the metadata
    assert_eq!(forge_network_security_group.metadata, metadata);

    // Next, try to create a duplicate with a new ID but the same name.
    // This should fail.
    let _ = env
        .api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some("any_other_id".to_string()),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: network_security_group_attributes.clone(),
            },
        ))
        .await
        .unwrap_err();

    // Next, try to create a duplicate with a new ID and the same name
    // but for a different tenant.
    // This should pass.
    let _ = env
        .api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some("any_other_id".to_string()),
                tenant_organization_id: tenant_org2.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: network_security_group_attributes.clone(),
            },
        ))
        .await
        .unwrap();

    // Next, we'll find all the network security group IDs in the system.
    // There should two: one for each tenant.
    let forge_network_security_group_ids = env
        .api
        .find_network_security_group_ids(tonic::Request::new(
            rpc::forge::FindNetworkSecurityGroupIdsRequest {
                name: None,
                tenant_organization_id: None,
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_group_ids;

    // We should have exactly two new ones
    assert_eq!(forge_network_security_group_ids.len(), 2);

    // Next, we'll use query options to search for our specific
    // network security group.
    let forge_network_security_group_ids = env
        .api
        .find_network_security_group_ids(tonic::Request::new(
            rpc::forge::FindNetworkSecurityGroupIdsRequest {
                name: Some("the best NSG".to_string()),
                tenant_organization_id: Some(default_tenant_org.to_string()),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_group_ids;

    // We should have exactly one.
    assert_eq!(forge_network_security_group_ids.len(), 1);

    // Next, we'll retrieve the previously created network security group
    // and make sure everything still matches.
    let forge_network_security_groups = env
        .api
        .find_network_security_groups_by_ids(tonic::Request::new(
            rpc::forge::FindNetworkSecurityGroupsByIdsRequest {
                network_security_group_ids: vec![id.to_string()],
                tenant_organization_id: None,
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_groups;

    // We should have exactly one.
    assert_eq!(forge_network_security_groups.len(), 1);

    let network_security_group = forge_network_security_groups[0].clone();

    // The ID should be the one we started with.
    assert_eq!(network_security_group.id, id);

    // Verify that the attributes we sent in are the attributes we got back out.
    assert_eq!(
        network_security_group.attributes,
        network_security_group_attributes
    );

    //Verify the metadata
    assert_eq!(network_security_group.metadata, metadata);

    Ok(())
}

/// Verifies disabled site support rejects new stateful intent without mutating persistence.
///
/// This prevents accepted NSG state from promising statefulness the site cannot provide.
#[crate::sqlx_test]
async fn test_network_security_group_stateful_egress_requires_site_support(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = get_config();
    config.tenant_prefix_overlap_enabled = false;
    config.network_security_group.stateful_acls_enabled = false;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    let tenant_organization_id = "stateful_nsg_tenant";
    let rejected_id = "08b4c3fa-bf88-4a61-b435-a2f398545652";
    let stateless_id = "c34d8b63-2189-4bda-9340-266bf762442d";
    let metadata = Some(rpc::forge::Metadata {
        name: "stateful NSG gate".to_string(),
        description: String::new(),
        labels: vec![],
    });

    // Create the tenant required by the public NSG API.
    env.api
        .create_tenant(tonic::Request::new(rpc::forge::CreateTenantRequest {
            organization_id: tenant_organization_id.to_string(),
            routing_profile_type: None,
            metadata: Some(rpc::forge::Metadata {
                name: tenant_organization_id.to_string(),
                description: String::new(),
                labels: vec![],
            }),
        }))
        .await
        .expect("tenant creation should succeed");

    // Reject a stateful create before it can persist an unusable group.
    let error = env
        .api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some(rejected_id.to_string()),
                tenant_organization_id: tenant_organization_id.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: Some(
                    rpc::forge::NetworkSecurityGroupAttributes {
                        stateful_egress: true,
                        rules: vec![],
                    },
                ),
            },
        ))
        .await
        .expect_err("stateful creation should require site support");
    assert_eq!(error.code(), Code::InvalidArgument);

    // Reload through the public API to prove the rejected create left no record.
    let rejected_groups = env
        .api
        .find_network_security_groups_by_ids(tonic::Request::new(
            rpc::forge::FindNetworkSecurityGroupsByIdsRequest {
                network_security_group_ids: vec![rejected_id.to_string()],
                tenant_organization_id: Some(tenant_organization_id.to_string()),
            },
        ))
        .await?
        .into_inner()
        .network_security_groups;
    assert!(rejected_groups.is_empty());

    // Stateless NSGs remain valid while site-level stateful ACLs are disabled.
    let stateless_network_security_group = env
        .api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some(stateless_id.to_string()),
                tenant_organization_id: tenant_organization_id.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: Some(
                    rpc::forge::NetworkSecurityGroupAttributes {
                        stateful_egress: false,
                        rules: vec![],
                    },
                ),
            },
        ))
        .await?
        .into_inner()
        .network_security_group
        .expect("create response should contain the NSG");
    assert!(
        !stateless_network_security_group
            .attributes
            .as_ref()
            .expect("created NSG should contain attributes")
            .stateful_egress
    );

    // Reject the unsupported false-to-true transition.
    let error = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: stateless_id.to_string(),
                tenant_organization_id: tenant_organization_id.to_string(),
                metadata,
                network_security_group_attributes: Some(
                    rpc::forge::NetworkSecurityGroupAttributes {
                        stateful_egress: true,
                        rules: vec![],
                    },
                ),
                if_version_match: Some(stateless_network_security_group.version.clone()),
            },
        ))
        .await
        .expect_err("enabling stateful egress should require site support");
    assert_eq!(error.code(), Code::InvalidArgument);

    // Reload the NSG to prove the rejected update changed neither data nor version.
    let persisted_groups = env
        .api
        .find_network_security_groups_by_ids(tonic::Request::new(
            rpc::forge::FindNetworkSecurityGroupsByIdsRequest {
                network_security_group_ids: vec![stateless_id.to_string()],
                tenant_organization_id: Some(tenant_organization_id.to_string()),
            },
        ))
        .await?
        .into_inner()
        .network_security_groups;
    assert_eq!(persisted_groups, vec![stateless_network_security_group]);

    // A stateful group can outlive the site setting. Once another writer
    // disables it, an unconditional update must not re-enable it using the
    // exception for an existing stateful group.
    sqlx::query("UPDATE network_security_groups SET stateful_egress = true WHERE id = $1")
        .bind(stateless_id)
        .execute(&env.pool)
        .await?;
    let id = stateless_id.parse()?;
    let mut writer = env.db_txn().await;
    let writer_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(writer.as_mut())
        .await?;
    let old =
        db::network_security_group::find_by_ids(&mut writer, std::slice::from_ref(&id), None, true)
            .await?
            .pop()
            .unwrap();
    let restricted = db::network_security_group::update(
        &mut writer,
        &id,
        &old.tenant_organization_id,
        &old.metadata,
        false,
        &[],
        old.version,
        None,
    )
    .await?;
    let update = env.api.update_network_security_group(tonic::Request::new(
        rpc::forge::UpdateNetworkSecurityGroupRequest {
            id: stateless_id.to_string(),
            tenant_organization_id: tenant_organization_id.to_string(),
            metadata: persisted_groups[0].metadata.clone(),
            network_security_group_attributes: Some(rpc::forge::NetworkSecurityGroupAttributes {
                stateful_egress: true,
                rules: vec![],
            }),
            if_version_match: None,
        },
    ));
    let release = async {
        wait_for_blocked_query(&env.pool, writer_pid, "network_security_groups").await;
        writer.commit().await
    };
    let (result, released) = tokio::join!(update, release);
    released?;
    let error = result.expect_err("stateful enablement must use the locked policy");
    assert_eq!(error.code(), Code::InvalidArgument, "{error}");
    let mut txn = env.db_txn().await;
    assert_eq!(
        db::network_security_group::find_by_ids(&mut txn, &[id], None, false).await?,
        vec![restricted]
    );
    txn.rollback().await?;

    Ok(())
}

#[crate::sqlx_test]
async fn test_network_security_group_update(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;

    populate_network_security_groups(env.api.clone()).await;

    let existing_network_security_groups = env
        .api
        .find_network_security_groups_by_ids(tonic::Request::new(
            rpc::forge::FindNetworkSecurityGroupsByIdsRequest {
                // Provided by fixtures
                network_security_group_ids: vec![
                    "fd3ab096-d811-11ef-8fe9-7be4b2483448".to_string(),
                    "b65b13d6-d81c-11ef-9252-b346dc360bd4".to_string(),
                ],
                tenant_organization_id: None,
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_groups;

    let id = existing_network_security_groups[0].id.clone();
    let version = existing_network_security_groups[0].version.clone();

    // Provided by fixtures
    let default_tenant_org = "Tenant1";

    // Prepare some bad attributes for testing NSG size limits
    let too_many_ports = Some(rpc::forge::NetworkSecurityGroupAttributes {
        stateful_egress: false,
        rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
            id: Some("anything".to_string()),
            direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                .into(),
            ipv6: false,
            src_port_start: Some(80),
            src_port_end: Some(32768),
            dst_port_start: Some(80),
            dst_port_end: Some(32768),
            protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
            action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
            priority: 9001,
            source_net: Some(
                rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
            destination_net: Some(
                rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
        }],
    });

    let too_many_rules =
        Some(rpc::forge::NetworkSecurityGroupAttributes {
            stateful_egress: false,
            rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                    .into(),
                ipv6: false,
                src_port_start: Some(80),
                src_port_end: Some(80),
                dst_port_start: Some(80),
                dst_port_end: Some(80),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                priority: 9001,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
            }; (default_max_network_security_group_size()+1) as usize],
        });

    let duplicate_rule_ids =
        Some(rpc::forge::NetworkSecurityGroupAttributes {
            stateful_egress: false,
            rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                    .into(),
                ipv6: false,
                src_port_start: Some(80),
                src_port_end: Some(80),
                dst_port_start: Some(80),
                dst_port_end: Some(80),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                priority: 9001,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
            },rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                    .into(),
                ipv6: false,
                src_port_start: Some(80),
                src_port_end: Some(80),
                dst_port_start: Some(80),
                dst_port_end: Some(80),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                priority: 9001,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
            }],
        });

    let update_network_security_group_attributes =
        Some(rpc::forge::NetworkSecurityGroupAttributes {
            stateful_egress: false,
            rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                    .into(),
                ipv6: false,
                src_port_start: None,
                src_port_end: None,
                dst_port_start: Some(800),
                dst_port_end: Some(900),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionPermit.into(),
                priority: 9002,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "1.1.1.1/1".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "2.2.2.2/2".to_string(),
                    ),
                ),
            }],
        });

    let metadata = Some(rpc::forge::Metadata {
        name: "fixture_test_network_security_group_1".to_string(),
        description: "".to_string(),
        labels: vec![],
    });

    // Try to update the network security group with the wrong tenant org.  This should fail.
    let _ = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: id.to_string(),
                tenant_organization_id: "this_is_a_bad_org".to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: update_network_security_group_attributes.clone(),
                if_version_match: None,
            },
        ))
        .await
        .unwrap_err();

    // Now update the network security group again.  This time it should
    // fail because we are trying to add too many implicit rules
    let _ = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: id.to_string(),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: too_many_ports,
                if_version_match: None,
            },
        ))
        .await
        .unwrap_err();

    // One more update, and this time it should
    // fail because we are trying to add too many explicit rules
    let _ = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: id.to_string(),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: too_many_rules,
                if_version_match: None,
            },
        ))
        .await
        .unwrap_err();

    // One more update, and this time it should
    // fail because we are trying to add duplicate rule IDs
    // in the NSG.
    let _ = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: id.to_string(),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: duplicate_rule_ids,
                if_version_match: None,
            },
        ))
        .await
        .unwrap_err();

    // Now update the network security group again.  This time it should
    // pass because the tenant org is correct and we are adding a valid
    // amount of rules.
    let forge_network_security_group = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: id.to_string(),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: update_network_security_group_attributes.clone(),
                if_version_match: None,
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_group
        .unwrap();

    // Make sure we didn't somehow end up with a new id.
    assert_eq!(forge_network_security_group.id, id.to_string());

    // Check that we're on the second version.
    let next_version: ConfigVersion = forge_network_security_group.version.parse()?;
    assert_eq!(next_version.version_nr(), 2);

    // Verify that the attributes we sent in are the attributes we got back out.
    assert_eq!(
        forge_network_security_group.attributes,
        update_network_security_group_attributes
    );

    //Verify the metadata
    assert_eq!(forge_network_security_group.metadata, metadata);

    // Now update the network security group again but only if it's still on the first version.
    // This should fail.
    let _ = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: id.to_string(),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: update_network_security_group_attributes.clone(),
                if_version_match: Some(version.to_string()),
            },
        ))
        .await
        .unwrap_err();

    // Now update the network security group AGAIN but only if its on the second version.
    // This should pass.
    let forge_network_security_group = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: id.to_string(),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: metadata.clone(),
                network_security_group_attributes: update_network_security_group_attributes.clone(),
                if_version_match: Some(next_version.to_string()),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_group
        .unwrap();

    // Check that we're on the third version.
    let next_version: ConfigVersion = forge_network_security_group.version.parse()?;

    // Make sure we didn't somehow end up with a new id.
    assert_eq!(forge_network_security_group.id, id.to_string());

    assert_eq!(next_version.version_nr(), 3);
    // Verify that the attributes we sent in are the attributes we got back out.
    assert_eq!(
        forge_network_security_group.attributes,
        update_network_security_group_attributes
    );

    //Verify the metadata
    assert_eq!(forge_network_security_group.metadata, metadata);

    // Next, we'll retrieve the updated network security group
    // and make sure everything still matches and that we
    // didn't screw-up the DB update and lie to ourselves.
    let forge_network_security_groups = env
        .api
        .find_network_security_groups_by_ids(tonic::Request::new(
            rpc::forge::FindNetworkSecurityGroupsByIdsRequest {
                network_security_group_ids: vec![forge_network_security_group.id.to_string()],
                tenant_organization_id: Some(default_tenant_org.to_string()),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_groups;

    // We should have exactly one.
    assert_eq!(forge_network_security_groups.len(), 1);

    let network_security_group = forge_network_security_groups[0].clone();

    // The ID should be the one we started with.
    assert_eq!(network_security_group.id, id.to_string());

    // Verify that the attributes we sent in are the attributes we got back out.
    assert_eq!(
        network_security_group.attributes,
        update_network_security_group_attributes
    );

    //Verify the metadata
    assert_eq!(network_security_group.metadata, metadata);

    // Now update the network security group again, but use
    // the name of an existing type.  This should fail.
    let _ = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: id.to_string(),
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: Some(rpc::forge::Metadata {
                    name: existing_network_security_groups[1]
                        .metadata
                        .clone()
                        .unwrap()
                        .name,
                    description: "".to_string(),
                    labels: vec![],
                }),
                network_security_group_attributes: update_network_security_group_attributes.clone(),
                if_version_match: None,
            },
        ))
        .await
        .unwrap_err();

    Ok(())
}

#[crate::sqlx_test]
async fn tenant_interfaces_refresh_vpc_nsg_attachment_within_one_request(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_network::virtualization::VpcVirtualizationType;
    use model::instance::config::network::InstanceNetworkConfig;

    use crate::ethernet_virtualization::{ResolvedVpcNetworkConfig, tenant_network};
    use crate::tests::common::api_fixtures::instance::single_interface_network_config_with_vfs;
    use crate::tests::common::api_fixtures::tenant::create_fixture_tenant;

    let env = create_test_env(pool).await;
    let tenant = "vpc-nsg-render-refresh";
    create_fixture_tenant(&env, tenant).await?;
    let old_group_id = uuid::Uuid::new_v4().to_string();
    let replacement_group_id = uuid::Uuid::new_v4().to_string();
    for (id, name) in [
        (&old_group_id, "old policy"),
        (&replacement_group_id, "replacement policy"),
    ] {
        env.api
            .create_network_security_group(tonic::Request::new(
                rpc::forge::CreateNetworkSecurityGroupRequest {
                    id: Some(id.clone()),
                    tenant_organization_id: tenant.to_string(),
                    metadata: Some(rpc::forge::Metadata {
                        name: name.to_string(),
                        ..Default::default()
                    }),
                    network_security_group_attributes: Some(Default::default()),
                },
            ))
            .await?;
    }

    let vpc_id = VpcId::new();
    let segment_ids = env
        .create_vpc_and_tenant_segments_with_vpc_details(
            VpcCreationRequest::builder(tenant)
                .id(vpc_id)
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::EthernetVirtualizer)
                .metadata(Metadata::new_with_default_name())
                .rpc(),
            2,
        )
        .await;
    let mut setup = env.db_txn().await;
    let segments = db::network_segment::find_by(
        &mut setup,
        db::ObjectColumnFilter::List(db::network_segment::IdColumn, &segment_ids),
        Default::default(),
    )
    .await?
    .into_iter()
    .map(|segment| (segment.id, segment))
    .collect::<HashMap<_, _>>();
    setup.rollback().await?;

    // Rendering needs resolved interface addresses, but no managed-host lifecycle.
    let mut network: InstanceNetworkConfig =
        single_interface_network_config_with_vfs(segment_ids).try_into()?;
    for (iface, address) in network
        .interfaces
        .iter_mut()
        .zip(["192.0.4.10", "192.1.4.10"])
    {
        let segment = &segments[&iface
            .network_segment_id
            .expect("fixture interface has a segment")];
        let prefix = segment
            .prefixes
            .iter()
            .find(|prefix| prefix.prefix.is_ipv4())
            .expect("fixture segment has an IPv4 prefix");
        iface.ip_addrs.insert(prefix.id, address.parse()?);
        iface
            .interface_prefixes
            .insert(prefix.id, format!("{address}/32").parse()?);
        iface.vpc_id = Some(vpc_id);
    }
    let instance_id = InstanceId::new();
    let render = async |txn: &mut sqlx::PgConnection,
                        resolved_vpcs: &mut HashMap<VpcId, ResolvedVpcNetworkConfig>,
                        interface_index: usize| {
        let iface = &network.interfaces[interface_index];
        let segment = &segments[&iface
            .network_segment_id
            .expect("fixture interface has a segment")];
        tenant_network(
            txn,
            instance_id,
            iface,
            "nsg-refresh.example".to_string(),
            None,
            VpcVirtualizationType::EthernetVirtualizer,
            false,
            None,
            segment,
            env.api
                .runtime_config
                .vpc_peering_policy_on_existing
                .or(env.api.runtime_config.vpc_peering_policy),
            &None,
            env.api.runtime_config.fnn.as_ref(),
            None,
            resolved_vpcs,
        )
        .await
    };
    let update_vpc = |group_id: Option<&str>| {
        let mut request = VpcUpdateRequest::builder()
            .id(vpc_id)
            .metadata(Metadata::new_with_default_name())
            .rpc();
        request.network_security_group_id = group_id.map(str::to_string);
        tonic::Request::new(request)
    };

    for (scenario, initial_group_id) in [
        (
            "replace and delete the old group",
            Some(old_group_id.as_str()),
        ),
        ("attach a group to a VPC without one", None),
    ] {
        env.api.update_vpc(update_vpc(initial_group_id)).await?;
        let mut txn = env.db_txn().await;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(txn.as_mut())
            .await?;
        db::tenant_prefix_overlap::lock_config(&mut txn).await?;
        let mut resolved_vpcs = HashMap::new();
        let first = render(&mut txn, &mut resolved_vpcs, 0).await?;
        assert_eq!(
            first
                .network_security_group
                .as_ref()
                .map(|group| group.id.as_str()),
            initial_group_id,
            "{scenario}"
        );

        // NSG-only writes can commit while the renderer holds the routing lock.
        // Keep the read transaction and VPC cache alive across the API commits.
        tokio::time::timeout(
            Duration::from_secs(10),
            env.api.update_vpc(update_vpc(Some(&replacement_group_id))),
        )
        .await
        .expect("VPC NSG replacement must not wait for the rendering transaction")?;
        if let Some(id) = initial_group_id {
            tokio::time::timeout(
                Duration::from_secs(10),
                env.api.delete_network_security_group(tonic::Request::new(
                    rpc::forge::DeleteNetworkSecurityGroupRequest {
                        id: id.to_string(),
                        tenant_organization_id: tenant.to_string(),
                    },
                )),
            )
            .await
            .expect("the detached NSG must be deletable before the next interface renders")?;
        }

        let second = render(&mut txn, &mut resolved_vpcs, 1).await?;
        let group = second
            .network_security_group
            .expect("the next interface must receive the committed VPC policy");
        assert_eq!(group.id, replacement_group_id, "{scenario}");
        assert_eq!(
            group.source,
            i32::from(rpc::forge::NetworkSecurityGroupSource::NsgSourceVpc),
            "{scenario}"
        );
        txn.rollback().await?;
    }
    Ok(())
}

/// Verifies VPC NSG attachment and policy updates bypass overlap admission while
/// routing expansion remains rejected, keeping ACL policy independent of isolation.
#[crate::sqlx_test]
async fn tenant_prefix_overlap_allows_nsg_policy_but_rejects_routing_expansion(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Use an overlap-eligible FNN profile and enable the ordinary stateful-ACL gate.
    let mut config = get_config();
    config.tenant_prefix_overlap_enabled = true;
    config.default_tenant_routing_profile_type = "INTERNAL".to_string();
    config.network_security_group.stateful_acls_enabled = true;
    let fnn = FnnConfig {
        admin_vpc: None,
        common_internal_route_target: None,
        additional_route_target_imports: vec![],
        routing_profiles: HashMap::from([(
            "INTERNAL".to_string(),
            FnnRoutingProfileConfig {
                tenant_prefix_overlap_eligible: true,
                internal: Some(true),
                ..Default::default()
            },
        )]),
        use_vpc_vrf_loopback: false,
    };
    let env = create_test_env_with_overrides(
        pool,
        TestEnvOverrides::with_config(config).with_fnn_config(Some(fnn)),
    )
    .await;
    let tenant = "overlap-routing-policy";
    crate::tests::common::api_fixtures::tenant::create_fixture_tenant(&env, tenant).await?;

    // An active tenant interface makes both the VPC attachment and its policy observable.
    let nsg_id = uuid::Uuid::new_v4().to_string();
    env.api
        .create_network_security_group(tonic::Request::new(
            rpc::forge::CreateNetworkSecurityGroupRequest {
                id: Some(nsg_id.clone()),
                tenant_organization_id: tenant.to_string(),
                metadata: Some(rpc::forge::Metadata {
                    name: "overlap NSG".to_string(),
                    ..Default::default()
                }),
                network_security_group_attributes: Some(Default::default()),
            },
        ))
        .await?;
    let vpc_id = VpcId::new();
    let segment_id = env
        .create_vpc_and_tenant_segments_with_vpc_details(
            VpcCreationRequest::builder(tenant)
                .id(vpc_id)
                .network_virtualization_type(rpc::forge::VpcVirtualizationType::Fnn)
                .routing_profile_type("INTERNAL".to_string())
                .metadata(Metadata::new_with_default_name())
                .rpc(),
            1,
        )
        .await[0];
    let host = create_managed_host(&env).await;
    let _instance = host
        .instance_builer(&env)
        .tenant_org(tenant)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    // Combine a stateful NSG with a broad permit, both independent of route isolation.
    let vpc_update = || {
        VpcUpdateRequest::builder()
            .id(vpc_id)
            .metadata(Metadata::new_with_default_name())
            .network_security_group_id(nsg_id.clone())
            .rpc()
    };
    let permit = rpc::forge::NetworkSecurityGroupRuleAttributes {
        id: Some("permit-http".to_string()),
        direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress.into(),
        protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
        action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionPermit.into(),
        priority: 100,
        dst_port_start: Some(80),
        dst_port_end: Some(80),
        source_net: Some(
            rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                "0.0.0.0/0".to_string(),
            ),
        ),
        destination_net: Some(
            rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                "0.0.0.0/0".to_string(),
            ),
        ),
        ..Default::default()
    };
    let nsg_update = rpc::forge::UpdateNetworkSecurityGroupRequest {
        id: nsg_id.clone(),
        tenant_organization_id: tenant.to_string(),
        metadata: Some(rpc::forge::Metadata {
            name: "overlap NSG".to_string(),
            ..Default::default()
        }),
        network_security_group_attributes: Some(rpc::forge::NetworkSecurityGroupAttributes {
            stateful_egress: true,
            rules: vec![permit],
        }),
        if_version_match: None,
    };

    // Neither attachment nor NSG policy may wait on the route-overlap lock.
    let mut overlap_lock = env.db_txn().await;
    db::tenant_prefix_overlap::lock_checks(&mut overlap_lock).await?;
    tokio::time::timeout(
        Duration::from_secs(10),
        env.api.update_vpc(tonic::Request::new(vpc_update())),
    )
    .await
    .expect("NSG assignment must not wait for the overlap lock")?;
    let updated = tokio::time::timeout(
        Duration::from_secs(10),
        env.api
            .update_network_security_group(tonic::Request::new(nsg_update)),
    )
    .await
    .expect("NSG policy must not wait for the overlap lock")?
    .into_inner()
    .network_security_group
    .unwrap();
    overlap_lock.rollback().await?;
    let attributes = updated.attributes.as_ref().unwrap();
    assert!(attributes.stateful_egress);
    assert_eq!(attributes.rules.len(), 1);

    // Public find calls must confirm both writes actually committed rather than
    // trusting the successful mutation responses.
    let persisted_groups = env
        .api
        .find_network_security_groups_by_ids(tonic::Request::new(
            rpc::forge::FindNetworkSecurityGroupsByIdsRequest {
                network_security_group_ids: vec![nsg_id.clone()],
                tenant_organization_id: Some(tenant.to_string()),
            },
        ))
        .await?
        .into_inner()
        .network_security_groups;
    assert_eq!(persisted_groups, vec![updated]);
    let persisted_vpc = env
        .api
        .find_vpcs_by_ids(tonic::Request::new(rpc::forge::VpcsByIdsRequest {
            vpc_ids: vec![vpc_id],
        }))
        .await?
        .into_inner()
        .vpcs
        .pop()
        .expect("updated VPC must remain visible");
    assert_eq!(
        persisted_vpc
            .config
            .unwrap()
            .network_security_group_id
            .as_deref(),
        Some(nsg_id.as_str())
    );

    // The same VPC must still reject a route leak that weakens overlap isolation.
    let mut routing_expansion = vpc_update();
    routing_expansion.routing_profile_overrides = Some(rpc::forge::VpcRoutingProfileOverrides {
        leak_default_route_from_underlay: Some(true),
        ..Default::default()
    });
    let error = env
        .api
        .update_vpc(tonic::Request::new(routing_expansion))
        .await
        .expect_err("routing expansion must retain overlap admission");
    assert_eq!(error.code(), Code::FailedPrecondition);
    assert!(
        error.message().contains("not safe for tenant prefix reuse"),
        "{error}"
    );
    Ok(())
}

#[crate::sqlx_test]
async fn network_security_group_gate_off_concurrent_updates(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut config = get_config();
    config.tenant_prefix_overlap_enabled = false;
    config.network_security_group.stateful_acls_enabled = true;
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;
    let tenant = "concurrent-nsg-updates";
    crate::tests::common::api_fixtures::tenant::create_fixture_tenant(&env, tenant).await?;

    for (scenario, stateful_egress, match_version) in [
        ("unconditional metadata", false, false),
        ("unconditional expansion", true, false),
        ("explicit version", false, true),
    ] {
        let nsg = env
            .api
            .create_network_security_group(tonic::Request::new(
                rpc::forge::CreateNetworkSecurityGroupRequest {
                    id: Some(uuid::Uuid::new_v4().to_string()),
                    tenant_organization_id: tenant.to_string(),
                    metadata: Some(rpc::forge::Metadata {
                        name: scenario.to_string(),
                        ..Default::default()
                    }),
                    network_security_group_attributes: Some(Default::default()),
                },
            ))
            .await?
            .into_inner()
            .network_security_group
            .unwrap();
        let id = nsg.id.parse()?;
        let mut writer = env.db_txn().await;
        let writer_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(writer.as_mut())
            .await?;
        let old = db::network_security_group::find_by_ids(
            &mut writer,
            std::slice::from_ref(&id),
            None,
            true,
        )
        .await?
        .pop()
        .unwrap();
        let mut metadata = old.metadata.clone();
        metadata.description = "competing update".to_string();
        let competing = db::network_security_group::update(
            &mut writer,
            &id,
            &old.tenant_organization_id,
            &metadata,
            false,
            &[],
            old.version,
            None,
        )
        .await?;
        let mut overlap_blocker = env.db_txn().await;
        if !stateful_egress {
            db::tenant_prefix_overlap::lock_checks(&mut overlap_blocker).await?;
        }
        let request = rpc::forge::UpdateNetworkSecurityGroupRequest {
            id: nsg.id,
            tenant_organization_id: tenant.to_string(),
            metadata: Some(rpc::forge::Metadata {
                name: scenario.to_string(),
                description: "requested update".to_string(),
                ..Default::default()
            }),
            network_security_group_attributes: Some(rpc::forge::NetworkSecurityGroupAttributes {
                stateful_egress,
                rules: vec![],
            }),
            if_version_match: match_version.then_some(nsg.version),
        };
        let update = env
            .api
            .update_network_security_group(tonic::Request::new(request));
        let release = async {
            wait_for_blocked_query(&env.pool, writer_pid, "network_security_groups").await;
            writer.commit().await
        };
        let (result, released) = tokio::time::timeout(Duration::from_secs(40), async {
            tokio::join!(update, release)
        })
        .await?;
        released?;
        overlap_blocker.rollback().await?;
        let mut txn = env.db_txn().await;
        let persisted = db::network_security_group::find_by_ids(
            &mut txn,
            std::slice::from_ref(&id),
            None,
            false,
        )
        .await?
        .pop()
        .unwrap();
        txn.rollback().await?;
        if match_version {
            let error = result.expect_err(scenario);
            assert_eq!(
                error.code(),
                Code::FailedPrecondition,
                "{scenario}: {error}"
            );
            assert_eq!(persisted, competing, "{scenario}");
        } else {
            let returned = result?.into_inner().network_security_group.unwrap();
            assert_eq!(
                persisted.metadata.description, "requested update",
                "{scenario}"
            );
            assert_eq!(persisted.stateful_egress, stateful_egress, "{scenario}");
            assert_eq!(
                persisted.version.version_nr(),
                competing.version.version_nr() + 1,
                "{scenario}"
            );
            let expected: rpc::forge::NetworkSecurityGroup = persisted.try_into()?;
            assert_eq!(returned, expected, "{scenario}");
        }
    }
    Ok(())
}

/// Verifies an empty NSG filter ID produces an NSG-specific diagnostic so callers can
/// distinguish an invalid NSG selector from an invalid instance selector.
#[crate::sqlx_test]
async fn test_network_security_group_propagation_rejects_empty_nsg_id(pool: sqlx::PgPool) {
    // Create the API environment for request validation.
    let env = create_test_env(pool).await;
    let vpc_id = uuid!("2ff5ba26-da6a-11ef-9c48-5b78e547a5e7").to_string();

    // Submit an empty NSG ID with a valid VPC selector to reach NSG filter validation.
    let error = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: Some(rpc::forge::NetworkSecurityGroupIdList {
                    ids: vec![String::new()], // An empty element triggers the NSG parser error.
                }),
                vpc_ids: vec![vpc_id], // A valid selector passes the earlier VPC ID check.
                instance_ids: vec![],
            },
        ))
        .await
        .expect_err("an empty NSG filter ID must be rejected");

    // Verify that rejection identifies the invalid NSG rather than an instance.
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(error.message().starts_with("network security group ID "));
}

#[crate::sqlx_test]
async fn test_network_security_group_propagation_one_dpu(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    test_network_security_group_propagation_impl(pool, 1, 1).await
}

#[crate::sqlx_test]
async fn test_network_security_group_propagation_one_of_two_dpus(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    test_network_security_group_propagation_impl(pool, 2, 1).await
}

#[crate::sqlx_test]
async fn test_network_security_group_propagation_two_of_two_dpus(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    test_network_security_group_propagation_impl(pool, 2, 2).await
}

#[crate::sqlx_test]
async fn test_network_security_group_propagation_one_of_ten_dpus(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    test_network_security_group_propagation_impl(pool, 10, 1).await
}
#[crate::sqlx_test]
async fn test_network_security_group_propagation_five_of_ten_dpus(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    test_network_security_group_propagation_impl(pool, 10, 5).await
}
#[crate::sqlx_test]
async fn test_network_security_group_propagation_ten_of_ten_dpus(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    test_network_security_group_propagation_impl(pool, 10, 10).await
}

/// VPC propagation follows persisted interface ownership even when SLAAC has
/// no concrete row in `instance_addresses`.
#[crate::sqlx_test]
async fn test_vpc_network_security_group_propagation_includes_addressless_interface(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;
    populate_network_security_groups(env.api.clone()).await;

    let tenant_organization_id = "Tenant1";
    let network_security_group_id = "fd3ab096-d811-11ef-8fe9-7be4b2483448";
    let vpc_id = VpcId::new();
    let instance_id = InstanceId::new();
    let segment_ids = env
        .create_vpc_and_tenant_segments_with_vpc_details(
            VpcCreationRequest::builder(tenant_organization_id)
                .id(vpc_id)
                .metadata(Metadata::new_with_default_name())
                .network_security_group_id(network_security_group_id)
                .rpc(),
            1,
        )
        .await;
    let [segment_id] = segment_ids.as_slice() else {
        panic!("expected one tenant segment");
    };
    let segment_id = *segment_id;
    let managed_host = site_explorer::new_host(&env, ManagedHostConfig::default()).await?;
    env.api
        .allocate_instance(tonic::Request::new(rpc::forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(managed_host.host_snapshot.id)),
            config: Some(rpc::InstanceConfig {
                tenant: Some(default_tenant_config()),
                os: Some(default_os_config()),
                network: Some(single_interface_network_config(segment_id)),
                infiniband: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                nvlink: None,
                spxconfig: None,
                power_profile: None,
            }),
            instance_id: Some(instance_id),
            instance_type_id: None,
            metadata: Some(rpc::Metadata {
                name: "addressless-vpc-nsg-instance".to_string(),
                ..Default::default()
            }),
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }))
        .await?;

    // Model the missing normalized address row that matters for SLAAC while
    // retaining the resolved VPC and segment references written by allocation.
    let mut txn = env.db_txn().await;
    sqlx::query("DELETE FROM instance_addresses WHERE instance_id = $1")
        .bind(instance_id)
        .execute(txn.as_mut())
        .await?;
    txn.commit().await?;

    let propagation = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![],
            },
        ))
        .await?
        .into_inner();
    let [vpc_status] = propagation.vpcs.as_slice() else {
        panic!("expected one VPC propagation result");
    };
    assert_eq!(vpc_status.id, vpc_id.to_string());
    assert_eq!(
        vpc_status.status,
        rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusNone as i32,
    );
    assert_eq!(
        vpc_status.related_instance_ids,
        vec![instance_id.to_string()]
    );
    assert_eq!(
        vpc_status.unpropagated_instance_ids,
        vec![instance_id.to_string()],
    );

    Ok(())
}

async fn test_network_security_group_propagation_impl(
    pool: sqlx::PgPool,
    dpu_count: usize,
    mut instance_interface_count: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;

    populate_network_security_groups(env.api.clone()).await;

    // Provided by fixtures
    let default_tenant_org = "Tenant1";

    // Our known fixture network security group
    let good_network_security_group_id = "fd3ab096-d811-11ef-8fe9-7be4b2483448";

    let vpc_id: VpcId = uuid!("2ff5ba26-da6a-11ef-9c48-5b78e547a5e7").into();
    let instance_id: InstanceId = uuid!("46c555e0-da6a-11ef-b86d-db132142d068").into();

    let good_network_security_group = env
        .api
        .find_network_security_groups_by_ids(tonic::Request::new(
            rpc::forge::FindNetworkSecurityGroupsByIdsRequest {
                // Provided by fixtures
                network_security_group_ids: vec![good_network_security_group_id.to_string()],
                tenant_organization_id: None,
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_groups
        .pop()
        .unwrap();

    // Check propagation status before doing anything else,
    // but make a bad request.
    let err = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![],
                instance_ids: vec![],
            },
        ))
        .await
        .unwrap_err();

    assert_eq!(err.code(), Code::InvalidArgument);
    assert!(err.message().contains("at least one"));

    // Check propagation status again before doing anything else.
    // There should be no objects with any attached NSG
    // and no status should have been reported yet,
    // so there should be no results for any instance or VPC.
    // The results should be empty arrays.
    let prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![instance_id.to_string()],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![],
        instances: vec![],
    };

    assert_eq!(prop_status, expected_results);

    // Now create some objects with NSGs attached.

    let segment_ids = env
        .create_vpc_and_tenant_segments_with_vpc_details(
            VpcCreationRequest::builder(default_tenant_org)
                .id(vpc_id)
                .metadata(Metadata::new_with_default_name())
                .network_security_group_id(good_network_security_group_id)
                .rpc(),
            instance_interface_count,
        )
        .await;

    let mut dpus = Vec::with_capacity(dpu_count);
    for _ in 0..dpu_count {
        // default handles making the dpu unique
        dpus.push(DpuConfig::default());
    }
    let managed_host_config = ManagedHostConfig {
        dpus,
        ..ManagedHostConfig::default()
    };

    // Create a new managed host in the DB and get the snapshot.
    let mh = site_explorer::new_host(&env, managed_host_config)
        .await
        .unwrap();

    let device_maps = mh.host_snapshot.get_dpu_device_and_id_mappings().unwrap();
    let mut device_locators = Vec::default();
    for (device, device_count) in device_maps
        .1
        .iter()
        .map(|(device, id_list)| (device, id_list.len()))
    {
        for device_instance in 0..device_count {
            instance_interface_count -= 1;
            device_locators.push(DeviceLocator {
                device: device.clone(),
                device_instance,
            });
            if instance_interface_count == 0 {
                break;
            }
        }
        if instance_interface_count == 0 {
            break;
        }
    }
    // Create an Instance
    let _ = env
        .api
        .allocate_instance(tonic::Request::new(rpc::forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(mh.host_snapshot.id)),
            config: Some(rpc::InstanceConfig {
                tenant: Some(default_tenant_config()),
                os: Some(default_os_config()),
                network: Some(interface_network_config_with_devices(
                    &segment_ids,
                    &device_locators,
                )),
                infiniband: None,
                nvlink: None,
                spxconfig: None,
                network_security_group_id: Some(good_network_security_group_id.to_string()),
                dpu_extension_services: None,
                power_profile: None,
            }),
            instance_id: Some(instance_id),
            instance_type_id: None,
            metadata: Some(rpc::forge::Metadata {
                name: "newinstance".to_string(),
                description: "desc".to_string(),
                labels: vec![],
            }),
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }))
        .await
        .unwrap();

    let prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![instance_id.to_string()],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    // No status should have been reported yet, so we
    // should see the instance as having no propagation.
    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![],
        instances: vec![rpc::forge::NetworkSecurityGroupPropagationObjectStatus {
            id: instance_id.to_string(),
            status: rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusNone.into(),
            details: None,
            related_instance_ids: vec![instance_id.to_string()],
            unpropagated_instance_ids: vec![instance_id.to_string()],
        }],
    };

    assert_eq!(prop_status, expected_results);

    // peek into the db to get the internal id.  note that the state machine has not processed the instance yet
    // so getting the network via the api will not work.
    let instance = db::instance::find_by_id(&pool, instance_id)
        .await
        .unwrap()
        .unwrap();

    let internal_interface_ids: Vec<_> = instance
        .config
        .network
        .interfaces
        .iter()
        .map(|i| i.internal_uuid.into())
        .collect();

    // Now make a call to report status.
    tracing::info!("updating network obs");
    for (internal_id, dpu_machine_id) in internal_interface_ids
        .iter()
        .zip(mh.dpu_snapshots.iter().map(|s| s.id))
    {
        update_network_status_observation(
            &env,
            &instance_id,
            good_network_security_group_id,
            &good_network_security_group.version,
            &dpu_machine_id,
            rpc::forge::NetworkSecurityGroupSource::NsgSourceInstance,
            internal_id,
        )
        .await;
    }
    // Now that DPU status has been reported,
    // check propagation status again.
    let prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![instance_id.to_string()],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    // Up to now, the VPC and instance both have an NSG configured.
    // The instance should take precedence, so we should only see
    // that in the list, and the VPC has no children who need propagation.
    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![],
        instances: vec![rpc::forge::NetworkSecurityGroupPropagationObjectStatus {
            id: instance_id.to_string(),
            status: rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusFull.into(),
            details: None,
            related_instance_ids: vec![instance_id.to_string()],
            unpropagated_instance_ids: vec![],
        }],
    };

    assert_eq!(prop_status, expected_results);

    // Now update the instance to remove the NSG attachment
    let instance = env
        .api
        .update_instance_config(tonic::Request::new(
            rpc::forge::InstanceConfigUpdateRequest {
                if_version_match: None,
                config: Some(rpc::InstanceConfig {
                    tenant: Some(default_tenant_config()),
                    os: Some(default_os_config()),
                    network: Some(interface_network_config_with_devices(
                        &segment_ids,
                        &device_locators,
                    )),
                    infiniband: None,
                    nvlink: None,
                    spxconfig: None,
                    network_security_group_id: None,
                    dpu_extension_services: None,
                    power_profile: None,
                }),
                instance_id: Some(instance_id),
                metadata: Some(rpc::forge::Metadata {
                    name: "newinstance".to_string(),
                    description: "desc".to_string(),
                    labels: vec![],
                }),
            },
        ))
        .await
        .unwrap()
        .into_inner();

    // Confirm that the security ID has been removed from the instance.
    assert_eq!(instance.config.unwrap().network_security_group_id, None);

    // Now check status again and we should see the VPC reported with
    // no propagation
    let prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![rpc::forge::NetworkSecurityGroupPropagationObjectStatus {
            id: vpc_id.to_string(),
            status: rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusNone.into(),
            details: None,
            related_instance_ids: vec![instance_id.to_string()],
            unpropagated_instance_ids: vec![instance_id.to_string()],
        }],
        instances: vec![],
    };

    assert_eq!(prop_status, expected_results);

    // Now send an observation update to make it look like
    // the DPU updated and has the NSG with the VPC source
    for (internal_id, dpu_machine_id) in internal_interface_ids
        .iter()
        .zip(mh.dpu_snapshots.iter().map(|s| s.id))
    {
        update_network_status_observation(
            &env,
            &instance_id,
            good_network_security_group_id,
            &good_network_security_group.version,
            &dpu_machine_id,
            rpc::forge::NetworkSecurityGroupSource::NsgSourceVpc,
            internal_id,
        )
        .await;
    }

    // Now check status again, and we should see the VPC with full propagation.
    let prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![rpc::forge::NetworkSecurityGroupPropagationObjectStatus {
            id: vpc_id.to_string(),
            status: rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusFull.into(),
            details: None,
            related_instance_ids: vec![instance_id.to_string()],
            unpropagated_instance_ids: vec![],
        }],
        instances: vec![],
    };

    assert_eq!(prop_status, expected_results);

    // Now add another machine and instance with no NSG
    // attached for the same VPC.
    let mh2 = site_explorer::new_host(&env, ManagedHostConfig::default())
        .await
        .unwrap();

    let instance_id2: InstanceId = uuid!("16faf95e-dcb9-11ef-96b1-d3941046d310").into();
    // Create an Instance
    let _ = env
        .api
        .allocate_instance(tonic::Request::new(rpc::forge::InstanceAllocationRequest {
            machine_id: Some(stable_host_id(mh2.host_snapshot.id)),
            config: Some(rpc::InstanceConfig {
                tenant: Some(default_tenant_config()),
                os: Some(default_os_config()),
                network: Some(single_interface_network_config(
                    *segment_ids.first().unwrap(),
                )),
                infiniband: None,
                nvlink: None,
                spxconfig: None,
                network_security_group_id: None,
                dpu_extension_services: None,
                power_profile: None,
            }),
            instance_id: Some(instance_id2),
            instance_type_id: None,
            metadata: Some(rpc::forge::Metadata {
                name: "newinstance2".to_string(),
                description: "desc2".to_string(),
                labels: vec![],
            }),
            allow_unhealthy_machine: false,
            external_validation_request_id: None,
        }))
        .await
        .unwrap();

    // peek into the db to get the internal id.  note that the state machine has not processed the instance yet
    // so getting the network via the api will not work.
    let instance = db::instance::find_by_id(&pool, instance_id2)
        .await
        .unwrap()
        .unwrap();

    let internal_interface_ids2: Vec<_> = instance
        .config
        .network
        .interfaces
        .iter()
        .map(|i| i.internal_uuid.into())
        .collect();

    // Now check status again and we should see the VPC with partial propagation
    let mut prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    let mut both_instances_sorted = vec![instance_id.to_string(), instance_id2.to_string()];
    both_instances_sorted.sort();

    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![rpc::forge::NetworkSecurityGroupPropagationObjectStatus {
            id: vpc_id.to_string(),
            status: rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusPartial.into(),
            details: None,
            related_instance_ids: both_instances_sorted.clone(),
            unpropagated_instance_ids: vec![instance_id2.to_string()],
        }],
        instances: vec![],
    };

    prop_status.vpcs[0].related_instance_ids.sort();
    prop_status.vpcs[0].unpropagated_instance_ids.sort();

    assert_eq!(prop_status, expected_results);

    // Now send an observation update to make it look like
    // the DPU of the other instance updated and has the NSG
    // with the VPC source.
    for (internal_id, dpu_machine_id) in internal_interface_ids2
        .iter()
        .zip(mh2.dpu_snapshots.iter().map(|s| s.id))
    {
        update_network_status_observation(
            &env,
            &instance_id2,
            good_network_security_group_id,
            &good_network_security_group.version,
            &dpu_machine_id,
            rpc::forge::NetworkSecurityGroupSource::NsgSourceVpc,
            internal_id,
        )
        .await;
    }

    // Now check status again and we should see the VPC with full propagation again.
    let mut prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    prop_status.vpcs[0].related_instance_ids.sort();
    prop_status.vpcs[0].unpropagated_instance_ids.sort();

    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![rpc::forge::NetworkSecurityGroupPropagationObjectStatus {
            id: vpc_id.to_string(),
            status: rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusFull.into(),
            details: None,
            related_instance_ids: both_instances_sorted.clone(),
            unpropagated_instance_ids: vec![],
        }],
        instances: vec![],
    };

    assert_eq!(prop_status, expected_results);

    // Now we update the NSG itself, and this should send everything
    // back into an unpropagated state.

    let nsg_version = env
        .api
        .update_network_security_group(tonic::Request::new(
            rpc::forge::UpdateNetworkSecurityGroupRequest {
                id: good_network_security_group_id.to_string(),
                if_version_match: None,
                tenant_organization_id: default_tenant_org.to_string(),
                metadata: Some(rpc::forge::Metadata {
                    name: "irrelevant".to_string(),
                    description: String::new(),
                    labels: vec![],
                }),
                network_security_group_attributes: Some(
                    rpc::forge::NetworkSecurityGroupAttributes {
                        stateful_egress: false,
                        rules: vec![rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                    .into(),
                ipv6: false,
                src_port_start: None,
                src_port_end: None,
                dst_port_start: Some(800),
                dst_port_end: Some(900),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionPermit.into(),
                priority: 9002,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "1.1.1.1/1".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "2.2.2.2/2".to_string(),
                    ),
                ),
            }],
                    },
                ),
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .network_security_group
        .unwrap()
        .version;

    // Now check status again and we should see the VPC with no propagation again.
    let mut prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    prop_status.vpcs[0].related_instance_ids.sort();
    prop_status.vpcs[0].unpropagated_instance_ids.sort();

    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![rpc::forge::NetworkSecurityGroupPropagationObjectStatus {
            id: vpc_id.to_string(),
            status: rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusNone.into(),
            details: None,
            related_instance_ids: both_instances_sorted.clone(),
            unpropagated_instance_ids: both_instances_sorted.clone(),
        }],
        instances: vec![],
    };

    assert_eq!(prop_status, expected_results);

    // Now another observation with the new version.
    for (internal_id, dpu_machine_id) in internal_interface_ids
        .iter()
        .zip(mh.dpu_snapshots.iter().map(|s| s.id))
    {
        update_network_status_observation(
            &env,
            &instance_id,
            good_network_security_group_id,
            &nsg_version,
            &dpu_machine_id,
            rpc::forge::NetworkSecurityGroupSource::NsgSourceVpc,
            internal_id,
        )
        .await;
    }

    // Now check status again and we should see the VPC with partial propagation again.
    let mut prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    prop_status.vpcs[0].related_instance_ids.sort();
    prop_status.vpcs[0].unpropagated_instance_ids.sort();

    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![rpc::forge::NetworkSecurityGroupPropagationObjectStatus {
            id: vpc_id.to_string(),
            status: rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusPartial.into(),
            details: None,
            related_instance_ids: both_instances_sorted.clone(),
            unpropagated_instance_ids: vec![instance_id2.to_string()],
        }],
        instances: vec![],
    };

    assert_eq!(prop_status, expected_results);

    // Now send an observation update for the second instance
    for (internal_id, dpu_machine_id) in internal_interface_ids2
        .iter()
        .zip(mh2.dpu_snapshots.iter().map(|s| s.id))
    {
        update_network_status_observation(
            &env,
            &instance_id2,
            good_network_security_group_id,
            &nsg_version,
            &dpu_machine_id,
            rpc::forge::NetworkSecurityGroupSource::NsgSourceVpc,
            internal_id,
        )
        .await;
    }

    // Now check status again and we should see the VPC with full propagation.
    let mut prop_status = env
        .api
        .get_network_security_group_propagation_status(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupPropagationStatusRequest {
                network_security_group_ids: None,
                vpc_ids: vec![vpc_id.to_string()],
                instance_ids: vec![],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    prop_status.vpcs[0].related_instance_ids.sort();
    prop_status.vpcs[0].unpropagated_instance_ids.sort();

    let expected_results = rpc::forge::GetNetworkSecurityGroupPropagationStatusResponse {
        vpcs: vec![rpc::forge::NetworkSecurityGroupPropagationObjectStatus {
            id: vpc_id.to_string(),
            status: rpc::forge::NetworkSecurityGroupPropagationStatus::NsgPropStatusFull.into(),
            details: None,
            related_instance_ids: both_instances_sorted.clone(),
            unpropagated_instance_ids: vec![],
        }],
        instances: vec![],
    };

    assert_eq!(prop_status, expected_results);

    Ok(())
}

/// Returns each active VPC and instance attachment once when both lists contain
/// multiple objects, preventing join multiplication from inflating caller selectors.
#[crate::sqlx_test]
async fn test_network_security_group_get_attachments(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool).await;

    populate_network_security_groups(env.api.clone()).await;

    // Provided by fixtures
    let default_tenant_org = "Tenant1";

    // Our known fixture network security group
    let good_network_security_group_id = "fd3ab096-d811-11ef-8fe9-7be4b2483448";

    let vpc_id: VpcId = uuid!("2ff5ba26-da6a-11ef-9c48-5b78e547a5e7").into();

    // Check attachments before doing anything else.
    // There should be no objects with any attached NSG.
    let prop_status = env
        .api
        .get_network_security_group_attachments(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupAttachmentsRequest {
                network_security_group_ids: vec![good_network_security_group_id.to_string()],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    let expected_results = rpc::forge::GetNetworkSecurityGroupAttachmentsResponse {
        attachments: vec![rpc::forge::NetworkSecurityGroupAttachments {
            network_security_group_id: good_network_security_group_id.to_string(),
            vpc_ids: vec![],
            instance_ids: vec![],
        }],
    };

    assert_eq!(prop_status, expected_results);

    // Now create some objects with NSGs attached.

    // Create a VPC
    let segment_id = env
        .create_vpc_and_tenant_segment_with_vpc_details(
            VpcCreationRequest::builder(default_tenant_org)
                .id(vpc_id)
                .metadata(Metadata {
                    name: "test vpc 1".to_string(),
                    ..Default::default()
                })
                .network_security_group_id(good_network_security_group_id)
                .rpc(),
        )
        .await;

    // Create a new managed host in the DB and get the snapshot.
    let mh = site_explorer::new_host(&env, ManagedHostConfig::default())
        .await
        .unwrap();

    let test_managed_host =
        TestManagedHost::from_rpc_machine(&mh.host_snapshot.clone().into(), env.api.clone());
    // Create an Instance
    let instance = test_managed_host
        .instance_builer(&env)
        .config(rpc::InstanceConfig {
            tenant: Some(default_tenant_config()),
            os: Some(default_os_config()),
            network: Some(single_interface_network_config(segment_id)),
            infiniband: None,
            nvlink: None,
            spxconfig: None,
            network_security_group_id: Some(good_network_security_group_id.to_string()),
            dpu_extension_services: None,
            power_profile: None,
        })
        .build()
        .await;

    // Retain the first pair while adding a second direct attachment of each type.
    let second_vpc_id: VpcId = uuid!("3ff5ba26-da6a-11ef-9c48-5b78e547a5e7").into();
    env.api
        .create_vpc(tonic::Request::new(
            VpcCreationRequest::builder(default_tenant_org)
                .id(second_vpc_id)
                .metadata(Metadata {
                    name: "test vpc 2".to_string(),
                    ..Default::default()
                })
                .network_security_group_id(good_network_security_group_id)
                .rpc(),
        ))
        .await
        .expect("create second attached VPC");

    // Use ordinary boot and network configuration for the second direct instance attachment.
    let second_managed_host = create_managed_host(&env).await;
    let second_instance = second_managed_host
        .instance_builer(&env)
        .config(rpc::InstanceConfig {
            tenant: Some(default_tenant_config()),
            os: Some(default_os_config()),
            network: Some(single_interface_network_config(segment_id)),
            // Keep this instance directly attached so both ID lists can multiply.
            network_security_group_id: Some(good_network_security_group_id.to_string()),
            ..Default::default()
        })
        .build()
        .await;

    // Check attachments after both object types have multiple direct attachments.
    let mut prop_status = env
        .api
        .get_network_security_group_attachments(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupAttachmentsRequest {
                network_security_group_ids: vec![good_network_security_group_id.to_string()],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    let mut expected_results = rpc::forge::GetNetworkSecurityGroupAttachmentsResponse {
        attachments: vec![rpc::forge::NetworkSecurityGroupAttachments {
            network_security_group_id: good_network_security_group_id.to_string(),
            vpc_ids: vec![vpc_id.to_string(), second_vpc_id.to_string()],
            instance_ids: vec![instance.id.to_string(), second_instance.id.to_string()],
        }],
    };

    // Check exact ID multiplicity without requiring an aggregate order.
    for response in [&mut prop_status, &mut expected_results] {
        response.attachments[0].vpc_ids.sort();
        response.attachments[0].instance_ids.sort();
    }
    assert_eq!(prop_status, expected_results);

    // Delete the instances and wait for them to be fully gone
    test_managed_host.delete_instance(&env, instance.id).await;
    second_managed_host
        .delete_instance(&env, second_instance.id)
        .await;

    // Delete the VPCs
    env.api
        .delete_vpc(tonic::Request::new(rpc::forge::VpcDeletionRequest {
            id: Some(vpc_id),
        }))
        .await
        .unwrap();

    env.api
        .delete_vpc(tonic::Request::new(rpc::forge::VpcDeletionRequest {
            id: Some(second_vpc_id),
        }))
        .await
        .expect("delete second attached VPC");

    // Check attachments.  We should see none again.
    let prop_status = env
        .api
        .get_network_security_group_attachments(tonic::Request::new(
            rpc::forge::GetNetworkSecurityGroupAttachmentsRequest {
                network_security_group_ids: vec![good_network_security_group_id.to_string()],
            },
        ))
        .await
        .unwrap()
        .into_inner();

    let expected_results = rpc::forge::GetNetworkSecurityGroupAttachmentsResponse {
        attachments: vec![rpc::forge::NetworkSecurityGroupAttachments {
            network_security_group_id: good_network_security_group_id.to_string(),
            vpc_ids: vec![],
            instance_ids: vec![],
        }],
    };

    assert_eq!(prop_status, expected_results);

    Ok(())
}
