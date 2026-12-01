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
use std::time::Duration;

use async_trait::async_trait;
use nv_redfish::bmc_http::reqwest::{
    BmcError, Client as ReqwestClient, ClientParams as ReqwestClientParams,
};
use prometheus::{Gauge, GaugeVec, Opts};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub mod api_client;
pub mod bmc;
pub mod collectors;
pub mod config;
pub mod discovery;
pub mod endpoint;
mod inventory;
pub mod limiter;
pub mod metrics;
pub mod otlp;
pub mod processor;
pub mod sharding;
pub mod sink;
mod static_credentials;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

mod tls;

pub use config::Config;
pub use discovery::{DiscoveryIterationStats, DiscoveryLoopContext};

use crate::api_client::{ApiClientWrapper, ApiEndpointSource};
use crate::collectors::BackoffConfig;
use crate::config::Configurable;
use crate::endpoint::{
    ClusterEndpointSource, CompositeEndpointSource, EndpointSource, StaticEndpointSource,
};
use crate::limiter::{BucketLimiter, NoopLimiter, RateLimiter};
use crate::metrics::{BmcLatencyMetrics, MetricsManager, spawn_metrics_server};
use crate::processor::{
    BmcIntrusionEventProcessor, EventProcessingPipeline, EventProcessor, HealthReportProcessor,
    LeakEventProcessor, NmxcDomainStateProcessor, RackLeakProcessor, ResourceStatusProcessor,
};
use crate::sharding::ShardManager;
use crate::sink::event_mapper::{OpenBmcEventMapper, RedfishEventMapper};
use crate::sink::{
    CompositeDataSink, DataSink, HealthReportSink, LogFileSink, NvLinkDomainHealthReportSink,
    OtlpSink, PowerShelfHealthReportSink, PrometheusSink, RackHealthReportSink, SinkWorkers,
    SwitchHealthReportSink, TracingSink,
};

#[derive(thiserror::Error, Debug)]
pub enum HealthError {
    #[error("unable to connect to carbide API: {0}")]
    ApiConnectFailed(String),

    #[error("the API call to the carbide API server returned {0}")]
    ApiInvocationError(tonic::Status),

    /// Failure from the shared credential reader.
    #[error("credential error: {0}")]
    CredentialError(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// A static endpoint's profile or resolved username is invalid.
    #[error("static credential resolution failed: {0}")]
    StaticCredentialResolution(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error("generic error: {0}")]
    GenericError(String),

    #[error("logger error: {0}")]
    LoggerError(String),

    #[error("error while handling json: {0}")]
    JsonError(#[from] serde_json::Error),

    #[error("tokio task join error {0}")]
    TokioJoinError(#[from] tokio::task::JoinError),

    #[error("prometheus error {0}")]
    PrometheusError(#[from] prometheus::Error),

    /// Nonempty endpoint-keyed spawn failures in discovery processing order.
    ///
    /// Returned after all spawn attempts and reachability reconciliation.
    #[error("collector spawning failed for {} endpoints", .0.len())]
    CollectorSpawnErrors(Vec<(String, HealthError)>),

    #[error("BMC error: {0}")]
    BmcError(#[from] Box<dyn std::error::Error + Send + Sync>),

    /// A request skipped while the BMC's connection circuit is open, for the BMC at this IP.
    #[error("BMC {0} is unreachable; request skipped while the connection circuit breaker is open")]
    BmcCircuitOpen(std::net::IpAddr),

    #[error("HTTP(S) error: {0}")]
    HttpError(String),

    #[error("redfish SSE not available: {0}")]
    SseNotAvailable(String),

    #[error("gNMI error: {0}")]
    GnmiError(String),

    #[error("gNMI RPC failed: {0}")]
    GnmiStatus(tonic::Status),

    #[error("NMX-C RPC failed: {0}")]
    NmxcStatus(tonic::Status),

    /// Descriptor-driven NMX-C configuration is invalid.
    #[error("NMX-C schema override configuration failed: {0}")]
    NmxcSchemaOverride(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// Client TLS material could not be read, validated, or applied.
    #[error("TLS profile error: {0}")]
    Tls(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// The metrics listener, which also serves `/livez`, could not start or
    /// stopped without a shutdown signal.
    #[error("metrics listener failed: {0}")]
    MetricsListener(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl From<String> for HealthError {
    fn from(err: String) -> Self {
        HealthError::GenericError(err)
    }
}

impl From<BmcError> for HealthError {
    fn from(err: BmcError) -> Self {
        HealthError::BmcError(Box::new(err))
    }
}

impl From<tls::TlsError> for HealthError {
    fn from(err: tls::TlsError) -> Self {
        HealthError::Tls(Box::new(err))
    }
}

impl<B: nv_redfish::core::Bmc + 'static> From<nv_redfish::Error<B>> for HealthError {
    fn from(err: nv_redfish::Error<B>) -> Self {
        HealthError::BmcError(Box::new(err))
    }
}

struct EndpointWiring {
    source: Arc<dyn EndpointSource>,
}

async fn build_endpoint_wiring(
    config: &Config,
    bmc_latency_metrics: Option<Arc<BmcLatencyMetrics>>,
    instrumentation: carbide_instrument::Instrumentation,
) -> Result<EndpointWiring, HealthError> {
    let bmc_instrumentation =
        crate::bmc::BmcInstrumentation::new(instrumentation.clone(), bmc_latency_metrics);
    let reqwest = ReqwestClient::with_params(ReqwestClientParams::new().accept_invalid_certs(true))
        .map_err(BmcError::ReqwestError)?;
    let mut sources: Vec<Arc<dyn EndpointSource>> = Vec::new();

    let file_provider = if let Some(path) = &config.endpoint_sources.static_credentials_file {
        let targets = config
            .endpoint_sources
            .static_bmc_endpoints
            .iter()
            .chain(&config.endpoint_sources.static_switch_host_endpoints)
            .filter_map(|cfg| {
                let mac = cfg.mac.parse().ok()?;
                Some((mac, cfg.credentials_profile.clone()))
            })
            .collect();
        Some(Arc::new(
            static_credentials::StaticCredentialProvider::new(
                path.clone(),
                targets,
                instrumentation.clone(),
            )
            .await?,
        ))
    } else {
        None
    };
    for endpoint_configs in [
        config.endpoint_sources.static_bmc_endpoints.as_slice(),
        config
            .endpoint_sources
            .static_switch_host_endpoints
            .as_slice(),
    ] {
        if endpoint_configs.is_empty() {
            continue;
        }

        let static_source = StaticEndpointSource::from_config_with_request_concurrency(
            endpoint_configs,
            &reqwest,
            config.bmc_proxy_url.as_ref(),
            config.cache_size,
            config.bmc_request_concurrency,
            bmc_instrumentation.clone(),
            file_provider.clone().ok_or_else(|| {
                HealthError::GenericError(
                    "static endpoints require endpoint_sources.static_credentials_file".into(),
                )
            })?,
        );
        sources.push(Arc::new(static_source));
    }

    if let Configurable::Enabled(ref source_cfg) = config.endpoint_sources.carbide_api {
        let api_client = Arc::new(ApiClientWrapper::new(
            source_cfg.root_ca.clone(),
            source_cfg.client_cert.clone(),
            source_cfg.client_key.clone(),
            &source_cfg.api_url,
            instrumentation.clone(),
        ));
        let endpoint_source = Arc::new(ApiEndpointSource::new_with_request_concurrency(
            api_client,
            reqwest.clone(),
            config.bmc_proxy_url.clone(),
            config.cache_size,
            config.bmc_request_concurrency,
            bmc_instrumentation.clone(),
        ));
        sources.push(endpoint_source as Arc<dyn EndpointSource>);
    }

    if let Configurable::Enabled(ref source_cfg) = config.endpoint_sources.cluster {
        let cluster_source = ClusterEndpointSource::from_config_with_request_concurrency(
            source_cfg.clone(),
            &reqwest,
            config.bmc_proxy_url.as_ref(),
            config.cache_size,
            config.bmc_request_concurrency,
            bmc_instrumentation.clone(),
        );
        sources.push(Arc::new(cluster_source));
    }

    let composite_source = CompositeEndpointSource::new(sources);

    if composite_source.is_empty() {
        return Err(HealthError::GenericError(
            "no endpoint sources configured".to_string(),
        ));
    }

    Ok(EndpointWiring {
        source: Arc::new(composite_source),
    })
}

/// Builds the configured sinks, registering their background workers with
/// `sink_workers` for the shutdown flush.
fn build_data_sink(
    config: &Config,
    metrics_manager: Arc<MetricsManager>,
    sink_workers: &mut SinkWorkers,
    meter: &opentelemetry::metrics::Meter,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<Option<Arc<dyn DataSink>>, HealthError> {
    let mut sinks: Vec<Arc<dyn DataSink>> = Vec::new();
    let mut processors: Vec<Arc<dyn EventProcessor>> = Vec::new();

    if let Configurable::Enabled(sink_cfg) = &config.sinks.tracing {
        sinks.push(Arc::new(TracingSink::new(sink_cfg)));
    }

    let export_component_health_state = config
        .sinks
        .prometheus
        .as_option()
        .is_some_and(|sink| sink.component_health_state);

    if let Configurable::Enabled(sink_cfg) = &config.sinks.prometheus {
        sinks.push(Arc::new(PrometheusSink::new_with_component_health_state(
            metrics_manager.clone(),
            &config.metrics.prefix,
            sink_cfg.component_health_state,
        )?));
    }

    if export_component_health_state
        || config.sinks.tracing.is_enabled()
        || config.sinks.health_report.is_enabled()
        || config.sinks.power_shelf_health_report.is_enabled()
        || config.sinks.switch_health_report.is_enabled()
        || config.processors.leak_detection.is_enabled()
    {
        processors.push(Arc::new(HealthReportProcessor::new()));
    }

    if config.sinks.health_report.is_enabled() {
        processors.push(Arc::new(BmcIntrusionEventProcessor::new()));
    }

    if config.sinks.nvlink_domain_health_report.is_enabled() {
        processors.push(Arc::new(NmxcDomainStateProcessor::new()));
    }

    if let Configurable::Enabled(ref leak_detection_cfg) = config.processors.leak_detection {
        processors.push(Arc::new(LeakEventProcessor::new(
            leak_detection_cfg.minimum_alerts_per_report,
        )));
    }

    if let Configurable::Enabled(ref rack_leak_cfg) = config.processors.rack_leak {
        processors.push(Arc::new(RackLeakProcessor::new(
            rack_leak_cfg.leaking_tray_threshold,
        )));
    }

    if config.processors.resource_status.is_enabled() {
        processors.push(Arc::new(ResourceStatusProcessor::new()));
    }

    if let Configurable::Enabled(ref sink_cfg) = config.sinks.log_file {
        sinks.push(Arc::new(
            LogFileSink::new(sink_cfg).map_err(HealthError::GenericError)?,
        ));
    }

    if let Configurable::Enabled(ref sink_cfg) = config.sinks.health_report {
        sinks.push(Arc::new(HealthReportSink::new(
            sink_cfg,
            sink_workers,
            instrumentation.clone(),
        )?));
    }

    if let Configurable::Enabled(ref sink_cfg) = config.sinks.rack_health_report {
        sinks.push(Arc::new(RackHealthReportSink::new(
            sink_cfg,
            sink_workers,
            instrumentation.clone(),
        )?));
    }

    if let Configurable::Enabled(ref sink_cfg) = config.sinks.switch_health_report {
        sinks.push(Arc::new(SwitchHealthReportSink::new(
            sink_cfg,
            sink_workers,
            instrumentation.clone(),
        )?));
    }

    if let Configurable::Enabled(ref sink_cfg) = config.sinks.nvlink_domain_health_report {
        sinks.push(Arc::new(NvLinkDomainHealthReportSink::new(
            sink_cfg,
            sink_workers,
            instrumentation.clone(),
        )?));
    }

    if let Configurable::Enabled(ref sink_cfg) = config.sinks.power_shelf_health_report {
        sinks.push(Arc::new(PowerShelfHealthReportSink::new(
            sink_cfg,
            sink_workers,
            instrumentation.clone(),
        )?));
    }

    if let Configurable::Enabled(ref otlp_cfg) = config.sinks.otlp {
        let mapper: Arc<dyn RedfishEventMapper> = Arc::new(OpenBmcEventMapper);

        let otlp_sinks = OtlpSink::new_many(
            &otlp_cfg.targets,
            mapper,
            &metrics_manager,
            &config.metrics.prefix,
            sink_workers,
            meter,
            instrumentation,
        )?;

        for sink in otlp_sinks {
            sinks.push(Arc::new(sink));
        }
    }

    if sinks.is_empty() {
        return Ok(None);
    }

    let composite_sink: Arc<dyn DataSink> =
        Arc::new(CompositeDataSink::new(sinks, metrics_manager.clone()));

    if processors.is_empty() {
        return Ok(Some(composite_sink));
    }

    Ok(Some(Arc::new(EventProcessingPipeline::new(
        processors,
        composite_sink,
        metrics_manager,
    ))))
}

/// The per-pass work of the endpoint discovery loop: one discovery iteration
/// plus the gauge updates its stats feed.
struct ServiceDiscoveryIteration {
    endpoint_source: Arc<dyn EndpointSource>,
    shard_manager: ShardManager,
    ctx: DiscoveryLoopContext,
    data_sink: Option<Arc<dyn DataSink>>,
    config: Arc<Config>,
    discovery_endpoints_gauge: GaugeVec,
    active_endpoints_gauge: Gauge,
}

#[async_trait]
impl discovery::DiscoveryIteration for ServiceDiscoveryIteration {
    async fn run_once(&mut self) -> Result<(), HealthError> {
        let stats = discovery::run_discovery_iteration(
            self.endpoint_source.clone(),
            &self.shard_manager,
            &mut self.ctx,
            self.data_sink.clone(),
            &self.config.metrics.prefix,
        )
        .await?;

        self.discovery_endpoints_gauge
            .get_metric_with_label_values(&["discovered"])?
            .set(stats.discovered_endpoints as f64);
        self.discovery_endpoints_gauge
            .get_metric_with_label_values(&["sharded"])?
            .set(stats.sharded_endpoints as f64);
        self.active_endpoints_gauge
            .set(stats.active_monitors as f64);

        Ok(())
    }

    async fn shutdown(&mut self, deadline: Instant) -> discovery::DiscoveryShutdown {
        self.ctx.drain_collectors(deadline).await
    }
}

/// Waits for cancellation or for the listener or discovery task to exit, then
/// shuts down gracefully if cancellation has been observed by then.
///
/// The `shutdown_timeout` budget starts when this observes cancellation.
/// Discovery completion, collector draining, and the sink flush share that one
/// deadline; reaching it stops waiting but does not stop tasks still running.
/// Exits without cancellation are logged and skip the graceful shutdown.
///
/// # Errors
///
/// Returns [`HealthError::MetricsListener`] when the listener stops without
/// cancellation, because nothing answers `/livez` after that.
async fn wait_for_service_exit<I: discovery::DiscoveryIteration>(
    discovery: impl Future<Output = Result<I, JoinError>>,
    listener: impl Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>,
    cancel_token: &CancellationToken,
    sink_workers: SinkWorkers,
    shutdown_timeout: Duration,
) -> Result<(), HealthError> {
    let mut discovery = std::pin::pin!(discovery);
    let mut discovery_result = None;
    let mut listener_result = None;

    tokio::select! {
        // Cancellation is polled first so a signalled shutdown is not logged as
        // a listener or discovery exit.
        biased;

        () = cancel_token.cancelled() => {}
        res = listener => {
            match &res {
                Ok(()) => tracing::info!("Metrics listener shutdown"),
                Err(error) => tracing::error!(%error, "Metrics listener failed"),
            }

            listener_result = Some(res);
        }
        res = &mut discovery => discovery_result = Some(res),
    }

    // A task can exit between the signal and the select observing it; that is
    // still a graceful shutdown.
    if !cancel_token.is_cancelled() {
        match discovery_result {
            Some(Ok(_)) => tracing::error!("Discovery loop ended unexpectedly"),
            Some(Err(e)) => tracing::error!(error=?e, "Discovery loop join error"),
            None => {}
        }

        return match listener_result {
            Some(result) => {
                Err(HealthError::MetricsListener(result.err().unwrap_or_else(
                    || "listener returned without a shutdown signal".into(),
                )))
            }
            None => Ok(()),
        };
    }

    let now = Instant::now();

    // A budget past the clock's range waits up to Tokio's far-future horizon
    // instead of panicking.
    let deadline = now
        .checked_add(shutdown_timeout)
        .unwrap_or_else(|| now + Duration::from_secs(86_400 * 365 * 30));

    tracing::info!("Shutdown signal received; draining collectors");

    // The loop observes the same cancellation and returns its iteration.
    match discovery_result {
        Some(result) => drain_discovery(std::future::ready(result), deadline).await,
        None => drain_discovery(discovery, deadline).await,
    }

    // Collectors abandoned at the deadline keep their sink references, so sink
    // workers are told to flush instead of relying on drop.
    sink_workers.flush(deadline).await;

    Ok(())
}

/// Waits for the cancelled discovery loop to return, then drains its
/// collectors; both phases are abandoned at `deadline`.
async fn drain_discovery<I: discovery::DiscoveryIteration>(
    discovery: impl Future<Output = Result<I, JoinError>>,
    deadline: Instant,
) {
    let drained = tokio::time::timeout_at(deadline, async {
        let mut iteration = discovery.await?;
        Ok::<_, JoinError>(iteration.shutdown(deadline).await)
    })
    .await;

    match drained {
        Ok(Ok(shutdown)) => tracing::info!(
            closed_collector_count = shutdown.closed,
            timed_out_collector_count = shutdown.timed_out,
            "Collectors drained"
        ),
        Ok(Err(e)) => {
            tracing::error!(error = %e, "Discovery loop join error during shutdown");
        }
        Err(_) => {
            tracing::warn!("Collectors did not drain before the shutdown deadline");
        }
    }
}

/// Runs the hardware-health service after validating configured TLS profiles.
///
/// Switch and OTLP TLS material is preflighted before listeners and background
/// tasks start, so invalid certificate configuration fails startup.
///
/// `cancel_token` carries the shutdown signal: once cancelled, the service stops
/// discovery, drains its collectors, and then flushes queued sink records, all
/// before one deadline, `shutdown_timeout` after the service observes the
/// signal. Work still running at that deadline is abandoned, not awaited.
///
/// # Errors
///
/// Returns an error when startup validation or initialization fails, or when
/// the metrics listener cannot start or stops without a shutdown signal.
pub async fn run_service(
    config: Config,
    cancel_token: CancellationToken,
) -> Result<(), HealthError> {
    if let Some(tls_config) = &config.tls.switch {
        tls::preflight(tls_config).await?;
    }

    if let Configurable::Enabled(otlp) = &config.sinks.otlp {
        for target in &otlp.targets {
            if let Some(tls_config) = &target.tls {
                tls::otlp_preflight(tls_config).await?;
            }
        }
    }

    let tls_config = config.tls.switch.clone();
    let nmxc_schema_override = discovery::load_nmxc_schema_override(&config)?;

    let metrics_endpoint = config.metrics_addr()?;
    let metrics_manager = Arc::new(MetricsManager::new(&config.metrics.prefix)?);
    let bmc_latency_metrics = if config.metrics.enable_bmc_latency_metrics {
        let attributes = config.metrics.bmc_latency_attributes();
        Some(Arc::new(BmcLatencyMetrics::new_with_attributes(
            metrics_manager.global_registry(),
            &config.metrics.prefix,
            &attributes,
        )?))
    } else {
        None
    };

    // Back the global OpenTelemetry meter with a prometheus registry and
    // merge that registry into this binary's /metrics exposition, so events
    // emitted through the instrumentation framework -- and the log-event
    // counts accumulating since startup -- are scrapeable alongside the raw
    // prometheus pipeline. The setup must outlive the servers: dropping it
    // would drop the meter provider and stop the exported values.
    let framework_metrics =
        metrics_endpoint::new_metrics_setup("carbide-hw-health", "carbide", true).map_err(|e| {
            HealthError::GenericError(format!("framework metrics setup failed: {e}"))
        })?;
    carbide_instrument::log_events::register(&framework_metrics.meter);
    metrics_manager.expose_framework_registry(framework_metrics.registry.clone());

    let prometheus_config = config
        .sinks
        .prometheus
        .as_option()
        .cloned()
        .unwrap_or_default();

    let listener = spawn_metrics_server(
        metrics_endpoint,
        metrics_manager.clone(),
        prometheus_config,
        cancel_token.clone(),
    );

    let registry = metrics_manager.global_registry();
    let active_endpoints_gauge = Gauge::new(
        format!(
            "{metrics_prefix}_active_endpoints",
            metrics_prefix = config.metrics.prefix
        ),
        "Number of active endpoints",
    )?;
    registry.register(Box::new(active_endpoints_gauge.clone()))?;

    let discovery_endpoints_gauge = GaugeVec::new(
        Opts::new(
            format!(
                "{metrics_prefix}_discovery_endpoints",
                metrics_prefix = config.metrics.prefix
            ),
            "Number of endpoints at each discovery stage",
        ),
        &["status"],
    )?;
    registry.register(Box::new(discovery_endpoints_gauge.clone()))?;

    let EndpointWiring {
        source: endpoint_source,
    } = build_endpoint_wiring(
        &config,
        bmc_latency_metrics,
        framework_metrics.instrumentation.clone(),
    )
    .await?;

    let mut sink_workers = SinkWorkers::default();
    let data_sink = build_data_sink(
        &config,
        metrics_manager.clone(),
        &mut sink_workers,
        &framework_metrics.meter,
        &framework_metrics.instrumentation,
    )?;

    let config_arc = Arc::new(config);

    let join_discovery: JoinHandle<ServiceDiscoveryIteration> = tokio::spawn({
        let config = config_arc.clone();
        let shard_manager = ShardManager {
            shard: config.shard,
            shards_count: config.shards_count,
        };
        let limiter: Arc<dyn RateLimiter> =
            if let Configurable::Enabled(rate_limit) = &config.rate_limit {
                Arc::new(BucketLimiter::new(
                    rate_limit.bucket_burst,
                    rate_limit.bucket_replenish,
                    rate_limit.max_jitter,
                ))
            } else {
                Arc::new(NoopLimiter)
            };

        let ctx = DiscoveryLoopContext::new_with_tls_config(
            limiter,
            metrics_manager.clone(),
            config.clone(),
            tls_config,
            nmxc_schema_override,
            framework_metrics.instrumentation.clone(),
        )?;

        let collector_transition_notify = ctx.collector_transition_notify.clone();

        let interval = config.endpoint_discovery_interval;
        let iteration = ServiceDiscoveryIteration {
            endpoint_source: endpoint_source.clone(),
            shard_manager,
            ctx,
            data_sink: data_sink.clone(),
            config,
            discovery_endpoints_gauge: discovery_endpoints_gauge.clone(),
            active_endpoints_gauge: active_endpoints_gauge.clone(),
        };

        discovery::run_discovery_loop(
            interval,
            BackoffConfig::default(),
            collector_transition_notify,
            cancel_token.clone(),
            iteration,
            framework_metrics.instrumentation,
        )
    });

    wait_for_service_exit(
        join_discovery,
        listener,
        &cancel_token,
        sink_workers,
        config_arc.shutdown_timeout,
    )
    .await
}

#[cfg(test)]
mod tests {
    use figment::Figment;
    use figment::providers::{Format, Serialized, Toml};

    use super::*;
    use crate::endpoint::{EndpointMetadata, SwitchEndpointRole};

    #[tokio::test]
    async fn endpoint_wiring_loads_bmc_and_switch_host_static_endpoints() {
        let mut config: Config = Figment::new()
            .merge(Serialized::defaults(Config::default()))
            .merge(Toml::string(
                r#"
[endpoint_sources.nico_api]
enabled = false

[[endpoint_sources.static_bmc_endpoints]]
ip = "192.0.2.1"
port = 8443
mac = "00:11:22:33:44:55"
credentials_profile = "test"
switch = { serial = "switch-bmc", endpoint_role = "bmc" }

[[endpoint_sources.static_switch_host_endpoints]]
ip = "192.0.2.2"
port = 9443
mac = "00:11:22:33:44:66"
credentials_profile = "test"
switch = { serial = "switch-host" }
"#,
            ))
            .extract()
            .expect("static endpoint config should parse");

        let file = tempfile::NamedTempFile::new().unwrap();
        crate::static_credentials::test_support::write_credentials(file.path(), "pass");
        config.endpoint_sources.static_credentials_file = Some(file.path().into());
        config.validate().expect("test config should be valid");

        let wiring = build_endpoint_wiring(
            &config,
            None,
            carbide_instrument::Instrumentation::from_meter_provider(
                &opentelemetry::metrics::noop::NoopMeterProvider::new(),
            ),
        )
        .await
        .expect("endpoint wiring should build");

        let endpoints = wiring
            .source
            .fetch_bmc_hosts()
            .await
            .expect("static endpoints should load");

        assert_eq!(endpoints.len(), 2);
        assert_eq!(endpoints[0].addr.port, Some(8443));
        assert_eq!(endpoints[1].addr.port, Some(9443));

        let roles = endpoints.iter().map(|endpoint| match &endpoint.metadata {
            Some(EndpointMetadata::Switch(switch)) => switch.endpoint_role,
            _ => panic!("static switch endpoint should retain switch metadata"),
        });

        assert_eq!(
            roles.collect::<Vec<_>>(),
            vec![SwitchEndpointRole::Bmc, SwitchEndpointRole::Host]
        );
    }

    #[tokio::test]
    async fn shared_credentials_file_wires_profiles_and_overrides_for_both_static_lists() {
        use crate::endpoint::BmcCredentials;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        std::fs::write(
            &path,
            r#"{
  "profiles": {
    "bmc": {"username": "admin", "password": "shared"},
    "switch": {"username": "cumulus", "password": "switch-password"}
  },
  "overrides": {
    "AA:BB:CC:DD:EE:02": {"password": "individual"},
    "AA:BB:CC:DD:EE:03": {"username": "passwordless"}
  }
}"#,
        )
        .unwrap();
        let mut config: Config = Figment::new()
            .merge(Toml::string(
                r#"
[endpoint_sources.nico_api]
enabled = false
[[endpoint_sources.static_bmc_endpoints]]
ip = "192.0.2.1"
mac = "aa:bb:cc:dd:ee:01"
credentials_profile = "bmc"
[[endpoint_sources.static_switch_host_endpoints]]
ip = "192.0.2.2"
mac = "aa:bb:cc:dd:ee:02"
credentials_profile = "switch"
switch = {serial = "switch"}
[[endpoint_sources.static_bmc_endpoints]]
ip = "192.0.2.3"
mac = "aa:bb:cc:dd:ee:03"
"#,
            ))
            .extract()
            .unwrap();
        config.endpoint_sources.static_credentials_file = Some(path);
        config.validate().unwrap();
        let wiring = build_endpoint_wiring(
            &config,
            None,
            carbide_instrument::Instrumentation::from_meter_provider(
                &opentelemetry::metrics::noop::NoopMeterProvider::new(),
            ),
        )
        .await
        .unwrap();
        let endpoints = wiring.source.fetch_bmc_hosts().await.unwrap();
        assert_eq!(endpoints.len(), 3);
        let providers = endpoints
            .iter()
            .map(|e| e.bmc.credential_provider())
            .collect::<Vec<_>>();
        assert!(
            providers
                .iter()
                .all(|provider| Arc::ptr_eq(&providers[0], provider))
        );
        for (index, username, password) in [
            (0, "admin", Some("shared")),
            (1, "passwordless", None),
            (2, "cumulus", Some("individual")),
        ] {
            let mut addr = endpoints[index].addr.clone();
            addr.ip = "198.51.100.1".parse().unwrap();
            let actual = providers[index].fetch_credentials(&addr).await.unwrap();
            let BmcCredentials::UsernamePassword {
                username: actual_username,
                password: actual_password,
            } = actual
            else {
                panic!("file credentials must use username/password");
            };
            assert_eq!(actual_username, username);
            assert_eq!(actual_password.as_deref(), password);
        }
    }

    #[tokio::test]
    async fn bundled_static_examples_load_their_credential_files() {
        for (name, contents) in [
            ("example", include_str!("../example/config.example.toml")),
            ("mock", include_str!("../example/config.bmc-mock.toml")),
            (
                "mock-periodic",
                include_str!("../example/config.bmc-mock-periodic.toml"),
            ),
            (
                "mock-gpu-attrs",
                include_str!("../example/config.bmc-mock-gpu-attrs.toml"),
            ),
        ] {
            let mut config: Config = Figment::new()
                .merge(Toml::string(contents))
                .extract()
                .unwrap();
            config
                .validate()
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            let path = config
                .endpoint_sources
                .static_credentials_file
                .as_mut()
                .unwrap();
            *path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(&*path);
            config.endpoint_sources.carbide_api = Configurable::Disabled;
            let wiring = build_endpoint_wiring(
                &config,
                None,
                carbide_instrument::Instrumentation::from_meter_provider(
                    &opentelemetry::metrics::noop::NoopMeterProvider::new(),
                ),
            )
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
            let endpoints = wiring.source.fetch_bmc_hosts().await.unwrap();
            assert_eq!(
                endpoints.len(),
                config.endpoint_sources.static_bmc_endpoints.len()
                    + config.endpoint_sources.static_switch_host_endpoints.len(),
                "{name}"
            );
            for endpoint in endpoints {
                endpoint
                    .bmc
                    .credential_provider()
                    .fetch_credentials(&endpoint.addr)
                    .await
                    .unwrap_or_else(|error| panic!("{name}: {error}"));
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn collector_drain_stops_waiting_at_the_shutdown_deadline() {
        use carbide_instrument::testing::capture_logs_async;

        struct HangingDrain;

        #[async_trait]
        impl discovery::DiscoveryIteration for HangingDrain {
            async fn run_once(&mut self) -> Result<(), HealthError> {
                Ok(())
            }

            async fn shutdown(&mut self, _deadline: Instant) -> discovery::DiscoveryShutdown {
                std::future::pending().await
            }
        }

        for (scenario, join_discovery) in [
            (
                "loop never returns",
                tokio::spawn(std::future::pending::<HangingDrain>()),
            ),
            ("drain never finishes", tokio::spawn(async { HangingDrain })),
        ] {
            let deadline = Instant::now() + Duration::from_secs(20);

            let ((), logs) = capture_logs_async(drain_discovery(join_discovery, deadline)).await;

            assert_eq!(Instant::now(), deadline, "{scenario}");

            assert!(
                logs.iter().any(|log| log.level == tracing::Level::WARN
                    && log.message == "Collectors did not drain before the shutdown deadline"),
                "{scenario}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_credential_file_fails_wiring_once_with_its_path() {
        use std::error::Error as _;

        use carbide_instrument::testing::capture_logs_async;
        for (scenario, contents, profile) in [
            ("missing", None, None),
            (
                "malformed",
                Some(r#"{"profiles":{"bmc":{"password":["sensitive"]}}}"#),
                None,
            ),
            ("unknown profile", Some("{}"), Some("missing")),
            ("missing username", Some("{}"), None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("credentials.json");
            if let Some(contents) = contents {
                std::fs::write(&path, contents).unwrap();
            }
            let mut config = Config::default();
            config.endpoint_sources.carbide_api = Configurable::Disabled;
            config.endpoint_sources.static_credentials_file = Some(path.clone());
            config.endpoint_sources.static_bmc_endpoints = (1..=2)
                .map(|n| {
                    serde_json::from_value(serde_json::json!({
                        "ip": format!("192.0.2.{n}"), "mac": format!("00:11:22:33:44:{n:02x}"),
                        "credentials_profile": profile,
                    }))
                    .unwrap()
                })
                .collect();
            let (result, logs) = capture_logs_async(build_endpoint_wiring(
                &config,
                None,
                carbide_instrument::Instrumentation::from_meter_provider(
                    &opentelemetry::metrics::noop::NoopMeterProvider::new(),
                ),
            ))
            .await;
            assert!(result.is_err(), "{scenario}");
            let errors = logs
                .iter()
                .filter(|log| log.message.ends_with("at startup"))
                .collect::<Vec<_>>();
            assert_eq!(errors.len(), 1, "{scenario}");
            assert_eq!(
                errors[0].field("path"),
                Some(path.to_str().unwrap()),
                "{scenario}"
            );
            let error = result.err().unwrap();
            let source = error.source().expect("credential error retains its source");
            if scenario == "missing" {
                let io_error = std::iter::successors(Some(source), |&error| error.source())
                    .find_map(|error| error.downcast_ref::<std::io::Error>())
                    .expect("original I/O error remains in the source chain");
                assert_eq!(io_error.kind(), std::io::ErrorKind::NotFound);
            } else if scenario == "malformed" {
                assert!(matches!(&error, HealthError::CredentialError(_)));
            } else {
                assert!(
                    matches!(&error, HealthError::StaticCredentialResolution(_)),
                    "{scenario}"
                );
            }
            assert!(!format!("{error:?}").contains("sensitive"));
        }
    }
}
