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
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use bmc_mock::injection::{InjectionStore, Rule, RuleId};
use bmc_mock::{HardwareType, RackPlacement, ResourceResetType, TrayPlacement};
use carbide_uuid::rack::RackId;
use chrono::{SecondsFormat, Utc};
use mac_address::MacAddress;
use nmxc_mock::{NmxcInventory, SimComputeNode, SimDomain, SimGpu, SimSwitch};
use nv_redfish::schema::resource::PowerState;
use rms_mock::{PowerOperation, RmsInventory, SimNode, SimNodeKind, SimPowerState};
use tower::Service;
use ufm_mock::{
    EpochId, Generation, InventoryId, InventoryMachine as UfmInventoryMachine, InventoryPort,
    InventoryProvider, InventorySnapshot, MachineId, MatId,
};
use uuid::Uuid;

use crate::device_handle::DeviceHandle;
use crate::device_simulator::{DeviceSimulator, SimulatorLifecycle};
use crate::discovery_info;
use crate::expected_inventory::{ExpectedInventorySummary, ExpectedRecordsResponse};
use crate::rack::RackInstance;
use crate::simulator_registry::SimulatorRegistry;
use crate::status::{DeviceKind, DeviceStatus, DeviceStatusConfig, DevicesStatusResponse};

/// NVLink switch chips per simulated switch tray, matching the two NVSwitch
/// components the tray's Redfish chassis lists.
const NVSWITCHES_PER_TRAY: u32 = 2;

pub fn append(router: Option<Router>, control_state: ControlState) -> Router {
    Router::new()
        .route("/", get(get_machines_ui))
        .route("/machines/status", get(get_machines_status))
        .route("/machines/tenant-networks", get(get_tenant_networks))
        .route("/racks/status", get(get_racks_status))
        .route("/racks/{rack_id}/status", get(get_rack_status))
        .route("/tpm/ca", get(get_tpm_ca))
        .route(
            "/expected-inventory/status",
            get(get_expected_inventory_status),
        )
        .route(
            "/expected-inventory/records",
            get(get_expected_inventory_records),
        )
        .route(
            "/machines/{id}/bmc/injection/rules",
            get(list_bmc_injection_rules).post(upsert_bmc_injection_rule),
        )
        .route(
            "/machines/{id}/bmc/injection/rules/{rule_id}",
            axum::routing::delete(delete_bmc_injection_rule),
        )
        .route("/{*all}", any(process))
        .with_state(ControlRouter {
            inner: router,
            control_state,
        })
}

#[derive(Clone)]
pub struct ControlState {
    simulators: SimulatorRegistry,
    status_config: DeviceStatusConfig,
    inventory_version: Arc<Mutex<InventoryVersion>>,
    rms_snapshot: Arc<Mutex<RmsSnapshot>>,
    nmxc_snapshot: Arc<Mutex<NmxcSnapshot>>,
    expected_inventory: Arc<ExpectedInventorySummary>,
    expected_records: Option<Arc<ExpectedRecordsResponse>>,
}

#[derive(Debug)]
struct InventoryVersion {
    inventory_id: InventoryId,
    epoch_id: EpochId,
    generation: Generation,
    snapshot: Vec<InventoryMachine>,
}

/// The fleet as last reported to the RMS mock, and the fingerprint it
/// was built from.
///
/// Same idea as `InventoryVersion`: rebuild only when the result would
/// differ. An RMS client enriches a fleet one request per device, and
/// building every `SimNode` for every request made that pass quadratic in
/// the fleet size. Everything in a `SimNode` is fixed when the device is
/// built except the two DHCP-assigned addresses, so those are the whole
/// fingerprint. The UFM fingerprint above is not reused because it covers
/// machines only and none of their addresses.
#[derive(Debug, Default)]
struct RmsSnapshot {
    /// `(bmc_ip, host_ip)` per device, in registry order.
    addresses: Vec<(Option<IpAddr>, Option<IpAddr>)>,
    nodes: Arc<[SimNode]>,
}

/// The racks as last reported to the NMX-C mock, and the fingerprint they
/// were built from.
///
/// Same idea as `RmsSnapshot`. Everything in a domain is fixed when its
/// devices are built except the switches' DHCP-assigned NVOS addresses, so
/// those are the whole fingerprint; the RMS fingerprint is not reused because
/// it also changes on BMC addresses, which no domain carries.
#[derive(Debug, Default)]
struct NmxcSnapshot {
    /// The NVOS address per device, in registry order.
    nvos_ips: Vec<Option<Ipv4Addr>>,
    domains: Arc<[SimDomain]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct InventoryMachine {
    mat_id: MatId,
    machine_id: Option<MachineId>,
    hardware_type: Option<HardwareType>,
    infiniband_ports: Vec<InventoryPort>,
}

impl ControlState {
    fn device_by_bmc_mac(&self, bmc_mac: MacAddress) -> eyre::Result<&DeviceHandle> {
        self.simulators
            .find_by_bmc_mac(bmc_mac)
            .map(SimulatorLifecycle::handle)
            .ok_or_else(|| eyre::eyre!("no simulated device has BMC MAC {bmc_mac}"))
    }

    /// Builds the control state over `simulators`, collecting each device's initial
    /// status.
    pub fn new(
        simulators: SimulatorRegistry,
        status_config: DeviceStatusConfig,
        inventory_id: InventoryId,
    ) -> Self {
        let devices = Self::collect_statuses(&simulators, &status_config);
        Self {
            simulators,
            status_config,
            inventory_version: Arc::new(Mutex::new(InventoryVersion {
                inventory_id,
                epoch_id: Utc::now()
                    .to_rfc3339_opts(SecondsFormat::Nanos, true)
                    .into(),
                generation: Generation::INITIAL,
                snapshot: Self::inventory_snapshot(&devices),
            })),
            rms_snapshot: Arc::default(),
            nmxc_snapshot: Arc::default(),
            expected_inventory: Arc::default(),
            expected_records: None,
        }
    }

    /// Publishes the startup expected inventory registration outcome on
    /// `/expected-inventory/status`.
    pub fn with_expected_inventory(mut self, summary: ExpectedInventorySummary) -> Self {
        self.expected_inventory = Arc::new(summary);
        self
    }

    /// Publishes the expected records built from the devices on
    /// `/expected-inventory/records`.
    pub fn with_expected_records(mut self, records: Arc<ExpectedRecordsResponse>) -> Self {
        self.expected_records = Some(records);
        self
    }

    fn devices_status(&self) -> DevicesStatusResponse {
        let mut version = self
            .inventory_version
            .lock()
            .expect("inventory version lock poisoned");
        let devices = Self::collect_statuses(&self.simulators, &self.status_config);
        let snapshot = Self::inventory_snapshot(&devices);
        if snapshot != version.snapshot {
            version.snapshot = snapshot;
            version.generation = version
                .generation
                .checked_next()
                .expect("inventory generation cannot overflow during one process epoch");
        }

        DevicesStatusResponse {
            inventory_id: version.inventory_id.clone(),
            epoch_id: version.epoch_id.clone(),
            generation: version.generation,
            devices,
        }
    }

    fn collect_statuses(
        simulators: &SimulatorRegistry,
        status_config: &DeviceStatusConfig,
    ) -> Vec<DeviceStatus> {
        simulators
            .devices()
            .iter()
            .map(|simulator| simulator.status(status_config))
            .collect()
    }

    fn inventory_snapshot(devices: &[DeviceStatus]) -> Vec<InventoryMachine> {
        let mut machines = devices
            .iter()
            .filter(|device| device.device_kind == DeviceKind::Machine)
            .map(|device| {
                let mut infiniband_ports = device
                    .infiniband_ports
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(|port| InventoryPort {
                        guid: port.guid,
                        state: port.state,
                    })
                    .collect::<Vec<_>>();
                infiniband_ports.sort_by_key(|port| port.guid);
                InventoryMachine {
                    mat_id: device.mat_id.as_str().into(),
                    machine_id: device.machine_id.as_deref().map(MachineId::from),
                    hardware_type: device.hardware_type,
                    infiniband_ports,
                }
            })
            .collect::<Vec<_>>();
        machines.sort_by(|left, right| left.mat_id.cmp(&right.mat_id));
        machines
    }

    fn device(&self, id: &str) -> Option<Arc<InjectionStore>> {
        self.simulators.find_injection_store(id)
    }
}

/// Report simulated hardware to the hosted RMS mock.
///
/// Tray locations come from the rack model's RMS slot and type-specific
/// tray index. Power shelves have no RMS tray location.
///
/// The snapshot handed out is rebuilt only when a device's BMC or host
/// address has changed since the last request (see `RmsSnapshot`); nothing
/// else in it can change, so a cached snapshot is never stale.
impl RmsInventory for ControlState {
    fn nodes(&self) -> Arc<[SimNode]> {
        let mut cached = self
            .rms_snapshot
            .lock()
            .expect("RMS snapshot lock poisoned");
        let devices = self.simulators.devices();
        let unchanged = cached.addresses.len() == devices.len()
            && devices
                .iter()
                .zip(&cached.addresses)
                .all(|(simulator, (bmc_ip, host_ip))| {
                    let handle = simulator.handle();
                    handle.bmc_ip().map(IpAddr::V4) == *bmc_ip
                        && handle.host_ip().map(IpAddr::V4) == *host_ip
                });
        if !unchanged {
            // Each address is read once and used for both the fingerprint
            // and the node, so the two cannot disagree about it.
            let (addresses, nodes): (Vec<_>, Vec<_>) = devices
                .iter()
                .map(|simulator| {
                    let handle = simulator.handle();
                    // machine-a-tron leases IPv4 today; the snapshot and the contract carry IpAddr.
                    let (bmc_ip, host_ip) = (
                        handle.bmc_ip().map(IpAddr::V4),
                        handle.host_ip().map(IpAddr::V4),
                    );
                    ((bmc_ip, host_ip), Self::sim_node(handle, bmc_ip, host_ip))
                })
                .unzip();
            cached.addresses = addresses;
            cached.nodes = nodes.into_iter().flatten().collect();
        }
        Arc::clone(&cached.nodes)
    }

    fn power_state(&self, bmc_mac: MacAddress) -> eyre::Result<SimPowerState> {
        Ok(match self.device_by_bmc_mac(bmc_mac)?.power_state() {
            PowerState::Paused
            | PowerState::Sleeping
            | PowerState::Hibernating
            | PowerState::UnsupportedValue => {
                eyre::bail!("device power state is unavailable");
            }
            PowerState::On => SimPowerState::On,
            PowerState::Off => SimPowerState::Off,
            // For transitional Redfish states, RMS reports the
            // state the transition started from until it completes.
            PowerState::PoweringOn => SimPowerState::Off,
            PowerState::PoweringOff => SimPowerState::On,
        })
    }

    fn set_power(&self, bmc_mac: MacAddress, op: PowerOperation) -> eyre::Result<()> {
        let control = power_control_for(op)?;
        self.device_by_bmc_mac(bmc_mac)?.set_system_power(control)?;
        Ok(())
    }

    fn set_switch_password(
        &self,
        bmc_mac: MacAddress,
        username: &str,
        password: &str,
    ) -> eyre::Result<()> {
        self.device_by_bmc_mac(bmc_mac)?
            .set_nvos_password(username, password)
    }

    fn reset_switch(&self, bmc_mac: MacAddress) -> eyre::Result<()> {
        self.device_by_bmc_mac(bmc_mac)?.reset_nvos()
    }
}

/// The Redfish reset an RMS power operation stands for; RMS documents `RESET`
/// as a power cycle and `OFF` as a graceful shutdown.
fn power_control_for(op: PowerOperation) -> eyre::Result<ResourceResetType> {
    Ok(match op {
        PowerOperation::Unspecified => {
            eyre::bail!("power operation is unspecified");
        }
        PowerOperation::AuxPowerCycle => {
            eyre::bail!("auxiliary power cycle is not supported by the RMS mock");
        }
        PowerOperation::On | PowerOperation::ForceOn => ResourceResetType::On,
        PowerOperation::Off | PowerOperation::GracefulShutdown => {
            ResourceResetType::GracefulShutdown
        }
        PowerOperation::ForceOff => ResourceResetType::ForceOff,
        PowerOperation::Reset => ResourceResetType::PowerCycle,
        PowerOperation::GracefulRestart => ResourceResetType::GracefulRestart,
        PowerOperation::ForceRestart => ResourceResetType::ForceRestart,
    })
}

impl ControlState {
    /// The RMS view of one device, or `None` for a device RMS does not
    /// address.
    fn sim_node(
        handle: &DeviceHandle,
        bmc_ip: Option<IpAddr>,
        host_ip: Option<IpAddr>,
    ) -> Option<SimNode> {
        let kind = match handle.kind() {
            DeviceKind::Machine => SimNodeKind::Compute,
            DeviceKind::Switch => SimNodeKind::Switch,
            DeviceKind::PowerShelf => SimNodeKind::PowerShelf,
            // A DPU is reached through the host that carries it; RMS never
            // addresses one on its own.
            DeviceKind::Dpu => return None,
        };
        let info = handle.host_info();
        let (slot_number, tray_index) = info
            .rack_placement
            .and_then(RackPlacement::rms_location)
            .unzip();
        Some(SimNode {
            kind: Some(kind),
            bmc_mac: Some(info.bmc_mac_address),
            bmc_ip,
            host_mac: info.nvos_mac_addresses.first().copied(),
            host_ip,
            rack_id: None,
            slot_number,
            tray_index,
        })
    }
}

/// Report simulated racks to the hosted NMX-C mock, one NVLink domain each.
///
/// A domain's GPUs come from the same generator that builds the rack's
/// machines' discovery reports, so the fabric GUIDs NMX-C lists are the ones
/// NICo already holds for those machines and its partition monitor can join
/// the two. Racks without NVLink GPUs have no controller and are not
/// reported.
///
/// The snapshot is rebuilt only when a switch's NVOS address has changed
/// since the last request (see `NmxcSnapshot`); nothing else in it can
/// change, so a cached snapshot is never stale.
impl NmxcInventory for ControlState {
    /// One NVLink domain per simulated rack, rebuilt only when a switch NVOS lease
    /// changed since the last snapshot.
    fn domains(&self) -> Arc<[SimDomain]> {
        let mut cached = self
            .nmxc_snapshot
            .lock()
            .expect("NMX-C snapshot lock poisoned");
        let nvos_ips: Vec<Option<Ipv4Addr>> = self
            .simulators
            .devices()
            .iter()
            .map(|simulator| simulator.handle().host_ip())
            .collect();
        if cached.nvos_ips != nvos_ips {
            cached.domains = self
                .simulators
                .racks()
                .filter_map(|(rack, members)| Self::sim_domain(rack, &members))
                .collect();
            cached.nvos_ips = nvos_ips;
        }
        Arc::clone(&cached.domains)
    }
}

impl ControlState {
    /// The NMX-C view of one rack, or `None` for a rack with no NVLink GPUs.
    fn sim_domain(rack: &RackInstance, members: &[&DeviceSimulator]) -> Option<SimDomain> {
        let mut nvos_ips = Vec::new();
        let mut switches = Vec::new();
        let mut compute_nodes = Vec::new();
        for simulator in members {
            let handle = simulator.handle();
            let info = handle.host_info();
            match handle.kind() {
                DeviceKind::Switch => {
                    nvos_ips.extend(handle.host_ip().map(IpAddr::V4));
                    let (slot_number, tray_index) =
                        match info.rack_placement.and_then(RackPlacement::tray) {
                            Some(TrayPlacement::Switch {
                                tray_index,
                                slot_number,
                            }) => (slot_number, u32::from(tray_index)),
                            _ => (0, 0),
                        };
                    switches.push(SimSwitch {
                        chassis_serial: info
                            .switch_serial_number
                            .clone()
                            .unwrap_or_else(|| info.serial.clone()),
                        slot_number,
                        tray_index,
                        num_switches: NVSWITCHES_PER_TRAY,
                    });
                }
                DeviceKind::Machine => {
                    let gpus = discovery_info::nvlink_gpus(info);
                    let Some(platform) = gpus.first().and_then(|gpu| gpu.platform_info.as_ref())
                    else {
                        continue;
                    };
                    compute_nodes.push(SimComputeNode {
                        chassis_serial: platform.chassis_serial.clone(),
                        slot_number: platform.slot_number,
                        tray_index: platform.tray_index,
                        host_id: platform.host_id,
                        gpus: gpus
                            .iter()
                            .filter_map(|gpu| gpu.platform_info.as_ref())
                            .filter_map(|platform| {
                                Some(SimGpu {
                                    uid: parse_fabric_guid(&platform.fabric_guid)?,
                                    module_id: platform.module_id,
                                })
                            })
                            .collect(),
                    });
                }
                DeviceKind::Dpu | DeviceKind::PowerShelf => {}
            }
        }
        if compute_nodes.is_empty() {
            return None;
        }
        Some(SimDomain {
            key: rack.rack_id.to_string(),
            // Deterministic per rack, so the domain survives a machine-a-tron
            // restart the way a real controller's identity does.
            domain_uuid: Uuid::new_v5(&Uuid::NAMESPACE_OID, rack.rack_id.as_str().as_bytes()),
            nvos_ips,
            switches,
            compute_nodes,
        })
    }
}

/// The GUID `discovery_info` formats, parsed the way NICo parses it: `0x` hex
/// or decimal.
fn parse_fabric_guid(fabric_guid: &str) -> Option<u64> {
    match fabric_guid.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => fabric_guid.parse().ok(),
    }
}

// This adapter connects machine-a-tron's live control state to the hosted UFM mock. It lets the
// mock consume the same in-process inventory when `include_local_inventory` is enabled, without
// polling machine-a-tron over HTTP.
impl InventoryProvider for ControlState {
    fn inventory_snapshot(&self) -> InventorySnapshot {
        let status = self.devices_status();
        InventorySnapshot {
            inventory_id: status.inventory_id,
            epoch_id: status.epoch_id,
            generation: status.generation,
            machines: status
                .devices
                .into_iter()
                .filter(|device| device.device_kind == DeviceKind::Machine)
                .map(|device| UfmInventoryMachine {
                    mat_id: MatId::from(device.mat_id),
                    machine_id: device.machine_id.map(MachineId::from),
                    infiniband_ports: device.infiniband_ports.map(|ports| {
                        ports
                            .into_iter()
                            .map(|port| InventoryPort {
                                guid: port.guid,
                                state: port.state,
                            })
                            .collect()
                    }),
                })
                .collect(),
        }
    }
}

#[derive(Clone)]
struct ControlRouter {
    inner: Option<Router>,
    control_state: ControlState,
}

async fn get_machines_status(State(state): State<ControlRouter>) -> Json<DevicesStatusResponse> {
    Json(state.control_state.devices_status())
}

async fn get_tenant_networks(
    State(state): State<ControlRouter>,
) -> Json<Vec<crate::tenant_network::TenantNetworkConfig>> {
    let mut networks: Vec<_> = state
        .control_state
        .simulators
        .devices()
        .iter()
        .flat_map(|simulator| simulator.handle().dpus())
        .filter_map(|dpu| dpu.tenant_network_config())
        .collect();
    networks.sort_by_key(|network| network.dpu_id);
    Json(networks)
}

async fn get_racks_status(State(state): State<ControlRouter>) -> Json<crate::RacksStatusResponse> {
    Json(
        state
            .control_state
            .simulators
            .racks_status(&state.control_state.status_config),
    )
}

async fn get_rack_status(
    State(state): State<ControlRouter>,
    Path(rack_id): Path<String>,
) -> Response {
    state
        .control_state
        .simulators
        .rack_status(&RackId::new(rack_id), &state.control_state.status_config)
        .map(Json)
        .map(IntoResponse::into_response)
        .unwrap_or_else(|| (StatusCode::NOT_FOUND, "rack not found").into_response())
}

async fn get_tpm_ca(State(state): State<ControlRouter>) -> Response {
    match state.control_state.simulators.tpm_ca_certificate() {
        Some(certificate) => (
            [(header::CONTENT_TYPE, "application/pkix-cert")],
            certificate.as_ref().to_vec(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn get_expected_inventory_status(
    State(state): State<ControlRouter>,
) -> Json<ExpectedInventorySummary> {
    Json(state.control_state.expected_inventory.as_ref().clone())
}

async fn get_expected_inventory_records(State(state): State<ControlRouter>) -> Response {
    match &state.control_state.expected_records {
        Some(records) => Json(records.as_ref()).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "expected records are not available",
        )
            .into_response(),
    }
}

async fn get_machines_ui() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}

async fn list_bmc_injection_rules(
    State(state): State<ControlRouter>,
    Path(id): Path<String>,
) -> Response {
    let Some(device) = state.control_state.device(&id) else {
        return device_not_found();
    };
    Json(list_rules(&device)).into_response()
}

async fn upsert_bmc_injection_rule(
    State(state): State<ControlRouter>,
    Path(id): Path<String>,
    Json(rule): Json<Rule>,
) -> Response {
    let Some(device) = state.control_state.device(&id) else {
        return device_not_found();
    };
    device.upsert(rule);
    Json(list_rules(&device)).into_response()
}

async fn delete_bmc_injection_rule(
    State(state): State<ControlRouter>,
    Path((id, rule_id)): Path<(String, String)>,
) -> Response {
    let Some(device) = state.control_state.device(&id) else {
        return device_not_found();
    };
    let rule_id = RuleId::from(rule_id);
    if device.delete(&rule_id) {
        Json(list_rules(&device)).into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            format!("BMC injection rule not found: {rule_id}"),
        )
            .into_response()
    }
}

fn list_rules(device: &InjectionStore) -> Vec<Rule> {
    device
        .list()
        .into_iter()
        .map(|rule| (*rule).clone())
        .collect()
}

fn device_not_found() -> Response {
    (StatusCode::NOT_FOUND, "device not found").into_response()
}

async fn process(State(mut state): State<ControlRouter>, request: Request<Body>) -> Response {
    let Some(inner) = state.inner.as_mut() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    call_inner_router(inner, request).await
}

async fn call_inner_router(router: &mut Router, request: Request<Body>) -> Response {
    let (head, body) = request.into_parts();

    let mut rb = Request::builder()
        .uri(&head.uri)
        .method(&head.method)
        .version(head.version);
    for (key, value) in &head.headers {
        rb = rb.header(key, value);
    }
    let inner_request = rb.body(body).unwrap();

    router.call(inner_request).await.expect("Infallible error")
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode, Version};
    use axum::routing::get;
    use bmc_mock::mac_address_pool::PoolConfig as MacAddressPoolConfig;
    use bmc_mock::{HardwareType, HostMachineInfo, RackInfo, RackType};
    use carbide_uuid::rack::{RackId, RackProfileId};
    use mac_address::MacAddress;
    use nmxc_mock::NmxcInventory;
    use rms_mock::{PowerOperation, RmsInventory, SimPowerState};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::{ControlState, append};
    use crate::device_simulator::DeviceSimulator;
    use crate::dpu_machine::DpuMachineHandle;
    use crate::expected_inventory::{
        DeviceRecord, DpuKey, ExpectedInventorySummary, ExpectedRecordsResponse, MemberIntent,
        NicIntent, RackGroupIntent, RackIntent,
    };
    use crate::rack::{RackMemberRegistration, RackRegistration};
    use crate::simulator_registry::SimulatorRegistry;
    use crate::status::{DeviceKind, DeviceStatusConfig};
    use crate::{DeviceHandle, discovery_info};

    const GB200_RACK: RackInfo = RackInfo {
        rack_type: RackType::WiwynnGb200Nvl72,
    };

    /// Static hardware for a rack member at `position`, distinguished from
    /// other members by the last byte of its BMC MAC.
    fn rack_member_info(hw_type: HardwareType, position: u8, mac_suffix: u8) -> HostMachineInfo {
        let mac = MacAddress::new([2, 0, 0, 0, 0, mac_suffix]);
        let is_switch = matches!(hw_type, HardwareType::NvidiaSwitchNd5200Ld);
        HostMachineInfo {
            hw_type,
            rack_placement: Some(GB200_RACK.placement(position)),
            bmc_mac_address: mac,
            serial: format!("serial-{mac_suffix}"),
            dpus: Vec::new(),
            non_dpu_mac_address: None,
            nvos_mac_addresses: Vec::new(),
            switch_serial_number: is_switch.then(|| format!("MT{mac_suffix}")),
            hw_mac_addr_pool: MacAddressPoolConfig::new(mac, 24).unwrap(),
            delta_psu_power: None,
            initial_host_firmware: None,
            desired_host_firmware: None,
        }
    }

    /// A GB200 rack with one compute tray at position 11 and one switch tray
    /// at position 19.
    fn gb200_rack_registration(
        rack_id: &str,
        tray_section: &str,
        switch_section: &str,
    ) -> RackRegistration {
        partial_rack_registration(
            rack_id,
            vec![
                RackMemberRegistration {
                    placement: GB200_RACK.placement(11),
                    hardware_type: HardwareType::WiwynnGB200Nvl,
                    machine_config_section: tray_section.to_string(),
                },
                RackMemberRegistration {
                    placement: GB200_RACK.placement(19),
                    hardware_type: HardwareType::NvidiaSwitchNd5200Ld,
                    machine_config_section: switch_section.to_string(),
                },
            ],
        )
    }

    /// A GB200 rack registration holding only the listed members.
    fn partial_rack_registration(
        rack_id: &str,
        members: Vec<RackMemberRegistration>,
    ) -> RackRegistration {
        RackRegistration {
            rack_id: RackId::new(rack_id),
            rack_profile_id: RackProfileId::new("test-profile"),
            rack_type: RackType::WiwynnGb200Nvl72,
            version: 1,
            members,
        }
    }

    fn control_state(handles: Vec<DeviceHandle>) -> ControlState {
        ControlState::new(
            SimulatorRegistry::try_from_handles(handles).unwrap(),
            DeviceStatusConfig::new(1266),
            "mat-06:00:00:00:00:00".into(),
        )
    }

    fn rack_control_state(handle: DeviceHandle) -> ControlState {
        rack_control_state_for(vec![handle], vec![rack_registration("rack-001", "test")])
    }

    /// A one-tray GB200 rack registration for `rack_id` whose tray is configured by
    /// `machine_config_section`.
    fn rack_registration(rack_id: &str, machine_config_section: &str) -> RackRegistration {
        partial_rack_registration(
            rack_id,
            vec![RackMemberRegistration {
                placement: RackInfo {
                    rack_type: RackType::WiwynnGb200Nvl72,
                }
                .placement(11),
                hardware_type: HardwareType::WiwynnGB200Nvl,
                machine_config_section: machine_config_section.to_string(),
            }],
        )
    }

    fn rack_control_state_for(
        handles: Vec<DeviceHandle>,
        registrations: Vec<RackRegistration>,
    ) -> ControlState {
        ControlState::new(
            SimulatorRegistry::builder()
                .devices(
                    handles
                        .into_iter()
                        .map(DeviceSimulator::from_handle)
                        .collect(),
                )
                .racks(registrations)
                .build()
                .unwrap(),
            DeviceStatusConfig::new(1266),
            "mat-06:00:00:00:00:00".into(),
        )
    }

    #[tokio::test]
    async fn tenant_networks_route_reads_current_dpu_state() {
        let lower = "fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng";
        let higher = "fm100dsq7h9eabr4qrfh88vipv7il5sbpfgfq6lhb30n36offacbmusfb50";
        let [high_dpu, low_dpu] = [higher, lower].map(|id| {
            let id = id.parse().unwrap();
            let dpu = DpuMachineHandle::for_control_test(Uuid::new_v4(), Some(id));
            dpu.set_control_test_tenant_network(
                crate::tenant_network::TenantNetworkConfig::from_response(
                    id,
                    &rpc::forge::ManagedHostNetworkConfigResponse {
                        is_primary_dpu: true,
                        instance_id: Some("00812118-8c3e-44cb-8dc5-fd9250ddc8f8".parse().unwrap()),
                        tenant_interfaces: vec![rpc::forge::FlatInterfaceConfig::default()],
                        ..Default::default()
                    },
                ),
            );
            dpu
        });
        let inactive = DpuMachineHandle::for_control_test(Uuid::new_v4(), None);
        let router = append(
            None,
            control_state(vec![DeviceHandle::for_control_test(
                vec![high_dpu.clone(), inactive, low_dpu],
                None,
            )]),
        );
        for expected_ids in [vec![lower, higher], vec![lower]] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/machines/tenant-networks")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let networks: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
            let ids: Vec<_> = networks
                .iter()
                .map(|network| network["dpu_id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, expected_ids);
            high_dpu.set_control_test_tenant_network(None);
        }
    }

    #[tokio::test]
    async fn tenant_networks_route_is_available_without_bmc_routes() {
        let response = append(None, control_state(Vec::new()))
            .oneshot(
                Request::builder()
                    .uri("/machines/tenant-networks")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!([])
        );
    }

    #[tokio::test]
    async fn machines_status_does_not_require_bmc_routes() {
        let router = append(None, control_state(Vec::new()));

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/machines/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["inventory_id"], "mat-06:00:00:00:00:00");
        assert!(
            body["epoch_id"]
                .as_str()
                .is_some_and(|value| { chrono::DateTime::parse_from_rfc3339(value).is_ok() })
        );
        assert_eq!(body["generation"], 1);
        assert_eq!(body["machines"], serde_json::json!([]));
    }

    #[test]
    fn rms_inventory_is_shared_until_a_device_changes() {
        let handle = DeviceHandle::for_control_test(Vec::new(), None);
        let state = control_state(vec![handle.clone()]);

        let first = state.nodes();
        let second = state.nodes();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0].bmc_mac,
            Some(MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]))
        );
        assert_eq!(first[0].bmc_ip, None);

        handle.set_control_test_bmc_ip(Some(Ipv4Addr::new(10, 0, 0, 7)));
        let third = state.nodes();
        assert!(!Arc::ptr_eq(&second, &third));
        assert_eq!(third[0].bmc_ip, Some(IpAddr::from([10, 0, 0, 7])));
        assert!(Arc::ptr_eq(&third, &state.nodes()));
    }

    #[test]
    fn gb200_rms_inventory_matches_managed_domain_positions() {
        use model::nvlink_domain::derive_managed_members;
        let units = GB200_RACK.rack_elevation().unwrap().units;
        let members = units
            .iter()
            .map(|unit| RackMemberRegistration {
                placement: GB200_RACK.placement(unit.position),
                hardware_type: unit.hardware_type,
                machine_config_section: format!("unit-{}", unit.position),
            })
            .collect();
        let registration = partial_rack_registration("rack-a", members);
        let group = registration
            .expected_rack_group()
            .unwrap()
            .try_into()
            .unwrap();
        let declared = derive_managed_members(&group).unwrap();
        let mut declared = declared.iter();
        for unit in units {
            let pos = unit.position;
            let info = rack_member_info(unit.hardware_type, pos, pos);
            let (handle, index) = match pos {
                11..=18 => (
                    DeviceHandle::for_control_test_host(info, "compute"),
                    pos - 11,
                ),
                19..=27 => (
                    DeviceHandle::for_control_test_switch(info, "switch", None),
                    pos - 19,
                ),
                28..=37 => (
                    DeviceHandle::for_control_test_host(info, "compute"),
                    pos - 28 + 8,
                ),
                _ => continue,
            };
            let node = ControlState::sim_node(&handle, None, None).unwrap();
            let member = declared.next().unwrap();
            assert_eq!(node.slot_number, Some(member.slot_index), "U{pos}");
            assert_eq!(
                (node.slot_number, node.tray_index),
                (Some(u32::from(pos - 10)), Some(u32::from(index))),
                "U{pos}"
            );
        }
        assert!(declared.next().is_none());
    }

    /// Domains carry the GPUs, compute nodes and switch NVOS addresses that the
    /// rack's devices report through discovery.
    #[test]
    fn nmxc_inventory_reports_one_domain_per_rack_from_discovery() {
        let tray_info = rack_member_info(HardwareType::WiwynnGB200Nvl, 11, 0x11);
        let tray = DeviceHandle::for_control_test_host(tray_info.clone(), "tray-11");
        let switch = DeviceHandle::for_control_test_switch(
            rack_member_info(HardwareType::NvidiaSwitchNd5200Ld, 19, 0x19),
            "switch-19",
            Some(Ipv4Addr::new(10, 0, 0, 5)),
        );
        let state = rack_control_state_for(
            vec![tray, switch.clone()],
            vec![gb200_rack_registration("rack-001", "tray-11", "switch-19")],
        );

        let domains = state.domains();
        let [domain] = &domains[..] else {
            panic!("one rack is one domain: {domains:?}");
        };
        assert_eq!(domain.key, "rack-001");
        assert_eq!(
            domain.domain_uuid,
            Uuid::new_v5(&Uuid::NAMESPACE_OID, b"rack-001")
        );
        assert_eq!(domain.nvos_ips, [IpAddr::from([10, 0, 0, 5])]);

        let [switch_tray] = &domain.switches[..] else {
            panic!("one switch tray: {:?}", domain.switches);
        };
        assert_eq!(switch_tray.chassis_serial, "MT25");
        assert_eq!((switch_tray.slot_number, switch_tray.tray_index), (19, 0));
        assert_eq!(switch_tray.num_switches, 2);

        let [compute] = &domain.compute_nodes[..] else {
            panic!("one compute tray: {:?}", domain.compute_nodes);
        };
        let discovered: Vec<(u64, u32)> = discovery_info::nvlink_gpus(&tray_info)
            .iter()
            .map(|gpu| gpu.platform_info.as_ref().unwrap())
            .map(|platform| {
                (
                    u64::from_str_radix(platform.fabric_guid.trim_start_matches("0x"), 16).unwrap(),
                    platform.module_id,
                )
            })
            .collect();
        let served: Vec<(u64, u32)> = compute
            .gpus
            .iter()
            .map(|gpu| (gpu.uid, gpu.module_id))
            .collect();
        assert_eq!(
            served, discovered,
            "NMX-C serves the GPUs discovery reports"
        );
        assert_eq!(served.len(), 4);
        assert_eq!(compute.chassis_serial, "serial-17");
        assert_eq!(
            (compute.slot_number, compute.tray_index),
            (10, 0),
            "placement comes from the rack elevation, not the platform fallback"
        );

        assert!(Arc::ptr_eq(&domains, &state.domains()));
        switch.set_control_test_nvos_ip(Some(Ipv4Addr::new(10, 0, 0, 6)));
        let rebuilt = state.domains();
        assert!(!Arc::ptr_eq(&domains, &rebuilt));
        assert_eq!(rebuilt[0].nvos_ips, [IpAddr::from([10, 0, 0, 6])]);
    }

    /// A rack whose trays report no NVLink GPUs yields no domain.
    #[test]
    fn nmxc_inventory_skips_racks_without_nvlink_gpus() {
        let handle = DeviceHandle::for_control_test(Vec::new(), None);
        let state = rack_control_state(handle);

        assert!(state.domains().is_empty());
    }

    /// RMS power reads the BMC's own state and is refused by the BMC's own
    /// guard; an auxiliary power cycle is refused before it reaches the BMC.
    #[test]
    fn rms_power_is_the_bmc_power() {
        let handle = DeviceHandle::for_control_test(Vec::new(), None);
        let state = control_state(vec![handle]);
        let mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x02]);

        assert_eq!(state.power_state(mac).unwrap(), SimPowerState::On);
        let refused = state
            .set_power(mac, PowerOperation::On)
            .expect_err("the BMC refuses to power on a machine that is on")
            .to_string();
        assert!(refused.contains("already on"), "{refused}");
        let unsupported = state
            .set_power(mac, PowerOperation::AuxPowerCycle)
            .expect_err("the RMS mock does not support an auxiliary power cycle")
            .to_string();
        assert!(unsupported.contains("not supported"), "{unsupported}");
        assert_eq!(state.power_state(mac).unwrap(), SimPowerState::On);

        let unknown = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x99]);
        assert!(state.power_state(unknown).is_err());
    }

    #[test]
    fn rms_switch_reset_reaches_nvos_and_rejects_other_devices() {
        let switch = DeviceHandle::for_control_test_switch(
            rack_member_info(HardwareType::NvidiaSwitchNd5200Ld, 19, 0x19),
            "switch-19",
            None,
        );
        let host = DeviceHandle::for_control_test(Vec::new(), None);
        let switch_mac = switch.host_info().bmc_mac_address;
        let host_mac = host.host_info().bmc_mac_address;
        let state = control_state(vec![switch.clone(), host]);
        let factory_admin = switch.persisted().nvos_admin.unwrap();
        state
            .set_switch_password(switch_mac, &factory_admin.username, "rotated")
            .unwrap();
        let power_before = state.power_state(switch_mac).unwrap();

        state.reset_switch(switch_mac).unwrap();

        assert_eq!(switch.persisted().nvos_admin, Some(factory_admin));
        assert_eq!(state.power_state(switch_mac).unwrap(), power_before);
        assert!(state.reset_switch(host_mac).is_err());
        assert!(
            state
                .reset_switch(MacAddress::new([2, 0, 0, 0, 0, 0x99]))
                .is_err()
        );
    }

    #[tokio::test]
    async fn expected_inventory_status_reports_registration_summary() {
        let summary = ExpectedInventorySummary {
            registered: 3,
            already_present: 1,
            failed_identifiers: vec!["switch SW1 (02:00:00:00:00:01)".to_string()],
        };
        let router = append(
            None,
            control_state(Vec::new()).with_expected_inventory(summary),
        );

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/expected-inventory/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "registered": 3,
                "already_present": 1,
                "failed_identifiers": ["switch SW1 (02:00:00:00:00:01)"],
            })
        );
    }

    #[tokio::test]
    async fn records_route_serves_served_records() {
        let records = ExpectedRecordsResponse {
            inventory_id: "mat-06:00:00:00:00:00".to_string(),
            register_expected_machines: false,
            carbide_api_url: "https://carbide-api.forge:443".to_string(),
            racks: vec![RackIntent {
                rack_id: "rack-001".to_string(),
                rack_profile_id: "GB200_NVL72R1_C2G4_WIWYNN".to_string(),
                group: RackGroupIntent {
                    rack_group_id: "rack-001".to_string(),
                    topology: "gb200_nvl72r1_c2g4".to_string(),
                    protocol: "NVLINK_V5".to_string(),
                    members: vec![MemberIntent {
                        position: 11,
                        r#type: "Compute".to_string(),
                        manufacturer: "WIWYNN".to_string(),
                        id: "rack-unit-11".to_string(),
                    }],
                },
            }],
            devices: vec![DeviceRecord {
                kind: DeviceKind::Machine,
                hardware_type: "WiwynnGB200Nvl".to_string(),
                bmc_mac: "02:00:00:00:00:01".to_string(),
                serial: "HOST1".to_string(),
                rack_id: Some("rack-001".to_string()),
                dpu_policy: None,
                dpf_enabled: true,
                interfaces: vec![NicIntent {
                    mac_address: "02:00:00:00:00:11".to_string(),
                    primary: true,
                }],
                nvos_macs: Vec::new(),
            }],
            dpus: vec![DpuKey {
                bmc_mac: "02:00:00:00:00:21".to_string(),
                serial: "DPU1".to_string(),
                parent_bmc_mac: "02:00:00:00:00:01".to_string(),
            }],
        };
        let request = || {
            Request::builder()
                .uri("/expected-inventory/records")
                .body(Body::empty())
                .unwrap()
        };

        let response = append(None, control_state(Vec::new()))
            .oneshot(request())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let response = append(
            None,
            control_state(Vec::new()).with_expected_records(Arc::new(records.clone())),
        )
        .oneshot(request())
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["registerExpectedMachines"], false);
        assert_eq!(body["devices"][0]["kind"], "machine");
        assert_eq!(body["dpus"][0]["parentBmcMac"], "02:00:00:00:00:01");
        assert_eq!(body["racks"][0]["group"]["members"][0]["type"], "Compute");
        assert_eq!(body["racks"][0]["group"]["members"][0]["position"], 11);
        assert_eq!(
            serde_json::from_value::<ExpectedRecordsResponse>(body).unwrap(),
            records
        );
    }

    #[tokio::test]
    async fn machines_ui_returns_html() {
        let router = append(
            Some(Router::new().route("/redfish/v1", get(|| async { "bmc" }))),
            control_state(Vec::new()),
        );

        let response = router
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("machine-a-tron machines"));
    }

    #[tokio::test]
    async fn machines_status_reports_each_bmc_console_endpoint() {
        let first = DeviceHandle::for_control_test(Vec::new(), Some(16_020))
            .with_control_test_ssh_endpoint(22_020);
        let second = DeviceHandle::for_control_test(Vec::new(), Some(16_021));
        let without_ipmi = DeviceHandle::for_control_test(Vec::new(), None);
        let router = append(None, control_state(vec![first, second, without_ipmi]));

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/machines/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let machines = status["machines"].as_array().unwrap();

        for machine in machines {
            assert!(machine.get("api_state").is_none());
            assert!(machine.get("power_state").is_some());
        }

        assert_eq!(machines[0]["bmc"]["ipmi"]["reachable_port"], 16_020);
        assert_eq!(machines[0]["bmc"]["ipmi"]["listen_port"], 16_020);
        assert_eq!(machines[0]["bmc"]["ssh"]["reachable_port"], 22_020);
        assert_eq!(machines[0]["bmc"]["ssh"]["listen_port"], 22_020);
        assert_eq!(machines[1]["bmc"]["ipmi"]["reachable_port"], 16_021);
        assert_eq!(machines[1]["bmc"]["ipmi"]["listen_port"], 16_021);
        assert!(machines[1]["bmc"].get("ssh").is_none());
        assert!(machines[2]["bmc"].get("ipmi").is_none());
        assert!(machines[2]["bmc"].get("ssh").is_none());
    }

    #[tokio::test]
    async fn rack_status_projects_devices_from_machines_status() {
        let handle = DeviceHandle::for_control_test(Vec::new(), None);
        let mat_id = handle.mat_id().to_string();
        let router = append(None, rack_control_state(handle));

        let machines_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/machines/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let machines_body = to_bytes(machines_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let machines: serde_json::Value = serde_json::from_slice(&machines_body).unwrap();

        let rack_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/racks/rack-001/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rack_response.status(), StatusCode::OK);
        let rack_body = to_bytes(rack_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let rack: serde_json::Value = serde_json::from_slice(&rack_body).unwrap();

        assert_eq!(machines["machines"].as_array().unwrap().len(), 1);
        assert_eq!(machines["machines"][0]["mat_id"], mat_id);
        assert_eq!(rack["rack_id"], "rack-001");
        assert_eq!(rack["rack_type"], "wiwynn_gb200_nvl72");
        assert_eq!(rack["members"].as_array().unwrap().len(), 1);
        assert_eq!(rack["members"][0]["mat_id"], mat_id);
        assert_eq!(rack["members"][0]["position"], 11);

        let racks_response = router
            .oneshot(
                Request::builder()
                    .uri("/racks/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let racks_body = to_bytes(racks_response.into_body(), usize::MAX)
            .await
            .unwrap();
        let racks: serde_json::Value = serde_json::from_slice(&racks_body).unwrap();
        assert_eq!(racks["racks"][0], rack);
    }

    #[tokio::test]
    async fn rack_status_requires_known_rack() {
        let router = append(None, control_state(Vec::new()));

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/racks/unknown/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"rack not found");
    }

    #[tokio::test]
    async fn rack_status_is_isolated_by_rack_id() {
        let first = DeviceHandle::for_control_test_in_section("rack-one");
        let second = DeviceHandle::for_control_test_in_section("rack-two");
        let first_id = first.mat_id().to_string();
        let second_id = second.mat_id().to_string();
        let router = append(
            None,
            rack_control_state_for(
                vec![first, second],
                vec![
                    rack_registration("rack-001", "rack-one"),
                    rack_registration("rack-002", "rack-two"),
                ],
            ),
        );

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/racks/rack-001/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let rack: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(rack["members"].as_array().unwrap().len(), 1);
        assert_eq!(rack["members"][0]["mat_id"], first_id);
        assert_ne!(rack["members"][0]["mat_id"], second_id);
    }

    #[tokio::test]
    async fn bmc_injection_rules_require_known_device() {
        let router = append(None, control_state(Vec::new()));

        let get_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/machines/unknown/bmc/injection/rules")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_response.status(), StatusCode::NOT_FOUND);

        let body = to_bytes(get_response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(&body[..], b"device not found");

        let post_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/machines/unknown/bmc/injection/rules")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"id":"test","selector":{"Path":{"method":"GET","glob":"/**"}},"action":{"Status":503}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_response.status(), StatusCode::NOT_FOUND);

        let delete_response = router
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/machines/unknown/bmc/injection/rules/test")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(delete_response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn bmc_injection_rules_accept_dpu_id() {
        let dpu_id = Uuid::new_v4();
        let observed_dpu_id = "fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng"
            .parse()
            .unwrap();
        let dpu = DpuMachineHandle::for_control_test(dpu_id, Some(observed_dpu_id));
        let host = DeviceHandle::for_control_test(vec![dpu], None);
        let router = append(None, control_state(vec![host.clone()]));

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/machines/{dpu_id}/bmc/injection/rules"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"id":"dpu-test","selector":{"Path":{"method":"GET","glob":"/**"}},"action":{"Status":503}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("dpu-test"));

        let response = router
            .oneshot(
                Request::builder()
                    .uri(format!("/machines/{observed_dpu_id}/bmc/injection/rules"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("dpu-test"));
        assert!(host.bmc_injection_store().list().is_empty());
    }

    #[tokio::test]
    async fn unmatched_paths_forward_to_inner_router() {
        let router = append(
            Some(Router::new().route("/redfish/v1", get(|| async { "bmc" }))),
            control_state(Vec::new()),
        );

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/redfish/v1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], b"bmc");
    }

    #[tokio::test]
    async fn authority_misses_preserve_http_version_through_control_router() {
        let inner = bmc_mock::combined_router(Arc::new(tokio::sync::RwLock::new(
            std::collections::HashMap::new(),
        )));
        let router = append(Some(inner), control_state(Vec::new()));
        for (version, expected) in [(Version::HTTP_11, Some("close")), (Version::HTTP_2, None)] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/redfish/v1")
                        .header("host", "172.20.0.20")
                        .version(version)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{version:?}");
            assert_eq!(
                response
                    .headers()
                    .get("connection")
                    .map(|v| v.to_str().unwrap()),
                expected,
                "{version:?}"
            );
        }
    }

    #[tokio::test]
    async fn unmatched_paths_return_not_found_without_inner_router() {
        let router = append(None, control_state(Vec::new()));

        let response = router
            .oneshot(
                Request::builder()
                    .uri("/redfish/v1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
}
