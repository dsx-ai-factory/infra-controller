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
use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use serde::Deserialize;
use serde_json::json;

use crate::bmc_state::BmcState;
use crate::json::JsonExt;
use crate::redfish::ModelExt;
use crate::state::event_log::Entry;
use crate::state::ilo::event_log::{IntegratedEventLog, PowerEvent, PowerLogEvent};
use crate::state::manager::{ManagerState as LiveManagerState, PersistedManagerState};
use crate::{ActionError, Callbacks, DeviceEffect, ResourceResetType, http, redfish};

#[cfg(test)]
#[path = "manager_reset_tests.rs"]
mod reset_defaults_tests;

#[cfg(test)]
#[path = "manager_log_tests.rs"]
mod integrated_event_log_tests;

pub(super) fn collection() -> redfish::Collection<'static> {
    redfish::Collection {
        odata_id: Cow::Borrowed("/redfish/v1/Managers"),
        odata_type: Cow::Borrowed("#ManagerCollection.ManagerCollection"),
        name: Cow::Borrowed("Manager"),
    }
}

fn resource<'a>(manager_id: &'a str) -> redfish::Resource<'a> {
    let odata_id = format!("/redfish/v1/Managers/{manager_id}");
    redfish::Resource {
        odata_id: Cow::Owned(odata_id),
        odata_type: Cow::Borrowed(redfish::schema::manager::Manager::ODATA_TYPE),
        id: Cow::Borrowed(manager_id),
        name: Cow::Borrowed("Manager"),
    }
}

pub(super) fn reset_target(manager_id: &str) -> String {
    format!("{}/Actions/Manager.Reset", resource(manager_id).odata_id)
}

fn reset_defaults_target(manager_id: &str) -> String {
    format!(
        "{}/Actions/Manager.ResetToDefaults",
        resource(manager_id).odata_id
    )
}

/// HPE iLO's factory reset; iLO does not serve the standard `Manager.ResetToDefaults`
/// path to its own clients, which post this OEM action.
fn hpe_reset_to_factory_defaults_target(manager_id: &str) -> String {
    format!(
        "{}/Actions/Oem/Hpe/HpeiLO.ResetToFactoryDefaults",
        resource(manager_id).odata_id
    )
}

/// The only `ResetType` iLO's factory reset accepts.
const HPE_FACTORY_RESET_TYPE: &str = "Default";

fn oem_patch(oem: &Oem, manager_id: &str) -> serde_json::Value {
    match oem {
        Oem::Dell => json!({
            "Oem": {
                "Dell": {
                    // Required by libredfish; nv-redfish bundles no DelliDRACCard CSDL.
                    "DelliDRACCard": {
                        "@odata.context": "/redfish/v1/$metadata#DelliDRACCard.DelliDRACCard",
                        "@odata.id": "/redfish/v1/Managers/iDRAC.Embedded.1/Oem/Dell/DelliDRACCard/iDRAC.Embedded.1-1_0x23_IDRACinfo",
                        "@odata.type": "#DelliDRACCard.v1_1_0.DelliDRACCard",
                        "Description": "An instance of DelliDRACCard will have data specific to the Integrated Dell Remote Access Controller (iDRAC) in the managed system.",
                        "IPMIVersion": "2.0",
                        "Id": "iDRAC.Embedded.1-1_0x23_IDRACinfo",
                        "LastSystemInventoryTime": "2026-02-20T04:38:38+00:00",
                        "LastUpdateTime": "2026-03-06T04:44:21+00:00",
                        "Name": "DelliDRACCard",
                        "URLString": "https://10.217.157.137:443"
                    }
                }
            }
        })
        .patch(redfish::oem::dell::idrac::manager_patch()),
        // bmc-explorer's HPE lockdown check reads
        // Oem.Hpe.VirtualNICEnabled; false is the locked-down state.
        Oem::Hpe { .. } => json!({
            "Oem": {
                "Hpe": redfish::oem::object(
                    "#HpeiLO.v2_11_0.HpeiLO",
                    super::schema::hpei_lo::HpeiLo::new().virtual_nic_enabled(false)
                ).patch(json!({
                    "@odata.context": "/redfish/v1/$metadata#HpeiLO.HpeiLO",
                    // Bound actions are not emitted by the server schema generator yet.
                    "Actions": {"#HpeiLO.ResetToFactoryDefaults": {
                        "target": hpe_reset_to_factory_defaults_target(manager_id),
                        "ResetType@Redfish.AllowableValues": [HPE_FACTORY_RESET_TYPE],
                    }},
                }))
            }
        }),
        Oem::Supermicro => redfish::oem::supermicro::manager::manager_oem_patch(manager_id),
    }
}

pub(crate) fn add_routes<C: Callbacks>(r: Router<BmcState<C>>) -> Router<BmcState<C>> {
    const MGR_ID: &str = "{manager_id}";
    const ETH_ID: &str = "{ethernet_id}";
    const HOST_IF_ID: &str = "{hostif_id}";
    const LOG_ID: &str = "{log_service_id}";
    r.route(&collection().odata_id, get(get_manager_collection::<C>))
        .route(
            &resource(MGR_ID).odata_id,
            get(get_manager::<C>).patch(patch_manager::<C>),
        )
        .route(
            &redfish::ethernet_interface::manager_collection(MGR_ID).odata_id,
            get(get_ethernet_interface_collection::<C>),
        )
        .route(
            &redfish::ethernet_interface::manager_resource(MGR_ID, ETH_ID).odata_id,
            get(get_ethernet_interface::<C>),
        )
        .route(
            &redfish::host_interface::manager_collection(MGR_ID).odata_id,
            get(get_host_interface_collection::<C>),
        )
        .route(
            &redfish::host_interface::manager_resource(MGR_ID, HOST_IF_ID).odata_id,
            get(get_host_interface::<C>).patch(patch_host_interface::<C>),
        )
        .route(
            &redfish::serial_interface::manager_collection(MGR_ID).odata_id,
            get(get_serial_interface_collection::<C>),
        )
        .route(
            &redfish::serial_interface::manager_resource(MGR_ID, HOST_IF_ID).odata_id,
            get(get_serial_interface::<C>),
        )
        .route(&reset_target(MGR_ID), post(post_reset_manager::<C>))
        .route(
            &reset_defaults_target(MGR_ID),
            post(post_reset_defaults::<C>),
        )
        .route(
            &hpe_reset_to_factory_defaults_target(MGR_ID),
            post(post_hpe_reset_to_factory_defaults::<C>),
        )
        .route(
            &redfish::manager_network_protocol::manager_resource(MGR_ID).odata_id,
            get(get_network_protocol::<C>).patch(patch_network_protocol::<C>),
        )
        .route(
            &redfish::log_service::manager_collection(MGR_ID).odata_id,
            get(get_log_services::<C>),
        )
        .route(
            &redfish::log_service::manager_resource(MGR_ID, LOG_ID, "").odata_id,
            get(get_log_service::<C>),
        )
        .route(
            &redfish::log_service::manager_clear_log_target(MGR_ID, LOG_ID),
            post(post_clear_log::<C>),
        )
        .route(
            &redfish::log_service::manager_entries_collection(MGR_ID, LOG_ID).odata_id,
            get(get_log_entries::<C>),
        )
        .route(
            &format!(
                "{}/{{entry_id}}",
                redfish::log_service::manager_entries_collection(MGR_ID, LOG_ID).odata_id
            ),
            get(get_log_entry::<C>),
        )
}

#[derive(Clone, Copy)]
pub(crate) enum Oem {
    Dell,
    Hpe {
        integrated_event_log_id: Option<&'static str>,
    },
    Supermicro,
}

impl AsRef<Oem> for Oem {
    fn as_ref(&self) -> &Self {
        self
    }
}

pub(crate) struct Config {
    pub(crate) managers: Vec<SingleConfig>,
}

#[derive(Clone)]
pub(crate) struct SingleConfig {
    pub(crate) id: &'static str,
    pub(crate) eth_interfaces: Option<Vec<redfish::ethernet_interface::EthernetInterface>>,
    pub(crate) host_interfaces: Option<Vec<redfish::host_interface::HostInterface>>,
    pub(crate) serial_interfaces: Option<Vec<redfish::serial_interface::SerialInterface>>,
    pub(crate) firmware_version: Option<&'static str>,
    pub(crate) oem: Option<Oem>,
}

pub struct ManagerState {
    managers: Vec<SingleManagerState>,
}

impl ManagerState {
    pub(crate) fn persisted(&self) -> BTreeMap<String, PersistedManagerState> {
        self.managers
            .iter()
            .map(|manager| (manager.id.to_owned(), manager.state.snapshot()))
            .collect()
    }

    pub(crate) fn validate_persisted(
        &self,
        saved: &BTreeMap<String, PersistedManagerState>,
    ) -> bool {
        saved.len() == self.managers.len()
            && saved.iter().all(|(id, state)| {
                self.find(id).is_some_and(|manager| {
                    state.is_valid(|iface_id| manager.has_host_interface(iface_id))
                })
            })
    }

    pub(crate) fn restore_persisted(&self, saved: &BTreeMap<String, PersistedManagerState>) {
        for (id, state) in saved {
            let manager = self.find(id).expect("validated manager identity");
            manager.state.restore(state);
        }
    }

    pub(crate) fn new(config: &Config) -> Self {
        Self {
            managers: config
                .managers
                .iter()
                .map(SingleManagerState::new)
                .collect(),
        }
    }

    /// `@odata.id` of the BMC's own manager resource, the first configured one.
    pub(crate) fn primary_odata_id(&self) -> Option<String> {
        self.managers
            .first()
            .map(|manager| resource(manager.id).odata_id.into_owned())
    }

    pub(crate) fn record_power_command_completed(
        &self,
        system: &str,
        reset_type: ResourceResetType,
    ) {
        let Some(log) = self
            .managers
            .first()
            .and_then(|manager| manager.state.integrated_event_log.as_ref())
        else {
            return;
        };
        log.record_completed(system, reset_type);
    }

    pub(crate) fn find(&self, manager_id: &str) -> Option<&SingleManagerState> {
        self.managers.iter().find(|c| c.id == manager_id)
    }

    pub(crate) fn reset_to_defaults(&self) {
        for manager in &self.managers {
            manager.state.reset_to_defaults();
        }
    }

    pub fn set_ipmi_endpoint(&self, port: Option<u16>) {
        for manager in &self.managers {
            manager.state.set_ipmi_endpoint(port);
        }
    }
}

pub(crate) struct SingleManagerState {
    id: &'static str,
    config: SingleConfig,
    state: LiveManagerState,
}

impl SingleManagerState {
    pub(crate) fn new(config: &SingleConfig) -> Self {
        let integrated_event_log = match config.oem {
            Some(Oem::Hpe {
                integrated_event_log_id: Some(id),
            }) => Some(IntegratedEventLog::new(
                id,
                redfish::log_service::DEFAULT_MAX_RECORDS,
                [],
            )),
            _ => None,
        };
        Self {
            id: config.id,
            config: config.clone(),
            state: LiveManagerState::new(integrated_event_log),
        }
    }

    fn log_service(&self, log_service_id: &str) -> Option<&IntegratedEventLog> {
        self.state
            .integrated_event_log
            .as_ref()
            .filter(|log| log.id() == log_service_id)
    }

    fn network_protocol(&self) -> serde_json::Value {
        use super::schema::manager_network_protocol::{
            ManagerNetworkProtocol, NtpProtocol, Protocol,
        };

        let resource = redfish::manager_network_protocol::manager_resource(self.id);
        let network = self.state.network_protocol();
        let mut document = ManagerNetworkProtocol::new(
            resource.odata_id.as_ref(),
            resource.id.as_ref(),
            resource.name.as_ref(),
        )
        .ipmi(Protocol {
            port: network.ipmi_port.map(|p| Some(i64::from(p))),
            ..Protocol::new().protocol_enabled(network.ipmi_enabled)
        })
        .ntp(
            NtpProtocol::new()
                .protocol_enabled(network.ntp_enabled)
                .ntp_servers(network.ntp_servers),
        )
        .into_json();
        if matches!(self.config.oem, Some(Oem::Hpe { .. })) {
            document = document.patch(json!({"Oem": {"Hpe": redfish::oem::object(
                "#HpeiLOManagerNetworkService.v2_3_0.HpeiLOManagerNetworkService",
                super::schema::hpei_lo_manager_network_service::HpeiLoManagerNetworkService::new()
                    .kcs_enabled(network.kcs_enabled),
            )}}));
        }
        document
    }

    fn patch_network_protocol(&self, patch: serde_json::Value) {
        let ipmi_enabled = patch
            .get("IPMI")
            .and_then(|v| v.get("ProtocolEnabled"))
            .and_then(serde_json::Value::as_bool);
        let ntp = patch.get("NTP");
        let ntp_enabled = ntp
            .and_then(|v| v.get("ProtocolEnabled"))
            .and_then(serde_json::Value::as_bool);
        let ntp_servers = ntp
            .and_then(|v| v.get("NTPServers"))
            .and_then(serde_json::Value::as_array)
            .map(|servers| {
                servers
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        let kcs_enabled = patch
            .pointer("/Oem/Hpe/KcsEnabled")
            .and_then(serde_json::Value::as_bool)
            .filter(|_| matches!(self.config.oem, Some(Oem::Hpe { .. })));
        self.state
            .patch_network_protocol(ipmi_enabled, ntp_enabled, ntp_servers, kcs_enabled);
    }

    fn has_host_interface(&self, id: &str) -> bool {
        self.config
            .host_interfaces
            .iter()
            .flatten()
            .any(|iface| iface.id == id)
    }

    fn host_interface(&self, iface_id: &str) -> Option<serde_json::Value> {
        let iface = self
            .config
            .host_interfaces
            .as_ref()?
            .iter()
            .find(|iface| iface.id == iface_id)?;
        let mut document = iface.to_json();
        if let Some(overrides) = self.state.host_interface_override(iface_id) {
            document = document.patch(overrides);
        }
        Some(document)
    }

    fn patch_host_interface(&self, iface_id: &str, patch_request: serde_json::Value) -> bool {
        if !self.has_host_interface(iface_id) {
            return false;
        }
        self.state.patch_host_interface(iface_id, patch_request);
        true
    }
}

async fn get_manager_collection<C: Callbacks>(State(state): State<BmcState<C>>) -> Response {
    collection()
        .with_members(
            &state
                .manager
                .managers
                .iter()
                .map(|manager| resource(manager.id).entity_ref())
                .collect::<Vec<_>>(),
        )
        .into_ok_response()
}

async fn get_manager<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
) -> Response {
    let Some(this) = state.manager.find(&manager_id) else {
        return http::not_found();
    };

    use super::schema::manager::{Manager, ManagerType};
    let resource = resource(&manager_id);
    let config = &this.config;
    let model = Manager {
        ethernet_interfaces: config.eth_interfaces.as_ref().map(|_| {
            redfish::ethernet_interface::manager_collection(&manager_id)
                .odata_id
                .into_owned()
                .into()
        }),
        host_interfaces: config.host_interfaces.as_ref().map(|_| {
            redfish::host_interface::manager_collection(&manager_id)
                .odata_id
                .into_owned()
                .into()
        }),
        serial_interfaces: config.serial_interfaces.as_ref().map(|_| {
            redfish::serial_interface::manager_collection(&manager_id)
                .odata_id
                .into_owned()
                .into()
        }),
        firmware_version: config.firmware_version.map(|v| Some(v.to_string())),
        ..Manager::new(
            resource.odata_id.as_ref(),
            resource.id.as_ref(),
            resource.name.as_ref(),
        )
    }
    .manager_type(ManagerType::Bmc)
    .network_protocol(
        redfish::manager_network_protocol::manager_resource(&manager_id)
            .odata_id
            .as_ref(),
    )
    .log_services(
        redfish::log_service::manager_collection(&manager_id)
            .odata_id
            .as_ref(),
    )
    .status(redfish::resource::Status::Ok.into())
    .uuid(
        "3347314f-c0c6-5080-3410-00354c4c4544"
            .parse()
            .expect("fixture manager UUID"),
    )
    .date_time(Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string());
    // Bound actions are not emitted by the server schema generator yet.
    let document = model.into_json().patch(json!({
        "Actions": {
            "#Manager.Reset": {"target": reset_target(&manager_id)},
            "#Manager.ResetToDefaults": {
                "target": reset_defaults_target(&manager_id),
                "ResetType@Redfish.AllowableValues": ["ResetAll"],
                "ResetToDefaultsType@Redfish.AllowableValues": ["ResetAll"]
            }
        }
    }));
    let document = if let Some(oem) = &config.oem {
        document.patch(oem_patch(oem, &manager_id))
    } else {
        document
    };
    document.patch(this.state.overrides()).into_ok_response()
}

async fn patch_manager<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
    Json(patch_request): Json<serde_json::Value>,
) -> Response {
    let Some(this) = state.manager.find(&manager_id) else {
        return http::not_found();
    };
    this.state.patch(patch_request);
    http::ok_no_content()
}

async fn get_ethernet_interface_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.config.eth_interfaces.as_ref())
        .map(|eth_interfaces| {
            let members = eth_interfaces
                .iter()
                .map(|eth| {
                    redfish::ethernet_interface::manager_resource(&manager_id, &eth.id).entity_ref()
                })
                .collect::<Vec<_>>();
            redfish::ethernet_interface::manager_collection(&manager_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_ethernet_interface<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((manager_id, eth_id)): Path<(String, String)>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.config.eth_interfaces.as_ref())
        .and_then(|eth_interfaces| {
            eth_interfaces
                .iter()
                .find(|eth| eth.id == eth_id)
                .map(|eth| eth.to_json().into_ok_response())
        })
        .unwrap_or_else(http::not_found)
}

async fn get_host_interface_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.config.host_interfaces.as_ref())
        .map(|host_interfaces| {
            let members = host_interfaces
                .iter()
                .map(|iface| {
                    redfish::host_interface::manager_resource(&manager_id, &iface.id).entity_ref()
                })
                .collect::<Vec<_>>();
            redfish::host_interface::manager_collection(&manager_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_host_interface<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((manager_id, iface_id)): Path<(String, String)>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.host_interface(&iface_id))
        .map(JsonExt::into_ok_response)
        .unwrap_or_else(http::not_found)
}

async fn get_serial_interface_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.config.serial_interfaces.as_ref())
        .map(|serial_interfaces| {
            let members = serial_interfaces
                .iter()
                .map(|interface| {
                    redfish::serial_interface::manager_resource(&manager_id, &interface.id)
                        .entity_ref()
                })
                .collect::<Vec<_>>();
            redfish::serial_interface::manager_collection(&manager_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_serial_interface<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((manager_id, interface_id)): Path<(String, String)>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.config.serial_interfaces.as_ref())
        .and_then(|serial_interfaces| {
            serial_interfaces
                .iter()
                .find(|interface| interface.id == interface_id)
                .map(|interface| interface.to_json().into_ok_response())
        })
        .unwrap_or_else(http::not_found)
}

async fn patch_host_interface<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((manager_id, iface_id)): Path<(String, String)>,
    Json(patch_request): Json<serde_json::Value>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .filter(|manager| manager.patch_host_interface(&iface_id, patch_request))
        .map(|_| http::ok_no_content())
        .unwrap_or_else(http::not_found)
}

async fn get_network_protocol<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
) -> Response {
    let Some(this) = state.manager.find(&manager_id) else {
        return http::not_found();
    };
    this.network_protocol().into_ok_response()
}

async fn patch_network_protocol<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
    Json(json): Json<serde_json::Value>,
) -> Response {
    let Some(this) = state.manager.find(&manager_id) else {
        return http::not_found();
    };
    this.patch_network_protocol(json);
    http::ok_no_content()
}

async fn post_reset_manager<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
) -> Response {
    if state.manager.find(&manager_id).is_none() {
        return http::not_found();
    }
    // BMC self-reset: acknowledge, then go dark for the platform's
    // bmc_reset window (the middleware answers 503 until it expires).
    // The SERVER's power state is deliberately untouched — a BMC reset
    // interrupts management visibility, not the machine.
    // Logged, not announced: the reset closes every stream before a
    // subscriber could observe an Event, as when a real BMC goes dark.
    state.record_log(redfish::log_service::LogEntryDraft::manager_resetting(
        &resource(&manager_id).odata_id,
        "Manager.Reset",
    ));
    let offline_for = state.reset();
    tracing::info!(
        manager_id,
        ?offline_for,
        event_service = state.event_service.is_some(),
        "BMC self-reset"
    );
    http::ok_success()
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ResetToDefaultsRequest {
    Standard {
        #[serde(rename = "ResetType")]
        value: ResetAll,
    },
    Defaults {
        #[serde(rename = "ResetToDefaultsType")]
        value: ResetAll,
    },
}

#[derive(Deserialize)]
enum ResetAll {
    ResetAll,
}

async fn post_reset_defaults<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
    request: Result<Json<ResetToDefaultsRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if state.manager.find(&manager_id).is_none() {
        return http::not_found();
    }
    let Ok(Json(request)) = request else {
        return http::redfish_error(StatusCode::BAD_REQUEST, "invalid ResetAll request");
    };
    let ResetAll::ResetAll = match request {
        ResetToDefaultsRequest::Standard { value } | ResetToDefaultsRequest::Defaults { value } => {
            value
        }
    };
    factory_reset(&state, &manager_id, "Manager.ResetToDefaults").await
}

/// `HpeiLO.ResetToFactoryDefaults`: the same factory reset as the standard action,
/// behind the OEM path and `ResetType` that iLO's clients use. Only an HPE manager
/// serves it.
async fn post_hpe_reset_to_factory_defaults<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
    request: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let is_hpe = state
        .manager
        .find(&manager_id)
        .is_some_and(|manager| matches!(manager.config.oem, Some(Oem::Hpe { .. })));
    if !is_hpe {
        return http::not_found();
    }
    let Ok(Json(request)) = request else {
        return http::redfish_error(
            StatusCode::BAD_REQUEST,
            "ResetToFactoryDefaults requires a JSON body",
        );
    };
    // libredfish also names the action in the body; iLO reads `ResetType` alone.
    if request.get("ResetType").and_then(serde_json::Value::as_str) != Some(HPE_FACTORY_RESET_TYPE)
    {
        return http::redfish_error(
            StatusCode::BAD_REQUEST,
            "ResetToFactoryDefaults requires a `ResetType` of `Default`",
        );
    }
    factory_reset(&state, &manager_id, "HpeiLO.ResetToFactoryDefaults").await
}

/// Restores the BMC's factory state through the backend and logs `action`.
async fn factory_reset<C: Callbacks>(
    state: &BmcState<C>,
    manager_id: &str,
    action: &'static str,
) -> Response {
    let Some(callbacks) = &state.callbacks else {
        return http::redfish_error(StatusCode::BAD_REQUEST, "BMC reset backend is unavailable");
    };
    let update = state.factory_reset_update().await;
    match callbacks
        .device_effect(DeviceEffect::ResetBmcToDefaults(update))
        .await
    {
        Ok(()) => {
            state.record_log(redfish::log_service::LogEntryDraft::manager_resetting(
                &resource(manager_id).odata_id,
                action,
            ));
            http::ok_success()
        }
        Err(ActionError::BadRequest(error)) => {
            http::redfish_error(StatusCode::BAD_REQUEST, &error.to_string())
        }
        Err(ActionError::Internal(error)) => {
            tracing::error!(%error, "BMC factory reset failed");
            http::redfish_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "BMC factory reset failed",
            )
        }
    }
}

async fn get_log_services<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(manager_id): Path<String>,
) -> Response {
    let Some(manager) = state.manager.find(&manager_id) else {
        return http::not_found();
    };
    let Some(log) = manager.state.integrated_event_log.as_ref() else {
        return not_implemented();
    };
    redfish::log_service::manager_collection(&manager_id)
        .with_members(&[manager_log_resource(&manager_id, log).entity_ref()])
        .into_ok_response()
}

fn manager_log_resource<'a>(
    manager_id: &str,
    log: &'a IntegratedEventLog,
) -> redfish::Resource<'a> {
    redfish::log_service::manager_resource(manager_id, log.id(), "Integrated Event Log")
}

async fn get_log_service<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((manager_id, log_service_id)): Path<(String, String)>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.log_service(&log_service_id))
        .map(|log| {
            redfish::log_service::builder(&manager_log_resource(&manager_id, log))
                .entries(
                    redfish::log_service::manager_entries_collection(&manager_id, log.id())
                        .odata_id
                        .as_ref(),
                )
                .capacity(
                    log.capacity(),
                    &redfish::log_service::manager_clear_log_target(&manager_id, log.id()),
                )
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn post_clear_log<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((manager_id, log_service_id)): Path<(String, String)>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.log_service(&log_service_id))
        .map(|log| {
            log.clear();
            http::ok_no_content()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_log_entries<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((manager_id, log_service_id)): Path<(String, String)>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.log_service(&log_service_id))
        .map(|log| {
            let collection =
                redfish::log_service::manager_entries_collection(&manager_id, log.id());
            collection
                .with_members(&log.map_entries(|entry| ilo_entry_json(&collection, entry)))
                .patch(json!({
                    "Description": "Integrated Event Log entries", // Required by libredfish
                }))
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_log_entry<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((manager_id, log_service_id, entry_id)): Path<(String, String, String)>,
) -> Response {
    state
        .manager
        .find(&manager_id)
        .and_then(|manager| manager.log_service(&log_service_id))
        .and_then(|log| {
            let id = entry_id.parse().ok()?;
            let collection =
                redfish::log_service::manager_entries_collection(&manager_id, log.id());
            log.map_entry(id, |entry| ilo_entry_json(&collection, entry))
        })
        .map(|entry| entry.into_ok_response())
        .unwrap_or_else(http::not_found)
}

fn ilo_entry_json(
    collection: &redfish::Collection<'_>,
    entry: &Entry<PowerLogEvent>,
) -> serde_json::Value {
    let message_id = match entry.value.event {
        PowerEvent::Reset => "ResourceEvent.1.3.ResourceStateChanged",
        PowerEvent::PowerRestored => "ResourceEvent.1.3.ResourcePoweredOn",
        PowerEvent::PowerRemoved => "ResourceEvent.1.3.ResourcePoweredOff",
    };
    let draft = redfish::log_service::LogEntryDraft {
        message_id,
        message: entry.value.message.to_owned(),
        severity: redfish::log_service::Severity::Ok,
        origin: redfish::computer_system::resource(&entry.value.system_id)
            .odata_id
            .into_owned(),
    };
    redfish::log_service::render_entry(collection, entry.id, &draft, &entry.created)
}

fn not_implemented() -> Response {
    http::redfish_error(StatusCode::NOT_IMPLEMENTED, "not implemented")
}
