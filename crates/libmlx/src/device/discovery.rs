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

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::str::FromStr;
use std::time::Duration;

pub use carbide_libmlx_model::device::identity::normalize_pci_address;
use carbide_libmlx_model::device::info::MlxDeviceInfo;
use mac_address::MacAddress;
use quick_xml::de::from_str;
use serde::Deserialize;
use thiserror::Error;
use tracing::{debug, warn};

use crate::device::filters::DeviceFilter;
use crate::runner::FirmwareToolExecutor;
use crate::runner::attempt::{AttemptError, AttemptFailure};
use crate::runner::command_builder::CommandSpec;
use crate::runner::error::MlxRunnerError;

// Match the command runner's default for one query, including output collection.
pub(crate) const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_QUERY_DIAGNOSTIC_BYTES: usize = 4096;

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
    /// A running-version reader failed, including its process settlement evidence.
    #[error("reading the running NIC firmware version failed: {0}")]
    RunningVersionAttempt(#[source] DeviceQueryAttemptError),
    /// MST did not provide one unambiguous PCI address for a reported alias.
    #[error("invalid mst status result: {0}")]
    InvalidMstReport(String),
    /// An unsupported exit status, unusable XML, or unexpected query cardinality.
    #[error("invalid mlxfwmanager query result: {0}")]
    InvalidReport(String),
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
    let output = query_devices(
        Path::new("mlxfwmanager"),
        QUERY_TIMEOUT,
        &FirmwareToolExecutor::default(),
    )
    .await?;
    parse_devices_output(output).map(|(devices, _)| devices)
}

/// Startup needs to reach the first Scout control poll promptly. A firmware
/// check needs fresh running versions for every selected card in one report.
#[derive(Clone, Copy)]
pub enum RunningVersionBudget {
    /// Divide the startup scan deadline among the remaining PCI functions.
    WholeScan,
    /// Allow up to one query timeout per PCI function, plus reader cleanup.
    PerCard,
}

/// Query inventory for Scout using full, lowercase PCI addresses.
///
/// Uses [`discover_devices_bounded`]'s process and output limits. If inventory
/// contains an MST path, runs `mst status` once with those same limits and
/// requires exactly one full PCI address in that path's device entry. Missing,
/// repeated, or invalid mappings reject the inventory; other device facts and
/// report order are preserved. Inventory containing only PCI addresses does not
/// run MST. Reads the Linux RDMA driver's `infiniband/<device>/fw_ver` for each
/// PCI function into `MlxDeviceInfo::fw_version_running`; missing, unreadable,
/// empty, or ambiguous driver evidence leaves it `None`. Callers must defer
/// inventory while firmware owns the host. MFT, MST and the PCI scan have
/// separate time budgets. A stalled metadata read occupies the single scan
/// until it finishes or Scout restarts. Live driver reads use supervised
/// processes with explicit cleanup results. MFT exit 20 produces empty
/// inventory only when Linux PCI vendor IDs independently confirm the host
/// has no Mellanox functions. For exit 1, virtual functions can be covered
/// by their parent and BlueField-3 management functions by their reported NIC.
pub async fn discover_pci_devices_bounded() -> Result<Vec<MlxDeviceInfo>, DeviceDiscoveryError> {
    discover_pci_devices_with_budget(RunningVersionBudget::WholeScan).await
}

/// As in [`discover_pci_devices_bounded`], with an independent driver read
/// deadline for each card when requested by the firmware controller.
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
    // An empty PCI view from MFT can also mean that a card is inaccessible.
    // If PCI cannot confirm an empty host, preserve MFT's exit-20 diagnostic.
    if exit == Some(20)
        && matches!(
            read_pci_inventory(sysfs, Vec::new(), true, timeout, budget, executor).await,
            Ok(Some(_))
        )
    {
        return Ok(Vec::new());
    }
    let (mut devices, _) = parse_devices_output(output)?;
    let mut mst_status = None;
    for device in &mut devices {
        device.pci_name = pci_address_for_locator(
            &device.pci_name,
            &mut mst_status,
            mst_program,
            timeout,
            executor,
        )
        .await?;
    }
    read_pci_inventory(sysfs, devices, exit == Some(1), timeout, budget, executor)
        .await?
        .ok_or_else(|| {
            DeviceDiscoveryError::InvalidReport(
                "cannot confirm the whole-host PCI inventory within the query deadline".into(),
            )
        })
}

/// Read the driver firmware version for exactly one PCI function. An absent,
/// unreadable or ambiguous RDMA device leaves this optional fact unavailable.
/// Keep this after PCI normalization so an MST path cannot choose a sysfs path.
fn running_firmware_version(sysfs: &Path, pci_name: &str) -> Option<String> {
    let path = running_version_path(sysfs, pci_name)?;
    let version = std::fs::read_to_string(path).ok()?;
    parse_optional_xml_field(version.trim())
}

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

/// Resolve PCI spelling or consult one bounded MST mapping shared by this lookup.
async fn pci_address_for_locator(
    locator: &str,
    mst_status: &mut Option<String>,
    mst_program: &Path,
    timeout: Duration,
    executor: &FirmwareToolExecutor,
) -> Result<String, DeviceDiscoveryError> {
    if !locator.starts_with("/dev/mst/") {
        return normalize_pci_address(locator).ok_or_else(|| {
            DeviceDiscoveryError::InvalidReport(format!("unsupported PCI locator {locator}"))
        });
    }
    let status = match mst_status {
        Some(status) => status,
        None => {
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
            mst_status.insert(String::from_utf8(output.stdout).map_err(|error| {
                DeviceDiscoveryError::InvalidMstReport(format!(
                    "output is not UTF-8: {error}; stderr: {diagnostics}",
                ))
            })?)
        }
    };
    resolve_mst_pci_address(locator, status)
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

/// Keep the all-device query bounded without changing legacy synchronous readers.
async fn query_devices(
    program: &Path,
    timeout: Duration,
    executor: &FirmwareToolExecutor,
) -> Result<Output, DeviceDiscoveryError> {
    let command = CommandSpec::new(program.to_string_lossy()).args(["--query-format", "xml"]);
    Ok(executor.execute(&command, timeout).await?)
}

/// Enumerate PCI metadata off the runtime. Read each driver's live firmware
/// version under the same process supervision as MFT so a timeout can establish
/// whether hardware access stopped before Scout releases its claim.
async fn read_pci_inventory(
    sysfs: &Path,
    mut devices: Vec<MlxDeviceInfo>,
    check_coverage: bool,
    timeout: Duration,
    budget: RunningVersionBudget,
    executor: &FirmwareToolExecutor,
) -> Result<Option<Vec<MlxDeviceInfo>>, DeviceDiscoveryError> {
    static SCAN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let root = sysfs.to_path_buf();
    let deadline = tokio::time::Instant::now() + timeout;
    let reported = check_coverage.then(|| {
        devices
            .iter()
            .map(|d| d.pci_name.clone())
            .collect::<Vec<_>>()
    });
    let metadata = tokio::time::timeout_at(deadline, async move {
        let permit = SCAN.acquire().await.ok()?;
        let (send, receive) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("scout-pci-inventory".into())
            .spawn(move || {
                if let Some(reported) = reported
                    && let Err(reason) = check_pci_inventory(&root, &reported)
                {
                    let _ = send.send(Err(reason));
                    return;
                }
                let _permit = permit;
                // A driver can bind while another card is being read. Look up
                // each RDMA path only when the caller is ready for that card.
                let (lookup, requests) = std::sync::mpsc::channel::<VersionPathRequest>();
                if send.send(Ok(lookup)).is_err() {
                    return;
                }
                for (pci, reply) in requests {
                    if reply.send(running_version_path(&root, &pci)).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        receive.await.ok()
    })
    .await;
    let Ok(Some(coverage)) = metadata else {
        // A successful MFT enumeration is usable even if the optional driver scan cannot start.
        return Ok((!check_coverage).then_some(devices));
    };
    let lookup = coverage.map_err(DeviceDiscoveryError::InvalidReport)?;
    let mut late_lookup = None;
    let count = devices.len();
    for (i, device) in devices.iter_mut().enumerate() {
        let card_deadline = match budget {
            RunningVersionBudget::WholeScan => {
                let now = tokio::time::Instant::now();
                now + deadline.saturating_duration_since(now)
                    / u32::try_from(count - i).unwrap_or(u32::MAX)
            }
            RunningVersionBudget::PerCard => tokio::time::Instant::now() + timeout,
        };
        let Some(path) =
            driver_path_before(&lookup, &mut late_lookup, &device.pci_name, card_deadline)
                .await
                .and_then(|p| p.into_os_string().into_string().ok())
        else {
            continue;
        };
        let remaining = card_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            continue;
        }
        // The sysfs attribute can issue device-register reads. Allow the executor
        // to reap the reader or return its uncertainty even after the scan deadline.
        let read = CommandSpec::new("/bin/cat").arg(path);
        let output = match executor.execute(&read, remaining).await {
            Ok(output) => output,
            // PCI coverage is already known. A settled timeout leaves the
            // unread versions unknown; a lost process may still own the hardware.
            Err(AttemptError::Started {
                status: Some(_),
                cleanup_errors,
                reason: AttemptFailure::Deadline(_),
                ..
            }) if cleanup_errors.is_empty() => continue,
            Err(
                error @ (AttemptError::NotStarted { .. }
                | AttemptError::SupervisorNotStarted { .. }),
            ) => {
                tracing::warn!(error = %error, device = %device.pci_name, "Unable to start running firmware version reader");
                continue;
            }
            Err(error) => return Err(DeviceDiscoveryError::RunningVersionAttempt(error.into())),
        };
        if output.status.success() {
            device.fw_version_running = std::str::from_utf8(&output.stdout)
                .ok()
                .and_then(|version| parse_optional_xml_field(version.trim()));
        }
    }
    Ok(Some(devices))
}

type VersionPathRequest = (
    String,
    tokio::sync::oneshot::Sender<Option<std::path::PathBuf>>,
);

/// Keep at most one directory lookup outstanding. A slow lookup can finish in
/// the next card's window without publishing a stale result or losing the worker.
async fn driver_path_before(
    lookup: &std::sync::mpsc::Sender<VersionPathRequest>,
    late: &mut Option<tokio::sync::oneshot::Receiver<Option<std::path::PathBuf>>>,
    pci: &str,
    deadline: tokio::time::Instant,
) -> Option<std::path::PathBuf> {
    if let Some(mut previous) = late.take()
        && tokio::time::timeout_at(deadline, &mut previous)
            .await
            .is_err()
    {
        *late = Some(previous);
        return None;
    }
    if tokio::time::Instant::now() >= deadline {
        return None;
    }
    let (reply, mut path) = tokio::sync::oneshot::channel();
    lookup.send((pci.to_owned(), reply)).ok()?;
    match tokio::time::timeout_at(deadline, &mut path).await {
        Ok(result) => result.ok().flatten(),
        Err(_) => {
            *late = Some(path);
            None
        }
    }
}

/// A nonzero query is authoritative only if every Mellanox PCI function is
/// accounted for. An unreadable vendor or an empty PCI mount proves nothing.
fn check_pci_inventory(sysfs: &Path, reported: &[String]) -> Result<(), String> {
    let is_reported =
        |slot: &std::ffi::OsStr| reported.iter().any(|r| slot == std::ffi::OsStr::new(r));
    let devices = std::fs::read_dir(sysfs.join("bus/pci/devices"))
        .map_err(|e| format!("cannot enumerate PCI devices: {e}"))?;
    let mut observed_pci = false;
    for device in devices {
        let device = device.map_err(|e| format!("cannot enumerate PCI device: {e}"))?;
        let slot = device.file_name();
        let vendor = std::fs::read_to_string(device.path().join("vendor"))
            .map_err(|e| format!("cannot read PCI vendor for {}: {e}", slot.to_string_lossy()))?;
        let id = vendor
            .trim()
            .strip_prefix("0x")
            .filter(|id| id.len() == 4)
            .and_then(|id| u16::from_str_radix(id, 16).ok())
            .ok_or_else(|| format!("invalid PCI vendor for {}", slot.to_string_lossy()))?;
        if id == 0x15b3 && !is_reported(&slot) {
            // A virtual function shares its parent's firmware. Accept its absence
            // only when sysfs identifies the physical function included by MFT.
            let parent = device.path().join("physfn").canonicalize().ok();
            if !parent
                .as_deref()
                .and_then(Path::file_name)
                .is_some_and(is_reported)
            {
                // BlueField-3's RShim function has no physfn link and does not
                // carry a separate NIC image. Require the card's reported PF.
                let rshim = slot
                    .to_str()
                    .and_then(|bdf| bdf.rsplit_once('.'))
                    .is_some_and(|(card, _)| {
                        reported
                            .iter()
                            .any(|bdf| bdf.strip_suffix(".0") == Some(card))
                    })
                    && std::fs::read_to_string(device.path().join("device"))
                        .is_ok_and(|id| matches!(id.trim(), "0xc2d4" | "0xc2d5"));
                if !rshim {
                    return Err(format!(
                        "whole-host PCI inventory omitted Mellanox function {}",
                        slot.to_string_lossy()
                    ));
                }
            }
        }
        observed_pci = true;
    }
    if !observed_pci {
        return Err("the PCI device directory is empty".into());
    }
    Ok(())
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

/// Resolve a PCI or MST register target to its full PCI address before querying
/// it. Return that address for the write only if the reported function agrees.
/// The caller holds host hardware exclusion across the lookup and the write.
pub async fn discover_pci_device_bounded(
    locator: &str,
) -> Result<MlxDeviceInfo, DeviceDiscoveryError> {
    let executor = FirmwareToolExecutor::default();
    let mst = Path::new("mst");
    let mut mapping = None;
    let requested =
        pci_address_for_locator(locator, &mut mapping, mst, QUERY_TIMEOUT, &executor).await?;
    let mut device = discover_device_bounded_with_executor(&requested, &executor).await?;
    let reported = pci_address_for_locator(
        &device.pci_name,
        &mut mapping,
        mst,
        QUERY_TIMEOUT,
        &executor,
    )
    .await?;
    if requested != reported {
        return Err(DeviceDiscoveryError::InvalidReport(format!(
            "requested PCI function {requested}, but mlxfwmanager reported {reported}"
        )));
    }
    device.pci_name = requested;
    Ok(device)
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
    let (devices, diagnostics) = parse_devices_output(output)?;
    let [device]: [MlxDeviceInfo; 1] =
        devices.try_into().map_err(|devices: Vec<MlxDeviceInfo>| {
            DeviceDiscoveryError::InvalidReport(format!(
                "expected one device, received {}; stderr: {diagnostics}",
                devices.len()
            ))
        })?;
    Ok(device)
}

/// Apply the common exit, encoding, and diagnostic policy before cardinality checks.
fn parse_devices_output(
    output: Output,
) -> Result<(Vec<MlxDeviceInfo>, String), DeviceDiscoveryError> {
    let (status, xml, diagnostics) = (output.status, output.stdout, output.stderr);
    let diagnostics = if diagnostics.len() > MAX_QUERY_DIAGNOSTIC_BYTES {
        format!(
            "{} [truncated]",
            String::from_utf8_lossy(&diagnostics[..MAX_QUERY_DIAGNOSTIC_BYTES])
        )
    } else {
        String::from_utf8_lossy(&diagnostics).into_owned()
    };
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
    let devices = parse_mlxfwmanager_xml(&xml).map_err(|error| {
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
    // These cases share the process-wide PCI scan permit and deliberately stall
    // it. Give each fixture its own full deadline to exercise the intended read.
    #[cfg(target_os = "linux")]
    static PCI_SCAN_FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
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
        let _fixture = PCI_SCAN_FIXTURE.lock().await;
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
                let function = directory.path().join("bus/pci/devices").join(address);
                std::fs::create_dir_all(&function).unwrap();
                std::fs::write(function.join("vendor"), "0x15b3").unwrap();
            }
            std::fs::create_dir_all(&rdma_device).unwrap();
            std::fs::write(rdma_device.join("fw_ver"), "32.42.1000\n").unwrap();

            if !case.queries_mst {
                // MFT reports the PF even when Linux also exposes a VF. An
                // independent physical function omitted below must still fail.
                let vf = directory.path().join("bus/pci/devices/0000:ab:01.1");
                std::fs::create_dir(&vf).unwrap();
                std::fs::write(vf.join("vendor"), "0x15b3").unwrap();
                std::os::unix::fs::symlink("../0000:ab:01.0", vf.join("physfn")).unwrap();
                // A BF3 exposes a separate RShim management function alongside
                // its reported NIC, without a VF-to-PF symlink.
                let rshim = directory.path().join("bus/pci/devices/0000:ab:01.2");
                std::fs::create_dir(&rshim).unwrap();
                std::fs::write(rshim.join("vendor"), "0x15b3").unwrap();
                std::fs::write(rshim.join("device"), "0xc2d5").unwrap();
            }

            // Individually successful MFT and MST calls can together take longer
            // than one command budget. The driver scan still gets its own time.
            if case.queries_mst {
                std::fs::write(directory.path().join("slow-tools"), "").unwrap();
            }
            write_fixture_executables(
                directory.path(),
                &[
                    (
                        "mlxfwmanager",
                        "#!/bin/sh\ncd -- \"${0%/*}\"\nif [ -e slow-tools ]; then sleep 2; fi\nprintf '%s\\n' \"$@\" > query-arguments\ncat inventory.xml\nexit 1\n",
                    ),
                    (
                        "mst",
                        "#!/bin/sh\ncd -- \"${0%/*}\"\nsleep 2\nprintf '%s\\n' \"$@\" > mst-arguments\ncat mst-status\n",
                    ),
                ],
            )
            .await;

            let devices = tokio::time::timeout(
                Duration::from_secs(15),
                discover_pci_devices_with_programs(
                    &directory.path().join("mlxfwmanager"),
                    &directory.path().join("mst"),
                    directory.path(),
                    if case.queries_mst {
                        Duration::from_secs(3)
                    } else {
                        QUERY_TIMEOUT
                    },
                    RunningVersionBudget::WholeScan,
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
            // Exit 1 with usable XML can still omit an inaccessible sibling.
            // Such a report cannot be published as the whole host inventory.
            if !case.queries_mst {
                let omitted = directory.path().join("bus/pci/devices/0000:04:00.0");
                std::fs::create_dir(&omitted).unwrap();
                std::fs::write(omitted.join("vendor"), "0x15b3").unwrap();
                let partial = discover_pci_devices_with_programs(
                    &directory.path().join("mlxfwmanager"),
                    &directory.path().join("mst"),
                    directory.path(),
                    QUERY_TIMEOUT,
                    RunningVersionBudget::WholeScan,
                    &crate::runner::test_firmware_executor(),
                )
                .await;
                assert!(
                    matches!(partial, Err(DeviceDiscoveryError::InvalidReport(message)) if message == "whole-host PCI inventory omitted Mellanox function 0000:04:00.0")
                );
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

    /// MFT reports the same exit status for an empty host and an inaccessible card.
    /// Only the former may release an unselected host from firmware preparation.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn whole_host_inventory_distinguishes_absent_and_inaccessible_cards() {
        let _fixture = PCI_SCAN_FIXTURE.lock().await;
        let tools = tempfile::tempdir().unwrap();
        write_fixture_executables(
            tools.path(),
            &[(
                "mlxfwmanager",
                "#!/bin/sh\nread -r code < \"${0%/*}/exit-code\"\nexit \"$code\"\n",
            )],
        )
        .await;
        let cases: &[(&str, &[Option<&str>], u8, bool)] = &[
            // Only exit 20 with a complete, populated non-Mellanox PCI view proves absence.
            ("no Mellanox hardware", &[Some("0x1022")], 20, true),
            ("different MFT failure", &[Some("0x1022")], 4, false),
            // Any Mellanox card or unreadable function leaves the result unknown.
            (
                "mixed PCI vendors",
                &[Some("0x1022"), Some("0x15b3")],
                20,
                false,
            ),
            ("unreadable vendor", &[None], 20, false),
            ("empty PCI view", &[], 20, false),
        ];
        for &(scenario, vendors, exit, expect_empty) in cases {
            std::fs::write(tools.path().join("exit-code"), format!("{exit}\n")).unwrap();
            let sysfs = tempfile::tempdir().unwrap();
            let devices = sysfs.path().join("bus/pci/devices");
            std::fs::create_dir_all(&devices).unwrap();
            for (slot, vendor) in vendors.iter().enumerate() {
                let pci = devices.join(format!("0000:{slot:02x}:00.0"));
                std::fs::create_dir(&pci).unwrap();
                if let Some(vendor) = vendor {
                    std::fs::write(pci.join("vendor"), vendor).unwrap();
                }
            }
            let result = discover_pci_devices_with_programs(
                &tools.path().join("mlxfwmanager"),
                &tools.path().join("mst"),
                sysfs.path(),
                Duration::from_secs(5),
                RunningVersionBudget::WholeScan,
                &crate::runner::test_firmware_executor(),
            )
            .await;
            if expect_empty {
                assert!(result.unwrap().is_empty(), "{scenario}");
            } else {
                assert!(
                    matches!(result, Err(DeviceDiscoveryError::InvalidReport(message)) if message.contains(&exit.to_string())),
                    "{scenario}"
                );
            }
        }
        // A hung vendor read after MFT exits must return the original error within
        // the inventory budget. Keep the pipe open through the deadline, then
        // release the reader even if the outer test timeout caught a regression.
        use std::os::fd::AsRawFd as _;
        // Both ends already exist before the scan starts. Dropping the writer
        // on any exit sends EOF to a blocked reader without a FIFO open race.
        let (reader, writer) = std::io::pipe().unwrap();
        let sysfs = tempfile::tempdir().unwrap();
        let slot = sysfs.path().join("bus/pci/devices/0000:01:00.0");
        std::fs::create_dir_all(&slot).unwrap();
        let vendor = slot.join("vendor");
        std::os::unix::fs::symlink(format!("/proc/self/fd/{}", reader.as_raw_fd()), &vendor)
            .unwrap();
        std::fs::write(tools.path().join("exit-code"), "20\n").unwrap();
        let mft = tools.path().join("mlxfwmanager");
        let mst = tools.path().join("mst");
        let executor = crate::runner::test_firmware_executor();
        let discovery = discover_pci_devices_with_programs(
            &mft,
            &mst,
            sysfs.path(),
            Duration::from_secs(2),
            RunningVersionBudget::WholeScan,
            &executor,
        );
        let result = tokio::time::timeout(Duration::from_secs(5), discovery).await;
        // The second tree can prove absence as soon as the original reader releases
        // the process-wide permit. A late worker still opens the first tree's pipe.
        let healthy = tempfile::tempdir().unwrap();
        let other_slot = healthy.path().join("bus/pci/devices/0000:01:00.0");
        std::fs::create_dir_all(&other_slot).unwrap();
        std::fs::write(other_slot.join("vendor"), "0x1022").unwrap();
        let second = read_pci_inventory(
            healthy.path(),
            vec![],
            true,
            Duration::from_millis(100),
            RunningVersionBudget::WholeScan,
            &executor,
        )
        .await
        .unwrap();
        // A concurrent exit-0 enumeration already knows the card identity.
        let card = parse_mlxfwmanager_xml(DEVICE_XML).unwrap().remove(0);
        let optional = read_pci_inventory(
            healthy.path(),
            vec![card.clone()],
            false,
            Duration::from_millis(100),
            RunningVersionBudget::WholeScan,
            &executor,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(optional[0].pci_name, card.pci_name);
        assert!(optional[0].fw_version_running.is_none());
        drop(writer);
        assert!(
            matches!(result, Ok(Err(DeviceDiscoveryError::InvalidReport(message))) if message.contains("20"))
        );
        assert!(second.is_none());
        assert!(
            read_pci_inventory(
                healthy.path(),
                vec![],
                true,
                Duration::from_secs(5),
                RunningVersionBudget::WholeScan,
                &executor,
            )
            .await
            .unwrap()
            .is_some_and(|devices| devices.is_empty())
        );
    }

    /// A stalled driver cannot hide a sibling that binds during the scan. A
    /// requested report can read two slow drivers in the same scan.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn inventory_settles_a_stalled_running_firmware_read() {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let _fixture = PCI_SCAN_FIXTURE.lock().await;
        let sysfs = tempfile::tempdir().unwrap();
        let pci = sysfs.path().join("bus/pci/devices");
        let template = parse_mlxfwmanager_xml(DEVICE_XML).unwrap().remove(0);
        let devices: Vec<_> = ["0000:ab:01.0", "0000:ab:02.0", "0000:ab:03.0"]
            .map(|bdf| MlxDeviceInfo {
                pci_name: bdf.into(),
                ..template.clone()
            })
            .into();
        let rdma = |index: usize| pci.join(&devices[index].pci_name).join("infiniband/mlx5_0");
        std::fs::create_dir_all(rdma(0)).unwrap();
        std::fs::write(rdma(0).join("fw_ver"), "1.0\n").unwrap();
        std::fs::create_dir_all(rdma(1)).unwrap();
        let fifo = rdma(1).join("fw_ver");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        fn open_writer(path: &Path) -> std::io::Result<std::fs::File> {
            std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open(path)
        }

        async fn wait_for_reader(path: &Path) -> std::fs::File {
            loop {
                match open_writer(path) {
                    Ok(writer) => return writer,
                    Err(e) if e.raw_os_error() == Some(nix::libc::ENXIO) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(e) => panic!("open driver fixture: {e}"),
                }
            }
        }

        // A missing optional reader cannot discard the mandatory inventory.
        let missing =
            FirmwareToolExecutor::with_supervisor_path(sysfs.path().join("absent-helper"));
        let report = read_pci_inventory(
            sysfs.path(),
            devices.clone(),
            false,
            Duration::from_secs(5),
            RunningVersionBudget::WholeScan,
            &missing,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(report.len(), devices.len());
        for (row, original) in report.iter().zip(&devices) {
            assert_eq!(row.pci_name, original.pci_name);
            assert!(row.fw_version_running.is_none());
        }
        let executor = crate::runner::test_firmware_executor();
        let timeout = Duration::from_secs(4);
        let read = |budget| {
            read_pci_inventory(
                sysfs.path(),
                devices.clone(),
                false,
                timeout,
                budget,
                &executor,
            )
        };
        let check = |report: Vec<MlxDeviceInfo>, versions: [Option<&str>; 3]| {
            assert_eq!(report.len(), devices.len());
            for ((row, original), version) in report.iter().zip(&devices).zip(versions) {
                assert_eq!(row.pci_name, original.pci_name);
                assert_eq!(row.fw_version_running.as_deref(), version);
            }
        };
        // Hold the middle card open through its whole share. A sibling that
        // binds during that read must still appear with its own driver version.
        let bind = async {
            let _writer = wait_for_reader(&fifo).await;
            std::fs::create_dir_all(rdma(2)).unwrap();
            std::fs::write(rdma(2).join("fw_ver"), "3.0\n").unwrap();
            std::future::pending::<()>().await;
        };
        let result = tokio::select! {
            report = tokio::time::timeout(Duration::from_secs(10), read(RunningVersionBudget::WholeScan)) => report.unwrap(),
            () = bind => unreachable!(),
        };
        check(result.unwrap().unwrap(), [Some("1.0"), None, Some("3.0")]);
        assert_eq!(
            open_writer(&fifo).unwrap_err().raw_os_error(),
            Some(nix::libc::ENXIO)
        );

        // Core needs both versions in one report. Each succeeds within one
        // card's deadline, but their combined read time exceeds the startup budget.
        let first = rdma(0).join("fw_ver");
        std::fs::remove_file(&first).unwrap();
        nix::unistd::mkfifo(&first, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let recover = async {
            for (path, version) in [(&first, b"1.1\n"), (&fifo, b"2.1\n")] {
                let mut writer = wait_for_reader(path).await;
                tokio::time::sleep(timeout * 2 / 3).await;
                writer.write_all(version).unwrap();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::join!(read(RunningVersionBudget::PerCard), recover)
        })
        .await
        .expect("both driver reads must finish in one requested report");
        check(
            result.unwrap().unwrap(),
            [Some("1.1"), Some("2.1"), Some("3.0")],
        );
    }

    /// A lookup that finishes after its own deadline can release the one worker
    /// for a sibling. Even two elapsed deadlines never queue more directory reads.
    #[tokio::test(start_paused = true)]
    async fn late_directory_lookup_allows_the_next_card_to_report() {
        use tokio::time::Instant;

        let (lookup, worker) = std::sync::mpsc::channel();
        let mut late = None;
        let deadline = || Instant::now() + QUERY_TIMEOUT;
        assert!(
            driver_path_before(&lookup, &mut late, "slow", deadline())
                .await
                .is_none()
        );
        let (name, first) = worker.try_recv().unwrap();
        assert_eq!(name, "slow");
        assert!(
            driver_path_before(&lookup, &mut late, "missed", deadline())
                .await
                .is_none()
        );
        assert!(worker.try_recv().is_err());

        first.send(Some("stale".into())).unwrap();
        let path = {
            let healthy = driver_path_before(&lookup, &mut late, "healthy", deadline());
            tokio::pin!(healthy);
            tokio::select! {
                biased;
                value = &mut healthy => panic!("lookup finished before the worker replied: {value:?}"),
                () = std::future::ready(()) => {}
            }
            let (name, reply) = worker.try_recv().unwrap();
            assert_eq!(name, "healthy");
            reply.send(Some("fresh".into())).unwrap();
            healthy.await
        };
        assert_eq!(path.as_deref(), Some(Path::new("fresh")));
        assert!(late.is_none());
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
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            query_devices(
                &program,
                QUERY_TIMEOUT,
                &crate::runner::test_firmware_executor(),
            ),
        )
        .await
        .expect("inventory fixture must finish within its independent watchdog")
        .unwrap();
        let (devices, _) = parse_devices_output(output).unwrap();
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
            query_devices(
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
