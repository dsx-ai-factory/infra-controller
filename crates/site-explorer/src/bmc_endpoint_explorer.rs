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

use std::net::SocketAddr;
use std::sync::Arc;

use bmc_backend::redfish_vendor;
use bmc_platform::{LockdownDesiredState, NicMode, PowerState, ResetType};
use bmc_runtime::DriverConnector;
use carbide_hw_identification::host_serial::HostSerialRules;
use carbide_ipmi::IPMITool;
use carbide_network::ip::IpAddressFamily;
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_redfish::libredfish::DirectRedfishPool;
use carbide_redfish::nv_redfish::NvRedfishClientPool;
use carbide_secrets::credentials::{CredentialManager, Credentials};
use libredfish::model::service_root::RedfishVendor;
use mac_address::MacAddress;
use model::expected_entity::ExpectedEntity;
use model::machine::MachineInterfaceSnapshot;
use model::site_explorer::{
    BlueFieldOperatingMode, EndpointExplorationError, EndpointExplorationReport, LockdownStatus,
};

use super::credentials::{CredentialClient, get_bmc_root_credential_key};
use super::redfish::{BmcAccess, EstablishedBmc, ProxiedPools, RedfishClient};
use super::{
    AuthenticatedBmc, BmcCredentialReconciler, EndpointCredentials, EndpointExplorer,
    PlannedBmcRootCredentials, SiteWideBmcPassword,
};

/// Credential resolution plus authenticated Redfish/IPMI access. Owns the
/// [`AuthenticatedBmc`] implementation, so BMC admin ops live here rather than
/// on the explorer.
#[derive(Clone)]
pub struct AuthenticatedBmcClient {
    pub(super) redfish_client: RedfishClient,
    ipmi_tool: Arc<dyn IPMITool>,
    pub(super) credential_client: CredentialClient,
}

impl AuthenticatedBmcClient {
    /// Build the shared authenticated BMC client used by endpoint exploration
    /// and by callers performing BMC administration.
    ///
    /// `redfish_client_pool` is the direct pool: credential setup
    /// authenticates to the endpoint itself. `proxied` (present only when `[bmc_proxy]` is
    /// enabled) carries the ordinary established-endpoint traffic via
    /// nico-bmc-proxy; with `None`, every operation dials the BMC directly
    /// as before.
    pub fn new(
        redfish_client_pool: DirectRedfishPool,
        nv_redfish_client_pool: Arc<NvRedfishClientPool>,
        proxied: Option<ProxiedPools>,
        ipmi_tool: Arc<dyn IPMITool>,
        credential_manager: Arc<dyn CredentialManager>,
    ) -> Self {
        Self {
            redfish_client: RedfishClient::new(
                redfish_client_pool,
                nv_redfish_client_pool,
                proxied,
            ),
            ipmi_tool,
            credential_client: CredentialClient::new(credential_manager),
        }
    }

    /// Runs moved BMC operations through `driver_connector`; `None` keeps them on
    /// libredfish.
    pub fn with_driver_connector(mut self, driver_connector: Option<Arc<DriverConnector>>) -> Self {
        self.redfish_client.driver_connector = driver_connector;
        self
    }
}

/// An `EndpointExplorer` which uses redfish APIs to query the endpoint
pub struct BmcEndpointExplorer {
    credential_reconciler: Option<BmcCredentialReconciler>,
    bmc_client: Arc<AuthenticatedBmcClient>,
    /// Whether nv-redfish reports include drive firmware inventory entries.
    explore_drive_firmware: bool,
    host_serial_rules: HostSerialRules,
}

impl BmcEndpointExplorer {
    /// Builds an explorer with optional credential setup. Without a reconciler,
    /// exploration requires existing BMC credentials.
    pub fn new(
        bmc_client: Arc<AuthenticatedBmcClient>,
        credential_reconciler: Option<BmcCredentialReconciler>,
    ) -> Self {
        Self {
            credential_reconciler,
            bmc_client,
            explore_drive_firmware: false,
            host_serial_rules: HostSerialRules::default(),
        }
    }

    /// Sets whether nv-redfish reports include drive firmware inventory
    /// entries; off unless set.
    pub fn with_drive_firmware(mut self, explore_drive_firmware: bool) -> Self {
        self.explore_drive_firmware = explore_drive_firmware;
        self
    }

    pub(super) fn with_host_serial_rules(mut self, rules: HostSerialRules) -> Self {
        self.host_serial_rules = rules;
        self
    }

    /// Set the startup-cached DPF capability before exploration starts. When enabled, DPF
    /// owns BF4 service-account passwords and ingestion leaves that account unchanged.
    pub fn set_dpf_per_dpu_bmc_credentials(&self, enabled: bool) {
        if let Some(reconciler) = &self.credential_reconciler {
            reconciler.set_dpf_per_dpu_bmc_credentials(enabled);
        }
    }

    /// Reads the endpoint's Redfish inventory and checks its setup against
    /// the requested HTTP boot family and, when known, the boot NIC.
    /// If required inventory reads succeed, an unsupported family adds a setup
    /// difference without marking the NIC as evaluated. A failed required
    /// read is still an exploration error.
    pub async fn generate_exploration_report(
        &self,
        bmc_ip_address: SocketAddr,
        access: BmcAccess,
        boot_interface: Option<&BootInterfaceTarget>,
        boot_address_family: IpAddressFamily,
    ) -> Result<EndpointExplorationReport, EndpointExplorationError> {
        self.bmc_client
            .redfish_client
            .nv_generate_exploration_report(
                bmc_ip_address,
                access,
                boot_interface,
                boot_address_family,
                self.explore_drive_firmware,
                &|chassis| self.host_serial_rules.needs_chassis_assembly(&chassis.id),
            )
            .await
    }

    async fn root_credentials_for_probe(
        &self,
        mac: MacAddress,
        planned_root: Option<&PlannedBmcRootCredentials>,
    ) -> Result<Credentials, EndpointExplorationError> {
        match planned_root {
            Some(lookup) => lookup.load_full().as_ref().clone(),
            None => self.load_bmc_root_credentials(mac).await,
        }
    }

    /// The BMC's vendor and the `Product` its service root reports, from one
    /// unauthenticated read of the root.
    async fn resolve_redfish_vendor(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        expected: Option<&ExpectedEntity>,
        planned_root: Option<&PlannedBmcRootCredentials>,
    ) -> Result<(RedfishVendor, Option<String>), EndpointExplorationError> {
        let (product, service_root_error) = match self
            .bmc_client
            .redfish_client
            .anonymous_service_root(bmc_ip_address)
            .await
        {
            Ok(root) => match redfish_vendor(&root) {
                Ok(vendor) => return Ok((vendor, root.product)),
                Err(observed) => (
                    root.product,
                    EndpointExplorationError::MissingVendor { observed },
                ),
            },
            Err(error) => (None, error),
        };

        // Lite-On and Delta power shelves omit ServiceRoot vendor details, so
        // their Chassis manufacturer is the authoritative fallback. Other
        // endpoint kinds should not need this workaround.
        let Some(ExpectedEntity::PowerShelf(expected_power_shelf)) = expected else {
            tracing::error!(
                %bmc_ip_address,
                error = %service_root_error,
                "Failed to probe Redfish service root endpoint"
            );
            return Err(service_root_error);
        };

        let credentials = self
            .root_credentials_for_probe(bmc_mac_address, planned_root)
            .await
            .unwrap_or_else(|_| {
                Credentials::new(
                    expected_power_shelf.bmc_username.as_str(),
                    expected_power_shelf.bmc_password.as_str(),
                )
            });

        let chassis_vendor = match self
            .bmc_client
            .redfish_client
            .probe_vendor_name_from_chassis(bmc_ip_address, credentials)
            .await
        {
            Ok(vendor) => vendor,
            Err(fallback_error) => {
                tracing::error!(
                    %bmc_ip_address,
                    error = %service_root_error,
                    fallback_error = %fallback_error,
                    "Failed to probe Redfish service root endpoint"
                );
                return Err(service_root_error);
            }
        };

        let chassis_vendor_lc = chassis_vendor.to_lowercase();
        let vendor = if chassis_vendor_lc.contains("lite-on") {
            RedfishVendor::LiteOnPowerShelf
        } else if chassis_vendor_lc.contains("delta") {
            RedfishVendor::DeltaPowerShelf
        } else {
            tracing::error!(
                %bmc_ip_address,
                error = %service_root_error,
                observed_chassis_vendor = %chassis_vendor,
                "Failed to probe Redfish service root endpoint"
            );
            return Err(service_root_error);
        };
        Ok((vendor, product))
    }
}

impl AuthenticatedBmcClient {
    async fn prepare_power(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        action: ResetType,
        dispatch: crate::redfish::PowerDispatch,
    ) -> Result<crate::PreparedPowerControl, EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .prepare_power(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                        action,
                        dispatch,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for power control",
                );
                Err(e)
            }
        }
    }

    async fn get_bmc_root_credentials(
        &self,
        bmc_mac_address: MacAddress,
    ) -> Result<Credentials, EndpointExplorationError> {
        self.credential_client
            .get_bmc_root_credentials(bmc_mac_address)
            .await
    }

    pub(super) async fn set_bmc_root_password(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        report: Option<&EndpointExplorationReport>,
        current_bmc_credentials: Credentials,
        new_password: String,
    ) -> Result<Credentials, EndpointExplorationError> {
        self.redfish_client
            .set_bmc_root_password(
                bmc_ip_address,
                bmc_mac_address,
                report,
                current_bmc_credentials.clone(),
                new_password.clone(),
            )
            .await?;

        let (user, _) = match current_bmc_credentials {
            Credentials::UsernamePassword { username, password } => (username, password),
        };

        Ok(Credentials::UsernamePassword {
            username: user,
            password: new_password,
        })
    }
}

pub(crate) fn record_machine_identity(
    machine_id: &carbide_uuid::machine::MachineId,
    bmc_ip: Option<std::net::IpAddr>,
) {
    let id = machine_id.to_string();
    let predicted = machine_id.machine_type().is_predicted_host();
    let host = !machine_id.machine_type().is_dpu();
    trace_propagation::MachineTraceAttributes {
        machine_id: (!predicted).then_some(id.as_str()),
        predicted_id: predicted.then_some(id.as_str()),
        bmc_ip,
        managed_host_id: host.then_some(id.as_str()),
        managed_host_bmc_ip: if host { bmc_ip } else { None },
    }
    .record_on(&tracing::Span::current());
}

#[async_trait::async_trait]
impl EndpointExplorer for BmcEndpointExplorer {
    async fn load_sitewide_bmc_password(
        &self,
    ) -> Result<SiteWideBmcPassword, EndpointExplorationError> {
        self.credential_reconciler
            .as_ref()
            .ok_or_else(|| EndpointExplorationError::Other {
                details: "BMC credential setup is not configured".to_string(),
            })?
            .load_sitewide_bmc_password()
            .await
    }

    async fn load_bmc_root_credentials(
        &self,
        mac_address: MacAddress,
    ) -> Result<Credentials, EndpointExplorationError> {
        self.bmc_client.get_bmc_root_credentials(mac_address).await
    }

    fn forget_cached_bmc(&self, address: SocketAddr) {
        self.bmc_client.redfish_client.forget_service_roots(address);
    }

    // 1) Authenticate and set the BMC root account credentials
    // 2) Authenticate and set the BMC forge-admin account credentials (TODO)
    #[tracing::instrument(skip_all, fields(object_id=%bmc_ip_address))]
    async fn explore_endpoint(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        expected: Option<&ExpectedEntity>,
        last_exploration_error: Option<&EndpointExplorationError>,
        boot_interface: Option<&BootInterfaceTarget>,
        boot_address_family: IpAddressFamily,
        credential_inputs: EndpointCredentials<'_>,
    ) -> Result<EndpointExplorationReport, EndpointExplorationError> {
        if let Some(machine_id) = interface.machine_id {
            record_machine_identity(&machine_id, Some(bmc_ip_address.ip()));
        } else {
            trace_propagation::MachineTraceAttributes {
                bmc_ip: Some(bmc_ip_address.ip()),
                ..Default::default()
            }
            .record_on(&tracing::Span::current());
        }

        // If the site explorer was previously unable to login to the root BMC account using
        // the expected credentials, wait for an operator to manually intervene.
        // This will avoid locking us out of BMCs.
        if last_exploration_error.is_some_and(|e| e.is_unauthorized()) {
            return Err(EndpointExplorationError::AvoidLockout);
        }

        let bmc_mac_address = interface.mac_address;
        let manual_root;
        let (planned_root, periodic) = match credential_inputs {
            EndpointCredentials::Periodic(periodic) => (periodic.planned_root, Some(periodic)),
            EndpointCredentials::Manual(lookup) => {
                manual_root = PlannedBmcRootCredentials::from_pointee(lookup);
                (Some(&manual_root), None)
            }
        };
        // The service-root read carries no credential, so a 401 or 403 there
        // spends no login attempt, and it gets the same retry allowance as a
        // credentialed rejection rather than latching AvoidLockout at once. A
        // power shelf is the exception: after a rejected service root, its
        // vendor is read from the chassis with credentials, so a rejection there
        // still latches on the first failure, as it did before.
        let vendor_probe_uses_credentials = matches!(expected, Some(ExpectedEntity::PowerShelf(_)));
        let (vendor, product) = self
            .resolve_redfish_vendor(bmc_ip_address, bmc_mac_address, expected, planned_root)
            .await
            .map_err(|error| {
                if vendor_probe_uses_credentials {
                    return error;
                }
                retry_unauthorized(
                    error,
                    last_exploration_error,
                    bmc_ip_address,
                    bmc_mac_address,
                )
            })?;

        tracing::debug!(
            target: "carbide_diagnostics::bmc_redfish_supported",
            %bmc_ip_address,
            %vendor,
            "BMC supports Redfish"
        );

        // Authenticate and set the BMC root account credentials

        // Case 1: Vault contains a path at "bmc/{bmc_mac_address}/root"
        // This machine has its BMC set to the carbide sitewide BMC root password.
        // Create the redfish client and generate the report.
        let report = match self
            .root_credentials_for_probe(bmc_mac_address, planned_root)
            .await
        {
            Ok(credentials) => {
                match self
                    .generate_exploration_report(
                        bmc_ip_address,
                        BmcAccess::Established(EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        }),
                        boot_interface,
                        boot_address_family,
                    )
                    .await
                {
                    Ok(report) => report,
                    Err(error) => {
                        return Err(retry_unauthorized(
                            error,
                            last_exploration_error,
                            bmc_ip_address,
                            bmc_mac_address,
                        ));
                    }
                }
            }

            Err(error @ EndpointExplorationError::MissingCredentials { .. }) => {
                let (reconciler, credentials) = self
                    .credential_reconciler
                    .as_ref()
                    .zip(periodic)
                    .ok_or(error)?;
                // No per-BMC vault entry exists. Now try to:
                //   1) Login with expected/factory credentials
                //   2) Rotate the BMC root password to the sitewide root password
                //   3) Store the per-BMC vault entry
                //   4) On BF4, rotate the BMC `service` account (required for
                //      SSH access) to the site-wide DPU BMC service password
                //   5) Generate the report
                //
                // If the expected/factory credentials fail (Unauthorized), fall
                // back to the configured sitewide root password without rotation.
                // This covers reingested hardware whose per-BMC vault entry was
                // lost but whose BMC is already set to the sitewide password.

                let bmc_credentials = reconciler
                    .ingest_bmc_credentials(
                        bmc_ip_address,
                        bmc_mac_address,
                        vendor,
                        product.as_deref(),
                        expected,
                        credentials,
                    )
                    .await?;

                self.generate_exploration_report(
                    bmc_ip_address,
                    BmcAccess::Direct(bmc_credentials),
                    boot_interface,
                    boot_address_family,
                )
                .await?
            }
            Err(e) => {
                return Err(e);
            }
        };

        Ok(report)
    }
}

/// Consecutive explorations that may end in a 401 or 403 before the endpoint is
/// treated as `Unauthorized`.
const MAX_AUTH_RETRIES: u32 = 5;

/// BMCs can answer 401 or 403 intermittently, even with valid credentials, so an
/// `Unauthorized` error is reported as `IntermittentUnauthorized` and retried
/// until it has persisted for more than [`MAX_AUTH_RETRIES`] consecutive
/// explorations. Only then is it returned as `Unauthorized`, which the next
/// exploration turns into `AvoidLockout`. Any other error is returned unchanged.
fn retry_unauthorized(
    error: EndpointExplorationError,
    last_exploration_error: Option<&EndpointExplorationError>,
    bmc_ip_address: SocketAddr,
    bmc_mac_address: MacAddress,
) -> EndpointExplorationError {
    let EndpointExplorationError::Unauthorized {
        details,
        response_body,
        response_code,
    } = error
    else {
        return error;
    };
    let consecutive_count = last_exploration_error
        .and_then(|e| e.intermittent_unauthorized_count())
        .unwrap_or(0)
        + 1;
    if consecutive_count > MAX_AUTH_RETRIES {
        tracing::warn!(
            %bmc_ip_address,
            %bmc_mac_address,
            reason = %details,
            consecutive_unauthorized_count = consecutive_count,
            "BMC unauthorized error persisted - escalating to Unauthorized"
        );
        return EndpointExplorationError::Unauthorized {
            details,
            response_body,
            response_code,
        };
    }
    tracing::warn!(
        %bmc_ip_address,
        %bmc_mac_address,
        reason = %details,
        consecutive_unauthorized_count = consecutive_count,
        "BMC unauthorized error - treating as intermittent"
    );
    EndpointExplorationError::IntermittentUnauthorized {
        details,
        response_body,
        response_code,
        consecutive_count,
    }
}

#[async_trait::async_trait]
impl AuthenticatedBmc for AuthenticatedBmcClient {
    async fn have_credentials(&self, interface: &MachineInterfaceSnapshot) -> bool {
        self.get_bmc_root_credentials(interface.mac_address)
            .await
            .is_ok()
    }

    async fn redfish_reset_bmc(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        reset_type: Option<ResetType>,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .reset_bmc(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                        reset_type,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for BMC reset",
                );
                Err(e)
            }
        }
    }

    async fn ipmitool_reset_bmc(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;
        let credential_key = get_bmc_root_credential_key(bmc_mac_address);
        self.ipmi_tool
            .bmc_cold_reset(
                SocketAddr::new(bmc_ip_address.ip(), carbide_ipmi::DEFAULT_IPMI_PORT),
                &credential_key,
            )
            .await
            .map_err(|err| EndpointExplorationError::Other {
                details: format!("ipmi_tool failed against {bmc_ip_address} failed: {err}"),
            })
    }

    async fn redfish_get_power_state(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<Option<PowerState>, EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .get_power_state(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for fetching live power state",
                );
                Err(e)
            }
        }
    }

    async fn redfish_power_control(
        &self,
        address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        action: ResetType,
    ) -> Result<(), EndpointExplorationError> {
        self.prepare_power(
            address,
            interface,
            report,
            action,
            crate::redfish::PowerDispatch::Immediate,
        )
        .await?
        .send
        .await
    }

    async fn prepare_redfish_power_control(
        &self,
        address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        action: ResetType,
    ) -> Result<crate::PreparedPowerControl, EndpointExplorationError> {
        self.prepare_power(
            address,
            interface,
            report,
            action,
            crate::redfish::PowerDispatch::AfterTargetCheck,
        )
        .await
    }

    async fn redfish_chassis_reset(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        chassis_id: &str,
        action: ResetType,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;
        let credentials = self.get_bmc_root_credentials(bmc_mac_address).await?;
        self.redfish_client
            .chassis_reset(
                bmc_ip_address,
                EstablishedBmc {
                    bmc_mac_address,
                    credentials,
                },
                report,
                chassis_id,
                action,
            )
            .await
    }

    async fn disable_secure_boot(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .disable_secure_boot(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for disabling secure boot",
                );
                Err(e)
            }
        }
    }

    async fn lockdown(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        desired: LockdownDesiredState,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .lockdown(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                        desired,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for changing lockdown state",
                );
                Err(e)
            }
        }
    }

    async fn lockdown_status(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<LockdownStatus, EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .lockdown_status(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for checking lockdown status",
                );
                Err(e)
            }
        }
    }

    async fn enable_infinite_boot(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .enable_infinite_boot(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for enabling infinite boot",
                );
                Err(e)
            }
        }
    }

    async fn is_infinite_boot_enabled(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<Option<bool>, EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .is_infinite_boot_enabled(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for checking infinite boot status",
                );
                Err(e)
            }
        }
    }

    async fn machine_setup(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        boot_interface: Option<&BootInterfaceTarget>,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .machine_setup(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                        boot_interface,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for machine setup",
                );
                Err(e)
            }
        }
    }

    async fn set_boot_order_dpu_first(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        boot_interface: &BootInterfaceTarget,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .set_boot_order_dpu_first(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        boot_interface,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for configuring boot order",
                );
                Err(e)
            }
        }
    }

    async fn set_nic_mode(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        mode: BlueFieldOperatingMode,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .set_nic_mode(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                        match mode {
                            BlueFieldOperatingMode::Nic => NicMode::Nic,
                            BlueFieldOperatingMode::Dpu => NicMode::Dpu,
                        },
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for setting NIC mode",
                );
                Err(e)
            }
        }
    }

    async fn is_viking(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
    ) -> Result<bool, EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .is_viking(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for checking BMC hardware type",
                );
                Err(e)
            }
        }
    }

    async fn clear_nvram(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .clear_nvram(
                        bmc_ip_address,
                        EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        },
                        report,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for clearing NVRAM",
                );
                Err(e)
            }
        }
    }

    async fn create_bmc_user(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        username: &str,
        password: &str,
        role_id: &str,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                let request = nv_redfish::account::ManagerAccountCreate::builder(
                    password.to_string(),
                    username.to_string(),
                    role_id.to_string(),
                );
                self.redfish_client
                    .create_bmc_user(
                        bmc_ip_address,
                        bmc_mac_address,
                        report,
                        credentials,
                        request,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for creating BMC user",
                );
                Err(e)
            }
        }
    }

    async fn delete_bmc_user(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        username: &str,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        match self.get_bmc_root_credentials(bmc_mac_address).await {
            Ok(credentials) => {
                self.redfish_client
                    .delete_bmc_user(
                        bmc_ip_address,
                        bmc_mac_address,
                        report,
                        credentials,
                        username,
                    )
                    .await
            }
            Err(e) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for deleting BMC user",
                );
                Err(e)
            }
        }
    }

    async fn set_bmc_root_password(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        report: Option<&EndpointExplorationReport>,
        new_password: &str,
    ) -> Result<(), EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        let current_credentials = self
            .get_bmc_root_credentials(bmc_mac_address)
            .await
            .inspect_err(|e| {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for setting BMC root password",
                );
            })?;

        let Credentials::UsernamePassword { username, .. } = &current_credentials;
        let new_credentials = Credentials::new(username.as_str(), new_password);
        self.redfish_client
            .change_bmc_root_password(
                bmc_ip_address,
                bmc_mac_address,
                report,
                current_credentials,
                new_password,
            )
            .await?;

        // Persist the new per-device credential so NICo can still reach the BMC,
        // before the policy step can fail. Deliberately does NOT record rotation
        // convergence (unlike `set_bmc_root_credentials`): this is an out-of-band
        // set, so the credential-rotation engine will reassert the site-wide
        // password on its next pass rather than treating this device as converged.
        self.credential_client
            .set_bmc_root_credentials(bmc_mac_address, &new_credentials)
            .await?;

        self.redfish_client
            .apply_bmc_root_policy(bmc_ip_address, bmc_mac_address, report, new_credentials)
            .await
    }

    async fn probe_bmc_vendor(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
    ) -> Result<String, EndpointExplorationError> {
        let bmc_mac_address = interface.mac_address;

        let credentials = self
            .get_bmc_root_credentials(bmc_mac_address)
            .await
            .inspect_err(|e| {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    error = %e,
                    "Failed to load BMC root credentials for probing BMC vendor",
                );
            })?;

        self.redfish_client
            .probe_bmc_vendor(bmc_ip_address, credentials)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::atomic::Ordering;

    use arc_swap::ArcSwap;
    use axum::Router;
    use bmc_mock::test_support::{delta_powershelf_router, nvidia_gh200_swapped_managers_router};
    use bmc_mock::{CombinedServer, ListenerOrAddress};
    use carbide_instrument::testing::{MetricsCapture, capture_logs_async};
    use carbide_redfish::libredfish::test_support::{RedfishSim, RedfishSimAuthAttempt};
    use carbide_redfish::nv_redfish::NvRedfishClientPool;
    use carbide_secrets::credentials::{
        BmcCredentialType, CredentialKey, CredentialReader, CredentialWriter,
    };
    use carbide_secrets::test_support::credentials::TestCredentialManager;
    use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Case, check_cases_async};
    use carbide_utils::test_support::test_meter::TestMeter;
    use db::TransactionVending as _;
    use model::expected_power_shelf::ExpectedPowerShelf;
    use model::metadata::Metadata;
    use sqlx::PgPool;

    use super::*;
    use crate::{Endpoint, EndpointExplorationService, PeriodicEndpointCredentials};

    fn explorer_with_redfish_sim(
        sim: Arc<RedfishSim>,
        credential_manager: Arc<TestCredentialManager>,
        database_connection: Option<PgPool>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> BmcEndpointExplorer {
        let proxy_address = Arc::new(ArcSwap::new(Arc::new(None)));
        let bmc_client = Arc::new(AuthenticatedBmcClient::new(
            sim.into(),
            Arc::new(NvRedfishClientPool::new(proxy_address)),
            None,
            carbide_ipmi::test_support(),
            credential_manager,
        ));
        let credential_reconciler =
            BmcCredentialReconciler::new(bmc_client.clone(), database_connection, instrumentation);
        BmcEndpointExplorer::new(bmc_client, Some(credential_reconciler))
    }

    #[sqlx_test]
    async fn retained_bmc_credentials_load_sitewide_only_without_a_factory_password(pool: PgPool) {
        for (scenario, mac, factory_password, expected_version) in [
            (
                "retained password",
                "02:00:00:00:00:01",
                "retained-password",
                None,
            ),
            ("missing factory password", "02:00:00:00:00:02", "", Some(0)),
        ] {
            let test_meter = TestMeter::default();
            let sim = Arc::new(RedfishSim::default());
            sim.set_enforce_auth(true);
            sim.seed_user("root", "sitewide-password");
            let explorer = explorer_with_redfish_sim(
                sim,
                Arc::default(),
                Some(pool.clone()),
                carbide_instrument::Instrumentation::new(test_meter.meter()),
            );
            let mac = mac.parse().unwrap();
            let expected = ExpectedEntity::PowerShelf(ExpectedPowerShelf {
                bmc_mac_address: mac,
                bmc_username: "root".to_string(),
                bmc_password: factory_password.to_string(),
                bmc_retain_credentials: Some(true),
                ..Default::default()
            });
            let load_calls = std::sync::atomic::AtomicUsize::new(0);
            let credentials = explorer
                .credential_reconciler
                .as_ref()
                .unwrap()
                .ingest_bmc_credentials(
                    "127.0.0.1:443".parse().unwrap(),
                    mac,
                    RedfishVendor::LiteOnPowerShelf,
                    None,
                    Some(&expected),
                    PeriodicEndpointCredentials {
                        planned_root: None,
                        load_sitewide: Box::new(|| {
                            assert!(
                                expected_version.is_some(),
                                "retained credentials must not construct a loading future"
                            );
                            load_calls.fetch_add(1, Ordering::Relaxed);
                            Box::pin(async {
                                Ok(SiteWideBmcPassword {
                                    version: 0,
                                    password: "sitewide-password".to_string(),
                                })
                            })
                        }),
                    },
                )
                .await
                .unwrap();
            let expected_password = if expected_version.is_some() {
                "sitewide-password"
            } else {
                factory_password
            };
            assert_eq!(
                credentials,
                Credentials::new("root", expected_password),
                "{scenario}"
            );
            assert_eq!(
                load_calls.load(Ordering::Relaxed),
                usize::from(expected_version.is_some()),
                "{scenario}"
            );
            assert_eq!(
                explorer
                    .bmc_client
                    .get_bmc_root_credentials(mac)
                    .await
                    .unwrap(),
                credentials,
                "{scenario}"
            );
            let status = db::credential_rotation::device_rotation_status(
                &pool,
                db::credential_rotation::CredentialRotationType::Bmc,
                mac,
            )
            .await
            .unwrap()
            .expect("retained credentials must remain enrolled for rotation");
            assert_eq!(status.current_version, expected_version, "{scenario}");
            assert_eq!(status.converged, expected_version.is_some(), "{scenario}");
        }
    }

    #[tokio::test]
    async fn successful_power_shelf_vendor_fallback_does_not_log_service_root_failure() {
        let test_meter = TestMeter::default();
        let (server, _) = bmc_mock::test_support::serve_https(
            "power-shelf-vendor-fallback",
            delta_powershelf_router(),
        );
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_vendor(Some("Unrecognized Vendor".to_string()));
        let explorer = explorer_with_redfish_sim(
            sim,
            Arc::default(),
            None,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let bmc_ip_address = server.address;
        let bmc_mac_address = "02:00:00:00:00:01".parse().unwrap();
        let expected = ExpectedEntity::PowerShelf(ExpectedPowerShelf {
            expected_power_shelf_id: None,
            bmc_mac_address,
            bmc_username: "root".to_string(),
            bmc_password: "factory_password".to_string(),
            serial_number: "test-power-shelf".to_string(),
            bmc_ip_address: Some(bmc_ip_address.ip()),
            metadata: Metadata::default(),
            rack_id: None,
            bmc_retain_credentials: None,
        });

        let (result, logs) = capture_logs_async(explorer.resolve_redfish_vendor(
            bmc_ip_address,
            bmc_mac_address,
            Some(&expected),
            None,
        ))
        .await;

        assert_eq!(result.unwrap().0, RedfishVendor::DeltaPowerShelf);
        assert!(logs.iter().all(|log| {
            log.message != "Failed to probe Redfish service root endpoint"
                && log.message != "BMC ServiceRoot did not report a recognized vendor"
        }));
    }

    #[tokio::test]
    async fn terminal_service_root_failure_is_logged_once() {
        let test_meter = TestMeter::default();
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_vendor(Some("Unrecognized Vendor".to_string()));
        let explorer = explorer_with_redfish_sim(
            sim,
            Arc::default(),
            None,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let bmc_ip_address: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let bmc_mac_address = "02:00:00:00:00:01".parse().unwrap();

        let (result, logs) = capture_logs_async(explorer.resolve_redfish_vendor(
            bmc_ip_address,
            bmc_mac_address,
            None,
            None,
        ))
        .await;

        assert!(matches!(
            result,
            Err(EndpointExplorationError::MissingVendor {
                observed: Some(observed)
            }) if observed == "Unrecognized Vendor"
        ));
        let failures = logs
            .iter()
            .filter(|log| log.message == "Failed to probe Redfish service root endpoint")
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].level, tracing::Level::ERROR);
    }

    /// A 401 or 403 on the unauthenticated service-root read spends no login
    /// attempt, so it is retried like a credentialed rejection instead of
    /// latching `AvoidLockout` after one failure.
    #[tokio::test]
    async fn service_root_rejection_is_retried_before_it_latches() {
        for status in [http::StatusCode::UNAUTHORIZED, http::StatusCode::FORBIDDEN] {
            let test_meter = TestMeter::default();
            let sim = Arc::new(RedfishSim::default());
            sim.set_service_root_status(Some(status));
            let explorer = explorer_with_redfish_sim(
                sim,
                Arc::default(),
                None,
                carbide_instrument::Instrumentation::new(test_meter.meter()),
            );
            let interface =
                MachineInterfaceSnapshot::mock_with_mac("02:00:00:00:00:01".parse().unwrap());
            let planned_root = PlannedBmcRootCredentials::from_pointee(Err(
                EndpointExplorationError::SecretsEngineError {
                    cause: "credentials must not be read".to_string(),
                },
            ));
            let explore = async |last: Option<&EndpointExplorationError>| {
                explorer
                    .explore_endpoint(
                        "127.0.0.1:443".parse().unwrap(),
                        &interface,
                        None,
                        last,
                        None,
                        IpAddressFamily::Ipv4,
                        EndpointCredentials::Periodic(PeriodicEndpointCredentials {
                            planned_root: Some(&planned_root),
                            load_sitewide: Box::new(|| panic!("credential setup must not start")),
                        }),
                    )
                    .await
                    .unwrap_err()
            };

            let mut last = None;
            for expected_count in 1..=MAX_AUTH_RETRIES {
                let error = explore(last.as_ref()).await;
                assert_eq!(
                    error.intermittent_unauthorized_count(),
                    Some(expected_count),
                    "{status}: {error:?}"
                );
                assert!(!error.is_unauthorized(), "{status}");
                last = Some(error);
            }
            let error = explore(last.as_ref()).await;
            assert!(
                matches!(&error, EndpointExplorationError::Unauthorized { .. }),
                "{status}: {error:?}"
            );
            assert_eq!(
                explore(Some(&error)).await,
                EndpointExplorationError::AvoidLockout,
                "{status}"
            );
        }
    }

    /// A power shelf whose service root rejects the anonymous read has its
    /// vendor read from the chassis with credentials. A rejection there must not
    /// earn retries that would repeat those credentialed requests, so it is
    /// `Unauthorized` at once and the next exploration avoids the BMC.
    #[tokio::test]
    async fn power_shelf_service_root_rejection_latches_at_once() {
        let test_meter = TestMeter::default();
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_status(Some(http::StatusCode::UNAUTHORIZED));
        let explorer = explorer_with_redfish_sim(
            sim,
            Arc::default(),
            None,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let bmc_mac_address = "02:00:00:00:00:01".parse().unwrap();
        let interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
        let bmc_ip_address: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let expected = ExpectedEntity::PowerShelf(ExpectedPowerShelf {
            bmc_mac_address,
            bmc_username: "root".to_string(),
            bmc_password: "factory_password".to_string(),
            ..Default::default()
        });
        let planned_root =
            PlannedBmcRootCredentials::from_pointee(Ok(Credentials::new("root", "rejected")));
        let explore = async |last: Option<&EndpointExplorationError>| {
            explorer
                .explore_endpoint(
                    bmc_ip_address,
                    &interface,
                    Some(&expected),
                    last,
                    None,
                    IpAddressFamily::Ipv4,
                    EndpointCredentials::Periodic(PeriodicEndpointCredentials {
                        planned_root: Some(&planned_root),
                        load_sitewide: Box::new(|| panic!("credential setup must not start")),
                    }),
                )
                .await
                .unwrap_err()
        };

        let error = explore(None).await;
        assert!(
            matches!(&error, EndpointExplorationError::Unauthorized { .. }),
            "{error:?}"
        );
        assert_eq!(
            explore(Some(&error)).await,
            EndpointExplorationError::AvoidLockout
        );
    }

    async fn explore_router_in_default_mode(
        router: Router,
        boot_interface: Option<&BootInterfaceTarget>,
        boot_address_family: IpAddressFamily,
    ) -> EndpointExplorationReport {
        let test_meter = TestMeter::default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bmc_ip_address = listener.local_addr().unwrap();
        let _server = CombinedServer::run_router(
            "nv-redfish-port-test",
            router,
            Some(ListenerOrAddress::Listener(listener)),
            bmc_mock::tls::server_config(None::<&str>).unwrap(),
        );

        let explorer = explorer_with_redfish_sim(
            Arc::new(RedfishSim::default()),
            Arc::default(),
            None,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let interface =
            MachineInterfaceSnapshot::mock_with_mac("02:00:00:00:00:01".parse().unwrap());
        explorer
            .bmc_client
            .credential_client
            .set_bmc_root_credentials(interface.mac_address, &Credentials::new("root", "password"))
            .await
            .unwrap();

        explorer
            .explore_endpoint(
                bmc_ip_address,
                &interface,
                None,
                None,
                boot_interface,
                boot_address_family,
                EndpointCredentials::Periodic(PeriodicEndpointCredentials {
                    planned_root: None,
                    load_sitewide: Box::new(|| {
                        panic!("stored credentials must not construct a loading future")
                    }),
                }),
            )
            .await
            .unwrap()
    }

    /// IPv4 records the probe input even on Lenovo, which checks a network
    /// boot group. An unsupported IPv6 check names the NIC only in its diff.
    #[tokio::test]
    async fn authenticated_probe_records_the_requested_nic_only_for_supported_boot_checks() {
        let mac = "94:6d:ae:53:cb:9b".parse().unwrap();
        let target = BootInterfaceTarget::MacOnly(mac);
        for family in [IpAddressFamily::Ipv4, IpAddressFamily::Ipv6] {
            let report = explore_router_in_default_mode(
                bmc_mock::test_support::lenovo_xcc_router_with_partial_system_network_inventory(),
                Some(&target),
                family,
            )
            .await;
            assert!(!report.systems.is_empty());
            let status = report.machine_setup_status.expect("host setup status");
            let unsupported = status.diffs.iter().find(|diff| {
                diff.key == "boot_first"
                    && diff.actual == "IPv6 HTTP boot verification is not supported"
            });
            match family {
                IpAddressFamily::Ipv4 => {
                    assert_eq!(status.evaluated_boot_interface, Some((&target).into()));
                    assert!(unsupported.is_none());
                }
                IpAddressFamily::Ipv6 => {
                    assert!(!status.is_done);
                    assert_eq!(status.evaluated_boot_interface, None);
                    assert_eq!(
                        unsupported.expect("IPv6 boot diff").expected,
                        format!("IPv6 HTTP on {mac}")
                    );
                }
            }
        }
    }

    #[sqlx_test]
    async fn periodic_probe_rechecks_dpf_ownership_after_planning(pool: PgPool) {
        use db::dpf_bmc_rotation as recovery;

        let test_meter = TestMeter::default();
        let sim = Arc::new(RedfishSim::default());
        sim.set_enforce_auth(true);
        let store = Arc::new(TestCredentialManager::default());
        let explorer = explorer_with_redfish_sim(
            sim.clone(),
            store.clone(),
            Some(pool.clone()),
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let mac = "02:00:00:00:00:01".parse().unwrap();
        let interface = MachineInterfaceSnapshot::mock_with_mac(mac);
        let planned_root =
            PlannedBmcRootCredentials::from_pointee(explorer.load_bmc_root_credentials(mac).await);
        assert!(
            recovery::pending_macs(&pool, &[mac])
                .await
                .unwrap()
                .is_empty()
        );

        // Rotation takes ownership after the endpoint was selected for ordinary setup.
        let mut txn = pool.txn_begin().await.unwrap();
        recovery::insert(
            &mut txn,
            &recovery::Recovery {
                device_mac: mac,
                operation_id: uuid::Uuid::new_v4(),
                host_machine_id: model::test_support::machine_snapshot::host_machine_id()
                    .to_string(),
                host_dpf_id: "02-00-00-00-00-10".to_string(),
                previous_version: Some(2),
                target_version: 3,
                patch_pending: false,
                detached: false,
            },
        )
        .await
        .unwrap();
        txn.commit().await.unwrap();
        let service = EndpointExplorationService::new(pool, Arc::new(explorer), Arc::default());
        let limiter = tokio::sync::Semaphore::new(1);
        let sitewide = SiteWideBmcPassword {
            version: 0,
            password: SITEWIDE_PASSWORD.to_string(),
        };
        let locked = crate::test_support::explored_endpoint(
            EndpointExplorationReport::new_with_error(EndpointExplorationError::AvoidLockout),
        );
        let probe_error = async |last_explored| {
            let endpoint = Endpoint {
                target: SocketAddr::new(locked.address, 443),
                iface: &interface,
                last_explored,
                expected: None,
                pause_ingestion_and_poweron: false,
            };
            service
                .probe_endpoint(endpoint, &limiter, &planned_root, &sitewide)
                .await
                .unwrap()
                .result
                .unwrap_err()
                .error
        };
        assert!(matches!(
            probe_error(None).await,
            EndpointExplorationError::Other { details }
                if details.contains("waiting for DPF credential rotation or teardown to finish")
        ));
        assert_eq!(
            probe_error(Some(&locked)).await,
            EndpointExplorationError::AvoidLockout
        );
        assert!(sim.create_client_calls().is_empty());
        assert!(sim.auth_attempts().is_empty());
        assert!(
            store
                .get_credentials(&get_bmc_root_credential_key(mac))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn planned_root_lookup_preserves_errors_and_reuses_initialized_credentials() {
        let test_meter = TestMeter::default();
        let (server, _) = bmc_mock::test_support::serve_https(
            "planned-root-credentials",
            nvidia_gh200_swapped_managers_router(),
        );
        let explorer = explorer_with_redfish_sim(
            Arc::new(RedfishSim::default()),
            Arc::default(),
            None,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let mac = "02:00:00:00:00:01".parse().unwrap();
        let interface = MachineInterfaceSnapshot::mock_with_mac(mac);
        let expected = ExpectedEntity::Switch(model::expected_switch::ExpectedSwitch {
            bmc_mac_address: mac,
            bmc_username: "root".to_string(),
            bmc_password: "retained-password".to_string(),
            bmc_retain_credentials: Some(true),
            ..Default::default()
        });

        let target = BootInterfaceTarget::MacOnly("94:6d:ae:53:cb:9b".parse().unwrap());
        let explore = |planned_root, expected, family| {
            explorer.explore_endpoint(
                server.address,
                &interface,
                expected,
                None,
                Some(&target),
                family,
                EndpointCredentials::Periodic(PeriodicEndpointCredentials {
                    planned_root: Some(planned_root),
                    load_sitewide: Box::new(|| panic!("must not load the site-wide password")),
                }),
            )
        };

        let vault_error = EndpointExplorationError::SecretsEngineError {
            cause: "test Vault failure".to_string(),
        };
        let failed_lookup = PlannedBmcRootCredentials::from_pointee(Err(vault_error.clone()));
        assert_eq!(
            explore(&failed_lookup, Some(&expected), IpAddressFamily::Ipv4)
                .await
                .unwrap_err(),
            vault_error,
        );

        let lookup = explorer.load_bmc_root_credentials(mac).await;
        assert!(matches!(
            lookup,
            Err(EndpointExplorationError::MissingCredentials { .. })
        ));
        // Without setup, even retained credentials must leave the store untouched.
        let probe_only = BmcEndpointExplorer::new(explorer.bmc_client.clone(), None);
        let error = probe_only
            .explore_endpoint(
                server.address,
                &interface,
                Some(&expected),
                None,
                None,
                IpAddressFamily::Ipv4,
                EndpointCredentials::Periodic(PeriodicEndpointCredentials {
                    planned_root: None,
                    load_sitewide: Box::new(|| panic!("credential setup must not start")),
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(&error, lookup.as_ref().unwrap_err());
        assert_eq!(explorer.load_bmc_root_credentials(mac).await, lookup);

        let planned_root = PlannedBmcRootCredentials::from_pointee(lookup);
        // First ingestion generates its own report before the credential-reuse path runs.
        let report = explore(&planned_root, Some(&expected), IpAddressFamily::Ipv6)
            .await
            .unwrap();
        assert!(!report.systems.is_empty());
        let status = report.machine_setup_status.expect("host setup status");
        assert!(!status.is_done);
        assert_eq!(status.evaluated_boot_interface, None);
        assert!(status.diffs.iter().any(|diff| diff.key == "boot_first"
            && diff.expected == format!("IPv6 HTTP on {}", target.mac_address())
            && diff.actual == "IPv6 HTTP boot verification is not supported"));
        assert_eq!(
            planned_root.load_full().as_ref(),
            &Ok(Credentials::new("root", "retained-password")),
        );

        // A later probe reuses the successful write without rediscovering
        // credentials from Vault or requiring another expected device record.
        explorer
            .bmc_client
            .credential_client
            .manager()
            .delete_credentials(&get_bmc_root_credential_key(mac))
            .await
            .unwrap();
        explore(&planned_root, None, IpAddressFamily::Ipv4)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn exploration_does_not_copy_expected_switch_nvos_credentials() {
        let test_meter = TestMeter::default();
        let (server, _) = bmc_mock::test_support::serve_https(
            "expected-switch-credentials",
            nvidia_gh200_swapped_managers_router(),
        );
        let credentials = Arc::new(TestCredentialManager::default());
        let interface =
            MachineInterfaceSnapshot::mock_with_mac("02:00:00:00:00:01".parse().unwrap());
        credentials
            .set_credentials(
                &get_bmc_root_credential_key(interface.mac_address),
                &Credentials::new("root", "password"),
            )
            .await
            .unwrap();
        let explorer = explorer_with_redfish_sim(
            Arc::new(RedfishSim::default()),
            credentials.clone(),
            None,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let expected = ExpectedEntity::Switch(model::expected_switch::ExpectedSwitch {
            bmc_mac_address: interface.mac_address,
            nvos_username: Some("admin".to_string()),
            nvos_password: Some("factory-nvos-password".to_string()),
            ..Default::default()
        });

        explorer
            .explore_endpoint(
                server.address,
                &interface,
                Some(&expected),
                None,
                None,
                IpAddressFamily::Ipv4,
                EndpointCredentials::Periodic(PeriodicEndpointCredentials {
                    planned_root: None,
                    load_sitewide: Box::new(|| {
                        panic!("stored BMC credentials must avoid loading site credentials")
                    }),
                }),
            )
            .await
            .expect("BMC exploration should succeed independently of NVOS credentials");

        assert!(
            credentials
                .get_credentials(&CredentialKey::SwitchNvosAdmin {
                    bmc_mac_address: interface.mac_address,
                })
                .await
                .unwrap()
                .is_none(),
            "NVOS credential persistence belongs to password reconciliation"
        );
    }

    #[tokio::test]
    async fn default_nvredfish_mode_does_not_apply_lenovo_fallback_to_generic_ami() {
        let (router, _state) = bmc_mock::test_support::
            generic_ami_router_with_network_adapter_port_and_disabled_system_mac(
                serde_json::json!({
                "@odata.id": "/redfish/v1/Chassis/Self/NetworkAdapters/1/Ports/1",
                "@odata.type": "#Port.v1_6_0.Port",
                "Id": "1",
                "Name": "Port 1",
                "Oem": {
                    "Lenovo": { "PhysicalPortMacAddress": "946DAE53CB9B" }
                }
                }),
            );
        let report = explore_router_in_default_mode(router, None, IpAddressFamily::Ipv4).await;

        assert!(report.all_mac_addresses().is_empty());
        assert!(
            report.chassis[0].network_adapters[0]
                .port_mac_addresses
                .is_empty()
        );
        assert!(
            report.systems[0]
                .ethernet_interfaces
                .iter()
                .any(|interface| {
                    interface.id.as_deref() == Some("disabled") && interface.mac_address.is_none()
                })
        );
    }

    #[tokio::test]
    async fn explorer_chooses_correct_manager() {
        let report = explore_router_in_default_mode(
            nvidia_gh200_swapped_managers_router(),
            None,
            IpAddressFamily::Ipv4,
        )
        .await;
        assert_eq!(report.managers[0].id, "BMC_0");
    }

    #[tokio::test]
    async fn exploration_records_the_identity_drivers_select_from() {
        let report = explore_router_in_default_mode(
            bmc_mock::test_support::lenovo_xcc_router_with_partial_system_network_inventory(),
            None,
            IpAddressFamily::Ipv4,
        )
        .await;

        assert_eq!(
            bmc_runtime::platform_identity(&report)
                .service_root
                .vendor
                .as_deref(),
            Some("Lenovo")
        );
    }

    #[tokio::test]
    async fn default_nvredfish_mode_discovers_lenovo_port_mac_with_partial_system_inventory() {
        let report = explore_router_in_default_mode(
            bmc_mock::test_support::lenovo_xcc_router_with_partial_system_network_inventory(),
            None,
            IpAddressFamily::Ipv4,
        )
        .await;
        let port_mac_address = "94:6d:ae:53:cb:9b".parse().unwrap();
        let adapter = report
            .chassis
            .iter()
            .flat_map(|chassis| &chassis.network_adapters)
            .find(|adapter| adapter.id == "slot-15")
            .expect("ConnectX-7 adapter must be explored");

        assert_eq!(adapter.port_mac_addresses, vec![port_mac_address]);
        assert_eq!(report.systems[0].ethernet_interfaces.len(), 5);
        assert!(
            report.systems[0]
                .ethernet_interfaces
                .iter()
                .all(|interface| {
                    interface.interface_enabled == Some(true) && interface.mac_address.is_some()
                }),
            "the System interface inventory must remain usable",
        );
        assert!(
            report.systems[0]
                .ethernet_interfaces
                .iter()
                .all(|interface| interface.mac_address != Some(port_mac_address)),
            "adapter Port inventory must not be synthesized into the System interface collection",
        );
        assert_eq!(report.find_interface_id_for_mac(port_mac_address), None);
    }

    struct DpuGeneration {
        product: &'static str,
        username: &'static str,
    }

    struct ReingestionFixture {
        test_meter: TestMeter,
        sim: Arc<RedfishSim>,
        credential_manager: Arc<TestCredentialManager>,
        explorer: BmcEndpointExplorer,
        bmc_ip_address: SocketAddr,
        interface: MachineInterfaceSnapshot,
        sitewide_credential_key: CredentialKey,
        per_bmc_credential_key: CredentialKey,
        auth_attempt_count: usize,
        username: &'static str,
        /// The `Product` the simulated service root reports.
        product: &'static str,
    }

    const DPU_FACTORY_PASSWORD: &str = "0penBmc";
    const SITEWIDE_PASSWORD: &str = "sitewide-password";

    /// The credential ingestion an exploration of a BMC with no per-BMC vault
    /// entry runs before it reads the report.
    async fn ingest_credentials(
        explorer: &BmcEndpointExplorer,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
    ) -> Result<Credentials, EndpointExplorationError> {
        let (vendor, product) = explorer
            .resolve_redfish_vendor(bmc_ip_address, interface.mac_address, None, None)
            .await?;
        explorer
            .credential_reconciler
            .as_ref()
            .unwrap()
            .ingest_bmc_credentials(
                bmc_ip_address,
                interface.mac_address,
                vendor,
                product.as_deref(),
                None,
                PeriodicEndpointCredentials {
                    planned_root: None,
                    load_sitewide: Box::new(|| explorer.load_sitewide_bmc_password()),
                },
            )
            .await
    }

    async fn prepare_reingestion_fixture(
        generation: DpuGeneration,
        per_dpu_credentials: bool,
    ) -> Result<ReingestionFixture, String> {
        // Start with model-specific factory credentials and no MAC-specific credential record.
        // This makes the first exploration follow the initial-ingestion path.
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_product(Some(generation.product.to_string()));
        sim.set_enforce_auth(true);
        sim.seed_user(generation.username, DPU_FACTORY_PASSWORD);
        // BF4 rotates both administrative accounts, so seed service to let ingestion finish.
        sim.seed_user("service", "factory-service-password");

        // Store the site-wide password in Vault so initial ingestion can install it
        // on the DPU and create its MAC-specific credential record.
        let credential_manager = Arc::new(TestCredentialManager::default());
        let sitewide_credential_key = CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::SiteWideRoot,
        };
        credential_manager
            .set_credentials(
                &sitewide_credential_key,
                &Credentials::new("", SITEWIDE_PASSWORD),
            )
            .await
            .expect("seed site-wide BMC credentials");

        let test_meter = TestMeter::default();
        let metrics = MetricsCapture::for_registry(test_meter.registry());
        let explorer = explorer_with_redfish_sim(
            sim.clone(),
            credential_manager.clone(),
            None,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let bmc_ip_address: SocketAddr = "127.0.0.1:443".parse().expect("valid test BMC address");
        let bmc_mac_address: MacAddress = "02:00:00:00:00:01".parse().expect("valid test BMC MAC");
        let interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
        let per_bmc_credential_key = get_bmc_root_credential_key(bmc_mac_address);

        explorer.set_dpf_per_dpu_bmc_credentials(per_dpu_credentials);

        // Run initial ingestion to establish the state that exists before deletion.
        // It must rotate the DPU password and record the site-wide credential by MAC address.
        ingest_credentials(&explorer, bmc_ip_address, &interface)
            .await
            .map_err(|error| format!("initial ingestion failed: {error}"))?;
        assert_eq!(
            credential_manager
                .get_credentials(&per_bmc_credential_key)
                .await
                .map_err(|error| error.to_string())?,
            Some(Credentials::new(generation.username, SITEWIDE_PASSWORD)),
            "initial ingestion must record the site-wide credential by MAC address"
        );
        assert_eq!(
            sim.user_password(generation.username).as_deref(),
            Some(SITEWIDE_PASSWORD),
            "initial ingestion must rotate the hardware off its factory password"
        );

        // Record the current attempt count so later assertions inspect only re-ingestion.
        let auth_attempt_count = sim.auth_attempts().len();
        // Machine deletion is outside Site Explorer, but it removes this MAC-specific
        // record. Delete only that record to reproduce the state passed to re-ingestion.
        // Keep the global site-wide record because it survives deletion and enables fallback.
        credential_manager
            .delete_credentials(&per_bmc_credential_key)
            .await
            .expect("delete the MAC-specific credential record with the machine entry");

        assert_eq!(
            metrics.counter_delta(
                "carbide_site_explorer_bmc_password_rotations_total",
                &[("outcome", "ok")]
            ),
            1.0
        );
        Ok(ReingestionFixture {
            test_meter,
            sim,
            credential_manager,
            explorer,
            bmc_ip_address,
            interface,
            sitewide_credential_key,
            per_bmc_credential_key,
            auth_attempt_count,
            username: generation.username,
            product: generation.product,
        })
    }

    #[tokio::test]
    async fn bf4_ingestion_defers_service_password_to_dpf_only_when_supported() {
        for enabled in [false, true] {
            let fixture = prepare_reingestion_fixture(
                DpuGeneration {
                    product: "BlueField-4",
                    username: "admin",
                },
                enabled,
            )
            .await
            .unwrap();
            assert_eq!(
                fixture.sim.user_password("service").as_deref() == Some("factory-service-password"),
                enabled,
            );
            let service = fixture
                .credential_manager
                .get_credentials(&CredentialKey::BmcCredentials {
                    credential_type: BmcCredentialType::SiteWideDpuBmcService,
                })
                .await
                .unwrap();
            assert_eq!(service.is_none(), enabled);
        }
    }

    async fn reingest_with_sitewide_password(
        generation: DpuGeneration,
    ) -> Result<Credentials, String> {
        let fixture = prepare_reingestion_fixture(generation, false).await?;

        // Keep the site-wide password on the DPU while its MAC-specific record is absent.
        // This tests recovery through the site-wide credential after factory auth fails.
        ingest_credentials(
            &fixture.explorer,
            fixture.bmc_ip_address,
            &fixture.interface,
        )
        .await
        .map_err(|error| format!("re-ingestion failed: {error}"))?;

        let auth_attempts = fixture.sim.auth_attempts();
        let auth_attempts = &auth_attempts[fixture.auth_attempt_count..];
        assert_eq!(
            auth_attempts.first(),
            Some(&RedfishSimAuthAttempt {
                credentials: Credentials::new(fixture.username, DPU_FACTORY_PASSWORD),
                authorized: false,
            }),
            "factory-default credentials must be attempted and rejected first"
        );
        assert_eq!(
            auth_attempts.get(1),
            Some(&RedfishSimAuthAttempt {
                credentials: Credentials::new(fixture.username, SITEWIDE_PASSWORD),
                authorized: true,
            }),
            "site-wide credentials must authenticate after the factory default fails"
        );

        fixture
            .credential_manager
            .get_credentials(&fixture.per_bmc_credential_key)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                "re-ingestion did not restore the MAC-specific credential record".to_string()
            })
    }

    #[sqlx_test]
    async fn sitewide_password_loading_pins_version_and_password_through_fallback(pool: PgPool) {
        let fixture = prepare_reingestion_fixture(
            DpuGeneration {
                product: "BlueField-3 DPU",
                username: "root",
            },
            false,
        )
        .await
        .unwrap();
        // Enable rotation tracking only for re-ingestion so the initial setup
        // does not enroll the device at version 0.
        let credential_reconciler = BmcCredentialReconciler::new(
            fixture.explorer.bmc_client.clone(),
            Some(pool.clone()),
            carbide_instrument::Instrumentation::new(fixture.test_meter.meter()),
        );
        let explorer =
            BmcEndpointExplorer::new(fixture.explorer.bmc_client, Some(credential_reconciler));
        sqlx::query("UPDATE sitewide_credential_rotation SET target_version = 1 WHERE credential_type = 'bmc'")
            .execute(&pool)
            .await
            .unwrap();
        fixture
            .credential_manager
            .delete_credentials(&fixture.sitewide_credential_key)
            .await
            .unwrap();
        let error = ingest_credentials(&explorer, fixture.bmc_ip_address, &fixture.interface)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            EndpointExplorationError::MissingCredentials { .. }
        ));
        assert_eq!(
            fixture.sim.auth_attempts().len(),
            fixture.auth_attempt_count,
            "a failed password load must not attempt BMC authentication"
        );

        let version_one_key = CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::site_wide_root(1),
        };
        // Neither legacy BMC nor UEFI defaults are needed to load the current BMC version.
        fixture
            .credential_manager
            .set_credentials(&version_one_key, &Credentials::new("", SITEWIDE_PASSWORD))
            .await
            .unwrap();
        let password = explorer.load_sitewide_bmc_password().await.unwrap();
        assert_eq!(password.version, 1);
        assert_eq!(password.password, SITEWIDE_PASSWORD);

        // Rotation during the pass must not change its password or enrollment version.
        fixture
            .credential_manager
            .delete_credentials(&version_one_key)
            .await
            .unwrap();
        fixture
            .credential_manager
            .set_credentials(
                &CredentialKey::BmcCredentials {
                    credential_type: BmcCredentialType::site_wide_root(2),
                },
                &Credentials::new("", "next-sitewide-password"),
            )
            .await
            .unwrap();
        sqlx::query("UPDATE sitewide_credential_rotation SET target_version = 2 WHERE credential_type = 'bmc'")
            .execute(&pool)
            .await
            .unwrap();

        explorer
            .credential_reconciler
            .as_ref()
            .unwrap()
            .ingest_bmc_credentials(
                fixture.bmc_ip_address,
                fixture.interface.mac_address,
                RedfishVendor::NvidiaDpu,
                Some(fixture.product),
                None,
                PeriodicEndpointCredentials {
                    planned_root: None,
                    load_sitewide: Box::new(|| Box::pin(std::future::ready(Ok(password.clone())))),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            fixture
                .credential_manager
                .get_credentials(&fixture.per_bmc_credential_key)
                .await
                .unwrap(),
            Some(Credentials::new("root", SITEWIDE_PASSWORD))
        );
        let enrolled = db::credential_rotation::device_rotation_status(
            &pool,
            db::credential_rotation::CredentialRotationType::Bmc,
            fixture.interface.mac_address,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(enrolled.current_version, Some(1));
    }

    // Authentication failures are throttled, so pause time to test fallback without waiting.
    #[tokio::test(start_paused = true)]
    async fn reingested_dpus_restore_missing_bmc_credentials_from_sitewide_password() {
        // BF3 uses root and BF4 uses admin, so run the same recovery check for both.
        check_cases_async(
            [
                Case {
                    scenario: "BlueField-3 restores the root credential",
                    input: DpuGeneration {
                        product: "BlueField-3 DPU",
                        username: "root",
                    },
                    expect: Yields(Credentials::new("root", SITEWIDE_PASSWORD)),
                },
                Case {
                    scenario: "BlueField-4 restores the admin credential",
                    input: DpuGeneration {
                        product: "BlueField-4 DPU",
                        username: "admin",
                    },
                    expect: Yields(Credentials::new("admin", SITEWIDE_PASSWORD)),
                },
            ],
            reingest_with_sitewide_password,
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn recovered_lenovo_credentials_require_ipmi_repair_before_storage() {
        let fixture = prepare_reingestion_fixture(
            DpuGeneration {
                product: "BlueField-3 DPU",
                username: "root",
            },
            false,
        )
        .await
        .unwrap();
        let password = fixture.explorer.load_sitewide_bmc_password().await.unwrap();
        // Model a Lenovo whose password changed before the IPMI repair completed.
        fixture
            .sim
            .set_service_root_vendor(Some("Lenovo".to_string()));
        fixture.sim.seed_user("1", SITEWIDE_PASSWORD);
        fixture
            .sim
            .fail_next_ipmi_access("transient IPMI repair failure");
        let expected = ExpectedEntity::Switch(model::expected_switch::ExpectedSwitch {
            bmc_mac_address: fixture.interface.mac_address,
            bmc_username: "1".to_string(),
            ..Default::default()
        });
        let ingest = || {
            fixture
                .explorer
                .credential_reconciler
                .as_ref()
                .unwrap()
                .ingest_bmc_credentials(
                    fixture.bmc_ip_address,
                    fixture.interface.mac_address,
                    RedfishVendor::Lenovo,
                    None,
                    Some(&expected),
                    PeriodicEndpointCredentials {
                        planned_root: None,
                        load_sitewide: Box::new(|| {
                            Box::pin(std::future::ready(Ok(password.clone())))
                        }),
                    },
                )
        };
        let result = ingest().await;
        assert!(result.is_err());
        assert!(!fixture.sim.ipmi_account_access_enabled("1"));
        assert!(
            fixture
                .credential_manager
                .get_credentials(&fixture.per_bmc_credential_key)
                .await
                .unwrap()
                .is_none()
        );

        ingest().await.unwrap();
        assert!(fixture.sim.ipmi_account_access_enabled("1"));
        assert_eq!(
            fixture
                .credential_manager
                .get_credentials(&fixture.per_bmc_credential_key)
                .await
                .unwrap(),
            Some(Credentials::new("1", SITEWIDE_PASSWORD))
        );
    }

    /// An admin-set BMC root password is stored before the policy step, so a
    /// failed policy (Lenovo refusing IPMI access) cannot leave the stored
    /// credential on the password the BMC no longer accepts.
    #[tokio::test]
    async fn admin_set_root_password_is_stored_when_the_policy_fails() {
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_vendor(Some("Lenovo".to_string()));
        sim.set_enforce_auth(true);
        sim.seed_user("1", "current");
        sim.fail_next_ipmi_access("IPMI access refused");
        let credential_manager = Arc::new(TestCredentialManager::default());
        let interface =
            MachineInterfaceSnapshot::mock_with_mac("02:00:00:00:00:02".parse().unwrap());
        let per_bmc_credential_key = get_bmc_root_credential_key(interface.mac_address);
        credential_manager
            .set_credentials(&per_bmc_credential_key, &Credentials::new("1", "current"))
            .await
            .unwrap();
        let client = AuthenticatedBmcClient::new(
            sim.clone().into(),
            Arc::new(NvRedfishClientPool::new(Arc::new(ArcSwap::new(Arc::new(
                None,
            ))))),
            None,
            carbide_ipmi::test_support(),
            credential_manager.clone(),
        );

        let result = AuthenticatedBmc::set_bmc_root_password(
            &client,
            "127.0.0.1:443".parse().unwrap(),
            &interface,
            None,
            "admin-set",
        )
        .await;

        assert!(result.is_err(), "the policy step fails");
        assert_eq!(sim.user_password("1").as_deref(), Some("admin-set"));
        assert_eq!(
            credential_manager
                .get_credentials(&per_bmc_credential_key)
                .await
                .unwrap(),
            Some(Credentials::new("1", "admin-set"))
        );
    }

    // Authentication failures are throttled, so pause time to test rejection without waiting.
    #[tokio::test(start_paused = true)]
    async fn reingested_dpu_rejects_stale_sitewide_password() {
        let fixture = prepare_reingestion_fixture(
            DpuGeneration {
                product: "BlueField-4 DPU",
                username: "admin",
            },
            false,
        )
        .await
        .expect("prepare a previously ingested DPU");

        // Change the site-wide password in Vault without changing the DPU password.
        // This tests that failure of primary and fallback authentication is a hard failure.
        let stale_password = "stale-sitewide-password";
        fixture
            .credential_manager
            .set_credentials(
                &fixture.sitewide_credential_key,
                &Credentials::new("", stale_password),
            )
            .await
            .expect("replace the site-wide credential with a stale password");

        let ingestion = ingest_credentials(
            &fixture.explorer,
            fixture.bmc_ip_address,
            &fixture.interface,
        )
        .await;
        assert!(ingestion.is_err(), "stale credentials must be rejected");

        let auth_attempts = fixture.sim.auth_attempts();
        let auth_attempts = &auth_attempts[fixture.auth_attempt_count..];
        assert_eq!(
            auth_attempts.first(),
            Some(&RedfishSimAuthAttempt {
                credentials: Credentials::new(fixture.username, DPU_FACTORY_PASSWORD),
                authorized: false,
            }),
            "factory-default credentials must be attempted and rejected first"
        );
        assert_eq!(
            auth_attempts.get(1),
            Some(&RedfishSimAuthAttempt {
                credentials: Credentials::new(fixture.username, stale_password),
                authorized: false,
            }),
            "stale site-wide credentials must be attempted and rejected"
        );
        assert_eq!(
            fixture
                .credential_manager
                .get_credentials(&fixture.per_bmc_credential_key)
                .await
                .expect("read the MAC-specific credential record after failed re-ingestion"),
            None,
            "hard failure must leave the MAC-specific credential record absent"
        );
    }
}
