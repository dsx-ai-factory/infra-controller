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

use std::sync::Arc;

use ::rpc::forge as rpc;
use carbide_api_core::cfg::file::CarbideConfig;
use carbide_api_core::test_support::{default_config, ib_fabric_test_manager};
use carbide_ib_fabric::config::IBFabricConfig;
use carbide_ib_fabric::ib::{IBFabric as _, IBFabricManagerImpl};
use carbide_secrets::test_support::credentials::TestCredentialManager;
use carbide_test_harness::prelude::*;
use model::ib::{DEFAULT_IB_FABRIC_NAME, IBNetwork};
use model::resource_pool::common::ib_pkey_pool_name;

#[sqlx_test]
async fn test_find_ib_fabric_ids_disabled(pool: PgPool) {
    let env = TestHarness::builder(pool).build().await;

    let ids_all = env
        .api()
        .find_ib_fabric_ids(tonic::Request::new(rpc::IbFabricSearchFilter::default()))
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.ib_fabric_ids, Vec::<String>::new());
}

#[sqlx_test]
async fn test_find_ib_fabric_ids_enabled(pool: PgPool) {
    let env = TestHarness::builder(pool)
        .with_api_builder_fn(|builder| {
            builder.with_runtime_config(
                CarbideConfig {
                    ib_config: Some(IBFabricConfig {
                        enabled: true,
                        ..Default::default()
                    }),
                    ..default_config::get()
                }
                .into(),
            )
        })
        .build()
        .await;

    let ids_all = env
        .api()
        .find_ib_fabric_ids(tonic::Request::new(rpc::IbFabricSearchFilter::default()))
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(ids_all.ib_fabric_ids, vec!["default".to_string()]);
}

/// `ib_fabric_harness` builds an API with InfiniBand enabled whose default
/// fabric has the auto-assign PKeys `0x100` to `0x1ff`. It returns the fabric
/// manager too, so a test can change what the mock UFM reports.
async fn ib_fabric_harness(pool: PgPool) -> (TestHarness, Arc<IBFabricManagerImpl>) {
    let config = CarbideConfig {
        ib_config: Some(IBFabricConfig {
            enabled: true,
            ..Default::default()
        }),
        ..default_config::get()
    };
    let credentials = Arc::new(TestCredentialManager::default());
    let ib_fabric_manager = ib_fabric_test_manager(&config, credentials.clone());
    let harness = TestHarness::builder(pool)
        .with_resource_pools(
            ResourcePoolBuilder::default()
                .with_integer_pool(ib_pkey_pool_name(DEFAULT_IB_FABRIC_NAME), 0x100, 0x200)
                .build(),
        )
        .with_api_builder_fn({
            let ib_fabric_manager = ib_fabric_manager.clone();
            move |builder| {
                builder
                    .with_runtime_config(Arc::new(config))
                    .with_credential_manager(credentials)
                    .with_ib_fabric_manager(ib_fabric_manager)
            }
        })
        .build()
        .await;

    (harness, ib_fabric_manager)
}

fn pkey_range(first: &str, last: &str, auto_assign: bool) -> rpc::IbFabricPkeyRange {
    rpc::IbFabricPkeyRange {
        first: first.to_string(),
        last: last.to_string(),
        auto_assign,
    }
}

fn update_request(
    id: &str,
    pkey_ranges: Vec<rpc::IbFabricPkeyRange>,
) -> rpc::IbFabricUpdateRequest {
    rpc::IbFabricUpdateRequest {
        id: id.to_string(),
        config: Some(rpc::IbFabricConfig { pkey_ranges }),
    }
}

async fn find_default_fabric(env: &TestHarness) -> rpc::IbFabric {
    env.api()
        .find_ib_fabrics_by_ids(tonic::Request::new(rpc::IbFabricsByIdsRequest {
            ib_fabric_ids: vec![DEFAULT_IB_FABRIC_NAME.to_string()],
        }))
        .await
        .map(|response| response.into_inner())
        .unwrap()
        .ib_fabrics
        .remove(0)
}

#[sqlx_test]
async fn test_find_ib_fabrics_by_ids(pool: PgPool) {
    let (env, _) = ib_fabric_harness(pool).await;

    let fabrics = env
        .api()
        .find_ib_fabrics_by_ids(tonic::Request::new(rpc::IbFabricsByIdsRequest {
            ib_fabric_ids: vec![DEFAULT_IB_FABRIC_NAME.to_string(), "missing".to_string()],
        }))
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(
        fabrics.ib_fabrics,
        vec![rpc::IbFabric {
            id: DEFAULT_IB_FABRIC_NAME.to_string(),
            config: Some(rpc::IbFabricConfig {
                pkey_ranges: vec![pkey_range("0x100", "0x1ff", true)],
            }),
            status: Some(rpc::IbFabricStatus {
                pkey_stats: Some(rpc::ResourcePoolStats {
                    free: 0x100,
                    auto_assign_free: 0x100,
                    ..Default::default()
                }),
            }),
        }]
    );

    let no_ids = env
        .api()
        .find_ib_fabrics_by_ids(tonic::Request::new(rpc::IbFabricsByIdsRequest::default()))
        .await
        .unwrap_err();
    assert_eq!(no_ids.code(), tonic::Code::InvalidArgument);
}

#[sqlx_test]
async fn test_update_ib_fabric_adds_pkeys(pool: PgPool) {
    let (env, _) = ib_fabric_harness(pool).await;

    // The second list declares the stored auto-assign range in two pieces and
    // extends it up to the PKeys kept for explicit requests.
    let updated = env
        .api()
        .update_ib_fabric(tonic::Request::new(update_request(
            DEFAULT_IB_FABRIC_NAME,
            vec![
                pkey_range("0x100", "0x1ff", true),
                pkey_range("0x300", "0x30f", false),
            ],
        )))
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(
        updated.config.unwrap().pkey_ranges,
        vec![
            pkey_range("0x100", "0x1ff", true),
            pkey_range("0x300", "0x30f", false),
        ]
    );

    env.api()
        .update_ib_fabric(tonic::Request::new(update_request(
            DEFAULT_IB_FABRIC_NAME,
            vec![
                pkey_range("0x100", "0x17f", true),
                pkey_range("0x180", "0x2ff", true),
                pkey_range("0x300", "0x30f", false),
            ],
        )))
        .await
        .unwrap();

    let fabric = find_default_fabric(&env).await;
    assert_eq!(
        fabric.config.unwrap().pkey_ranges,
        vec![
            pkey_range("0x100", "0x2ff", true),
            pkey_range("0x300", "0x30f", false),
        ]
    );
    assert_eq!(
        fabric.status.unwrap().pkey_stats,
        Some(rpc::ResourcePoolStats {
            free: 0x210,
            auto_assign_free: 0x200,
            non_auto_assign_free: 0x10,
            ..Default::default()
        })
    );
}

#[sqlx_test]
async fn test_update_ib_fabric_rejects_request(pool: PgPool) {
    let (env, ib_fabric_manager) = ib_fabric_harness(pool).await;
    let stored = || pkey_range("0x100", "0x1ff", true);

    // UFM has a partition on PKey 0x300, which the fabric lacks.
    let ufm = ib_fabric_manager.get_mock_manager();
    let guid = "unmanaged-partition-guid".to_string();
    ufm.register_port(guid.clone());
    ufm.bind_ib_ports(
        IBNetwork {
            name: "unmanaged-partition".to_string(),
            pkey: 0x300,
            ipoib: false,
            qos_conf: None,
            associated_guids: None,
            membership: None,
        },
        vec![guid],
    )
    .await
    .unwrap();

    let cases = [
        (
            "unknown fabric",
            update_request("missing", vec![stored()]),
            tonic::Code::NotFound,
        ),
        (
            "config is not set",
            rpc::IbFabricUpdateRequest {
                id: DEFAULT_IB_FABRIC_NAME.to_string(),
                config: None,
            },
            tonic::Code::InvalidArgument,
        ),
        (
            "bound is not a PKey",
            update_request(
                DEFAULT_IB_FABRIC_NAME,
                vec![stored(), pkey_range("0x300", "0x8000", true)],
            ),
            tonic::Code::InvalidArgument,
        ),
        (
            "added PKey is the default partition",
            update_request(
                DEFAULT_IB_FABRIC_NAME,
                vec![stored(), pkey_range("0x7fff", "0x7fff", true)],
            ),
            tonic::Code::InvalidArgument,
        ),
        (
            "list leaves out a PKey the fabric has",
            update_request(
                DEFAULT_IB_FABRIC_NAME,
                vec![pkey_range("0x101", "0x2ff", true)],
            ),
            tonic::Code::FailedPrecondition,
        ),
        (
            "list changes the mode of a PKey the fabric has",
            update_request(
                DEFAULT_IB_FABRIC_NAME,
                vec![pkey_range("0x100", "0x2ff", false)],
            ),
            tonic::Code::FailedPrecondition,
        ),
        (
            "added PKey is already a partition in UFM",
            update_request(
                DEFAULT_IB_FABRIC_NAME,
                vec![stored(), pkey_range("0x2ff", "0x300", true)],
            ),
            tonic::Code::FailedPrecondition,
        ),
    ];
    for (scenario, request, expected) in cases {
        let status = env
            .api()
            .update_ib_fabric(tonic::Request::new(request))
            .await
            .expect_err(scenario);
        assert_eq!(status.code(), expected, "{scenario}");
    }

    // The added PKeys can't be checked while UFM doesn't answer.
    let added = || {
        update_request(
            DEFAULT_IB_FABRIC_NAME,
            vec![stored(), pkey_range("0x200", "0x2ff", true)],
        )
    };
    ufm.set_partition_read_failure(true);
    let status = env
        .api()
        .update_ib_fabric(tonic::Request::new(added()))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable);

    // A rejected request adds nothing.
    assert_eq!(
        find_default_fabric(&env).await.config.unwrap().pkey_ranges,
        vec![stored()]
    );

    // The same request succeeds once UFM answers again.
    ufm.set_partition_read_failure(false);
    let updated = env
        .api()
        .update_ib_fabric(tonic::Request::new(added()))
        .await
        .map(|response| response.into_inner())
        .unwrap();
    assert_eq!(
        updated.config.unwrap().pkey_ranges,
        vec![pkey_range("0x100", "0x2ff", true)]
    );
}
