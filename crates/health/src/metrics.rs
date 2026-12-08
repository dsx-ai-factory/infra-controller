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
use std::convert::Infallible;
use std::hash::Hash;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dashmap::DashMap;
use http::Response;
use http::header::CONTENT_TYPE;
use hyper::Request;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use prometheus::core::{Collector, Desc};
use prometheus::proto::LabelPair;
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounterVec, Registry, TextEncoder, proto,
};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::HealthError;

pub type MetricLabel = (Cow<'static, str>, String);
type BoxedErr = Box<dyn std::error::Error + Send + Sync + 'static>;

pub fn operation_duration_buckets_seconds() -> Vec<f64> {
    vec![
        1.0, 2.0, 5.0, 10.0, 15.0, 20.0, 30.0, 45.0, 60.0, 90.0, 120.0, 180.0, 240.0, 300.0,
    ]
}

pub fn bmc_latency_buckets_ms() -> Vec<f64> {
    vec![
        5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1_000.0, 2_500.0, 5_000.0, 10_000.0, 30_000.0,
        60_000.0,
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BmcLatencyAttribute {
    HttpResponseStatusCode,
    HttpRequestMethod,
    HttpPath,
    ServerAddress,
    UrlScheme,
    BmcVendor,
    BmcModel,
    EntityType,
    MachineId,
    RackId,
}

impl BmcLatencyAttribute {
    pub const ATTRIBUTES: [Self; 10] = [
        Self::HttpResponseStatusCode,
        Self::HttpRequestMethod,
        Self::HttpPath,
        Self::ServerAddress,
        Self::UrlScheme,
        Self::BmcVendor,
        Self::BmcModel,
        Self::EntityType,
        Self::MachineId,
        Self::RackId,
    ];

    pub fn label_name(self) -> &'static str {
        match self {
            Self::HttpResponseStatusCode => "http_response_status_code",
            Self::HttpRequestMethod => "http_request_method",
            Self::HttpPath => "http_path",
            Self::ServerAddress => "server_address",
            Self::UrlScheme => "url_scheme",
            Self::BmcVendor => "bmc_vendor",
            Self::BmcModel => "bmc_model",
            Self::EntityType => "entity_type",
            Self::MachineId => "machine_id",
            Self::RackId => "rack_id",
        }
    }

    pub fn from_label_name(label_name: &str) -> Option<Self> {
        Self::ATTRIBUTES
            .iter()
            .copied()
            .find(|attribute| attribute.label_name() == label_name)
    }
}

#[derive(Clone)]
pub struct BmcLatencyMetrics {
    latency_ms: HistogramVec,
    attributes: Vec<BmcLatencyAttribute>,
}

pub struct BmcLatencyObservation<'a> {
    pub status_code: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub server_address: &'a str,
    pub url_scheme: &'a str,
    pub bmc_vendor: Option<&'a str>,
    pub bmc_model: Option<&'a str>,
    pub entity_type: &'a str,
    pub machine_id: Option<&'a str>,
    pub rack_id: Option<&'a str>,
    pub duration: std::time::Duration,
}

impl BmcLatencyMetrics {
    pub fn new(registry: &Registry, prefix: &str) -> Result<Self, prometheus::Error> {
        Self::new_with_attributes(registry, prefix, &BmcLatencyAttribute::ATTRIBUTES)
    }

    pub fn new_with_attributes(
        registry: &Registry,
        prefix: &str,
        attributes: &[BmcLatencyAttribute],
    ) -> Result<Self, prometheus::Error> {
        let label_names = attributes
            .iter()
            .map(|attribute| attribute.label_name())
            .collect::<Vec<_>>();
        let latency_ms = HistogramVec::new(
            HistogramOpts::new(
                format!("{prefix}_bmc_latency_ms"),
                "Duration of outbound Redfish HTTP requests to BMCs, in milliseconds",
            )
            .buckets(bmc_latency_buckets_ms()),
            &label_names,
        )?;
        registry.register(Box::new(latency_ms.clone()))?;

        Ok(Self {
            latency_ms,
            attributes: attributes.to_vec(),
        })
    }

    pub fn observe(&self, observation: BmcLatencyObservation<'_>) {
        let labels = self
            .attributes
            .iter()
            .map(|attribute| match attribute {
                BmcLatencyAttribute::HttpResponseStatusCode => observation.status_code,
                BmcLatencyAttribute::HttpRequestMethod => observation.method,
                BmcLatencyAttribute::HttpPath => observation.path,
                BmcLatencyAttribute::ServerAddress => observation.server_address,
                BmcLatencyAttribute::UrlScheme => observation.url_scheme,
                BmcLatencyAttribute::BmcVendor => observation.bmc_vendor.unwrap_or("unknown"),
                BmcLatencyAttribute::BmcModel => observation.bmc_model.unwrap_or("unknown"),
                BmcLatencyAttribute::EntityType => observation.entity_type,
                BmcLatencyAttribute::MachineId => observation.machine_id.unwrap_or("unknown"),
                BmcLatencyAttribute::RackId => observation.rack_id.unwrap_or("unknown"),
            })
            .collect::<Vec<_>>();
        self.latency_ms
            .with_label_values(&labels)
            .observe(observation.duration.as_secs_f64() * 1_000.0);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComponentKind {
    Collector,
    Processor,
    Sink,
}

impl ComponentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Collector => "collector",
            Self::Processor => "processor",
            Self::Sink => "sink",
        }
    }
}

#[derive(Clone)]
pub struct ComponentMetrics {
    failures_total: IntCounterVec,
    duration_seconds: HistogramVec,
}

impl ComponentMetrics {
    pub fn new(registry: &Registry, prefix: &str) -> Result<Self, prometheus::Error> {
        let failures_total = IntCounterVec::new(
            prometheus::Opts::new(
                format!("{prefix}_component_failures_total"),
                "Number of component operation failures",
            ),
            &["component_kind", "component_name"],
        )?;
        registry.register(Box::new(failures_total.clone()))?;

        let duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                format!("{prefix}_component_duration_seconds"),
                "Duration of component operations",
            )
            .buckets(operation_duration_buckets_seconds()),
            &["component_kind", "component_name"],
        )?;
        registry.register(Box::new(duration_seconds.clone()))?;

        Ok(Self {
            failures_total,
            duration_seconds,
        })
    }

    pub fn record_operation(
        &self,
        kind: ComponentKind,
        name: &str,
        duration: std::time::Duration,
        success: bool,
    ) {
        let labels = [kind.as_str(), name];
        self.duration_seconds
            .with_label_values(&labels)
            .observe(duration.as_secs_f64());
        if !success {
            self.failures_total.with_label_values(&labels).inc();
        }
    }
}

pub struct MetricsManager {
    global_registry: Registry,
    telemetry_registry: Registry,
    component_metrics: Arc<ComponentMetrics>,
    /// The instrumentation framework's registry, exposed through the same
    /// /metrics response so its events are scrapeable without migrating this
    /// server off its raw prometheus pipeline. Set once at startup.
    framework_registry: std::sync::OnceLock<Registry>,
}

impl MetricsManager {
    pub fn new(prefix: &str) -> Result<Self, prometheus::Error> {
        let global_registry = Registry::new();
        let telemetry_registry = Registry::new();
        let component_metrics = Arc::new(ComponentMetrics::new(&global_registry, prefix)?);

        Ok(Self {
            global_registry,
            telemetry_registry,
            component_metrics,
            framework_registry: std::sync::OnceLock::new(),
        })
    }

    pub fn global_registry(&self) -> &Registry {
        &self.global_registry
    }

    pub fn component_metrics(&self) -> Arc<ComponentMetrics> {
        self.component_metrics.clone()
    }

    pub fn create_collector_registry(
        &self,
        id: String,
        prefix: impl Into<String>,
    ) -> Result<CollectorRegistry, HealthError> {
        CollectorRegistry::new(id, self.global_registry.clone(), prefix)
    }

    pub fn create_telemetry_collector_registry(
        &self,
        id: String,
        prefix: impl Into<String>,
    ) -> Result<CollectorRegistry, HealthError> {
        CollectorRegistry::new(id, self.telemetry_registry.clone(), prefix)
    }

    /// Makes the instrumentation framework's registry part of every
    /// subsequent /metrics response. A second call is ignored.
    pub fn expose_framework_registry(&self, registry: Registry) {
        let _ = self.framework_registry.set(registry);
    }

    pub fn export_metrics(&self) -> Result<String, HealthError> {
        let mut exposition = export_registry(&self.global_registry)?;
        if let Some(framework) = self.framework_registry.get() {
            exposition.push_str(&export_registry(framework)?);
        }
        Ok(exposition)
    }

    pub fn export_telemetry(&self) -> Result<String, HealthError> {
        export_registry(&self.telemetry_registry)
    }
}

fn export_registry(registry: &Registry) -> Result<String, HealthError> {
    let encoder = TextEncoder::new();
    let metric_families = registry.gather();
    let mut buffer = Vec::new();
    encoder.encode(&metric_families, &mut buffer)?;
    String::from_utf8(buffer).map_err(|e| {
        HealthError::GenericError(format!(
            "MetricManager encoutered IO error while export is called: {e:?}"
        ))
    })
}

pub struct CollectorRegistry {
    prefix: String,
    registry: Box<SubRegistry>,
    parent: Registry,
}

impl CollectorRegistry {
    fn new(id: String, parent: Registry, prefix: impl Into<String>) -> Result<Self, HealthError> {
        let fq_id = id.replace(|c: char| !c.is_ascii_alphanumeric(), "_");

        // Prometheus retains descriptor names after unregistering collectors.
        let desc = Desc::new(
            "health_collector_registry".to_string(),
            "Internal health collector registry identity".to_string(),
            Vec::new(),
            HashMap::from([("collector_id".to_string(), fq_id)]),
        )?;

        let registry = Box::new(SubRegistry {
            registry: Registry::new(),
            desc,
        });

        parent.register(registry.clone())?;

        Ok(Self {
            prefix: prefix.into(),
            registry,
            parent,
        })
    }

    pub fn create_gauge_metrics(
        &self,
        id: String,
        help: impl Into<String>,
        static_labels: Vec<MetricLabel>,
    ) -> Result<Arc<GaugeMetrics>, prometheus::Error> {
        let metrics = Arc::new(GaugeMetrics::new(
            id,
            &self.registry.registry,
            self.prefix.clone(),
            help,
            static_labels,
        )?);

        Ok(metrics)
    }

    pub fn unregister_gauge_metrics(
        &self,
        metrics: &GaugeMetrics,
    ) -> Result<(), prometheus::Error> {
        self.registry
            .registry
            .unregister(Box::new(metrics.clone()))
            .map(|_| ())
    }

    pub fn registry(&self) -> &Registry {
        &self.registry.registry
    }

    pub fn prefix(&self) -> &String {
        &self.prefix
    }
}

#[derive(Clone)]
struct SubRegistry {
    registry: Registry,
    desc: Desc,
}

impl Collector for SubRegistry {
    fn desc(&self) -> Vec<&Desc> {
        vec![&self.desc]
    }

    fn collect(&self) -> Vec<proto::MetricFamily> {
        self.registry.gather()
    }
}

impl Drop for CollectorRegistry {
    fn drop(&mut self) {
        if let Err(e) = self.parent.unregister(self.registry.clone()) {
            tracing::error!(
                error = ?e,
                collector_prefix = self.prefix().as_str(),
                "Could not properly drop registry for collector"
            )
        }
    }
}

#[derive(Hash, Eq, PartialEq, Clone, Debug)]
pub struct GaugeKey(String);

impl From<String> for GaugeKey {
    fn from(s: String) -> Self {
        GaugeKey(s)
    }
}

impl From<&str> for GaugeKey {
    fn from(s: &str) -> Self {
        GaugeKey(s.to_string())
    }
}

pub struct GaugeReading {
    pub key: GaugeKey,
    pub name: String,
    pub metric_type: String,
    pub unit: String,
    pub value: f64,
    pub labels: Vec<MetricLabel>,
}

impl GaugeReading {
    pub fn new(
        key: impl Into<GaugeKey>,
        name: impl Into<String>,
        metric_type: impl Into<String>,
        unit: impl Into<String>,
        value: f64,
    ) -> Self {
        Self {
            key: key.into(),
            name: name.into(),
            metric_type: metric_type.into(),
            unit: unit.into(),
            value,
            labels: Vec::new(),
        }
    }

    pub fn with_labels(mut self, labels: Vec<MetricLabel>) -> Self {
        self.labels.extend(labels);
        self
    }
}

struct GaugeData {
    name: String,
    metric_type: String,
    unit: String,
    value: f64,
    labels: Vec<MetricLabel>,
    generation: u64,
}

#[derive(Clone)]
pub struct GaugeMetrics {
    gauges: Arc<DashMap<GaugeKey, GaugeData>>,
    current_generation: Arc<AtomicU64>,
    metric_name_prefix: String,
    metric_help: String,
    static_labels: Vec<proto::LabelPair>,
    static_label_names: HashSet<String>,
    desc: Desc,
}

impl GaugeMetrics {
    /// Registers gauge readings with an ID unique to the registry. The registration
    /// identity does not add labels or change the names returned by `collect()`.
    pub fn new(
        id: String,
        registry: &Registry,
        metric_name_prefix: impl Into<String>,
        metric_help: impl Into<String>,
        static_labels: Vec<(impl Into<String>, impl Into<String>)>,
    ) -> Result<Self, prometheus::Error> {
        // Only collect() supplies exported metric names and labels.
        let desc = Desc::new(
            "health_gauge_metrics".to_string(),
            "Internal health gauge collector identity".to_string(),
            Vec::new(),
            HashMap::from([("collector_id".to_string(), id)]),
        )?;

        let mut static_label_names = HashSet::with_capacity(static_labels.len());
        let static_labels = static_labels
            .into_iter()
            .map(|(name, value)| {
                let name = name.into();
                static_label_names.insert(name.clone());

                let mut label = LabelPair::new();
                label.set_name(name);
                label.set_value(value.into());
                label
            })
            .collect();

        let metrics = Self {
            gauges: Arc::new(DashMap::new()),
            current_generation: Arc::new(AtomicU64::new(0)),
            metric_name_prefix: metric_name_prefix.into(),
            metric_help: metric_help.into(),
            static_labels,
            static_label_names,
            desc,
        };

        registry.register(Box::new(metrics.clone()))?;
        Ok(metrics)
    }

    pub fn begin_update(&self) {
        self.current_generation.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn has_static_label(&self, name: &str) -> bool {
        self.static_label_names.contains(name)
    }

    pub fn record(&self, reading: GaugeReading) {
        let generation = self.current_generation.load(Ordering::Acquire);

        self.gauges.insert(
            reading.key,
            GaugeData {
                name: reading.name,
                metric_type: reading.metric_type,
                unit: reading.unit,
                value: reading.value,
                labels: reading.labels,
                generation,
            },
        );
    }

    /// Drops readings with the selected type, unit, and label values. When given,
    /// label names must match the complete dynamic label set.
    pub(crate) fn prune(
        &self,
        metric_type: Option<&str>,
        labels: &[(Cow<'static, str>, String)],
        unit: Option<&str>,
        label_names: Option<&[Cow<'static, str>]>,
    ) {
        self.gauges.retain(|_, data| {
            let matches = metric_type.is_none_or(|kind| data.metric_type == kind)
                && labels.iter().all(|label| data.labels.contains(label))
                && unit.is_none_or(|unit| data.unit == unit)
                && label_names.is_none_or(|names| {
                    data.labels.len() == names.len()
                        && names
                            .iter()
                            .all(|name| data.labels.iter().any(|(actual, _)| actual == name))
                });

            !matches
        });
    }

    /// Removes one reading by the key used when it was recorded.
    pub(crate) fn prune_key(&self, key: &str) {
        self.gauges.remove(&GaugeKey::from(key));
    }

    pub fn sweep_stale(&self) {
        let current_gen = self.current_generation.load(Ordering::Acquire);
        self.gauges.retain(|_, data| data.generation == current_gen);
    }

    pub fn clear(&self) {
        self.gauges.clear();
    }
}

impl Collector for GaugeMetrics {
    fn desc(&self) -> Vec<&Desc> {
        vec![&self.desc]
    }

    fn collect(&self) -> Vec<proto::MetricFamily> {
        let mut families: HashMap<(String, String, String), proto::MetricFamily> = HashMap::new();

        for gauge_ref in self.gauges.iter() {
            let data = gauge_ref.value();
            let family_key = (
                data.name.clone(),
                data.metric_type.clone(),
                data.unit.clone(),
            );

            let family = families.entry(family_key).or_insert_with(|| {
                let metric_name = format!(
                    "{}_{}_{}_{}",
                    self.metric_name_prefix, data.name, data.metric_type, data.unit
                );
                let mut mf = proto::MetricFamily::default();
                mf.set_name(metric_name);
                mf.set_help(self.metric_help.clone());
                mf.set_field_type(proto::MetricType::GAUGE);
                mf
            });

            let mut labels = Vec::with_capacity(self.static_labels.len() + data.labels.len());
            labels.extend_from_slice(&self.static_labels);

            for (name, value) in &data.labels {
                let mut label = proto::LabelPair::new();
                label.set_name(name.as_ref().to_owned());
                label.set_value(value.clone());
                labels.push(label);
            }

            let mut gauge = proto::Gauge::new();
            gauge.set_value(data.value);

            let mut metric = proto::Metric::new();
            metric.set_label(labels);
            metric.set_gauge(gauge);

            family.mut_metric().push(metric);
        }

        families.into_values().collect()
    }
}

/// Delay before accepting again after an accept error. Descriptor exhaustion
/// lasts until a descriptor is closed, so an immediate retry would spin.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Retries allowed in one run of consecutive accept failures: 30 s at
/// `ACCEPT_RETRY_DELAY`, well under the liveness probe's failure window. The
/// next failure stops the server.
const ACCEPT_RETRY_LIMIT: u32 = 300;

/// A run of consecutive accept failures is logged at its first failure and
/// then once per this many retries: 10 s at `ACCEPT_RETRY_DELAY`.
const ACCEPT_RETRIES_PER_WARNING: u32 = 100;

/// Exports of one kind that may run at once across all connections. Each
/// scraper has one scrape in flight, so four covers a pair of scraper replicas
/// plus one retry each. A further request is rejected, not queued, so a stalled
/// collector holds at most this many blocking threads however often the
/// scrapers retry.
const EXPORT_LIMIT: usize = 4;

/// A run of consecutive rejected exports is logged at its first rejection and
/// then once per this many rejections, so a stalled export stays visible
/// without a line per request.
const EXPORT_REJECTIONS_PER_WARNING: u64 = 20;

/// Accept kept failing through `ACCEPT_RETRY_LIMIT` retries.
#[derive(Debug, thiserror::Error)]
#[error("accept failed after {limit} retries: {source}", limit = ACCEPT_RETRY_LIMIT)]
struct AcceptFailed {
    source: std::io::Error,
}

/// Limit on concurrent exports of one kind, shared by every connection of a
/// server.
struct ExportLimit {
    /// The export this limits, as it appears in logs and rejections.
    export_name: &'static str,

    permits: Arc<Semaphore>,

    /// Rejections since the last granted permit.
    rejections: AtomicU64,
}

impl ExportLimit {
    fn new(export_name: &'static str) -> Self {
        Self {
            export_name,
            permits: Arc::new(Semaphore::new(EXPORT_LIMIT)),
            rejections: AtomicU64::new(0),
        }
    }

    /// Takes the permit for one export, which ends a run of rejections.
    /// Returns `None` and counts a rejection when `EXPORT_LIMIT` exports are
    /// running.
    fn try_acquire(&self) -> Option<OwnedSemaphorePermit> {
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            let rejections = self.rejections.fetch_add(1, Ordering::Relaxed);

            if rejections.is_multiple_of(EXPORT_REJECTIONS_PER_WARNING) {
                tracing::warn!(
                    export_name = self.export_name,
                    export_limit = EXPORT_LIMIT,
                    consecutive_rejection_count = rejections + 1,
                    "Metrics export rejected; export limit reached"
                );
            }

            return None;
        };

        self.rejections.store(0, Ordering::Relaxed);

        Some(permit)
    }
}

/// The export limits of one server, one per export kind so that stalled
/// `/metrics` exports do not reject `/telemetry` scrapes.
struct ExportLimits {
    metrics: ExportLimit,
    telemetry: ExportLimit,
}

impl ExportLimits {
    fn new() -> Self {
        Self {
            metrics: ExportLimit::new("service metrics"),
            telemetry: ExportLimit::new("telemetry metrics"),
        }
    }
}

/// Starts the metrics server on its own thread with a single-threaded runtime,
/// so work on the caller's runtime cannot delay `/livez`.
///
/// The returned future resolves when the server stops, with the reason it
/// could not start or keep serving. Dropping the future leaves the server
/// running.
pub(crate) fn spawn_metrics_server(
    addr: SocketAddr,
    manager: Arc<MetricsManager>,
) -> impl Future<Output = BoxedErr> {
    let (stopped_tx, stopped_rx) = oneshot::channel();

    let spawned = std::thread::Builder::new()
        .name("metrics-server".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    stopped_tx.send(BoxedErr::from(error)).ok();
                    return;
                }
            };

            // Rebound after the runtime so that a panic drops the sender first.
            let stopped_tx = stopped_tx;

            let Err(error) = runtime.block_on(run_metrics_server(addr, manager));

            // The receiver is gone when the service has already exited.
            stopped_tx.send(error).ok();

            // Dropping the runtime instead would wait without limit for
            // exports still running on the blocking pool.
            runtime.shutdown_background();
        });

    async move {
        // The thread is detached and reports through the channel.
        if let Err(error) = spawned {
            return error.into();
        }

        // The sender is dropped without a result only when the thread panics.
        stopped_rx
            .await
            .unwrap_or_else(|_| "metrics server thread panicked".into())
    }
}

/// Serves metrics until accept keeps failing.
async fn run_metrics_server(
    metrics_endpoint: SocketAddr,
    metrics_manager: Arc<MetricsManager>,
) -> Result<Infallible, BoxedErr> {
    let listener = metrics_endpoint::bind_tcp_listener(metrics_endpoint)
        .await
        .map_err(|e| Box::new(e) as BoxedErr)?;

    tracing::info!(
        %metrics_endpoint,
        "Metrics server listening (paths: /metrics, /telemetry, /livez)"
    );

    Err(Box::new(
        serve_connections(|| listener.accept(), metrics_manager).await,
    ))
}

/// Accepts and serves connections. An accept error is retried after
/// `ACCEPT_RETRY_DELAY`, and an accepted connection ends the run of failures.
///
/// `accept` is a parameter so accept errors can be injected.
///
/// Returns only when accept still fails after `ACCEPT_RETRY_LIMIT` retries in
/// one run.
async fn serve_connections<F>(
    mut accept: impl FnMut() -> F,
    metrics_manager: Arc<MetricsManager>,
) -> AcceptFailed
where
    F: Future<Output = std::io::Result<(TcpStream, SocketAddr)>>,
{
    let exports = Arc::new(ExportLimits::new());

    // Retries since the last accepted connection.
    let mut retries = 0_u32;

    loop {
        let stream = match accept().await {
            Ok((stream, _)) => {
                retries = 0;
                stream
            }
            Err(error) => {
                if retries == ACCEPT_RETRY_LIMIT {
                    return AcceptFailed { source: error };
                }

                if retries.is_multiple_of(ACCEPT_RETRIES_PER_WARNING) {
                    tracing::warn!(
                        %error,
                        consecutive_failure_count = retries + 1,
                        "Metrics server accept failed; retrying"
                    );
                }

                retries += 1;

                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;

                continue;
            }
        };

        let io = TokioIo::new(stream);
        let metrics_manager = metrics_manager.clone();
        let exports = exports.clone();

        tokio::spawn(async move {
            let service =
                service_fn(move |req| serve_request(req, metrics_manager.clone(), exports.clone()));

            if let Err(e) = http1::Builder::new().serve_connection(io, service).await {
                tracing::error!(error=?e, "metrics server connection error");
            }
        });
    }
}

async fn serve_request<B>(
    req: Request<B>,
    metrics_manager: Arc<MetricsManager>,
    exports: Arc<ExportLimits>,
) -> Result<Response<String>, hyper::Error> {
    match req.uri().path() {
        "/livez" => Ok(Response::builder()
            .status(http::StatusCode::OK)
            .header(CONTENT_TYPE, "text/plain; charset=utf-8")
            .body("ok".to_string())
            .expect("BUG: Response::builder error")),
        "/metrics" => {
            serve_export(&exports.metrics, move || metrics_manager.export_metrics()).await
        }
        "/telemetry" => {
            serve_export(&exports.telemetry, move || {
                metrics_manager.export_telemetry()
            })
            .await
        }
        _ => Ok(Response::builder()
            .status(http::StatusCode::NOT_FOUND)
            .header(CONTENT_TYPE, "text/plain; charset=utf-8")
            .body("not found; use /metrics, /telemetry, or /livez".to_string())
            .expect("BUG: Response::builder error")),
    }
}

/// Runs one export within `limit` and answers with its exposition, or with
/// 503 when `EXPORT_LIMIT` exports of this kind are already running.
///
/// Gathering walks every collector registry, so it runs on the blocking pool
/// and leaves the listener thread free to answer `/livez`. The export keeps
/// its permit until it finishes, even after the client has disconnected.
async fn serve_export(
    limit: &ExportLimit,
    export: impl FnOnce() -> Result<String, HealthError> + Send + 'static,
) -> Result<Response<String>, hyper::Error> {
    let export_name = limit.export_name;

    let Some(permit) = limit.try_acquire() else {
        return Ok(Response::builder()
            .status(http::StatusCode::SERVICE_UNAVAILABLE)
            .header(CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(format!("too many {export_name} exports in progress"))
            .expect("BUG: Response::builder error"));
    };

    let exposition = tokio::task::spawn_blocking(move || {
        let _permit = permit;

        export()
    })
    .await
    .map_err(HealthError::from)
    .flatten();

    serve_prometheus(exposition, export_name)
}

fn serve_prometheus(
    export_result: Result<String, HealthError>,
    export_name: &'static str,
) -> Result<Response<String>, hyper::Error> {
    let encoder = TextEncoder::new();
    let body = match export_result {
        Ok(body) => body,
        Err(e) => {
            tracing::error!(error=?e, export_name, "error exporting prometheus metrics");
            return Ok(Response::builder()
                .status(http::StatusCode::INTERNAL_SERVER_ERROR)
                .body(format!("error exporting {export_name}, see logs"))
                .expect("BUG: Response::builder error"));
        }
    };

    Ok(Response::builder()
        .status(200)
        .header(CONTENT_TYPE, encoder.format_type())
        .body(body)
        .expect("BUG: Response::builder error"))
}

pub fn sanitize_unit(unit: &str) -> String {
    match unit.to_lowercase().as_str() {
        "%" => "percent".to_string(),
        "°c" | "c" | "cel" => "celsius".to_string(),
        "°f" | "f" => "fahrenheit".to_string(),
        "v" => "volts".to_string(),
        "a" | "amps" => "amperes".to_string(),
        "w" => "watts".to_string(),
        "hz" => "hertz".to_string(),
        _ => unit
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::{Mutex, mpsc};
    use std::time::Instant;

    use carbide_instrument::testing::{capture_logs, capture_logs_async};
    use carbide_test_support::{Check, check_values};
    use futures::FutureExt;

    use super::*;

    #[tokio::test]
    async fn unknown_metrics_route_returns_not_found() {
        let request = Request::builder()
            .uri("/definitely-not-a-route")
            .body(())
            .expect("test request should be valid");
        let metrics_manager = Arc::new(
            MetricsManager::new("test").expect("metrics manager should initialize for test"),
        );

        let response = serve_request(request, metrics_manager, Arc::new(ExportLimits::new()))
            .await
            .expect("request should produce a response");

        assert_eq!(response.status(), http::StatusCode::NOT_FOUND);
        assert_eq!(
            response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/plain; charset=utf-8"),
        );
        assert_eq!(
            response.body(),
            "not found; use /metrics, /telemetry, or /livez",
        );
    }

    #[tokio::test]
    async fn livez_answers_while_the_callers_runtime_cannot_run_tasks() {
        let addr = spawn_server(Arc::new(MetricsManager::new("test").unwrap()));

        // The blocking client never yields, so this single-threaded runtime polls
        // nothing: only the server's own thread can answer.
        let response = read_response(send_request(addr, "/livez"));

        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.ends_with("\r\n\r\nok"), "{response}");
    }

    #[test]
    fn livez_and_telemetry_answer_and_another_scrape_is_rejected_while_metrics_exports_are_blocked()
    {
        let (manager, entered, release) = blocked_exports();
        let addr = spawn_server(manager);
        let mut scrapes = Vec::new();

        // Each scrape has its own connection, as a scrape retry does.
        for _ in 0..EXPORT_LIMIT {
            scrapes.push(send_request(addr, "/metrics"));
            entered.recv_timeout(Duration::from_secs(5)).unwrap();
        }

        for (path, status) in [
            ("/livez", "HTTP/1.1 200 OK\r\n"),
            ("/telemetry", "HTTP/1.1 200 OK\r\n"),
            ("/metrics", "HTTP/1.1 503 Service Unavailable\r\n"),
        ] {
            let response = read_response(send_request(addr, path));

            assert!(response.starts_with(status), "{path}: {response}");
        }

        drop(release);

        for scrape in scrapes {
            let response = read_response(scrape);

            assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        }
    }

    #[test]
    fn export_rejections_are_logged_at_the_start_of_each_run_and_then_once_per_interval() {
        const MESSAGE: &str = "Metrics export rejected; export limit reached";

        let exports = ExportLimit::new("service metrics");

        let logs = capture_logs(|| {
            // The permit granted at the start of the second pass ends the first run.
            for _ in 0..2 {
                let permits: Vec<_> = (0..EXPORT_LIMIT)
                    .map(|_| exports.try_acquire().expect("a permit is free"))
                    .collect();

                for _ in 0..=EXPORT_REJECTIONS_PER_WARNING {
                    assert!(exports.try_acquire().is_none());
                }

                drop(permits);
            }
        });

        let warnings: Vec<_> = logs
            .iter()
            .filter(|log| log.level == tracing::Level::WARN && log.message == MESSAGE)
            .map(|log| log.field("consecutive_rejection_count"))
            .collect();

        // Each run logs its first rejection and the one a full interval later.
        assert_eq!(warnings, [Some("1"), Some("21"), Some("1"), Some("21")]);
    }

    #[tokio::test(start_paused = true)]
    async fn accept_failures_stop_the_server_only_after_an_unbroken_run_of_retries() {
        const MESSAGE: &str = "Metrics server accept failed; retrying";

        let warnings_per_run = ACCEPT_RETRY_LIMIT.div_ceil(ACCEPT_RETRIES_PER_WARNING) as usize;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let _client = client.unwrap();

        // Each case accepts the scripted results in order and then fails forever.
        for (scenario, script, retries, warnings) in [
            (
                "every accept fails",
                Vec::new(),
                ACCEPT_RETRY_LIMIT,
                warnings_per_run,
            ),
            (
                "an accepted connection starts a new run",
                vec![Err(std::io::Error::other("connection aborted")), accepted],
                ACCEPT_RETRY_LIMIT + 1,
                warnings_per_run + 1,
            ),
        ] {
            let mut script = script.into_iter();
            let start = tokio::time::Instant::now();

            // The timeout turns a server that never stops into a failure.
            let (stopped, logs) =
                capture_logs_async(tokio::time::timeout(
                    ACCEPT_RETRY_DELAY * ACCEPT_RETRY_LIMIT * 2,
                    serve_connections(
                        || {
                            std::future::ready(script.next().unwrap_or_else(|| {
                                Err(std::io::Error::other("too many open files"))
                            }))
                        },
                        Arc::new(MetricsManager::new("test").unwrap()),
                    ),
                ))
                .await;

            let error = stopped.expect(scenario);

            assert_eq!(
                error.source.to_string(),
                "too many open files",
                "{scenario}"
            );
            assert_eq!(start.elapsed(), ACCEPT_RETRY_DELAY * retries, "{scenario}");

            assert_eq!(
                logs.iter()
                    .filter(|log| log.level == tracing::Level::WARN && log.message == MESSAGE)
                    .count(),
                warnings,
                "{scenario}"
            );
        }
    }

    #[tokio::test]
    async fn bind_failure_resolves_the_server_future_with_the_error() {
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();

        let stopped = spawn_metrics_server(
            occupied.local_addr().unwrap(),
            Arc::new(MetricsManager::new("test").unwrap()),
        );

        let error = tokio::time::timeout(Duration::from_secs(5), stopped)
            .await
            .expect("the server thread reports that it stopped");

        assert!(is_addr_in_use(&error), "{error}");
    }

    /// Starts the server on its own thread at a free loopback port and waits
    /// until the port accepts connections. The server runs until the test
    /// process exits.
    fn spawn_server(manager: Arc<MetricsManager>) -> SocketAddr {
        let deadline = Instant::now() + Duration::from_secs(5);

        'port: loop {
            let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = reservation.local_addr().unwrap();

            drop(reservation);

            let mut stopped = spawn_metrics_server(addr, manager.clone()).boxed();

            loop {
                // Another socket can take the port before the server binds it.
                // The pause lets the server report that first, so a connection
                // to the other socket is not taken for readiness.
                std::thread::sleep(Duration::from_millis(10));

                match stopped.as_mut().now_or_never() {
                    None => {}
                    Some(error) if is_addr_in_use(&error) => continue 'port,
                    Some(error) => panic!("metrics server stopped before serving: {error}"),
                }

                if std::net::TcpStream::connect(addr).is_ok() {
                    return addr;
                }

                assert!(Instant::now() < deadline, "metrics server did not start");
            }
        }
    }

    /// Collector that blocks a `/metrics` export until the sender of `release` is
    /// dropped.
    struct BlockedCollector {
        entered: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl Collector for BlockedCollector {
        fn desc(&self) -> Vec<&Desc> {
            Vec::new()
        }

        fn collect(&self) -> Vec<proto::MetricFamily> {
            self.entered.send(()).unwrap();
            self.release.lock().unwrap().recv().ok();
            Vec::new()
        }
    }

    /// Returns a manager whose `/metrics` exports block, a receiver that reports
    /// each export as it blocks, and the sender whose drop releases them all.
    fn blocked_exports() -> (Arc<MetricsManager>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (entered, entered_rx) = mpsc::channel();
        let (release_tx, release) = mpsc::channel();
        let manager = Arc::new(MetricsManager::new("test").unwrap());

        manager
            .global_registry()
            .register(Box::new(BlockedCollector {
                entered,
                release: Mutex::new(release),
            }))
            .unwrap();

        (manager, entered_rx, release_tx)
    }

    fn is_addr_in_use(error: &BoxedErr) -> bool {
        error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::AddrInUse)
    }

    /// Sends a request from a blocking client, which needs no runtime to make
    /// progress.
    fn send_request(addr: SocketAddr, path: &str) -> std::net::TcpStream {
        let mut client = std::net::TcpStream::connect(addr).unwrap();

        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        write!(
            client,
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
        )
        .unwrap();

        client
    }

    fn read_response(mut client: std::net::TcpStream) -> String {
        let mut response = String::new();

        client.read_to_string(&mut response).unwrap();

        response
    }

    #[test]
    fn collector_registry_metadata_is_fixed_across_identities() {
        let parent = Registry::new();
        let ids = ["sensor_10.0.0.1:443", "log_bmc-01.example.com"];

        let collectors: Vec<_> = ids
            .iter()
            .map(|id| CollectorRegistry::new(id.to_string(), parent.clone(), "test").unwrap())
            .collect();

        for collector in &collectors {
            assert_eq!(collector.registry.desc.fq_name, "health_collector_registry");

            assert_eq!(
                collector.registry.desc.dim_hash,
                collectors[0].registry.desc.dim_hash
            );
        }

        assert_ne!(
            collectors[0].registry.desc.id,
            collectors[1].registry.desc.id
        );

        assert!(matches!(
            CollectorRegistry::new(ids[0].to_string(), parent.clone(), "test"),
            Err(HealthError::PrometheusError(prometheus::Error::AlreadyReg))
        ));

        assert!(matches!(
            CollectorRegistry::new("sensor_10_0_0_1_443".to_string(), parent.clone(), "test"),
            Err(HealthError::PrometheusError(prometheus::Error::AlreadyReg))
        ));

        drop(collectors);

        CollectorRegistry::new(ids[0].to_string(), parent, "test")
            .expect("dropped collector identity must register again");
    }

    #[test]
    fn gauge_registration_identity_preserves_export_and_unregister() {
        let collector = CollectorRegistry::new("owner".to_string(), Registry::new(), "test")
            .expect("collector registry");

        let gauges: Vec<_> = ["endpoint_a", "endpoint_b"]
            .into_iter()
            .map(|id| {
                collector
                    .create_gauge_metrics(
                        id.to_string(),
                        "Sensor readings",
                        vec![("endpoint".into(), id.to_string())],
                    )
                    .unwrap()
            })
            .collect();

        for gauge in &gauges {
            gauge.record(
                GaugeReading::new("reading", "temperature", "sensor", "celsius", 42.0)
                    .with_labels(vec![("channel".into(), "inlet".to_string())]),
            );
        }

        assert_eq!(gauges[0].desc.fq_name, "health_gauge_metrics");
        assert_eq!(gauges[0].desc.dim_hash, gauges[1].desc.dim_hash);
        assert_ne!(gauges[0].desc.id, gauges[1].desc.id);

        assert!(matches!(
            collector.create_gauge_metrics("endpoint_a".to_string(), "Sensor readings", Vec::new()),
            Err(prometheus::Error::AlreadyReg)
        ));

        let families = collector.registry().gather();

        assert_eq!(families.len(), 1);
        assert_eq!(families[0].name(), "test_temperature_sensor_celsius");
        assert_eq!(families[0].help(), "Sensor readings");
        assert_eq!(families[0].get_field_type(), proto::MetricType::GAUGE);
        assert_eq!(families[0].get_metric().len(), 2);

        for (metric, endpoint) in families[0]
            .get_metric()
            .iter()
            .zip(["endpoint_a", "endpoint_b"])
        {
            assert_eq!(metric.get_gauge().value(), 42.0);
            assert_eq!(metric.get_label().len(), 2);
            assert_eq!(metric.get_label()[0].name(), "endpoint");
            assert_eq!(metric.get_label()[0].value(), endpoint);
            assert_eq!(metric.get_label()[1].name(), "channel");
            assert_eq!(metric.get_label()[1].value(), "inlet");
        }

        collector
            .unregister_gauge_metrics(&gauges[0])
            .expect("unregister first endpoint");

        assert_eq!(collector.registry().gather()[0].get_metric().len(), 1);
        assert!(collector.unregister_gauge_metrics(&gauges[0]).is_err());

        collector
            .create_gauge_metrics("endpoint_a".to_string(), "Sensor readings", Vec::new())
            .expect("removed gauge identity must register again");
    }

    #[test]
    fn sanitize_unit_cases() {
        check_values(
            [
                Check {
                    scenario: "percent symbol",
                    input: "%",
                    expect: "percent".to_string(),
                },
                Check {
                    scenario: "degree Celsius",
                    input: "°C",
                    expect: "celsius".to_string(),
                },
                Check {
                    scenario: "Celsius abbreviation",
                    input: "c",
                    expect: "celsius".to_string(),
                },
                Check {
                    scenario: "Redfish Celsius unit",
                    input: "CEL",
                    expect: "celsius".to_string(),
                },
                Check {
                    scenario: "degree Fahrenheit",
                    input: "°F",
                    expect: "fahrenheit".to_string(),
                },
                Check {
                    scenario: "Fahrenheit abbreviation",
                    input: "f",
                    expect: "fahrenheit".to_string(),
                },
                Check {
                    scenario: "volts",
                    input: "V",
                    expect: "volts".to_string(),
                },
                Check {
                    scenario: "amperes",
                    input: "A",
                    expect: "amperes".to_string(),
                },
                Check {
                    scenario: "amps alias",
                    input: "Amps",
                    expect: "amperes".to_string(),
                },
                Check {
                    scenario: "watts",
                    input: "W",
                    expect: "watts".to_string(),
                },
                Check {
                    scenario: "hertz",
                    input: "Hz",
                    expect: "hertz".to_string(),
                },
                Check {
                    scenario: "revolutions per minute",
                    input: "RPM",
                    expect: "rpm".to_string(),
                },
                Check {
                    scenario: "punctuation is normalized",
                    input: "J/s",
                    expect: "j_s".to_string(),
                },
            ],
            sanitize_unit,
        );
    }
}
