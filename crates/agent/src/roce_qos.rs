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

//! Apply Interface `roceConfig` trust/PFC on DPU physical uplinks (`p0`/`p1`).
//!
//! Representors (`pf0hpf` / `pf0vfN`) are not valid `mlnx_qos` targets. Desired
//! state is aggregated per uplink; conflicting Interface values are rejected
//! upstream in Core/REST validate.
//!
//! Containerized agents do not run `mlnx_qos` themselves (no hostNetwork). They
//! dial a co-located `roce-qos-mode` helper over a hostPath unix socket; that
//! helper owns hostNetwork and the OFED tool mounts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use ::rpc::forge as rpc;
use eyre::WrapErr;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;

const MLNX_QOS_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(15);

/// Desired RoCE runtime QoS for one physical uplink.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct DesiredRoceQos {
    pub trust: String,
    pub pfc_mask: [u8; 8],
}

impl DesiredRoceQos {
    fn from_flat(config: &rpc::FlatInterfaceRoceConfig) -> Self {
        let trust = config
            .trust_mode
            .and_then(
                |mode| match rpc::InstanceInterfaceRoceTrustMode::try_from(mode) {
                    Ok(rpc::InstanceInterfaceRoceTrustMode::Dscp) => Some("dscp".to_string()),
                    Ok(rpc::InstanceInterfaceRoceTrustMode::Pcp) => Some("pcp".to_string()),
                    Ok(rpc::InstanceInterfaceRoceTrustMode::Unspecified) | Err(_) => None,
                },
            )
            .unwrap_or_else(|| "dscp".to_string());
        let mut pfc_mask = [0u8; 8];
        for priority in &config.pfc_priorities {
            if *priority <= 7 {
                pfc_mask[*priority as usize] = 1;
            }
        }
        Self { trust, pfc_mask }
    }

    fn clear() -> Self {
        Self {
            trust: "dscp".to_string(),
            pfc_mask: [0; 8],
        }
    }

    fn pfc_arg(&self) -> String {
        self.pfc_mask
            .iter()
            .map(|bit| bit.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Physical uplink for flat interface RoCE apply.
///
/// This release programs PF0-family Interfaces on `p0`. Dual-port `p1` mapping
/// needs port identity on the flat config and is not implemented yet.
pub(super) fn uplink_netdev(_interface: &rpc::FlatInterfaceConfig) -> &'static str {
    "p0"
}

/// Builds `mlnx_qos` argv for a desired state (without the binary name).
pub(super) fn mlnx_qos_args(netdev: &str, desired: &DesiredRoceQos) -> Vec<String> {
    vec![
        "-i".to_string(),
        netdev.to_string(),
        "--trust".to_string(),
        desired.trust.clone(),
        "--pfc".to_string(),
        desired.pfc_arg(),
    ]
}

/// Aggregates flat Interface `roceConfig` into one desired state per uplink.
pub(super) fn desired_by_uplink(
    network: &rpc::ManagedHostNetworkConfigResponse,
) -> BTreeMap<String, DesiredRoceQos> {
    let mut desired: BTreeMap<String, DesiredRoceQos> = BTreeMap::new();
    let interfaces = network
        .admin_interface
        .iter()
        .chain(network.tenant_interfaces.iter());
    for interface in interfaces {
        let Some(config) = interface.interface_roce_config.as_ref() else {
            continue;
        };
        let uplink = uplink_netdev(interface).to_string();
        let next = DesiredRoceQos::from_flat(config);
        if let Some(existing) = desired.get(&uplink) {
            if existing != &next {
                tracing::warn!(
                    uplink = %uplink,
                    "conflicting roceConfig on uplink; using first value (Core should have rejected)"
                );
                continue;
            }
        } else {
            desired.insert(uplink, next);
        }
    }
    desired
}

async fn apply_mlnx_qos(netdev: &str, desired: &DesiredRoceQos) -> eyre::Result<()> {
    let args = mlnx_qos_args(netdev, desired);
    let mut cmd = Command::new("mlnx_qos");
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(MLNX_QOS_TIMEOUT, cmd.output())
        .await
        .map_err(|_| eyre::eyre!("mlnx_qos timed out after {MLNX_QOS_TIMEOUT:?}"))?
        .map_err(|err| eyre::eyre!("failed to spawn mlnx_qos: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(eyre::eyre!(
            "mlnx_qos {} failed ({}): {stderr}",
            args.join(" "),
            output.status
        ));
    }
    Ok(())
}

/// Applies or clears RoCE QoS on uplinks that NICo manages.
///
/// `last_applied` is owned by the caller (agent main loop or roce-qos helper).
/// Entries missing from `desired` are cleared only if previously applied
/// successfully.
pub(super) async fn ensure_for_network_config(
    network: &rpc::ManagedHostNetworkConfigResponse,
    last_applied: &mut BTreeMap<String, DesiredRoceQos>,
) -> eyre::Result<()> {
    let desired = desired_by_uplink(network);
    ensure_desired(&desired, last_applied).await
}

async fn ensure_desired(
    desired: &BTreeMap<String, DesiredRoceQos>,
    last_applied: &mut BTreeMap<String, DesiredRoceQos>,
) -> eyre::Result<()> {
    for (uplink, next) in desired {
        if last_applied.get(uplink) == Some(next) {
            continue;
        }
        apply_mlnx_qos(uplink, next).await?;
        last_applied.insert(uplink.clone(), next.clone());
    }

    let stale: Vec<String> = last_applied
        .keys()
        .filter(|uplink| !desired.contains_key(*uplink))
        .cloned()
        .collect();
    for uplink in stale {
        let clear = DesiredRoceQos::clear();
        apply_mlnx_qos(&uplink, &clear).await?;
        last_applied.remove(&uplink);
    }

    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
struct SocketRequest {
    desired: BTreeMap<String, DesiredRoceQos>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SocketResponse {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Ensures uplink QoS by dialing the hostNetwork helper over `socket_path`.
pub(crate) async fn ensure_via_socket(
    network: &rpc::ManagedHostNetworkConfigResponse,
    socket_path: &Path,
) -> eyre::Result<()> {
    let desired = desired_by_uplink(network);
    let request = SocketRequest { desired };
    let line = serde_json::to_string(&request).wrap_err("serialize roce-qos request")?;

    let connect = UnixStream::connect(socket_path);
    let mut stream = tokio::time::timeout(SOCKET_IO_TIMEOUT, connect)
        .await
        .map_err(|_| {
            eyre::eyre!(
                "timed out connecting to roce-qos helper at {}",
                socket_path.display()
            )
        })?
        .wrap_err_with(|| format!("connect to roce-qos helper at {}", socket_path.display()))?;

    tokio::time::timeout(SOCKET_IO_TIMEOUT, async {
        stream.write_all(line.as_bytes()).await?;
        stream.write_all(b"\n").await?;
        stream.flush().await?;
        let mut reader = BufReader::new(&mut stream);
        let mut response_line = String::new();
        reader.read_line(&mut response_line).await?;
        let response: SocketResponse = serde_json::from_str(response_line.trim())
            .wrap_err("parse roce-qos helper response")?;
        if response.ok {
            Ok(())
        } else {
            Err(eyre::eyre!(
                "roce-qos helper failed: {}",
                response.error.unwrap_or_else(|| "unknown error".into())
            ))
        }
    })
    .await
    .map_err(|_| eyre::eyre!("timed out talking to roce-qos helper"))?
}

/// Runs the hostNetwork helper that owns `mlnx_qos` apply/clear.
pub(crate) async fn run_helper(socket_path: PathBuf) -> eyre::Result<()> {
    if let Some(parent) = socket_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .wrap_err_with(|| format!("create roce-qos socket dir {}", parent.display()))?;
    }
    if let Err(err) = tokio::fs::remove_file(&socket_path).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        return Err(err)
            .wrap_err_with(|| format!("remove old roce-qos socket {}", socket_path.display()));
    }
    let listener = UnixListener::bind(&socket_path)
        .wrap_err_with(|| format!("bind roce-qos socket {}", socket_path.display()))?;
    // Allow the agent container (different uid) to dial the hostPath socket.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o666);
        std::fs::set_permissions(&socket_path, perms)
            .wrap_err_with(|| format!("chmod roce-qos socket {}", socket_path.display()))?;
    }
    tracing::info!(path = %socket_path.display(), "roce-qos helper listening");

    let mut last_applied = BTreeMap::new();
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .wrap_err("accept roce-qos helper connection")?;
        if let Err(err) = handle_client(stream, &mut last_applied).await {
            tracing::error!(error = format!("{err:#}"), "roce-qos helper request failed");
        }
    }
}

async fn handle_client(
    mut stream: UnixStream,
    last_applied: &mut BTreeMap<String, DesiredRoceQos>,
) -> eyre::Result<()> {
    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .await
        .wrap_err("read roce-qos request")?;
    let request: SocketRequest =
        serde_json::from_str(line.trim()).wrap_err("parse roce-qos request")?;
    let response = match ensure_desired(&request.desired, last_applied).await {
        Ok(()) => SocketResponse {
            ok: true,
            error: None,
        },
        Err(err) => SocketResponse {
            ok: false,
            error: Some(format!("{err:#}")),
        },
    };
    let out = serde_json::to_string(&response).wrap_err("serialize roce-qos response")?;
    stream.write_all(out.as_bytes()).await?;
    stream.write_all(b"\n").await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    #[test]
    fn desired_from_flat_defaults_trust_to_dscp() {
        let config = rpc::FlatInterfaceRoceConfig {
            trust_mode: None,
            pfc_priorities: vec![3],
        };
        let desired = DesiredRoceQos::from_flat(&config);
        assert_eq!(desired.trust, "dscp");
        assert_eq!(desired.pfc_mask[3], 1);
    }

    #[test]
    fn mlnx_qos_args_target_physical_uplink() {
        value_scenarios! {
            run = |desired: DesiredRoceQos| mlnx_qos_args("p0", &desired);
            "DSCP with PFC on priority 3" {
                DesiredRoceQos {
                    trust: "dscp".into(),
                    pfc_mask: [0, 0, 0, 1, 0, 0, 0, 0],
                } => vec![
                    "-i".into(),
                    "p0".into(),
                    "--trust".into(),
                    "dscp".into(),
                    "--pfc".into(),
                    "0,0,0,1,0,0,0,0".into(),
                ]
            }
            "PCP with PFC disabled" {
                DesiredRoceQos {
                    trust: "pcp".into(),
                    pfc_mask: [0; 8],
                } => vec![
                    "-i".into(),
                    "p0".into(),
                    "--trust".into(),
                    "pcp".into(),
                    "--pfc".into(),
                    "0,0,0,0,0,0,0,0".into(),
                ]
            }
        }
    }

    #[test]
    fn desired_by_uplink_aggregates_pf_and_vf() {
        let network = rpc::ManagedHostNetworkConfigResponse {
            admin_interface: Some(rpc::FlatInterfaceConfig {
                interface_roce_config: Some(rpc::FlatInterfaceRoceConfig {
                    trust_mode: Some(rpc::InstanceInterfaceRoceTrustMode::Dscp as i32),
                    pfc_priorities: vec![3],
                }),
                ..Default::default()
            }),
            tenant_interfaces: vec![rpc::FlatInterfaceConfig {
                interface_roce_config: Some(rpc::FlatInterfaceRoceConfig {
                    trust_mode: Some(rpc::InstanceInterfaceRoceTrustMode::Dscp as i32),
                    pfc_priorities: vec![3],
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let desired = desired_by_uplink(&network);
        assert_eq!(desired.len(), 1);
        assert_eq!(
            desired.get("p0").map(|d| d.pfc_mask),
            Some([0, 0, 0, 1, 0, 0, 0, 0])
        );
    }
}
