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

use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::get;
use nv_redfish_server_core::AdditionalProperties;

use super::schema::chassis::{Chassis, ChassisRequired, ChassisType};
use super::schema::resource::Uuid;
use crate::bmc_state::BmcState;
use crate::json::JsonExt;
use crate::redfish::ModelExt;
use crate::{Callbacks, http, redfish};

pub(crate) fn resource<'a>(chassis_id: &'a str) -> redfish::Resource<'a> {
    let odata_id = format!("{}/{chassis_id}", collection().odata_id);
    redfish::Resource {
        odata_id: Cow::Owned(odata_id),
        odata_type: Cow::Borrowed(redfish::schema::chassis::Chassis::ODATA_TYPE),
        id: Cow::Borrowed(chassis_id),
        name: Cow::Borrowed("Chassis"),
    }
}

pub(super) fn collection() -> redfish::Collection<'static> {
    redfish::Collection {
        odata_id: Cow::Borrowed("/redfish/v1/Chassis"),
        odata_type: Cow::Borrowed("#ChassisCollection.ChassisCollection"),
        name: Cow::Borrowed("Chassis Collection"),
    }
}

pub(crate) fn add_routes<C: Callbacks>(r: Router<BmcState<C>>) -> Router<BmcState<C>> {
    const CHASSIS_ID: &str = "{chassis_id}";
    const NET_ADAPTER_ID: &str = "{network_adapter_id}";
    const NET_FUNC_ID: &str = "{function_id}";
    const PCIE_DEVICE_ID: &str = "{pcie_device_id}";
    const SENSOR_ID: &str = "{sensor_id}";
    const POWER_SUPPLY_ID: &str = "{power_supply_id}";
    const LEAK_DETECTOR_ID: &str = "{leak_detector_id}";
    const DRIVE_ID: &str = "{drive_id}";
    r.route(&collection().odata_id, get(get_chassis_collection::<C>))
        .route(&resource(CHASSIS_ID).odata_id, get(get_chassis::<C>))
        .route(
            &redfish::network_adapter::chassis_collection(CHASSIS_ID).odata_id,
            get(get_chassis_network_adapters::<C>),
        )
        .route(
            &redfish::network_adapter::chassis_resource(CHASSIS_ID, NET_ADAPTER_ID).odata_id,
            get(get_chassis_network_adapter::<C>),
        )
        .route(
            &redfish::network_device_function::chassis_collection(CHASSIS_ID, NET_ADAPTER_ID)
                .odata_id,
            get(get_chassis_network_adapters_network_device_functions_list::<C>),
        )
        .route(
            &redfish::network_device_function::chassis_resource(
                CHASSIS_ID,
                NET_ADAPTER_ID,
                NET_FUNC_ID,
            )
            .odata_id,
            get(get_chassis_network_adapters_network_device_function::<C>),
        )
        .route(
            &redfish::pcie_device::chassis_collection(CHASSIS_ID).odata_id,
            get(get_chassis_pcie_devices::<C>),
        )
        .route(
            &redfish::pcie_device::chassis_resource(CHASSIS_ID, PCIE_DEVICE_ID).odata_id,
            get(get_pcie_device::<C>),
        )
        .route(
            &redfish::sensor::chassis_collection(CHASSIS_ID).odata_id,
            get(get_chassis_sensors::<C>),
        )
        .route(
            &redfish::sensor::chassis_resource(CHASSIS_ID, SENSOR_ID).odata_id,
            get(get_chassis_sensor::<C>),
        )
        .route(
            &redfish::assembly::chassis_resource(CHASSIS_ID).odata_id,
            get(get_chassis_assembly::<C>),
        )
        .route(
            &redfish::power_subsystem::resource(CHASSIS_ID).odata_id,
            get(get_chassis_power_subsystem::<C>),
        )
        .route(
            &redfish::power_supply::collection(CHASSIS_ID).odata_id,
            get(get_chassis_power_supply_collection::<C>),
        )
        .route(
            &redfish::power_supply::resource(CHASSIS_ID, POWER_SUPPLY_ID).odata_id,
            get(get_chassis_power_supply::<C>),
        )
        .route(
            &redfish::thermal_subsystem::resource(CHASSIS_ID).odata_id,
            get(get_chassis_thermal_subsystem::<C>),
        )
        .route(
            &redfish::thermal_subsystem::leak_detection_resource(CHASSIS_ID).odata_id,
            get(get_chassis_leak_detection::<C>),
        )
        .route(
            &redfish::leak_detector::collection(CHASSIS_ID).odata_id,
            get(get_chassis_leak_detector_collection::<C>),
        )
        .route(
            &redfish::leak_detector::resource(CHASSIS_ID, LEAK_DETECTOR_ID).odata_id,
            get(get_chassis_leak_detector::<C>),
        )
        .route(
            &redfish::drive::chassis_collection(CHASSIS_ID).odata_id,
            get(get_chassis_drive_collection::<C>),
        )
        .route(
            &redfish::drive::chassis_resource(CHASSIS_ID, DRIVE_ID).odata_id,
            get(get_chassis_drive::<C>),
        )
}

pub(crate) struct SingleChassisConfig {
    pub(crate) id: Cow<'static, str>,
    pub(crate) serial_number: Option<Cow<'static, str>>,
    /// Identity of the device the chassis holds, which for a GPU module is the
    /// GPU's own UUID.
    pub(crate) uuid: Option<Uuid>,
    pub(crate) manufacturer: Option<Cow<'static, str>>,
    pub(crate) model: Option<Cow<'static, str>>,
    pub(crate) part_number: Option<Cow<'static, str>>,
    pub(crate) sku: Option<Cow<'static, str>>,
    pub(crate) network_adapters: Option<Vec<redfish::network_adapter::NetworkAdapter>>,
    pub(crate) pcie_devices: Option<Vec<redfish::pcie_device::PCIeDevice>>,
    pub(crate) sensors: Option<Vec<redfish::sensor::Sensor>>,
    pub(crate) leak_detectors: Option<Vec<redfish::leak_detector::LeakDetector>>,
    pub(crate) drives: Option<Vec<redfish::drive::Drive>>,
    pub(crate) chassis_type: ChassisType,
    pub(crate) assembly: Option<serde_json::Value>,
    pub(crate) power_supplies: Option<Vec<redfish::power_supply::PowerSupply>>,
    pub(crate) oem: Option<AdditionalProperties>,
    /// Whether the chassis serves the NVIDIA `AuxPowerReset` AC power cycle action.
    pub(crate) aux_power_reset: bool,
}

impl SingleChassisConfig {
    // To use with ..SingleChassisConfig::defaults() to fill config
    // with defaults.
    pub(crate) fn defaults() -> SingleChassisConfig {
        Self {
            id: "".into(),
            chassis_type: ChassisType::Other,
            serial_number: None,
            uuid: None,
            manufacturer: None,
            model: None,
            part_number: None,
            sku: None,
            network_adapters: None,
            pcie_devices: None,
            sensors: None,
            leak_detectors: None,
            drives: None,
            assembly: None,
            power_supplies: None,
            oem: None,
            aux_power_reset: false,
        }
    }
}

pub(crate) struct ChassisConfig {
    pub(crate) chassis: Vec<SingleChassisConfig>,
}

pub(crate) struct ChassisState {
    chassis: Vec<SingleChassisState>,
}

impl ChassisState {
    pub(crate) fn from_config(config: ChassisConfig) -> Self {
        let chassis = config
            .chassis
            .into_iter()
            .map(SingleChassisState::new)
            .collect();
        Self { chassis }
    }

    pub(crate) fn find(&self, chassis_id: &str) -> Option<&SingleChassisState> {
        self.chassis
            .iter()
            .find(|c| c.config.id.as_ref() == chassis_id)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &SingleChassisState> {
        self.chassis.iter()
    }
}

pub(crate) struct SingleChassisState {
    pub(crate) config: SingleChassisConfig,
}

impl SingleChassisState {
    fn new(config: SingleChassisConfig) -> Self {
        Self { config }
    }

    pub(crate) fn pcie_devices_resources(&self) -> Vec<redfish::Resource<'static>> {
        self.config
            .pcie_devices
            .iter()
            .flat_map(|v| v.iter())
            .map(|dev| redfish::pcie_device::chassis_resource(&self.config.id, &dev.id))
            .collect::<Vec<_>>()
    }

    fn find_network_adapter(&self, id: &str) -> Option<&redfish::network_adapter::NetworkAdapter> {
        self.config
            .network_adapters
            .as_ref()
            .and_then(|adapters| adapters.iter().find(|na| na.id == id))
    }

    fn find_pcie_device(&self, id: &str) -> Option<&redfish::pcie_device::PCIeDevice> {
        self.config
            .pcie_devices
            .as_ref()
            .and_then(|devs| devs.iter().find(|v| v.id == id))
    }

    fn find_sensor(&self, id: &str) -> Option<&redfish::sensor::Sensor> {
        self.config
            .sensors
            .as_ref()
            .and_then(|sensors| sensors.iter().find(|sensor| sensor.id.as_ref() == id))
    }

    fn find_power_supply(&self, id: &str) -> Option<&redfish::power_supply::PowerSupply> {
        self.config
            .power_supplies
            .as_ref()
            .and_then(|v| v.iter().find(|v| v.id == id))
    }

    fn leak_detectors(&self) -> Vec<redfish::leak_detector::LeakDetector> {
        self.config.leak_detectors.clone().unwrap_or_default()
    }

    fn find_drive(&self, id: &str) -> Option<&redfish::drive::Drive> {
        self.config
            .drives
            .as_ref()
            .and_then(|drives| drives.iter().find(|drive| drive.id == id))
    }

    fn find_leak_detector(&self, id: &str) -> Option<&redfish::leak_detector::LeakDetector> {
        self.config
            .leak_detectors
            .as_ref()
            .and_then(|leak_detectors| {
                leak_detectors
                    .iter()
                    .find(|detector| detector.id.as_ref() == id)
            })
    }
}

async fn get_chassis_collection<C: Callbacks>(State(state): State<BmcState<C>>) -> Response {
    let members = state
        .chassis_state
        .chassis
        .iter()
        .map(|chassis| resource(&chassis.config.id).entity_ref())
        .collect::<Vec<_>>();
    collection().with_members(&members).into_ok_response()
}

async fn get_chassis<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    let Some(chassis_state) = state.chassis_state.find(&chassis_id) else {
        return http::not_found();
    };
    let config = &chassis_state.config;
    let pcie_devices = config
        .pcie_devices
        .is_some()
        .then_some(redfish::pcie_device::chassis_collection(&chassis_id));

    let network_adapters = config
        .network_adapters
        .is_some()
        .then_some(redfish::network_adapter::chassis_collection(&chassis_id));

    let sensors = config
        .sensors
        .is_some()
        .then_some(redfish::sensor::chassis_collection(&chassis_id));

    let assembly = config
        .assembly
        .is_some()
        .then_some(redfish::assembly::chassis_resource(&chassis_id));

    let power_subsystem = config
        .power_supplies
        .is_some()
        .then_some(redfish::power_subsystem::resource(&chassis_id));

    let thermal_subsystem = config
        .leak_detectors
        .is_some()
        .then_some(redfish::thermal_subsystem::resource(&chassis_id));

    let drives = config
        .drives
        .is_some()
        .then_some(redfish::drive::chassis_collection(&chassis_id));

    let resource = resource(&chassis_id);
    let model = Chassis {
        serial_number: config.serial_number.as_ref().map(|v| Some(v.to_string())),
        manufacturer: config.manufacturer.as_ref().map(|v| Some(v.to_string())),
        part_number: config.part_number.as_ref().map(|v| Some(v.to_string())),
        sku: config.sku.as_ref().map(|v| Some(v.to_string())),
        model: config.model.as_ref().map(|v| Some(v.to_string())),
        uuid: config.uuid.map(Some),
        assembly: assembly.map(|v| v.odata_id.into_owned().into()),
        pcie_devices: pcie_devices.map(|v| v.odata_id.into_owned().into()),
        network_adapters: network_adapters.map(|v| v.odata_id.into_owned().into()),
        sensors: sensors.map(|v| v.odata_id.into_owned().into()),
        power_subsystem: power_subsystem.map(|v| v.odata_id.into_owned().into()),
        thermal_subsystem: thermal_subsystem.map(|v| v.odata_id.into_owned().into()),
        drives: drives.map(|v| v.odata_id.into_owned().into()),
        oem: config
            .oem
            .as_ref()
            .map(|v| redfish::resource::oem(v.clone())),
        ..Chassis::new(ChassisRequired {
            odata_id: resource.odata_id.into_owned(),
            id: resource.id.into_owned(),
            name: resource.name.into_owned(),
            chassis_type: config.chassis_type,
        })
    };
    let mut document = model.into_json();
    if config.aux_power_reset {
        document = document.patch(redfish::oem::nvidia::chassis::aux_power_reset_action(
            &chassis_id,
        ));
    }
    document.into_ok_response()
}

async fn get_chassis_network_adapters<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.config.network_adapters.as_ref())
        .map(|network_adapters| {
            network_adapters
                .iter()
                .map(|na| {
                    redfish::network_adapter::chassis_resource(&chassis_id, &na.id).entity_ref()
                })
                .collect::<Vec<_>>()
        })
        .map(|members| {
            redfish::network_adapter::chassis_collection(&chassis_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_network_adapter<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((chassis_id, network_adapter_id)): Path<(String, String)>,
) -> Response {
    let Some(chassis_state) = state.chassis_state.find(&chassis_id) else {
        return http::not_found();
    };
    chassis_state
        .find_network_adapter(&network_adapter_id)
        .map(|eth| eth.to_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_network_adapters_network_device_functions_list<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((chassis_id, network_adapter_id)): Path<(String, String)>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.find_network_adapter(&network_adapter_id))
        .map(|network_adapter| {
            let members = network_adapter
                .functions
                .iter()
                .map(|f| {
                    redfish::network_device_function::chassis_resource(
                        &chassis_id,
                        &network_adapter_id,
                        &f.id,
                    )
                    .entity_ref()
                })
                .collect::<Vec<_>>();
            redfish::network_device_function::chassis_collection(&chassis_id, &network_adapter_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_network_adapters_network_device_function<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((chassis_id, network_adapter_id, function_id)): Path<(String, String, String)>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.find_network_adapter(&network_adapter_id))
        .and_then(|network_adapter| network_adapter.find_function(&function_id))
        .map(|function| function.to_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_pcie_device<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((chassis_id, pcie_device_id)): Path<(String, String)>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.find_pcie_device(&pcie_device_id))
        .map(|pcie_device| pcie_device.to_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_pcie_devices<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.config.pcie_devices.as_ref())
        .map(|pcie_devices| {
            pcie_devices
                .iter()
                .map(|v| redfish::pcie_device::chassis_resource(&chassis_id, &v.id).entity_ref())
                .collect::<Vec<_>>()
        })
        .map(|members| {
            redfish::pcie_device::chassis_collection(&chassis_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_sensors<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.config.sensors.as_ref())
        .map(|sensors| {
            sensors
                .iter()
                .map(|sensor| {
                    redfish::sensor::chassis_resource(&chassis_id, &sensor.id).entity_ref()
                })
                .collect::<Vec<_>>()
        })
        .map(|members| {
            redfish::sensor::chassis_collection(&chassis_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_sensor<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((chassis_id, sensor_id)): Path<(String, String)>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.find_sensor(&sensor_id))
        .map(|sensor| sensor.to_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_drive_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.config.drives.as_ref())
        .map(|drives| {
            drives
                .iter()
                .map(|drive| redfish::drive::chassis_resource(&chassis_id, &drive.id).entity_ref())
                .collect::<Vec<_>>()
        })
        .map(|members| {
            redfish::drive::chassis_collection(&chassis_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_drive<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((chassis_id, drive_id)): Path<(String, String)>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.find_drive(&drive_id))
        .map(|drive| drive.to_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_assembly<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.config.assembly.clone())
        .map(|assembly| assembly.into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_power_subsystem<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| {
            chassis_state.config.power_supplies.as_ref().map(|_| {
                redfish::power_subsystem::builder(&redfish::power_subsystem::resource(&chassis_id))
                    .power_supplies(
                        redfish::power_supply::collection(&chassis_id)
                            .odata_id
                            .as_ref(),
                    )
                    .into_json()
            })
        })
        .map(|power_subsystem| power_subsystem.into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_power_supply_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.config.power_supplies.as_ref())
        .map(|power_supplies| {
            power_supplies
                .iter()
                .map(|ps| redfish::power_supply::resource(&chassis_id, &ps.id).entity_ref())
                .collect::<Vec<_>>()
        })
        .map(|members| {
            redfish::power_supply::collection(&chassis_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_power_supply<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((chassis_id, power_supply_id)): Path<(String, String)>,
) -> Response {
    let Some(chassis_state) = state.chassis_state.find(&chassis_id) else {
        return http::not_found();
    };
    chassis_state
        .find_power_supply(&power_supply_id)
        .map(|v| v.to_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_thermal_subsystem<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .map(|_| {
            redfish::thermal_subsystem::builder(&redfish::thermal_subsystem::resource(&chassis_id))
                .leak_detection(
                    redfish::thermal_subsystem::leak_detection_resource(&chassis_id)
                        .odata_id
                        .as_ref(),
                )
                .into_json()
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_leak_detection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .map(|_| {
            redfish::thermal_subsystem::leak_detection_builder(
                &redfish::thermal_subsystem::leak_detection_resource(&chassis_id),
            )
            .leak_detectors(
                redfish::leak_detector::collection(&chassis_id)
                    .odata_id
                    .as_ref(),
            )
            .into_json()
            .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_leak_detector_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(chassis_id): Path<String>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .map(SingleChassisState::leak_detectors)
        .map(|leak_detectors| {
            leak_detectors
                .iter()
                .map(|detector| {
                    redfish::leak_detector::resource(&chassis_id, &detector.id).entity_ref()
                })
                .collect::<Vec<_>>()
        })
        .map(|members| {
            redfish::leak_detector::collection(&chassis_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_chassis_leak_detector<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((chassis_id, leak_detector_id)): Path<(String, String)>,
) -> Response {
    state
        .chassis_state
        .find(&chassis_id)
        .and_then(|chassis_state| chassis_state.find_leak_detector(&leak_detector_id))
        .map(|detector| detector.to_json(&chassis_id).into_ok_response())
        .unwrap_or_else(http::not_found)
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use carbide_axum_utils::injection::{Action, Rule, Selector};
    use serde_json::json;
    use tower::ServiceExt;

    use crate::test_support::{TestBmcConfig, TestCallbacks, create_test_bmc, host_info};
    use crate::{BmcState, HardwareType, MachineRouterOptions};

    const GROUP_0_BAY_0: &str =
        "/redfish/v1/Chassis/NVMeSSD.0.Group.0.StorageBackplane/Drives/Disk.Bay.0";
    const GROUP_1_BAY_0: &str =
        "/redfish/v1/Chassis/NVMeSSD.0.Group.1.StorageBackplane/Drives/Disk.Bay.0";

    fn backplane_bmc() -> (Router, BmcState<TestCallbacks>) {
        create_test_bmc(
            &host_info(HardwareType::GenericSupermicro),
            TestBmcConfig::default(),
            String::new(),
            false,
            MachineRouterOptions::default(),
        )
    }

    async fn get_json(router: &Router, path: &str) -> serde_json::Value {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    async fn get_status(router: &Router, path: &str) -> StatusCode {
        router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn backplane_chassis_names_the_drives_it_holds() {
        let (router, _) = backplane_bmc();
        let backplane = "/redfish/v1/Chassis/NVMeSSD.0.Group.0.StorageBackplane";
        let chassis = get_json(&router, backplane).await;
        assert_eq!(chassis["ChassisType"], "StorageEnclosure");
        assert_eq!(
            chassis["Drives"]["@odata.id"],
            format!("{backplane}/Drives")
        );

        let collection = get_json(&router, &format!("{backplane}/Drives")).await;
        assert_eq!(
            collection["@odata.type"],
            "#DriveCollection.DriveCollection"
        );
        assert_eq!(collection["Members@odata.count"], 4);
        assert_eq!(collection["Members"][0]["@odata.id"], GROUP_0_BAY_0);
    }

    #[tokio::test]
    async fn chassis_without_drives_omits_the_collection() {
        let (router, _) = backplane_bmc();
        let chassis = get_json(&router, "/redfish/v1/Chassis/Self").await;
        assert!(chassis.get("Drives").is_none());
        assert_eq!(
            get_status(&router, "/redfish/v1/Chassis/Self/Drives").await,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn drive_serves_configured_fields_and_omits_absent_ones() {
        let (router, _) = backplane_bmc();
        let drive = get_json(&router, GROUP_0_BAY_0).await;
        assert_eq!(drive["@odata.id"], GROUP_0_BAY_0);
        assert_eq!(drive["Id"], "Disk.Bay.0");
        assert_eq!(drive["Protocol"], "NVMe");
        assert_eq!(drive["CapacityBytes"], 15_362_991_415_296_i64);
        assert_eq!(drive["StatusIndicator"], "OK");
        assert_eq!(drive["Status"], json!({"State": "Enabled", "Health": "OK"}));
        assert_eq!(
            drive["PhysicalLocation"]["PartLocation"],
            json!({"LocationType": "Bay", "LocationOrdinalValue": 0})
        );
        for absent in ["MediaType", "Revision", "FailurePredicted"] {
            assert!(drive.get(absent).is_none(), "{absent} is absent");
        }
    }

    #[tokio::test]
    async fn colliding_bay_ids_resolve_to_distinct_drives() {
        let (router, _) = backplane_bmc();
        let first = get_json(&router, GROUP_0_BAY_0).await;
        let second = get_json(&router, GROUP_1_BAY_0).await;
        assert_eq!(first["Id"], second["Id"]);
        assert_ne!(first["@odata.id"], second["@odata.id"]);
        assert_ne!(first["SerialNumber"], second["SerialNumber"]);
    }

    #[tokio::test]
    async fn an_injected_failure_applies_to_one_bay_only() {
        let (router, state) = backplane_bmc();
        state.injection.upsert(Rule {
            id: "failed-drive".into(),
            selector: Selector::OdataId(GROUP_0_BAY_0.to_owned()),
            action: Action::JsonMerge(json!({
                "StatusIndicator": "Fail",
                "Status": {"State": "Disabled", "Health": null},
            })),
            remaining: None,
        });
        let failed = get_json(&router, GROUP_0_BAY_0).await;
        assert_eq!(failed["StatusIndicator"], "Fail");
        assert_eq!(failed["Status"]["State"], "Disabled");
        assert!(failed["Status"]["Health"].is_null());

        let healthy = get_json(&router, GROUP_1_BAY_0).await;
        assert_eq!(healthy["StatusIndicator"], "OK");
        assert_eq!(healthy["Status"]["State"], "Enabled");
        assert_eq!(healthy["Status"]["Health"], "OK");
    }

    #[tokio::test]
    async fn unknown_drives_are_not_found() {
        let (router, _) = backplane_bmc();
        for path in [
            "/redfish/v1/Chassis/NVMeSSD.0.Group.0.StorageBackplane/Drives/Disk.Bay.9",
            "/redfish/v1/Chassis/Missing/Drives/Disk.Bay.0",
            "/redfish/v1/Chassis/Self/Drives/Disk.Bay.0",
            "/redfish/v1/Chassis/Missing/Drives",
        ] {
            assert_eq!(
                get_status(&router, path).await,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
    }
}
