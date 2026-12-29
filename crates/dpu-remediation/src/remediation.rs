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
use std::error::Error;
use std::future::Future;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use carbide_utils::none_if_empty::NoneIfEmpty;
use carbide_uuid::dpu_remediations::RemediationId;
use carbide_uuid::machine::DpuMachineId;
use rand::RngExt;
use rpc::Metadata;
use rpc::carbide_tls_client::CarbideClientConfig;
use rpc::forge::{
    GetNextRemediationForMachineRequest, RemediationApplicationStatus, RemediationAppliedRequest,
};

use crate::metrics::{
    RemediationApplyFailed, RemediationClientCreationFailed, RemediationFetchFailed,
    RemediationResponseInvalid, RemediationStatusOutputDecodeFailed,
};

const MIN_INITIAL_DELAY_TIME_SECS: u64 = 48; // 80% of 60
const MAX_INITIAL_DELAY_TIME_SECS: u64 = 72; // 120% of 60

const MIN_LOOP_DELAY_TIME_SECS: u64 = 240; // 80% of 300
const MAX_LOOP_DELAY_TIME_SECS: u64 = 360; // 120% of 300

const MAX_SCRIPT_TIMEOUT_SECS: u64 = 120; // two minutes, best I can do.

// Allow one status write after execution, including during shutdown. This bounds the
// entire RPC independently of the client's configurable time-to-headers deadline.
const REPORT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct MachineInfo {
    machine_id: DpuMachineId,
}

impl MachineInfo {
    pub fn new(machine_id: DpuMachineId) -> Self {
        Self { machine_id }
    }
    pub fn get_envs(&self, status_path: &Path) -> HashMap<String, String> {
        HashMap::from([
            ("FORGE_MACHINE_ID".to_string(), self.machine_id.to_string()),
            (
                "FORGE_SCRIPT_JSON_STATUS_PATH".to_string(),
                status_path.display().to_string(),
            ),
        ])
    }
}

pub struct RemediationExecutor {
    instrumentation: carbide_instrument::Instrumentation,
    forge_api_server: String,
    carbide_client_config: Arc<CarbideClientConfig>,
    machine_info: MachineInfo,
}

impl RemediationExecutor {
    /// Creates an executor whose remediation Events use the supplied destination.
    /// Retain its provider until execution stops.
    pub fn new(
        forge_api_server: String,
        carbide_client_config: Arc<CarbideClientConfig>,
        machine_info: MachineInfo,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        Self {
            instrumentation,
            forge_api_server,
            carbide_client_config,
            machine_info,
        }
    }

    pub async fn handle_remediation(
        &self,
        remediation_id: RemediationId,
        script: String,
        mut client: rpc::carbide_tls_client::CarbideClientT,
    ) -> Result<(), Box<dyn Error>> {
        // setup tmp dir with new random UUID
        let tmp_dir_location = format!("/tmp/remediations/{}", uuid::Uuid::new_v4());
        let tmp_dir_path = Path::new(&tmp_dir_location);

        // setup a file for stdout stderr for the process
        let stdout_path = tmp_dir_path.join("stdout");
        let stderr_path = tmp_dir_path.join("stderr");
        let status_path = tmp_dir_path.join("status");
        tokio::fs::create_dir_all(tmp_dir_path).await?;
        tokio::fs::File::create(&stdout_path).await?;
        tokio::fs::File::create(&stderr_path).await?;
        tokio::fs::File::create(&status_path).await?;

        let envs = self.machine_info.get_envs(&status_path);
        let process = tokio::process::Command::new("bash")
            .arg("-c")
            .arg(script)
            .envs(envs)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()?;
        let output_fut = process.wait_with_output();

        let (succeeded, results) =
            match tokio::time::timeout(Duration::from_secs(MAX_SCRIPT_TIMEOUT_SECS), output_fut)
                .await
            {
                Ok(result) => match result {
                    Ok(output) => {
                        let exit_status = output.status;
                        let succeeded = exit_status.success();
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        tokio::fs::write(&stdout_path, &output.stdout).await.ok();
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        tokio::fs::write(&stderr_path, &output.stderr).await.ok();

                        tracing::debug!("Remediation stdout:\n{}", stdout);
                        tracing::debug!("Remediation stderr:\n{}", stderr);

                        let status_file_str = tokio::fs::read_to_string(&status_path).await?;
                        let results = if status_file_str.is_empty() {
                            HashMap::new()
                        } else {
                            match serde_json::from_str::<HashMap<String, String>>(&status_file_str)
                            {
                                Ok(results) => results,
                                Err(error) => {
                                    self.instrumentation.emit(
                                        RemediationStatusOutputDecodeFailed::new(
                                            self.machine_info.machine_id.into(),
                                            remediation_id,
                                            format!("{error:?}"),
                                        ),
                                    );
                                    HashMap::new()
                                }
                            }
                        };

                        (succeeded, results)
                    }
                    Err(process_error) => {
                        let results = HashMap::from([(
                            "status".to_string(),
                            format!("process_execution_error: {process_error}"),
                        )]);

                        (false, results)
                    }
                },
                Err(_elapsed_timeout_err) => {
                    let results = HashMap::from([(
                        "status".to_string(),
                        "elapsed_script_timeout_error".to_string(),
                    )]);

                    (false, results)
                }
            };

        let metadata = results.none_if_empty().map(|results| {
            let labels = results
                .into_iter()
                .map(|(k, v)| rpc::forge::Label {
                    key: k,
                    value: Some(v),
                })
                .collect();
            Metadata {
                name: "".to_string(),
                description: "".to_string(),
                labels,
            }
        });

        let application_status = RemediationApplicationStatus {
            succeeded,
            metadata,
        };

        let applied_request = RemediationAppliedRequest {
            remediation_id: Some(remediation_id),
            dpu_machine_id: Some(self.machine_info.machine_id),
            status: Some(application_status),
        };

        tokio::time::timeout(REPORT_TIMEOUT, client.remediation_applied(applied_request)).await??;

        Ok(())
    }
    /// Cancel polling on shutdown and allow a running script to finish and report its status.
    pub async fn run(&self, shutdown: impl Future<Output = ()>) {
        let initial_delay =
            rand::rng().random_range(MIN_INITIAL_DELAY_TIME_SECS..MAX_INITIAL_DELAY_TIME_SECS);
        self.run_with_initial_delay(shutdown, Duration::from_secs(initial_delay))
            .await;
    }

    async fn run_with_initial_delay(
        &self,
        shutdown: impl Future<Output = ()>,
        initial_delay: Duration,
    ) {
        tokio::pin!(shutdown);
        tokio::select! {
            biased;
            () = &mut shutdown => return,
            () = tokio::time::sleep(initial_delay) => {}
        }

        // setup log rotation for tmpdir so we don't fill the disk
        loop {
            let client = tokio::select! {
                biased;
                () = &mut shutdown => return,
                result = carbide_dpu_agent_utils::utils::create_forge_client(
                    &self.forge_api_server,
                    &self.carbide_client_config,
                ) => result,
            };
            match client {
                Ok(mut client) => {
                    // fetch next remediation from remediation server
                    let request = GetNextRemediationForMachineRequest {
                        dpu_machine_id: Some(self.machine_info.machine_id),
                    };
                    let next_remediation = tokio::select! {
                        biased;
                        () = &mut shutdown => return,
                        result = client.get_next_remediation_for_machine(request) => result,
                    };
                    match next_remediation {
                        Ok(next_remediation) => {
                            let next_remediation = next_remediation.into_inner();
                            match (
                                next_remediation.remediation_script.as_ref(),
                                next_remediation.remediation_id.as_ref(),
                            ) {
                                (Some(remediation_script), Some(remediation_id)) => {
                                    // Once started, let the script finish and attempt to report its
                                    // result even if shutdown arrives.
                                    match self
                                        .handle_remediation(
                                            *remediation_id,
                                            remediation_script.clone(),
                                            client,
                                        )
                                        .await
                                    {
                                        Ok(()) => {
                                            tracing::debug!("Remediation successfully applied.");
                                        }
                                        Err(error) => {
                                            self.instrumentation.emit(RemediationApplyFailed::new(
                                                self.machine_info.machine_id.into(),
                                                *remediation_id,
                                                format!("{error:?}"),
                                            ));
                                        }
                                    }
                                }
                                (None, None) => {
                                    tracing::debug!("no remediation this loop, nothing to do.");
                                }
                                _ => {
                                    self.instrumentation.emit(RemediationResponseInvalid::new(
                                        self.machine_info.machine_id.into(),
                                        next_remediation.remediation_script.is_some(),
                                        next_remediation.remediation_id.is_some(),
                                    ));
                                }
                            }
                        }
                        Err(remediation_fetch_error) => {
                            self.instrumentation.emit(RemediationFetchFailed::new(
                                self.machine_info.machine_id.into(),
                                format!("{remediation_fetch_error:?}"),
                            ));
                        }
                    }
                }
                Err(client_creation_error) => {
                    self.instrumentation
                        .emit(RemediationClientCreationFailed::new(
                            self.machine_info.machine_id.into(),
                            format!("{client_creation_error:?}"),
                        ));
                }
            }

            // setup a random initial sleep AND a random per-loop sleep so that the durations don't thundering herd the api server
            let per_loop_delay_time =
                rand::rng().random_range(MIN_LOOP_DELAY_TIME_SECS..MAX_LOOP_DELAY_TIME_SECS);
            tokio::select! {
                biased;
                () = &mut shutdown => return,
                () = tokio::time::sleep(Duration::from_secs(per_loop_delay_time)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn shutdown_interrupts_pending_core_connection() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind silent Core peer");
        let addr = listener.local_addr().expect("Core peer address");
        let config = CarbideClientConfig {
            request_timeout: Some(Duration::from_secs(60)),
            ..Default::default()
        };
        let machine_id = "fm100dtjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0"
            .parse()
            .expect("DPU machine ID");
        let executor = RemediationExecutor::new(
            format!("http://{addr}"),
            Arc::new(config),
            MachineInfo::new(machine_id),
            carbide_instrument::Instrumentation::noop(),
        );
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let worker = tokio::spawn(async move {
            executor
                .run_with_initial_delay(
                    async { shutdown_rx.await.expect("shutdown signal") },
                    Duration::ZERO,
                )
                .await;
        });

        let deadline = Duration::from_secs(5);
        let (mut peer, _) = timeout(deadline, listener.accept())
            .await
            .expect("worker must connect")
            .expect("accept connection");
        // Observe the client's HTTP/2 preface while withholding any response.
        timeout(deadline, peer.read_u8())
            .await
            .expect("worker must start the HTTP/2 connection")
            .expect("read preface");
        shutdown_tx.send(()).expect("worker is still pending");

        timeout(deadline, worker)
            .await
            .expect("worker must exit while Core remains unresponsive")
            .expect("worker must exit cleanly");
    }
}
