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

use ::rpc::forge as rpc;
use ::rpc::forge::forge_server::Forge;
use health_report::{HealthProbeAlert, HealthReport};
use prost_types::value::Kind;
use tonic::Request;

use crate::cfg::file::BmcBackend;
use crate::handlers::uefi_settings_baseline::REVERIFY_BATCH;
use crate::test_support::fixture_config::MOCK_HOST_HARDWARE_CLASS;
use crate::tests::common::api_fixtures::{
    TestEnv, TestEnvOverrides, TestManagedHost, create_managed_host,
    create_test_env_with_overrides, get_config,
};

async fn test_env(pool: sqlx::PgPool) -> TestEnv {
    let mut config = get_config();
    config.bmc_backend = BmcBackend::Drivers;
    create_test_env_with_overrides(pool, TestEnvOverrides::with_config(config)).await
}

async fn rechecking(env: &TestEnv, host: &TestManagedHost) -> bool {
    host.host()
        .db_machine(&env.pool)
        .await
        .pending_boot_interface_config_version()
        .is_some()
}

async fn save_baseline(env: &TestEnv) {
    env.api
        .create_uefi_settings_baseline(Request::new(rpc::CreateUefiSettingsBaselineRequest {
            hardware_class: MOCK_HOST_HARDWARE_CLASS.to_string(),
            settings: HashMap::from([(
                "Memory_NUMANodesPerSocket".to_string(),
                prost_types::Value {
                    kind: Some(Kind::StringValue("NPS4".to_string())),
                },
            )]),
        }))
        .await
        .unwrap();
}

#[crate::sqlx_test]
async fn saving_a_baseline_rechecks_only_free_ready_hosts_of_its_class(pool: sqlx::PgPool) {
    let env = test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let free = create_managed_host(&env).await;
    let allocated = create_managed_host(&env).await;
    allocated
        .instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;
    assert!(!rechecking(&env, &free).await);
    assert!(!rechecking(&env, &allocated).await);

    save_baseline(&env).await;

    assert!(rechecking(&env, &free).await);
    assert!(!rechecking(&env, &allocated).await);
}

#[crate::sqlx_test]
async fn saving_a_baseline_rechecks_one_batch_of_hosts(pool: sqlx::PgPool) {
    let env = test_env(pool).await;
    let mut hosts = Vec::new();
    for _ in 0..REVERIFY_BATCH + 2 {
        hosts.push(create_managed_host(&env).await);
    }

    save_baseline(&env).await;

    let mut rechecked = 0;
    for host in &hosts {
        rechecked += usize::from(rechecking(&env, host).await);
    }
    assert_eq!(rechecked, REVERIFY_BATCH);
}

#[crate::sqlx_test]
async fn a_host_that_gets_an_instance_drops_its_uefi_settings_alert(pool: sqlx::PgPool) {
    let env = test_env(pool).await;
    let segment_id = env.create_vpc_and_tenant_segment().await;
    let host = create_managed_host(&env).await;
    let mut report = HealthReport::empty(String::new());
    report.alerts = vec![HealthProbeAlert::uefi_settings_not_applied(
        MOCK_HOST_HARDWARE_CLASS.to_string(),
        "Memory_NUMANodesPerSocket expected \"NPS4\", BMC reports \"NPS1\"".to_string(),
    )];
    let mut txn = env.db_txn().await;
    db::machine::update_uefi_settings_health_report(&mut txn, &host.host().id, &report)
        .await
        .unwrap();
    txn.commit().await.unwrap();
    assert!(
        host.host()
            .db_machine(&env.pool)
            .await
            .health_reports
            .merges
            .contains_key(HealthReport::UEFI_SETTINGS_SOURCE)
    );

    host.instance_builer(&env)
        .single_interface_network_config(segment_id)
        .build()
        .await;

    assert!(
        !host
            .host()
            .db_machine(&env.pool)
            .await
            .health_reports
            .merges
            .contains_key(HealthReport::UEFI_SETTINGS_SOURCE)
    );
}
