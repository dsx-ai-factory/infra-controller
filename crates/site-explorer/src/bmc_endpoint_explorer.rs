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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bmc_backend::redfish_vendor;
use bmc_explorer::Product;
use bmc_platform::{LockdownDesiredState, NicMode, PowerState, ResetType};
use bmc_runtime::DriverConnector;
use carbide_hw_identification::host_serial::HostSerialRules;
use carbide_ipmi::IPMITool;
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_redfish::libredfish::DirectRedfishPool;
use carbide_redfish::nv_redfish::NvRedfishClientPool;
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialManager, Credentials, DpfBmcRotationCandidate,
};
use db::TransactionVending as _;
use db::work_lock_manager::WorkLockManagerHandle;
use futures_util::future::BoxFuture;
use libredfish::model::service_root::RedfishVendor;
use mac_address::MacAddress;
use model::expected_entity::{BmcCredentialsData, ExpectedEntity};
use model::machine::MachineInterfaceSnapshot;
use model::site_explorer::{
    BlueFieldOperatingMode, EndpointExplorationError, EndpointExplorationReport, LockdownStatus,
};
use sqlx::PgPool;

use super::credentials::{CredentialClient, get_bmc_root_credential_key};
use super::redfish::{BmcAccess, EstablishedBmc, ProxiedPools, RedfishClient};
use super::{AuthenticatedBmc, EndpointExplorer, SiteWideBmcPassword, SiteWideBmcPasswordLoader};

const BMC_AUTH_RETRY_DURATION: Duration = Duration::from_secs(3);

/// The production DPF SDK checks that the previously managed resources are gone.
pub type DpfBmcRecoveryDrainCheck =
    dyn Fn(String, String) -> BoxFuture<'static, Result<bool, String>> + Send + Sync;

/// The site explorer moved a device's BMC root password onto the site-wide
/// credential during ingestion (or failed to). Rotations are infrequent and
/// security-relevant: the counter is the audit signal by outcome, and the log
/// line carries the device address plus the error when one occurred.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "bmc_password_rotation_finished",
    metric_name = "carbide_site_explorer_bmc_password_rotations_total",
    component = "site-explorer",
    log = info,
    metric = counter,
    message = "BMC root password rotation finished",
    describe = "Number of BMC root password rotations onto the site-wide credential, by \
                outcome"
)]
struct BmcPasswordRotationFinished {
    #[label]
    outcome: carbide_instrument::Outcome,
    #[context]
    bmc_ip_address: SocketAddr,
    /// The device's stable identity (it keys the vault credential entry).
    #[context]
    bmc_mac_address: MacAddress,
    #[context]
    vendor: RedfishVendor,
    /// The rotation failure, when there was one; empty on success.
    #[context]
    error: String,
}

/// Credential resolution plus authenticated Redfish/IPMI access. Owns the
/// [`AuthenticatedBmc`] implementation, so BMC admin ops live here rather than
/// on the explorer.
#[derive(Clone)]
pub struct AuthenticatedBmcClient {
    redfish_client: RedfishClient,
    ipmi_tool: Arc<dyn IPMITool>,
    credential_client: CredentialClient,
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
    instrumentation: carbide_instrument::Instrumentation,
    bmc_client: Arc<AuthenticatedBmcClient>,
    /// Whether nv-redfish reports include drive firmware inventory entries.
    explore_drive_firmware: bool,
    host_serial_rules: HostSerialRules,
    dpf_per_dpu_bmc_credentials: AtomicBool,
    dpf_recovery: OnceLock<(WorkLockManagerHandle, Box<DpfBmcRecoveryDrainCheck>)>,
    /// Used to record per-device BMC rotation convergence at the moment the
    /// device is moved onto the site-wide BMC root (see
    /// [`Self::set_bmc_root_credentials`]). `None` only for the standalone
    /// `bmc-explorer-cli` debug tool, which runs against an in-memory credential
    /// store and no database; in that case the rotation bookkeeping is skipped.
    database_connection: Option<PgPool>,
}

impl BmcEndpointExplorer {
    /// Builds an explorer over the shared authenticated BMC client and supplied
    /// Event instrumentation. Retain its provider while the explorer runs.
    pub fn new(
        bmc_client: Arc<AuthenticatedBmcClient>,
        database_connection: Option<PgPool>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        Self {
            instrumentation,
            bmc_client,
            explore_drive_firmware: false,
            host_serial_rules: HostSerialRules::default(),
            dpf_per_dpu_bmc_credentials: AtomicBool::new(false),
            dpf_recovery: OnceLock::new(),
            database_connection,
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
        self.dpf_per_dpu_bmc_credentials
            .store(enabled, Ordering::Relaxed);
    }

    /// Set before exploration starts. Needed when force-delete did not drain DPF.
    pub fn set_dpf_recovery(
        &self,
        lock_manager: WorkLockManagerHandle,
        check: Box<DpfBmcRecoveryDrainCheck>,
    ) {
        self.dpf_recovery.get_or_init(|| (lock_manager, check));
    }

    /// Restore the credential of a force-deleted DPU before normal exploration.
    /// The deletion transaction detaches the row by BMC MAC. Wait for old DPF
    /// resources to drain because they could still change the hardware password.
    async fn reconcile_detached_dpf_bmc(
        &self,
        address: SocketAddr,
        mac: MacAddress,
    ) -> Result<(), EndpointExplorationError> {
        use DpfBmcRotationCandidate::{Previous, Target};
        use db::dpf_bmc_rotation as recovery;
        use model::bmc_suppression::{BmcSuppressionSource, BmcSuppressionSubsystem};

        let Some(pool) = &self.database_connection else {
            return Ok(());
        };
        let error = |detail: &str| EndpointExplorationError::Other {
            details: format!("DPF BMC credential recovery for {mac}: {detail}"),
        };
        let Some(pending) = recovery::get(pool, mac)
            .await
            .map_err(|_| error("could not read recovery record"))?
        else {
            return Ok(());
        };
        if !pending.detached {
            return Err(error(
                "waiting for DPF credential rotation or teardown to finish",
            ));
        }
        let Some((manager, check)) = self.dpf_recovery.get() else {
            return Err(error(
                "waiting for DPF to confirm that the old resources have drained",
            ));
        };
        let lease = manager
            .try_acquire_lock(recovery::work_key(&pending.host_machine_id))
            .await
            .map_err(|_| error("waiting to acquire the recovery work lock"))?;
        let Some(current) = recovery::get(pool, mac)
            .await
            .map_err(|_| error("could not read recovery record"))?
        else {
            return Ok(());
        };
        if current.operation_id != pending.operation_id || !current.detached {
            return Err(error(
                "waiting for DPF credential rotation or teardown to finish",
            ));
        }
        let device_id = mac.to_string().to_lowercase().replace(':', "-");
        if !check(current.host_dpf_id.clone(), device_id)
            .await
            .map_err(|detail| error(&detail))?
        {
            return Err(error("waiting for the old DPF resources to drain"));
        }

        let store = self.bmc_client.credential_client.manager();
        let key = |candidate| CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::DpfBmcRotation {
                operation_id: *current.operation_id.as_bytes(),
                candidate,
            },
        };
        if current.patch_pending {
            let read = |candidate| async move {
                store
                    .get_credentials_from_writer(&key(candidate))
                    .await
                    .map_err(|_| error("could not read the saved credential"))?
                    .ok_or_else(|| error("saved credential is missing"))
            };
            let redfish = &self.bmc_client.redfish_client;
            let target = read(Target).await?;
            let (credential, version) = match redfish
                .validate_bmc_root_credentials(address, mac, target.clone())
                .await
            {
                Ok(()) => (target, Some(current.target_version)),
                Err(EndpointExplorationError::Unauthorized { .. }) => {
                    let previous = read(Previous).await?;
                    if previous == target {
                        return Err(recovery_rejected(mac));
                    }
                    tokio::time::sleep(BMC_AUTH_RETRY_DURATION).await;
                    match redfish
                        .validate_bmc_root_credentials(address, mac, previous.clone())
                        .await
                    {
                        Ok(()) => (previous, current.previous_version),
                        Err(EndpointExplorationError::Unauthorized { .. }) => {
                            return Err(recovery_rejected(mac));
                        }
                        Err(_) => return Err(error("could not verify the previous credential")),
                    }
                }
                Err(_) => return Err(error("could not verify the pending credential")),
            };
            store
                .set_credentials(&get_bmc_root_credential_key(mac), &credential)
                .await
                .map_err(|_| error("could not save the verified credential"))?;
            let mut txn = pool
                .txn_begin()
                .await
                .map_err(|_| error("could not start recovery transaction"))?;
            lease
                .fence_transaction(&mut txn)
                .await
                .map_err(|_| error("lost the recovery work lock"))?;
            db::bmc_redfish_session::delete_by_mac(&mut txn, mac)
                .await
                .map_err(|_| error("could not invalidate old BMC sessions"))?;
            recovery::record_applied_version(&mut txn, mac, version)
                .await
                .map_err(|_| error("could not record the verified version"))?;
            recovery::set_patch_pending(&mut txn, mac, current.operation_id, false)
                .await
                .map_err(|_| error("could not resolve the recovery record"))?;
            txn.commit()
                .await
                .map_err(|_| error("could not commit the verified credential"))?;
            return Err(error(
                "verified the credential; waiting to finish recovery cleanup",
            ));
        }
        // Delete the saved copies only after the verified credential is durable.
        for candidate in [Previous, Target] {
            store
                .delete_credentials(&key(candidate))
                .await
                .map_err(|_| error("could not remove the saved recovery credential"))?;
        }
        let mut txn = pool
            .txn_begin()
            .await
            .map_err(|_| error("could not start recovery cleanup transaction"))?;
        lease
            .fence_transaction(&mut txn)
            .await
            .map_err(|_| error("lost the recovery work lock"))?;
        recovery::remove(&mut txn, mac, current.operation_id)
            .await
            .map_err(|_| error("could not remove the recovery record"))?;
        db::bmc_suppression::delete_many_for_source(
            &mut txn,
            &[mac],
            BmcSuppressionSubsystem::SiteExplorer,
            BmcSuppressionSource::BmcCredentialRotation,
        )
        .await
        .map_err(|_| error("could not release the rotation suppression"))?;
        txn.commit()
            .await
            .map_err(|_| error("could not commit recovery cleanup"))?;
        Ok(())
    }

    async fn get_sitewide_dpu_bmc_service_password(
        &self,
        version: u32,
        create_if_missing: bool,
    ) -> Result<String, EndpointExplorationError> {
        self.bmc_client
            .credential_client
            .get_sitewide_dpu_bmc_service_password(version, create_if_missing)
            .await
    }

    /// Resolve which site-wide BMC root version is currently live from
    /// `sitewide_credential_rotation.target_version`. This is the table-driven
    /// "current site-wide credential" lookup: rather than reading a fixed
    /// unversioned alias, ingestion consults the rotation table so a device
    /// ingested after a rotation lands on the version the fleet moved to (and is
    /// then recorded at that version by [`Self::set_bmc_root_credentials`]).
    ///
    /// A `target_version` of 0 means "no rotation yet" (the legacy unversioned
    /// path). The backfill migration seeds a row at version 0 for every active
    /// credential type, so a *missing* row is a broken/unmigrated database and is
    /// surfaced as an error rather than silently assuming 0. Only the standalone
    /// `bmc-explorer-cli` debug tool falls back to 0; it has no database at all.
    async fn current_sitewide_bmc_version(&self) -> Result<u32, EndpointExplorationError> {
        let Some(database_connection) = &self.database_connection else {
            return Ok(0);
        };
        let read_err = |cause: String| EndpointExplorationError::Other {
            details: format!("failed to read site-wide BMC rotation target: {cause}"),
        };
        let target_version = db::credential_rotation::current_target_version(
            database_connection,
            db::credential_rotation::CredentialRotationType::Bmc,
        )
        .await
        .map_err(|e| read_err(e.to_string()))?
        .ok_or_else(|| {
            read_err(
                "no site-wide BMC rotation target row exists; the backfill migration seeds one \
                 for every active credential type, so a missing row indicates a broken or \
                 unmigrated database"
                    .to_string(),
            )
        })?;
        // The column is constrained non-negative, so a failed conversion means a
        // corrupt value, not "no rotation" -- surface it rather than masking it as
        // the legacy v0 path.
        u32::try_from(target_version).map_err(|_| {
            read_err(format!(
                "site-wide BMC rotation target version {target_version} is negative; the column \
                 is constrained non-negative, so this indicates a corrupt database"
            ))
        })
    }

    /// Resolve which site-wide DPU BMC `service` version is currently live from
    /// `sitewide_credential_rotation.target_version` for the `dpu_bmc_service`
    /// family, mirroring [`Self::current_sitewide_bmc_version`]. A newly ingested
    /// BF4 DPU lands on this version and is recorded there by
    /// [`Self::rotate_dpu_service_password_from_factory_defaults`]. The seed
    /// migration creates a row at version 0, so a missing row is a broken or
    /// unmigrated database and is surfaced rather than assumed 0; the only 0
    /// fallback is the no-database `bmc-explorer-cli` debug tool.
    async fn current_sitewide_dpu_bmc_service_version(
        &self,
    ) -> Result<u32, EndpointExplorationError> {
        let Some(database_connection) = &self.database_connection else {
            return Ok(0);
        };
        let read_err = |cause: String| EndpointExplorationError::Other {
            details: format!("failed to read site-wide DPU BMC service rotation target: {cause}"),
        };
        let target_version = db::credential_rotation::current_target_version(
            database_connection,
            db::credential_rotation::CredentialRotationType::DpuBmcService,
        )
        .await
        .map_err(|e| read_err(e.to_string()))?
        .ok_or_else(|| {
            read_err(
                "no site-wide DPU BMC service rotation target row exists; the seed migration \
                 creates one, so a missing row indicates a broken or unmigrated database"
                    .to_string(),
            )
        })?;
        u32::try_from(target_version).map_err(|_| {
            read_err(format!(
                "site-wide DPU BMC service rotation target version {target_version} is negative; \
                 the column is constrained non-negative, so this indicates a corrupt database"
            ))
        })
    }

    /// The factory credentials for the DPU model a service root's `Product`
    /// names, or the catch-all ones when it names none.
    async fn get_dpu_factory_default_credentials(&self, product: Option<&str>) -> Credentials {
        let model = product
            .map(::bmc_vendor::DpuModel::from_service_root_product)
            .unwrap_or_default();
        self.bmc_client
            .credential_client
            .get_dpu_factory_default_credentials(model)
            .await
    }

    async fn set_bmc_root_credentials(
        &self,
        bmc_mac_address: MacAddress,
        credentials: &Credentials,
        applied_version: Option<u32>,
    ) -> Result<(), EndpointExplorationError> {
        self.bmc_client
            .credential_client
            .set_bmc_root_credentials(bmc_mac_address, credentials)
            .await?;

        // Retained passwords have no proven site version, but still need an
        // enrollment row so rotation can use their stored per-device password.
        if let Some(database_connection) = &self.database_connection {
            let record_err = |cause: String| EndpointExplorationError::SetCredentials {
                key: format!("device_credential_rotation/bmc/{bmc_mac_address}"),
                cause,
            };
            let mut txn = database_connection
                .txn_begin()
                .await
                .map_err(|e| record_err(e.to_string()))?;
            db::credential_rotation::record_device_enrolled(
                &mut txn,
                bmc_mac_address,
                db::credential_rotation::CredentialRotationType::Bmc,
                applied_version.map(|version| version as i32),
            )
            .await
            .map_err(|e| record_err(e.to_string()))?;
            txn.commit().await.map_err(|e| record_err(e.to_string()))?;
        }

        Ok(())
    }

    async fn rotate_dpu_service_password_from_factory_defaults(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        root_credentials: &Credentials,
    ) -> Result<(), EndpointExplorationError> {
        let version = self.current_sitewide_dpu_bmc_service_version().await?;
        let new_password = self
            .get_sitewide_dpu_bmc_service_password(version, true)
            .await?;
        self.bmc_client
            .redfish_client
            .set_bf4_dpu_service_password(
                bmc_ip_address,
                bmc_mac_address,
                root_credentials.clone(),
                new_password,
            )
            .await?;

        // Record the password we sent, even if a newer target was published
        // while the BMC was applying it. The no-database debug tool skips this.
        if let Some(database_connection) = &self.database_connection {
            let record_err = |cause: String| EndpointExplorationError::SetCredentials {
                key: format!("device_credential_rotation/dpu_bmc_service/{bmc_mac_address}"),
                cause,
            };
            let mut txn = database_connection
                .txn_begin()
                .await
                .map_err(|e| record_err(e.to_string()))?;
            db::credential_rotation::record_device_enrolled(
                &mut txn,
                bmc_mac_address,
                db::credential_rotation::CredentialRotationType::DpuBmcService,
                Some(version as i32),
            )
            .await
            .map_err(|e| record_err(e.to_string()))?;
            txn.commit().await.map_err(|e| record_err(e.to_string()))?;
        }

        Ok(())
    }

    /// Standalone exploration has no managed host or provisioning segment
    /// from which to infer IPv6, so it checks the ordinary IPv4 boot option.
    pub async fn generate_exploration_report(
        &self,
        bmc_ip_address: SocketAddr,
        access: BmcAccess,
        boot_interface: Option<&BootInterfaceTarget>,
    ) -> Result<EndpointExplorationReport, EndpointExplorationError> {
        self.generate_report_for_family(
            bmc_ip_address,
            access,
            boot_interface,
            bmc_platform::IpAddressFamily::Ipv4,
        )
        .await
    }

    async fn generate_report_for_family(
        &self,
        bmc_ip_address: SocketAddr,
        access: BmcAccess,
        boot_interface: Option<&BootInterfaceTarget>,
        family: bmc_platform::IpAddressFamily,
    ) -> Result<EndpointExplorationReport, EndpointExplorationError> {
        self.bmc_client
            .redfish_client
            .nv_generate_exploration_report(
                bmc_ip_address,
                access,
                boot_interface,
                family,
                self.explore_drive_firmware,
                &|chassis| self.host_serial_rules.needs_chassis_assembly(&chassis.id),
            )
            .await
    }

    /// Moves a BMC with no per-BMC vault entry onto the site-wide root
    /// password and returns the credentials to explore it with.
    async fn ingest_bmc_credentials(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        vendor: RedfishVendor,
        product: Option<&str>,
        expected: Option<&ExpectedEntity>,
        load_sitewide_bmc_password: SiteWideBmcPasswordLoader<'_>,
    ) -> Result<Credentials, EndpointExplorationError> {
        tracing::info!(
            %bmc_ip_address,
            %bmc_mac_address,
            "Site explorer could not find a BMC root credential entry in vault - this is expected if the BMC has never been seen before.",
        );

        // When no expected entity is present and the vendor is a DPU, look up the
        // per-model factory default from vault (or fall back to the hardcoded default).
        // Declared before `bmc_cred_data` so it outlives the borrow.
        let dpu_factory_creds = if expected.is_none() && vendor == RedfishVendor::NvidiaDpu {
            Some(self.get_dpu_factory_default_credentials(product).await)
        } else {
            None
        };

        let is_bf4_dpu = bmc_explorer::is_bf4_product(product.map(Product::new));

        let bmc_cred_data = match expected {
            Some(v) => {
                tracing::info!(
                    %bmc_ip_address,
                    %bmc_mac_address,
                    expected_entity = v.name(),
                    "Found an expected entity"
                );
                v.bmc_credentials_data()
            }
            None => {
                tracing::info!(%bmc_ip_address, %bmc_mac_address, %vendor, "No expected machine found, could be a BlueField");
                match vendor {
                    RedfishVendor::NvidiaDpu => {
                        // This machine is a DPU. Use the per-model factory default credential
                        // (looked up above from vault, with hardcoded fallback).
                        let Credentials::UsernamePassword {
                            ref username,
                            ref password,
                        } = *dpu_factory_creds.as_ref().unwrap();
                        BmcCredentialsData {
                            username,
                            password,
                            retain_credentials: false,
                        }
                    }
                    _ => {
                        return Err(EndpointExplorationError::MissingCredentials {
                            key: "expected_machine".to_owned(),
                            cause: format!(
                                "The expected machine credentials do not exist for {vendor} machine {bmc_ip_address}/{bmc_mac_address} "
                            ),
                        });
                    }
                }
            }
        };

        let bmc_credentials = if bmc_cred_data.retain_credentials
            && !bmc_cred_data.password.is_empty()
        {
            tracing::info!(
                %bmc_ip_address, %bmc_mac_address, %vendor,
                "bmc_retain_credentials is set; skipping BMC password rotation + storing existing credentials"
            );
            let credentials = Credentials::new(bmc_cred_data.username, bmc_cred_data.password);
            self.set_bmc_root_credentials(bmc_mac_address, &credentials, None)
                .await?;
            credentials
        } else {
            let sitewide_bmc_password = load_sitewide_bmc_password().await?;
            match self
                .set_sitewide_bmc_root_password(
                    bmc_ip_address,
                    bmc_mac_address,
                    vendor,
                    bmc_cred_data,
                    &sitewide_bmc_password,
                )
                .await
            {
                Ok(bmc_credentials) => bmc_credentials,
                Err(
                    EndpointExplorationError::Unauthorized { .. }
                    | EndpointExplorationError::MissingCredentials { .. },
                ) => {
                    self.try_sitewide_bmc_root_credentials(
                        bmc_ip_address,
                        bmc_mac_address,
                        bmc_cred_data.username,
                        &sitewide_bmc_password,
                    )
                    .await?
                }
                Err(e) => return Err(e),
            }
        };

        if is_bf4_dpu && !self.dpf_per_dpu_bmc_credentials.load(Ordering::Relaxed) {
            self.rotate_dpu_service_password_from_factory_defaults(
                bmc_ip_address,
                bmc_mac_address,
                &bmc_credentials,
            )
            .await?;
        }

        Ok(bmc_credentials)
    }

    /// Rotate from expected/factory credentials to the loaded site-wide password,
    /// then persist the per-BMC credential and the applied rotation version.
    async fn set_sitewide_bmc_root_password(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        vendor: RedfishVendor,
        cred_data: BmcCredentialsData<'_>,
        sitewide_bmc_password: &SiteWideBmcPassword,
    ) -> Result<Credentials, EndpointExplorationError> {
        if cred_data.password.is_empty() {
            return Err(EndpointExplorationError::MissingCredentials {
                key: "expected_entity_password".to_string(),
                cause: format!(
                    "Expected entity for {bmc_mac_address} has no BMC password configured"
                ),
            });
        }

        let current_bmc_credentials = Credentials::UsernamePassword {
            username: cred_data.username.to_string(),
            password: cred_data.password.to_string(),
        };
        tracing::info!(%bmc_ip_address, %bmc_mac_address, %vendor, "attempting to set the administrative credentials to the site password");
        let rotation = self
            .bmc_client
            .set_bmc_root_password(
                bmc_ip_address,
                bmc_mac_address,
                None,
                current_bmc_credentials,
                sitewide_bmc_password.password.clone(),
            )
            .await;
        self.instrumentation.emit(BmcPasswordRotationFinished {
            outcome: carbide_instrument::Outcome::from(&rotation),
            bmc_ip_address,
            bmc_mac_address,
            vendor,
            error: rotation
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default(),
        });
        let bmc_credentials = rotation?;
        self.set_bmc_root_credentials(
            bmc_mac_address,
            &bmc_credentials,
            Some(sitewide_bmc_password.version),
        )
        .await?;

        Ok(bmc_credentials)
    }

    /// Fallback for reingested hardware: try the configured sitewide BMC root
    /// password with the expected/factory username. If the BMC is already on
    /// the sitewide password, we just need to re-populate the per-BMC vault entry.
    async fn try_sitewide_bmc_root_credentials(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        username: &str,
        sitewide_bmc_password: &SiteWideBmcPassword,
    ) -> Result<Credentials, EndpointExplorationError> {
        tracing::info!(
            %bmc_ip_address, %bmc_mac_address,
            "Attempting sitewide BMC root credentials fallback for possible reingested hardware"
        );

        let credentials = Credentials::UsernamePassword {
            username: username.to_string(),
            password: sitewide_bmc_password.password.clone(),
        };

        // Some BMCs (notably HPE iLO) enforce a brief auth-failure throttle
        // after an attempt fails. Wait long enough to clear it
        // before validating with the sitewide credentials.
        tokio::time::sleep(BMC_AUTH_RETRY_DURATION).await;

        let redfish = &self.bmc_client.redfish_client;
        redfish
            .validate_bmc_root_credentials(bmc_ip_address, bmc_mac_address, credentials.clone())
            .await?;
        redfish
            .apply_bmc_root_policy(bmc_ip_address, bmc_mac_address, None, credentials.clone())
            .await?;

        self.set_bmc_root_credentials(
            bmc_mac_address,
            &credentials,
            Some(sitewide_bmc_password.version),
        )
        .await?;

        tracing::info!(
            %bmc_ip_address, %bmc_mac_address,
            "Sitewide BMC root credentials succeeded - stored per-BMC vault entry"
        );

        Ok(credentials)
    }

    /// The BMC's vendor and the `Product` its service root reports, from one
    /// unauthenticated read of the root.
    async fn resolve_redfish_vendor(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        expected: Option<&ExpectedEntity>,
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

        let (username, password) = match self
            .bmc_client
            .get_bmc_root_credentials(bmc_mac_address)
            .await
        {
            Ok(Credentials::UsernamePassword { username, password }) => (username, password),
            Err(_) => (
                expected_power_shelf.bmc_username.clone(),
                expected_power_shelf.bmc_password.clone(),
            ),
        };

        let chassis_vendor = match self
            .bmc_client
            .redfish_client
            .probe_vendor_name_from_chassis(bmc_ip_address, username, password)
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

fn recovery_rejected(mac: MacAddress) -> EndpointExplorationError {
    EndpointExplorationError::Unauthorized {
        details: format!(
            "no saved DPF BMC credential authenticated for {mac}; operator recovery is required"
        ),
        response_body: None,
        response_code: None,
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

    async fn set_bmc_root_password(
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

/// Use the controller's desired NIC for a managed HPE host, even if discovery
/// found a different port or none. Inspect the family on that same NIC; use
/// the discovered target until the host has a persisted selection.
async fn managed_boot_network(
    pool: &PgPool,
    host: carbide_uuid::machine::HostMachineId,
    discovered: Option<&BootInterfaceTarget>,
) -> db::DatabaseResult<(Option<BootInterfaceTarget>, bmc_platform::IpAddressFamily)> {
    let target = db::machine_desired_boot_interface::get(pool, &host)
        .await?
        .map(|desired| BootInterfaceTarget::from(desired.value))
        .or_else(|| discovered.cloned());
    let family = match &target {
        Some(target) => {
            db::machine_interface::firmware_boot_family(pool, host.into(), target.mac_address())
                .await?
        }
        None => bmc_platform::IpAddressFamily::Ipv4,
    };
    Ok((target, family))
}

#[async_trait::async_trait]
impl EndpointExplorer for BmcEndpointExplorer {
    async fn load_sitewide_bmc_password(
        &self,
    ) -> Result<SiteWideBmcPassword, EndpointExplorationError> {
        let version = self.current_sitewide_bmc_version().await?;
        let Credentials::UsernamePassword { password, .. } = self
            .bmc_client
            .credential_client
            .get_sitewide_bmc_root_credentials(version)
            .await?;
        Ok(SiteWideBmcPassword { version, password })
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
        load_sitewide_bmc_password: SiteWideBmcPasswordLoader<'_>,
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
        self.reconcile_detached_dpf_bmc(bmc_ip_address, bmc_mac_address)
            .await?;
        let (vendor, product) = self
            .resolve_redfish_vendor(bmc_ip_address, bmc_mac_address, expected)
            .await?;

        let boot_network = if vendor == RedfishVendor::Hpe
            && interface.interface_type == model::machine_interface::InterfaceType::Bmc
            && let Some(pool) = &self.database_connection
            && let Some(host) = interface.machine_id.and_then(|id| id.try_into().ok())
        {
            managed_boot_network(pool, host, boot_interface).await
        } else {
            Ok((boot_interface.cloned(), bmc_platform::IpAddressFamily::Ipv4))
        };
        // A failed database lookup does not make Redfish inventory unavailable.
        // Without a target, do not evaluate either family's boot order.
        let (boot_interface, family) = match &boot_network {
            Ok((target, family)) => (target.as_ref(), *family),
            Err(_) => (None, bmc_platform::IpAddressFamily::Ipv4),
        };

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
        let mut report = match self
            .bmc_client
            .get_bmc_root_credentials(bmc_mac_address)
            .await
        {
            Ok(credentials) => {
                match self
                    .generate_report_for_family(
                        bmc_ip_address,
                        BmcAccess::Established(EstablishedBmc {
                            bmc_mac_address,
                            credentials,
                        }),
                        boot_interface,
                        family,
                    )
                    .await
                {
                    Ok(report) => report,
                    // BMCs can return intermittent 401 errors even with valid
                    // credentials.
                    // Allow up to MAX_AUTH_RETRIES before escalating to regular Unauthorized.
                    Err(EndpointExplorationError::Unauthorized {
                        details,
                        response_body,
                        response_code,
                    }) => {
                        const MAX_AUTH_RETRIES: u32 = 5;

                        let previous_count = last_exploration_error
                            .and_then(|e| e.intermittent_unauthorized_count())
                            .unwrap_or(0);
                        let consecutive_count = previous_count + 1;

                        if consecutive_count > MAX_AUTH_RETRIES {
                            tracing::warn!(
                                %bmc_ip_address,
                                %bmc_mac_address,
                                reason = %details,
                                consecutive_unauthorized_count = consecutive_count,
                                "BMC unauthorized error persisted - escalating to Unauthorized"
                            );
                            return Err(EndpointExplorationError::Unauthorized {
                                details,
                                response_body,
                                response_code,
                            });
                        }

                        tracing::warn!(
                            %bmc_ip_address,
                            %bmc_mac_address,
                            reason = %details,
                            consecutive_unauthorized_count = consecutive_count,
                            "BMC unauthorized error - treating as intermittent"
                        );
                        return Err(EndpointExplorationError::IntermittentUnauthorized {
                            details,
                            response_body,
                            response_code,
                            consecutive_count,
                        });
                    }
                    Err(e) => return Err(e),
                }
            }

            Err(EndpointExplorationError::MissingCredentials { .. }) => {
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

                let bmc_credentials = self
                    .ingest_bmc_credentials(
                        bmc_ip_address,
                        bmc_mac_address,
                        vendor,
                        product.as_deref(),
                        expected,
                        load_sitewide_bmc_password,
                    )
                    .await?;

                self.generate_report_for_family(
                    bmc_ip_address,
                    BmcAccess::Direct(bmc_credentials),
                    boot_interface,
                    family,
                )
                .await?
            }
            Err(e) => {
                return Err(e);
            }
        };

        if let Err(error) = boot_network {
            tracing::warn!(%bmc_ip_address, %error, "could not check the managed boot network");
            let status = report
                .machine_setup_status
                .get_or_insert_with(Default::default);
            status.is_done = false;
            status.evaluated_boot_interface = None;
            status.diffs.push(model::site_explorer::MachineSetupDiff {
                key: "boot_network".into(),
                expected: "known provisioning network for the managed boot NIC".into(),
                actual: "boot network lookup failed".into(),
            });
        }
        Ok(report)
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
        role_id: libredfish::RoleId,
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
    ) -> Result<RedfishVendor, EndpointExplorationError> {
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
    use bmc_mock::test_support::nvidia_gh200_swapped_managers_router;
    use bmc_mock::{CombinedServer, ListenerOrAddress};
    use carbide_instrument::Outcome;
    use carbide_instrument::testing::{
        CapturedLog, MetricsCapture, capture_logs, capture_logs_async,
    };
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
    use model::metadata::Metadata;

    use super::*;

    fn explorer_with_redfish_sim(
        sim: Arc<RedfishSim>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> BmcEndpointExplorer {
        let proxy_address = Arc::new(ArcSwap::new(Arc::new(None)));
        let bmc_client = Arc::new(AuthenticatedBmcClient::new(
            sim.into(),
            Arc::new(NvRedfishClientPool::new(proxy_address)),
            None,
            carbide_ipmi::test_support(),
            Arc::new(TestCredentialManager::default()),
        ));
        BmcEndpointExplorer::new(bmc_client, None, instrumentation)
    }

    /// Discovery and an operator can select different NICs on the same host.
    /// The observed family and reported identity must follow the same selection.
    #[sqlx_test]
    async fn managed_boot_network_follows_the_operator_selected_nic(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use bmc_platform::IpAddressFamily::{Ipv4, Ipv6};
        use model::machine_boot_interface::{BootInterfaceSelectionSource, MachineBootInterface};
        use model::network_prefix::NewNetworkPrefix;
        use model::network_segment::{
            AllocationStrategy, NetworkSegmentControllerState, NetworkSegmentType,
            NewNetworkSegment,
        };
        use model::predicted_machine_interface::NewPredictedMachineInterface;

        let host = model::test_support::machine_snapshot::host_machine_id().into();
        let discovered = BootInterfaceTarget::MacOnly("02:00:00:00:00:01".parse()?);
        let desired = BootInterfaceTarget::Pair(MachineBootInterface {
            mac_address: "02:00:00:00:00:02".parse()?,
            interface_id: "OCP.Slot.10.Port.2".into(),
        });
        let mut tx = pool.txn_begin().await?;
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(host)
            .execute(tx.as_mut())
            .await?;
        for (nic, kind, prefixes) in [
            // The originally discovered NIC is dual-stack, hence IPv4-first.
            (
                &discovered,
                NetworkSegmentType::Admin,
                &["192.0.2.0/24", "2001:db8:1::/64"][..],
            ),
            // The operator's chosen NIC has only an IPv6 provisioning path.
            (
                &desired,
                NetworkSegmentType::HostInband,
                &["2001:db8:2::/64"][..],
            ),
        ] {
            let segment = NewNetworkSegment {
                id: carbide_uuid::network::NetworkSegmentId::new(),
                name: kind.to_string(),
                segment_type: kind,
                subdomain_id: None,
                vpc_id: None,
                mtu: 1500,
                vlan_id: None,
                vni: None,
                can_stretch: None,
                allocation_strategy: AllocationStrategy::Dynamic,
                infer_slaac_eui64_addresses: false,
                prefixes: prefixes
                    .iter()
                    .map(|prefix| NewNetworkPrefix {
                        prefix: prefix.parse().expect("fixture prefix"),
                        gateway: None,
                        dhcpv6_link_address: None,
                        num_reserved: 0,
                    })
                    .collect(),
            };
            db::network_segment::persist(
                segment,
                tx.as_mut(),
                NetworkSegmentControllerState::Ready,
            )
            .await?;
            db::predicted_machine_interface::create(
                NewPredictedMachineInterface {
                    machine_id: &host,
                    mac_address: nic.mac_address(),
                    expected_network_segment_type: kind,
                    boot_interface_id: None,
                    primary_interface: nic == &desired,
                },
                tx.as_mut(),
            )
            .await?;
        }
        tx.commit().await?;
        let host = host.try_into()?;
        assert_eq!(
            managed_boot_network(&pool, host, Some(&discovered)).await?,
            (Some(discovered.clone()), Ipv4)
        );

        // Once persisted, the desired pair wins even when inventory found no default port.
        let mut tx = pool.txn_begin().await?;
        db::machine_desired_boot_interface::set(
            tx.as_mut(),
            &host,
            &(&desired).into(),
            BootInterfaceSelectionSource::Operator,
        )
        .await?;
        tx.commit().await?;
        for observed in [Some(&discovered), None] {
            assert_eq!(
                managed_boot_network(&pool, host, observed).await?,
                (Some(desired.clone()), Ipv6)
            );
        }
        // Run the public probe with only the operator's IPv6 entry first.
        // Evaluating IPv4 or the discovered port instead would report boot-order drift.
        use bmc_mock::injection::{Action, Rule, Selector};
        use bmc_mock::test_support::{host_router_with_auth, serve_https};
        use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
        let (router, firmware) =
            host_router_with_auth(bmc_mock::HardwareType::HpeProliantDl380aGen11);
        firmware
            .account_service_state
            .change_factory_default_password("password");
        for (path, patch) in [
            (
                "Systems/1",
                serde_json::json!({"Boot":{"BootOrder":["Boot0000"]}}),
            ),
            (
                "Systems/1/BootOptions/Boot0000",
                serde_json::json!({"BootOptionEnabled":true,
                "UefiDevicePath":"MAC(020000000002)/IPv6(::)/Uri()"}),
            ),
        ] {
            firmware.injection.upsert(Rule {
                id: path.into(),
                selector: Selector::OdataId(format!("/redfish/v1/{path}")),
                action: Action::JsonMerge(patch),
                remaining: None,
            });
        }
        let (server, _) = serve_https("managed-boot-network", router);
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_vendor(Some("HPE".into()));
        let meter = TestMeter::default();
        let mut explorer =
            explorer_with_redfish_sim(sim, carbide_instrument::Instrumentation::new(meter.meter()));
        explorer.database_connection = Some(pool.clone());
        let mut bmc = MachineInterfaceSnapshot::mock_with_mac("02:00:00:ff:00:01".parse()?);
        bmc.interface_type = model::machine_interface::InterfaceType::Bmc;
        explorer
            .set_bmc_root_credentials(
                bmc.mac_address,
                &Credentials::new(bmc_mock::DUMMY_FACTORY_USERNAME, "password"),
                None,
            )
            .await?;
        // The second snapshot has outlived its owner row. Keep actual inventory
        // but do not declare that the old target or the IPv4 default was checked.
        let vanished = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [71; 32],
            MachineType::Host,
        );
        for owner in [host.into(), vanished] {
            bmc.machine_id = Some(owner);
            let report = explorer
                .explore_endpoint(
                    server.address,
                    &bmc,
                    None,
                    None,
                    Some(&discovered),
                    Box::new(|| panic!("root credentials already provided")),
                )
                .await?;
            assert!(
                !report.systems.is_empty(),
                "live Redfish inventory must survive a policy lookup failure"
            );
            let status = report.machine_setup_status.expect("setup evaluated");
            if owner == vanished {
                assert!(!status.is_done && status.evaluated_boot_interface.is_none());
                let diff = status
                    .diffs
                    .iter()
                    .find(|diff| diff.key == "boot_network")
                    .expect("failed lookup is visible without database internals");
                assert_eq!(diff.actual, "boot network lookup failed");
            } else {
                assert_eq!(status.evaluated_boot_interface, Some((&desired).into()));
                assert!(
                    !status
                        .diffs
                        .iter()
                        .any(|diff| matches!(diff.key.as_str(), "boot_network" | "boot_first")),
                    "{:?}",
                    status.diffs
                );
            }
        }
        Ok(())
    }

    #[sqlx_test]
    async fn dpf_force_delete_recovers_the_exact_credential_after_drain(pool: PgPool) {
        use DpfBmcRotationCandidate::{Previous, Target};
        use db::credential_rotation::{CredentialRotationType, device_rotation_operation_state};
        use db::dpf_bmc_rotation as recovery;

        let host_id = model::test_support::machine_snapshot::host_machine_id();
        let test_meter = TestMeter::default();
        let address = "127.0.0.1:443".parse().unwrap();
        let sim = Arc::new(RedfishSim::default());
        sim.set_enforce_auth(true);
        let mut explorer = explorer_with_redfish_sim(
            sim.clone(),
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        explorer.database_connection = Some(pool.clone());
        let drained = Arc::new(AtomicBool::new(false));
        let observed_drain = drained.clone();
        let mut tasks = tokio::task::JoinSet::new();
        let locks = db::work_lock_manager::start(
            &mut tasks,
            pool.clone(),
            Default::default(),
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        )
        .await
        .unwrap();
        explorer.set_dpf_recovery(
            locks,
            Box::new(move |_, _| {
                let observed_drain = observed_drain.clone();
                Box::pin(async move { Ok(observed_drain.load(Ordering::Relaxed)) })
            }),
        );
        let store = explorer.bmc_client.credential_client.manager();

        for (mac, hardware_password, expected_version) in [
            ("02:00:00:00:00:01", "pending-password", Some(3)),
            ("02:00:00:00:00:02", "previous-password", Some(2)),
            ("02:00:00:00:00:03", "unrecognized-password", None),
        ] {
            let mac = mac.parse().unwrap();
            let id = uuid::Uuid::new_v4();
            sim.seed_user("root", hardware_password);
            let mut txn = pool.txn_begin().await.unwrap();
            recovery::insert(
                &mut txn,
                &recovery::Recovery {
                    device_mac: mac,
                    operation_id: id,
                    host_machine_id: host_id.to_string(),
                    host_dpf_id: "02-00-00-00-00-10".to_string(),
                    previous_version: Some(2),
                    target_version: 3,
                    patch_pending: false,
                    detached: false,
                },
            )
            .await
            .unwrap();
            recovery::set_patch_pending(&mut txn, mac, id, true)
                .await
                .unwrap();
            recovery::detach(&mut txn, &host_id, &[mac]).await.unwrap();
            txn.commit().await.unwrap();
            for (candidate, password) in [
                (Previous, "previous-password"),
                (Target, "pending-password"),
            ] {
                store
                    .set_credentials(
                        &CredentialKey::BmcCredentials {
                            credential_type: BmcCredentialType::DpfBmcRotation {
                                operation_id: *id.as_bytes(),
                                candidate,
                            },
                        },
                        &Credentials::new("root", password),
                    )
                    .await
                    .unwrap();
            }
            drained.store(false, Ordering::Relaxed);
            let attempts = sim.auth_attempts().len();
            assert!(
                explorer
                    .reconcile_detached_dpf_bmc(address, mac)
                    .await
                    .is_err()
            );
            assert_eq!(
                sim.auth_attempts().len(),
                attempts,
                "orphaned DPF resources must block re-ingestion"
            );

            drained.store(true, Ordering::Relaxed);
            let error = explorer
                .reconcile_detached_dpf_bmc(address, mac)
                .await
                .unwrap_err();
            let pending = recovery::get(&pool, mac).await.unwrap().unwrap();
            assert_eq!(pending.patch_pending, expected_version.is_none());
            if let Some(version) = expected_version {
                explorer
                    .reconcile_detached_dpf_bmc(address, mac)
                    .await
                    .unwrap();
                assert!(recovery::get(&pool, mac).await.unwrap().is_none());
                assert_eq!(
                    store
                        .get_credentials(&get_bmc_root_credential_key(mac))
                        .await
                        .unwrap(),
                    Some(Credentials::new("root", hardware_password)),
                );
                assert_eq!(
                    device_rotation_operation_state(&pool, CredentialRotationType::Bmc, mac)
                        .await
                        .unwrap()
                        .unwrap()
                        .current_version,
                    Some(version),
                );
            } else {
                assert!(error.is_unauthorized());
                assert!(
                    device_rotation_operation_state(&pool, CredentialRotationType::Bmc, mac)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        }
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
            let mut explorer = explorer_with_redfish_sim(
                sim,
                carbide_instrument::Instrumentation::new(test_meter.meter()),
            );
            explorer.database_connection = Some(pool.clone());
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
                .ingest_bmc_credentials(
                    "127.0.0.1:443".parse().unwrap(),
                    mac,
                    RedfishVendor::LiteOnPowerShelf,
                    None,
                    Some(&expected),
                    Box::new(|| {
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
        let sim = Arc::new(RedfishSim::default());
        sim.set_service_root_vendor(Some("Unrecognized Vendor".to_string()));
        sim.set_chassis_manufacturer(Some("LITE-ON TECHNOLOGY CORP.".to_string()));
        let explorer = explorer_with_redfish_sim(
            sim,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let bmc_ip_address: SocketAddr = "127.0.0.1:443".parse().unwrap();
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
        ))
        .await;

        assert_eq!(result.unwrap().0, RedfishVendor::LiteOnPowerShelf);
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
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let bmc_ip_address: SocketAddr = "127.0.0.1:443".parse().unwrap();
        let bmc_mac_address = "02:00:00:00:00:01".parse().unwrap();

        let (result, logs) = capture_logs_async(explorer.resolve_redfish_vendor(
            bmc_ip_address,
            bmc_mac_address,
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

    async fn explore_router_in_default_mode(router: Router) -> EndpointExplorationReport {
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
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        );
        let interface =
            MachineInterfaceSnapshot::mock_with_mac("02:00:00:00:00:01".parse().unwrap());
        explorer
            .set_bmc_root_credentials(
                interface.mac_address,
                &Credentials::new("root", "password"),
                None,
            )
            .await
            .unwrap();

        explorer
            .explore_endpoint(
                bmc_ip_address,
                &interface,
                None,
                None,
                None,
                Box::new(|| panic!("stored credentials must not construct a loading future")),
            )
            .await
            .unwrap()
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
        let proxy_address = Arc::new(ArcSwap::new(Arc::new(None)));
        let bmc_client = Arc::new(AuthenticatedBmcClient::new(
            Arc::new(RedfishSim::default()).into(),
            Arc::new(NvRedfishClientPool::new(proxy_address)),
            None,
            carbide_ipmi::test_support(),
            credentials.clone(),
        ));
        let explorer = BmcEndpointExplorer::new(
            bmc_client,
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
                Box::new(|| panic!("stored BMC credentials must avoid loading site credentials")),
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
        let report = explore_router_in_default_mode(router).await;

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
        let report = explore_router_in_default_mode(nvidia_gh200_swapped_managers_router()).await;
        assert_eq!(report.managers[0].id, "BMC_0");
    }

    #[tokio::test]
    async fn exploration_records_the_identity_drivers_select_from() {
        let report = explore_router_in_default_mode(
            bmc_mock::test_support::lenovo_xcc_router_with_partial_system_network_inventory(),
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
        _test_meter: TestMeter,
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
            .resolve_redfish_vendor(bmc_ip_address, interface.mac_address, None)
            .await?;
        explorer
            .ingest_bmc_credentials(
                bmc_ip_address,
                interface.mac_address,
                vendor,
                product.as_deref(),
                None,
                Box::new(|| explorer.load_sitewide_bmc_password()),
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
        let explorer = BmcEndpointExplorer::new(
            bmc_client,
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
            _test_meter: test_meter,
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
        let mut fixture = prepare_reingestion_fixture(
            DpuGeneration {
                product: "BlueField-3 DPU",
                username: "root",
            },
            false,
        )
        .await
        .unwrap();
        fixture.explorer.database_connection = Some(pool.clone());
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
            &fixture.explorer,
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
        let password = fixture.explorer.load_sitewide_bmc_password().await.unwrap();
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
            .explorer
            .ingest_bmc_credentials(
                fixture.bmc_ip_address,
                fixture.interface.mac_address,
                RedfishVendor::NvidiaDpu,
                Some(fixture.product),
                None,
                Box::new(|| Box::pin(std::future::ready(Ok(password.clone())))),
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
        let sitewide_bmc_password = fixture.explorer.load_sitewide_bmc_password().await.unwrap();
        // Model a Lenovo whose password changed before the IPMI repair completed.
        fixture
            .sim
            .set_service_root_vendor(Some("Lenovo".to_string()));
        fixture.sim.seed_user("1", SITEWIDE_PASSWORD);
        fixture
            .sim
            .fail_next_ipmi_access("transient IPMI repair failure");
        let result = fixture
            .explorer
            .try_sitewide_bmc_root_credentials(
                fixture.bmc_ip_address,
                fixture.interface.mac_address,
                "1",
                &sitewide_bmc_password,
            )
            .await;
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

        fixture
            .explorer
            .try_sitewide_bmc_root_credentials(
                fixture.bmc_ip_address,
                fixture.interface.mac_address,
                "1",
                &sitewide_bmc_password,
            )
            .await
            .unwrap();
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

    /// One emit per rotation attempt writes the INFO log line and moves
    /// carbide_site_explorer_bmc_password_rotations_total, split by outcome.
    #[test]
    fn bmc_password_rotation_counts_both_outcomes() {
        let metrics = MetricsCapture::owned();
        let bmc_ip_address: SocketAddr = "10.2.3.4:443".parse().expect("socket address");
        let bmc_mac_address: MacAddress = "aa:bb:cc:dd:ee:ff".parse().expect("mac address");

        let logs = capture_logs(|| {
            metrics.instrumentation().emit(BmcPasswordRotationFinished {
                outcome: Outcome::Ok,
                bmc_ip_address,
                bmc_mac_address,
                vendor: RedfishVendor::Dell,
                error: String::new(),
            });
            metrics.instrumentation().emit(BmcPasswordRotationFinished {
                outcome: Outcome::Error,
                bmc_ip_address,
                bmc_mac_address,
                vendor: RedfishVendor::Dell,
                error: "unable to log into the BMC".to_string(),
            });
        });

        assert_eq!(logs.len(), 2);
        for log in &logs {
            assert_eq!(log.level, tracing::Level::INFO);
            assert_eq!(log.message, "BMC root password rotation finished");
        }
        let field = |log: &CapturedLog, name: &str| {
            log.fields
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(field(&logs[0], "outcome"), Some("ok".to_string()));
        assert_eq!(
            field(&logs[0], "bmc_ip_address"),
            Some("10.2.3.4:443".to_string())
        );
        assert_eq!(field(&logs[1], "outcome"), Some("error".to_string()));
        assert_eq!(
            field(&logs[1], "error"),
            Some("unable to log into the BMC".to_string())
        );

        assert_eq!(
            metrics.counter_delta(
                "carbide_site_explorer_bmc_password_rotations_total",
                &[("outcome", "ok")]
            ),
            1.0
        );
        assert_eq!(
            metrics.counter_delta(
                "carbide_site_explorer_bmc_password_rotations_total",
                &[("outcome", "error")]
            ),
            1.0
        );
    }
}
