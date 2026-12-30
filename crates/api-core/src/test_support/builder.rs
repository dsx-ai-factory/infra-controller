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

use std::sync::Arc;

use arc_swap::ArcSwap;
use carbide_ib_fabric::ib::IBFabricManager;
use carbide_machine_controller::dpf::DpfOperations;
use carbide_nvlink_manager::nvlink::test_support::NmxcSimClient;
use carbide_rack_controller::firmware_object::FirmwareObjectFetcher;
use carbide_redfish::libredfish::DirectRedfishPool;
use carbide_redfish::libredfish::test_support::RedfishSim;
use carbide_resource_pool::ResourcePoolRegistry;
use carbide_secrets::credentials::{CredentialManager, CredentialReader};
use carbide_secrets::test_support::certificates::TestCertificateProvider;
use carbide_secrets::test_support::credentials::TestCredentialManager;
use carbide_site_explorer::config::SiteExplorerConfig;
use carbide_site_explorer::test_support::{
    MockBmcRootReader, MockEndpointExplorer, TestSiteExplorer,
};
use carbide_site_explorer::{
    AuthenticatedBmc, AuthenticatedBmcClient, DpfBmcRecoveryDrainCheck, EndpointExplorationService,
    EndpointExplorer, SiteExplorer,
};
use carbide_utils::test_support::test_meter::TestMeter;
use db::work_lock_manager::WorkLockManagerHandle;
use ipnetwork::IpNetwork;
use libnmxc::NmxcPool;
use librms::RmsApi;
use model::resource_pool::common::CommonPools;
use opentelemetry::metrics::Meter;
use sqlx::PgPool;
use state_controller::controller::Enqueuer;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use super::Api;
use crate::api::metrics::ApiMetricsEmitter;
use crate::cfg::file::CarbideConfig;
use crate::dynamic_settings::DynamicSettings;
use crate::ethernet_virtualization::{EthVirtData, SiteFabricPrefixList};
use crate::logging::level_filter::ActiveLevel;
use crate::logging::log_limiter::LogLimiter;
use crate::resource_pool::{ResourcePoolMonitor, configured_providers};
use crate::scout_stream::ConnectionRegistry;
use crate::test_support::default_config;
use crate::test_support::ib_fabric::ib_fabric_test_manager;
use crate::test_support::network::default_test_eth_virt_data;

pub struct TestApiBuilder {
    db_pool: PgPool,
    common_pools: Arc<CommonPools>,
    resource_pool_registry: ResourcePoolRegistry,
    work_lock_manager: WorkLockManagerHandle,
    runtime_config: Option<Arc<CarbideConfig>>,
    credential_manager: Option<Arc<dyn CredentialManager>>,
    redfish_pool: Option<DirectRedfishPool>,
    rms_client: Option<Arc<dyn RmsApi>>,
    nmxc_client_pool: Option<Arc<dyn NmxcPool>>,
    eth_data: Option<EthVirtData>,
    dpf_sdk: Option<Arc<dyn DpfOperations>>,
    metric_emitter: Option<ApiMetricsEmitter>,
    instrumentation: carbide_instrument::Instrumentation,
    ib_fabric_manager: Option<Arc<dyn IBFabricManager>>,
    component_manager: Option<Arc<component_manager::component_manager::ComponentManager>>,
    secrets_context: Option<crate::secrets::SecretsContext>,
    endpoint_explorer: Option<MockEndpointExplorer>,
    credential_reader: Option<Arc<dyn CredentialReader>>,
    console_log_source: Option<Arc<dyn crate::console_logs::ConsoleLogSource>>,
    firmware_object_fetcher: Option<Arc<dyn FirmwareObjectFetcher>>,
}

impl TestApiBuilder {
    pub fn new(
        db_pool: PgPool,
        common_pools: Arc<CommonPools>,
        work_lock_manager: WorkLockManagerHandle,
    ) -> Self {
        TestApiBuilder {
            db_pool,
            common_pools,
            resource_pool_registry: ResourcePoolRegistry::default(),
            work_lock_manager,
            runtime_config: None,
            credential_manager: None,
            redfish_pool: None,
            rms_client: None,
            nmxc_client_pool: None,
            eth_data: None,
            dpf_sdk: None,
            metric_emitter: None,
            instrumentation: carbide_instrument::Instrumentation::noop(),
            ib_fabric_manager: None,
            component_manager: None,
            secrets_context: None,
            endpoint_explorer: None,
            credential_reader: None,
            console_log_source: None,
            firmware_object_fetcher: None,
        }
    }

    /// `with_resource_pool_registry` supplies the resolved pool backends used by the API.
    /// Without one, pool lookups read the database in the caller's transaction.
    pub fn with_resource_pool_registry(self, resource_pool_registry: ResourcePoolRegistry) -> Self {
        Self {
            resource_pool_registry,
            ..self
        }
    }

    pub fn with_runtime_config(self, runtime_config: Arc<CarbideConfig>) -> Self {
        Self {
            runtime_config: Some(runtime_config),
            ..self
        }
    }

    pub fn with_credential_manager(self, credential_manager: Arc<dyn CredentialManager>) -> Self {
        Self {
            credential_manager: Some(credential_manager),
            ..self
        }
    }

    /// Installs the Redfish pool the API under test uses, as both the general
    /// and the direct pool.
    pub fn with_redfish_pool(self, redfish_pool: impl Into<DirectRedfishPool>) -> Self {
        Self {
            redfish_pool: Some(redfish_pool.into()),
            ..self
        }
    }

    pub fn with_nmxc_client_pool(self, nmxc_client_pool: Arc<dyn NmxcPool>) -> Self {
        Self {
            nmxc_client_pool: Some(nmxc_client_pool),
            ..self
        }
    }

    #[cfg(test)]
    pub(crate) fn with_eth_data(self, eth_data: EthVirtData) -> Self {
        Self {
            eth_data: Some(eth_data),
            ..self
        }
    }

    /// Replaces the site fabric ranges used to validate VPC and tenant network
    /// segment prefixes in tests.
    pub fn with_site_fabric_prefixes(mut self, prefixes: Vec<IpNetwork>) -> Self {
        let eth_data = self.eth_data.get_or_insert_with(default_test_eth_virt_data);
        eth_data.site_fabric_prefixes = SiteFabricPrefixList::from_ipnetwork_vec(prefixes);
        self
    }

    pub fn with_dpf_sdk(self, dpf_sdk: Arc<dyn DpfOperations>) -> Self {
        Self {
            dpf_sdk: Some(dpf_sdk),
            ..self
        }
    }

    pub fn with_rms_client(self, rms_client: Arc<dyn RmsApi>) -> Self {
        Self {
            rms_client: Some(rms_client),
            ..self
        }
    }

    pub fn with_metric_emitter(self, metric_emitter: ApiMetricsEmitter) -> Self {
        Self {
            metric_emitter: Some(metric_emitter),
            ..self
        }
    }

    /// Selects the Event destination for migrated handlers. Defaults to
    /// `Instrumentation::noop()`, which preserves logs without recording metrics.
    /// To record metrics, pass `Instrumentation::new(meter)` and retain the owning
    /// meter provider until both recording tasks and metric scrapes finish.
    pub fn with_instrumentation(
        self,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        Self {
            instrumentation,
            ..self
        }
    }

    pub fn with_ib_fabric_manager(self, ib_fabric_manager: Arc<dyn IBFabricManager>) -> Self {
        Self {
            ib_fabric_manager: Some(ib_fabric_manager),
            ..self
        }
    }

    /// Build a secrets-backed `Api` so handler tests can exercise the
    /// Postgres secrets / re-wrap path. Left `None` by default, which keeps
    /// the secrets RPCs returning "not configured" as in production without
    /// a `[secrets]` section.
    pub fn with_secrets_context(self, secrets_context: crate::secrets::SecretsContext) -> Self {
        Self {
            secrets_context: Some(secrets_context),
            ..self
        }
    }

    pub fn with_component_manager(
        self,
        component_manager: Arc<component_manager::component_manager::ComponentManager>,
    ) -> Self {
        Self {
            component_manager: Some(component_manager),
            ..self
        }
    }

    pub fn with_endpoint_explorer(self, endpoint_explorer: MockEndpointExplorer) -> Self {
        Self {
            endpoint_explorer: Some(endpoint_explorer),
            ..self
        }
    }

    /// Override per-BMC root reads for exploration. By default they use the API's credential manager.
    pub fn with_credential_reader(self, credential_reader: Arc<dyn CredentialReader>) -> Self {
        Self {
            credential_reader: Some(credential_reader),
            ..self
        }
    }

    pub fn with_console_log_source(
        self,
        console_log_source: Arc<dyn crate::console_logs::ConsoleLogSource>,
    ) -> Self {
        Self {
            console_log_source: Some(console_log_source),
            ..self
        }
    }

    /// Sets the firmware-object fetcher shared with controller test fixtures.
    pub fn with_firmware_object_fetcher(
        self,
        firmware_object_fetcher: Arc<dyn FirmwareObjectFetcher>,
    ) -> Self {
        Self {
            firmware_object_fetcher: Some(firmware_object_fetcher),
            ..self
        }
    }

    pub fn build(self) -> Api {
        let runtime_config = self
            .runtime_config
            .unwrap_or_else(|| Arc::new(default_config::get()));
        let mut resource_pool_monitor = ResourcePoolMonitor::new(
            self.db_pool.clone(),
            configured_providers(&runtime_config.resource_pool_backends)
                .expect("valid resource pool backend configuration"),
            Default::default(),
        );
        resource_pool_monitor.use_registry_clients(&self.resource_pool_registry);

        let scout_stream_registry = ConnectionRegistry::new();
        let credential_manager = self
            .credential_manager
            .unwrap_or_else(|| Arc::new(TestCredentialManager::default()));

        let certificate_provider = Arc::new(TestCertificateProvider::new());
        let machine_state_handler_enqueuer = Enqueuer::new(self.db_pool.clone());
        let dpu_health_log_limiter = LogLimiter::default();

        let redfish_pool = self
            .redfish_pool
            .unwrap_or_else(|| Arc::new(RedfishSim::default()).into());

        let eth_data = self.eth_data.unwrap_or_else(default_test_eth_virt_data);
        let ib_fabric_manager = self
            .ib_fabric_manager
            .unwrap_or_else(|| ib_fabric_test_manager(&runtime_config, credential_manager.clone()));

        let bmc_proxy = Arc::new(ArcSwap::new(None.into()));
        let nv_redfish_pool = carbide_redfish::nv_redfish::new_pool(bmc_proxy);
        let bmc_session_store: Arc<dyn crate::credentials::BmcSessionStore> = Arc::new(
            crate::credentials::PgBmcSessionStore::new(self.db_pool.clone()),
        );
        let bmc_session_manager = Arc::new(crate::credentials::BmcSessionManager::new(
            nv_redfish_pool.clone(),
            credential_manager.clone(),
            bmc_session_store,
            runtime_config.bmc_session_lockout_threshold,
            runtime_config.allow_bmc_basic_auth_fallback,
            runtime_config.bmc_max_sessions_per_caller,
            self.instrumentation.clone(),
        ));

        // In tests a real explorer can't explore (nv-redfish has no `RedfishSim`
        // behind it), so a supplied mock serves exploration -- but forwards its
        // boot-order/machine-setup calls to this real, `RedfishSim`-backed
        // explorer. With no mock, the API uses the real explorer (prod wiring).
        let real_bmc_client = Arc::new(AuthenticatedBmcClient::new(
            redfish_pool.clone(),
            nv_redfish_pool,
            // Tests run without [bmc_proxy]: everything dials the sim directly.
            None,
            carbide_ipmi::test_support(),
            credential_manager.clone(),
        ));
        let real_endpoint_explorer = carbide_site_explorer::new_bmc_explorer(
            real_bmc_client.clone(),
            &runtime_config.site_explorer,
        );
        // A mock supplies both narrow interfaces so tests asserting on BMC calls
        // still see them; production-like tests use the independently constructed
        // authenticated client shared with the real explorer.
        let (endpoint_explorer, bmc_client): (
            Arc<dyn EndpointExplorer>,
            Arc<dyn AuthenticatedBmc>,
        ) = match self.endpoint_explorer {
            Some(mock) => {
                let mock = Arc::new(mock.with_redfish_backend(real_bmc_client));
                (mock.clone(), mock)
            }
            None => (real_endpoint_explorer, real_bmc_client),
        };
        let credential_reader = self
            .credential_reader
            .unwrap_or_else(|| credential_manager.clone());
        let endpoint_exploration_service = Arc::new(EndpointExplorationService::new(
            self.db_pool.clone(),
            endpoint_explorer,
            credential_reader,
            Arc::new(runtime_config.get_firmware_config()),
        ));
        let metric_emitter = self.metric_emitter.unwrap_or_else(|| {
            let test_meter = TestMeter::default();
            ApiMetricsEmitter::new(&test_meter.meter())
        });

        let dynamic_settings = DynamicSettings {
            log_filter: Arc::new(ActiveLevel::new(
                EnvFilter::builder()
                    .parse(std::env::var("RUST_LOG").unwrap_or_else(|_| "trace".to_string()))
                    .unwrap(),
                None,
            )),
            site_explorer_enabled: runtime_config.site_explorer.enabled.clone(),
            create_machines: runtime_config.site_explorer.create_machines.clone(),
            bmc_proxy: runtime_config.site_explorer.bmc_proxy.clone(),
            tracing_enabled: Arc::new(runtime_config.tracing.enabled.into()),
            log_stream: Default::default(),
        };

        let nmxc_client_pool = self
            .nmxc_client_pool
            .unwrap_or_else(|| Arc::new(NmxcSimClient::default()));

        Api {
            instrumentation: self.instrumentation,
            dpf_sdk: self.dpf_sdk,
            runtime_config,
            credential_manager,
            certificate_provider,
            database_connection: self.db_pool,
            // Tests use the one sim as both the general and the direct pool.
            redfish_pool: redfish_pool.pool(),
            direct_redfish_pool: redfish_pool,
            driver_connector: None,
            bmc_proxy_passthrough: None,
            eth_data,
            common_pools: self.common_pools,
            resource_pool_registry: self.resource_pool_registry,
            resource_pool_monitor,
            ib_fabric_manager,
            dynamic_settings,
            bmc_client,
            endpoint_exploration_service,
            dpu_health_log_limiter,
            scout_stream_registry,
            rms_client: self.rms_client,
            nmxc_client_pool,
            work_lock_manager_handle: self.work_lock_manager,
            machine_state_handler_enqueuer,
            metric_emitter,
            component_manager: self.component_manager.map(|cm| (*cm).clone()),
            firmware_object_fetcher: self
                .firmware_object_fetcher
                .unwrap_or_else(|| Arc::new(reqwest::Client::new())),
            bmc_session_manager,
            bms_client: std::sync::OnceLock::new(),
            secrets_context: self.secrets_context,
            node_jwt_validator: None,
            console_log_source: self
                .console_log_source
                .unwrap_or_else(|| Arc::new(crate::console_logs::UnavailableSource)),
            cancel_token: CancellationToken::new(),
        }
    }
}

/// Builds a periodic Site Explorer with mock inventory and real credential reconciliation.
pub struct TestSiteExplorerBuilder<'a> {
    api: &'a Api,
    meter: Meter,
    config: SiteExplorerConfig,
    credential_reader: Arc<dyn CredentialReader>,
    dpf_recovery: Option<(Arc<RedfishSim>, Box<DpfBmcRecoveryDrainCheck>)>,
}

impl<'a> TestSiteExplorerBuilder<'a> {
    pub fn new(api: &'a Api, meter: Meter, config: SiteExplorerConfig) -> Self {
        Self {
            api,
            meter,
            config,
            credential_reader: MockBmcRootReader::initialized(),
            dpf_recovery: None,
        }
    }

    /// Inventory tests assume initialized BMCs. Use the API's store to observe credential writes.
    pub fn with_credential_reader(mut self, reader: Arc<dyn CredentialReader>) -> Self {
        self.credential_reader = reader;
        self
    }

    pub fn with_dpf_recovery(
        mut self,
        sim: Arc<RedfishSim>,
        check: Box<DpfBmcRecoveryDrainCheck>,
    ) -> Self {
        self.dpf_recovery = Some((sim, check));
        self
    }

    pub fn build(self) -> TestSiteExplorer {
        let api = self.api;
        let endpoint_explorer = Arc::new(MockEndpointExplorer::default());
        let service = Arc::new(EndpointExplorationService::new(
            api.database_connection.clone(),
            endpoint_explorer.clone(),
            self.credential_reader,
            Arc::new(api.runtime_config.get_firmware_config()),
        ));
        let mut explorer = SiteExplorer::new(
            api.database_connection.clone(),
            self.config,
            self.meter,
            service,
            api.test_bmc_credential_reconciler(),
            endpoint_explorer.clone(),
            Default::default(),
            api.common_pools().clone(),
            api.work_lock_manager_handle(),
            api.runtime_config.rack_profiles.clone(),
            None,
            api.credential_manager().clone(),
            false,
            api.instrumentation().clone(),
        );
        if let Some((sim, check)) = self.dpf_recovery {
            explorer = explorer.with_dpf_recovery(api.test_bmc_client(sim.into()), check);
        }
        TestSiteExplorer::new(explorer, endpoint_explorer)
    }
}
