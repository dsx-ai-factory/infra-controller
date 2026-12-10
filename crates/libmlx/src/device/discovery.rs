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

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::str::FromStr;
use std::time::Duration;

use carbide_libmlx_model::device::info::MlxDeviceInfo;
use mac_address::MacAddress;
use quick_xml::de::from_str;
use serde::Deserialize;
use thiserror::Error;
use tracing::{debug, warn};

use crate::device::filters::DeviceFilter;
use crate::runner::FirmwareToolExecutor;
use crate::runner::attempt::{AttemptError, SETTLEMENT_TIMEOUT};
use crate::runner::command_builder::CommandSpec;
use crate::runner::error::MlxRunnerError;

// Match the command runner's default for one query, including output collection.
pub(crate) const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_QUERY_DIAGNOSTIC_BYTES: usize = 4096;
static PCI_METADATA: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Failures from inventory queries, before validating hardware facts.
#[derive(Debug, Error)]
pub enum DeviceDiscoveryError {
    /// A direct synchronous query failed to start or collect its process result.
    #[error("mlxfwmanager query failed: {0}")]
    DirectQuery(#[from] MlxRunnerError),
    /// Process failure, including deadline, output-limit, and cleanup diagnostics.
    #[error("mlxfwmanager query failed: {0}")]
    QueryAttempt(#[from] AttemptError),
    /// The MST inventory query did not finish successfully within its limits.
    #[error("mst status failed: {0}")]
    MstQueryAttempt(#[source] DeviceQueryAttemptError),
    /// The driver version reader may still be accessing the device.
    #[error("reading the running NIC firmware version failed: {0}")]
    RunningVersionAttempt(#[source] DeviceQueryAttemptError),
    /// MST did not provide one unambiguous PCI address for a reported alias.
    #[error("invalid mst status result: {0}")]
    InvalidMstReport(String),
    /// An unsupported exit status, unusable XML, or unexpected query cardinality.
    #[error("invalid mlxfwmanager query result: {0}")]
    InvalidReport(String),
    /// Usable per-card facts from a query that cannot replace whole-host inventory.
    #[error("partial mlxfwmanager inventory: {reason}")]
    IncompleteInventory {
        /// Normalized rows retained for legacy per-card consumers such as S-VPC.
        devices: Vec<MlxDeviceInfo>,
        /// PCI corroboration failure and the original MFT diagnostic.
        reason: String,
    },
    /// The tool's XML output is not valid UTF-8.
    #[error("mlxfwmanager query output is not UTF-8: {source}; stderr: {stderr}")]
    ReportEncoding {
        /// Invalid XML bytes retained with their decoding failure.
        source: std::string::FromUtf8Error,
        /// Tool diagnostics, limited to the first 4 KiB.
        stderr: String,
    },
}

/// A supervised inventory read failure stored without enlarging every discovery error.
/// Its source exposes the concrete attempt, including process settlement evidence.
#[derive(Debug)]
pub struct DeviceQueryAttemptError(Box<AttemptError>);

/// Error from a supervised MST query.
pub use DeviceQueryAttemptError as MstQueryAttemptError;

impl From<AttemptError> for DeviceQueryAttemptError {
    fn from(error: AttemptError) -> Self {
        Self(Box::new(error))
    }
}

impl std::fmt::Display for DeviceQueryAttemptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.0.as_ref(), formatter)
    }
}

impl std::error::Error for DeviceQueryAttemptError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // A boxed source's own source() skips AttemptError and loses its status
        // and cleanup evidence. Expose the inner error itself to chain walkers.
        Some(self.0.as_ref())
    }
}

impl DeviceDiscoveryError {
    /// Keep the String-returning discovery and report APIs' messages stable.
    /// Callers deciding whether to release hardware access use the typed APIs
    /// instead, so process completion evidence is not lost at that boundary.
    pub(super) fn into_legacy_message(self) -> String {
        match self {
            Self::DirectQuery(MlxRunnerError::Io(source)) => {
                format!("failed to build cmd: {source}")
            }
            Self::InvalidReport(message) => message,
            error => error.to_string(),
        }
    }
}

// DevicesXml represents the root XML structure
// from mlxfwmanager output.
#[derive(Debug, Deserialize)]
struct DevicesXml {
    #[serde(rename = "Device")]
    devices: Vec<DeviceXml>,
}

// DeviceXml represents a single device entry from
// mlxfwmanager XML output.
// Missing hardware facts use the same empty-to-None conversion as MFT's
// placeholders. The PCI locator and device type remain required.
#[derive(Debug, Deserialize)]
struct DeviceXml {
    #[serde(rename = "@pciName")]
    pci_name: String,
    #[serde(rename = "@type")]
    device_type: String,
    #[serde(rename = "@psid", default)]
    psid: String,
    #[serde(rename = "@partNumber", default)]
    part_number: String,
    #[serde(rename = "Versions", default)]
    versions: VersionsXml,
    #[serde(rename = "MACs", default)]
    macs: MacsXml,
    #[serde(rename = "GUIDs", default)]
    guids: GuidsXml,
    #[serde(rename = "Description", default)]
    description: String,
    #[serde(rename = "Status", default)]
    status: String,
}

// VersionsXml represents the version information section
// from mlxfwmanager XML.
#[derive(Debug, Default, Deserialize)]
struct VersionsXml {
    #[serde(rename = "FW", default)]
    fw: Option<VersionXml>,
    #[serde(rename = "PXE", default)]
    pxe: Option<VersionXml>,
    #[serde(rename = "UEFI", default)]
    uefi: Option<VersionXml>,
    #[serde(rename = "UEFI_Virtio_blk", default)]
    uefi_virtio_blk: Option<VersionXml>,
    #[serde(rename = "UEFI_Virtio_net", default)]
    uefi_virtio_net: Option<VersionXml>,
}

// VersionXml reads the installed version; available image versions are unused.
#[derive(Debug, Deserialize)]
struct VersionXml {
    #[serde(rename = "@current", default)]
    current: String,
}

// MacsXml represents MAC address information from
// mlxfwmanager XML.
#[derive(Debug, Default, Deserialize)]
struct MacsXml {
    #[serde(rename = "@Base_Mac", default)]
    base_mac: String,
}

#[derive(Debug, Default, Deserialize)]
struct GuidsXml {
    #[serde(rename = "@Base_Guid", default)]
    base_guid: String,
}

// discover_devices finds all devices using mlxfwmanager.
pub fn discover_devices() -> Result<Vec<MlxDeviceInfo>, String> {
    discover_devices_with_settlement().map_err(DeviceDiscoveryError::into_legacy_message)
}

/// `discover_devices_with_settlement` preserves process errors so callers
/// holding hardware exclusion can distinguish an ordinary failure from a
/// process whose termination could not be established. Like `discover_devices`,
/// this synchronous query has no deadline; use the bounded API for supervised
/// inventory. Valid PCI addresses also receive the Linux RDMA driver's running
/// firmware version when available, preserving their legacy spelling. Other
/// locators leave it absent.
pub(crate) fn discover_devices_with_settlement() -> Result<Vec<MlxDeviceInfo>, DeviceDiscoveryError>
{
    debug!("Running mlxfwmanager to discover devices");

    let output = execute_direct_query(&["--query-format", "xml"])?;
    discover_devices_from_direct_output(output, Path::new("/sys"))
}

fn discover_devices_from_direct_output(
    output: Output,
    sysfs: &Path,
) -> Result<Vec<MlxDeviceInfo>, DeviceDiscoveryError> {
    // In cases where DPUs are returned, it looks like DPUs that are
    // currently in lockdown won't return data to mlxfwmanager. The
    // XML is still generated, just with some empty fields, and all
    // of the SuperNIC XML data is unaffected. The problem, though,
    // is that even though the full set of XML is returned, the
    // command itself returns exit code 1, so we need to allow that
    // here, and then just deal with issues as part of attempting
    // to parse the XML output.
    if !matches!(output.status.code(), Some(0) | Some(1)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(DeviceDiscoveryError::InvalidReport(format!(
            "mlxfwmanager failed with unexpected exit code: {stderr}"
        )));
    }

    let xml_content = String::from_utf8_lossy(&output.stdout);
    warn!(xml = %xml_content, "mlxfwmanager XML output");
    let mut devices =
        parse_mlxfwmanager_xml(&xml_content).map_err(DeviceDiscoveryError::InvalidReport)?;
    for device in &mut devices {
        // XML parsing strips domain `0000`; normalize only the sysfs lookup
        // so the report keeps its legacy PCI spelling.
        device.fw_version_running = normalize_pci_address(&device.pci_name)
            .and_then(|pci_name| running_firmware_version(sysfs, &pci_name));
    }
    Ok(devices)
}

// discover_device loads a specific device using mlxfwmanager.
// The actual XML returned is still "devices", but will only
// contain the target device.
pub fn discover_device(device: &str) -> Result<MlxDeviceInfo, String> {
    discover_device_with_settlement(device).map_err(DeviceDiscoveryError::into_legacy_message)
}

/// `discover_device_with_settlement` preserves the process completion evidence
/// for one device. This synchronous query has no deadline; use
/// [`discover_pci_devices_bounded`] for supervised inventory.
pub fn discover_device_with_settlement(
    device: &str,
) -> Result<MlxDeviceInfo, DeviceDiscoveryError> {
    debug!(device, "Running mlxfwmanager to discover device");

    let output = execute_direct_query(&["--dev", device, "--query-format", "xml"])?;

    // In cases where DPUs are returned, it looks like DPUs that are
    // currently in lockdown won't return data to mlxfwmanager. The
    // XML is still generated, just with some empty fields, and all
    // of the SuperNIC XML data is unaffected. The problem, though,
    // is that even though the full set of XML is returned, the
    // command itself returns exit code 1, so we need to allow that
    // here, and then just deal with issues as part of attempting
    // to parse the XML output.
    if !matches!(output.status.code(), Some(0) | Some(1)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(DeviceDiscoveryError::InvalidReport(format!(
            "mlxfwmanager failed with unexpected exit code: {stderr}"
        )));
    }

    let xml_content = String::from_utf8_lossy(&output.stdout);
    debug!(xml = %xml_content, "mlxfwmanager XML output");

    let devices =
        parse_mlxfwmanager_xml(&xml_content).map_err(DeviceDiscoveryError::InvalidReport)?;
    if devices.len() > 1 {
        return Err(DeviceDiscoveryError::InvalidReport(format!(
            "only expected a single device returned for device: {device}"
        )));
    }
    if devices.is_empty() {
        return Err(DeviceDiscoveryError::InvalidReport(format!(
            "no devices returned for device: {device}"
        )));
    }
    Ok(devices.into_iter().next().unwrap())
}

// Splitting spawn from wait keeps a lost child result from becoming an
// ordinary discovery failure that authorizes another hardware operation.
fn execute_direct_query(args: &[&str]) -> Result<Output, MlxRunnerError> {
    let child = Command::new("mlxfwmanager")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .wait_with_output()
        .map_err(|source| MlxRunnerError::ProcessUnsettled {
            command: "mlxfwmanager query".to_string(),
            source,
        })
}

/// Query all devices with the same deadline and output limits as
/// [`discover_device_bounded`]. Callers must defer this inventory probe while
/// firmware work owns the host; the query does not acquire mutation exclusion.
pub async fn discover_devices_bounded() -> Result<Vec<MlxDeviceInfo>, DeviceDiscoveryError> {
    discover_devices_with_program(
        Path::new("mlxfwmanager"),
        QUERY_TIMEOUT,
        &FirmwareToolExecutor::default(),
    )
    .await
}

/// Time available to collect optional running versions across the whole host.
#[derive(Debug, Clone, Copy)]
pub enum RunningVersionBudget {
    /// Share 30 seconds across PCI functions for startup inventory, including retries.
    Startup,
    /// Allow each PCI function 30 seconds when Core requests inventory.
    Requested,
}

/// Query PCI inventory using the startup driver-read budget.
/// See [`discover_pci_devices_with_budget`] for the complete query contract.
pub async fn discover_pci_devices_bounded() -> Result<Vec<MlxDeviceInfo>, DeviceDiscoveryError> {
    discover_pci_devices_with_budget(RunningVersionBudget::Startup).await
}

/// Query Scout's whole-host inventory with full, lowercase PCI addresses.
///
/// Uses [`discover_devices_bounded`]'s process and output limits. A report with
/// MST aliases also requires one successful `mst status` query that maps each
/// alias to a single PCI function. An exit-1 MFT report must account for the
/// host's Mellanox NICs. Otherwise, [`DeviceDiscoveryError::IncompleteInventory`]
/// retains its per-card facts without asserting complete inventory. Exit 20
/// only confirms an empty host if Linux lists
/// PCI devices and none of them are Mellanox functions.
///
/// Reads each PCI function's `infiniband/<device>/fw_ver` with a supervised
/// `/bin/cat`. Startup shares a single 30-second budget. A requested scan
/// allows 30 seconds per PCI function. Missing or ambiguous RDMA devices and
/// settled read failures leave the running version absent. A reader can
/// take up to 10 more seconds to stop and deliver its result. If its cleanup
/// is uncertain, the whole query fails so Scout can retain hardware exclusion.
/// Callers must defer inventory while firmware owns the host.
pub async fn discover_pci_devices_with_budget(
    budget: RunningVersionBudget,
) -> Result<Vec<MlxDeviceInfo>, DeviceDiscoveryError> {
    discover_pci_devices_with_programs(
        Path::new("mlxfwmanager"),
        Path::new("mst"),
        Path::new("/sys"),
        QUERY_TIMEOUT,
        budget,
        &FirmwareToolExecutor::default(),
    )
    .await
}

/// Resolve MST inventory only before publication, never while polling firmware.
async fn discover_pci_devices_with_programs(
    query_program: &Path,
    mst_program: &Path,
    sysfs: &Path,
    timeout: Duration,
    budget: RunningVersionBudget,
    executor: &FirmwareToolExecutor,
) -> Result<Vec<MlxDeviceInfo>, DeviceDiscoveryError> {
    let output = query_devices(query_program, timeout, executor).await?;
    let exit = output.status.code();
    // MFT also returns exit 20 when it cannot open any of the installed NICs.
    // If sysfs cannot confirm absence, keep MFT's original failure and stderr.
    if exit == Some(20) {
        let reason = match verify_empty_query_output(&output.stdout) {
            Ok(()) => match confirm_pci_inventory(sysfs, &[], timeout).await {
                Ok(()) => return Ok(Vec::new()),
                Err(reason) => reason,
            },
            Err(reason) => reason,
        };
        return Err(DeviceDiscoveryError::InvalidReport(format!(
            "query exited with {}: {reason}; stderr: {}",
            output.status,
            query_diagnostics(&output.stderr)
        )));
    }
    let (mut devices, diagnostics) = parse_devices_output(output, parse_pci_inventory_xml)?;
    let mst_status = if devices
        .iter()
        .any(|device| device.pci_name.starts_with("/dev/mst/"))
    {
        let command = CommandSpec::new(mst_program.to_string_lossy()).args(["status"]);
        let output = executor
            .execute(&command, timeout)
            .await
            .map_err(|error| DeviceDiscoveryError::MstQueryAttempt(error.into()))?;
        let diagnostics = String::from_utf8_lossy(
            &output.stderr[..output.stderr.len().min(MAX_QUERY_DIAGNOSTIC_BYTES)],
        );
        if !output.status.success() {
            return Err(DeviceDiscoveryError::InvalidMstReport(format!(
                "query exited with {}: {diagnostics}",
                output.status,
            )));
        }
        Some(String::from_utf8(output.stdout).map_err(|error| {
            DeviceDiscoveryError::InvalidMstReport(format!(
                "output is not UTF-8: {error}; stderr: {diagnostics}",
            ))
        })?)
    } else {
        None
    };
    for device in &mut devices {
        device.pci_name = if let Some(status) = mst_status.as_deref()
            && device.pci_name.starts_with("/dev/mst/")
        {
            resolve_mst_pci_address(&device.pci_name, status)?
        } else {
            normalize_pci_address(&device.pci_name).ok_or_else(|| {
                DeviceDiscoveryError::InvalidReport(format!(
                    "unsupported PCI locator {}",
                    device.pci_name,
                ))
            })?
        };
    }
    if exit == Some(1)
        && let Err(reason) = confirm_pci_inventory(sysfs, &devices, timeout).await
    {
        return Err(DeviceDiscoveryError::IncompleteInventory {
            devices,
            reason: format!("{reason}; stderr: {diagnostics}"),
        });
    }
    read_running_versions(
        sysfs,
        &mut devices,
        timeout,
        budget,
        executor,
        &PCI_METADATA,
    )
    .await?;
    Ok(devices)
}

/// Read the driver firmware version for exactly one PCI function. An absent,
/// unreadable or ambiguous RDMA device leaves this optional fact unavailable.
fn running_firmware_version(sysfs: &Path, pci_name: &str) -> Option<String> {
    let path = running_version_path(sysfs, pci_name)?;
    let version = std::fs::read_to_string(path).ok()?;
    parse_optional_xml_field(version.trim())
}

/// Require a normalized PCI function before using it in a sysfs path.
fn running_version_path(sysfs: &Path, pci_name: &str) -> Option<std::path::PathBuf> {
    if normalize_pci_address(pci_name).as_deref() != Some(pci_name) {
        return None;
    }
    let directory = sysfs
        .join("bus/pci/devices")
        .join(pci_name)
        .join("infiniband");
    let mut devices = std::fs::read_dir(directory).ok()?;
    let device = devices.next()?.ok()?;
    if devices.next().is_some() {
        return None;
    }
    Some(device.path().join("fw_ver"))
}

/// Metadata lookups can stall in sysfs. Only one may outlive its caller, and
/// a stuck directory read must not keep the Tokio runtime alive on shutdown.
/// Access to the driver's live fw_ver attribute uses the supervised tool below.
async fn read_pci_metadata<T: Send + 'static>(
    deadline: tokio::time::Instant,
    workers: &'static tokio::sync::Semaphore,
    read: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    let permit = tokio::time::timeout_at(deadline, workers.acquire())
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "a previous PCI metadata lookup is still running",
            )
        })?
        .map_err(io::Error::other)?;
    // A ready permit can win over an already-expired timeout on the same poll.
    if tokio::time::Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "PCI metadata lookup deadline expired before it could start",
        ));
    }
    let (send, receive) = tokio::sync::oneshot::channel();
    let worker_deadline =
        std::time::Instant::now() + deadline.saturating_duration_since(tokio::time::Instant::now());
    std::thread::Builder::new()
        .name("mlx-pci-inventory".into())
        .spawn(move || {
            let _permit = permit;
            // Thread scheduling can outlast the caller's budget. Do not start
            // another sysfs read after cancellation or an expired deadline.
            if send.is_closed() {
                return;
            }
            let result = if std::time::Instant::now() >= worker_deadline {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "PCI metadata lookup deadline expired before the worker started",
                ))
            } else {
                Ok(read())
            };
            // A timed-out caller has dropped the receiver; finishing still releases the permit.
            let _ = send.send(result);
        })?;
    tokio::time::timeout_at(deadline, receive)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "PCI metadata lookup timed out"))?
        .map_err(io::Error::other)?
}

/// Compare partial MFT reports with the host's PCI functions before publishing.
async fn confirm_pci_inventory(
    sysfs: &Path,
    devices: &[MlxDeviceInfo],
    timeout: Duration,
) -> Result<(), String> {
    let root = sysfs.to_owned();
    let mut reported = BTreeSet::new();
    for device in devices {
        if !reported.insert(device.pci_name.clone()) {
            return Err(format!(
                "whole-host PCI inventory repeated function {}",
                device.pci_name
            ));
        }
    }
    read_pci_metadata(
        tokio::time::Instant::now() + timeout,
        &PCI_METADATA,
        move || check_pci_inventory(&root, &reported),
    )
    .await
    .map_err(|error| error.to_string())?
}

/// A nonzero query is authoritative only if every Mellanox PCI function is
/// accounted for and each reported function is present as Mellanox hardware.
/// An unreadable vendor or an empty PCI mount proves nothing.
fn check_pci_inventory(sysfs: &Path, reported: &BTreeSet<String>) -> Result<(), String> {
    let pci = sysfs.join("bus/pci/devices");
    let mut functions = std::fs::read_dir(&pci)
        .map_err(|e| format!("cannot enumerate PCI devices: {e}"))?
        .peekable();
    if functions.peek().is_none() {
        return Err("the PCI device directory is empty".into());
    }
    let mut unconfirmed = reported.clone();
    for entry in functions {
        let entry = entry.map_err(|e| format!("cannot enumerate PCI device: {e}"))?;
        let slot = entry.file_name();
        let address = slot.to_str().ok_or("invalid PCI device name")?;
        let path = entry.path();
        let vendor = std::fs::read_to_string(path.join("vendor"))
            .map_err(|e| format!("cannot read PCI vendor for {address}: {e}"))?;
        let vendor = vendor
            .trim()
            .strip_prefix("0x")
            .filter(|id| id.len() == 4 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| format!("invalid PCI vendor for {address}"))?;
        if !vendor.eq_ignore_ascii_case("15b3") {
            continue;
        }
        if unconfirmed.remove(address) {
            continue;
        }
        // Even a Mellanox bridge can be all that remains visible from an
        // inaccessible adapter. An empty MFT report cannot account for it.
        if !reported.is_empty()
            && std::fs::read_to_string(path.join("class"))
                .is_ok_and(|class| matches!(class.trim(), "0x060400" | "0x060401"))
            && let Ok(bridge) = path.canonicalize()
            && reported.iter().any(|bdf| {
                pci.join(bdf).canonicalize().is_ok_and(|pf| {
                    pf.parent()
                        .is_some_and(|parent| parent.starts_with(&bridge))
                })
            })
        {
            continue;
        }
        // MFT can report a physical function once for all of its VFs.
        let parent = path.join("physfn").canonicalize().ok();
        if parent
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|pf| reported.contains(pf))
        {
            continue;
        }
        // BlueField-2 and BlueField-3 expose RShim separately from their NIC PF. Other physical
        // functions at the same slot still need their own entry in the report.
        if let Some((card, _)) = address.rsplit_once('.')
            && reported.contains(&format!("{card}.0"))
            && std::fs::read_to_string(path.join("device"))
                .is_ok_and(|id| matches!(id.trim(), "0xc2d3" | "0xc2d4" | "0xc2d5"))
        {
            continue;
        }
        return Err(format!(
            "whole-host PCI inventory omitted Mellanox function {address}"
        ));
    }
    if let Some(address) = unconfirmed.first() {
        return Err(format!(
            "reported PCI function {address} is absent or is not Mellanox hardware"
        ));
    }
    Ok(())
}

/// Divide the remaining startup budget among at least one PCI function,
/// leaving time to stop a slow reader before trying the next function.
fn startup_running_version_timeout(remaining: Duration, functions_left: usize) -> Duration {
    let share = remaining / u32::try_from(functions_left).unwrap_or(u32::MAX);
    if functions_left == 1 {
        return share;
    }
    // On a wide host a card's entire share can be shorter than the cleanup
    // allowance. Still give that card half its share to return a version.
    let cleanup = SETTLEMENT_TIMEOUT.min(share / 2);
    share - cleanup
}

/// Discover RDMA paths as each card is visited. Its driver can finish binding
/// while we're waiting for another card earlier in the report.
async fn read_running_versions(
    sysfs: &Path,
    devices: &mut [MlxDeviceInfo],
    timeout: Duration,
    budget: RunningVersionBudget,
    executor: &FirmwareToolExecutor,
    workers: &'static tokio::sync::Semaphore,
) -> Result<(), DeviceDiscoveryError> {
    let startup_deadline = tokio::time::Instant::now() + timeout;
    let count = devices.len();
    for (i, device) in devices.iter_mut().enumerate() {
        let now = tokio::time::Instant::now();
        let functions_left = count - i;
        let read_timeout = match budget {
            RunningVersionBudget::Startup => startup_running_version_timeout(
                startup_deadline.saturating_duration_since(now),
                functions_left,
            ),
            RunningVersionBudget::Requested => timeout,
        };
        if read_timeout.is_zero() {
            warn!(
                functions_left,
                "running firmware version scan reached its deadline"
            );
            break;
        }
        let card_deadline = now + read_timeout;
        let root = sysfs.to_owned();
        let pci = device.pci_name.clone();
        let path = match read_pci_metadata(card_deadline, workers, move || {
            running_version_path(&root, &pci)
        })
        .await
        {
            Ok(Some(path)) => path,
            Ok(None) => continue,
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    && matches!(budget, RunningVersionBudget::Startup) =>
            {
                warn!(%error, functions_left, "skipping remaining running versions while a PCI metadata lookup is blocked");
                break;
            }
            Err(error) => {
                warn!(%error, pci_name = %device.pci_name, "cannot locate running firmware version");
                continue;
            }
        };
        let remaining = card_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            continue;
        }
        // fw_ver can read the NIC's registers. Let the supervisor reap the
        // reader even after the deadline before Scout releases its host claim.
        let Some(path) = path.to_str() else {
            debug!(pci_name = %device.pci_name, "RDMA firmware version path is not UTF-8");
            continue;
        };
        let read = CommandSpec::new("/bin/cat").arg(path);
        match executor.execute(&read, remaining).await {
            Ok(output) if output.status.success() => {
                device.fw_version_running = std::str::from_utf8(&output.stdout)
                    .ok()
                    .and_then(|version| parse_optional_xml_field(version.trim()));
            }
            Err(error) => {
                if matches!(&error, AttemptError::Started { status, cleanup_errors, .. } if status.is_none() || !cleanup_errors.is_empty())
                {
                    return Err(DeviceDiscoveryError::RunningVersionAttempt(error.into()));
                }
                warn!(%error, pci_name = %device.pci_name, "running firmware version reader failed");
            }
            Ok(output) => {
                debug!(status = %output.status, pci_name = %device.pci_name, "RDMA firmware version unavailable")
            }
        }
    }
    Ok(())
}

/// Read the selected MST entry only; a following device's metadata cannot fill
/// in missing identity for this one. `mst status` indents each entry's metadata.
fn resolve_mst_pci_address(alias: &str, status: &str) -> Result<String, DeviceDiscoveryError> {
    let mut selected = false;
    let mut seen = false;
    let mut address = None;
    for line in status.lines() {
        let mut fields = line.split_whitespace();
        let Some(first) = fields.next() else {
            selected = false;
            continue;
        };
        if first.starts_with("/dev/mst/") {
            selected = first == alias;
            if selected {
                if seen || fields.next() != Some("-") {
                    return Err(DeviceDiscoveryError::InvalidMstReport(format!(
                        "invalid or repeated device entry for {alias}",
                    )));
                }
                seen = true;
            }
            continue;
        }
        if !line.starts_with(char::is_whitespace) {
            selected = false;
        }
        if !selected {
            continue;
        }
        for field in std::iter::once(first).chain(fields) {
            let Some(value) = field.strip_prefix("domain:bus:dev.fn=") else {
                continue;
            };
            if address.is_some() {
                return Err(DeviceDiscoveryError::InvalidMstReport(format!(
                    "multiple PCI mappings for {alias}",
                )));
            }
            address = Some(
                (value.len() == 12)
                    .then(|| normalize_pci_address(value))
                    .flatten()
                    .ok_or_else(|| {
                        DeviceDiscoveryError::InvalidMstReport(format!(
                            "invalid full PCI address for {alias}: {value}",
                        ))
                    })?,
            );
        }
    }
    address.ok_or_else(|| {
        DeviceDiscoveryError::InvalidMstReport(format!("no PCI mapping for {alias}"))
    })
}

/// `normalize_pci_address` validates a PCI function without querying hardware.
///
/// Accepts ASCII `dddd:bb:ss.f` or `bb:ss.f` with hexadecimal domain, bus, and
/// slot, slot `00` through `1f`, and function `0` through `7`. Returns the
/// lowercase address, adding domain `0000` only when it was omitted. Malformed
/// addresses and MST paths return `None`. Consumers use this same check before
/// matching or grouping devices.
pub fn normalize_pci_address(device: &str) -> Option<String> {
    let device = match device.len() {
        7 => format!("0000:{device}"),
        12 => device.to_string(),
        _ => return None,
    };
    let bytes = device.as_bytes();
    if bytes[4] != b':'
        || bytes[7] != b':'
        || bytes[10] != b'.'
        || !bytes[..4]
            .iter()
            .chain(&bytes[5..7])
            .chain(&bytes[8..10])
            .all(u8::is_ascii_hexdigit)
        || !matches!(bytes[8], b'0' | b'1')
        || !matches!(bytes[11], b'0'..=b'7')
    {
        return None;
    }
    Some(device.to_ascii_lowercase())
}

/// Keep the all-device query bounded without changing legacy synchronous readers.
async fn discover_devices_with_program(
    program: &Path,
    timeout: Duration,
    executor: &FirmwareToolExecutor,
) -> Result<Vec<MlxDeviceInfo>, DeviceDiscoveryError> {
    let output = query_devices(program, timeout, executor).await?;
    parse_devices_output(output, parse_mlxfwmanager_xml).map(|(devices, _)| devices)
}

/// Run one supervised whole-host MFT query without interpreting its exit status.
async fn query_devices(
    program: &Path,
    timeout: Duration,
    executor: &FirmwareToolExecutor,
) -> Result<Output, DeviceDiscoveryError> {
    let command = CommandSpec::new(program.to_string_lossy()).args(["--query-format", "xml"]);
    Ok(executor.execute(&command, timeout).await?)
}

/// `discover_device_bounded` queries one PCI address, MST path, or other MFT-supported locator.
///
/// Runs `mlxfwmanager --dev <device> --query-format xml` once with a 30-second
/// deadline covering execution and output collection. Exit codes 0 and 1 are
/// accepted only with valid UTF-8 XML describing exactly one device. Missing
/// optional hardware facts remain absent; callers validate identity and firmware.
///
/// Each output stream is capped at 1 MiB. Linux and a sibling
/// `mlx-firmware-supervisor` executable are required. Successful completion waits
/// for the tool, all descendants, and both streams within the query deadline.
/// Failure or timeout requests termination with up to five seconds for cleanup,
/// then up to five more seconds for result delivery. Cancellation requests the
/// same cleanup without waiting for confirmation. Other platforms fail before
/// spawning. Unusable-report errors retain at most the first 4 KiB of stderr.
pub async fn discover_device_bounded(device: &str) -> Result<MlxDeviceInfo, DeviceDiscoveryError> {
    discover_device_bounded_with_executor(device, &FirmwareToolExecutor::default()).await
}

/// `discover_device_bounded_with_executor` uses the caller's supervisor location.
/// All query limits and validation follow [`discover_device_bounded`].
pub async fn discover_device_bounded_with_executor(
    device: &str,
    executor: &FirmwareToolExecutor,
) -> Result<MlxDeviceInfo, DeviceDiscoveryError> {
    discover_device_with_program(Path::new("mlxfwmanager"), device, QUERY_TIMEOUT, executor).await
}

pub(crate) async fn discover_device_with_program(
    program: &Path,
    device: &str,
    timeout: Duration,
    executor: &FirmwareToolExecutor,
) -> Result<MlxDeviceInfo, DeviceDiscoveryError> {
    let command = CommandSpec::new(program.to_string_lossy()).args([
        "--dev",
        device,
        "--query-format",
        "xml",
    ]);
    let output = executor.execute(&command, timeout).await?;
    parse_query_output(output)
}

fn parse_query_output(output: Output) -> Result<MlxDeviceInfo, DeviceDiscoveryError> {
    let (devices, diagnostics) = parse_devices_output(output, parse_mlxfwmanager_xml)?;
    let [device]: [MlxDeviceInfo; 1] =
        devices.try_into().map_err(|devices: Vec<MlxDeviceInfo>| {
            DeviceDiscoveryError::InvalidReport(format!(
                "expected one device, received {}; stderr: {diagnostics}",
                devices.len()
            ))
        })?;
    Ok(device)
}

/// Only the PCI inventory used for firmware decisions requires a complete document.
fn parse_pci_inventory_xml(xml: &str) -> Result<Vec<MlxDeviceInfo>, String> {
    #[derive(Deserialize)]
    enum Inventory {
        Devices(DevicesXml),
    }
    let Inventory::Devices(devices) = parse_complete_inventory_xml(xml)?;
    devices_from_xml(devices)
}

/// MFT can leave stdout empty or emit XML on exit 20. Reject rows and other
/// vendor errors before treating the PCI scan as confirmation of absence.
fn verify_empty_query_output(stdout: &[u8]) -> Result<(), String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    enum EmptyInventory {
        Devices {},
        SVMInventory {
            #[serde(rename = "@lang")]
            _language: Option<String>,
            #[serde(rename = "SPStatus")]
            status: Status,
        },
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Status {
        #[serde(rename = "@result")]
        result: bool,
        #[serde(rename = "Message")]
        message: Message,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Message {
        #[serde(rename = "@id")]
        id: u32,
        #[serde(rename = "$text")]
        _description: String,
    }

    let xml =
        std::str::from_utf8(stdout).map_err(|error| format!("invalid MFT output: {error}"))?;
    if xml
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Ok(());
    }
    match parse_complete_inventory_xml(xml)? {
        EmptyInventory::Devices {} => Ok(()),
        EmptyInventory::SVMInventory { status, .. }
            if !status.result && status.message.id == 20 =>
        {
            Ok(())
        }
        _ => Err("MFT reported a different status in its exit-20 inventory".into()),
    }
}

/// Deserializing a single struct normally accepts any root name and stops at
/// its closing tag. The inventory enums check the root and this check rejects
/// any second document or malformed data after the first one.
fn parse_complete_inventory_xml<T: serde::de::DeserializeOwned>(xml: &str) -> Result<T, String> {
    use quick_xml::events::Event;
    use quick_xml::events::attributes::Attributes;

    // The parser preserves literal controls in text that Serde may discard.
    if xml.chars().any(|ch| {
        matches!(ch,
            '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}'
        )
    }) {
        return Err("invalid literal XML character in the MFT inventory".into());
    }
    // Serde skips XML declarations, even when one appears after the report.
    let mut events = quick_xml::Reader::from_str(xml);
    events.config_mut().check_comments = true;
    let mut has_doctype = false;
    let mut has_root = false;
    loop {
        let at_start = events.buffer_position() == 0;
        match events.read_event() {
            Ok(Event::Eof) => break,
            Ok(Event::Decl(_)) if !at_start => {
                return Err("unexpected XML declaration in the MFT inventory".into());
            }
            Ok(Event::Decl(decl)) => {
                if !matches!(decl.version().as_deref(), Ok(b"1.0" | b"1.1")) {
                    return Err("invalid XML version in the MFT inventory".into());
                }
                // version() checks the first attribute. Only encoding followed by
                // standalone may follow it; the deserializer skips this declaration.
                let declaration = std::str::from_utf8(&decl)
                    .map_err(|error| format!("invalid MFT inventory XML: {error}"))?;
                let mut has_standalone = false;
                for attribute in Attributes::new(declaration, b"xml".len()) {
                    let attribute =
                        attribute.map_err(|error| format!("invalid MFT inventory XML: {error}"))?;
                    match attribute.key.as_ref() {
                        b"version" => {}
                        b"encoding"
                            if !has_standalone
                                && attribute.value.first().is_some_and(u8::is_ascii_alphabetic)
                                && attribute.value.iter().all(|byte| {
                                    byte.is_ascii_alphanumeric()
                                        || matches!(byte, b'.' | b'_' | b'-')
                                }) => {}
                        b"standalone" if matches!(attribute.value.as_ref(), b"yes" | b"no") => {
                            has_standalone = true;
                        }
                        _ => return Err("invalid XML declaration in the MFT inventory".into()),
                    }
                }
            }
            Ok(Event::DocType(_)) if has_doctype || has_root => {
                return Err("unexpected XML DOCTYPE in the MFT inventory".into());
            }
            Ok(Event::DocType(doctype)) => {
                // Inventory supports a bare root declaration, not DTD subsets
                // or external declarations that the deserializer would ignore.
                if !matches!(doctype.trim_ascii(), b"Devices" | b"SVMInventory") {
                    return Err("unsupported XML DOCTYPE in the MFT inventory".into());
                }
                has_doctype = true;
            }
            Ok(Event::PI(instruction)) if instruction.target().is_empty() => {
                return Err(
                    "missing XML processing instruction target in the MFT inventory".into(),
                );
            }
            Ok(Event::Start(_) | Event::Empty(_)) => has_root = true,
            Ok(_) => {}
            Err(error) => return Err(format!("invalid MFT inventory XML: {error}")),
        }
    }

    let mut reader = quick_xml::de::Deserializer::from_str(xml.trim_ascii());
    let document = T::deserialize(&mut reader)
        .map_err(|error| format!("invalid MFT inventory XML: {error}"))?;
    if !reader.is_empty() {
        return Err("unexpected data after the MFT inventory XML".into());
    }
    Ok(document)
}

/// Keep the bounded vendor diagnostic and mark omitted bytes explicitly.
fn query_diagnostics(diagnostics: &[u8]) -> String {
    if diagnostics.len() > MAX_QUERY_DIAGNOSTIC_BYTES {
        format!(
            "{} [truncated]",
            String::from_utf8_lossy(&diagnostics[..MAX_QUERY_DIAGNOSTIC_BYTES])
        )
    } else {
        String::from_utf8_lossy(diagnostics).into_owned()
    }
}

/// Apply the common exit, encoding, and diagnostic policy before cardinality checks.
fn parse_devices_output(
    output: Output,
    parse_xml: impl FnOnce(&str) -> Result<Vec<MlxDeviceInfo>, String>,
) -> Result<(Vec<MlxDeviceInfo>, String), DeviceDiscoveryError> {
    let (status, xml, diagnostics) = (
        output.status,
        output.stdout,
        query_diagnostics(&output.stderr),
    );
    // Locked devices can return usable XML with code 1. Keep stderr when that
    // report cannot be used, since it may explain missing access or device facts.
    if !matches!(status.code(), Some(0) | Some(1)) {
        return Err(DeviceDiscoveryError::InvalidReport(format!(
            "query exited with {status}: {diagnostics}"
        )));
    }
    let xml = String::from_utf8(xml).map_err(|source| DeviceDiscoveryError::ReportEncoding {
        source,
        stderr: diagnostics.clone(),
    })?;
    let devices = parse_xml(&xml).map_err(|error| {
        DeviceDiscoveryError::InvalidReport(format!("{error}; stderr: {diagnostics}"))
    })?;
    Ok((devices, diagnostics))
}

// discover_devices_with_filters finds devices that match
// the specified filters.
pub fn discover_devices_with_filters(filter: DeviceFilter) -> Result<Vec<MlxDeviceInfo>, String> {
    let all_devices = discover_devices()?;

    let filtered_devices: Vec<MlxDeviceInfo> = all_devices
        .into_iter()
        .filter(|device| {
            let matches = filter.matches(device);
            debug!(
                device = device.pci_name_pretty(),
                device_type = device.device_type_pretty(),
                part_number = device.part_number_pretty(),
                firmware_version = device.fw_version_current_pretty(),
                matches,
                "Device matches filter"
            );
            matches
        })
        .collect();

    debug!(
        device_count = filtered_devices.len(),
        %filter,
        "Found devices matching filter"
    );

    Ok(filtered_devices)
}

/// Parses MFT device XML, retaining devices with missing optional hardware facts.
/// Missing facts and MFT placeholders become `None`. Malformed XML, missing
/// `pciName` or `type` attributes, and reports without device entries are errors.
pub fn parse_mlxfwmanager_xml(xml_content: &str) -> Result<Vec<MlxDeviceInfo>, String> {
    let devices_xml: DevicesXml =
        from_str(xml_content).map_err(|e| format!("Failed to parse mlxfwmanager XML: {e}"))?;
    devices_from_xml(devices_xml)
}

/// Preserve reported device facts; missing optional fields remain unknown.
fn devices_from_xml(devices_xml: DevicesXml) -> Result<Vec<MlxDeviceInfo>, String> {
    let mut devices = Vec::new();

    for device_xml in devices_xml.devices {
        let pci_name = convert_pci_name_to_address(&device_xml.pci_name)?;

        // If the MAC fails to parse, just return None.
        let base_mac = MacAddress::from_str(&device_xml.macs.base_mac).ok();
        // ...and if any of the "optional" fields look to have been
        // excluded by mlxfwmanager, parse it into None.
        let device_info = MlxDeviceInfo {
            pci_name,
            device_type: device_xml.device_type,
            psid: parse_optional_xml_field(&device_xml.psid),
            device_description: parse_optional_xml_field(&device_xml.description),
            part_number: parse_optional_xml_field(&device_xml.part_number),
            status: parse_optional_xml_field(&device_xml.status),
            fw_version_running: None,
            fw_version_current: device_xml
                .versions
                .fw
                .as_ref()
                .and_then(|fw| parse_optional_xml_field(&fw.current)),
            pxe_version_current: device_xml
                .versions
                .pxe
                .as_ref()
                .and_then(|pxe| parse_optional_xml_field(&pxe.current)),
            uefi_version_current: device_xml
                .versions
                .uefi
                .as_ref()
                .and_then(|uefi| parse_optional_xml_field(&uefi.current)),
            uefi_version_virtio_blk_current: device_xml
                .versions
                .uefi_virtio_blk
                .as_ref()
                .and_then(|virtio_blk| parse_optional_xml_field(&virtio_blk.current)),
            uefi_version_virtio_net_current: device_xml
                .versions
                .uefi_virtio_net
                .as_ref()
                .and_then(|virtio_net| parse_optional_xml_field(&virtio_net.current)),
            base_mac,
            base_guid: parse_optional_xml_field(&device_xml.guids.base_guid),
        };
        devices.push(device_info);
    }

    debug!(device_count = devices.len(), "Discovered MLX devices");
    Ok(devices)
}

// parse_optional_xml_field converts common "missing" indicators to None
// for optional fields.
fn parse_optional_xml_field(value: &str) -> Option<String> {
    if value.is_empty() || value == "--" || value == "N/A" {
        None
    } else {
        Some(value.to_string())
    }
}

// convert_pci_name_to_address converts PCI device name from
// mlxfwmanager format to mlxconfig format.
pub fn convert_pci_name_to_address(pci_name: &str) -> Result<String, String> {
    // Clean up the PCI address format if needed
    let cleaned_address = if pci_name.starts_with("0000:") {
        // Remove leading domain if present: "0000:01:00.0" -> "01:00.0".
        pci_name
            .strip_prefix("0000:")
            .unwrap_or(pci_name)
            .to_string()
    } else {
        // Pass through MST device paths or already-clean PCI addresses.
        pci_name.to_string()
    };

    debug!(
        pci_name,
        pci_address = cleaned_address.as_str(),
        "Converted PCI name to address"
    );
    Ok(cleaned_address)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::runner::write_fixture_executables;

    #[cfg(unix)]
    const DEVICE_XML: &str = r#"<Devices><Device pciName="ab:01.0" type="BlueField3" partNumber="part" psid="PSID"><Versions><FW current="32.43.1014"/></Versions></Device></Devices>"#;

    const MST_STATUS: &str = "MST modules:\n------------\nMST PCI module loaded\nMST PCI configuration module loaded\n\nMST devices:\n------------\n/dev/mst/mt41692_pciconf1         - PCI configuration cycles access.\n                                   domain:bus:dev.fn=0001:CA:00.1 addr.reg=88 data.reg=92 cr_bar.gw_offset=-1\n                                   Chip revision is: 00\n/dev/mst/mt41692_pciconf0         - PCI configuration cycles access.\n                                   domain:bus:dev.fn=0000:AB:01.0 addr.reg=88 data.reg=92 cr_bar.gw_offset=-1\n                                   Chip revision is: 00\n";

    #[test]
    fn direct_inventory_populates_running_firmware_without_resolving_aliases() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        let sysfs = tempfile::tempdir().unwrap();
        for (pci_name, version) in [
            ("0001:ab:01.0", "32.42.1000\n"),
            ("0000:ab:01.0", "32.41.1000\n"),
        ] {
            let rdma_device = sysfs
                .path()
                .join(format!("bus/pci/devices/{pci_name}/infiniband/mlx5_0"));
            std::fs::create_dir_all(&rdma_device).unwrap();
            std::fs::write(rdma_device.join("fw_ver"), version).unwrap();
        }
        let devices = discover_devices_from_direct_output(
            Output {
                status: ExitStatus::from_raw(1 << 8),
                stdout: br#"<Devices><Device pciName="0001:ab:01.0" type="BlueField3"><Versions><FW current="32.43.1014"/></Versions></Device><Device pciName="0000:ab:01.0" type="BlueField3"><Versions><FW current="32.43.1014"/></Versions></Device><Device pciName="/dev/mst/mt41692_pciconf0" type="BlueField3"/></Devices>"#.to_vec(),
                stderr: Vec::new(),
            },
            sysfs.path(),
        )
        .unwrap();

        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].pci_name, "0001:ab:01.0");
        assert_eq!(devices[0].fw_version_current.as_deref(), Some("32.43.1014"));
        assert_eq!(devices[0].fw_version_running.as_deref(), Some("32.42.1000"));
        assert_eq!(devices[1].pci_name, "ab:01.0");
        assert_eq!(devices[1].fw_version_current.as_deref(), Some("32.43.1014"));
        assert_eq!(devices[1].fw_version_running.as_deref(), Some("32.41.1000"));
        assert_eq!(devices[2].pci_name, "/dev/mst/mt41692_pciconf0");
        assert_eq!(devices[2].fw_version_running, None);
    }

    #[test]
    fn running_firmware_requires_one_readable_device_for_the_exact_pci_function() {
        use carbide_test_support::value_scenarios;

        #[derive(Debug)]
        struct Input {
            pci_name: &'static str,
            devices: &'static [Option<&'static str>],
        }

        value_scenarios!(
            run = |Input { pci_name, devices }| {
                let sysfs = tempfile::tempdir().unwrap();
                let pci_devices = sysfs.path().join("bus/pci/devices");
                let neighbor = pci_devices.join("0000:ab:01.1/infiniband/mlx5_0");
                std::fs::create_dir_all(&neighbor).unwrap();
                std::fs::write(neighbor.join("fw_ver"), "32.42.1000\n").unwrap();
                for (index, version) in devices.iter().enumerate() {
                    let device = pci_devices
                        .join(pci_name)
                        .join("infiniband")
                        .join(format!("mlx5_{index}"));
                    std::fs::create_dir_all(&device).unwrap();
                    if let Some(version) = version {
                        std::fs::write(device.join("fw_ver"), version).unwrap();
                    }
                }
                running_firmware_version(sysfs.path(), pci_name)
            };
            "exact PCI domain and function with trimmed driver version" {
                Input { pci_name: "0001:ab:01.1", devices: &[Some(" 32.43.1014\n")] }
                    => Some("32.43.1014".to_string()),
            }
            "no driver device cannot borrow another PCI function's version" {
                Input { pci_name: "0001:ab:01.1", devices: &[] } => None,
            }
            "multiple driver devices are ambiguous even if only one is readable" {
                Input { pci_name: "0001:ab:01.1", devices: &[Some("32.43.1014\n"), None] }
                    => None,
            }
            "empty driver version is unavailable" {
                Input { pci_name: "0001:ab:01.1", devices: &[Some(" \n")] } => None,
            }
            "missing version file is unavailable" {
                Input { pci_name: "0001:ab:01.1", devices: &[None] } => None,
            }
            "unsafe PCI locator cannot select an existing path" {
                Input { pci_name: "../outside", devices: &[Some("32.43.1014\n")] } => None,
            }
        );
    }

    /// An MST alias gets identity only from its own unique metadata block, never
    /// from a neighboring device, repeated row, or partial PCI spelling.
    #[test]
    fn mst_aliases_require_one_exact_device_mapping() {
        use carbide_test_support::Outcome::{Fails, Yields};
        use carbide_test_support::scenarios;

        scenarios!(run = |status| resolve_mst_pci_address("/dev/mst/mt41692_pciconf0", status).map_err(drop);
            // MFT emits full BDF metadata below each path; preserve its domain.
            "documented per-device metadata" {
                MST_STATUS => Yields("0000:ab:01.0".to_string()),
            }
            // A neighboring path or detached metadata cannot repair a missing mapping.
            "missing selected mapping" {
                // The next device's valid metadata belongs to that device only.
                "/dev/mst/mt41692_pciconf0 - PCI configuration cycles access.\n/dev/mst/other - PCI configuration cycles access.\n  domain:bus:dev.fn=0000:ab:01.0\n" => Fails,
                // Prefix matching must not confuse another function's MST path.
                "/dev/mst/mt41692_pciconf0.1 - PCI configuration cycles access.\n  domain:bus:dev.fn=0000:ab:01.0\n" => Fails,
                // Metadata before the selected header has no selected owner.
                "  domain:bus:dev.fn=0000:ab:01.0\n/dev/mst/mt41692_pciconf0 - PCI configuration cycles access.\n" => Fails,
                // A new status section ends the current device's metadata.
                "/dev/mst/mt41692_pciconf0 - PCI configuration cycles access.\nRemote MST devices:\n  domain:bus:dev.fn=0000:ab:01.0\n" => Fails,
            }
            // Even identical repeated rows are not a unique mapping.
            "repeated or ambiguous mappings" {
                // Do not pick the first of two rows naming the same alias.
                "/dev/mst/mt41692_pciconf0 - PCI configuration cycles access.\n  domain:bus:dev.fn=0000:ab:01.0\n/dev/mst/mt41692_pciconf0 - PCI configuration cycles access.\n  domain:bus:dev.fn=0000:ab:01.0\n" => Fails,
                // Multiple metadata values cannot silently choose a PCI domain.
                "/dev/mst/mt41692_pciconf0 - PCI configuration cycles access.\n  domain:bus:dev.fn=0000:ab:01.0 domain:bus:dev.fn=0001:ab:01.0\n" => Fails,
            }
            // Metadata must supply an explicit domain and a valid PCI device number.
            "invalid full PCI addresses" {
                // MST metadata must identify the domain rather than default it.
                "/dev/mst/mt41692_pciconf0 - PCI configuration cycles access.\n  domain:bus:dev.fn=ab:01.0\n" => Fails,
                // A full-width string still has to satisfy PCI field bounds.
                "/dev/mst/mt41692_pciconf0 - PCI configuration cycles access.\n  domain:bus:dev.fn=0000:ab:20.0\n" => Fails,
            }
        );
    }

    /// Startup resolves MST paths through the supervised command while preserving
    /// report order and hardware facts; an all-PCI report must not run MST at all.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pci_inventory_resolves_mst_paths_before_publication() {
        struct Case {
            scenario: &'static str,
            xml: &'static str,
            addresses: &'static [&'static str],
            queries_mst: bool,
        }

        for case in [
            // The status table orders aliases differently from discovery, and a
            // direct PCI card between them must retain its position and facts.
            Case {
                scenario: "mixed aliases and PCI addresses",
                xml: r#"<Devices><Device pciName="/dev/mst/mt41692_pciconf0" type="BlueField3" partNumber="part-a" psid="PSID-A"><Versions><FW current="32.43.1014"/></Versions><MACs Base_Mac="020000000001"/><GUIDs Base_Guid="0011223344556677"/></Device><Device pciName="0002:AB:02.0" type="ConnectX7" partNumber="part-b" psid="PSID-B"/><Device pciName="/dev/mst/mt41692_pciconf1" type="BlueField3"/></Devices>"#,
                addresses: &["0000:ab:01.0", "0002:ab:02.0", "0001:ca:00.1"],
                queries_mst: true,
            },
            // Hosts that already report PCI addresses need no MST installation.
            Case {
                scenario: "PCI addresses need no MST query",
                xml: DEVICE_XML,
                addresses: &["0000:ab:01.0"],
                queries_mst: false,
            },
        ] {
            let directory = tempfile::tempdir().unwrap();
            std::fs::write(directory.path().join("inventory.xml"), case.xml).unwrap();
            std::fs::write(directory.path().join("mst-status"), MST_STATUS).unwrap();
            let rdma_device = directory.path().join(format!(
                "bus/pci/devices/{}/infiniband/mlx5_0",
                case.addresses[0],
            ));
            for address in case.addresses {
                write_pci_vendor(directory.path(), address, "0x15b3");
            }
            if !case.queries_mst {
                // Linux also lists the BF3's RShim function and VFs that share
                // the reported PF's image. Neither is a missing firmware target.
                let vf = write_pci_vendor(directory.path(), "0000:ab:01.1", "0x15b3");
                std::os::unix::fs::symlink("../0000:ab:01.0", vf.join("physfn")).unwrap();
                let rshim = write_pci_vendor(directory.path(), "0000:ab:01.2", "0x15b3");
                std::fs::write(rshim.join("device"), "0xc2d5").unwrap();
                // MFT lists network endpoints behind a PCI bridge, not the bridge itself.
                let bridge = write_pci_vendor(directory.path(), "0000:aa:00.0", "0x15b3");
                std::fs::write(bridge.join("class"), "0x060400").unwrap();
                place_pci_function_under(
                    &directory.path().join("bus/pci/devices/0000:ab:01.0"),
                    &bridge,
                );
            }
            std::fs::create_dir_all(&rdma_device).unwrap();
            std::fs::write(rdma_device.join("fw_ver"), "32.42.1000\n").unwrap();

            write_fixture_executables(
                directory.path(),
                &[
                    (
                        "mlxfwmanager",
                        "#!/bin/sh\ncd -- \"${0%/*}\"\nprintf '%s\\n' \"$@\" > query-arguments\necho 'MFT query fixture diagnostic' >&2\ncat inventory.xml\nexit 1\n",
                    ),
                    (
                        "mst",
                        "#!/bin/sh\ncd -- \"${0%/*}\"\nprintf '%s\\n' \"$@\" > mst-arguments\ncat mst-status\n",
                    ),
                ],
            )
            .await;

            let devices = tokio::time::timeout(
                Duration::from_secs(5),
                discover_pci_devices_with_programs(
                    &directory.path().join("mlxfwmanager"),
                    &directory.path().join("mst"),
                    directory.path(),
                    QUERY_TIMEOUT,
                    RunningVersionBudget::Startup,
                    &crate::runner::test_firmware_executor(),
                ),
            )
            .await
            .expect("both inventory commands must finish within the fixture watchdog")
            .unwrap_or_else(|error| panic!("{}: {error}", case.scenario));
            let mut expected = parse_mlxfwmanager_xml(case.xml).unwrap();
            for (device, address) in expected.iter_mut().zip(case.addresses) {
                device.pci_name = (*address).to_string();
            }
            expected[0].fw_version_running = Some("32.42.1000".to_string());
            assert_eq!(devices, expected, "{}", case.scenario);
            assert_eq!(
                std::fs::read_to_string(directory.path().join("query-arguments")).unwrap(),
                "--query-format\nxml\n",
                "{}",
                case.scenario,
            );
            if !case.queries_mst {
                // An independent function can occupy this same slot. Accepting
                // the PF on its behalf would silently skip its firmware.
                let omitted = write_pci_vendor(directory.path(), "0000:ab:01.3", "0x15b3");
                std::fs::write(omitted.join("class"), "0x020000").unwrap();
                std::fs::write(omitted.join("device"), "0xa2dc").unwrap();
                let error = discover_pci_devices_with_programs(
                    &directory.path().join("mlxfwmanager"),
                    &directory.path().join("mst"),
                    directory.path(),
                    QUERY_TIMEOUT,
                    RunningVersionBudget::Startup,
                    &crate::runner::test_firmware_executor(),
                )
                .await
                .unwrap_err();
                let DeviceDiscoveryError::IncompleteInventory { devices, reason } = error else {
                    panic!("expected partial inventory, got {error}");
                };
                assert!(
                    reason.contains("omitted Mellanox function 0000:ab:01.3"),
                    "{reason}"
                );
                assert!(reason.contains("MFT query fixture diagnostic"), "{reason}");
                // Legacy callers retain normalized rows, without driver reads
                // on an incomplete scan.
                expected[0].fw_version_running = None;
                assert_eq!(devices, expected);
            }
            if case.queries_mst {
                assert_eq!(
                    std::fs::read_to_string(directory.path().join("mst-arguments")).unwrap(),
                    "status\n",
                    "{}",
                    case.scenario,
                );
            } else {
                assert!(
                    !directory.path().join("mst-arguments").exists(),
                    "{}",
                    case.scenario,
                );
            }
        }
    }

    /// Build just the PCI function Linux exposes to the inventory scan.
    #[cfg(target_os = "linux")]
    fn write_pci_vendor(sysfs: &Path, address: &str, vendor: &str) -> std::path::PathBuf {
        let path = sysfs.join("bus/pci/devices").join(address);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("vendor"), vendor).unwrap();
        path
    }

    /// Linux's flat bus directory links to the endpoint under its upstream bridge.
    #[cfg(target_os = "linux")]
    fn place_pci_function_under(endpoint: &Path, bridge: &Path) {
        let downstream = bridge.join(endpoint.file_name().unwrap());
        std::fs::rename(endpoint, &downstream).unwrap();
        std::os::unix::fs::symlink(downstream, endpoint).unwrap();
    }

    /// Set membership must not turn duplicate normalized report rows into a
    /// complete inventory.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pci_inventory_rejects_duplicate_reported_functions() {
        let sysfs = tempfile::tempdir().unwrap();
        write_pci_vendor(sysfs.path(), "0000:ab:01.0", "0x15b3");
        let mut device = parse_mlxfwmanager_xml(DEVICE_XML).unwrap().remove(0);
        device.pci_name = "0000:ab:01.0".to_owned();
        let error = confirm_pci_inventory(sysfs.path(), &[device.clone(), device], QUERY_TIMEOUT)
            .await
            .unwrap_err();
        assert!(error.contains("repeated function 0000:ab:01.0"), "{error}");
    }

    /// BF2 and BF3 management functions can be omitted only when the NIC on
    /// that card is represented. A bridge alone cannot confirm an empty host.
    #[cfg(target_os = "linux")]
    #[test]
    fn bluefield_management_requires_its_own_nic_in_the_report() {
        let sysfs = tempfile::tempdir().unwrap();
        let root = sysfs.path();
        let bridge = write_pci_vendor(root, "0000:03:00.0", "0x15b3");
        std::fs::write(bridge.join("class"), "0x060400").unwrap();
        assert!(check_pci_inventory(root, &BTreeSet::new()).is_err());
        let other = write_pci_vendor(root, "0000:05:00.0", "0x15b3");
        let other_pf = BTreeSet::from(["0000:05:00.0".to_owned()]);
        // An unrelated NIC must not hide a bridge whose own NIC has disappeared.
        assert!(
            check_pci_inventory(root, &other_pf)
                .unwrap_err()
                .contains("0000:03:00.0")
        );
        place_pci_function_under(&other, &bridge);
        let management = write_pci_vendor(root, "0000:04:00.2", "0x15b3");
        std::fs::write(management.join("class"), "0x080100").unwrap();
        let both = BTreeSet::from(["0000:04:00.0".to_owned(), "0000:05:00.0".to_owned()]);
        for id in ["0xc2d3", "0xc2d4", "0xc2d5"] {
            std::fs::write(management.join("device"), id).unwrap();

            assert!(
                check_pci_inventory(root, &other_pf)
                    .unwrap_err()
                    .contains("0000:04:00.2"),
                "{id}"
            );
            let own_pf = write_pci_vendor(root, "0000:04:00.0", "0x15b3");
            assert!(check_pci_inventory(root, &both).is_ok(), "{id}");
            std::fs::remove_dir_all(own_pf).unwrap();
        }
        // A stale report cannot use an absent or unrelated PF to excuse RShim.
        for (scenario, vendor) in [
            ("reported PF is absent", None),
            ("reported PF belongs to another vendor", Some("0x1022")),
        ] {
            if let Some(vendor) = vendor {
                write_pci_vendor(root, "0000:04:00.0", vendor);
            }
            let error = check_pci_inventory(root, &both).unwrap_err();
            assert!(
                error.contains("reported PCI function 0000:04:00.0"),
                "{scenario}: {error}"
            );
        }
    }

    /// Exit 20 can mean an empty host or an inaccessible NIC. Other command
    /// failures must preserve the vendor diagnostic even on a host without NICs.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn empty_inventory_requires_agreement_from_mft_and_pci() {
        let tools = tempfile::tempdir().unwrap();
        write_fixture_executables(
            tools.path(),
            &[(
                "mlxfwmanager",
                concat!(
                    "#!/bin/sh\n",
                    "echo 'no devices to query' >&2\n",
                    "cat \"${0%/*}/mft-output\"\n",
                    "read -r code < \"${0%/*}/exit-code\"\n",
                    "exit \"$code\"\n",
                ),
            )],
        )
        .await;
        // MFT 4.33 emits the same coded status on a host without a NIC and on
        // one whose NIC it could not open. Some queries also return empty stdout.
        const EMPTY_MFT: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<SVMInventory lang="en"><SPStatus result="false"><Message id="20">No devices found or specified</Message></SPStatus></SVMInventory>"#;
        for (scenario, exit, stdout, vendors, empty) in [
            ("no Mellanox hardware", 20, EMPTY_MFT, &["0x1022"][..], true),
            ("empty stdout", 20, "", &["0x1022"], true),
            ("empty device list", 20, "<Devices/>", &["0x1022"], true),
            // A declaration can open the report, but cannot follow its root.
            (
                "trailing XML declaration",
                20,
                r#"<Devices/><?xml version="1.0"?>"#,
                &["0x1022"],
                false,
            ),
            // Serde skips declarations and comments. Invalid ones cannot confirm absence.
            (
                "missing XML version",
                20,
                "<?xml?><Devices/>",
                &["0x1022"],
                false,
            ),
            (
                "malformed XML comment",
                20,
                "<Devices/><!--a--b-->",
                &["0x1022"],
                false,
            ),
            // Conflicting MFT evidence defeats an otherwise credible empty PCI view.
            (
                "device returned on exit 20",
                20,
                DEVICE_XML,
                &["0x1022"],
                false,
            ),
            ("unknown MFT failure", 4, EMPTY_MFT, &["0x1022"], false),
            // Inaccessible NICs and incomplete PCI views leave the report pending.
            (
                "unreported NIC",
                20,
                EMPTY_MFT,
                &["0x1022", "0x15b3"],
                false,
            ),
            ("invalid PCI vendor", 20, EMPTY_MFT, &["unknown"], false),
            ("empty PCI view", 20, EMPTY_MFT, &[], false),
        ] {
            std::fs::write(tools.path().join("mft-output"), stdout).unwrap();
            let sysfs = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(sysfs.path().join("bus/pci/devices")).unwrap();
            for (i, vendor) in vendors.iter().enumerate() {
                write_pci_vendor(sysfs.path(), &format!("0000:{i:02x}:00.0"), vendor);
            }
            std::fs::write(tools.path().join("exit-code"), format!("{exit}\n")).unwrap();
            let result = discover_pci_devices_with_programs(
                &tools.path().join("mlxfwmanager"),
                &tools.path().join("mst"),
                sysfs.path(),
                QUERY_TIMEOUT,
                RunningVersionBudget::Startup,
                &crate::runner::test_firmware_executor(),
            )
            .await;
            if empty {
                assert!(result.unwrap().is_empty(), "{scenario}");
            } else {
                let message = result.unwrap_err().to_string();
                assert!(
                    message.contains(&exit.to_string()) && message.contains("no devices to query"),
                    "{scenario}: {message}"
                );
            }
        }
    }

    /// A complete first element cannot hide a second report or malformed tail.
    #[test]
    fn authoritative_inventory_requires_one_complete_document() {
        for xml in [
            DEVICE_XML.replace("Devices", "UnknownRoot"),
            format!("{DEVICE_XML}{DEVICE_XML}"),
            format!("{DEVICE_XML}<"),
        ] {
            assert!(parse_pci_inventory_xml(&xml).is_err(), "{xml}");
        }
        for (xml, valid) in [
            ("<Devices/><Devices/>", false),
            // Exit 20 cannot override a contradictory success result in its XML.
            (
                r#"<SVMInventory><SPStatus result="true"><Message id="20">No devices found</Message></SPStatus></SVMInventory>"#,
                false,
            ),
            // A different vendor status must not be treated as device absence.
            (
                r#"<SVMInventory><SPStatus result="false"><Message id="21">Query failed</Message></SPStatus></SVMInventory>"#,
                false,
            ),
            // Leading whitespace is valid before a root, not a declaration.
            ("\n<?xml version=\"1.0\"?><Devices/>", false),
            ("\n <Devices/>", true),
            // Serde skips the prolog, so validate duplicate declarations separately.
            (r#"<?xml version="1.0" version="2.0"?><Devices/>"#, false),
            ("<!DOCTYPE Devices><!DOCTYPE Devices><Devices/>", false),
            // Declaration attributes have defined names, values and ordering.
            (
                r#"<?xml version="1.0" standalone="maybe"?><Devices/>"#,
                false,
            ),
            (r#"<?xml version="1.0" foo="bar"?><Devices/>"#, false),
            (r#"<?xml version="1.0" encoding="8-UTF"?><Devices/>"#, false),
            (
                r#"<?xml version="1.0" standalone="yes" encoding="UTF-8"?><Devices/>"#,
                false,
            ),
            // A DOCTYPE belongs to the prolog, never inside the inventory.
            ("<Devices><!DOCTYPE Devices></Devices>", false),
            // One DOCTYPE remains a supported prolog for an empty inventory.
            ("<!DOCTYPE Devices><Devices/>", true),
            // Skipped prolog events cannot hide malformed inventory output.
            ("<!DOCTYPE Devices garbage><Devices/>", false),
            ("<? ?><Devices/>", false),
            ("<?inventory status?><Devices/>", true),
            // Only XML whitespace can stand in for an empty stdout response.
            ("\u{c}", false),
            // The status description is not used, but still has to be XML text.
            (
                "<SVMInventory><SPStatus result=\"false\"><Message id=\"20\">No\u{1} devices</Message></SPStatus></SVMInventory>",
                false,
            ),
            (
                "<SVMInventory><SPStatus result=\"false\"><Message id=\"20\">No\tdevices\nfound</Message></SPStatus></SVMInventory>",
                true,
            ),
            // Optional declaration fields remain accepted in their XML order.
            (
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Devices/>"#,
                true,
            ),
            (r#"<?xml version="1.0" standalone="no"?><Devices/>"#, true),
        ] {
            assert_eq!(
                verify_empty_query_output(xml.as_bytes()).is_ok(),
                valid,
                "{xml}"
            );
        }
    }

    /// A stuck sysfs lookup can outlive its caller, but retries cannot pile up
    /// new workers. Metadata collection resumes once the original lookup exits.
    #[tokio::test]
    async fn metadata_timeout_leaves_room_for_only_the_existing_reader() {
        // Blocking this fixture must not consume another test's PCI reader budget.
        static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let (started, reading) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let deadline = || tokio::time::Instant::now() + QUERY_TIMEOUT;
        let first = tokio::spawn(read_pci_metadata(deadline(), &WORKERS, move || {
            started.send(()).unwrap();
            let _ = blocked.recv();
        }));
        tokio::time::timeout(Duration::from_secs(5), reading)
            .await
            .expect("metadata worker should start")
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(QUERY_TIMEOUT).await;
        tokio::time::resume();
        let result = tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("a blocked metadata read should return after its deadline");
        assert_eq!(result.unwrap().unwrap_err().kind(), io::ErrorKind::TimedOut);
        let second = read_pci_metadata(tokio::time::Instant::now(), &WORKERS, || {
            panic!("prior lookup still running")
        });
        assert_eq!(second.await.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(release);
        assert_eq!(
            read_pci_metadata(deadline(), &WORKERS, || 42)
                .await
                .unwrap(),
            42
        );
    }

    /// An available permit must not start a reader after its deadline expired
    /// while the caller was waiting for that permit.
    #[tokio::test(start_paused = true)]
    async fn metadata_reader_does_not_start_after_its_deadline() {
        use std::future::Future;
        use std::task::Poll;

        static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let permit = WORKERS.acquire().await.unwrap();
        let (started, observed) = tokio::sync::oneshot::channel();
        let read = read_pci_metadata(
            tokio::time::Instant::now() + QUERY_TIMEOUT,
            &WORKERS,
            move || {
                let _ = started.send(());
            },
        );
        tokio::pin!(read);
        std::future::poll_fn(|cx| {
            assert!(read.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        // Make both the permit and its rounded timer ready before the next poll.
        tokio::time::advance(QUERY_TIMEOUT + Duration::from_millis(1)).await;
        drop(permit);
        assert_eq!(read.await.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert!(observed.await.is_err(), "the lookup must never start");
        assert_eq!(WORKERS.available_permits(), 1);
    }

    /// A requested scan keeps visiting cards after a metadata permit timeout.
    /// The third card must still be read once metadata capacity becomes available.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn requested_inventory_continues_after_metadata_waits_expire() {
        use std::future::Future;
        use std::task::Poll;

        static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(0);
        let sysfs = tempfile::tempdir().unwrap();
        let template = parse_mlxfwmanager_xml(DEVICE_XML).unwrap().remove(0);
        let mut devices =
            ["0000:ab:01.0", "0000:ab:02.0", "0000:ab:03.0"].map(|pci| MlxDeviceInfo {
                pci_name: pci.to_owned(),
                ..template.clone()
            });
        // Earlier cards have readable versions too, so accidentally giving one
        // a permit cannot look like the intended timeout.
        for (device, version) in devices.iter().zip(["32.1.0", "32.2.0", "32.42.1000"]) {
            let rdma = sysfs.path().join(format!(
                "bus/pci/devices/{}/infiniband/mlx5_0",
                device.pci_name
            ));
            std::fs::create_dir_all(&rdma).unwrap();
            std::fs::write(rdma.join("fw_ver"), version).unwrap();
        }
        let executor = crate::runner::test_firmware_executor();
        {
            let scan = read_running_versions(
                sysfs.path(),
                &mut devices,
                QUERY_TIMEOUT,
                RunningVersionBudget::Requested,
                &executor,
                &WORKERS,
            );
            tokio::pin!(scan);

            // No permit is available for the first two cards. Poll each wait into
            // place before advancing its clock; native I/O below uses real time.
            tokio::time::pause();
            for _ in 0..2 {
                std::future::poll_fn(|cx| {
                    assert!(scan.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                tokio::time::advance(QUERY_TIMEOUT + Duration::from_millis(1)).await;
            }
            std::future::poll_fn(|cx| {
                assert!(scan.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            tokio::time::resume();
            WORKERS.add_permits(1);

            tokio::time::timeout(Duration::from_secs(10), scan)
                .await
                .expect("the final card should be read after the permit is released")
                .unwrap();
        }
        assert!(devices[0].fw_version_running.is_none());
        assert!(devices[1].fw_version_running.is_none());
        assert_eq!(devices[2].fw_version_running.as_deref(), Some("32.42.1000"));
    }

    /// Inspect the dispatched time budgets without waiting for a real deadline.
    /// A missing helper reply or failed cleanup must preserve the uncertain error.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn driver_reads_use_the_scan_budget_and_propagate_uncertain_cleanup() {
        let sysfs = tempfile::tempdir().unwrap();
        let helper = sysfs.path().join("reader");
        let executor = FirmwareToolExecutor::with_supervisor_path(&helper);
        write_fixture_executables(
            sysfs.path(),
            &[(
                "reader",
                r#"#!/usr/bin/python3
import pathlib, struct, sys
sys.stdout.buffer.write(b"MLX-SUPERVISOR-1\n")
sys.stdout.buffer.flush()
length = struct.unpack(">I", sys.stdin.buffer.read(4))[0]
pathlib.Path(__file__).with_suffix(".request").write_bytes(sys.stdin.buffer.read(length))
# Without a reply file, exit after accepting the request.
reply = pathlib.Path(__file__).with_suffix(".reply")
if reply.exists():
    payload = reply.read_bytes()
    sys.stdout.buffer.write(struct.pack(">I", len(payload)) + payload)
"#,
            )],
        )
        .await;
        let template = parse_mlxfwmanager_xml(DEVICE_XML).unwrap().remove(0);
        let mut devices = [
            "0000:ab:01.0",
            "0000:ab:02.0",
            "0000:ab:03.0",
            "0000:ab:04.0",
        ]
        .map(|pci| MlxDeviceInfo {
            pci_name: pci.to_owned(),
            ..template.clone()
        });
        let rdma = sysfs
            .path()
            .join("bus/pci/devices/0000:ab:01.0/infiniband/mlx5_0");
        std::fs::create_dir_all(&rdma).unwrap();
        let timeout = Duration::from_secs(120);
        for (budget, count, expected_seconds, reader_status) in [
            // Startup shares its deadline. During firmware re-observation, even the
            // first of four cards must have its usual time to produce a version.
            (RunningVersionBudget::Startup, 4, 20, None),
            (RunningVersionBudget::Requested, 4, 120, None),
            // Even a known leader status cannot clear a descendant cleanup failure.
            // A single requested card still gets at most one hardware query timeout.
            (RunningVersionBudget::Requested, 1, 120, Some(0)),
        ] {
            if let Some(status) = reader_status {
                let response = serde_json::json!({"Failed": {
                    "status": status, "stdout": [], "stderr": [], "reason": "Deadline",
                    "cleanup_errors": [{"errno": null, "kind": "Other", "message": "child still running"}]
                }});
                std::fs::write(helper.with_extension("reply"), response.to_string()).unwrap();
            }
            let error = tokio::time::timeout(
                Duration::from_secs(10),
                read_running_versions(
                    sysfs.path(),
                    &mut devices[..count],
                    timeout,
                    budget,
                    &executor,
                    &PCI_METADATA,
                ),
            )
            .await
            .expect("the helper exits immediately after dispatch")
            .unwrap_err();
            assert!(
                matches!(error, DeviceDiscoveryError::RunningVersionAttempt(attempt)
                if matches!(attempt.0.as_ref(), AttemptError::Started { status, cleanup_errors, .. }
                    if status.is_some() == reader_status.is_some() && !cleanup_errors.is_empty()))
            );
            let request: crate::runner::Request =
                serde_json::from_slice(&std::fs::read(helper.with_extension("request")).unwrap())
                    .unwrap();
            assert_eq!(request.program, "/bin/cat");
            assert_eq!(request.args, vec![rdma.join("fw_ver").to_str().unwrap()]);
            let expected = Duration::from_secs(expected_seconds);
            assert!(
                request.timeout <= expected && expected - request.timeout < Duration::from_secs(10),
                "{budget:?}, {count} cards: {:?}",
                request.timeout
            );
        }
    }

    /// Even if earlier readers need their supervisor's cleanup interval, a
    /// later NIC can still be queried within the startup scan budget.
    #[cfg(target_os = "linux")]
    #[test]
    fn slow_reader_cleanup_leaves_time_for_a_later_card() {
        let first = startup_running_version_timeout(QUERY_TIMEOUT, 2);
        let remaining = QUERY_TIMEOUT - first - SETTLEMENT_TIMEOUT;
        assert!(startup_running_version_timeout(remaining, 1) >= Duration::from_secs(10));
    }

    /// A timed-out reader must close its FIFO before the sibling read starts.
    /// The sibling's version must arrive within its requested-scan allowance.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stalled_driver_cannot_hide_its_sibling_or_keep_reading_hardware() {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let sysfs = tempfile::tempdir().unwrap();
        let template = parse_mlxfwmanager_xml(DEVICE_XML).unwrap().remove(0);
        let mut devices = [
            "0000:ab:01.0",
            "0000:ab:02.0",
            "0000:ab:03.0",
            "0000:ab:04.0",
        ]
        .map(|pci| MlxDeviceInfo {
            pci_name: pci.to_owned(),
            ..template.clone()
        });
        let [first, second, _, _] = devices.each_ref().map(|device| {
            sysfs
                .path()
                .join("bus/pci/devices")
                .join(&device.pci_name)
                .join("infiniband/mlx5_0")
        });
        std::fs::create_dir_all(&first).unwrap();
        let version = first.join("fw_ver");
        nix::unistd::mkfifo(&version, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let writer = |path: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open(path)
        };

        let wait_for_reader = async |path: &Path| {
            loop {
                match writer(path) {
                    Ok(file) => return file,
                    Err(e) if e.raw_os_error() == Some(nix::libc::ENXIO) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(e) => panic!("opening fw_ver fixture: {e}"),
                }
            }
        };
        let bind = async {
            // Keep the first reader blocked while the next card's driver binds.
            let _held_writer = wait_for_reader(&version).await;
            std::fs::create_dir_all(&second).unwrap();
            let slow = second.join("fw_ver");
            nix::unistd::mkfifo(&slow, nix::sys::stat::Mode::S_IRWXU).unwrap();
            let mut slow_writer = wait_for_reader(&slow).await;
            // Once the next reader is present the timed-out one must already be gone.
            assert_eq!(
                writer(&version).unwrap_err().raw_os_error(),
                Some(nix::libc::ENXIO)
            );
            // A one-second read fits this card's three-second allowance even
            // with three functions still to visit.
            tokio::time::sleep(Duration::from_secs(1)).await;
            writeln!(slow_writer, "32.42.1000").unwrap();
        };
        let executor = crate::runner::test_firmware_executor();
        let read = read_running_versions(
            sysfs.path(),
            &mut devices,
            Duration::from_secs(3),
            RunningVersionBudget::Requested,
            &executor,
            &PCI_METADATA,
        );
        let ((), result) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(bind, read) })
                .await
                .expect("a stalled driver must release the inventory caller");
        result.unwrap();
        assert_eq!(devices[0].fw_version_running, None);
        assert_eq!(devices[1].fw_version_running.as_deref(), Some("32.42.1000"));
    }

    /// Exit status, cardinality and stderr truncation apply to the collected `Output`.
    #[cfg(unix)]
    #[test]
    fn query_results_preserve_exit_policy_and_bounded_diagnostics() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        for (name, raw_status, xml, stderr, expected_error) in [
            ("successful query", 0, DEVICE_XML.as_bytes(), String::new(), None),
            ("usable code one", 1 << 8, DEVICE_XML.as_bytes(), String::new(), None),
            (
                "two devices",
                0,
                br#"<Devices><Device pciName="ab:01.0" type="BlueField3"/><Device pciName="ab:02.0" type="BlueField3"/></Devices>"#.as_slice(),
                String::new(),
                Some("expected one device, received 2"),
            ),
            (
                "failed command despite usable XML",
                2 << 8,
                DEVICE_XML.as_bytes(),
                "query unavailable".into(),
                Some("query exited with"),
            ),
            (
                "code one without XML",
                1 << 8,
                b"".as_slice(),
                "permission denied for selected device".into(),
                Some("permission denied for selected device"),
            ),
            (
                "truncated stderr",
                1 << 8,
                b"".as_slice(),
                format!("{}hidden-tail", "0".repeat(5000)),
                Some("[truncated]"),
            ),
            (
                "signal despite usable XML",
                9,
                DEVICE_XML.as_bytes(),
                String::new(),
                Some("query exited with"),
            ),
            (
                "invalid UTF-8 retains diagnostics",
                0,
                b"\xff".as_slice(),
                "invalid output from device".into(),
                Some("query output is not UTF-8"),
            ),
        ] {
            let result = parse_query_output(Output {
                status: ExitStatus::from_raw(raw_status),
                stdout: xml.to_vec(),
                stderr: stderr.as_bytes().to_vec(),
            });
            match expected_error {
                None => {
                    let report = result.unwrap_or_else(|error| panic!("{name}: {error}"));
                    assert_eq!(report.pci_name, "ab:01.0", "{name}");
                    assert_eq!(
                        report.fw_version_current.as_deref(),
                        Some("32.43.1014"),
                        "{name}"
                    );
                }
                Some(expected) => {
                    let message = result.unwrap_err().to_string();
                    assert!(message.contains(expected), "{name}: {message}");
                    if stderr.len() > 4096 {
                        assert!(message.ends_with(&format!("{} [truncated]", "0".repeat(4096))), "{name}: {message}");
                        assert!(!message.contains(&"0".repeat(4097)), "{name}: {message}");
                        assert!(!message.contains("hidden-tail"), "{name}: {message}");
                    } else {
                        assert!(message.ends_with(&stderr), "{name}: {message}");
                    }
                }
            }
        }
    }

    /// A usable query may report an MST locator and omit firmware facts. Preserve
    /// those values so each caller can apply its own validation.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bounded_discovery_preserves_mft_locators_without_requiring_firmware_facts() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("mlxfwmanager");
        let locator = "/dev/mst/mt41692_pciconf0";
        write_fixture_executables(
            directory.path(),
            &[(
                "mlxfwmanager",
                &format!(
                    "#!/bin/sh\ncd -- \"${{0%/*}}\"\nprintf '%s\\n' \"$@\" > arguments\n\
                     printf '%s' '<Devices><Device pciName=\"{locator}\" type=\"BlueField3\"/></Devices>'\n\
                     exit 1\n"
                ),
            )],
        )
        .await;

        let device = discover_device_with_program(
            &program,
            locator,
            QUERY_TIMEOUT,
            &crate::runner::test_firmware_executor(),
        )
        .await
        .unwrap();
        assert_eq!(device.pci_name, locator);
        assert_eq!(device.part_number, None);
        assert_eq!(device.psid, None);
        assert_eq!(device.fw_version_current, None);
        assert_eq!(
            std::fs::read_to_string(directory.path().join("arguments")).unwrap(),
            format!("--dev\n{locator}\n--query-format\nxml\n")
        );
    }

    /// Startup inventory queries the host once and retains every reported card;
    /// it must not accidentally inherit the single-device cardinality rule.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bounded_inventory_preserves_all_devices() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("mlxfwmanager");
        write_fixture_executables(
            directory.path(),
            &[(
                "mlxfwmanager",
                concat!(
                    "#!/bin/sh\ncd -- \"${0%/*}\"\nprintf '%s\\n' \"$@\" > arguments\n",
                    "printf '%s' '<Devices>",
                    "<Device pciName=\"0000:ab:01.0\" type=\"BlueField3\"/>",
                    "<Device pciName=\"0001:ab:01.0\" type=\"BlueField3\"/>",
                    "</Devices>'\nexit 1\n",
                ),
            )],
        )
        .await;
        let devices = tokio::time::timeout(
            Duration::from_secs(5),
            discover_devices_with_program(
                &program,
                QUERY_TIMEOUT,
                &crate::runner::test_firmware_executor(),
            ),
        )
        .await
        .expect("inventory fixture must finish within its independent watchdog")
        .unwrap();
        assert_eq!(
            devices
                .iter()
                .map(|device| device.pci_name.as_str())
                .collect::<Vec<_>>(),
            ["ab:01.0", "0001:ab:01.0"]
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("arguments")).unwrap(),
            "--query-format\nxml\n"
        );
    }

    /// A stuck all-device query must release startup before its tool's natural
    /// exit, with the timed-out process already gone when the caller returns.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn bounded_inventory_reaps_a_stalled_query() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("mlxfwmanager");
        write_fixture_executables(
            directory.path(),
            &[(
                "mlxfwmanager",
                "#!/bin/sh\ncd -- \"${0%/*}\"\nprintf '%s' \"$$\" > pid\nexec /bin/sleep 30\n",
            )],
        )
        .await;
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            discover_devices_with_program(
                &program,
                Duration::from_millis(500),
                &crate::runner::test_firmware_executor(),
            ),
        )
        .await
        .expect("inventory deadline must precede the fixture's 30-second exit")
        .unwrap_err();
        assert!(
            matches!(
                error,
                DeviceDiscoveryError::QueryAttempt(AttemptError::Started {
                    reason: crate::runner::attempt::AttemptFailure::Deadline(_),
                    ..
                })
            ),
            "{error}"
        );
        let pid: u32 = std::fs::read_to_string(directory.path().join("pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "timed-out inventory must be reaped before control polling resumes"
        );
    }
}
