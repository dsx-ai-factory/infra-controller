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
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::fmt::{Debug, Display};
use std::path::{Path, PathBuf};

use arrayvec::ArrayString;
use regex::Regex;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};

use crate::site_explorer::{EndpointExplorationReport, Service};

/// Firmware versions this carbide instance wants to install onto hosts
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "PascalCase")]
pub struct DesiredFirmwareVersions {
    /// Parsed versions, serializtion override means it will always be sorted
    #[serde(default, serialize_with = "carbide_utils::ordered_map")]
    pub versions: HashMap<FirmwareComponentType, String>,
}

impl From<Firmware> for DesiredFirmwareVersions {
    fn from(value: Firmware) -> Self {
        Self {
            versions: value
                .default_versions()
                .map(|(component, version)| (component, version.to_owned()))
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Firmware {
    pub vendor: bmc_vendor::BMCVendor,
    pub model: String,

    pub components: HashMap<FirmwareComponentType, FirmwareComponent>,

    #[serde(default)]
    pub explicit_start_needed: bool,

    #[serde(default)]
    pub ordering: Vec<FirmwareComponentType>,
}

/// Runtime host firmware config stored by the API and overlaid onto the static
/// firmware catalog.
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
pub struct HostFirmwareConfig {
    pub vendor: bmc_vendor::BMCVendor,
    pub model: String,

    pub components: HashMap<FirmwareComponentType, FirmwareComponent>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_start_needed: Option<bool>,

    #[serde(default)]
    pub ordering: Vec<FirmwareComponentType>,
}

impl From<HostFirmwareConfig> for Firmware {
    fn from(config: HostFirmwareConfig) -> Self {
        Firmware {
            vendor: config.vendor,
            model: config.model,
            components: config.components,
            explicit_start_needed: config.explicit_start_needed.unwrap_or(false),
            ordering: config.ordering,
        }
    }
}

impl From<Firmware> for HostFirmwareConfig {
    fn from(firmware: Firmware) -> Self {
        HostFirmwareConfig {
            vendor: firmware.vendor,
            model: firmware.model,
            components: firmware.components,
            explicit_start_needed: Some(firmware.explicit_start_needed),
            ordering: firmware.ordering,
        }
    }
}

impl Firmware {
    /// Yields the first configured default for each component, including drive
    /// models. Callers that expose these entries choose their display order.
    pub fn default_versions(&self) -> impl Iterator<Item = (FirmwareComponentType, &str)> {
        self.components.iter().filter_map(|(&component, config)| {
            let entry = config.known_firmware.iter().find(|entry| entry.default)?;
            Some((component, entry.version.as_str()))
        })
    }

    pub fn matching_version_id(
        &self,
        redfish_id: &str,
        firmware_type: FirmwareComponentType,
    ) -> bool {
        // This searches for the regex we've recorded for what this vendor + model + firmware_type gets reported as in the list of firmware versions
        self.components
            .get(&firmware_type)
            .unwrap_or(&FirmwareComponent::default()) // Will trigger the unwrap_or below
            .current_version_reported_as
            .as_ref()
            .map(|regex| regex.captures(redfish_id).is_some())
            .unwrap_or(false)
    }
    pub fn ordering(&self) -> Vec<FirmwareComponentType> {
        let mut ordering = self.ordering.clone();
        if ordering.is_empty() {
            const ORDERING: [FirmwareComponentType; 2] =
                [FirmwareComponentType::Bmc, FirmwareComponentType::Uefi];
            ordering = ORDERING.to_vec();
        }
        ordering
    }

    /// Every installed inventory entry matching each configured component, as
    /// the updater matches them. A configured component without a match gets
    /// an empty group. Groups are sorted by component slug, then by drive
    /// model, and entries by service, inventory and version. `None` when a
    /// configured component is unknown.
    pub fn installed_inventory(&self, services: &[Service]) -> Option<Vec<ComponentInventory>> {
        let mut groups = self
            .components
            .keys()
            .map(|&component| {
                let mut entries: Vec<_> = services
                    .iter()
                    .flat_map(|service| {
                        service
                            .inventories
                            .iter()
                            .filter(move |inventory| {
                                self.matching_version_id(&inventory.id, component)
                            })
                            .map(|inventory| InstalledFirmwareEntry {
                                service_id: service.id.clone(),
                                inventory_id: inventory.id.clone(),
                                version: inventory.version.clone(),
                            })
                    })
                    .collect();
                entries.sort();
                (component != FirmwareComponentType::Unknown)
                    .then_some(ComponentInventory { component, entries })
            })
            .collect::<Option<Vec<_>>>()?;
        groups.sort_by_key(|group| (group.component.slug(), group.component));
        Some(groups)
    }

    /// find_version will locate a version number within an EndpointExplorationReport.
    /// A matching entry without a usable version (absent, empty or blank, see
    /// [`crate::site_explorer::Inventory::reported_version`]) yields `None`, so
    /// the report's `Versions` map never records a blank as an installed version.
    pub fn find_version(
        &self,
        report: &EndpointExplorationReport,
        firmware_type: FirmwareComponentType,
    ) -> Option<String> {
        for service in report.service.iter() {
            if let Some(matching_inventory) = service
                .inventories
                .iter()
                .find(|&x| self.matching_version_id(&x.id, firmware_type))
            {
                tracing::debug!(
                    machine_id = ?report.machine_id,
                    ?firmware_type,
                    version = ?matching_inventory.version,
                    "Found matching firmware version",
                );
                return matching_inventory.reported_version().cloned();
            };
        }
        None
    }
}

/// A host firmware component.
///
/// Serialized as its lowercase [`slug`](Self::slug) (`bmc`, `cx7`,
/// `combinedbmcuefi`, ...), or as `drive-<model>` for a drive model. These
/// names are stored in firmware configuration, machine state and exploration
/// reports, so they never change. A name that is not recognized, including a
/// malformed drive name, reads as [`Unknown`](Self::Unknown).
#[derive(Debug, Default, Eq, PartialEq, Hash, Copy, Clone, Ord, PartialOrd)]
pub enum FirmwareComponentType {
    Bmc,
    Cec,
    Uefi,
    Nic,
    CpldMb,
    CpldPdb,
    HGXBmc,
    CombinedBmcUefi,
    Gpu,
    Cx7,
    Cx8,
    /// The firmware of one drive model, named `drive-<model>`. `model` is the
    /// drive's Redfish `Model` exactly as the BMC reports it, such as
    /// `KCD8DPUG15T3` or `Dell Ent NVMe CM6 RI 1.92TB`: non-empty, without
    /// leading or trailing whitespace.
    Drive {
        model: DriveModel,
    },
    #[default]
    Unknown,
}

/// Longest drive model, in bytes. Redfish drive models are short (NVMe and ATA
/// model fields hold 40 bytes); but we want to have extra room just in case.
pub const MAX_DRIVE_MODEL_LEN: usize = 96;

/// A drive's Redfish `Model`, stored inline so that [`FirmwareComponentType`]
/// stays `Copy` without a shared store.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DriveModel(ArrayString<MAX_DRIVE_MODEL_LEN>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DriveModelError {
    #[error("must be non-empty without leading or trailing whitespace")]
    Malformed,
    #[error("must be at most {MAX_DRIVE_MODEL_LEN} bytes")]
    TooLong,
}

impl DriveModel {
    pub fn new(model: &str) -> Result<Self, DriveModelError> {
        if model.is_empty() || model != model.trim() {
            return Err(DriveModelError::Malformed);
        }
        ArrayString::from(model)
            .map(Self)
            .map_err(|_| DriveModelError::TooLong)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DriveModel {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for DriveModel {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

/// Prefix of a drive component's name: `drive-<model>`.
const DRIVE_PREFIX: &str = "drive-";

impl fmt::Display for FirmwareComponentType {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            FirmwareComponentType::Bmc => write!(f, "BMC"),
            FirmwareComponentType::Uefi => write!(f, "UEFI"),
            FirmwareComponentType::CombinedBmcUefi => write!(f, "BMC+UEFI"),
            FirmwareComponentType::Nic => write!(f, "NIC"),
            FirmwareComponentType::CpldMb => write!(f, "CPLD MB"),
            FirmwareComponentType::CpldPdb => write!(f, "CPLD PDB"),
            FirmwareComponentType::Cec => write!(f, "CEC"),
            FirmwareComponentType::Gpu => write!(f, "GPU"),
            FirmwareComponentType::HGXBmc => write!(f, "HGX BMC"),
            FirmwareComponentType::Cx7 => write!(f, "CX7"),
            FirmwareComponentType::Cx8 => write!(f, "CX8"),
            // Scout passes this to drive scripts as COMPONENT_TYPE.
            FirmwareComponentType::Drive { model } => write!(f, "{DRIVE_PREFIX}{model}"),
            FirmwareComponentType::Unknown => write!(f, "Unknown"),
        }
    }
}

impl Serialize for FirmwareComponentType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.config_name())
    }
}

impl<'de> Deserialize<'de> for FirmwareComponentType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NameVisitor;

        impl de::Visitor<'_> for NameVisitor {
            type Value = FirmwareComponentType;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a firmware component name")
            }

            fn visit_str<E: de::Error>(self, name: &str) -> Result<Self::Value, E> {
                Ok(FirmwareComponentType::from_name(name))
            }
        }

        deserializer.deserialize_str(NameVisitor)
    }
}

impl FirmwareComponentType {
    /// The stored configuration name, including a drive's exact model selector.
    /// Serialization and public expected targets share this spelling.
    pub fn config_name(self) -> Cow<'static, str> {
        match self {
            Self::Drive { .. } => Cow::Owned(self.to_string()),
            other => Cow::Borrowed(other.slug()),
        }
    }

    /// Parses a serialized component name; unrecognized names are `Unknown`.
    fn from_name(name: &str) -> Self {
        match name {
            "bmc" => FirmwareComponentType::Bmc,
            "cec" => FirmwareComponentType::Cec,
            "uefi" => FirmwareComponentType::Uefi,
            "nic" => FirmwareComponentType::Nic,
            "cpldmb" => FirmwareComponentType::CpldMb,
            "cpldpdb" => FirmwareComponentType::CpldPdb,
            "hgxbmc" => FirmwareComponentType::HGXBmc,
            "combinedbmcuefi" => FirmwareComponentType::CombinedBmcUefi,
            "gpu" => FirmwareComponentType::Gpu,
            "cx7" => FirmwareComponentType::Cx7,
            "cx8" => FirmwareComponentType::Cx8,
            _ => name
                .strip_prefix(DRIVE_PREFIX)
                .and_then(|model| DriveModel::new(model).ok())
                .map_or(FirmwareComponentType::Unknown, |model| {
                    FirmwareComponentType::Drive { model }
                }),
        }
    }

    /// The lowercase name of the component type. Every drive model shares
    /// `drive`.
    pub fn slug(self) -> &'static str {
        match self {
            FirmwareComponentType::Bmc => "bmc",
            FirmwareComponentType::Cec => "cec",
            FirmwareComponentType::Uefi => "uefi",
            FirmwareComponentType::Nic => "nic",
            FirmwareComponentType::CpldMb => "cpldmb",
            FirmwareComponentType::CpldPdb => "cpldpdb",
            FirmwareComponentType::HGXBmc => "hgxbmc",
            FirmwareComponentType::CombinedBmcUefi => "combinedbmcuefi",
            FirmwareComponentType::Gpu => "gpu",
            FirmwareComponentType::Cx7 => "cx7",
            FirmwareComponentType::Cx8 => "cx8",
            FirmwareComponentType::Drive { .. } => "drive",
            FirmwareComponentType::Unknown => "unknown",
        }
    }

    pub fn is_bmc(&self) -> bool {
        matches!(
            self,
            FirmwareComponentType::Bmc | FirmwareComponentType::CombinedBmcUefi
        )
    }
    pub fn is_uefi(&self) -> bool {
        matches!(
            self,
            FirmwareComponentType::Uefi | FirmwareComponentType::CombinedBmcUefi
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FirmwareComponent {
    #[serde(with = "serde_regex")]
    pub current_version_reported_as: Option<Regex>,
    pub preingest_upgrade_when_below: Option<String>,
    /// How this component's version strings are ordered. When unset, versions
    /// are ordered as generic dotted decimal versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_format: Option<FirmwareVersionFormat>,
    #[serde(default)]
    pub known_firmware: Vec<FirmwareEntry>,
}

impl FirmwareComponent {
    /// Orders two versions of this component in its version format. Returns
    /// `None` when either version cannot be read in that format.
    pub fn compare_versions(&self, lhs: &str, rhs: &str) -> Option<Ordering> {
        match self.version_format {
            None => version_compare::compare(lhs, rhs)
                .ok()
                .and_then(|cmp| cmp.ord()),
            Some(FirmwareVersionFormat::Vbios) => {
                Some(parse_vbios_version(lhs)?.cmp(&parse_vbios_version(rhs)?))
            }
        }
    }
}

/// Version string layouts that need their own ordering rule.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum FirmwareVersionFormat {
    /// NVIDIA GPU VBIOS version: five dot-separated two-digit hexadecimal
    /// bytes, such as `97.10.7E.00.03`.
    Vbios,
}

fn parse_vbios_version(version: &str) -> Option<[u8; 5]> {
    let mut bytes = [0; 5];
    let mut fields = version.split('.');
    for byte in &mut bytes {
        let field = fields.next()?;
        if field.len() != 2 || !field.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(field, 16).ok()?;
    }
    fields.next().is_none().then_some(bytes)
}

#[derive(Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct FirmwareEntry {
    pub version: String,
    pub mandatory_upgrade_from_priority: Option<MandatoryUpgradeFromPriority>,
    #[serde(default)]
    pub default: bool,
    pub filename: Option<String>,
    #[serde(default)]
    pub filenames: Vec<String>,
    pub url: Option<String>,
    pub checksum: Option<String>,
    #[serde(default)]
    // If set, we will pass the firmware type to libredfish which for some platforms will install only one part of a multi-firmware package.
    pub install_only_specified: bool,
    pub power_drains_needed: Option<u32>,
    #[serde(default)]
    // this firmware entry is only applicable in preingestion.
    // BF3s are the only machine with multiple firmware entries for a given firmware compoanent type (BMC FWs).
    // This flag is used to mark the firmware entry for BMC preingestion on BF3s.
    pub preingestion_exclusive_config: bool,
    /// If true, we will need a series of resets before even trying to upgrade
    #[serde(default)]
    pub pre_update_resets: bool,
    #[serde(default)]
    pub script: Option<PathBuf>,
    #[serde(default)]
    pub files: Vec<FirmwareFileArtifact>,
    #[serde(default)]
    pub scout: Option<ScoutConfig>,
}

// The API logs both the site catalog and the catalog after runtime overrides.
// Artifact and Scout script locations in either can carry credentials.
impl fmt::Debug for FirmwareEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FirmwareEntry")
            .field("version", &self.version)
            .field("default", &self.default)
            .field("artifact_count", &self.artifact_count())
            .field(
                "mandatory_upgrade_from_priority",
                &self.mandatory_upgrade_from_priority,
            )
            .field("install_only_specified", &self.install_only_specified)
            .field("power_drains_needed", &self.power_drains_needed)
            .field(
                "preingestion_exclusive_config",
                &self.preingestion_exclusive_config,
            )
            .field("pre_update_resets", &self.pre_update_resets)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct FirmwareFileArtifact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FirmwareFileArtifactWire {
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    url: Option<String>,
    sha256: String,
}

// Transitional validation while firmware metadata supports both local artifacts
// and URL-based artifacts. Once metadata is fully URL-based, `url` should
// become required and `filename` can be removed (and this impl block too).
impl<'de> Deserialize<'de> for FirmwareFileArtifact {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = FirmwareFileArtifactWire::deserialize(deserializer)?;
        if !firmware_file_artifact_location_is_set(&wire.filename)
            && !firmware_file_artifact_location_is_set(&wire.url)
        {
            return Err(de::Error::custom(
                "firmware files[] artifact must set filename or url",
            ));
        }

        Ok(Self {
            filename: wire.filename,
            url: wire.url,
            sha256: wire.sha256,
        })
    }
}

fn firmware_file_artifact_location_is_set(value: &Option<String>) -> bool {
    value
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "ScoutConfigWire")]
pub struct ScoutConfig {
    /// Script Scout downloads from `url` and checks against `sha256`. Without a
    /// `url`, NICo uses the script packaged for the host's vendor, model and
    /// component. A `filename` is accepted for configs written for NICo v0.10
    /// and ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<FirmwareFileArtifact>,
    /// Applies to the script named by `script.url`; a packaged script uses the
    /// timeouts in its own metadata.
    pub execution_timeout_seconds: u32,
    pub artifact_download_timeout_seconds: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScoutConfigWire {
    #[serde(default)]
    script: Option<FirmwareFileArtifact>,
    execution_timeout_seconds: u32,
    artifact_download_timeout_seconds: u32,
}

impl TryFrom<ScoutConfigWire> for ScoutConfig {
    type Error = String;

    fn try_from(wire: ScoutConfigWire) -> Result<Self, String> {
        // Scout compares the digest as lowercase hex, as the Host Firmware
        // Config API stores artifact digests.
        let script = wire.script.map(|script| FirmwareFileArtifact {
            sha256: script.sha256.trim().to_ascii_lowercase(),
            ..script
        });
        let config = Self {
            script,
            execution_timeout_seconds: wire.execution_timeout_seconds,
            artifact_download_timeout_seconds: wire.artifact_download_timeout_seconds,
        };
        if let Some((url, sha256)) = config.script_url() {
            validate_scout_script(&config, url, sha256)?;
        }
        Ok(config)
    }
}

impl ScoutConfig {
    pub fn with_script_url(
        url: &str,
        sha256: &str,
        execution_timeout_seconds: u32,
        artifact_download_timeout_seconds: u32,
    ) -> Result<Self, String> {
        let url = url.trim();
        if url.is_empty() {
            return Err("scout script url is required".to_string());
        }
        Self::try_from(ScoutConfigWire {
            script: Some(FirmwareFileArtifact {
                filename: None,
                url: Some(url.to_string()),
                sha256: sha256.to_string(),
            }),
            execution_timeout_seconds,
            artifact_download_timeout_seconds,
        })
    }

    /// Returns the URL and SHA-256 of the script Scout downloads directly, or
    /// `None` when NICo should use its packaged script.
    pub fn script_url(&self) -> Option<(&str, &str)> {
        let script = self.script.as_ref()?;
        let url = script
            .url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())?;
        Some((url, &script.sha256))
    }
}

/// Checks what Scout needs to run a script named by URL: an HTTPS URL ending
/// in a file name, a SHA-256 digest, and non-zero timeouts.
///
/// Errors name the URL without credentials, query or fragment, which can
/// carry secrets such as a signed download token.
fn validate_scout_script(config: &ScoutConfig, url: &str, sha256: &str) -> Result<(), String> {
    let parsed =
        url::Url::parse(url).map_err(|error| format!("invalid scout script url: {error}"))?;
    let loggable = loggable_url(url);
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(format!(
            "scout script url must be https with a host: {loggable}"
        ));
    }
    // Scout names the downloaded script after the last path segment and
    // rejects the URL before downloading when that is not a file name.
    let has_file_name = parsed
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .is_some_and(|segment| Path::new(segment).file_name().is_some());
    if !has_file_name {
        return Err(format!(
            "scout script url must end in a file name: {loggable}"
        ));
    }
    hex::decode_to_slice(sha256, &mut [0u8; 32])
        .map_err(|error| format!("invalid scout script sha256 {sha256:?}: {error}"))?;
    let zero_timeouts: Vec<&str> = [
        (
            "execution_timeout_seconds",
            config.execution_timeout_seconds,
        ),
        (
            "artifact_download_timeout_seconds",
            config.artifact_download_timeout_seconds,
        ),
    ]
    .into_iter()
    .filter(|(_, seconds)| *seconds == 0)
    .map(|(name, _)| name)
    .collect();
    if !zero_timeouts.is_empty() {
        return Err(format!(
            "scout {} must be non-zero when script url is set",
            zero_timeouts.join(" and ")
        ));
    }
    Ok(())
}

/// `loggable_url` removes userinfo, query parameters, and fragments from
/// artifact URLs before they reach logs or operator-visible errors.
pub fn loggable_url(url: &str) -> String {
    let Some(url) = url::Url::parse(url)
        .ok()
        .filter(|url| url.has_host() || url.scheme() == "file")
    else {
        // Without an authority a user:password pair can parse as scheme:path.
        return "<invalid firmware URL>".to_string();
    };
    format!(
        "{}{}",
        &url[..url::Position::BeforeUsername],
        &url[url::Position::BeforeHost..url::Position::AfterPath],
    )
}

impl FirmwareEntry {
    /// Creates a FirmwareEntry with default parameters for tests
    pub fn standard(version: &str) -> Self {
        Self {
            version: version.to_string(),
            default: true,
            filename: Some("/dev/null".to_string()),
            filenames: vec![],
            url: Some("file://dev/null".to_string()),
            checksum: None,
            mandatory_upgrade_from_priority: None,
            install_only_specified: false,
            power_drains_needed: None,
            preingestion_exclusive_config: false,
            pre_update_resets: false,
            script: None,
            files: vec![],
            scout: None,
        }
    }
    pub fn standard_multiple_filenames(version: &str) -> Self {
        let mut ret = FirmwareEntry::standard(version);
        ret.filename = None;
        ret.filenames = vec!["/dev/null".to_string(), "/dev/null".to_string()];
        ret
    }
    pub fn standard_notdefault(version: &str) -> Self {
        let mut ret = FirmwareEntry::standard(version);
        ret.default = false;
        ret
    }
    pub fn standard_filename(version: &str, filename: &str) -> Self {
        let mut ret = FirmwareEntry::standard(version);
        ret.filename = Some(filename.to_string());
        ret.url = None;
        ret
    }
    pub fn standard_filename_notdefault(version: &str, filename: &str) -> Self {
        let mut ret = FirmwareEntry::standard_notdefault(version);
        ret.filename = Some(filename.to_string());
        ret.url = None;
        ret
    }
    pub fn standard_powerdrains(version: &str, powerdrains: u32) -> Self {
        let mut ret = FirmwareEntry::standard(version);
        ret.power_drains_needed = Some(powerdrains);
        ret.pre_update_resets = true;
        ret
    }
    pub fn standard_script(version: &str, script: &str) -> Self {
        let mut ret = FirmwareEntry::standard(version);
        ret.script = Some(script.into());
        ret
    }

    pub fn artifact_count(&self) -> usize {
        if !self.files.is_empty() {
            self.files.len()
        } else if !self.filenames.is_empty() {
            self.filenames.len()
        } else if self.filename.is_some() || self.url.is_some() {
            1
        } else {
            0
        }
    }

    pub fn get_filename(&self, pos: u32) -> PathBuf {
        let pos = pos.try_into().unwrap_or(usize::MAX);
        let filename = if self.filenames.is_empty() {
            &self.filename
        } else if pos < self.filenames.len() {
            let filename_clone = self.filenames[pos].clone();
            &Some(filename_clone)
        } else {
            &None
        };
        match filename {
            None => PathBuf::from("/dev/null"),
            Some(file_key) => PathBuf::from(file_key),
        }
    }
    pub fn get_url(&self) -> String {
        match &self.url {
            None => "file://dev/null".to_string(),
            Some(url) => url.to_owned(),
        }
    }
    pub fn get_checksum(&self) -> String {
        match &self.checksum {
            None => "".to_string(),
            Some(checksum) => checksum.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MandatoryUpgradeFromPriority {
    None,
    Security,
}

// Should match api/src/model/machine/upgrade_policy.rs DpuAgentUpgradePolicy
#[derive(Debug, Copy, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentUpgradePolicyChoice {
    Off,
    UpOnly,
    UpDown,
}

impl Display for AgentUpgradePolicyChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self, f)
    }
}

/// Installed inventory entries matched to one configured component.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentInventory {
    pub component: FirmwareComponentType,
    pub entries: Vec<InstalledFirmwareEntry>,
}

/// One installed firmware inventory entry of an explored report.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct InstalledFirmwareEntry {
    pub service_id: String,
    pub inventory_id: String,
    pub version: Option<String>,
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Check, check_values, scenarios, value_scenarios};

    use super::*;
    use crate::site_explorer::Inventory;

    #[test]
    fn inventory_keeps_every_match() {
        let firmware = |components: &[(FirmwareComponentType, &str)]| Firmware {
            components: components
                .iter()
                .map(|&(component, regex)| {
                    let reported_as = Some(Regex::new(regex).unwrap());
                    (
                        component,
                        FirmwareComponent {
                            current_version_reported_as: reported_as,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        };
        let services = |inventories: &[(&str, Option<&str>)]| {
            let inventories = inventories.iter().map(|&(id, version)| Inventory {
                id: id.to_string(),
                version: version.map(str::to_string),
                ..Default::default()
            });
            let id = "FirmwareInventory".to_string();
            vec![Service {
                id,
                inventories: inventories.collect(),
            }]
        };
        let entry = |inventory_id: &str, version: Option<&str>| InstalledFirmwareEntry {
            service_id: "FirmwareInventory".to_string(),
            inventory_id: inventory_id.to_string(),
            version: version.map(str::to_string),
        };
        let cx7_and_bmc = firmware(&[
            (FirmwareComponentType::Cx7, "^CX7_"),
            (FirmwareComponentType::Bmc, "^BMC$"),
        ]);
        let both_cards = Some(vec![
            ("bmc", vec![]),
            (
                "cx7",
                vec![entry("CX7_0", Some("28.2")), entry("CX7_1", Some("28.1"))],
            ),
        ]);

        value_scenarios!(
            run = |(firmware, installed): (&Firmware, Vec<Service>)| {
                let groups = firmware.installed_inventory(&installed)?;
                Some(groups.into_iter().map(|group| (group.component.slug(), group.entries)).collect::<Vec<_>>())
            };
            "every match is kept in any report order, a component without one is empty" {
                (&cx7_and_bmc, services(&[("CX7_0", Some("28.2")), ("NIC_0", Some("1")), ("CX7_1", Some("28.1"))])) => both_cards.clone(),
                (&cx7_and_bmc, services(&[("CX7_1", Some("28.1")), ("CX7_0", Some("28.2"))])) => both_cards.clone(),
            }
            "an entry without a version is kept" {
                (&cx7_and_bmc, services(&[("BMC", None)])) => Some(vec![("bmc", vec![entry("BMC", None)]), ("cx7", vec![])]),
            }
            "an unknown configured component fails closed" {
                (&firmware(&[(FirmwareComponentType::Unknown, "^X$")]), services(&[("X", Some("1"))])) => None,
            }
        );
    }

    fn drive(model: &str) -> FirmwareComponentType {
        FirmwareComponentType::Drive {
            model: DriveModel::new(model).unwrap(),
        }
    }

    /// The stored name, the parsed value and the `Display` text agree.
    #[test]
    fn component_type_names() {
        let check = |name: &str| {
            let parsed: FirmwareComponentType =
                serde_json::from_value(serde_json::json!(name)).unwrap();
            let stored = serde_json::to_value(parsed).unwrap();
            (parsed, stored, parsed.to_string())
        };
        let unknown = || {
            (
                FirmwareComponentType::Unknown,
                "unknown".into(),
                "Unknown".to_string(),
            )
        };
        value_scenarios!(run = check;
            "existing names are unchanged" {
                "bmc" => (FirmwareComponentType::Bmc, "bmc".into(), "BMC".to_string()),
                "cec" => (FirmwareComponentType::Cec, "cec".into(), "CEC".to_string()),
                "uefi" => (FirmwareComponentType::Uefi, "uefi".into(), "UEFI".to_string()),
                "nic" => (FirmwareComponentType::Nic, "nic".into(), "NIC".to_string()),
                "cpldmb" => (FirmwareComponentType::CpldMb, "cpldmb".into(), "CPLD MB".to_string()),
                "cpldpdb" => (FirmwareComponentType::CpldPdb, "cpldpdb".into(), "CPLD PDB".to_string()),
                "hgxbmc" => (FirmwareComponentType::HGXBmc, "hgxbmc".into(), "HGX BMC".to_string()),
                "combinedbmcuefi" => (
                    FirmwareComponentType::CombinedBmcUefi,
                    "combinedbmcuefi".into(),
                    "BMC+UEFI".to_string(),
                ),
                "gpu" => (FirmwareComponentType::Gpu, "gpu".into(), "GPU".to_string()),
                "cx7" => (FirmwareComponentType::Cx7, "cx7".into(), "CX7".to_string()),
                "cx8" => (FirmwareComponentType::Cx8, "cx8".into(), "CX8".to_string()),
                "unknown" => unknown(),
            }

            "drive names keep the Redfish model as reported" {
                "drive-KCD8DPUG15T3" => (
                    drive("KCD8DPUG15T3"),
                    "drive-KCD8DPUG15T3".into(),
                    "drive-KCD8DPUG15T3".to_string(),
                ),
                "drive-MZVL6960HFLB-01AW7" => (
                    drive("MZVL6960HFLB-01AW7"),
                    "drive-MZVL6960HFLB-01AW7".into(),
                    "drive-MZVL6960HFLB-01AW7".to_string(),
                ),
                "drive-Dell Ent NVMe CM6 RI 1.92TB" => (
                    drive("Dell Ent NVMe CM6 RI 1.92TB"),
                    "drive-Dell Ent NVMe CM6 RI 1.92TB".into(),
                    "drive-Dell Ent NVMe CM6 RI 1.92TB".to_string(),
                ),
            }

            "unrecognized names read as Unknown" {
                "drive-" => unknown(),
                "drive- KCD8DPUG15T3" => unknown(),
                "drive-KCD8DPUG15T3 " => unknown(),
                "Drive-KCD8DPUG15T3" => unknown(),
                "drive" => unknown(),
                "BMC" => unknown(),
            }
        );
    }

    /// A model that would not read back from its `drive-<model>` name, or does
    /// not fit inline, is rejected.
    #[test]
    fn drive_model_must_be_trimmed_non_empty_and_bounded() {
        let longest = "M".repeat(MAX_DRIVE_MODEL_LEN);
        let too_long = "M".repeat(MAX_DRIVE_MODEL_LEN + 1);
        let check = |model: &str| DriveModel::new(model).map(|model| model.as_str().to_string());
        value_scenarios!(run = check;
            "accepted" {
                "KCD8DPUG15T3" => Ok("KCD8DPUG15T3".to_string()),
                "Dell Ent NVMe CM6 RI 1.92TB" => Ok("Dell Ent NVMe CM6 RI 1.92TB".to_string()),
                longest.as_str() => Ok(longest.clone()),
            }

            "malformed" {
                "" => Err(DriveModelError::Malformed),
                " " => Err(DriveModelError::Malformed),
                " KCD8DPUG15T3" => Err(DriveModelError::Malformed),
                "KCD8DPUG15T3 " => Err(DriveModelError::Malformed),
            }

            "too long" {
                too_long.as_str() => Err(DriveModelError::TooLong),
            }
        );
    }

    /// Component types are map keys in firmware configuration (TOML) and in
    /// stored `Versions` maps (JSON).
    #[test]
    fn drive_component_types_round_trip_as_map_keys() {
        let versions = HashMap::from([
            (FirmwareComponentType::Bmc, "1.0".to_string()),
            (drive("Dell Ent NVMe CM6 RI 1.92TB"), "2.2.1".to_string()),
        ]);
        let json = serde_json::to_string(&versions).unwrap();
        assert_eq!(
            serde_json::from_str::<HashMap<FirmwareComponentType, String>>(&json).unwrap(),
            versions
        );

        let config: HashMap<FirmwareComponentType, String> = toml::from_str(
            r#"
bmc = "a"
drive-KCD8DPUG15T3 = "b"
"drive-Dell Ent NVMe CM6 RI 1.92TB" = "c"
"#,
        )
        .unwrap();
        let mut keys = config.into_keys().collect::<Vec<_>>();
        keys.sort();
        assert_eq!(
            keys,
            [
                FirmwareComponentType::Bmc,
                drive("Dell Ent NVMe CM6 RI 1.92TB"),
                drive("KCD8DPUG15T3"),
            ]
        );
    }

    #[test]
    fn compare_versions_orders_by_version_format() {
        const VBIOS: Option<FirmwareVersionFormat> = Some(FirmwareVersionFormat::Vbios);

        check_values(
            [
                Check {
                    scenario: "vbios orders a decimal-looking byte below a hex byte",
                    input: (VBIOS, "97.10.64.00.0C", "97.10.7E.00.03"),
                    expect: Some(Ordering::Less),
                },
                Check {
                    scenario: "vbios orders a byte that starts with a letter",
                    input: (VBIOS, "97.10.A0.00.00", "97.10.64.00.00"),
                    expect: Some(Ordering::Greater),
                },
                Check {
                    scenario: "vbios ignores hex digit case",
                    input: (VBIOS, "97.10.7e.00.03", "97.10.7E.00.03"),
                    expect: Some(Ordering::Equal),
                },
                Check {
                    scenario: "vbios rejects a version with too few bytes",
                    input: (VBIOS, "97.10.7E", "97.10.7E.00.03"),
                    expect: None,
                },
                Check {
                    scenario: "vbios rejects a field that is not one byte",
                    input: (VBIOS, "97.10.7E.00.03", "28.47.2526.00.00"),
                    expect: None,
                },
                Check {
                    scenario: "unset format keeps the generic decimal ordering",
                    input: (None, "97.10.64.00.0C", "97.10.7E.00.03"),
                    expect: Some(Ordering::Greater),
                },
                Check {
                    scenario: "unset format orders numeric versions",
                    input: (None, "28.47.2526", "28.48.1132"),
                    expect: Some(Ordering::Less),
                },
            ],
            |(version_format, lhs, rhs)| {
                FirmwareComponent {
                    version_format,
                    ..FirmwareComponent::default()
                }
                .compare_versions(lhs, rhs)
            },
        );
    }

    #[test]
    fn version_format_is_optional_and_rejects_unknown_values() {
        let component = |extra: &str| {
            toml::from_str::<FirmwareComponent>(&format!(
                "current_version_reported_as = \"^ExpBoard_1$\"\n{extra}"
            ))
        };

        let vbios = component("version_format = \"vbios\"").unwrap();
        assert_eq!(vbios.version_format, Some(FirmwareVersionFormat::Vbios));

        let unset = component("").unwrap();
        assert_eq!(unset.version_format, None);
        assert!(!toml::to_string(&unset).unwrap().contains("version_format"));

        component("version_format = \"semver\"").unwrap_err();
    }

    #[test]
    fn artifact_count_prefers_files_then_legacy_fields() {
        let files_count = FirmwareEntry {
            files: vec![
                FirmwareFileArtifact {
                    filename: Some("first.bin".to_string()),
                    url: None,
                    sha256: "abc123".to_string(),
                },
                FirmwareFileArtifact {
                    filename: Some("second.bin".to_string()),
                    url: None,
                    sha256: "def456".to_string(),
                },
            ],
            filenames: vec!["legacy.bin".to_string()],
            filename: Some("single-legacy.bin".to_string()),
            ..FirmwareEntry::default()
        };
        assert_eq!(files_count.artifact_count(), 2);

        let filenames_count = FirmwareEntry {
            filenames: vec!["first.bin".to_string(), "second.bin".to_string()],
            filename: Some("single-legacy.bin".to_string()),
            ..FirmwareEntry::default()
        };
        assert_eq!(filenames_count.artifact_count(), 2);

        let filename_count = FirmwareEntry {
            filename: Some("single-legacy.bin".to_string()),
            ..FirmwareEntry::default()
        };
        assert_eq!(filename_count.artifact_count(), 1);

        let url_count = FirmwareEntry {
            url: Some("https://firmware.example.invalid/fw.bin".to_string()),
            ..FirmwareEntry::default()
        };
        assert_eq!(url_count.artifact_count(), 1);

        assert_eq!(FirmwareEntry::default().artifact_count(), 0);
    }

    #[test]
    fn firmware_file_artifact_deserializes_when_filename_or_url_is_set() {
        let cases = [
            (
                r#"
filename = "/opt/nico/firmware/fw.bin"
sha256 = "abc123"
"#,
                (Some("/opt/nico/firmware/fw.bin"), None),
            ),
            (
                r#"
url = "https://firmware.example.invalid/fw.bin"
sha256 = "def456"
"#,
                (None, Some("https://firmware.example.invalid/fw.bin")),
            ),
        ];

        for (input, (expected_filename, expected_url)) in cases {
            let artifact = toml::from_str::<FirmwareFileArtifact>(input).unwrap();

            assert_eq!(artifact.filename.as_deref(), expected_filename);
            assert_eq!(artifact.url.as_deref(), expected_url);
        }
    }

    #[test]
    fn firmware_file_artifact_deserialization_requires_filename_or_url() {
        let invalid_artifacts = [
            r#"
sha256 = "abc123"
"#,
            r#"
filename = ""
sha256 = "abc123"
"#,
            r#"
url = "  "
sha256 = "abc123"
"#,
            r#"
filename = " "
url = ""
sha256 = "abc123"
"#,
        ];

        for input in invalid_artifacts {
            let error = toml::from_str::<FirmwareFileArtifact>(input).unwrap_err();

            assert!(
                error
                    .to_string()
                    .contains("firmware files[] artifact must set filename or url")
            );
        }
    }

    #[test]
    fn firmware_deserialization_rejects_files_artifact_without_location() {
        let input = r#"
model = "DGXH100"
vendor = "Nvidia"

[components.cx7]
current_version_reported_as = "^CX7_[0-9]+$"

[[components.cx7.known_firmware]]
version = "28.47.2682"

[[components.cx7.known_firmware.files]]
sha256 = "abc123"
"#;

        let error = toml::from_str::<Firmware>(input).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("firmware files[] artifact must set filename or url")
        );
    }

    /// Catalog diagnostics identify the version without exposing any of its download locations.
    #[test]
    fn firmware_entry_debug_omits_download_locations() {
        let source = "https://firmware.example/image?catalog-secret";
        let artifact = FirmwareFileArtifact {
            url: Some(source.to_string()),
            ..Default::default()
        };
        let entry = FirmwareEntry {
            version: "3.4.5".into(),
            url: Some(source.into()),
            files: vec![artifact.clone()],
            scout: Some(ScoutConfig {
                script: Some(artifact),
                execution_timeout_seconds: 30,
                artifact_download_timeout_seconds: 30,
            }),
            ..Default::default()
        };
        let diagnostic = format!("{entry:?}");
        assert!(diagnostic.contains("3.4.5"));
        assert!(diagnostic.contains("artifact_count: 1"));
        assert!(!diagnostic.contains("catalog-secret"));
        // The original locations still serialize for all three consumers.
        let stored = serde_json::to_value(entry).unwrap();
        for value in [
            &stored["url"],
            &stored["files"][0]["url"],
            &stored["scout"]["script"]["url"],
        ] {
            assert_eq!(value, source);
        }
    }

    /// Origin credentials and malformed authority text never appear in the logged URL.
    #[test]
    fn loggable_url_removes_credentials() {
        value_scenarios!(loggable_url:
            "remote URL credentials" {
                // Removing the query must not leave authority credentials behind.
                "https://user:password@firmware.example/bmc.fwpkg?X-Amz-Signature=secret#token"
                    => "https://firmware.example/bmc.fwpkg".to_string(),
            }
            "fragment without a query" {
                // A fragment needs removal even when there is no query to truncate.
                "https://firmware.example/bmc.fwpkg#token"
                    => "https://firmware.example/bmc.fwpkg".to_string(),
            }
            "local files" {
                // Credential removal leaves the local source path intact.
                "file:///tmp/bmc.fwpkg" => "file:///tmp/bmc.fwpkg".to_string(),
            }
            "missing scheme before userinfo" {
                // URL parsing alone accepts this as an opaque URI with the username as its scheme.
                "user:password@firmware.example/bmc.fwpkg?token=secret" => "<invalid firmware URL>".to_string(),
            }
            "malformed URL" {
                // Unparseable authority text cannot safely be echoed back.
                "https://user:password@[invalid?token=secret" => "<invalid firmware URL>".to_string(),
            }
        );
    }

    /// A Scout script named by URL is used only when Scout can run it; a
    /// timeout-only block or a v0.10 `filename` keeps the packaged script.
    #[test]
    fn scout_config_script_url() {
        const SHA256: &str = "1c3ce0b4b793cc18232bf5ca542dba93f285873be76f18a8f75368ced95e812d";
        const URL: &str = "https://scripts.example/cx7/upgrade.sh";
        let scout = |script: &str, execution_timeout_seconds: u32| {
            format!(
                "execution_timeout_seconds = {execution_timeout_seconds}\n\
                 artifact_download_timeout_seconds = 600\n{script}"
            )
        };
        let script = |location: &str, sha256: &str| {
            scout(
                &format!("[script]\n{location}\nsha256 = \"{sha256}\"\n"),
                1800,
            )
        };

        scenarios!(
            run = |input: String| {
                toml::from_str::<ScoutConfig>(&input)
                    .map(|config| {
                        config
                            .script_url()
                            .map(|(url, sha256)| (url.to_string(), sha256.to_string()))
                    })
                    .map_err(drop)
            };
            "without a url the packaged script is used" {
                scout("", 1800) => Yields(None),
                script("filename = \"/opt/carbide/firmware/cx7/upgrade.sh\"", SHA256) => Yields(None),
            }
            "an https url is used, with its sha256 lowercased" {
                script(&format!("url = \"{URL}\""), SHA256) => Yields(Some((URL.to_string(), SHA256.to_string()))),
                script(&format!("url = \"{URL}\""), &SHA256.to_uppercase()) => Yields(Some((URL.to_string(), SHA256.to_string()))),
            }
            "a script Scout cannot run is rejected" {
                script("url = \"http://scripts.example/cx7/upgrade.sh\"", SHA256) => Fails,
                script("url = \"upgrade.sh\"", SHA256) => Fails,
                script("url = \"https://scripts.example/\"", SHA256) => Fails,
                script("url = \"https://scripts.example/cx7/..\"", SHA256) => Fails,
                script(&format!("url = \"{URL}\""), &SHA256[..63]) => Fails,
                script(&format!("url = \"{URL}\""), "") => Fails,
                scout(&format!("[script]\nurl = \"{URL}\"\nsha256 = \"{SHA256}\"\n"), 0) => Fails,
            }
        );
    }

    /// Rejection errors name the problem without echoing secrets the URL
    /// may carry.
    #[test]
    fn scout_config_rejection_message() {
        const SHA256: &str = "1c3ce0b4b793cc18232bf5ca542dba93f285873be76f18a8f75368ced95e812d";
        let reject = |url: &str, execution: u32, download: u32| {
            ScoutConfig::try_from(ScoutConfigWire {
                script: Some(FirmwareFileArtifact {
                    filename: None,
                    url: Some(url.to_string()),
                    sha256: SHA256.to_string(),
                }),
                execution_timeout_seconds: execution,
                artifact_download_timeout_seconds: download,
            })
            .unwrap_err()
        };

        value_scenarios!(run = |(url, execution, download)| reject(url, execution, download);
            "url without credentials, query or fragment" {
                ("http://user:secret@scripts.example/upgrade.sh?token=abc#x", 1, 1) =>
                    "scout script url must be https with a host: http://scripts.example/upgrade.sh".to_string(),
                ("https://user:secret@scripts.example/?token=abc", 1, 1) =>
                    "scout script url must end in a file name: https://scripts.example/".to_string(),
                ("secret-token", 1, 1) =>
                    "invalid scout script url: relative URL without a base".to_string(),
            }

            "each zero timeout is named" {
                ("https://scripts.example/upgrade.sh", 0, 1) =>
                    "scout execution_timeout_seconds must be non-zero when script url is set".to_string(),
                ("https://scripts.example/upgrade.sh", 1, 0) =>
                    "scout artifact_download_timeout_seconds must be non-zero when script url is set".to_string(),
                ("https://scripts.example/upgrade.sh", 0, 0) =>
                    "scout execution_timeout_seconds and artifact_download_timeout_seconds must be non-zero when script url is set".to_string(),
            }
        );
    }
}
