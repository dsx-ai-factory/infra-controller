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

//! Apply Interface `roceConfig` trust and PFC on DPU physical uplinks (`p0` and `p1`).
//!
//! Representors (`pf0hpf`, `pf0vfN`) are not valid `mlnx_qos` targets, while HBN
//! ECMPs Tenant traffic across both DPU uplinks. Desired settings are aggregated
//! per DPU, compared against live uplink state and persisted under
//! `/var/run/nico/roce-qos/applied.json` so restarts preserve release cleanup
//! without disturbing DPUs that never configured `roceConfig`.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use ::rpc::forge as rpc;
use async_trait::async_trait;
use eyre::WrapErr;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;

const MLNX_QOS_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SOCKET_CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(15);
const HELPER_READ_TIMEOUT: Duration = Duration::from_secs(2);
const HELPER_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REQUEST_BYTES: usize = 4096;
const APPLIED_STATE_FILE_NAME: &str = "applied.json";
const DEFAULT_DIRECT_STATE_PATH: &str = "/var/run/nico/roce-qos/applied.json";
const DEFAULT_SYSFS_NET_DIR: &str = "/sys/class/net";

/// Desired RoCE runtime QoS for a DPU physical uplink.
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

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct PersistedRoceQosState {
    managed_uplinks: BTreeSet<String>,
}

/// Builds `mlnx_qos` argv for applying a desired state (without the binary name).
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

/// Aggregates flat Interface `roceConfig` into one DPU-wide desired state.
pub(super) fn desired_roce_qos(
    network: &rpc::ManagedHostNetworkConfigResponse,
) -> Option<DesiredRoceQos> {
    let mut desired: Option<DesiredRoceQos> = None;
    let interfaces = network
        .admin_interface
        .iter()
        .chain(network.tenant_interfaces.iter());
    for interface in interfaces {
        let Some(config) = interface.interface_roce_config.as_ref() else {
            continue;
        };
        let next = DesiredRoceQos::from_flat(config);
        if let Some(existing) = desired.as_ref() {
            if existing != &next {
                tracing::warn!(
                    "conflicting roceConfig across DPU interfaces; using first value (Core should have rejected)"
                );
            }
        } else {
            desired = Some(next);
        }
    }
    desired
}

/// Discovers physical uplinks (`p0`, plus `p1` when present) under `sysfs_net_dir`.
fn present_uplinks(sysfs_net_dir: &Path) -> eyre::Result<Vec<String>> {
    if !sysfs_net_dir.join("p0").exists() {
        eyre::bail!(
            "DPU physical uplink p0 not found under {}",
            sysfs_net_dir.display()
        );
    }
    let mut uplinks = vec!["p0".to_string()];
    if sysfs_net_dir.join("p1").exists() {
        uplinks.push("p1".to_string());
    }
    Ok(uplinks)
}

/// Parses `mlnx_qos -i <uplink>` stdout into the active trust mode and PFC mask.
fn parse_mlnx_qos_output(output: &str) -> eyre::Result<DesiredRoceQos> {
    let mut trust: Option<String> = None;
    let mut in_pfc_section = false;
    let mut pfc_mask: Option<[u8; 8]> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Priority trust state:") {
            let parsed = rest.trim().to_ascii_lowercase();
            if !parsed.is_empty() {
                trust = Some(parsed);
            }
            continue;
        }
        if trimmed == "PFC configuration:" {
            in_pfc_section = true;
            continue;
        }
        if in_pfc_section && pfc_mask.is_none() {
            let mut parts = trimmed.split_whitespace();
            if parts.next() == Some("enabled") {
                let bits: Vec<&str> = parts.collect();
                if bits.len() != 8 {
                    eyre::bail!(
                        "unexpected mlnx_qos PFC enabled column count {} in `{trimmed}`",
                        bits.len()
                    );
                }
                let mut mask = [0u8; 8];
                for (index, bit) in bits.into_iter().enumerate() {
                    mask[index] = match bit {
                        "0" => 0,
                        "1" => 1,
                        other => {
                            eyre::bail!("unexpected mlnx_qos PFC bit `{other}` in `{trimmed}`");
                        }
                    };
                }
                pfc_mask = Some(mask);
            }
        }
    }

    let trust =
        trust.ok_or_else(|| eyre::eyre!("missing `Priority trust state:` in mlnx_qos output"))?;
    let pfc_mask = pfc_mask
        .ok_or_else(|| eyre::eyre!("missing `PFC configuration: enabled` in mlnx_qos output"))?;
    Ok(DesiredRoceQos { trust, pfc_mask })
}

fn applied_state_path(socket_path: &Path) -> PathBuf {
    socket_path.with_file_name(APPLIED_STATE_FILE_NAME)
}

async fn load_persisted_state(state_path: &Path) -> eyre::Result<PersistedRoceQosState> {
    match tokio::fs::read(state_path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .wrap_err_with(|| format!("parse roce-qos state {}", state_path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok(PersistedRoceQosState::default())
        }
        Err(err) => {
            Err(err).wrap_err_with(|| format!("read roce-qos state {}", state_path.display()))
        }
    }
}

async fn save_persisted_state(
    state_path: &Path,
    state: &PersistedRoceQosState,
) -> eyre::Result<()> {
    if state.managed_uplinks.is_empty() {
        if let Err(err) = tokio::fs::remove_file(state_path).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(err)
                .wrap_err_with(|| format!("remove roce-qos state {}", state_path.display()));
        }
        return Ok(());
    }

    if let Some(parent) = state_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .wrap_err_with(|| format!("create roce-qos state dir {}", parent.display()))?;
    }
    let tmp_path = state_path.with_extension("json.tmp");
    let encoded = serde_json::to_vec(state).wrap_err("serialize roce-qos state")?;
    tokio::fs::write(&tmp_path, encoded)
        .await
        .wrap_err_with(|| format!("write temporary roce-qos state {}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(&tmp_path, perms)
            .wrap_err_with(|| format!("chmod roce-qos state {}", tmp_path.display()))?;
    }
    tokio::fs::rename(&tmp_path, state_path)
        .await
        .wrap_err_with(|| format!("commit roce-qos state {}", state_path.display()))?;
    Ok(())
}

#[async_trait]
trait UplinkQosBackend: Send + Sync {
    fn present_uplinks(&self) -> eyre::Result<Vec<String>>;
    async fn read_uplink(&self, netdev: &str) -> eyre::Result<DesiredRoceQos>;
    async fn apply_uplink(&self, netdev: &str, desired: &DesiredRoceQos) -> eyre::Result<()>;
}

struct RealUplinkQosBackend {
    host_root: Option<PathBuf>,
}

impl RealUplinkQosBackend {
    fn sysfs_net_dir(&self) -> PathBuf {
        match &self.host_root {
            Some(root) => root.join("sys/class/net"),
            None => PathBuf::from(DEFAULT_SYSFS_NET_DIR),
        }
    }

    async fn run_mlnx_qos(&self, args: &[String]) -> eyre::Result<String> {
        let mut cmd = Command::new("mlnx_qos");
        cmd.args(args)
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(root) = &self.host_root {
            let c_root = CString::new(root.as_os_str().as_bytes())
                .wrap_err_with(|| format!("invalid host-root path {}", root.display()))?;
            // SAFETY: `c_root` is allocated in the parent before `fork`, and the
            // hook invokes only async-signal-safe `chroot` and `chdir` syscalls.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::chroot(c_root.as_ptr()) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::chdir(c"/".as_ptr()) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let output = tokio::time::timeout(MLNX_QOS_TIMEOUT, cmd.output())
            .await
            .map_err(|_| eyre::eyre!("mlnx_qos timed out after {MLNX_QOS_TIMEOUT:?}"))?
            .map_err(|err| eyre::eyre!("failed to spawn mlnx_qos: {err}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            eyre::bail!(
                "mlnx_qos {} failed ({}): {detail}",
                args.join(" "),
                output.status
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

#[async_trait]
impl UplinkQosBackend for RealUplinkQosBackend {
    fn present_uplinks(&self) -> eyre::Result<Vec<String>> {
        present_uplinks(&self.sysfs_net_dir())
    }

    async fn read_uplink(&self, netdev: &str) -> eyre::Result<DesiredRoceQos> {
        let args = vec!["-i".to_string(), netdev.to_string()];
        let stdout = self.run_mlnx_qos(&args).await?;
        parse_mlnx_qos_output(&stdout)
    }

    async fn apply_uplink(&self, netdev: &str, desired: &DesiredRoceQos) -> eyre::Result<()> {
        let args = mlnx_qos_args(netdev, desired);
        self.run_mlnx_qos(&args).await.map(|_| ())
    }
}

/// Reconciles `desired` against live uplink values and persisted `state_path`.
/// Returns `Ok(false)` when `desired` is `None` and no prior NICo apply is
/// recorded, `Ok(true)` when QoS was verified, applied or cleared.
async fn reconcile_desired(
    desired: Option<&DesiredRoceQos>,
    state_path: &Path,
    backend: &impl UplinkQosBackend,
) -> eyre::Result<bool> {
    let mut state = load_persisted_state(state_path).await?;
    match desired {
        Some(target) => {
            let uplinks = backend.present_uplinks()?;
            let mut errors = Vec::new();
            for uplink in uplinks {
                let matches_live = match backend.read_uplink(&uplink).await {
                    Ok(current) => &current == target,
                    Err(err) => {
                        tracing::debug!(
                            uplink = %uplink,
                            error = format!("{err:#}"),
                            "reading live mlnx_qos state failed; applying desired state"
                        );
                        false
                    }
                };
                if state.managed_uplinks.insert(uplink.clone()) {
                    // Persist ownership before mutating the uplink so a mid-run
                    // failure (`--pfc` applied before `--trust` fails) is still
                    // cleared when `roceConfig` is removed.
                    save_persisted_state(state_path, &state).await?;
                }
                if matches_live {
                    continue;
                }
                if let Err(err) = backend.apply_uplink(&uplink, target).await {
                    errors.push(format!("{uplink}: {err:#}"));
                }
            }
            if !errors.is_empty() {
                eyre::bail!("failed to apply RoCE QoS ({})", errors.join("; "));
            }
            Ok(true)
        }
        None => {
            if state.managed_uplinks.is_empty() {
                return Ok(false);
            }
            let clear = DesiredRoceQos::clear();
            let targets: Vec<String> = state.managed_uplinks.iter().cloned().collect();
            let mut errors = Vec::new();
            for uplink in targets {
                let already_clear = backend
                    .read_uplink(&uplink)
                    .await
                    .is_ok_and(|current| current == clear);
                if already_clear {
                    state.managed_uplinks.remove(&uplink);
                    continue;
                }
                match backend.apply_uplink(&uplink, &clear).await {
                    Ok(()) => {
                        state.managed_uplinks.remove(&uplink);
                    }
                    Err(err) => {
                        errors.push(format!("{uplink}: {err:#}"));
                    }
                }
            }
            save_persisted_state(state_path, &state).await?;
            if !errors.is_empty() {
                eyre::bail!("failed to clear RoCE QoS ({})", errors.join("; "));
            }
            Ok(true)
        }
    }
}

/// Applies or clears RoCE QoS directly on a DPU OS host.
/// Returns `None` when no Interface requests `roceConfig` and no prior NICo
/// apply is awaiting cleanup.
pub(crate) async fn ensure_for_network_config(
    network: &rpc::ManagedHostNetworkConfigResponse,
) -> Option<eyre::Result<()>> {
    let desired = desired_roce_qos(network);
    let backend = RealUplinkQosBackend { host_root: None };
    match reconcile_desired(
        desired.as_ref(),
        Path::new(DEFAULT_DIRECT_STATE_PATH),
        &backend,
    )
    .await
    {
        Ok(false) => None,
        Ok(true) => Some(Ok(())),
        Err(err) => Some(Err(err)),
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SocketRequest {
    desired: Option<DesiredRoceQos>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SocketResponse {
    ok: bool,
    #[serde(default)]
    applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Ensures uplink QoS by dialing the hostNetwork helper over `socket_path`.
/// Returns `None` when `roceConfig` is absent and no persisted `applied.json`
/// exists beside the socket.
pub(crate) async fn ensure_via_socket(
    network: &rpc::ManagedHostNetworkConfigResponse,
    socket_path: &Path,
) -> Option<eyre::Result<()>> {
    let desired = desired_roce_qos(network);
    let state_path = applied_state_path(socket_path);
    if desired.is_none()
        && let Ok(false) = tokio::fs::try_exists(&state_path).await
    {
        return None;
    }

    match send_socket_request(socket_path, &SocketRequest { desired }).await {
        Ok(false) => None,
        Ok(true) => Some(Ok(())),
        Err(err) => Some(Err(err)),
    }
}

async fn send_socket_request(socket_path: &Path, request: &SocketRequest) -> eyre::Result<bool> {
    let line = serde_json::to_string(request).wrap_err("serialize roce-qos request")?;
    let mut stream = tokio::time::timeout(SOCKET_CONNECT_TIMEOUT, UnixStream::connect(socket_path))
        .await
        .map_err(|_| {
            eyre::eyre!(
                "timed out connecting to roce-qos helper at {}",
                socket_path.display()
            )
        })?
        .wrap_err_with(|| format!("connect to roce-qos helper at {}", socket_path.display()))?;

    tokio::time::timeout(SOCKET_CLIENT_IO_TIMEOUT, async {
        stream.write_all(line.as_bytes()).await?;
        stream.write_all(b"\n").await?;
        stream.flush().await?;
        let response_bytes = read_bounded_line(&mut stream, MAX_REQUEST_BYTES)
            .await
            .wrap_err("read roce-qos helper response")?;
        let response: SocketResponse =
            serde_json::from_slice(&response_bytes).wrap_err("parse roce-qos helper response")?;
        if response.ok {
            Ok(response.applied)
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

async fn read_bounded_line(stream: &mut UnixStream, max_bytes: usize) -> eyre::Result<Vec<u8>> {
    let mut reader = BufReader::new(stream.take((max_bytes + 1) as u64));
    let mut buf = Vec::new();
    reader
        .read_until(b'\n', &mut buf)
        .await
        .wrap_err("read socket line")?;
    if buf.is_empty() {
        eyre::bail!("unexpected EOF before newline");
    }
    if buf.len() > max_bytes {
        eyre::bail!("socket message exceeds {max_bytes}-byte limit");
    }
    if !buf.ends_with(b"\n") {
        eyre::bail!("socket message missing terminating newline");
    }
    Ok(buf)
}

/// Runs the hostNetwork helper that owns `mlnx_qos` apply and clear.
pub(crate) async fn run_helper(
    socket_path: PathBuf,
    host_root: Option<PathBuf>,
) -> eyre::Result<()> {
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
    let state_path = applied_state_path(&socket_path);
    let backend = RealUplinkQosBackend { host_root };
    tracing::info!(
        socket = %socket_path.display(),
        state = %state_path.display(),
        "roce-qos helper listening"
    );

    loop {
        let (stream, _) = listener
            .accept()
            .await
            .wrap_err("accept roce-qos helper connection")?;
        if let Err(err) = handle_client(stream, &state_path, &backend).await {
            tracing::error!(error = format!("{err:#}"), "roce-qos helper request failed");
        }
    }
}

async fn handle_client(
    mut stream: UnixStream,
    state_path: &Path,
    backend: &impl UplinkQosBackend,
) -> eyre::Result<()> {
    let raw_request = tokio::time::timeout(
        HELPER_READ_TIMEOUT,
        read_bounded_line(&mut stream, MAX_REQUEST_BYTES),
    )
    .await
    .map_err(|_| eyre::eyre!("timed out reading roce-qos request after {HELPER_READ_TIMEOUT:?}"))?
    .wrap_err("read roce-qos request")?;

    let request: SocketRequest =
        serde_json::from_slice(&raw_request).wrap_err("parse roce-qos request")?;
    let response = match reconcile_desired(request.desired.as_ref(), state_path, backend).await {
        Ok(applied) => SocketResponse {
            ok: true,
            applied,
            error: None,
        },
        Err(err) => SocketResponse {
            ok: false,
            applied: false,
            error: Some(format!("{err:#}")),
        },
    };
    let out = serde_json::to_string(&response).wrap_err("serialize roce-qos response")?;
    tokio::time::timeout(HELPER_WRITE_TIMEOUT, async {
        stream.write_all(out.as_bytes()).await?;
        stream.write_all(b"\n").await?;
        stream.flush().await
    })
    .await
    .map_err(|_| eyre::eyre!("timed out writing roce-qos response after {HELPER_WRITE_TIMEOUT:?}"))?
    .wrap_err("write roce-qos response")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use carbide_test_support::Outcome::*;
    use carbide_test_support::{scenarios, value_scenarios};
    use tempfile::TempDir;

    use super::*;

    const MLNX_QOS_DSCP_PFC3: &str = "\
DCBX mode: OS controlled
Priority trust state: dscp
dscp2prio mapping:
\tprio:0 dscp:00,01,02,03
Cable len: 7
PFC configuration:
\tpriority    0   1   2   3   4   5   6   7
\tenabled     0   0   0   1   0   0   0   0
\tbuffer      0   0   0   1   0   0   0   0
";

    const MLNX_QOS_PCP_CLEAR: &str = "\
Priority trust state: pcp
PFC configuration:
\tpriority    0   1   2   3   4   5   6   7
\tenabled     0   0   0   0   0   0   0   0
";

    struct MockQosBackend {
        uplinks: Vec<String>,
        live: Mutex<BTreeMap<String, DesiredRoceQos>>,
        fail_apply_on: Mutex<BTreeSet<String>>,
        apply_calls: Mutex<Vec<(String, DesiredRoceQos)>>,
    }

    impl MockQosBackend {
        fn dual_port() -> Self {
            let mut live = BTreeMap::new();
            live.insert("p0".to_string(), DesiredRoceQos::clear());
            live.insert("p1".to_string(), DesiredRoceQos::clear());
            Self {
                uplinks: vec!["p0".to_string(), "p1".to_string()],
                live: Mutex::new(live),
                fail_apply_on: Mutex::new(BTreeSet::new()),
                apply_calls: Mutex::new(Vec::new()),
            }
        }

        fn take_calls(&self) -> Vec<(String, DesiredRoceQos)> {
            std::mem::take(&mut *self.apply_calls.lock().unwrap())
        }
    }

    #[async_trait]
    impl UplinkQosBackend for MockQosBackend {
        fn present_uplinks(&self) -> eyre::Result<Vec<String>> {
            Ok(self.uplinks.clone())
        }

        async fn read_uplink(&self, netdev: &str) -> eyre::Result<DesiredRoceQos> {
            self.live
                .lock()
                .unwrap()
                .get(netdev)
                .cloned()
                .ok_or_else(|| eyre::eyre!("missing mock uplink {netdev}"))
        }

        async fn apply_uplink(&self, netdev: &str, desired: &DesiredRoceQos) -> eyre::Result<()> {
            self.apply_calls
                .lock()
                .unwrap()
                .push((netdev.to_string(), desired.clone()));
            if self.fail_apply_on.lock().unwrap().contains(netdev) {
                eyre::bail!("simulated mlnx_qos failure on {netdev}");
            }
            self.live
                .lock()
                .unwrap()
                .insert(netdev.to_string(), desired.clone());
            Ok(())
        }
    }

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
    fn desired_roce_qos_aggregates_interfaces() {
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
                    trust_mode: None,
                    pfc_priorities: vec![3],
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            desired_roce_qos(&network),
            Some(DesiredRoceQos {
                trust: "dscp".to_string(),
                pfc_mask: [0, 0, 0, 1, 0, 0, 0, 0],
            })
        );
        assert_eq!(
            desired_roce_qos(&rpc::ManagedHostNetworkConfigResponse::default()),
            None
        );
    }

    #[test]
    fn present_uplinks_discovers_single_and_dual_port_dpus() {
        let missing = TempDir::new().unwrap();
        assert!(present_uplinks(missing.path()).is_err());

        let single = TempDir::new().unwrap();
        std::fs::create_dir(single.path().join("p0")).unwrap();
        assert_eq!(present_uplinks(single.path()).unwrap(), vec!["p0"]);

        let dual = TempDir::new().unwrap();
        std::fs::create_dir(dual.path().join("p0")).unwrap();
        std::fs::create_dir(dual.path().join("p1")).unwrap();
        assert_eq!(present_uplinks(dual.path()).unwrap(), vec!["p0", "p1"]);
    }

    #[test]
    fn parse_mlnx_qos_output_extracts_trust_and_pfc() {
        scenarios!(
            run = |raw: &str| parse_mlnx_qos_output(raw).map_err(drop);
            "DSCP trust with PFC priority 3" {
                MLNX_QOS_DSCP_PFC3 => Yields(DesiredRoceQos {
                    trust: "dscp".to_string(),
                    pfc_mask: [0, 0, 0, 1, 0, 0, 0, 0],
                }),
            }
            "PCP trust with PFC disabled" {
                MLNX_QOS_PCP_CLEAR => Yields(DesiredRoceQos {
                    trust: "pcp".to_string(),
                    pfc_mask: [0; 8],
                }),
            }
            "missing trust line fails" {
                "PFC configuration:\n\tenabled 0 0 0 1 0 0 0 0\n" => Fails,
            }
            "missing PFC enabled row fails" {
                "Priority trust state: dscp\nPFC configuration:\n" => Fails,
            }
        );
    }

    #[tokio::test]
    async fn reconcile_desired_handles_dual_uplink_drift_restart_and_partial_failures() {
        let dir = TempDir::new().unwrap();
        let state_path = dir.path().join("applied.json");
        let backend = MockQosBackend::dual_port();

        // Untouched DPU with no roceConfig does not touch uplinks or create state.
        assert!(
            !reconcile_desired(None, &state_path, &backend)
                .await
                .unwrap()
        );
        assert!(backend.take_calls().is_empty());
        assert!(!state_path.exists());

        // Applying programs both p0 and p1 and persists ownership.
        let target = DesiredRoceQos {
            trust: "dscp".to_string(),
            pfc_mask: [0, 0, 0, 1, 0, 0, 0, 0],
        };
        assert!(
            reconcile_desired(Some(&target), &state_path, &backend)
                .await
                .unwrap()
        );
        assert_eq!(
            backend.take_calls(),
            vec![
                ("p0".to_string(), target.clone()),
                ("p1".to_string(), target.clone()),
            ]
        );
        assert!(state_path.exists());

        // Matching live state skips redundant mlnx_qos writes.
        assert!(
            reconcile_desired(Some(&target), &state_path, &backend)
                .await
                .unwrap()
        );
        assert!(backend.take_calls().is_empty());

        // External reset on p1 is detected from live uplink readback and repaired.
        backend
            .live
            .lock()
            .unwrap()
            .insert("p1".to_string(), DesiredRoceQos::clear());
        assert!(
            reconcile_desired(Some(&target), &state_path, &backend)
                .await
                .unwrap()
        );
        assert_eq!(
            backend.take_calls(),
            vec![("p1".to_string(), target.clone())]
        );

        // Transient failure on p0 during release still clears p1 and keeps p0 tracked.
        backend
            .fail_apply_on
            .lock()
            .unwrap()
            .insert("p0".to_string());
        let err = reconcile_desired(None, &state_path, &backend)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("p0"));
        assert_eq!(
            backend.take_calls(),
            vec![
                ("p0".to_string(), DesiredRoceQos::clear()),
                ("p1".to_string(), DesiredRoceQos::clear()),
            ]
        );
        let persisted = load_persisted_state(&state_path).await.unwrap();
        assert_eq!(
            persisted.managed_uplinks,
            BTreeSet::from(["p0".to_string()])
        );

        // Next pass after restart clears p0 and deletes applied.json.
        backend.fail_apply_on.lock().unwrap().clear();
        assert!(
            reconcile_desired(None, &state_path, &backend)
                .await
                .unwrap()
        );
        assert_eq!(
            backend.take_calls(),
            vec![("p0".to_string(), DesiredRoceQos::clear())]
        );
        assert!(!state_path.exists());
    }

    #[tokio::test]
    async fn partial_apply_failure_tracks_both_uplinks_for_cleanup() {
        let dir = TempDir::new().unwrap();
        let state_path = dir.path().join("applied.json");
        let backend = MockQosBackend::dual_port();
        backend
            .fail_apply_on
            .lock()
            .unwrap()
            .insert("p0".to_string());

        let target = DesiredRoceQos {
            trust: "pcp".to_string(),
            pfc_mask: [0, 0, 0, 1, 0, 0, 0, 0],
        };
        let err = reconcile_desired(Some(&target), &state_path, &backend)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("p0"));
        // Both p0 (which may have mutated PFC before trust failed) and p1 are attempted and tracked.
        assert_eq!(backend.take_calls().len(), 2);
        let persisted = load_persisted_state(&state_path).await.unwrap();
        assert_eq!(
            persisted.managed_uplinks,
            BTreeSet::from(["p0".to_string(), "p1".to_string()])
        );
    }

    #[tokio::test]
    async fn socket_helper_enforces_bounds_and_round_trips() {
        let dir = TempDir::new().unwrap();
        let socket_path = dir.path().join("apply.sock");
        let state_path = applied_state_path(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();
        let backend = std::sync::Arc::new(MockQosBackend::dual_port());

        // Idle config without applied.json returns None without dialing the helper.
        let empty_net = rpc::ManagedHostNetworkConfigResponse::default();
        assert!(ensure_via_socket(&empty_net, &socket_path).await.is_none());

        let server_backend = backend.clone();
        let server_state = state_path.clone();
        let server = tokio::spawn(async move {
            let mut results = Vec::new();
            for _ in 0..4 {
                let (stream, _) = listener.accept().await.unwrap();
                results.push(handle_client(stream, &server_state, server_backend.as_ref()).await);
            }
            results
        });

        // Oversized line is rejected cleanly without panicking or wedging the helper.
        let mut oversized = UnixStream::connect(&socket_path).await.unwrap();
        let huge = vec![b'a'; MAX_REQUEST_BYTES + 64];
        oversized.write_all(&huge).await.unwrap();
        drop(oversized);

        // Stalled client that holds the stream open without a newline times out cleanly.
        let stalled = UnixStream::connect(&socket_path).await.unwrap();
        tokio::time::sleep(HELPER_READ_TIMEOUT + Duration::from_millis(100)).await;
        drop(stalled);

        // Apply via socket programs p0 and p1 and creates applied.json.
        let roce_net = rpc::ManagedHostNetworkConfigResponse {
            tenant_interfaces: vec![rpc::FlatInterfaceConfig {
                interface_roce_config: Some(rpc::FlatInterfaceRoceConfig {
                    trust_mode: Some(rpc::InstanceInterfaceRoceTrustMode::Dscp as i32),
                    pfc_priorities: vec![3],
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        ensure_via_socket(&roce_net, &socket_path)
            .await
            .expect("active roce apply should report status")
            .unwrap();
        assert!(state_path.exists());

        // Release via socket sees applied.json, dials helper to clear, and removes applied.json.
        ensure_via_socket(&empty_net, &socket_path)
            .await
            .expect("release clear should report status")
            .unwrap();
        assert!(!state_path.exists());

        let results = server.await.unwrap();
        assert!(
            format!("{:#}", results[0].as_ref().unwrap_err()).contains("exceeds"),
            "unexpected oversized error: {:?}",
            results[0]
        );
        assert!(
            format!("{:#}", results[1].as_ref().unwrap_err()).contains("timed out"),
            "unexpected timeout error: {:?}",
            results[1]
        );
        assert!(results[2].is_ok());
        assert!(results[3].is_ok());
    }
}
