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
use std::sync::atomic::{AtomicBool, Ordering};

use bmc_explorer::Product;
use carbide_secrets::credentials::Credentials;
use db::TransactionVending as _;
use libredfish::model::service_root::RedfishVendor;
use mac_address::MacAddress;
use model::expected_entity::{BmcCredentialsData, ExpectedEntity};
use model::site_explorer::EndpointExplorationError;
use sqlx::PgPool;

use super::bmc_endpoint_explorer::AuthenticatedBmcClient;
use super::credentials::BMC_AUTH_RETRY_DURATION;
use super::{PeriodicEndpointCredentials, PlannedBmcRootCredentials, SiteWideBmcPassword};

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

/// Initializes per-device credentials for BMCs without a stored root credential.
pub struct BmcCredentialReconciler {
    bmc_client: Arc<AuthenticatedBmcClient>,
    /// Used to record per-device BMC rotation convergence at the moment the
    /// device is moved onto the site-wide BMC root (see
    /// [`Self::set_bmc_root_credentials`]). Without a pool, rotation bookkeeping
    /// is skipped.
    database_connection: Option<PgPool>,
    instrumentation: carbide_instrument::Instrumentation,
    dpf_per_dpu_bmc_credentials: AtomicBool,
}

impl BmcCredentialReconciler {
    /// Builds credential setup with optional database-backed rotation tracking.
    /// Retain the instrumentation provider while the reconciler runs.
    pub fn new(
        bmc_client: Arc<AuthenticatedBmcClient>,
        database_connection: Option<PgPool>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        Self {
            bmc_client,
            database_connection,
            instrumentation,
            dpf_per_dpu_bmc_credentials: AtomicBool::new(false),
        }
    }

    pub(super) fn set_dpf_per_dpu_bmc_credentials(&self, enabled: bool) {
        self.dpf_per_dpu_bmc_credentials
            .store(enabled, Ordering::Relaxed);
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
    /// surfaced as an error. Only a reconciler without a database uses version 0
    /// without looking up the target.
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
    /// unmigrated database and is surfaced as an error. Only a reconciler without
    /// a database falls back to version 0.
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
        planned_root: Option<&PlannedBmcRootCredentials>,
    ) -> Result<(), EndpointExplorationError> {
        self.bmc_client
            .credential_client
            .set_bmc_root_credentials(bmc_mac_address, credentials)
            .await?;
        if let Some(planned_root) = planned_root {
            planned_root.store(Arc::new(Ok(credentials.clone())));
        }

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
        // while the BMC was applying it.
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

    /// Moves a BMC with no per-BMC vault entry onto the site-wide root
    /// password and returns the credentials to explore it with.
    pub(super) async fn ingest_bmc_credentials(
        &self,
        bmc_ip_address: SocketAddr,
        bmc_mac_address: MacAddress,
        vendor: RedfishVendor,
        product: Option<&str>,
        expected: Option<&ExpectedEntity>,
        credentials: PeriodicEndpointCredentials<'_>,
    ) -> Result<Credentials, EndpointExplorationError> {
        let PeriodicEndpointCredentials {
            planned_root,
            load_sitewide,
        } = credentials;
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
            self.set_bmc_root_credentials(bmc_mac_address, &credentials, None, planned_root)
                .await?;
            credentials
        } else {
            let sitewide_bmc_password = load_sitewide().await?;
            match self
                .set_sitewide_bmc_root_password(
                    bmc_ip_address,
                    bmc_mac_address,
                    vendor,
                    bmc_cred_data,
                    &sitewide_bmc_password,
                    planned_root,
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
                        planned_root,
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
        planned_root: Option<&PlannedBmcRootCredentials>,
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
            planned_root,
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
        planned_root: Option<&PlannedBmcRootCredentials>,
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
            planned_root,
        )
        .await?;

        tracing::info!(
            %bmc_ip_address, %bmc_mac_address,
            "Sitewide BMC root credentials succeeded - stored per-BMC vault entry"
        );

        Ok(credentials)
    }

    pub(super) async fn load_sitewide_bmc_password(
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
}

#[cfg(test)]
mod tests {
    use carbide_instrument::Outcome;
    use carbide_instrument::testing::{CapturedLog, MetricsCapture, capture_logs};

    use super::*;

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
