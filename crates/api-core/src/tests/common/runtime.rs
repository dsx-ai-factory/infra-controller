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

use std::net::SocketAddr;
use std::sync::Arc;

use crate::cfg::file::{AuthConfig, CarbideConfig, InitialObjectsConfig, ListenMode};
use crate::tests::common::api_fixtures::TestEnv;

pub(in crate::tests) fn startup_config(env: &TestEnv) -> CarbideConfig {
    let mut config = (*env.api.runtime_config).clone();
    config.listen = SocketAddr::from(([127, 0, 0, 1], 0));
    config.listen_mode = ListenMode::PlaintextHttp2;
    config.tls = None;
    config.dpf.enabled = false;
    config.rms.api_url = None;
    config.component_manager = None;
    config.ssh_console_url = None;
    config.ewethers_config = None;
    config.enable_admin_ui = true;
    config.auth = Some(AuthConfig {
        permissive_mode: false,
        allow_machineatron_scout_stream: false,
        casbin_policy_file: None,
        cli_certs: None,
        trust: Some(carbide_authn::config::TrustConfig {
            spiffe_trust_domain: "resource-pool.test".to_owned(),
            spiffe_service_base_paths: vec!["/services".to_owned()],
            spiffe_machine_base_path: "/machines".to_owned(),
            additional_issuer_cns: Vec::new(),
        }),
    });
    config
}

pub(in crate::tests) async fn start_test_runtime(
    env: &TestEnv,
    config: CarbideConfig,
    initial_objects: Option<InitialObjectsConfig>,
    join_set: &mut tokio::task::JoinSet<()>,
    cancel_token: tokio_util::sync::CancellationToken,
    admin_ui_routes_builder: crate::AdminUiRoutesBuilder,
) -> eyre::Result<SocketAddr> {
    Box::pin(crate::start_runtime(crate::bootstrap::RuntimeInputs {
        carbide_config: Arc::new(config),
        initial_objects,
        meter: env.test_meter.meter(),
        instrumentation: env.api.instrumentation.clone(),
        per_object_metrics: None,
        join_set,
        runtime_prelude: crate::bootstrap::RuntimePrelude {
            dynamic_settings: env.api.dynamic_settings.clone(),
        },
        credential_manager: env.api.credential_manager.clone(),
        certificate_provider: env.api.certificate_provider.clone(),
        db_pool: env.pool.clone(),
        work_lock_manager_handle: env.api.work_lock_manager_handle.clone(),
        secrets_context: None,
        admin_ui_routes_builder,
        cancel_token,
    }))
    .await
}
