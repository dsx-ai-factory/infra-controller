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

//! Per-operation RED metrics for every Redfish client the pool creates.
//!
//! [`InstrumentedRedfish`] decorates a [`Redfish`] client so that each trait
//! method records the shared outbound-call triad from
//! [`carbide_instrument::red`]:
//! `carbide_external_call_duration_milliseconds{backend = "redfish",
//! operation, outcome}`. The pool wraps every client it hands out
//! ([`super::implementation`]), so the one decorator covers every consumer
//! -- machine-controller, spdm-controller, site-explorer, preingestion, and
//! the rest -- without touching their call sites. The `operation` label
//! normally matches the trait method name. Family-aware boot methods keep
//! the labels of their original BIOS and boot-order operations. Direct calls
//! that need response metadata unavailable through the trait also have fixed
//! labels. None of these labels come from URLs or other wire data.
//!
//! This backend's `outcome` has a third value beyond the shared helper's
//! ok/error: `unsupported`, for calls a vendor answers with a local
//! [`RedfishError::NotSupported`] stub -- an expected answer, not an
//! external-call failure (see [`InstrumentedRedfish::instrumented_redfish`]).
//!
//! Two kinds of methods are written out by hand rather than by the
//! delegation macro. Password-bearing operations supply their password
//! arguments to the instrumentation boundary, which sanitizes returned errors.
//! Local capability checks perform no BMC I/O, so they delegate without
//! recording an external call.
//!
//! All decorated consumers receive categorical NICo failure diagnostics without
//! URLs or response text. Enabled dependency logs are separate from this boundary.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use carbide_instrument::red;
use libredfish::model::account_service::ManagerAccount;
use libredfish::model::certificate::Certificate;
use libredfish::model::component_integrity::{CaCertificate, ComponentIntegrities, Evidence};
use libredfish::model::oem::nvidia_dpu::{HostPrivilegeLevel, NicMode};
use libredfish::model::power::Power;
use libredfish::model::secure_boot::SecureBoot;
use libredfish::model::sel::LogEntry;
use libredfish::model::sensor::GPUSensors;
use libredfish::model::service_root::ServiceRoot;
use libredfish::model::software_inventory::SoftwareInventory;
use libredfish::model::storage::Drives;
use libredfish::model::task::Task;
use libredfish::model::thermal::Thermal;
use libredfish::model::update_service::{ComponentType, TransferProtocolType, UpdateService};
use libredfish::model::{BootOption, ComputerSystem, Manager, ODataId};
use libredfish::standard::RedfishStandard;
use libredfish::{
    Assembly, BiosProfileType, BiosProfileVendor, Boot, BootInterfaceRef, BootOptions,
    BootOverride, BossController, Chassis, Collection, EnabledDisabled, EthernetInterface,
    HttpBootFamily, JobState, MachineSetupStatus, ManagerResetType, NetworkAdapter,
    NetworkDeviceFunction, NetworkPort, PCIeDevice, PowerState, Redfish, RedfishError,
    RedfishFuture, Resource, RoleId, SpxNicModelAndName, Status, SystemPowerControl,
};

/// The `backend` label every Redfish external call records under.
pub(super) const REDFISH_BACKEND: &str = "redfish";

/// A [`Redfish`] client whose every call records the RED triad.
pub(super) struct InstrumentedRedfish {
    instrumentation: carbide_instrument::Instrumentation,
    inner: Box<dyn Redfish>,
    /// Retained to scrub known secrets from an untrusted BMC error before returning it.
    authentication_sensitive_values: Vec<String>,
}

impl InstrumentedRedfish {
    pub(super) fn new(
        inner: Box<dyn Redfish>,
        authentication_sensitive_values: Vec<String>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        Self {
            instrumentation,
            inner,
            authentication_sensitive_values: authentication_sensitive_values
                .into_iter()
                .filter(|value| !value.is_empty())
                .collect(),
        }
    }

    /// Times a single Redfish call on the shared RED instrument. The client's
    /// authentication secrets and any password arguments belonging to this
    /// operation are union-redacted before an error is returned. The diagnostic
    /// uses a fixed category, independently of the dependency's error text.
    async fn instrumented_redfish<'a, T, const N: usize>(
        &'a self,
        operation: &'static str,
        additional_sensitive_values: [&'a str; N],
        call: impl Future<Output = Result<T, RedfishError>> + 'a,
    ) -> Result<T, RedfishError> {
        instrumented_redfish_call(
            &self.instrumentation,
            operation,
            true,
            self.authentication_sensitive_values
                .iter()
                .map(String::as_str)
                .chain(additional_sensitive_values),
            call,
        )
        .await
    }
}

/// Instruments client creation without changing its existing outcome contract:
/// every initialization error remains an `error`, including `NotSupported`.
pub(super) async fn instrumented_redfish_initialization<'a, T>(
    instrumentation: &carbide_instrument::Instrumentation,
    operation: &'static str,
    sensitive_values: impl IntoIterator<Item = &'a str>,
    call: impl Future<Output = Result<T, RedfishError>>,
) -> Result<T, RedfishError> {
    instrumented_redfish_call(instrumentation, operation, false, sensitive_values, call).await
}

/// Records `NotSupported` as an expected `unsupported` outcome for ordinary
/// operations, while initialization deliberately passes `false` so it keeps
/// the pre-existing error contract. All other failures emit one WARN.
#[tracing::instrument(
    name = "redfish_call",
    skip_all,
    fields(backend = REDFISH_BACKEND, operation = operation, outcome = tracing::field::Empty)
)]
async fn instrumented_redfish_call<'a, T>(
    instrumentation: &carbide_instrument::Instrumentation,
    operation: &'static str,
    not_supported_is_expected: bool,
    sensitive_values: impl IntoIterator<Item = &'a str>,
    call: impl Future<Output = Result<T, RedfishError>>,
) -> Result<T, RedfishError> {
    let sensitive_values = sensitive_values
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();

    // Measure only the external future. Sanitization and diagnostic logging
    // are local work and must not inflate the outbound-call latency metric.
    let started = Instant::now();
    let result = call.await;
    let external_duration = started.elapsed();

    // Returned errors retain their existing detail after known-secret scrubbing.
    // The NICo diagnostic below never formats dependency text or URLs.
    let result = if sensitive_values.is_empty() {
        result
    } else {
        result.map_err(|error| super::redact_passwords(error, &sensitive_values))
    };
    let is_expected_not_supported =
        not_supported_is_expected && matches!(&result, Err(RedfishError::NotSupported(_)));
    let outcome = match &result {
        Ok(_) => "ok",
        Err(_) if is_expected_not_supported => "unsupported",
        Err(_) => "error",
    };
    tracing::Span::current().record("outcome", outcome);
    red::record(
        instrumentation,
        REDFISH_BACKEND,
        operation,
        outcome,
        external_duration.as_secs_f64() * 1_000.0,
    );
    if let Err(error) = &result
        && !is_expected_not_supported
    {
        // The existing `error` field intentionally contains a fixed category,
        // independent of the scrubbed dependency detail returned to the caller.
        match error {
            RedfishError::HTTPErrorCode { status_code, .. } => tracing::warn!(
                backend = REDFISH_BACKEND,
                operation,
                http_status = status_code.as_u16(),
                error = "http_error",
                "external call failed"
            ),
            _ => tracing::warn!(
                backend = REDFISH_BACKEND,
                operation,
                error = "redfish_error",
                "external call failed"
            ),
        }
    }
    result
}

/// Generates the delegating trait methods: each one passes its arguments to
/// the inner client and records the RED triad. The method name is the
/// `operation` label unless an alias keeps an existing metric series.
/// Entries give the `Ok` type; the macro restores the
/// `RedfishFuture<Result<_, RedfishError>>` shell.
macro_rules! delegate_with_red {
    (@operation $method:ident => $alias:ident) => { stringify!($alias) };
    (@operation $method:ident) => { stringify!($method) };
    ($(
        fn $method:ident<$lt:lifetime>(
            & $selflt:lifetime self
            $(, $arg:ident : $ty:ty )* $(,)?
        ) -> $ok:ty $(=> $alias:ident)?;
    )+) => {
        $(
            fn $method<$lt>(
                & $selflt self
                $(, $arg : $ty )*
            ) -> RedfishFuture<$lt, Result<$ok, RedfishError>> {
                Box::pin(self.instrumented_redfish(
                    delegate_with_red!(@operation $method $(=> $alias)?),
                    [],
                    self.inner.$method($( $arg ),*),
                ))
            }
        )+
    };
}

impl Redfish for InstrumentedRedfish {
    fn std_redfish(&self) -> &RedfishStandard {
        self.inner.std_redfish()
    }

    delegate_with_red! {
        fn change_username<'a>(&'a self, old_name: &'a str, new_name: &'a str) -> ();
        fn get_accounts<'a>(&'a self) -> Vec<ManagerAccount>;
        fn delete_user<'a>(&'a self, username: &'a str) -> ();
        fn get_firmware<'a>(&'a self, id: &'a str) -> SoftwareInventory;
        fn get_software_inventories<'a>(&'a self) -> Vec<String>;
        fn get_tasks<'a>(&'a self) -> Vec<String>;
        fn get_task<'a>(&'a self, id: &'a str) -> Task;
        fn cancel_task<'a>(&'a self, id: &'a str) -> bool;
        fn get_power_state<'a>(&'a self) -> PowerState;
        fn get_service_root<'a>(&'a self) -> ServiceRoot;
        fn get_systems<'a>(&'a self) -> Vec<String>;
        fn get_system<'a>(&'a self) -> ComputerSystem;
        fn get_managers<'a>(&'a self) -> Vec<String>;
        fn get_manager<'a>(&'a self) -> Manager;
        fn get_secure_boot<'a>(&'a self) -> SecureBoot;
        fn disable_secure_boot<'a>(&'a self) -> ();
        fn enable_secure_boot<'a>(&'a self) -> ();
        fn get_secure_boot_certificate<'a>(
            &'a self,
            database_id: &'a str,
            certificate_id: &'a str,
        ) -> Certificate;
        fn get_secure_boot_certificates<'a>(&'a self, database_id: &'a str) -> Vec<String>;
        fn add_secure_boot_certificate<'a>(
            &'a self,
            pem_cert: &'a str,
            database_id: &'a str,
        ) -> Task;
        fn get_power_metrics<'a>(&'a self) -> Power;
        fn power<'a>(&'a self, action: SystemPowerControl) -> ();
        fn bmc_reset<'a>(&'a self, reset_type: Option<ManagerResetType>) -> ();
        fn chassis_reset<'a>(
            &'a self,
            chassis_id: &'a str,
            reset_type: SystemPowerControl,
        ) -> ();
        fn bmc_reset_to_defaults<'a>(&'a self) -> ();
        fn get_thermal_metrics<'a>(&'a self) -> Thermal;
        fn get_gpu_sensors<'a>(&'a self) -> Vec<GPUSensors>;
        fn get_system_event_log<'a>(&'a self) -> Vec<LogEntry>;
        fn get_bmc_event_log<'a>(
            &'a self,
            from: Option<chrono::DateTime<chrono::Utc>>,
        ) -> Vec<LogEntry>;
        fn get_drives_metrics<'a>(&'a self) -> Vec<Drives>;
        fn machine_setup<'a>(
            &'a self,
            boot_interface: Option<BootInterfaceRef<'a>>,
            bios_profiles: &'a BiosProfileVendor,
            selected_profile: BiosProfileType,
            oem_manager_profiles: &'a BiosProfileVendor,
        ) -> Option<String>;
        fn machine_setup_for_http_boot<'a>(
            &'a self,
            boot_interface: Option<BootInterfaceRef<'a>>,
            bios_profiles: &'a BiosProfileVendor,
            selected_profile: BiosProfileType,
            oem_manager_profiles: &'a BiosProfileVendor,
            family: HttpBootFamily,
        ) -> Option<String> => machine_setup;
        fn machine_setup_status<'a>(
            &'a self,
            boot_interface: Option<BootInterfaceRef<'a>>,
        ) -> MachineSetupStatus;
        fn set_enable_onboard_nics<'a>(&'a self, enable_onboard_nics: EnabledDisabled) -> ();
        fn are_onboard_nics_enabled<'a>(&'a self) -> Option<EnabledDisabled>;
        fn is_bios_setup<'a>(&'a self, boot_interface: Option<BootInterfaceRef<'a>>) -> bool;
        fn is_bios_setup_for_http_boot<'a>(
            &'a self,
            boot_interface: Option<BootInterfaceRef<'a>>,
            family: HttpBootFamily,
        ) -> bool => is_bios_setup;
        fn set_machine_password_policy<'a>(&'a self) -> ();
        fn lockdown<'a>(&'a self, target: EnabledDisabled) -> ();
        fn lockdown_status<'a>(&'a self) -> Status;
        fn setup_serial_console<'a>(&'a self) -> ();
        fn serial_console_status<'a>(&'a self) -> Status;
        fn get_boot_options<'a>(&'a self) -> BootOptions;
        fn get_boot_option<'a>(&'a self, option_id: &'a str) -> BootOption;
        fn boot_once<'a>(&'a self, target: Boot) -> ();
        fn boot_first<'a>(&'a self, target: Boot) -> ();
        fn set_boot_override<'a>(&'a self, settings: BootOverride) -> Option<String>;
        fn change_boot_order<'a>(&'a self, boot_array: Vec<String>) -> ();
        fn clear_tpm<'a>(&'a self) -> ();
        fn pcie_devices<'a>(&'a self) -> Vec<PCIeDevice>;
        fn update_firmware<'a>(&'a self, filename: tokio::fs::File) -> Task;
        fn update_firmware_multipart<'a>(
            &'a self,
            firmware: &'a Path,
            reboot: bool,
            timeout: Duration,
            component_type: ComponentType,
        ) -> String;
        fn update_firmware_simple_update<'a>(
            &'a self,
            image_uri: &'a str,
            targets: Vec<String>,
            transfer_protocol: TransferProtocolType,
        ) -> Task;
        fn bios<'a>(&'a self) -> HashMap<String, serde_json::Value>;
        fn set_bios<'a>(&'a self, values: HashMap<String, serde_json::Value>) -> ();
        fn reset_bios<'a>(&'a self) -> ();
        fn pending<'a>(&'a self) -> HashMap<String, serde_json::Value>;
        fn clear_pending<'a>(&'a self) -> ();
        fn get_network_device_functions<'a>(&'a self, chassis_id: &'a str) -> Vec<String>;
        fn get_network_device_function<'a>(
            &'a self,
            chassis_id: &'a str,
            id: &'a str,
            port: Option<&'a str>,
        ) -> NetworkDeviceFunction;
        fn get_chassis_all<'a>(&'a self) -> Vec<String>;
        fn get_chassis<'a>(&'a self, id: &'a str) -> Chassis;
        fn get_chassis_assembly<'a>(&'a self, chassis_id: &'a str) -> Assembly;
        fn get_chassis_network_adapters<'a>(&'a self, chassis_id: &'a str) -> Vec<String>;
        fn get_chassis_network_adapter<'a>(
            &'a self,
            chassis_id: &'a str,
            id: &'a str,
        ) -> NetworkAdapter;
        fn get_base_network_adapters<'a>(&'a self, system_id: &'a str) -> Vec<String>;
        fn get_base_network_adapter<'a>(
            &'a self,
            system_id: &'a str,
            id: &'a str,
        ) -> NetworkAdapter;
        fn get_ports<'a>(
            &'a self,
            chassis_id: &'a str,
            network_adapter: &'a str,
        ) -> Vec<String>;
        fn get_port<'a>(
            &'a self,
            chassis_id: &'a str,
            network_adapter: &'a str,
            id: &'a str,
        ) -> NetworkPort;
        fn get_manager_ethernet_interfaces<'a>(&'a self) -> Vec<String>;
        fn get_manager_ethernet_interface<'a>(&'a self, id: &'a str) -> EthernetInterface;
        fn get_system_ethernet_interfaces<'a>(&'a self) -> Vec<String>;
        fn get_system_ethernet_interface<'a>(&'a self, id: &'a str) -> EthernetInterface;
        fn get_job_state<'a>(&'a self, job_id: &'a str) -> JobState;
        fn get_resource<'a>(&'a self, id: ODataId) -> Resource;
        fn get_collection<'a>(&'a self, id: ODataId) -> Collection;
        fn set_boot_order_dpu_first<'a>(
            &'a self,
            boot_interface: BootInterfaceRef<'a>,
        ) -> Option<String>;
        fn set_http_boot_first<'a>(
            &'a self,
            boot_interface: BootInterfaceRef<'a>,
            family: HttpBootFamily,
        ) -> Option<String> => set_boot_order_dpu_first;
        fn get_update_service<'a>(&'a self) -> UpdateService;
        fn get_base_mac_address<'a>(&'a self) -> Option<String>;
        fn lockdown_bmc<'a>(&'a self, target: EnabledDisabled) -> ();
        fn is_ipmi_over_lan_enabled<'a>(&'a self) -> bool;
        fn enable_ipmi_over_lan<'a>(&'a self, target: EnabledDisabled) -> ();
        fn enable_rshim_bmc<'a>(&'a self) -> ();
        fn clear_nvram<'a>(&'a self) -> ();
        fn get_nic_mode<'a>(&'a self) -> Option<NicMode>;
        fn set_nic_mode<'a>(&'a self, mode: NicMode) -> ();
        fn enable_infinite_boot<'a>(&'a self) -> ();
        fn is_infinite_boot_enabled<'a>(&'a self) -> Option<bool>;
        fn set_host_rshim<'a>(&'a self, enabled: EnabledDisabled) -> ();
        fn get_host_rshim<'a>(&'a self) -> Option<EnabledDisabled>;
        fn set_idrac_lockdown<'a>(&'a self, enabled: EnabledDisabled) -> ();
        fn get_boss_controller<'a>(&'a self) -> Option<BossController>;
        fn decommission_storage_controller<'a>(
            &'a self,
            controller_id: &'a str,
        ) -> Option<String>;
        fn create_storage_volume<'a>(
            &'a self,
            controller_id: &'a str,
            volume_name: &'a str,
        ) -> Option<String>;
        fn is_boot_order_setup<'a>(&'a self, boot_interface: BootInterfaceRef<'a>) -> bool;
        fn is_http_boot_first<'a>(
            &'a self,
            boot_interface: BootInterfaceRef<'a>,
            family: HttpBootFamily,
        ) -> bool => is_boot_order_setup;
        fn get_component_integrities<'a>(&'a self) -> ComponentIntegrities;
        fn get_firmware_for_component<'a>(
            &'a self,
            component_integrity_id: &'a str,
        ) -> SoftwareInventory;
        fn get_component_ca_certificate<'a>(&'a self, url: &'a str) -> CaCertificate;
        fn trigger_evidence_collection<'a>(&'a self, url: &'a str, nonce: &'a str) -> Task;
        fn get_evidence<'a>(&'a self, url: &'a str) -> Evidence;
        fn set_host_privilege_level<'a>(&'a self, level: HostPrivilegeLevel) -> ();
        fn set_utc_timezone<'a>(&'a self) -> ();
        fn set_ntp_servers<'a>(&'a self, servers: &'a [String]) -> ();
        fn get_spx_nic_east_west_control_enabled<'a>(&'a self, nic_index: u8) -> Option<bool>;
        fn set_spx_nic_east_west_control_enabled<'a>(&'a self, nic_index: u8, enabled: bool) -> ();
        fn get_spx_nic_mac_address<'a>(&'a self, nic_index: u8) -> Option<String>;
        fn get_spx_nic_model_and_name<'a>(&'a self, nic_index: u8) -> Option<SpxNicModelAndName>;
    }

    // MARK: - Password-bearing operations
    //
    // These add their password arguments to the authentication password at the
    // instrumentation boundary. Redacting the complete set in one pass avoids
    // partial leaks when two sensitive values overlap.

    fn change_password<'a>(
        &'a self,
        username: &'a str,
        new_pass: &'a str,
    ) -> RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(self.instrumented_redfish(
            "change_password",
            [new_pass],
            self.inner.change_password(username, new_pass),
        ))
    }

    fn change_password_by_id<'a>(
        &'a self,
        account_id: &'a str,
        new_pass: &'a str,
    ) -> RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(self.instrumented_redfish(
            "change_password_by_id",
            [new_pass],
            self.inner.change_password_by_id(account_id, new_pass),
        ))
    }

    fn enable_ipmi_account_access<'a>(
        &'a self,
        account_id: &'a str,
        password: &'a str,
    ) -> RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(self.instrumented_redfish(
            "enable_ipmi_account_access",
            [password],
            self.inner.enable_ipmi_account_access(account_id, password),
        ))
    }

    fn create_user<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
        role_id: RoleId,
    ) -> RedfishFuture<'a, Result<(), RedfishError>> {
        Box::pin(self.instrumented_redfish(
            "create_user",
            [password],
            self.inner.create_user(username, password, role_id),
        ))
    }

    fn change_uefi_password<'a>(
        &'a self,
        current_uefi_password: &'a str,
        new_uefi_password: &'a str,
    ) -> RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(
            self.instrumented_redfish(
                "change_uefi_password",
                [current_uefi_password, new_uefi_password],
                self.inner
                    .change_uefi_password(current_uefi_password, new_uefi_password),
            ),
        )
    }

    fn clear_uefi_password<'a>(
        &'a self,
        current_uefi_password: &'a str,
    ) -> RedfishFuture<'a, Result<Option<String>, RedfishError>> {
        Box::pin(self.instrumented_redfish(
            "clear_uefi_password",
            [current_uefi_password],
            self.inner.clear_uefi_password(current_uefi_password),
        ))
    }

    // MARK: - Local capability checks

    fn ac_powercycle_supported_by_power(&self) -> bool {
        // No BMC I/O happens here, so there is no external call to meter.
        self.inner.ac_powercycle_supported_by_power()
    }
}

#[cfg(test)]
mod tests {
    use carbide_instrument::testing::{CapturedFieldKind, MetricsCapture, capture_logs_async};
    use carbide_secrets::credentials::{CredentialKey, CredentialType};
    use carbide_utils::redfish::redfish_basic_authorization_context;

    use super::*;
    use crate::libredfish::test_support::RedfishSim;
    use crate::libredfish::{RedfishAuth, RedfishClientPool};

    async fn sim_client(
        sim: &RedfishSim,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> InstrumentedRedfish {
        let client = sim
            .create_client(
                "localhost",
                None,
                RedfishAuth::Key(CredentialKey::HostRedfish {
                    credential_type: CredentialType::SiteDefault,
                }),
                None,
            )
            .await
            .expect("sim client");
        InstrumentedRedfish::new(client, Vec::new(), instrumentation)
    }

    #[tokio::test]
    async fn task_cancellation_delegates_and_records_metrics() {
        let sim = RedfishSim::default();
        let metrics = MetricsCapture::owned();
        let client = sim_client(&sim, metrics.instrumentation().clone()).await;

        // Protocol cases belong in libredfish; this proves the adapter forwards
        // the task ID and meters cancellation through the same path as other calls.
        assert!(
            !client
                .cancel_task("task-1")
                .await
                .expect("pending cancellation")
        );
        assert_eq!(sim.task_cancellation_requests(), vec!["task-1"]);
        assert_eq!(
            metrics.histogram_count_delta(
                "carbide_external_call_duration_milliseconds",
                &[
                    ("backend", "redfish"),
                    ("operation", "cancel_task"),
                    ("outcome", "ok"),
                ],
            ),
            1,
        );
    }

    #[tokio::test]
    async fn ipmi_account_access_is_delegated() {
        let sim = RedfishSim::default();
        sim.seed_user("1", "site_pass");
        let client = sim_client(&sim, carbide_instrument::Instrumentation::noop()).await;
        client
            .enable_ipmi_account_access("1", "site_pass")
            .await
            .unwrap();
        assert!(sim.ipmi_account_access_enabled("1"));
    }

    #[tokio::test]
    async fn onboard_nics_methods_delegate_to_vendor_client() {
        let sim = RedfishSim::default();
        let client = sim_client(&sim, carbide_instrument::Instrumentation::noop()).await;
        assert_eq!(client.are_onboard_nics_enabled().await.unwrap(), None);
        let timepoint = sim.timepoint();
        for target in [EnabledDisabled::Enabled, EnabledDisabled::Disabled] {
            client.set_enable_onboard_nics(target).await.unwrap();
            assert_eq!(
                client.are_onboard_nics_enabled().await.unwrap(),
                Some(target)
            );
        }
        assert_eq!(
            sim.actions_since(&timepoint).for_host("localhost"),
            vec![
                crate::libredfish::test_support::RedfishSimAction::SetEnableOnboardNics(
                    EnabledDisabled::Enabled
                ),
                crate::libredfish::test_support::RedfishSimAction::SetEnableOnboardNics(
                    EnabledDisabled::Disabled
                ),
            ]
        );
    }

    #[tokio::test]
    async fn ok_call_records_the_external_call_histogram() {
        let sim = RedfishSim::default();
        let metrics = MetricsCapture::owned();
        let client = sim_client(&sim, metrics.instrumentation().clone()).await;

        assert_eq!(
            client.get_power_state().await.expect("sim power state"),
            PowerState::On,
        );

        assert_eq!(
            metrics.histogram_count_delta(
                "carbide_external_call_duration_milliseconds",
                &[
                    ("backend", "redfish"),
                    ("operation", "get_power_state"),
                    ("outcome", "ok"),
                ],
            ),
            1,
        );
    }

    #[tokio::test]
    async fn failed_call_records_the_error_outcome_and_returns_the_error() {
        let sim = RedfishSim::default();
        let metrics = MetricsCapture::owned();
        let client = sim_client(&sim, metrics.instrumentation().clone()).await;

        // The simulator echoes the missing account ID in a non-HTTP error.
        // Preserve that returned error while the owned diagnostic stays categorical.
        const PRIVATE_ACCOUNT: &str = "private-non-http-account";

        let (result, logs) =
            capture_logs_async(client.change_password_by_id(PRIVATE_ACCOUNT, "site_pass")).await;

        let error = result.expect_err("the account is not seeded");
        assert!(matches!(&error, RedfishError::UserNotFound(id) if id == PRIVATE_ACCOUNT));
        let log = logs
            .iter()
            .find(|log| log.message == "external call failed")
            .expect("failure diagnostic");
        assert_eq!(log.field("error"), Some("redfish_error"));
        assert_eq!(log.field("backend"), Some(REDFISH_BACKEND));
        assert_eq!(log.field("operation"), Some("change_password_by_id"));
        assert!(!format!("{log:?}").contains(PRIVATE_ACCOUNT));

        assert_eq!(
            metrics.histogram_count_delta(
                "carbide_external_call_duration_milliseconds",
                &[
                    ("backend", "redfish"),
                    ("operation", "change_password_by_id"),
                    ("outcome", "error"),
                ],
            ),
            1,
        );
    }

    #[test]
    fn initialization_wrapper_emits_category_and_scrubs_returned_password() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        let metrics = MetricsCapture::owned();
        let mut result = None;
        let logs = carbide_instrument::testing::capture_logs(|| {
            result = Some(rt.block_on(instrumented_redfish_initialization::<()>(
                metrics.instrumentation(),
                "create_client",
                ["secret"],
                std::future::ready(Err(RedfishError::HTTPErrorCode {
                    url: "https://private-initialization-url/redfish/v1".to_string(),
                    status_code: http::StatusCode::UNAUTHORIZED,
                    response_body:
                        r#"{"error":{"message":"credential s\u0065cret rejected private-init-marker https://private-artifact-token/firmware"}}"#.to_string(),
                })),
            )));
        });

        let error = result
            .expect("captured result")
            .expect_err("initialization failure remains an error");
        let RedfishError::HTTPErrorCode { response_body, .. } = error else {
            panic!("HTTP error remains an HTTP error after redaction");
        };
        let response: serde_json::Value =
            serde_json::from_str(&response_body).expect("redacted body remains valid JSON");
        assert_eq!(
            response["error"]["message"],
            "credential REDACTED rejected private-init-marker https://private-artifact-token/firmware"
        );

        let log = logs.first().expect("one initialization failure log");
        assert_eq!(logs.len(), 1);
        assert_eq!(log.field("error"), Some("http_error"));
        for secret in ["secret", r#"s\u0065cret"#] {
            assert!(
                logs.iter().all(|log| !format!("{log:?}").contains(secret)),
                "{secret}"
            );
        }
        assert_eq!(log.field("backend"), Some(REDFISH_BACKEND));
        assert_eq!(log.field("operation"), Some("create_client"));
        assert_eq!(log.field("http_status"), Some("401"));
        assert_eq!(log.field_kind("http_status"), Some(CapturedFieldKind::U64));
        assert_eq!(log.field("url"), None);
        for marker in [
            "private-init-marker",
            "private-artifact-token",
            "private-initialization-url",
        ] {
            assert!(!format!("{log:?}").contains(marker), "{marker}");
        }
        assert_eq!(
            metrics.histogram_count_delta(
                "carbide_external_call_duration_milliseconds",
                &[
                    ("backend", "redfish"),
                    ("operation", "create_client"),
                    ("outcome", "error")
                ],
            ),
            1,
        );
    }

    /// The three-way outcome split: a vendor's local `NotSupported` answer
    /// records `unsupported` with no log line, a genuine failure records
    /// `error` with the single WARN, and both errors propagate untouched.
    #[test]
    fn unsupported_answers_record_their_own_outcome_and_stay_quiet() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        let metrics = MetricsCapture::owned();
        let logs = carbide_instrument::testing::capture_logs(|| {
            rt.block_on(async {
                instrumented_redfish_call::<()>(
                    metrics.instrumentation(),
                    "lockdown_status",
                    true,
                    [],
                    std::future::ready(Err(RedfishError::NotSupported(
                        "vendor answers locally".to_string(),
                    ))),
                )
                .await
                .expect_err("the refusal still propagates");

                let error = instrumented_redfish_call::<()>(
                    metrics.instrumentation(),
                    "lockdown_status",
                    true,
                    [],
                    std::future::ready(Err(RedfishError::HTTPErrorCode {
                        url: "https://private-operation-url/redfish/v1/Systems/1".to_string(),
                        status_code: http::StatusCode::INTERNAL_SERVER_ERROR,
                        response_body: r#"{
                            "error": {
                                "@Message.ExtendedInfo": [{
                                    "Message": "private-operation-marker https://private-operation-artifact/firmware"
                                }]
                            }
                        }"#
                        .to_string(),
                    })),
                )
                .await
                .expect_err("the error still propagates");
                assert!(matches!(error, RedfishError::HTTPErrorCode { .. }));
            });
        });

        let log = logs
            .iter()
            .find(|log| log.message == "external call failed")
            .expect("the genuine failure warns");
        assert_eq!(
            logs.iter()
                .filter(|log| log.message == "external call failed")
                .count(),
            1,
            "only the genuine failure warns; unsupported stays quiet, got {logs:?}",
        );
        assert_eq!(log.field("backend"), Some(REDFISH_BACKEND));
        assert_eq!(log.field("operation"), Some("lockdown_status"));
        assert_eq!(log.field("url"), None);
        assert_eq!(log.field("http_status"), Some("500"));
        assert_eq!(log.field_kind("http_status"), Some(CapturedFieldKind::U64));
        assert_eq!(log.field("error"), Some("http_error"));
        for marker in [
            "private-operation-marker",
            "private-operation-artifact",
            "private-operation-url",
        ] {
            assert!(!format!("{log:?}").contains(marker), "{marker}");
        }
        assert_eq!(
            metrics.histogram_count_delta(
                "carbide_external_call_duration_milliseconds",
                &[
                    ("backend", "redfish"),
                    ("operation", "lockdown_status"),
                    ("outcome", "unsupported"),
                ],
            ),
            1,
        );
        assert_eq!(
            metrics.histogram_count_delta(
                "carbide_external_call_duration_milliseconds",
                &[
                    ("backend", "redfish"),
                    ("operation", "lockdown_status"),
                    ("outcome", "error"),
                ],
            ),
            1,
        );
    }

    /// Verifies ordinary client failures remove plaintext, complete Basic
    /// header, and bare payload forms before crossing the client boundary.
    #[test]
    fn decorated_http_failure_emits_category_and_scrubs_returned_authentication() {
        // Build a decorated client with the same redaction context retained by
        // the production pool for direct Basic authentication.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        let sim = RedfishSim::default();
        let inner = rt
            .block_on(sim.create_client(
                "localhost",
                None,
                RedfishAuth::Direct("root".to_string(), "secret".to_string()),
                None,
            ))
            .expect("sim client");
        let (basic_authorization, sensitive_values) =
            redfish_basic_authorization_context("root", Some("secret"));
        let basic_payload = sensitive_values[1].clone();
        let client = InstrumentedRedfish::new(
            inner,
            sensitive_values,
            carbide_instrument::Instrumentation::noop(),
        );

        // Return an untrusted BMC body that echoes each credential form,
        // including case-normalized schemes and a bare payload.
        let mut result: Option<Result<(), RedfishError>> = None;
        let logs = carbide_instrument::testing::capture_logs(|| {
            result = Some(rt.block_on(client.instrumented_redfish(
                "get_system",
                [],
                std::future::ready(Err(RedfishError::HTTPErrorCode {
                    url: "https://bmc.example/redfish/v1/Systems/1".to_string(),
                    status_code: http::StatusCode::INTERNAL_SERVER_ERROR,
                    response_body: format!(
                        r#"{{"error":{{"message":"credential s\u0065cret or {basic_authorization} or basic {basic_payload} or BASIC {basic_payload} or {basic_payload} rejected"}}}}"#,
                    ),
                })),
            )));
        });

        // The returned error must scrub every authentication form. This NICo
        // diagnostic uses a fixed category rather than the returned body.
        let error = result
            .expect("captured result")
            .expect_err("the simulated HTTP failure remains an error");
        let RedfishError::HTTPErrorCode { response_body, .. } = error else {
            panic!("HTTP error remains an HTTP error after redaction");
        };
        let response: serde_json::Value =
            serde_json::from_str(&response_body).expect("redacted body remains valid JSON");
        assert_eq!(
            response["error"]["message"],
            "credential REDACTED or REDACTED or basic REDACTED or BASIC REDACTED or REDACTED rejected"
        );

        let log = logs.first().expect("one ordinary failure log");
        assert_eq!(logs.len(), 1);
        assert_eq!(log.field("operation"), Some("get_system"));
        assert_eq!(log.field("error"), Some("http_error"));
        // Inspect every captured field, not only the categorical `error` field.
        for secret in [
            "secret",
            r#"s\u0065cret"#,
            basic_authorization.as_str(),
            basic_payload.as_str(),
        ] {
            assert!(
                logs.iter().all(|log| !format!("{log:?}").contains(secret)),
                "{secret}"
            );
        }
    }
}
