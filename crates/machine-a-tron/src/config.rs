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
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bmc_mock::mac_address_pool::MacAddressPool;
use bmc_mock::{
    DpuMachineInfo, DpuSettings, HardwareType, HostFirmwareVersions, RackInfo, RackPlacement,
    RackType,
};
use carbide_utils::HostPortPair;
use carbide_uuid::machine::MachineId;
use carbide_uuid::rack::{RackId, RackProfileId};
use clap::Parser;
use duration_str::deserialize_duration;
use eyre::Context;
use mac_address::MacAddress;
use nmxc_mock::NmxcMockConfig;
use rms_mock::RmsMockConfig;
use rpc::carbide_tls_client::CarbideClientConfig;
use rpc::forge::DesiredFirmwareVersionEntry;
use rpc::protos::carbide_api_client::CarbideApiClient;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tpm_mock::LabCa;
use ufm_mock::UfmMockConfig;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::BmcMockRegistry;
use crate::api_client::ApiClient;
use crate::lifecycle_timings::LifecycleTimingOverrides;
use crate::machine_state_machine::OsImage;
use crate::rack::{RackMemberRegistration, RackRegistration};
use crate::tpm::{CaCertificate, CaPrivateKey, EkCertificate, EkPrivateKey};

#[derive(Parser, Debug, Serialize, Deserialize)]
#[clap(name = "machine-sim")]
pub struct MachineATronArgs {
    #[clap(long, env = "FORGE_ROOT_CA_PATH")]
    #[clap(
        help = "Default to FORGE_ROOT_CA_PATH environment variable or $HOME/.config/nico_api_cli.json file."
    )]
    pub forge_root_ca_path: Option<String>,

    #[clap(long, env = "CLIENT_CERT_PATH")]
    #[clap(
        help = "Default to CLIENT_CERT_PATH environment variable or $HOME/.config/nico_api_cli.json file."
    )]
    pub client_cert_path: Option<String>,

    #[clap(long, env = "CLIENT_KEY_PATH")]
    #[clap(
        help = "Default to CLIENT_KEY_PATH environment variable or $HOME/.config/nico_api_cli.json file."
    )]
    pub client_key_path: Option<String>,

    #[clap(
        help = "Machine-A-Tron config file",
        env = "MACHINE_A_TRON_CONFIG_PATH"
    )]
    pub config_file: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct MachineConfig {
    #[serde(default)]
    pub rack_id: Option<RackId>,
    #[serde(skip)]
    pub rack_placement: Option<RackPlacement>,
    #[serde(default = "default_hardware_type")]
    pub hw_type: HardwareType,
    pub host_count: u32,
    pub dpu_per_host_count: u32,
    /// Deprecated: superseded by platform-specific defaults in `PlatformTimingProfile`.
    /// Still parsed so existing configs remain valid; no longer used by the lifecycle FSM.
    #[serde(default = "default_dpu_reboot_delay")]
    pub dpu_reboot_delay: u64,
    /// Deprecated: superseded by platform-specific defaults in `PlatformTimingProfile`.
    /// Still parsed so existing configs remain valid; no longer used by the lifecycle FSM.
    #[serde(default = "default_host_reboot_delay")]
    pub host_reboot_delay: u64,
    /// Per-field timing overrides applied on top of the platform defaults before
    /// `acceleration_factor` is applied.  Absent fields keep the platform default.
    #[serde(default)]
    pub timing_overrides: Option<LifecycleTimingOverrides>,
    /// Multiplier applied to all resolved lifecycle durations after overrides.
    /// Default `1.0` = real-time platform values.  Set to e.g. `0.05` for 20× faster CI.
    #[serde(default = "default_acceleration_factor")]
    pub acceleration_factor: f64,
    #[serde(
        default = "default_scout_run_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub scout_run_interval: Duration,
    /// Delay before retrying a failed DiscoverMachine request. The default matches the
    /// production DPU agent; local development can override it independently of the MAT work loop.
    #[serde(
        default = "default_discovery_retry_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub discovery_retry_interval: Duration,
    /// Relay address for BMC DHCP traffic.
    #[serde(alias = "oob_dhcp_relay_address")]
    pub bmc_dhcp_relay_address: Ipv4Addr,
    /// Shared Underlay relay for DPU OOB boot and switch NVOS DHCP traffic.
    #[serde(alias = "admin_dhcp_relay_address")]
    pub underlay_dhcp_relay_address: Ipv4Addr,
    /// Relay address used when a host DHCPs directly through a plain NIC rather than a managed DPU.
    /// If omitted, direct host DHCP falls back to `underlay_dhcp_relay_address` for compatibility.
    #[serde(default)]
    pub host_inband_dhcp_relay_address: Option<Ipv4Addr>,

    #[serde(
        default = "default_run_interval_working",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub run_interval_working: Duration,
    #[serde(
        default = "default_run_interval_idle",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub run_interval_idle: Duration,
    #[serde(
        default = "default_network_status_run_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub network_status_run_interval: Duration,
    /// If true, DPUs will run in "nic mode" and will not PXE boot, and their BMC JSON will reflect as such
    #[serde(default)]
    pub dpus_in_nic_mode: bool,

    /// Whether hosts in this section are registered as DPF-enabled expected machines;
    /// DPUs of a DPF-enabled host start with the DPU agent installed. Defaults to true.
    #[serde(default = "default_true")]
    pub dpf_enabled: bool,

    /// What firmware versions to report for DPUs in this host
    #[serde(default)]
    pub dpu_firmware_versions: Option<DpuFirmwareVersions>,

    /// Initial host BMC / UEFI firmware versions to report in FirmwareInventory.
    /// carbide will detect that these are older than the desired versions and
    /// trigger an upgrade.  After the simulated power-cycle bmc-mock applies
    /// the staged (desired) versions so site-explorer observes the upgrade.
    /// When omitted, the hardware-type default versions are used.
    #[serde(default)]
    pub host_firmware_versions: Option<HostFirmwareVersions>,

    #[serde(default)]
    pub dpu_agent_version: Option<String>,
}

impl MachineConfig {
    pub(crate) fn missing_host_inband_relay_for_direct_host_dhcp(&self) -> bool {
        self.host_inband_dhcp_relay_address.is_none()
            && (self.dpu_per_host_count == 0 || self.dpus_in_nic_mode)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct WiwynnGb200RackConfig {
    /// Deprecated: see `MachineConfig::dpu_reboot_delay`.
    #[serde(default = "default_dpu_reboot_delay")]
    pub dpu_reboot_delay: u64,
    /// Deprecated: see `MachineConfig::host_reboot_delay`.
    #[serde(default = "default_host_reboot_delay")]
    pub host_reboot_delay: u64,
    #[serde(default)]
    pub timing_overrides: Option<LifecycleTimingOverrides>,
    #[serde(default = "default_acceleration_factor")]
    pub acceleration_factor: f64,
    #[serde(
        default = "default_scout_run_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub scout_run_interval: Duration,
    #[serde(
        default = "default_discovery_retry_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub discovery_retry_interval: Duration,
    /// Relay address for BMC DHCP traffic.
    #[serde(alias = "oob_dhcp_relay_address")]
    pub bmc_dhcp_relay_address: Ipv4Addr,
    /// Shared Underlay relay for DPU OOB boot and switch NVOS DHCP traffic.
    #[serde(alias = "admin_dhcp_relay_address")]
    pub underlay_dhcp_relay_address: Ipv4Addr,
    /// Relay address used when a rack host DHCPs directly through a plain NIC.
    /// If omitted, direct host DHCP falls back to `underlay_dhcp_relay_address` for compatibility.
    #[serde(default)]
    pub host_inband_dhcp_relay_address: Option<Ipv4Addr>,
    #[serde(
        default = "default_run_interval_working",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub run_interval_working: Duration,
    #[serde(
        default = "default_run_interval_idle",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub run_interval_idle: Duration,
    #[serde(
        default = "default_network_status_run_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub network_status_run_interval: Duration,
    #[serde(default)]
    pub dpus_in_nic_mode: bool,
    #[serde(default)]
    pub dpu_firmware_versions: Option<DpuFirmwareVersions>,
    #[serde(default)]
    pub dpu_agent_version: Option<String>,
}

impl WiwynnGb200RackConfig {
    fn component_machine_config(
        &self,
        rack_id: RackId,
        rack_placement: RackPlacement,
        hw_type: HardwareType,
        dpu_per_host_count: u32,
    ) -> MachineConfig {
        MachineConfig {
            rack_id: Some(rack_id),
            rack_placement: Some(rack_placement),
            hw_type,
            host_count: 1,
            dpu_per_host_count,
            dpu_reboot_delay: self.dpu_reboot_delay,
            host_reboot_delay: self.host_reboot_delay,
            timing_overrides: self.timing_overrides.clone(),
            acceleration_factor: self.acceleration_factor,
            scout_run_interval: self.scout_run_interval,
            discovery_retry_interval: self.discovery_retry_interval,
            bmc_dhcp_relay_address: self.bmc_dhcp_relay_address,
            underlay_dhcp_relay_address: self.underlay_dhcp_relay_address,
            host_inband_dhcp_relay_address: self.host_inband_dhcp_relay_address,
            run_interval_working: self.run_interval_working,
            run_interval_idle: self.run_interval_idle,
            network_status_run_interval: self.network_status_run_interval,
            dpus_in_nic_mode: self.dpus_in_nic_mode,
            dpf_enabled: true,
            dpu_firmware_versions: self.dpu_firmware_versions.clone(),
            host_firmware_versions: None,
            dpu_agent_version: self.dpu_agent_version.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct LenovoGb300RackConfig {
    /// Deprecated: see `MachineConfig::dpu_reboot_delay`.
    #[serde(default = "default_dpu_reboot_delay")]
    pub dpu_reboot_delay: u64,
    /// Deprecated: see `MachineConfig::host_reboot_delay`.
    #[serde(default = "default_host_reboot_delay")]
    pub host_reboot_delay: u64,
    #[serde(default)]
    pub timing_overrides: Option<LifecycleTimingOverrides>,
    #[serde(default = "default_acceleration_factor")]
    pub acceleration_factor: f64,
    #[serde(
        default = "default_scout_run_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub scout_run_interval: Duration,
    #[serde(
        default = "default_discovery_retry_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub discovery_retry_interval: Duration,
    /// Relay address for BMC DHCP traffic.
    #[serde(alias = "oob_dhcp_relay_address")]
    pub bmc_dhcp_relay_address: Ipv4Addr,
    /// Shared Underlay relay for DPU OOB boot and switch NVOS DHCP traffic.
    #[serde(alias = "admin_dhcp_relay_address")]
    pub underlay_dhcp_relay_address: Ipv4Addr,
    /// Relay address used when a rack host DHCPs directly through a plain NIC.
    /// If omitted, direct host DHCP falls back to `underlay_dhcp_relay_address` for compatibility.
    #[serde(default)]
    pub host_inband_dhcp_relay_address: Option<Ipv4Addr>,
    #[serde(
        default = "default_run_interval_working",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub run_interval_working: Duration,
    #[serde(
        default = "default_run_interval_idle",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub run_interval_idle: Duration,
    #[serde(
        default = "default_network_status_run_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub network_status_run_interval: Duration,
    #[serde(default)]
    pub dpus_in_nic_mode: bool,
    #[serde(default)]
    pub dpu_firmware_versions: Option<DpuFirmwareVersions>,
    #[serde(default)]
    pub dpu_agent_version: Option<String>,
}

impl LenovoGb300RackConfig {
    fn component_machine_config(
        &self,
        rack_id: RackId,
        rack_placement: RackPlacement,
        hw_type: HardwareType,
        dpu_per_host_count: u32,
    ) -> MachineConfig {
        MachineConfig {
            rack_id: Some(rack_id),
            rack_placement: Some(rack_placement),
            hw_type,
            host_count: 1,
            dpu_per_host_count,
            dpu_reboot_delay: self.dpu_reboot_delay,
            host_reboot_delay: self.host_reboot_delay,
            timing_overrides: self.timing_overrides.clone(),
            acceleration_factor: self.acceleration_factor,
            scout_run_interval: self.scout_run_interval,
            discovery_retry_interval: self.discovery_retry_interval,
            bmc_dhcp_relay_address: self.bmc_dhcp_relay_address,
            underlay_dhcp_relay_address: self.underlay_dhcp_relay_address,
            host_inband_dhcp_relay_address: self.host_inband_dhcp_relay_address,
            run_interval_working: self.run_interval_working,
            run_interval_idle: self.run_interval_idle,
            network_status_run_interval: self.network_status_run_interval,
            dpus_in_nic_mode: self.dpus_in_nic_mode,
            dpf_enabled: true,
            dpu_firmware_versions: self.dpu_firmware_versions.clone(),
            host_firmware_versions: None,
            dpu_agent_version: self.dpu_agent_version.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct RackConfig {
    pub rack_profile_id: RackProfileId,
    pub ids: Vec<RackId>,
    #[serde(flatten)]
    pub model: RackModelConfig,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RackModelConfig {
    WiwynnGb200Nvl72 {
        #[serde(flatten)]
        simulation: WiwynnGb200RackConfig,
    },
    LenovoGb300Nvl72 {
        #[serde(flatten)]
        simulation: LenovoGb300RackConfig,
    },
}

impl RackModelConfig {
    fn rack_type(&self) -> RackType {
        match self {
            Self::WiwynnGb200Nvl72 { .. } => RackType::WiwynnGb200Nvl72,
            Self::LenovoGb300Nvl72 { .. } => RackType::LenovoGb300Nvl72,
        }
    }

    fn component_machine_config(
        &self,
        rack_id: RackId,
        rack_placement: RackPlacement,
        hardware_type: HardwareType,
        dpu_per_host_count: u32,
    ) -> MachineConfig {
        match self {
            Self::WiwynnGb200Nvl72 { simulation } => simulation.component_machine_config(
                rack_id,
                rack_placement,
                hardware_type,
                dpu_per_host_count,
            ),
            Self::LenovoGb300Nvl72 { simulation } => simulation.component_machine_config(
                rack_id,
                rack_placement,
                hardware_type,
                dpu_per_host_count,
            ),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct DpuFirmwareVersions {
    pub bmc: Option<String>,
    pub cec: Option<String>,
    pub uefi: Option<String>,
    pub nic: Option<String>,
    /// Optional opaque DPU BSP firmware version.
    ///
    /// Any string is accepted verbatim, including an empty string. The default,
    /// `None`, omits `DPU_BSP` from generated firmware inventory; `Some("")`
    /// explicitly configures that inventory entry with an empty version. This is
    /// supported for generated BlueField-3 and BlueField-4 DPU profiles; profiles
    /// without a generated DPU do not expose the entry.
    #[serde(default)]
    pub bsp: Option<String>,
}

/// BMC-mock has its own version of this data structure to avoid cyclic dependencies
impl From<DpuFirmwareVersions> for bmc_mock::DpuFirmwareVersions {
    fn from(value: DpuFirmwareVersions) -> Self {
        Self {
            bmc: value.bmc,
            cec: value.cec,
            uefi: value.uefi,
            nic: value.nic,
            bsp: value.bsp,
        }
    }
}

impl DpuFirmwareVersions {
    pub fn fill_missing_from_desired_firmware(
        self,
        desired_firmware: &[DesiredFirmwareVersionEntry],
    ) -> Self {
        // TODO: Pass the emulated DPU generation into this lookup and select the
        // matching desired-firmware model. This currently always uses BlueField-3,
        // so missing BF4 values can be filled from the BF3 entry; explicit overrides
        // still take precedence. BF4 BMC version strings use the `BF4-` convention:
        // https://github.com/NVIDIA/infra-controller/pull/3477
        let Some(bf3_firmware_map) = desired_firmware
            .iter()
            .find(|entry| {
                if entry.vendor != "nvidia" {
                    return false;
                }
                let normalized = entry.model.as_str().to_lowercase().replace("-", " ");
                normalized.contains("bluefield 3")
            })
            .map(|entry| &entry.component_versions)
        else {
            return self;
        };

        // Prefer onese we already have set, falling back on the server-wanted ones.
        Self {
            bmc: self.bmc.or_else(|| bf3_firmware_map.get("bmc").cloned()),
            cec: self.cec.or_else(|| bf3_firmware_map.get("cec").cloned()),
            uefi: self.uefi.or_else(|| bf3_firmware_map.get("uefi").cloned()),
            nic: self.nic.or_else(|| bf3_firmware_map.get("nic").cloned()),
            bsp: self.bsp,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    #[default]
    Compact,
    Logfmt,
}

/// Host TPM simulation. `GET /tpm/ca` returns the lab CA certificate in DER.
/// With `persist_dir`, each machine snapshot includes its own endorsement key.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TpmConfig {
    /// Optional RSA signing key in PKCS#8 DER. Instances using the same key
    /// publish the same lab CA. Omit to generate an issuer local to this MAT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_key_path: Option<PathBuf>,
    /// Synthetic firmware measurement. Changing it changes the signed PCR profile.
    #[serde(default = "default_tpm_measurement")]
    pub measurement: String,
}

fn default_tpm_measurement() -> String {
    "firmware1".into()
}

// The issuer belongs to the lab. Storing it once keeps its private key out of host snapshots.
#[derive(Deserialize, Serialize)]
struct PersistedTpmCa {
    private_key: CaPrivateKey,
    certificate: CaCertificate,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct MachineATronConfig {
    #[serde(default)]
    pub racks: BTreeMap<String, RackConfig>,
    // note that order is important in machines so that mac addresses are assigned the same way between runs
    #[serde(
        deserialize_with = "deserialize_machine_config",
        serialize_with = "serialize_machine_config"
    )]
    pub machines: BTreeMap<String, Arc<MachineConfig>>,
    pub carbide_api_url: String,
    pub log_file: Option<String>,
    /// Format used for logs written to stdout or `log_file`.
    #[serde(default)]
    pub log_format: LogFormat,
    /// How machine-a-tron obtains DHCP leases for BMCs and directly attached hosts.
    #[serde(default)]
    pub dhcp: DhcpType,

    /// Periodic host/DPU BMC lease renewal, default 900 seconds.
    /// First renewals spread over [0, interval), then each interval has +/-10% jitter.
    /// Like scout polling, this interval is not scaled by `acceleration_factor`.
    /// Zero disables periodic renewal. Changes take effect after restarting MAT.
    #[serde(
        default = "default_bmc_dhcp_renewal_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub bmc_dhcp_renewal_interval: Duration,

    #[serde(default = "default_bmc_mock_port")]
    pub bmc_mock_port: u16,

    /// Bind address for the BMC mock and its console listeners.
    /// Defaults to a dual-stack wildcard for HTTPS and an IPv4 wildcard for the consoles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bmc_mock_listen_ip: Option<IpAddr>,

    #[serde(default)]
    pub bmc_mock_certs_dir: Option<PathBuf>,

    /// Set this to true if you want each mock machine to run a mock BMC ssh server. This is useful
    /// for testing things like ssh-console.
    #[serde(default = "default_false")]
    pub mock_bmc_ssh_server: bool,

    /// Opt in to an independent IPMI/SOL simulator for each IPMI-capable host BMC.
    #[serde(default = "default_false")]
    pub enable_ipmi_simulation: bool,

    /// Set this to a hostname or IP If you want machine-a-tron to register its BMC-mock as the
    /// bmc_proxy host (this will be combined with bmc_mock_port.)
    pub configure_carbide_bmc_proxy_host: Option<String>,

    #[serde(default)]
    /// Set this to the path of a directory that can be used to persist machine info between runs
    pub persist_dir: Option<PathBuf>,

    /// Enable measured-boot simulation. Omit to keep certificate-only discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tpm: Option<TpmConfig>,

    #[serde(default)]
    /// Set this to true to delete created machines from the API on quit
    pub cleanup_on_quit: bool,

    /// When true (default), machine-a-tron auto-registers each mock host as an
    /// expected machine on startup. Set to false to skip auto-registration so
    /// expected machines can be added manually (e.g. via the admin CLI's
    /// `expected-machine add`) for testing alternative registration flows.
    #[serde(default = "default_true")]
    pub register_expected_machines: bool,

    /// If set, host BMC mocks start with this password instead of the factory default
    /// (`DUMMY_FACTORY_PASSWORD`). Emulates a BMC that was already rotated by an operator.
    ///
    /// When persistence is enabled and a snapshot exists for a given machine, the
    /// snapshot's saved credentials are restored *after* this override is applied
    /// and take precedence over it (see `MachineStateMachine::run_bmc_mock`).
    #[serde(default)]
    pub host_bmc_password: Option<String>,

    /// Same as `host_bmc_password`, for DPU BMC mocks. When unset, each DPU
    /// model uses its factory-default password.
    #[serde(default)]
    pub dpu_bmc_password: Option<String>,

    /// Interval for the binary's desired-firmware fetches and for host actors to
    /// adopt the shared firmware targets. Library callers arrange their own fetches.
    /// Defaults to two seconds. Machine lifecycle states are not polled.
    #[serde(
        default = "default_api_refresh_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub api_refresh_interval: Duration,

    /// Delay before a simulated Scout reopens its stream after it closes or fails. A denied
    /// stream is not reopened.
    #[serde(
        default = "default_scout_stream_reconnect_interval",
        deserialize_with = "deserialize_duration",
        serialize_with = "as_std_duration"
    )]
    pub scout_stream_reconnect_interval: Duration,

    /// Pool to allocate regular MAC addresses for the machines.
    #[serde(default)]
    pub mac_address_pool: Option<MacAddressPoolConfig>,
    /// Pool to allocate ranges of HW MAC addresses for the machines.
    /// Ranges are needed for deterministic and unique addresses but
    /// that do not participate in any associations (allocated using
    /// just "next_mac()" manner). The normalized base also identifies
    /// the inventory exposed by `/machines/status`, so deployments whose
    /// inventories are aggregated must use non-overlapping ranges.
    #[serde(default)]
    pub hw_mac_address_ranges: Option<MacAddressRangesConfig>,

    /// Optional UFM API hosted on the machine-a-tron control listener.
    ///
    /// Unlike standalone execution, the hosted mock may consume machine-a-tron's control state
    /// directly when `include_local_inventory` is enabled. Configured static sources are still
    /// polled and can be combined with that local inventory. A present section is activated only
    /// when its explicit `enabled` flag is set.
    #[serde(default)]
    pub ufm_mock: Option<UfmMockConfig>,

    /// The hosted RMS mock. Unlike the UFM mock this has no `enabled`
    /// flag: the services are always mounted, and NICo reaches them only when
    /// it is configured with an `rms.api_url` pointing here. MAT defaults
    /// `max_terminal_jobs` to 100,000, including when only other RMS fields are set.
    #[serde(
        default = "default_rms_mock_config",
        deserialize_with = "deserialize_rms_mock_config"
    )]
    pub rms_mock: RmsMockConfig,

    /// The hosted NMX-C mock, always mounted like the RMS mock. NICo reaches
    /// it at a simulated switch's NVOS address, so nothing here names it.
    #[serde(default)]
    pub nmxc_mock: NmxcMockConfig,
}

fn default_rms_mock_config() -> RmsMockConfig {
    RmsMockConfig {
        max_terminal_jobs: 100_000,
        ..RmsMockConfig::default()
    }
}

fn deserialize_rms_mock_config<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<RmsMockConfig, D::Error> {
    let mut fields = serde_json::Map::deserialize(deserializer)?;
    fields
        .entry("max_terminal_jobs".to_string())
        .or_insert(serde_json::Value::from(100_000));
    serde_json::from_value(serde_json::Value::Object(fields)).map_err(serde::de::Error::custom)
}

impl MachineATronConfig {
    pub(crate) fn bmc_proxy_address(&self) -> Option<String> {
        self.configure_carbide_bmc_proxy_host
            .as_ref()
            .map(|host| HostPortPair::HostAndPort(host.clone(), self.bmc_mock_port).to_string())
    }

    /// Checks the invariants serde cannot express, such as the UFM mock settings
    /// and the UDP relay addresses.
    pub fn validate(&self) -> eyre::Result<()> {
        eyre::ensure!(
            tokio::time::Instant::now()
                .checked_add(
                    self.bmc_dhcp_renewal_interval
                        .saturating_add(self.bmc_dhcp_renewal_interval / 10)
                )
                .is_some(),
            "BMC DHCP renewal interval must fit within the monotonic clock"
        );
        if let Some(ufm_mock) = self.ufm_mock.as_ref() {
            ufm_mock.validate()?;
        }
        if let Some(tpm) = &self.tpm {
            if let Some(path) = &tpm.ca_key_path {
                eyre::ensure!(
                    !path.as_os_str().is_empty(),
                    "tpm.ca_key_path must not be empty"
                );
            }
            eyre::ensure!(
                (1..=128).contains(&tpm.measurement.len()),
                "tpm.measurement must be 1 to 128 bytes"
            );
        }

        if let DhcpType::UdpRelay {
            server_address,
            listen_address,
            advertise_address,
        } = self.dhcp
        {
            eyre::ensure!(
                server_address.port() != 0,
                "DHCP server address must use a nonzero UDP port"
            );
            eyre::ensure!(
                !server_address.ip().is_unspecified()
                    && !server_address.ip().is_broadcast()
                    && !server_address.ip().is_multicast(),
                "DHCP server address must use a concrete unicast IPv4 address"
            );
            eyre::ensure!(
                listen_address.port() != 0,
                "DHCP relay listen address must use a nonzero UDP port"
            );
            eyre::ensure!(
                !listen_address.ip().is_broadcast() && !listen_address.ip().is_multicast(),
                "DHCP relay listen address must use an unspecified or unicast IPv4 address"
            );
            eyre::ensure!(
                !advertise_address.is_unspecified()
                    && !advertise_address.is_broadcast()
                    && !advertise_address.is_multicast(),
                "DHCP relay advertise address must be a concrete unicast IPv4 address"
            );
        }

        if self.enable_ipmi_simulation {
            bmc_mock::ipmi_sim::validate_executable()?;
        }

        let mut simulated_rack_ids = BTreeSet::new();
        for (rack_group, rack) in &self.racks {
            eyre::ensure!(!rack_group.is_empty(), "rack group name cannot be empty");
            eyre::ensure!(
                !rack.rack_profile_id.as_str().is_empty(),
                "racks.{rack_group}.rack_profile_id cannot be empty"
            );
            eyre::ensure!(
                !rack.ids.is_empty(),
                "racks.{rack_group}.ids must contain at least one rack ID"
            );
            for rack_id in &rack.ids {
                eyre::ensure!(
                    !rack_id.as_str().is_empty(),
                    "racks.{rack_group}.ids cannot contain an empty rack ID"
                );
                eyre::ensure!(
                    simulated_rack_ids.insert(rack_id.clone()),
                    "rack ID {rack_id} is configured more than once"
                );
            }
        }

        for (machine_group, machine) in &self.machines {
            if let Some(rack_id) = machine.rack_id.as_ref() {
                eyre::ensure!(
                    !simulated_rack_ids.contains(rack_id),
                    "machines.{machine_group} cannot add a standalone device to atomic rack {rack_id}"
                );
            }
        }

        Ok(())
    }

    /// Expands the configuration into concrete devices: the standalone machines plus
    /// one machine per rack unit of every configured rack, with each rack's
    /// registration. Fails on an invalid configuration.
    pub(crate) fn resolved_device_configs(&self) -> eyre::Result<ResolvedDeviceConfigs> {
        self.validate()?;

        let mut machines = self.machines.clone();
        let mut racks = Vec::new();
        let mut configured_racks = self
            .racks
            .values()
            .flat_map(|rack| rack.ids.iter().cloned().map(move |rack_id| (rack_id, rack)))
            .collect::<Vec<_>>();
        configured_racks.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));

        for (rack_id, rack) in configured_racks {
            let rack_type = rack.model.rack_type();
            let rack_info = RackInfo { rack_type };
            let elevation = rack_info.rack_elevation().wrap_err_with(|| {
                format!("rack {rack_id} uses an invalid {rack_type} rack design")
            })?;
            let rack_key = encoded_rack_key(&rack_id);
            let mut members = Vec::with_capacity(elevation.units.len());

            for unit in elevation.units {
                let placement = rack_info.placement(unit.position);
                let machine_config_section = format!("rack-{rack_key}--unit-{:02}", unit.position);
                let dpu_per_host_count = unit
                    .hardware_type
                    .fixed_number_of_dpu()
                    .expect("rack hardware must have a fixed number of DPUs")
                    .into();
                eyre::ensure!(
                    machines
                        .insert(
                            machine_config_section.clone(),
                            Arc::new(rack.model.component_machine_config(
                                rack_id.clone(),
                                placement,
                                unit.hardware_type,
                                dpu_per_host_count,
                            )),
                        )
                        .is_none(),
                    "rack {rack_id} generated duplicate device identity {machine_config_section}"
                );
                members.push(RackMemberRegistration {
                    placement,
                    hardware_type: unit.hardware_type,
                    machine_config_section,
                });
            }

            racks.push(RackRegistration {
                rack_id,
                rack_profile_id: rack.rack_profile_id.clone(),
                rack_type,
                version: elevation.version,
                members,
            });
        }

        Ok(ResolvedDeviceConfigs { machines, racks })
    }

    pub fn read_persisted_devices(
        &self,
    ) -> eyre::Result<Option<HashMap<String, Vec<PersistedDevice>>>> {
        let Some(devices_persist_dir) = &self.devices_persist_dir() else {
            return Ok(None);
        };

        let entries = match std::fs::read_dir(devices_persist_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let devices_by_config_section: HashMap<String, Vec<PersistedDevice>> = entries
            .map(|f| {
                let f = f?;
                let filename = f.file_name().to_string_lossy().into_owned();
                let Some(config_section) = filename.strip_suffix(".json") else {
                    return Ok(None);
                };
                Ok(Some((
                    config_section.to_string(),
                    serde_json::from_reader(std::fs::File::open(f.path())?)?,
                )))
            })
            // Ensure no errors
            .collect::<eyre::Result<Vec<_>>>()?
            // Drop None's
            .into_iter()
            .flatten()
            // Build the HashMap
            .collect();
        Ok(Some(devices_by_config_section))
    }

    pub fn write_persisted_devices(&self, devices: &[PersistedDevice]) -> eyre::Result<()> {
        let Some(devices_persist_dir) = &self.devices_persist_dir() else {
            return Ok(());
        };

        std::fs::create_dir_all(devices_persist_dir)?;

        let mut persisted_devices_by_section: HashMap<String, Vec<&PersistedDevice>> =
            HashMap::new();
        for device in devices {
            if let Some(devices) =
                persisted_devices_by_section.get_mut(&device.machine_config_section)
            {
                devices.push(device);
            } else {
                persisted_devices_by_section
                    .insert(device.machine_config_section.clone(), vec![device]);
            }
        }

        for (config_section, persisted_devices) in persisted_devices_by_section {
            // Write-then-rename so a crash mid-write can never leave a
            // truncated snapshot behind.
            let final_path = devices_persist_dir.join(format!("{config_section}.json"));
            let bytes = Zeroizing::new(serde_json::to_vec(&persisted_devices)?);
            match bmc_mock::persistence::atomic_write(&final_path, &bytes) {
                Ok(()) => {}
                Err(error @ bmc_mock::persistence::PersistenceError::Replaced { .. }) => {
                    tracing::warn!(error = %error, "MAT snapshot saved with uncertain crash durability");
                }
                Err(error) => return Err(error.into()),
            }
        }

        Ok(())
    }

    fn devices_persist_dir(&self) -> Option<PathBuf> {
        self.persist_dir.as_ref().map(|d| d.join("machines"))
    }

    /// One issuer signs all hosts, including hosts added after a restart.
    pub(super) fn tpm_ca(&self, has_saved_eks: bool) -> eyre::Result<Option<LabCa>> {
        let Some(tpm) = &self.tpm else {
            return Ok(None);
        };
        // A configured issuer is managed outside MAT. Never copy its key into a snapshot
        // or substitute a different issuer if the key cannot be read.
        if let Some(path) = &tpm.ca_key_path {
            let key = CaPrivateKey(
                std::fs::read(path)
                    .wrap_err_with(|| format!("reading TPM CA key from {}", path.display()))?,
            );
            let ca =
                LabCa::from_key_der(&key.as_der()).wrap_err("loading TPM CA key as PKCS#8 DER")?;
            return Ok(Some(ca));
        }
        let Some(dir) = &self.persist_dir else {
            return Ok(Some(LabCa::generate()?));
        };

        let snapshot = dir.join("tpm-ca.json");
        if has_saved_eks || snapshot.try_exists()? {
            let file = std::fs::File::open(&snapshot).wrap_err("opening TPM lab CA snapshot")?;
            let saved: PersistedTpmCa = serde_json::from_reader(file)?;
            return Ok(Some(LabCa::from_der(
                &saved.private_key.as_der(),
                saved.certificate.into_der(),
            )?));
        }

        let ca = LabCa::generate()?;
        let saved = PersistedTpmCa {
            private_key: ca.private_key_der().into(),
            certificate: ca.certificate_der().into(),
        };
        std::fs::create_dir_all(dir)?;
        let bytes = Zeroizing::new(serde_json::to_vec(&saved)?);
        bmc_mock::persistence::atomic_write(&snapshot, &bytes)?;
        Ok(Some(ca))
    }
}

#[derive(Debug)]
pub(crate) struct ResolvedDeviceConfigs {
    pub machines: BTreeMap<String, Arc<MachineConfig>>,
    pub racks: Vec<RackRegistration>,
}

fn encoded_rack_key(rack_id: &RackId) -> String {
    rack_id
        .as_str()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DhcpType {
    Api {},
    UdpRelay {
        /// Destination for relayed DHCP packets.
        server_address: SocketAddrV4,
        /// Local UDP socket used to receive relayed DHCP replies.
        listen_address: SocketAddrV4,
        /// Reachable IPv4 address placed in DHCP `giaddr` for server replies.
        advertise_address: Ipv4Addr,
    },
}

impl Default for DhcpType {
    fn default() -> Self {
        Self::Api {}
    }
}

/// Device information persisted to JSON for recovery by subsequent machine-a-tron runs.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PersistedDevice {
    pub mat_id: Uuid,
    pub machine_config_section: String,
    /// Modern machine-a-tron versions always persist this field. Keeping it mandatory prevents
    /// an incomplete snapshot from silently restoring a device as the default hardware type.
    pub hw_type: HardwareType,
    pub bmc_mac_address: MacAddress,
    pub serial: String,
    pub dpus: Vec<PersistedDpuMachine>,
    pub non_dpu_mac_address: Option<MacAddress>,
    #[serde(default)]
    pub nvos_mac_addresses: Vec<MacAddress>,
    #[serde(default)]
    pub switch_serial_number: Option<String>,
    pub observed_machine_id: Option<MachineId>,
    pub installed_os: OsImage,
    pub tpm_ek_certificate: Option<EkCertificate>,
    /// The simulated EK paired with `tpm_ek_certificate`. Older and
    /// certificate-only snapshots omit the private key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tpm_ek_private_key: Option<EkPrivateKey>,
    #[serde(default)]
    pub hw_mac_addr_pool: Option<MacAddressPoolConfig>,
    /// Active host firmware inventory at the time this snapshot was taken.
    /// Restored as `initial_host_firmware` on restart so the mock starts with
    /// the versions last observed, not the operator-configured starting point.
    #[serde(default)]
    pub active_host_firmware: Option<HostFirmwareVersions>,
    /// Portable BMC state, including accounts and the factory-reset generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bmc_state: Option<bmc_mock::persistence::PersistedBmcState>,
    /// A switch's NVOS administrator as the last completed password rotation
    /// left it, so a restart keeps accepting what NICo stores. Only a switch
    /// whose profile serves an NVOS populates this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nvos_admin: Option<PersistedNvosAdmin>,
}

/// The NVOS user a switch's NVUE API authenticates, with the password a
/// rotation last set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedNvosAdmin {
    pub username: String,
    pub password: String,
}

impl PersistedDevice {
    pub fn mac_addresses(&self) -> impl Iterator<Item = MacAddress> {
        std::iter::once(self.bmc_mac_address)
            .chain(self.dpus.iter().flat_map(|d| d.mac_addresses()))
            .chain(self.non_dpu_mac_address.iter().copied())
            .chain(self.nvos_mac_addresses.iter().copied())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedDpuMachine {
    pub mat_id: Uuid,
    /// Modern machine-a-tron versions always persist this field. Keeping it mandatory prevents
    /// an incomplete snapshot from silently restoring a DPU as the default hardware type.
    pub hw_type: HardwareType,
    pub bmc_mac_address: MacAddress,
    pub host_mac_address: MacAddress,
    pub oob_mac_address: MacAddress,
    pub serial: String,
    pub installed_os: OsImage,
    pub dpu_index: u8,
    /// Portable BMC state for this DPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bmc_state: Option<bmc_mock::persistence::PersistedBmcState>,
    #[serde(flatten)]
    pub settings: DpuSettings,
}

impl PersistedDpuMachine {
    pub fn mac_addresses(&self) -> impl Iterator<Item = MacAddress> {
        [
            self.bmc_mac_address,
            self.host_mac_address,
            self.oob_mac_address,
        ]
        .into_iter()
    }
}

impl From<PersistedDpuMachine> for DpuMachineInfo {
    fn from(value: PersistedDpuMachine) -> Self {
        Self {
            hw_type: value.hw_type,
            bmc_mac_address: value.bmc_mac_address,
            host_mac_address: value.host_mac_address,
            oob_mac_address: value.oob_mac_address,
            serial: value.serial,
            settings: value.settings,
        }
    }
}

fn default_bmc_mock_port() -> u16 {
    2000
}

fn default_run_interval_working() -> Duration {
    Duration::from_secs(5)
}

fn default_discovery_retry_interval() -> Duration {
    Duration::from_secs(60)
}

fn default_run_interval_idle() -> Duration {
    Duration::from_secs(30)
}

fn default_api_refresh_interval() -> Duration {
    Duration::from_secs(2)
}

fn default_network_status_run_interval() -> Duration {
    Duration::from_secs(20)
}

fn default_hardware_type() -> HardwareType {
    HardwareType::default()
}

fn default_host_reboot_delay() -> u64 {
    300
}

fn default_dpu_reboot_delay() -> u64 {
    120
}

fn default_acceleration_factor() -> f64 {
    1.0
}

fn default_scout_run_interval() -> Duration {
    Duration::from_secs(60)
}

fn default_bmc_dhcp_renewal_interval() -> Duration {
    Duration::from_secs(900)
}

fn default_scout_stream_reconnect_interval() -> Duration {
    Duration::from_secs(10)
}

fn default_false() -> bool {
    false
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct MacAddressPoolConfig {
    pub base: MacAddress,
    pub host_bits: usize,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct MacAddressRangesConfig {
    pub base: MacAddress,
    pub host_bits: usize,
    pub range_host_bits: usize,
}

// Lots of types keep an owned reference to MachineATronContext, making an Arc keeps this cheap.

pub struct MachineATronContext {
    pub app_config: MachineATronConfig,
    pub carbide_client_config: CarbideClientConfig,
    pub bmc_mock_certs_dir: Option<PathBuf>,
    pub bmc_registry: BmcMockRegistry,
    /// These are the firmware versions the server wants us to be on. If not configured for other
    /// firmware, DPU's can mock that they already have this installed. Refreshed in the
    /// background by `spawn_desired_firmware_refresher`.
    pub desired_firmware_versions: std::sync::RwLock<Vec<DesiredFirmwareVersionEntry>>,
    pub carbide_api_client: CarbideApiClient,
    pub dhcp_client: crate::dhcp_wrapper::DhcpClient,
    pub mac_address_pool: Arc<Mutex<MacAddressPool>>,
    /// Test-only fixed delay for every scheduled BMC DHCP retry, replacing backoff and jitter.
    #[cfg(test)]
    pub(crate) bmc_dhcp_retry_delay: Option<Duration>,
}

impl MachineATronContext {
    pub fn api_client(&self) -> ApiClient {
        ApiClient::new(self.carbide_api_client.clone(), &self.carbide_client_config)
    }
}

#[cfg(test)]
impl MachineATronContext {
    /// Context for actor tests. Nothing listens at the API address, so no call can succeed.
    pub(crate) fn for_test() -> Arc<Self> {
        let app_config: MachineATronConfig = toml::from_str(
            r#"
carbide_api_url = "https://127.0.0.1:1"

[machines.config]
host_count = 1
dpu_per_host_count = 0
underlay_dhcp_relay_address = "192.168.176.1"
bmc_dhcp_relay_address = "192.168.192.1"
run_interval_working = "100ms"
run_interval_idle = "1s"
network_status_run_interval = "5s"
scout_run_interval = "5s"
"#,
        )
        .expect("test config must parse");
        let carbide_client_config = CarbideClientConfig::new(String::new(), None);
        let api_config = rpc::carbide_tls_client::ApiConfig::new(
            &app_config.carbide_api_url,
            &carbide_client_config,
        );
        let carbide_api_client =
            CarbideApiClient::new(&api_config, carbide_instrument::Instrumentation::noop());
        let api_client = ApiClient::new(carbide_api_client.clone(), &carbide_client_config);
        let pool_config =
            bmc_mock::mac_address_pool::PoolConfig::new(MacAddress::new([2, 0, 0, 0, 0, 0]), 24)
                .expect("test MAC pool must be valid");
        Arc::new(Self {
            app_config,
            carbide_client_config,
            bmc_mock_certs_dir: None,
            bmc_registry: BmcMockRegistry::default(),
            desired_firmware_versions: std::sync::RwLock::new(Vec::new()),
            carbide_api_client,
            dhcp_client: crate::dhcp_wrapper::DhcpClient::Api(api_client),
            mac_address_pool: Arc::new(Mutex::new(MacAddressPool::new_pool(pool_config))),
            bmc_dhcp_retry_delay: None,
        })
    }
}

fn as_std_duration<S>(d: &std::time::Duration, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    if d.lt(&Duration::from_secs(1)) {
        serializer.collect_str(&format_args!("{}ms", d.as_millis()))
    } else {
        serializer.collect_str(&format_args!("{}s", d.as_secs()))
    }
}

fn deserialize_machine_config<'a, D>(
    deserializer: D,
) -> Result<BTreeMap<String, Arc<MachineConfig>>, D::Error>
where
    D: Deserializer<'a>,
{
    let result: BTreeMap<String, MachineConfig> = Deserialize::deserialize(deserializer)?;
    Ok(result.into_iter().map(|(k, v)| (k, v.into())).collect())
}

fn serialize_machine_config<S>(
    d: &BTreeMap<String, Arc<MachineConfig>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut map = serializer.serialize_map(Some(d.len()))?;
    for (k, v) in d {
        map.serialize_entry(k, v.as_ref())?;
    }
    map.end()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fmt::Debug;

    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Case, Check, check_cases, check_values, scenarios};
    use carbide_uuid::rack::RackGroupId;
    use model::expected_rack::derive_rack_profile_id;
    use rpc::forge::{ExpectedRack, ExpectedRackGroup};
    use serde::de::DeserializeOwned;

    use super::*;
    use crate::api_client::{ExpectedRecord, existing_rack_has_profile};

    const RACK_CONFIG_TOML: &str = r#"
carbide_api_url = "https://carbide-api.forge:443"
log_file = "mat.log"
pxe_server_host = "192.168.176.7"
pxe_server_port = "8080"
bmc_mock_port = 1266
mat_api_server_enabled = true
mat_api_server_listen_port = 2112
configure_carbide_bmc_proxy_host = "192.168.1.20"

[machines.config]
rack_id = "rack-001"
host_count = 10
dpu_per_host_count = 2
dpu_reboot_delay = 1 # in units of seconds
host_reboot_delay = 1 # in units of seconds
underlay_dhcp_relay_address = "192.168.176.1"
host_inband_dhcp_relay_address = "192.168.177.1"
bmc_dhcp_relay_address = "192.168.192.1"
run_interval_working = "100ms"
run_interval_idle = "1s"
network_status_run_interval = "5s"
scout_run_interval = "5s"
"#;

    fn rack_config() -> MachineATronConfig {
        toml::from_str(RACK_CONFIG_TOML).expect("Could not parse config")
    }

    #[test]
    fn tpm_config_is_opt_in() {
        let run = |tpm_table| -> eyre::Result<_> {
            let config: MachineATronConfig =
                toml::from_str(&format!("{RACK_CONFIG_TOML}\n{tpm_table}"))?;
            config.validate()?;
            Ok(config.tpm)
        };
        let too_many_bytes = format!("[tpm]\nmeasurement = '{}'", "é".repeat(65));
        scenarios!(run = |input| run(input).map_err(drop);
            "TPM simulation omitted" {
                "" => Yields(None),
            }
            "TPM simulation enabled" {
                "[tpm]" => Yields(Some(TpmConfig {
                    ca_key_path: None,
                    measurement: "firmware1".into(),
                })),
                "[tpm]\nca_key_path = '/keys/ca-key.der'\nmeasurement = 'firmware2'" => Yields(Some(TpmConfig {
                    ca_key_path: Some("/keys/ca-key.der".into()),
                    measurement: "firmware2".into(),
                })),
            }
            "invalid TPM settings" {
                "[tpm]\nmeasurement = ''" => Fails,
                "[tpm]\nca_key_path = ''" => Fails,
                too_many_bytes.as_str() => Fails,
            }
        );
    }

    #[test]
    fn configured_tpm_key_never_falls_back_to_a_local_issuer() -> eyre::Result<()> {
        let dir = tempfile::tempdir()?;
        let key_path = dir.path().join("ca-key.der");
        let mut config = rack_config();
        config.persist_dir = Some(dir.path().to_owned());
        config.tpm = Some(TpmConfig {
            ca_key_path: Some(key_path.clone()),
            measurement: default_tpm_measurement(),
        });
        assert!(config.tpm_ca(false).is_err());
        std::fs::write(&key_path, b"invalid key")?;
        assert!(config.tpm_ca(false).is_err());
        assert!(!dir.path().join("tpm-ca.json").exists());
        Ok(())
    }

    #[test]
    fn bmc_renewal_interval_defaults_and_overrides() {
        check_values(
            [
                Check {
                    scenario: "omitted",
                    input: None,
                    expect: Duration::from_secs(900),
                },
                Check {
                    scenario: "explicit default",
                    input: Some("900s"),
                    expect: Duration::from_secs(900),
                },
                Check {
                    scenario: "test interval",
                    input: Some("250ms"),
                    expect: Duration::from_millis(250),
                },
                Check {
                    scenario: "disabled",
                    input: Some("0s"),
                    expect: Duration::ZERO,
                },
            ],
            |value| {
                let mut config = serde_json::to_value(rack_config()).unwrap();
                config
                    .as_object_mut()
                    .unwrap()
                    .remove("bmc_dhcp_renewal_interval");
                if let Some(value) = value {
                    config["bmc_dhcp_renewal_interval"] = value.into();
                }
                let config = serde_json::from_value::<MachineATronConfig>(config).unwrap();
                config.validate().unwrap();
                config.bmc_dhcp_renewal_interval
            },
        );
        let mut config = rack_config();
        config.bmc_dhcp_renewal_interval = Duration::MAX;
        assert!(config.validate().is_err());
    }

    #[test]
    fn rms_retention_defaults_allow_partial_configuration_and_explicit_overrides() {
        check_values(
            [
                Check {
                    scenario: "no RMS table",
                    input: None,
                    expect: 100_000,
                },
                Check {
                    scenario: "partial RMS table",
                    input: Some("version_string = 'custom'"),
                    expect: 100_000,
                },
                Check {
                    scenario: "explicit count target",
                    input: Some("max_terminal_jobs = 17"),
                    expect: 17,
                },
            ],
            |rms_table| {
                let mut table = toml::Table::try_from(rack_config()).unwrap();
                table.remove("rms_mock");
                if let Some(rms_table) = rms_table {
                    table.insert(
                        "rms_mock".to_string(),
                        toml::Value::Table(toml::from_str(rms_table).unwrap()),
                    );
                }
                let config: MachineATronConfig = table.try_into().unwrap();
                assert_eq!(config.rms_mock.min_terminal_retention_secs, 3_600);
                config.rms_mock.max_terminal_jobs
            },
        );
    }

    #[test]
    fn machine_config_dpf_enabled_defaults_to_true() {
        assert!(rack_config().machines["config"].dpf_enabled);
    }

    #[test]
    fn scout_stream_reconnect_interval_defaults_to_production_value() {
        assert_eq!(
            rack_config().scout_stream_reconnect_interval,
            Duration::from_secs(10)
        );
    }

    fn wiwynn_gb200_rack_from_machine(machine: &MachineConfig) -> WiwynnGb200RackConfig {
        WiwynnGb200RackConfig {
            dpu_reboot_delay: machine.dpu_reboot_delay,
            host_reboot_delay: machine.host_reboot_delay,
            timing_overrides: machine.timing_overrides.clone(),
            acceleration_factor: machine.acceleration_factor,
            scout_run_interval: machine.scout_run_interval,
            discovery_retry_interval: machine.discovery_retry_interval,
            bmc_dhcp_relay_address: machine.bmc_dhcp_relay_address,
            underlay_dhcp_relay_address: machine.underlay_dhcp_relay_address,
            host_inband_dhcp_relay_address: machine.host_inband_dhcp_relay_address,
            run_interval_working: machine.run_interval_working,
            run_interval_idle: machine.run_interval_idle,
            network_status_run_interval: machine.network_status_run_interval,
            dpus_in_nic_mode: machine.dpus_in_nic_mode,
            dpu_firmware_versions: machine.dpu_firmware_versions.clone(),
            dpu_agent_version: machine.dpu_agent_version.clone(),
        }
    }

    fn lenovo_gb300_rack_from_machine(machine: &MachineConfig) -> LenovoGb300RackConfig {
        LenovoGb300RackConfig {
            dpu_reboot_delay: machine.dpu_reboot_delay,
            host_reboot_delay: machine.host_reboot_delay,
            timing_overrides: machine.timing_overrides.clone(),
            acceleration_factor: machine.acceleration_factor,
            scout_run_interval: machine.scout_run_interval,
            discovery_retry_interval: machine.discovery_retry_interval,
            bmc_dhcp_relay_address: machine.bmc_dhcp_relay_address,
            underlay_dhcp_relay_address: machine.underlay_dhcp_relay_address,
            host_inband_dhcp_relay_address: machine.host_inband_dhcp_relay_address,
            run_interval_working: machine.run_interval_working,
            run_interval_idle: machine.run_interval_idle,
            network_status_run_interval: machine.network_status_run_interval,
            dpus_in_nic_mode: machine.dpus_in_nic_mode,
            dpu_firmware_versions: machine.dpu_firmware_versions.clone(),
            dpu_agent_version: machine.dpu_agent_version.clone(),
        }
    }

    /// A configuration with two WiWynn GB200 NVL72 racks and no standalone machines.
    fn gb200_rack_config() -> MachineATronConfig {
        let mut config = rack_config();
        let template = config.machines["config"].clone();
        config.machines.clear();
        config.racks.insert(
            "default".to_string(),
            RackConfig {
                ids: vec![RackId::new("rack-002"), RackId::new("rack-001")],
                rack_profile_id: RackProfileId::new("GB200_NVL72R1_C2G4_WIWYNN"),
                model: RackModelConfig::WiwynnGb200Nvl72 {
                    simulation: wiwynn_gb200_rack_from_machine(&template),
                },
            },
        );
        config
    }

    /// A configuration with two Lenovo GB300 NVL72 racks and no standalone machines.
    fn gb300_rack_config() -> MachineATronConfig {
        let mut config = rack_config();
        let template = config.machines["config"].clone();
        config.machines.clear();
        config.racks.insert(
            "default".to_string(),
            RackConfig {
                ids: vec![RackId::new("rack-002"), RackId::new("rack-001")],
                rack_profile_id: RackProfileId::new("GB300_NVL72R1_C2G4_LENOVO"),
                model: RackModelConfig::LenovoGb300Nvl72 {
                    simulation: lenovo_gb300_rack_from_machine(&template),
                },
            },
        );
        config
    }

    #[test]
    fn test_serialize_config() {
        let cfg = rack_config();
        assert_eq!(
            cfg.machines["config"].discovery_retry_interval,
            Duration::from_secs(60)
        );
        cfg.validate().expect("Could not validate config");
        let serialized = toml::to_string(&cfg).expect("Could not serialize config");
        let round_tripped = toml::from_str::<MachineATronConfig>(&serialized)
            .expect("Could not deserialize serialized config");
        assert_eq!(round_tripped, cfg);
    }

    /// Rack sections serialise with their `type` tag and parse back unchanged.
    #[test]
    fn rack_configs_round_trip() {
        check_cases(
            [
                Case {
                    scenario: "WIWYNN GB200 rack",
                    input: (
                        gb200_rack_config(),
                        "type = \"wiwynn_gb200_nvl72\"",
                        "rack_profile_id = \"GB200_NVL72R1_C2G4_WIWYNN\"",
                    ),
                    expect: Yields(()),
                },
                Case {
                    scenario: "Lenovo GB300 rack",
                    input: (
                        gb300_rack_config(),
                        "type = \"lenovo_gb300_nvl72\"",
                        "rack_profile_id = \"GB300_NVL72R1_C2G4_LENOVO\"",
                    ),
                    expect: Yields(()),
                },
            ],
            |(config, expected_type, expected_profile)| {
                (|| -> eyre::Result<()> {
                    config.validate()?;
                    let serialized = toml::to_string(&config)?;
                    eyre::ensure!(serialized.contains("[racks.default]"));
                    eyre::ensure!(serialized.contains(expected_type));
                    eyre::ensure!(serialized.contains(expected_profile));
                    eyre::ensure!(serialized.contains("ids = [\"rack-002\", \"rack-001\"]"));
                    let round_tripped = toml::from_str::<MachineATronConfig>(&serialized)?;
                    eyre::ensure!(round_tripped == config);
                    Ok(())
                })()
                .map_err(drop)
            },
        );
    }

    /// Each rack model expands to the member count, hardware types and profile
    /// of its design.
    #[test]
    fn rack_models_expand_their_managed_hardware() {
        #[derive(Debug)]
        struct ExpectedExpansion {
            config: MachineATronConfig,
            rack_profile_id: &'static str,
            rack_type: RackType,
            member_count: usize,
            compute_type: HardwareType,
            compute_count: usize,
            switch_type: HardwareType,
            switch_count: usize,
            power_shelf_type: HardwareType,
            power_shelf_count: usize,
        }

        check_cases(
            [
                Case {
                    scenario: "WIWYNN GB200 rack",
                    input: ExpectedExpansion {
                        config: gb200_rack_config(),
                        rack_profile_id: "GB200_NVL72R1_C2G4_WIWYNN",
                        rack_type: RackType::WiwynnGb200Nvl72,
                        member_count: 35,
                        compute_type: HardwareType::WiwynnGB200Nvl,
                        compute_count: 36,
                        switch_type: HardwareType::NvidiaSwitchNd5200Ld,
                        switch_count: 18,
                        power_shelf_type: HardwareType::LiteOnPowerShelf,
                        power_shelf_count: 16,
                    },
                    expect: Yields(()),
                },
                Case {
                    scenario: "Lenovo GB300 rack",
                    input: ExpectedExpansion {
                        config: gb300_rack_config(),
                        rack_profile_id: "GB300_NVL72R1_C2G4_LENOVO",
                        rack_type: RackType::LenovoGb300Nvl72,
                        member_count: 33,
                        compute_type: HardwareType::LenovoGB300Nvl,
                        compute_count: 36,
                        switch_type: HardwareType::NvidiaSwitchN5700Ld,
                        switch_count: 18,
                        power_shelf_type: HardwareType::LiteOnPowerShelf,
                        power_shelf_count: 12,
                    },
                    expect: Yields(()),
                },
            ],
            |expected| {
                (|| -> eyre::Result<()> {
                    let first = expected.config.resolved_device_configs()?;
                    let second = expected.config.resolved_device_configs()?;

                    eyre::ensure!(first.machines.len() == expected.member_count * 2);
                    eyre::ensure!(
                        first.machines.keys().collect::<Vec<_>>()
                            == second.machines.keys().collect::<Vec<_>>()
                    );
                    eyre::ensure!(first.racks.len() == 2);
                    eyre::ensure!(first.racks[0].rack_id == RackId::new("rack-001"));
                    eyre::ensure!(first.racks[1].rack_id == RackId::new("rack-002"));
                    for rack in &first.racks {
                        eyre::ensure!(
                            rack.rack_profile_id == RackProfileId::new(expected.rack_profile_id)
                        );
                        eyre::ensure!(rack.rack_type == expected.rack_type);
                        eyre::ensure!(rack.members.len() == expected.member_count);
                        eyre::ensure!(
                            rack.members
                                .iter()
                                .map(|member| member.placement.position())
                                .collect::<BTreeSet<_>>()
                                .len()
                                == expected.member_count
                        );
                        for member in &rack.members {
                            let machine = first
                                .machines
                                .get(&member.machine_config_section)
                                .expect("rack member must reference a generated machine");
                            eyre::ensure!(machine.rack_id.as_ref() == Some(&rack.rack_id));
                            eyre::ensure!(machine.rack_placement == Some(member.placement));
                        }
                    }

                    for machine in first.machines.values() {
                        eyre::ensure!(machine.host_count == 1);
                        eyre::ensure!(
                            machine.rack_id == Some(RackId::new("rack-001"))
                                || machine.rack_id == Some(RackId::new("rack-002"))
                        );
                    }
                    for (hardware_type, count) in [
                        (expected.compute_type, expected.compute_count),
                        (expected.switch_type, expected.switch_count),
                        (expected.power_shelf_type, expected.power_shelf_count),
                    ] {
                        eyre::ensure!(
                            first
                                .machines
                                .values()
                                .filter(|machine| machine.hw_type == hardware_type)
                                .count()
                                == count
                        );
                    }

                    Ok(())
                })()
                .map_err(drop)
            },
        );
    }

    #[test]
    fn racks_declare_their_expected_rack_group() {
        #[derive(Debug)]
        struct ExpectedGroup {
            config: MachineATronConfig,
            topology: &'static str,
            compute_manufacturer: &'static str,
            compute_count: usize,
            switch_count: usize,
            power_shelf_count: usize,
            derived_profile_id: &'static str,
        }

        check_cases(
            [
                Case {
                    scenario: "WIWYNN GB200 rack",
                    input: ExpectedGroup {
                        config: gb200_rack_config(),
                        topology: "gb200_nvl72r1_c2g4",
                        compute_manufacturer: "WIWYNN",
                        compute_count: 18,
                        switch_count: 9,
                        power_shelf_count: 8,
                        derived_profile_id: "GB200_NVL72R1_C2G4_WIWYNN",
                    },
                    expect: Yields(()),
                },
                Case {
                    scenario: "Lenovo GB300 rack",
                    input: ExpectedGroup {
                        config: gb300_rack_config(),
                        topology: "gb300_nvl72r1_c2g4",
                        compute_manufacturer: "Lenovo",
                        compute_count: 18,
                        switch_count: 9,
                        power_shelf_count: 6,
                        derived_profile_id: "GB300_NVL72R1_C2G4_LENOVO",
                    },
                    expect: Yields(()),
                },
            ],
            |expected| {
                (|| -> eyre::Result<()> {
                    let resolved = expected.config.resolved_device_configs()?;
                    eyre::ensure!(resolved.racks.len() == 2);
                    for rack in &resolved.racks {
                        let group = rack.expected_rack_group()?;
                        eyre::ensure!(
                            group.rack_group_id.as_ref().map(ToString::to_string)
                                == Some(rack.rack_id.to_string())
                        );
                        eyre::ensure!(group.topology == expected.topology);
                        eyre::ensure!(group.protocol == "NVLINK_V5");
                        eyre::ensure!(group.racks.len() == 1);
                        let declared = &group.racks[0];
                        eyre::ensure!(declared.rack_id.as_ref() == Some(&rack.rack_id));
                        eyre::ensure!(declared.members.len() == rack.members.len());
                        for (member, device) in declared.members.iter().zip(&rack.members) {
                            eyre::ensure!(
                                member.position == Some(u32::from(device.placement.position()))
                            );
                        }
                        eyre::ensure!(
                            declared
                                .members
                                .iter()
                                .map(|member| member.id.as_str())
                                .collect::<BTreeSet<_>>()
                                == rack
                                    .members
                                    .iter()
                                    .map(|member| member.machine_config_section.as_str())
                                    .collect::<BTreeSet<_>>()
                        );
                        for (device_type, manufacturer, count) in [
                            (
                                "Compute",
                                expected.compute_manufacturer,
                                expected.compute_count,
                            ),
                            ("Switch", "NVIDIA", expected.switch_count),
                            ("PowerShelf", "LiteOn", expected.power_shelf_count),
                        ] {
                            eyre::ensure!(
                                declared
                                    .members
                                    .iter()
                                    .filter(|member| {
                                        member.r#type == device_type
                                            && member.manufacturer == manufacturer
                                    })
                                    .count()
                                    == count
                            );
                        }
                        let group = model::expected_rack_group::ExpectedRackGroup::try_from(group)?;
                        eyre::ensure!(
                            derive_rack_profile_id(&group, &rack.rack_id)
                                .map_err(eyre::Report::msg)?
                                == RackProfileId::new(expected.derived_profile_id)
                        );
                    }
                    Ok(())
                })()
                .map_err(drop)
            },
        );
    }

    /// Group declaring the rack under another ID and topology, as a site
    /// that declared its groups by hand has.
    fn existing_group(rack: &RackRegistration, topology: &str) -> ExpectedRackGroup {
        let mut group = rack.expected_rack_group().unwrap();
        group.rack_group_id = Some(RackGroupId::new("site-group"));
        group.topology = topology.to_string();
        group
    }

    #[test]
    fn rack_profile_id_must_match_the_profile_derived_from_the_group() {
        let resolved = gb200_rack_config().resolved_device_configs().unwrap();
        let rack = resolved.racks[0].clone();
        let with_profile = |profile: &str| RackRegistration {
            rack_profile_id: RackProfileId::new(profile),
            ..rack.clone()
        };
        let own_group_mismatch = "rack rack-001 configures rack_profile_id NVL72, but nico-api derives \
                                  GB200_NVL72R1_C2G4_WIWYNN from expected rack group rack-001";
        let existing_group_mismatch = "rack rack-001 configures rack_profile_id GB200_NVL72R1_C2G4_WIWYNN, \
                                       but nico-api derives GB200_NVL72_WIWYNN from expected rack group site-group";
        // nico-api returns a group stored before the protocol column with an empty protocol.
        let mut legacy_group = existing_group(&rack, "gb200_nvl72r1_c2g4");
        legacy_group.protocol.clear();

        check_cases(
            [
                Case {
                    scenario: "own group, derived profile",
                    input: (rack.clone(), None),
                    expect: Yields(Some("rack-001".to_string())),
                },
                Case {
                    scenario: "own group, other profile",
                    input: (with_profile("NVL72"), None),
                    expect: FailsWith(own_group_mismatch.to_string()),
                },
                Case {
                    scenario: "existing group, its derived profile",
                    input: (
                        with_profile("GB200_NVL72_WIWYNN"),
                        Some(existing_group(&rack, "gb200_nvl72")),
                    ),
                    expect: Yields(None),
                },
                Case {
                    scenario: "existing group, profile of the own group",
                    input: (rack.clone(), Some(existing_group(&rack, "gb200_nvl72"))),
                    expect: FailsWith(existing_group_mismatch.to_string()),
                },
                Case {
                    scenario: "existing group stored before the protocol column",
                    input: (rack.clone(), Some(legacy_group)),
                    expect: Yields(None),
                },
            ],
            |(rack, existing)| {
                let ExpectedRecord::Rack { group, .. } = rack
                    .expected_record(existing.as_ref())
                    .map_err(|error| error.to_string())?
                else {
                    unreachable!("a rack registration yields a rack record");
                };
                Ok(group.map(|group| group.rack_group_id.unwrap().to_string()))
            },
        );
    }

    /// On restart the expected rack already exists with the profile nico-api
    /// derived from the group; the same configuration must accept it.
    #[test]
    fn restart_with_the_same_config_accepts_the_stored_rack() {
        let stored_rack = |rack: &RackRegistration, rack_profile_id: RackProfileId| ExpectedRack {
            rack_group_id: None,
            rack_id: Some(rack.rack_id.clone()),
            rack_profile_id: Some(rack_profile_id),
            metadata: None,
        };
        let resolved = gb200_rack_config().resolved_device_configs().unwrap();
        let rack = &resolved.racks[0];
        let own_group = rack.expected_rack_group().unwrap();

        check_cases(
            [
                Case {
                    scenario: "rack stored by this configuration",
                    input: stored_rack(rack, rack.derived_rack_profile_id(own_group).unwrap()),
                    expect: Yields(()),
                },
                Case {
                    scenario: "rack stored before the derived profile",
                    input: stored_rack(rack, RackProfileId::new("NVL72")),
                    expect: FailsWith(
                        "configuration error: Expected rack rack-001 already exists with \
                         rack_profile_id NVL72, not GB200_NVL72R1_C2G4_WIWYNN"
                            .to_string(),
                    ),
                },
            ],
            |existing| {
                existing_rack_has_profile(&existing, &rack.rack_id, &rack.rack_profile_id)
                    .map_err(|error| error.to_string())
            },
        );
    }

    #[test]
    fn simulated_rack_rejects_manual_members() {
        let valid = gb200_rack_config();

        let mut manual_member = valid.clone();
        let machine = valid
            .resolved_device_configs()
            .unwrap()
            .machines
            .values()
            .next()
            .unwrap()
            .clone();
        manual_member.machines.insert("manual".to_string(), machine);

        check_cases(
            [
                Case {
                    scenario: "valid concrete WIWYNN GB200 rack",
                    input: valid,
                    expect: Yields(()),
                },
                Case {
                    scenario: "manual machine in simulated rack",
                    input: manual_member,
                    expect: Fails,
                },
            ],
            |config| config.validate().map_err(drop),
        );
    }

    #[test]
    fn ipmi_simulation_is_disabled_by_default() {
        assert!(!rack_config().enable_ipmi_simulation);
    }

    #[test]
    fn bmc_mock_listen_ip_accepts_both_address_families() {
        assert_eq!(rack_config().bmc_mock_listen_ip, None);
        check_values(
            [
                Check {
                    scenario: "IPv4 loopback",
                    input: "127.0.0.1",
                    expect: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                },
                Check {
                    scenario: "IPv6 loopback",
                    input: "::1",
                    expect: Some(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)),
                },
            ],
            |address| {
                let config: MachineATronConfig = toml::from_str(&format!(
                    "bmc_mock_listen_ip = \"{address}\"\n{RACK_CONFIG_TOML}"
                ))
                .unwrap();
                config.bmc_mock_listen_ip
            },
        );
    }

    #[test]
    fn dhcp_uses_api_by_default() {
        assert_eq!(rack_config().dhcp, DhcpType::Api {});
    }

    #[test]
    fn bmc_proxy_address_uses_configured_host_and_port() {
        check_values(
            [
                Check {
                    scenario: "bare IPv6 with default port",
                    input: r#"configure_carbide_bmc_proxy_host = "2001:db8::1""#,
                    expect: Some("[2001:db8::1]:2000".to_string()),
                },
                Check {
                    scenario: "bracketed IPv6 with configured port",
                    input: r#"configure_carbide_bmc_proxy_host = "[2001:db8::1]"
bmc_mock_port = 8443"#,
                    expect: Some("[2001:db8::1]:8443".to_string()),
                },
                Check {
                    scenario: "IPv4",
                    input: r#"configure_carbide_bmc_proxy_host = "192.0.2.1""#,
                    expect: Some("192.0.2.1:2000".to_string()),
                },
                Check {
                    scenario: "proxy host omitted",
                    input: "",
                    expect: None,
                },
            ],
            |serialized| {
                let config: MachineATronConfig = toml::from_str(&format!(
                    r#"carbide_api_url = "https://carbide-api.forge:443"
machines = {{}}
{serialized}"#
                ))
                .expect("could not parse config");
                config.bmc_proxy_address()
            },
        );
    }

    #[test]
    fn log_format_configuration() {
        #[derive(Deserialize)]
        struct LoggingConfig {
            #[serde(default)]
            log_format: LogFormat,
        }

        check_values(
            [
                Check {
                    scenario: "format omitted",
                    input: "",
                    expect: Some(LogFormat::Compact),
                },
                Check {
                    scenario: "compact format",
                    input: r#"log_format = "compact""#,
                    expect: Some(LogFormat::Compact),
                },
                Check {
                    scenario: "logfmt format",
                    input: r#"log_format = "logfmt""#,
                    expect: Some(LogFormat::Logfmt),
                },
                Check {
                    scenario: "unknown format",
                    input: r#"log_format = "json""#,
                    expect: None,
                },
            ],
            |serialized| {
                toml::from_str::<LoggingConfig>(serialized)
                    .ok()
                    .map(|config| config.log_format)
            },
        );
    }

    #[test]
    fn udp_relay_configuration_requires_all_addresses() {
        check_values(
            [
                Check {
                    scenario: "complete UDP relay configuration",
                    input: r#"type = "udp_relay"
server_address = "127.0.0.1:6767"
listen_address = "0.0.0.0:6768"
advertise_address = "127.0.0.1""#,
                    expect: false,
                },
                Check {
                    scenario: "missing DHCP server address",
                    input: r#"type = "udp_relay"
listen_address = "0.0.0.0:6768"
advertise_address = "127.0.0.1""#,
                    expect: true,
                },
                Check {
                    scenario: "missing relay listen address",
                    input: r#"type = "udp_relay"
server_address = "127.0.0.1:6767"
advertise_address = "127.0.0.1""#,
                    expect: true,
                },
                Check {
                    scenario: "missing relay advertise address",
                    input: r#"type = "udp_relay"
server_address = "127.0.0.1:6767"
listen_address = "0.0.0.0:6768""#,
                    expect: true,
                },
                Check {
                    scenario: "relay address on API mode",
                    input: r#"type = "api"
server_address = "127.0.0.1:6767""#,
                    expect: true,
                },
            ],
            |serialized| toml::from_str::<DhcpType>(serialized).is_err(),
        );
    }

    #[test]
    fn udp_relay_configuration_is_validated() {
        fn udp_relay(
            server_address: &str,
            listen_address: &str,
            advertise_address: Ipv4Addr,
        ) -> DhcpType {
            DhcpType::UdpRelay {
                server_address: server_address.parse().unwrap(),
                listen_address: listen_address.parse().unwrap(),
                advertise_address,
            }
        }

        let mut complete = rack_config();
        complete.dhcp = udp_relay("127.0.0.1:6767", "0.0.0.0:6768", Ipv4Addr::LOCALHOST);

        let mut unspecified_advertise_address = complete.clone();
        unspecified_advertise_address.dhcp =
            udp_relay("127.0.0.1:6767", "0.0.0.0:6768", Ipv4Addr::UNSPECIFIED);

        let mut zero_server_port = complete.clone();
        zero_server_port.dhcp = udp_relay("127.0.0.1:0", "0.0.0.0:6768", Ipv4Addr::LOCALHOST);

        let mut unspecified_server_address = complete.clone();
        unspecified_server_address.dhcp =
            udp_relay("0.0.0.0:6767", "0.0.0.0:6768", Ipv4Addr::LOCALHOST);

        let mut multicast_server_address = complete.clone();
        multicast_server_address.dhcp =
            udp_relay("224.0.0.1:6767", "0.0.0.0:6768", Ipv4Addr::LOCALHOST);

        let mut broadcast_server_address = complete.clone();
        broadcast_server_address.dhcp =
            udp_relay("255.255.255.255:6767", "0.0.0.0:6768", Ipv4Addr::LOCALHOST);

        let mut zero_listen_port = complete.clone();
        zero_listen_port.dhcp = udp_relay("127.0.0.1:6767", "0.0.0.0:0", Ipv4Addr::LOCALHOST);

        let mut multicast_listen_address = complete.clone();
        multicast_listen_address.dhcp =
            udp_relay("127.0.0.1:6767", "224.0.0.1:6768", Ipv4Addr::LOCALHOST);

        let mut broadcast_listen_address = complete.clone();
        broadcast_listen_address.dhcp = udp_relay(
            "127.0.0.1:6767",
            "255.255.255.255:6768",
            Ipv4Addr::LOCALHOST,
        );

        let mut multicast_advertise_address = complete.clone();
        multicast_advertise_address.dhcp = udp_relay(
            "127.0.0.1:6767",
            "0.0.0.0:6768",
            Ipv4Addr::new(224, 0, 0, 1),
        );

        let mut broadcast_advertise_address = complete.clone();
        broadcast_advertise_address.dhcp =
            udp_relay("127.0.0.1:6767", "0.0.0.0:6768", Ipv4Addr::BROADCAST);

        check_cases(
            [
                Case {
                    scenario: "complete UDP relay configuration",
                    input: complete,
                    expect: Yields(()),
                },
                Case {
                    scenario: "zero DHCP server port",
                    input: zero_server_port,
                    expect: Fails,
                },
                Case {
                    scenario: "unspecified DHCP server address",
                    input: unspecified_server_address,
                    expect: Fails,
                },
                Case {
                    scenario: "multicast DHCP server address",
                    input: multicast_server_address,
                    expect: Fails,
                },
                Case {
                    scenario: "broadcast DHCP server address",
                    input: broadcast_server_address,
                    expect: Fails,
                },
                Case {
                    scenario: "zero relay listen port",
                    input: zero_listen_port,
                    expect: Fails,
                },
                Case {
                    scenario: "multicast relay listen address",
                    input: multicast_listen_address,
                    expect: Fails,
                },
                Case {
                    scenario: "broadcast relay listen address",
                    input: broadcast_listen_address,
                    expect: Fails,
                },
                Case {
                    scenario: "unspecified advertised address",
                    input: unspecified_advertise_address,
                    expect: Fails,
                },
                Case {
                    scenario: "multicast advertised address",
                    input: multicast_advertise_address,
                    expect: Fails,
                },
                Case {
                    scenario: "broadcast advertised address",
                    input: broadcast_advertise_address,
                    expect: Fails,
                },
            ],
            |config| config.validate().map_err(drop),
        );
    }

    #[test]
    fn host_inband_dhcp_relay_is_optional() {
        let mut serialized =
            toml::Value::try_from(rack_config()).expect("Could not serialize config");
        serialized["machines"]["config"]
            .as_table_mut()
            .expect("machine config should be a TOML table")
            .remove("host_inband_dhcp_relay_address");

        let cfg: MachineATronConfig = serialized
            .try_into()
            .expect("legacy config without host_inband_dhcp_relay_address should deserialize");
        assert_eq!(cfg.machines["config"].host_inband_dhcp_relay_address, None);
    }

    fn assert_relay_name_compatibility<T>(config: T)
    where
        T: Clone + Debug + DeserializeOwned + PartialEq + Serialize,
    {
        let canonical = toml::Value::try_from(config.clone())
            .expect("relay configuration should serialize to TOML");
        let canonical_table = canonical
            .as_table()
            .expect("relay configuration should serialize as a TOML table");
        assert!(canonical_table.contains_key("bmc_dhcp_relay_address"));
        assert!(canonical_table.contains_key("underlay_dhcp_relay_address"));
        assert!(!canonical_table.contains_key("oob_dhcp_relay_address"));
        assert!(!canonical_table.contains_key("admin_dhcp_relay_address"));

        let mut legacy = canonical.clone();
        let legacy_table = legacy
            .as_table_mut()
            .expect("relay configuration should serialize as a TOML table");
        let bmc_relay = legacy_table
            .remove("bmc_dhcp_relay_address")
            .expect("canonical BMC relay should be present");
        legacy_table.insert("oob_dhcp_relay_address".to_string(), bmc_relay);
        let underlay_relay = legacy_table
            .remove("underlay_dhcp_relay_address")
            .expect("canonical Underlay relay should be present");
        legacy_table.insert("admin_dhcp_relay_address".to_string(), underlay_relay);
        let deserialized: T = legacy
            .try_into()
            .expect("legacy relay names should deserialize");
        assert_eq!(deserialized, config);

        let mut duplicate = canonical.clone();
        let duplicate_table = duplicate
            .as_table_mut()
            .expect("relay configuration should serialize as a TOML table");
        let bmc_relay = duplicate_table["bmc_dhcp_relay_address"].clone();
        duplicate_table.insert("oob_dhcp_relay_address".to_string(), bmc_relay);
        let underlay_relay = duplicate_table["underlay_dhcp_relay_address"].clone();
        duplicate_table.insert("admin_dhcp_relay_address".to_string(), underlay_relay);
        assert!(
            duplicate.try_into::<T>().is_err(),
            "canonical and legacy relay names must not be accepted together"
        );

        for missing_key in ["bmc_dhcp_relay_address", "underlay_dhcp_relay_address"] {
            let mut missing = canonical.clone();
            missing
                .as_table_mut()
                .expect("relay configuration should serialize as a TOML table")
                .remove(missing_key);
            assert!(
                missing.try_into::<T>().is_err(),
                "{missing_key} or its legacy alias must be configured"
            );
        }
    }

    #[test]
    fn relay_names_are_backward_compatible() {
        let machine = rack_config().machines["config"].as_ref().clone();

        assert_relay_name_compatibility(machine.clone());
        assert_relay_name_compatibility(wiwynn_gb200_rack_from_machine(&machine));
        assert_relay_name_compatibility(lenovo_gb300_rack_from_machine(&machine));
    }

    /// Invalid rack sections are rejected with a message naming the bad reference.
    #[test]
    fn rack_references_are_validated() {
        let standalone = rack_config();
        let valid = gb200_rack_config();

        let mut empty_group_name = valid.clone();
        let rack = empty_group_name.racks.remove("default").unwrap();
        empty_group_name.racks.insert(String::new(), rack);

        let mut no_ids = valid.clone();
        no_ids.racks.get_mut("default").unwrap().ids.clear();

        let mut empty_profile_id = valid.clone();
        empty_profile_id
            .racks
            .get_mut("default")
            .unwrap()
            .rack_profile_id = RackProfileId::new("");

        let mut empty_rack_id = valid.clone();
        empty_rack_id.racks.get_mut("default").unwrap().ids[0] = RackId::new("");

        let mut duplicate_rack_id = valid.clone();
        duplicate_rack_id
            .racks
            .get_mut("default")
            .unwrap()
            .ids
            .push(RackId::new("rack-001"));

        check_cases(
            [
                Case {
                    scenario: "atomic rack group",
                    input: valid,
                    expect: Yields(()),
                },
                Case {
                    scenario: "standalone machine with arbitrary rack ID",
                    input: standalone,
                    expect: Yields(()),
                },
                Case {
                    scenario: "empty rack group name",
                    input: empty_group_name,
                    expect: Fails,
                },
                Case {
                    scenario: "rack group without IDs",
                    input: no_ids,
                    expect: Fails,
                },
                Case {
                    scenario: "rack group without profile ID",
                    input: empty_profile_id,
                    expect: Fails,
                },
                Case {
                    scenario: "empty rack ID",
                    input: empty_rack_id,
                    expect: Fails,
                },
                Case {
                    scenario: "duplicate rack ID",
                    input: duplicate_rack_id,
                    expect: Fails,
                },
            ],
            |config| config.validate().map_err(drop),
        );
    }

    #[test]
    fn missing_host_inband_relay_warning_selection() {
        let host_inband = Ipv4Addr::new(192, 168, 177, 1);

        check_values(
            [
                Check {
                    scenario: "zero-DPU host without HostInband",
                    input: (0, false, None),
                    expect: true,
                },
                Check {
                    scenario: "NIC-mode host without HostInband",
                    input: (1, true, None),
                    expect: true,
                },
                Check {
                    scenario: "managed-DPU host without HostInband",
                    input: (1, false, None),
                    expect: false,
                },
                Check {
                    scenario: "zero-DPU host with HostInband",
                    input: (0, false, Some(host_inband)),
                    expect: false,
                },
            ],
            |(dpu_per_host_count, dpus_in_nic_mode, host_inband_dhcp_relay_address)| {
                let mut config = rack_config();
                let machine = Arc::make_mut(config.machines.get_mut("config").unwrap());
                machine.dpu_per_host_count = dpu_per_host_count;
                machine.dpus_in_nic_mode = dpus_in_nic_mode;
                machine.host_inband_dhcp_relay_address = host_inband_dhcp_relay_address;
                machine.missing_host_inband_relay_for_direct_host_dhcp()
            },
        );
    }

    fn persisted_device_fixture() -> PersistedDevice {
        PersistedDevice {
            mat_id: Uuid::new_v4(),
            machine_config_section: "config".to_string(),
            hw_type: HardwareType::GenericAmi,
            bmc_mac_address: MacAddress::new([2, 0, 0, 0, 0, 1]),
            serial: "SER123".to_string(),
            dpus: Vec::new(),
            non_dpu_mac_address: None,
            nvos_mac_addresses: Vec::new(),
            switch_serial_number: None,
            observed_machine_id: None,
            installed_os: OsImage::None,
            tpm_ek_certificate: None,
            tpm_ek_private_key: None,
            hw_mac_addr_pool: None,
            active_host_firmware: None,
            bmc_state: None,
            nvos_admin: None,
        }
    }

    #[test]
    fn persisted_device_portable_bmc_state_round_trip() {
        let mut device = persisted_device_fixture();
        device.bmc_state = Some(serde_json::from_value(serde_json::json!({
            "version": 1,
            "accounts": [{ "id":"1", "username":"renamed", "password":"rotated", "factory_default_password":"default", "role_id":"Administrator" }]
        })).unwrap());
        let json = serde_json::to_value(&device).unwrap();
        let restored: PersistedDevice = serde_json::from_value(json).unwrap();
        assert_eq!(restored.bmc_state, device.bmc_state);
    }
}
