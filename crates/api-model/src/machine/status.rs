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

use carbide_libmlx_model::device::info::MlxDeviceInfo;
use carbide_uuid::machine::DpuMachineId;
use chrono::{DateTime, Utc};
use mac_address::MacAddress;
use serde::{Deserialize, Serialize};

use crate::bmc_info::BmcInfo;
use crate::hardware_info::{HardwareInfo, MachineInventory, MachineNvLinkInfo};
use crate::instance::status::extension_service::InstanceExtensionServiceStatusObservationByType;
use crate::machine::infiniband::MachineInfinibandStatusObservation;
use crate::machine::nvlink::MachineNvLinkStatusObservation;
use crate::machine::spx::MachineSpxStatusObservation;
use crate::machine::spx_multiplane::MachineSpxMultiplaneStatus;
use crate::machine::{FailureDetails, MachineInterfaceSnapshot, MachineLastRebootRequested};
use crate::machine_boot_interface::BootInterfaceStatusObservation;
use crate::power_manager::PowerOptions;
use crate::sku::SkuStatus;

/// System-observed state for a machine.
///
/// Corresponds to `MachineStatus` in the protobuf.
#[derive(Debug, Clone)]
pub struct MachineStatus {
    /// Last confirmed per-card firmware and outstanding restoration work.
    pub nic_firmware_baseline: Option<super::nic_firmware::NicFirmwareBaseline>,
    /// Last hardware command recorded by Core; an unsettled command excludes NIC updates.
    pub hardware_dispatch: Option<crate::hardware_dispatch::HardwareDispatch>,
    pub interfaces: Vec<MachineInterfaceSnapshot>,
    /// Latest persisted convergence status for the desired boot interface.
    pub boot_interface_status_observation: Option<BootInterfaceStatusObservation>,
    pub hardware_info: Option<HardwareInfo>,
    pub bmc_info: BmcInfo,
    pub last_reboot_time: Option<DateTime<Utc>>,
    pub last_cleanup_time: Option<DateTime<Utc>>,
    pub last_discovery_time: Option<DateTime<Utc>>,
    pub last_scout_contact_time: Option<DateTime<Utc>>,
    pub last_scout_observed_version: Option<String>,
    pub failure_details: FailureDetails,
    pub inventory: Option<MachineInventory>,
    pub last_reboot_requested: Option<MachineLastRebootRequested>,
    pub hw_sku: Option<SkuStatus>,
    pub hw_sku_device_type: Option<String>,
    pub update_complete: bool,
    pub nvlink_info: Option<MachineNvLinkInfo>,
    pub infiniband_status_observation: Option<MachineInfinibandStatusObservation>,
    pub nvlink_status_observation: Option<MachineNvLinkStatusObservation>,
    pub spx_status_observation: Option<MachineSpxStatusObservation>,
    /// Latest per-interface maintenance readback for each DPU machine.
    pub spx_multiplane_status: Option<MachineSpxMultiplaneStatus>,
    /// Latest successful unfiltered Scout MLX report, or `None` before one is stored.
    pub mlx_device_observation: Option<MlxDeviceObservation>,
    pub extension_service_status_observations: InstanceExtensionServiceStatusObservationByType,
    pub slot_number: Option<i32>,
    pub tray_index: Option<i32>,
    /// Power management state for this machine (hosts only; absent for DPUs).
    pub power_options: Option<PowerOptions>,
}

/// `MlxDeviceObservation` retains the devices from an unfiltered Scout MLX report.
/// Device facts can be incomplete; presence alone does not make a device eligible
/// for firmware updates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MlxDeviceObservation {
    /// Time Scout generated the report, not the time Core received it.
    pub observed_at: DateTime<Utc>,
    /// Database time taken while the write that accepted this report ran,
    /// somewhere between that write's start and its commit. Writers leave it
    /// `None`; `update_mlx_device_observation` sets it, including when Scout
    /// re-sends a report with the same `observed_at`. Older stored reports omit
    /// it. Reception after an action does not prove collection after it.
    #[serde(default)]
    pub received_at: Option<DateTime<Utc>>,
    /// All reported devices, including entries with unavailable optional facts.
    pub devices: Vec<MlxDeviceInfo>,
}

/// `managed_dpu_machine_ids` returns the DPUs associated with a device's base MAC.
/// Empty means unknown ownership, not a SuperNIC. Matches are distinct and
/// ordered by machine ID.
/// Callers supply this host's non-BMC interfaces. Missing, zero, and multicast
/// base MACs do not match any interface.
pub fn managed_dpu_machine_ids(
    base_mac: Option<MacAddress>,
    interfaces: &[MachineInterfaceSnapshot],
) -> Vec<DpuMachineId> {
    let mac = base_mac.filter(valid_mac);
    // Site exploration records the host PF MAC, normally from Redfish's
    // `base_mac`. A fallback MAC may differ. Preserve conflicting associations;
    // neither an association nor an old report proves what is installed now.
    interfaces
        .iter()
        .filter(|interface| Some(interface.mac_address) == mac)
        .filter_map(|interface| interface.attached_dpu_machine_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn valid_mac(mac: &MacAddress) -> bool {
    let bytes = mac.bytes();
    bytes != [0; 6] && bytes[0] & 1 == 0
}
