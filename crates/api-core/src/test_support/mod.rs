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

pub mod builder;
pub mod default_config;
pub mod fixture_config;
pub mod health;
pub(crate) mod ib_fabric;
pub(crate) mod ib_guid_pool;
pub mod mac_address_pool;
pub mod metadata;
pub mod network;
pub mod network_segment;
pub mod redfish;
pub mod switch;
pub mod tpm;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use carbide_redfish::libredfish::DirectRedfishPool;
use carbide_secrets::SecretsError;
use carbide_secrets::credentials::{
    BmcCredentialType, CompositeCredentialManager, CredentialKey, CredentialManager,
    CredentialReader, Credentials,
};
use carbide_secrets::test_support::credentials::TestCredentialManager;
use carbide_site_explorer::{AuthenticatedBmcClient, BmcCredentialReconciler};
use db::work_lock_manager::WorkLockManagerHandle;
pub use ib_fabric::ib_fabric_test_manager;
use model::resource_pool::common::CommonPools;
pub use rpc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub use crate::api::Api;
pub use crate::api::metrics::ApiMetricsEmitter;
pub use crate::logging::setup::dep_log_filter;
pub use crate::resource_pool::metrics::poll_resource_pool_stats;

pub const MAX_BGP_PASSWORD_LENGTH: usize = crate::handlers::credential::MAX_BGP_PASSWORD_LENGTH;

pub fn default_credential_key(credential: &crate::api::DefaultCredential) -> &str {
    credential.key()
}

/// Count site-wide BMC reads while using the fixture's real credential store.
#[derive(Default)]
pub struct SitewideRootReader {
    pub store: Arc<TestCredentialManager>,
    reads: AtomicUsize,
}

impl SitewideRootReader {
    pub fn manager(self: &Arc<Self>) -> Arc<dyn CredentialManager> {
        Arc::new(CompositeCredentialManager::new(
            self.clone(),
            self.store.clone(),
        ))
    }

    pub fn read_count(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }
}

#[async_trait::async_trait]
impl CredentialReader for SitewideRootReader {
    async fn get_credentials(
        &self,
        key: &CredentialKey,
    ) -> Result<Option<Credentials>, SecretsError> {
        if matches!(
            key,
            CredentialKey::BmcCredentials {
                credential_type: BmcCredentialType::SiteWideRoot
                    | BmcCredentialType::SiteWideRootVersioned { .. },
            }
        ) {
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
        self.store.get_credentials(key).await
    }
}

impl Api {
    /// Returns the Event metric destination shared with this fixture's components.
    pub fn instrumentation(&self) -> &carbide_instrument::Instrumentation {
        &self.instrumentation
    }

    pub fn work_lock_manager_handle(&self) -> WorkLockManagerHandle {
        self.work_lock_manager_handle.clone()
    }

    /// Shares the API's configured backends with controllers in integration tests.
    pub fn resource_pool_registry(&self) -> &carbide_resource_pool::ResourcePoolRegistry {
        &self.resource_pool_registry
    }

    pub fn common_pools(&self) -> &Arc<CommonPools> {
        &self.common_pools
    }

    pub fn credential_manager(&self) -> &Arc<dyn CredentialManager> {
        &self.credential_manager
    }

    /// Seed the initial site-wide secret during periodic Site Explorer fixture setup.
    /// Preserve configured values and leave active rotations under test control.
    pub async fn seed_sitewide_bmc_credentials(&self) {
        let target = db::credential_rotation::current_target_version(
            &self.database_connection,
            db::credential_rotation::CredentialRotationType::Bmc,
        )
        .await
        .expect("read the fixture's BMC rotation target")
        .expect("the fixture must have a BMC rotation target");
        if target != 0 {
            return;
        }
        let key = CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::SiteWideRoot,
        };
        if self
            .credential_manager
            .get_credentials(&key)
            .await
            .expect("read site-wide BMC credential")
            .is_none()
        {
            self.credential_manager
                .set_credentials(&key, &Credentials::new("", "test-sitewide-bmc-password"))
                .await
                .expect("seed site-wide BMC credential");
        }
    }

    fn test_bmc_client(&self, pool: DirectRedfishPool) -> Arc<AuthenticatedBmcClient> {
        Arc::new(AuthenticatedBmcClient::new(
            pool,
            carbide_redfish::nv_redfish::new_pool(Default::default()),
            None,
            carbide_ipmi::test_support(),
            self.credential_manager.clone(),
        ))
    }

    /// Build the real credential reconciler over this fixture's Redfish pool and store.
    pub fn test_bmc_credential_reconciler(&self) -> Arc<BmcCredentialReconciler> {
        Arc::new(BmcCredentialReconciler::new(
            self.test_bmc_client(self.direct_redfish_pool.clone()),
            Some(self.database_connection.clone()),
            self.instrumentation.clone(),
            false,
        ))
    }

    pub fn start_dynamic_settings_reset_task(
        &self,
        join_set: &mut JoinSet<()>,
        period: Duration,
        cancel_token: CancellationToken,
    ) {
        self.dynamic_settings
            .start_reset_task(join_set, period, cancel_token);
    }

    /// Exercise Scout's real firmware delivery and advance the handout clock
    /// after PostgreSQL confirms that a repeat poll is waiting for the host.
    pub async fn forge_agent_control_with_firmware_clock(
        &self,
        request: tonic::Request<rpc::forge::ForgeAgentControlRequest>,
        now: impl Fn() -> chrono::DateTime<chrono::Utc>,
    ) -> Result<tonic::Response<rpc::forge::ForgeAgentControlResponse>, tonic::Status> {
        crate::handlers::machine_scout::forge_agent_control_with_firmware_clock(self, request, now)
            .await
    }

    pub async fn process_scout_req_for_test(
        &self,
        machine_id: carbide_uuid::machine::HostMachineId,
    ) -> crate::CarbideResult<rpc::forge_agent_control_response::Action> {
        let host = db::machine::find_one(self.pg_pool(), &machine_id, Default::default())
            .await?
            .ok_or_else(|| crate::CarbideError::NotFoundError {
                kind: "machine",
                id: machine_id.to_string(),
            })?;
        crate::handlers::process_scout_req_for_test(self, machine_id, host.current_version()).await
    }
}

pub fn setup_test_logging() {
    carbide_test_support::setup_test_logging("carbide-api");
}
