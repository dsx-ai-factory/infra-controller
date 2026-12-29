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
use super::{AuthenticatedBmc, EndpointExplorer};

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
    bmc_client: Arc<AuthenticatedBmcClient>,
    /// Whether nv-redfish reports include drive firmware inventory entries.
    explore_drive_firmware: bool,
    host_serial_rules: HostSerialRules,
}

impl BmcEndpointExplorer {
    /// Builds an inventory explorer over the shared authenticated BMC client.
    pub fn new(bmc_client: Arc<AuthenticatedBmcClient>) -> Self {
        Self {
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
}

impl AuthenticatedBmcClient {
    /// The BMC's vendor and the `Product` its service root reports, from one
    /// unauthenticated read of the root.
    pub(super) async fn resolve_redfish_vendor(
        &self,
        bmc_ip_address: SocketAddr,
        power_shelf_credentials: Option<Credentials>,
    ) -> Result<(RedfishVendor, Option<String>), EndpointExplorationError> {
        let (product, service_root_error) = match self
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
        let Some(credentials) = power_shelf_credentials else {
            tracing::error!(
                %bmc_ip_address,
                error = %service_root_error,
                "Failed to probe Redfish service root endpoint"
            );
            return Err(service_root_error);
        };

        let chassis_vendor = match self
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
    fn forget_cached_bmc(&self, address: SocketAddr) {
        self.bmc_client.redfish_client.forget_service_roots(address);
    }

    #[tracing::instrument(skip_all, fields(object_id=%bmc_ip_address))]
    async fn explore_endpoint(
        &self,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
        expected: Option<&ExpectedEntity>,
        last_exploration_error: Option<&EndpointExplorationError>,
        boot_interface: Option<&BootInterfaceTarget>,
        boot_address_family: IpAddressFamily,
        credentials: Result<&Credentials, EndpointExplorationError>,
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
        let power_shelf_credentials = match expected {
            Some(ExpectedEntity::PowerShelf(shelf)) => Some(match &credentials {
                Ok(credentials) => (*credentials).clone(),
                Err(_) => {
                    Credentials::new(shelf.bmc_username.as_str(), shelf.bmc_password.as_str())
                }
            }),
            _ => None,
        };
        // The service-root read carries no credential, so a 401 or 403 there
        // spends no login attempt, and it gets the same retry allowance as a
        // credentialed rejection rather than latching AvoidLockout at once. A
        // power shelf is the exception: after a rejected service root, its
        // vendor is read from the chassis with credentials, so a rejection there
        // still latches on the first failure, as it did before.
        let vendor_probe_uses_credentials = power_shelf_credentials.is_some();
        let (vendor, _) = self
            .bmc_client
            .resolve_redfish_vendor(bmc_ip_address, power_shelf_credentials)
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

        self.generate_exploration_report(
            bmc_ip_address,
            BmcAccess::Established(EstablishedBmc {
                bmc_mac_address,
                credentials: credentials?.clone(),
            }),
            boot_interface,
            boot_address_family,
        )
        .await
        .map_err(|error| {
            // BMCs can return intermittent 401 errors even with valid
            // credentials.
            retry_unauthorized(
                error,
                last_exploration_error,
                bmc_ip_address,
                bmc_mac_address,
            )
        })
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
    use model::expected_power_shelf::ExpectedPowerShelf;
    use sqlx::PgPool;

    use super::*;
    use crate::credentials::read_bmc_root_credentials;
    use crate::{
        BmcCredentialReconciler, Endpoint, EndpointExplorationService, SiteWideBmcPassword,
    };

    fn explorer_with_redfish_sim(
        sim: Arc<RedfishSim>,
        store: Arc<TestCredentialManager>,
    ) -> BmcEndpointExplorer {
        let proxy_address = Arc::new(ArcSwap::new(Arc::new(None)));
        let bmc_client = Arc::new(AuthenticatedBmcClient::new(
            sim.into(),
            Arc::new(NvRedfishClientPool::new(proxy_address)),
            None,
            carbide_ipmi::test_support(),
            store,
        ));
        BmcEndpointExplorer::new(bmc_client)
    }

    #[sqlx_test]
    async fn periodic_probe_rechecks_dpf_ownership_after_planning(pool: PgPool) {
        use db::{TransactionVending as _, dpf_bmc_rotation as recovery};

        let test_meter = TestMeter::default();
        let sim = Arc::new(RedfishSim::default());
        sim.set_enforce_auth(true);
        let store = Arc::new(TestCredentialManager::default());
        let explorer = explorer_with_redfish_sim(sim.clone(), store.clone());
        let reconciler = BmcCredentialReconciler::new(
            explorer.bmc_client.clone(),
            Some(pool.clone()),
            carbide_instrument::Instrumentation::new(test_meter.meter()),
            false,
        );
        let service = EndpointExplorationService::new(
            pool.clone(),
            Arc::new(explorer),
            store.clone(),
            Arc::default(),
        );
        let mac = "02:00:00:00:00:01".parse().unwrap();
        assert!(matches!(
            service.load_bmc_root_credentials(mac).await,
            Err(EndpointExplorationError::MissingCredentials { .. })
        ));
        assert!(
            recovery::pending_macs(&pool, &[mac])
                .await
                .unwrap()
                .is_empty()
        );

        // Rotation takes ownership after the endpoint was selected for a probe or setup.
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
        let interface = MachineInterfaceSnapshot::mock_with_mac(mac);
        let limiter = tokio::sync::Semaphore::new(1);
        let sitewide = SiteWideBmcPassword {
            version: 0,
            password: SITEWIDE_PASSWORD.to_string(),
        };
        let locked = crate::test_support::explored_endpoint(
            EndpointExplorationReport::new_with_error(EndpointExplorationError::AvoidLockout),
        );
        for setup in [false, true] {
            let probe_error = async |last_explored| {
                let endpoint = Endpoint {
                    target: SocketAddr::new(locked.address, 443),
                    iface: &interface,
                    last_explored,
                    expected: None,
                    pause_ingestion_and_poweron: false,
                };
                let task = if setup {
                    let target = reconciler.reconcile(vec![endpoint]).remove(&mac).unwrap();
                    reconciler
                        .reconcile_endpoint(target, &sitewide, &service, &limiter)
                        .await
                } else {
                    service
                        .probe_endpoint(endpoint, &limiter, &Ok(Credentials::new("root", "stored")))
                        .await
                };
                task.unwrap().result.unwrap_err().error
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
        }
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

    #[sqlx_test]
    async fn retained_bmc_credentials_keep_the_password_and_enroll_without_a_version(pool: PgPool) {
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
            let explorer = explorer_with_redfish_sim(sim, Arc::default());
            let reconciler = BmcCredentialReconciler::new(
                explorer.bmc_client.clone(),
                Some(pool.clone()),
                carbide_instrument::Instrumentation::new(test_meter.meter()),
                false,
            );
            let mac = mac.parse().unwrap();
            let expected = ExpectedEntity::PowerShelf(ExpectedPowerShelf {
                bmc_mac_address: mac,
                bmc_username: "root".to_string(),
                bmc_password: factory_password.to_string(),
                bmc_retain_credentials: Some(true),
                ..Default::default()
            });
            let credentials = reconciler
                .ingest_bmc_credentials(
                    "127.0.0.1:443".parse().unwrap(),
                    mac,
                    RedfishVendor::LiteOnPowerShelf,
                    None,
                    Some(&expected),
                    &SiteWideBmcPassword {
                        version: 0,
                        password: "sitewide-password".to_string(),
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
        let (server, _) = bmc_mock::test_support::serve_https(
            "power-shelf-vendor-fallback",
            delta_powershelf_router(),
        );
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_vendor(Some("Unrecognized Vendor".to_string()));
        let explorer = explorer_with_redfish_sim(sim, Arc::default());
        let bmc_ip_address = server.address;
        let (result, logs) = capture_logs_async(explorer.bmc_client.resolve_redfish_vendor(
            bmc_ip_address,
            Some(Credentials::new("root", "factory_password")),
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
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_vendor(Some("Unrecognized Vendor".to_string()));
        let explorer = explorer_with_redfish_sim(sim, Arc::default());
        let bmc_ip_address: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let (result, logs) = capture_logs_async(
            explorer
                .bmc_client
                .resolve_redfish_vendor(bmc_ip_address, None),
        )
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
            let sim = Arc::new(RedfishSim::default());
            sim.set_service_root_status(Some(status));
            let explorer = explorer_with_redfish_sim(sim);
            let interface =
                MachineInterfaceSnapshot::mock_with_mac("02:00:00:00:00:01".parse().unwrap());
            let credentials_unavailable = EndpointExplorationError::SecretsEngineError {
                cause: "credentials must not be read".to_string(),
            };
            let explore = async |last: Option<&EndpointExplorationError>| {
                explorer
                    .explore_endpoint(
                        "127.0.0.1:443".parse().unwrap(),
                        &interface,
                        None,
                        last,
                        None,
                        IpAddressFamily::Ipv4,
                        Err(credentials_unavailable.clone()),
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
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_status(Some(http::StatusCode::UNAUTHORIZED));
        let explorer = explorer_with_redfish_sim(sim);
        let bmc_mac_address = "02:00:00:00:00:01".parse().unwrap();
        let interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
        let bmc_ip_address: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let expected = ExpectedEntity::PowerShelf(ExpectedPowerShelf {
            bmc_mac_address,
            bmc_username: "root".to_string(),
            bmc_password: "factory_password".to_string(),
            ..Default::default()
        });
        let credentials = Credentials::new("root", "rejected");
        let explore = async |last: Option<&EndpointExplorationError>| {
            explorer
                .explore_endpoint(
                    bmc_ip_address,
                    &interface,
                    Some(&expected),
                    last,
                    None,
                    IpAddressFamily::Ipv4,
                    Ok(&credentials),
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
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let bmc_ip_address = listener.local_addr().unwrap();
        let _server = CombinedServer::run_router(
            "nv-redfish-port-test",
            router,
            Some(ListenerOrAddress::Listener(listener)),
            bmc_mock::tls::server_config(None::<&str>).unwrap(),
        );

        let explorer = explorer_with_redfish_sim(Arc::new(RedfishSim::default()), Arc::default());
        let interface =
            MachineInterfaceSnapshot::mock_with_mac("02:00:00:00:00:01".parse().unwrap());
        explorer
            .explore_endpoint(
                bmc_ip_address,
                &interface,
                None,
                None,
                boot_interface,
                boot_address_family,
                Ok(&Credentials::new("root", "password")),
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

    #[tokio::test]
    async fn planned_root_lookup_preserves_errors_and_reuses_initialized_credentials() {
        let test_meter = TestMeter::default();
        let (server, _) = bmc_mock::test_support::serve_https(
            "planned-root-credentials",
            nvidia_gh200_swapped_managers_router(),
        );
        let store = Arc::new(TestCredentialManager::default());
        let explorer = explorer_with_redfish_sim(Arc::new(RedfishSim::default()), store.clone());
        let reconciler = BmcCredentialReconciler::new(
            explorer.bmc_client.clone(),
            None,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
            false,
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
                planned_root,
            )
        };

        let vault_error = EndpointExplorationError::SecretsEngineError {
            cause: "test Vault failure".to_string(),
        };
        assert_eq!(
            explore(
                Err(vault_error.clone()),
                Some(&expected),
                IpAddressFamily::Ipv4
            )
            .await
            .unwrap_err(),
            vault_error,
        );

        let lookup = read_bmc_root_credentials(store.as_ref(), mac).await;
        assert!(matches!(
            lookup,
            Err(EndpointExplorationError::MissingCredentials { .. })
        ));
        // Without setup, even retained credentials must leave the store untouched.
        let error = explore(
            lookup.as_ref().map_err(Clone::clone),
            Some(&expected),
            IpAddressFamily::Ipv4,
        )
        .await
        .unwrap_err();
        assert_eq!(&error, lookup.as_ref().unwrap_err());
        assert_eq!(read_bmc_root_credentials(store.as_ref(), mac).await, lookup);

        reconciler
            .reconcile_bmc(
                server.address,
                mac,
                Some(&expected),
                None,
                &SiteWideBmcPassword {
                    version: 0,
                    password: SITEWIDE_PASSWORD.to_string(),
                },
            )
            .await
            .unwrap();
        // A later iteration preloads the persisted credential for all selected addresses.
        let planned_root = read_bmc_root_credentials(store.as_ref(), mac)
            .await
            .unwrap();
        assert_eq!(planned_root, Credentials::new("root", "retained-password"));
        let report = explore(Ok(&planned_root), Some(&expected), IpAddressFamily::Ipv6)
            .await
            .unwrap();
        assert!(!report.systems.is_empty());
        let status = report.machine_setup_status.expect("host setup status");
        assert!(!status.is_done);
        assert_eq!(status.evaluated_boot_interface, None);
        assert!(status.diffs.iter().any(|diff| diff.key == "boot_first"
            && diff.expected == format!("IPv6 HTTP on {}", target.mac_address())
            && diff.actual == "IPv6 HTTP boot verification is not supported"));

        // A later probe reuses the successful write without rediscovering
        // credentials from Vault or requiring another expected device record.
        store
            .delete_credentials(&get_bmc_root_credential_key(mac))
            .await
            .unwrap();
        explore(Ok(&planned_root), None, IpAddressFamily::Ipv4)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn exploration_does_not_copy_expected_switch_nvos_credentials() {
        let (server, _) = bmc_mock::test_support::serve_https(
            "expected-switch-credentials",
            nvidia_gh200_swapped_managers_router(),
        );
        let credentials = Arc::new(TestCredentialManager::default());
        let interface =
            MachineInterfaceSnapshot::mock_with_mac("02:00:00:00:00:01".parse().unwrap());
        let proxy_address = Arc::new(ArcSwap::new(Arc::new(None)));
        let bmc_client = Arc::new(AuthenticatedBmcClient::new(
            Arc::new(RedfishSim::default()).into(),
            Arc::new(NvRedfishClientPool::new(proxy_address)),
            None,
            carbide_ipmi::test_support(),
            credentials.clone(),
        ));
        let explorer = BmcEndpointExplorer::new(bmc_client);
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
                Ok(&Credentials::new("root", "password")),
            )
            .await
            .expect("BMC exploration should succeed independently of NVOS credentials");

        assert!(
            credentials
                .get_credentials(&get_bmc_root_credential_key(interface.mac_address))
                .await
                .unwrap()
                .is_none(),
            "ordinary exploration must not persist the supplied credential"
        );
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
        bmc_client: Arc<AuthenticatedBmcClient>,
        credential_manager: Arc<TestCredentialManager>,
        reconciler: BmcCredentialReconciler,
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

    async fn ingest_credentials(
        reconciler: &BmcCredentialReconciler,
        bmc_ip_address: SocketAddr,
        interface: &MachineInterfaceSnapshot,
    ) -> Result<(), EndpointExplorationError> {
        let sitewide = reconciler.load_sitewide_bmc_password().await?;
        reconciler
            .reconcile_bmc(bmc_ip_address, interface.mac_address, None, None, &sitewide)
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

        let proxy_address = Arc::new(ArcSwap::new(Arc::new(None)));
        let bmc_client = Arc::new(AuthenticatedBmcClient::new(
            sim.clone().into(),
            Arc::new(NvRedfishClientPool::new(proxy_address)),
            None,
            carbide_ipmi::test_support(),
            credential_manager.clone(),
        ));
        let test_meter = TestMeter::default();
        let metrics = MetricsCapture::for_registry(test_meter.registry());
        let reconciler = BmcCredentialReconciler::new(
            bmc_client.clone(),
            None,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
            per_dpu_credentials,
        );
        let bmc_ip_address: SocketAddr = "127.0.0.1:443".parse().expect("valid test BMC address");
        let bmc_mac_address: MacAddress = "02:00:00:00:00:01".parse().expect("valid test BMC MAC");
        let interface = MachineInterfaceSnapshot::mock_with_mac(bmc_mac_address);
        let per_bmc_credential_key = get_bmc_root_credential_key(bmc_mac_address);

        // Run initial ingestion to establish the state that exists before deletion.
        // It must rotate the DPU password and record the site-wide credential by MAC address.
        ingest_credentials(&reconciler, bmc_ip_address, &interface)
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
            bmc_client,
            credential_manager,
            reconciler,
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
            &fixture.reconciler,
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
        let mut fixture = prepare_reingestion_fixture(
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
        fixture.reconciler = BmcCredentialReconciler::new(
            fixture.bmc_client.clone(),
            Some(pool.clone()),
            carbide_instrument::Instrumentation::new(fixture.test_meter.meter()),
            false,
        );
        sqlx::query("UPDATE sitewide_credential_rotation SET target_version = 1 WHERE credential_type = 'bmc'")
            .execute(&pool)
            .await
            .unwrap();
        fixture
            .credential_manager
            .delete_credentials(&fixture.sitewide_credential_key)
            .await
            .unwrap();
        let error = ingest_credentials(
            &fixture.reconciler,
            fixture.bmc_ip_address,
            &fixture.interface,
        )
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
        let password = fixture
            .reconciler
            .load_sitewide_bmc_password()
            .await
            .unwrap();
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

        fixture
            .reconciler
            .ingest_bmc_credentials(
                fixture.bmc_ip_address,
                fixture.interface.mac_address,
                RedfishVendor::NvidiaDpu,
                Some(fixture.product),
                None,
                &password,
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
        let sitewide_bmc_password = fixture
            .reconciler
            .load_sitewide_bmc_password()
            .await
            .unwrap();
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
        let reconcile = || {
            fixture.reconciler.reconcile_bmc(
                fixture.bmc_ip_address,
                fixture.interface.mac_address,
                Some(&expected),
                None,
                &sitewide_bmc_password,
            )
        };
        let result = reconcile().await;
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

        reconcile().await.unwrap();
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
            &fixture.reconciler,
            fixture.bmc_ip_address,
            &fixture.interface,
        )
        .await;
        let failure = ingestion.expect_err("stale credentials must be rejected");
        assert!(failure.is_unauthorized());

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
        let sitewide = fixture
            .reconciler
            .load_sitewide_bmc_password()
            .await
            .unwrap();
        assert_eq!(
            fixture
                .reconciler
                .reconcile_bmc(
                    fixture.bmc_ip_address,
                    fixture.interface.mac_address,
                    None,
                    Some(&failure),
                    &sitewide,
                )
                .await,
            Err(EndpointExplorationError::AvoidLockout)
        );
        assert_eq!(
            fixture.sim.auth_attempts().len(),
            fixture.auth_attempt_count + auth_attempts.len()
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
