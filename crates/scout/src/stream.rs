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

use std::time::Duration;

use carbide_instrument::{Instrumentation, Outcome};
use carbide_uuid::machine::MachineId;
use libmlx::profile::error::MlxProfileError;
use rpc::forge::ScoutStreamApiBoundMessage;
use rpc::forge::scout_stream_api_bound_message::RegisterEvidence;
use rpc::protos::forge::{scout_stream_api_bound_message, scout_stream_scout_bound_message};
use rpc::protos::mlx_device as mlx_device_pb;
use tokio::sync::mpsc;

use crate::cfg::Options;
use crate::metrics::{ScoutStreamConnection, ScoutStreamReconnect, ScoutStreamResponseDropped};
use crate::mlx_access::{DirectMlxAccess, DirectMlxAccessError};
use crate::{client, mlx_device};

// ScoutStreamError represents errors that can
// occur during the life of a scout stream connection.
#[derive(Debug, thiserror::Error)]
enum ScoutStreamError {
    #[error("gRPC error: {0}")]
    Grpc(#[from] tonic::Status),
    #[error("transport error: {0}")]
    Transport(#[from] tonic::transport::Error),
    #[error("profile error: {0}")]
    Profile(#[from] MlxProfileError),
    #[error("connection lost")]
    ConnectionLost,
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("invalid URI: {0}")]
    InvalidUri(#[from] http::uri::InvalidUri),
    #[error("client initialization error: {0}")]
    ClientError(String),
}

// start_scout_stream spawns a background task that manages the streaming
// gRPC connection to carbide-api for scout stream operations.
pub(super) fn start_scout_stream(
    machine_id: MachineId,
    options: &Options,
    instrumentation: Instrumentation,
) -> tokio::task::JoinHandle<()> {
    let options = options.clone();
    tokio::spawn(async move {
        loop {
            tracing::info!(
                api_endpoint = %options.api,
                %machine_id,
                "scout stream starting",
            );

            match run_scout_stream_loop(machine_id, &options, &instrumentation).await {
                Ok(_) => {
                    tracing::info!(
                        api_endpoint = %options.api,
                        %machine_id,
                        "scout stream closed",
                    );
                }
                Err(e) => {
                    tracing::error!(
                        api_endpoint = %options.api,
                        %machine_id,
                        error = %e,
                        "scout stream error",
                    );
                }
            }
            instrumentation.emit(ScoutStreamReconnect {
                api_endpoint: options.api.clone(),
                machine_id,
            });
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    })
}

// run_scout_stream_loop establishes the scout stream connection,
// processing requests and reconnecting if the connection is closed.
async fn run_scout_stream_loop(
    machine_id: MachineId,
    options: &Options,
    instrumentation: &Instrumentation,
) -> Result<(), ScoutStreamError> {
    let mut client = client::create_forge_client(options).await.map_err(|e| {
        instrumentation.emit(ScoutStreamConnection {
            outcome: Outcome::Error,
        });
        ScoutStreamError::ClientError(e.to_string())
    })?;

    // Create channels for bidirectional streaming.
    let (tx, rx) = mpsc::channel::<ScoutStreamApiBoundMessage>(100);
    let request_stream = tokio_stream::wrappers::ReceiverStream::new(rx);

    // Send initial request with machine_id.
    let init_request = ScoutStreamApiBoundMessage {
        register_evidence: None,
        // Init doesn't take a flow_uuid.
        flow_uuid: None,
        payload: Some(scout_stream_api_bound_message::Payload::Init(
            rpc::protos::forge::ScoutStreamInitRequest {
                register_device_evidence_supported: true,
                machine_id: machine_id.into(),
            },
        )),
    };

    tx.send(init_request).await.map_err(|e| {
        ScoutStreamError::InvalidRequest(format!("scout stream failed to send init request: {e}"))
    })?;

    // Now create the response handler.
    let mut response_stream = client
        .scout_stream(request_stream)
        .await
        .map_err(|e| {
            instrumentation.emit(ScoutStreamConnection {
                outcome: Outcome::Error,
            });
            ScoutStreamError::from(e)
        })?
        .into_inner();

    instrumentation.emit(ScoutStreamConnection {
        outcome: Outcome::Ok,
    });

    tracing::info!(
        api_endpoint = %options.api,
        %machine_id,
        "scout stream connection established",
    );

    // ...and start processing streaming updates.
    while let Some(response) = response_stream.message().await? {
        if let Some(request) = response.payload {
            // In the current model, an incoming message must have a flow_uuid associated
            // with it. If it doesn't, reject the message.
            let flow_uuid_pb = response.flow_uuid.ok_or_else(|| {
                ScoutStreamError::InvalidRequest(
                    "cannot determine flow, flow_uuid empty from API".to_string(),
                )
            })?;

            let flow_uuid = flow_uuid_pb.try_into().map_err(|e| {
                ScoutStreamError::ClientError(format!("failed to convert flow_uuid: {e}"))
            })?;

            // Handle the oneof message type from the ScoutStreamScoutBoundMessage,
            // generating a follow-up ScoutStreamApiBoundMessage "response".
            let payload = handle_scout_stream_api_bound_message(
                flow_uuid,
                machine_id,
                request,
                response.identify_register_device,
                instrumentation,
            )
            .await;

            // And then send the response back to carbide-api.
            if let Err(e) = tx.send(payload).await {
                instrumentation.emit(ScoutStreamResponseDropped {
                    api_endpoint: options.api.clone(),
                    machine_id,
                    error: e.to_string(),
                });
                break;
            }
        }
    }

    Err(ScoutStreamError::ConnectionLost)
}

// handle_scout_stream_api_bound_message routes incoming oneof-based requests
// to the appropriate handler.
async fn handle_scout_stream_api_bound_message(
    flow_uuid: uuid::Uuid,
    machine_id: MachineId,
    request: scout_stream_scout_bound_message::Payload,
    identify_register_device: Option<scout_stream_scout_bound_message::RegisterDeviceIdentity>,
    instrumentation: &Instrumentation,
) -> ScoutStreamApiBoundMessage {
    tracing::info!(
        %flow_uuid,
        "[scout_stream] processing incoming request",
    );
    let mut evidence = None;
    let mut reply = match request {
        scout_stream_scout_bound_message::Payload::ScoutStreamAgentPingRequest(req) => {
            let response = handle_ping(machine_id, req);
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::ScoutStreamAgentPingResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceProfileSyncRequest(mut req) => {
            let device = req.device_id.clone();
            let response = with_register_access(
                &device,
                identify_register_device,
                &mut evidence,
                |target, access| {
                    req.device_id = target.to_string();
                    mlx_device::handle_profile_sync(req, access, instrumentation)
                },
            )
            .await
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceProfileSyncResponse {
                reply: Some(mlx_device_pb::mlx_device_profile_sync_response::Reply::Error(error)),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceProfileSyncResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceProfileCompareRequest(req) => {
            let device = req.device_id.clone();
            let response = with_direct_mlx_access(&device, |access| {
                mlx_device::handle_profile_compare(req, access, instrumentation)
            })
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceProfileCompareResponse {
                reply: Some(
                    mlx_device_pb::mlx_device_profile_compare_response::Reply::Error(error),
                ),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceProfileCompareResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceLockdownLockRequest(req) => {
            let device = req.device_id.clone();
            let response = with_direct_mlx_access(&device, |access| {
                mlx_device::handle_lockdown_lock(req, access, instrumentation)
            })
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceLockdownResponse {
                reply: Some(mlx_device_pb::mlx_device_lockdown_response::Reply::Error(
                    error,
                )),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceLockdownResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceLockdownUnlockRequest(req) => {
            let device = req.device_id.clone();
            let response = with_direct_mlx_access(&device, |access| {
                mlx_device::handle_lockdown_unlock(req, access, instrumentation)
            })
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceLockdownResponse {
                reply: Some(mlx_device_pb::mlx_device_lockdown_response::Reply::Error(
                    error,
                )),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceLockdownResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceLockdownStatusRequest(req) => {
            let device = req.device_id.clone();
            let response = with_direct_mlx_access(&device, |access| {
                mlx_device::handle_lockdown_status(req, access, instrumentation)
            })
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceLockdownResponse {
                reply: Some(mlx_device_pb::mlx_device_lockdown_response::Reply::Error(
                    error,
                )),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceLockdownResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceInfoDeviceRequest(req) => {
            let device = req.device_id.clone();
            let response = with_direct_mlx_access(&device, |access| {
                mlx_device::handle_info_device(req, access, instrumentation)
            })
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceInfoDeviceResponse {
                reply: Some(mlx_device_pb::mlx_device_info_device_response::Reply::Error(error)),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceInfoDeviceResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceInfoReportRequest(req) => {
            let response = with_direct_mlx_access("inventory", |access| {
                mlx_device::handle_info_report(req, access, instrumentation)
            })
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceInfoReportResponse {
                reply: Some(mlx_device_pb::mlx_device_info_report_response::Reply::Error(error)),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceInfoReportResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceRegistryListRequest(req) => {
            let response = mlx_device::handle_registry_list(req);
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceRegistryListResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceRegistryShowRequest(req) => {
            let response = mlx_device::handle_registry_show(req, instrumentation);
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceRegistryShowResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceConfigQueryRequest(req) => {
            let device = req.device_id.clone();
            let response = with_direct_mlx_access(&device, |access| {
                mlx_device::handle_config_query(req, access, instrumentation)
            })
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceConfigQueryResponse {
                reply: Some(mlx_device_pb::mlx_device_config_query_response::Reply::Error(error)),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceConfigQueryResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceConfigSetRequest(mut req) => {
            let device = req.device_id.clone();
            let response = with_register_access(
                &device,
                identify_register_device,
                &mut evidence,
                |target, access| {
                    req.device_id = target.to_string();
                    mlx_device::handle_config_set(req, access, instrumentation)
                },
            )
            .await
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceConfigSetResponse {
                reply: Some(mlx_device_pb::mlx_device_config_set_response::Reply::Error(
                    error,
                )),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceConfigSyncRequest(mut req) => {
            let device = req.device_id.clone();
            let response = with_register_access(
                &device,
                identify_register_device,
                &mut evidence,
                |target, access| {
                    req.device_id = target.to_string();
                    mlx_device::handle_config_sync(req, access, instrumentation)
                },
            )
            .await
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceConfigSyncResponse {
                reply: Some(mlx_device_pb::mlx_device_config_sync_response::Reply::Error(error)),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceConfigSyncResponse(response),
            )
        }
        scout_stream_scout_bound_message::Payload::MlxDeviceConfigCompareRequest(req) => {
            let device = req.device_id.clone();
            let response = with_direct_mlx_access(&device, |access| {
                mlx_device::handle_config_compare(req, access, instrumentation)
            })
            .unwrap_or_else(|error| mlx_device_pb::MlxDeviceConfigCompareResponse {
                reply: Some(mlx_device_pb::mlx_device_config_compare_response::Reply::Error(error)),
            });
            ScoutStreamApiBoundMessage::from_flow(
                flow_uuid,
                scout_stream_api_bound_message::Payload::MlxDeviceConfigCompareResponse(response),
            )
        }
    };
    reply.register_evidence = evidence;
    reply
}

/// Keep the direct claim from resolving the caller's PCI or MST locator through
/// the write to that same PCI function. Unprotected requests keep their locator.
async fn with_register_access<T>(
    device: &str,
    identify: Option<scout_stream_scout_bound_message::RegisterDeviceIdentity>,
    evidence: &mut Option<RegisterEvidence>,
    handle: impl FnOnce(&str, &mut DirectMlxAccess) -> Result<T, mlx_device_pb::MlxDeviceStreamError>,
) -> Result<T, mlx_device_pb::MlxDeviceStreamError> {
    *evidence = Some(RegisterEvidence::RegisterWriteSkipped(()));
    let mut access = acquire_access(device)?;
    // A lost tool result must retain the reservation even if we were still
    // checking the target or querying its current configuration.
    *evidence = None;
    let mut identified = None;
    let response = async {
        if let Some(required) = identify {
            let mut info = libmlx::device::discovery::discover_pci_device_bounded(device)
                .await
                .map_err(|error| {
                    access.observe_error(&error);
                    stream_error(error)
                })?;
            use carbide_libmlx_model::device::identity::MlxDeviceSelector;
            info.base_mac = info
                .base_mac
                .filter(|mac| MlxDeviceSelector::Mac(*mac).validate().is_ok());
            info.base_guid = info
                .base_guid
                .filter(|guid| MlxDeviceSelector::Guid(guid.clone()).validate().is_ok());
            if (required.require_base_mac && info.base_mac.is_none())
                || (required.require_base_guid && info.base_guid.is_none())
                || (info.base_mac.is_none() && info.base_guid.is_none())
            {
                return Err(stream_error(
                    "register target is missing a base MAC or GUID required by the saved NIC approvals",
                ));
            }
            identified = Some(info);
        }
        let target = identified.as_ref().map_or(device, |info| info.pci_name.as_str());
        handle(target, &mut access)
    }.await;
    finish_access(device, access)?;
    *evidence = if response.is_err() {
        Some(RegisterEvidence::RegisterWriteSkipped(()))
    } else {
        identified.map(|info| RegisterEvidence::RegisterDevice(info.into()))
    };
    response
}

fn stream_error(message: impl std::fmt::Display) -> mlx_device_pb::MlxDeviceStreamError {
    mlx_device_pb::MlxDeviceStreamError {
        status: mlx_device_pb::MlxDeviceStreamErrorStatus::Internal.into(),
        message: message.to_string(),
    }
}

fn acquire_access(device: &str) -> Result<DirectMlxAccess, mlx_device_pb::MlxDeviceStreamError> {
    let config = libmlx::firmware::operation::SupervisorConfig::from_env().map_err(stream_error)?;
    DirectMlxAccess::acquire(&config, device).map_err(stream_error)
}

fn finish_access(
    device: &str,
    access: DirectMlxAccess,
) -> Result<(), mlx_device_pb::MlxDeviceStreamError> {
    match access.finish() {
        Ok(()) => Ok(()),
        Err(DirectMlxAccessError::Release(error)) => {
            tracing::warn!(device_id = device, %error, "direct MLX command completed but claim release failed");
            Ok(())
        }
        Err(error) => Err(stream_error(error)),
    }
}

/// Finish after the handler has inspected the typed tool result.
fn with_direct_mlx_access<T>(
    device: &str,
    handle: impl FnOnce(&mut DirectMlxAccess) -> T,
) -> Result<T, mlx_device_pb::MlxDeviceStreamError> {
    let mut access = acquire_access(device)?;
    let response = handle(&mut access);
    finish_access(device, access)?;
    Ok(response)
}

// handle_ping handles a scout stream agent ping
fn handle_ping(
    machine_id: MachineId,
    _request: rpc::forge::ScoutStreamAgentPingRequest,
) -> rpc::forge::ScoutStreamAgentPingResponse {
    tracing::info!("[scout_stream::ping] ping requested",);

    rpc::forge::ScoutStreamAgentPingResponse {
        reply: Some(rpc::forge::scout_stream_agent_ping_response::Reply::Pong(
            format!("pong from {machine_id}"),
        )),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Stdio;

    use carbide_instrument::testing::capture_logs;
    use libmlx::firmware::operation::{DirectMlxClaim, SupervisorConfig};
    use tokio::process::Command;
    use tokio::time::timeout;

    use super::*;

    const CHILD_DIRECTORY: &str = "SCOUT_STREAM_CLAIM_TEST_DIRECTORY";
    // The register test exercises two full vendor retry intervals in one child.
    const CHILD_TIMEOUT: Duration = Duration::from_secs(20);

    /// Give each exact test its own environment and private claim directory.
    /// The parent checks the child result; only the child runs the test body.
    async fn isolated_stream_test_directory(
        test_name: &str,
        with_device_query: bool,
    ) -> Option<PathBuf> {
        if let Some(directory) = std::env::var_os(CHILD_DIRECTORY) {
            return Some(directory.into());
        }

        // Environment overrides belong only to the child. It also creates
        // its executable fixture without concurrent tests forking during
        // the write and retaining a descriptor that can cause ETXTBSY.
        let directory = match std::env::var_os("LIBMLX_TEST_STATE_DIRECTORY") {
            Some(root) => tempfile::tempdir_in(root),
            None => tempfile::tempdir(),
        }
        .expect("create private stream fixture");
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(directory.path().join("tools")).unwrap();
        let log_path = directory.path().join("child.log");
        let log = fs::File::create(&log_path).unwrap();
        let executable = std::env::current_exe().unwrap();
        // Only the card identification test runs a bounded device query, which
        // needs the firmware supervisor installed beside the child executable.
        let bin = if with_device_query {
            let deps = executable.parent().unwrap();
            let bin = tempfile::tempdir_in(deps).unwrap();
            fs::hard_link(&executable, bin.path().join("scout")).unwrap();
            let helper = deps
                .ancestors()
                .nth(4)
                .unwrap()
                .join("mlx-firmware-supervisor");
            fs::hard_link(helper, bin.path().join("mlx-firmware-supervisor"))
                .expect("build the firmware supervisor before running Scout tests");
            Some(bin)
        } else {
            None
        };
        let child_scout = bin
            .as_ref()
            .map_or(executable, |dir| dir.path().join("scout"));
        let mut child = Command::new(child_scout)
            .args(["--exact", test_name, "--nocapture"])
            .env(CHILD_DIRECTORY, directory.path())
            .env(
                "MLX_FIRMWARE_STATE_DIRECTORY",
                directory.path().join("state"),
            )
            .env("MLX_FIRMWARE_SUPERVISOR_LAUNCH", "standalone")
            .env("PATH", directory.path().join("tools"))
            .env("TMPDIR", directory.path())
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .expect("start isolated stream test");
        let result = timeout(CHILD_TIMEOUT, child.wait()).await;
        let status = match result {
            Ok(Ok(status)) => status,
            error => {
                // Reap even if the process exits between timeout and kill.
                let stop_result = child.start_kill();
                let reap_result = timeout(CHILD_TIMEOUT, child.wait()).await;
                panic!(
                    "isolated stream test did not finish: {error:?}; stop: {stop_result:?}; reap: {reap_result:?}\n{}",
                    fs::read_to_string(&log_path).unwrap()
                );
            }
        };
        let output = fs::read_to_string(log_path).unwrap();
        assert!(
            status.success() && output.contains("1 passed; 0 failed"),
            "isolated stream test failed: {status}\n{output}"
        );
        None
    }

    /// An occupied host claim must stop the actual admin stream before even
    /// probing flint, including when the requested PCI function is different.
    #[tokio::test]
    async fn occupied_claim_blocks_admin_stream_lock_before_tool_execution() {
        let Some(directory) = isolated_stream_test_directory(
            "stream::tests::occupied_claim_blocks_admin_stream_lock_before_tool_execution",
            false,
        )
        .await
        else {
            return;
        };

        // A guard regression must still select this fake instead of falling
        // through flint's absolute-path candidates. Every probe is recorded.
        let tool = directory.join("tools/flint");
        fs::write(
            &tool,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$SCOUT_STREAM_CLAIM_TEST_DIRECTORY/tool-calls"
if [ "$#" -eq 1 ] && [ "$1" = '--version' ]; then
    printf '%s\n' 'flint, fixture'
    exit 0
fi
printf '%s\n' 'unexpected fake flint command' >&2
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();

        let config = SupervisorConfig::from_env().unwrap();
        let claim = DirectMlxClaim::acquire(&config, "ffff:fe:1e.0").unwrap();
        let marker = config.state_directory.join("mutation.json");
        let original_claim = fs::read(&marker).unwrap();
        let flow_uuid = uuid::Uuid::new_v4();
        let machine_id = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
            .parse()
            .unwrap();
        let request = scout_stream_scout_bound_message::Payload::MlxDeviceLockdownLockRequest(
            mlx_device_pb::MlxDeviceLockdownLockRequest {
                device_id: "ffff:fe:1f.0".into(),
                key: "0123456789abcdef".into(),
            },
        );
        let response = handle_scout_stream_api_bound_message(
            flow_uuid,
            machine_id,
            request.clone(),
            None,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await;

        assert_eq!(response.flow_uuid, Some(flow_uuid.into()));
        let Some(scout_stream_api_bound_message::Payload::MlxDeviceLockdownResponse(response)) =
            response.payload
        else {
            panic!("expected the matching lockdown response");
        };
        let Some(mlx_device_pb::mlx_device_lockdown_response::Reply::Error(error)) = response.reply
        else {
            panic!("occupied claim must reject the stream mutation");
        };
        assert_eq!(
            error.status,
            mlx_device_pb::MlxDeviceStreamErrorStatus::Internal as i32
        );
        assert!(
            error
                .message
                .contains("cannot acquire direct MLX hardware access")
        );
        assert!(!directory.join("tool-calls").exists());
        assert_eq!(fs::read(&marker).unwrap(), original_claim);
        claim.release().unwrap();

        // Releasing the owner must allow this same request to reach flint.
        // A settled vendor failure must then remove the new direct claim.
        let response = handle_scout_stream_api_bound_message(
            flow_uuid,
            machine_id,
            request,
            None,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await;
        assert_eq!(response.flow_uuid, Some(flow_uuid.into()));
        let Some(scout_stream_api_bound_message::Payload::MlxDeviceLockdownResponse(response)) =
            response.payload
        else {
            panic!("expected the matching lockdown response after release");
        };
        let Some(mlx_device_pb::mlx_device_lockdown_response::Reply::Error(error)) = response.reply
        else {
            panic!("the fake vendor command must fail");
        };
        assert_eq!(
            error.status,
            mlx_device_pb::MlxDeviceStreamErrorStatus::Internal as i32
        );
        assert_eq!(
            error.message,
            "lockdown lock failed: command execution failed: hw_access disable failed: exit status: 1"
        );
        assert_eq!(
            fs::read_to_string(directory.join("tool-calls")).unwrap(),
            "--version\n-d ffff:fe:1f.0 hw_access disable 0123456789abcdef\n"
        );
        assert!(!marker.exists());
    }

    /// Scout must identify and mutate the PCI function behind an MST alias under one
    /// hardware claim. An unusable lookup must not enter the register handler.
    #[tokio::test]
    async fn register_target_is_observed_under_the_writers_claim() {
        let Some(directory) = isolated_stream_test_directory(
            "stream::tests::register_target_is_observed_under_the_writers_claim",
            true,
        )
        .await
        else {
            return;
        };
        let locator = "/dev/mst/mt4129_pciconf0";
        let mst = directory.join("tools/mst");
        fs::write(&mst, r#"#!/bin/sh
test "$1" = status && test -f "$MLX_FIRMWARE_STATE_DIRECTORY/mutation.json" || exit 2
printf '%s\n' '/dev/mst/mt4129_pciconf0 - PCI configuration cycles access.' '  domain:bus:dev.fn=0001:AB:00.1'
"#).unwrap();
        fs::set_permissions(mst, fs::Permissions::from_mode(0o700)).unwrap();
        let tool = directory.join("tools/mlxfwmanager");
        fs::write(&tool, r#"#!/bin/sh
test -f "$MLX_FIRMWARE_STATE_DIRECTORY/mutation.json" || exit 2
test "$1" = "--dev" && test "$2" = "0001:ab:00.1" || exit 3
if test -f "$SCOUT_STREAM_CLAIM_TEST_DIRECTORY/mismatch"; then
  printf '%s' '<Devices><Device pciName="AB:00.1" type="ConnectX7"><GUIDs Base_Guid="0011223344556677"/></Device></Devices>'
elif test -f "$SCOUT_STREAM_CLAIM_TEST_DIRECTORY/identify"; then
  printf '%s' '<Devices><Device pciName="/dev/mst/mt4129_pciconf0" type="ConnectX7"><GUIDs Base_Guid="0011223344556677"/><MACs Base_Mac="000000000000"/></Device></Devices>'
else
  printf '%s' '<Devices><Device pciName="/dev/mst/mt4129_pciconf0" type="ConnectX7"/></Devices>'
fi
"#).unwrap();
        fs::set_permissions(tool, fs::Permissions::from_mode(0o700)).unwrap();
        let mut evidence = None;
        let guid = scout_stream_scout_bound_message::RegisterDeviceIdentity {
            require_base_mac: false,
            require_base_guid: true,
        };
        let err = with_register_access::<()>(locator, Some(guid), &mut evidence, |_, _| {
            panic!("unknown target reached writer")
        })
        .await
        .unwrap_err();
        assert!(
            err.message.contains("required by the saved NIC approvals"),
            "{}",
            err.message
        );
        assert!(matches!(
            evidence,
            Some(RegisterEvidence::RegisterWriteSkipped(()))
        ));

        fs::write(directory.join("identify"), "").unwrap();
        // A MAC-only legacy approval on the same host also needs a comparable MAC.
        let mixed = scout_stream_scout_bound_message::RegisterDeviceIdentity {
            require_base_mac: true,
            ..guid
        };
        assert!(
            with_register_access::<()>(locator, Some(mixed), &mut evidence, |_, _| panic!(
                "missing MAC reached writer"
            ))
            .await
            .is_err()
        );
        assert!(matches!(
            evidence,
            Some(RegisterEvidence::RegisterWriteSkipped(()))
        ));
        // A usable GUID on the same bus/slot/function in another domain must
        // not authorize a write or invalidate the other card's saved approval.
        let mismatch = directory.join("mismatch");
        fs::write(&mismatch, "").unwrap();
        let error = with_register_access::<()>(locator, Some(guid), &mut evidence, |_, _| {
            panic!("wrong physical function reached writer")
        })
        .await
        .unwrap_err();
        assert!(
            error.message.contains(
                "requested PCI function 0001:ab:00.1, but mlxfwmanager reported 0000:ab:00.1"
            ),
            "{}",
            error.message
        );
        assert!(matches!(
            evidence,
            Some(RegisterEvidence::RegisterWriteSkipped(()))
        ));
        fs::remove_file(mismatch).unwrap();

        with_register_access(locator, Some(guid), &mut evidence, |target, _| {
            assert_eq!(target, "0001:ab:00.1");
            assert!(directory.join("state/mutation.json").is_file());
            Ok(())
        })
        .await
        .unwrap();
        let Some(RegisterEvidence::RegisterDevice(device)) = evidence else {
            panic!("missing register target")
        };
        assert_eq!(device.pci_name, "0001:ab:00.1");
        assert_eq!(device.base_guid.as_deref(), Some("0011223344556677"));
        assert!(device.base_mac.is_empty());
        // Exercise the actual dispatcher and writer validation. Discovering the
        // card cannot turn an unknown registry into an uncertain register write.
        let rejected = handle_scout_stream_api_bound_message(
            uuid::Uuid::new_v4(),
            "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
                .parse()
                .unwrap(),
            scout_stream_scout_bound_message::Payload::MlxDeviceConfigSetRequest(
                mlx_device_pb::MlxDeviceConfigSetRequest {
                    device_id: locator.into(),
                    registry_name: "unknown-registry".into(),
                    assignments: vec![],
                },
            ),
            Some(guid),
            &Instrumentation::noop(),
        )
        .await;
        assert!(matches!(
            rejected.register_evidence,
            Some(RegisterEvidence::RegisterWriteSkipped(()))
        ));
        let Some(scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(response)) =
            rejected.payload
        else {
            panic!("wrong response to ConfigSet");
        };
        assert!(
            matches!(response.reply, Some(mlx_device_pb::mlx_device_config_set_response::Reply::Error(e)) if e.message.contains("config registry not found"))
        );
        // Both writers can reject a malformed assignment before mlxconfig. The
        // rejection also carries that evidence when the caller needed no identity.
        let invalid = mlx_device_pb::VariableAssignment {
            variable_name: "NUM_OF_VFS[not-an-index]".into(),
            value: "1".into(),
        };
        for (request, identity) in [
            (
                scout_stream_scout_bound_message::Payload::MlxDeviceConfigSetRequest(
                    mlx_device_pb::MlxDeviceConfigSetRequest {
                        device_id: locator.into(),
                        registry_name: "mlx_generic".into(),
                        assignments: vec![invalid.clone()],
                    },
                ),
                None,
            ),
            (
                scout_stream_scout_bound_message::Payload::MlxDeviceConfigSyncRequest(
                    mlx_device_pb::MlxDeviceConfigSyncRequest {
                        device_id: locator.into(),
                        registry_name: "mlx_generic".into(),
                        assignments: vec![invalid],
                    },
                ),
                Some(guid),
            ),
        ] {
            let reply = handle_scout_stream_api_bound_message(
                uuid::Uuid::new_v4(),
                "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
                    .parse()
                    .unwrap(),
                request,
                identity,
                &Instrumentation::noop(),
            )
            .await;
            assert!(matches!(
                reply.register_evidence,
                Some(RegisterEvidence::RegisterWriteSkipped(()))
            ));
        }
        assert!(!directory.join("state/mutation.json").exists());
    }

    /// Failed register commands release the Core reservation only if no writing
    /// process started and Scout confirmed the host's tools have stopped.
    #[tokio::test]
    async fn register_commands_report_whether_a_write_started() {
        use scout_stream_scout_bound_message::Payload;

        let Some(directory) = isolated_stream_test_directory(
            "stream::tests::register_commands_report_whether_a_write_started",
            false,
        )
        .await
        else {
            return;
        };
        let device = "ffff:fe:1f.0";
        let manager = directory.join("tools/mlxfwmanager");
        fs::write(
            &manager,
            r#"#!/bin/sh
if test -f "$SCOUT_STREAM_CLAIM_TEST_DIRECTORY/reject-filter"; then
    printf 'invalid xml'
    exit 1
fi
printf '<Devices><Device pciName="%s" type="BlueField3"/></Devices>' "$2"
"#,
        )
        .unwrap();
        fs::set_permissions(manager, fs::Permissions::from_mode(0o700)).unwrap();
        let mlxconfig = directory.join("tools/mlxconfig");
        fs::write(&mlxconfig, r#"#!/bin/sh
if test "$4" = set; then
    printf 'set' >> "$SCOUT_STREAM_CLAIM_TEST_DIRECTORY/writes"
    if test -f "$SCOUT_STREAM_CLAIM_TEST_DIRECTORY/remove-after-write"; then
        /bin/rm "$0" || exit 2
    fi
    exit 1
fi
if test -f "$SCOUT_STREAM_CLAIM_TEST_DIRECTORY/reject-query"; then
    printf '{' > "$5"
else
    printf '{"Device #1":{"device":"%s","description":"","name":"fixture","device_type":"BlueField3","tlv_configuration":{"NUM_OF_VFS":{"current_value":0,"default_value":0,"modified":false,"next_value":0,"read_only":false}}}}' "$2" > "$5"
fi
"#).unwrap();
        fs::set_permissions(mlxconfig, fs::Permissions::from_mode(0o700)).unwrap();
        let profile =
            Payload::MlxDeviceProfileSyncRequest(mlx_device_pb::MlxDeviceProfileSyncRequest {
                device_id: device.into(),
                profile_name: "profile".into(),
                serializable_profile: Some(mlx_device_pb::SerializableMlxConfigProfile {
                    name: "profile".into(),
                    registry_name: "mlx_generic".into(),
                    config: [("SRIOV_EN".into(), "true".into())].into(),
                    ..Default::default()
                }),
            });
        let assignments = vec![mlx_device_pb::VariableAssignment {
            variable_name: "NUM_OF_VFS".into(),
            value: "1".into(),
        }];
        let set = Payload::MlxDeviceConfigSetRequest(mlx_device_pb::MlxDeviceConfigSetRequest {
            device_id: device.into(),
            registry_name: "mlx_generic".into(),
            assignments: assignments.clone(),
        });
        let sync = Payload::MlxDeviceConfigSyncRequest(mlx_device_pb::MlxDeviceConfigSyncRequest {
            device_id: device.into(),
            registry_name: "mlx_generic".into(),
            assignments,
        });
        for (request, fault, expected_error, expected_write) in [
            // Profile validation rejected a settled discovery result before mlxconfig.
            (profile, "reject-filter", "failed to discover device", false),
            // ConfigSet also validates the registry filter before its first write.
            (
                set.clone(),
                "reject-filter",
                "failed to discover device",
                false,
            ),
            // A malformed query result cannot have changed the register.
            (sync.clone(), "reject-query", "failed to parse JSON", false),
            // A set may have altered the device before the vendor returned failure.
            (sync, "reject-set", "command execution failed", true),
            // Failed spawns on later retries cannot undo a ConfigSet that reached the tool.
            (set, "remove-after-write", "I/O error", true),
        ] {
            let path = directory.join(fault);
            fs::write(&path, "").unwrap();
            let reply = handle_scout_stream_api_bound_message(
                uuid::Uuid::new_v4(),
                "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
                    .parse()
                    .unwrap(),
                request,
                None,
                &Instrumentation::noop(),
            )
            .await;
            let error = match reply.payload.unwrap() {
                scout_stream_api_bound_message::Payload::MlxDeviceProfileSyncResponse(r) => {
                    match r.reply.unwrap() {
                        mlx_device_pb::mlx_device_profile_sync_response::Reply::Error(e) => e,
                        _ => panic!("profile sync unexpectedly succeeded"),
                    }
                }
                scout_stream_api_bound_message::Payload::MlxDeviceConfigSyncResponse(r) => {
                    match r.reply.unwrap() {
                        mlx_device_pb::mlx_device_config_sync_response::Reply::Error(e) => e,
                        _ => panic!("config sync unexpectedly succeeded"),
                    }
                }
                scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(r) => {
                    match r.reply.unwrap() {
                        mlx_device_pb::mlx_device_config_set_response::Reply::Error(e) => e,
                        _ => panic!("config set unexpectedly succeeded"),
                    }
                }
                _ => panic!("wrong response"),
            };
            assert!(
                error.message.contains(expected_error),
                "{fault}: {}",
                error.message
            );
            let writes = directory.join("writes");
            assert_eq!(writes.exists(), expected_write, "{fault}");
            if expected_write {
                fs::remove_file(writes).unwrap();
            }
            assert_eq!(
                reply.register_evidence,
                (!expected_write).then_some(RegisterEvidence::RegisterWriteSkipped(())),
                "{fault}"
            );
            assert!(!directory.join("state/mutation.json").exists());
            fs::remove_file(path).unwrap();
        }

        // A filter query can also lose its child status. Even before any write,
        // the wire evidence and the durable local claim must both retain exclusion.
        let mut evidence = None;
        let result = with_register_access::<()>(device, None, &mut evidence, |_, access| {
            access.observe_error(&libmlx::runner::error::MlxRunnerError::ProcessUnsettled {
                command: "mlxfwmanager".into(),
                source: std::io::Error::other("lost wait status"),
            });
            Err(stream_error("filter query failed"))
        })
        .await;
        assert!(result.is_err());
        assert!(evidence.is_none());
        assert!(directory.join("state/mutation.json").is_file());
    }

    /// A failed unlink cannot replace a completed handler's success response
    /// with an error that could prompt the caller to repeat its mutation.
    #[tokio::test]
    async fn claim_release_failure_preserves_completed_stream_response() {
        let Some(directory) = isolated_stream_test_directory(
            "stream::tests::claim_release_failure_preserves_completed_stream_response",
            false,
        )
        .await
        else {
            return;
        };

        let config = SupervisorConfig::from_env().unwrap();
        let retained_state = directory.join("retained-state");
        let expected = mlx_device_pb::MlxDeviceLockdownResponse {
            reply: Some(
                mlx_device_pb::mlx_device_lockdown_response::Reply::StatusReport(
                    mlx_device_pb::StatusReport {
                        device_id: "ffff:fe:1f.0".into(),
                        status: mlx_device_pb::LockStatus::Locked.into(),
                        timestamp: "2026-10-23T00:00:00Z".into(),
                    },
                ),
            ),
        };

        let logs = capture_logs(|| {
            let response = with_direct_mlx_access("ffff:fe:1f.0", |_| {
                assert!(config.state_directory.join("mutation.json").is_file());
                // Moving the directory preserves the claim but makes unlink at
                // its original path fail, even when the test runs as root.
                fs::rename(&config.state_directory, &retained_state).unwrap();
                expected.clone()
            })
            .unwrap();
            assert_eq!(response, expected);
        });

        assert!(!config.state_directory.exists());
        assert!(retained_state.join("mutation.json").is_file());
        let warning = logs
            .iter()
            .find(|log| log.message == "direct MLX command completed but claim release failed")
            .expect("release failure is logged without replacing the response");
        assert_eq!(warning.level, tracing::Level::WARN);
        assert_eq!(warning.field("device_id"), Some("ffff:fe:1f.0"));
        assert!(
            warning
                .field("error")
                .expect("release error field")
                .contains("No such file or directory")
        );
    }
}
