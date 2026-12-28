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

//use crate::tests::common;
//use crate::tests::common::api_fixtures::TestEnvOverrides;
use ::rpc::forge as rpc;
use carbide_uuid::rack::RackId;
use config_version::ConfigVersion;
use rpc::TenantState;
use rpc::forge_server::Forge;
use rpc::set_nv_link_logical_partition_multicast_groups_limit_request::Scope;

use crate::tests::common::api_fixtures::create_test_env;
use crate::tests::common::api_fixtures::nvl_logical_partition::{
    NvlLogicalPartitionFixture, create_nvl_logical_partition,
};

#[crate::sqlx_test]

async fn test_find_nvl_logical_partition_ids(pool: sqlx::PgPool) {
    let env = create_test_env(pool.clone()).await;

    for i in 0..6 {
        let NvlLogicalPartitionFixture {
            id: _id,
            logical_partition: _partition,
        } = create_nvl_logical_partition(&env, format!("partition_{i}")).await;
    }

    // test getting all ids
    let request_all = tonic::Request::new(rpc::NvLinkLogicalPartitionSearchFilter { name: None });

    let ids_all = env
        .api
        .find_nv_link_logical_partition_ids(request_all)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.partition_ids.len(), 6);

    // test getting ids based on name
    let request_name = tonic::Request::new(rpc::NvLinkLogicalPartitionSearchFilter {
        name: Some("partition_5".to_string()),
    });

    let ids_name = env
        .api
        .find_nv_link_logical_partition_ids(request_name)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_name.partition_ids.len(), 1);
}

#[crate::sqlx_test]
async fn test_find_nvl_logical_partitions_by_ids(pool: sqlx::PgPool) {
    let env = create_test_env(pool.clone()).await;

    let mut partition3 = rpc::NvLinkLogicalPartition::default();
    for i in 0..6 {
        let NvlLogicalPartitionFixture {
            id: _id,
            logical_partition: partition,
        } = create_nvl_logical_partition(&env, format!("partition_{i}")).await;
        if i == 3 {
            partition3 = partition;
        }
    }

    let request_ids = tonic::Request::new(rpc::NvLinkLogicalPartitionSearchFilter {
        name: Some("partition_3".to_string()),
    });

    let ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_list.partition_ids.len(), 1);

    let request_partitions = tonic::Request::new(rpc::NvLinkLogicalPartitionsByIdsRequest {
        partition_ids: ids_list.partition_ids,
        include_history: false,
    });

    let partition_list = env
        .api
        .find_nv_link_logical_partitions_by_ids(request_partitions)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(partition_list.partitions.len(), 1);

    let clone3 = partition_list.partitions[0].clone();
    assert_eq!(partition3.id, clone3.id);
    assert_eq!(
        partition3.config.unwrap().metadata.unwrap().name,
        clone3.config.unwrap().metadata.unwrap().name
    );
    let status = clone3.status.unwrap();
    assert_eq!(
        TenantState::try_from(status.state).unwrap(),
        TenantState::Ready
    );
}

#[crate::sqlx_test]
async fn test_delete_nvl_logical_partitions_by_ids(pool: sqlx::PgPool) {
    let env = create_test_env(pool.clone()).await;

    let NvlLogicalPartitionFixture {
        id,
        logical_partition: partition,
    } = create_nvl_logical_partition(&env, "partition3".to_string()).await;

    let request_ids = tonic::Request::new(rpc::NvLinkLogicalPartitionSearchFilter {
        // name: Some("partition3".to_string()),
        name: None,
    });

    let ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_list.partition_ids.len(), 1);

    env.api
        .delete_nv_link_logical_partition(tonic::Request::new(
            rpc::NvLinkLogicalPartitionDeletionRequest { id: Some(id) },
        ))
        .await
        .expect("expect deletion to succeed");

    let request_partitions = tonic::Request::new(rpc::NvLinkLogicalPartitionsByIdsRequest {
        partition_ids: ids_list.partition_ids,
        include_history: false,
    });

    let partition_list = env
        .api
        .find_nv_link_logical_partitions_by_ids(request_partitions)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(partition_list.partitions.len(), 1);

    let clone3 = partition_list.partitions[0].clone();
    assert_eq!(id, clone3.id.unwrap());
    assert_eq!(
        partition.config.unwrap().metadata.unwrap().name,
        clone3.config.unwrap().metadata.unwrap().name
    );
    let status = clone3.status.unwrap();
    assert_eq!(
        TenantState::try_from(status.state).unwrap(),
        TenantState::Terminating
    );
}

#[crate::sqlx_test]
async fn test_update_nvl_logical_partition(pool: sqlx::PgPool) {
    let env = create_test_env(pool.clone()).await;

    let NvlLogicalPartitionFixture {
        id,
        logical_partition: _partition,
    } = create_nvl_logical_partition(&env, "partition3".to_string()).await;

    let request_ids = tonic::Request::new(rpc::NvLinkLogicalPartitionSearchFilter { name: None });

    let ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_list.partition_ids.len(), 1);

    let request_partitions = tonic::Request::new(rpc::NvLinkLogicalPartitionsByIdsRequest {
        partition_ids: ids_list.partition_ids,
        include_history: false,
    });
    let partition_list = env
        .api
        .find_nv_link_logical_partitions_by_ids(request_partitions)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(partition_list.partitions.len(), 1);

    let partition = partition_list.partitions[0].clone();
    let old_version: ConfigVersion = partition.config_version.parse().unwrap();

    let metadata = partition.config.clone().unwrap().metadata.unwrap();
    assert_eq!(
        metadata.labels,
        [rpc::Label {
            key: "team".to_string(),
            value: Some("compute".to_string())
        }]
    );
    let replacement = rpc::Label {
        key: "reserved".to_string(),
        value: None,
    };
    let config = rpc::NvLinkLogicalPartitionConfig {
        metadata: Some(rpc::Metadata {
            name: "new_partition3".to_string(),
            labels: vec![replacement.clone()],
            ..metadata
        }),
        ..partition.config.unwrap()
    };
    env.api
        .update_nv_link_logical_partition(tonic::Request::new(
            rpc::NvLinkLogicalPartitionUpdateRequest {
                id: Some(id),
                config: Some(config),
                if_version_match: None,
            },
        ))
        .await
        .expect("expect update to succeed");

    let request_ids = tonic::Request::new(rpc::NvLinkLogicalPartitionSearchFilter { name: None });
    let ids_list = env
        .api
        .find_nv_link_logical_partition_ids(request_ids)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_list.partition_ids.len(), 1);

    let request_partitions = tonic::Request::new(rpc::NvLinkLogicalPartitionsByIdsRequest {
        partition_ids: ids_list.partition_ids,
        include_history: false,
    });

    let partition_list = env
        .api
        .find_nv_link_logical_partitions_by_ids(request_partitions)
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(partition_list.partitions.len(), 1);

    let clone3 = partition_list.partitions[0].clone();
    assert_eq!(id, clone3.id.unwrap());
    let new_version: ConfigVersion = clone3.config_version.parse().unwrap();
    assert_eq!(new_version.version_nr(), old_version.version_nr() + 1);
    let metadata = clone3.config.unwrap().metadata.unwrap();
    assert_eq!(metadata.name, "new_partition3");
    assert_eq!(metadata.labels, [replacement]);
}

/// Creates a rack record and an NMX-C endpoint for a chassis, so both are known
/// scopes for a multicast groups limit.
async fn create_known_rack_and_chassis(pool: &sqlx::PgPool, rack_id: &RackId, serial: &str) {
    let mut txn = pool.begin().await.unwrap();
    db::rack::create(
        &mut txn,
        rack_id,
        None,
        &model::rack::RackConfig::default(),
        None,
    )
    .await
    .unwrap();
    db::nvlink_nmxc_endpoints::create(&mut txn, serial, "https://192.0.2.10:9370")
        .await
        .unwrap();
    txn.commit().await.unwrap();
}

/// A logical partition's admin limits, as (rack, limit) and (chassis, limit) lists.
type AdminLimits = (Vec<(String, u32)>, Vec<(String, u32)>);

fn admin_limits(partition: &rpc::NvLinkLogicalPartition) -> AdminLimits {
    (
        partition
            .rack_multicast_groups_limits
            .iter()
            .map(|entry| {
                (
                    entry.rack_id.as_ref().unwrap().to_string(),
                    entry.multicast_groups_limit,
                )
            })
            .collect(),
        partition
            .chassis_multicast_groups_limits
            .iter()
            .map(|entry| (entry.chassis_serial.clone(), entry.multicast_groups_limit))
            .collect(),
    )
}

/// Admin multicast groups limits are validated, stored per rack or chassis,
/// returned, and cleared when unset. Setting one needs a known rack or chassis;
/// clearing one doesn't. A missing scope or logical partition is refused.
#[crate::sqlx_test]
async fn test_set_nvl_logical_partition_multicast_groups_limit(pool: sqlx::PgPool) {
    let env = create_test_env(pool.clone()).await;
    let NvlLogicalPartitionFixture { id, .. } =
        create_nvl_logical_partition(&env, "rack-tenant".to_string()).await;
    let unknown_partition: carbide_uuid::nvlink::NvLinkLogicalPartitionId =
        uuid::Uuid::new_v4().into();
    let rack_id: RackId = "rack-01".parse().unwrap();
    create_known_rack_and_chassis(&pool, &rack_id, "1821220000001").await;
    let rack = |name: &str| Some(Scope::RackId(name.parse().unwrap()));
    let chassis = |serial: &str| Some(Scope::ChassisSerial(serial.to_string()));
    let limits = |racks: &[(&str, u32)], chassis: &[(&str, u32)]| -> AdminLimits {
        let pairs = |entries: &[(&str, u32)]| {
            entries
                .iter()
                .map(|(key, limit)| (key.to_string(), *limit))
                .collect()
        };
        (pairs(racks), pairs(chassis))
    };
    let both = limits(&[("rack-01", 1020)], &[("1821220000001", 256)]);

    for (scenario, partition_id, scope, limit, expect) in [
        (
            "set a rack",
            id,
            rack("rack-01"),
            Some(1020),
            Ok(limits(&[("rack-01", 1020)], &[])),
        ),
        (
            "set a chassis",
            id,
            chassis("1821220000001"),
            Some(256),
            Ok(both.clone()),
        ),
        (
            "not a multiple of 4",
            id,
            rack("rack-01"),
            Some(1022),
            Err(tonic::Code::InvalidArgument),
        ),
        (
            "above the domain budget",
            id,
            rack("rack-01"),
            Some(1028),
            Err(tonic::Code::InvalidArgument),
        ),
        (
            "no scope",
            id,
            None,
            Some(56),
            Err(tonic::Code::InvalidArgument),
        ),
        (
            "blank rack ID",
            id,
            rack(" "),
            Some(56),
            Err(tonic::Code::InvalidArgument),
        ),
        (
            "empty chassis serial",
            id,
            chassis(" "),
            Some(56),
            Err(tonic::Code::InvalidArgument),
        ),
        (
            "unknown rack",
            id,
            rack("rack-missing"),
            Some(56),
            Err(tonic::Code::NotFound),
        ),
        (
            "unknown chassis",
            id,
            chassis("missing"),
            Some(56),
            Err(tonic::Code::NotFound),
        ),
        (
            "clearing doesn't need the rack to exist",
            id,
            rack("rack-missing"),
            None,
            Ok(both.clone()),
        ),
        (
            "unknown logical partition",
            unknown_partition,
            rack("rack-01"),
            Some(56),
            Err(tonic::Code::NotFound),
        ),
        (
            "unset clears it",
            id,
            rack("rack-01"),
            None,
            Ok(limits(&[], &[("1821220000001", 256)])),
        ),
    ] {
        let result = env
            .api
            .set_nv_link_logical_partition_multicast_groups_limit(tonic::Request::new(
                rpc::SetNvLinkLogicalPartitionMulticastGroupsLimitRequest {
                    id: Some(partition_id),
                    multicast_groups_limit: limit,
                    scope,
                },
            ))
            .await
            .map(|response| admin_limits(&response.into_inner()))
            .map_err(|status| status.code());
        assert_eq!(result, expect, "{scenario}");
    }
}

/// A tenant's metadata update, the path the REST API uses, can't change the admin
/// multicast groups limits.
#[crate::sqlx_test]
async fn test_update_nvl_logical_partition_keeps_admin_multicast_groups_limit(pool: sqlx::PgPool) {
    let env = create_test_env(pool.clone()).await;
    let NvlLogicalPartitionFixture { id, .. } =
        create_nvl_logical_partition(&env, "rack-tenant".to_string()).await;
    let rack_id: RackId = "rack-01".parse().unwrap();
    create_known_rack_and_chassis(&pool, &rack_id, "1821220000001").await;
    env.api
        .set_nv_link_logical_partition_multicast_groups_limit(tonic::Request::new(
            rpc::SetNvLinkLogicalPartitionMulticastGroupsLimitRequest {
                id: Some(id),
                multicast_groups_limit: Some(1020),
                scope: Some(Scope::RackId(rack_id)),
            },
        ))
        .await
        .expect("set the admin limit");

    let find = || async {
        env.api
            .find_nv_link_logical_partitions_by_ids(tonic::Request::new(
                rpc::NvLinkLogicalPartitionsByIdsRequest {
                    partition_ids: vec![id],
                    include_history: false,
                },
            ))
            .await
            .expect("find")
            .into_inner()
            .partitions
            .remove(0)
    };
    let mut config = find().await.config.expect("config");
    config.metadata.as_mut().expect("metadata").name = "renamed".to_string();
    env.api
        .update_nv_link_logical_partition(tonic::Request::new(
            rpc::NvLinkLogicalPartitionUpdateRequest {
                id: Some(id),
                config: Some(config),
                if_version_match: None,
            },
        ))
        .await
        .expect("tenant update");

    let partition = find().await;
    assert_eq!(
        partition
            .config
            .as_ref()
            .unwrap()
            .metadata
            .as_ref()
            .unwrap()
            .name,
        "renamed",
        "the update applied"
    );
    assert_eq!(
        admin_limits(&partition),
        (vec![("rack-01".to_string(), 1020)], vec![])
    );
}

/// The GPU-count multicast scaling opt-in from #9925 is no longer honored, so create
/// and update reject a request that sets it instead of ignoring it. Unset or false is
/// accepted, as older clients send.
#[crate::sqlx_test]
async fn test_scale_multicast_with_gpu_count_is_rejected(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let NvlLogicalPartitionFixture { id, .. } =
        create_nvl_logical_partition(&env, "scaled".to_string()).await;
    let config = |name: String, scale: Option<bool>| rpc::NvLinkLogicalPartitionConfig {
        metadata: Some(rpc::Metadata {
            name,
            ..Default::default()
        }),
        tenant_organization_id: "example".to_string(),
        scale_multicast_with_gpu_count: scale,
    };

    for (scale, expect) in [
        (Some(true), Err(tonic::Code::InvalidArgument)),
        (Some(false), Ok(())),
        (None, Ok(())),
    ] {
        let created = env
            .api
            .create_nv_link_logical_partition(tonic::Request::new(
                rpc::NvLinkLogicalPartitionCreationRequest {
                    id: None,
                    config: Some(config(format!("created-{scale:?}"), scale)),
                },
            ))
            .await
            .map(|_| ())
            .map_err(|status| status.code());
        assert_eq!(created, expect, "create with {scale:?}");

        let updated = env
            .api
            .update_nv_link_logical_partition(tonic::Request::new(
                rpc::NvLinkLogicalPartitionUpdateRequest {
                    id: Some(id),
                    config: Some(config("scaled".to_string(), scale)),
                    if_version_match: None,
                },
            ))
            .await
            .map(|_| ())
            .map_err(|status| status.code());
        assert_eq!(updated, expect, "update with {scale:?}");
    }
}

/// Recreating a physical partition that has no record is refused.
#[crate::sqlx_test]
async fn test_recreate_unknown_nvl_partition_is_not_found(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let status = env
        .api
        .recreate_nv_link_partition(tonic::Request::new(rpc::RecreateNvLinkPartitionRequest {
            id: Some(uuid::Uuid::new_v4().into()),
        }))
        .await
        .expect_err("no such partition");
    assert_eq!(status.code(), tonic::Code::NotFound);
}

#[crate::sqlx_test]
async fn test_update_nvl_logical_partition_rejects_reused_version(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let NvlLogicalPartitionFixture {
        id,
        logical_partition: partition,
    } = create_nvl_logical_partition(&env, "partition".to_string()).await;

    let mut config = partition.config.unwrap();
    config.metadata.as_mut().unwrap().name = "accepted".to_string();
    let mut request = rpc::NvLinkLogicalPartitionUpdateRequest {
        id: Some(id),
        config: Some(config.clone()),
        if_version_match: Some(partition.config_version.clone()),
    };
    env.api
        .update_nv_link_logical_partition(tonic::Request::new(request.clone()))
        .await
        .expect("the current version must allow the metadata update");

    request
        .config
        .as_mut()
        .unwrap()
        .metadata
        .as_mut()
        .unwrap()
        .name = "rejected".to_string();
    let error = env
        .api
        .update_nv_link_logical_partition(tonic::Request::new(request))
        .await
        .expect_err("the previous version must not allow another metadata update");
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert_eq!(
        error.message(),
        crate::CarbideError::ConcurrentModificationError(
            "LogicalPartition",
            partition.config_version,
        )
        .to_string()
    );

    let persisted = env
        .api
        .find_nv_link_logical_partitions_by_ids(tonic::Request::new(
            rpc::NvLinkLogicalPartitionsByIdsRequest {
                partition_ids: vec![id],
                include_history: false,
            },
        ))
        .await
        .unwrap()
        .into_inner()
        .partitions
        .remove(0);
    assert_eq!(persisted.config, Some(config));
}
