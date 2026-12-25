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

use carbide_host_support::registration::RegistrationError;
use carbide_host_support::run_control::RunControl;
use carbide_instrument::Instrumentation;
use carbide_uuid::machine::{MachineId, MachineInterfaceId};
use rpc::carbide_tls_client::CarbideClientConfig;
use rpc::protos::carbide_api_client::CarbideApiClient;

use crate::cfg::{Mode, Options};
use crate::service::{
    ActionContext, ScoutTimings, handle_action, query_api_with_retries, run_service,
};
use crate::{CarbideClientError, ScoutPlatform};

/// Scout service settings and platform for an embedded boot.
pub struct ScoutRuntime {
    options: Options,
    platform: Arc<dyn ScoutPlatform>,
    stream_config: CarbideClientConfig,
}

impl ScoutRuntime {
    pub fn new(
        client: CarbideApiClient,
        stream_config: CarbideClientConfig,
        interface_id: MachineInterfaceId,
        platform: impl ScoutPlatform + 'static,
    ) -> Self {
        let options = Options {
            version: false,
            mode: Mode::Service,
            machine_interface_id: Some(interface_id.into()),
            api: client.url().to_string(),
            root_ca: stream_config.root_ca_path.clone(),
            client_cert: String::new(),
            client_key: String::new(),
            machine_validation_plugin_contract_dir: String::new(),
            discovery_retry_secs: 0,
            discovery_retries_max: 0,
            tpm_path: String::new(),
            metrics_listen_addr: None,
            core_client: Some(client),
            subcmd: None,
        };
        Self {
            options,
            platform: Arc::new(platform),
            stream_config,
        }
    }

    /// Runs the same Scout service used by the Scout executable.
    pub async fn run(self, control: RunControl, timings: ScoutTimings) -> eyre::Result<()> {
        run_service(
            &self.options,
            self.platform,
            Instrumentation::noop(),
            control,
            timings,
            Some(self.stream_config),
        )
        .await
    }

    /// Runs auto-detect for a DPU whose agent has supplied its boot identity.
    ///
    /// Core can request discovery after this boot has started. Keep checking
    /// while the agent runs so production Scout can dispatch that action.
    pub async fn run_dpu_bootstrap(
        self,
        machine_id: MachineId,
        control: RunControl,
        timings: ScoutTimings,
    ) {
        let interface_id = self.options.machine_interface_id.expect("PXE interface");
        let instrumentation = Instrumentation::noop();
        let mut device_report_pending = false;
        while !control.cancellation().is_cancelled() {
            match query_api_with_retries(&self.options, &machine_id, timings, &control).await {
                Ok(Some(response)) => {
                    if let Some(action) = response.action {
                        let Some(_active) = control.enter().await else {
                            return;
                        };
                        if let Err(error) = handle_action(
                            action,
                            &machine_id,
                            interface_id,
                            ActionContext {
                                config: &self.options,
                                platform: self.platform.as_ref(),
                                instrumentation: &instrumentation,
                            },
                            None,
                            None,
                            &mut device_report_pending,
                        )
                        .await
                        {
                            tracing::debug!(%machine_id, %error, "DPU Scout auto-detect iteration failed");
                        }
                    }
                }
                Ok(None) => return,
                Err(error) => {
                    tracing::debug!(%machine_id, %error, "DPU Scout auto-detect iteration failed");
                }
            }
            control.sleep(timings.poll_interval).await;
        }
    }
}

pub(super) fn status_code(error: &CarbideClientError) -> Option<tonic::Code> {
    match error {
        CarbideClientError::TonicStatusError(status)
        | CarbideClientError::RegistrationError(RegistrationError::TonicStatusError(status)) => {
            Some(status.code())
        }
        _ => None,
    }
}
