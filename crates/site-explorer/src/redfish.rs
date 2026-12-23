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
use std::collections::HashMap;
use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bmc_backend::{BackendBmc, BmcConnector};
use bmc_platform::{
    AuthError, BiosSettings, BootInterfaceSelector, LockdownDesiredState, LockdownScope,
    LockdownState, NicMode, PlatformError, PowerState, ResetType, ServiceRootIdentity,
    UnreachableCause,
};
use bmc_runtime::DriverConnector;
use carbide_credential_rotation::bmc_accounts;
use carbide_network::ip::IpAddressFamily;
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_redfish::libredfish::{
    DirectRedfishPool, RedfishAuth, RedfishClientCreationError, RedfishClientPool,
};
use carbide_redfish::nv_redfish::{NvRedfishClientPool, RedfishBmc, ServiceRoot};
use carbide_secrets::credentials::{BmcCredentialType, CredentialKey, Credentials};
use carbide_utils::redfish::BmcAccessInfo;
use libredfish::model::service_root::RedfishVendor;
use libredfish::{Redfish, RedfishError};
use mac_address::MacAddress;
use model::machine_boot_interface::MachineBootInterfaceTarget;
use model::site_explorer::{
    EndpointExplorationError, EndpointExplorationReport, InternalLockdownStatus, LockdownStatus,
    MachineSetupStatus,
};
use nv_redfish::account::ManagerAccountCreate;
use nv_redfish::computer_system::ComputerSystem;
use nv_redfish::core::EntityTypeRef as _;
use nv_redfish::manager::Manager;
use nv_redfish::schema::secure_boot::SecureBootUpdate;

// RedfishClient is a wrapper around a redfish client pool and implements redfish utility functions that the site explorer utilizes.
// TODO: In the future, we should refactor a lot of this client's work to api/src/redfish.rs because other components in carbide can utilize this functionality.
// Eventually, this file should only have code related to generating the site exploration report.
#[derive(Clone)]
pub(super) struct RedfishClient {
    redfish_client_pool: DirectRedfishPool,
    nv_redfish_client_pool: Arc<NvRedfishClientPool>,
    /// Pools targeting nico-bmc-proxy; `Some` only when `[bmc_proxy]` is
    /// enabled. Established-endpoint traffic uses them; everything else,
    /// and everything when `None`, uses the direct pools above exactly as
    /// before the proxy existed.
    proxied: Option<ProxiedPools>,
    /// Connects moved BMC operations through their drivers when the site
    /// sets `bmc_backend = "drivers"`; `None` runs them through libredfish.
    pub(super) driver_connector: Option<Arc<DriverConnector>>,
}

/// The pools that reach nico-bmc-proxy, handed to site-explorer only when
/// `[bmc_proxy]` is enabled.
#[derive(Clone)]
pub struct ProxiedPools {
    pub redfish: Arc<dyn RedfishClientPool>,
    pub nv_redfish: Arc<NvRedfishClientPool>,
}

/// An endpoint whose stored per-BMC root credential is established: the
/// caller already resolved it (and validated it is non-empty), and the
/// MAC names the same `BmcRoot{mac}` key nico-bmc-proxy resolves itself.
#[derive(Clone)]
pub struct EstablishedBmc {
    pub(crate) bmc_mac_address: MacAddress,
    pub(crate) credentials: Credentials,
}

/// Administrator calls bind their IPMI restart credential before Core rechecks the target.
/// Other callers use the transport's ordinary credential lookup.
pub(super) enum PowerDispatch {
    Immediate,
    AfterTargetCheck,
}

/// How site-explorer reaches a BMC for one operation.
///
/// `Established` is ordinary traffic: with `[bmc_proxy]` enabled it routes
/// via nico-bmc-proxy authenticating by key; otherwise it dials the BMC
/// directly with the carried credential, exactly as before. `Direct`
/// carries explicit credentials (factory defaults, expected-entity entries,
/// a just-set password) and always dials the BMC directly: this is the
/// credential-setup path.
#[derive(Clone)]
pub enum BmcAccess {
    Established(EstablishedBmc),
    Direct(Credentials),
}

impl RedfishClient {
    pub(super) fn new(
        redfish_client_pool: DirectRedfishPool,
        nv_redfish_client_pool: Arc<NvRedfishClientPool>,
        proxied: Option<ProxiedPools>,
    ) -> Self {
        Self {
            redfish_client_pool,
            nv_redfish_client_pool,
            proxied,
            driver_connector: None,
        }
    }

    /// The connector for explicit-credential account operations: libredfish on
    /// the direct pool, or the drivers when configured. Not for stored-credential
    /// traffic, which would also bypass `nico-bmc-proxy`.
    fn bmc_connector(&self) -> BmcConnector {
        BmcConnector::new(
            self.redfish_client_pool.pool(),
            self.driver_connector.clone(),
        )
    }

    /// Connects to an established endpoint through the configured
    /// `bmc_backend`, selecting drivers for the identity `report` recorded.
    /// The drivers backend fails without an explored report.
    pub(super) async fn connect_established(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<BackendBmc, EndpointExplorationError> {
        let Some(connector) = &self.driver_connector else {
            return self
                .create_established_redfish_client(bmc_ip_address, bmc, None)
                .await
                .map(BackendBmc::Libredfish)
                .map_err(map_redfish_client_creation_error);
        };
        let Some(report) = report else {
            return Err(EndpointExplorationError::Other {
                details: format!("BMC {bmc_ip_address} has no explored report to select drivers"),
            });
        };
        Self::connect_drivers(connector, bmc_ip_address, bmc.bmc_mac_address, report, None)
            .await
            .map(BackendBmc::from)
    }

    async fn connect_drivers(
        connector: &DriverConnector,
        bmc_ip_address: SocketAddr,
        mac: MacAddress,
        report: &EndpointExplorationReport,
        prepared_root: Option<Credentials>,
    ) -> Result<bmc_runtime::ConnectedBmc<RedfishBmc>, EndpointExplorationError> {
        let bmc_access_info = BmcAccessInfo {
            host: bmc_ip_address.ip().to_string(),
            port: Some(bmc_ip_address.port()),
            mac_address: mac,
        };
        let connection = match prepared_root {
            Some(root) => {
                connector
                    .connect_for_admin_power(&bmc_access_info, report, root)
                    .await
            }
            None => connector.connect(&bmc_access_info, report).await,
        };
        connection.map_err(|error| EndpointExplorationError::Other {
            details: format!("Cannot connect to {bmc_ip_address} through its drivers: {error}"),
        })
    }

    /// Client for an established endpoint. With `[bmc_proxy]` enabled it
    /// authenticates by credential key on the proxied pool (the proxy
    /// resolves the same `BmcRoot{mac}` key); otherwise it is the plain
    /// direct client with the credential the caller already resolved.
    async fn create_established_redfish_client(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        vendor: Option<RedfishVendor>,
    ) -> Result<Box<dyn Redfish>, RedfishClientCreationError> {
        match &self.proxied {
            Some(proxied) => {
                proxied
                    .redfish
                    .create_client(
                        &bmc_ip_address.ip().to_string(),
                        Some(bmc_ip_address.port()),
                        RedfishAuth::Key(CredentialKey::BmcCredentials {
                            credential_type: BmcCredentialType::BmcRoot {
                                bmc_mac_address: bmc.bmc_mac_address,
                            },
                        }),
                        vendor,
                    )
                    .await
            }
            None => {
                self.create_direct_redfish_client(bmc_ip_address, bmc.credentials, vendor)
                    .await
            }
        }
    }

    async fn create_redfish_client(
        &self,
        bmc_ip_address: SocketAddr,
        auth: RedfishAuth,
        vendor: Option<RedfishVendor>,
    ) -> Result<Box<dyn Redfish>, RedfishClientCreationError> {
        self.redfish_client_pool
            .pool()
            .create_client(
                &bmc_ip_address.ip().to_string(),
                Some(bmc_ip_address.port()),
                auth,
                vendor,
            )
            .await
    }

    async fn create_direct_redfish_client(
        &self,
        bmc_ip_address: SocketAddr,
        Credentials::UsernamePassword { username, password }: Credentials,
        vendor: Option<RedfishVendor>,
    ) -> Result<Box<dyn Redfish>, RedfishClientCreationError> {
        self.create_redfish_client(
            bmc_ip_address,
            RedfishAuth::Direct(username, password),
            vendor,
        )
        .await
    }

    /// The identity the BMC's service root reports without credentials: the
    /// one read exploration makes before it authenticates.
    pub(super) async fn anonymous_service_root(
        &self,
        bmc_ip_address: SocketAddr,
    ) -> Result<ServiceRootIdentity, EndpointExplorationError> {
        self.bmc_connector()
            .anonymous_service_root(bmc_ip_address)
            .await
            .map_err(map_platform_error)
    }

    /// Checks that the root `credentials` of an unexplored BMC authenticate,
    /// failing with `Unauthorized` when the BMC rejects them.
    pub(super) async fn validate_bmc_root_credentials(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        credentials: Credentials,
    ) -> Result<(), EndpointExplorationError> {
        let authenticated = bmc_accounts::probe_bmc_credentials(
            &self.bmc_connector(),
            &bmc_access(bmc_ip_address, bmc_mac_address),
            None,
            credentials,
            false,
        )
        .await
        .map_err(map_platform_error)?;
        if authenticated {
            Ok(())
        } else {
            Err(map_platform_error(PlatformError::Auth(
                AuthError::InvalidCredentials,
            )))
        }
    }

    /// The vendor a BMC names in its service root, or else the manufacturer
    /// of its first chassis that reports one, read with `credentials` (only
    /// for the standalone `ProbeBmcVendor` admin RPC).
    pub(super) async fn probe_bmc_vendor(
        &self,
        bmc_ip_address: SocketAddr,
        credentials: Credentials,
    ) -> Result<String, EndpointExplorationError> {
        let root = self
            .service_root(bmc_ip_address, BmcAccess::Direct(credentials))
            .await?;
        match root
            .vendor()
            .map(|vendor| vendor.into_inner())
            .filter(|vendor| !vendor.trim().is_empty())
        {
            Some(vendor) => Ok(vendor.to_string()),
            None => chassis_manufacturer(&root).await,
        }
    }

    /// Changes the root password, then applies the default account policy as
    /// the new password.
    pub(super) async fn set_bmc_root_password(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        report: Option<&EndpointExplorationReport>,
        current_bmc_root_credentials: Credentials,
        new_password: String,
    ) -> Result<(), EndpointExplorationError> {
        let Credentials::UsernamePassword { username, .. } = &current_bmc_root_credentials;
        let new_credentials = Credentials::new(username.as_str(), new_password.as_str());
        self.change_bmc_root_password(
            bmc_ip_address,
            bmc_mac_address,
            report,
            current_bmc_root_credentials,
            &new_password,
        )
        .await?;
        self.apply_bmc_root_policy(bmc_ip_address, bmc_mac_address, report, new_credentials)
            .await
    }

    pub(super) async fn change_bmc_root_password(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        report: Option<&EndpointExplorationReport>,
        current_bmc_root_credentials: Credentials,
        new_password: &str,
    ) -> Result<(), EndpointExplorationError> {
        bmc_accounts::change_bmc_root_password(
            &self.bmc_connector(),
            &bmc_access(bmc_ip_address, bmc_mac_address),
            report,
            current_bmc_root_credentials,
            new_password,
        )
        .await
        .map_err(map_platform_error)
    }

    pub(super) async fn apply_bmc_root_policy(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        report: Option<&EndpointExplorationReport>,
        credentials: Credentials,
    ) -> Result<(), EndpointExplorationError> {
        bmc_accounts::apply_bmc_root_policy(
            &self.bmc_connector(),
            &bmc_access(bmc_ip_address, bmc_mac_address),
            report,
            credentials,
        )
        .await
        .map_err(map_platform_error)
    }

    pub(super) async fn set_bf4_dpu_service_password(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        root_credentials: Credentials,
        new_password: String,
    ) -> Result<(), EndpointExplorationError> {
        bmc_accounts::change_bmc_service_password(
            &self.bmc_connector(),
            &bmc_access(bmc_ip_address, bmc_mac_address),
            None,
            root_credentials,
            &new_password,
        )
        .await
        .map_err(map_platform_error)
    }

    /// Drops the service roots cached for `bmc_ip_address` by every pool.
    pub(super) fn forget_service_roots(&self, bmc_ip_address: SocketAddr) {
        self.nv_redfish_client_pool
            .invalidate_service_roots_for_bmc(bmc_ip_address);
        if let Some(proxied) = &self.proxied {
            proxied
                .nv_redfish
                .invalidate_service_roots_for_bmc(bmc_ip_address);
        }
        if let Some(driver_connector) = &self.driver_connector {
            driver_connector.invalidate_bmc(bmc_ip_address);
        }
    }

    /// Picks the nv-redfish pool and credentials for one report fetch.
    ///
    /// Established with `[bmc_proxy]` enabled: the proxied pool with no
    /// credentials (the proxy resolves them). Established otherwise: the
    /// direct pool with the credential the caller already resolved --
    /// exactly the pre-split behavior. Direct: the caller's explicit
    /// credentials on the direct pool.
    fn nv_pool_and_credentials(
        &self,
        access: BmcAccess,
    ) -> (&NvRedfishClientPool, Option<Credentials>) {
        match (access, &self.proxied) {
            (BmcAccess::Established(_), Some(proxied)) => (proxied.nv_redfish.as_ref(), None),
            (BmcAccess::Established(bmc), None) => {
                (self.nv_redfish_client_pool.as_ref(), Some(bmc.credentials))
            }
            (BmcAccess::Direct(credentials), _) => {
                (self.nv_redfish_client_pool.as_ref(), Some(credentials))
            }
        }
    }

    pub(super) async fn nv_generate_exploration_report(
        &self,
        bmc_ip_address: SocketAddr,
        access: BmcAccess,
        boot_interface: Option<&BootInterfaceTarget>,
        boot_address_family: IpAddressFamily,
        explore_drive_firmware: bool,
        collect_chassis_assembly: bmc_explorer::ChassisAssemblyFilter<'_>,
    ) -> Result<EndpointExplorationReport, EndpointExplorationError> {
        let (nv_pool, credentials) = self.nv_pool_and_credentials(access);
        let service_root = nv_pool
            .service_root_with_cache_predicate(bmc_ip_address, credentials, |root| {
                let complete = root.root.chassis.is_some() && root.root.managers.is_some();
                if !complete {
                    tracing::warn!(
                        %bmc_ip_address,
                        chassis = root.root.chassis.is_some(),
                        managers = root.root.managers.is_some(),
                        "BMC served a service root without required navigation not caching it"
                    );
                }
                complete
            })
            .await
            .map_err(|err| EndpointExplorationError::Other {
                details: format!("Cannot Redfish service root: {err}"),
            })?;

        let mut report = bmc_explorer::nv_generate_exploration_report(
            service_root,
            &nv_bmc_explore_config(
                boot_interface,
                boot_address_family,
                explore_drive_firmware,
                collect_chassis_assembly,
            ),
        )
        .await
        .or_else(report_without_firmware_inventory)?;

        // An IPv6 probe can check NIC settings, but it cannot verify the NIC's boot order.
        if boot_address_family == IpAddressFamily::Ipv4 {
            record_evaluated_boot_interface(report.machine_setup_status.as_mut(), boot_interface);
        }

        Ok(report)
    }

    /// Restarts the BMC. Without `reset_type` the platform picks the reset its
    /// BMC needs; the drivers do so only for a BMC exploration identified, and
    /// a BMC they do not reset receives a plain Redfish `Manager.Reset`. A
    /// `reset_type` bypasses [`BackendBmc`], whose reset takes none.
    pub(super) async fn reset_bmc(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
        reset_type: Option<ResetType>,
    ) -> Result<(), EndpointExplorationError> {
        if let (Some(reset_type), None) = (reset_type, &self.driver_connector) {
            let reset_type = libredfish_manager_reset_type(reset_type)?;
            let client = self
                .create_established_redfish_client(bmc_ip_address, bmc, None)
                .await
                .map_err(map_redfish_client_creation_error)?;
            return client
                .bmc_reset(Some(reset_type))
                .await
                .map_err(map_redfish_error);
        }
        let report = identifying(report);
        if self.driver_connector.is_some() && (report.is_none() || reset_type.is_some()) {
            let manager = self.host_manager(bmc_ip_address, bmc).await?;
            return manager.reset(reset_type).await.map(drop).map_err(|err| {
                map_nv_redfish_explore_error(bmc_explorer::Error::NvRedfish {
                    context: "manager reset",
                    err: Box::new(err),
                })
            });
        }
        let bmc = self
            .connect_established(bmc_ip_address, bmc, report)
            .await?;
        let bmc_control = bmc
            .bmc_control()
            .map_err(|error| map_platform_error(error.into()))?;
        bmc_control.reset().await.map_err(map_platform_error)?;
        Ok(())
    }

    pub(super) async fn get_power_state(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<Option<PowerState>, EndpointExplorationError> {
        let report = identifying(report);
        if self.driver_connector.is_some() && report.is_none() {
            let system = self.host_system(bmc_ip_address, bmc).await?;
            return Ok(system.power_state());
        }
        let bmc = self
            .connect_established(bmc_ip_address, bmc, report)
            .await?;
        let power = bmc
            .power()
            .map_err(|error| map_platform_error(error.into()))?;
        power.state().await.map_err(map_platform_error)
    }

    pub(super) async fn prepare_power(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
        action: ResetType,
        dispatch: PowerDispatch,
    ) -> Result<crate::PreparedPowerControl, EndpointExplorationError> {
        let report = identifying(report);
        if self.driver_connector.is_some() && report.is_none() {
            let system = self.host_system(bmc_ip_address, bmc).await?;
            return Ok(crate::PreparedPowerControl {
                ipmi_port: None,
                send: Box::pin(async move {
                    system.reset(Some(action)).await.map(drop).map_err(|err| {
                        map_nv_redfish_explore_error(bmc_explorer::Error::NvRedfish {
                            context: "system reset",
                            err: Box::new(err),
                        })
                    })
                }),
            });
        }
        let (bmc, ipmi_port) = match (&self.driver_connector, report, dispatch) {
            (Some(connector), Some(report), PowerDispatch::AfterTargetCheck) => {
                let client = Self::connect_drivers(
                    connector,
                    bmc_ip_address,
                    bmc.bmc_mac_address,
                    report,
                    Some(bmc.credentials),
                )
                .await?;
                let port = client
                    .power()
                    .map_err(|error| map_platform_error(error.into()))?
                    .may_use_ipmi_restart(action)
                    .then(|| bmc_runtime::ipmi_port(report));
                (BackendBmc::from(client), port)
            }
            _ => (
                self.connect_established(bmc_ip_address, bmc, report)
                    .await?,
                None,
            ),
        };
        Ok(crate::PreparedPowerControl {
            ipmi_port,
            send: Box::pin(async move {
                let power = bmc
                    .power()
                    .map_err(|error| map_platform_error(error.into()))?;
                power.set(action).await.map_err(map_platform_error)?;
                Ok(())
            }),
        })
    }

    pub(super) async fn chassis_reset(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
        chassis_id: &str,
        action: ResetType,
    ) -> Result<(), EndpointExplorationError> {
        let bmc = self
            .connect_established(bmc_ip_address, bmc, report)
            .await?;
        let power = bmc
            .power()
            .map_err(|error| map_platform_error(error.into()))?;
        power
            .chassis_reset(chassis_id, action)
            .await
            .map_err(map_platform_error)?;
        Ok(())
    }

    /// The host system, chosen as exploration chooses it, for power calls
    /// without an explored report to select drivers from.
    async fn host_system(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
    ) -> Result<ComputerSystem<RedfishBmc>, EndpointExplorationError> {
        let root = self
            .service_root(bmc_ip_address, BmcAccess::Established(bmc))
            .await?;
        primary_system(&root)
            .await?
            .ok_or_else(|| EndpointExplorationError::Other {
                details: format!("BMC {bmc_ip_address} lists no computer systems"),
            })
    }

    /// The manager exploration records, for calls without an explored report
    /// to select drivers from; see [`primary_manager`].
    async fn host_manager(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
    ) -> Result<Manager<RedfishBmc>, EndpointExplorationError> {
        let root = self
            .service_root(bmc_ip_address, BmcAccess::Established(bmc))
            .await?;
        let system = primary_system(&root).await?;
        primary_manager(&root, system.as_ref(), bmc_ip_address).await
    }

    /// The BMC's service root over plain Redfish.
    async fn service_root(
        &self,
        bmc_ip_address: SocketAddr,
        access: BmcAccess,
    ) -> Result<Arc<ServiceRoot>, EndpointExplorationError> {
        let (nv_pool, credentials) = self.nv_pool_and_credentials(access);
        nv_pool
            .service_root(bmc_ip_address, credentials)
            .await
            .map_err(|err| EndpointExplorationError::Other {
                details: format!("Cannot Redfish service root: {err}"),
            })
    }

    /// Turns secure boot off for the next boot. A platform without secure boot
    /// is an error, as the operator asked for it.
    pub(super) async fn disable_secure_boot(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<(), EndpointExplorationError> {
        let bmc = self
            .connect_established(bmc_ip_address, bmc, identifying(report))
            .await?;
        let secure_boot = bmc
            .secure_boot()
            .map_err(|error| map_platform_error(error.into()))?;
        secure_boot
            .set(
                &SecureBootUpdate::builder()
                    .with_secure_boot_enable(false)
                    .build(),
            )
            .await
            .map_err(map_platform_error)?;
        Ok(())
    }

    /// Moves the platform's full lockdown to `desired`. A platform without
    /// lockdown is an error, as the operator asked for it.
    pub(super) async fn lockdown(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
        desired: LockdownDesiredState,
    ) -> Result<(), EndpointExplorationError> {
        let bmc = self
            .connect_established(bmc_ip_address, bmc, identifying(report))
            .await?;
        let lockdown = bmc
            .lockdown()
            .map_err(|error| map_platform_error(error.into()))?;
        lockdown
            .set(LockdownScope::All, desired)
            .await
            .map_err(map_platform_error)?;
        Ok(())
    }

    pub(super) async fn lockdown_status(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<LockdownStatus, EndpointExplorationError> {
        let bmc = self
            .connect_established(bmc_ip_address, bmc, identifying(report))
            .await?;
        let lockdown = bmc
            .lockdown()
            .map_err(|error| map_platform_error(error.into()))?;
        let status = lockdown.status().await.map_err(map_platform_error)?;
        Ok(lockdown_report(&status))
    }

    pub(super) async fn enable_infinite_boot(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<(), EndpointExplorationError> {
        let bmc = self
            .connect_established(bmc_ip_address, bmc, identifying(report))
            .await?;
        bmc.bios()
            .map_err(|error| map_platform_error(error.into()))?
            .enable_infinite_boot()
            .await
            .map(drop)
            .map_err(map_platform_error)
    }

    pub(super) async fn is_infinite_boot_enabled(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<Option<bool>, EndpointExplorationError> {
        self.connect_established(bmc_ip_address, bmc, identifying(report))
            .await?
            .infinite_boot_enabled()
            .await
            .map_err(map_platform_error)
    }

    pub(super) async fn machine_setup(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
        boot_interface: Option<&BootInterfaceTarget>,
    ) -> Result<(), EndpointExplorationError> {
        let client = match self
            .connect_established(bmc_ip_address, bmc, report)
            .await?
        {
            BackendBmc::Libredfish(client) => client,
            BackendBmc::Drivers(bmc) => {
                let boot_interface = boot_interface.map(BootInterfaceSelector::from);
                bmc.bios()
                    .map_err(|error| map_platform_error(error.into()))?
                    .apply_for_family(
                        &BiosSettings::default(),
                        boot_interface.as_ref(),
                        IpAddressFamily::Ipv4,
                    )
                    .await
                    .map_err(map_platform_error)?;
                return Ok(());
            }
        };

        // Neither the admin RPC nor the Lenovo ingestion check supplies site profiles.
        let empty_profiles: libredfish::BiosProfileVendor = HashMap::default();
        let setup = |target| {
            client.machine_setup_for_http_boot(
                target,
                &empty_profiles,
                libredfish::BiosProfileType::Performance,
                &empty_profiles,
                libredfish::HttpBootFamily::Ipv4,
            )
        };
        let result = match boot_interface {
            Some(target) => target.run(|bi| setup(Some(bi))).await,
            None => setup(None).await,
        };
        result.map_err(map_redfish_error)?;

        Ok(())
    }

    pub(super) async fn set_boot_order_dpu_first(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        boot_interface: &BootInterfaceTarget,
    ) -> Result<(), EndpointExplorationError> {
        let client = self
            .create_established_redfish_client(bmc_ip_address, bmc, None)
            .await
            .map_err(map_redfish_client_creation_error)?;

        boot_interface
            .run(|bi| client.set_http_boot_first(bi, libredfish::HttpBootFamily::Ipv4))
            .await
            .map_err(map_redfish_error)?;

        Ok(())
    }

    /// Moves the DPU to `mode`. A platform without the control is an error,
    /// as the caller asked for it.
    pub(super) async fn set_nic_mode(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
        mode: NicMode,
    ) -> Result<(), EndpointExplorationError> {
        let bmc = self
            .connect_established(bmc_ip_address, bmc, identifying(report))
            .await?;
        bmc.dpu()
            .map_err(|error| map_platform_error(error.into()))?
            .set_nic_mode(mode)
            .await
            .map_err(map_platform_error)?;
        Ok(())
    }

    /// Whether the BMC is a DGX Viking: AMI firmware whose host system is
    /// `DGX` and whose manager is `BMC`. The drivers backend reads these over
    /// plain Redfish, choosing the system and manager as exploration does.
    pub(super) async fn is_viking(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
    ) -> Result<bool, EndpointExplorationError> {
        if self.driver_connector.is_none() {
            let client = self
                .create_established_redfish_client(bmc_ip_address, bmc, None)
                .await
                .map_err(map_redfish_client_creation_error)?;
            return Ok(client
                .get_service_root()
                .await
                .map_err(map_redfish_error)?
                .vendor()
                .unwrap_or(RedfishVendor::Unknown)
                == RedfishVendor::AMI
                && client.get_system().await.map_err(map_redfish_error)?.id == "DGX"
                && client.get_manager().await.map_err(map_redfish_error)?.id == "BMC");
        }
        let root = self
            .service_root(bmc_ip_address, BmcAccess::Established(bmc))
            .await?;
        if !root
            .vendor()
            .is_some_and(|vendor| vendor.inner().eq_ignore_ascii_case("AMI"))
        {
            return Ok(false);
        }
        let Some(system) = primary_system(&root)
            .await?
            .filter(|system| system.raw().id == "DGX")
        else {
            return Ok(false);
        };
        let manager = primary_manager(&root, Some(&system), bmc_ip_address).await?;
        Ok(manager.raw().id == "BMC")
    }

    /// Clears a DGX Viking's host BIOS NVRAM through the drivers an
    /// identifying `report` selects. Without one, as after a first failed
    /// exploration, the drivers backend sends the NVIDIA UpdateService OEM
    /// action over plain Redfish.
    pub(super) async fn clear_nvram(
        &self,
        bmc_ip_address: SocketAddr,
        bmc: EstablishedBmc,
        report: Option<&EndpointExplorationReport>,
    ) -> Result<(), EndpointExplorationError> {
        let Some(connector) = &self.driver_connector else {
            let client = self
                .create_established_redfish_client(bmc_ip_address, bmc, None)
                .await
                .map_err(map_redfish_client_creation_error)?;
            return client.clear_nvram().await.map_err(map_redfish_error);
        };
        let Some(report) = identifying(report) else {
            let root = self
                .service_root(bmc_ip_address, BmcAccess::Established(bmc))
                .await?;
            return clear_host_bios_nvram(&root).await;
        };
        let bmc =
            Self::connect_drivers(connector, bmc_ip_address, bmc.bmc_mac_address, report, None)
                .await?;
        bmc.bios()
            .map_err(|error| map_platform_error(error.into()))?
            .clear_nvram()
            .await
            .map(drop)
            .map_err(map_platform_error)
    }

    pub(super) async fn create_bmc_user(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        report: Option<&EndpointExplorationReport>,
        credentials: Credentials,
        request: ManagerAccountCreate,
    ) -> Result<(), EndpointExplorationError> {
        let access = bmc_access(bmc_ip_address, bmc_mac_address);
        let bmc =
            bmc_accounts::connect_accounts(&self.bmc_connector(), &access, report, credentials)
                .await
                .map_err(map_platform_error)?;
        bmc.accounts()
            .map_err(|error| map_platform_error(error.into()))?
            .create(request)
            .await
            .map(drop)
            .map_err(map_platform_error)
    }

    pub(super) async fn delete_bmc_user(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        report: Option<&EndpointExplorationReport>,
        credentials: Credentials,
        delete_user: &str,
    ) -> Result<(), EndpointExplorationError> {
        let access = bmc_access(bmc_ip_address, bmc_mac_address);
        let bmc =
            bmc_accounts::connect_accounts(&self.bmc_connector(), &access, report, credentials)
                .await
                .map_err(map_platform_error)?;
        bmc.accounts()
            .map_err(|error| map_platform_error(error.into()))?
            .delete(delete_user)
            .await
            .map(drop)
            .map_err(map_platform_error)
    }

    /// The manufacturer of the BMC's first chassis that reports one, read
    /// with `credentials`.
    pub(super) async fn probe_vendor_name_from_chassis(
        &self,
        bmc_ip_address: SocketAddr,
        credentials: Credentials,
    ) -> Result<String, EndpointExplorationError> {
        let root = self
            .service_root(bmc_ip_address, BmcAccess::Direct(credentials))
            .await?;
        chassis_manufacturer(&root).await
    }
}

/// The manufacturer of the first chassis under `root` that reports one.
async fn chassis_manufacturer(root: &ServiceRoot) -> Result<String, EndpointExplorationError> {
    let chassis = match root.chassis().await.map_err(nv_error("chassis"))? {
        Some(collection) => collection
            .members()
            .await
            .map_err(nv_error("chassis members"))?,
        None => Vec::new(),
    };
    chassis
        .iter()
        .find_map(|chassis| {
            chassis
                .hardware_id()
                .manufacturer
                .map(|manufacturer| manufacturer.into_inner().to_string())
        })
        .ok_or_else(|| EndpointExplorationError::UnsupportedVendor {
            vendor: "Unknown".to_string(),
        })
}

/// `status` as NICo reports it, with an aggregate it cannot classify as
/// `Partial`.
pub fn lockdown_report(status: &bmc_platform::LockdownStatus) -> LockdownStatus {
    LockdownStatus {
        status: match status.aggregate {
            LockdownState::Enabled => InternalLockdownStatus::Enabled,
            LockdownState::Disabled => InternalLockdownStatus::Disabled,
            LockdownState::Partial | LockdownState::Unknown => InternalLockdownStatus::Partial,
        },
        message: status.message.clone(),
    }
}

pub(crate) fn map_redfish_client_creation_error(
    error: RedfishClientCreationError,
) -> EndpointExplorationError {
    match error {
        RedfishClientCreationError::MissingCredentials { key } => {
            EndpointExplorationError::MissingCredentials {
                key,
                cause: "credentials are missing in the secret engine".into(),
            }
        }
        RedfishClientCreationError::SecretEngineError { cause } => {
            EndpointExplorationError::SecretsEngineError {
                cause: format!("secret engine error occurred: {cause:#}"),
            }
        }
        RedfishClientCreationError::RedfishError(e) => map_redfish_error(e),
        RedfishClientCreationError::InvalidHeader(original_error) => {
            EndpointExplorationError::Other {
                details: format!("RedfishClientError::InvalidHeader: {original_error}"),
            }
        }
        RedfishClientCreationError::MissingArgument(argument) => EndpointExplorationError::Other {
            details: format!("Missing argument to RedFish client: {argument}"),
        },
        // Reachable when `[bmc_proxy]` is enabled: established-endpoint
        // operations use the proxied pool, which rejects e.g. non-443 BMC
        // ports with this variant.
        RedfishClientCreationError::Unsupported(details) => {
            EndpointExplorationError::Other { details }
        }
    }
}

/// `report` when it identifies the BMC. A failed exploration records no
/// service root, so drivers cannot be selected for it and power calls fall
/// to plain Redfish on the host system.
fn identifying(report: Option<&EndpointExplorationReport>) -> Option<&EndpointExplorationReport> {
    report.filter(|report| report.service_root.is_some())
}

/// The host system among `root`'s systems, chosen as exploration chooses it;
/// `None` when the BMC lists none.
async fn primary_system(
    root: &ServiceRoot,
) -> Result<Option<ComputerSystem<RedfishBmc>>, EndpointExplorationError> {
    // nv-redfish fetches `/Systems` even when the service root does not
    // advertise it, and power shelves answer that with 404.
    if root.root.systems.is_none() {
        return Ok(None);
    }
    let Some(systems) = root.systems().await.map_err(nv_error("systems"))? else {
        return Ok(None);
    };
    let mut systems = systems
        .members()
        .await
        .map_err(nv_error("systems members"))?;
    Ok(bmc_explorer::primary_system_index(&systems).map(|index| systems.swap_remove(index)))
}

/// The manager exploration records: the primary `system`'s, or the first for
/// a BMC that lists no systems, such as a power shelf.
async fn primary_manager(
    root: &ServiceRoot,
    system: Option<&ComputerSystem<RedfishBmc>>,
    bmc_ip_address: SocketAddr,
) -> Result<Manager<RedfishBmc>, EndpointExplorationError> {
    let no_managers = || EndpointExplorationError::Other {
        details: format!("BMC {bmc_ip_address} lists no managers"),
    };
    let mut managers = root
        .managers()
        .await
        .map_err(nv_error("managers"))?
        .ok_or_else(no_managers)?
        .members()
        .await
        .map_err(nv_error("managers members"))?;
    let index = bmc_explorer::primary_manager_index(&managers, system).ok_or_else(no_managers)?;
    Ok(managers.swap_remove(index))
}

/// Clears the host BIOS NVRAM through the NVIDIA UpdateService OEM action, as
/// the Viking BIOS driver does, for a BMC no explored report identifies.
async fn clear_host_bios_nvram(root: &ServiceRoot) -> Result<(), EndpointExplorationError> {
    let unsupported = || EndpointExplorationError::Other {
        details: "the BMC offers no NVIDIA UpdateService ClearNVRAM action".to_string(),
    };
    let service = root
        .update_service()
        .await
        .map_err(nv_error("update service"))?
        .ok_or_else(unsupported)?;
    let host_bios = format!(
        "{}/HostBIOS_0",
        service
            .raw()
            .firmware_inventory
            .as_ref()
            .ok_or_else(unsupported)?
            .odata_id()
    );
    service
        .oem_nvidia_actions()
        .map_err(nv_error("NVIDIA update service actions"))?
        .ok_or_else(unsupported)?
        .clear_nvram(vec![host_bios])
        .await
        .map(drop)
        .map_err(nv_error("clear NVRAM"))
}

/// Classifies an nv-redfish failure in `context` the way exploration does.
fn nv_error(
    context: &'static str,
) -> impl FnOnce(nv_redfish::Error<RedfishBmc>) -> EndpointExplorationError {
    move |err| {
        map_nv_redfish_explore_error(bmc_explorer::Error::NvRedfish {
            context,
            err: Box::new(err),
        })
    }
}

/// The libredfish `Manager.Reset` type for `reset_type`; libredfish supports
/// only graceful and forced restarts.
fn libredfish_manager_reset_type(
    reset_type: ResetType,
) -> Result<libredfish::ManagerResetType, EndpointExplorationError> {
    match reset_type {
        ResetType::GracefulRestart => Ok(libredfish::ManagerResetType::GracefulRestart),
        ResetType::ForceRestart => Ok(libredfish::ManagerResetType::ForceRestart),
        other => Err(EndpointExplorationError::Other {
            details: format!("libredfish cannot request a {other:?} BMC reset"),
        }),
    }
}

/// Classifies a driver failure the way [`map_redfish_error`] classifies the
/// libredfish one.
fn bmc_access(bmc_ip_address: SocketAddr, bmc_mac_address: MacAddress) -> BmcAccessInfo {
    BmcAccessInfo {
        host: bmc_ip_address.ip().to_string(),
        port: Some(bmc_ip_address.port()),
        mac_address: bmc_mac_address,
    }
}

pub(crate) fn map_platform_error(error: PlatformError) -> EndpointExplorationError {
    match &error {
        PlatformError::Unreachable { cause, .. } => {
            let details = error.to_string();
            match cause {
                UnreachableCause::ConnectFailed => {
                    EndpointExplorationError::ConnectionRefused { details }
                }
                UnreachableCause::TimedOut => EndpointExplorationError::ConnectionTimeout {
                    details,
                    consecutive_count: 1,
                    firmware_inventory_only: false,
                },
                UnreachableCause::Other => EndpointExplorationError::Unreachable {
                    details: Some(details),
                },
            }
        }
        PlatformError::Auth(_) => EndpointExplorationError::Unauthorized {
            details: error.to_string(),
            response_body: None,
            response_code: None,
        },
        PlatformError::Bmc { status, .. } => EndpointExplorationError::RedfishError {
            details: error.to_string(),
            response_body: None,
            response_code: Some(*status),
            firmware_inventory_only: false,
        },
        _ => EndpointExplorationError::RedfishError {
            details: error.to_string(),
            response_body: None,
            response_code: None,
            firmware_inventory_only: false,
        },
    }
}

/// Some BMCs answer an unlicensed Redfish request with 403 even when the
/// credentials are valid. That is not an auth failure and must not count
/// toward lockout, so both mappers keep it as a plain Redfish error. The text
/// is matched in any capitalization.
fn not_licensed(status: http::StatusCode, body: &str) -> bool {
    status == http::StatusCode::FORBIDDEN && body.to_ascii_lowercase().contains("not licensed")
}

pub(crate) fn map_redfish_error(error: RedfishError) -> EndpointExplorationError {
    match &error {
        RedfishError::NetworkError { url, source } => {
            let details = format!("url: {url};\nsource: {source};\nerror: {error}");
            if source.is_connect() {
                EndpointExplorationError::ConnectionRefused { details }
            } else if source.is_timeout() {
                EndpointExplorationError::ConnectionTimeout {
                    details,
                    consecutive_count: 1,
                    firmware_inventory_only: false,
                }
            } else {
                EndpointExplorationError::Unreachable {
                    details: Some(details),
                }
            }
        }
        RedfishError::HTTPErrorCode {
            status_code,
            response_body,
            url,
        } if *status_code == http::StatusCode::FORBIDDEN
            && url.contains("FirmwareInventory")
            && !not_licensed(*status_code, response_body) =>
        {
            EndpointExplorationError::VikingFWInventoryForbiddenError {
                details: format!(
                    "HTTP {status_code} at {url} - this is a known, intermittent issue for DGX H100 BMCs."
                ),
                response_body: Some(response_body.clone()),
                response_code: Some(status_code.as_u16()),
                firmware_inventory_only: false,
            }
        }
        RedfishError::HTTPErrorCode {
            status_code,
            response_body,
            url,
        } if (*status_code == http::StatusCode::UNAUTHORIZED
            || *status_code == http::StatusCode::FORBIDDEN)
            && !not_licensed(*status_code, response_body) =>
        {
            let code_str = status_code.as_str();
            EndpointExplorationError::Unauthorized {
                details: format!("HTTP {status_code} {code_str} at {url}"),
                response_body: Some(response_body.clone()),
                response_code: Some(status_code.as_u16()),
            }
        }
        RedfishError::HTTPErrorCode {
            status_code,
            response_body,
            url,
        } => EndpointExplorationError::RedfishError {
            details: format!("HTTP {status_code} at {url}"),
            response_body: Some(response_body.clone()),
            response_code: Some(status_code.as_u16()),
            firmware_inventory_only: false,
        },
        RedfishError::JsonDeserializeError { url, body, source } => {
            EndpointExplorationError::RedfishError {
                details: format!("Failed to deserialize data from {url}: {source}"),
                response_body: Some(body.clone()),
                response_code: None,
                firmware_inventory_only: false,
            }
        }
        _ => EndpointExplorationError::RedfishError {
            details: error.to_string(),
            response_body: None,
            response_code: None,
            firmware_inventory_only: false,
        },
    }
}

fn nv_bmc_explore_config<'a>(
    boot_interface: Option<&BootInterfaceTarget>,
    boot_address_family: IpAddressFamily,
    explore_drive_firmware: bool,
    collect_chassis_assembly: bmc_explorer::ChassisAssemblyFilter<'a>,
) -> bmc_explorer::Config<'a, carbide_redfish::nv_redfish::RedfishBmc> {
    bmc_explorer::Config {
        boot_interface_mac: boot_interface.map(BootInterfaceTarget::mac_address),
        boot_address_family,
        error_classifier: &bmc_explorer::nv_redfish_error_class,
        collect_chassis_assembly,
        // Chosen arbitrarily: we want to wait a bit between tries,
        // but not for too long relative to the total exploration
        // time.
        retry_timeout: Duration::from_millis(1000),
        explore_drive_firmware,
    }
}

fn record_evaluated_boot_interface(
    machine_setup_status: Option<&mut MachineSetupStatus>,
    boot_interface: Option<&BootInterfaceTarget>,
) {
    if let Some(status) = machine_setup_status {
        // NvRedfish currently matches by MAC, but the observation remains
        // correlated with the complete logical target requested by NICo.
        status.evaluated_boot_interface = boot_interface.map(MachineBootInterfaceTarget::from);
    }
}

fn report_without_firmware_inventory(
    mut err: bmc_explorer::Error<carbide_redfish::nv_redfish::RedfishBmc>,
) -> Result<EndpointExplorationReport, EndpointExplorationError> {
    let report = err.take_report();
    let error = map_nv_redfish_explore_error(err);
    match report {
        Some(mut report) if error.is_firmware_inventory_only() => {
            report.last_exploration_error = Some(error);
            Ok(*report)
        }
        _ => Err(error),
    }
}

fn map_nv_redfish_explore_error(
    err: bmc_explorer::Error<carbide_redfish::nv_redfish::RedfishBmc>,
) -> EndpointExplorationError {
    type BmcError = carbide_redfish::nv_redfish::BmcError;
    use carbide_redfish::nv_redfish::Error;
    let firmware_inventory_only = err.is_firmware_inventory();
    match err {
        bmc_explorer::Error::NvRedfish { context, err }
        | bmc_explorer::Error::FirmwareInventory { context, err, .. } => match *err {
            Error::Bmc(err) => match err {
                BmcError::ReqwestError(err) => {
                    let details = format!(
                        "context: {context}; network error: {err}; source: {:?}",
                        err.source()
                    );
                    if err.is_connect() {
                        EndpointExplorationError::ConnectionRefused { details }
                    } else if err.is_timeout() {
                        EndpointExplorationError::ConnectionTimeout {
                            details,
                            consecutive_count: 1,
                            firmware_inventory_only,
                        }
                    } else {
                        EndpointExplorationError::Unreachable {
                            details: Some(details),
                        }
                    }
                }
                BmcError::InvalidResponse { url, status, text } => {
                    match status {
                        // Disclaimer: this is original libredfish code...
                        http::StatusCode::FORBIDDEN
                            if url.as_str().contains("FirmwareInventory")
                                && !not_licensed(status, &text) =>
                        {
                            EndpointExplorationError::VikingFWInventoryForbiddenError {
                                details: format!(
                                    "HTTP {status} at {url} - this is a known, intermittent issue for DGX H100 BMCs."
                                ),
                                response_body: Some(text),
                                response_code: Some(status.as_u16()),
                                firmware_inventory_only,
                            }
                        }
                        http::StatusCode::UNAUTHORIZED | http::StatusCode::FORBIDDEN
                            if !not_licensed(status, &text) =>
                        {
                            EndpointExplorationError::Unauthorized {
                                details: format!(
                                    "HTTP {status} {} at {context} ({url})",
                                    status.as_str()
                                ),
                                response_body: Some(text),
                                response_code: Some(status.as_u16()),
                            }
                        }
                        _ => EndpointExplorationError::RedfishError {
                            details: format!("HTTP {status} at {context} ({url})"),
                            response_body: Some(text),
                            response_code: Some(status.as_u16()),
                            firmware_inventory_only,
                        },
                    }
                }
                BmcError::JsonError(err) => EndpointExplorationError::RedfishError {
                    details: format!("context: {context}; json error: {err}"),
                    response_body: None,
                    response_code: None,
                    firmware_inventory_only,
                },
                err => EndpointExplorationError::RedfishError {
                    details: format!("context: {context}; error: {err}"),
                    response_body: None,
                    response_code: None,
                    firmware_inventory_only,
                },
            },
            Error::Json(err) => EndpointExplorationError::RedfishError {
                details: format!("context: {context}; json error: {err}"),
                response_body: None,
                response_code: None,
                firmware_inventory_only,
            },
            err => EndpointExplorationError::RedfishError {
                details: format!("context: {context}; error: {err}"),
                response_body: None,
                response_code: None,
                firmware_inventory_only,
            },
        },
        err => EndpointExplorationError::Other {
            details: err.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Mutex};

    use arc_swap::ArcSwap;
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::{Method, StatusCode};
    use axum::middleware::{self, Next};
    use axum::response::IntoResponse;
    use bmc_mock::injection::{Action, Rule, RuleId, Selector};
    use bmc_mock::test_support::{
        dell_poweredge_r750_router_with_event_limits, delta_powershelf_router,
        host_router_with_auth, nvidia_gh200_swapped_managers_router, record_writes, serve_https,
    };
    use bmc_mock::{
        CombinedServer, DUMMY_FACTORY_PASSWORD, DUMMY_FACTORY_USERNAME, EventServiceConfig,
        HardwareType,
    };
    use bmc_runtime::DriverPools;
    use carbide_network::ip::IpAddressFamily;
    use carbide_redfish::libredfish::test_support::RedfishSim;
    use carbide_redfish::nv_redfish::NvRedfishClientPool;
    use carbide_secrets::credentials::Credentials;
    use carbide_secrets::test_support::credentials::TestCredentialManager;
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Case, check_cases_async, value_scenarios};
    use libredfish::model::service_root::RedfishVendor;
    use mac_address::MacAddress;
    use model::machine_boot_interface::{MachineBootInterface, MachineBootInterfaceTarget};
    use model::site_explorer::{
        Chassis as ExploredChassis, ComputerSystem as ExploredSystem, Manager as ExploredManager,
        ServiceRoot,
    };
    use serde_json::{Value, json};

    use super::{
        BmcAccess, BmcCredentialType, BootInterfaceTarget, CredentialKey, DriverConnector,
        EndpointExplorationError, EndpointExplorationReport, EstablishedBmc,
        InternalLockdownStatus, LockdownState, MachineSetupStatus, PowerDispatch, PowerState,
        ProxiedPools, RedfishClient, ResetType, lockdown_report, map_nv_redfish_explore_error,
        map_redfish_error, nv_bmc_explore_config, record_evaluated_boot_interface,
        report_without_firmware_inventory,
    };

    fn test_addr() -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 443)
    }

    fn build_redfish_client(sim: Arc<RedfishSim>) -> RedfishClient {
        let proxy_address = Arc::new(ArcSwap::new(Arc::new(None)));
        let nv_pool = Arc::new(NvRedfishClientPool::new(proxy_address));
        RedfishClient::new(sim.into(), nv_pool, None)
    }

    #[test]
    fn lockdown_reports_an_unclassified_aggregate_as_partial() {
        value_scenarios!(run = |aggregate| {
            lockdown_report(&bmc_platform::LockdownStatus {
                aggregate,
                message: String::new(),
                host: LockdownState::Unknown,
                bmc: LockdownState::Unknown,
            })
            .status
        };
            "classified" {
                LockdownState::Enabled => InternalLockdownStatus::Enabled,
                LockdownState::Disabled => InternalLockdownStatus::Disabled,
                LockdownState::Partial => InternalLockdownStatus::Partial,
            }
            "unclassified" {
                LockdownState::Unknown => InternalLockdownStatus::Partial,
            }
        );
    }

    #[tokio::test]
    async fn mapped_errors_tell_firmware_inventory_failures_apart() {
        use std::time::Duration;

        use carbide_redfish::nv_redfish::{BmcError, Error};
        use nv_redfish::bmc_http::reqwest::{Client, ClientParams};
        use nv_redfish::bmc_http::{BmcCredentials, HttpClient as _};

        let silent_bmc = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent_bmc.local_addr().unwrap());
        let client =
            Client::with_params(ClientParams::new().timeout(Duration::from_millis(50))).unwrap();

        for firmware_inventory_only in [true, false] {
            let timeout = client
                .poll::<Value>(
                    url.parse().unwrap(),
                    &BmcCredentials::new("root".to_string(), "password".to_string()),
                    &http::HeaderMap::new(),
                )
                .await
                .expect_err("a silent BMC times out");
            let unavailable = BmcError::InvalidResponse {
                url: url.parse().unwrap(),
                status: http::StatusCode::SERVICE_UNAVAILABLE,
                text: String::new(),
            };
            let forbidden = BmcError::InvalidResponse {
                url: format!("{url}/redfish/v1/UpdateService/FirmwareInventory")
                    .parse()
                    .unwrap(),
                status: http::StatusCode::FORBIDDEN,
                text: String::new(),
            };
            let broken_entry = serde_json::from_str::<Value>("{").unwrap_err();

            for err in [
                Error::Bmc(timeout),
                Error::Bmc(unavailable),
                Error::Bmc(forbidden),
                Error::Json(broken_entry),
            ] {
                let err = Box::new(err);
                let err = if firmware_inventory_only {
                    bmc_explorer::Error::FirmwareInventory {
                        context: "firmware inventories",
                        err,
                        report: Box::default(),
                    }
                } else {
                    bmc_explorer::Error::NvRedfish {
                        context: "systems",
                        err,
                    }
                };
                let result = report_without_firmware_inventory(err);
                if firmware_inventory_only {
                    let error = result.unwrap().last_exploration_error.unwrap();
                    assert!(error.is_firmware_inventory_only(), "{error:?}");
                } else {
                    let error = result.unwrap_err();
                    assert!(!error.is_firmware_inventory_only(), "{error:?}");
                }
            }
        }

        let unauthorized = bmc_explorer::Error::FirmwareInventory {
            context: "firmware inventories",
            err: Box::new(Error::Bmc(BmcError::InvalidResponse {
                url: url.parse().unwrap(),
                status: http::StatusCode::UNAUTHORIZED,
                text: String::new(),
            })),
            report: Box::default(),
        };
        let error = report_without_firmware_inventory(unauthorized).unwrap_err();
        assert!(error.is_unauthorized(), "{error:?}");
    }

    /// Both mappers keep a 403 for an unlicensed request as a Redfish error
    /// with its status and body, ahead of the FirmwareInventory special case,
    /// so it does not count toward BMC lockout. Other auth failures do not change.
    #[test]
    fn not_licensed_forbidden_is_a_redfish_error_in_both_mappers() {
        const NOT_LICENSED: &str = r#"{"error":{"code":"Base.1.10.GeneralError","message":"Not licensed to perform this request."}}"#;
        fn kind(error: EndpointExplorationError) -> (&'static str, Option<u16>, Option<String>) {
            match error {
                EndpointExplorationError::RedfishError {
                    response_code,
                    response_body,
                    ..
                } => ("RedfishError", response_code, response_body),
                EndpointExplorationError::Unauthorized {
                    response_code,
                    response_body,
                    ..
                } => ("Unauthorized", response_code, response_body),
                EndpointExplorationError::VikingFWInventoryForbiddenError {
                    response_code,
                    response_body,
                    ..
                } => ("VikingFWInventoryForbidden", response_code, response_body),
                other => panic!("unexpected mapping: {other:?}"),
            }
        }
        value_scenarios!(run = |(status, path, body): (http::StatusCode, &str, &str)| {
            let url = format!("https://192.0.2.10/redfish/v1/{path}");
            let from_libredfish = kind(map_redfish_error(libredfish::RedfishError::HTTPErrorCode {
                url: url.clone(),
                status_code: status,
                response_body: body.to_string(),
            }));
            let from_nv_redfish = kind(map_nv_redfish_explore_error(bmc_explorer::Error::NvRedfish {
                context: "test",
                err: Box::new(carbide_redfish::nv_redfish::Error::Bmc(
                    carbide_redfish::nv_redfish::BmcError::InvalidResponse {
                        url: url.parse().unwrap(),
                        status,
                        text: body.to_string(),
                    },
                )),
            }));
            assert_eq!(from_libredfish, from_nv_redfish, "{status} {path}");
            from_libredfish
        };
            "not licensed" {
                (http::StatusCode::FORBIDDEN, "Systems/1", NOT_LICENSED)
                    => ("RedfishError", Some(403), Some(NOT_LICENSED.to_string())),
                (http::StatusCode::FORBIDDEN, "UpdateService/FirmwareInventory", NOT_LICENSED)
                    => ("RedfishError", Some(403), Some(NOT_LICENSED.to_string())),
                (http::StatusCode::FORBIDDEN, "Systems/1", "NOT LICENSED")
                    => ("RedfishError", Some(403), Some("NOT LICENSED".to_string())),
            }
            "other auth failures" {
                (http::StatusCode::FORBIDDEN, "Systems/1", "")
                    => ("Unauthorized", Some(403), Some(String::new())),
                (http::StatusCode::UNAUTHORIZED, "Systems/1", "")
                    => ("Unauthorized", Some(401), Some(String::new())),
                (http::StatusCode::FORBIDDEN, "UpdateService/FirmwareInventory", "")
                    => ("VikingFWInventoryForbidden", Some(403), Some(String::new())),
            }
        );
    }

    #[test]
    fn nvredfish_projects_the_mac_and_records_the_logical_target() {
        let mac_address = MacAddress::new([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01]);
        let boot_interface = MachineBootInterface {
            mac_address,
            interface_id: "NIC.Slot.7-1-1".to_string(),
        };

        value_scenarios!(run = |target: Option<BootInterfaceTarget>| {
            let config = nv_bmc_explore_config(target.as_ref(), IpAddressFamily::Ipv4, false, &|_| false);
            let mut status = MachineSetupStatus::default();
            record_evaluated_boot_interface(Some(&mut status), target.as_ref());
            (
                config.boot_interface_mac,
                status.evaluated_boot_interface,
            )
        };
            "complete pair" {
                Some(BootInterfaceTarget::Pair(boot_interface.clone())) => (
                    Some(mac_address),
                    Some(MachineBootInterfaceTarget::Pair(boot_interface)),
                ),
            }

            "legacy MAC only" {
                Some(BootInterfaceTarget::MacOnly(mac_address)) => (
                    Some(mac_address),
                    Some(MachineBootInterfaceTarget::MacOnly(mac_address)),
                ),
            }

            "no boot interface" {
                None => (None, None),
            }
        );
    }

    /// Rotate a BMC's root password against the sim and report the vendor
    /// each `create_client` call was made with, in order.
    ///
    /// This is what the password-rotation contract is asserted against: the
    /// FIRST client (which makes the actual `change_password_by_id` PATCH to
    /// `/AccountService`) must be uninitialized (`Some(RedfishVendor::Unknown)`),
    /// and only the SECOND client (which sets the password policy afterward)
    /// should carry the real `vendor`.
    async fn password_change_client_vendors(
        vendor: RedfishVendor,
    ) -> Result<Vec<Option<RedfishVendor>>, EndpointExplorationError> {
        let sim = Arc::new(RedfishSim::default());
        sim.seed_user("root", "factory_pass");

        let redfish = build_redfish_client(sim.clone());

        let factory_creds = Credentials::UsernamePassword {
            username: "root".to_string(),
            password: "factory_pass".to_string(),
        };

        let mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let report = match vendor {
            RedfishVendor::LiteOnPowerShelf => EndpointExplorationReport {
                service_root: Some(model::site_explorer::ServiceRoot::default()),
                chassis: vec![model::site_explorer::Chassis {
                    manufacturer: Some("Lite-On Technology Corp.".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            RedfishVendor::DeltaPowerShelf => EndpointExplorationReport {
                service_root: Some(model::site_explorer::ServiceRoot::default()),
                chassis: vec![model::site_explorer::Chassis {
                    manufacturer: Some("Delta Electronics".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            RedfishVendor::NvidiaGBx00 => EndpointExplorationReport {
                service_root: Some(model::site_explorer::ServiceRoot {
                    vendor: Some("NVIDIA".to_string()),
                    product: Some("GB200 NVL".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            RedfishVendor::NvidiaDpu => EndpointExplorationReport {
                service_root: Some(model::site_explorer::ServiceRoot {
                    vendor: Some("Nvidia".to_string()),
                    product: Some("BlueField-3 DPU".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            _ => EndpointExplorationReport {
                service_root: Some(model::site_explorer::ServiceRoot {
                    vendor: Some(vendor.to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            },
        };

        redfish
            .set_bmc_root_password(
                test_addr(),
                mac,
                Some(&report),
                factory_creds,
                "site_pass".to_string(),
            )
            .await?;

        Ok(sim
            .create_client_calls()
            .into_iter()
            .map(|call| call.vendor)
            .collect())
    }

    /// When site-explorer rotates a BMC's root password it must make the
    /// rotation PATCH with an uninitialized `Unknown` client and only use the
    /// real vendor on the follow-up policy client.
    ///
    /// The vendor-specific client triggers libredfish's full init path
    /// (fetches `/Systems`, `/Managers`, `/Chassis`) which is unnecessary just
    /// to PATCH `/AccountService`. Worse, factory BMCs like NVIDIA GBx00
    /// authenticate the supplied creds but return HTTP 403
    /// `Base.1.18.1.PasswordChangeRequired` on `/Systems` until the password is
    /// rotated -- so an init-first flow blocks the very PATCH that would unblock
    /// it. Only the SECOND client (set after the rotation succeeds) should be
    /// vendor-specific, so `set_machine_password_policy` gets the right impl
    /// (e.g. Lite-On omits `AccountLockoutCounterResetAfter`).
    ///
    /// Asserted as a table over vendors: each yields exactly two
    /// `create_client` calls -- always `Unknown` first, then the real vendor --
    /// which pins the call count, the uninitialized rotation client, and the
    /// vendor-specific policy client all at once.
    #[tokio::test]
    async fn set_bmc_root_password_rotates_with_unknown_then_real_vendor() {
        check_cases_async(
            [
                Case {
                    scenario: "Lite-On power shelf gets a vendor-specific policy client",
                    input: RedfishVendor::LiteOnPowerShelf,
                    expect: Yields(vec![
                        Some(RedfishVendor::Unknown),
                        Some(RedfishVendor::LiteOnPowerShelf),
                    ]),
                },
                Case {
                    scenario: "NVIDIA DPU gets a vendor-specific policy client too",
                    input: RedfishVendor::NvidiaDpu,
                    expect: Yields(vec![
                        Some(RedfishVendor::Unknown),
                        Some(RedfishVendor::NvidiaDpu),
                    ]),
                },
            ],
            password_change_client_vendors,
        )
        .await;
    }

    // --- established-vs-direct routing ------------------------------------

    fn nv_pool() -> Arc<NvRedfishClientPool> {
        Arc::new(NvRedfishClientPool::new(Arc::new(ArcSwap::new(Arc::new(
            None,
        )))))
    }

    fn established(mac: MacAddress, credentials: Credentials) -> EstablishedBmc {
        EstablishedBmc {
            bmc_mac_address: mac,
            credentials,
        }
    }

    /// A client with `[bmc_proxy]` enabled, built from two distinct sims so
    /// tests can observe which pool an operation routed through.
    fn proxied_client() -> (
        RedfishClient,
        Arc<RedfishSim>,
        Arc<RedfishSim>,
        Arc<NvRedfishClientPool>,
    ) {
        let ops_sim = Arc::new(RedfishSim::default());
        let general_sim = Arc::new(RedfishSim::default());
        let proxied_nv = nv_pool();
        let client = RedfishClient::new(
            ops_sim.clone().into(),
            nv_pool(),
            Some(ProxiedPools {
                redfish: general_sim.clone(),
                nv_redfish: proxied_nv.clone(),
            }),
        );
        (client, ops_sim, general_sim, proxied_nv)
    }

    /// With `[bmc_proxy]` enabled, established-endpoint operations
    /// authenticate by credential key on the PROXIED pool -- naming this
    /// BMC's stored root key, which the proxy resolves itself -- and never
    /// touch the direct ops pool.
    #[tokio::test]
    async fn established_operations_use_the_proxied_pool_with_key_auth() {
        use carbide_redfish::libredfish::test_support::RedfishAuthKind;
        let (client, ops_sim, general_sim, _) = proxied_client();
        let mac: MacAddress = "02:00:00:00:00:07".parse().unwrap();

        client
            .get_power_state(
                test_addr(),
                established(mac, Credentials::new("root", "pw")),
                None,
            )
            .await
            .expect("established read succeeds on the sim");

        assert!(
            ops_sim.create_client_calls().is_empty(),
            "an established read must not touch the direct ops pool"
        );
        let calls = general_sim.create_client_calls();
        assert_eq!(calls.len(), 1, "one client from the proxied pool");
        assert_eq!(calls[0].auth, RedfishAuthKind::Key);
        assert_eq!(
            calls[0].auth_key.as_deref(),
            Some(
                CredentialKey::BmcCredentials {
                    credential_type: BmcCredentialType::BmcRoot {
                        bmc_mac_address: mac,
                    },
                }
                .to_key_str()
                .as_ref()
            ),
            "the key must name this BMC's stored root credential"
        );
    }

    /// With `[bmc_proxy]` disabled, an established operation is exactly the
    /// pre-split call: the credential the caller already resolved, sent as
    /// explicit auth on the direct pool -- no key resolution, no second
    /// store read.
    #[tokio::test]
    async fn established_operations_dial_direct_with_carried_credentials_when_disabled() {
        use carbide_redfish::libredfish::test_support::RedfishAuthKind;
        let ops_sim = Arc::new(RedfishSim::default());
        let client = RedfishClient::new(ops_sim.clone().into(), nv_pool(), None);
        let mac: MacAddress = "02:00:00:00:00:09".parse().unwrap();

        client
            .get_power_state(
                test_addr(),
                established(mac, Credentials::new("root", "pw")),
                None,
            )
            .await
            .expect("established read succeeds on the sim");

        let calls = ops_sim.create_client_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].auth,
            RedfishAuthKind::Direct,
            "disabled mode must send the carried credential directly, as before"
        );
    }

    /// Credential-setup traffic (explicit credentials) stays on the direct
    /// ops pool even with `[bmc_proxy]` enabled.
    #[tokio::test]
    async fn direct_credential_operations_stay_on_the_ops_pool() {
        use carbide_redfish::libredfish::test_support::RedfishAuthKind;
        let (client, ops_sim, general_sim, _) = proxied_client();

        let mac = MacAddress::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let credentials = Credentials::new("root", "password");
        client
            .validate_bmc_root_credentials(test_addr(), mac, credentials.clone())
            .await
            .expect("validation succeeds on the sim");
        client
            .apply_bmc_root_policy(test_addr(), mac, None, credentials)
            .await
            .expect("the policy applies on the sim");

        assert!(
            general_sim.create_client_calls().is_empty(),
            "credential validation must not route via the proxied pool"
        );
        let auths: Vec<_> = ops_sim
            .create_client_calls()
            .into_iter()
            .map(|call| call.auth)
            .collect();
        assert!(auths.contains(&RedfishAuthKind::Direct), "{auths:?}");
        assert!(
            !auths.contains(&RedfishAuthKind::Key),
            "explicit-credential setup must not use stored credentials: {auths:?}"
        );
    }

    /// The nv-redfish selection: established + proxy -> proxied pool with no
    /// credentials; established without proxy -> direct pool with the
    /// carried credential (pre-split behavior); direct -> direct pool with
    /// the explicit credential.
    #[test]
    fn nv_pool_selection_follows_the_access_class() {
        let mac: MacAddress = "02:00:00:00:00:08".parse().unwrap();
        let stored = Credentials::new("root", "stored-password");

        let (client, _, _, proxied_nv) = proxied_client();
        let (pool, credentials) = client
            .nv_pool_and_credentials(BmcAccess::Established(established(mac, stored.clone())));
        assert!(std::ptr::eq(pool, proxied_nv.as_ref()));
        assert!(
            credentials.is_none(),
            "the proxy resolves the BMC's credentials itself"
        );

        let direct_client =
            RedfishClient::new(Arc::new(RedfishSim::default()).into(), nv_pool(), None);
        let (pool, credentials) = direct_client
            .nv_pool_and_credentials(BmcAccess::Established(established(mac, stored.clone())));
        assert!(std::ptr::eq(
            pool,
            direct_client.nv_redfish_client_pool.as_ref()
        ));
        assert_eq!(
            credentials,
            Some(stored),
            "disabled mode carries the resolved credential through"
        );

        let explicit = Credentials::new("root", "factory");
        let (pool, credentials) =
            client.nv_pool_and_credentials(BmcAccess::Direct(explicit.clone()));
        assert!(std::ptr::eq(pool, client.nv_redfish_client_pool.as_ref()));
        assert_eq!(credentials, Some(explicit));
    }

    // --- drivers backend ---------------------------------------------------

    /// A drivers-backed client against the mock BMC `router` serves, recording
    /// the path and body of every action the mock receives.
    struct DriversBmc {
        _server: CombinedServer,
        address: SocketAddr,
        client: RedfishClient,
        credentials: Credentials,
        actions: Arc<Mutex<Vec<(String, String)>>>,
    }

    fn dell_router() -> Router {
        dell_poweredge_r750_router_with_event_limits(EventServiceConfig::default()).0
    }

    fn drivers_bmc(router: Router) -> DriversBmc {
        drivers_bmc_with_ipmi(
            router,
            carbide_ipmi::test_support(),
            TestCredentialManager::new(Credentials::new("root", "password")),
        )
    }

    fn drivers_bmc_with_ipmi(
        router: Router,
        ipmi: Arc<dyn carbide_ipmi::IPMITool>,
        store: TestCredentialManager,
    ) -> DriversBmc {
        let actions: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let recorded = actions.clone();
        // The mock answers actions with `{}`, which the production client
        // rejects; real BMCs answer with 204 or a Redfish success envelope.
        let router = router.layer(middleware::from_fn(move |request: Request, next: Next| {
            let recorded = recorded.clone();
            async move {
                if request.method() != Method::POST {
                    return next.run(request).await;
                }
                let (parts, body) = request.into_parts();
                let body = to_bytes(body, usize::MAX)
                    .await
                    .expect("the action body is readable");
                recorded.lock().unwrap().push((
                    parts.uri.path().to_string(),
                    String::from_utf8_lossy(&body).into_owned(),
                ));
                let response = next.run(Request::from_parts(parts, Body::from(body))).await;
                if response.status().is_success() {
                    StatusCode::NO_CONTENT.into_response()
                } else {
                    response
                }
            }
        }));
        let (server, base_url) = serve_https("site-explorer", router);
        let address = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            base_url.port().expect("the mock BMC names its port"),
        );
        let credentials = Credentials::new("root", "password");
        let connector = DriverConnector::new(
            DriverPools {
                routed: nv_pool(),
                direct: nv_pool(),
            },
            Arc::new(store),
            "site-explorer-test",
            bmc_drivers::built_in_rules(),
            ipmi,
            carbide_instrument::Instrumentation::noop(),
        )
        .expect("the pools are in order");
        let mut client = build_redfish_client(Arc::new(RedfishSim::default()));
        client.driver_connector = Some(Arc::new(connector));
        DriversBmc {
            _server: server,
            address,
            client,
            credentials,
            actions,
        }
    }

    /// Under the drivers backend, remediation recognizes a DGX Viking over
    /// plain Redfish and clears its NVRAM through the drivers an identifying
    /// report selects, or else with the NVIDIA UpdateService OEM action the
    /// Viking BIOS driver sends.
    #[tokio::test]
    async fn drivers_backend_identifies_a_viking_and_clears_it_through_its_report() {
        const CLEAR_NVRAM: &str =
            "/redfish/v1/UpdateService/Actions/Oem/NvidiaUpdateService.ClearNVRAM";
        let (router, state) = host_router_with_auth(HardwareType::NvidiaDgxH100);
        state
            .account_service_state
            .change_factory_default_password("password");
        state.injection.upsert(Rule {
            id: RuleId::from("clear-nvram-advertised"),
            selector: Selector::Path {
                method: Some("GET".to_string()),
                glob: "/redfish/v1/UpdateService".to_string(),
            },
            action: Action::JsonMerge(json!({
                "Actions": {"Oem": {"#NvidiaUpdateService.ClearNVRAM": {"target": CLEAR_NVRAM}}}
            })),
            remaining: None,
        });
        state.injection.upsert(Rule {
            id: RuleId::from("clear-nvram-accepted"),
            selector: Selector::Path {
                method: Some("POST".to_string()),
                glob: CLEAR_NVRAM.to_string(),
            },
            action: Action::Status(StatusCode::NO_CONTENT.as_u16()),
            remaining: None,
        });
        let DriversBmc {
            _server,
            address,
            client,
            credentials,
            actions,
        } = drivers_bmc(router);
        let mac: MacAddress = "02:00:00:00:00:0e".parse().unwrap();

        let bmc = || established(mac, credentials.clone());
        let failed =
            EndpointExplorationReport::new_with_error(EndpointExplorationError::Unreachable {
                details: None,
            });
        let identified = |vendor: Option<&str>| EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: vendor.map(str::to_string),
                ..Default::default()
            }),
            systems: vec![ExploredSystem {
                id: "DGX".to_string(),
                ..Default::default()
            }],
            managers: vec![ExploredManager {
                id: "BMC".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let viking = identified(Some("AMI"));
        let other_platform = identified(None);

        assert!(client.is_viking(address, bmc()).await.expect("identifies"));
        for (scenario, report, clears) in [
            ("never explored: plain Redfish", None, true),
            (
                "a first failed exploration: plain Redfish",
                Some(&failed),
                true,
            ),
            ("an explored Viking: its BIOS driver", Some(&viking), true),
            (
                "a report naming another platform: its drivers, which cannot",
                Some(&other_platform),
                false,
            ),
        ] {
            actions.lock().unwrap().clear();
            let result = client.clear_nvram(address, bmc(), report).await;
            assert_eq!(result.is_ok(), clears, "{scenario}: {result:?}");
            let actions = actions.lock().unwrap();
            if !clears {
                assert!(actions.is_empty(), "{scenario}: {actions:?}");
                continue;
            }
            let [(path, body)] = &actions[..] else {
                panic!("{scenario}: expected one ClearNVRAM action: {actions:?}")
            };
            assert_eq!(path, CLEAR_NVRAM, "{scenario}");
            assert_eq!(
                serde_json::from_str::<Value>(body).unwrap(),
                json!({"Targets": ["/redfish/v1/UpdateService/FirmwareInventory/HostBIOS_0"]}),
                "{scenario}"
            );
        }

        let dell = drivers_bmc(dell_router());
        assert!(
            !dell
                .client
                .is_viking(dell.address, established(mac, dell.credentials.clone()))
                .await
                .expect("checks a Dell")
        );
    }

    /// Under the drivers backend, a power call without a report that
    /// identifies the BMC, as remediation makes after a failed exploration,
    /// reaches the host over plain Redfish, while an identifying report still
    /// selects drivers.
    #[tokio::test]
    async fn drivers_backend_powers_an_unidentified_host_over_plain_redfish() {
        let DriversBmc {
            _server,
            address,
            client,
            credentials,
            actions,
        } = drivers_bmc(dell_router());
        let failed =
            EndpointExplorationReport::new_with_error(EndpointExplorationError::Unreachable {
                details: None,
            });
        let mac: MacAddress = "02:00:00:00:00:0a".parse().unwrap();
        let bmc = || established(mac, credentials.clone());

        for (scenario, report) in [
            ("never explored", None),
            ("exploration failed", Some(&failed)),
        ] {
            let state = client
                .get_power_state(address, bmc(), report)
                .await
                .unwrap_or_else(|error| panic!("{scenario}: {error}"));
            assert_eq!(state, Some(PowerState::On), "{scenario}");
            let count = actions.lock().unwrap().len();
            let dispatch = if report.is_some() {
                PowerDispatch::Immediate
            } else {
                PowerDispatch::AfterTargetCheck
            };
            let prepared = client
                .prepare_power(address, bmc(), report, ResetType::ForceRestart, dispatch)
                .await
                .unwrap_or_else(|error| panic!("{scenario}: {error}"));
            assert!(prepared.ipmi_port.is_none());
            assert_eq!(actions.lock().unwrap().len(), count);
            prepared
                .send
                .await
                .unwrap_or_else(|error| panic!("{scenario}: {error}"));
            let actions = actions.lock().unwrap();
            let [(path, body)] = &actions[count..] else {
                panic!("expected one reset in {scenario}")
            };
            assert_eq!(
                path,
                "/redfish/v1/Systems/System.Embedded.1/Actions/ComputerSystem.Reset"
            );
            assert_eq!(
                serde_json::from_str::<Value>(body).unwrap()["ResetType"],
                "ForceRestart"
            );
        }

        // Plain Redfish must discover a target before returning a prepared operation.
        let shelf = drivers_bmc(delta_powershelf_router());
        let error = shelf
            .client
            .prepare_power(
                shelf.address,
                established(mac, shelf.credentials.clone()),
                None,
                ResetType::ForceRestart,
                PowerDispatch::AfterTargetCheck,
            )
            .await
            .err()
            .expect("a BMC with no system cannot prepare a reset");
        assert!(
            error.to_string().contains("lists no computer systems"),
            "{error}"
        );
        assert!(shelf.actions.lock().unwrap().is_empty());

        // Drivers act on the system the report names, which plain Redfish
        // would never look for, so naming a missing one shows they ran.
        let identified = EndpointExplorationReport {
            service_root: Some(ServiceRoot::default()),
            systems: vec![ExploredSystem {
                id: "Missing".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let error = client
            .get_power_state(address, bmc(), Some(&identified))
            .await
            .expect_err("the drivers look for the system the report names");
        assert!(error.to_string().contains("Missing"), "{error}");
        let before = actions.lock().unwrap().len();
        let prepared = client
            .prepare_power(
                address,
                bmc(),
                Some(&identified),
                ResetType::ForceRestart,
                PowerDispatch::AfterTargetCheck,
            )
            .await
            .unwrap();
        assert!(prepared.ipmi_port.is_none());
        assert_eq!(actions.lock().unwrap().len(), before);
        assert!(
            prepared
                .send
                .await
                .expect_err("the missing system cannot receive a reset")
                .to_string()
                .contains("Missing")
        );
        assert_eq!(actions.lock().unwrap().len(), before);
    }

    #[tokio::test]
    async fn prepared_drivers_ipmi_restart_uses_captured_credentials_and_port() {
        #[derive(Default)]
        struct Ipmi(Mutex<Vec<SocketAddr>>);
        #[async_trait::async_trait]
        impl carbide_ipmi::IPMITool for Ipmi {
            async fn restart_with_credentials(
                &self,
                address: SocketAddr,
                credentials: &Credentials,
            ) -> eyre::Result<()> {
                assert_eq!(
                    credentials,
                    &Credentials::new("captured-root", "captured-secret")
                );
                self.0.lock().unwrap().push(address);
                Ok(())
            }
            async fn restart(&self, _: SocketAddr, _: bool, _: &CredentialKey) -> eyre::Result<()> {
                panic!("prepared IPMI restart used the credential key")
            }
            async fn bmc_cold_reset(&self, _: SocketAddr, _: &CredentialKey) -> eyre::Result<()> {
                panic!("unexpected BMC reset")
            }
        }
        let ipmi = Arc::new(Ipmi::default());
        // A second credential-store read for either transport would fail.
        let bmc = drivers_bmc_with_ipmi(
            dell_router(),
            ipmi.clone(),
            TestCredentialManager::default(),
        );
        let report = EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: Some("Lenovo".into()),
                ..Default::default()
            }),
            systems: vec![ExploredSystem {
                id: "1".into(),
                model: Some("ThinkSystem SR650 V4".into()),
                ..Default::default()
            }],
            managers: vec![ExploredManager {
                id: "1".into(),
                ipmi_port: Some(6623),
                ..Default::default()
            }],
            ..Default::default()
        };
        let prepared = bmc
            .client
            .prepare_power(
                bmc.address,
                established(
                    "02:00:00:00:00:0a".parse().unwrap(),
                    Credentials::new("captured-root", "captured-secret"),
                ),
                Some(&report),
                ResetType::GracefulRestart,
                PowerDispatch::AfterTargetCheck,
            )
            .await
            .unwrap();
        assert_eq!(prepared.ipmi_port, Some(6623));
        assert!(prepared.matches_ipmi_report(Some(&report)));
        let mut changed = report;
        changed.managers[0].ipmi_port = None;
        assert!(!prepared.matches_ipmi_report(Some(&changed)));
        assert!(ipmi.0.lock().unwrap().is_empty());
        prepared.send.await.unwrap();
        assert_eq!(
            ipmi.0.lock().unwrap().as_slice(),
            &[SocketAddr::new(bmc.address.ip(), 6623)]
        );
        assert!(bmc.actions.lock().unwrap().is_empty());
    }

    /// Under the drivers backend, a BMC reset whose type the drivers cannot
    /// choose, because the BMC is unidentified or the operator named a type,
    /// posts `Manager.Reset` over plain Redfish carrying only the operator's
    /// type, while an identifying report with no type selects the drivers.
    #[tokio::test]
    async fn drivers_backend_resets_over_plain_redfish_unless_the_drivers_choose() {
        let dell = drivers_bmc(dell_router());
        let delta = drivers_bmc(delta_powershelf_router());
        let mac: MacAddress = "02:00:00:00:00:0b".parse().unwrap();
        let failed =
            EndpointExplorationReport::new_with_error(EndpointExplorationError::Unreachable {
                details: None,
            });
        // Drivers reset the manager the report names, which plain Redfish
        // never looks for, so naming a missing one keeps them off the wire.
        let identified = EndpointExplorationReport {
            service_root: Some(ServiceRoot::default()),
            managers: vec![ExploredManager {
                id: "Missing".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        // `Some(type)` expects one plain `Manager.Reset` carrying `type`, if
        // any; `None` expects the drivers to post none.
        for (scenario, bmc, report, reset_type, posted) in [
            (
                "never explored leaves the type to the BMC",
                &dell,
                None,
                None,
                Some(None),
            ),
            (
                "a failed exploration leaves the type to the BMC",
                &dell,
                Some(&failed),
                None,
                Some(None),
            ),
            (
                "an operator's type is sent as given, even to an identified BMC",
                &dell,
                Some(&identified),
                Some(ResetType::ForceRestart),
                Some(Some("ForceRestart")),
            ),
            (
                "an identified BMC with no type is reset by its drivers",
                &dell,
                Some(&identified),
                None,
                None,
            ),
            (
                "an operator's type reaches a BMC that lists no computer systems",
                &delta,
                None,
                Some(ResetType::GracefulRestart),
                Some(Some("GracefulRestart")),
            ),
        ] {
            bmc.actions.lock().unwrap().clear();
            let result = bmc
                .client
                .reset_bmc(
                    bmc.address,
                    established(mac, bmc.credentials.clone()),
                    report,
                    reset_type,
                )
                .await;
            let resets: Vec<Option<Value>> = bmc
                .actions
                .lock()
                .unwrap()
                .iter()
                .filter(|(path, _)| path.ends_with("/Actions/Manager.Reset"))
                .map(|(_, body)| serde_json::from_str(body).ok())
                .collect();
            match posted {
                Some(expected) => {
                    result.unwrap_or_else(|error| panic!("{scenario}: {error}"));
                    let [body] = resets.as_slice() else {
                        panic!("{scenario}: expected one Manager.Reset, got {resets:?}");
                    };
                    let sent = body
                        .as_ref()
                        .and_then(|body| body.get("ResetType"))
                        .and_then(Value::as_str);
                    assert_eq!(sent, expected, "{scenario}");
                }
                None => assert!(resets.is_empty(), "{scenario}: {resets:?}"),
            }
        }
    }

    /// Under the drivers backend, the infinite-boot read goes through the BIOS
    /// driver an identifying report selects, a platform whose drivers mark
    /// BIOS unsupported has no setting, and a BMC without an identifying
    /// report cannot be read. The libredfish simulator behind the client
    /// answers `None`, so `Some` shows the drivers read the BMC. Enabling it
    /// goes through the same drivers, so it fails where they do.
    #[tokio::test]
    async fn drivers_backend_reads_infinite_boot_through_the_bios_driver() {
        let dell = drivers_bmc(dell_router());
        let delta = drivers_bmc(delta_powershelf_router());
        let mac: MacAddress = "02:00:00:00:00:0f".parse().unwrap();
        let dell_report = EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: Some("Dell".to_string()),
                ..Default::default()
            }),
            systems: vec![ExploredSystem {
                id: "System.Embedded.1".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let delta_report = EndpointExplorationReport {
            service_root: Some(ServiceRoot::default()),
            chassis: vec![ExploredChassis {
                manufacturer: Some("Delta".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let failed =
            EndpointExplorationReport::new_with_error(EndpointExplorationError::Unreachable {
                details: None,
            });

        check_cases_async(
            [
                Case {
                    scenario: "a Dell reads its BootSeqRetry attribute",
                    input: (&dell, Some(&dell_report)),
                    expect: Yields(Some(false)),
                },
                Case {
                    scenario: "a power shelf has no BIOS",
                    input: (&delta, Some(&delta_report)),
                    expect: Yields(None),
                },
                Case {
                    scenario: "a failed exploration selects no drivers",
                    input: (&dell, Some(&failed)),
                    expect: Fails,
                },
                Case {
                    scenario: "a BMC never explored selects no drivers",
                    input: (&dell, None),
                    expect: Fails,
                },
            ],
            |(bmc, report)| async move {
                bmc.client
                    .is_infinite_boot_enabled(
                        bmc.address,
                        established(mac, bmc.credentials.clone()),
                        report,
                    )
                    .await
                    .map_err(drop)
            },
        )
        .await;

        check_cases_async(
            [
                Case {
                    scenario: "a power shelf has no BIOS to stage",
                    input: (&delta, Some(&delta_report)),
                    expect: Fails,
                },
                Case {
                    scenario: "a BMC never explored selects no drivers",
                    input: (&dell, None),
                    expect: Fails,
                },
            ],
            |(bmc, report)| async move {
                bmc.client
                    .enable_infinite_boot(
                        bmc.address,
                        established(mac, bmc.credentials.clone()),
                        report,
                    )
                    .await
                    .map_err(drop)
            },
        )
        .await;
    }

    /// The vendor probe reports the service root's vendor, or else the
    /// manufacturer of the first chassis, as for a power shelf whose service
    /// root names none.
    #[tokio::test]
    async fn vendor_probe_reads_the_service_root_then_the_chassis() {
        let dell = drivers_bmc(dell_router());
        let delta = drivers_bmc(delta_powershelf_router());

        check_cases_async(
            [
                Case {
                    scenario: "a service root naming its vendor",
                    input: &dell,
                    expect: Yields("Dell".to_string()),
                },
                Case {
                    scenario: "a power shelf named by its chassis",
                    input: &delta,
                    expect: Yields("DELTA".to_string()),
                },
            ],
            |bmc| async move {
                bmc.client
                    .probe_bmc_vendor(bmc.address, bmc.credentials.clone())
                    .await
                    .map_err(drop)
            },
        )
        .await;
    }

    /// Among several managers, the plain reset targets the one exploration
    /// records for the host system, not the first the BMC lists.
    #[tokio::test]
    async fn plain_reset_targets_the_host_systems_manager_among_several() {
        let bmc = drivers_bmc(nvidia_gh200_swapped_managers_router());
        let mac: MacAddress = "02:00:00:00:00:0c".parse().unwrap();
        let manager = bmc
            .client
            .host_manager(bmc.address, established(mac, bmc.credentials.clone()))
            .await
            .expect("the host system links a listed manager");
        assert_eq!(
            manager.raw().odata_id.to_string(),
            "/redfish/v1/Managers/BMC_0"
        );
    }

    /// On the drivers backend, factory takeover of a BMC that refuses its
    /// factory password outside AccountService changes the password, then
    /// applies the default account policy, which the BMC only accepts with
    /// the new password.
    #[tokio::test]
    async fn drivers_backend_factory_takeover_changes_the_password_then_applies_policy() {
        let (router, _state) = host_router_with_auth(HardwareType::WiwynnGB200Nvl);
        let (router, writes) = record_writes(router);
        let bmc = drivers_bmc(router);
        let mac: MacAddress = "02:00:00:00:00:0d".parse().unwrap();
        bmc.client
            .set_bmc_root_password(
                bmc.address,
                mac,
                None,
                Credentials::new(DUMMY_FACTORY_USERNAME, DUMMY_FACTORY_PASSWORD),
                "site-pass".to_string(),
            )
            .await
            .expect("factory takeover succeeds on drivers backend");

        let accepted: Vec<_> = writes
            .lock()
            .unwrap()
            .iter()
            .filter(|write| write.status.is_success())
            .map(|write| (write.method.clone(), write.path.clone()))
            .collect();
        assert_eq!(
            accepted,
            [
                (
                    Method::PATCH,
                    format!("/redfish/v1/AccountService/Accounts/{DUMMY_FACTORY_USERNAME}"),
                ),
                (Method::PATCH, "/redfish/v1/AccountService".to_string()),
            ]
        );
    }

    #[test]
    fn an_unreachable_bmc_reports_how_it_failed_to_answer() {
        let unreachable = |cause| {
            super::map_platform_error(bmc_platform::PlatformError::Unreachable {
                cause,
                message: "connection refused".to_string(),
            })
        };
        assert!(matches!(
            unreachable(bmc_platform::UnreachableCause::ConnectFailed),
            EndpointExplorationError::ConnectionRefused { .. }
        ));
        assert!(matches!(
            unreachable(bmc_platform::UnreachableCause::TimedOut),
            EndpointExplorationError::ConnectionTimeout {
                consecutive_count: 1,
                ..
            }
        ));
        assert!(matches!(
            unreachable(bmc_platform::UnreachableCause::Other),
            EndpointExplorationError::Unreachable { details: Some(_) }
        ));
    }
}
