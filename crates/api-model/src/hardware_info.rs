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

//! Describes hardware that is discovered by Forge
use std::fmt;
use std::fmt::{Display, Formatter};
use std::net::IpAddr;
use std::str::FromStr;

use base64::prelude::*;
use carbide_utils::arch::CpuArchitecture;
use carbide_uuid::nvlink::NvLinkDomainId;
use itertools::Itertools;
use mac_address::{MacAddress, MacParseError};
use serde::{Deserialize, Serialize};

use crate::machine::machine_id::MissingHardwareInfo;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareInfo {
    #[serde(default)]
    pub network_interfaces: Vec<NetworkInterface>,
    #[serde(default)]
    pub infiniband_interfaces: Vec<InfinibandInterface>,
    #[serde(default)]
    pub cpu_info: Vec<CpuInfo>,
    #[serde(default)]
    pub block_devices: Vec<BlockDevice>,
    // This should be called machine_arch, but it's serialized directly in/out of a JSONB field in
    // the DB, so renaming it requires a migration or custom Serialize impl.
    pub machine_type: CpuArchitecture,
    #[serde(default)]
    pub nvme_devices: Vec<NvmeDevice>,
    #[serde(default)]
    pub dmi_data: Option<DmiData>,
    pub tpm_ek_certificate: Option<TpmEkCertificate>,
    #[serde(default)]
    pub dpu_info: Option<DpuData>,
    #[serde(default)]
    pub gpus: Vec<Gpu>,
    #[serde(default, deserialize_with = "deserialize_and_condense_memory_devices")]
    pub memory_devices: Vec<MemoryDeviceGroup>,
    #[serde(default)]
    pub tpm_description: Option<TpmDescription>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInterface {
    #[serde(deserialize_with = "carbide_network::deserialize_mlx_mac")]
    pub mac_address: MacAddress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pci_properties: Option<PciDeviceProperties>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfinibandInterface {
    pub guid: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pci_properties: Option<PciDeviceProperties>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuInfo {
    #[serde(default)]
    pub model: String, // CPU model name
    #[serde(default)]
    pub vendor: String, // CPU vendor name
    #[serde(default)]
    pub sockets: u32, // number of sockets
    #[serde(default)]
    pub cores: u32, // cores per socket
    #[serde(default)]
    pub threads: u32, // threads per socket
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockDevice {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub revision: String,
    #[serde(default)]
    pub serial: String,
    #[serde(default)]
    pub device_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeDevice {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub firmware_rev: String,
    #[serde(default)]
    pub serial: String,
    /// Total capacity of the drive in MB, when discoverable.
    #[serde(default)]
    pub size_mb: Option<u32>,
    /// Full sysfs device path (DEVPATH), used for SKU PCI-location validation.
    #[serde(default)]
    pub pci_path: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DmiData {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub board_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub board_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bios_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bios_date: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_serial: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub board_serial: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub chassis_serial: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sys_vendor: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpuData {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub part_number: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub part_description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub product_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub factory_mac_address: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub firmware_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub firmware_date: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<LldpSwitchData>,
    /// Observed host PF MACs, independent of the factory MAC and boot-controller policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_pfs: Vec<DpuHostPf>,
}

/// Identifies a host-visible PF from one DPU netdev's physical port and MAC attributes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpuHostPf {
    /// Hardware controller number parsed from `c<controller>pf<pf>`.
    pub pci_controller_id: u8,
    /// Hardware PF number parsed from the same physical port name.
    pub pf_id: u8,
    /// MAC read from the same netdev's `address` attribute.
    pub mac_address: MacAddress,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LldpSwitchData {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub local_port: String,
    #[serde(
        default,
        deserialize_with = "deserialize_ip_addr_vec_lossy",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub ip_address: Vec<IpAddr>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remote_port: String,
}

fn deserialize_ip_addr_vec_lossy<'de, D>(deserializer: D) -> Result<Vec<IpAddr>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Vec<String>>::deserialize(deserializer)?
        .unwrap_or_default()
        .into_iter()
        .filter_map(|address| address.parse::<IpAddr>().ok())
        .collect())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PciDeviceProperties {
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub device: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub numa_node: i32,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gpu {
    pub name: String,
    pub serial: String,
    pub driver_version: String,
    pub vbios_version: String,
    pub inforom_version: String,
    pub total_memory: String,
    pub frequency: String,
    pub pci_bus_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pci_device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_info: Option<GpuPlatformInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuPlatformInfo {
    pub chassis_serial: String,
    pub slot_number: u32,
    pub tray_index: u32,
    pub host_id: u32,
    pub module_id: u32,
    pub fabric_guid: String,
}

/// An individual memory device (DIMM slot). Used in the "expanded" view for
/// callers that expect a flat list; obtain by calling
/// [`MemoryDeviceGroup::rehydrate`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryDevice {
    pub size_mb: Option<u32>,
    pub mem_type: Option<String>,
}

/// Serde default for [`MemoryDeviceGroup::count`]: treats legacy entries without a `count`
/// field as a single device.
fn default_count_one() -> u32 {
    1
}

/// Upper bound on [`MemoryDeviceGroup::count`] accepted from an RPC boundary. Far beyond any
/// real DIMM slot count (even the largest multi-socket servers top out in the low hundreds), so
/// this only exists to keep [`MemoryDeviceGroup::rehydrate`] from allocating an unbounded number
/// of [`MemoryDevice`]s for a malicious or corrupted `count`.
///
/// Re-exported from `carbide_utils` so `rpc::protos::machine_discovery::MemoryDeviceGroup`
/// (`crates/rpc/src/protos/mod.rs`) can use the same value without depending on
/// `carbide-api-model`, which is only an optional dependency of `carbide-rpc`.
pub const MAX_MEMORY_DEVICE_COUNT: u32 = carbide_utils::MAX_MEMORY_DEVICE_COUNT;

/// Condensed representation of one or more identical memory devices. This is the internal and
/// storage form stored in [`HardwareInfo`]. Use [`condense_memory_devices`] to build from a flat
/// list and [`MemoryDeviceGroup::rehydrate`] to expand back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryDeviceGroup {
    pub size_mb: Option<u32>,
    pub mem_type: Option<String>,
    /// Number of identical DIMMs. Defaults to 1 when deserializing pre-condensed data.
    #[serde(default = "default_count_one")]
    pub count: u32,
}

impl carbide_utils::memory_device_group::MemoryDeviceGroupLike for MemoryDeviceGroup {
    fn size_mb(&self) -> Option<u32> {
        self.size_mb
    }

    fn mem_type(&self) -> &Option<String> {
        &self.mem_type
    }

    fn count(&self) -> u32 {
        self.count
    }

    fn add_count(&mut self, extra: u32) {
        self.count = self.count.saturating_add(extra);
    }
}

impl MemoryDeviceGroup {
    /// Returns `Some(self)` when `count > 0`, `None` otherwise.
    ///
    /// Use at ingestion boundaries to drop proto or stored groups that carry no devices.
    pub fn nonzero(self) -> Option<Self> {
        (self.count > 0).then_some(self)
    }

    /// Expands this group back into a flat iterator of individual [`MemoryDevice`]s.
    pub fn rehydrate(&self) -> impl Iterator<Item = MemoryDevice> + '_ {
        std::iter::repeat_n(
            MemoryDevice {
                size_mb: self.size_mb,
                mem_type: self.mem_type.clone(),
            },
            self.count.min(MAX_MEMORY_DEVICE_COUNT) as usize,
        )
    }
}

/// Rolls up already-grouped [`MemoryDeviceGroup`]s, merging consecutive groups with the same
/// `(size_mb, mem_type)` and dropping zero-count groups. This is the single point through which
/// every path that produces stored [`MemoryDeviceGroup`]s (condensing a flat device list,
/// deserializing, converting from the RPC `memory_device_groups` field) must pass, so
/// `total count > MAX_MEMORY_DEVICE_COUNT` can never be persisted and every ingestion path yields
/// the same normalized form.
pub fn condense_groups(
    groups: impl IntoIterator<Item = MemoryDeviceGroup>,
) -> Result<Vec<MemoryDeviceGroup>, HardwareInfoError> {
    carbide_utils::memory_device_group::condense_memory_device_groups(
        groups,
        MAX_MEMORY_DEVICE_COUNT,
        HardwareInfoError::MemoryDeviceCountExceeded,
    )
}

/// Rolls up a flat sequence of [`MemoryDevice`]s into condensed [`MemoryDeviceGroup`]s.
/// Consecutive devices with the same `(size_mb, mem_type)` are combined into a single group, so
/// the original discovery order is preserved, and the same `(size_mb, mem_type)` pair may appear
/// in several non-adjacent groups. Fails if the total device count exceeds
/// [`MAX_MEMORY_DEVICE_COUNT`].
pub fn condense_memory_devices(
    devices: impl IntoIterator<Item = MemoryDevice>,
) -> Result<Vec<MemoryDeviceGroup>, HardwareInfoError> {
    condense_groups(devices.into_iter().map(|device| MemoryDeviceGroup {
        size_mb: device.size_mb,
        mem_type: device.mem_type,
        count: 1,
    }))
}

/// Serde deserializer for `HardwareInfo.memory_devices` that handles both the condensed
/// (`{size_mb, mem_type, count}`) format and the legacy flat format (`{size_mb, mem_type}` with
/// no `count`, stored as multiple identical objects). Old rows without a `count` field
/// deserialize each element with `count = 1` via the struct-level default, then identical groups
/// are merged here.
fn deserialize_and_condense_memory_devices<'de, D>(
    deserializer: D,
) -> Result<Vec<MemoryDeviceGroup>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    use serde::de::Error;
    let raw = Vec::<MemoryDeviceGroup>::deserialize(deserializer)?;
    condense_groups(raw).map_err(D::Error::custom)
}

/// TPM endorsement key certificate
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TpmEkCertificate(Vec<u8>);

impl From<Vec<u8>> for TpmEkCertificate {
    fn from(cert: Vec<u8>) -> Self {
        Self(cert)
    }
}

impl TpmEkCertificate {
    /// Returns the binary content of the certificate
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    /// Converts the certificate into a byte array
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

impl Serialize for TpmEkCertificate {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.collect_str(&base64::display::Base64Display::new(
            self.as_bytes(),
            &BASE64_STANDARD,
        ))
    }
}

impl<'de> Deserialize<'de> for TpmEkCertificate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StringVisitor;

        impl serde::de::Visitor<'_> for StringVisitor {
            type Value = Result<TpmEkCertificate, base64::DecodeError>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(BASE64_STANDARD.decode(value).map(TpmEkCertificate))
            }

            fn visit_bytes<E: serde::de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
                let value = std::str::from_utf8(value)
                    .map_err(|_| E::invalid_value(serde::de::Unexpected::Bytes(value), &self))?;
                self.visit_str(value)
            }
        }

        deserializer
            .deserialize_string(StringVisitor)?
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TpmDescription {
    pub vendor: String,
    pub firmware_version: String,
    pub tpm_spec: String,
}

#[derive(thiserror::Error, Debug)]
pub enum HardwareInfoError {
    #[error("DPU info is missing")]
    MissingDpuInfo,

    #[error("mac address conversion error: {0}")]
    MacAddressConversionError(#[from] MacParseError),

    #[error("missing hardware info: {0}")]
    MissingHardwareInfo(#[from] MissingHardwareInfo),

    #[error("total memory device count {0} exceeds maximum of {MAX_MEMORY_DEVICE_COUNT}")]
    MemoryDeviceCountExceeded(u64),
}

impl HardwareInfo {
    /// Recognizes BF4 from reported VPD or DMI so missing part numbers cannot bypass PF
    /// acquisition. Callers must establish that this machine is a DPU before using this
    /// classification.
    ///
    /// # Arguments
    ///
    /// - `self` - Reported hardware whose VPD part number and DMI product name are checked.
    ///   Missing VPD or DMI supplies no evidence from that source.
    pub fn is_bf4_dpu(&self) -> bool {
        carbide_utils::is_bf4_dpu(
            self.dpu_info
                .as_ref()
                .map_or("", |dpu| dpu.part_number.as_str()),
            self.dmi_data
                .as_ref()
                .map_or("", |dmi| dmi.product_name.as_str()),
        )
    }

    /// Returns whether the machine is deemed to be a DPU based on some properties
    pub fn is_dpu(&self) -> bool {
        if self.machine_type != CpuArchitecture::Aarch64 {
            return false;
        }
        self.dmi_data
            .as_ref()
            .is_some_and(|dmi| dmi.board_name.to_lowercase().contains("bluefield"))
    }

    /// This function returns factory_mac_address from dpu_info.
    pub fn factory_mac_address(&self) -> Result<MacAddress, HardwareInfoError> {
        let Some(ref dpu_info) = self.dpu_info else {
            return Err(HardwareInfoError::MissingDpuInfo);
        };

        Ok(MacAddress::from_str(&dpu_info.factory_mac_address)?)
    }

    /// Is this a Dell, Lenovo, etc machine?
    pub fn bmc_vendor(&self) -> bmc_vendor::BMCVendor {
        match self.dmi_data.as_ref() {
            Some(dmi_info) => bmc_vendor::BMCVendor::from_udev_dmi(dmi_info.sys_vendor.as_ref()),
            None => bmc_vendor::BMCVendor::Unknown,
        }
    }

    pub fn all_mac_addresses(&self) -> Vec<MacAddress> {
        self.network_interfaces
            .iter()
            .map(|i| i.mac_address)
            .collect()
    }

    /// Returns true when hardware reports at least one GPU with NVLink platform metadata
    /// and an MNNVL family name on the GPU or, when absent there, in DMI `product_name`.
    pub fn is_mnnvl_capable(&self) -> bool {
        let dmi_product_name = self.dmi_data.as_ref().map(|dmi| dmi.product_name.as_str());
        self.gpus
            .iter()
            .any(|gpu| is_mnnvl_capable_gpu(gpu, dmi_product_name))
    }

    pub fn is_dgx_h100(&self) -> bool {
        self.dmi_data
            .as_ref()
            .is_some_and(|dmi| dmi.sys_vendor == "NVIDIA" && dmi.product_name == "DGXH100")
    }

    /// Chassis serial from the first GPU `platform_info`, when present and non-empty.
    pub fn first_gpu_platform_chassis_serial(&self) -> Option<&str> {
        self.gpus
            .first()
            .and_then(|gpu| gpu.platform_info.as_ref())
            .map(|platform_info| platform_info.chassis_serial.as_str())
            .filter(|serial| !serial.trim().is_empty())
    }
}

/// Substrings matched against GPU `name` or DMI `product_name` to identify MNNVL-capable hardware.
pub const MNNVL_KNOWN_GPU_NAMES: &[&str] = &["GB200", "GB300", "VR NVL"];

/// Returns true when `name` contains any [`MNNVL_KNOWN_GPU_NAMES`] entry.
pub fn gpu_name_indicates_mnnvl(name: &str) -> bool {
    MNNVL_KNOWN_GPU_NAMES
        .iter()
        .any(|marker| name.contains(marker))
}

/// Returns true when a GPU has `platform_info` and its name matches an MNNVL marker, or when
/// the GPU name does not match and DMI `product_name` does.
pub fn is_mnnvl_capable_gpu(gpu: &Gpu, dmi_product_name: Option<&str>) -> bool {
    if gpu.platform_info.is_none() {
        return false;
    }
    if gpu_name_indicates_mnnvl(&gpu.name) {
        return true;
    }
    dmi_product_name.is_some_and(gpu_name_indicates_mnnvl)
}

/// Builds SQL `LIKE` conditions matching GPU `name` or DMI `product_name` against
/// [`MNNVL_KNOWN_GPU_NAMES`].
pub fn mnnvl_gpu_name_sql_like_conditions() -> String {
    let gpu_name_conditions = MNNVL_KNOWN_GPU_NAMES
        .iter()
        .format_with("\n                      OR ", |marker, f| {
            f(&format_args!("gpu->>'name' LIKE '%{marker}%'"))
        });
    let dmi_product_name_conditions = MNNVL_KNOWN_GPU_NAMES
        .iter()
        .format_with("\n                      OR ", |marker, f| {
            f(&format_args!(
                "mt.topology->'discovery_data'->'Info'->'dmi_data'->>'product_name' LIKE '%{marker}%'"
            ))
        });
    format!("{gpu_name_conditions}\n                      OR {dmi_product_name_conditions}")
}

#[derive(Debug, Default, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct MachineInventory {
    pub components: Vec<MachineInventorySoftwareComponent>,
}

#[derive(Debug, Default, Clone, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct MachineInventorySoftwareComponent {
    pub name: String,
    pub version: String,
    pub url: String,
}

impl Display for MachineInventorySoftwareComponent {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}:{}", self.url, self.name, self.version)
    }
}

#[derive(Debug, Default, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct MachineNvLinkInfo {
    pub domain_uuid: NvLinkDomainId,
    /// Chassis serial from the first GPU `GpuPlatformInfo` at discovery (or operator RPC).
    #[serde(default)]
    pub chassis_serial: String,
    pub gpus: Vec<NvLinkGpu>,
}

#[derive(Debug, Default, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct NvLinkGpu {
    pub tray_index: i32,
    pub slot_id: i32,
    pub device_id: i32, // For GB200s, 1-based index of GPU in compute tray.
    pub guid: u64,
}

impl From<libnmxm::nmxm_model::Gpu> for NvLinkGpu {
    fn from(gpu: libnmxm::nmxm_model::Gpu) -> Self {
        NvLinkGpu {
            tray_index: gpu
                .location_info
                .as_ref()
                .and_then(|info| info.tray_index)
                .unwrap_or_default(),
            slot_id: gpu
                .location_info
                .as_ref()
                .and_then(|info| info.slot_id)
                .unwrap_or_default(),
            device_id: gpu.device_id,
            guid: gpu.device_uid,
        }
    }
}

#[cfg(test)]
mod tests {

    use carbide_test_support::Outcome::*;
    use carbide_test_support::{scenarios, value_scenarios};

    use super::*;

    // Build a `HardwareInfo` carrying only the architecture and `DmiData` fields
    // the classification predicates look at, leaving everything else defaulted.
    fn info_with_dmi(machine_type: CpuArchitecture, dmi: DmiData) -> HardwareInfo {
        HardwareInfo {
            machine_type,
            dmi_data: Some(dmi),
            ..Default::default()
        }
    }

    const DPU_INFO_JSON: &[u8] = include_bytes!("hardware_info/test_data/dpu_info.json");
    const DPU_BF3_INFO_JSON: &[u8] = include_bytes!("hardware_info/test_data/dpu_bf3_info.json");
    const X86_INFO_JSON: &[u8] = include_bytes!("hardware_info/test_data/x86_info.json");

    /// Pre-NMX-C rows stored `nvlink_info` without `chassis_serial` (and GPUs carried `nmx_m_id`).
    #[test]
    fn machine_nvlink_info_deserializes_legacy_json_without_chassis_serial() {
        let domain_uuid: NvLinkDomainId = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".parse().unwrap();
        let legacy_json = r#"{
            "domain_uuid": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "gpus": [{
                "nmx_m_id": "legacy-partition-id",
                "tray_index": 0,
                "slot_id": 1,
                "device_id": 1,
                "guid": 12345
            }]
        }"#;

        let info: MachineNvLinkInfo = serde_json::from_str(legacy_json).unwrap();

        assert_eq!(info.domain_uuid, domain_uuid);
        assert_eq!(info.chassis_serial, "");
        assert_eq!(
            info.gpus,
            vec![NvLinkGpu {
                tray_index: 0,
                slot_id: 1,
                device_id: 1,
                guid: 12345,
            }]
        );
    }

    #[test]
    fn test_machine_inventory_json_representation() {
        let inventory = MachineInventory {
            components: vec![
                MachineInventorySoftwareComponent {
                    name: "foo".to_string(),
                    version: "1.0".to_string(),
                    url: "".to_string(),
                },
                MachineInventorySoftwareComponent {
                    name: "bar".to_string(),
                    version: "2.0".to_string(),
                    url: "nvidia.com".to_string(),
                },
            ],
        };
        let json = serde_json::to_string(&inventory).unwrap();
        assert_eq!(
            json,
            r#"{"components":[{"name":"foo","version":"1.0","url":""},{"name":"bar","version":"2.0","url":"nvidia.com"}]}"#
        );
    }

    // Deserialize an LLDP switch entry and project to the management `ip_address`
    // list: invalid entries are dropped lossily and a null list defaults to empty.
    #[test]
    fn lldp_switch_data_management_addresses() {
        scenarios!(
            // serde_json::Error is not PartialEq, so deserialization failure would
            // be Fails; here every row parses, so the error type is irrelevant.
            run = |json| {
                serde_json::from_str::<LldpSwitchData>(json)
                    .map(|switch| switch.ip_address)
                    .map_err(drop)
            };
            "filters invalid management addresses" {
                r#"{
                            "ip_address": [
                                "192.0.2.10",
                                "not-an-ip",
                                "2001:db8::1"
                            ]
                        }"# => Yields(vec![
                    "192.0.2.10".parse::<IpAddr>().unwrap(),
                    "2001:db8::1".parse::<IpAddr>().unwrap(),
                ]),
            }

            "defaults null management addresses to empty" {
                r#"{"ip_address":null}"# => Yields(vec![]),
            }
        );
    }

    #[test]
    fn serialize_blockdev() {
        let dev: BlockDevice = serde_json::from_str("{}").unwrap();
        assert_eq!(
            dev,
            BlockDevice {
                model: "".to_string(),
                revision: "".to_string(),
                serial: "".to_string(),
                device_type: "".to_string(),
            }
        );

        let dev1 = BlockDevice {
            model: "disk".to_string(),
            revision: "rev1".to_string(),
            serial: "001".to_string(),
            device_type: "device_type".to_string(),
        };

        let serialized = serde_json::to_string(&dev1).unwrap();
        assert_eq!(
            serialized,
            r#"{"model":"disk","revision":"rev1","serial":"001","device_type":"device_type"}"#
        );
        assert_eq!(
            serde_json::from_str::<BlockDevice>(&serialized).unwrap(),
            dev1
        );
    }

    #[test]
    fn serialize_cpu_info() {
        let cpu_info: CpuInfo = serde_json::from_str("{}").unwrap();
        assert_eq!(
            cpu_info,
            CpuInfo {
                model: "".to_string(),
                vendor: "".to_string(),
                sockets: 0,
                cores: 0,
                threads: 0,
            }
        );

        let cpu_info1 = CpuInfo {
            model: "m1".to_string(),
            vendor: "v1".to_string(),
            sockets: 2,
            cores: 32,
            threads: 64,
        };

        let serialized = serde_json::to_string(&cpu_info1).unwrap();
        assert_eq!(
            serialized,
            "{\"model\":\"m1\",\"vendor\":\"v1\",\"sockets\":2,\"cores\":32,\"threads\":64}"
        );
        assert_eq!(
            serde_json::from_str::<CpuInfo>(&serialized).unwrap(),
            cpu_info1
        );
    }

    #[test]
    fn serialize_pci_dev_properties() {
        let props: PciDeviceProperties = serde_json::from_str("{}").unwrap();
        assert_eq!(
            props,
            PciDeviceProperties {
                vendor: "".to_string(),
                device: "".to_string(),
                path: "".to_string(),
                numa_node: 0,
                description: None,
                slot: None,
                device_id: None,
            }
        );

        let props1 = PciDeviceProperties {
            vendor: "v1".to_string(),
            device: "d1".to_string(),
            path: "p1".to_string(),
            numa_node: 3,
            description: Some("desc1".to_string()),
            slot: Some("0000:4b:00.0".to_string()),
            device_id: None,
        };

        let serialized = serde_json::to_string(&props1).unwrap();
        assert_eq!(
            serialized,
            "{\"vendor\":\"v1\",\"device\":\"d1\",\"path\":\"p1\",\"numa_node\":3,\"description\":\"desc1\",\"slot\":\"0000:4b:00.0\"}"
        );
        assert_eq!(
            serde_json::from_str::<PciDeviceProperties>(&serialized).unwrap(),
            props1
        );
    }

    // Stored hardware info written before device ids existed must decode to the
    // field defaults and must not gain the keys when written back; populated ids
    // must survive a JSON round-trip. Each row yields (decoded id, key present
    // after re-serialization, re-decoded value equals the decoded one).
    #[test]
    fn device_id_json_round_trip() {
        value_scenarios!(
            run = |json: &str| {
                let gpu: Gpu = serde_json::from_str(json).unwrap();
                let written = serde_json::to_string(&gpu).unwrap();
                (
                    gpu.pci_device_id.clone(),
                    written.contains("\"pci_device_id\""),
                    serde_json::from_str::<Gpu>(&written).unwrap() == gpu,
                )
            };
            "gpu stored before device ids defaults to empty and is not written back" {
                r#"{"name":"NVIDIA H100","serial":"s","driver_version":"d","vbios_version":"v",
                    "inforom_version":"i","total_memory":"m","frequency":"f",
                    "pci_bus_id":"00000000:17:00.0"}"# => (String::new(), false, true),
            }

            "gpu with a device id round-trips it" {
                r#"{"name":"NVIDIA H100","serial":"s","driver_version":"d","vbios_version":"v",
                    "inforom_version":"i","total_memory":"m","frequency":"f",
                    "pci_bus_id":"00000000:17:00.0","pci_device_id":"0x2330"}"# =>
                    ("0x2330".to_string(), true, true),
            }
        );

        value_scenarios!(
            run = |json: &str| {
                let props: PciDeviceProperties = serde_json::from_str(json).unwrap();
                let written = serde_json::to_string(&props).unwrap();
                (
                    props.device_id.clone(),
                    written.contains("\"device_id\""),
                    serde_json::from_str::<PciDeviceProperties>(&written).unwrap() == props,
                )
            };
            // Stored PCI properties without device_id are covered by
            // serialize_pci_dev_properties (decode to None, not written back).
            "pci properties with a device id round-trip it" {
                r#"{"vendor":"Mellanox Technologies","device":"MT2910 Family [ConnectX-7]",
                    "path":"/devices/pci0000:00/0000:00:01.0","numa_node":0,
                    "slot":"0000:03:00.0","device_id":"0x1021"}"# =>
                    (Some("0x1021".to_string()), true, true),
            }
        );
    }

    // Deserialize a HardwareInfo fixture and project to whether it is classified as
    // a DPU: x86 hardware is not, both BlueField fixtures are.
    #[test]
    fn deserialize_info_is_dpu() {
        scenarios!(
            // serde_json::Error is not PartialEq; every fixture parses, so the error
            // type is irrelevant here.
            run = |bytes| {
                serde_json::from_slice::<HardwareInfo>(bytes)
                    .map(|info| info.is_dpu())
                    .map_err(drop)
            };
            "x86 host is not a DPU" {
                X86_INFO_JSON => Yields(false),
            }

            "dpu info is a DPU" {
                DPU_INFO_JSON => Yields(true),
            }

            "bf3 dpu info is a DPU" {
                DPU_BF3_INFO_JSON => Yields(true),
            }
        );
    }

    #[test]
    fn deserialize_dpu_info_decodes_ch_64_mac() {
        let info = serde_json::from_slice::<HardwareInfo>(DPU_INFO_JSON).unwrap();

        // Make sure deserialize_ch_64 works as expected, where
        // the source dpu_info.json file for this has ch:64 as
        // the mac_address.
        assert_eq!(
            info.network_interfaces[1].mac_address.to_string(),
            "00:00:00:00:00:64"
        );
    }

    #[test]
    fn serialize_tpm_ek_certificate() {
        let cert_data = b"This is not really a certificate".to_vec();
        let cert = TpmEkCertificate::from(cert_data.clone());

        let serialized = serde_json::to_string(&cert).unwrap();
        assert_eq!(
            serialized,
            format!("\"{}\"", BASE64_STANDARD.encode(&cert_data))
        );

        // Test also how that the certificate looks right within a Json structure
        #[derive(Serialize)]
        struct OptionalCert {
            cert: Option<TpmEkCertificate>,
        }

        let serialized = serde_json::to_string(&OptionalCert { cert: Some(cert) }).unwrap();
        assert_eq!(
            serialized,
            format!("{{\"cert\":\"{}\"}}", BASE64_STANDARD.encode(&cert_data))
        );
    }

    #[test]
    fn deserialize_tpm_ek_certificate() {
        let cert_data = b"This is not really a certificate".to_vec();
        let encoded = BASE64_STANDARD.encode(&cert_data);

        let json = format!("\"{encoded}\"");
        let deserialized: TpmEkCertificate = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.as_bytes(), &cert_data);

        // Test also how that the certificate looks right within a Json structure
        #[derive(Deserialize)]
        struct OptionalCert {
            cert: Option<TpmEkCertificate>,
        }

        let json = format!("{{\"cert\":\"{encoded}\"}}");
        let deserialized: OptionalCert = serde_json::from_str(&json).unwrap();
        assert_eq!(
            deserialized.cert.as_ref().map(|cert| cert.as_bytes()),
            Some(cert_data.as_slice())
        );
    }

    // `is_dpu()` is true only when the architecture is Aarch64 *and* the DMI board
    // name contains "bluefield" (case-insensitively). Both conditions must hold.
    #[test]
    fn hardware_info_is_dpu() {
        value_scenarios!(
            run = |info| info.is_dpu();
            "aarch64 with bluefield board is a DPU" {
                info_with_dmi(
                    CpuArchitecture::Aarch64,
                    DmiData {
                        board_name: "BlueField-3".to_string(),
                        ..Default::default()
                    },
                ) => true,
            }

            "board name match is case-insensitive" {
                info_with_dmi(
                    CpuArchitecture::Aarch64,
                    DmiData {
                        board_name: "MY-BLUEFIELD-CARD".to_string(),
                        ..Default::default()
                    },
                ) => true,
            }

            "bluefield as a lowercase substring still matches" {
                info_with_dmi(
                    CpuArchitecture::Aarch64,
                    DmiData {
                        board_name: "prefix-bluefield-suffix".to_string(),
                        ..Default::default()
                    },
                ) => true,
            }

            "aarch64 without bluefield board is not a DPU" {
                info_with_dmi(
                    CpuArchitecture::Aarch64,
                    DmiData {
                        board_name: "GenericBoard".to_string(),
                        ..Default::default()
                    },
                ) => false,
            }

            "aarch64 with empty board name is not a DPU" {
                info_with_dmi(CpuArchitecture::Aarch64, DmiData::default()) => false,
            }

            "x86_64 with bluefield board is not a DPU" {
                info_with_dmi(
                    CpuArchitecture::X86_64,
                    DmiData {
                        board_name: "BlueField-3".to_string(),
                        ..Default::default()
                    },
                ) => false,
            }

            "unknown arch with bluefield board is not a DPU" {
                info_with_dmi(
                    CpuArchitecture::Unknown,
                    DmiData {
                        board_name: "BlueField-3".to_string(),
                        ..Default::default()
                    },
                ) => false,
            }

            "aarch64 with no dmi data at all is not a DPU" {
                HardwareInfo {
                    machine_type: CpuArchitecture::Aarch64,
                    dmi_data: None,
                    ..Default::default()
                } => false,
            }
        );
    }

    // `factory_mac_address()` requires `dpu_info` and a parseable MAC string within
    // it; its error type is not PartialEq, so failures are asserted as `Fails`.
    #[test]
    fn hardware_info_factory_mac_address() {
        scenarios!(
            // HardwareInfoError is not PartialEq, so drop the error to make the run
            // closure's error type `()`.
            run = |info| info.factory_mac_address().map_err(drop);
            "valid mac in dpu info yields the address" {
                HardwareInfo {
                    dpu_info: Some(DpuData {
                        factory_mac_address: "00:11:22:33:44:55".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                } => Yields(MacAddress::from_str("00:11:22:33:44:55").unwrap()),
            }

            "missing dpu info fails" {
                HardwareInfo::default() => Fails,
            }

            "empty mac string fails to parse" {
                HardwareInfo {
                    dpu_info: Some(DpuData {
                        factory_mac_address: String::new(),
                        ..Default::default()
                    }),
                    ..Default::default()
                } => Fails,
            }

            "malformed mac string fails to parse" {
                HardwareInfo {
                    dpu_info: Some(DpuData {
                        factory_mac_address: "not-a-mac".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                } => Fails,
            }

            "too-short mac string fails to parse" {
                HardwareInfo {
                    dpu_info: Some(DpuData {
                        factory_mac_address: "00:11:22".to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                } => Fails,
            }
        );
    }

    #[test]
    fn hardware_info_bmc_vendor() {
        value_scenarios!(
            run = |info| info.bmc_vendor();
            "DMI data delegates to BMCVendor" {
                info_with_dmi(
                    CpuArchitecture::X86_64,
                    DmiData {
                        sys_vendor: "Dell Inc.".to_string(),
                        ..Default::default()
                    },
                ) => bmc_vendor::BMCVendor::Dell,
            }

            "missing DMI data falls back to unknown" {
                HardwareInfo::default() => bmc_vendor::BMCVendor::Unknown,
            }
        );
    }

    #[test]
    fn first_gpu_platform_chassis_serial() {
        value_scenarios!(
            run = |info| info.first_gpu_platform_chassis_serial().map(str::to_string);
            "no GPUs" {
                HardwareInfo::default() => None,
            }

            "GPU with missing platform_info" {
                hardware_info_with_gpu(gpu_without_platform_info("NVIDIA GB200")) => None,
            }

            "blank chassis serial" {
                hardware_info_with_gpu(gpu_with_platform_info("NVIDIA GB200", "")) => None,
            }

            "whitespace-only chassis serial" {
                hardware_info_with_gpu(gpu_with_platform_info("NVIDIA GB200", "   \t  ")) => None,
            }

            "valid chassis serial" {
                hardware_info_with_gpu(gpu_with_platform_info("NVIDIA GB200", "chassis-1"))
                    => Some("chassis-1".to_string()),
            }
        );
    }

    fn hardware_info_with_gpu(gpu: Gpu) -> HardwareInfo {
        let mut info = HardwareInfo::default();
        info.gpus.push(gpu);
        info
    }

    fn gpu_without_platform_info(name: &str) -> Gpu {
        Gpu {
            name: name.to_string(),
            serial: String::new(),
            driver_version: String::new(),
            vbios_version: String::new(),
            inforom_version: String::new(),
            total_memory: String::new(),
            frequency: String::new(),
            pci_bus_id: String::new(),
            platform_info: None,
            pci_device_id: String::new(),
        }
    }

    fn gpu_with_platform_info(name: &str, chassis_serial: &str) -> Gpu {
        Gpu {
            name: name.to_string(),
            serial: String::new(),
            driver_version: String::new(),
            vbios_version: String::new(),
            inforom_version: String::new(),
            total_memory: String::new(),
            frequency: String::new(),
            pci_bus_id: String::new(),
            platform_info: Some(GpuPlatformInfo {
                chassis_serial: chassis_serial.to_string(),
                slot_number: 1,
                tray_index: 1,
                host_id: 1,
                module_id: 1,
                fabric_guid: "0x1".to_string(),
            }),
            pci_device_id: String::new(),
        }
    }

    #[test]
    fn hardware_info_is_mnnvl_capable() {
        value_scenarios!(
            run = |(gpu_name, has_platform_info)| {
                let mut info = HardwareInfo::default();
                if has_platform_info {
                    info.gpus.push(gpu_with_platform_info(gpu_name, "chassis-1"));
                } else {
                    info.gpus.push(Gpu {
                        name: gpu_name.to_string(),
                        serial: String::new(),
                        driver_version: String::new(),
                        vbios_version: String::new(),
                        inforom_version: String::new(),
                        total_memory: String::new(),
                        frequency: String::new(),
                        pci_bus_id: String::new(),
                        platform_info: None,
                        pci_device_id: String::new(),
                    });
                }
                info.is_mnnvl_capable()
            };
            "GB200 GPU with platform_info is MNNVL capable" {
                ("NVIDIA GB200", true) => true,
            }

            "GB300 GPU with platform_info is MNNVL capable" {
                ("NVIDIA GB300", true) => true,
            }

            "VR GPU with platform_info is MNNVL capable" {
                ("NVIDIA VR NVL72 ES", true) => true,
            }

            "GPU name without platform_info is not MNNVL capable" {
                ("NVIDIA GB200", false) => false,
            }

            "platform_info without MNNVL GPU name is not MNNVL capable" {
                ("NVIDIA H100 PCIe", true) => false,
            }
        );
    }

    #[test]
    fn hardware_info_is_mnnvl_capable_falls_back_to_dmi_product_name() {
        let mut info = info_with_dmi(
            CpuArchitecture::Aarch64,
            DmiData {
                product_name: "GB200 NVL".to_string(),
                ..Default::default()
            },
        );
        info.gpus
            .push(gpu_with_platform_info("NVIDIA H100 PCIe", "chassis-1"));
        assert!(info.is_mnnvl_capable());
    }

    #[test]
    fn mnnvl_gpu_name_sql_like_conditions_match_markers() {
        let sql = mnnvl_gpu_name_sql_like_conditions();
        for marker in MNNVL_KNOWN_GPU_NAMES {
            assert!(
                sql.contains(&format!("gpu->>'name' LIKE '%{marker}%'")),
                "expected SQL filter to include GPU name marker {marker:?}, got: {sql}"
            );
            assert!(
                sql.contains(&format!("dmi_data'->>'product_name' LIKE '%{marker}%'")),
                "expected SQL filter to include DMI product_name marker {marker:?}, got: {sql}"
            );
        }
    }

    // `is_dgx_h100()` requires both sys_vendor == "NVIDIA" and product_name == "DGXH100".
    #[test]
    fn hardware_info_is_dgx_h100() {
        value_scenarios!(
            run = |(sys_vendor, product_name)| {
                info_with_dmi(
                    CpuArchitecture::X86_64,
                    DmiData {
                        sys_vendor: sys_vendor.to_string(),
                        product_name: product_name.to_string(),
                        ..Default::default()
                    },
                )
                .is_dgx_h100()
            };
            "nvidia vendor and dgxh100 product" {
                ("NVIDIA", "DGXH100") => true,
            }

            "wrong product is not a dgx h100" {
                ("NVIDIA", "DGXH200") => false,
            }

            "wrong vendor is not a dgx h100" {
                ("Supermicro", "DGXH100") => false,
            }

            "both empty is not a dgx h100" {
                ("", "") => false,
            }

            "product as substring is rejected (exact match required)" {
                ("NVIDIA", "DGXH100-rev2") => false,
            }
        );
    }

    // `all_mac_addresses()` projects each network interface's MAC, in order.
    #[test]
    fn hardware_info_all_mac_addresses() {
        let iface = |mac: &str| NetworkInterface {
            mac_address: MacAddress::from_str(mac).unwrap(),
            pci_properties: None,
        };
        value_scenarios!(
            run = |network_interfaces| {
                HardwareInfo {
                    network_interfaces,
                    ..Default::default()
                }
                .all_mac_addresses()
            };
            "no interfaces yields an empty list" {
                vec![] => vec![],
            }

            "one interface yields its mac" {
                vec![iface("00:11:22:33:44:55")] => vec![MacAddress::from_str("00:11:22:33:44:55").unwrap()],
            }

            "several interfaces preserve order" {
                vec![iface("00:11:22:33:44:55"), iface("aa:bb:cc:dd:ee:ff")] => vec![
                    MacAddress::from_str("00:11:22:33:44:55").unwrap(),
                    MacAddress::from_str("aa:bb:cc:dd:ee:ff").unwrap(),
                ],
            }
        );
    }

    // `Display` for a software component renders as `url/name:version`, including
    // the empty-url case.
    #[test]
    fn machine_inventory_component_display() {
        value_scenarios!(
            run = |(url, name, version)| {
                MachineInventorySoftwareComponent {
                    name: name.to_string(),
                    version: version.to_string(),
                    url: url.to_string(),
                }
                .to_string()
            };
            "all fields populated" {
                ("nvidia.com", "bar", "2.0") => "nvidia.com/bar:2.0".to_string(),
            }

            "empty url keeps the leading slash" {
                ("", "foo", "1.0") => "/foo:1.0".to_string(),
            }

            "all fields empty" {
                ("", "", "") => "/:".to_string(),
            }
        );
    }

    // `TpmEkCertificate` round-trips its bytes through `From`, `as_bytes`, and
    // `into_bytes`, including the empty-certificate case.
    #[test]
    fn tpm_ek_certificate_byte_accessors() {
        value_scenarios!(
            run = |bytes: Vec<u8>| {
                let cert = TpmEkCertificate::from(bytes.clone());
                assert_eq!(cert.as_bytes(), bytes.as_slice());
                cert.into_bytes()
            };
            "non-empty certificate round-trips" {
                vec![1u8, 2, 3, 4] => vec![1u8, 2, 3, 4],
            }

            "empty certificate round-trips" {
                vec![] => vec![],
            }
        );
    }

    // `NvLinkGpu::from` pulls tray/slot from `location_info` (defaulting to 0 when
    // absent or unset) and copies device_id / device_uid straight across.
    #[test]
    fn nvlink_gpu_from_nmxm_gpu() {
        value_scenarios!(
            run = |json| {
                let gpu = serde_json::from_str::<libnmxm::nmxm_model::Gpu>(json).unwrap();
                NvLinkGpu::from(gpu)
            };
            "full location info is carried through" {
                r#"{
                            "LocationInfo": {"TrayIndex": 3, "SlotID": 7},
                            "DeviceUID": 42,
                            "DeviceID": 5,
                            "DevicePcieID": 0,
                            "SystemUID": 0,
                            "VendorID": 0,
                            "ALIDList": []
                        }"# => NvLinkGpu {
                    tray_index: 3,
                    slot_id: 7,
                    device_id: 5,
                    guid: 42,
                },
            }

            "absent location info defaults tray and slot to zero" {
                r#"{
                            "DeviceUID": 99,
                            "DeviceID": 1,
                            "DevicePcieID": 0,
                            "SystemUID": 0,
                            "VendorID": 0,
                            "ALIDList": []
                        }"# => NvLinkGpu {
                    tray_index: 0,
                    slot_id: 0,
                    device_id: 1,
                    guid: 99,
                },
            }

            "partial location info defaults the missing field" {
                r#"{
                            "LocationInfo": {"TrayIndex": 2},
                            "DeviceUID": 0,
                            "DeviceID": 0,
                            "DevicePcieID": 0,
                            "SystemUID": 0,
                            "VendorID": 0,
                            "ALIDList": []
                        }"# => NvLinkGpu {
                    tray_index: 2,
                    slot_id: 0,
                    device_id: 0,
                    guid: 0,
                },
            }
        );
    }

    #[test]
    fn memory_device_group_nonzero() {
        value_scenarios!(
            run = |count| MemoryDeviceGroup {
                size_mb: Some(8192),
                mem_type: Some("DDR5".into()),
                count,
            }
            .nonzero();
            "zero count produces None" {
                0u32 => None,
            }

            "nonzero count produces Some preserving all fields" {
                4u32 => Some(MemoryDeviceGroup {
                    size_mb: Some(8192),
                    mem_type: Some("DDR5".into()),
                    count: 4,
                }),
            }
        );
    }

    #[test]
    fn deserialize_memory_devices_count_handling() {
        let half_max = MAX_MEMORY_DEVICE_COUNT / 2;
        value_scenarios!(
            run = |json: String| serde_json::from_str::<HardwareInfo>(&json).unwrap().memory_devices;

            // Pre-condensed JSON (written before `count` existed) omits the field
            // entirely; it must deserialize as a single device rather than failing or
            // defaulting to zero.
            "omitted count defaults to one" {
                r#"{
                    "machine_type": "x86_64",
                    "memory_devices": [
                        {"size_mb": 8192, "mem_type": "DDR4"}
                    ]
                }"#.to_string() => vec![MemoryDeviceGroup {
                    size_mb: Some(8192),
                    mem_type: Some("DDR4".into()),
                    count: 1,
                }],
            }

            // Zero-count entries in stored JSON are silently dropped:
            //   - a zero-count group with a unique key is absent from the output entirely
            //   - nonzero groups with the same key merge normally
            //   - a zero-count group followed by a nonzero group with the same key does not
            //     increase the merged count
            "zero-count groups are dropped" {
                r#"{
                    "machine_type": "x86_64",
                    "memory_devices": [
                        {"size_mb": 8192,  "mem_type": "DDR4", "count": 0},
                        {"size_mb": 16384, "mem_type": "DDR5", "count": 2},
                        {"size_mb": 16384, "mem_type": "DDR5", "count": 1},
                        {"size_mb": 32768, "mem_type": "DDR5", "count": 0},
                        {"size_mb": 32768, "mem_type": "DDR5", "count": 5}
                    ]
                }"#.to_string() => vec![
                    MemoryDeviceGroup {
                        size_mb: Some(16384),
                        mem_type: Some("DDR5".into()),
                        count: 3,
                    },
                    MemoryDeviceGroup {
                        size_mb: Some(32768),
                        mem_type: Some("DDR5".into()),
                        count: 5,
                    },
                ],
            }

            // Two consecutive identical groups whose merged total is still within the
            // max must merge correctly.
            "consecutive identical groups within max count are merged" {
                format!(
                    r#"{{
                        "machine_type": "x86_64",
                        "memory_devices": [
                            {{"size_mb": 8192, "mem_type": "DDR4", "count": {half_max}}},
                            {{"size_mb": 8192, "mem_type": "DDR4", "count": {half_max}}}
                        ]
                    }}"#
                ) => vec![MemoryDeviceGroup {
                    size_mb: Some(8192),
                    mem_type: Some("DDR4".into()),
                    count: half_max.saturating_add(half_max),
                }],
            }

            "non-consecutive groups are preserved" {
                r#"{
                    "machine_type": "x86_64",
                    "memory_devices": [
                        {"size_mb": 8192, "mem_type": "DDR4", "count": 2},
                        {"size_mb": 32768, "mem_type": "DDR5", "count": 4},
                        {"size_mb": 8192, "mem_type": "DDR4", "count": 1},
                        {"size_mb": 32768, "mem_type": "DDR5", "count": 2}
                    ]
                }"#.to_string() => vec![
                    MemoryDeviceGroup {
                        size_mb: Some(8192),
                        mem_type: Some("DDR4".into()),
                        count: 2,
                    },
                    MemoryDeviceGroup {
                        size_mb: Some(32768),
                        mem_type: Some("DDR5".into()),
                        count: 4,
                    },
                    MemoryDeviceGroup {
                        size_mb: Some(8192),
                        mem_type: Some("DDR4".into()),
                        count: 1,
                    },
                    MemoryDeviceGroup {
                        size_mb: Some(32768),
                        mem_type: Some("DDR5".into()),
                        count: 2,
                    },
                ],
            }
        );
    }

    #[test]
    fn condense_memory_devices_preserves_non_consecutive_groups() {
        let devices = vec![
            MemoryDevice {
                size_mb: Some(8192),
                mem_type: Some("DDR4".into()),
            },
            MemoryDevice {
                size_mb: Some(8192),
                mem_type: Some("DDR4".into()),
            },
            MemoryDevice {
                size_mb: Some(32768),
                mem_type: Some("DDR5".into()),
            },
            MemoryDevice {
                size_mb: Some(32768),
                mem_type: Some("DDR5".into()),
            },
            MemoryDevice {
                size_mb: Some(32768),
                mem_type: Some("DDR5".into()),
            },
            MemoryDevice {
                size_mb: Some(32768),
                mem_type: Some("DDR5".into()),
            },
            MemoryDevice {
                size_mb: Some(8192),
                mem_type: Some("DDR4".into()),
            },
            MemoryDevice {
                size_mb: Some(32768),
                mem_type: Some("DDR5".into()),
            },
            MemoryDevice {
                size_mb: Some(32768),
                mem_type: Some("DDR5".into()),
            },
        ];
        assert_eq!(
            condense_memory_devices(devices).unwrap(),
            vec![
                MemoryDeviceGroup {
                    size_mb: Some(8192),
                    mem_type: Some("DDR4".into()),
                    count: 2,
                },
                MemoryDeviceGroup {
                    size_mb: Some(32768),
                    mem_type: Some("DDR5".into()),
                    count: 4,
                },
                MemoryDeviceGroup {
                    size_mb: Some(8192),
                    mem_type: Some("DDR4".into()),
                    count: 1,
                },
                MemoryDeviceGroup {
                    size_mb: Some(32768),
                    mem_type: Some("DDR5".into()),
                    count: 2,
                },
            ]
        );
    }

    // The total device count bound (`MAX_MEMORY_DEVICE_COUNT`) must hold regardless of
    // how the count is distributed across the input: in a single group, split across
    // consecutive (mergeable) groups, or split across distinct (non-mergeable) groups.
    // Otherwise `rehydrate` could be made to allocate an unbounded number of
    // `MemoryDevice`s. serde_json::Error is not PartialEq, so failures are asserted as
    // `Fails`.
    #[test]
    fn deserialize_memory_devices_rejects_excessive_counts() {
        scenarios!(
            run = |json: String| serde_json::from_str::<HardwareInfo>(&json).map(drop).map_err(drop);
            "single group count above max is rejected" {
                format!(
                    r#"{{
                        "machine_type": "x86_64",
                        "memory_devices": [
                            {{"size_mb": 8192, "mem_type": "DDR4", "count": {}}}
                        ]
                    }}"#,
                    MAX_MEMORY_DEVICE_COUNT + 1
                ) => Fails,
            }

            "merged count of consecutive identical groups above max is rejected" {
                format!(
                    r#"{{
                        "machine_type": "x86_64",
                        "memory_devices": [
                            {{"size_mb": 8192, "mem_type": "DDR4", "count": {max}}},
                            {{"size_mb": 8192, "mem_type": "DDR4", "count": {max}}}
                        ]
                    }}"#,
                    max = MAX_MEMORY_DEVICE_COUNT
                ) => Fails,
            }

            "distinct groups summing above max is rejected" {
                format!(
                    r#"{{
                        "machine_type": "x86_64",
                        "memory_devices": [
                            {{"size_mb": 8192, "mem_type": "DDR4", "count": {above_half_max}}},
                            {{"size_mb": 32768, "mem_type": "DDR5", "count": {above_half_max}}}
                        ]
                    }}"#,
                    above_half_max = MAX_MEMORY_DEVICE_COUNT / 2 + 1
                ) => Fails,
            }
        );
    }
}
