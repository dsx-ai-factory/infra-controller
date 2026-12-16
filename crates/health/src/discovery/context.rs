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
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use carbide_uuid::machine::MachineId;
use carbide_uuid::nvlink::NvLinkDomainId;
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::rack::RackId;
use prometheus::{Histogram, HistogramOpts};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::DiscoveryShutdown;
use super::reachability::ReachabilitySpec;
use crate::HealthError;
use crate::api_client::ApiClientWrapper;
use crate::bmc::BmcClient;
use crate::collectors::{
    Collector, GnmiRetainedCache, LogDowngradeRegistry, NmxcSchemaOverride, SharedInventory,
};
use crate::config::{
    AttributesConfig, Config, Configurable, DiscoveryConfig, DriveHealthConfig,
    FirmwareCollectorConfig as FirmwareCollectorOptions, GpuInventoryConfig,
    LeakDetectorCollectorConfig as LeakDetectorCollectorOptions,
    LogsCollectorConfig as LogsCollectorOptions, ManagerCollectorConfig as ManagerCollectorOptions,
    MetricsCollectorConfig as MetricsCollectorOptions, MtlsProfileConfig,
    NmxcCollectorConfig as NmxcCollectorOptions, NmxtCollectorConfig as NmxtCollectorOptions,
    NvueCollectorConfig as NvueCollectorOptions, ReachabilityCollectorConfig,
    SensorCollectorConfig as SensorCollectorOptions,
    TelemetryCollectorConfig as TelemetryCollectorOptions,
};
use crate::endpoint::{BmcEndpoint, EndpointMetadata};
use crate::inventory::InventoryMetrics;
use crate::limiter::RateLimiter;
use crate::metrics::{MetricsManager, operation_duration_buckets_seconds};
use crate::tls::MtlsHttpClientProvider;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(super) enum CollectorKind {
    Discovery,
    Sensor,
    Metrics,
    Telemetry,
    Logs,
    Firmware,
    LeakDetector,
    Nmxt,
    Nmxc,
    NvueRest,
    NvueGnmi,
    GpuInventory,
    DriveHealth,
    Manager,
    Reachability,
}

impl CollectorKind {
    pub(super) const ALL: [CollectorKind; 14] = [
        CollectorKind::Discovery,
        CollectorKind::Sensor,
        CollectorKind::Metrics,
        CollectorKind::Telemetry,
        CollectorKind::Logs,
        CollectorKind::Firmware,
        CollectorKind::LeakDetector,
        CollectorKind::Nmxt,
        CollectorKind::Nmxc,
        CollectorKind::NvueRest,
        CollectorKind::NvueGnmi,
        CollectorKind::GpuInventory,
        CollectorKind::DriveHealth,
        CollectorKind::Manager,
    ];
}

/// Endpoint details that collectors capture at startup and do not refresh.
///
/// The endpoint key can stay the same while these change, for example when an
/// API-discovered MAC reports a new BMC address or a file inventory reassigns
/// a BMC IP to another rack. The rack and machine are fixed in the client's
/// BMC latency labels, so a change needs the collectors to pick up a rebuilt
/// client. Credentials are not tracked: running clients pick up rotated
/// credentials through their refresh-on-authentication-failure path.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct EndpointConnection {
    ip: IpAddr,
    port: Option<u16>,
    rack_id: Option<RackId>,
    machine_id: Option<MachineId>,
}

impl EndpointConnection {
    pub(super) fn of(endpoint: &BmcEndpoint) -> Self {
        Self {
            ip: endpoint.addr.ip,
            port: endpoint.addr.port,
            rack_id: endpoint.rack_id.clone(),
            machine_id: match &endpoint.metadata {
                Some(EndpointMetadata::Machine(machine)) => machine.machine_id,
                _ => None,
            },
        }
    }
}

pub(super) struct CollectorState {
    discovery: HashMap<Cow<'static, str>, Collector>,
    sensors: HashMap<Cow<'static, str>, Collector>,
    metrics: HashMap<Cow<'static, str>, Collector>,
    telemetry: HashMap<Cow<'static, str>, Collector>,
    firmware: HashMap<Cow<'static, str>, Collector>,
    leak_detector: HashMap<Cow<'static, str>, Collector>,
    logs: HashMap<Cow<'static, str>, Collector>,
    nmxt: HashMap<Cow<'static, str>, Collector>,
    nmxc: HashMap<Cow<'static, str>, Collector>,
    nvue_rest: HashMap<Cow<'static, str>, Collector>,
    nvue_gnmi: HashMap<Cow<'static, str>, Collector>,
    gnmi_caches: HashMap<Cow<'static, str>, GnmiRetainedCache>,
    gpu_inventory: HashMap<Cow<'static, str>, Collector>,
    drive_health: HashMap<Cow<'static, str>, Collector>,
    manager: HashMap<Cow<'static, str>, Collector>,
    reachability: HashMap<Cow<'static, str>, Collector>,
    inventories: HashMap<Cow<'static, str>, SharedInventory<BmcClient>>,
    machine_domain_uuids: HashMap<Cow<'static, str>, Option<NvLinkDomainId>>,
    switch_metadata: HashMap<Cow<'static, str>, (Option<NvLinkDomainId>, Option<String>)>,
    power_shelf_ids: HashMap<Cow<'static, str>, Option<PowerShelfId>>,
    endpoint_connections: HashMap<Cow<'static, str>, EndpointConnection>,
    pub(super) reachability_specs: HashMap<Cow<'static, str>, ReachabilitySpec>,
    stopping: JoinSet<()>,
}

impl CollectorState {
    /// Stores the first value as a baseline and reports subsequent changes.
    fn observe_value<T: PartialEq>(
        values: &mut HashMap<Cow<'static, str>, T>,
        key: &str,
        value: T,
    ) -> bool {
        match values.get_mut(key) {
            Some(previous) if previous != &value => {
                *previous = value;
                true
            }
            Some(_) => false,
            None => {
                values.insert(Cow::Owned(key.to_string()), value);
                false
            }
        }
    }

    fn new() -> Self {
        Self {
            discovery: HashMap::new(),
            sensors: HashMap::new(),
            metrics: HashMap::new(),
            telemetry: HashMap::new(),
            firmware: HashMap::new(),
            leak_detector: HashMap::new(),
            logs: HashMap::new(),
            nmxt: HashMap::new(),
            nmxc: HashMap::new(),
            nvue_rest: HashMap::new(),
            nvue_gnmi: HashMap::new(),
            gnmi_caches: HashMap::new(),
            gpu_inventory: HashMap::new(),
            drive_health: HashMap::new(),
            manager: HashMap::new(),
            reachability: HashMap::new(),
            inventories: HashMap::new(),
            machine_domain_uuids: HashMap::new(),
            switch_metadata: HashMap::new(),
            power_shelf_ids: HashMap::new(),
            endpoint_connections: HashMap::new(),
            reachability_specs: HashMap::new(),
            stopping: JoinSet::new(),
        }
    }

    /// Stops `collectors` in tasks this state owns, so a cancelled caller
    /// leaves them for [`DiscoveryLoopContext::drain_collectors`].
    pub(super) fn start_stopping(&mut self, collectors: Vec<Collector>) {
        for collector in collectors {
            self.stopping.spawn(collector.stop());
        }
    }

    /// Stops `collectors` and waits for every stop this state has started.
    pub(super) async fn stop(&mut self, collectors: Vec<Collector>) {
        self.start_stopping(collectors);
        while self.stopping.join_next().await.is_some() {}
    }

    fn map(&self, kind: CollectorKind) -> &HashMap<Cow<'static, str>, Collector> {
        match kind {
            CollectorKind::Discovery => &self.discovery,
            CollectorKind::Sensor => &self.sensors,
            CollectorKind::Metrics => &self.metrics,
            CollectorKind::Telemetry => &self.telemetry,
            CollectorKind::Logs => &self.logs,
            CollectorKind::Firmware => &self.firmware,
            CollectorKind::LeakDetector => &self.leak_detector,
            CollectorKind::Nmxt => &self.nmxt,
            CollectorKind::Nmxc => &self.nmxc,
            CollectorKind::NvueRest => &self.nvue_rest,
            CollectorKind::NvueGnmi => &self.nvue_gnmi,
            CollectorKind::GpuInventory => &self.gpu_inventory,
            CollectorKind::DriveHealth => &self.drive_health,
            CollectorKind::Manager => &self.manager,
            CollectorKind::Reachability => &self.reachability,
        }
    }

    pub(super) fn map_mut(
        &mut self,
        kind: CollectorKind,
    ) -> &mut HashMap<Cow<'static, str>, Collector> {
        match kind {
            CollectorKind::Discovery => &mut self.discovery,
            CollectorKind::Sensor => &mut self.sensors,
            CollectorKind::Metrics => &mut self.metrics,
            CollectorKind::Telemetry => &mut self.telemetry,
            CollectorKind::Logs => &mut self.logs,
            CollectorKind::Firmware => &mut self.firmware,
            CollectorKind::LeakDetector => &mut self.leak_detector,
            CollectorKind::Nmxt => &mut self.nmxt,
            CollectorKind::Nmxc => &mut self.nmxc,
            CollectorKind::NvueRest => &mut self.nvue_rest,
            CollectorKind::NvueGnmi => &mut self.nvue_gnmi,
            CollectorKind::GpuInventory => &mut self.gpu_inventory,
            CollectorKind::DriveHealth => &mut self.drive_health,
            CollectorKind::Manager => &mut self.manager,
            CollectorKind::Reachability => &mut self.reachability,
        }
    }

    pub(super) fn inventory_for(&mut self, key: &str) -> SharedInventory<BmcClient> {
        if let Some(shared) = self.inventories.get(key) {
            return shared.clone();
        }
        let shared = Arc::new(ArcSwapOption::empty());
        self.inventories
            .insert(Cow::Owned(key.to_string()), shared.clone());
        shared
    }

    /// Retains incremental gNMI readings until the endpoint leaves discovery.
    pub(super) fn gnmi_cache_for(&mut self, key: &str) -> &mut GnmiRetainedCache {
        self.gnmi_caches
            .entry(Cow::Owned(key.to_string()))
            .or_default()
    }

    /// Releases inventory and retained gNMI readings for an absent endpoint.
    pub(super) fn remove_endpoint_caches(&mut self, key: &str) {
        self.inventories.remove(key);
        self.gnmi_caches.remove(key);
    }

    /// Records the latest machine domain and reports whether it changed.
    ///
    /// The first observation establishes a baseline without forcing a restart.
    /// Later transitions between absent and present values, or between two UUIDs,
    /// require a restart because running collectors retain their startup metadata.
    pub(super) fn observe_machine_domain(
        &mut self,
        key: &str,
        domain_uuid: Option<NvLinkDomainId>,
    ) -> bool {
        Self::observe_value(&mut self.machine_domain_uuids, key, domain_uuid)
    }

    /// Removes baselines for machines absent from the discovery pass.
    pub(super) fn retain_machine_domains(&mut self, active_endpoints: &HashSet<Cow<'static, str>>) {
        self.machine_domain_uuids
            .retain(|key, _| active_endpoints.contains(key));
    }

    /// Records the latest switch domain and serial and reports whether either changed.
    ///
    /// The first observation establishes a baseline without forcing a restart.
    /// Later transitions between absent and present values, or different values,
    /// require a restart because running collectors retain their startup metadata.
    pub(super) fn observe_switch_metadata(
        &mut self,
        key: &str,
        domain_uuid: Option<NvLinkDomainId>,
        serial: Option<String>,
    ) -> bool {
        Self::observe_value(&mut self.switch_metadata, key, (domain_uuid, serial))
    }

    pub(super) fn retain_switch_metadata(
        &mut self,
        active_switch_endpoints: &HashSet<Cow<'static, str>>,
    ) {
        self.switch_metadata
            .retain(|key, _| active_switch_endpoints.contains(key));
    }

    /// Records the latest PowerShelf ID and reports whether it changed.
    ///
    /// Running collectors retain their startup metadata, so a changed ID
    /// requires a restart before sinks can publish the updated identity.
    pub(super) fn observe_power_shelf_id(
        &mut self,
        key: &str,
        power_shelf_id: Option<PowerShelfId>,
    ) -> bool {
        Self::observe_value(&mut self.power_shelf_ids, key, power_shelf_id)
    }

    /// Removes saved PowerShelf IDs for endpoints absent from the discovery pass.
    pub(super) fn retain_power_shelf_ids(
        &mut self,
        active_power_shelf_endpoints: &HashSet<Cow<'static, str>>,
    ) {
        self.power_shelf_ids
            .retain(|key, _| active_power_shelf_endpoints.contains(key));
    }

    /// Records the latest connection details and reports whether they changed.
    ///
    /// The first observation establishes a baseline without forcing a restart.
    /// Running collectors keep the client and rack captured at startup, so a
    /// later change requires a restart before new requests and telemetry use it.
    pub(super) fn observe_endpoint_connection(
        &mut self,
        key: &str,
        connection: EndpointConnection,
    ) -> bool {
        Self::observe_value(&mut self.endpoint_connections, key, connection)
    }

    /// Removes saved connection details for endpoints absent from the discovery pass.
    pub(super) fn retain_endpoint_connections(
        &mut self,
        active_endpoints: &HashSet<Cow<'static, str>>,
    ) {
        self.endpoint_connections
            .retain(|key, _| active_endpoints.contains(key));
    }

    pub(super) fn contains(&self, kind: CollectorKind, key: &str) -> bool {
        self.map(kind).contains_key(key)
    }

    pub(super) fn insert(
        &mut self,
        kind: CollectorKind,
        key: Cow<'static, str>,
        collector: Collector,
    ) {
        self.map_mut(kind).insert(key, collector);
    }

    pub(super) fn len(&self, kind: CollectorKind) -> usize {
        self.map(kind).len()
    }

    /// Removes and returns every started collector, including reachability,
    /// which `CollectorKind::ALL` omits.
    fn take_all(&mut self) -> Vec<Collector> {
        let mut collectors = Vec::new();

        for kind in CollectorKind::ALL
            .into_iter()
            .chain(std::iter::once(CollectorKind::Reachability))
        {
            collectors.extend(self.map_mut(kind).drain().map(|(_, collector)| collector));
        }

        collectors
    }

    /// Counts distinct endpoint keys with registered collectors.
    /// Retained caches and inventory entries do not contribute.
    pub(super) fn active_endpoint_count(&self) -> usize {
        CollectorKind::ALL
            .into_iter()
            .chain([CollectorKind::Reachability])
            .flat_map(|kind| self.map(kind).keys())
            .collect::<HashSet<_>>()
            .len()
    }

    pub(super) fn removed_keys(
        &self,
        active_keys: &HashSet<Cow<'static, str>>,
    ) -> HashSet<Cow<'static, str>> {
        self.discovery
            .keys()
            .chain(self.sensors.keys())
            .chain(self.metrics.keys())
            .chain(self.telemetry.keys())
            .chain(self.logs.keys())
            .chain(self.firmware.keys())
            .chain(self.leak_detector.keys())
            .chain(self.nmxt.keys())
            .chain(self.nmxc.keys())
            .chain(self.nvue_rest.keys())
            .chain(self.nvue_gnmi.keys())
            .chain(self.gnmi_caches.keys())
            .chain(self.gpu_inventory.keys())
            .chain(self.drive_health.keys())
            .chain(self.manager.keys())
            .filter(|key| !active_keys.contains(*key))
            .cloned()
            .collect()
    }

    /// Releases Logs parents after auto-mode transitions and gNMI parents after
    /// supervised failure, allowing the normal spawn pass to replace them.
    pub(super) fn prune_finished_collectors(&mut self) {
        for kind in [CollectorKind::Logs, CollectorKind::NvueGnmi] {
            self.map_mut(kind).retain(|key, collector| {
                if collector.is_finished() {
                    tracing::info!(
                        endpoint_key = %key,
                        collector_kind = ?kind,
                        "pruning finished collector (task exited); discovery will respawn"
                    );
                    false
                } else {
                    true
                }
            });
        }
    }
}

pub struct DiscoveryLoopContext {
    pub(crate) instrumentation: carbide_instrument::Instrumentation,
    pub(super) collectors: CollectorState,
    pub(crate) discovery_iteration_histogram: Histogram,
    pub(crate) discovery_endpoint_fetch_histogram: Histogram,
    pub(crate) inventory_metrics: InventoryMetrics,
    pub(crate) limiter: Arc<dyn RateLimiter>,
    pub(crate) bmc_request_concurrency: NonZeroUsize,
    pub(crate) metrics_manager: Arc<MetricsManager>,
    pub(crate) discovery_config: DiscoveryConfig,
    pub(crate) sensors_config: Configurable<SensorCollectorOptions>,
    pub(crate) metrics_config: Configurable<MetricsCollectorOptions>,
    pub(crate) telemetry_config: Configurable<TelemetryCollectorOptions>,
    pub(crate) logs_config: Configurable<LogsCollectorOptions>,
    pub(crate) firmware_config: Configurable<FirmwareCollectorOptions>,
    pub(crate) resource_status_processor_enabled: bool,
    pub(crate) manager_config: Configurable<ManagerCollectorOptions>,
    pub(crate) leak_detector_config: Configurable<LeakDetectorCollectorOptions>,
    pub(crate) nmxt_config: Configurable<NmxtCollectorOptions>,
    pub(crate) nmxc_config: Configurable<NmxcCollectorOptions>,
    pub(crate) nmxc_schema_override: Option<Arc<NmxcSchemaOverride>>,
    pub(crate) nvue_config: Configurable<NvueCollectorOptions>,
    pub(crate) tls_config: Option<MtlsProfileConfig>,
    pub(crate) tls_http_client_provider: Option<MtlsHttpClientProvider>,

    /// Whether any enabled sink consumes `CollectorEvent::Log` payloads.
    pub(crate) log_event_sink_enabled: bool,

    /// Whether NMX-C domain health reports have an enabled consumer.
    pub(crate) nvlink_domain_health_report_sink_enabled: bool,

    /// Active reachability configuration.
    ///
    /// This is absent when the collector is disabled or no metric or log sink
    /// can consume its observations.
    pub(super) reachability_config: Option<ReachabilityCollectorConfig>,
    pub(crate) gpu_inventory_config: Configurable<GpuInventoryConfig>,
    pub(super) drive_health_config: Configurable<DriveHealthConfig>,
    pub(crate) api_client: Option<Arc<ApiClientWrapper>>,
    pub(crate) log_downgrade_registry: Arc<LogDowngradeRegistry>,

    /// Wakes endpoint discovery when an auto-mode log collector changes mode.
    pub(crate) collector_transition_notify: Arc<Notify>,

    /// Whether log collectors should attach diagnostic payload carriers.
    pub(crate) logs_include_diagnostics: bool,

    /// Opt-in identity attributes attached to logs and metric datapoints.
    pub(crate) attributes: AttributesConfig,
}

impl DiscoveryLoopContext {
    /// Creates discovery state whose Event metrics use the supplied instrumentation.
    /// Retain its provider until discovery and its collectors stop.
    pub fn new(
        limiter: Arc<dyn RateLimiter>,
        metrics_manager: Arc<MetricsManager>,
        config: Arc<Config>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Result<Self, HealthError> {
        let nmxc_schema_override = load_nmxc_schema_override(&config)?;
        Self::new_with_tls_config(
            limiter,
            metrics_manager,
            config,
            None,
            nmxc_schema_override,
            instrumentation,
        )
    }

    pub(crate) fn new_with_tls_config(
        limiter: Arc<dyn RateLimiter>,
        metrics_manager: Arc<MetricsManager>,
        config: Arc<Config>,
        tls_config: Option<MtlsProfileConfig>,
        nmxc_schema_override: Option<Arc<NmxcSchemaOverride>>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Result<Self, HealthError> {
        let registry = metrics_manager.global_registry();

        let metrics_prefix = &config.metrics.prefix;

        let discovery_iteration_histogram = Histogram::with_opts(
            HistogramOpts::new(
                format!("{metrics_prefix}_discovery_iteration_seconds"),
                "Duration of full discovery loop iteration",
            )
            .buckets(operation_duration_buckets_seconds()),
        )?;
        registry.register(Box::new(discovery_iteration_histogram.clone()))?;

        let discovery_endpoint_fetch_histogram = Histogram::with_opts(
            HistogramOpts::new(
                format!("{metrics_prefix}_discovery_endpoint_fetch_seconds"),
                "Duration of API call to fetch BMC endpoints",
            )
            .buckets(operation_duration_buckets_seconds()),
        )?;
        registry.register(Box::new(discovery_endpoint_fetch_histogram.clone()))?;

        let inventory_metrics = InventoryMetrics::new(registry, metrics_prefix)?;

        let tls_config = tls_config.or_else(|| config.tls.switch.clone());

        // Periodic HTTP switch collectors share one provider because
        // `[tls.switch]` is a single profile. The shortest enabled HTTP poll
        // interval bounds cert reload staleness without rebuilding a client per
        // switch target.
        let tls_http_client_provider = tls_config.clone().and_then(|tls_config| {
            switch_http_reload_interval(&config)
                .map(|reload_interval| MtlsHttpClientProvider::new(tls_config, reload_interval))
        });

        let reachability_config =
            if config.sinks.prometheus.is_enabled() || config.sinks.includes_log_events() {
                config.collectors.reachability.as_option().cloned()
            } else {
                None
            };

        Ok(Self {
            instrumentation: instrumentation.clone(),
            collectors: CollectorState::new(),
            discovery_iteration_histogram,
            discovery_endpoint_fetch_histogram,
            inventory_metrics,
            limiter,
            bmc_request_concurrency: config.bmc_request_concurrency,
            metrics_manager,
            discovery_config: config.collectors.discovery.clone(),
            sensors_config: config.collectors.sensors.clone(),
            metrics_config: config.collectors.metrics.clone(),
            telemetry_config: config.collectors.telemetry.clone(),
            logs_config: config.collectors.logs.clone(),
            firmware_config: config.collectors.firmware.clone(),
            resource_status_processor_enabled: config.processors.resource_status.is_enabled(),
            manager_config: config.collectors.manager.clone(),
            leak_detector_config: config.collectors.leak_detector.clone(),
            nmxt_config: config.collectors.nmxt.clone(),
            nmxc_config: config.collectors.nmxc.clone(),
            nmxc_schema_override,
            nvue_config: config.collectors.nvue.clone(),
            tls_config,
            tls_http_client_provider,
            log_event_sink_enabled: config.sinks.includes_log_events(),
            nvlink_domain_health_report_sink_enabled: config
                .sinks
                .nvlink_domain_health_report
                .is_enabled(),
            reachability_config,
            gpu_inventory_config: config.collectors.gpu_inventory.clone(),
            drive_health_config: config.collectors.drive_health.clone(),
            api_client: match &config.endpoint_sources.carbide_api {
                Configurable::Enabled(source_cfg) => Some(Arc::new(ApiClientWrapper::new(
                    source_cfg.root_ca.clone(),
                    source_cfg.client_cert.clone(),
                    source_cfg.client_key.clone(),
                    &source_cfg.api_url,
                    instrumentation,
                ))),
                _ => None,
            },
            log_downgrade_registry: Arc::new(LogDowngradeRegistry::new()),
            collector_transition_notify: Arc::new(Notify::new()),
            logs_include_diagnostics: config.sinks.includes_log_diagnostics(),
            attributes: config.attributes.clone(),
        })
    }

    /// Stops every started collector, including those discovery was already
    /// stopping, concurrently before `deadline`; collectors still running when it
    /// passes are abandoned and counted as `timed_out`.
    pub(crate) async fn drain_collectors(&mut self, deadline: Instant) -> DiscoveryShutdown {
        let collectors = self.collectors.take_all();
        self.collectors.start_stopping(collectors);
        let mut stopping = std::mem::take(&mut self.collectors.stopping);
        let total = stopping.len();

        if total == 0 {
            return DiscoveryShutdown::default();
        }

        let mut closed = 0;

        tokio::time::timeout_at(deadline, async {
            while stopping.join_next().await.is_some() {
                closed += 1;
            }
        })
        .await
        .ok();

        DiscoveryShutdown {
            closed,
            timed_out: total - closed,
        }
    }
}

pub(crate) fn load_nmxc_schema_override(
    config: &Config,
) -> Result<Option<Arc<NmxcSchemaOverride>>, HealthError> {
    let Some(nmxc) = config.collectors.nmxc.as_option() else {
        return Ok(None);
    };

    let Some(schema_override) = &nmxc.schema_override else {
        return Ok(None);
    };

    NmxcSchemaOverride::load(schema_override, nmxc)
        .map(Arc::new)
        .map(Some)
        .map_err(|error| HealthError::NmxcSchemaOverride(Box::new(error)))
}

/// Returns the cadence at which periodic HTTP switch collectors reload mTLS material.
fn switch_http_reload_interval(config: &Config) -> Option<Duration> {
    let mut reload_interval = None;

    if let Configurable::Enabled(nmxt_config) = &config.collectors.nmxt {
        reload_interval = Some(nmxt_config.scrape_interval);
    }

    if let Configurable::Enabled(nvue_config) = &config.collectors.nvue
        && let Configurable::Enabled(rest_config) = &nvue_config.rest
    {
        reload_interval = Some(
            reload_interval
                .map(|existing: Duration| existing.min(rest_config.poll_interval))
                .unwrap_or(rest_config.poll_interval),
        );
    }

    reload_interval
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::HashSet;

    use carbide_test_support::{Check, check_values};

    use super::*;
    use crate::collectors::Collector;
    use crate::config::MtlsProfileConfig;

    fn noop_collector() -> Collector {
        Collector::spawn_task(|_| async {})
    }

    #[tokio::test]
    async fn active_endpoint_count_deduplicates_collectors_and_excludes_retained_state() {
        check_values(
            [
                Check {
                    scenario: "retained state without collectors",
                    input: vec![],
                    expect: 0,
                },
                Check {
                    scenario: "distinct endpoints across overlapping collector types",
                    input: vec![
                        (CollectorKind::Sensor, "bmc"),
                        (CollectorKind::Metrics, "bmc"),
                        (CollectorKind::NvueRest, "switch"),
                    ],
                    expect: 2,
                },
                Check {
                    scenario: "reachability without other collectors",
                    input: vec![(CollectorKind::Reachability, "host")],
                    expect: 1,
                },
            ],
            |collectors| {
                let mut state = CollectorState::new();
                state.gnmi_cache_for("retained-gnmi");
                state.inventory_for("retained-inventory");

                for (kind, key) in collectors {
                    state.insert(kind, Cow::Borrowed(key), noop_collector());
                }

                state.active_endpoint_count()
            },
        );
    }

    #[tokio::test]
    async fn removed_keys_includes_nvue_gnmi_collectors() {
        let mut state = CollectorState::new();
        state.insert(
            CollectorKind::NvueGnmi,
            Cow::Borrowed("removed-gNMI-endpoint"),
            noop_collector(),
        );
        state.insert(
            CollectorKind::NvueRest,
            Cow::Borrowed("active-rest-endpoint"),
            noop_collector(),
        );

        let active = HashSet::from([Cow::Borrowed("active-rest-endpoint")]);
        let removed = state.removed_keys(&active);

        assert!(removed.contains(&Cow::Borrowed("removed-gNMI-endpoint")));
        assert!(!removed.contains(&Cow::Borrowed("active-rest-endpoint")));
    }

    #[test]
    fn context_carries_tls_switch_config() {
        let mut config = Config::default();

        let tls_config = MtlsProfileConfig {
            ca_cert_path: "/switch/ca.crt".into(),
            client_cert_path: "/switch/tls.crt".into(),
            client_key_path: "/switch/tls.key".into(),
            tls_server_name: Some("switches.example.forge".to_string()),
        };

        config.tls.switch = Some(tls_config.clone());

        let context = DiscoveryLoopContext::new(
            Arc::new(crate::limiter::NoopLimiter),
            Arc::new(MetricsManager::new("tls_context").expect("metrics manager")),
            Arc::new(config),
            carbide_instrument::Instrumentation::noop(),
        )
        .expect("context should initialize");

        let actual_tls_config = context
            .tls_config
            .as_ref()
            .expect("[tls.switch] config should be present");

        assert_eq!(actual_tls_config, &tls_config);
    }

    #[tokio::test]
    async fn drain_collectors_stops_the_fleet_within_the_budget() {
        let mut context = DiscoveryLoopContext::new(
            Arc::new(crate::limiter::NoopLimiter),
            Arc::new(MetricsManager::new("drain_collectors").expect("metrics manager")),
            Arc::new(Config::default()),
            carbide_instrument::Instrumentation::noop(),
        )
        .expect("context should initialize");

        context.collectors.insert(
            CollectorKind::Sensor,
            Cow::Borrowed("stopping"),
            noop_collector(),
        );

        context.collectors.insert(
            CollectorKind::Reachability,
            Cow::Borrowed("stopping-reachability"),
            noop_collector(),
        );

        context.collectors.insert(
            CollectorKind::Logs,
            Cow::Borrowed("stuck"),
            Collector::spawn_task(|_| async { std::future::pending::<()>().await }),
        );

        let shutdown = context
            .drain_collectors(Instant::now() + Duration::from_millis(100))
            .await;

        assert_eq!(shutdown.closed, 2);
        assert_eq!(shutdown.timed_out, 1);
        assert!(context.collectors.take_all().is_empty());
    }
}
