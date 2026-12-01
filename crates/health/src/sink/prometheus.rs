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
use std::sync::Arc;

use dashmap::DashMap;
use prometheus::{GaugeVec, Opts};

use super::{
    Classification, CollectorEvent, DataSink, EventContext, HealthReport, HealthReportTarget,
    MetricSample,
};
use crate::HealthError;
use crate::metrics::{CollectorRegistry, GaugeMetrics, GaugeReading, MetricsManager};

/// Publishes metric samples to the Prometheus telemetry registry.
///
/// Individual gNMI event records are excluded. Other sinks, including OTLP,
/// still receive those samples.
///
/// In dynamic label names, characters other than ASCII letters, digits, and
/// `_` become `_`; an initial ASCII digit gains an `_` prefix, and an empty
/// name becomes `_`. A sample is rejected when normalization collides with
/// another dynamic label or a label supplied by the sink.
pub struct PrometheusSink {
    collector_registry: Arc<CollectorRegistry>,
    stream_metrics: DashMap<String, DashMap<&'static str, Arc<GaugeMetrics>>>,
    component_health_state: Option<ComponentHealthState>,
    #[cfg(test)]
    // Called with the endpoint entry guard held; must not access `stream_metrics`.
    before_endpoint_remove: Option<Box<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    // Called when registration observes `Locked`, before the blocking read.
    on_registration_blocked: Option<Box<dyn Fn() + Send + Sync>>,
}

const COMPONENT_HEALTH_LABELS: [&str; 4] = [
    "rack_id",
    "component_type",
    "component_uid",
    "report_source",
];

struct ComponentHealthState {
    state: GaugeVec,
    observed_time_seconds: GaugeVec,
    series_by_stream: DashMap<String, HashMap<ComponentHealthSeries, ComponentHealthSample>>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ComponentHealthSeries {
    rack_id: String,
    component_type: &'static str,
    component_uid: String,
    report_source: &'static str,
}

#[derive(Clone, Copy, Debug)]
struct ComponentHealthSample {
    state: u8,
    observed_at_millis: i64,
}

impl ComponentHealthSeries {
    fn from_report(context: &EventContext, report: &HealthReport) -> Option<Self> {
        if report.target != context.health_report_target() {
            return None;
        }

        let component_uid = match report.target? {
            HealthReportTarget::Machine => context.machine_id()?.to_string(),
            HealthReportTarget::Switch => {
                context.switch_id().map(|id| id.to_string()).or_else(|| {
                    context
                        .switch_serial()
                        .filter(|serial| !serial.trim().is_empty())
                        .map(str::to_string)
                })?
            }
            HealthReportTarget::PowerShelf => context
                .power_shelf_id()
                .map(|id| id.to_string())
                .or_else(|| {
                    context
                        .serial_number()
                        .filter(|serial| !serial.trim().is_empty())
                        .map(str::to_string)
                })?,
            HealthReportTarget::NvLinkDomain | HealthReportTarget::Rack => return None,
        };

        Some(Self {
            rack_id: context.rack_id()?.to_string(),
            component_type: context.component_type()?,
            component_uid,
            report_source: report.source.as_str(),
        })
    }

    fn labels(&self) -> [&str; COMPONENT_HEALTH_LABELS.len()] {
        [
            &self.rack_id,
            self.component_type,
            &self.component_uid,
            self.report_source,
        ]
    }
}

impl ComponentHealthState {
    fn stream_key(context: &EventContext) -> String {
        format!("{}::{}", context.endpoint_key(), context.collector_type)
    }

    fn new(registry: &prometheus::Registry, prefix: &str) -> Result<Self, prometheus::Error> {
        let state = GaugeVec::new(
            Opts::new(
                format!("{prefix}_component_health_state"),
                "Current component health reported by a structured report source: 1 healthy, 2 warning, 3 degraded, 4 critical.",
            ),
            &COMPONENT_HEALTH_LABELS,
        )?;
        registry.register(Box::new(state.clone()))?;

        let observed_time_seconds = GaugeVec::new(
            Opts::new(
                format!("{prefix}_component_health_observed_time_seconds"),
                "Unix timestamp of the structured report observation represented by component health state.",
            ),
            &COMPONENT_HEALTH_LABELS,
        )?;
        registry.register(Box::new(observed_time_seconds.clone()))?;

        Ok(Self {
            state,
            observed_time_seconds,
            series_by_stream: DashMap::new(),
        })
    }

    fn report_state(report: &HealthReport) -> Option<u8> {
        if report.is_empty() {
            return None;
        }

        let mut state = u8::from(!report.successes.is_empty());
        for alert in &report.alerts {
            let alert_state = alert
                .classifications
                .iter()
                .copied()
                .map(|classification| match classification {
                    Classification::SensorOk => 1,
                    Classification::SensorWarning => 2,
                    Classification::SensorFailure | Classification::LeakDetector => 3,
                    Classification::SensorCritical
                    | Classification::SensorFatal
                    | Classification::PreventAllocations
                    | Classification::Leak => 4,
                })
                .max()
                .unwrap_or(3);
            state = state.max(alert_state);
        }
        Some(state)
    }

    fn publish_latest(&self, series: &ComponentHealthSeries) {
        let latest = self
            .series_by_stream
            .iter()
            .filter_map(|stream| stream.value().get(series).copied())
            .max_by_key(|sample| sample.observed_at_millis);
        let labels = series.labels();

        if let Some(sample) = latest {
            self.state
                .with_label_values(&labels)
                .set(f64::from(sample.state));
            self.observed_time_seconds
                .with_label_values(&labels)
                .set(sample.observed_at_millis as f64 / 1_000.0);
        } else {
            let _ = self.state.remove_label_values(&labels);
            let _ = self.observed_time_seconds.remove_label_values(&labels);
        }
    }

    fn record(&self, context: &EventContext, report: &HealthReport) {
        let Some(state) = Self::report_state(report) else {
            return;
        };
        let Some(observed_at) = report.observed_at else {
            return;
        };
        let Some(series) = ComponentHealthSeries::from_report(context, report) else {
            return;
        };

        let sample = ComponentHealthSample {
            state,
            observed_at_millis: observed_at.timestamp_millis(),
        };
        self.series_by_stream
            .entry(Self::stream_key(context))
            .or_default()
            .entry(series.clone())
            .and_modify(|current| {
                if sample.observed_at_millis >= current.observed_at_millis {
                    *current = sample;
                }
            })
            .or_insert(sample);
        self.publish_latest(&series);
    }

    fn remove(&self, context: &EventContext) {
        let Some((_, samples)) = self.series_by_stream.remove(&Self::stream_key(context)) else {
            return;
        };

        for series in samples.keys() {
            self.publish_latest(series);
        }
    }
}

impl PrometheusSink {
    pub fn new(
        metrics_manager: Arc<MetricsManager>,
        metrics_prefix: &str,
    ) -> Result<Self, HealthError> {
        Self::new_with_component_health_state(metrics_manager, metrics_prefix, false)
    }

    /// Creates a sink with optional component-health metric export.
    ///
    /// Enabling the flag registers the state and observation-time gauges in
    /// the global registry. This does not configure health-report processing;
    /// the crate's sink builder does that separately. [`Self::new`] disables
    /// the export.
    pub(crate) fn new_with_component_health_state(
        metrics_manager: Arc<MetricsManager>,
        metrics_prefix: &str,
        export_component_health_state: bool,
    ) -> Result<Self, HealthError> {
        let component_health_state = export_component_health_state
            .then(|| ComponentHealthState::new(metrics_manager.global_registry(), metrics_prefix))
            .transpose()?;
        let collector_registry = Arc::new(metrics_manager.create_telemetry_collector_registry(
            "sink_prometheus_collector".to_string(),
            metrics_prefix,
        )?);
        Ok(Self {
            collector_registry,
            stream_metrics: DashMap::new(),
            component_health_state,
            #[cfg(test)]
            before_endpoint_remove: None,
            #[cfg(test)]
            on_registration_blocked: None,
        })
    }

    fn sanitize_id(value: &str) -> String {
        value
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect()
    }

    fn stream_metric_id(context: &EventContext) -> String {
        format!(
            "sink_gauge_metrics_{}_{}",
            Self::sanitize_id(&context.addr.registry_key()),
            Self::sanitize_id(context.collector_type)
        )
    }

    fn metric_reading_key(sample: &MetricSample) -> String {
        Self::metric_reading_key_parts(&sample.key, &sample.metric_type, &sample.unit)
    }

    fn metric_reading_key_parts(key: &str, metric_type: &str, unit: &str) -> String {
        const KEY_SEPARATOR: &str = "::";
        let separators_len = KEY_SEPARATOR.len() * 2;

        let mut reading_key =
            String::with_capacity(key.len() + metric_type.len() + unit.len() + separators_len);

        reading_key.push_str(key);
        reading_key.push_str(KEY_SEPARATOR);
        reading_key.push_str(metric_type);
        reading_key.push_str(KEY_SEPARATOR);
        reading_key.push_str(unit);
        reading_key
    }

    fn is_valid_label_name(name: &str) -> bool {
        let mut characters = name.chars();

        characters
            .next()
            .is_some_and(|character| character.is_ascii_alphabetic() || character == '_')
            && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
    }

    /// Converts sink-neutral attribute names to Prometheus label names.
    pub(crate) fn normalize_label_name(name: Cow<'static, str>) -> Cow<'static, str> {
        if Self::is_valid_label_name(&name) {
            return name;
        }

        let mut normalized = String::with_capacity(name.len().saturating_add(1));

        if name.is_empty() {
            normalized.push('_');
        }

        for (index, character) in name.chars().enumerate() {
            if index == 0 && character.is_ascii_digit() {
                normalized.push('_');
            }

            normalized.push(if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            });
        }

        Cow::Owned(normalized)
    }

    /// Normalizes effective dynamic labels before they enter the registry.
    fn normalize_label_names(
        context: &EventContext,
        stream_metrics: &GaugeMetrics,
        metric: &str,
        labels: &mut [(Cow<'static, str>, String)],
    ) -> Result<(), HealthError> {
        let mut label_names = HashSet::with_capacity(labels.len());

        for (name, _) in labels {
            let normalized_name = Self::normalize_label_name(name.clone());

            if stream_metrics.has_static_label(&normalized_name)
                || !label_names.insert(normalized_name.clone())
            {
                tracing::warn!(
                    endpoint_key = context.endpoint_key(),
                    collector = context.collector_type,
                    metric,
                    label = name.as_ref(),
                    normalized_label = normalized_name.as_ref(),
                    "Prometheus metric has conflicting label names"
                );

                return Err(HealthError::GenericError(format!(
                    "prometheus label {name:?} conflicts after normalization as {normalized_name:?}"
                )));
            }

            *name = normalized_name;
        }

        Ok(())
    }

    fn get_or_create_stream_metrics(
        &self,
        context: &EventContext,
    ) -> Result<Arc<GaugeMetrics>, HealthError> {
        #[cfg(test)]
        let endpoint_metrics = match &self.on_registration_blocked {
            Some(on_blocked) => match self.stream_metrics.try_get::<str>(context.endpoint_key()) {
                dashmap::try_result::TryResult::Present(metrics) => Some(metrics),
                dashmap::try_result::TryResult::Absent => None,
                dashmap::try_result::TryResult::Locked => {
                    on_blocked();
                    self.stream_metrics.get::<str>(context.endpoint_key())
                }
            },
            None => self.stream_metrics.get::<str>(context.endpoint_key()),
        };
        #[cfg(not(test))]
        let endpoint_metrics = self.stream_metrics.get::<str>(context.endpoint_key());

        if let Some(endpoint_metrics) = endpoint_metrics
            && let Some(entry) = endpoint_metrics.get(context.collector_type)
        {
            return Ok(entry.value().clone());
        }

        // Registration and final removal share the endpoint's exclusive entry guard.
        let endpoint_entry = self
            .stream_metrics
            .entry(context.endpoint_key().to_string());

        if let dashmap::mapref::entry::Entry::Occupied(endpoint) = &endpoint_entry
            && let Some(metrics) = endpoint.get().get(context.collector_type)
        {
            return Ok(metrics.value().clone());
        }

        let metrics = self.collector_registry.create_gauge_metrics(
            Self::stream_metric_id(context),
            "Metrics forwarded through sink pipeline",
            context.series_labels(),
        )?;

        match endpoint_entry {
            dashmap::mapref::entry::Entry::Occupied(endpoint) => {
                endpoint
                    .get()
                    .insert(context.collector_type, metrics.clone());
            }
            dashmap::mapref::entry::Entry::Vacant(endpoint) => {
                let endpoint_metrics = DashMap::new();
                endpoint_metrics.insert(context.collector_type, metrics.clone());
                endpoint.insert(endpoint_metrics);
            }
        }

        Ok(metrics)
    }

    fn remove_collector_metrics(&self, context: &EventContext) -> Result<(), HealthError> {
        let dashmap::mapref::entry::Entry::Occupied(endpoint) = self
            .stream_metrics
            .entry(context.endpoint_key().to_string())
        else {
            return Ok(());
        };

        let Some((_, metrics)) = endpoint.get().remove(context.collector_type) else {
            return Ok(());
        };

        // Unregister before allowing another stream with the same descriptor identity.
        let unregister_result = self.collector_registry.unregister_gauge_metrics(&metrics);

        if endpoint.get().is_empty() {
            #[cfg(test)]
            if let Some(before_remove) = &self.before_endpoint_remove {
                before_remove();
            }
            endpoint.remove();
        } else {
            drop(endpoint);
        }

        metrics.clear();

        if let Err(error) = unregister_result {
            tracing::warn!(
                ?error,
                endpoint_key = context.endpoint_key(),
                collector = context.collector_type,
                "Failed to unregister Prometheus stream metrics"
            );
            return Err(error.into());
        }

        Ok(())
    }
}

impl DataSink for PrometheusSink {
    fn sink_type(&self) -> &'static str {
        "prometheus_sink"
    }

    fn prune_metrics(
        &self,
        context: &EventContext,
        metric_type: Option<&str>,
        labels: &[crate::metrics::MetricLabel],
        unit: Option<&str>,
        label_names: Option<&[&str]>,
    ) {
        let metrics = self
            .stream_metrics
            .get::<str>(context.endpoint_key())
            .and_then(|endpoint| {
                endpoint
                    .get(context.collector_type)
                    .map(|entry| entry.value().clone())
            });

        if let Some(metrics) = metrics {
            let labels = labels
                .iter()
                .map(|(name, value)| (Self::normalize_label_name(name.clone()), value.clone()))
                .collect::<Vec<_>>();

            let label_names = label_names.map(|names| {
                names
                    .iter()
                    .copied()
                    .chain(context.labels().keys().map(String::as_str))
                    .map(|name| Self::normalize_label_name(Cow::Owned(name.to_string())))
                    .collect::<Vec<_>>()
            });

            metrics.prune(metric_type, &labels, unit, label_names.as_deref());
        }
    }

    fn prune_metric_key(&self, context: &EventContext, key: &str, metric_type: &str, unit: &str) {
        if let Some(endpoint_metrics) = self.stream_metrics.get::<str>(context.endpoint_key())
            && let Some(entry) = endpoint_metrics.get(context.collector_type)
        {
            let reading_key = Self::metric_reading_key_parts(key, metric_type, unit);

            entry.value().prune_key(&reading_key);
        }
    }

    fn try_handle_classified_event(
        &self,
        context: &EventContext,
        event: &CollectorEvent,
        is_event_record: bool,
    ) -> Result<(), HealthError> {
        if is_event_record {
            // An excluded event can replace a hardware source for the same key.
            if let CollectorEvent::Metric(sample) = event {
                self.prune_metric_key(context, &sample.key, &sample.metric_type, &sample.unit);
            }

            return Ok(());
        }

        self.try_handle_event(context, event)
    }

    fn try_handle_event(
        &self,
        context: &EventContext,
        event: &CollectorEvent,
    ) -> Result<(), HealthError> {
        match event {
            CollectorEvent::MetricCollectionStart => {
                match self.get_or_create_stream_metrics(context) {
                    Ok(stream_metrics) => stream_metrics.begin_update(),
                    Err(error) => {
                        tracing::warn!(
                            ?error,
                            endpoint_key = context.endpoint_key(),
                            collector = context.collector_type,
                            "Failed to initialize Prometheus stream metrics"
                        );
                        return Err(error);
                    }
                }
            }
            // Per-event IDs and creation times turn retained system-event history
            // into distinct series. Filter only these rows at the Prometheus sink
            // so OTLP delivery and aggregate event counters remain unchanged.
            CollectorEvent::Metric(sample) if sample.name == "nvue_gnmi_events" => {
                return Ok(());
            }
            CollectorEvent::Metric(sample) => match self.get_or_create_stream_metrics(context) {
                Ok(stream_metrics) => {
                    let mut labels = sample.labels.clone();

                    labels.extend(
                        context
                            .labels()
                            .iter()
                            .map(|(name, value)| (Cow::Owned(name.clone()), value.clone())),
                    );

                    Self::normalize_label_names(
                        context,
                        &stream_metrics,
                        &sample.name,
                        &mut labels,
                    )?;

                    stream_metrics.record(
                        GaugeReading::new(
                            Self::metric_reading_key(sample),
                            sample.name.clone(),
                            sample.metric_type.clone(),
                            sample.unit.clone(),
                            sample.value,
                        )
                        .with_labels(labels)
                        .with_semantics(sample.semantics),
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        endpoint_key = context.endpoint_key(),
                        collector = context.collector_type,
                        metric = sample.name,
                        metric_type = sample.metric_type,
                        "Failed to record Prometheus metric sample"
                    );
                    return Err(error);
                }
            },
            CollectorEvent::MetricCollectionEnd => {
                let metrics = self
                    .stream_metrics
                    .get::<str>(context.endpoint_key())
                    .and_then(|endpoint| {
                        endpoint
                            .get(context.collector_type)
                            .map(|entry| entry.value().clone())
                    });

                if let Some(metrics) = metrics {
                    metrics.sweep_stale();
                }
            }
            CollectorEvent::CollectorRemoved => {
                if let Some(component_health_state) = &self.component_health_state {
                    component_health_state.remove(context);
                }
                return self.remove_collector_metrics(context);
            }
            CollectorEvent::HealthReport(report) => {
                if let Some(component_health_state) = &self.component_health_state {
                    component_health_state.record(context, report);
                }
            }
            CollectorEvent::Log(_)
            | CollectorEvent::Firmware(_)
            | CollectorEvent::ResourceStatusObservation(_)
            | CollectorEvent::ResourceStatus(_) => {}
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use carbide_uuid::machine::MachineId;
    use carbide_uuid::nvlink::NvLinkDomainId;
    use carbide_uuid::power_shelf::PowerShelfId;
    use carbide_uuid::rack::RackId;
    use carbide_uuid::switch::{SwitchId, SwitchIdSource, SwitchType};
    use chrono::TimeZone;
    use mac_address::MacAddress;

    use super::*;
    use crate::endpoint::{
        BmcAddr, EndpointMetadata, MachineData, PowerShelfData, SwitchData, SwitchEndpointRole,
    };
    use crate::sink::{
        CompositeDataSink, HealthReportAlert, HealthReportSuccess, Probe, ReportSource,
    };

    fn test_switch_id(label: &str) -> SwitchId {
        let mut hash = [0u8; 32];
        let bytes = label.as_bytes();
        hash[..bytes.len().min(32)].copy_from_slice(&bytes[..bytes.len().min(32)]);
        SwitchId::new(SwitchIdSource::Tpm, hash, SwitchType::NvLink)
    }

    #[test]
    fn removing_last_stream_drops_endpoint_and_preserves_sibling_streams() {
        let manager = Arc::new(MetricsManager::new("test").expect("metrics manager"));
        let sink = PrometheusSink::new(manager.clone(), "test").expect("sink");

        let context = EventContext {
            endpoint_key: "endpoint".to_string(),
            addr: BmcAddr {
                ip: "10.0.0.1".parse().unwrap(),
                port: None,
                mac: None,
            },
            collector_type: "collector_a",
            labels: Default::default(),
            metadata: None,
            rack_id: None,
        };

        let sibling = EventContext {
            collector_type: "collector_b",
            ..context.clone()
        };

        let sample = CollectorEvent::Metric(Box::new(MetricSample {
            semantics: crate::sink::MetricSemantics::Gauge,
            key: "temperature".to_string(),
            name: "temperature".to_string(),
            metric_type: "sensor".to_string(),
            unit: "celsius".to_string(),
            value: 42.0,
            labels: Vec::new(),
            context: None,
        }));

        sink.try_handle_event(&context, &sample).unwrap();
        sink.try_handle_event(&sibling, &sample).unwrap();
        sink.remove_collector_metrics(&context).unwrap();

        let exposition = manager.export_telemetry().unwrap();

        assert!(!exposition.contains("collector_type=\"collector_a\""));
        assert!(exposition.contains("collector_type=\"collector_b\""));

        sink.remove_collector_metrics(&sibling).unwrap();

        assert!(sink.stream_metrics.is_empty());
        assert!(manager.export_telemetry().unwrap().is_empty());

        sink.try_handle_event(&context, &sample)
            .expect("removed stream must register again");

        sink.remove_collector_metrics(&context).unwrap();

        assert!(sink.stream_metrics.is_empty());
    }

    #[test]
    fn concurrent_registration_and_last_stream_removal_preserve_new_stream() {
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;

        let manager = Arc::new(MetricsManager::new("test").expect("metrics manager"));
        let mut sink = PrometheusSink::new(manager.clone(), "test").expect("sink");

        let context = EventContext {
            endpoint_key: "endpoint".to_string(),
            addr: BmcAddr {
                ip: "10.0.0.1".parse().unwrap(),
                port: None,
                mac: None,
            },
            collector_type: "collector_a",
            labels: Default::default(),
            metadata: None,
            rack_id: None,
        };
        let sibling = EventContext {
            collector_type: "collector_b",
            ..context.clone()
        };
        sink.get_or_create_stream_metrics(&context).unwrap();

        let (removing_tx, removing_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (blocked_tx, blocked_rx) = mpsc::channel();
        let resume_rx = Mutex::new(resume_rx);
        let timeout = Duration::from_secs(10);
        sink.before_endpoint_remove = Some(Box::new(move || {
            removing_tx.send(()).expect("report final removal");
            resume_rx
                .lock()
                .unwrap()
                .recv_timeout(timeout)
                .expect("resume final removal");
        }));
        sink.on_registration_blocked = Some(Box::new(move || {
            blocked_tx.send(()).expect("report registration contention");
        }));

        let metrics = std::thread::scope(|scope| {
            let removal = scope.spawn(|| sink.remove_collector_metrics(&context));
            removing_rx
                .recv_timeout(timeout)
                .expect("reach final endpoint removal");

            let registration = scope.spawn(|| sink.get_or_create_stream_metrics(&sibling));

            let blocked = blocked_rx.recv_timeout(timeout);
            // Release removal before checking the registration signal.
            let resumed = resume_tx.send(());
            let removal = removal.join();
            let registration = registration.join();
            blocked.expect("registration encountered the endpoint lock");
            resumed.expect("release final removal");
            removal.expect("removal thread").unwrap();
            registration.expect("registration thread").unwrap()
        });
        sink.before_endpoint_remove = None;
        sink.on_registration_blocked = None;

        assert_eq!(sink.stream_metrics.len(), 1);
        assert!(
            sink.stream_metrics
                .get(context.endpoint_key())
                .unwrap()
                .contains_key(sibling.collector_type)
        );
        metrics.record(GaugeReading::new(
            "temperature".to_string(),
            "temperature".to_string(),
            "sensor".to_string(),
            "celsius".to_string(),
            42.0,
        ));
        let exposition = manager.export_telemetry().unwrap();
        assert!(exposition.contains("collector_type=\"collector_b\""));

        sink.remove_collector_metrics(&sibling).unwrap();
        assert!(sink.stream_metrics.is_empty());
        assert!(manager.export_telemetry().unwrap().is_empty());
    }

    #[test]
    fn ipv6_registry_identities_remain_distinct() {
        let metrics_manager = Arc::new(MetricsManager::new("test").expect("metrics manager"));
        let sink = PrometheusSink::new(metrics_manager.clone(), "test_sink").expect("sink");
        let addresses = ["::ffff:192.0.2.1", "::ffff:192:0:2:1"];

        for ip in addresses {
            let context = EventContext {
                endpoint_key: format!("ip:{ip}"),
                addr: BmcAddr {
                    ip: ip.parse().expect("valid IPv6 address"),
                    port: None,
                    mac: None,
                },
                collector_type: "sensor_collector",
                labels: Default::default(),
                metadata: None,
                rack_id: None,
            };
            sink.try_handle_event(
                &context,
                &CollectorEvent::Metric(Box::new(MetricSample {
                    semantics: crate::sink::MetricSemantics::Gauge,
                    key: "temperature".to_string(),
                    name: "temperature".to_string(),
                    metric_type: "sensor".to_string(),
                    unit: "celsius".to_string(),
                    value: 42.0,
                    labels: Vec::new(),
                    context: None,
                })),
            )
            .expect("distinct IPv6 endpoints must both register metrics");
        }

        let exposition = metrics_manager.export_telemetry().expect("telemetry");
        for ip in addresses {
            let line = exposition
                .lines()
                .find(|line| line.contains(&format!("endpoint_key=\"ip:{ip}\"")))
                .expect("each endpoint must have its own series");
            assert!(line.contains(&format!("endpoint_ip=\"{ip}\"")));
            assert!(line.contains("endpoint_mac=\"\""));
            assert!(line.contains("collector_type=\"sensor_collector\""));
            assert!(line.ends_with(" 42"));
        }
    }

    #[test]
    fn test_series_labels_includes_machine_metadata() {
        let context = EventContext {
            endpoint_key: "42:9e:b1:bd:9d:dd".to_string(),
            addr: BmcAddr {
                ip: "10.0.0.1".parse().expect("valid ip"),
                port: Some(443),
                mac: Some(MacAddress::from_str("42:9e:b1:bd:9d:dd").unwrap()),
            },
            collector_type: "sensor_collector",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::Machine(MachineData {
                machine_id: Some(
                    "fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0"
                        .parse()
                        .expect("valid machine id"),
                ),
                machine_serial: Some("MN-001".to_string()),
                system_uuid: Some(uuid::uuid!("4c4c4544-0044-4710-8052-cac04f4b4632")).into(),
                slot_number: Some(15),
                tray_index: Some(5),
                nvlink_domain_uuid: Some(NvLinkDomainId::nil()),
                driver_version: None,
            })),
            rack_id: Some(RackId::new("RACK_1")),
        };

        let labels = context.series_labels();
        let label_value = |key: &str| {
            labels
                .iter()
                .find_map(|(label, value)| (label.as_ref() == key).then_some(value.as_str()))
        };

        assert_eq!(
            label_value("machine_id"),
            Some("fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0")
        );
        assert_eq!(label_value("serial_number"), Some("MN-001"));
        assert_eq!(label_value("endpoint_mac"), Some("42:9E:B1:BD:9D:DD"));
        assert_eq!(
            label_value("system_uuid"),
            Some("4c4c4544-0044-4710-8052-cac04f4b4632")
        );
        assert_eq!(label_value("rack_id"), Some("RACK_1"));
        assert_eq!(label_value("machine_slot_number"), Some("15"));
        assert_eq!(label_value("machine_tray_index"), Some("5"));
        assert_eq!(
            label_value("nvlink_domain_uuid"),
            Some("00000000-0000-0000-0000-000000000000")
        );
    }

    #[test]
    fn test_series_labels_includes_switch_placement_metadata() {
        let switch_id = test_switch_id("switch-a");
        let switch_id_label = switch_id.to_string();
        let nvlink_domain_uuid = NvLinkDomainId::new();
        let nvlink_domain_uuid_label = nvlink_domain_uuid.to_string();

        let context = EventContext {
            endpoint_key: "11:22:33:44:55:66".to_string(),
            addr: BmcAddr {
                ip: "10.0.1.1".parse().expect("valid ip"),
                port: Some(443),
                mac: Some(MacAddress::from_str("11:22:33:44:55:66").unwrap()),
            },
            collector_type: "switch_collector",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::Switch(SwitchData {
                log_checkpoint_identity: None,
                id: Some(switch_id),
                serial: Some("SN-SWITCH-001".to_string()),
                slot_number: Some(7),
                tray_index: Some(3),
                nvlink_domain_uuid: Some(nvlink_domain_uuid),
                endpoint_role: SwitchEndpointRole::Host,
                is_primary: false,
                nmxc_enabled: false,
                nmxt_enabled: false,
            })),
            rack_id: Some(RackId::new("RACK_2")),
        };

        let labels = context.series_labels();
        let label_value = |key: &str| {
            labels
                .iter()
                .find_map(|(label, value)| (label.as_ref() == key).then_some(value.as_str()))
        };

        assert_eq!(label_value("switch_id"), Some(switch_id_label.as_str()));
        assert_eq!(label_value("serial_number"), Some("SN-SWITCH-001"));
        assert_eq!(label_value("rack_id"), Some("RACK_2"));
        assert_eq!(label_value("switch_slot_number"), Some("7"));
        assert_eq!(label_value("switch_tray_index"), Some("3"));

        assert_eq!(
            label_value("nvlink_domain_uuid"),
            Some(nvlink_domain_uuid_label.as_str())
        );

        let mut context = context;

        let Some(EndpointMetadata::Switch(switch)) = context.metadata.as_mut() else {
            panic!("expected switch metadata");
        };

        switch.serial = None;

        let labels = context.series_labels();

        assert!(
            !labels
                .iter()
                .any(|(key, _)| key.as_ref() == "serial_number")
        );
    }

    #[test]
    fn test_series_labels_includes_available_power_shelf_metadata() {
        let power_shelf_id =
            PowerShelfId::from_str("ps100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg")
                .expect("valid power shelf id");
        let power_shelf_id_label = power_shelf_id.to_string();
        let context = EventContext {
            endpoint_key: "22:33:44:55:66:77".to_string(),
            addr: BmcAddr {
                ip: "10.0.2.1".parse().expect("valid ip"),
                port: Some(443),
                mac: Some(MacAddress::from_str("22:33:44:55:66:77").unwrap()),
            },
            collector_type: "sensor_collector",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::PowerShelf(PowerShelfData {
                id: Some(power_shelf_id),
                serial: Some("SN-PS-001".to_string()),
                nvlink_domain_uuid: None,
            })),
            rack_id: Some(RackId::new("RACK_3")),
        };

        let labels = context.series_labels();
        let label_value = |key: &str| {
            labels
                .iter()
                .find_map(|(label, value)| (label.as_ref() == key).then_some(value.as_str()))
        };

        assert_eq!(
            label_value("power_shelf_id"),
            Some(power_shelf_id_label.as_str())
        );
        assert_eq!(label_value("serial_number"), Some("SN-PS-001"));
        assert_eq!(label_value("rack_id"), Some("RACK_3"));

        let context_without_id = EventContext {
            metadata: Some(EndpointMetadata::PowerShelf(PowerShelfData {
                id: None,
                serial: Some("SN-PS-001".to_string()),
                nvlink_domain_uuid: None,
            })),
            ..context
        };
        let labels_without_id = context_without_id.series_labels();

        assert!(
            labels_without_id
                .iter()
                .all(|(label, _)| label.as_ref() != "power_shelf_id")
        );
    }

    #[test]
    fn prometheus_sink_normalizes_dynamic_label_names() {
        let metrics_manager =
            Arc::new(MetricsManager::new("test").expect("metrics manager should initialize"));

        let sink = PrometheusSink::new(metrics_manager.clone(), "test_sink")
            .expect("Prometheus sink should initialize");

        let context = EventContext {
            endpoint_key: "11:22:33:44:55:66".to_string(),
            addr: BmcAddr {
                ip: "10.0.1.1".parse().expect("test IP address should parse"),
                port: Some(443),
                mac: Some(
                    MacAddress::from_str("11:22:33:44:55:66")
                        .expect("test MAC address should parse"),
                ),
            },
            collector_type: "test_dynamic_labels",
            labels: [("site".to_string(), "test".to_string())].into(),
            metadata: None,
            rack_id: None,
        };

        sink.handle_event(
            &context,
            &CollectorEvent::Metric(Box::new(MetricSample {
                semantics: crate::sink::MetricSemantics::Gauge,
                key: "event:42".to_string(),
                name: "test_dynamic_labels".to_string(),
                metric_type: "on_change_row".to_string(),
                unit: "severity".to_string(),
                value: 1.0,
                labels: vec![
                    (Cow::Borrowed("type-id"), "link".to_string()),
                    (Cow::Borrowed("event-id"), "42".to_string()),
                    (
                        Cow::Borrowed("time-created"),
                        "2026-09-10T14:42:19Z".to_string(),
                    ),
                ],
                context: None,
            })),
        );

        let exposition = metrics_manager
            .export_telemetry()
            .expect("telemetry should export");

        assert!(exposition.contains("type_id=\"link\""));
        assert!(exposition.contains("event_id=\"42\""));
        assert!(exposition.contains("time_created=\"2026-09-10T14:42:19Z\""));
        assert!(!exposition.contains("type-id="));
        assert!(!exposition.contains("event-id="));
        assert!(!exposition.contains("time-created="));

        let collision_cases = [
            ("normalized dynamic labels", vec!["type-id", "type_id"]),
            (
                "duplicate valid dynamic labels",
                vec!["event_id", "event_id"],
            ),
            ("digit-prefixed normalization", vec!["9port", "_9port"]),
            ("empty-name normalization", vec!["", "_"]),
            ("normalized static label", vec!["endpoint-ip"]),
            ("valid static label", vec!["endpoint_ip"]),
            ("exact sample and context label", vec!["site"]),
        ];

        for (scenario, names) in collision_cases {
            let sample = CollectorEvent::Metric(Box::new(MetricSample {
                semantics: crate::sink::MetricSemantics::Gauge,
                key: scenario.to_string(),
                name: "test_dynamic_labels".to_string(),
                metric_type: "on_change_row".to_string(),
                unit: "severity".to_string(),
                value: 1.0,
                labels: names
                    .into_iter()
                    .map(|name| (Cow::Owned(name.to_string()), "collision".to_string()))
                    .collect(),
                context: None,
            }));

            assert!(
                sink.try_handle_event(&context, &sample).is_err(),
                "{scenario}"
            );
        }

        let exposition = metrics_manager
            .export_telemetry()
            .expect("telemetry should remain exportable");

        assert!(!exposition.contains("\"collision\""));
    }

    #[test]
    fn prometheus_label_name_normalization_cases() {
        let cases = [
            ("type-id", "type_id"),
            ("9port", "_9port"),
            ("", "_"),
            ("valid_name", "valid_name"),
        ];

        for (input, expected) in cases {
            assert_eq!(PrometheusSink::normalize_label_name(input.into()), expected);
        }
    }

    #[test]
    fn prometheus_prune_matches_labels_through_composite_sink() {
        let manager = Arc::new(MetricsManager::new("test").expect("metrics manager"));

        let prometheus =
            PrometheusSink::new(manager.clone(), "test_sink").expect("Prometheus sink");

        let sink = CompositeDataSink::new(vec![Arc::new(prometheus)], manager.clone());

        let assert_interfaces = |expected: &[&str]| {
            let exposition = manager.export_telemetry().expect("telemetry");
            for (name, kind) in [
                ("test_sink_nvue_gnmi_extended_reading_count", "gauge"),
                (
                    "test_sink_nvue_gnmi_extended_reading_count_total",
                    "counter",
                ),
            ] {
                assert!(
                    exposition.contains(&format!("# TYPE {name} {kind}\n")),
                    "{name}"
                );
                let mut interfaces = exposition
                    .lines()
                    .filter(|line| line.starts_with(&format!("{name}{{")))
                    .map(|line| {
                        line.split("interface_name=\"")
                            .nth(1)
                            .and_then(|suffix| suffix.split('"').next())
                            .expect("interface label")
                    })
                    .collect::<Vec<_>>();
                interfaces.sort_unstable();
                assert_eq!(interfaces, expected, "{name}");
            }
        };

        let context = EventContext {
            endpoint_key: "switch-1".to_string(),
            addr: BmcAddr {
                ip: "10.0.0.1".parse().expect("test IP"),
                port: None,
                mac: None,
            },
            collector_type: "nvue_gnmi_extended",
            labels: Default::default(),
            metadata: None,
            rack_id: None,
        };

        for (key, subscription, iface) in [
            ("a:old", "a", "old"),
            ("a:live", "a", "live"),
            ("a:live-shadow", "a", "live"),
            ("b:other", "b", "other"),
        ] {
            sink.handle_event(
                &context,
                &CollectorEvent::Metric(Box::new(MetricSample {
                    semantics: crate::sink::MetricSemantics::CumulativeCounter {
                        description: "Number of events reported by the interface",
                        start_time: None,
                    },
                    key: key.to_string(),
                    name: "nvue_gnmi_extended".to_string(),
                    metric_type: "reading".to_string(),
                    unit: "count".to_string(),
                    value: 1.0,
                    labels: vec![
                        (Cow::Borrowed("subscription"), subscription.to_string()),
                        (Cow::Borrowed("interface_name"), iface.to_string()),
                    ],
                    context: None,
                })),
            );
        }

        assert_interfaces(&["live", "live", "old", "other"]);

        sink.prune_metrics(
            &context,
            Some("reading"),
            &[
                (Cow::Borrowed("subscription"), "a".to_string()),
                (Cow::Borrowed("interface_name"), "old".to_string()),
            ],
            None,
            None,
        );

        assert_interfaces(&["live", "live", "other"]);

        sink.prune_metric_key(&context, "a:live", "reading", "count");

        assert_interfaces(&["live", "other"]);
    }

    fn component_health_context() -> EventContext {
        EventContext {
            endpoint_key: "42:9e:b1:bd:9d:dd".to_string(),
            addr: BmcAddr {
                ip: "10.0.0.1".parse().expect("valid IP"),
                port: Some(443),
                mac: Some(MacAddress::from_str("42:9e:b1:bd:9d:dd").expect("valid MAC")),
            },
            collector_type: "sensor_collector",
            labels: Default::default(),
            metadata: Some(EndpointMetadata::Machine(MachineData {
                machine_id: Some(
                    MachineId::from_str(
                        "fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0",
                    )
                    .expect("valid machine ID"),
                ),
                machine_serial: None,
                system_uuid: None.into(),
                slot_number: None,
                tray_index: None,
                nvlink_domain_uuid: None,
                driver_version: None,
            })),
            rack_id: Some(RackId::new("RACK_1")),
        }
    }

    fn component_health_report(classifications: Vec<Classification>) -> HealthReport {
        let alerts = (!classifications.is_empty())
            .then(|| HealthReportAlert {
                probe_id: Probe::Sensor,
                target: Some("temperature".to_string()),
                message: "sensor alert".to_string(),
                classifications,
                attribution: None,
            })
            .into_iter()
            .collect();

        HealthReport {
            source: ReportSource::BmcSensors,
            target: Some(HealthReportTarget::Machine),
            observed_at: Some(
                chrono::Utc
                    .with_ymd_and_hms(2026, 10, 4, 12, 0, 0)
                    .single()
                    .expect("valid observation time"),
            ),
            successes: vec![HealthReportSuccess {
                probe_id: Probe::Sensor,
                target: Some("temperature".to_string()),
                attribution: None,
            }],
            alerts,
        }
    }

    #[test]
    fn component_health_state_is_opt_in() {
        let manager = Arc::new(MetricsManager::new("test").expect("metrics manager"));
        let sink = PrometheusSink::new(manager.clone(), "test").expect("sink");

        sink.handle_event(
            &component_health_context(),
            &CollectorEvent::HealthReport(Arc::new(component_health_report(vec![]))),
        );

        assert!(
            !manager
                .export_metrics()
                .expect("metrics")
                .contains("test_component_health_state")
        );
    }

    #[test]
    fn component_health_state_exports_latest_report_and_removes_collector_series() {
        let manager = Arc::new(MetricsManager::new("test").expect("metrics manager"));
        let sink = PrometheusSink::new_with_component_health_state(manager.clone(), "test", true)
            .expect("sink");
        let context = component_health_context();

        sink.handle_event(
            &context,
            &CollectorEvent::HealthReport(Arc::new(component_health_report(vec![]))),
        );
        sink.handle_event(
            &context,
            &CollectorEvent::HealthReport(Arc::new(component_health_report(vec![
                Classification::SensorWarning,
                Classification::SensorCritical,
            ]))),
        );

        let exposition = manager.export_metrics().expect("metrics");
        assert!(exposition.contains("test_component_health_state{"));
        assert!(exposition.contains("component_type=\"compute_node\""));
        assert!(exposition.contains("rack_id=\"RACK_1\""));
        assert!(exposition.contains("report_source=\"bmc-sensors\""));
        assert!(exposition.lines().any(|line| {
            line.starts_with("test_component_health_state{") && line.ends_with(" 4")
        }));
        assert!(exposition.contains("test_component_health_observed_time_seconds{"));

        sink.handle_event(&context, &CollectorEvent::CollectorRemoved);
        assert!(
            !manager
                .export_metrics()
                .expect("metrics")
                .contains("test_component_health_state{")
        );
    }

    #[test]
    fn component_health_state_preserves_a_series_owned_by_another_stream() {
        let manager = Arc::new(MetricsManager::new("test").expect("metrics manager"));
        let sink = PrometheusSink::new_with_component_health_state(manager.clone(), "test", true)
            .expect("sink");
        let first = component_health_context();
        let mut second = first.clone();
        second.endpoint_key = "42:9e:b1:bd:9d:de".to_string();

        sink.handle_event(
            &first,
            &CollectorEvent::HealthReport(Arc::new(component_health_report(vec![
                Classification::SensorWarning,
            ]))),
        );

        let mut latest = component_health_report(vec![Classification::SensorCritical]);
        latest.observed_at = latest
            .observed_at
            .map(|observed_at| observed_at + chrono::Duration::seconds(1));
        sink.handle_event(&second, &CollectorEvent::HealthReport(Arc::new(latest)));

        sink.handle_event(&second, &CollectorEvent::CollectorRemoved);

        let exposition = manager.export_metrics().expect("metrics");
        assert!(exposition.lines().any(|line| {
            line.starts_with("test_component_health_state{") && line.ends_with(" 2")
        }));
        assert!(exposition.lines().any(|line| {
            line.starts_with("test_component_health_observed_time_seconds{")
                && line.ends_with(" 1791115200")
        }));
    }
}
