/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use carbide_uuid::rack::RackGroupId;
use rpc::forge::forge_server::Forge;
use rpc::forge::{ExpectedRackGroup, ExpectedRackGroupRequest, Metadata};
use tonic::{Code, Request};

use crate::tests::common::api_fixtures::create_test_env;

#[crate::sqlx_test()]
async fn get_all_expected_rack_groups(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    for ids in [vec![], vec!["group-b", "group-a"]] {
        let mut expected = Vec::new();
        for id in ids {
            let group = ExpectedRackGroup {
                rack_group_id: Some(RackGroupId::new(id)),
                topology: "gb200_nvl72r1_c2g4".into(),
                protocol: if id == "group-a" {
                    String::new()
                } else {
                    "NVLINK_V5".into()
                },
                racks: vec![rpc::forge::ExpectedRackGroupRack {
                    rack_id: Some(format!("rack-{id}").parse().unwrap()),
                    members: vec![rpc::forge::ExpectedRackGroupMember {
                        position: Some(0),
                        r#type: "Switch".into(),
                        manufacturer: "NVIDIA".into(),
                        id: "switch-01".into(),
                    }],
                }],
                metadata: Some(Metadata {
                    name: id.into(),
                    ..Default::default()
                }),
            };
            env.api
                .add_expected_rack_group(Request::new(group.clone()))
                .await
                .unwrap();
            expected.push(group);
        }
        expected.reverse();
        let result = env
            .api
            .get_all_expected_rack_groups(Request::new(()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(result.expected_rack_groups, expected);
    }
}

#[crate::sqlx_test()]
async fn expected_rack_group_duplicate_create(pool: sqlx::PgPool) {
    let env = create_test_env(pool).await;
    let group = ExpectedRackGroup {
        rack_group_id: Some(RackGroupId::new("group")),
        topology: "gb200_nvl72r1_c2g4".to_string(),
        protocol: "NVLINK_V5".into(),
        racks: vec![rpc::forge::ExpectedRackGroupRack {
            rack_id: Some("rack-01".parse().unwrap()),
            members: vec![rpc::forge::ExpectedRackGroupMember {
                position: Some(0),
                r#type: "Switch".into(),
                manufacturer: "NVIDIA".into(),
                id: "switch-01".into(),
            }],
        }],
        metadata: Some(Metadata {
            name: "n".repeat(256),
            description: "d".repeat(1024),
            labels: vec![],
        }),
    };
    env.api
        .add_expected_rack_group(Request::new(group.clone()))
        .await
        .unwrap();
    let error = env
        .api
        .add_expected_rack_group(Request::new(group.clone()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::AlreadyExists);
    let mut conflicting = group.clone();
    conflicting.rack_group_id = Some(RackGroupId::new("other"));
    let error = env
        .api
        .replace_all_expected_rack_groups(Request::new(rpc::forge::ExpectedRackGroupList {
            expected_rack_groups: vec![conflicting, group.clone()],
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(
        error
            .message()
            .contains("rack rack-01 already belongs to expected rack group other")
    );
    let stored = env
        .api
        .get_expected_rack_group(Request::new(ExpectedRackGroupRequest {
            rack_group_id: "group".to_string(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(stored, group);
    let ids = env
        .api
        .find_expected_rack_group_ids(Request::new(rpc::forge::ExpectedRackGroupSearchFilter {}))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(ids.rack_group_ids, vec![RackGroupId::new("group")]);
    let result = env
        .api
        .find_expected_rack_groups_by_ids(Request::new(
            rpc::forge::ExpectedRackGroupsByIdsRequest {
                rack_group_ids: vec![RackGroupId::new("unknown"), RackGroupId::new("group")],
            },
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(result.expected_rack_groups, vec![group]);
    for ids in [
        vec![],
        vec![RackGroupId::new("group"); env.api.runtime_config.max_find_by_ids as usize + 1],
        vec![RackGroupId::new("group"), RackGroupId::new(" ")],
    ] {
        assert_eq!(
            env.api
                .find_expected_rack_groups_by_ids(Request::new(
                    rpc::forge::ExpectedRackGroupsByIdsRequest {
                        rack_group_ids: ids
                    }
                ))
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
    }
    for id in [" ".to_string(), "x".repeat(500)] {
        let request = ExpectedRackGroupRequest { rack_group_id: id };
        assert_eq!(
            env.api
                .get_expected_rack_group(Request::new(request.clone()))
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
        assert_eq!(
            env.api
                .delete_expected_rack_group(Request::new(request))
                .await
                .unwrap_err()
                .code(),
            Code::InvalidArgument
        );
    }
}

#[crate::sqlx_test()]
async fn managed_domain_creation_is_reconciled_after_group_writes(pool: sqlx::PgPool) {
    use db::nvlink_domain::lifecycle;

    use crate::tests::common::api_fixtures::{
        TestEnvOverrides, create_test_env_with_overrides, get_config,
    };
    let mut config = get_config();
    config.managed_domain = true;
    let env =
        create_test_env_with_overrides(pool.clone(), TestEnvOverrides::with_config(config)).await;
    let rack = |rack_id: &str| rpc::forge::ExpectedRackGroupRack {
        rack_id: Some(rack_id.parse().unwrap()),
        members: vec![rpc::forge::ExpectedRackGroupMember {
            position: Some(11),
            r#type: "Compute".into(),
            manufacturer: "NVIDIA".into(),
            id: "compute-01".into(),
        }],
    };
    let first = ExpectedRackGroup {
        rack_group_id: Some(RackGroupId::new("first")),
        topology: "NVL72".into(),
        racks: vec![rack("rack-first")],
        ..Default::default()
    };
    env.api
        .add_expected_rack_group(Request::new(first.clone()))
        .await
        .unwrap();
    assert!(lifecycle::find_ids(&pool).await.unwrap().is_empty());
    let mut txn = db::TransactionVending::txn_begin(&pool).await.unwrap();
    lifecycle::create_default_if_missing(&mut txn, first.rack_group_id.as_ref().unwrap())
        .await
        .unwrap();
    txn.commit().await.unwrap();
    let initial = lifecycle::find_ids(&pool).await.unwrap();
    assert_eq!(initial.len(), 1);
    let snapshot = lifecycle::find_snapshot(&pool, &initial[0])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.controller_state.value,
        model::nvlink_domain::NvLinkDomainState::Created
    );
    assert!(snapshot.config.value.managed && snapshot.domain.members.is_empty());
    let second = ExpectedRackGroup {
        rack_group_id: Some(RackGroupId::new("second")),
        racks: vec![rack("rack-second")],
        ..first.clone()
    };
    let groups = rpc::forge::ExpectedRackGroupList {
        expected_rack_groups: vec![first, second],
    };
    let blocked = env
        .api
        .replace_all_expected_rack_groups(Request::new(groups.clone()))
        .await
        .unwrap_err();
    assert_eq!(blocked.code(), Code::FailedPrecondition);
    assert_eq!(lifecycle::find_ids(&pool).await.unwrap(), initial);
    let mut txn = db::TransactionVending::txn_begin(&pool).await.unwrap();
    db::nvlink_domain::delete(&mut txn, &initial[0])
        .await
        .unwrap();
    assert!(
        lifecycle::delete_pre_hardware(&mut txn, &initial[0])
            .await
            .unwrap()
    );
    txn.commit().await.unwrap();
    env.api
        .replace_all_expected_rack_groups(Request::new(groups))
        .await
        .unwrap();
    let groups = lifecycle::groups_without_domains(&pool).await.unwrap();
    assert_eq!(
        groups,
        [RackGroupId::new("first"), RackGroupId::new("second")]
    );
    let mut txn = db::TransactionVending::txn_begin(&pool).await.unwrap();
    for group in groups {
        lifecycle::create_default_if_missing(&mut txn, &group)
            .await
            .unwrap();
    }
    txn.commit().await.unwrap();
    let ids = lifecycle::find_ids(&pool).await.unwrap();
    assert_eq!(ids.len(), 2);
    let mut created = Vec::new();
    for id in ids {
        let snapshot = lifecycle::find_snapshot(&pool, &id).await.unwrap().unwrap();
        created.push(snapshot.domain.rack_group_id.as_str().to_owned());
    }
    created.sort();
    assert_eq!(created, ["first", "second"]);
}
