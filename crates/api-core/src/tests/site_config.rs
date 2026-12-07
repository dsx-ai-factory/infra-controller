// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use model::resource_pool::define::{Range, ResourcePoolDef, ResourcePoolType};
use rpc::forge::forge_server::Forge;
use rpc::forge::{GetSiteConfigRequest, SiteConfigRange};
use tonic::Request;

use crate::tests::common::api_fixtures::{
    TestEnvOverrides, create_test_env_with_overrides, get_config,
};

/// `GetSiteConfig` reports the site configuration the running API loaded, not
/// built-in defaults.
#[crate::sqlx_test]
async fn get_site_config_reports_the_loaded_site_configuration(pool: sqlx::PgPool) {
    let mut config = get_config();
    config.sitename = Some("site-a".to_string());
    config.pools = Some(HashMap::from([(
        "site-pool".to_string(),
        ResourcePoolDef {
            ranges: vec![Range {
                start: "1".to_string(),
                end: "10".to_string(),
                auto_assign: true,
            }],
            prefix: None,
            pool_type: ResourcePoolType::Integer,
            delegate_prefix_len: None,
        }
        .into(),
    )]));
    let env = create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await;

    let site_config = env
        .api
        .get_site_config(Request::new(GetSiteConfigRequest {}))
        .await
        .expect("GetSiteConfig must succeed")
        .into_inner();

    assert_eq!(site_config.sitename.as_deref(), Some("site-a"));
    let pool = site_config
        .pools
        .iter()
        .find(|pool| pool.name == "site-pool")
        .expect("the declared pool is reported");
    assert_eq!(
        pool.ranges,
        vec![SiteConfigRange {
            first: "1".to_string(),
            last: "9".to_string(),
            auto_assign: true,
        }]
    );
}
