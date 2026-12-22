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
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use bmc_backend::BmcConnector;
use bmc_runtime::{DriverConnector, DriverPools};
use carbide_dpa::DpaInfo;
use carbide_dpa_manager::DpaMonitor;
use carbide_dpf::repository::DpuServiceInterfaceRepository;
use carbide_dpf::{DpfInterceptBridging, DpuDeploymentType, ServiceVpcSlots};
use carbide_extension_service_controller::context::{
    ExtensionServiceStateHandlerServices, ServiceVpcRegistrationConfig,
};
use carbide_extension_service_controller::handler::ExtensionServiceStateHandler;
use carbide_extension_service_controller::io::ExtensionServiceStateControllerIO;
use carbide_firmware::{FirmwareArtifactCache, FirmwareDownloader};
use carbide_health_metrics::PerObjectMetricsRegistry;
use carbide_ib_fabric::IbFabricMonitor;
use carbide_ib_fabric::ib::{self, IBFabricManager};
use carbide_ib_partition_controller::context::IBPartitionStateHandlerServices;
use carbide_ib_partition_controller::handler::IBPartitionStateHandler;
use carbide_ib_partition_controller::io::IBPartitionStateControllerIO;
use carbide_ipmi::IPMITool;
use carbide_machine_controller::config::FirmwareGlobal;
use carbide_machine_controller::context::MachineStateHandlerServices;
use carbide_machine_controller::dpf::{
    CarbideBmcPasswordProvider, CarbideDPFLabeler, DpfOperations, DpfSdkOps,
};
use carbide_machine_controller::handler::MachineStateHandlerBuilder;
use carbide_machine_controller::io::MachineStateControllerIO;
use carbide_machine_controller::per_object::MachinePerObjectInfo;
use carbide_network_segment_controller::context::NetworkSegmentStateHandlerServices;
use carbide_network_segment_controller::handler::NetworkSegmentStateHandler;
use carbide_network_segment_controller::io::NetworkSegmentStateControllerIO;
use carbide_nvlink_domain_controller::{
    NvLinkDomainStateControllerIO, NvLinkDomainStateHandler, NvLinkDomainStateHandlerServices,
};
use carbide_nvlink_manager::{NvLinkManager, NvLinkManagerArgs};
use carbide_power_shelf_controller::context::PowerShelfStateHandlerServices;
use carbide_power_shelf_controller::handler::PowerShelfStateHandler;
use carbide_power_shelf_controller::io::PowerShelfStateControllerIO;
use carbide_preingestion_manager::{PreingestionManager, SwitchFirmwareDependencies};
use carbide_rack::bms_client::BmsDsxExchangeHandle;
use carbide_rack_controller::config::RackConfig;
use carbide_rack_controller::context::RackStateHandlerServices;
use carbide_rack_controller::firmware_object::FirmwareObjectFetcher;
use carbide_rack_controller::handler::RackStateHandler;
use carbide_rack_controller::io::RackStateControllerIO;
use carbide_redfish::libredfish::{DirectRedfishPool, RedfishClientPool};
use carbide_redfish::nv_redfish::NvRedfishClientPool;
use carbide_resource_pool::PoolDefinitionSource;
use carbide_resource_pool::provider::ResourcePoolProvider;
use carbide_resource_pool::value::wire_domain;
use carbide_secrets::credentials::{CredentialManager, CredentialReader};
use carbide_site_explorer::dpu_loopback::update_dpu_loopback_ips_v6;
use carbide_site_explorer::{AuthenticatedBmcClient, EndpointExplorationService, SiteExplorer};
use carbide_spdm_controller::context::SpdmStateHandlerServices;
use carbide_spdm_controller::handler::SpdmAttestationStateHandler;
use carbide_spdm_controller::io::SpdmStateControllerIO;
use carbide_switch_controller::context::SwitchStateHandlerServices;
use carbide_switch_controller::handler::SwitchStateHandler;
use carbide_switch_controller::io::SwitchStateControllerIO;
use carbide_utils::HostPortPair;
use carbide_vpc_prefix_controller::context::VpcPrefixStateHandlerServices;
use carbide_vpc_prefix_controller::handler::VpcPrefixStateHandler;
use carbide_vpc_prefix_controller::io::VpcPrefixStateControllerIO;
use db::TransactionVending as _;
use db::db_read::PgPoolReader;
use db::resource_pool::DefineResourcePoolError;
use eyre::WrapErr;
use futures_util::TryFutureExt;
use itertools::Itertools;
use librms::RackManagerClientPool;
use model::attestation::spdm::VerifierImpl;
use model::expected_machine::ExpectedMachine;
use model::ib::DEFAULT_IB_FABRIC_NAME;
use model::network_segment::NetworkDefinition;
use model::resource_pool::binding::{
    INTEGRATED_AUTHORITY_ID, ResourcePoolBackendKind, ResourcePoolBinding, ResourcePoolSelection,
    ResourcePoolValueDomain,
};
use model::resource_pool::{self, ResourcePoolConfig, ResourcePoolDef, ValueType};
use model::route_server::RouteServerSourceType;
use model::vpc::VpcDefinition;
use opentelemetry::metrics::Meter;
use sqlx::PgPool;
use state_controller::controller::{Enqueuer, StateController};
use state_controller::per_object::{PerObjectStateMetrics, PerObjectStateRecorder};
use state_controller::state_change_emitter::StateChangeEmitterBuilder;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::api::Api;
use crate::api::metrics::ApiMetricsEmitter;
use crate::bootstrap::{RuntimeInputs, RuntimePrelude};
use crate::cfg::file::{
    BmcBackend, CarbideConfig, DpfDeploymentConfig, DpfExtraService, InitialObjectsConfig,
    ListenMode, VmaasConfig,
};
use crate::cfg::load::all_configuration_files;
use crate::cfg::resource_pool::ResourcePoolBackendConfig;
use crate::dpa::handler::start_svpc_handler;
use crate::dpu_service_sync_metrics::DpuServiceSyncHoldMonitor;
use crate::handlers::machine_validation::apply_config_on_startup;
use crate::listener::ApiListenMode;
use crate::logging::log_limiter::LogLimiter;
use crate::logging::service_health_metrics::{
    ServiceHealthContext, start_export_service_health_metrics,
};
use crate::machine_update_manager::MachineUpdateManager;
use crate::measured_boot::metrics_collector::MeasuredBootMetricsCollector;
use crate::mqtt_state_change_hook::attestation::{
    AttestationPublisher, AttestationPublisherParams, MAX_PACKET_SIZE,
};
use crate::mqtt_state_change_hook::hook::MqttStateChangeHook;
use crate::mqtt_state_change_hook::republisher::{
    ManagedHostStateRepublisher, ManagedHostStateRepublisherParams,
};
use crate::scout_stream::ConnectionRegistry;
use crate::{CarbideError, attestation, db_init, ethernet_virtualization, listener};

fn create_ipmi_tool(
    credential_reader: Arc<dyn CredentialReader>,
    carbide_config: &CarbideConfig,
    bmc_proxy: Arc<ArcSwap<Option<HostPortPair>>>,
    instrumentation: carbide_instrument::Instrumentation,
) -> Arc<dyn IPMITool> {
    match carbide_config.dpu_ipmi_tool_impl.as_deref() {
        Some("test") => {
            tracing::info!("Disabling ipmitool");
            carbide_ipmi::test_support()
        }
        Some("bmc-mock") => {
            tracing::info!("Using HTTP IPMI transport via bmc_proxy");
            carbide_ipmi::bmc_mock(bmc_proxy, credential_reader, instrumentation)
        }
        _ => {
            tracing::info!("Using lanplus IPMI transport (/usr/bin/ipmitool)");
            carbide_ipmi::tool(
                credential_reader,
                carbide_config.dpu_ipmi_reboot_attempts,
                instrumentation,
            )
        }
    }
}

/// The Redfish pools `[bmc_proxy]` selects, built together so site-explorer's
/// proxied handle is the general pool itself and can never be the direct
/// pool by a call-site mistake.
struct BmcProxyPools {
    /// The pool for ordinary BMC traffic: nico-bmc-proxy when `[bmc_proxy]`
    /// is enabled, otherwise the direct pool itself. Work with explicit
    /// credentials never uses this handle -- that is what the
    /// [`DirectRedfishPool`] is for.
    general: Arc<dyn RedfishClientPool>,
    /// The pools the driver connector uses: ordinary traffic routed like
    /// `general`, and the direct pool for explicit credentials.
    drivers: DriverPools,
    /// The pools site-explorer uses for established-endpoint traffic via
    /// nico-bmc-proxy. `None` (section absent or disabled) leaves every
    /// site-explorer operation on the direct pools, unchanged.
    site_explorer: Option<carbide_site_explorer::ProxiedPools>,
}

fn create_bmc_proxy_pools(
    carbide_config: &CarbideConfig,
    credential_manager: Arc<dyn CredentialManager>,
    direct_pool: &Arc<dyn RedfishClientPool>,
    direct_nv_redfish_pool: &Arc<NvRedfishClientPool>,
    instrumentation: carbide_instrument::Instrumentation,
) -> eyre::Result<BmcProxyPools> {
    let Some(proxy_config) = enabled_bmc_proxy_config(carbide_config) else {
        return Ok(BmcProxyPools {
            general: direct_pool.clone(),
            drivers: DriverPools {
                routed: direct_nv_redfish_pool.clone(),
                direct: direct_nv_redfish_pool.clone(),
            },
            site_explorer: None,
        });
    };
    let proxy = proxy_config
        .proxy_target()
        .map_err(|err| eyre::eyre!(err))?;
    let proxied: Arc<dyn RedfishClientPool> = Arc::new(crate::bmc_proxy::ProxiedRedfishPool::new(
        proxy_config,
        credential_manager,
        instrumentation,
    )?);
    let proxied_nv_redfish = carbide_redfish::nv_redfish::new_proxied_pool(
        proxy,
        proxy_config.client_cert.as_str(),
        proxy_config.client_key.as_str(),
        proxy_config.root_ca.as_str(),
    );
    Ok(BmcProxyPools {
        general: proxied.clone(),
        drivers: DriverPools {
            routed: proxied_nv_redfish.clone(),
            direct: direct_nv_redfish_pool.clone(),
        },
        site_explorer: Some(carbide_site_explorer::ProxiedPools {
            redfish: proxied,
            nv_redfish: proxied_nv_redfish,
        }),
    })
}

/// The connector services' moved BMC operations run through, or `None` while
/// the site keeps them on libredfish.
fn create_driver_connector(
    carbide_config: &CarbideConfig,
    pools: DriverPools,
    credential_manager: Arc<dyn CredentialManager>,
    ipmi_tool: Arc<dyn IPMITool>,
    instrumentation: carbide_instrument::Instrumentation,
) -> eyre::Result<Option<Arc<DriverConnector>>> {
    Ok(match carbide_config.bmc_backend {
        BmcBackend::Libredfish => None,
        BmcBackend::Drivers => Some(Arc::new(DriverConnector::new(
            pools,
            credential_manager,
            "nico-api",
            carbide_config.driver_rules()?,
            ipmi_tool,
            instrumentation,
        )?)),
    })
}

fn enabled_bmc_proxy_config(
    carbide_config: &CarbideConfig,
) -> Option<&crate::cfg::file::BmcProxyConfig> {
    carbide_config
        .bmc_proxy
        .as_ref()
        .filter(|proxy_config| proxy_config.enabled)
}

fn create_redfish_pool(
    carbide_config: &CarbideConfig,
    credential_manager: Arc<dyn CredentialManager>,
    instrumentation: carbide_instrument::Instrumentation,
) -> eyre::Result<(Arc<dyn RedfishClientPool>, DirectRedfishPool)> {
    let pool = libredfish::RedfishClientPool::builder()
        .danger_accept_invalid_certs()
        .build()
        .wrap_err("failed to build the libredfish client pool")?;

    // Support deprecated configuration for site_explorer.override_target_ip and
    // override_target_port. Configuration should migrate to site_explorer.bmc_proxy.
    match (
        &carbide_config.site_explorer.override_target_ip,
        carbide_config.site_explorer.override_target_port,
        carbide_config.site_explorer.bmc_proxy.load().as_ref(),
    ) {
        (Some(_), _, Some(_)) => tracing::warn!(
            "Ignoring deprecated config site_explorer.override_target_ip, since site_explorer.bmc_proxy is also set. Please delete override_target_ip from site_explorer config."
        ),
        (Some(ip), port, None) => {
            tracing::warn!(
                "Deprecated site_explorer.override_target_ip in carbide config. Setting site_explorer.bmc_proxy instead. Please migrate configuration."
            );
            let proxy = port.map_or_else(
                || HostPortPair::HostOnly(ip.to_string()),
                |port| HostPortPair::HostAndPort(ip.to_string(), port),
            );
            carbide_config
                .site_explorer
                .bmc_proxy
                .store(Arc::new(Some(proxy)));
        }
        (None, Some(port), None) => {
            tracing::warn!(
                "Deprecated site_explorer.override_target_port in carbide config. Setting site_explorer.bmc_proxy instead. Please migrate configuration."
            );
            carbide_config
                .site_explorer
                .bmc_proxy
                .store(Arc::new(Some(HostPortPair::PortOnly(port))));
        }
        (None, Some(_), Some(_)) => tracing::warn!(
            "Ignoring deprecated config site_explorer.override_target_port, since site_explorer.bmc_proxy is also set. Please delete override_target_port from site_explorer config."
        ),
        (None, None, _) => {} // leave bmc_proxy untouched
    }

    Ok(carbide_redfish::libredfish::new_pool_with_direct(
        credential_manager,
        pool,
        carbide_config.site_explorer.bmc_proxy.clone(),
        instrumentation,
    ))
}

/// Enter api-core's private service runtime with fully prepared resources.
///
/// `admin_ui_routes_builder` is how the admin web UI's pages (everything under
/// `/admin`) get plugged in, particularly via `Box::new(carbide_api_web::routes)`.
/// It's passed in rather than called directly to avoid a dependency cycle — see
/// [`AdminUiRoutesBuilder`] for why.
///
/// The admin UI is only mounted if the `enable_admin_ui` config flag is true (the default).
///
/// Returns the effective API listener address after startup completes.
#[tracing::instrument(skip_all)]
pub async fn start_runtime(runtime_inputs: RuntimeInputs<'_>) -> eyre::Result<SocketAddr> {
    // Destructure inputs
    let RuntimeInputs {
        carbide_config,
        initial_objects,
        meter,
        instrumentation,
        per_object_metrics,
        join_set,
        runtime_prelude: RuntimePrelude { dynamic_settings },
        credential_manager,
        certificate_provider,
        db_pool,
        work_lock_manager_handle,
        secrets_context,
        admin_ui_routes_builder,
        cancel_token,
    } = runtime_inputs;

    // Seed data is the initial networks, VPCs, and resource pools defined in
    // `initial_objects_file` or the older sections in the main API config.
    // Check pool selectors and merge their definitions before opening clients
    // or writing to the database. Authoritative instances also merge networks
    // and VPCs here, then create them once the API has its required pools.
    let pool_config = resolve_resource_pool_config(&carbide_config, initial_objects.as_ref())?;
    let seed_data = if carbide_config.listen_only {
        tracing::info!("Not populating initial seed data in database, as listen_only=true");
        None
    } else {
        Some(SeedData::resolve(
            &carbide_config,
            initial_objects.as_ref(),
            pool_config.definitions,
        )?)
    };

    let (shared_redfish_pool, direct_redfish_pool) = create_redfish_pool(
        &carbide_config,
        credential_manager.clone(),
        instrumentation.clone(),
    )?;
    // Ordinary BMC traffic goes through nico-bmc-proxy when configured,
    // including site-explorer's established-endpoint traffic.
    // Credential-lifecycle work (credential setup, session minting, rotation)
    // stays on the direct ops handle, which authenticates to BMCs itself.
    let shared_nv_redfish_pool =
        carbide_redfish::nv_redfish::new_pool(carbide_config.site_explorer.bmc_proxy.clone());
    let BmcProxyPools {
        general: general_redfish_pool,
        drivers: driver_pools,
        site_explorer: site_explorer_proxied_pools,
    } = create_bmc_proxy_pools(
        &carbide_config,
        credential_manager.clone(),
        &shared_redfish_pool,
        &shared_nv_redfish_pool,
        instrumentation.clone(),
    )?;

    let ipmi_tool = create_ipmi_tool(
        credential_manager.clone(),
        &carbide_config,
        dynamic_settings.bmc_proxy.clone(),
        instrumentation.clone(),
    );

    let driver_connector = create_driver_connector(
        &carbide_config,
        driver_pools,
        credential_manager.clone(),
        ipmi_tool.clone(),
        instrumentation.clone(),
    )?;

    let (rms_client, site_explorer_machine_info_provider, switch_system_image_rms_api) =
        match carbide_config.rms.api_url.clone() {
            Some(url) if !url.is_empty() => {
                let mut rms_client_config = librms::client_config::RmsClientConfig::new(
                    carbide_config.rms.root_ca_path.clone(),
                    carbide_config.rms.client_cert.clone(),
                    carbide_config.rms.client_key.clone(),
                    carbide_config.rms.enforce_tls,
                );
                let audit_log_filter = dynamic_settings.log_filter.clone();
                rms_observability::configure(
                    &mut rms_client_config,
                    Some(dynamic_settings.tracing_enabled.clone()),
                    Some(Arc::new(move || {
                        audit_log_filter
                            .enables(rms_observability::AUDIT_TARGET, &tracing::Level::DEBUG)
                    })),
                );
                let rms_api_config = librms::client::RmsApiConfig::new(&url, &rms_client_config);
                let rms_client_pool = librms::RmsClientPool::new(&rms_api_config);
                let shared_rms_client = rms_client_pool.create_client().await;
                let site_explorer_rms_api_config =
                    rms_api_config.with_retry_config(librms::client::RetryConfig {
                        retries: 0,
                        interval: Duration::ZERO,
                    });
                let site_explorer_rms_client =
                    librms::RmsClientPool::new(&site_explorer_rms_api_config)
                        .create_client()
                        .await;

                let site_explorer_machine_info_provider = Arc::new(
                    component_manager::rms::rms_machine_info_provider(site_explorer_rms_client),
                )
                    as Arc<dyn component_manager::MachineInfoProvider>;

                let switch_system_image_rms_api =
                    Arc::new(librms::RackManagerApi::new(&rms_api_config));

                (
                    Some(shared_rms_client),
                    Some(site_explorer_machine_info_provider),
                    Some(switch_system_image_rms_api),
                )
            }
            _ => (None, None, None),
        };
    let ib_config = carbide_config.ib_config.clone().unwrap_or_default();
    let fabric_manager_type = match ib_config.enabled {
        true => ib::IBFabricManagerType::Rest,
        false => ib::IBFabricManagerType::Disable,
    };

    let ib_fabric_ids = match ib_config.enabled {
        false => HashSet::new(),
        true => carbide_config.ib_fabrics.keys().cloned().collect(),
    };

    let pool_definition_source = if carbide_config.listen_only {
        PoolDefinitionSource::ListenOnly
    } else {
        PoolDefinitionSource::SeedConfiguration
    };
    let fabric_definitions = if ib_config.enabled {
        crate::resource_pool::ib_fabric_pool_definitions(&carbide_config.ib_fabrics)
    } else {
        HashMap::new()
    };
    // Resolve provider connections before opening the Core binding transaction.
    let (mut resource_pool_monitor, selections) = cancel_token
        .run_until_cancelled(async {
            let bindings = db::resource_pool::binding::all(&db_pool).await?;
            let clients =
                crate::resource_pool::configured_providers(&carbide_config.resource_pool_backends)?;
            let selections = resolve_pool_authorities(
                pool_config.selections,
                &clients,
                &bindings,
                &db_pool,
                seed_data.as_ref(),
                &fabric_definitions,
            )
            .await?;
            let monitor = crate::resource_pool::ResourcePoolMonitor::prepare(
                db_pool.clone(),
                &carbide_config.resource_pool_backends,
                &selections,
                pool_definition_source,
                &bindings,
                clients,
            )
            .await?;
            if let Some(seed_data) = seed_data.as_ref() {
                monitor
                    .preflight_new(
                        &selections,
                        &seed_data.initial_pools,
                        &fabric_definitions,
                        &bindings,
                    )
                    .await?;
            }
            Ok::<_, eyre::Report>((monitor, selections))
        })
        .await
        .ok_or_else(|| eyre::eyre!("resource pool preparation cancelled"))??;
    let mut txn = db_pool.txn_begin().await?;
    let registry = resource_pool_monitor
        .resolve_registry(
            pool_definition_source,
            &mut txn,
            &selections,
            &work_lock_manager_handle,
            &instrumentation,
        )
        .await?;
    // Ordinary seed definitions keep their stored values when TOML ranges or
    // types change. PKey initialization adds configured integer ranges later,
    // so it must not reuse a pool that already contains IP addresses.
    for fabric_id in &ib_fabric_ids {
        let name = resource_pool::common::ib_pkey_pool_name(fabric_id);
        if let Some(pool) = registry.get(&name) {
            eyre::ensure!(
                pool.binding.value_domain == ResourcePoolValueDomain::Integer,
                "PKey pool `{name}` requires integer values, but its stored value domain is {}",
                pool.binding.value_domain,
            );
        }
    }
    if let Some(seed_data) = seed_data.as_ref() {
        // Pool inventory is the set of values, such as VNIs or IP addresses,
        // that NICo can allocate. Seed new pools here, preserving existing
        // inventory when its configured ranges change. `create_common_pools`
        // below requires free values for mandatory Integrated or unbound pools,
        // and accepted definitions for remote pools, before it builds the handles
        // used by the API and controllers. Route servers and site prefixes also
        // need to reflect the config before the API starts serving requests.
        db::resource_pool::reconcile_pool_defs(
            &mut txn,
            &seed_data.initial_pools,
            &instrumentation,
        )
        .await?;
        // We'll always update whatever route servers are in the config
        // to the database, and then leverage the enable_route_servers
        // flag where needed to determine if we actually want to use
        // them (like in api/src/handlers/dpu.rs). This allows us
        // to decouple the configuration from the feature, and control
        // the feature separately (it can get confusing -- and potentially
        // buggy -- otherwise).
        //
        // These are of course set with RouteServerSourceType::ConfigFile.
        db::route_servers::replace(
            &mut txn,
            &carbide_config.route_servers,
            RouteServerSourceType::ConfigFile,
        )
        .await?;

        db::site_prefix::reconcile_configured(&mut txn, &carbide_config.site_fabric_prefixes)
            .await?;

        // Older `VpcPrefix` records may have no `site_prefix_id`. Match each
        // to its containing operator-managed site prefix where possible,
        // rejecting ambiguous matches. If site prefixes are configured,
        // every VPC prefix must have a match before startup can continue.
        // A site prefix removed from the config stays in `Deleting` until
        // its VPC prefixes are gone, so check the database even
        // when no site prefixes remain in the config.
        if db::site_prefix::operator_managed_prefixes_exist(&mut txn).await? {
            let lineage =
                db::site_prefix::backfill_vpc_prefix_site_prefix_lineage(&mut txn).await?;
            let require_parent_for_every_vpc_prefix =
                !carbide_config.site_fabric_prefixes.is_empty();
            let blocking_missing_vpc_prefix_ids = if require_parent_for_every_vpc_prefix {
                lineage.missing_vpc_prefix_ids.as_slice()
            } else {
                &[]
            };
            eyre::ensure!(
                lineage.is_safe_for_startup(require_parent_for_every_vpc_prefix),
                "VpcPrefix SitePrefix lineage preflight failed: missing VpcPrefix IDs: {:?}; ambiguous VpcPrefixes: {:?}",
                blocking_missing_vpc_prefix_ids,
                lineage.ambiguous,
            );
        }
    }
    txn.commit().await?;

    resource_pool_monitor
        .register_pools(
            &registry,
            pool_definition_source,
            &fabric_definitions,
            &cancel_token,
        )
        .await?;

    if !carbide_config.listen_only {
        // Idempotently seed the dedicated site-wide lockdown IKM (v0) from the
        // site-wide BMC root, so existing sites converge onto the decoupled
        // lockdown key without operator action. No-op once seeded; if the BMC
        // root is not yet configured, retry in the background until it appears.
        if !crate::dpa::lockdown::ensure_lockdown_ikm_seeded(&*credential_manager).await? {
            crate::dpa::lockdown::start_lockdown_ikm_seed_retry(
                join_set,
                credential_manager.clone(),
                cancel_token.clone(),
            )?;
        }

        // Initial credential-rotation bookkeeping is backfilled by the
        // `*_credential_rotation_backfill` data migration (see its header for the
        // ordering invariants), not seeded here.
    };

    let (firmware_downloader, firmware_artifact_cache) = create_firmware_delivery(
        &carbide_config.firmware_global,
        cancel_token.clone(),
        join_set,
        instrumentation.clone(),
    )?;

    // A listen-only replica trusts another instance to reconcile configuration,
    // but it must reject every unassigned row that the corresponding
    // authoritative startup would require to be repaired.
    if carbide_config.listen_only {
        let unassigned = if carbide_config.site_fabric_prefixes.is_empty() {
            db::site_prefix::find_unassigned_vpc_prefix_ids_with_operator_parent_candidates(
                &db_pool,
            )
            .await?
        } else {
            db::site_prefix::find_unassigned_vpc_prefix_site_prefix_ids(&db_pool).await?
        };
        eyre::ensure!(
            unassigned.is_empty(),
            "VpcPrefix SitePrefix lineage preflight failed: unassigned VpcPrefix IDs: {:?}",
            unassigned,
        );
    }

    let common_pools = db::resource_pool::create_common_pools(
        &mut PgPoolReader::from(db_pool.clone()),
        ib_fabric_ids,
    )
    .await?;

    // Pass only enabled fabrics and explicitly selected auth modes into the runtime manager.
    let ib_fabric_manager_impl = ib::create_ib_fabric_manager(
        credential_manager.clone(),
        ib::IBFabricManagerConfig {
            endpoints: if ib_config.enabled {
                carbide_config
                    .ib_fabrics
                    .iter()
                    .map(|(fabric_id, fabric_definition)| {
                        (fabric_id.clone(), fabric_definition.endpoints.clone())
                    })
                    .collect()
            } else {
                Default::default()
            },
            auth_modes: if ib_config.enabled {
                carbide_config
                    .ib_fabrics
                    .iter()
                    .filter_map(|(fabric_id, fabric_definition)| {
                        fabric_definition.auth.map(|auth| (fabric_id.clone(), auth))
                    })
                    .collect()
            } else {
                Default::default()
            },
            request_timeouts: if ib_config.enabled {
                carbide_config
                    .ib_fabrics
                    .iter()
                    .map(|(fabric_id, fabric_definition)| {
                        (fabric_id.clone(), fabric_definition.request_timeout)
                    })
                    .collect()
            } else {
                Default::default()
            },
            allow_insecure_fabric_configuration: ib_config.allow_insecure,
            manager_type: fabric_manager_type,
            max_partition_per_tenant: ib_config.max_partition_per_tenant,
            mtu: ib_config.mtu,
            rate_limit: ib_config.rate_limit,
            service_level: ib_config.service_level,
            fabric_manager_run_interval: ib_config.fabric_monitor_run_interval,
        },
    )?;

    let ib_fabric_manager: Arc<dyn IBFabricManager> = Arc::new(ib_fabric_manager_impl);

    let site_fabric_prefixes = ethernet_virtualization::SiteFabricPrefixList::from_ipnetwork_vec(
        carbide_config.site_fabric_prefixes.clone(),
    );

    let eth_data = ethernet_virtualization::EthVirtData {
        asn: carbide_config.asn,
        dhcp_servers: carbide_config.dhcp_servers.clone(),
        deny_prefixes: carbide_config.deny_prefixes.clone(),
        site_fabric_prefixes,
    };

    let listen_mode = match &carbide_config.listen_mode {
        ListenMode::Tls => {
            let tls_ref = carbide_config.tls.as_ref().expect("Missing tls config");

            let tls_config = Arc::new(listener::ApiTlsConfig {
                identity_pemfile_path: tls_ref.identity_pemfile_path.clone(),
                identity_keyfile_path: tls_ref.identity_keyfile_path.clone(),
                root_cafile_path: tls_ref.root_cafile_path.clone(),
                admin_root_cafile_path: tls_ref.admin_root_cafile_path.clone(),
            });

            ApiListenMode::Tls(tls_config)
        }
        ListenMode::PlaintextHttp1 => ApiListenMode::PlaintextHttp1,
        ListenMode::PlaintextHttp2 => ApiListenMode::PlaintextHttp2,
    };

    let bmc_session_store: Arc<dyn crate::credentials::BmcSessionStore> =
        Arc::new(crate::credentials::PgBmcSessionStore::new(db_pool.clone()));
    let bmc_session_manager = Arc::new(crate::credentials::BmcSessionManager::new(
        shared_nv_redfish_pool.clone(),
        credential_manager.clone(),
        bmc_session_store,
        carbide_config.bmc_session_lockout_threshold,
        carbide_config.allow_bmc_basic_auth_fallback,
        carbide_config.bmc_max_sessions_per_caller,
        instrumentation.clone(),
    ));

    let bmc_client = Arc::new(
        AuthenticatedBmcClient::new(
            direct_redfish_pool.clone(),
            shared_nv_redfish_pool,
            // Established-endpoint traffic goes through nico-bmc-proxy when
            // enabled; credential setup stays on the direct handle above.
            site_explorer_proxied_pools,
            ipmi_tool.clone(),
            credential_manager.clone(),
        )
        .with_driver_connector(driver_connector.clone()),
    );
    let bmc_explorer =
        carbide_site_explorer::new_bmc_explorer(bmc_client.clone(), &carbide_config.site_explorer);
    let endpoint_exploration_service = Arc::new(EndpointExplorationService::new(
        db_pool.clone(),
        bmc_explorer,
        Arc::new(carbide_config.get_firmware_config()),
    ));

    let nvlink_config = carbide_config.nvlink_config.clone().unwrap_or_default();

    let mut nmxc_builder = libnmxc::NmxcClientPool::builder();
    if let Some(tls) = nvlink_config
        .nmx_c_tls_config()
        .wrap_err("invalid nvlink_config")?
    {
        nmxc_builder = nmxc_builder.tls(tls);
    }
    let nmxc_client_pool = nmxc_builder
        .build()
        .map_err(|e| eyre::eyre!("failed to build NMX-C client pool: {e}"))?;
    let shared_nmxc_pool: Arc<dyn libnmxc::NmxcPool> = Arc::new(nmxc_client_pool);

    // Node-auth (Scout / DPU-agent bearer JWT, #355) preflight. Run before any
    // DPF resource creation below, so a misconfiguration (the
    // enabled=false + mtls_enabled=false lockout, bearer-over-plaintext, or an
    // unreadable trust anchor) fails startup before it mutates cluster state.
    // Validate unconditionally; when explicitly enabled, missing prerequisites
    // fail rather than silently degrading.
    carbide_config.node_auth.validate()?;
    carbide_config
        .machine_validation_config
        .validate()
        .map_err(|error| eyre::eyre!("machine_validation_config.{error}"))?;
    let node_jwt_validator = if carbide_config.node_auth.enabled {
        // Bearer tokens must never be accepted over plaintext, and the
        // validator trusts the same roots the TLS listener uses for client
        // certificates — so a TLS listener is required on both counts.
        if !matches!(carbide_config.listen_mode, ListenMode::Tls) {
            return Err(eyre::eyre!(
                "[node_auth] is enabled but listen_mode is not \"tls\"; bearer tokens must not be accepted over plaintext"
            ));
        }
        let tls_ref = carbide_config
            .tls
            .as_ref()
            .ok_or_else(|| eyre::eyre!("[node_auth] is enabled but [tls] is unset"))?;
        Some(Arc::new(
            crate::node_auth::NodeJwtValidator::from_root_ca_file(
                &tls_ref.root_cafile_path,
                &carbide_config.node_auth,
            )?,
        ))
    } else {
        None
    };

    // Shutdown may interrupt one-way Kubernetes migration safely because each startup rediscovers
    // remaining old resources and server-side applies the complete desired state.
    let dpf_sdk = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            return Err(eyre::eyre!("DPF initialization canceled during shutdown"));
        }
        result = initialize_dpf_sdk(
            &carbide_config,
            crate::dpf_services::COMPILE_TIME_HELM_VERSION,
            initialize_dpf_resources(
                &carbide_config,
                credential_manager.clone(),
                db_pool.clone(),
                join_set,
            ),
        ) => result?,
    };

    let component_manager = if let Some(cd_config) = &carbide_config.component_manager {
        match component_manager::component_manager::build_component_manager(
            cd_config,
            carbide_config.rack_profiles.clone(),
            rms_client.clone(),
            switch_system_image_rms_api.clone().map(|client| {
                client as Arc<dyn component_manager::rms::RmsSwitchSystemImageStatusApi>
            }),
            Some(db_pool.clone()),
            // The core compute-tray backend authenticates with explicit
            // per-endpoint credentials (RedfishAuth::Direct), which the
            // proxied pool rejects by design -- keep it on the direct pool
            // until it moves to credential-key auth.
            Some(shared_redfish_pool.clone()),
            driver_connector.clone(),
            instrumentation.clone(),
        )
        .await
        {
            Ok(cm) => {
                tracing::info!(
                    nv_switch_backend = cm.nv_switch.name(),
                    power_shelf_backend = cm.power_shelf.name(),
                    compute_tray_backend = cm.compute_tray.name(),
                    "Component manager configured",
                );
                Some(cm)
            }
            Err(e) => {
                // The nv-switch, power-shelf, and compute-tray backends are
                // currently required fields, so they are initialized all-or-
                // nothing: if any one backend fails to build (for example,
                // compute_tray_backend defaults to 'rms' but no RMS client is
                // configured), the other two are discarded as well and the
                // entire component manager is left uninitialized. All component
                // manager RPCs (switch, power-shelf, and compute-tray) will be
                // unavailable until the [component_manager] config is fixed.
                // TODO: make the three backends individually optional so a bad
                // config for one backend does not disable the others.
                tracing::error!(
                    error = %e,
                    "Component manager NOT initialized; failed to build one of the nv-switch / power-shelf / compute-tray backends",
                );
                None
            }
        }
    } else {
        tracing::info!(
            "No [component_manager] config found; component manager RPCs will be unavailable"
        );
        None
    };

    let console_log_source = crate::console_logs::build_source(
        carbide_config.ssh_console_url.as_ref(),
        carbide_config.tls.as_ref(),
        join_set,
        cancel_token.clone(),
    )
    .await?;

    let default_redirect_policy = reqwest::redirect::Policy::default();

    let firmware_object_fetcher: Arc<dyn FirmwareObjectFetcher> = Arc::new(
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                let initial_origin = attempt.previous().first().map(reqwest::Url::origin);

                if initial_origin == Some(attempt.url().origin()) {
                    default_redirect_policy.redirect(attempt)
                } else {
                    attempt.error("firmware-object redirect changed the configured origin")
                }
            }))
            .build()
            .wrap_err("failed to build the firmware-object HTTP client")?,
    );

    let bmc_proxy_passthrough = enabled_bmc_proxy_config(&carbide_config)
        .map(|config| crate::bmc_proxy::PassthroughClient::new(config, instrumentation.clone()))
        .transpose()?
        .map(Arc::new);
    let api_service = Arc::new(Api {
        instrumentation,
        certificate_provider,
        common_pools,
        resource_pool_registry: registry,
        resource_pool_monitor,
        credential_manager,
        node_jwt_validator,
        database_connection: db_pool.clone(),
        dpu_health_log_limiter: LogLimiter::default(),
        dynamic_settings,
        bmc_client: bmc_client.clone(),
        endpoint_exploration_service: endpoint_exploration_service.clone(),
        eth_data,
        ib_fabric_manager,
        redfish_pool: general_redfish_pool,
        direct_redfish_pool: direct_redfish_pool.clone(),
        driver_connector: driver_connector.clone(),
        bmc_proxy_passthrough,
        bmc_session_manager,
        runtime_config: carbide_config.clone(),
        scout_stream_registry: ConnectionRegistry::new(),
        rms_client: rms_client.clone(),
        nmxc_client_pool: shared_nmxc_pool.clone(),
        work_lock_manager_handle,
        dpf_sdk: dpf_sdk.clone(),
        machine_state_handler_enqueuer: Enqueuer::new(db_pool),
        metric_emitter: ApiMetricsEmitter::new(&meter),
        component_manager,
        firmware_object_fetcher,
        bms_client: std::sync::OnceLock::new(),
        secrets_context,
        console_log_source,
        cancel_token: cancel_token.clone(),
    });

    if carbide_config.listen_only {
        crate::handlers::tenant_prefix_overlap::validate_retained_state(&api_service).await?;
        tracing::info!("Not starting background services, as listen_only=true");
    } else {
        initialize_and_start_controllers(
            join_set,
            api_service.clone(),
            bmc_client,
            site_explorer_machine_info_provider,
            meter.clone(),
            per_object_metrics,
            ipmi_tool.clone(),
            seed_data,
            firmware_downloader,
            cancel_token.clone(),
        )
        .await?;
    };

    // Honor the `enable_admin_ui` config flag (default true): when disabled, drop
    // the admin UI routes builder so the listener serves only the gRPC API. The
    // top-level binary always supplies the builder; the decision to use it lives
    // here, next to the parsed config.
    let admin_ui_routes_builder = if carbide_config.enable_admin_ui {
        Some(admin_ui_routes_builder)
    } else {
        tracing::info!("admin web UI disabled via enable_admin_ui=false");
        None
    };

    let listen_address = listener::start(
        join_set,
        api_service,
        listen_mode,
        carbide_config.listen,
        &carbide_config.auth,
        meter,
        admin_ui_routes_builder,
        firmware_artifact_cache,
        cancel_token.clone(),
    )
    .await?;

    Ok(listen_address)
}

/// Controllers and NIC artifact serving share this configured transfer pool.
/// Cache construction leaves disk untouched until an authorized request.
fn create_firmware_delivery(
    config: &FirmwareGlobal,
    cancel_token: CancellationToken,
    join_set: &mut JoinSet<()>,
    instrumentation: carbide_instrument::Instrumentation,
) -> eyre::Result<(FirmwareDownloader, FirmwareArtifactCache)> {
    let downloader = FirmwareDownloader::with_config(config.downloads.clone(), instrumentation)?;
    let cache = FirmwareArtifactCache::new(
        config.firmware_download_cache_directory.clone(),
        config.nic_firmware_cache_capacity_bytes,
        downloader.clone(),
        cancel_token,
        join_set,
    )?;
    Ok((downloader, cache))
}

/// Normalizes and validates DPF-only intercept-bridging topology without retaining legacy map keys.
fn normalize_dpf_intercept_bridging(
    config: Option<&VmaasConfig>,
    num_of_vfs: u32,
) -> eyre::Result<Option<carbide_dpf::DpfInterceptBridging>> {
    // Only complete VMaaS absence selects static inventory; present invalid maps fail below.
    let Some(config) = config else {
        return Ok(None);
    };
    let entries = config
        .bridging
        .as_ref()
        .map(|bridging| &bridging.host_representor_intercept_bridging);
    let interfaces = entries
        .into_iter()
        .flatten()
        // Legacy keys do not affect DPF output; sorting only stabilizes which invalid entry is
        // reported first when multiple entries fail validation.
        .sorted_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(legacy_key, interface)| {
            eyre::ensure!(
                !interface.skip_create,
                "DPF intercept-bridging interface {legacy_key:?} cannot use skip_create=true"
            );
            let identity = interface.dpf_interface.ok_or_else(|| {
                eyre::eyre!(
                    "DPF intercept-bridging interface {legacy_key:?} is missing dpf_interface"
                )
            })?;
            Ok(carbide_dpf::DpfInterceptBridge::new(
                carbide_dpf::DpfInterfaceIdentity {
                    controller_id: identity.controller_id,
                    pf_id: identity.pf_id,
                    vf_id: identity.vf_id,
                },
                &interface.bridge,
                &interface.patch_port,
            ))
        })
        .collect::<eyre::Result<Vec<_>>>()?;

    // DPF-local validation owns typed identity and all rendered-name constraints.
    carbide_dpf::DpfInterceptBridging::new(interfaces, num_of_vfs)
        .map(Some)
        .map_err(|error| eyre::eyre!("invalid DPF intercept-bridging configuration: {error}"))
}

/// This function rejects setting deployment_scoped_service_interfaces
/// to false if there are scoped interfaces present.
async fn reject_unscoped_initialization_with_scoped_interfaces<R: DpuServiceInterfaceRepository>(
    repo: &R,
) -> eyre::Result<()> {
    tracing::info!(
        namespace = carbide_dpf::NAMESPACE,
        "Checking for scoped DPUServiceInterfaces before initializing unscoped interfaces"
    );
    let scoped_interfaces = scoped_service_interface_names(
        DpuServiceInterfaceRepository::list(repo, carbide_dpf::NAMESPACE, None)
            .await
            .map_err(|error| eyre::eyre!("failed to list DPF service interfaces: {error}"))?
            .into_iter()
            .map(|interface| {
                (
                    interface.metadata.name,
                    interface.spec.template.spec.node_selector.is_some(),
                )
            }),
    );
    if !scoped_interfaces.is_empty() {
        tracing::warn!(
            service_interfaces = ?scoped_interfaces,
            "Rejecting unscoped DPF initialization because scoped service interfaces exist"
        );
        return Err(eyre::eyre!(
            "dpf.deployment_scoped_service_interfaces cannot be disabled while scoped DPUServiceInterfaces exist: {}",
            scoped_interfaces.join(", "),
        ));
    }

    Ok(())
}

fn scoped_service_interface_names(
    interfaces: impl IntoIterator<Item = (Option<String>, bool)>,
) -> Vec<String> {
    interfaces
        .into_iter()
        .filter_map(|(name, has_node_selector)| {
            let name = name?;
            (has_node_selector
                && ["bf3", "bf3gb200", "bf4", "astra"]
                    .iter()
                    .any(|suffix| name.ends_with(&format!("-{suffix}"))))
            .then_some(name)
        })
        .collect()
}

/// Builds startup interfaces and mandatory services from one effective topology projection.
///
/// Keeping both results behind this seam prevents API service endpoints from drifting from the
/// interface inventory validated by the DPF SDK.
/// Returns whether the deployment uses the topology-free static VF inventory, the only inventory
/// `dhcp_on_all_static_vfs` changes.
fn uses_static_vf_inventory(
    deployment_type: DpuDeploymentType,
    intercept_bridging: Option<&DpfInterceptBridging>,
) -> bool {
    intercept_bridging.is_none() && deployment_type != DpuDeploymentType::Bf4Astra
}

fn build_dpf_interfaces_and_services(
    carbide_config: &CarbideConfig,
    deployment: &DpfDeploymentConfig,
    deployment_type: DpuDeploymentType,
    service_vpc_slots: ServiceVpcSlots,
    intercept_bridging: Option<&DpfInterceptBridging>,
) -> (
    Vec<carbide_dpf::types::DpuServiceInterfaceTemplateDefinition>,
    Vec<carbide_dpf::ServiceDefinition>,
) {
    let interfaces = carbide_dpf::build_deployment_dpu_interfaces(
        deployment_type,
        carbide_config.dpu_config.num_of_vfs,
        intercept_bridging,
    );
    // Opt-in: give every static VF a DHCP endpoint and claim VF14 and VF15 with HBN and DHCP.
    // Intercept topologies already chain DHCP on every selected VF, and Astra keeps its own fixed
    // inventory.
    let interfaces = if carbide_config.dpf.dhcp_on_all_static_vfs
        && uses_static_vf_inventory(deployment_type, intercept_bridging)
    {
        carbide_dpf::with_static_vfs_through_vf15(
            carbide_dpf::with_dhcp_on_all_static_vfs(interfaces),
            carbide_config.dpu_config.num_of_vfs,
        )
    } else {
        interfaces
    };
    let services = carbide_config
        .dpf
        .resolved_services_for(deployment, deployment_type);

    // Warn when an Astra deployment has Weave services but no ewethers config.
    if deployment_type == DpuDeploymentType::Bf4Astra
        && carbide_config.ewethers_config.is_none()
        && services.extra.keys().any(|service| {
            matches!(
                service,
                DpfExtraService::DocaWeaveDhcpAgent | DpfExtraService::DocaWeaveFlowController
            )
        })
    {
        tracing::warn!(
            deployment = %deployment.deployment_name,
            "Weave services are configured without ewethers_config; NICo's DPA/Astra paths remain disabled. Configure ewethers with the appropriate enable flags and overlay subnet values"
        );
    }

    let mandatory_services = crate::dpf_services::mandatory_services(
        &services,
        &carbide_config.dpf.dpu_agent_bootstrap_ca,
        &interfaces,
        service_vpc_slots,
        &carbide_config.node_auth,
        carbide_config.ewethers_config.as_ref(),
        carbide_config.dpf.multi_cluster_support,
        carbide_config.bf4_host_pf_alignment_enabled,
    );
    (interfaces, mandatory_services)
}

/// Builds the startup deployment from its effective inventory so operator limits and mandatory
/// service attachments are validated together. BF4 uses a single `BlueFieldSoftware` source whose
/// CR carries the complete PSID-to-PLDM mapping.
///
/// # Arguments
/// * `carbide_config` supplies shared topology, service settings, and SF reservations.
/// * `deployment` supplies provisioning identity and the operator-declared per-PF SF ceiling.
/// * `deployment_type` selects the platform-specific interface inventory and capacity rules.
/// * `bluefield_software` supplies BF4 provisioning sources; `None` retains the BF3 BFB path.
/// * `service_vpc_slots` supplies the same validated slots to services and SDK validation.
/// * `intercept_bridging` replaces the static PF/VF inventory when configured.
fn build_dpf_init_config(
    carbide_config: &CarbideConfig,
    deployment: &DpfDeploymentConfig,
    deployment_type: DpuDeploymentType,
    bluefield_software: Option<carbide_dpf::BlueFieldSoftwareParams>,
    service_vpc_slots: ServiceVpcSlots,
    intercept_bridging: Option<&DpfInterceptBridging>,
) -> eyre::Result<carbide_dpf::InitDpfResourcesConfig> {
    // The boot PF lookup and explicit BF4 forwarding topology must name the same hardware PF.
    if carbide_config.bf4_host_pf_alignment_enabled
        && matches!(
            deployment_type,
            DpuDeploymentType::Bf4Generic | DpuDeploymentType::Bf4Astra
        )
        && intercept_bridging.is_some_and(|topology| {
            !topology.uses_host_pf(carbide_config.dpu_host_pf_pci_controller_id, 0)
        })
    {
        eyre::bail!(
            "BF4 intercept topology must select controller {} and PF 0",
            carbide_config.dpu_host_pf_pci_controller_id,
        );
    }

    let (interfaces, services) = build_dpf_interfaces_and_services(
        carbide_config,
        deployment,
        deployment_type,
        service_vpc_slots,
        intercept_bridging,
    );
    let mut builder = carbide_dpf::InitDpfResourcesConfigBuilder::default()
        .bfb_url(deployment.bfb_url.clone().unwrap_or_default())
        .flavor_name(deployment.flavor_name.clone())
        .deployment_name(deployment.deployment_name.clone())
        .deployment_scoped_service_interfaces(
            carbide_config.dpf.deployment_scoped_service_interfaces,
        )
        .services(services)
        .num_of_vfs(carbide_config.dpu_config.num_of_vfs)
        .pf_total_sf_reserved(carbide_config.dpf.pf_total_sf_reserved)
        .additional_managed_sf(carbide_config.dpu_config.additional_managed_sf)
        .service_vpc_slots(service_vpc_slots)
        .max_active_service_vpc_interfaces_per_dpu(
            carbide_config
                .dpu_config
                .max_active_service_vpc_interfaces_per_dpu,
        )
        .max_sf_per_pf(deployment.max_sf_per_pf)
        .interfaces(interfaces)
        .registry_mirrors(carbide_config.dpf.registry_mirrors.clone())
        .extra_bfcfg_parameters(carbide_config.dpf.resolved_bfcfg_parameters_for(deployment))
        .enable_delay_host_init(deployment.enable_delay_host_init)
        .enable_pci_switch_emulation(carbide_config.dpf.enable_pci_switch_emulation)
        .partial_multiplane_disabled(!carbide_config.is_partial_multiplane_enabled())
        .deployment_type(deployment_type)
        .dpu_host_pf_pci_controller_id(match deployment_type {
            DpuDeploymentType::Bf4Generic | DpuDeploymentType::Bf4Astra => {
                if carbide_config.bf4_host_pf_alignment_enabled {
                    carbide_config.dpu_host_pf_pci_controller_id
                } else {
                    carbide_dpf::DEFAULT_DPU_HOST_PF_PCI_CONTROLLER_ID
                }
            }
            // BF2/BF3 forwarding keeps its established controller policy.
            DpuDeploymentType::Bf3 | DpuDeploymentType::Bf3Gb200 => {
                carbide_dpf::DEFAULT_DPU_HOST_PF_PCI_CONTROLLER_ID
            }
        });
    if let Some(bluefield_software) = bluefield_software {
        builder = builder.bluefield_software(bluefield_software);
    }
    if let Some(intercept_bridging) = intercept_bridging.cloned() {
        builder = builder.intercept_bridging(intercept_bridging);
    }
    if let Some(proxy) = carbide_config.dpf.proxy.clone() {
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|err| {
        let context = format!(
            "invalid {} DPF initialization configuration: {err}",
            deployment.deployment_name
        );
        eyre::Report::new(err).wrap_err(context)
    })
}

/// Validates DPF startup before lazily constructing resources and reconciles the configured
/// service-VPC platform release before returning operations to callers.
///
/// # Arguments
/// * `carbide_config` - Site configuration used for DPF validation and explicit family management.
/// * `platform_helm_version` - Packaged DHCP chart version required for explicit family management.
/// * `resource_initialization` - Future awaited after validation when DPF is enabled to create
///   resources.
async fn initialize_dpf_sdk(
    carbide_config: &CarbideConfig,
    platform_helm_version: &str,
    resource_initialization: impl std::future::Future<Output = eyre::Result<Arc<dyn DpfOperations>>>,
) -> eyre::Result<Option<Arc<dyn DpfOperations>>> {
    // Astra is a BF4+CX9-only deployment with a distinct interface inventory.
    // Reject unsafe global ServiceInterfaces even when DPF is disabled so a dormant Astra
    // configuration cannot become unsafe merely by enabling DPF later.
    carbide_config.dpf.validate_service_interface_scoping()?;
    carbide_config.validate_dpu_host_pf_controller()?;
    // Reject incompatible service-VPC topology even when DPF is disabled.
    carbide_config.validate_service_vpc_slots()?;

    // Disabled DPF configurations ignore platform management without constructing Kubernetes state.
    if !carbide_config.dpf.enabled {
        tracing::warn!(
            docs = "https://docs.nvidia.com/infra-controller/documentation/getting-started/installation-options/dpf-setup",
            "iPXE provisioning strategy (internally) is deprecated; enable DPF management for DPUs to migrate"
        );
        return Ok(None);
    }

    let platform_service_vpc = crate::dpf_services::platform_service_vpc(
        &carbide_config.dpf.resolved_mandatory_services().dhcp_server,
        platform_helm_version,
    )
    .map_err(|error| eyre::eyre!("invalid service-VPC platform release configuration: {error}"))?;

    let dpf_sdk = resource_initialization.await?;

    // Omission must leave a stable release from an earlier configuration untouched, while any
    // explicitly configured release must reconcile before callers receive DPF operations.
    if let Some(platform_service) = platform_service_vpc.as_ref() {
        crate::dpf_services::reconcile_platform_service_vpc(dpf_sdk.as_ref(), platform_service)
            .await
            .map_err(|error| {
                eyre::eyre!("failed to reconcile the service-VPC platform release: {error}")
            })?;
    }

    Ok(Some(dpf_sdk))
}

/// Initializes the enabled DPF SDK and required Kubernetes CRs only after startup validation
/// completes, preventing malformed platform management from performing Kubernetes I/O.
async fn initialize_dpf_resources(
    carbide_config: &CarbideConfig,
    credential_manager: Arc<dyn CredentialManager>,
    db_pool: PgPool,
    join_set: &mut JoinSet<()>,
) -> eyre::Result<Arc<dyn DpfOperations>> {
    let mut deployments = vec!["bf3", "bf3_gb200"];
    if carbide_config.dpf.deployments.bf4_generic.is_some() {
        deployments.push("bf4_generic");
    }
    if carbide_config.dpf.deployments.bf4_astra.is_some() {
        deployments.push("bf4_astra");
    }
    tracing::info!(?deployments, "Initializing DPF SDK");

    carbide_config
        .dpf
        .dpu_agent_bootstrap_ca
        .validate()
        .map_err(|err| eyre::eyre!("invalid DPF bootstrap CA configuration: {err}"))?;

    // Validate the complete site topology before constructing a repository or writing any CR.
    let intercept_bridging = normalize_dpf_intercept_bridging(
        carbide_config.vmaas_config.as_ref(),
        carbide_config.dpu_config.num_of_vfs,
    )?;

    // BF3 interface vector drops pf1hpf from the static interface list
    // because the flavor hides port 2. However, if user has configured
    // pf1 explicitly for VMaaS, we accept it for compatibility, but log
    // a warning regards this.
    if let Some(identity) = carbide_config
        .vmaas_config
        .as_ref()
        .and_then(|config| config.bridging.as_ref())
        .and_then(|bridging| {
            bridging
                .host_representor_intercept_bridging
                .values()
                .find_map(|interface| {
                    let identity = interface.dpf_interface?;
                    (identity.pf_id == 1).then_some(identity)
                })
        })
    {
        tracing::warn!(
            controller_id = identity.controller_id,
            pf_id = identity.pf_id,
            "VMaaS intercept-bridging configuration added PF1 for BF3 although the BF3 flavor hides port 2"
        );
    }

    let service_vpc_slots = ServiceVpcSlots::new(carbide_config.dpu_config.service_vpc_slot_count)
        .map_err(|error| eyre::eyre!("invalid DPF service-VPC configuration: {error}"))?;

    let repo = carbide_dpf::KubeRepository::new()
        .await
        .map_err(|e| eyre::eyre!("failed to create DPF repository: {e}"))?;

    // Scoped interfaces are authoritative: their presence means unscoped initialization would
    // recreate global resources that can bind deployments incorrectly.
    if !carbide_config.dpf.deployment_scoped_service_interfaces {
        reject_unscoped_initialization_with_scoped_interfaces(&repo).await?;
    }

    carbide_config
        .dpf
        .deployments
        .validate_unique_identifiers()
        .map_err(|err| eyre::eyre!("invalid DPF deployment configuration: {err}"))?;

    carbide_config
        .dpf
        .deployments
        .validate_provisioning_sources()
        .map_err(|err| eyre::eyre!("invalid DPF deployment configuration: {err}"))?;

    // This is just temporary code until we make v2 only option. (just 2 weeks)
    // Soon v2 flag will be removed and will become only mode for dpf handling.
    let deployment_type_labels = build_deployment_type_labels(carbide_config);

    // Build each deployment's validated initialization configuration from its effective inventory.
    let make_init_config =
        |deployment: &DpfDeploymentConfig,
         deployment_type: DpuDeploymentType,
         bluefield_software: Option<carbide_dpf::BlueFieldSoftwareParams>| {
            build_dpf_init_config(
                carbide_config,
                deployment,
                deployment_type,
                bluefield_software,
                service_vpc_slots,
                intercept_bridging.as_ref(),
            )
        };

    let bf3 = &carbide_config.dpf.deployments.bf3;
    let bf3_gb200 = bf3.bf3_gb200();
    let mut init_configs = vec![
        ("bf3", make_init_config(bf3, DpuDeploymentType::Bf3, None)?),
        (
            "bf3 GB200",
            make_init_config(&bf3_gb200, DpuDeploymentType::Bf3Gb200, None)?,
        ),
    ];

    if let Some(bf4) = &carbide_config.dpf.deployments.bf4_generic {
        // Validation guarantees `bluefield_software` has at least one PSID entry.
        let bfs = bf4.bluefield_software.as_ref().ok_or_else(|| {
            eyre::eyre!("bf4_generic DPF deployment is missing bluefield_software")
        })?;
        let params = carbide_dpf::BlueFieldSoftwareParams {
            os_iso: bfs.os_iso.clone(),
            pldm_fw_bundle: Some(bfs.pldm_fw_bundle.clone()),
        };
        init_configs.push((
            "bf4_generic",
            make_init_config(bf4, DpuDeploymentType::Bf4Generic, Some(params))?,
        ));
    }

    if let Some(bf4_astra) = &carbide_config.dpf.deployments.bf4_astra {
        let bfs = bf4_astra
            .bluefield_software
            .as_ref()
            .ok_or_else(|| eyre::eyre!("bf4_astra DPF deployment is missing bluefield_software"))?;
        let params = carbide_dpf::BlueFieldSoftwareParams {
            os_iso: bfs.os_iso.clone(),
            pldm_fw_bundle: Some(bfs.pldm_fw_bundle.clone()),
        };
        init_configs.push((
            "bf4_astra",
            make_init_config(bf4_astra, DpuDeploymentType::Bf4Astra, Some(params))?,
        ));
    }

    // Build every validated configuration before SDK construction writes the shared BMC Secret.
    let provider = CarbideBmcPasswordProvider::new(
        credential_manager.clone(),
        db_pool.clone(),
        carbide_config
            .credentials
            .uses_authoritative_local_bmc_site_wide_root(),
    );
    let sdk = carbide_dpf::DpfSdkBuilder::new(repo.clone(), carbide_dpf::NAMESPACE, provider)
        .with_labeler(
            CarbideDPFLabeler::new(carbide_config.dpf.deployments.bf3.node_label_key.clone())
                .with_deployment_type_labels(deployment_type_labels),
        )
        .with_bmc_secret_retry_interval(std::time::Duration::from_secs(60))
        .with_join_set(join_set)
        .build_without_resources()
        .await
        .map_err(|err| eyre::eyre!("failed to initialize DPF SDK: {err}"))?;

    // Each config was validated by build() before the shared Secret write; retain deployment context on failure.
    for (name, config) in &init_configs {
        sdk.create_initialization_objects(config)
            .await
            .map_err(|err| eyre::eyre!("failed to initialize {name} DPF deployment: {err}"))?;
    }

    // Cleanup stale PF1 interfaces for BF3. For scoped deployment this is
    // unconditional, for unscoped we only cleanup if BF4 is not present.
    let bf4_configured = carbide_config.dpf.deployments.bf4_generic.is_some()
        || carbide_config.dpf.deployments.bf4_astra.is_some();
    let cleanup_configs = init_configs
        .iter()
        .filter(|(_, config)| {
            matches!(
                config.deployment_type(),
                DpuDeploymentType::Bf3 | DpuDeploymentType::Bf3Gb200
            )
        })
        .map(|(_, config)| config)
        .collect::<Vec<_>>();
    if let Err(error) = sdk
        .cleanup_stale_pf1_interfaces(&cleanup_configs, bf4_configured)
        .await
    {
        tracing::warn!(error = %error, "Failed to clean up obsolete PF1 interfaces");
    }

    // Get astra config route prefixes for dpu device registration.
    let astra_config = carbide_config
        .ewethers_config
        .as_ref()
        .map(|config| config.astra.clone())
        .unwrap_or_default();

    let dpf_sdk: Arc<dyn DpfOperations> = Arc::new(DpfSdkOps::new(
        Arc::new(sdk),
        carbide_dpf::AstraRoutePrefixes {
            rail_route_prefix_len: astra_config.underlay_rail_route_prefix_len,
            software_plane_route_prefix_len: astra_config.underlay_software_plane_route_prefix_len,
        },
        db_pool,
        credential_manager,
        join_set,
    )?);

    Ok(dpf_sdk)
}

/// Build per-deployment-type node selector labels for the DPF labeler registry.
///
/// Each deployment gets two labels: the shared `dpu-enabled` marker and its
/// own deployment-specific key. Both BF3 variants are always included;
/// configured BF4 variants are added.
fn build_deployment_type_labels(
    carbide_config: &CarbideConfig,
) -> std::collections::BTreeMap<DpuDeploymentType, std::collections::BTreeMap<String, String>> {
    let make_labels = |key: &str| {
        std::collections::BTreeMap::from([
            (
                carbide_dpf::DPU_ENABLED_NODE_LABEL.to_string(),
                "true".to_string(),
            ),
            (key.to_string(), "true".to_string()),
        ])
    };

    let mut map = std::collections::BTreeMap::from([(
        DpuDeploymentType::Bf3,
        make_labels(&carbide_config.dpf.deployments.bf3.node_label_key),
    )]);
    let bf3_gb200 = carbide_config.dpf.deployments.bf3.bf3_gb200();
    map.insert(
        DpuDeploymentType::Bf3Gb200,
        make_labels(&bf3_gb200.node_label_key),
    );

    if let Some(bf4) = &carbide_config.dpf.deployments.bf4_generic {
        map.insert(
            DpuDeploymentType::Bf4Generic,
            make_labels(&bf4.node_label_key),
        );
    }

    if let Some(bf4_astra) = &carbide_config.dpf.deployments.bf4_astra {
        map.insert(
            DpuDeploymentType::Bf4Astra,
            make_labels(&bf4_astra.node_label_key),
        );
    }

    map
}

/// `validate_resource_pool_config` checks backend definitions, pool selectors,
/// and supported IB fabrics before the binary opens external connections.
/// It merges both pool sources, rejects conflicting definitions, and requires a
/// pools table unless `listen_only` is enabled. Using pools from the main API
/// config emits the existing deprecation warning.
///
/// `start_runtime` repeats this resolution because callers can bypass the binary
/// entry point. Validation does not contact providers or read certificate files.
#[doc(hidden)]
pub fn validate_resource_pool_config(
    carbide_config: &CarbideConfig,
    initial_objects: Option<&InitialObjectsConfig>,
) -> eyre::Result<()> {
    resolve_resource_pool_config(carbide_config, initial_objects).map(|_| ())
}

/// `ResourcePoolStartupConfig` keeps ordinary seed definitions separate from
/// backend selections, which also include enabled fabrics' PKey pools.
#[derive(Debug)]
struct ResourcePoolStartupConfig {
    definitions: HashMap<String, ResourcePoolDef>,
    selections: BTreeMap<String, ConfiguredPool>,
}

/// A pool declaration that can be checked without contacting its provider.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfiguredPool {
    value_type: ValueType,
    backend: ResourcePoolBackendConfig,
    backend_name: Option<String>,
    remote_pool: String,
}

fn resolve_resource_pool_config(
    carbide_config: &CarbideConfig,
    initial_objects: Option<&InitialObjectsConfig>,
) -> eyre::Result<ResourcePoolStartupConfig> {
    carbide_config.validate_resource_pool_backends()?;
    let ib_enabled = carbide_config
        .ib_config
        .as_ref()
        .is_some_and(|config| config.enabled);
    if ib_enabled {
        // Reject unsupported fabrics before startup can persist their bindings.
        eyre::ensure!(
            carbide_config.ib_fabrics.len() <= 1,
            "only a single IB fabric definition is supported"
        );
        if let Some(fabric_id) = carbide_config.ib_fabrics.keys().next() {
            eyre::ensure!(
                fabric_id == DEFAULT_IB_FABRIC_NAME,
                "ib_fabrics contains an entry \"{fabric_id}\", but only \"{DEFAULT_IB_FABRIC_NAME}\" is supported"
            );
        }
    }
    let initial_pools = initial_objects.and_then(|objects| objects.pools.as_ref());
    let legacy_pools = carbide_config.pools.as_ref();

    // Configuration aliases may name the same backend and provider pool.
    let same_backend = |left: &ConfiguredPool, right: &ConfiguredPool| {
        left.backend == right.backend && left.remote_pool == right.remote_pool
    };

    // Check both sources before merging. Duplicate definitions may use different
    // aliases, but must still identify the same allocator and provider pool.
    let mut selected_backends: HashMap<&str, ConfiguredPool> = HashMap::new();
    for source in [initial_pools, legacy_pools].into_iter().flatten() {
        for (name, pool) in source {
            let selection = resolve_pool_selection(
                carbide_config,
                name,
                pool.definition.pool_type.into(),
                pool.backend.as_deref(),
                pool.remote_pool.as_deref(),
            )?;
            if let Some(previous) = selected_backends.insert(name, selection.clone()) {
                eyre::ensure!(
                    same_backend(&previous, &selection),
                    "resource pool {name:?} has conflicting backend selections in its configuration sources"
                );
            }
        }
    }
    let pools = SeedData::merge_objects(
        initial_pools,
        legacy_pools,
        carbide_config,
        !carbide_config.listen_only,
    )?;
    let mut definitions = HashMap::new();
    let mut selections = BTreeMap::new();
    for (name, pool) in pools.iter() {
        selections.insert(
            name.clone(),
            resolve_pool_selection(
                carbide_config,
                name,
                pool.definition.pool_type.into(),
                pool.backend.as_deref(),
                pool.remote_pool.as_deref(),
            )?,
        );
        definitions.insert(name.clone(), pool.definition.clone());
    }

    for (fabric_id, fabric) in &carbide_config.ib_fabrics {
        let name = resource_pool::common::ib_pkey_pool_name(fabric_id);
        let selection = resolve_pool_selection(
            carbide_config,
            &name,
            ValueType::Integer,
            fabric.backend.as_deref(),
            fabric.remote_pool.as_deref(),
        )?;
        if !ib_enabled {
            continue;
        }
        if let Some(ordinary) = selections.get(&name) {
            eyre::ensure!(
                ordinary.value_type == selection.value_type
                    && (fabric.backend.is_none() && fabric.remote_pool.is_none()
                        || same_backend(ordinary, &selection)),
                "resource pool `{name}` conflicts with the PKey pool for IB fabric `{fabric_id}`",
            );
        } else {
            selections.insert(name, selection);
        }
    }
    Ok(ResourcePoolStartupConfig {
        definitions,
        selections,
    })
}

fn resolve_pool_selection(
    carbide_config: &CarbideConfig,
    name: &str,
    value_type: ValueType,
    backend_name: Option<&str>,
    remote_pool: Option<&str>,
) -> eyre::Result<ConfiguredPool> {
    eyre::ensure!(
        !name.trim().is_empty(),
        "resource pool name must not be empty"
    );
    carbide_resource_pool_api::validate_identifier(name, "logical_pool")?;
    let backend = if let Some(backend_name) = backend_name {
        carbide_config
            .resource_pool_backends
            .get(backend_name)
            .ok_or_else(|| {
                eyre::eyre!("resource pool `{name}` references unknown backend `{backend_name}`")
            })?
    } else {
        &ResourcePoolBackendConfig::Integrated
    };
    eyre::ensure!(
        matches!(backend, ResourcePoolBackendConfig::Integrated) || name != "pkey",
        "pkey pool is deprecated; use ib_fabrics.default.pkeys as replacement"
    );
    let remote_pool = remote_pool.unwrap_or(name);
    if matches!(backend, ResourcePoolBackendConfig::Integrated) {
        eyre::ensure!(
            remote_pool == name,
            "integrated resource pool `{name}` requires remote_pool to equal its logical name",
        );
    } else {
        carbide_resource_pool_api::validate_identifier(remote_pool, "remote_pool")?;
    }
    Ok(ConfiguredPool {
        value_type,
        backend: backend.clone(),
        backend_name: backend_name.map(str::to_owned),
        remote_pool: remote_pool.to_owned(),
    })
}

/// An authoritative startup learns a new gRPC pool's authority through Describe.
/// A listener skips absent pools. Both retain the authority on saved bindings.
async fn resolve_pool_authorities(
    declarations: BTreeMap<String, ConfiguredPool>,
    clients: &HashMap<String, ResourcePoolProvider>,
    bindings: &[ResourcePoolBinding],
    database: &PgPool,
    seed_data: Option<&SeedData<'_>>,
    fabric_definitions: &HashMap<String, ResourcePoolDef>,
) -> eyre::Result<HashMap<String, ResourcePoolSelection>> {
    let saved: HashMap<_, _> = bindings.iter().map(|b| (b.pool_name.as_str(), b)).collect();
    let mut selections = HashMap::new();
    for (name, pool) in declarations {
        let (backend_kind, authority_id) = match pool.backend {
            ResourcePoolBackendConfig::Integrated => (
                ResourcePoolBackendKind::Integrated,
                INTEGRATED_AUTHORITY_ID.to_owned(),
            ),
            ResourcePoolBackendConfig::Postgres { authority_id, .. } => {
                (ResourcePoolBackendKind::Postgres, authority_id)
            }
            ResourcePoolBackendConfig::Grpc { .. } => {
                let authority_id = if let Some(binding) = saved.get(name.as_str()) {
                    eyre::ensure!(
                        binding.backend_kind == ResourcePoolBackendKind::Grpc,
                        "resource pool {name:?} cannot change its saved backend to gRPC"
                    );
                    binding.authority_id.clone()
                } else {
                    // A pool with pre-binding Integrated inventory cannot change providers.
                    if crate::resource_pool::has_integrated_inventory(database, &name).await? {
                        return Err(
                            carbide_resource_pool::ResourcePoolRegistryError::IntegratedInventory {
                                name,
                            }
                            .into(),
                        );
                    }
                    let Some(seed_data) = seed_data else {
                        continue;
                    };
                    validate_grpc_consumer_type(&name, pool.value_type)?;
                    crate::resource_pool::initial_eligibility(
                        &name,
                        seed_data.initial_pools.get(&name),
                        fabric_definitions.get(&name),
                    )?;
                    let client = pool
                        .backend_name
                        .as_ref()
                        .and_then(|alias| clients.get(alias))
                        .ok_or_else(|| {
                            eyre::eyre!(
                                "resource pool {name:?} requires a configured gRPC provider"
                            )
                        })?;
                    // Keep the large Describe future out of the surrounding startup future.
                    let description = Box::pin(client.describe(
                        carbide_resource_pool_api::v1::DescribeRequest {
                            pool_alias: pool.remote_pool.clone(),
                        },
                    ))
                    .await
                    .wrap_err_with(|| format!("describing gRPC resource pool {name:?}"))?;
                    let expected = wire_domain(pool.value_type.into());
                    eyre::ensure!(
                        description.value_domain() == expected,
                        "gRPC resource pool {name:?} declares {} but the provider reports {}",
                        expected.as_str_name(),
                        description.value_domain().as_str_name(),
                    );
                    description.authority_id
                };
                (ResourcePoolBackendKind::Grpc, authority_id)
            }
        };
        selections.insert(
            name.clone(),
            ResourcePoolSelection {
                pool_name: name,
                value_domain: pool.value_type.into(),
                backend_name: pool.backend_name,
                backend_kind,
                authority_id,
                remote_pool: pool.remote_pool,
            },
        );
    }
    Ok(selections)
}

/// Check the type a built-in consumer can allocate before its first gRPC binding.
fn validate_grpc_consumer_type(name: &str, value_type: ValueType) -> eyre::Result<()> {
    if let Some(expected_type) = resource_pool::common::ethernet_pool_value_type(name) {
        let expected = ResourcePoolValueDomain::from(expected_type);
        let configured = ResourcePoolValueDomain::from(value_type);
        eyre::ensure!(
            expected == configured,
            "gRPC resource pool {name:?} requires {expected} values but its declaration uses {configured}"
        );
        // The IPv6 loopback stores Ipv6Addr. The other address handles store IpAddr.
        eyre::ensure!(
            expected_type != ValueType::Ipv6 || value_type == ValueType::Ipv6,
            "gRPC resource pool {name:?} requires an IPv6 address pool"
        );
    }
    Ok(())
}

#[derive(Debug)]
struct SeedData<'a> {
    initial_networks: Cow<'a, HashMap<String, NetworkDefinition>>,
    initial_vpcs: Cow<'a, HashMap<String, VpcDefinition>>,
    initial_pools: HashMap<String, ResourcePoolDef>,
}

trait SeedKind: Clone + PartialEq {
    fn name() -> &'static str;
    fn source_description(cfg: &CarbideConfig, name: &str) -> String;
    fn equivalent(&self, other: &Self) -> bool {
        self == other
    }
}

impl SeedKind for NetworkDefinition {
    fn name() -> &'static str {
        "Network"
    }

    fn source_description(cfg: &CarbideConfig, name: &str) -> String {
        cfg.config_ctx
            .as_ref()
            .and_then(|f| f.find_metadata(&format!("networks.{name}")))
            .and_then(|m| m.source.as_ref())
            .map(|source| source.to_string())
            .unwrap_or_else(|| "carbide-api config".to_string())
    }
}

impl SeedKind for VpcDefinition {
    fn name() -> &'static str {
        "VPC"
    }

    fn source_description(cfg: &CarbideConfig, name: &str) -> String {
        cfg.config_ctx
            .as_ref()
            .and_then(|f| f.find_metadata(&format!("vpcs.{name}")))
            .and_then(|m| m.source.as_ref())
            .map(|source| source.to_string())
            .unwrap_or_else(|| "carbide-api config".to_string())
    }
}

impl SeedKind for ResourcePoolConfig {
    fn equivalent(&self, other: &Self) -> bool {
        // `resolve_resource_pool_config` checks both sources before this merge.
        // Their allocator and provider pool match, so different backend
        // configuration names do not change the pool.
        self.definition == other.definition
    }

    fn name() -> &'static str {
        "Resource pool"
    }

    fn source_description(cfg: &CarbideConfig, name: &str) -> String {
        cfg.config_ctx
            .as_ref()
            .and_then(|f| f.find_metadata(&format!("pools.{name}")))
            .and_then(|m| m.source.as_ref())
            .map(|source| source.to_string())
            .unwrap_or_else(|| "carbide-api config".to_string())
    }
}

impl<'a> SeedData<'a> {
    /// `resolve` merges and validates the initial networks and VPCs, and groups
    /// them with the pool definitions from `resolve_resource_pool_config`.
    fn resolve(
        carbide_config: &'a CarbideConfig,
        initial_objects: Option<&'a InitialObjectsConfig>,
        initial_pools: HashMap<String, ResourcePoolDef>,
    ) -> eyre::Result<Self> {
        let initial_networks = Self::merge_objects(
            initial_objects.and_then(|io| io.networks.as_ref()),
            carbide_config.networks.as_ref(),
            carbide_config,
            false,
        )?;

        for (name, defn) in initial_networks.iter() {
            defn.validate(name).map_err(eyre::Report::from)?;
        }

        let initial_vpcs = Self::merge_objects(
            initial_objects.and_then(|io| io.vpcs.as_ref()),
            carbide_config.vpcs.as_ref(),
            carbide_config,
            false,
        )?;
        db_init::validate_initial_vpcs(&initial_vpcs)?;

        Ok(Self {
            initial_networks,
            initial_vpcs,
            initial_pools,
        })
    }

    fn merge_objects<T: SeedKind>(
        from_initial_objects: Option<&'a HashMap<String, T>>,
        from_carbide_config: Option<&'a HashMap<String, T>>,
        carbide_config: &CarbideConfig,
        required: bool,
    ) -> eyre::Result<Cow<'a, HashMap<String, T>>> {
        let kind = T::name();

        match (from_initial_objects, from_carbide_config) {
            // No objects are defined anywhere — raise an error
            (None, None) if required => Err(DefineResourcePoolError::InvalidArgument(format!(
                "No {kind}s are defined in loaded configuration files: {:?}",
                all_configuration_files(carbide_config)
            ))
            .into()),
            // No objects are defined anywhere — initial creation is skipped.
            (None, None) => Ok(Cow::Owned(HashMap::new())),
            // Objects are defined in InitialObjectsConfig.networks
            (Some(io), None) => Ok(Cow::Borrowed(io)),
            // Objects are defined only in the legacy CarbideConfig.networks
            (None, Some(cc)) => {
                for name in cc.keys() {
                    let source = T::source_description(carbide_config, name);
                    tracing::warn!(
                        object_kind = %kind,
                        object_name = %name,
                        source = %source,
                        "Initial object is defined in a deprecated configuration source; move the definition into `initial_objects_file`.",
                    );
                }
                Ok(Cow::Borrowed(cc))
            }
            // Objects are defined in both sources.
            (Some(io), Some(cc)) => {
                // detect conflicts.
                let conflicts: Vec<&str> = cc
                    .iter()
                    .filter(|(name, legacy_def)| {
                        io.get(name.as_str())
                            .is_some_and(|new_def| !new_def.equivalent(legacy_def))
                    })
                    .map(|(name, _)| name.as_str())
                    .collect();

                if !conflicts.is_empty() {
                    // Each conflicting name is declared in both sources.
                    // Name them both so the operator knows which two files
                    // to compare.
                    let conflict_details: Vec<String> = conflicts
                        .iter()
                        .map(|name| {
                            format!(
                                "`{name}` (in initial_objects_file vs {})",
                                T::source_description(carbide_config, name),
                            )
                        })
                        .collect();
                    return Err(eyre::eyre!(
                        "{kind} has conflicting definitions {conflict_details:?}. \
                         reconcile each object by removing it from one source",
                    ));
                }

                // merge legacy-only entries into the result.
                let mut merged = Cow::Borrowed(io);
                for (name, legacy_def) in cc {
                    if !io.contains_key(name) {
                        merged.to_mut().insert(name.clone(), legacy_def.clone());
                    }
                }

                // Every name in `cc` is still in the deprecated source —
                // emit one warning per name regardless of whether it was a
                // legacy-only entry or an identical overlap.
                for name in cc.keys() {
                    let source = T::source_description(carbide_config, name);
                    tracing::warn!(
                        object_kind = %kind,
                        object_name = %name,
                        source = %source,
                        "Initial object is still defined in a deprecated configuration source; move it into `initial_objects_file`.",
                    );
                }
                Ok(merged)
            }
        }
    }
}

/// Builds `ServiceVpcRegistrationConfig` from parsed slot and deployment-family settings so
/// `initialize_and_start_controllers` and its focused test use identical inputs.
fn service_vpc_registration_config(
    carbide_config: &CarbideConfig,
) -> eyre::Result<ServiceVpcRegistrationConfig> {
    Ok(ServiceVpcRegistrationConfig {
        slots: carbide_dpf::ServiceVpcSlots::new(carbide_config.dpu_config.service_vpc_slot_count)
            .map_err(|error| eyre::eyre!("invalid service-VPC slot inventory: {error}"))?,
        enabled_address_families: carbide_config
            .dpf
            .deployments
            .service_vpc_address_families(),
    })
}

/// Initialize and spawn all controllers and background tasks.
///
/// All background tasks will be spawned into `join_set`, which can be awaited with
/// [`JoinSet::join_all`] to wait for them to complete.
#[allow(clippy::too_many_arguments)]
async fn initialize_and_start_controllers<'a>(
    join_set: &mut JoinSet<()>,
    api_service: Arc<Api>,
    bmc_client: Arc<AuthenticatedBmcClient>,
    site_explorer_machine_info_provider: Option<Arc<dyn component_manager::MachineInfoProvider>>,
    meter: Meter,
    per_object_prometheus_registry: Option<prometheus::Registry>,
    ipmi_tool: Arc<dyn IPMITool>,
    seed_data: Option<SeedData<'a>>,
    downloader: FirmwareDownloader,
    cancel_token: CancellationToken,
) -> eyre::Result<()> {
    let Api {
        runtime_config: carbide_config,
        endpoint_exploration_service,
        common_pools,
        database_connection: db_pool,
        ib_fabric_manager,
        redfish_pool: shared_redfish_pool,
        direct_redfish_pool,
        driver_connector,
        work_lock_manager_handle,
        rms_client,
        component_manager,
        firmware_object_fetcher,
        dpf_sdk,
        credential_manager,
        ..
    } = api_service.as_ref();

    let nvos_update_manager = rms_client.clone().map(|client| {
        Arc::new(component_manager::rms::rms_nvos_update_manager(
            client,
            api_service.instrumentation.clone(),
        )) as Arc<dyn component_manager::NvosUpdateManager>
    });

    let rack_firmware_update_manager = rms_client.clone().map(|client| {
        Arc::new(component_manager::rms::rms_rack_firmware_update_manager(
            client,
            api_service.instrumentation.clone(),
        )) as Arc<dyn component_manager::RackFirmwareUpdateManager>
    });

    // As soon as we get the database up, observe this version of forge so that we know when it was
    // first deployed
    {
        let mut txn = db_pool.txn_begin().await?;

        db::carbide_version::observe_as_latest_version(
            &mut txn,
            carbide_version::v!(build_version),
        )
        .await?;

        txn.commit().await?;
    }

    // A replica that writes attestation results, or a force-delete, can
    // deadlock with this check. Postgres rolls it back, so it is retried with
    // a 50, 100, 200, then 400 ms backoff.
    const MAX_SPDM_STARTUP_ATTEMPTS: u32 = 5;
    for attempt in 0..MAX_SPDM_STARTUP_ATTEMPTS {
        match spdm_startup_check(db_pool, carbide_config.spdm.enabled).await {
            Ok(()) => break,
            Err(error)
                if error.is_retryable_transaction_error()
                    && attempt + 1 < MAX_SPDM_STARTUP_ATTEMPTS =>
            {
                let delay = Duration::from_millis(50u64 << attempt);
                tracing::warn!(
                    attempt_number = attempt + 1,
                    retry_delay_milliseconds = delay.as_millis(),
                    pg_sqlstate = error.pg_sqlstate().as_deref().unwrap_or("unknown"),
                    error = %error,
                    "SPDM startup check transaction conflict; retrying",
                );
                tokio::time::sleep(delay).await;
            }
            Err(error) => return Err(error.into()),
        }
    }

    if let Some(domain_name) = &carbide_config.initial_domain_name
        && db_init::create_initial_domain(db_pool.clone(), domain_name).await?
    {
        tracing::info!(
            domain_name = %domain_name,
            "Created initial domain",
        );
    }

    // Probe the helm-chart layout first, then the forged-kustomize layout.
    // The first path that exists wins; if reading that path then fails
    // (e.g. permissions) the error propagates rather than silently falling
    // through to the next layout.
    const EXPECTED_MACHINE_FILE_PATHS: &[&str] = &[
        "/etc/nico/nico-api/site/expected_machines.json",
        "/etc/forge/carbide-api/site/expected_machines.json",
    ];
    let expected_machine_path = EXPECTED_MACHINE_FILE_PATHS
        .iter()
        .find(|p| std::path::Path::new(p).exists());
    if let Some(path_used) = expected_machine_path {
        tracing::debug!(path = path_used, "Loading expected_machines.json");
        let file_str = tokio::fs::read_to_string(path_used)
            .await
            .wrap_err_with(|| format!("failed to read {path_used}"))?;
        let expected_machines = serde_json::from_str::<Vec<ExpectedMachine>>(file_str.as_str()).inspect_err(|err| {
                tracing::error!(
                    error = %err,
                    "expected_machines.json file exists, but unable to parse expected_machines file, nothing was written to db, bailing.",
                );
            })?;
        let mut txn = db_pool.txn_begin().await?;
        crate::handlers::expected_machine::create_missing_from(
            &mut txn,
            common_pools,
            &expected_machines,
        )
        .await
        .inspect_err(|err| {
            tracing::error!(
                error = %err,
                "Unable to update database from expected_machines list, bailing",
            );
        })?;
        txn.commit().await?;
        tracing::info!("Successfully wrote expected machines to db, continuing startup.");
    } else {
        tracing::info!("No expected machine file found, continuing startup.");
    }

    let ib_config = carbide_config.ib_config.clone().unwrap_or_default();

    if ib_config.enabled {
        api_service
            .resource_pool_monitor
            .initialize_ib_pkey_pools(
                &api_service.resource_pool_registry,
                &carbide_config.ib_fabrics,
                &cancel_token,
            )
            .await?;
    }

    let resource_pool_stats = crate::resource_pool::metrics::start_pool_stats(
        api_service.resource_pool_monitor.clone(),
        common_pools,
        join_set,
        cancel_token.clone(),
        api_service.instrumentation.clone(),
    )?;
    let health_pool = db_pool.clone();
    start_export_service_health_metrics(ServiceHealthContext {
        meter: meter.clone(),
        database_pool: health_pool,
        resource_pool_stats,
    });

    api_service.resource_pool_monitor.start_recovery(
        &api_service.resource_pool_registry,
        meter.clone(),
        join_set,
        cancel_token.clone(),
    )?;

    let mut seeded_networks = None;
    if let Some(seed_data) = &seed_data {
        if !seed_data.initial_vpcs.is_empty() {
            db_init::create_initial_vpcs(&api_service, &seed_data.initial_vpcs).await?;
        }

        if !seed_data.initial_networks.is_empty()
            && db_init::create_initial_networks(&api_service, db_pool, &seed_data.initial_networks)
                .await?
        {
            seeded_networks = Some(seed_data.initial_networks.as_ref());
        }
    }

    if let Some(fnn_config) = carbide_config.fnn.as_ref()
        && let Some(admin) = fnn_config.admin_vpc.as_ref()
        && admin.enabled
    {
        db_init::create_configured_admin_vpc(&api_service, admin.vpc_vni, seeded_networks).await?;
    } else {
        crate::handlers::tenant_prefix_overlap::validate_retained_state(&api_service).await?;
    }
    // Update SVI IP to segments which have VPC attached and type is FNN.
    db_init::update_network_segments_svi_ip(db_pool).await?;

    db_init::store_initial_dpu_agent_upgrade_policy(
        db_pool,
        carbide_config.initial_dpu_agent_upgrade_policy,
    )
    .await?;

    if let Err(error) = update_dpu_loopback_ips_v6(
        db_pool,
        &api_service.resource_pool_registry,
        common_pools,
        &cancel_token,
        &api_service.instrumentation,
    )
    .await
    {
        tracing::error!(
            error = %error,
            "Failed to update IPv6 loopback IPs for DPUs",
        );
    }

    if let Err(e) = carbide_site_explorer::dpu_asn::update_dpu_asns(
        db_pool,
        &api_service.resource_pool_registry,
        common_pools,
        &cancel_token,
    )
    .await
    {
        tracing::warn!(
            error = %e,
            "Failed to update ASN for DPUs",
        );
    }

    let upload_limiter = Arc::new(Semaphore::new(carbide_config.firmware_global.max_uploads));

    // Create state change emitter with DSX Exchange Event Bus hook if enabled
    let state_change_emitter = {
        let mut emitter_builder = StateChangeEmitterBuilder::default();

        if let Some(ref config) = carbide_config.dsx_exchange_event_bus
            && config.enabled
        {
            let options = {
                let defaults = mqttea::client::ClientOptions::default()
                    .with_qos(mqttea::QoS::AtMostOnce)
                    .with_max_packet_size(MAX_PACKET_SIZE);

                if let Some(provider) = crate::auth::mqtt_auth::build_credentials_provider(
                    &config.auth,
                    carbide_secrets::credentials::CredentialKey::MqttAuth {
                        credential_type:
                            carbide_secrets::credentials::MqttCredentialType::DsxExchangeEventBus,
                    },
                    api_service.credential_manager.clone(),
                )
                .await?
                {
                    defaults.with_credentials_provider(provider)
                } else {
                    defaults
                }
            };

            // Suffix the broker-level client identifier so multiple replicas
            // (or a new pod coming up while the old one is still terminating)
            // do not race for the same MQTT session and ping-pong each other
            // off the broker.
            let client_id = mqttea::unique_client_id("carbide-dsx-exchange-event-bus");
            let client = mqttea::MqtteaClient::new(
                &config.mqtt_endpoint,
                config.mqtt_broker_port,
                &client_id,
                Some(options),
                api_service.instrumentation.clone(),
            )
            .map_err(|e| eyre::eyre!("failed to create DSX exchange event bus MQTT client: {e}"))
            .await?;

            client.connect().await.map_err(|e| {
                eyre::eyre!("failed to connect DSX exchange event bus MQTT client: {e}")
            })?;
            client.register_metrics(&meter, "dsx_event_bus");

            tracing::info!(
                mqtt_endpoint = %config.mqtt_endpoint,
                mqtt_broker_port = config.mqtt_broker_port,
                "DSX Exchange Event Bus enabled",
            );

            let bms_client = BmsDsxExchangeHandle::new(
                client.clone(),
                db_pool,
                join_set,
                config.publish_timeout,
                config.queue_capacity,
                &meter,
                cancel_token.clone(),
                api_service.instrumentation.clone(),
            )
            .await?;

            api_service
                .bms_client
                .set(bms_client)
                .map_err(|_| eyre::eyre!("BMS DSX exchange handle already initialized"))?;

            // Periodically re-publish current managed host state so consumers
            // that miss change events can reconcile. A no-op unless enabled.
            ManagedHostStateRepublisher::new(
                client.clone(),
                ManagedHostStateRepublisherParams {
                    instrumentation: api_service.instrumentation.clone(),
                    db_pool: db_pool.clone(),
                    work_lock_manager_handle: work_lock_manager_handle.clone(),
                    topic_prefix: config.topic_prefix.clone(),
                    publish_timeout: config.publish_timeout,
                    config: config.periodic_state_republish.clone(),
                    host_health_config: carbide_config.host_health,
                },
            )
            .start(join_set, cancel_token.clone())?;

            AttestationPublisher::new(
                client.clone(),
                AttestationPublisherParams {
                    instrumentation: api_service.instrumentation.clone(),
                    db_pool: db_pool.clone(),
                    work_lock_manager_handle: work_lock_manager_handle.clone(),
                    topic_prefix: config.topic_prefix.clone(),
                    publish_timeout: config.publish_timeout,
                    republish: config.periodic_state_republish.clone(),
                },
            )
            .start(join_set, cancel_token.clone())?;

            emitter_builder = emitter_builder.hook(Box::new(MqttStateChangeHook::new(
                client,
                join_set,
                config.publish_timeout,
                config.topic_prefix.clone(),
                config.queue_capacity,
                &meter,
                cancel_token.clone(),
                api_service.instrumentation.clone(),
            )));
        }

        emitter_builder.build()
    };

    // Use the hostname as cluster-wide state controller ID
    // The expectation here is that either the host only runs a single
    // carbide instance natively, or - if the multiple instances run as containers
    // - every container gets its own hostname (k8s pod name)
    let state_controller_id = hostname::get()
        .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string().into())
        .to_string_lossy()
        .into_owned();

    // Every controller that records per-object series, in one place so the
    // two hold-period computations below cannot drift apart. The first four
    // also feed the per-object health classification metric.
    let per_object_feeding_controllers = [
        &carbide_config.machine_state_controller.controller,
        &carbide_config.switch_state_controller.controller,
        &carbide_config.rack_state_controller.controller,
        &carbide_config.power_shelf_state_controller.controller,
        &carbide_config.network_segment_state_controller.controller,
        &carbide_config.vpc_prefix_state_controller.controller,
        &carbide_config.extension_service_state_controller.controller,
        &carbide_config.spdm_state_controller.controller,
        &carbide_config.ib_partition_state_controller.controller,
        &carbide_config.nvlink_domain_state_controller.controller,
    ];

    // Cross-controller registry feeding the per-object health and state
    // metrics; shared by every state controller and registered once. The
    // classification gauge keeps its own hold derived only from the four
    // controllers that record it, so tuning an unrelated controller's cadence
    // cannot inflate eviction of the pre-existing main-endpoint metric.
    let classification_hold_time = per_object_feeding_controllers[..4]
        .iter()
        .map(|controller| controller.metric_hold_time)
        .max()
        .unwrap_or_default();
    let per_object_metrics_registry = PerObjectMetricsRegistry::new(
        carbide_config
            .observability
            .per_object_metrics_for_classifications
            .clone(),
        classification_hold_time.saturating_add(std::time::Duration::from_secs(60)),
    );
    per_object_metrics_registry.register(&meter);

    // Hold period for the per-object state/info gauges, which are fed by all
    // state controllers. An object's series is only refreshed after its
    // handler finishes, so the worst-case refresh gap is roughly an iteration
    // interval (with slack) PLUS the longest allowed handler runtime. Note:
    // under fleet backlog the wall-clock iteration can exceed iteration_time;
    // the hold cannot bound that statically.
    let per_object_state_hold_time = per_object_feeding_controllers
        .iter()
        .map(|controller| {
            controller.metric_hold_time.max(
                controller.iteration_time
                    + controller.iteration_time / 3
                    + controller.max_object_handling_time,
            )
        })
        .max()
        .unwrap_or_default()
        .saturating_add(std::time::Duration::from_secs(60));

    // Per-object state progress metrics (opt-in): the state gauges are fed by
    // the generic processors as native collectors on the dedicated per-object
    // Prometheus registry, so they are served from their own endpoint. Object
    // types are filtered via `observability.per_object_state_metrics
    // .object_types` (a config enum, so unknown tokens fail deserialization).
    let per_object_state_metrics = per_object_prometheus_registry
        .as_ref()
        .map(|prometheus_registry| {
            PerObjectStateMetrics::new(
                &per_object_metrics_registry,
                prometheus_registry,
                per_object_state_hold_time,
            )
        })
        .transpose()?;
    let per_object_state_recorder = |object_type: &'static str| -> Option<PerObjectStateRecorder> {
        let metrics = per_object_state_metrics.clone()?;
        carbide_config
            .observability
            .per_object_state_metrics
            .object_types
            .iter()
            .any(|t| t.as_str() == object_type)
            .then_some(PerObjectStateRecorder::new(object_type, metrics))
    };
    // Machine trait/association info series accompany the machine state
    // series, so both are gated by the same recorder.
    let machine_state_recorder = per_object_state_recorder("machine");
    let machine_per_object_info = per_object_prometheus_registry
        .as_ref()
        .filter(|_| machine_state_recorder.is_some())
        .map(|prometheus_registry| {
            MachinePerObjectInfo::new(
                &per_object_metrics_registry,
                prometheus_registry,
                per_object_state_hold_time,
            )
        })
        .transpose()?;

    // The machine state controller and the DPU service sync hold monitor must
    // judge whether a host is past its SLA the same way, so both get these.
    let machine_host_health = carbide_config.host_health;
    let machine_sla_config = model::machine::slas::MachineSlaConfig::new(
        carbide_config.machine_state_controller.failure_retry_time,
    );

    // handles need to be stored in a variable
    // If they are assigned to _ then the destructor will be immediately called
    StateController::<MachineStateControllerIO>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .meter("carbide_machines", meter.clone())
        .filter_metrics_by_existing_object_ids()
        .processor_id(state_controller_id.clone())
        .services(
            MachineStateHandlerServices {
                resource_pool_registry: Arc::new(api_service.resource_pool_registry.clone()),
                instrumentation: api_service.instrumentation.clone(),
                db_pool: db_pool.clone(),
                db_reader: db_pool.clone().into(),
                redfish_client_pool: shared_redfish_pool.clone(),
                bmc_connector: BmcConnector::new_with_direct(
                    shared_redfish_pool.clone(),
                    direct_redfish_pool.clone(),
                    driver_connector.clone(),
                ),
                ipmi_tool: ipmi_tool.clone(),
                site_config: carbide_config.machine_state_handler_site_config().into(),
                component_manager: component_manager.clone().map(Arc::new),
                credential_manager: credential_manager.clone(),
                bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                    db::credential_rotation::CredentialRotationType::Bmc,
                ),
                host_uefi_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                    db::credential_rotation::CredentialRotationType::HostUefi,
                ),
                dpu_uefi_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                    db::credential_rotation::CredentialRotationType::DpuUefi,
                ),
                dpf_per_dpu_bmc_credentials: dpf_sdk
                    .as_ref()
                    .is_some_and(|sdk| sdk.supports_per_dpu_bmc_credentials()),
                dpf_rotation_locks: Some(work_lock_manager_handle.clone()),
                dpu_bmc_service_rotation_gate:
                    carbide_credential_rotation::RotationGate::new_for_family(
                        db::credential_rotation::CredentialRotationType::DpuBmcService,
                    ),
                nic_lockdown_rotation_gate:
                    carbide_credential_rotation::RotationGate::new_for_family(
                        db::credential_rotation::CredentialRotationType::LockdownIkm,
                    ),
                per_object_metrics_registry: per_object_metrics_registry.clone(),
                per_object_info: machine_per_object_info,
            }
            .into(),
        )
        .per_object_state_metrics(machine_state_recorder)
        .iteration_config((&carbide_config.machine_state_controller.controller).into())
        .state_handler(Arc::new(
            MachineStateHandlerBuilder::builder(api_service.instrumentation.clone())
                .dpu_up_threshold(carbide_config.machine_state_controller.dpu_up_threshold)
                .dpu_nic_firmware_reprovision_update_enabled(
                    carbide_config
                        .dpu_config
                        .dpu_nic_firmware_reprovision_update_enabled,
                )
                .dpu_enable_secure_boot(carbide_config.dpu_config.dpu_enable_secure_boot)
                .dpu_wait_time(carbide_config.machine_state_controller.dpu_wait_time)
                .power_down_wait(carbide_config.machine_state_controller.power_down_wait)
                .failure_retry_time(carbide_config.machine_state_controller.failure_retry_time)
                .scout_reporting_timeout(
                    carbide_config
                        .machine_state_controller
                        .scout_reporting_timeout,
                )
                .waiting_for_measurements_timeout(
                    carbide_config
                        .machine_state_controller
                        .waiting_for_measurements_timeout,
                )
                .uefi_boot_wait(carbide_config.machine_state_controller.uefi_boot_wait)
                .hardware_models(carbide_config.get_firmware_config())
                .firmware_downloader(&downloader)
                .attestation_enabled(carbide_config.attestation_enabled)
                .upload_limiter(upload_limiter.clone())
                .machine_validation_config(carbide_config.machine_validation_config.clone())
                .common_pools(common_pools.clone())
                .bom_validation(carbide_config.bom_validation)
                .no_firmware_update_reset_retries(carbide_config.firmware_global.no_reset_retries)
                .instance_autoreboot_period(
                    carbide_config
                        .machine_updater
                        .instance_autoreboot_period
                        .clone(),
                )
                .credential_reader(api_service.credential_manager.clone())
                .power_options_config(carbide_config.power_manager_options.clone().into())
                .dpf_sdk(dpf_sdk.clone())
                .build(),
        ))
        .io(Arc::new(MachineStateControllerIO {
            host_health: machine_host_health,
            sla_config: machine_sla_config.clone(),
        }))
        .state_change_emitter(state_change_emitter)
        .build_and_spawn(join_set, cancel_token.clone())
        .expect("Unable to build MachineStateController");

    let sc_pool_vlan_id = common_pools.ethernet.pool_vlan_id.clone();
    let sc_pool_vni = common_pools.ethernet.pool_vni.clone();

    let ns_builder = StateController::<NetworkSegmentStateControllerIO>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .meter("carbide_network_segments", meter.clone())
        .processor_id(state_controller_id.clone())
        .services(
            NetworkSegmentStateHandlerServices {
                instrumentation: api_service.instrumentation.clone(),
                db_pool: db_pool.clone(),
                resource_pool_registry: Arc::new(api_service.resource_pool_registry.clone()),
            }
            .into(),
        );
    ns_builder
        .per_object_state_metrics(per_object_state_recorder("network_segment"))
        .iteration_config((&carbide_config.network_segment_state_controller.controller).into())
        .state_handler(Arc::new(NetworkSegmentStateHandler::new(
            carbide_config
                .network_segment_state_controller
                .network_segment_drain_time,
            sc_pool_vlan_id,
            sc_pool_vni,
        )))
        .build_and_spawn(join_set, cancel_token.clone())
        .expect("Unable to build NetworkSegmentController");

    StateController::<crate::site_prefix_controller::SitePrefixReadiness>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .processor_id(state_controller_id.clone())
        .services(Arc::new(db_pool.clone()))
        .state_handler(Arc::new(
            crate::site_prefix_controller::SitePrefixReadiness {
                vpc_isolation_behavior: carbide_config.vpc_isolation_behavior,
            },
        ))
        .build_and_spawn(join_set, cancel_token.clone())?;

    StateController::<crate::vpc_peering_controller::VpcPeeringDeletion>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .processor_id(state_controller_id.clone())
        .services(Arc::new(db_pool.clone()))
        .state_handler(Arc::new(crate::vpc_peering_controller::VpcPeeringDeletion))
        .build_and_spawn(join_set, cancel_token.clone())?;

    StateController::<VpcPrefixStateControllerIO>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .meter("carbide_vpc_prefixes", meter.clone())
        .processor_id(state_controller_id.clone())
        .services(
            VpcPrefixStateHandlerServices {
                db_pool: db_pool.clone(),
            }
            .into(),
        )
        .per_object_state_metrics(per_object_state_recorder("vpc_prefix"))
        .iteration_config((&carbide_config.vpc_prefix_state_controller.controller).into())
        .state_handler(Arc::new(VpcPrefixStateHandler::new(
            carbide_config
                .vpc_prefix_state_controller
                .vpc_prefix_drain_time,
        )))
        .build_and_spawn(join_set, cancel_token.clone())
        .expect("Unable to build VpcPrefixStateController");

    StateController::<ExtensionServiceStateControllerIO>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .meter("carbide_extension_services", meter.clone())
        .processor_id(state_controller_id.clone())
        .services(
            ExtensionServiceStateHandlerServices {
                db_pool: db_pool.clone(),
                dpf_sdk: dpf_sdk.clone(),
                service_vpc: service_vpc_registration_config(carbide_config)?,
            }
            .into(),
        )
        .per_object_state_metrics(per_object_state_recorder("extension_service"))
        .iteration_config((&carbide_config.extension_service_state_controller.controller).into())
        .state_handler(Arc::new(ExtensionServiceStateHandler))
        .build_and_spawn(join_set, cancel_token.clone())
        .expect("Unable to build ExtensionServiceStateController");

    if carbide_config.spdm.enabled {
        let Some(nras_config) = carbide_config.spdm.nras_config.clone() else {
            return Err(eyre::eyre!(
                "SPDM attestation is enabled but NRAS config is missing!!"
            ));
        };

        let verifier = Arc::new(VerifierImpl::new(api_service.instrumentation.clone()));

        StateController::<SpdmStateControllerIO>::builder()
            .database(
                db_pool.clone(),
                work_lock_manager_handle.clone(),
                &api_service.instrumentation,
            )
            .meter("carbide_spdm_attestation", meter.clone())
            .processor_id(state_controller_id.clone())
            .services(
                SpdmStateHandlerServices {
                    instrumentation: api_service.instrumentation.clone(),
                    db_pool: db_pool.clone(),
                    bmc_connector: BmcConnector::new(
                        shared_redfish_pool.clone(),
                        driver_connector.clone(),
                    ),
                }
                .into(),
            )
            .per_object_state_metrics(per_object_state_recorder("spdm_attestation"))
            .iteration_config((&carbide_config.spdm_state_controller.controller).into())
            .state_handler(Arc::new(SpdmAttestationStateHandler::new(
                verifier,
                nras_config,
                carbide_config.spdm_state_controller.cancellation_timeout,
            )))
            .build_and_spawn(join_set, cancel_token.clone())
            .expect("Unable to build SpdmStateController");
    }

    StateController::<IBPartitionStateControllerIO>::builder()
        .io(Arc::new(IBPartitionStateControllerIO::new(
            api_service.instrumentation.clone(),
        )))
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .meter("carbide_ib_partitions", meter.clone())
        .processor_id(state_controller_id.clone())
        .services(
            IBPartitionStateHandlerServices {
                instrumentation: api_service.instrumentation.clone(),
                db_pool: db_pool.clone(),
                ib_fabric_manager: ib_fabric_manager.clone(),
                ib_pools: common_pools.infiniband.clone(),
                resource_pool_registry: Arc::new(api_service.resource_pool_registry.clone()),
            }
            .into(),
        )
        .per_object_state_metrics(per_object_state_recorder("ib_partition"))
        .iteration_config((&carbide_config.ib_partition_state_controller.controller).into())
        .state_handler(Arc::new(IBPartitionStateHandler::default()))
        .build_and_spawn(join_set, cancel_token.clone())
        .expect("Unable to build IBPartitionStateController");

    StateController::<PowerShelfStateControllerIO>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .meter("carbide_power_shelves", meter.clone())
        .processor_id(state_controller_id.clone())
        .services(
            PowerShelfStateHandlerServices {
                instrumentation: api_service.instrumentation.clone(),
                db_pool: db_pool.clone(),
                component_manager: component_manager.clone().map(Arc::new),
                credential_manager: credential_manager.clone(),
                per_object_metrics_registry: per_object_metrics_registry.clone(),
                rack_firmware_reprovisioning_enabled: carbide_config
                    .power_shelf_state_controller
                    .rack_firmware_reprovisioning_enabled,
                bmc_connector: BmcConnector::new_with_direct(
                    shared_redfish_pool.clone(),
                    direct_redfish_pool.clone(),
                    driver_connector.clone(),
                ),
                bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                    db::credential_rotation::CredentialRotationType::Bmc,
                ),
                bmc_rotation_enabled: carbide_config.bmc_rotation_enabled,
            }
            .into(),
        )
        .per_object_state_metrics(per_object_state_recorder("power_shelf"))
        .iteration_config((&carbide_config.power_shelf_state_controller.controller).into())
        .state_handler(Arc::new(PowerShelfStateHandler::default()))
        .build_and_spawn(join_set, cancel_token.clone())
        .expect("Unable to build PowerShelfStateController");

    StateController::<RackStateControllerIO>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .meter("carbide_racks", meter.clone())
        .processor_id(state_controller_id.clone())
        .services(
            RackStateHandlerServices {
                instrumentation: api_service.instrumentation.clone(),
                db_pool: db_pool.clone(),
                site_config: RackConfig {
                    rms: carbide_config.rms.clone(),
                    rack_profiles: carbide_config.rack_profiles.clone(),
                }
                .into(),
                nvos_update_manager: nvos_update_manager.clone(),
                rack_firmware_update_manager: rack_firmware_update_manager.clone(),
                credential_manager: credential_manager.clone(),
                component_manager: component_manager.clone().map(Arc::new),
                switch_mtls_services: carbide_config
                    .switch_state_controller
                    .switch_mtls_services
                    .clone(),
                firmware_object_fetcher: firmware_object_fetcher.clone(),
                per_object_metrics_registry: per_object_metrics_registry.clone(),
            }
            .into(),
        )
        .per_object_state_metrics(per_object_state_recorder("rack"))
        .iteration_config((&carbide_config.rack_state_controller.controller).into())
        .state_handler(Arc::new(RackStateHandler::default()))
        .build_and_spawn(join_set, cancel_token.clone())
        .expect("Unable to build RackStateController");

    if carbide_config.managed_domain {
        join_set
            .build_task()
            .name("nvlink_domain_default_reconciler")
            .spawn(carbide_nvlink_domain_controller::reconcile_default_domains(
                db_pool.clone(),
                carbide_config
                    .nvlink_domain_state_controller
                    .controller
                    .iteration_time,
                cancel_token.clone(),
            ))?;
    }
    StateController::<NvLinkDomainStateControllerIO>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .meter("carbide_nvlink_domains", meter.clone())
        .processor_id(state_controller_id.clone())
        .services(Arc::new(NvLinkDomainStateHandlerServices {
            db_pool: db_pool.clone(),
            rack_profiles: Arc::new(carbide_config.rack_profiles.clone()),
            firmware_object_fetcher: firmware_object_fetcher.clone(),
            credential_manager: credential_manager.clone(),
            rack_firmware_update_manager: rack_firmware_update_manager.clone(),
            nvos_update_manager: nvos_update_manager.clone(),
            component_manager: component_manager.clone().map(Arc::new),
            switch_mtls_services: carbide_config
                .switch_state_controller
                .switch_mtls_services
                .clone(),
        }))
        .per_object_state_metrics(per_object_state_recorder("nvlink_domain"))
        .iteration_config((&carbide_config.nvlink_domain_state_controller.controller).into())
        .state_handler(Arc::new(NvLinkDomainStateHandler))
        .build_and_spawn(join_set, cancel_token.clone())
        .expect("Unable to build NvLinkDomainStateController");

    StateController::<SwitchStateControllerIO>::builder()
        .database(
            db_pool.clone(),
            work_lock_manager_handle.clone(),
            &api_service.instrumentation,
        )
        .meter("carbide_switches", meter.clone())
        .processor_id(state_controller_id.clone())
        .services(
            SwitchStateHandlerServices {
                instrumentation: api_service.instrumentation.clone(),
                db_pool: db_pool.clone(),
                component_manager: component_manager.clone().map(Arc::new),
                credential_manager: credential_manager.clone(),
                switch_mtls_services: carbide_config
                    .switch_state_controller
                    .effective_switch_mtls_services_as_i32(),
                per_object_metrics_registry: per_object_metrics_registry.clone(),
                bmc_connector: BmcConnector::new_with_direct(
                    shared_redfish_pool.clone(),
                    direct_redfish_pool.clone(),
                    driver_connector.clone(),
                ),
                bmc_rotation_gate: carbide_credential_rotation::RotationGate::new_for_family(
                    db::credential_rotation::CredentialRotationType::Bmc,
                ),
                bmc_rotation_enabled: carbide_config.bmc_rotation_enabled,
                // Probe only where the site enabled switch reachability checks.
                nvos_prober: match carbide_config
                    .nvlink_config
                    .as_ref()
                    .filter(|config| config.switch_reachability_enabled())
                {
                    Some(config) => Arc::new(carbide_switch_controller::context::TcpNvosProber {
                        port: config.switch_reachability.nvos_port,
                        timeout: config.switch_reachability.probe_timeout,
                    }),
                    None => Arc::new(carbide_switch_controller::context::SkipNvosProbe),
                },
            }
            .into(),
        )
        .per_object_state_metrics(per_object_state_recorder("switch"))
        .iteration_config((&carbide_config.switch_state_controller.controller).into())
        .state_handler(Arc::new(SwitchStateHandler::default()))
        .build_and_spawn(join_set, cancel_token.clone())
        .expect("Unable to build SwitchStateController");

    IbFabricMonitor::new(
        db_pool.clone(),
        if ib_config.enabled {
            carbide_config.ib_fabrics.clone()
        } else {
            Default::default()
        },
        meter.clone(),
        ib_fabric_manager.clone(),
        carbide_config.host_health,
        work_lock_manager_handle.clone(),
        api_service.instrumentation.clone(),
    )
    .start(join_set, cancel_token.clone())?;

    NvLinkManager::new(NvLinkManagerArgs {
        db_pool: db_pool.clone(),
        nmxc_client_pool: api_service.nmxc_client_pool.clone(),
        meter: meter.clone(),
        instrumentation: api_service.instrumentation.clone(),
        config: carbide_config.nvlink_config.clone().unwrap_or_default(),
        host_health: carbide_config.host_health,
        component_manager: api_service.component_manager.clone().map(Arc::new),
        work_lock_manager_handle: work_lock_manager_handle.clone(),
    })
    .start(join_set, cancel_token.clone())?;

    if carbide_config.is_ewethers_enabled() {
        let subnet_ip = carbide_config.get_dpa_subnet_ip()?;

        let subnet_mask = carbide_config.get_dpa_subnet_mask()?;

        if !carbide_config.is_svpc_enabled() && !carbide_config.is_astra_enabled() {
            tracing::info!(
                "No EastWest Ethernets config is enabled but neither SVPC nor Astra is enabled. Skipping DPA setup."
            );
        }

        let mut info: DpaInfo = DpaInfo {
            subnet_ip,
            subnet_mask,
            mqtt_client: None,
        };

        if carbide_config.is_svpc_enabled() {
            let svpc_mqtt_client =
                start_svpc_handler(join_set, api_service.clone(), cancel_token.clone()).await?;
            svpc_mqtt_client.register_metrics(&meter, "dpa");

            info.mqtt_client = Some(svpc_mqtt_client);

            tracing::info!("SVPC MQTT client started for SVPC");
        }

        if carbide_config.is_svpc_enabled() || carbide_config.is_astra_enabled() {
            let dpa_info = Arc::new(info);

            DpaMonitor::new(
                db_pool.clone(),
                dpa_info,
                meter.clone(),
                carbide_config.ewethers_config.clone().unwrap_or_default(),
                carbide_config.host_health,
                work_lock_manager_handle.clone(),
                api_service.instrumentation.clone(),
            )
            .start(join_set, cancel_token.clone())?;

            tracing::info!(
                "EastWest Ethernets monitor started for fabrics: subnet_ip: {:#?} subnet_mask: {:#?}",
                subnet_ip,
                subnet_mask
            );
        }
    }

    let site_explorer_config = {
        let mut config = carbide_config.site_explorer.clone();
        // `retained_boot_interface_window` is a single top-level knob
        // (retention spans DHCP, deletion, and ingestion -- it isn't a
        // site-explorer feature). Site-explorer's copy is `#[serde(skip)]`,
        // so it can't be set under `[site_explorer]`; this hand-off is the
        // only way the value gets in, sparing a constructor parameter
        // through `SiteExplorer::new` and every test fixture.
        config.retained_boot_interface_window = carbide_config.retained_boot_interface_window;
        config.bf4_host_pf_alignment_enabled = carbide_config.bf4_host_pf_alignment_enabled;
        config.admin_fnn_enabled = carbide_config
            .fnn
            .as_ref()
            .and_then(|fnn| fnn.admin_vpc.as_ref())
            .is_some_and(|admin| admin.enabled);
        if let Some(window) = config.retained_boot_interface_window {
            tracing::info!(
                window_seconds = window.num_seconds(),
                "retained_boot_interface_window configured; retained boot interface \
                 records expire instead of waiting forever"
            );
        }
        config
    };
    let bmc_credential_reconciler = Arc::new(carbide_site_explorer::BmcCredentialReconciler::new(
        bmc_client.clone(),
        Some(db_pool.clone()),
        api_service.instrumentation.clone(),
        dpf_sdk
            .as_ref()
            .is_some_and(|sdk| sdk.supports_per_dpu_bmc_credentials()),
    ));
    let mut site_explorer = SiteExplorer::new(
        db_pool.clone(),
        site_explorer_config,
        meter.clone(),
        endpoint_exploration_service.clone(),
        bmc_credential_reconciler,
        bmc_client.clone(),
        api_service.resource_pool_registry.clone(),
        common_pools.clone(),
        work_lock_manager_handle.clone(),
        carbide_config.rack_profiles.clone(),
        site_explorer_machine_info_provider,
        credential_manager.clone(),
        carbide_config.dpf.enabled && dpf_sdk.is_some(),
        api_service.instrumentation.clone(),
    );
    if let Some(sdk) = dpf_sdk {
        let sdk = sdk.clone();
        site_explorer = site_explorer.with_dpf_recovery(
            bmc_client,
            Box::new(move |node_id, device_id| {
                let sdk = sdk.clone();
                Box::pin(async move {
                    sdk.bmc_credential_resources_gone(&node_id, &device_id)
                        .await
                        .map_err(|_| "could not verify DPF resource drain".to_string())
                })
            }),
        );
    }
    site_explorer.start(join_set, cancel_token.clone())?;

    MachineUpdateManager::new(
        db_pool.clone(),
        carbide_config.clone(),
        meter.clone(),
        work_lock_manager_handle.clone(),
        dpf_sdk.clone(),
        api_service.instrumentation.clone(),
    )
    .start(join_set, cancel_token.clone())?;

    let preingestion_manager = PreingestionManager::new(
        db_pool.clone(),
        carbide_config.preingestion_manager(),
        shared_redfish_pool.clone(),
        meter.clone(),
        Some(downloader.clone()),
        Some(upload_limiter),
        Some(api_service.credential_manager.clone()),
        work_lock_manager_handle.clone(),
        carbide_config.ntp_servers.clone(),
        api_service.instrumentation.clone(),
    )
    .with_driver_connector(driver_connector.clone());

    let preingestion_manager = match component_manager.as_ref() {
        Some(manager) => preingestion_manager.with_component_manager(
            Arc::new(manager.clone()),
            credential_manager.clone(),
            carbide_config
                .switch_state_controller
                .effective_switch_mtls_services_as_i32(),
            SwitchFirmwareDependencies {
                rack_profiles: carbide_config.rack_profiles.clone(),
                firmware_object_fetcher: firmware_object_fetcher.clone(),
                rack_firmware_update_manager: rack_firmware_update_manager.clone(),
                nvos_update_manager: nvos_update_manager.clone(),
            },
        ),
        None => preingestion_manager,
    };

    let preingestion_manager = match component_manager.as_ref() {
        Some(manager)
            if manager.compute_tray.backend()
                == component_manager::compute_tray_manager::Backend::Rms =>
        {
            preingestion_manager.with_rack_firmware(
                carbide_config.rack_profiles.clone(),
                manager.compute_tray.clone(),
                firmware_object_fetcher.clone(),
            )
        }
        _ => preingestion_manager,
    };

    preingestion_manager.start(join_set, cancel_token.clone())?;

    MeasuredBootMetricsCollector::new(
        db_pool.clone(),
        carbide_config.measured_boot_collector.clone(),
        meter.clone(),
        api_service.instrumentation.clone(),
    )
    .start(join_set, cancel_token.clone())?;

    // Started with or without DPF: a site that has none never records a hold,
    // and reports zero rather than no series.
    DpuServiceSyncHoldMonitor::new(
        db_pool.clone(),
        &meter,
        machine_host_health,
        machine_sla_config,
    )
    .start(join_set, cancel_token.clone())?;

    // we need to create ek_cert_status entries for all existing machines
    attestation::backfill_ek_cert_status_for_existing_machines(db_pool).await?;

    crate::machine_validation::MachineValidationManager::new(
        db_pool.clone(),
        carbide_config.machine_validation_config.clone(),
        meter.clone(),
        api_service.instrumentation.clone(),
    )
    .start(join_set, cancel_token.clone())?;

    apply_config_on_startup(&api_service, &carbide_config.machine_validation_config).await?;

    tracing::info!("initialize_and_start_controllers: all controllers initialized and started");

    Ok(())
}

/// With SPDM off, clears the site's attestation state; with SPDM on, records
/// `SpdmEnabled` for machines whose last message is `SpdmDisabled`.
async fn spdm_startup_check(
    db_pool: &sqlx::PgPool,
    spdm_enabled: bool,
) -> Result<(), CarbideError> {
    let mut txn = db_pool.txn_begin().await?;
    if !spdm_enabled {
        let machine_ids = db::attestation::health::clear_when_spdm_disabled(&mut txn).await?;
        txn.commit().await?;
        if !machine_ids.is_empty() {
            tracing::info!(
                machine_count = machine_ids.len(),
                "Cleared attestation results, standing waivers, scheduling decisions, and attestation health alerts because SPDM is disabled",
            );
        }
    } else {
        let machine_ids = db::attestation::message::record_when_spdm_enabled(&mut txn).await?;
        txn.commit().await?;
        if !machine_ids.is_empty() {
            tracing::info!(
                machine_count = machine_ids.len(),
                "Recorded attestation messages because SPDM is enabled again",
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    use carbide_dpf::DpfError;
    use carbide_machine_controller::dpf::MockDpfOperations;
    use carbide_network::virtualization::VpcVirtualizationType;
    use carbide_test_support::Outcome::{FailsWith, Yields};
    use carbide_test_support::{Case, check_cases, value_scenarios};
    use figment::Figment;
    use figment::providers::{Format, Toml};
    use model::extension_service::ServiceVpcAddressFamily;
    use model::network_segment::{NetworkDefinition, NetworkDefinitionSegmentType};
    use model::resource_pool::ResourcePoolType;
    use model::resource_pool::define::ResourcePoolDef;

    use super::*;
    use crate::cfg::file::{
        CarbideConfig, DpfInterfaceIdentity, HostInterceptBridging, HostRepresentorBridgingConfig,
        InitialObjectsConfig, VmaasConfig, default_hbn_bridge,
    };
    use crate::cfg::load::parse_carbide_config;

    /// Verifies `dhcp_on_all_static_vfs` claims VF0-VF15 with HBN and DHCP only for opted-in
    /// static BF3 and generic-BF4 inventories, and that the omitted setting keeps the established
    /// VF0-VF13 HBN layout with its VF0-VF7 DHCP subset.
    #[test]
    fn dpf_dhcp_on_all_static_vfs_extends_only_opted_in_static_inventories() {
        use carbide_dpf::types::{DHCP_SERVER_SERVICE_NAME, DOCA_HBN_SERVICE_NAME};

        let vfs_with =
            |interfaces: &[carbide_dpf::types::DpuServiceInterfaceTemplateDefinition],
             service_name: &str| {
                interfaces
                    .iter()
                    .filter(|interface| {
                        interface.name.starts_with("pf0vf")
                            && interface
                                .chained_svc_if
                                .iter()
                                .flatten()
                                .any(|(service, _)| service == service_name)
                    })
                    .count()
            };

        // (config, HBN VFs, DHCP VFs)
        for (input, hbn_vfs, dhcp_vfs) in [
            ("", 14, 8),
            ("dhcp_on_all_static_vfs = false", 14, 8),
            ("dhcp_on_all_static_vfs = true", 16, 16),
        ] {
            let mut config = crate::test_support::default_config::get();
            config.dpf = toml::from_str(input).unwrap();
            for deployment_type in [DpuDeploymentType::Bf3, DpuDeploymentType::Bf4Generic] {
                let (interfaces, _) = build_dpf_interfaces_and_services(
                    &config,
                    &config.dpf.deployments.bf3,
                    deployment_type,
                    ServiceVpcSlots::default(),
                    None,
                );
                assert_eq!(
                    (
                        vfs_with(&interfaces, DOCA_HBN_SERVICE_NAME),
                        vfs_with(&interfaces, DHCP_SERVER_SERVICE_NAME),
                    ),
                    (hbn_vfs, dhcp_vfs),
                    "{input:?} {deployment_type:?}"
                );
            }
        }
    }

    /// Verifies startup rejects `dhcp_on_all_static_vfs` with a pool that cannot hold the claimed
    /// endpoints, and accepts the documented configuration.
    #[test]
    fn dpf_dhcp_on_all_static_vfs_is_validated_at_startup() {
        let build = |pool: u32| {
            let mut config = minimal_carbide_config();
            config.dpf.dhcp_on_all_static_vfs = true;
            config.dpf.pf_total_sf_reserved = pool;
            build_dpf_init_config(
                &config,
                &config.dpf.deployments.bf3,
                DpuDeploymentType::Bf3,
                None,
                ServiceVpcSlots::default(),
                None,
            )
        };

        // BF3 chains 37 endpoints with the setting, so smaller pools fail before any write.
        for pool in [30, 36] {
            let error = build(pool).expect_err("a pool below BF3's 37 endpoints must fail");
            assert!(
                error
                    .to_string()
                    .contains("configured DPF managed SFs (37)"),
                "{error}"
            );
        }
        build(48).expect("the documented 48-SF pool must be accepted");
    }

    #[test]
    fn dpf_multi_cluster_support_reaches_all_helm_templates() {
        use carbide_dpf::types::{
            DHCP_SERVER_SERVICE_NAME, DOCA_HBN_SERVICE_NAME, DPU_AGENT_SERVICE_NAME,
            DTS_SERVICE_NAME, FMDS_SERVICE_NAME, OTEL_COLLECTOR_SERVICE_NAME,
        };

        for (input, expected) in [
            ("", false),
            ("multiClusterSupport = false", false),
            ("multiClusterSupport = true", true),
        ] {
            let mut config = crate::test_support::default_config::get();
            config.dpf = toml::from_str(input).unwrap();
            let services = &mut config.dpf.services;
            for service in [
                &mut services.dhcp_server,
                &mut services.dpu_agent,
                &mut services.fmds,
                &mut services.otel,
            ] {
                service.extra_helm_values = serde_json::json!({
                    "multiClusterSupport": !expected,
                    "dpf": { "preserved": "value" }
                })
                .as_object()
                .cloned();
            }
            for service in [&mut services.doca_hbn, &mut services.dts] {
                service.extra_helm_values = serde_json::json!({
                    "service": {
                        "nameSource": if expected { "release" } else { "dpuService" },
                        "type": "ClusterIP"
                    }
                })
                .as_object()
                .cloned();
            }
            let (_, services) = build_dpf_interfaces_and_services(
                &config,
                &config.dpf.deployments.bf3,
                DpuDeploymentType::Bf3,
                ServiceVpcSlots::default(),
                None,
            );
            let templates: Vec<_> = services
                .iter()
                .map(|service| carbide_dpf::build_service_template(service, "test-ns", "bf3"))
                .collect();
            assert_eq!(templates.len(), 6, "{input}");
            assert_eq!(
                templates
                    .iter()
                    .map(|template| template.spec.deployment_service_name.as_str())
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from([
                    DHCP_SERVER_SERVICE_NAME,
                    DOCA_HBN_SERVICE_NAME,
                    DPU_AGENT_SERVICE_NAME,
                    DTS_SERVICE_NAME,
                    FMDS_SERVICE_NAME,
                    OTEL_COLLECTOR_SERVICE_NAME,
                ]),
                "{input}"
            );
            for template in templates {
                let name = template.spec.deployment_service_name;
                let values = template.spec.helm_chart.values.unwrap();
                if matches!(name.as_str(), DOCA_HBN_SERVICE_NAME | DTS_SERVICE_NAME) {
                    assert_eq!(
                        values["service"]["nameSource"],
                        if expected { "dpuService" } else { "release" },
                        "{input}: {name}"
                    );
                    assert_eq!(values["service"]["type"], "ClusterIP", "{input}: {name}");
                } else {
                    assert_eq!(values["multiClusterSupport"], expected, "{input}: {name}");
                    assert_eq!(values["dpf"]["preserved"], "value", "{input}: {name}");
                }
            }
        }
    }

    /// The startup factory shares configured capacity across legacy and NIC transfers.
    #[tokio::test]
    async fn firmware_delivery_factory_shares_the_configured_transfer_pool() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::routing::get;
        use carbide_firmware::{ArtifactStatus, CacheLookup};
        use sha2::{Digest, Sha256};
        use tokio::io::AsyncReadExt;
        use tokio::sync::Notify;

        tokio::time::timeout(Duration::from_secs(10), async {
            let directory = tempfile::tempdir().expect("firmware cache directory");
            let mut config = FirmwareGlobal::test_default();
            config.downloads.max_concurrent_downloads = 1;
            // A default downloader's byte ceiling cannot fit this small cache.
            config.downloads.max_download_bytes = 8;
            config.nic_firmware_cache_capacity_bytes = 16;
            config.firmware_download_cache_directory = directory.path().join("cache");
            let cancel = CancellationToken::new();
            let mut tasks = JoinSet::new();
            let (downloader, cache) = create_firmware_delivery(
                &config,
                cancel.clone(),
                &mut tasks,
                carbide_instrument::Instrumentation::from_meter_provider(
                    &opentelemetry::metrics::noop::NoopMeterProvider::new(),
                ),
            )
            .expect("production firmware delivery composition");
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let legacy_started = started.clone();
            let legacy_release = release.clone();
            let nic_requests = Arc::new(AtomicUsize::new(0));
            let observed_nic_requests = nic_requests.clone();
            let routes = axum::Router::new()
                .route(
                    "/legacy",
                    get(move || {
                        let started = legacy_started.clone();
                        let release = legacy_release.clone();
                        async move {
                            started.notify_one();
                            release.notified().await;
                            "legacy"
                        }
                    }),
                )
                .route(
                    "/nic",
                    get(move || {
                        observed_nic_requests.fetch_add(1, Ordering::SeqCst);
                        async { "nic" }
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("firmware source listener");
            let address = listener.local_addr().unwrap();
            let server_cancel = cancel.clone();
            let server = tokio::spawn(async move {
                axum::serve(listener, routes)
                    .with_graceful_shutdown(server_cancel.cancelled_owned())
                    .await
            });
            let legacy_path = directory.path().join("legacy.bin");
            let legacy_url = format!("http://{address}/legacy");
            assert_eq!(
                downloader.available(&legacy_path, &legacy_url, "").await,
                ArtifactStatus::Downloading
            );
            started.notified().await;

            // A separate NIC pool would reserve disk before returning Pending.
            // The held legacy request must prevent even that physical work.
            let source = format!("http://{address}/nic").parse().unwrap();
            let digest = hex::encode(Sha256::digest(b"nic")).parse().unwrap();
            let retained = HashSet::from([digest]);
            assert!(matches!(
                cache.open(&source, digest, &retained).await.unwrap(),
                CacheLookup::Pending
            ));
            assert!(!config.firmware_download_cache_directory.exists());
            assert_eq!(nic_requests.load(Ordering::SeqCst), 0);

            release.notify_one();
            loop {
                match downloader.available(&legacy_path, &legacy_url, "").await {
                    ArtifactStatus::Available => break,
                    ArtifactStatus::Downloading => tokio::task::yield_now().await,
                    ArtifactStatus::Failed { error } => panic!("legacy transfer failed: {error}"),
                }
            }
            assert_eq!(tokio::fs::read(&legacy_path).await.unwrap(), b"legacy");
            let mut artifact = loop {
                match cache.open(&source, digest, &retained).await.unwrap() {
                    CacheLookup::Ready(artifact) => break artifact,
                    CacheLookup::Pending => tokio::task::yield_now().await,
                }
            };
            let mut bytes = Vec::new();
            artifact.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"nic");
            assert!(config.firmware_download_cache_directory.is_dir());
            assert_eq!(nic_requests.load(Ordering::SeqCst), 1);
            drop(artifact);
            cancel.cancel();
            while let Some(result) = tasks.join_next().await {
                result.expect("firmware cache owner stops");
            }
            server.await.unwrap().unwrap();
        })
        .await
        .expect("firmware pool contention and recovery are independently bounded");
    }

    /// Verifies disabled DPF bypasses malformed platform values, absent packaged chart metadata, and
    /// resource construction because these inputs are irrelevant until DPF management is enabled.
    #[tokio::test]
    async fn disabled_dpf_bypasses_platform_service_vpc_ipv4_initialization() {
        // Leave a malformed explicit platform control dormant behind disabled DPF.
        let mut config = crate::test_support::default_config::get();
        config.dpf.enabled = false;
        config.dpf.services.dhcp_server.extra_helm_values = serde_json::json!({
            "serviceVpcNetworks": {
                "ipv4": {
                    "enabled": "true",
                }
            }
        })
        .as_object()
        .cloned();

        // Record polling separately so an early return cannot hide unwanted resource construction.
        let mut resources_polled = false;
        let resource_initialization = async {
            resources_polled = true;
            Err::<Arc<dyn DpfOperations>, eyre::Report>(eyre::eyre!(
                "DPF resource construction sentinel"
            ))
        };

        // Omit the packaged chart version while invoking the disabled startup branch.
        let initialized_dpf_sdk = initialize_dpf_sdk(&config, "", resource_initialization)
            .await
            .expect("disabled DPF must ignore platform management and resource construction");

        // Disabled startup returns no operations without touching the resource future.
        assert!(initialized_dpf_sdk.is_none());
        assert!(!resources_polled);
    }

    /// Verifies DPF startup validates platform management before resource initialization because
    /// malformed controls must not construct a Kubernetes client or write CRs.
    #[tokio::test]
    async fn dpf_resource_initialization_validates_platform_service_vpc_ipv4() {
        // Use a malformed explicit control so production selection must reject the configuration.
        let mut config = crate::test_support::default_config::get();
        config.dpf.enabled = true;
        config.dpf.services.dhcp_server.extra_helm_values = serde_json::json!({
            "serviceVpcNetworks": {
                "ipv4": {
                    "enabled": "true",
                }
            }
        })
        .as_object()
        .cloned();

        // Record polling so validation must stop startup before resource construction runs.
        let mut resources_polled = false;
        let resource_initialization = async {
            resources_polled = true;
            Err::<Arc<dyn DpfOperations>, eyre::Report>(eyre::eyre!(
                "DPF resource construction sentinel"
            ))
        };

        // Invoke the production coordinator and require its field-specific validation failure.
        let error = initialize_dpf_sdk(&config, "test-platform-version", resource_initialization)
            .await
            .expect_err("malformed platform management must stop DPF initialization");

        // The diagnostic and untouched future prove validation stopped resource construction.
        assert!(!resources_polled);
        let message = error.to_string();
        assert!(
            message.contains("serviceVpcNetworks.ipv4.enabled must be a Boolean"),
            "{message}"
        );
    }

    /// Verifies DPF startup with omitted platform management performs no DPUService I/O because
    /// legacy deployment-only sites must leave any stable object untouched.
    #[tokio::test]
    async fn platform_service_vpc_ipv4_startup_omission_performs_no_dpf_io() {
        // Enable DPF while omitting the tri-state platform control.
        let mut config = crate::test_support::default_config::get();
        config.dpf.enabled = true;
        config.dpf.services.dhcp_server.extra_helm_values = None;

        // Reject every platform DPUService operation so any omitted-path I/O fails the test.
        let mut dpf_sdk = MockDpfOperations::new();
        dpf_sdk.expect_get_dpu_service().times(0);
        dpf_sdk.expect_create_dpu_service().times(0);
        dpf_sdk.expect_patch_dpu_service().times(0);
        dpf_sdk.expect_delete_dpu_service().times(0);
        let dpf_sdk = Arc::new(dpf_sdk) as Arc<dyn DpfOperations>;

        // Complete startup without a configured platform release.
        let initialized_dpf_sdk =
            initialize_dpf_sdk(&config, "test-platform-version", async move { Ok(dpf_sdk) })
                .await
                .expect("omitted platform management must remain free of DPUService I/O");

        // Confirm omission still returns the initialized DPF operations.
        assert!(initialized_dpf_sdk.is_some());
    }

    /// Verifies successful DPF startup reconciles the platform release selected from production
    /// configuration because explicit management must not disappear between parsing and startup.
    #[tokio::test]
    async fn platform_service_vpc_ipv4_startup_reconciles_selected_release() {
        // Enable explicit platform management through the same configuration consumed at startup.
        let mut config = crate::test_support::default_config::get();
        config.dpf.enabled = true;
        config.dpf.services.dhcp_server.extra_helm_values = serde_json::json!({
            "serviceVpcNetworks": {
                "ipv4": {
                    "enabled": true,
                }
            }
        })
        .as_object()
        .cloned();

        // Require startup to create the explicitly enabled release with Core's packaged chart
        // when no observation exists.
        let mut dpf_sdk = MockDpfOperations::new();
        dpf_sdk
            .expect_get_dpu_service()
            .times(1)
            .withf(|name, _| name == crate::dpf_services::PLATFORM_SERVICE_VPC_NAME)
            .returning(|_, _| Ok(None));
        dpf_sdk
            .expect_create_dpu_service()
            .times(1)
            .returning(|service| {
                assert_eq!(service.helm_chart.version.as_str(), "test-platform-version");
                assert_eq!(
                    service
                        .helm_chart
                        .values
                        .as_ref()
                        .expect("platform Helm values")["serviceVpcNetworks"]["ipv4"]["enabled"]
                        .as_bool(),
                    Some(true)
                );
                Ok(crate::dpf_services::platform_service_observation(service))
            });
        dpf_sdk.expect_patch_dpu_service().times(0);
        dpf_sdk.expect_delete_dpu_service().times(0);
        let dpf_sdk = Arc::new(dpf_sdk) as Arc<dyn DpfOperations>;

        // Complete production selection and reconciliation with the initialized operations.
        let initialized_dpf_sdk = initialize_dpf_sdk(&config, "test-platform-version", async {
            Ok(dpf_sdk.clone())
        })
        .await
        .expect("valid platform management must complete startup")
        .expect("enabled DPF initialization must return operations");

        // Startup must return the same operations only after its create expectation is satisfied.
        assert!(Arc::ptr_eq(&initialized_dpf_sdk, &dpf_sdk));
    }

    /// Verifies explicit IPv4 disablement remains distinct from omission during DPF startup because
    /// startup must reconcile an existing enabled release before returning DPF operations.
    #[tokio::test]
    async fn platform_service_vpc_ipv4_startup_reconciles_disabled_release() {
        // Set false explicitly because omission follows the separate legacy-preservation path.
        let mut config = crate::test_support::default_config::get();
        config.dpf.enabled = true;
        config.dpf.services.dhcp_server.extra_helm_values = serde_json::json!({
            "serviceVpcNetworks": {
                "ipv4": {
                    "enabled": false,
                }
            }
        })
        .as_object()
        .cloned();

        // Model an owned stable release whose IPv4 NAD remains enabled from an earlier startup.
        let desired = crate::dpf_services::platform_service_vpc(
            &config.dpf.resolved_mandatory_services().dhcp_server,
            "test-platform-version",
        )
        .expect("explicit false platform management must be valid")
        .expect("explicit false platform management must select the stable release");
        let mut previously_enabled = crate::dpf_services::platform_service_observation(&desired);
        *previously_enabled
            .helm_chart
            .values
            .as_mut()
            .expect("observed Helm values")
            .get_mut("serviceVpcNetworks")
            .expect("observed service-VPC values")
            .pointer_mut("/ipv4/enabled")
            .expect("observed IPv4 enablement") = serde_json::json!(true);
        // Supply the observed generation required by the resource-version-fenced update path.
        previously_enabled.resource_version = Some("17".to_string());
        let reconciled = crate::dpf_services::platform_service_observation(&desired);

        // Require startup to update the enabled release instead of treating false as omission.
        let mut dpf_sdk = MockDpfOperations::new();
        dpf_sdk
            .expect_get_dpu_service()
            .times(1)
            .withf(|name, _| name == crate::dpf_services::PLATFORM_SERVICE_VPC_NAME)
            .return_once(move |_, _| Ok(Some(previously_enabled)));
        dpf_sdk.expect_create_dpu_service().times(0);
        dpf_sdk
            .expect_patch_dpu_service()
            .times(1)
            .withf(|name, _, _| name == crate::dpf_services::PLATFORM_SERVICE_VPC_NAME)
            .return_once(move |_, _, _| Ok(reconciled));
        dpf_sdk.expect_delete_dpu_service().times(0);
        let dpf_sdk = Arc::new(dpf_sdk) as Arc<dyn DpfOperations>;

        // Return operations only after the explicit false state completes reconciliation.
        let initialized_dpf_sdk = initialize_dpf_sdk(&config, "test-platform-version", async {
            Ok(dpf_sdk.clone())
        })
        .await
        .expect("explicit false platform management must complete reconciliation")
        .expect("enabled DPF initialization must return operations");

        // Confirm explicit disablement returns the initialized DPF operations after reconciliation.
        assert!(Arc::ptr_eq(&initialized_dpf_sdk, &dpf_sdk));
    }

    /// Verifies explicit platform management propagates DPUService reconciliation failures because
    /// startup must not return initialized operations when the required platform-service read fails.
    #[tokio::test]
    async fn platform_service_vpc_ipv4_startup_propagates_reconciliation_failure() {
        // Set the explicit control while defaults provide the remaining valid chart metadata.
        let mut config = crate::test_support::default_config::get();
        config.dpf.enabled = true;
        config.dpf.services.dhcp_server.extra_helm_values = serde_json::json!({
            "serviceVpcNetworks": {
                "ipv4": {
                    "enabled": true,
                }
            }
        })
        .as_object()
        .cloned();

        // Fail the first platform read so startup must preserve the reconciliation context.
        let mut dpf_sdk = MockDpfOperations::new();
        dpf_sdk
            .expect_get_dpu_service()
            .times(1)
            .withf(|name, _| name == crate::dpf_services::PLATFORM_SERVICE_VPC_NAME)
            .returning(|_, _| {
                Err(DpfError::InvalidState(
                    "injected platform reconciliation failure".to_string(),
                ))
            });
        dpf_sdk.expect_create_dpu_service().times(0);
        dpf_sdk.expect_patch_dpu_service().times(0);
        dpf_sdk.expect_delete_dpu_service().times(0);
        let dpf_sdk = Arc::new(dpf_sdk) as Arc<dyn DpfOperations>;

        // Select the explicit release through production configuration and propagate its failure.
        let error =
            initialize_dpf_sdk(&config, "test-platform-version", async move { Ok(dpf_sdk) })
                .await
                .expect_err("platform reconciliation failure must stop startup");

        // Preserve both startup reconciliation context and the injected DPF error in the diagnostic.
        let message = error.to_string();
        assert!(
            message.contains("failed to reconcile the service-VPC platform release"),
            "{message}"
        );
        assert!(
            message.contains("injected platform reconciliation failure"),
            "{message}"
        );
    }

    #[test]
    fn scoped_service_interface_detection_requires_a_scoped_name_and_selector() {
        assert_eq!(
            scoped_service_interface_names([
                (Some("p0-bf3".to_string()), true),
                (Some("p1-bf3gb200".to_string()), true),
                (Some("p2-bf4".to_string()), false),
                (Some("p3".to_string()), true),
                (Some("p4-astra".to_string()), true),
                (None, true),
            ]),
            vec!["p0-bf3", "p1-bf3gb200", "p4-astra"],
        );
    }

    /// Provides one intercept-bridging config entry for DPF normalization tests.
    fn test_intercept_config(interface: HostInterceptBridging) -> VmaasConfig {
        VmaasConfig {
            allow_instance_vf: true,
            hbn_reps: Some("legacy-only-value".to_string()),
            bridging: Some(HostRepresentorBridgingConfig {
                hbn_bridge: default_hbn_bridge(),
                host_representor_intercept_bridging: HashMap::from([(
                    "legacy-map-key".to_string(),
                    interface,
                )]),
            }),
        }
    }

    /// Provides one typed PF or VF identity for DPF normalization tests.
    fn test_dpf_identity(vf_id: Option<u8>) -> DpfInterfaceIdentity {
        DpfInterfaceIdentity {
            controller_id: 2,
            pf_id: 3,
            vf_id,
        }
    }

    /// Verifies static inventory remains available without VMaaS configuration while every
    /// configured DPF replacement topology contains the PF required by single-interface FMDS.
    #[test]
    fn dpf_intercept_bridging_normalization_requires_configured_pf() {
        // Absence retains the SDK's static PF/VF inventory mode.
        assert!(
            normalize_dpf_intercept_bridging(None, 16)
                .unwrap()
                .is_none()
        );

        value_scenarios!(
            run = |config| normalize_dpf_intercept_bridging(Some(&config), 16).is_err();
            "missing bridging block" {
                // A configured DPF replacement inventory must expose the PF used by FMDS.
                VmaasConfig {
                    allow_instance_vf: false,
                    hbn_reps: None,
                    bridging: None,
                } => true,
            }

            "empty bridging map" {
                // Fixed physical uplinks cannot replace the required host PF FMDS endpoint.
                VmaasConfig {
                    allow_instance_vf: false,
                    hbn_reps: None,
                    bridging: Some(HostRepresentorBridgingConfig {
                        hbn_bridge: default_hbn_bridge(),
                        host_representor_intercept_bridging: HashMap::new(),
                    }),
                } => true,
            }

            "VF-only bridging map" {
                // VFs share the selected parent but cannot supply FMDS's PF interface.
                test_intercept_config(HostInterceptBridging {
                    bridge: "br-vf3".to_string(),
                    patch_port: "p-vf3".to_string(),
                    skip_create: false,
                    dpf_interface: Some(test_dpf_identity(Some(3))),
                }) => true,
            }
        );
    }

    /// Verifies DPF normalization uses typed identity and ignores legacy-only values.
    #[test]
    fn dpf_intercept_bridging_normalization_ignores_legacy_identity_and_hbn_reps() {
        // Build two configs differing only in legacy map key and HBN selection.
        let interface = HostInterceptBridging {
            bridge: "br-pf3".to_string(),
            patch_port: "p-pf3".to_string(),
            skip_create: false,
            dpf_interface: Some(test_dpf_identity(None)),
        };
        let first = test_intercept_config(interface.clone());
        let mut second = test_intercept_config(interface);
        second.hbn_reps = Some("different-legacy-value".to_string());
        let bridging = second.bridging.as_mut().unwrap();
        let entry = bridging
            .host_representor_intercept_bridging
            .remove("legacy-map-key")
            .unwrap();
        bridging
            .host_representor_intercept_bridging
            .insert("unrelated-key".to_string(), entry);

        // Only typed identity and normalized topology values may affect DPF output.
        assert_eq!(
            normalize_dpf_intercept_bridging(Some(&first), 16).unwrap(),
            normalize_dpf_intercept_bridging(Some(&second), 16).unwrap()
        );
    }

    /// Verifies Astra's configuration builder supplies topology and slots to mandatory services
    /// and validates endpoint reservations and headroom through the SDK.
    /// This checks API-core assembly that SDK-only tests cannot exercise.
    #[test]
    fn astra_init_config_wires_topology_into_services_and_sdk_validation() {
        // Select one sparse VF and distinct reservations so the exact Astra commitment is observable.
        let mut config = crate::test_support::default_config::with_dpf_intercept_topology(&[4]);
        config.dpf.deployment_scoped_service_interfaces = true;
        config.dpu_config.num_of_vfs = 16;
        config.dpu_config.service_vpc_slot_count = 1;
        config.dpu_config.additional_managed_sf = 17;
        config.dpu_config.max_active_service_vpc_interfaces_per_dpu = 23;
        let topology = normalize_dpf_intercept_bridging(
            config.vmaas_config.as_ref(),
            config.dpu_config.num_of_vfs,
        )
        .unwrap()
        .expect("the configured DPF topology must normalize");

        // Astra uses software provisioning; the remaining defaults provide ordinary services.
        let deployment = DpfDeploymentConfig {
            bfb_url: None,
            max_sf_per_pf: 61, // 19 base SFs + 2 slot SFs + 23 endpoints + 17 headroom.
            ..Default::default()
        };
        let bluefield_software = carbide_dpf::BlueFieldSoftwareParams {
            os_iso: "http://example.com/astra.iso".to_string(),
            pldm_fw_bundle: Some(BTreeMap::from([(
                "psid".to_string(),
                "http://example.com/astra.pldm".to_string(),
            )])),
        };
        let service_vpc_slots = ServiceVpcSlots::new(config.dpu_config.service_vpc_slot_count)
            .expect("the test service-VPC slot count must be valid");

        // Inspect the configuration builder's mandatory endpoints and their order.
        let (_, services) = build_dpf_interfaces_and_services(
            &config,
            &deployment,
            DpuDeploymentType::Bf4Astra,
            service_vpc_slots,
            Some(&topology),
        );
        let service_endpoints: BTreeMap<_, _> = services
            .iter()
            .map(|service| {
                (
                    service.name.as_str(),
                    service
                        .interfaces
                        .iter()
                        .map(|interface| (interface.name.as_str(), interface.network.as_str()))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            service_endpoints[carbide_dpf::types::DOCA_HBN_SERVICE_NAME],
            vec![
                ("p0_if", "mybrhbn"),
                ("p1_if", "mybrhbn"),
                ("pf0hpf_if", "mybrhbn"),
                ("pf0vf4_if", "mybrhbn"),
                ("iface_svc_0", "mybrhbn"),
            ]
        );
        assert_eq!(
            service_endpoints[carbide_dpf::types::DHCP_SERVER_SERVICE_NAME],
            vec![
                ("d_pf0hpf_if", "mybrsfc-dhcp"),
                ("d_pf0vf4_if", "mybrsfc-dhcp"),
                ("d_iface_svc_0", "service-vpc-dhcp-slot0"),
            ]
        );
        assert_eq!(
            service_endpoints[carbide_dpf::types::FMDS_SERVICE_NAME],
            vec![("f_pf0hpf_if", "mybrsfc-fmds")]
        );

        // Accept the exact operator ceiling with every configured reservation counted once.
        let init_config = build_dpf_init_config(
            &config,
            &deployment,
            DpuDeploymentType::Bf4Astra,
            Some(bluefield_software.clone()),
            service_vpc_slots,
            Some(&topology),
        )
        .expect("Astra startup must assemble one validated topology-backed configuration");

        assert_eq!(init_config.deployment_type(), DpuDeploymentType::Bf4Astra);

        // Reducing only the ceiling verifies the builder counts endpoint reservations and headroom.
        let mut insufficient_capacity = deployment.clone();
        insufficient_capacity.max_sf_per_pf = 60;
        let error = build_dpf_init_config(
            &config,
            &insufficient_capacity,
            DpuDeploymentType::Bf4Astra,
            Some(bluefield_software.clone()),
            service_vpc_slots,
            Some(&topology),
        )
        .expect_err("Astra startup must reject a one-SF shortfall");
        assert!(
            error.to_string().contains("requires PF_TOTAL_SF=61"),
            "{error}"
        );

        // Use a bridge accepted by shared topology validation but reserved by this deployment's
        // fixed OVS topology, so only forwarding into SDK validation can expose the conflict.
        let conflicting_topology = carbide_dpf::DpfInterceptBridging::new(
            vec![carbide_dpf::DpfInterceptBridge::new(
                carbide_dpf::DpfInterfaceIdentity {
                    controller_id: 1,
                    pf_id: 0,
                    vf_id: None,
                },
                "br-xplane",
                "p-pf",
            )],
            config.dpu_config.num_of_vfs,
        )
        .expect("the deployment-independent topology must be valid");

        // SDK validation compares the source topology with deployment-specific OVS reservations,
        // so this rejection proves the complete topology reached the initialization builder.
        let error = build_dpf_init_config(
            &config,
            &deployment,
            DpuDeploymentType::Bf4Astra,
            Some(bluefield_software),
            service_vpc_slots,
            Some(&conflicting_topology),
        )
        .expect_err("startup must forward topology into SDK validation");
        assert!(
            error
                .to_string()
                .contains("conflicts with BF4 Astra aggregate xplane bridge"),
            "{error}"
        );
    }

    /// Verifies incomplete or skipped entries are rejected only at the DPF boundary.
    #[test]
    fn dpf_intercept_bridging_normalization_rejects_missing_identity_and_skip_create() {
        value_scenarios!(
            // The table evaluates `is_err`, so `true` means normalization rejected the entry.
            run = |interface| normalize_dpf_intercept_bridging(
                Some(&test_intercept_config(interface)),
                16,
            ).is_err();
            "missing typed identity" {
                // Legacy-only entries cannot select a DPF PF or VF safely.
                HostInterceptBridging {
                    bridge: "br-host".to_string(),
                    patch_port: "p-host".to_string(),
                    skip_create: false,
                    dpf_interface: None,
                } => true,
            }

            "skipped entry" {
                // Startup topology is declarative under DPF, so skipped entries are unsupported.
                HostInterceptBridging {
                    bridge: "br-host".to_string(),
                    patch_port: "p-host".to_string(),
                    skip_create: true,
                    dpf_interface: Some(test_dpf_identity(None)),
                } => true,
            }
        );
    }

    #[test]
    fn firmware_object_redirects_require_same_origin() {
        value_scenarios!(run = |(initial, redirect)| {
            let initial = reqwest::Url::parse(initial).expect("initial test URL must parse");
            let redirect = reqwest::Url::parse(redirect).expect("redirect test URL must parse");

            initial.origin() == redirect.origin()
        };
            "same-origin redirects are allowed" {
                (
                    "https://firmware.example.test/object.json",
                    "https://firmware.example.test/releases/object.json",
                ) => true,
                (
                    "https://firmware.example.test/object.json",
                    "https://firmware.example.test:443/object.json",
                ) => true,
            }

            "origin changes are rejected" {
                (
                    "https://firmware.example.test/object.json",
                    "http://firmware.example.test/object.json",
                ) => false,
                (
                    "https://firmware.example.test/object.json",
                    "https://mirror.example.test/object.json",
                ) => false,
                (
                    "https://firmware.example.test/object.json",
                    "https://firmware.example.test:8443/object.json",
                ) => false,
            }
        );
    }

    fn minimal_carbide_config() -> CarbideConfig {
        Figment::new()
            .merge(Toml::string(
                r#"
                    database_url = "postgres://test"
                    listen = "[::]:1081"
                    asn = 1
                "#,
            ))
            .extract()
            .expect("minimal CarbideConfig parses")
    }

    /// Verifies `service_vpc_registration_config` preserves the exact slot count and isolated
    /// deployment-family sets parsed from DPF configuration.
    #[test]
    fn service_vpc_registration_config_preserves_slots_and_deployment_families() {
        // Configure asymmetric family membership so each startup field remains independently
        // observable.
        let mut config = minimal_carbide_config();
        config.dpu_config.service_vpc_slot_count = 2;
        config
            .dpf
            .deployments
            .bf3
            .service_vpc_enabled_address_families =
            [ServiceVpcAddressFamily::Ipv4].into_iter().collect();
        config.dpf.deployments.bf4_generic = Some(crate::cfg::file::DpfDeploymentConfig {
            service_vpc_enabled_address_families: [ServiceVpcAddressFamily::Ipv6]
                .into_iter()
                .collect(),
            ..Default::default()
        });

        // Build the same registration inventory supplied to the production controller.
        let registration = service_vpc_registration_config(&config)
            .expect("bounded slot inventory and parsed deployment families are valid");

        // Require the exact slot count and every concrete deployment entry.
        assert_eq!(registration.slots.len(), 2);
        assert_eq!(
            registration.enabled_address_families,
            BTreeMap::from([
                (
                    DpuDeploymentType::Bf3,
                    BTreeSet::from([ServiceVpcAddressFamily::Ipv4]),
                ),
                (
                    DpuDeploymentType::Bf3Gb200,
                    BTreeSet::from([ServiceVpcAddressFamily::Ipv4]),
                ),
                (
                    DpuDeploymentType::Bf4Generic,
                    BTreeSet::from([ServiceVpcAddressFamily::Ipv6]),
                ),
            ])
        );
    }

    /// Verifies startup forwards the operator ceiling rather than accepting the SDK default. The
    /// complete pool fits managed demand in the ceiling cases, so only the declared ceiling
    /// distinguishes them. Endpoint overcommit also verifies startup forwards service-interface
    /// reservations. BF3 must still build with a BF4 controller override, which SDK validation
    /// rejects if forwarded to BF3.
    #[test]
    fn dpf_init_config_preserves_the_deployment_sf_ceiling() {
        // The ceiling cases use one slot and one endpoint (30 SFs); the 31-SF pool isolates ceiling forwarding.
        let mut config = minimal_carbide_config();
        config.bf4_host_pf_alignment_enabled = true;
        // Use a scoped BF4 controller override to detect any leakage into BF3's validated
        // configuration.
        config.dpf.deployment_scoped_service_interfaces = true;
        config.dpu_host_pf_pci_controller_id = 7;
        config.dpu_config.service_vpc_slot_count = 1;
        config.dpf.pf_total_sf_reserved = 31;
        let slots = carbide_dpf::ServiceVpcSlots::new(1).expect("bounded test slot count");
        for (ceiling, active_limit, expected_error) in [
            // A sufficient pool still fails when it exceeds the operator's declared ceiling.
            (
                30,
                1,
                Some(("requires PF_TOTAL_SF=31", "exceeding the SF ceiling 30")),
            ),
            // Raising only that ceiling accepts the same pool and complete service inventory.
            (31, 1, None),
            // Three endpoint reservations overcommit the unchanged pool, proving startup forwards admission capacity.
            (
                31,
                3,
                Some((
                    "configured DPF managed SFs (32)",
                    "dpf.pf_total_sf_reserved pool (31)",
                )),
            ),
        ] {
            // Change only the case's ceiling and endpoint commitment, keeping the inventory and pool fixed.
            config.dpf.deployments.bf3.max_sf_per_pf = ceiling;
            config.dpu_config.max_active_service_vpc_interfaces_per_dpu = active_limit;
            let result = build_dpf_init_config(
                &config,
                &config.dpf.deployments.bf3,
                DpuDeploymentType::Bf3,
                None,
                slots,
                None,
            );

            // Check the intended failure boundary, with a successful control for the same assembly.
            if let Some((expected_demand, expected_boundary)) = expected_error {
                let error = result
                    .expect_err("startup must reject the configured capacity boundary")
                    .to_string();
                assert!(error.contains(expected_demand), "{error}");
                assert!(error.contains(expected_boundary), "{error}");
            } else {
                result.expect("pool equal to the declared ceiling must be accepted");
            }
        }
    }

    #[test]
    fn dpf_labels_include_the_derived_gb200_deployment() {
        let config = minimal_carbide_config();
        let labels = build_deployment_type_labels(&config);
        let gb200_label = format!("{}-gb200", config.dpf.deployments.bf3.node_label_key);

        assert_eq!(
            labels.get(&DpuDeploymentType::Bf3Gb200),
            Some(&BTreeMap::from([
                (
                    carbide_dpf::DPU_ENABLED_NODE_LABEL.to_string(),
                    "true".to_string()
                ),
                (gb200_label, "true".to_string()),
            ]))
        );
    }

    fn network_definition(mtu: i32) -> NetworkDefinition {
        let prefix = "10.0.0.0/24"
            .parse::<ipnetwork::IpNetwork>()
            .expect("test network prefix parses");
        NetworkDefinition {
            segment_type: NetworkDefinitionSegmentType::Admin,
            prefix,
            prefix_v6: None,
            gateway: Some(prefix.network()),
            dhcpv6_link_address: None,
            mtu,
            reserve_first: 0,
            allocation_strategy: Default::default(),
            infer_slaac_eui64_addresses: false,
            vpc_name: None,
        }
    }

    fn ipv4_pool(prefix: &str) -> ResourcePoolDef {
        ResourcePoolDef {
            ranges: Vec::new(),
            prefix: Some(prefix.to_string()),
            pool_type: ResourcePoolType::Ipv4,
            delegate_prefix_len: None,
        }
    }

    fn vpc_definition(network_virtualization_type: VpcVirtualizationType) -> VpcDefinition {
        VpcDefinition {
            organization_id: None,
            network_virtualization_type,
            routing_profile_type: None,
            routing_profile_overrides: None,
            vni: None,
        }
    }

    fn seed_map<T: Clone>(entries: &[(&str, T)]) -> HashMap<String, T> {
        entries
            .iter()
            .map(|(name, definition)| (name.to_string(), definition.clone()))
            .collect()
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct TestSeed(u8);

    impl SeedKind for TestSeed {
        fn name() -> &'static str {
            "Test object"
        }

        fn source_description(_: &CarbideConfig, _: &str) -> String {
            "legacy test config".to_string()
        }
    }

    fn test_seed_map(entries: &[(&str, u8)]) -> HashMap<String, TestSeed> {
        entries
            .iter()
            .map(|(name, value)| (name.to_string(), TestSeed(*value)))
            .collect()
    }

    struct MergeSources {
        initial_objects: Option<HashMap<String, TestSeed>>,
        carbide_config: Option<HashMap<String, TestSeed>>,
        required: bool,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum MergeFailure {
        MissingRequired,
        Conflicts(BTreeSet<String>),
        Unexpected(String),
    }

    fn merge_test_seeds(
        input: MergeSources,
        config: &CarbideConfig,
    ) -> Result<BTreeMap<String, u8>, MergeFailure> {
        let candidate_names: BTreeSet<String> = input
            .initial_objects
            .iter()
            .chain(input.carbide_config.iter())
            .flat_map(|objects| objects.keys().cloned())
            .collect();

        match SeedData::merge_objects(
            input.initial_objects.as_ref(),
            input.carbide_config.as_ref(),
            config,
            input.required,
        ) {
            Ok(objects) => Ok(objects
                .iter()
                .map(|(name, TestSeed(value))| (name.clone(), *value))
                .collect()),
            Err(error)
                if matches!(
                    error.downcast_ref::<DefineResourcePoolError>(),
                    Some(DefineResourcePoolError::InvalidArgument(_))
                ) =>
            {
                Err(MergeFailure::MissingRequired)
            }
            Err(error) => {
                let message = error.to_string();
                let conflicts = candidate_names
                    .into_iter()
                    .filter(|name| message.contains(&format!("`{name}`")))
                    .collect::<BTreeSet<_>>();

                if conflicts.is_empty() {
                    Err(MergeFailure::Unexpected(message))
                } else {
                    Err(MergeFailure::Conflicts(conflicts))
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    enum SeedObjectKind {
        Network,
        Vpc,
        Pool,
    }

    #[derive(Clone, Copy)]
    enum SeedSource {
        InitialObjects,
        LegacyConfig,
    }

    #[derive(Clone, Copy)]
    enum ResolveInput {
        Object {
            kind: SeedObjectKind,
            source: SeedSource,
        },
        ConflictingNetwork,
        ConflictingVpc,
        InvalidNetwork,
        InvalidVpcOverrides {
            source: SeedSource,
        },
        NoOptionalObjects,
        MissingPools,
    }

    #[derive(Debug, Default, PartialEq, Eq)]
    struct SeedSummary {
        networks: BTreeSet<String>,
        vpcs: BTreeSet<String>,
        pools: BTreeSet<String>,
    }

    #[derive(Debug, PartialEq, Eq)]
    enum ResolveFailure {
        Conflict(String),
        InvalidNetwork,
        InvalidVpcOverrides,
        MissingPools,
        Unexpected(String),
    }

    fn classify_config_validation_error(error: &model::ConfigValidationError) -> ResolveFailure {
        match error {
            model::ConfigValidationError::InitialVpcRoutingProfileOverridesUnsupported {
                ..
            } => ResolveFailure::InvalidVpcOverrides,
            // The only other configuration validation performed by
            // `SeedData::resolve` is `NetworkDefinition::validate`.
            model::ConfigValidationError::InvalidValue(_) => ResolveFailure::InvalidNetwork,
            _ => ResolveFailure::Unexpected(error.to_string()),
        }
    }

    fn names(entries: &[&str]) -> BTreeSet<String> {
        entries.iter().map(|name| name.to_string()).collect()
    }

    fn seed_summary(networks: &[&str], vpcs: &[&str], pools: &[&str]) -> SeedSummary {
        SeedSummary {
            networks: names(networks),
            vpcs: names(vpcs),
            pools: names(pools),
        }
    }

    fn resolve_seed_data(input: ResolveInput) -> Result<SeedSummary, ResolveFailure> {
        let mut config = minimal_carbide_config();
        config.networks = None;
        config.vpcs = None;
        config.pools = Some(HashMap::new());

        let mut initial_objects = InitialObjectsConfig {
            pools: None,
            networks: None,
            vpcs: None,
        };
        let mut use_initial_objects = false;

        match input {
            ResolveInput::Object {
                kind: SeedObjectKind::Network,
                source: SeedSource::InitialObjects,
            } => {
                initial_objects.networks =
                    Some(seed_map(&[("test-network", network_definition(1500))]));
                use_initial_objects = true;
            }
            ResolveInput::Object {
                kind: SeedObjectKind::Network,
                source: SeedSource::LegacyConfig,
            } => {
                config.networks = Some(seed_map(&[("test-network", network_definition(1500))]));
            }
            ResolveInput::Object {
                kind: SeedObjectKind::Vpc,
                source: SeedSource::InitialObjects,
            } => {
                initial_objects.vpcs = Some(seed_map(&[(
                    "test-vpc",
                    vpc_definition(VpcVirtualizationType::Flat),
                )]));
                use_initial_objects = true;
            }
            ResolveInput::Object {
                kind: SeedObjectKind::Vpc,
                source: SeedSource::LegacyConfig,
            } => {
                config.vpcs = Some(seed_map(&[(
                    "test-vpc",
                    vpc_definition(VpcVirtualizationType::Flat),
                )]));
            }
            ResolveInput::Object {
                kind: SeedObjectKind::Pool,
                source: SeedSource::InitialObjects,
            } => {
                config.pools = None;
                initial_objects.pools =
                    Some(seed_map(&[("test-pool", ipv4_pool("10.0.0.0/24").into())]));
                use_initial_objects = true;
            }
            ResolveInput::Object {
                kind: SeedObjectKind::Pool,
                source: SeedSource::LegacyConfig,
            } => {
                config.pools = Some(seed_map(&[("test-pool", ipv4_pool("10.0.0.0/24").into())]));
            }
            ResolveInput::ConflictingNetwork => {
                initial_objects.networks =
                    Some(seed_map(&[("test-network", network_definition(1500))]));
                config.networks = Some(seed_map(&[("test-network", network_definition(1600))]));
                use_initial_objects = true;
            }
            ResolveInput::ConflictingVpc => {
                initial_objects.vpcs = Some(seed_map(&[(
                    "test-vpc",
                    vpc_definition(VpcVirtualizationType::Flat),
                )]));
                config.vpcs = Some(seed_map(&[(
                    "test-vpc",
                    vpc_definition(VpcVirtualizationType::EthernetVirtualizer),
                )]));
                use_initial_objects = true;
            }
            ResolveInput::InvalidNetwork => {
                config.networks = Some(seed_map(&[("test-network", network_definition(9214))]));
            }
            ResolveInput::InvalidVpcOverrides {
                source: SeedSource::InitialObjects,
            } => {
                initial_objects.vpcs = Some(seed_map(&[(
                    "test-vpc",
                    VpcDefinition {
                        routing_profile_overrides: Some(Default::default()),
                        ..vpc_definition(VpcVirtualizationType::Fnn)
                    },
                )]));
                use_initial_objects = true;
            }
            ResolveInput::InvalidVpcOverrides {
                source: SeedSource::LegacyConfig,
            } => {
                config.vpcs = Some(seed_map(&[(
                    "test-vpc",
                    VpcDefinition {
                        routing_profile_overrides: Some(Default::default()),
                        ..vpc_definition(VpcVirtualizationType::Fnn)
                    },
                )]));
            }
            ResolveInput::NoOptionalObjects => {}
            ResolveInput::MissingPools => {
                config.pools = None;
            }
        }

        match resolve_resource_pool_config(&config, use_initial_objects.then_some(&initial_objects))
            .and_then(|pools| {
                SeedData::resolve(
                    &config,
                    use_initial_objects.then_some(&initial_objects),
                    pools.definitions,
                )
            }) {
            Ok(seed_data) => Ok(SeedSummary {
                networks: seed_data.initial_networks.keys().cloned().collect(),
                vpcs: seed_data.initial_vpcs.keys().cloned().collect(),
                pools: seed_data.initial_pools.keys().cloned().collect(),
            }),
            Err(error) => {
                if let Some(DefineResourcePoolError::InvalidArgument(message)) =
                    error.downcast_ref::<DefineResourcePoolError>()
                    && message.to_ascii_lowercase().contains("no resource pools")
                {
                    return Err(ResolveFailure::MissingPools);
                }
                if let Some(error) = error.downcast_ref::<model::ConfigValidationError>() {
                    return Err(classify_config_validation_error(error));
                }

                let message = error.to_string();
                if let Some(name) = ["test-network", "test-vpc"]
                    .into_iter()
                    .find(|name| message.contains(&format!("`{name}`")))
                {
                    Err(ResolveFailure::Conflict(name.to_string()))
                } else {
                    Err(ResolveFailure::Unexpected(message))
                }
            }
        }
    }

    #[test]
    fn parse_rejects_rms_component_manager_missing_vendor() -> eyre::Result<()> {
        let mut config = tempfile::NamedTempFile::new()?;
        std::io::Write::write_all(
            &mut config,
            br#"
                database_url = "postgres://test"
                listen = "[::]:1081"
                asn = 1

                [component_manager]
                nv_switch_backend = "rms"
                power_shelf_backend = "mock"
                compute_tray_backend = "mock"

                [rack_profiles.NVL72]
                product_family = "gb200"
                rack_hardware_topology = "gb200_nvl72r1_c2g4_topology"

                [rack_profiles.NVL72.rack_capabilities.compute]
                name = "GB200"
                count = 18
                vendor = "NVIDIA"

                [rack_profiles.NVL72.rack_capabilities.switch]
                count = 9

                [rack_profiles.NVL72.rack_capabilities.power_shelf]
                count = 8
            "#,
        )?;

        let result = parse_carbide_config(config.path(), None);
        let Err(error) = result else {
            panic!("missing RMS vendor should be rejected");
        };

        let error = format!("{error:?}");

        assert!(
            error.contains("rack profile NVL72 cannot build RMS switch node descriptor")
                && error.contains("rack profile does not identify an RMS switch vendor"),
            "error message should identify the rack profile and missing role vendor: {error}"
        );

        Ok(())
    }

    #[test]
    fn pool_sources_compare_effective_integrated_defaults() {
        let mut config = minimal_carbide_config();
        config.resource_pool_backends = HashMap::from([
            ("primary".to_owned(), ResourcePoolBackendConfig::Integrated),
            ("alias".to_owned(), ResourcePoolBackendConfig::Integrated),
        ]);
        let definition = ipv4_pool("10.0.0.0/24");
        let initial_objects = InitialObjectsConfig {
            pools: Some(HashMap::from([(
                "test-pool".to_owned(),
                ResourcePoolConfig {
                    definition: definition.clone(),
                    backend: Some("primary".to_owned()),
                    remote_pool: Some("test-pool".to_owned()),
                },
            )])),
            networks: None,
            vpcs: None,
        };
        for backend in [None, Some("alias")] {
            config.pools = Some(HashMap::from([(
                "test-pool".to_owned(),
                ResourcePoolConfig {
                    definition: definition.clone(),
                    backend: backend.map(str::to_owned),
                    remote_pool: None,
                },
            )]));
            let resolved = resolve_resource_pool_config(&config, Some(&initial_objects)).unwrap();
            assert_eq!(resolved.definitions["test-pool"], definition);
            assert_eq!(resolved.selections["test-pool"].remote_pool, "test-pool");
            assert_eq!(
                resolved.selections["test-pool"].backend_name.as_deref(),
                Some("primary")
            );
        }
        config
            .pools
            .as_mut()
            .unwrap()
            .get_mut("test-pool")
            .unwrap()
            .definition = ipv4_pool("10.0.1.0/24");
        let error = resolve_resource_pool_config(&config, Some(&initial_objects))
            .unwrap_err()
            .to_string();
        assert!(error.contains("conflicting definitions"), "{error}");
        assert!(error.contains("test-pool"), "{error}");
    }

    #[test]
    fn pool_sources_compare_postgres_identity() {
        // Identical ranges must not conceal a different allocator or provider pool.
        // Two configuration names for the same provider remain equivalent.
        for (authority, remote_pool, path, expected) in [
            ("site-pools", "provider-pool", "/unread/primary-url", true),
            (
                "other-provider",
                "provider-pool",
                "/unread/primary-url",
                false,
            ),
            ("site-pools", "different-pool", "/unread/primary-url", false),
            ("site-pools", "provider-pool", "/unread/other-url", false),
        ] {
            let mut config = minimal_carbide_config();
            config.resource_pool_backends = HashMap::from([
                (
                    "primary".to_owned(),
                    ResourcePoolBackendConfig::Postgres {
                        authority_id: "site-pools".to_owned(),
                        database_url_file: "/unread/primary-url".into(),
                    },
                ),
                (
                    "alias".to_owned(),
                    ResourcePoolBackendConfig::Postgres {
                        authority_id: authority.to_owned(),
                        database_url_file: path.into(),
                    },
                ),
            ]);
            let pool = ResourcePoolConfig {
                definition: ipv4_pool("192.0.2.0/24"),
                backend: Some("primary".to_owned()),
                remote_pool: Some("provider-pool".to_owned()),
            };
            let initial_objects = InitialObjectsConfig {
                pools: Some(HashMap::from([("test-pool".to_owned(), pool.clone())])),
                networks: None,
                vpcs: None,
            };
            config.pools = Some(HashMap::from([(
                "test-pool".to_owned(),
                ResourcePoolConfig {
                    backend: Some("alias".to_owned()),
                    remote_pool: Some(remote_pool.to_owned()),
                    ..pool
                },
            )]));

            let result = resolve_resource_pool_config(&config, Some(&initial_objects));
            if expected {
                let resolved = result.expect("aliases select the same PostgreSQL provider");
                assert_eq!(
                    resolved.selections["test-pool"].backend,
                    config.resource_pool_backends["primary"]
                );
                assert_eq!(
                    resolved.selections["test-pool"].backend_name.as_deref(),
                    Some("primary")
                );
            } else {
                let error = result
                    .expect_err("conflicting provider selection")
                    .to_string();
                assert!(error.contains("conflicting backend selections"), "{error}");
            }
        }
    }

    /// Provider seeding preserves the obsolete name rejection from native seeding.
    #[test]
    fn pool_preflight_rejects_obsolete_provider_pkey_name() {
        let mut config = minimal_carbide_config();
        config.resource_pool_backends.insert(
            "provider".into(),
            ResourcePoolBackendConfig::Postgres {
                authority_id: "fabric".into(),
                database_url_file: "/unread/provider-url".into(),
            },
        );
        config.pools = Some(HashMap::from([(
            "pkey".into(),
            ResourcePoolConfig {
                definition: ipv4_pool("192.0.2.0/24"),
                backend: Some("provider".into()),
                remote_pool: None,
            },
        )]));
        let error =
            resolve_resource_pool_config(&config, None).expect_err("obsolete provider pkey name");
        assert!(
            error.to_string().contains("pkey pool is deprecated"),
            "{error:#}"
        );
    }

    #[test]
    fn listen_only_accepts_no_configured_pools() {
        let mut config = minimal_carbide_config();
        config.listen_only = true;
        config.pools = None;
        let resolved = resolve_resource_pool_config(&config, None).unwrap();
        assert!(resolved.definitions.is_empty());
        assert!(resolved.selections.is_empty());
    }

    /// A provider alias cannot hide an invalid logical identity from offline validation.
    #[test]
    fn pool_preflight_rejects_nul_in_aliased_logical_name() {
        let mut config = minimal_carbide_config();
        config.resource_pool_backends.insert(
            "provider".into(),
            ResourcePoolBackendConfig::Grpc {
                endpoint: "https://fabric.example".parse().unwrap(),
                tls: None,
            },
        );
        let error = resolve_pool_selection(
            &config,
            "bad\0name",
            ValueType::Integer,
            Some("provider"),
            Some("valid-remote-pool"),
        )
        .expect_err("NUL in logical name");
        let status = error.downcast_ref::<tonic::Status>().unwrap();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert_eq!(status.message(), "logical_pool cannot contain NUL");
    }

    /// Address-family limits come from the consumer; custom pools choose their own type.
    #[test]
    fn pool_grpc_consumer_type_accepts_supported_address_families_and_extensions() {
        use resource_pool::common::{LOOPBACK_IP, LOOPBACK_IP_V6, VPC_DPU_LOOPBACK};

        value_scenarios!(
            run = |(name, value_type)| validate_grpc_consumer_type(name, value_type).is_ok();
            "IpAddr handles accept IPv6 with the historical IPv4 descriptor" {
                (LOOPBACK_IP, ValueType::Ipv6) => true,
                (VPC_DPU_LOOPBACK, ValueType::Ipv6) => true,
            }
            "IPv6-only handles reject IPv4 within the shared IP domain" {
                (LOOPBACK_IP_V6, ValueType::Ipv4) => false,
                (LOOPBACK_IP_V6, ValueType::Ipv6) => true,
            }
            "a custom pool has no built-in consumer constraint" {
                ("custom-prefixes", ValueType::Ipv6Prefix) => true,
            }
        );
    }

    #[test]
    fn pool_preflight_rejects_invalid_unused_backend() {
        let mut config = minimal_carbide_config();
        config.pools = Some(HashMap::new());
        config.resource_pool_backends.insert(
            "unused".to_owned(),
            ResourcePoolBackendConfig::Grpc {
                endpoint: "https://allocator.example?unsupported=true"
                    .parse()
                    .unwrap(),
                tls: None,
            },
        );

        let error = validate_resource_pool_config(&config, None).unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("invalid resource-pool backend \"unused\""),
            "{error}"
        );
        assert!(
            error.contains("endpoint must not contain credentials, a query, or a fragment"),
            "{error}"
        );
    }

    #[test]
    fn pool_fabric_selections_follow_ib_enablement() {
        let mut config = minimal_carbide_config();
        config.pools = Some(HashMap::new());
        config.resource_pool_backends.insert(
            "fabric-local".to_owned(),
            ResourcePoolBackendConfig::Integrated,
        );
        config.ib_fabrics = toml::from_str(
            r#"
            [default]
            endpoints = ["https://ufm.example"]
            pkeys = [{ start = "1", end = "100" }]
            backend = "fabric-local"
            "#,
        )
        .unwrap();
        let name = resource_pool::common::ib_pkey_pool_name("default");
        let expected = ConfiguredPool {
            value_type: ValueType::Integer,
            backend_name: Some("fabric-local".to_owned()),
            backend: ResourcePoolBackendConfig::Integrated,
            remote_pool: name.clone(),
        };
        let fabric = config.ib_fabrics[DEFAULT_IB_FABRIC_NAME].clone();
        check_cases(
            [
                Case {
                    scenario: "enabled IB accepts no configured fabrics",
                    input: (true, vec![]),
                    expect: Yields(BTreeMap::new()),
                },
                Case {
                    scenario: "enabled IB resolves the default fabric binding",
                    input: (true, vec![DEFAULT_IB_FABRIC_NAME]),
                    expect: Yields(BTreeMap::from([(name, expected)])),
                },
                Case {
                    scenario: "enabled IB rejects an unsupported fabric name",
                    input: (true, vec!["other"]),
                    expect: FailsWith(format!(
                        "ib_fabrics contains an entry \"other\", but only \"{DEFAULT_IB_FABRIC_NAME}\" is supported"
                    )),
                },
                Case {
                    scenario: "enabled IB rejects multiple fabrics before resolving selections",
                    input: (true, vec![DEFAULT_IB_FABRIC_NAME, "other"]),
                    expect: FailsWith("only a single IB fabric definition is supported".to_owned()),
                },
                Case {
                    scenario: "disabled IB leaves unsupported fabrics unbound",
                    input: (false, vec![DEFAULT_IB_FABRIC_NAME, "other"]),
                    expect: Yields(BTreeMap::new()),
                },
            ],
            |(enabled, fabric_ids)| {
                let mut config = config.clone();
                config.ib_config = Some(carbide_ib_fabric::config::IBFabricConfig {
                    enabled,
                    ..Default::default()
                });
                config.ib_fabrics = fabric_ids
                    .into_iter()
                    .map(|fabric_id| (fabric_id.to_owned(), fabric.clone()))
                    .collect();
                resolve_resource_pool_config(&config, None)
                    .map(|resolved| {
                        assert!(resolved.definitions.is_empty());
                        resolved.selections
                    })
                    .map_err(|error| error.to_string())
            },
        );

        // A separately configured pool supplies both the seed and the backend.
        let mut ordinary = config.clone();
        ordinary.ib_config = Some(carbide_ib_fabric::config::IBFabricConfig {
            enabled: true,
            ..Default::default()
        });
        let pool = resource_pool::common::ib_pkey_pool_name(DEFAULT_IB_FABRIC_NAME);
        let seed: ResourcePoolDef = toml::from_str(
            r#"type = "integer"
ranges = [{ start = "1000", end = "1002", auto_assign = false }]"#,
        )
        .unwrap();
        ordinary.pools = Some(HashMap::from([(pool.clone(), seed.clone().into())]));
        let resolved = resolve_resource_pool_config(&ordinary, None).unwrap();
        assert_eq!(resolved.definitions.get(&pool), Some(&seed));
        assert_eq!(resolved.selections[&pool].backend_name, None);

        // The fabric and seed can use different aliases for the same endpoint.
        // Resolving their configuration must not read TLS credentials.
        let mut providers = ordinary.clone();
        let fabric_ca = "/unread/fabric-ca.pem";
        for (alias, endpoint, ca) in [
            ("ordinary-provider", "https://fabric.example", fabric_ca),
            ("same-provider", "https://fabric.example", fabric_ca),
            ("other-provider", "https://other.example", fabric_ca),
            ("other-ca", "https://fabric.example", "/unread/other-ca.pem"),
        ] {
            providers.resource_pool_backends.insert(
                alias.into(),
                ResourcePoolBackendConfig::Grpc {
                    endpoint: endpoint.parse().unwrap(),
                    tls: Some(crate::cfg::resource_pool::ResourcePoolTlsConfig {
                        ca_cert_file: Some(ca.into()),
                        ..Default::default()
                    }),
                },
            );
        }
        providers.pools = Some(HashMap::from([(
            pool.clone(),
            ResourcePoolConfig {
                definition: seed,
                backend: Some("ordinary-provider".into()),
                remote_pool: Some("fabric-values".into()),
            },
        )]));
        for (backend, remote_pool, accepted) in [
            (None, None, true),
            (Some("same-provider"), Some("fabric-values"), true),
            (Some("other-provider"), Some("fabric-values"), false),
            (Some("other-ca"), Some("fabric-values"), false),
            (Some("same-provider"), Some("other-values"), false),
            (Some("fabric-local"), None, false),
        ] {
            let fabric = providers
                .ib_fabrics
                .get_mut(DEFAULT_IB_FABRIC_NAME)
                .unwrap();
            fabric.backend = backend.map(str::to_owned);
            fabric.remote_pool = remote_pool.map(str::to_owned);
            let result = resolve_resource_pool_config(&providers, None);
            if accepted {
                let selected = result.expect("compatible fabric selection");
                assert_eq!(
                    selected.selections[&pool].backend_name.as_deref(),
                    Some("ordinary-provider")
                );
            } else {
                let error = result.expect_err("explicit fabric identity conflicts");
                assert!(
                    error.to_string().contains("conflicts with the PKey pool"),
                    "{error:#}"
                );
            }
        }

        ordinary.pools = Some(HashMap::from([(pool, ipv4_pool("192.0.2.0/30").into())]));
        let error = resolve_resource_pool_config(&ordinary, None)
            .expect_err("a configured address pool cannot supply fabric PKeys")
            .to_string();
        assert!(error.contains("conflicts with the PKey pool"), "{error}");

        // A disabled fabric still validates its explicitly configured selectors.
        config
            .ib_fabrics
            .get_mut(DEFAULT_IB_FABRIC_NAME)
            .unwrap()
            .remote_pool = Some("another-pool".to_owned());
        let error = resolve_resource_pool_config(&config, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("ib_fabrics.default.pkey"), "{error}");
        assert!(
            error.contains("requires remote_pool to equal its logical name"),
            "{error}"
        );
    }

    #[test]
    fn pool_preflight_rejects_invalid_legacy_selection_hidden_by_duplicate() {
        let mut config = minimal_carbide_config();
        config.resource_pool_backends = HashMap::from([
            ("local".to_owned(), ResourcePoolBackendConfig::Integrated),
            (
                "remote".to_owned(),
                ResourcePoolBackendConfig::Grpc {
                    endpoint: "http://unused.invalid:50051".parse().unwrap(),
                    tls: None,
                },
            ),
        ]);
        let pool: ResourcePoolConfig = ipv4_pool("10.0.0.0/24").into();
        let initial_objects = InitialObjectsConfig {
            pools: Some(HashMap::from([("test-pool".to_owned(), pool.clone())])),
            networks: None,
            vpcs: None,
        };
        value_scenarios!(
            run = |(backend, remote_pool, expected)| {
                let mut config = config.clone();
                config.pools = Some(HashMap::from([(
                    "test-pool".to_owned(),
                    ResourcePoolConfig {
                        backend: backend.map(str::to_owned),
                        remote_pool: remote_pool.map(str::to_owned),
                        ..pool.clone()
                    },
                )]));
                let error = validate_resource_pool_config(&config, Some(&initial_objects))
                    .unwrap_err().to_string();
                assert!(error.contains(expected), "{error}");
                assert!(error.contains("test-pool"), "{error}");
            };
            "every explicit backend must name a compatible definition" {
                (Some("missing"), None, "unknown backend") => (),
                (Some("remote"), None, "conflicting backend selections") => (),
            }
            "Integrated SQL inventory requires the logical pool name" {
                (Some("local"), Some("different"), "logical name") => (),
                (None, Some(""), "logical name") => (),
            }
        );
    }

    #[test]
    fn seed_data_merge_objects_enumerates_source_combinations() {
        let config = minimal_carbide_config();

        check_cases(
            [
                Case {
                    scenario: "an optional object kind may be absent",
                    input: MergeSources {
                        initial_objects: None,
                        carbide_config: None,
                        required: false,
                    },
                    expect: Yields(BTreeMap::new()),
                },
                Case {
                    scenario: "a required object kind must be declared",
                    input: MergeSources {
                        initial_objects: None,
                        carbide_config: None,
                        required: true,
                    },
                    expect: FailsWith(MergeFailure::MissingRequired),
                },
                Case {
                    scenario: "initial-objects definitions are authoritative on their own",
                    input: MergeSources {
                        initial_objects: Some(test_seed_map(&[("initial", 1)])),
                        carbide_config: None,
                        required: false,
                    },
                    expect: Yields(BTreeMap::from([("initial".to_string(), 1)])),
                },
                Case {
                    scenario: "legacy definitions are retained on their own",
                    input: MergeSources {
                        initial_objects: None,
                        carbide_config: Some(test_seed_map(&[("legacy", 2)])),
                        required: false,
                    },
                    expect: Yields(BTreeMap::from([("legacy".to_string(), 2)])),
                },
                Case {
                    scenario: "disjoint definitions are merged",
                    input: MergeSources {
                        initial_objects: Some(test_seed_map(&[("initial", 1)])),
                        carbide_config: Some(test_seed_map(&[("legacy", 2)])),
                        required: false,
                    },
                    expect: Yields(BTreeMap::from([
                        ("initial".to_string(), 1),
                        ("legacy".to_string(), 2),
                    ])),
                },
                Case {
                    scenario: "identical overlapping definitions are deduplicated",
                    input: MergeSources {
                        initial_objects: Some(test_seed_map(&[("shared", 1)])),
                        carbide_config: Some(test_seed_map(&[("shared", 1)])),
                        required: false,
                    },
                    expect: Yields(BTreeMap::from([("shared".to_string(), 1)])),
                },
                Case {
                    scenario: "every conflicting definition is reported",
                    input: MergeSources {
                        initial_objects: Some(test_seed_map(&[("alpha", 1), ("beta", 2)])),
                        carbide_config: Some(test_seed_map(&[("alpha", 3), ("beta", 4)])),
                        required: false,
                    },
                    expect: FailsWith(MergeFailure::Conflicts(BTreeSet::from([
                        "alpha".to_string(),
                        "beta".to_string(),
                    ]))),
                },
            ],
            |input| merge_test_seeds(input, &config),
        );
    }

    #[test]
    fn seed_data_resolve_wires_each_object_kind() {
        check_cases(
            [
                Case {
                    scenario: "network from initial-objects config",
                    input: ResolveInput::Object {
                        kind: SeedObjectKind::Network,
                        source: SeedSource::InitialObjects,
                    },
                    expect: Yields(seed_summary(&["test-network"], &[], &[])),
                },
                Case {
                    scenario: "network from legacy config",
                    input: ResolveInput::Object {
                        kind: SeedObjectKind::Network,
                        source: SeedSource::LegacyConfig,
                    },
                    expect: Yields(seed_summary(&["test-network"], &[], &[])),
                },
                Case {
                    scenario: "VPC from initial-objects config",
                    input: ResolveInput::Object {
                        kind: SeedObjectKind::Vpc,
                        source: SeedSource::InitialObjects,
                    },
                    expect: Yields(seed_summary(&[], &["test-vpc"], &[])),
                },
                Case {
                    scenario: "VPC from legacy config",
                    input: ResolveInput::Object {
                        kind: SeedObjectKind::Vpc,
                        source: SeedSource::LegacyConfig,
                    },
                    expect: Yields(seed_summary(&[], &["test-vpc"], &[])),
                },
                Case {
                    scenario: "resource pool from initial-objects config",
                    input: ResolveInput::Object {
                        kind: SeedObjectKind::Pool,
                        source: SeedSource::InitialObjects,
                    },
                    expect: Yields(seed_summary(&[], &[], &["test-pool"])),
                },
                Case {
                    scenario: "resource pool from legacy config",
                    input: ResolveInput::Object {
                        kind: SeedObjectKind::Pool,
                        source: SeedSource::LegacyConfig,
                    },
                    expect: Yields(seed_summary(&[], &[], &["test-pool"])),
                },
                Case {
                    scenario: "optional network and VPC definitions may both be absent",
                    input: ResolveInput::NoOptionalObjects,
                    expect: Yields(SeedSummary::default()),
                },
                Case {
                    scenario: "network conflicts propagate through resolution",
                    input: ResolveInput::ConflictingNetwork,
                    expect: FailsWith(ResolveFailure::Conflict("test-network".to_string())),
                },
                Case {
                    scenario: "VPC conflicts propagate through resolution",
                    input: ResolveInput::ConflictingVpc,
                    expect: FailsWith(ResolveFailure::Conflict("test-vpc".to_string())),
                },
                Case {
                    scenario: "invalid merged networks fail during resolution",
                    input: ResolveInput::InvalidNetwork,
                    expect: FailsWith(ResolveFailure::InvalidNetwork),
                },
                Case {
                    scenario: "initial-objects VPC overrides fail during resolution",
                    input: ResolveInput::InvalidVpcOverrides {
                        source: SeedSource::InitialObjects,
                    },
                    expect: FailsWith(ResolveFailure::InvalidVpcOverrides),
                },
                Case {
                    scenario: "legacy VPC overrides fail during resolution",
                    input: ResolveInput::InvalidVpcOverrides {
                        source: SeedSource::LegacyConfig,
                    },
                    expect: FailsWith(ResolveFailure::InvalidVpcOverrides),
                },
                Case {
                    scenario: "resource pool definitions remain required",
                    input: ResolveInput::MissingPools,
                    expect: FailsWith(ResolveFailure::MissingPools),
                },
            ],
            resolve_seed_data,
        );
    }

    #[test]
    fn seed_resolution_preserves_unexpected_config_validation_errors() {
        let error =
            model::ConfigValidationError::DuplicateTenantKeysetId("duplicate-keyset".to_string());
        assert_eq!(
            classify_config_validation_error(&error),
            ResolveFailure::Unexpected(error.to_string())
        );
    }

    // --- [bmc_proxy] pool selection ---------------------------------------

    fn selection_fixtures() -> (
        CarbideConfig,
        Arc<dyn CredentialManager>,
        Arc<dyn RedfishClientPool>,
        Arc<NvRedfishClientPool>,
    ) {
        let config = crate::test_support::default_config::get();
        let credential_manager: Arc<dyn CredentialManager> =
            Arc::new(carbide_secrets::test_support::credentials::TestCredentialManager::default());
        let (direct, _ops) = create_redfish_pool(
            &config,
            credential_manager.clone(),
            carbide_instrument::Instrumentation::noop(),
        )
        .expect("direct pool builds from the default test config");
        let direct_nv =
            carbide_redfish::nv_redfish::new_pool(config.site_explorer.bmc_proxy.clone());
        (config, credential_manager, direct, direct_nv)
    }

    /// With `[bmc_proxy]` absent or disabled, the general pool IS the direct
    /// pool -- the identical `Arc` -- and site-explorer gets no proxied
    /// pools, so disabled mode cannot change behavior.
    #[test]
    fn pools_are_direct_unless_bmc_proxy_is_enabled() {
        let test_meter = carbide_utils::test_support::test_meter::TestMeter::default();
        let (mut config, credential_manager, direct, direct_nv) = selection_fixtures();

        assert!(
            config.bmc_proxy.is_none(),
            "default test config has no section"
        );
        let pools = create_bmc_proxy_pools(
            &config,
            credential_manager.clone(),
            &direct,
            &direct_nv,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        )
        .expect("absent section selects pools");
        assert!(
            Arc::ptr_eq(&pools.general, &direct),
            "an absent [bmc_proxy] must alias the direct pool"
        );
        assert!(
            Arc::ptr_eq(&pools.drivers.routed, &direct_nv),
            "an absent [bmc_proxy] must alias the direct nv-redfish pool"
        );
        assert!(
            pools.site_explorer.is_none(),
            "an absent [bmc_proxy] must leave site-explorer direct"
        );

        config.bmc_proxy = Some(
            serde_json::from_value(serde_json::json!({ "enabled": false }))
                .expect("a disabled section parses without a url"),
        );
        let pools = create_bmc_proxy_pools(
            &config,
            credential_manager,
            &direct,
            &direct_nv,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        )
        .expect("disabled section selects pools");
        assert!(
            Arc::ptr_eq(&pools.general, &direct),
            "a disabled [bmc_proxy] must alias the direct pool"
        );
        assert!(
            Arc::ptr_eq(&pools.drivers.routed, &direct_nv),
            "a disabled [bmc_proxy] must alias the direct nv-redfish pool"
        );
        assert!(
            pools.site_explorer.is_none(),
            "a disabled [bmc_proxy] must leave site-explorer direct"
        );
    }

    /// With `[bmc_proxy]` enabled, the general pool is a distinct proxied
    /// pool built from the configured certificates, and site-explorer's
    /// proxied Redfish handle is that same pool -- never the direct one,
    /// which is left for credential-lifecycle work.
    #[test]
    fn pools_are_proxied_when_bmc_proxy_is_enabled() {
        let test_meter = carbide_utils::test_support::test_meter::TestMeter::default();
        let (mut config, credential_manager, direct, direct_nv) = selection_fixtures();
        let dir = tempfile::tempdir().expect("tempdir");
        config.bmc_proxy = Some(crate::bmc_proxy::test_config_with_generated_pems(&dir));

        let pools = create_bmc_proxy_pools(
            &config,
            credential_manager,
            &direct,
            &direct_nv,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        )
        .expect("an enabled section with readable certs builds the proxied pools");
        assert!(
            !Arc::ptr_eq(&pools.general, &direct),
            "an enabled [bmc_proxy] must select a distinct proxied pool"
        );
        let site_explorer = pools
            .site_explorer
            .expect("an enabled [bmc_proxy] must build site-explorer's proxied pools");
        assert!(
            Arc::ptr_eq(&site_explorer.redfish, &pools.general),
            "site-explorer's proxied Redfish handle must be the general (proxied) pool"
        );
        assert!(
            !Arc::ptr_eq(&pools.drivers.routed, &direct_nv),
            "an enabled [bmc_proxy] must select a distinct proxied nv-redfish pool"
        );
        assert!(
            Arc::ptr_eq(&site_explorer.nv_redfish, &pools.drivers.routed),
            "site-explorer's proxied nv-redfish handle must be the general (proxied) pool"
        );
        assert!(
            Arc::ptr_eq(&pools.drivers.direct, &direct_nv),
            "explicit credentials must keep the direct nv-redfish pool"
        );

        // The connector rejects a proxied direct pool, so this fails if the
        // pools are ever handed over swapped.
        config.bmc_backend = BmcBackend::Drivers;
        let connector = create_driver_connector(
            &config,
            pools.drivers,
            Arc::new(carbide_secrets::test_support::credentials::TestCredentialManager::default()),
            carbide_ipmi::test_support(),
            carbide_instrument::Instrumentation::noop(),
        )
        .expect("the proxied pools build a driver connector");
        assert!(connector.is_some(), "drivers mode builds a connector");
    }

    /// An enabled section without a url is a startup error, never a pool
    /// that silently dials BMCs directly.
    #[test]
    fn enabled_bmc_proxy_without_url_fails_startup() {
        let test_meter = carbide_utils::test_support::test_meter::TestMeter::default();
        let (mut config, credential_manager, direct, direct_nv) = selection_fixtures();
        config.bmc_proxy = Some(
            serde_json::from_value(serde_json::json!({ "enabled": true }))
                .expect("the section parses; the empty default address is rejected later"),
        );

        let Err(err) = create_bmc_proxy_pools(
            &config,
            credential_manager,
            &direct,
            &direct_nv,
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        ) else {
            panic!("an enabled section with no address must fail startup");
        };
        assert!(
            err.to_string().contains("required"),
            "the error should name the missing address, got: {err}"
        );
    }

    /// Verifies Core admits controller overrides only with disabled or scoped DPF when PF alignment
    /// is enabled, keeping boot PF lookup consistent with legacy unscoped forwarding. Startup
    /// rejects an enabled unscoped override without polling the DPF resource initialization future.
    /// Disabled alignment retains legacy override admission.
    #[tokio::test]
    async fn dpu_host_pf_controller_admission_requires_scoped_dpf_overrides() {
        use carbide_test_support::Outcome::{Fails, Yields};
        use carbide_test_support::scenarios;

        scenarios!(
            run = |(alignment_enabled, dpf_enabled, scoped, controller)| {
                // Keep unrelated API defaults fixed while varying the controller-admission inputs.
                let mut config = minimal_carbide_config();
                config.bf4_host_pf_alignment_enabled = alignment_enabled;
                config.dpf.enabled = dpf_enabled;
                config.dpf.deployment_scoped_service_interfaces = scoped;
                config.dpu_host_pf_pci_controller_id = controller;

                // Exercise the admission check shared by configuration loading and DPF startup.
                config.validate_dpu_host_pf_controller().map_err(drop)
            };
            "supported controller policies" {
                // Disabled alignment leaves the unused override outside the new admission policy.
                (false, true, false, 7) => Yields(()),
                // Disabled DPF publishes no forwarding resources that could conflict with an
                // override.
                (true, false, false, 7) => Yields(()),
                // Existing unscoped resources remain supported with their established controller.
                (true, true, false, 1) => Yields(()),
                // Deployment scoping permits BF4 forwarding to use the configured controller.
                (true, true, true, 7) => Yields(()),
            }
            "unsupported controller policy" {
                // Enabled unscoped forwarding cannot represent a controller override safely.
                (true, true, false, 7) => Fails,
            }
        );

        // Set an enabled unscoped override while keeping unrelated startup inputs at their
        // defaults.
        let mut config = minimal_carbide_config();
        config.bf4_host_pf_alignment_enabled = true;
        config.dpf.enabled = true;
        config.dpf.deployment_scoped_service_interfaces = false;
        config.dpu_host_pf_pci_controller_id = 7;

        // Expose premature resource initialization through a distinct sentinel error.
        let resources_polled = std::cell::Cell::new(false);
        let resource_initialization = async {
            resources_polled.set(true);
            Err::<Arc<dyn DpfOperations>, eyre::Report>(eyre::eyre!(
                "DPF resource construction sentinel"
            ))
        };

        // Exercise the startup coordinator that validates configuration before resource
        // initialization.
        let error = initialize_dpf_sdk(&config, "test-platform-version", resource_initialization)
            .await
            .expect_err("an unscoped controller override must stop DPF initialization");

        // Require the controller diagnostic so failure in the resource future cannot pass this
        // check.
        let message = error.to_string();
        assert!(
            message.contains("dpu_host_pf_pci_controller_id overrides require dpf.deployment_scoped_service_interfaces=true"),
            "{message}"
        );
        // Reject even a discarded initialization result because polling can already perform
        // Kubernetes I/O.
        assert!(!resources_polled.get());
    }

    /// Verifies Core startup rejects BF4 topology that disagrees with the configured host PF when
    /// alignment is enabled. Matching controller/PF inputs must still reach the ordinary SDK
    /// validation path. Disabled alignment retains valid explicit controller/PF topologies.
    #[test]
    fn bf4_intercept_topology_requires_the_configured_controller_and_pf_zero() {
        use carbide_test_support::value_scenarios;

        value_scenarios!(
            run = |(alignment_enabled, controller, pf)| {
                // Keep Astra's required scoping and software source fixed while varying alignment
                // and hardware identity.
                let mut config = crate::test_support::default_config::with_dpf_intercept_topology(&[]);
                config.bf4_host_pf_alignment_enabled = alignment_enabled;
                config.dpf.deployment_scoped_service_interfaces = true;
                config.dpu_host_pf_pci_controller_id = 7;
                for interface in config.vmaas_config.as_mut().expect("VMaaS config")
                    .bridging.as_mut().expect("bridging").host_representor_intercept_bridging.values_mut()
                {
                    let identity = interface.dpf_interface.as_mut().expect("typed DPF identity");
                    identity.controller_id = controller;
                    identity.pf_id = pf;
                }
                let topology = normalize_dpf_intercept_bridging(
                    config.vmaas_config.as_ref(), config.dpu_config.num_of_vfs,
                ).expect("valid shared topology").expect("configured topology");
                let deployment = crate::cfg::file::DpfDeploymentConfig {
                    bfb_url: None, ..Default::default()
                };
                // Build the real startup configuration to prove the check runs before resource
                // publication.
                build_dpf_init_config(
                    &config, &deployment, DpuDeploymentType::Bf4Astra,
                    Some(carbide_dpf::BlueFieldSoftwareParams {
                        os_iso: "http://example.com/astra.iso".to_string(),
                        pldm_fw_bundle: Some(BTreeMap::from([(
                            "psid".to_string(), "http://example.com/astra.pldm".to_string(),
                        )])),
                    }),
                    ServiceVpcSlots::default(), Some(&topology),
                ).is_ok()
            };
            "supported host PF policies" {
                // An explicit nondefault controller remains usable when both configurations agree.
                (true, 7, 0) => true,
                // Disabled alignment leaves a nonzero PF on another controller valid in the SDK.
                (false, 1, 1) => true,
            }
            "conflicting host PF" {
                // A different controller would send forwarding to another hardware function.
                (true, 1, 0) => false,
                // A matching controller does not make a nonzero PF the configured boot PF.
                (true, 7, 1) => false,
            }
        );
    }
}
