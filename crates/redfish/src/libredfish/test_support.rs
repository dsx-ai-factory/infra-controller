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

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use carbide_secrets::credentials::{CredentialReader, Credentials};
use carbide_secrets::test_support::credentials::TestCredentialManager;
use chrono::Utc;
use libredfish::model::certificate::Certificate;
use libredfish::model::component_integrity::{ComponentIntegrities, ComponentIntegrity};
use libredfish::model::oem::nvidia_dpu::{HostPrivilegeLevel, NicMode};
use libredfish::model::secure_boot::SecureBootMode;
use libredfish::model::sensor::GPUSensors;
use libredfish::model::service_root::{RedfishVendor, ServiceRoot};
use libredfish::model::software_inventory::SoftwareInventory;
use libredfish::model::storage::Drives;
use libredfish::model::task::{Task, TaskState};
use libredfish::model::update_service::{ComponentType, TransferProtocolType, UpdateService};
use libredfish::model::{ODataId, ODataLinks};
use libredfish::standard::RedfishStandard;
use libredfish::{
    Assembly, BossController, Chassis, Collection, EnabledDisabled, JobState, ManagerResetType,
    NetworkAdapter, PowerState, Redfish, RedfishError, Resource, SpxNicModelAndName,
    SystemPowerControl,
};
use mac_address::MacAddress;

use crate::libredfish::{RedfishAuth, RedfishClientCreationError, RedfishClientPool};

const TRIGGER_EVIDENCE_TASK_ID: &str = "SpdmTriggerEvidenceTaskId";

/// Wraps a test client with the production decorator so callers can check the
/// operation and result reported by their libredfish adapter.
pub fn instrument_client(
    client: Box<dyn Redfish>,
    instrumentation: carbide_instrument::Instrumentation,
) -> Box<dyn Redfish> {
    Box::new(super::instrumented::InstrumentedRedfish::new(
        client,
        Vec::new(),
        instrumentation,
    ))
}

/// An intercepted reset request whose response is supplied by the test.
#[derive(Debug)]
pub struct BmcFactoryResetRequest {
    pub host: String,
    pub respond: tokio::sync::oneshot::Sender<Result<(), RedfishError>>,
}

#[derive(Default)]
struct RedfishSimState {
    hosts: HashMap<String, RedfishSimHostState>,
    users: HashMap<String, String>,
    ipmi_accounts: HashSet<String>,
    fw_version: Arc<String>,
    firmware_upload_delay: Option<Duration>,
    reject_next_simple_update: bool,
    /// Number of firmware images the simulator accepted, through any of the
    /// upload calls.
    firmware_upload_count: usize,
    /// When set, every firmware update task reads as failed (`Exception`).
    firmware_task_fails: bool,
    secure_boot: AtomicBool,
    no_component_integrities: bool,
    firmware_for_component_error: bool,
    /// Task IDs that `get_task` reports as `Running`, with their `PercentComplete`.
    running_tasks: HashMap<String, Option<u32>>,
    get_task_trigger_evidence_returns_exception: bool,
    evidence_collection_running: bool,
    evidence_collection_requests: Vec<(String, String)>,
    task_cancellation_requests: Vec<String>,
    cancelling_evidence_tasks: HashSet<String>,
    next_task_cancel_error: Option<RedfishError>,
    next_task_lookup_error: Option<RedfishError>,
    task_http_errors: HashMap<String, http::StatusCode>,
    machine_setup_bios_job_id: Option<String>,
    is_bios_setup: Option<bool>,
    default_lockdown: Option<EnabledDisabled>,
    boss_controller: Option<BossController>,
    next_boss_controller_error: Option<RedfishError>,
    /// Override whether `lockdown_bmc` changes the observed state. `None`
    /// preserves the normal successful behavior; `Some(false)` models a BMC
    /// accepting the write without applying the requested policy.
    lockdown_bmc_applies: Option<bool>,
    /// Override whether the full `lockdown` changes the observed state, with
    /// the same semantics as `lockdown_bmc_applies`.
    lockdown_applies: Option<bool>,
    next_lockdown_status_error: Option<RedfishError>,
    next_lockdown_status: Option<libredfish::Status>,
    next_lockdown_bmc_error: Option<(EnabledDisabled, String)>,
    /// Fail one power-state read without changing the host's actual power.
    next_power_state_error: Option<(usize, String)>,
    next_onboard_nics_error: Option<String>,
    /// Fail the next matching power action before changing the host's power.
    next_power_action_error: Option<(SystemPowerControl, RedfishError)>,
    /// Delay one matching power action before applying or recording it.
    next_power_action_delay: Option<(
        SystemPowerControl,
        Duration,
        tokio::sync::oneshot::Sender<()>,
    )>,
    /// Value of `ac_powercycle_supported_by_power`. Defaults to `false`.
    ac_powercycle_supported: bool,
    next_chassis_reset_error: Option<RedfishError>,
    next_bmc_reset_error: Option<RedfishError>,
    next_bmc_factory_reset: Option<tokio::sync::oneshot::Sender<BmcFactoryResetRequest>>,
    next_ipmi_access_error: Option<String>,
    job_state_sequence: VecDeque<JobState>,
    next_job_state_error: Option<RedfishError>,
    /// Offset (in seconds) applied to the BMC `DateTime` returned by
    /// `get_manager`, relative to the controller's `Utc::now()`. Defaults to 0
    /// (perfectly in sync); tests set it to simulate a BMC clock that is out of
    /// sync to exercise the time-sync reset/retry path.
    bmc_time_offset_seconds: i64,
    /// Explicit log responses let tests exercise restart verification without
    /// changing the default unsupported behavior of unrelated fixtures.
    bmc_event_log: Option<Vec<libredfish::model::sel::LogEntry>>,
    /// When enabled, powered-off hosts report the stable BlueField-3
    /// StandbyOffline state as `Paused`.
    paused_when_off: bool,
    /// When enabled, successful `ForceRestart` requests leave power unchanged.
    force_restart_leaves_power_unchanged: bool,
    /// Number of `get_tasks` or `get_power_state` calls to fail after a BMC
    /// reset, modelling the interval before the BMC is reachable again.
    bmc_reset_unavailable_polls: usize,
    /// Records every call to `RedfishClientPool::create_client` so tests can
    /// assert what vendor was passed at each call site.
    create_client_calls: Vec<CreateClientCall>,
    /// When set, `change_password` fails with
    /// [`RedfishError::PasswordChangeRequired`] to model a factory BMC (e.g.
    /// Viking) that refuses the by-username change until the initial
    /// change-on-first-use has been done -- the case the `AMI`/`LenovoGB300`
    /// rotation path handles by retrying `change_password_by_id("2")`.
    password_change_required: bool,
    /// Optional account URI returned with [`RedfishError::PasswordChangeRequired`].
    password_change_required_account_uri: Option<String>,
    /// When set, overrides the `Vendor` field returned by `get_service_root`.
    /// Tests set it to an unrecognized value to force `probe_bmc_vendor` down
    /// the Chassis `Manufacturer` fallback path.
    service_root_vendor: Option<String>,
    /// When set, overrides the `Product` field returned by `get_service_root`.
    /// Tests use this to model a specific DPU generation.
    service_root_product: Option<String>,
    systems_collection_uri: Option<String>,
    resources: HashMap<String, String>,
    resource_requests: Vec<String>,
    resource_failures: HashSet<String>,
    /// When set, overrides the `Manufacturer` returned by `get_chassis`, so
    /// tests can drive `probe_bmc_vendor`'s Lite-On/Delta chassis fallback.
    chassis_manufacturer: Option<String>,
    platform_actions: Vec<RedfishSimPlatformAction>,
    /// Lossless `machine_setup_status` target observations. These reads stay
    /// separate from mutating platform actions and preserve both `Pair` fields.
    machine_setup_status_targets: HashMap<String, Vec<Option<RedfishSimBootInterfaceRef>>>,
    /// Opt-in authentication enforcement. Off by default so existing tests
    /// (which pass arbitrary or anonymous credentials) are undisturbed. When on,
    /// `get_accounts`, `change_password`, `change_password_by_id`,
    /// `get_systems`, and `get_power_state` return `401` unless the client was
    /// created with a `Direct` credential whose password matches the seeded
    /// `users` entry. This makes credential selection and rejection observable
    /// in callers such as the credential probes in `bmc_accounts`.
    enforce_auth: bool,
    auth_attempts: Vec<RedfishSimAuthAttempt>,
    /// When set, `get_accounts` fails with a non-authentication transport error
    /// (`503`), so callers' error-propagation paths can be exercised distinctly
    /// from an unauthorized rejection.
    get_accounts_error: bool,
    /// Opt-in password-reuse policy. When on, a password *change* whose new
    /// value equals the account's current password is rejected (`400`), modeling
    /// the real BMCs that refuse a same-value change -- the exact behavior BMC
    /// credential rotation's crash recovery must avoid triggering.
    reject_password_reuse: bool,
    /// When set, every password *change* fails with a
    /// [`RedfishError::GenericError`] carrying this message (tests seed it with a
    /// secret to assert redaction end to end). Takes precedence over the auth
    /// and reuse checks so it can model a change that fails after authenticating.
    change_password_error: Option<String>,
    /// When set, every `change_uefi_password` fails with a
    /// [`RedfishError::GenericError`] carrying this message, modeling a BIOS that
    /// rejects the UEFI password change (e.g. every current-password candidate is
    /// wrong). Tests seed it with a secret to assert the recorded rotation error
    /// is password-redacted, and to exercise the quarantine-and-return-to-Ready
    /// path in host UEFI rotation.
    uefi_password_change_error: Option<String>,
    /// When set, every `RedfishClientPool::create_client` fails with a
    /// [`RedfishError::GenericError`] carrying this message, modeling a
    /// transient client-creation failure (credential store, TCP, or the
    /// vendor probe).
    create_client_error: Option<String>,
    /// Optional latency for the three phases of SPDM attester discovery.
    create_client_delay: Duration,
    /// Gate one successful creation across this simulator; failed attempts leave the gate armed.
    next_client_pause: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    service_root_delay: Duration,
    component_integrities_delay: Duration,
    /// Observe and pause one UEFI password change while a test changes the
    /// site target.
    uefi_password_change_pause: Option<(
        tokio::sync::oneshot::Sender<String>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    /// BIOS attribute map returned by `bios()`, which is empty when unset: a
    /// DPU then exposes no UEFI password to set.
    bios_attributes: Option<HashMap<String, serde_json::Value>>,
    /// Optional ComputerSystem identifier used to drive platform classification.
    system_id: Option<String>,
    /// Physical-port MAC addresses exposed through the adapter Ports collection.
    network_adapter_port_mac_addresses: Vec<MacAddress>,
    /// Chassis linked from the simulated ComputerSystem.
    system_chassis_ids: Vec<String>,
}

/// Build the `HTTPErrorCode` a real BMC would return for a rejected request, so
/// [`RedfishError::is_unauthorized`] (and callers keying off the status) behave
/// as they do against hardware.
fn sim_http_error(status: http::StatusCode, url: &str, body: &str) -> RedfishError {
    RedfishError::HTTPErrorCode {
        url: url.to_string(),
        status_code: status,
        response_body: body.to_string(),
    }
}

/// Snapshot of a single `RedfishClientPool::create_client` invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateClientCall {
    pub host: String,
    pub vendor: Option<RedfishVendor>,
    /// Which [`RedfishAuth`] variant the caller supplied, so tests can pin
    /// routing decisions (e.g. established traffic authenticating by key).
    pub auth: RedfishAuthKind,
    /// For [`RedfishAuth::Key`], the key's string form, so tests can pin
    /// WHICH credential the caller named, not just the auth class.
    pub auth_key: Option<String>,
}

/// Discriminant of [`RedfishAuth`], recorded per `create_client` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedfishAuthKind {
    Anonymous,
    Key,
    Direct,
}

impl From<&RedfishAuth> for RedfishAuthKind {
    fn from(auth: &RedfishAuth) -> Self {
        match auth {
            RedfishAuth::Anonymous => RedfishAuthKind::Anonymous,
            RedfishAuth::Key(_) => RedfishAuthKind::Key,
            RedfishAuth::Direct(..) => RedfishAuthKind::Direct,
        }
    }
}

/// Credential and result observed when the simulator checks direct authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedfishSimAuthAttempt {
    pub credentials: Credentials,
    pub authorized: bool,
}

#[derive(Debug)]
struct RedfishSimHostState {
    power: PowerState,
    power_action_pause: Option<(
        SystemPowerControl,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    onboard_nics: Option<EnabledDisabled>,
    lockdown: libredfish::EnabledDisabled,
    actions: Vec<RedfishSimAction>,
    boot_interface_targets: Vec<Option<RedfishSimBootInterfaceRef>>,
    /// Whether this host's `HttpDev1` UEFI HTTP-boot device is enabled in BIOS.
    /// Defaults to `true` (the steady state after `machine_setup`): the boot
    /// device is present, so `set_boot_order_dpu_first` can promote it and
    /// `is_boot_order_setup` reports the order as configured. Tests flip it to
    /// `false` via [`RedfishSim::set_http_dev1_reverted`] to model a NIC-mode
    /// reboot de-enumerating the BlueField, which reverts the attribute to the
    /// onboard default; only a fresh `machine_setup` re-enables it. Per-host so
    /// one host's de-enumeration (or recovery) doesn't bleed into the others.
    http_dev1_enabled: bool,
    /// Whether this host reports its boot order as configured. `None` defers to
    /// the default (`true`); `set_boot_order_dpu_first` records it as
    /// `Some(http_dev1_enabled)` -- the reorder only "sticks" while the HTTP
    /// boot device is present -- and `set_is_boot_order_setup` forces it.
    /// Per-host so one host's boot-order state can't flip another host's
    /// `is_boot_order_setup` check.
    is_boot_order_setup: Option<bool>,
    bmc_reset_unavailable_polls: usize,
    missing_firmware_member: Option<String>,
    boss_decommission_results: VecDeque<Result<Option<String>, RedfishError>>,
    boss_create_results: VecDeque<Result<Option<String>, RedfishError>>,
    boss_create_requests: Vec<(String, String)>,
}

impl Default for RedfishSimHostState {
    fn default() -> Self {
        Self {
            power: PowerState::default(),
            power_action_pause: None,
            onboard_nics: None,
            lockdown: libredfish::EnabledDisabled::Disabled,
            actions: Vec::default(),
            boot_interface_targets: Vec::default(),
            // Enabled by default so existing tests, which never model a
            // de-enumeration, see the boot order configure normally.
            http_dev1_enabled: true,
            is_boot_order_setup: None,
            bmc_reset_unavailable_polls: 0,
            missing_firmware_member: None,
            boss_decommission_results: VecDeque::new(),
            boss_create_results: VecDeque::new(),
            boss_create_requests: Vec::new(),
        }
    }
}

#[derive(Default)]
pub struct RedfishSim {
    state: Arc<Mutex<RedfishSimState>>,
    credential_manager: TestCredentialManager,
}

impl RedfishSim {
    pub fn timepoint(&self) -> RedfishSimTimepoint {
        RedfishSimTimepoint {
            pos: self
                .state
                .lock()
                .unwrap()
                .hosts
                .iter()
                .map(|(host, state)| (host.clone(), state.actions.len()))
                .collect(),
        }
    }

    pub fn actions_since(&self, timepoint: &RedfishSimTimepoint) -> RedfishSimActions {
        let state = self.state.lock().unwrap();
        RedfishSimActions {
            host_actions: state
                .hosts
                .iter()
                .map(|(host, state)| {
                    (
                        host.clone(),
                        timepoint
                            .pos
                            .get(host)
                            .map(|pos| state.actions[*pos..].to_vec())
                            .unwrap_or_else(|| state.actions.clone()),
                    )
                })
                .collect(),
        }
    }

    /// Return every logical boot-interface selector supplied to
    /// `machine_setup`, `is_bios_setup`, `is_boot_order_setup`, or
    /// `set_boot_order_dpu_first` on one endpoint.
    pub fn boot_interface_targets(&self, host: &str) -> Vec<Option<RedfishSimBootInterfaceRef>> {
        self.state
            .lock()
            .unwrap()
            .hosts
            .get(host)
            .map(|state| state.boot_interface_targets.clone())
            .unwrap_or_default()
    }

    /// Return the simulated lockdown state for each Redfish client target.
    pub fn lockdown_states(&self) -> Vec<EnabledDisabled> {
        self.state
            .lock()
            .unwrap()
            .hosts
            .values()
            .map(|host| host.lockdown)
            .collect()
    }

    /// Return calls related to platform configuration and UEFI credentials.
    pub fn platform_actions(&self) -> Vec<RedfishSimPlatformAction> {
        self.state.lock().unwrap().platform_actions.clone()
    }

    /// Returns each boot-interface selector supplied to
    /// `Redfish::machine_setup_status` for one simulated endpoint.
    pub fn machine_setup_status_targets(
        &self,
        host: &str,
    ) -> Vec<Option<RedfishSimBootInterfaceRef>> {
        self.state
            .lock()
            .unwrap()
            .machine_setup_status_targets
            .get(host)
            .cloned()
            .unwrap_or_default()
    }

    /// Model a BMC whose `ComponentIntegrity` collection is empty, so nothing
    /// is eligible for SPDM attestation. The service root still advertises the
    /// collection.
    pub fn set_no_component_integrities(&self, no_component_integrities: bool) {
        self.state.lock().unwrap().no_component_integrities = no_component_integrities;
    }

    /// `set_firmware_upload_delay` sets the delay for subsequent multipart uploads
    /// from all clients of this simulator. The default is four seconds;
    /// `Duration::ZERO` returns the task ID without a simulated wait.
    pub fn set_firmware_upload_delay(&self, delay: Duration) {
        self.state.lock().unwrap().firmware_upload_delay = Some(delay);
    }

    /// Reject the next SimpleUpdate with HTTP 400 and echo its ImageURI in the response body.
    pub fn reject_next_simple_update(&self) {
        self.state.lock().unwrap().reject_next_simple_update = true;
    }

    /// Returns the number of firmware images the simulator accepted, through
    /// any of the upload calls.
    pub fn firmware_upload_count(&self) -> usize {
        self.state.lock().unwrap().firmware_upload_count
    }

    /// Makes every firmware update task read as failed, like a BMC that
    /// rejects the image at apply time.
    pub fn set_firmware_task_fails(&self, fails: bool) {
        self.state.lock().unwrap().firmware_task_fails = fails;
    }

    /// Fail the firmware-inventory lookup an attestation makes while fetching
    /// component metadata.
    pub fn set_firmware_for_component_error(&self, error: bool) {
        self.state.lock().unwrap().firmware_for_component_error = error;
    }

    /// Return HTTP 404 for a firmware member on one BMC. Passing `None` restores its inventory.
    pub fn set_missing_firmware_member(&self, host: &str, member: Option<&str>) {
        self.state
            .lock()
            .unwrap()
            .hosts
            .entry(host.to_owned())
            .or_default()
            .missing_firmware_member = member.map(str::to_owned);
    }

    /// Return the evidence-collection task as `Exception`, modelling a BMC
    /// that keeps failing to produce evidence.
    pub fn set_get_task_trigger_evidence_returns_exception(&self, exception: bool) {
        self.state
            .lock()
            .unwrap()
            .get_task_trigger_evidence_returns_exception = exception;
    }

    /// Keep evidence-collection tasks running until cleared. Tasks otherwise
    /// complete immediately; the exception override takes precedence.
    pub fn set_evidence_collection_running(&self, running: bool) {
        self.state.lock().unwrap().evidence_collection_running = running;
    }

    /// Return evidence-collection requests in call order as `(url, nonce)` pairs.
    pub fn evidence_collection_requests(&self) -> Vec<(String, String)> {
        self.state
            .lock()
            .unwrap()
            .evidence_collection_requests
            .clone()
    }

    /// Return task IDs sent to cancellation, including failed attempts, in call order.
    pub fn task_cancellation_requests(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .task_cancellation_requests
            .clone()
    }

    /// Fail the next task cancellation so callers can exercise unsupported or retry paths.
    pub fn set_next_task_cancel_error(&self, error: RedfishError) {
        self.state.lock().unwrap().next_task_cancel_error = Some(error);
    }

    /// Fail one task lookup and resume normal polling on the next call.
    pub fn fail_next_task_lookup(&self, error: RedfishError) {
        self.state.lock().unwrap().next_task_lookup_error = Some(error);
    }

    /// Return the specified HTTP error on every lookup of this task.
    pub fn set_task_http_error(&self, task_id: &str, status_code: http::StatusCode) {
        self.state
            .lock()
            .unwrap()
            .task_http_errors
            .insert(task_id.to_string(), status_code);
    }

    /// Report `task_id` as `Running` with `percent_complete`; other tasks keep their behavior.
    pub fn set_running_task(&self, task_id: &str, percent_complete: Option<u32>) {
        self.state
            .lock()
            .unwrap()
            .running_tasks
            .insert(task_id.to_string(), percent_complete);
    }

    pub fn set_machine_setup_bios_job_id(&self, job_id: Option<String>) {
        self.state.lock().unwrap().machine_setup_bios_job_id = job_id;
    }

    pub fn set_job_state_sequence(&self, states: Vec<JobState>) {
        self.state.lock().unwrap().job_state_sequence = VecDeque::from(states);
    }

    /// Fails one job lookup without changing the job's reported state sequence.
    pub fn fail_next_job_state_read(&self, error: RedfishError) {
        self.state.lock().unwrap().next_job_state_error = Some(error);
    }

    /// Sets the BOSS controller and drive data returned to cleanup tests.
    pub fn set_boss_controller(&self, boss_controller: Option<BossController>) {
        self.state.lock().unwrap().boss_controller = boss_controller;
    }

    /// Fails the next BOSS controller read so callers can test rediscovery fallback.
    pub fn fail_next_boss_controller_read(&self, error: RedfishError) {
        self.state.lock().unwrap().next_boss_controller_error = Some(error);
    }

    /// Scripts decommission results for one host so tests can exercise repeated failures and recovery.
    pub fn script_boss_decommission(
        &self,
        host: &str,
        results: impl IntoIterator<Item = Result<Option<String>, RedfishError>>,
    ) {
        self.state
            .lock()
            .unwrap()
            .hosts
            .entry(host.to_string())
            .or_default()
            .boss_decommission_results = results.into_iter().collect();
    }

    /// Scripts create-volume results for one host so tests can distinguish submission from polling.
    pub fn script_boss_create(
        &self,
        host: &str,
        results: impl IntoIterator<Item = Result<Option<String>, RedfishError>>,
    ) {
        self.state
            .lock()
            .unwrap()
            .hosts
            .entry(host.to_string())
            .or_default()
            .boss_create_results = results.into_iter().collect();
    }

    /// Returns the controller and volume names of attempted BOSS writes for one host.
    pub fn boss_create_requests(&self, host: &str) -> Vec<(String, String)> {
        self.state
            .lock()
            .unwrap()
            .hosts
            .get(host)
            .map(|host| host.boss_create_requests.clone())
            .unwrap_or_default()
    }

    pub fn set_is_bios_setup(&self, ready: bool) {
        self.state.lock().unwrap().is_bios_setup = Some(ready);
    }

    /// Force whether simulated Redfish reports the boot order as configured,
    /// for every current host. A later `set_boot_order_dpu_first` overwrites it
    /// per host (last write wins), the same as a real boot-order setup would.
    pub fn set_is_boot_order_setup(&self, ready: bool) {
        let mut state = self.state.lock().unwrap();
        for host_state in state.hosts.values_mut() {
            host_state.is_boot_order_setup = Some(ready);
        }
    }

    /// Model a NIC-mode reboot de-enumerating the BlueField: the `HttpDev1`
    /// UEFI HTTP-boot device reverts to the onboard default and is no longer
    /// enabled. While reverted, `set_boot_order_dpu_first` records the boot
    /// order as *not* configured (it can only reorder a device that exists),
    /// so `is_boot_order_setup` reports `false` until a fresh `machine_setup`
    /// re-enables the device.
    ///
    /// The flag is per-host, so reverting every current host here is just the
    /// no-host-id entry point; a later `machine_setup` re-enables only the host
    /// it targets, which is what keeps multi-host tests isolated.
    pub fn set_http_dev1_reverted(&self) {
        let mut state = self.state.lock().unwrap();
        for host_state in state.hosts.values_mut() {
            host_state.http_dev1_enabled = false;
        }
    }

    /// Configure simulated BMC lockdown state for existing and future clients.
    pub fn set_lockdown(&self, lockdown: EnabledDisabled) {
        let mut state = self.state.lock().unwrap();
        state.default_lockdown = Some(lockdown);
        for host_state in state.hosts.values_mut() {
            host_state.lockdown = lockdown;
        }
    }

    /// Control whether `lockdown_bmc` updates the observed lockdown state.
    pub fn set_lockdown_bmc_applies(&self, applies: bool) {
        self.state.lock().unwrap().lockdown_bmc_applies = Some(applies);
    }

    /// Control whether the full `lockdown` updates the observed lockdown state.
    pub fn set_lockdown_applies(&self, applies: bool) {
        self.state.lock().unwrap().lockdown_applies = Some(applies);
    }

    /// Fail one lockdown observation without changing the actual policy.
    pub fn fail_next_lockdown_status(&self, error: RedfishError) {
        self.state.lock().unwrap().next_lockdown_status_error = Some(error);
    }

    /// Override one lockdown observation without changing the actual policy.
    pub fn set_next_lockdown_status(&self, status: libredfish::Status) {
        self.state.lock().unwrap().next_lockdown_status = Some(status);
    }

    /// Fail the next matching BMC lockdown write without applying it.
    pub fn fail_next_lockdown_bmc(&self, target: EnabledDisabled, error: &str) {
        self.state.lock().unwrap().next_lockdown_bmc_error = Some((target, error.to_string()));
    }

    /// Set one simulated host's power state, as a BMC would report it; the
    /// host entry is created if no client has touched it yet.
    pub fn set_power_state(&self, host: &str, power: PowerState) {
        self.state
            .lock()
            .unwrap()
            .hosts
            .entry(host.to_string())
            .or_default()
            .power = power;
    }

    /// Inject a transient error into the next power-state read only.
    pub fn fail_next_power_state_read(&self, error: &str) {
        self.fail_power_state_read_after(0, error);
    }

    /// Fail one power-state read after the specified number of successful reads.
    pub fn fail_power_state_read_after(&self, successful_reads: usize, error: &str) {
        self.state.lock().unwrap().next_power_state_error =
            Some((successful_reads, error.to_string()));
    }

    /// Fail one IPMI access repair before enabling access.
    pub fn fail_next_ipmi_access(&self, error: &str) {
        self.state.lock().unwrap().next_ipmi_access_error = Some(error.to_string());
    }

    /// Fail one onboard NIC write before applying the setting.
    pub fn fail_next_onboard_nics_write(&self, error: &str) {
        self.state.lock().unwrap().next_onboard_nics_error = Some(error.to_string());
    }

    /// Fail the next matching power action, recording the attempt but applying no change.
    pub fn fail_next_power_action(&self, action: SystemPowerControl, error: &str) {
        self.fail_next_power_action_with(
            action,
            RedfishError::GenericError {
                error: error.to_string(),
            },
        );
    }

    /// Fail the next matching power action with the supplied error.
    pub fn fail_next_power_action_with(&self, action: SystemPowerControl, error: RedfishError) {
        self.state.lock().unwrap().next_power_action_error = Some((action, error));
    }

    /// Delay the next matching power action before applying or recording it.
    /// The receiver is notified after its sleep is constructed; cancellation
    /// during that sleep leaves the simulated power unchanged.
    pub fn delay_next_power_action(
        &self,
        action: SystemPowerControl,
        delay: Duration,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (started, receiver) = tokio::sync::oneshot::channel();
        self.state.lock().unwrap().next_power_action_delay = Some((action, delay, started));
        receiver
    }

    /// Pause the next matching power request for this BMC before applying it.
    /// The receiver signals entry. Sending or dropping the sender resumes it.
    ///
    /// # Arguments
    /// * `host` - BMC address used by the simulated Redfish client.
    /// * `action` - Power command to pause at that BMC.
    pub fn pause_next_power_action(
        &self,
        host: &str,
        action: SystemPowerControl,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (started, entered) = tokio::sync::oneshot::channel();
        let (resume, paused) = tokio::sync::oneshot::channel();
        self.state
            .lock()
            .unwrap()
            .hosts
            .entry(host.into())
            .or_default()
            .power_action_pause = Some((action, started, paused));
        (entered, resume)
    }

    /// Set whether clients report AC power cycle support through `power`.
    pub fn set_ac_powercycle_supported(&self, supported: bool) {
        self.state.lock().unwrap().ac_powercycle_supported = supported;
    }

    /// Fail one chassis reset with the supplied error, recording the attempt.
    pub fn fail_next_chassis_reset(&self, error: RedfishError) {
        self.state.lock().unwrap().next_chassis_reset_error = Some(error);
    }

    /// Fail one BMC reset with the supplied error, recording the attempted command.
    pub fn fail_next_bmc_reset(&self, error: RedfishError) {
        self.state.lock().unwrap().next_bmc_reset_error = Some(error);
    }

    /// Set the offset (in seconds) applied to the BMC `DateTime` returned by
    /// `get_manager`, relative to the controller clock. Use a value larger than
    /// the time-sync threshold to simulate an out-of-sync BMC clock.
    pub fn set_bmc_time_offset_seconds(&self, offset: i64) {
        self.state.lock().unwrap().bmc_time_offset_seconds = offset;
    }

    /// `set_bmc_event_log` enables successful BMC log reads for this simulator.
    /// Every client returns these entries unchanged. An empty list means the
    /// read succeeded without finding a restart; unset logs remain unsupported.
    pub fn set_bmc_event_log(&self, entries: Vec<libredfish::model::sel::LogEntry>) {
        self.state.lock().unwrap().bmc_event_log = Some(entries);
    }

    /// Keep the simulated BMC unavailable to task and power-state reads for
    /// this many polls after reset, before allowing the caller to power the
    /// host back on.
    pub fn set_bmc_reset_unavailable_polls(&self, polls: usize) {
        self.state.lock().unwrap().bmc_reset_unavailable_polls = polls;
    }

    /// Make powered-off hosts report `Paused`, matching BlueField-3.
    /// `On` leaves this state unchanged, modeling a DPU stuck in the UEFI shell;
    /// a restart is required to boot again.
    pub fn set_paused_when_off(&self, paused: bool) {
        self.state.lock().unwrap().paused_when_off = paused;
    }

    /// Model a BMC accepting `ForceRestart` without changing host power.
    pub fn set_force_restart_leaves_power_unchanged(&self, enabled: bool) {
        self.state
            .lock()
            .unwrap()
            .force_restart_leaves_power_unchanged = enabled;
    }

    /// Returns a snapshot of every `create_client` call made through this sim,
    /// in the order they happened. Useful for asserting which vendor was
    /// passed at a given call site.
    pub fn create_client_calls(&self) -> Vec<CreateClientCall> {
        self.state.lock().unwrap().create_client_calls.clone()
    }

    /// Return direct authentication checks in the order the simulator performed them.
    pub fn auth_attempts(&self) -> Vec<RedfishSimAuthAttempt> {
        self.state.lock().unwrap().auth_attempts.clone()
    }

    /// Seed a user account so calls like `change_password` /
    /// `change_password_by_id` see it as already present.
    pub fn seed_user(&self, username: &str, password: &str) {
        self.state
            .lock()
            .unwrap()
            .users
            .insert(username.to_string(), password.to_string());
    }

    pub fn user_password(&self, account_id: &str) -> Option<String> {
        self.state.lock().unwrap().users.get(account_id).cloned()
    }

    /// Return whether a simulated account has IPMI access.
    pub fn ipmi_account_access_enabled(&self, account_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .ipmi_accounts
            .contains(account_id)
    }

    /// Make `change_password` (the by-username path) fail with
    /// [`RedfishError::PasswordChangeRequired`], modeling a factory BMC that
    /// blocks it until change-on-first-use. `change_password_by_id` still
    /// succeeds, so this exercises the `AMI`/`LenovoGB300` rotation fallback.
    pub fn set_password_change_required(&self, required: bool, account_uri: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        state.password_change_required = required;
        state.password_change_required_account_uri = if required {
            account_uri.map(str::to_string)
        } else {
            None
        };
    }

    /// Enable opt-in authentication enforcement (see [`RedfishSimState::enforce_auth`]):
    /// `get_accounts`, `change_password`, `change_password_by_id`,
    /// `get_systems`, and `get_power_state` authorize against the seeded `users`
    /// map, so callers can distinguish valid from rejected credentials.
    pub fn set_enforce_auth(&self, enforce: bool) {
        self.state.lock().unwrap().enforce_auth = enforce;
    }

    /// Force the next `get_accounts` calls to fail with a non-authentication
    /// transport error (`503`), to exercise a caller's error-propagation path.
    pub fn set_get_accounts_error(&self, error: bool) {
        self.state.lock().unwrap().get_accounts_error = error;
    }

    /// Enable the opt-in password-reuse policy (see
    /// [`RedfishSimState::reject_password_reuse`]): a same-value password change
    /// is rejected, so a caller that must not issue one is held to it.
    pub fn set_reject_password_reuse(&self, reject: bool) {
        self.state.lock().unwrap().reject_password_reuse = reject;
    }

    /// Force every password change to fail with a [`RedfishError::GenericError`]
    /// carrying `message`, so redaction of the recorded error can be asserted.
    pub fn set_change_password_error(&self, message: impl Into<String>) {
        self.state.lock().unwrap().change_password_error = Some(message.into());
    }

    /// Force every `change_uefi_password` to fail with a
    /// [`RedfishError::GenericError`] carrying `message`, modeling a BIOS that
    /// rejects the UEFI password change. Drives the host UEFI rotation
    /// quarantine-and-return-to-Ready path; seed with a secret to assert the
    /// recorded rotation error is redacted.
    pub fn set_uefi_password_change_error(&self, message: impl Into<String>) {
        self.state.lock().unwrap().uefi_password_change_error = Some(message.into());
    }

    /// Force every `create_client` to fail with a
    /// [`RedfishError::GenericError`] carrying `message`, modeling a transient
    /// client-creation failure (credential store, TCP, or the vendor probe).
    /// Clear with [`Self::clear_create_client_error`] to model recovery.
    pub fn set_create_client_error(&self, message: impl Into<String>) {
        self.state.lock().unwrap().create_client_error = Some(message.into());
    }

    /// Let `create_client` succeed again after
    /// [`Self::set_create_client_error`], modeling the transient failure
    /// clearing so a retry can be asserted.
    pub fn clear_create_client_error(&self) {
        self.state.lock().unwrap().create_client_error = None;
    }

    /// Hand the next factory-reset request to the test and await its response.
    /// Later requests succeed normally.
    pub fn intercept_next_bmc_factory_reset(
        &self,
    ) -> tokio::sync::oneshot::Receiver<BmcFactoryResetRequest> {
        let (send, receive) = tokio::sync::oneshot::channel();
        self.state.lock().unwrap().next_bmc_factory_reset = Some(send);
        receive
    }

    /// Delays client creation and both attester inventory reads independently.
    /// Zero durations restore immediate responses; delays release the state lock.
    pub fn set_attester_selection_delays(
        &self,
        client_creation: Duration,
        service_root: Duration,
        component_integrities: Duration,
    ) {
        let mut state = self.state.lock().unwrap();
        state.create_client_delay = client_creation;
        state.service_root_delay = service_root;
        state.component_integrities_delay = component_integrities;
    }

    /// Pause the next successful creation. The receiver signals when it is paused.
    /// Sending or dropping the release sender lets creation finish.
    pub fn pause_next_client_creation(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (started, preparing) = tokio::sync::oneshot::channel();
        let (resume, paused) = tokio::sync::oneshot::channel();
        self.state.lock().unwrap().next_client_pause = Some((started, paused));
        (preparing, resume)
    }

    /// Pause the next successful UEFI password change. The receiver reports
    /// the new password sent to the device; sending on the returned sender (or
    /// dropping it) lets the change complete. Later changes are not paused.
    pub fn pause_next_uefi_password_change(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<String>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (started, new_password) = tokio::sync::oneshot::channel();
        let (resume, paused) = tokio::sync::oneshot::channel();
        self.state.lock().unwrap().uefi_password_change_pause = Some((started, paused));
        (new_password, resume)
    }

    /// Sets the Systems collection link advertised by the simulated service root.
    pub fn set_systems_collection_uri(&self, uri: impl Into<String>) {
        self.state.lock().unwrap().systems_collection_uri = Some(uri.into());
    }

    /// Supplies the body returned by generic resource reads at the given URI.
    pub fn set_resource(&self, uri: impl Into<String>, body: serde_json::Value) {
        self.state
            .lock()
            .unwrap()
            .resources
            .insert(uri.into(), body.to_string());
    }

    /// Makes generic reads of the given URI fail with a simulated transport error.
    pub fn fail_resource(&self, uri: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .resource_failures
            .insert(uri.into());
    }

    /// Returns the URIs requested through the generic resource API, in call order.
    pub fn resource_requests(&self) -> Vec<String> {
        self.state.lock().unwrap().resource_requests.clone()
    }

    /// Set the BIOS attribute map returned by the sim client's `bios()`,
    /// which is otherwise unimplemented.
    pub fn set_bios_attributes(&self, attributes: HashMap<String, serde_json::Value>) {
        self.state.lock().unwrap().bios_attributes = Some(attributes);
    }

    /// Override the `Vendor` reported by `get_service_root`. Set it to an
    /// unrecognized value to force `probe_bmc_vendor` past the anonymous
    /// service-root probe and into the Chassis `Manufacturer` fallback.
    pub fn set_service_root_vendor(&self, vendor: Option<String>) {
        self.state.lock().unwrap().service_root_vendor = vendor;
    }

    /// Override the `Product` reported by `get_service_root`, allowing tests to
    /// drive model-specific behavior such as DPU factory credential selection.
    pub fn set_service_root_product(&self, product: Option<String>) {
        self.state.lock().unwrap().service_root_product = product;
    }

    /// Override the `Manufacturer` reported by `get_chassis`, so tests can
    /// drive `probe_bmc_vendor`'s Lite-On/Delta chassis fallback.
    pub fn set_chassis_manufacturer(&self, manufacturer: Option<String>) {
        self.state.lock().unwrap().chassis_manufacturer = manufacturer;
    }

    /// Override the ComputerSystem identifier returned by the simulator. Site
    /// Explorer classifies identifiers containing `bluefield` as DPUs.
    pub fn set_system_id(&self, system_id: impl Into<String>) {
        self.state.lock().unwrap().system_id = Some(system_id.into());
    }

    /// Configure the physical-port MAC addresses returned by the simulated
    /// `Chassis/.../NetworkAdapters/.../Ports` collection. A non-empty value
    /// also advertises the parent `NetworkAdapters` link on `Card1`.
    pub fn set_network_adapter_port_mac_addresses(&self, mac_addresses: Vec<MacAddress>) {
        self.state
            .lock()
            .unwrap()
            .network_adapter_port_mac_addresses = mac_addresses;
    }

    pub fn set_system_chassis_ids(&self, chassis_ids: Vec<String>) {
        self.state.lock().unwrap().system_chassis_ids = chassis_ids;
    }
}

pub struct RedfishSimTimepoint {
    pos: HashMap<String, usize>,
}

/// Platform-configuration calls recorded separately from power actions.
#[derive(Debug, Clone, PartialEq)]
pub enum RedfishSimPlatformAction {
    SetHostRshim {
        host: String,
    },
    SetIdracLockdown {
        host: String,
        enabled: EnabledDisabled,
    },
    SetHostPrivilegeLevel {
        host: String,
    },
    IsBiosSetup {
        host: String,
    },
    ReadBios {
        host: String,
    },
    ChangeUefiPassword {
        host: String,
    },
}

/// Owned form of the boot-interface reference observed by the Redfish
/// simulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedfishSimBootInterfaceRef {
    Mac(MacAddress),
    InterfaceId(String),
    Pair {
        mac_address: MacAddress,
        interface_id: String,
    },
}

impl From<libredfish::BootInterfaceRef<'_>> for RedfishSimBootInterfaceRef {
    fn from(value: libredfish::BootInterfaceRef<'_>) -> Self {
        match value {
            libredfish::BootInterfaceRef::Mac(mac_address) => Self::Mac(mac_address),
            libredfish::BootInterfaceRef::InterfaceId(interface_id) => {
                Self::InterfaceId(interface_id.to_string())
            }
            libredfish::BootInterfaceRef::Pair {
                mac_address,
                interface_id,
            } => Self::Pair {
                mac_address,
                interface_id: interface_id.to_string(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RedfishSimAction {
    /// Records the image URI passed to Redfish SimpleUpdate.
    FirmwareSimpleUpdate(String),
    /// Records a successfully applied onboard NIC setting.
    SetEnableOnboardNics(EnabledDisabled),
    /// Records an onboard NIC write rejected before it was applied.
    SetEnableOnboardNicsFailed(EnabledDisabled),
    /// The one-time boot source configured before the next power action.
    BootOnce(libredfish::Boot),
    Power(libredfish::SystemPowerControl),
    /// A power request rejected before its effect was applied.
    PowerFailed(libredfish::SystemPowerControl),
    /// Records a request to decommission the named storage controller.
    DecommissionStorageController {
        controller_id: String,
    },
    BmcReset(Option<ManagerResetType>),
    /// Records a successfully accepted BMC factory reset.
    BmcResetToDefaults,
    /// Records a BMC factory-reset request rejected by an injected failure.
    BmcResetToDefaultsFailed,
    /// Records a Redfish `Chassis.Reset` call with its target and reset type.
    ChassisReset {
        chassis_id: String,
        reset_type: SystemPowerControl,
    },
    SetUtcTimezone,
    SetNtpServers(Vec<String>),
    MachineSetup {
        oem_manager_profiles: libredfish::BiosProfileVendor,
        /// The boot interface the setup call targeted (`None` when the caller
        /// ran setup without one, e.g. DPU setup), letting tests assert which
        /// NIC boot-device configuration was applied for.
        boot_interface_mac: Option<String>,
    },
    /// Records a call to `Redfish::is_boot_order_setup`, letting
    /// tests assert that the managed-host state controller actually
    /// asked the BMC about boot order for a given MAC. Mainly used
    /// a regression check for zero-DPU hosts to make sure we're still
    /// giving them the love they deserve.
    IsBootOrderSetup {
        boot_interface_mac: String,
    },
    /// Records a call to `Redfish::set_boot_order_dpu_first`, which is
    /// used to make the given MAC the first boot device (which zero DPU
    /// hosts flow through as well using the host NIC MAC).
    SetBootOrderDpuFirst {
        boot_interface_mac: String,
    },
}

pub struct RedfishSimActions {
    host_actions: HashMap<String, Vec<RedfishSimAction>>,
}

impl RedfishSimActions {
    pub fn all_hosts(&self) -> Vec<RedfishSimAction> {
        self.host_actions
            .values()
            .flat_map(|actions| actions.iter().cloned())
            .collect()
    }

    /// Return Redfish actions issued to one simulated endpoint.
    pub fn for_host(&self, host: &str) -> Vec<RedfishSimAction> {
        self.host_actions.get(host).cloned().unwrap_or_default()
    }
}

/// Stringifies a [`libredfish::BootInterfaceRef`] for recording in
/// [`RedfishSimAction`], so tests can assert on the targeted boot interface
/// regardless of which variant was used. Paired targets use their MAC because
/// the simulator action fields and existing assertions model boot-interface
/// targets as MAC strings.
fn boot_interface_ref_to_string(boot_interface: libredfish::BootInterfaceRef<'_>) -> String {
    match boot_interface {
        libredfish::BootInterfaceRef::Mac(mac)
        | libredfish::BootInterfaceRef::Pair {
            mac_address: mac, ..
        } => mac.to_string(),
        libredfish::BootInterfaceRef::InterfaceId(id) => id.to_string(),
    }
}

struct RedfishSimClient {
    state: Arc<Mutex<RedfishSimState>>,
    _host: String,
    _port: Option<u16>,
    /// Credential this client was created with. Ignored unless
    /// [`RedfishSimState::enforce_auth`] is on, in which case authenticated
    /// operations authorize against it.
    auth: RedfishAuth,
}

impl RedfishSimClient {
    /// Under [`RedfishSimState::enforce_auth`], authorize the credential this
    /// client was created with against the seeded `users`. Returns a `401`
    /// error on a mismatch (or a non-`Direct` credential); a no-op when
    /// enforcement is off, preserving the behavior existing tests rely on.
    fn authorize(&self, state: &mut RedfishSimState, url: &str) -> Result<(), RedfishError> {
        if !state.enforce_auth {
            return Ok(());
        }
        let authorized = match &self.auth {
            RedfishAuth::Direct(username, password) => {
                let authorized = state
                    .users
                    .get(username)
                    .is_some_and(|stored| stored == password);
                state.auth_attempts.push(RedfishSimAuthAttempt {
                    credentials: Credentials::new(username.clone(), password.clone()),
                    authorized,
                });
                authorized
            }
            RedfishAuth::Anonymous | RedfishAuth::Key(_) => false,
        };
        if authorized {
            Ok(())
        } else {
            Err(sim_http_error(
                http::StatusCode::UNAUTHORIZED,
                url,
                "sim: unauthorized",
            ))
        }
    }
}

impl Redfish for RedfishSimClient {
    fn cancel_task<'a>(
        &'a self,
        task_id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<bool, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.task_cancellation_requests.push(task_id.to_string());
            if let Some(error) = state.next_task_cancel_error.take() {
                return Err(error);
            }
            state.cancelling_evidence_tasks.insert(task_id.to_string());
            Ok(false)
        })
    }

    fn std_redfish(&self) -> &RedfishStandard {
        panic!("RedfishSimClient must implement Redfish operations directly")
    }

    fn get_power_state<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::PowerState, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            self.authorize(&mut state, "Systems/System.Embedded.1")?;
            let host_state = state.hosts.get_mut(&self._host).unwrap();
            if host_state.bmc_reset_unavailable_polls > 0 {
                host_state.bmc_reset_unavailable_polls -= 1;
                return Err(RedfishError::GenericError {
                    error: "BMC reset is still in progress".to_string(),
                });
            }
            if let Some((remaining, error)) = state.next_power_state_error.as_mut() {
                if *remaining == 0 {
                    let error = error.clone();
                    state.next_power_state_error = None;
                    return Err(RedfishError::GenericError { error });
                }
                *remaining -= 1;
            }
            let power = state.hosts[&self._host].power;
            Ok(if state.paused_when_off && power == PowerState::Off {
                PowerState::Paused
            } else {
                power
            })
        })
    }

    fn get_power_metrics<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::model::power::Power, RedfishError>> {
        Box::pin(async move { unimplemented!() })
    }

    fn power<'a>(
        &'a self,
        action: libredfish::SystemPowerControl,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let (pause, delay) = {
                let mut state = self.state.lock().unwrap();
                let pause = state
                    .hosts
                    .get_mut(&self._host)
                    .unwrap()
                    .power_action_pause
                    .take_if(|(expected, _, _)| *expected == action);
                let delay = state
                    .next_power_action_delay
                    .take_if(|(delayed_action, _, _)| *delayed_action == action);
                (pause, delay)
            };
            if let Some((_, started, paused)) = pause {
                started.send(()).ok();
                paused.await.ok();
            }
            if let Some((_, delay, started)) = delay {
                let sleep = tokio::time::sleep(delay);
                started.send(()).ok();
                sleep.await;
            }
            let power_state = match action {
                libredfish::SystemPowerControl::ForceOff
                | libredfish::SystemPowerControl::GracefulShutdown => PowerState::Off,
                _ => PowerState::On,
            };
            let mut state = self.state.lock().unwrap();
            if state
                .next_power_action_error
                .as_ref()
                .is_some_and(|(failed_action, _)| *failed_action == action)
            {
                let (_, error) = state.next_power_action_error.take().unwrap();
                state
                    .hosts
                    .get_mut(&self._host)
                    .unwrap()
                    .actions
                    .push(RedfishSimAction::PowerFailed(action));
                return Err(error);
            }
            let paused_when_off = state.paused_when_off;
            let force_restart_leaves_power_unchanged = state.force_restart_leaves_power_unchanged;
            let host_state = state.hosts.get_mut(&self._host).unwrap();
            if !(paused_when_off
                && host_state.power == PowerState::Off
                && action == SystemPowerControl::On)
                && !(force_restart_leaves_power_unchanged
                    && action == SystemPowerControl::ForceRestart)
            {
                host_state.power = power_state;
            }
            host_state.actions.push(RedfishSimAction::Power(action));
            Ok(())
        })
    }

    fn ac_powercycle_supported_by_power(&self) -> bool {
        self.state.lock().unwrap().ac_powercycle_supported
    }

    fn bmc_reset<'a>(
        &'a self,
        reset_type: Option<ManagerResetType>,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let unavailable_polls = state.bmc_reset_unavailable_polls;
            let error = state.next_bmc_reset_error.take();
            let host_state = state.hosts.get_mut(&self._host).unwrap();
            host_state
                .actions
                .push(RedfishSimAction::BmcReset(reset_type));
            if let Some(error) = error {
                return Err(error);
            }
            host_state.bmc_reset_unavailable_polls = unavailable_polls;
            Ok(())
        })
    }

    fn get_spx_nic_east_west_control_enabled<'a>(
        &'a self,
        _nic_index: u8,
    ) -> libredfish::RedfishFuture<'a, Result<Option<bool>, RedfishError>> {
        Box::pin(async move { Ok(None) })
    }

    fn set_spx_nic_east_west_control_enabled<'a>(
        &'a self,
        _nic_index: u8,
        _enabled: bool,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn get_spx_nic_mac_address<'a>(
        &'a self,
        _nic_index: u8,
    ) -> libredfish::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move { Ok(None) })
    }

    fn get_spx_nic_model_and_name<'a>(
        &'a self,
        _nic_index: u8,
    ) -> libredfish::RedfishFuture<'a, Result<Option<SpxNicModelAndName>, RedfishError>> {
        Box::pin(async move { Ok(None) })
    }

    fn get_thermal_metrics<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::model::thermal::Thermal, RedfishError>>
    {
        Box::pin(async move { unimplemented!() })
    }

    fn machine_setup<'a>(
        &'a self,
        boot_interface: Option<libredfish::BootInterfaceRef<'a>>,
        _bios_profiles: &'a HashMap<
            libredfish::model::service_root::RedfishVendor,
            HashMap<
                String,
                HashMap<libredfish::BiosProfileType, HashMap<String, serde_json::Value>>,
            >,
        >,
        _profile_type: libredfish::BiosProfileType,
        oem_manager_profiles: &'a HashMap<
            libredfish::model::service_root::RedfishVendor,
            HashMap<
                String,
                HashMap<libredfish::BiosProfileType, HashMap<String, serde_json::Value>>,
            >,
        >,
    ) -> libredfish::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let job_id = state.machine_setup_bios_job_id.clone();
            let host_state = state.hosts.get_mut(&self._host).unwrap();
            // `machine_setup` re-asserts the platform BIOS config, which
            // re-enables this host's `HttpDev1` HTTP-boot device. This is the
            // recovery a de-enumeration relies on: a subsequent
            // `set_boot_order_dpu_first` can then promote the device and the
            // boot order sticks. Per-host, so it recovers only this host.
            host_state.http_dev1_enabled = true;
            host_state
                .boot_interface_targets
                .push(boot_interface.map(RedfishSimBootInterfaceRef::from));
            host_state.actions.push(RedfishSimAction::MachineSetup {
                oem_manager_profiles: oem_manager_profiles.clone(),
                boot_interface_mac: boot_interface.map(boot_interface_ref_to_string),
            });
            Ok(job_id)
        })
    }

    fn machine_setup_status<'a>(
        &'a self,
        boot_interface: Option<libredfish::BootInterfaceRef<'a>>,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::MachineSetupStatus, RedfishError>> {
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .machine_setup_status_targets
                .entry(self._host.clone())
                .or_default()
                .push(boot_interface.map(RedfishSimBootInterfaceRef::from));
            Ok(libredfish::MachineSetupStatus {
                is_done: true,
                diffs: vec![],
            })
        })
    }

    fn lockdown<'a>(
        &'a self,
        target: libredfish::EnabledDisabled,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            if state.lockdown_applies.unwrap_or(true) {
                let host_state = state.hosts.get_mut(&self._host).unwrap();
                host_state.lockdown = target;
            }
            Ok(())
        })
    }

    fn lockdown_status<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::Status, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            if let Some(error) = state.next_lockdown_status_error.take() {
                return Err(error);
            }
            if let Some(status) = state.next_lockdown_status.take() {
                return Ok(status);
            }
            Ok(libredfish::Status::build_fake(
                state.hosts[&self._host].lockdown,
            ))
        })
    }

    fn setup_serial_console<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { unimplemented!() })
    }

    fn serial_console_status<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::Status, RedfishError>> {
        Box::pin(async move { unimplemented!() })
    }

    fn get_boot_options<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::BootOptions, RedfishError>> {
        Box::pin(async move {
            Ok(libredfish::BootOptions {
                odata: Default::default(),
                description: None,
                members: vec![],
                name: "Boot Options".to_string(),
            })
        })
    }

    fn get_boot_option<'a>(
        &'a self,
        option_id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::model::BootOption, RedfishError>> {
        Box::pin(async move {
            Ok(libredfish::model::BootOption {
                odata: Default::default(),
                alias: None,
                description: None,
                boot_option_enabled: None,
                boot_option_reference: String::new(),
                display_name: option_id.to_string(),
                id: option_id.to_string(),
                name: option_id.to_string(),
                uefi_device_path: None,
            })
        })
    }

    fn boot_once<'a>(
        &'a self,
        target: libredfish::Boot,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .hosts
                .get_mut(&self._host)
                .unwrap()
                .actions
                .push(RedfishSimAction::BootOnce(target));
            Ok(())
        })
    }

    fn boot_first<'a>(
        &'a self,
        _target: libredfish::Boot,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn set_boot_override<'a>(
        &'a self,
        _settings: libredfish::BootOverride,
    ) -> libredfish::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move { Ok(None) })
    }

    fn clear_tpm<'a>(&'a self) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { unimplemented!() })
    }

    fn bios<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<HashMap<String, serde_json::Value>, RedfishError>>
    {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state
                .platform_actions
                .push(RedfishSimPlatformAction::ReadBios {
                    host: self._host.clone(),
                });
            Ok(state.bios_attributes.clone().unwrap_or_default())
        })
    }

    fn set_bios<'a>(
        &'a self,
        _values: HashMap<String, serde_json::Value>,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { unimplemented!() })
    }

    fn pending<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<HashMap<String, serde_json::Value>, RedfishError>>
    {
        Box::pin(async move { unimplemented!() })
    }

    fn clear_pending<'a>(&'a self) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { unimplemented!() })
    }

    fn pcie_devices<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<libredfish::PCIeDevice>, RedfishError>> {
        Box::pin(async move { Ok(vec![]) })
    }

    fn change_password<'a>(
        &'a self,
        user: &'a str,
        new: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let s_user = user.to_string();
            let mut state = self.state.lock().unwrap();
            if let Some(message) = &state.change_password_error {
                return Err(RedfishError::GenericError {
                    error: message.clone(),
                });
            }
            if state.password_change_required {
                return Err(RedfishError::PasswordChangeRequired {
                    account_uri: state.password_change_required_account_uri.clone(),
                });
            }
            self.authorize(&mut state, "AccountService/Accounts")?;
            if !state.users.contains_key(&s_user) {
                return Err(RedfishError::UserNotFound(s_user));
            }
            if state.reject_password_reuse
                && state
                    .users
                    .get(&s_user)
                    .is_some_and(|current| current == new)
            {
                return Err(sim_http_error(
                    http::StatusCode::BAD_REQUEST,
                    "AccountService/Accounts",
                    "sim: new password must differ from current",
                ));
            }
            state.users.insert(s_user, new.to_string());
            Ok(())
        })
    }

    fn change_password_by_id<'a>(
        &'a self,
        account_id: &'a str,
        new_pass: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let s_acct = account_id.to_string();
            let mut state = self.state.lock().unwrap();
            if let Some(message) = &state.change_password_error {
                return Err(RedfishError::GenericError {
                    error: message.clone(),
                });
            }
            self.authorize(&mut state, "AccountService/Accounts")?;
            if !state.users.contains_key(&s_acct) {
                return Err(RedfishError::UserNotFound(s_acct));
            }
            if state.reject_password_reuse
                && state
                    .users
                    .get(&s_acct)
                    .is_some_and(|current| current == new_pass)
            {
                return Err(sim_http_error(
                    http::StatusCode::BAD_REQUEST,
                    "AccountService/Accounts",
                    "sim: new password must differ from current",
                ));
            }
            state.users.insert(s_acct, new_pass.to_string());
            Ok(())
        })
    }

    fn enable_ipmi_account_access<'a>(
        &'a self,
        account_id: &'a str,
        password: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            self.authorize(&mut state, "AccountService/Accounts")?;
            if !state
                .users
                .get(account_id)
                .is_some_and(|current| current == password)
            {
                return Err(sim_http_error(
                    http::StatusCode::BAD_REQUEST,
                    "AccountService/Accounts",
                    "sim: IPMI access requires the account's current password",
                ));
            }
            if let Some(error) = state.next_ipmi_access_error.take() {
                return Err(RedfishError::GenericError { error });
            }
            state.ipmi_accounts.insert(account_id.to_string());
            Ok(())
        })
    }

    fn get_firmware<'a>(
        &'a self,
        id: &'a str,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::software_inventory::SoftwareInventory, RedfishError>,
    > {
        Box::pin(async move {
            if self
                .state
                .lock()
                .unwrap()
                .hosts
                .get(&self._host)
                .is_some_and(|host| host.missing_firmware_member.as_deref() == Some(id))
            {
                return Err(sim_http_error(
                    http::StatusCode::NOT_FOUND,
                    &format!("/redfish/v1/UpdateService/FirmwareInventory/{id}"),
                    "firmware inventory member not found",
                ));
            }
            if id == "Bluefield_FW_ERoT" {
                Ok(serde_json::from_str(
                    "{
            \"@odata.id\": \"/redfish/v1/UpdateService/FirmwareInventory/Bluefield_FW_ERoT\",
            \"@odata.type\": \"#SoftwareInventory.v1_4_0.SoftwareInventory\",
            \"Description\": \"Other image\",
            \"Id\": \"Bluefield_FW_ERoT\",
            \"Manufacturer\": \"NVIDIA\",
            \"Name\": \"Software Inventory\",
            \"Version\": \"00.02.0180.0000\"
            }",
                )
                .unwrap())
            } else if matches!(id, "DPU_NIC" | "BlueField_FW_NIC_0") {
                // The BF4 member can be read directly; the default collection models BF3.
                let version = if id == "BlueField_FW_NIC_0" {
                    "24.42.1000"
                } else {
                    "32.39.2048"
                };
                Ok(SoftwareInventory {
                    odata: ODataLinks {
                        odata_context: None,
                        odata_id: format!("/redfish/v1/UpdateService/FirmwareInventory/{id}"),
                        odata_type: "#SoftwareInventory.v1_4_0.SoftwareInventory".to_string(),
                        odata_etag: None,
                        links: None,
                    },
                    description: Some("Other image".to_string()),
                    id: id.to_string(),
                    version: Some(version.to_string()),
                    release_date: None,
                })
            } else {
                let state = self.state.lock().unwrap();
                Ok(serde_json::from_str(
                    "{
            \"@odata.id\": \"/redfish/v1/UpdateService/FirmwareInventory/BMC_Firmware\",
            \"@odata.type\": \"#SoftwareInventory.v1_4_0.SoftwareInventory\",
            \"Description\": \"BMC image\",
            \"Id\": \"BMC_Firmware\",
            \"Name\": \"Software Inventory\",
            \"Updateable\": true,
            \"Version\": \"BF-FW-VERSION\",
            \"WriteProtected\": false
          }"
                    .replace("FW-VERSION", state.fw_version.as_str())
                    .as_str(),
                )
                .unwrap())
            }
        })
    }

    fn update_firmware<'a>(
        &'a self,
        _firmware: tokio::fs::File,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::model::task::Task, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.firmware_upload_count += 1;
            state.fw_version = Arc::new("24.10-17".to_string());
            Ok(serde_json::from_str(
                "{
            \"@odata.id\": \"/redfish/v1/TaskService/Tasks/0\",
            \"@odata.type\": \"#Task.v1_4_3.Task\",
            \"Id\": \"0\"
            }",
            )
            .unwrap())
        })
    }

    fn update_firmware_simple_update<'a>(
        &'a self,
        image_uri: &'a str,
        _targets: Vec<String>,
        _transfer_protocol: TransferProtocolType,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::model::task::Task, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.hosts.get_mut(&self._host).unwrap().actions.push(
                RedfishSimAction::FirmwareSimpleUpdate(image_uri.to_string()),
            );
            if std::mem::take(&mut state.reject_next_simple_update) {
                return Err(sim_http_error(
                    http::StatusCode::BAD_REQUEST,
                    "/redfish/v1/UpdateService/Actions/UpdateService.SimpleUpdate",
                    image_uri,
                ));
            }
            state.firmware_upload_count += 1;
            Ok(serde_json::from_str(
                "{
            \"@odata.id\": \"/redfish/v1/TaskService/Tasks/0\",
            \"@odata.type\": \"#Task.v1_4_3.Task\",
            \"Id\": \"0\"
            }",
            )
            .unwrap())
        })
    }

    fn get_task<'a>(
        &'a self,
        id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::model::task::Task, RedfishError>> {
        Box::pin(async move {
            if let Some(error) = self.state.lock().unwrap().next_task_lookup_error.take() {
                return Err(error);
            }
            if let Some(status_code) = self.state.lock().unwrap().task_http_errors.get(id).copied()
            {
                return Err(sim_http_error(
                    status_code,
                    &format!("TaskService/Tasks/{id}"),
                    "simulated task lookup failure",
                ));
            }
            let running_progress = self.state.lock().unwrap().running_tasks.get(id).copied();
            if let Some(percent_complete) = running_progress {
                return Ok(Task {
                    odata: ODataLinks {
                        odata_context: None,
                        odata_id: format!("/redfish/v1/TaskService/Tasks/{id}"),
                        odata_type: "#Task.v1_4_3.Task".to_string(),
                        odata_etag: None,
                        links: None,
                    },
                    id: id.to_string(),
                    messages: Vec::new(),
                    name: None,
                    task_state: Some(TaskState::Running),
                    task_status: None,
                    task_monitor: None,
                    percent_complete,
                    start_time: None,
                    end_time: None,
                    payload: None,
                    hide_payload: None,
                });
            }
            if self
                .state
                .lock()
                .unwrap()
                .get_task_trigger_evidence_returns_exception
                && id.starts_with(TRIGGER_EVIDENCE_TASK_ID)
            {
                return Ok(serde_json::from_str(
                    "{
                    \"@odata.id\": \"/redfish/v1/TaskService/Tasks/0\",
                    \"@odata.type\": \"#Task.v1_4_3.Task\",
                    \"Id\": \"0\",
                    \"PercentComplete\": 100,
                    \"StartTime\": \"2024-01-30T09:00:52+00:00\",
                    \"TaskMonitor\": \"/redfish/v1/TaskService/Tasks/0/Monitor\",
                    \"TaskState\": \"Exception\",
                    \"TaskStatus\": \"Critical\"
                    }",
                )
                .unwrap());
            }
            if self.state.lock().unwrap().firmware_task_fails
                && !id.starts_with(TRIGGER_EVIDENCE_TASK_ID)
            {
                return Ok(serde_json::from_str(
                    "{
                    \"@odata.id\": \"/redfish/v1/TaskService/Tasks/0\",
                    \"@odata.type\": \"#Task.v1_4_3.Task\",
                    \"Id\": \"0\",
                    \"Messages\": [{\"Message\": \"ApplyFailed\", \"MessageId\": \"Update.1.0.ApplyFailed\"}],
                    \"PercentComplete\": 19,
                    \"StartTime\": \"2024-01-30T09:00:52+00:00\",
                    \"TaskMonitor\": \"/redfish/v1/TaskService/Tasks/0/Monitor\",
                    \"TaskState\": \"Exception\",
                    \"TaskStatus\": \"Critical\"
                    }",
                )
                .unwrap());
            }
            let mut task: Task = serde_json::from_str(
                "{
            \"@odata.id\": \"/redfish/v1/TaskService/Tasks/0\",
            \"@odata.type\": \"#Task.v1_4_3.Task\",
            \"Id\": \"0\",
            \"PercentComplete\": 100,
            \"StartTime\": \"2024-01-30T09:00:52+00:00\",
            \"TaskMonitor\": \"/redfish/v1/TaskService/Tasks/0/Monitor\",
            \"TaskState\": \"Completed\",
            \"TaskStatus\": \"OK\"
            }",
            )
            .unwrap();
            if id.starts_with(TRIGGER_EVIDENCE_TASK_ID) {
                // Each collection has its own task. Accepted cancellation remains
                // asynchronous while the fixture keeps collection running.
                let state = self.state.lock().unwrap();
                task.id = id.to_string();
                task.task_state = Some(
                    match (
                        state.cancelling_evidence_tasks.contains(id),
                        state.evidence_collection_running,
                    ) {
                        (true, true) => libredfish::model::task::TaskState::Cancelling,
                        (true, false) => libredfish::model::task::TaskState::Cancelled,
                        (false, true) => libredfish::model::task::TaskState::Running,
                        (false, false) => libredfish::model::task::TaskState::Completed,
                    },
                );
                if state.evidence_collection_running {
                    task.percent_complete = Some(0);
                }
            }
            Ok(task)
        })
    }

    fn get_chassis_all<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move {
            Ok(vec![
                "Bluefield_BMC".to_string(),
                "Bluefield_EROT".to_string(),
                "Card1".to_string(),
            ])
        })
    }

    fn get_chassis<'a>(
        &'a self,
        id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Chassis, RedfishError>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            let manufacturer = state
                .chassis_manufacturer
                .clone()
                .unwrap_or_else(|| "Nvidia".to_string());
            Ok(Chassis {
                manufacturer: Some(manufacturer),
                model: Some("Bluefield 3 SmartNIC Main Card".to_string()),
                name: Some("Card1".to_string()),
                network_adapters: (id == "Card1"
                    && !state.network_adapter_port_mac_addresses.is_empty())
                .then(|| ODataId {
                    odata_id: "/redfish/v1/Chassis/Card1/NetworkAdapters".to_string(),
                }),
                ..Default::default()
            })
        })
    }

    fn get_chassis_network_adapters<'a>(
        &'a self,
        _chassis_id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move { Ok(vec!["NvidiaNetworkAdapter".to_string()]) })
    }

    fn get_chassis_network_adapter<'a>(
        &'a self,
        _chassis_id: &'a str,
        _id: &'a str,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::chassis::NetworkAdapter, RedfishError>,
    > {
        Box::pin(async move {
            Ok(serde_json::from_str(
                r##"
            {
                "@odata.id": "/redfish/v1/Chassis/Card1/NetworkAdapters/NvidiaNetworkAdapter",
                "@odata.type": "#NetworkAdapter.v1_9_0.NetworkAdapter",
                "Id": "NetworkAdapter",
                "Manufacturer": "Nvidia",
                "Name": "NvidiaNetworkAdapter",
                "NetworkDeviceFunctions": {
                  "@odata.id": "/redfish/v1/Chassis/Card1/NetworkAdapters/NvidiaNetworkAdapter/NetworkDeviceFunctions"
                },
                "Ports": {
                  "@odata.id": "/redfish/v1/Chassis/Card1/NetworkAdapters/NvidiaNetworkAdapter/Ports"
                }
              }
            "##)
                .unwrap())
        })
    }

    fn get_chassis_assembly<'a>(
        &'a self,
        _id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Assembly, RedfishError>> {
        Box::pin(async move { unimplemented!() })
    }

    fn get_manager_ethernet_interfaces<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<std::string::String>, RedfishError>> {
        Box::pin(async move { Ok(vec!["eth0".to_string(), "vlan4040".to_string()]) })
    }

    fn get_manager_ethernet_interface<'a>(
        &'a self,
        _id: &'a str,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::ethernet_interface::EthernetInterface, RedfishError>,
    > {
        Box::pin(
            async move { Ok(libredfish::model::ethernet_interface::EthernetInterface::default()) },
        )
    }

    fn get_system_ethernet_interfaces<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<std::string::String>, RedfishError>> {
        Box::pin(async move { Ok(vec!["oob_net0".to_string()]) })
    }

    fn get_system_ethernet_interface<'a>(
        &'a self,
        _id: &'a str,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::ethernet_interface::EthernetInterface, RedfishError>,
    > {
        Box::pin(
            async move { Ok(libredfish::model::ethernet_interface::EthernetInterface::default()) },
        )
    }

    fn get_software_inventories<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<std::string::String>, RedfishError>> {
        Box::pin(async move {
            Ok(vec![
                "BMC_Firmware".to_string(),
                "Bluefield_FW_ERoT".to_string(),
                "DPU_NIC".to_string(),
            ])
        })
    }

    fn get_system<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::model::ComputerSystem, RedfishError>>
    {
        Box::pin(async move {
            let id = self
                .state
                .lock()
                .unwrap()
                .system_id
                .clone()
                .unwrap_or_else(|| "Bluefield".to_string());
            let chassis = self
                .state
                .lock()
                .unwrap()
                .system_chassis_ids
                .iter()
                .map(|id| ODataId {
                    odata_id: format!("/redfish/v1/Chassis/{id}"),
                })
                .collect::<Vec<_>>();
            Ok(libredfish::model::ComputerSystem {
                odata: libredfish::model::OData {
                    odata_id: format!("/redfish/v1/Systems/{id}"),
                    ..Default::default()
                },
                id,
                links: (!chassis.is_empty()).then_some(
                    libredfish::model::system::ComputerSystemLinks {
                        chassis: Some(chassis),
                        managed_by: None,
                    },
                ),
                boot_progress: Some(libredfish::model::BootProgress {
                    last_state: Some(libredfish::model::BootProgressTypes::OSRunning),
                    last_state_time: Some(Utc::now().to_string()),
                    oem_last_state: Some("OSRunning".to_string()),
                }),
                ..Default::default()
            })
        })
    }

    fn get_secure_boot<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::secure_boot::SecureBoot, RedfishError>,
    > {
        Box::pin(async move {
            let secure_boot_enabled = self
                .state
                .clone()
                .lock()
                .unwrap()
                .secure_boot
                .load(Ordering::Relaxed);
            Ok(libredfish::model::secure_boot::SecureBoot {
                odata: ODataLinks {
                    odata_context: None,
                    odata_id: "/redfish/v1/Systems/Bluefield/SecureBoot".to_string(),
                    odata_type: "#SecureBoot.v1_1_0.SecureBoot".to_string(),
                    odata_etag: None,
                    links: None,
                },
                id: "SecureBoot".to_string(),
                name: "UEFI Secure Boot".to_string(),
                secure_boot_current_boot: if secure_boot_enabled {
                    Some(EnabledDisabled::Enabled)
                } else {
                    Some(EnabledDisabled::Disabled)
                },
                secure_boot_enable: Some(secure_boot_enabled),
                secure_boot_mode: Some(SecureBootMode::UserMode),
            })
        })
    }

    fn disable_secure_boot<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn get_network_device_functions<'a>(
        &'a self,
        _chassis_id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<std::string::String>, RedfishError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn get_network_device_function<'a>(
        &'a self,
        _chassis_id: &'a str,
        _id: &'a str,
        _port: Option<&'a str>,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::network_device_function::NetworkDeviceFunction, RedfishError>,
    > {
        Box::pin(async move {
            Ok(
                libredfish::model::network_device_function::NetworkDeviceFunction {
                    odata: None,
                    description: None,
                    id: None,
                    ethernet: None,
                    name: None,
                    net_dev_func_capabilities: Some(Vec::new()),
                    net_dev_func_type: None,
                    links: None,
                    oem: None,
                },
            )
        })
    }

    fn get_ports<'a>(
        &'a self,
        _chassis_id: &'a str,
        _network_adapter: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<std::string::String>, RedfishError>> {
        Box::pin(async move {
            let count = self
                .state
                .lock()
                .unwrap()
                .network_adapter_port_mac_addresses
                .len();
            Ok((0..count).map(|index| index.to_string()).collect())
        })
    }

    fn get_port<'a>(
        &'a self,
        _chassis_id: &'a str,
        _network_adapter: &'a str,
        id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::model::port::NetworkPort, RedfishError>>
    {
        Box::pin(async move {
            let index = id
                .parse::<usize>()
                .map_err(|error| RedfishError::GenericError {
                    error: format!("invalid simulated network adapter port ID {id}: {error}"),
                })?;
            let state = self.state.lock().unwrap();
            let mac_address = state
                .network_adapter_port_mac_addresses
                .get(index)
                .copied()
                .ok_or_else(|| RedfishError::GenericError {
                    error: format!("unknown simulated network adapter port ID {id}"),
                })?;
            Ok(libredfish::model::port::NetworkPort {
                odata: None,
                description: None,
                id: Some(id.to_string()),
                name: None,
                link_status: None,
                link_network_technology: None,
                current_speed_gbps: None,
                ethernet: Some(libredfish::model::port::PortEthernet {
                    associated_mac_addresses: vec![mac_address.to_string()],
                }),
                oem: None,
            })
        })
    }

    fn change_uefi_password<'a>(
        &'a self,
        _current_uefi_password: &'a str,
        new_uefi_password: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move {
            let pause = {
                let mut state = self.state.lock().unwrap();
                if let Some(message) = &state.uefi_password_change_error {
                    return Err(RedfishError::GenericError {
                        error: message.clone(),
                    });
                }
                state
                    .platform_actions
                    .push(RedfishSimPlatformAction::ChangeUefiPassword {
                        host: self._host.clone(),
                    });
                state.uefi_password_change_pause.take()
            };
            if let Some((started, resume)) = pause {
                started
                    .send(new_uefi_password.to_string())
                    .expect("password change observer dropped");
                resume.await.ok();
            }
            Ok(None)
        })
    }

    fn change_boot_order<'a>(
        &'a self,
        _boot_array: Vec<String>,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn create_user<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
        _role_id: libredfish::RoleId,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            if state.users.contains_key(username) {
                return Err(RedfishError::HTTPErrorCode {
                    url: "AccountService/Accounts".to_string(),
                    status_code: http::StatusCode::BAD_REQUEST,
                    response_body: format!(
                        r##"{{
                "UserName@Message.ExtendedInfo": [
                  {{
                    "@odata.type": "#Message.v1_1_1.Message",
                    "Message": "The requested resource of type ManagerAccount with the property UserName with the value {username} already exists.",
                    "MessageArgs": [
                      "ManagerAccount",
                      "UserName",
                      "{username}"
                    ],
                    "MessageId": "Base.1.15.0.ResourceAlreadyExists",
                    "MessageSeverity": "Critical",
                    "Resolution": "Do not repeat the create operation as the resource has already been created."
                  }}
                ]
              }}"##
                    ),
                });
            }

            state
                .users
                .insert(username.to_string(), password.to_string());
            Ok(())
        })
    }

    fn delete_user<'a>(
        &'a self,
        _username: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn get_service_root<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::service_root::ServiceRoot, RedfishError>,
    > {
        Box::pin(async move {
            // Never hold the simulator lock while modelling an unresponsive BMC.
            let delay = self.state.lock().unwrap().service_root_delay;
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let state = self.state.lock().unwrap();
            let vendor = state
                .service_root_vendor
                .clone()
                .unwrap_or_else(|| "Nvidia".to_string());
            let product = state
                .service_root_product
                .clone()
                .unwrap_or_else(|| "GB200 NVL".to_string());
            Ok(ServiceRoot {
                vendor: Some(vendor),
                product: Some(product),
                systems: state.systems_collection_uri.clone().map(ODataId::from),
                component_integrity: Some(ODataId {
                    odata_id: "Valid Data".to_string(),
                }),
                ..Default::default()
            })
        })
    }

    fn get_systems<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            // Check auth so credential fallback is observable.
            self.authorize(&mut state, "Systems")?;
            Ok(Vec::new())
        })
    }

    fn get_managers<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn get_manager<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<libredfish::model::Manager, RedfishError>> {
        Box::pin(async move {
            let mut manager: libredfish::model::Manager = serde_json::from_str(
                r##"{
            "@odata.id": "/redfish/v1/Managers/Bluefield_BMC",
            "@odata.type": "#Manager.v1_14_0.Manager",
            "Actions": {
              "#Manager.Reset": {
                "@Redfish.ActionInfo": "/redfish/v1/Managers/Bluefield_BMC/ResetActionInfo",
                "target": "/redfish/v1/Managers/Bluefield_BMC/Actions/Manager.Reset"
              },
              "#Manager.ResetToDefaults": {
                "ResetType@Redfish.AllowableValues": [
                  "ResetAll"
                ],
                "target": "/redfish/v1/Managers/Bluefield_BMC/Actions/Manager.ResetToDefaults"
              }
            },
            "CommandShell": {
              "ConnectTypesSupported": [
                "SSH"
              ],
              "MaxConcurrentSessions": 1,
              "ServiceEnabled": true
            },
            "DateTime": "2024-04-09T11:13:49+00:00",
            "DateTimeLocalOffset": "+00:00",
            "Description": "Baseboard Management Controller",
            "EthernetInterfaces": {
              "@odata.id": "/redfish/v1/Managers/Bluefield_BMC/EthernetInterfaces"
            },
            "FirmwareVersion": "bf-23.10-5-0-g87a8acd1708.1701259870.8631477",
            "GraphicalConsole": {
              "ConnectTypesSupported": [
                "KVMIP"
              ],
              "MaxConcurrentSessions": 4,
              "ServiceEnabled": true
            },
            "Id": "Bluefield_BMC",
            "LastResetTime": "2024-04-01T13:04:04+00:00",
            "LogServices": {
                "@odata.id": "/redfish/v1/Managers/Bluefield_BMC/LogServices"
              },
              "ManagerType": "BMC",
              "Model": "OpenBmc",
              "Name": "OpenBmc Manager",
              "NetworkProtocol": {
                "@odata.id": "/redfish/v1/Managers/Bluefield_BMC/NetworkProtocol"
              },
              "Oem": {
                "@odata.id": "/redfish/v1/Managers/Bluefield_BMC/Oem",
                "@odata.type": "#OemManager.Oem",
                "Nvidia": {
                  "@odata.id": "/redfish/v1/Managers/Bluefield_BMC/Oem/Nvidia"
                },
                "OpenBmc": {
                  "@odata.id": "/redfish/v1/Managers/Bluefield_BMC/Oem/OpenBmc",
                  "@odata.type": "#OemManager.OpenBmc",
                  "Certificates": {
                    "@odata.id": "/redfish/v1/Managers/Bluefield_BMC/Truststore/Certificates"
                  }
                }
              },
              "PowerState": "On",
              "SerialConsole": {
                "ConnectTypesSupported": [
                  "IPMI",
                  "SSH"
                ],
                "MaxConcurrentSessions": 15,
                "ServiceEnabled": true
              },
              "ServiceEntryPointUUID": "a614e837-6b4a-4560-8c22-c6ed1b96c7c9",
              "Status": {
                "Conditions": [],
                "Health": "OK",
                "HealthRollup": "OK",
                "State": "Starting"
              },
              "UUID": "0b623306-fa7f-42d2-809d-a63a13d49c8d"
        }"##,
            )
            .unwrap();
            // Update the date_time to current time for tests, applying any
            // configured offset so tests can simulate an out-of-sync BMC clock.
            let offset = self.state.lock().unwrap().bmc_time_offset_seconds;
            manager.date_time = Some(chrono::Utc::now() + chrono::Duration::seconds(offset));
            Ok(manager)
        })
    }

    fn bmc_reset_to_defaults<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let intercept = self.state.lock().unwrap().next_bmc_factory_reset.take();
            let result = if let Some(intercept) = intercept {
                let (respond, response) = tokio::sync::oneshot::channel();
                intercept
                    .send(BmcFactoryResetRequest {
                        host: self._host.clone(),
                        respond,
                    })
                    .expect("test must receive the intercepted reset request");
                response
                    .await
                    .expect("test must respond to the reset request")
            } else {
                Ok(())
            };
            let mut state = self.state.lock().unwrap();
            state
                .hosts
                .get_mut(&self._host)
                .unwrap()
                .actions
                .push(if result.is_err() {
                    RedfishSimAction::BmcResetToDefaultsFailed
                } else {
                    RedfishSimAction::BmcResetToDefaults
                });
            result
        })
    }

    fn get_system_event_log<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<libredfish::model::sel::LogEntry>, RedfishError>>
    {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn get_bmc_event_log<'a>(
        &'a self,
        _from: Option<chrono::DateTime<chrono::Utc>>,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<libredfish::model::sel::LogEntry>, RedfishError>>
    {
        Box::pin(async move {
            if let Some(entries) = &self.state.lock().unwrap().bmc_event_log {
                return Ok(entries.clone());
            }
            Err(RedfishError::NotSupported(
                "BMC Event Log not supported for tests".to_string(),
            ))
        })
    }

    fn get_tasks<'a>(&'a self) -> libredfish::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let host_state = state.hosts.get_mut(&self._host).unwrap();
            if host_state.bmc_reset_unavailable_polls > 0 {
                host_state.bmc_reset_unavailable_polls -= 1;
                return Err(RedfishError::GenericError {
                    error: "BMC reset is still in progress".to_string(),
                });
            }
            Ok(Vec::new())
        })
    }

    fn add_secure_boot_certificate<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Task, RedfishError>> {
        Box::pin(async move {
            Ok(Task {
                odata: ODataLinks {
                    odata_context: None,
                    odata_id: "odata_id".to_string(),
                    odata_type: "odata_type".to_string(),
                    odata_etag: None,
                    links: None,
                },
                id: "".to_string(),
                messages: Vec::new(),
                name: None,
                task_state: None,
                task_status: None,
                task_monitor: None,
                percent_complete: None,
                start_time: None,
                end_time: None,
                payload: None,
                hide_payload: None,
            })
        })
    }

    fn enable_secure_boot<'a>(&'a self) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            self.state
                .clone()
                .lock()
                .unwrap()
                .secure_boot
                .store(true, Ordering::Relaxed);
            Ok(())
        })
    }

    fn change_username<'a>(
        &'a self,
        _old_name: &'a str,
        _new_name: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }
    fn get_accounts<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<Vec<libredfish::model::account_service::ManagerAccount>, RedfishError>,
    > {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            if state.get_accounts_error {
                return Err(sim_http_error(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    "AccountService/Accounts",
                    "sim: forced get_accounts error",
                ));
            }
            // Reading the account collection is gated behind login on a real BMC,
            // so authorize the credential this client was created with (a no-op
            // unless enforcement is on).
            self.authorize(&mut state, "AccountService/Accounts")?;
            let accounts = state
                .users
                .keys()
                .map(|name| libredfish::model::account_service::ManagerAccount {
                    odata: libredfish::model::OData::default(),
                    id: Some(name.clone()),
                    username: name.clone(),
                    password: None,
                    role_id: "Administrator".to_string(),
                    name: None,
                    description: None,
                    enabled: Some(true),
                    locked: Some(false),
                })
                .collect();
            Ok(accounts)
        })
    }
    fn set_machine_password_policy<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }
    fn update_firmware_multipart<'a>(
        &'a self,
        _filename: &'a Path,
        _reboot: bool,
        _timeout: Duration,
        _component_type: ComponentType,
    ) -> libredfish::RedfishFuture<'a, Result<String, RedfishError>> {
        Box::pin(async move {
            let delay = self
                .state
                .lock()
                .unwrap()
                .firmware_upload_delay
                .unwrap_or(Duration::from_secs(4));
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            self.state.lock().unwrap().firmware_upload_count += 1;
            Ok("0".to_string())
        })
    }

    fn get_job_state<'a>(
        &'a self,
        _job_id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<JobState, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            if let Some(error) = state.next_job_state_error.take() {
                return Err(error);
            }
            Ok(state
                .job_state_sequence
                .pop_front()
                .unwrap_or(JobState::Unknown))
        })
    }

    fn get_collection<'a>(
        &'a self,
        id: ODataId,
    ) -> libredfish::RedfishFuture<'a, Result<Collection, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.resource_requests.push(id.odata_id.clone());
            if state.resource_failures.contains(&id.odata_id) {
                return Err(RedfishError::GenericError {
                    error: format!("resource {} is unavailable", id.odata_id),
                });
            }
            let body = match state.resources.get(&id.odata_id) {
                Some(body) => serde_json::from_str(body).map_err(|source| {
                    RedfishError::JsonDeserializeError {
                        url: id.odata_id.clone(),
                        body: body.clone(),
                        source,
                    }
                })?,
                None => HashMap::new(),
            };
            Ok(Collection {
                url: id.odata_id,
                body,
            })
        })
    }

    fn get_resource<'a>(
        &'a self,
        id: ODataId,
    ) -> libredfish::RedfishFuture<'a, Result<Resource, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state.resource_requests.push(id.odata_id.clone());
            if state.resource_failures.contains(&id.odata_id) {
                return Err(RedfishError::GenericError {
                    error: format!("resource {} is unavailable", id.odata_id),
                });
            }
            match state.resources.get(&id.odata_id) {
                Some(body) => Ok(Resource {
                    url: id.odata_id,
                    raw: serde_json::value::RawValue::from_string(body.clone())
                        .expect("configured resource is valid JSON"),
                }),
                None => Ok(Resource {
                    url: String::new(),
                    raw: Default::default(),
                }),
            }
        })
    }

    fn set_boot_order_dpu_first<'a>(
        &'a self,
        boot_interface: libredfish::BootInterfaceRef<'a>,
    ) -> libredfish::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let host_state = state.hosts.get_mut(&self._host).unwrap();
            // Reordering only promotes an existing boot device; it can't
            // re-create a de-enumerated one. So the order reads as configured
            // exactly when this host's HTTP boot device is currently enabled.
            host_state.is_boot_order_setup = Some(host_state.http_dev1_enabled);
            host_state
                .boot_interface_targets
                .push(Some(RedfishSimBootInterfaceRef::from(boot_interface)));
            host_state
                .actions
                .push(RedfishSimAction::SetBootOrderDpuFirst {
                    boot_interface_mac: boot_interface_ref_to_string(boot_interface),
                });
            Ok(None)
        })
    }

    fn clear_uefi_password<'a>(
        &'a self,
        _current_uefi_password: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move { Ok(None) })
    }

    fn get_base_network_adapters<'a>(
        &'a self,
        _system_id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move { Ok(vec![]) })
    }

    fn get_base_network_adapter<'a>(
        &'a self,
        _system_id: &'a str,
        _id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<NetworkAdapter, RedfishError>> {
        Box::pin(async move {
            unimplemented!();
        })
    }

    fn chassis_reset<'a>(
        &'a self,
        chassis_id: &'a str,
        reset_type: SystemPowerControl,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let host_state = state.hosts.get_mut(&self._host).unwrap();
            host_state.actions.push(RedfishSimAction::ChassisReset {
                chassis_id: chassis_id.to_string(),
                reset_type,
            });
            if let Some(error) = state.next_chassis_reset_error.take() {
                return Err(error);
            }
            Ok(())
        })
    }

    fn get_update_service<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<UpdateService, RedfishError>> {
        Box::pin(async move {
            unimplemented!();
        })
    }

    fn get_base_mac_address<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move { Ok(Some("a088c208804c".to_string())) })
    }

    fn lockdown_bmc<'a>(
        &'a self,
        target: EnabledDisabled,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            if state
                .next_lockdown_bmc_error
                .as_ref()
                .is_some_and(|(failed, _)| *failed == target)
            {
                let (_, error) = state.next_lockdown_bmc_error.take().unwrap();
                return Err(RedfishError::GenericError { error });
            }
            if state.lockdown_bmc_applies.unwrap_or(true) {
                let host_state = state.hosts.get_mut(&self._host).unwrap();
                host_state.lockdown = target;
            }
            Ok(())
        })
    }

    fn get_gpu_sensors<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<GPUSensors>, RedfishError>> {
        Box::pin(async move {
            unimplemented!();
        })
    }

    fn get_drives_metrics<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<Drives>, RedfishError>> {
        Box::pin(async move {
            unimplemented!();
        })
    }

    fn set_enable_onboard_nics<'a>(
        &'a self,
        enable_onboard_nics: EnabledDisabled,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let error = state.next_onboard_nics_error.take();
            let host = state.hosts.get_mut(&self._host).unwrap();
            if let Some(error) = error {
                host.actions
                    .push(RedfishSimAction::SetEnableOnboardNicsFailed(
                        enable_onboard_nics,
                    ));
                return Err(RedfishError::GenericError { error });
            }
            host.onboard_nics = Some(enable_onboard_nics);
            host.actions
                .push(RedfishSimAction::SetEnableOnboardNics(enable_onboard_nics));
            Ok(())
        })
    }

    fn are_onboard_nics_enabled<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Option<EnabledDisabled>, RedfishError>> {
        Box::pin(async move {
            Ok(self
                .state
                .lock()
                .unwrap()
                .hosts
                .get(&self._host)
                .unwrap()
                .onboard_nics)
        })
    }

    fn is_ipmi_over_lan_enabled<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<bool, RedfishError>> {
        Box::pin(async move { Ok(false) })
    }

    fn enable_ipmi_over_lan<'a>(
        &'a self,
        _target: EnabledDisabled,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn enable_rshim_bmc<'a>(&'a self) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn clear_nvram<'a>(&'a self) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn get_nic_mode<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Option<NicMode>, RedfishError>> {
        Box::pin(async move { Ok(None) })
    }

    fn set_nic_mode<'a>(
        &'a self,
        _mode: NicMode,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn enable_infinite_boot<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn is_infinite_boot_enabled<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Option<bool>, RedfishError>> {
        Box::pin(async move { Ok(None) })
    }

    fn reset_bios<'a>(&'a self) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move { Ok(()) })
    }

    fn set_host_rshim<'a>(
        &'a self,
        _enabled: EnabledDisabled,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            self.state.lock().unwrap().platform_actions.push(
                RedfishSimPlatformAction::SetHostRshim {
                    host: self._host.clone(),
                },
            );
            Ok(())
        })
    }

    fn get_host_rshim<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Option<EnabledDisabled>, RedfishError>> {
        Box::pin(async move { Ok(None) })
    }

    fn set_idrac_lockdown<'a>(
        &'a self,
        enabled: EnabledDisabled,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let host = self._host.clone();
            state.hosts.get_mut(&host).unwrap().lockdown = enabled;
            state
                .platform_actions
                .push(RedfishSimPlatformAction::SetIdracLockdown { host, enabled });
            Ok(())
        })
    }

    fn get_boss_controller<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<'a, Result<Option<BossController>, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            if let Some(error) = state.next_boss_controller_error.take() {
                return Err(error);
            }
            Ok(state.boss_controller.clone())
        })
    }

    fn decommission_storage_controller<'a>(
        &'a self,
        controller_id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let host = state.hosts.get_mut(&self._host).unwrap();
            host.actions
                .push(RedfishSimAction::DecommissionStorageController {
                    controller_id: controller_id.to_string(),
                });
            host.boss_decommission_results
                .pop_front()
                .unwrap_or(Ok(None))
        })
    }

    fn create_storage_volume<'a>(
        &'a self,
        controller_id: &'a str,
        volume_name: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let host = state.hosts.get_mut(&self._host).unwrap();
            host.boss_create_requests
                .push((controller_id.to_string(), volume_name.to_string()));
            host.boss_create_results.pop_front().unwrap_or(Ok(None))
        })
    }

    fn is_boot_order_setup<'a>(
        &'a self,
        boot_interface: libredfish::BootInterfaceRef<'a>,
    ) -> libredfish::RedfishFuture<'a, Result<bool, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let host_state = state.hosts.get_mut(&self._host).unwrap();
            // Readiness is per-host: it defaults to configured (`true`) and is
            // updated only by this host's own `set_boot_order_dpu_first` /
            // `set_is_boot_order_setup`, so other hosts can't flip it.
            let is_boot_order_setup = host_state.is_boot_order_setup.unwrap_or(true);
            host_state
                .boot_interface_targets
                .push(Some(RedfishSimBootInterfaceRef::from(boot_interface)));
            host_state.actions.push(RedfishSimAction::IsBootOrderSetup {
                boot_interface_mac: boot_interface_ref_to_string(boot_interface),
            });
            Ok(is_boot_order_setup)
        })
    }

    fn is_bios_setup<'a>(
        &'a self,
        boot_interface: Option<libredfish::BootInterfaceRef<'a>>,
    ) -> libredfish::RedfishFuture<'a, Result<bool, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state
                .hosts
                .get_mut(&self._host)
                .unwrap()
                .boot_interface_targets
                .push(boot_interface.map(RedfishSimBootInterfaceRef::from));
            state
                .platform_actions
                .push(RedfishSimPlatformAction::IsBiosSetup {
                    host: self._host.clone(),
                });
            Ok(state.is_bios_setup.unwrap_or(true))
        })
    }

    fn get_secure_boot_certificate<'a>(
        &'a self,
        _database_id: &'a str,
        _certificate_id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Certificate, RedfishError>> {
        Box::pin(async move {
            Ok(Certificate {
                certificate_string: String::new(),
                certificate_type: "PEM".to_string(),
                issuer: HashMap::new(),
                valid_not_before: String::new(),
                valid_not_after: String::new(),
            })
        })
    }

    fn get_secure_boot_certificates<'a>(
        &'a self,
        _database_id: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Vec<String>, RedfishError>> {
        Box::pin(async move { Ok(vec!["1".to_string()]) })
    }

    fn get_component_integrities<'a>(
        &'a self,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::component_integrity::ComponentIntegrities, RedfishError>,
    > {
        Box::pin(async move {
            let delay = self.state.lock().unwrap().component_integrities_delay;
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if self.state.lock().unwrap().no_component_integrities {
                return Ok(ComponentIntegrities {
                    members: Vec::new(),
                    name: "ComponentIntegrities".to_string(),
                    count: 0,
                });
            }
            Ok(ComponentIntegrities {
                members: vec![ComponentIntegrity {
                    component_integrity_enabled: true,
                    component_integrity_type: "SPDM".to_string(),
                    component_integrity_type_version: "1.1.0".to_string(),
                    id: "ERoT_BMC_0".to_string(),
                    name: "SPDM Integrity for ERoT_BMC_0".to_string(),
                    target_component_uri: Some("/redfish/v1/Chassis/ERoT_BMC_0".to_string()),
                    spdm: Some(libredfish::model::component_integrity::SPDMData {
                        identity_authentication:
                            libredfish::model::component_integrity::IdentityAuthentication { responder_authentication: libredfish::model::component_integrity::ResponderAuthentication {
                                component_certificate: Some(ODataId {
                                    odata_id:
                                        "/redfish/v1/Chassis/ERoT_BMC_0/Certificates/CertChain"
                                            .to_string(),
                                }),
                            } },
                        requester: ODataId {
                            odata_id: "/redfish/v1/Managers/BMC_0".to_string(),
                        },
                    }),
                    actions: Some(libredfish::model::component_integrity::SPDMActions {
                        get_signed_measurements: Some(
                            libredfish::model::component_integrity::SPDMGetSignedMeasurements {
                                action_info: Some("/redfish/v1/ComponentIntegrity/ERoT_BMC_0/SPDMGetSignedMeasurementsActionInfo".to_string()),
                                target: "/redfish/v1/ComponentIntegrity/ERoT_BMC_0/Actions/ComponentIntegrity.SPDMGetSignedMeasurements".to_string(),
                            },
                        ),
                    }),
                    links: Some(
                        libredfish::model::component_integrity::ComponentsProtectedLinks {
                            components_protected: vec![ODataId{ odata_id: "/redfish/v1/Managers/BMC_0".to_string() }]
                        },
                    ),
                },
                ComponentIntegrity {
                    component_integrity_enabled: true,
                    component_integrity_type: "SPDM".to_string(),
                    component_integrity_type_version: "1.1.0".to_string(),
                    id: "HGX_IRoT_GPU_0".to_string(),
                    name: "SPDM Integrity for HGX_IRoT_GPU_0".to_string(),
                    target_component_uri: Some("/redfish/v1/Chassis/HGX_IRoT_GPU_0".to_string()),
                    spdm: Some(libredfish::model::component_integrity::SPDMData {
                        identity_authentication:
                            libredfish::model::component_integrity::IdentityAuthentication { responder_authentication: libredfish::model::component_integrity::ResponderAuthentication {
                                component_certificate: Some(ODataId {
                                    odata_id:
                                        "/redfish/v1/Chassis/HGX_IRoT_GPU_0/Certificates/CertChain"
                                            .to_string(),
                                }),
                            } },
                        requester: ODataId {
                            odata_id: "/redfish/v1/Managers/BMC_0".to_string(),
                        },
                    }),
                    actions: Some(libredfish::model::component_integrity::SPDMActions {
                        get_signed_measurements: Some(
                            libredfish::model::component_integrity::SPDMGetSignedMeasurements {
                                action_info: Some("/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_0/SPDMGetSignedMeasurementsActionInfo".to_string()),
                                target: "/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_0/Actions/ComponentIntegrity.SPDMGetSignedMeasurements".to_string(),
                            },
                        ),
                    }),
                    links: Some(
                        libredfish::model::component_integrity::ComponentsProtectedLinks {
                            components_protected: vec![ODataId{ odata_id: "/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_0".to_string() }]
                        },
                    ),
                },
                ComponentIntegrity {
                    component_integrity_enabled: true,
                    component_integrity_type: "SPDM".to_string(),
                    component_integrity_type_version: "1.1.0".to_string(),
                    id: "HGX_IRoT_GPU_1".to_string(),
                    name: "SPDM Integrity for HGX_IRoT_GPU_1".to_string(),
                    target_component_uri: Some("/redfish/v1/Chassis/HGX_IRoT_GPU_1".to_string()),
                    spdm: Some(libredfish::model::component_integrity::SPDMData {
                        identity_authentication:
                            libredfish::model::component_integrity::IdentityAuthentication { responder_authentication: libredfish::model::component_integrity::ResponderAuthentication {
                                component_certificate: Some(ODataId {
                                    odata_id:
                                        "/redfish/v1/Chassis/HGX_IRoT_GPU_1/Certificates/CertChain"
                                            .to_string(),
                                }),
                            } },
                        requester: ODataId {
                            odata_id: "/redfish/v1/Managers/BMC_0".to_string(),
                        },
                    }),
                    actions: Some(libredfish::model::component_integrity::SPDMActions {
                        get_signed_measurements: Some(
                            libredfish::model::component_integrity::SPDMGetSignedMeasurements {
                                action_info: Some("/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_1/SPDMGetSignedMeasurementsActionInfo".to_string()),
                                target: "/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_1/Actions/ComponentIntegrity.SPDMGetSignedMeasurements".to_string(),
                            },
                        ),
                    }),
                    links: Some(
                        libredfish::model::component_integrity::ComponentsProtectedLinks {
                            components_protected: vec![ODataId{ odata_id: "/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_1".to_string() }]
                        },
                    ),
                },
                ComponentIntegrity {
                    component_integrity_enabled: true,
                    component_integrity_type: "SPDM".to_string(),
                    component_integrity_type_version: "1.1.0".to_string(),
                    id: "HGX_IRoT_GPU_2".to_string(),
                    name: "SPDM Integrity for HGX_IRoT_GPU_2".to_string(),
                    target_component_uri: Some("/redfish/v1/Chassis/HGX_IRoT_GPU_2".to_string()),
                    spdm: Some(libredfish::model::component_integrity::SPDMData {
                        identity_authentication:
                            libredfish::model::component_integrity::IdentityAuthentication { responder_authentication: libredfish::model::component_integrity::ResponderAuthentication {
                                component_certificate: Some(ODataId {
                                    odata_id:
                                        "/redfish/v1/Chassis/HGX_IRoT_GPU_2/Certificates/CertChain"
                                            .to_string(),
                                }),
                            } },
                        requester: ODataId {
                            odata_id: "/redfish/v1/Managers/BMC_0".to_string(),
                        },
                    }),
                    actions: Some(libredfish::model::component_integrity::SPDMActions {
                        get_signed_measurements: Some(
                            libredfish::model::component_integrity::SPDMGetSignedMeasurements {
                                action_info: Some("/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_2/SPDMGetSignedMeasurementsActionInfo".to_string()),
                                target: "/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_2/Actions/ComponentIntegrity.SPDMGetSignedMeasurements".to_string(),
                            },
                        ),
                    }),
                    links: Some(
                        libredfish::model::component_integrity::ComponentsProtectedLinks {
                            components_protected: vec![ODataId{ odata_id: "/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_2".to_string() }]
                        },
                    ),
                },
                // The next two repeat an ID a member above already used, which
                // real Redfish forbids within a collection. They are here so a
                // caller that skipped the eligibility rules would collide on
                // the ID rather than quietly attest the wrong entry: one is
                // TPM rather than SPDM, the other is disabled.
                ComponentIntegrity {
                    component_integrity_enabled: true,
                    component_integrity_type: "TPM".to_string(),
                    component_integrity_type_version: "1.1.0".to_string(),
                    id: "HGX_IRoT_GPU_1".to_string(),
                    name: "SPDM Integrity for HGX_IRoT_GPU_1".to_string(),
                    target_component_uri: Some("/redfish/v1/Chassis/HGX_IRoT_GPU_1".to_string()),
                    spdm: Some(libredfish::model::component_integrity::SPDMData {
                        identity_authentication:
                            libredfish::model::component_integrity::IdentityAuthentication { responder_authentication: libredfish::model::component_integrity::ResponderAuthentication {
                                component_certificate: Some(ODataId {
                                    odata_id:
                                        "/redfish/v1/Chassis/HGX_IRoT_GPU_1/Certificates/CertChain"
                                            .to_string(),
                                }),
                            } },
                        requester: ODataId {
                            odata_id: "/redfish/v1/Managers/BMC_0".to_string(),
                        },
                    }),
                    actions: Some(libredfish::model::component_integrity::SPDMActions {
                        get_signed_measurements: Some(
                            libredfish::model::component_integrity::SPDMGetSignedMeasurements {
                                action_info: Some("/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_1/SPDMGetSignedMeasurementsActionInfo".to_string()),
                                target: "/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_1/Actions/ComponentIntegrity.SPDMGetSignedMeasurements".to_string(),
                            },
                        ),
                    }),
                    links: Some(
                        libredfish::model::component_integrity::ComponentsProtectedLinks {
                            components_protected: vec![ODataId{ odata_id: "/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_1".to_string() }]
                        },
                    ),
                },
                ComponentIntegrity {
                    component_integrity_enabled: false,
                    component_integrity_type: "SPDM".to_string(),
                    component_integrity_type_version: "1.1.0".to_string(),
                    id: "HGX_IRoT_GPU_1".to_string(),
                    name: "SPDM Integrity for HGX_IRoT_GPU_1".to_string(),
                    target_component_uri: Some("/redfish/v1/Chassis/HGX_IRoT_GPU_1".to_string()),
                    spdm: Some(libredfish::model::component_integrity::SPDMData {
                        identity_authentication:
                            libredfish::model::component_integrity::IdentityAuthentication { responder_authentication: libredfish::model::component_integrity::ResponderAuthentication {
                                component_certificate: Some(ODataId {
                                    odata_id:
                                        "/redfish/v1/Chassis/HGX_IRoT_GPU_1/Certificates/CertChain"
                                            .to_string(),
                                }),
                            } },
                        requester: ODataId {
                            odata_id: "/redfish/v1/Managers/BMC_0".to_string(),
                        },
                    }),
                    actions: Some(libredfish::model::component_integrity::SPDMActions {
                        get_signed_measurements: Some(
                            libredfish::model::component_integrity::SPDMGetSignedMeasurements {
                                action_info: Some("/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_1/SPDMGetSignedMeasurementsActionInfo".to_string()),
                                target: "/redfish/v1/ComponentIntegrity/HGX_IRoT_GPU_1/Actions/ComponentIntegrity.SPDMGetSignedMeasurements".to_string(),
                            },
                        ),
                    }),
                    links: Some(
                        libredfish::model::component_integrity::ComponentsProtectedLinks {
                            components_protected: vec![ODataId{ odata_id: "/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_1".to_string() }]
                        },
                    ),
                },
                ],
                name: "ComponentIntegrities".to_string(),
                count: 6,
            })
        })
    }

    fn get_firmware_for_component<'a>(
        &'a self,
        component_integrity_id: &'a str,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::software_inventory::SoftwareInventory, RedfishError>,
    > {
        Box::pin(async move {
            if self.state.lock().unwrap().firmware_for_component_error {
                return Err(RedfishError::GenericError {
                    error: "Firmware for Component Error".to_string(),
                });
            }
            if !component_integrity_id.contains("HGX_IRoT_GPU_") {
                return Err(RedfishError::NotSupported(
                    "not supported device".to_string(),
                ));
            }
            Ok(SoftwareInventory {
                odata: ODataLinks {
                    odata_context: None,
                    odata_id: "/redfish/v1/UpdateService/FirmwareInventory/HGX_FW_GPU_0"
                        .to_string(),
                    odata_type: "#SoftwareInventory.v1_4_0.SoftwareInventory".to_string(),
                    odata_etag: None,
                    links: None,
                },
                description: None,
                id: component_integrity_id.to_string(),
                version: Some("97.00.82.00.5F".to_string()),
                release_date: None,
            })
        })
    }

    fn get_component_ca_certificate<'a>(
        &'a self,
        _url: &'a str,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::component_integrity::CaCertificate, RedfishError>,
    > {
        Box::pin(async move {
            Ok(serde_json::from_str(r#"{
    "@odata.id": "/redfish/v1/Chassis/HGX_IRoT_GPU_0/Certificates/CertChain",
    "@odata.type": "Certificate.v1_5_0.Certificate",
    "CertificateString": "-----BEGIN CERTIFICATE-----\nMIIDdDCCAvqgAwIBAgIUdgzUdmT3058TdKflDS6w/mP3ps3F9n3TLq8GZw3U9tiL3T57skQBoIL\nTssh8Q5sdh+fdbgkiawE0IKvw26uFwIwZ0UBCk+3B6JuSijznMdCaX+lwxJ0Eq7V\nSFpkQATVveySG/Qo8NreDDAfu5dAcVBr\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nMIICjjCCAhWgAwIBAgIJQMW6N4r97aTmMAoGCCqGSM49BAMDMFcxKzApBgNVBAMM\nIk5WSURJQSBHQjEwMCBQcm92aXNpb25lciBJQ0EgMDAwMDAxGzAZBgNVBAoMEk5W\nSURJQSBDb3Jwb3JhdGlvbjELMAkGA1UEBhMCVVMwIBcNMjMwNjIwMDAwMDAwWhgP\nOTk5OTEyMzEyMzU5NTlaMGQxGzAZBgNVBAUTEjQwQzVCQTM3OEFGREVEQTRFNjEL\nMAkGA1UEBhMCVVMxGzAZBgNVBAoMEk5WSURJQSBDb3Jwb3JhdGlvbjEbMBkGA1UE\nAwwSR0IxMDAgQTAxIEZTUCBCUk9NMHYwEAYHKoZIzj0CAQYFK4EEACIDYgAE4j9u\nVBS3aGs3+UXZz0zjA75rR4+vZ/dmSi077kPcErBP7TeY82L2YfmaEpB2H/aEw9x3\n8aTby9x+920rG9NN+8O8CBKzQW7YBpwGFUkmnLtcN34cMEw2gwUGTEvdtPfdo4Gd\nMIGaMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgIEMDcGCCsGAQUFBwEB\nBCswKTAnBggrBgEFBQcwAYYbaHR0cDovL29jc3AubmRpcy5udmlkaWEuY29tMB0G\nA1UdDgQWBBSRs+v751iHdsbshaYSkL+OTRhnfTAfBgNVHSMEGDAWgBQD78BUvvHZ\nTb1ls+d0V1ySn+B2RTAKBggqhkjOPQQDAwNnADBkAjANWRl8oyEkvYEk2KOY6YgS\nesPo7Wjnvpox3fLIk6FCxcX0Zirezk1T6COhPIK95PACMG5JPYssNlWpjeWOLs5x\nkyAyW2sgtXU9RKxm6i8lmjWyXG3odPVUF8F12CaIxTp5eg==\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nMIICrjCCAjOgAwIBAgIQXYBfwgLOvCcgRkD8IC+BhTAKBggqhkjOPQQDAzA9MR4w\nHAYDVQQDDBVOVklESUEgR0IxMDAgSWRlbnRpdHkxGzAZBgNVBAoMEk5WSURJQSBD\nb3Jwb3JhdGlvbjAgFw0yMzA2MjAwMDAwMDBaGA85OTk5MTIzMTIzNTk1OVowVzEr\nMCkGA1UEAwwiTlZJRElBIEdCMTAwIFByb3Zpc2lvbmVyIElDQSAwMDAwMDEbMBkG\nA1UECgwSTlZJRElBIENvcnBvcmF0aW9uMQswCQYDVQQGEwJVUzB2MBAGByqGSM49\nAgEGBSuBBAAiA2IABBdKHmiD7JKUIKnyKTdLazbcVBj9HMpHaOE9nEcQvoeoZeHn\nV1Gc+SwOvxtMl7tckYLx4BQLEs/AXWYx0hAVleVP3krbeIfWtmEwsPa9IQQ4APpH\nOYZp9QwBoYHNcci9c6OB2zCB2DAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQE\nAwIBBjA8BgNVHR8ENTAzMDGgL6AthitodHRwOi8vY3JsLm5kaXMubnZpZGlhLmNv\nbS9jcmwvbDItZ2IxMDAuY3JsMDcGCCsGAQUFBwEBBCswKTAnBggrBgEFBQcwAYYb\naHR0cDovL29jc3AubmRpcy5udmlkaWEuY29tMB0GA1UdDgQWBBQD78BUvvHZTb1l\ns+d0V1ySn+B2RTAfBgNVHSMEGDAWgBTtqWR9ZFo/Pa3Guetkw1uSG6TgAjAKBggq\nhkjOPQQDAwNpADBmAjEA8M2NglY92IX9SQrtvdfMTxl4A02CqLHZeleuBHgRX7Mn\n5C7jfE5c23Ejl0j1JnB1AjEAt+tHqjht6MbZJtLX/09pFnFgcTHG0erYR8v375gq\niC3QSP6Khjum4ukzH0KV6JRm\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nMIICijCCAhCgAwIBAgIQV7ceDOVWAwo2pOUrTKlfHjAKBggqhkjOPQQDAzA1MSIw\nIAYDVQQDDBlOVklESUEgRGV2aWNlIElkZW50aXR5IENBMQ8wDQYDVQQKDAZOVklE\nSUEwIBcNMjMwMTAxMDAwMDAwWhgPOTk5OTEyMzEyMzU5NTlaMD0xHjAcBgNVBAMM\nFU5WSURJQSBHQjEwMCBJZGVudGl0eTEbMBkGA1UECgwSTlZJRElBIENvcnBvcmF0\naW9uMHYwEAYHKoZIzj0CAQYFK4EEACIDYgAE/XKlEaBWlqMDj+rpBFEjY2LYS+Ja\niRyYigtuUNpFRia3nsWoBwewhLA1wrw56KAGDXInX5Yde14hqPXCgjUzNkbN5mrC\nmya7oXdUtVYA186E9LlPsm8YEwiPaDd/3Vl8o4HaMIHXMA8GA1UdEwEB/wQFMAMB\nAf8wDgYDVR0PAQH/BAQDAgEGMDsGA1UdHwQ0MDIwMKAuoCyGKmh0dHA6Ly9jcmwu\nbmRpcy5udmlkaWEuY29tL2NybC9sMS1yb290LmNybDA3BggrBgEFBQcBAQQrMCkw\nJwYIKwYBBQUHMAGGG2h0dHA6Ly9vY3NwLm5kaXMubnZpZGlhLmNvbTAdBgNVHQ4E\nFgQU7alkfWRaPz2txrnrZMNbkhuk4AIwHwYDVR0jBBgwFoAUV4X/g/JjzGV9aLc6\nW/SNSsv7SV8wCgYIKoZIzj0EAwMDaAAwZQIwSDCBZ6OhBe4gV1ueWUwYAeDI/LAj\nS8GSEh5PxCwiHMs1EYcOGlCX2e/RlJ8lDFuGAjEAwFOOiBjvktWQP8Fgj7hGefny\nJPhnEXLwVYUemI4ejiPsua4GKin56ip9ZoEHdBUQ\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nMIICCzCCAZCgAwIBAgIQLTZwscoQBBHB/sDoKgZbVDAKBggqhkjOPQQDAzA1MSIw\nIAYDVQQDDBlOVklESUEgRGV2aWNlIElkZW50aXR5IENBMQ8wDQYDVQQKDAZOVklE\nSUEwIBcNMjExMTA1MDAwMDAwWhgPOTk5OTEyMzEyMzU5NTlaMDUxIjAgBgNVBAMM\nGU5WSURJQSBEZXZpY2UgSWRlbnRpdHkgQ0ExDzANBgNVBAoMBk5WSURJQTB2MBAG\nByqGSM49AgEGBSuBBAAiA2IABA5MFKM7+KViZljbQSlgfky/RRnEQScW9NDZF8SX\ngAW96r6u/Ve8ZggtcYpPi2BS4VFu6KfEIrhN6FcHG7WP05W+oM+hxj7nyA1r1jkB\n2Ry70YfThX3Ba1zOryOP+MJ9vaNjMGEwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8B\nAf8EBAMCAQYwHQYDVR0OBBYEFFeF/4PyY8xlfWi3Olv0jUrL+0lfMB8GA1UdIwQY\nMBaAFFeF/4PyY8xlfWi3Olv0jUrL+0lfMAoGCCqGSM49BAMDA2kAMGYCMQCPeFM3\nTASsKQVaT+8S0sO9u97PVGCpE9d/I42IT7k3UUOLSR/qvJynVOD1vQKVXf0CMQC+\nEY55WYoDBvs2wPAH1Gw4LbcwUN8QCff8bFmV4ZxjCRr4WXTLFHBKjbfneGSBWwA=\n-----END CERTIFICATE-----\n",
    "CertificateType": "PEMchain",
    "CertificateUsageTypes": [
        "Device"
    ],
    "Id": "CertChain",
    "Name": "HGX_IRoT_GPU_0 Certificate Chain",
    "SPDM": {
        "SlotId": 0
    }
}"#).unwrap())
        })
    }

    fn trigger_evidence_collection<'a>(
        &'a self,
        url: &'a str,
        nonce: &'a str,
    ) -> libredfish::RedfishFuture<'a, Result<Task, RedfishError>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state
                .evidence_collection_requests
                .push((url.to_string(), nonce.to_string()));
            let task_id = format!(
                "{TRIGGER_EVIDENCE_TASK_ID}-{}",
                state.evidence_collection_requests.len()
            );
            let task_str = format!(
                r##"{{
                    "@odata.id": "/redfish/v1/TaskService/Tasks/{task_id}",
                    "@odata.type": "#Task.v1_4_3.Task",
                    "Id": "{task_id}"
                }}"##
            );
            Ok(serde_json::from_str(&task_str).unwrap())
        })
    }

    fn get_evidence<'a>(
        &'a self,
        _url: &'a str,
    ) -> libredfish::RedfishFuture<
        'a,
        Result<libredfish::model::component_integrity::Evidence, RedfishError>,
    > {
        Box::pin(async move {
            Ok(serde_json::from_str(r#"{
  "HashingAlgorithm": "TPM_ALG_SHA_512",
  "SignedMeasurements": "EeAB/81ALklRkZ0fn8F7O77CNxHPOc8qUBSxyklrCAUYJkkLATUAATIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABxanBrNxxfwfICAJzQ0008O0greTQqXk737JD0VEpjAwAAJiAwRSQU+6KuRrawestxwit0TbmColQFu1wvCp+l1Iwchz0xEfaiI6r4lmCUk5tL0DPnBnYBurQrNIrqqwk5G1C+H5VW25T+N/B+8oojcVByle4LCq6pubLivQGKAYPb",
  "SigningAlgorithm": "TPM_ALG_ECDSA_ECC_NIST_P384",
  "Version": "1.1.0"
}"#).unwrap())
        })
    }

    fn set_host_privilege_level<'a>(
        &'a self,
        _level: HostPrivilegeLevel,
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            self.state.lock().unwrap().platform_actions.push(
                RedfishSimPlatformAction::SetHostPrivilegeLevel {
                    host: self._host.clone(),
                },
            );
            Ok(())
        })
    }

    fn set_utc_timezone<'a>(&'a self) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .hosts
                .get_mut(&self._host)
                .unwrap()
                .actions
                .push(RedfishSimAction::SetUtcTimezone);
            Ok(())
        })
    }

    fn set_ntp_servers<'a>(
        &'a self,
        servers: &'a [String],
    ) -> libredfish::RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .hosts
                .get_mut(&self._host)
                .unwrap()
                .actions
                .push(RedfishSimAction::SetNtpServers(servers.to_vec()));
            Ok(())
        })
    }
}

#[async_trait]
impl RedfishClientPool for RedfishSim {
    async fn create_client_without_mutation_retries(
        &self,
        host: &str,
        port: Option<u16>,
        auth: RedfishAuth,
        vendor: Option<RedfishVendor>,
    ) -> Result<Box<dyn Redfish>, RedfishClientCreationError> {
        // The simulator applies each action directly, without an HTTP retry layer.
        self.create_client(host, port, auth, vendor).await
    }

    async fn create_client(
        &self,
        host: &str,
        port: Option<u16>,
        auth: RedfishAuth,
        vendor: Option<RedfishVendor>,
    ) -> Result<Box<dyn Redfish>, RedfishClientCreationError> {
        let pause = {
            let mut state = self.state.lock().unwrap();
            state.create_client_calls.push(CreateClientCall {
                host: host.to_string(),
                vendor,
                auth: (&auth).into(),
                auth_key: match &auth {
                    RedfishAuth::Key(key) => Some(key.to_key_str().to_string()),
                    _ => None,
                },
            });
            if let Some(error) = state.create_client_error.clone() {
                return Err(RedfishClientCreationError::RedfishError(
                    RedfishError::GenericError { error },
                ));
            }
            let default_lockdown = state.default_lockdown.unwrap_or(EnabledDisabled::Disabled);
            state
                .hosts
                .entry(host.to_string())
                .or_insert(RedfishSimHostState {
                    lockdown: default_lockdown,
                    ..Default::default()
                });
            if state.fw_version.is_empty() {
                state.fw_version = Arc::new("24.10-17".to_string());
            }
            state.next_client_pause.take()
        };
        if let Some((started, resume)) = pause
            && started.send(()).is_ok()
        {
            resume.await.ok();
        }
        // Client creation can wait on credentials or authentication before returning a client.
        let delay = self.state.lock().unwrap().create_client_delay;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(Box::new(RedfishSimClient {
            state: self.state.clone(),
            _host: host.to_string(),
            _port: port,
            auth,
        }))
    }

    fn credential_reader(&self) -> &dyn CredentialReader {
        &self.credential_manager
    }
}

impl From<Arc<RedfishSim>> for super::DirectRedfishPool {
    fn from(sim: Arc<RedfishSim>) -> Self {
        Self(sim)
    }
}
