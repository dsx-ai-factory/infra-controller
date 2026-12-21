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
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Json, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use nv_redfish::schema::computer_system::BootSourceOverrideEnabled;
use nv_redfish::schema::resource::PowerState;
use serde_json::json;

use crate::bmc_state::BmcState;
use crate::json::JsonExt;
use crate::redfish::ModelExt;
pub(crate) use crate::state::bios::BiosMode;
use crate::state::bios::passwords::SavedPasswords;
use crate::state::bluefield::bfb::DpuBootProgress;
use crate::state::boot::BootSourcePatch;
use crate::state::boot::source_override::BootSourceOverride;
use crate::state::oem::OemState;
use crate::state::system::{ComputerSystemState, PersistedSystemState};
use crate::state::update::UpdateServiceState;
use crate::state::virtual_media::VirtualMediaState;
use crate::{
    ActionError, BootOptionKind, Callbacks, DeviceEffect, MachineRouterOptions,
    VirtualMediaDeviceConfig, http, redfish,
};

pub(super) fn collection() -> redfish::Collection<'static> {
    redfish::Collection {
        odata_id: Cow::Borrowed("/redfish/v1/Systems"),
        odata_type: Cow::Borrowed("#ComputerSystemCollection.ComputerSystemCollection"),
        name: Cow::Borrowed("Computer System Collection"),
    }
}

pub(super) fn resource<'a>(system_id: &'a str) -> redfish::Resource<'a> {
    let odata_id = format!("/redfish/v1/Systems/{system_id}");
    redfish::Resource {
        odata_id: Cow::Owned(odata_id),
        odata_type: Cow::Borrowed(redfish::schema::computer_system::ComputerSystem::ODATA_TYPE),
        id: Cow::Borrowed(system_id),
        name: Cow::Borrowed("System"),
    }
}

pub(super) fn reset_target(system_id: &str) -> String {
    format!(
        "{}/Actions/ComputerSystem.Reset",
        resource(system_id).odata_id
    )
}

/// HPE iLO's OEM system reset. This BMC serves its auxiliary power cycle only.
pub(super) fn hpe_system_reset_target(system_id: &str) -> String {
    format!(
        "{}/Actions/Oem/Hpe/HpeComputerSystemExt.SystemReset",
        resource(system_id).odata_id
    )
}

/// The `ResetType` of iLO's auxiliary (AC) power cycle.
const HPE_AUX_CYCLE: &str = "AuxCycle";

/// Return the HPE iLO boot settings resource used for persistent boot ordering.
fn hpe_boot_resource(system_id: &str) -> redfish::Resource<'static> {
    redfish::Resource {
        odata_id: Cow::Owned(format!(
            "/redfish/v1/Systems/{system_id}/Bios/oem/hpe/boot/"
        )),
        odata_type: Cow::Borrowed(
            redfish::schema::hpe_server_boot_settings::HpeServerBootSettings::ODATA_TYPE,
        ),
        id: Cow::Borrowed("boot"),
        name: Cow::Borrowed("Boot Settings"),
    }
}

/// HPE iLO settings payload for its persistent boot order.
#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HpeBootSettingsPatch {
    persistent_boot_config_order: Vec<String>,
}

pub(crate) fn add_routes<C: Callbacks + 'static>(
    r: Router<BmcState<C>>,
    bmc_vendor: redfish::oem::BmcVendor,
    system_state: &SystemState<C>,
) -> Router<BmcState<C>> {
    const SYSTEM_ID: &str = "{system_id}";
    const ETH_ID: &str = "{eth_id}";
    const BOOT_OPTION_ID: &str = "{boot_option_id}";
    const LOG_SERVICE_ID: &str = "{log_service_id}";
    const LOG_ENTRY_ID: &str = "{log_entry_id}";
    const PROCESSOR_ID: &str = "{processor_id}";
    const MEMORY_ID: &str = "{memory_id}";
    const STORAGE_ID: &str = "{storage_id}";
    let bios = redfish::bios::resource(SYSTEM_ID);
    let routes = r
        .route(&collection().odata_id, get(get_system_collection::<C>))
        .route(
            &resource(SYSTEM_ID).odata_id,
            get(get_system::<C>).patch(patch_system::<C>),
        )
        .route(&reset_target(SYSTEM_ID), post(post_reset_system::<C>))
        .route(
            &bmc_vendor.make_settings_odata_id(&resource(SYSTEM_ID)),
            get(get_system_settings::<C>).patch(patch_settings::<C>),
        )
        .route(
            &redfish::ethernet_interface::system_resource(SYSTEM_ID, ETH_ID).odata_id,
            get(get_ethernet_interface::<C>),
        )
        .route(
            &redfish::ethernet_interface::system_collection(SYSTEM_ID).odata_id,
            get(get_ethernet_interface_collection::<C>),
        )
        .route(
            &redfish::secure_boot::resource(SYSTEM_ID).odata_id,
            get(get_secure_boot::<C>).patch(patch_secure_boot::<C>),
        )
        .route(
            &redfish::boot_option::collection(SYSTEM_ID).odata_id,
            get(get_boot_options_collection::<C>),
        )
        .route(
            &redfish::boot_option::resource(SYSTEM_ID, BOOT_OPTION_ID).odata_id,
            get(get_boot_option::<C>),
        )
        .route(
            &bmc_vendor
                .make_settings_odata_id(&redfish::boot_option::resource(SYSTEM_ID, BOOT_OPTION_ID)),
            get(get_boot_option_settings::<C>).patch(patch_boot_option_settings::<C>),
        )
        .route(
            &bios.odata_id,
            get(get_bios::<C>).patch(patch_bios_settings::<C>),
        )
        .route(
            &redfish::log_service::system_collection(SYSTEM_ID).odata_id,
            get(get_log_services_collection::<C>),
        )
        .route(
            &redfish::log_service::system_resource(SYSTEM_ID, LOG_SERVICE_ID).odata_id,
            get(get_log_service::<C>),
        )
        .route(
            &redfish::log_service::system_clear_log_target(SYSTEM_ID, LOG_SERVICE_ID),
            post(post_clear_log::<C>),
        )
        .route(
            &redfish::log_service::system_entries_collection(SYSTEM_ID, LOG_SERVICE_ID).odata_id,
            get(get_log_service_entries::<C>),
        )
        .route(
            &format!(
                "{}/{}",
                redfish::log_service::system_entries_collection(SYSTEM_ID, LOG_SERVICE_ID).odata_id,
                LOG_ENTRY_ID
            ),
            get(get_log_service_entry::<C>),
        )
        .route(
            &redfish::storage::system_collection(SYSTEM_ID).odata_id,
            get(get_storage_collection::<C>),
        )
        .route(
            &redfish::storage::system_resource(SYSTEM_ID, STORAGE_ID).odata_id,
            get(get_storage::<C>),
        )
        .route(
            &redfish::processor::system_collection(SYSTEM_ID).odata_id,
            get(get_processors_collection::<C>),
        )
        .route(
            &redfish::processor::system_resource(SYSTEM_ID, PROCESSOR_ID).odata_id,
            get(get_processor::<C>),
        )
        .route(
            &redfish::processor::metrics_resource(SYSTEM_ID, PROCESSOR_ID).odata_id,
            get(get_processor_metrics::<C>),
        )
        .route(
            &redfish::memory::system_collection(SYSTEM_ID).odata_id,
            get(get_memory_collection::<C>),
        )
        .route(
            &redfish::memory::system_resource(SYSTEM_ID, MEMORY_ID).odata_id,
            get(get_memory::<C>),
        )
        .route(
            &redfish::memory::metrics_resource(SYSTEM_ID, MEMORY_ID).odata_id,
            get(get_memory_metrics::<C>),
        )
        .route(
            &bmc_vendor.make_settings_odata_id(&bios),
            get(get_bios_settings::<C>).patch(patch_bios_settings::<C>),
        )
        .route(
            &redfish::bios::change_password_target(&bios),
            post(change_bios_password_action::<C>),
        )
        .route(
            &redfish::bios::reset_target(&bios),
            post(reset_bios_action::<C>),
        );
    if system_state
        .systems()
        .iter()
        .any(|system| system.state.boot.ilo_order().is_some())
    {
        let hpe_boot = hpe_boot_resource(SYSTEM_ID);
        // CombinedServer normalizes requests by removing trailing slashes before
        // routing them, while the Redfish resource still advertises canonical
        // trailing-slash OData identifiers.
        let hpe_boot_path = hpe_boot.odata_id.trim_end_matches('/');
        routes
            .route(hpe_boot_path, get(get_hpe_boot::<C>))
            .route(
                &format!("{hpe_boot_path}/settings"),
                patch(patch_hpe_boot_settings::<C>),
            )
            .route(
                &hpe_system_reset_target(SYSTEM_ID),
                post(post_hpe_system_reset::<C>),
            )
    } else {
        routes
    }
}

pub(crate) struct SingleSystemConfig<C: Callbacks> {
    pub(crate) id: Cow<'static, str>,
    pub(crate) eth_interfaces: Option<Vec<redfish::ethernet_interface::EthernetInterface>>,
    pub(crate) serial_number: Option<Cow<'static, str>>,
    pub(crate) manufacturer: Option<Cow<'static, str>>,
    pub(crate) model: Option<Cow<'static, str>>,
    pub(crate) bios_version: Option<Cow<'static, str>>,
    pub(crate) boot_order_mode: BootOrderMode,
    pub(crate) callbacks: Option<Arc<C>>,
    pub(crate) chassis: Vec<Cow<'static, str>>,
    pub(crate) boot_options: Option<Vec<redfish::boot_option::BootOption>>,
    pub(crate) bios_mode: BiosMode,
    pub(crate) base_bios: Option<serde_json::Value>,
    pub(crate) log_services: Option<redfish::log_service::LogServices>,
    pub(crate) storage: Option<Vec<redfish::storage::Storage>>,
    pub(crate) processors: Option<Vec<redfish::processor::Processor>>,
    pub(crate) memory: Option<Vec<redfish::memory::Memory>>,
    pub(crate) secure_boot_available: bool,
    pub(crate) serial_console: Option<redfish::serial_console::SerialConsole>,
    pub(crate) oem: Oem,
}

pub(crate) struct Config<C: Callbacks> {
    /// None means unsupported; Some(empty) serves an empty collection.
    pub(crate) systems: Option<Vec<SingleSystemConfig<C>>>,
}

pub struct SystemState<C: Callbacks> {
    collection_available: bool,
    systems: Vec<SingleSystemState<C>>,
}

pub(crate) struct SingleSystemState<C: Callbacks> {
    config: SingleSystemConfig<C>,
    pub(crate) state: Arc<ComputerSystemState>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BootOrderMode {
    Generic,
    OrderedCollection,
    ViaSettings, // Set boot order using /Settings resource
    /// Expose a separate iLO boot order alongside the standard BootOrder.
    WithIloSettings,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Oem {
    NvidiaBluefield,
    /// HPE iLO: the system advertises `HpeComputerSystemExt.SystemReset`.
    Hpe,
    Generic,
}

impl<C: Callbacks> SystemState<C> {
    pub(crate) fn persisted(&self) -> BTreeMap<String, PersistedSystemState> {
        self.systems
            .iter()
            .map(|system| (system.config.id.to_string(), system.state.snapshot()))
            .collect()
    }

    pub(crate) fn validate_persisted(
        &self,
        saved: &BTreeMap<String, PersistedSystemState>,
    ) -> bool {
        saved.len() == self.systems.len()
            && saved
                .iter()
                .all(|(id, state)| self.find(id).is_some() && state.is_valid())
    }

    pub(crate) fn restore_persisted(&self, saved: &BTreeMap<String, PersistedSystemState>) {
        for (id, state) in saved {
            let system = self.find(id).expect("validated system identity");
            system.state.restore(state);
        }
    }

    pub(crate) fn power_state(&self) -> Option<PowerState> {
        self.controlled_system()?.state.power_state()
    }

    /// Updates the power observation exposed for the controlled system.
    /// `PowerState` is omitted from Redfish responses until an observation is published.
    /// Unrecognized observations (`UnsupportedValue`) are reported as JSON null.
    /// Returns false when this BMC has no controlled system.
    pub fn set_power_state(&self, power_state: PowerState) -> bool {
        let Some(system) = self.controlled_system() else {
            return false;
        };
        system.state.set_power_state(power_state);
        true
    }

    pub(crate) fn from_config(config: Config<C>, options: &MachineRouterOptions) -> Self {
        match config.systems {
            Some(systems) => Self::from_configs(systems, options.virtual_media_devices.clone()),
            None => Self {
                collection_available: false,
                systems: vec![],
            },
        }
    }

    pub(crate) fn systems(&self) -> &[SingleSystemState<C>] {
        &self.systems
    }

    pub(crate) fn find(&self, system_id: &str) -> Option<&SingleSystemState<C>> {
        self.systems
            .iter()
            .find(|system| system.config.id.as_ref() == system_id)
    }

    pub(crate) fn effect_snapshots(
        &self,
        updates: &UpdateServiceState,
    ) -> HashMap<String, crate::persistence::BmcSystemEffectSnapshot> {
        self.systems
            .iter()
            .map(|system| {
                (
                    system.config.id.to_string(),
                    crate::persistence::BmcSystemEffectSnapshot {
                        bios_attributes: system
                            .bios_json()
                            .and_then(|bios| bios.get("Attributes").cloned()),
                        uefi_passwords_set: system.state.bios.passwords().has_password(),
                        boot_progress: updates
                            .dpu_boot_progress(system.state.powered_on())
                            .map(|progress| boot_progress_model(progress).into_json()),
                    },
                )
            })
            .collect()
    }

    pub(crate) fn persisted_uefi_passwords(&self) -> BTreeMap<String, SavedPasswords> {
        self.systems
            .iter()
            .map(|system| {
                (
                    system.config.id.to_string(),
                    system.state.bios.passwords().snapshot(),
                )
            })
            .collect()
    }

    pub(crate) fn restore_uefi_passwords(
        &self,
        passwords: &BTreeMap<String, SavedPasswords>,
    ) -> Result<(), &'static str> {
        if passwords.keys().any(|id| self.find(id).is_none()) {
            return Err("UEFI password snapshot references an unknown system");
        }
        for system in &self.systems {
            system.state.bios.passwords().restore(
                passwords
                    .get(system.config.id.as_ref())
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        Ok(())
    }

    /// `@odata.id` of the controllable host system: the one wired to power
    /// callbacks, else the first system.
    pub(crate) fn primary_system_odata_id(&self) -> Option<String> {
        self.primary_system_id()
            .map(|id| resource(id).odata_id.into_owned())
    }

    pub(crate) fn primary_system_id(&self) -> Option<&str> {
        self.systems
            .iter()
            .find(|system| system.config.callbacks.is_some())
            .or(self.systems.first())
            .map(|system| system.config.id.as_ref())
    }

    /// Append a lifecycle entry to the first system event log. Returns the new
    /// LogEntry's `@odata.id`, or `None` when no system has a log service.
    pub(crate) fn record_log(
        &self,
        draft: redfish::log_service::LogEntryDraft,
        created: &str,
    ) -> Option<String> {
        self.systems.iter().find_map(|system| {
            let log = system.config.log_services.as_ref()?.primary()?;
            let id = log.append(draft.clone(), created);
            let collection =
                redfish::log_service::system_entries_collection(&system.config.id, log.id());
            Some(format!("{}/{id}", collection.odata_id))
        })
    }

    fn from_configs(
        configs: Vec<SingleSystemConfig<C>>,
        virtual_media_devices: Option<Vec<VirtualMediaDeviceConfig>>,
    ) -> Self {
        let mut virtual_media = virtual_media_devices.map(VirtualMediaState::new);
        let systems = configs
            .into_iter()
            .map(|config| {
                let virtual_media = if config.callbacks.is_some() {
                    virtual_media.take()
                } else {
                    None
                };
                SingleSystemState::new(config, virtual_media)
            })
            .collect();
        Self {
            collection_available: true,
            systems,
        }
    }

    pub(crate) fn controlled_system(&self) -> Option<&SingleSystemState<C>> {
        self.systems
            .iter()
            .find(|system| system.config.callbacks.is_some())
    }

    pub fn resolve_current_boot_selection(&self) -> Option<BootOptionKind> {
        self.systems
            .iter()
            .find_map(|system| system.resolve_current_boot_selection())
    }

    pub(crate) fn on_boot_completed(&self) {
        self.systems.iter().for_each(|s| s.on_boot_completed())
    }

    /// Returns whether any system advertises an enabled SSH serial console.
    pub fn has_enabled_ssh_serial_console(&self) -> bool {
        self.systems.iter().any(|system| {
            system
                .config
                .serial_console
                .as_ref()
                .is_some_and(redfish::serial_console::SerialConsole::has_enabled_ssh)
        })
    }

    /// Overrides the advertised SSH serial-console port only for systems whose
    /// hardware profile already declares an enabled SSH serial console.
    pub fn set_serial_console_ssh_port(&self, port: Option<u16>) -> bool {
        let mut updated = false;
        for system in &self.systems {
            if system
                .config
                .serial_console
                .as_ref()
                .is_some_and(redfish::serial_console::SerialConsole::has_enabled_ssh)
            {
                system.state.set_serial_console_ssh_port(port);
                updated = true;
            }
        }
        updated
    }

    /// Advertises a simulated SSH console even when the captured hardware profile omits the
    /// optional Redfish `SerialConsole` property.
    pub(crate) fn set_simulated_serial_console_ssh_port(&self, port: Option<u16>) -> bool {
        self.systems.iter().for_each(|system| {
            system.state.set_serial_console_ssh_port(port);
        });
        !self.systems.is_empty()
    }
}

impl<C: Callbacks> SingleSystemState<C> {
    fn new(config: SingleSystemConfig<C>, virtual_media: Option<VirtualMediaState>) -> Self {
        let state = ComputerSystemState::new(
            config.bios_mode,
            config.boot_order_mode == BootOrderMode::WithIloSettings,
            virtual_media,
        );
        Self {
            config,
            state: Arc::new(state),
        }
    }

    /// The boot order the system reports: the one last written, else its boot
    /// options in configured order. A system without boot options reports none.
    fn boot_order(&self) -> Option<Vec<String>> {
        let options = self.config.boot_options.as_ref()?;
        Some(self.state.boot.order().unwrap_or_else(|| {
            options
                .iter()
                .map(|option| option.boot_reference().to_string())
                .collect()
        }))
    }

    fn bios_json(&self) -> Option<serde_json::Value> {
        self.config.base_bios.as_ref().map(|base_bios| {
            base_bios
                .clone()
                .patch(redfish::bios::actions(&redfish::bios::resource(
                    &self.config.id,
                )))
                .patch(self.state.bios.saved_overrides())
        })
    }

    pub(crate) fn on_boot_completed(&self) {
        self.state.boot.on_boot_completed();
    }

    fn find_processor(&self, processor_id: &str) -> Option<&redfish::processor::Processor> {
        self.config
            .processors
            .iter()
            .flatten()
            .find(|processor| processor.id == processor_id)
    }

    fn find_memory(&self, memory_id: &str) -> Option<&redfish::memory::Memory> {
        self.config
            .memory
            .iter()
            .flatten()
            .find(|memory| memory.id == memory_id)
    }

    fn find_storage(&self, storage_id: &str) -> Option<&redfish::storage::Storage> {
        self.config
            .storage
            .iter()
            .flatten()
            .find(|storage| storage.id == storage_id)
    }

    pub(crate) fn find_boot_option(
        &self,
        option_id: &str,
    ) -> Option<&redfish::boot_option::BootOption> {
        self.config
            .boot_options
            .iter()
            .flatten()
            .find(|v| v.id == option_id)
    }

    fn boot_option(&self, option_id: &str) -> Option<serde_json::Value> {
        let option = self.find_boot_option(option_id)?;
        let overrides = self
            .state
            .boot
            .option_overrides(option_id)
            .unwrap_or_else(|| json!({}));
        Some(option.to_json().patch(overrides))
    }

    fn patch_boot_option(&self, option_id: &str, patch_request: serde_json::Value) -> bool {
        if self.find_boot_option(option_id).is_none() {
            return false;
        }

        self.state.boot.patch_option(option_id, patch_request);
        true
    }

    fn configured_boot_options(&self) -> impl Iterator<Item = (BootOptionKind, &str)> + Clone {
        self.config
            .boot_options
            .iter()
            .flatten()
            .map(|option| (option.kind, option.boot_reference()))
    }

    pub(crate) fn virtual_media(&self) -> Option<&VirtualMediaState> {
        self.state.virtual_media.as_ref()
    }

    pub(crate) fn boot_source_override(&self) -> BootSourceOverride {
        self.state.boot.source_override()
    }

    pub(crate) fn resolve_persistent_boot_selection(&self) -> Option<BootOptionKind> {
        self.state
            .boot
            .persistent_selection(self.configured_boot_options())
    }

    fn resolve_current_boot_selection(&self) -> Option<BootOptionKind> {
        self.state
            .boot
            .current_selection(self.configured_boot_options())
    }
}

fn boot_source_patch(
    boot: &serde_json::Value,
    duration: Option<Option<BootSourceOverrideEnabled>>,
) -> BootSourcePatch {
    let string_field = |name| {
        boot.get(name)
            .map(|value| value.as_str().map(str::to_owned))
    };
    BootSourcePatch {
        mode: string_field("BootSourceOverrideMode"),
        target: string_field("BootSourceOverrideTarget"),
        duration,
    }
}

/// The override as the system reports it. A system that never had an override reports it
/// Disabled, as BMCs do, so clients that require an inactive override before they set one
/// can read that state.
fn boot_source_override_json(
    settings: BootSourceOverride,
) -> serde_json::Map<String, serde_json::Value> {
    [
        (
            "BootSourceOverrideMode",
            settings.mode.map(serde_json::Value::String),
        ),
        (
            "BootSourceOverrideEnabled",
            Some(json!(
                settings
                    .duration
                    .unwrap_or(BootSourceOverrideEnabled::Disabled)
            )),
        ),
        (
            "BootSourceOverrideTarget",
            settings.target.map(serde_json::Value::String),
        ),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value)))
    .collect()
}

/// Missing fields leave the override duration alone. Explicit null clears it.
fn parse_boot_override_duration(
    boot: Option<&serde_json::Value>,
) -> Result<Option<Option<BootSourceOverrideEnabled>>, &'static str> {
    const INVALID_DURATION: &str =
        "BootSourceOverrideEnabled must be Disabled, Once, Continuous, or null";

    boot.and_then(|boot| boot.get("BootSourceOverrideEnabled"))
        .map(|value| {
            if !value.is_string() && !value.is_null() {
                return Err(INVALID_DURATION);
            }
            match serde::Deserialize::deserialize(value) {
                Ok(Some(BootSourceOverrideEnabled::UnsupportedValue)) | Err(_) => {
                    Err(INVALID_DURATION)
                }
                Ok(duration) => Ok(duration),
            }
        })
        .transpose()
}

async fn get_system_collection<C: Callbacks>(State(state): State<BmcState<C>>) -> Response {
    if !state.system_state.collection_available {
        return http::not_found();
    }
    let members = state
        .system_state
        .systems()
        .iter()
        .map(|system| resource(&system.config.id).entity_ref())
        .collect::<Vec<_>>();
    collection().with_members(&members).into_ok_response()
}

fn boot_progress_model(progress: DpuBootProgress) -> super::schema::computer_system::BootProgress {
    use super::schema::computer_system::{BootProgress, BootProgressTypes};

    match progress {
        DpuBootProgress::Off => BootProgress::new().last_state(BootProgressTypes::None),
        DpuBootProgress::BootStarted(time) => BootProgress::new()
            .last_state(BootProgressTypes::OsBootStarted)
            .last_state_time(time),
        DpuBootProgress::Running(time) => BootProgress::new()
            .last_state(BootProgressTypes::OsRunning)
            .last_state_time(time),
    }
}

async fn get_system<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    use super::schema::computer_system::{
        Boot, ComputerSystem, HostSerialConsole, Links, SerialConsoleProtocol,
    };
    use super::schema::resource::PowerState as ResponsePowerState;
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    let config = &system_state.config;
    let resource = resource(&system_id);
    let power_state = system_state.state.power_state();
    let boot = system_state.boot_order().map(|order| {
        Boot::new().boot_order(order).boot_options(
            redfish::boot_option::collection(&system_id)
                .odata_id
                .as_ref(),
        )
    });
    let pcie_devices = config
        .chassis
        .iter()
        .flat_map(|id| state.chassis_state.find(id))
        .flat_map(|chassis| chassis.pcie_devices_resources())
        .map(|v| v.odata_id.into_owned())
        .collect::<Vec<_>>();
    let model = ComputerSystem {
        serial_number: config.serial_number.as_ref().map(|v| Some(v.to_string())),
        manufacturer: config.manufacturer.as_ref().map(|v| Some(v.to_string())),
        model: config.model.as_ref().map(|v| Some(v.to_string())),
        bios_version: config.bios_version.as_ref().map(|v| Some(v.to_string())),
        power_state: power_state.map(|v| match v {
            PowerState::On => Some(ResponsePowerState::On),
            PowerState::Off => Some(ResponsePowerState::Off),
            PowerState::PoweringOn => Some(ResponsePowerState::PoweringOn),
            PowerState::PoweringOff => Some(ResponsePowerState::PoweringOff),
            PowerState::Paused => Some(ResponsePowerState::Paused),
            PowerState::Sleeping => Some(ResponsePowerState::Sleeping),
            PowerState::Hibernating => Some(ResponsePowerState::Hibernating),
            PowerState::UnsupportedValue => None,
        }),
        boot_progress: state
            .update_service_state
            .dpu_boot_progress(power_state.is_none_or(|power_state| power_state == PowerState::On))
            .map(|progress| Some(boot_progress_model(progress))),
        bios: config.base_bios.as_ref().map(|_| {
            redfish::bios::resource(&system_id)
                .odata_id
                .into_owned()
                .into()
        }),
        ethernet_interfaces: config.eth_interfaces.as_ref().map(|_| {
            redfish::ethernet_interface::system_collection(&system_id)
                .odata_id
                .into_owned()
                .into()
        }),
        log_services: config.log_services.as_ref().map(|_| {
            redfish::log_service::system_collection(&system_id)
                .odata_id
                .into_owned()
                .into()
        }),
        storage: config.storage.as_ref().map(|_| {
            redfish::storage::system_collection(&system_id)
                .odata_id
                .into_owned()
                .into()
        }),
        processors: config.processors.as_ref().map(|_| {
            redfish::processor::system_collection(&system_id)
                .odata_id
                .into_owned()
                .into()
        }),
        memory: config.memory.as_ref().map(|_| {
            redfish::memory::system_collection(&system_id)
                .odata_id
                .into_owned()
                .into()
        }),
        secure_boot: config.secure_boot_available.then(|| {
            redfish::secure_boot::resource(&system_id)
                .odata_id
                .into_owned()
                .into()
        }),
        virtual_media: system_state.virtual_media().map(|_| {
            redfish::virtual_media::collection(&system_id)
                .odata_id
                .into_owned()
                .into()
        }),
        boot,
        ..ComputerSystem::new(
            resource.odata_id.as_ref(),
            resource.id.as_ref(),
            resource.name.as_ref(),
        )
    }
    .links(
        Links::new().chassis(
            config
                .chassis
                .iter()
                .map(|id| redfish::chassis::resource(id).odata_id.into_owned()),
        ),
    )
    .pcie_devices(pcie_devices);
    let mut document = model.into_json();
    // Bound actions are not emitted by the server schema generator yet.
    if config.callbacks.is_some() {
        document = document.patch(json!({"Actions": {"#ComputerSystem.Reset": {
            "target": reset_target(&system_id),
            "ResetType@Redfish.AllowableValues": ["On", "ForceOn", "GracefulShutdown", "ForceOff", "GracefulRestart", "ForceRestart", "PowerCycle"]
        }}}));
    }
    // This state is validated by the PATCH handler and can include vendor boot settings.
    let boot_source_override = boot_source_override_json(system_state.boot_source_override());
    if !boot_source_override.is_empty() {
        document = document.patch(json!({"Boot": boot_source_override}));
    }
    if config.boot_order_mode == BootOrderMode::ViaSettings {
        document = document.patch(
            state
                .service_root_state
                .vendor
                .settings_annotation(&resource),
        );
    }
    if matches!(config.oem, Oem::NvidiaBluefield) {
        document = document.patch(json!({"Oem": {"Nvidia": redfish::oem::nvidia::bluefield::resource(&system_id).entity_ref()}}));
    }
    // Bound actions are not emitted by the server schema generator yet.
    if matches!(config.oem, Oem::Hpe) && config.callbacks.is_some() {
        document = document.patch(json!({"Oem": {"Hpe": {
            "@odata.context": "/redfish/v1/$metadata#HpeComputerSystemExt.HpeComputerSystemExt",
            "@odata.type": "#HpeComputerSystemExt.v2_10_0.HpeComputerSystemExt",
            "Actions": {"#HpeComputerSystemExt.SystemReset": {
                "target": hpe_system_reset_target(&system_id),
                "ResetType@Redfish.AllowableValues": [HPE_AUX_CYCLE],
            }},
        }}}));
    }
    let port = system_state.state.serial_console_ssh_port();
    let serial_console = match (&config.serial_console, port) {
        (Some(console), Some(port)) => Some(console.with_ssh_port(port)),
        (Some(console), None) => Some(console.clone()),
        (None, Some(port)) => Some(redfish::serial_console::simulated_ssh(port)),
        (None, None) => None,
    };
    if let Some(console) = &serial_console {
        document = document.patch(json!({"SerialConsole": console.to_json()}));
    }
    if let Some(port) = system_state.state.serial_console_ipmi_port() {
        let mut console = HostSerialConsole::new().ipmi(
            SerialConsoleProtocol::new()
                .service_enabled(true)
                .port(i64::from(port)),
        );
        if serial_console.is_none() {
            // Legacy libredfish expects an SSH entry even on SOL-only systems.
            console = console.ssh(SerialConsoleProtocol::new().service_enabled(false));
        }
        document = document.patch(json!({"SerialConsole": console}));
    }
    document.into_ok_response()
}

async fn get_ethernet_interface<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, interface_id)): Path<(String, String)>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    system_state
        .config
        .eth_interfaces
        .iter()
        .flatten()
        .find(|eth| eth.id == interface_id)
        .map(|eth| eth.to_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_ethernet_interface_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    let members = system_state
        .config
        .eth_interfaces
        .iter()
        .flatten()
        .map(|eth| redfish::ethernet_interface::system_resource(&system_id, &eth.id).entity_ref())
        .collect::<Vec<_>>();
    redfish::ethernet_interface::system_collection(&system_id)
        .with_members(&members)
        .into_ok_response()
}

/// The system settings object of a system that takes boot order through it.
/// Writes apply at once, so it holds the current boot order.
async fn get_system_settings<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    use super::schema::computer_system::{Boot, ComputerSystem};
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    if system_state.config.boot_order_mode != BootOrderMode::ViaSettings {
        return http::not_found();
    }
    let odata_id = state
        .service_root_state
        .vendor
        .make_settings_odata_id(&resource(&system_id));
    let mut settings = ComputerSystem::new(odata_id, "Settings", "System Pending Settings");
    if let Some(order) = system_state.boot_order() {
        settings = settings.boot(Boot::new().boot_order(order));
    }
    settings.into_json().into_ok_response()
}

async fn patch_settings<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
    Json(patch_settings): Json<serde_json::Value>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    if let Some(boot) = patch_settings.get("Boot") {
        let duration = match parse_boot_override_duration(Some(boot)) {
            Ok(duration) => duration,
            Err(error) => return http::bad_request(error),
        };
        if let Some(new_boot_order) = boot
            .get("BootOrder")
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
        {
            match system_state.config.boot_order_mode {
                BootOrderMode::ViaSettings => {
                    system_state.state.boot.set_order(new_boot_order);
                }
                _ => {
                    return json!("Boot order setup must use ComputerSystem resource")
                        .into_response(StatusCode::BAD_REQUEST);
                }
            }
        }
        system_state
            .state
            .boot
            .patch_source(boot_source_patch(boot, duration));
    }
    if matches!(
        state.service_root_state.vendor,
        redfish::oem::BmcVendor::Ami
    ) {
        http::ok_no_content()
    } else {
        http::ok_success()
    }
}

async fn patch_system<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
    Json(patch_system): Json<serde_json::Value>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    let boot = patch_system.get("Boot");
    let duration = match parse_boot_override_duration(boot) {
        Ok(duration) => duration,
        Err(error) => return http::bad_request(error),
    };
    let response = if let Some(new_boot_order) = boot
        .and_then(|obj| obj.get("BootOrder"))
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(ToString::to_string)
                .collect()
        }) {
        match system_state.config.boot_order_mode {
            BootOrderMode::OrderedCollection => {
                system_state.state.boot.set_order(new_boot_order);
                if matches!(&state.oem_state, OemState::DellIdrac(_)) {
                    redfish::oem::dell::idrac::accepted_job(state.clone())
                } else {
                    http::ok_success()
                }
            }
            BootOrderMode::ViaSettings => json!("Boot order setup must use Settings resource")
                .into_response(StatusCode::BAD_REQUEST),
            BootOrderMode::Generic | BootOrderMode::WithIloSettings => {
                system_state.state.boot.set_order(new_boot_order);
                http::ok_success()
            }
        }
    } else {
        http::ok_success()
    };
    if let Some(boot) = boot {
        system_state
            .state
            .boot
            .patch_source(boot_source_patch(boot, duration));
    }
    response
}

async fn post_reset_system<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
    Json(mut power_request): Json<serde_json::Value>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    let Some(callbacks) = system_state.config.callbacks.as_ref() else {
        return http::not_found();
    };
    let Some(reset_type) = power_request
        .get_mut("ResetType")
        .map(std::mem::take)
        .and_then(|v| serde_json::from_value(v).ok())
    else {
        return json!("Valid ResetType is expected field in Reset action")
            .into_response(StatusCode::BAD_REQUEST);
    };

    // Reply with a failure if the power request is invalid for the current state.
    // Note: This logic is duplicated with that in machine-a-tron's MachineStateMachine, because
    // we don't want to block waiting for the power control implementation to reply. Doing so may
    // introduce a deadlock if the API server holds a lock on the row for this machine
    // while issuing a redfish call, and MachineStateMachine is blocked waiting for the row lock
    // to be released.
    match callbacks.computer_system_reset(reset_type).await {
        Ok(_) => {
            state.record_event(redfish::log_service::LogEntryDraft::reset_requested(
                &resource(&system_id).odata_id,
                reset_type,
            ));
            http::ok_success()
        }
        Err(ActionError::BadRequest(_)) => StatusCode::BAD_REQUEST.into_response(),
        Err(ActionError::Internal(_)) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// `HpeComputerSystemExt.SystemReset` with `ResetType` `AuxCycle`: iLO's AC power
/// cycle. iLO accepts it only while the system is off, so its clients force the
/// system off first. The effect on the host and its DPUs belongs to the backend,
/// see [`DeviceEffect::AuxPowerCycle`].
///
/// The precondition reads the power state the backend last published. A backend
/// that polls for it can be one poll behind a start made outside the BMC, and in
/// that window the mock accepts a request iLO would refuse. The effect itself
/// applies in any power state.
async fn post_hpe_system_reset<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
    request: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let supported = state
        .system_state
        .find(&system_id)
        .is_some_and(|system| matches!(system.config.oem, Oem::Hpe));
    let Some(callbacks) = state.callbacks.as_ref().filter(|_| supported) else {
        return http::not_found();
    };
    let Ok(Json(request)) = request else {
        return http::bad_request("SystemReset requires a JSON body");
    };
    if request.get("ResetType").and_then(serde_json::Value::as_str) != Some(HPE_AUX_CYCLE) {
        return http::bad_request("SystemReset requires a `ResetType` of `AuxCycle`");
    }
    if state.system_state.power_state() != Some(PowerState::Off) {
        return http::bad_request("AuxCycle requires the system to be powered off");
    }
    match callbacks.device_effect(DeviceEffect::AuxPowerCycle).await {
        Ok(()) => http::ok_success(),
        Err(ActionError::BadRequest(error)) => http::bad_request(&error.to_string()),
        Err(ActionError::Internal(error)) => {
            tracing::error!(%error, system_id, "HPE AuxCycle failed");
            http::redfish_error(StatusCode::INTERNAL_SERVER_ERROR, "AuxCycle failed")
        }
    }
}

async fn get_secure_boot<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    let secure_boot_enabled = system_state.state.secure_boot_enabled();
    redfish::secure_boot::builder(&redfish::secure_boot::resource(&system_id))
        .secure_boot_enable(secure_boot_enabled)
        .secure_boot_current_boot(if secure_boot_enabled {
            redfish::schema::secure_boot::SecureBootCurrentBootType::Enabled
        } else {
            redfish::schema::secure_boot::SecureBootCurrentBootType::Disabled
        })
        .into_json()
        .into_ok_response()
}

async fn patch_secure_boot<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
    Json(secure_boot_request): Json<serde_json::Value>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    if let Some(v) = secure_boot_request
        .get("SecureBootEnable")
        .and_then(serde_json::Value::as_bool)
    {
        system_state.state.set_secure_boot_enabled(v);
    }
    http::ok_success()
}

async fn get_boot_options_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    let Some(boot_options) = &system_state.config.boot_options else {
        return http::not_found();
    };
    let boot_options_order = match system_state.config.boot_order_mode {
        BootOrderMode::OrderedCollection => {
            // Some BMC clients infer the active first option from collection
            // order, so reflect a successfully applied BootOrder override.
            if let Some(boot_order) = system_state.state.boot.order() {
                let mut indices = (0..boot_options.len()).collect::<Vec<_>>();
                indices.sort_by_key(|&i| {
                    boot_order
                        .iter()
                        .enumerate()
                        .find(|(_, id)| *id == &boot_options[i].id)
                        .map(|(idx, _)| idx)
                        .unwrap_or(boot_options.len())
                });
                indices
            } else {
                (0..boot_options.len()).collect::<Vec<_>>()
            }
        }
        BootOrderMode::Generic | BootOrderMode::ViaSettings | BootOrderMode::WithIloSettings => {
            (0..boot_options.len()).collect()
        }
    };
    let members = boot_options_order
        .into_iter()
        .map(|idx| redfish::boot_option::resource(&system_id, &boot_options[idx].id).entity_ref())
        .collect::<Vec<_>>();
    redfish::boot_option::collection(&system_id)
        .with_members(&members)
        .into_ok_response()
}

/// A system that takes writes through settings objects advertises one on each
/// boot option too, which is where clients change the option's enablement.
async fn get_boot_option<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, boot_option_id)): Path<(String, String)>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    let Some(mut option) = system_state.boot_option(&boot_option_id) else {
        return http::not_found();
    };
    if system_state.config.boot_order_mode == BootOrderMode::ViaSettings {
        option = option.patch(
            state
                .service_root_state
                .vendor
                .settings_annotation(&redfish::boot_option::resource(&system_id, &boot_option_id)),
        );
    }
    option.into_ok_response()
}

/// A boot option's settings object. Writes apply at once, so it holds the
/// option's current values.
async fn get_boot_option_settings<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, boot_option_id)): Path<(String, String)>,
) -> Response {
    let Some(option) = state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.boot_option(&boot_option_id))
    else {
        return http::not_found();
    };
    let odata_id = state
        .service_root_state
        .vendor
        .make_settings_odata_id(&redfish::boot_option::resource(&system_id, &boot_option_id));
    let id = odata_id.rsplit('/').next().unwrap_or_default().to_owned();
    option
        .patch(json!({"@odata.id": odata_id, "Id": id}))
        .into_ok_response()
}

async fn patch_boot_option_settings<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, boot_option_id)): Path<(String, String)>,
    Json(patch_request): Json<serde_json::Value>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    if !system_state.patch_boot_option(&boot_option_id, patch_request) {
        return http::not_found();
    }
    if matches!(
        state.service_root_state.vendor,
        redfish::oem::BmcVendor::Ami
    ) {
        http::ok_no_content()
    } else {
        http::ok_success()
    }
}

/// Return the HPE iLO persistent boot-order resource.
async fn get_hpe_boot<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    let Some(boot_order) = system_state.state.boot.ilo_order() else {
        return http::not_found();
    };
    let resource = hpe_boot_resource(&system_id);
    super::schema::hpe_server_boot_settings::HpeServerBootSettings::new(
        resource.odata_id.as_ref(),
        resource.id.as_ref(),
        resource.name.as_ref(),
    )
    .boot_sources([])
    .default_boot_order(["PcieSlotNic", "PcieSlotStorage"])
    .persistent_boot_config_order(boot_order.entries(system_state.configured_boot_options()))
    .into_json()
    .into_ok_response()
}

/// Apply the HPE iLO persistent boot order staged through its settings resource.
async fn patch_hpe_boot_settings<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
    Json(request): Json<HpeBootSettingsPatch>,
) -> Response {
    let Some(boot_order) = state
        .system_state
        .find(&system_id)
        .and_then(|system| system.state.boot.ilo_order())
    else {
        return http::not_found();
    };
    boot_order.set(Some(request.persistent_boot_config_order));
    http::ok_success()
}

async fn get_log_services_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.config.log_services.as_ref())
        .map(|log_services| {
            let members = log_services
                .services()
                .iter()
                .map(|service| {
                    redfish::log_service::system_resource(&system_id, service.id()).entity_ref()
                })
                .collect::<Vec<_>>();
            redfish::log_service::system_collection(&system_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_log_service<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, log_service_id)): Path<(String, String)>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.config.log_services.as_ref())
        .and_then(|log_services| log_services.find(&log_service_id))
        .map(|log_service| {
            redfish::log_service::builder(&redfish::log_service::system_resource(
                &system_id,
                &log_service_id,
            ))
            .entries(
                redfish::log_service::system_entries_collection(&system_id, &log_service_id)
                    .odata_id
                    .as_ref(),
            )
            .capacity(
                log_service.capacity(),
                &redfish::log_service::system_clear_log_target(&system_id, &log_service_id),
            )
            .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn post_clear_log<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, log_service_id)): Path<(String, String)>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.config.log_services.as_ref())
        .and_then(|log_services| log_services.find(&log_service_id))
        .map(|log_service| {
            log_service.clear();
            http::ok_no_content()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_log_service_entries<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, log_service_id)): Path<(String, String)>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.config.log_services.as_ref())
        .and_then(|log_services| log_services.find(&log_service_id))
        .map(|log_service| {
            let collection =
                redfish::log_service::system_entries_collection(&system_id, &log_service_id);
            let mut response = collection
                .with_members(&log_service.entries(&collection))
                .patch(json!({
                    "Description": "Log services collection", // Required by libredfish
                }))
                .into_ok_response();
            if let Some(page_size) = log_service.page_size() {
                response
                    .extensions_mut()
                    .insert(redfish::query_router::PageSize(page_size));
            }
            response
        })
        .unwrap_or_else(http::not_found)
}

async fn get_log_service_entry<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, log_service_id, entry_id)): Path<(String, String, String)>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.config.log_services.as_ref())
        .and_then(|log_services| log_services.find(&log_service_id))
        .and_then(|log_service| {
            let collection =
                redfish::log_service::system_entries_collection(&system_id, &log_service_id);
            log_service.entry(&collection, &entry_id)
        })
        .map(|entry| entry.into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_storage_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.config.storage.as_ref())
        .map(|storage| {
            let members = storage
                .iter()
                .map(|storage| {
                    redfish::storage::system_resource(&system_id, &storage.id).entity_ref()
                })
                .collect::<Vec<_>>();
            redfish::storage::system_collection(&system_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_storage<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, storage_id)): Path<(String, String)>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.find_storage(&storage_id))
        .map(|storage| storage.to_json(&system_id).into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_processors_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.config.processors.as_ref())
        .map(|processors| {
            let members = processors
                .iter()
                .map(|processor| {
                    redfish::processor::system_resource(&system_id, &processor.id).entity_ref()
                })
                .collect::<Vec<_>>();
            redfish::processor::system_collection(&system_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_processor<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, processor_id)): Path<(String, String)>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.find_processor(&processor_id))
        .map(|processor| processor.to_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_processor_metrics<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, processor_id)): Path<(String, String)>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.find_processor(&processor_id))
        .map(|processor| processor.metrics_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_memory_collection<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.config.memory.as_ref())
        .map(|memory| {
            let members = memory
                .iter()
                .map(|memory| redfish::memory::system_resource(&system_id, &memory.id).entity_ref())
                .collect::<Vec<_>>();
            redfish::memory::system_collection(&system_id)
                .with_members(&members)
                .into_ok_response()
        })
        .unwrap_or_else(http::not_found)
}

async fn get_memory<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, memory_id)): Path<(String, String)>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.find_memory(&memory_id))
        .map(|memory| memory.to_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_memory_metrics<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path((system_id, memory_id)): Path<(String, String)>,
) -> Response {
    state
        .system_state
        .find(&system_id)
        .and_then(|system_state| system_state.find_memory(&memory_id))
        .map(|memory| memory.metrics_json().into_ok_response())
        .unwrap_or_else(http::not_found)
}

async fn get_bios<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    let settings = state
        .service_root_state
        .vendor
        .settings_annotation(&redfish::bios::resource(&system_id));
    state
        .system_state
        .find(&system_id)
        .and_then(SingleSystemState::bios_json)
        .map(|bios| bios.patch(settings).into_ok_response())
        .unwrap_or_else(http::not_found)
}

/// The BIOS settings object. Writes apply at once, so it holds the current
/// attributes.
async fn get_bios_settings<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    let Some(bios) = state
        .system_state
        .find(&system_id)
        .and_then(SingleSystemState::bios_json)
    else {
        return http::not_found();
    };
    let settings = redfish::Resource {
        odata_id: Cow::Owned(
            state
                .service_root_state
                .vendor
                .make_settings_odata_id(&redfish::bios::resource(&system_id)),
        ),
        odata_type: Cow::Borrowed(redfish::schema::bios::Bios::ODATA_TYPE),
        name: Cow::Borrowed("BIOS Pending Settings"),
        id: Cow::Borrowed("Settings"),
    };
    redfish::bios::builder(&settings)
        .with_attributes(bios["Attributes"].clone())
        .into_ok_response()
}

async fn patch_bios_settings<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
    Json(patch_bios_request): Json<serde_json::Value>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    system_state.state.bios.patch_settings(patch_bios_request);
    match system_state.state.bios.mode() {
        BiosMode::DellOem => redfish::oem::dell::idrac::accepted_job(state),
        BiosMode::Generic => http::ok_no_content(),
    }
}

/// Body libredfish posts to `Bios.ChangePassword`.
#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ChangeBiosPasswordRequest {
    password_name: String,
    old_password: String,
    new_password: String,
}

async fn change_bios_password_action<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
    Json(request): Json<ChangeBiosPasswordRequest>,
) -> Response {
    let Some(system_state) = state.system_state.find(&system_id) else {
        return http::not_found();
    };
    if system_state.config.base_bios.is_none() {
        return http::not_found();
    }
    if system_state.state.bios.passwords().change(
        request.password_name,
        &request.old_password,
        request.new_password,
    ) {
        http::ok_success()
    } else {
        http::bad_request("the old BIOS password does not match")
    }
}

/// libredfish posts an empty body, `{}` or `{"ResetType": "Reset"}` depending on the vendor,
/// so the body is not read.
async fn reset_bios_action<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(system_id): Path<String>,
) -> Response {
    // A system without a BIOS resource has nothing to reset, as GET Bios says with its 404.
    let Some(system_state) = state
        .system_state
        .find(&system_id)
        .filter(|system_state| system_state.config.base_bios.is_some())
    else {
        return http::not_found();
    };
    system_state.state.bios.reset_settings();
    http::ok_no_content()
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::header::CONTENT_TYPE;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;
    use tower_http::normalize_path::NormalizePathLayer;

    use super::*;
    use crate::test_support::{TestBmcConfig, TestCallbacks, create_test_bmc, host_info};
    use crate::{HardwareType, MachineRouterOptions};

    /// Reads one successful JSON response from the in-process mock router.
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
    async fn unsupported_and_empty_systems_collections_are_distinct() {
        for (systems, status) in [
            (None, StatusCode::NOT_FOUND),
            (Some(vec![]), StatusCode::OK),
        ] {
            let (_router, state) = create_test_bmc(
                &host_info(HardwareType::DeltaPowerShelf),
                TestBmcConfig::default(),
                "test-host-id".into(),
                false,
                MachineRouterOptions::default(),
            );
            let state = BmcState {
                system_state: Arc::new(SystemState::from_config(
                    Config { systems },
                    &MachineRouterOptions::default(),
                )),
                ..state
            };
            let router = Router::new()
                .route(
                    "/redfish/v1/Systems",
                    get(get_system_collection::<TestCallbacks>),
                )
                .with_state(state);
            let response = router
                .oneshot(
                    Request::builder()
                        .uri("/redfish/v1/Systems")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            if status == StatusCode::OK {
                let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let collection: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(collection["Members"], json!([]));
                assert_eq!(collection["Members@odata.count"], 0);
            }
        }
    }

    #[tokio::test]
    async fn published_power_state_only_changes_the_controlled_system() {
        let (router, state) = create_test_bmc(
            &host_info(HardwareType::NvidiaDgxGb300),
            TestBmcConfig::default(),
            "test-host-id".to_string(),
            false,
            MachineRouterOptions::default(),
        );
        assert!(state.system_state.set_power_state(PowerState::Off));
        for (system_id, expected) in [("HGX_Baseboard_0", None), ("System_0", Some(json!("Off")))] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/redfish/v1/Systems/{system_id}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body.get("PowerState"), expected.as_ref());
        }
    }

    #[tokio::test]
    async fn published_power_state_preserves_low_power_states_and_marks_unknown() {
        let (router, state) = create_test_bmc(
            &host_info(HardwareType::NvidiaDgxGb300),
            TestBmcConfig::default(),
            "test-host-id".to_string(),
            false,
            MachineRouterOptions::default(),
        );
        for (observation, expected) in [
            (PowerState::Paused, json!("Paused")),
            (PowerState::Sleeping, json!("Sleeping")),
            (PowerState::Hibernating, json!("Hibernating")),
            (PowerState::UnsupportedValue, serde_json::Value::Null),
        ] {
            assert!(state.system_state.set_power_state(observation));
            let body = get_json(&router, "/redfish/v1/Systems/System_0").await;
            assert_eq!(body.get("PowerState"), Some(&expected), "{observation:?}");
        }
    }

    #[tokio::test]
    async fn log_services_discovery_names_the_log_collection() {
        let (router, _) = create_test_bmc(
            &host_info(HardwareType::DellPowerEdgeR750),
            TestBmcConfig::default(),
            String::new(),
            false,
            MachineRouterOptions::default(),
        );
        let path = "/redfish/v1/Systems/System.Embedded.1/LogServices";
        let collection = get_json(&router, path).await;
        assert_eq!(collection["@odata.id"], path);
        assert_eq!(
            collection["@odata.type"],
            "#LogServiceCollection.LogServiceCollection"
        );
        assert_eq!(collection["Members@odata.count"], 1);
        let member = collection["Members"][0]["@odata.id"].as_str().unwrap();
        assert_eq!(member, format!("{path}/EventLog"));
        let service = get_json(&router, member).await;
        assert_eq!(service["Id"], "EventLog");
    }

    /// One POST to the in-process mock router with an empty JSON body.
    async fn post_empty(router: &Router, path: &str) -> StatusCode {
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    fn dell_router() -> (Router, BmcState<TestCallbacks>) {
        create_test_bmc(
            &host_info(HardwareType::DellPowerEdgeR750),
            TestBmcConfig::default(),
            String::new(),
            false,
            MachineRouterOptions::default(),
        )
    }

    #[tokio::test]
    async fn secure_boot_survives_snapshot_restore() {
        let (router, state) = dell_router();
        let system_id = state.system_state.primary_system_id().unwrap();
        let uri = redfish::secure_boot::resource(system_id).odata_id;
        let response = router
            .oneshot(
                Request::patch(uri.as_ref())
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"SecureBootEnable":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let snapshot = serde_json::to_value(state.persisted()).unwrap();
        assert_eq!(snapshot["systems"][system_id]["secure_boot_enabled"], true);

        let (router, restored) = dell_router();
        restored
            .restore_persisted(&serde_json::from_value(snapshot).unwrap())
            .unwrap();
        let secure_boot = get_json(&router, uri.as_ref()).await;
        assert_eq!(secure_boot["SecureBootEnable"], true);
        assert_eq!(secure_boot["SecureBootCurrentBoot"], "Enabled");
    }

    #[tokio::test]
    async fn invalid_boot_override_duration_rejects_the_entire_patch() {
        let (router, state) = dell_router();
        let system_id = "System.Embedded.1";
        let system_path = resource(system_id).odata_id;
        let settings_path = format!("{system_path}/Settings");
        let system = state.system_state.find(system_id).unwrap();
        let initial_order = system.state.boot.order();
        let initial_override = system.boot_source_override();

        for (path, mut boot) in [
            (
                system_path.as_ref(),
                json!({
                    "BootOrder": ["Boot0001"],
                    "BootSourceOverrideTarget": "Pxe",
                }),
            ),
            (
                settings_path.as_str(),
                json!({"BootSourceOverrideTarget": "Pxe"}),
            ),
        ] {
            for duration in [json!("Onse"), json!({"Once": null})] {
                boot["BootSourceOverrideEnabled"] = duration;
                let response = router
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(Method::PATCH)
                            .uri(path)
                            .header(CONTENT_TYPE, "application/json")
                            .body(Body::from(json!({"Boot": boot}).to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}: {boot}");
                assert_eq!(system.state.boot.order(), initial_order, "{path}: {boot}");
                assert_eq!(
                    system.boot_source_override(),
                    initial_override,
                    "{path}: {boot}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_system_without_an_override_reports_it_disabled() {
        let (router, state) = dell_router();
        let system_id = "System.Embedded.1";
        assert_eq!(
            state
                .system_state
                .find(system_id)
                .unwrap()
                .boot_source_override()
                .duration,
            None
        );
        let system = get_json(&router, &resource(system_id).odata_id).await;
        assert_eq!(system["Boot"]["BootSourceOverrideEnabled"], "Disabled");
    }

    /// A reset or boot-override reply is a success the driver backend's
    /// Redfish client decodes. An empty object is neither the requested
    /// resource nor a success message, so the client reports the completed
    /// request as an invalid response.
    #[tokio::test]
    async fn reset_and_boot_override_replies_decode_as_successes() {
        let (router, _state) = dell_router();
        let system_id = "System.Embedded.1";
        for (method, path, body) in [
            (
                Method::POST,
                reset_target(system_id),
                json!({"ResetType": "ForceRestart"}),
            ),
            (
                Method::PATCH,
                resource(system_id).odata_id.to_string(),
                json!({"Boot": {
                    "BootSourceOverrideEnabled": "Once",
                    "BootSourceOverrideTarget": "Pxe",
                }}),
            ),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method.clone())
                        .uri(&path)
                        .header(CONTENT_TYPE, "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let headers = response.headers().clone();
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            let url = url::Url::parse(&format!("https://192.0.2.1{path}")).unwrap();
            if let Err(error) =
                nv_redfish::bmc_http::decode_modification::<()>(&url, status, &headers, &body)
            {
                panic!("{method} {path}: {error}");
            }
        }
    }

    #[tokio::test]
    async fn the_system_advertises_its_reset_action() {
        let (router, _) = dell_router();
        let system_id = "System.Embedded.1";
        let system = get_json(&router, &resource(system_id).odata_id).await;
        let action = &system["Actions"]["#ComputerSystem.Reset"];
        assert_eq!(action["target"], reset_target(system_id));
        assert!(
            action["ResetType@Redfish.AllowableValues"]
                .as_array()
                .unwrap()
                .contains(&json!("ForceOff"))
        );
    }

    #[tokio::test]
    async fn the_log_service_states_its_bound_and_clears_on_request() {
        let (router, state) = dell_router();
        let service_path = "/redfish/v1/Systems/System.Embedded.1/LogServices/EventLog";
        let service = get_json(&router, service_path).await;
        assert_eq!(service["OverWritePolicy"], "WrapsWhenFull");
        assert_eq!(
            service["MaxNumberOfRecords"],
            redfish::log_service::DEFAULT_MAX_RECORDS
        );
        let target = service["Actions"]["#LogService.ClearLog"]["target"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            target,
            format!("{service_path}/Actions/LogService.ClearLog")
        );

        let entries_path = format!("{service_path}/Entries");
        let system = "/redfish/v1/Systems/System.Embedded.1";
        state.record_log(redfish::log_service::LogEntryDraft::powered_on(system));
        assert_eq!(
            get_json(&router, &entries_path).await["Members@odata.count"],
            2
        );

        assert_eq!(post_empty(&router, &target).await, StatusCode::NO_CONTENT);
        assert_eq!(
            get_json(&router, &entries_path).await["Members@odata.count"],
            0
        );
        let (_, reused) = state.record_log(redfish::log_service::LogEntryDraft::powered_on(system));
        assert_eq!(
            reused.as_deref(),
            Some(format!("{entries_path}/0").as_str()),
            "a cleared log numbers from zero again"
        );
        assert_eq!(
            post_empty(
                &router,
                "/redfish/v1/Systems/System.Embedded.1/LogServices/Missing/Actions/LogService.ClearLog"
            )
            .await,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn storage_discovery_names_the_storage_collection() {
        let (router, _) = create_test_bmc(
            &host_info(HardwareType::DellPowerEdgeR750),
            TestBmcConfig::default(),
            String::new(),
            false,
            MachineRouterOptions::default(),
        );
        let path = "/redfish/v1/Systems/System.Embedded.1/Storage";
        let collection = get_json(&router, path).await;
        assert_eq!(collection["@odata.id"], path);
        assert_eq!(
            collection["@odata.type"],
            "#StorageCollection.StorageCollection"
        );
        let members = collection["Members"].as_array().unwrap();
        assert!(
            members.is_empty(),
            "the fixture advertises an empty Storage collection"
        );
        assert_eq!(collection["Members@odata.count"], 0);
    }

    #[tokio::test]
    async fn storage_resource_links_drives_hosted_by_its_enclosures() {
        let (router, _) = create_test_bmc(
            &host_info(HardwareType::GenericSupermicro),
            TestBmcConfig::default(),
            String::new(),
            false,
            MachineRouterOptions::default(),
        );
        let collection = get_json(&router, "/redfish/v1/Systems/Self/Storage").await;
        let members = collection["Members"].as_array().unwrap();
        assert_eq!(members.len(), 1);
        let member = members[0]["@odata.id"].as_str().unwrap().to_owned();
        assert_eq!(member, "/redfish/v1/Systems/Self/Storage/NVMeSSD");

        let storage = get_json(&router, &member).await;
        assert_eq!(storage["Id"], "NVMeSSD");
        assert_eq!(storage["Status"]["Health"], "OK");
        let drives = storage["Drives"].as_array().unwrap();
        assert_eq!(drives.len(), 8);
        assert_eq!(storage["Drives@odata.count"], 8);
        assert_eq!(
            drives.first().unwrap()["@odata.id"],
            "/redfish/v1/Chassis/NVMeSSD.0.Group.0.StorageBackplane/Drives/Disk.Bay.0"
        );
        assert_eq!(
            drives.last().unwrap()["@odata.id"],
            "/redfish/v1/Chassis/NVMeSSD.0.Group.1.StorageBackplane/Drives/Disk.Bay.3"
        );
        let enclosures = storage["Links"]["Enclosures"].as_array().unwrap();
        assert_eq!(
            enclosures
                .iter()
                .map(|enclosure| enclosure["@odata.id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "/redfish/v1/Chassis/NVMeSSD.0.Group.0.StorageBackplane",
                "/redfish/v1/Chassis/NVMeSSD.0.Group.1.StorageBackplane",
            ]
        );
    }

    #[tokio::test]
    async fn unknown_storage_resources_are_not_found() {
        let (router, _) = create_test_bmc(
            &host_info(HardwareType::GenericSupermicro),
            TestBmcConfig::default(),
            String::new(),
            false,
            MachineRouterOptions::default(),
        );
        for path in [
            "/redfish/v1/Systems/Self/Storage/Missing",
            "/redfish/v1/Systems/Missing/Storage/NVMeSSD",
        ] {
            assert_eq!(
                get_status(&router, path).await,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
    }

    /// HPE OEM ordering round-trips without corrupting standard BootOption IDs.
    async fn post_json(router: &Router, path: &str, body: &str) -> StatusCode {
        router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    /// iLO's AC power cycle is advertised under `Oem.Hpe.Actions`, where nv-redfish
    /// looks for it, and served at the path libredfish posts to. iLO refuses it
    /// unless the system is off, and an accepted request reaches the backend as one
    /// device effect that leaves the system off for the controller to power on.
    #[tokio::test]
    async fn hpe_aux_cycle_needs_the_system_off_and_reaches_the_backend() {
        let (router, state) = create_test_bmc(
            &host_info(HardwareType::HpeProliantDl380aGen11),
            TestBmcConfig::default(),
            "test-host-id".into(),
            false,
            MachineRouterOptions::default(),
        );
        let target = hpe_system_reset_target("1");
        let system = get_json(&router, "/redfish/v1/Systems/1").await;
        let action = &system["Oem"]["Hpe"]["Actions"]["#HpeComputerSystemExt.SystemReset"];
        assert_eq!(action["target"], json!(target));
        assert_eq!(
            action["ResetType@Redfish.AllowableValues"],
            json!(["AuxCycle"])
        );
        let effects = |state: &BmcState<TestCallbacks>| {
            state
                .callbacks
                .as_ref()
                .unwrap()
                .effects
                .lock()
                .unwrap()
                .len()
        };
        const AUX_CYCLE: &str = r#"{"ResetType":"AuxCycle"}"#;

        assert!(state.system_state.set_power_state(PowerState::On));
        assert_eq!(
            post_json(&router, &target, AUX_CYCLE).await,
            StatusCode::BAD_REQUEST,
            "a system that is on"
        );
        assert_eq!(effects(&state), 0);

        assert!(state.system_state.set_power_state(PowerState::Off));
        for (scenario, body) in [
            ("another reset type", r#"{"ResetType":"ColdBoot"}"#),
            ("the standard reset type", r#"{"ResetType":"ForceRestart"}"#),
            ("no reset type", "{}"),
            ("malformed JSON", "{"),
        ] {
            assert_eq!(
                post_json(&router, &target, body).await,
                StatusCode::BAD_REQUEST,
                "{scenario}"
            );
            assert_eq!(effects(&state), 0, "{scenario}");
        }

        assert_eq!(post_json(&router, &target, AUX_CYCLE).await, StatusCode::OK);
        assert_eq!(effects(&state), 1);
        let system = get_json(&router, "/redfish/v1/Systems/1").await;
        assert_eq!(system["PowerState"], json!("Off"));
    }

    /// Only an HPE system advertises or serves the HPE action.
    #[tokio::test]
    async fn other_vendors_have_no_hpe_system_reset() {
        let (router, state) = dell_router();
        assert!(state.system_state.set_power_state(PowerState::Off));
        let system = get_json(&router, "/redfish/v1/Systems/System.Embedded.1").await;
        assert!(system["Oem"]["Hpe"].is_null());
        assert_eq!(
            post_json(
                &router,
                &hpe_system_reset_target("System.Embedded.1"),
                r#"{"ResetType":"AuxCycle"}"#,
            )
            .await,
            StatusCode::NOT_FOUND
        );
        assert!(
            state
                .callbacks
                .as_ref()
                .unwrap()
                .effects
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn hpe_boot_order_is_persisted_separately_from_standard_boot_order() {
        let create_bmc = || {
            create_test_bmc(
                &host_info(HardwareType::HpeProliantDl380aGen11),
                TestBmcConfig::default(),
                "test-host-id".to_string(),
                false,
                MachineRouterOptions::default(),
            )
        };
        let (router, state) = create_bmc();
        let router = router.layer(NormalizePathLayer::trim_trailing_slash());
        let system_state = state.system_state.find("1").unwrap();
        let boot_path = hpe_boot_resource("1").odata_id;
        let initial = get_json(&router, &boot_path).await;
        assert_eq!(
            initial["PersistentBootConfigOrder"],
            json!(["NIC.BootOption.Boot0000", "HD.BootOption.Boot0001",])
        );
        assert_eq!(
            system_state.resolve_persistent_boot_selection(),
            Some(BootOptionKind::Network)
        );

        let updated_order = json!([
            "HD.BootOption.Boot9999",
            "NIC.BootOption.Boot0001",
            "HD.BootOption.Boot0001",
            "NIC.BootOption.Boot0000",
        ]);
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri(format!("{boot_path}settings/"))
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"PersistentBootConfigOrder": updated_order}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let updated = get_json(&router, &boot_path).await;
        assert_eq!(updated["PersistentBootConfigOrder"], updated_order);
        assert_eq!(
            system_state.resolve_persistent_boot_selection(),
            Some(BootOptionKind::Disk)
        );
        let system = get_json(&router, &resource("1").odata_id).await;
        assert_eq!(system["Boot"]["BootOrder"], json!(["Boot0000", "Boot0001"]));

        let snapshot = serde_json::to_value(state.system_state.persisted()).unwrap();
        assert_eq!(snapshot["1"]["hpe_boot_order"], updated_order);
        let (router, restored) = create_bmc();
        restored
            .system_state
            .restore_persisted(&serde_json::from_value(snapshot).unwrap());
        let router = router.layer(NormalizePathLayer::trim_trailing_slash());
        let restored_order = get_json(&router, &boot_path).await;
        assert_eq!(restored_order["PersistentBootConfigOrder"], updated_order);
    }

    #[tokio::test]
    async fn ilo_boot_settings_require_the_configured_boot_order_mode() {
        use redfish::oem::BmcVendor;

        for (hardware, vendor, system_id, expected) in [
            (
                HardwareType::DellPowerEdgeR750,
                BmcVendor::Hpe,
                "System.Embedded.1",
                StatusCode::NOT_FOUND,
            ),
            (
                HardwareType::HpeProliantDl380aGen11,
                BmcVendor::Dell,
                "1",
                StatusCode::OK,
            ),
        ] {
            let (_, state) = create_test_bmc(
                &host_info(hardware),
                TestBmcConfig::default(),
                "test-host-id".to_string(),
                false,
                MachineRouterOptions::default(),
            );
            let router = add_routes(Router::new(), vendor, &state.system_state).with_state(state);
            let resource = hpe_boot_resource(system_id);
            let response = router
                .oneshot(
                    Request::builder()
                        .uri(resource.odata_id.trim_end_matches('/'))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{vendor:?} {system_id}");
        }
    }

    #[tokio::test]
    async fn running_ipmi_sim_advertises_sol_only_on_the_controlled_system() {
        let (router, state) = create_test_bmc(
            &host_info(HardwareType::SupermicroGb300Nvl),
            TestBmcConfig::default(),
            "test-sol".into(),
            false,
            MachineRouterOptions::default(),
        );
        state
            .account_service_state
            .change_factory_default_password("password");
        let router = router.layer(NormalizePathLayer::trim_trailing_slash());
        let path = "/redfish/v1/Systems/System_0";
        let baseline = get_json(&router, path).await["SerialConsole"].clone();
        let sim = crate::ipmi_sim::start(
            &state,
            crate::ipmi_sim::IpmiSimConfig {
                stable_id: "test-sol".into(),
                console_prompt: "BMC>".into(),
            },
            None,
        )
        .await
        .unwrap();
        let running = get_json(&router, path).await;
        assert_eq!(running["SerialConsole"]["IPMI"]["Port"], sim.port);
        assert_eq!(running["SerialConsole"]["IPMI"]["ServiceEnabled"], true);
        assert_eq!(running["SerialConsole"]["SSH"], baseline["SSH"]);
        assert!(
            get_json(&router, "/redfish/v1/Systems/HGX_Baseboard_0")
                .await
                .get("SerialConsole")
                .is_none()
        );
        drop(sim);
        assert_eq!(get_json(&router, path).await["SerialConsole"], baseline);
    }

    #[tokio::test]
    async fn simulated_ssh_port_can_be_added_without_profile_serial_console_data() {
        let (router, state) = create_test_bmc(
            &host_info(HardwareType::LenovoGB300Nvl),
            TestBmcConfig::default(),
            "test-host-id".to_string(),
            false,
            MachineRouterOptions::default(),
        );
        let router = router.layer(NormalizePathLayer::trim_trailing_slash());

        assert!(!state.has_enabled_ssh_serial_console());
        assert!(!state.set_serial_console_ssh_port(Some(3222)));
        assert!(state.set_simulated_serial_console_ssh_port(Some(3222)));

        for system_id in ["HGX_Baseboard_0", "System_0"] {
            let system = get_json(&router, &resource(system_id).odata_id).await;
            assert_eq!(system["SerialConsole"]["SSH"]["ServiceEnabled"], true);
            assert_eq!(system["SerialConsole"]["SSH"]["Port"], 3222);
            assert_eq!(system["SerialConsole"]["IPMI"]["ServiceEnabled"], false);
        }
    }
    /// The `Bios` resource path of the host's system.
    async fn bios_path(router: &Router) -> String {
        let systems = get_json(router, "/redfish/v1/Systems").await;
        for member in systems["Members"].as_array().unwrap() {
            let path = format!("{}/Bios", member["@odata.id"].as_str().unwrap());
            let response = router
                .clone()
                .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            if response.status() == StatusCode::OK {
                return path;
            }
        }
        panic!("no system serves a Bios resource");
    }

    #[tokio::test]
    async fn dell_bios_tpm_clear_reports_enabled_and_returns_a_job() {
        let (router, _) = dell_router();
        let bios = bios_path(&router).await;
        let settings = format!("{bios}/Settings");

        for (requested, expected) in [("Disabled", "Disabled"), ("Clear", "Enabled")] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::PATCH)
                        .uri(&settings)
                        .header(CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({"Attributes": {"Tpm2Hierarchy": requested}}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let job = response.headers()[axum::http::header::LOCATION]
                .to_str()
                .unwrap();
            assert!(job.starts_with("/redfish/v1/Managers/iDRAC.Embedded.1/Jobs/JID_"));
            assert_eq!(
                get_json(&router, &bios).await["Attributes"]["Tpm2Hierarchy"],
                expected
            );
        }
    }

    #[tokio::test]
    async fn bios_actions_need_a_system_with_a_bios() {
        let (router, _) = create_test_bmc(
            &host_info(HardwareType::WiwynnGB200Nvl),
            TestBmcConfig::default(),
            "test-host-id".to_string(),
            false,
            MachineRouterOptions::default(),
        );
        let bios_system = bios_path(&router).await.replace("/Bios", "");
        let change_password = json!({
            "PasswordName": "AdminPassword",
            "OldPassword": "",
            "NewPassword": "first",
        });
        for (scenario, system, expected) in [
            ("a system with a BIOS", bios_system.as_str(), [204, 200]),
            (
                "a system without a BIOS",
                "/redfish/v1/Systems/HGX_Baseboard_0",
                [404, 404],
            ),
            (
                "an unknown system",
                "/redfish/v1/Systems/NoSuchSystem",
                [404, 404],
            ),
        ] {
            for (action, body, expected) in [
                ("ResetBios", json!({}), expected[0]),
                ("ChangePassword", change_password.clone(), expected[1]),
            ] {
                let response = router
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri(format!("{system}/Bios/Actions/Bios.{action}"))
                            .header(CONTENT_TYPE, "application/json")
                            .body(Body::from(body.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), expected, "{scenario}: {action}");
            }
        }
    }
}
