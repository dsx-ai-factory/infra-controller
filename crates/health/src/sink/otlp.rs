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

use std::num::NonZeroUsize;
use std::sync::Arc;

use carbide_instrument::Instrumentation;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Meter;
use prometheus::{Counter, CounterVec, Opts};

use super::dedup_queue::{DedupQueue, SaveOutcome};
use super::event_mapper::RedfishEventMapper;
use super::shutdown::{DeliveryCounts, SinkWorkers};
use super::{CollectorEvent, DataSink, EventContext, LogRecord, MetricSample, SharedMetric};
use crate::HealthError;
use crate::config::OtlpTargetConfig;
use crate::metrics::MetricsManager;
use crate::otlp::drain::OtlpDrainTask;
use crate::otlp::metrics_drain::OtlpMetricsDrainTask;
use crate::otlp::{
    ConfiguredOtlpTarget, OtlpQueueEntryDropped, OtlpRecordAccepted, OtlpRecordsExported,
    OtlpSignal,
};

pub(crate) type OtlpQueue = DedupQueue<String, (EventContext, CollectorEvent)>;
/// Queue backing arrays retain small entries after metric bursts drain.
pub(crate) type OtlpMetricsQueue = DedupQueue<Arc<OtlpMetricQueueKey>, QueuedMetric>;

/// A target owns its entry directly unless another target shares the observation.
/// Both variants keep payloads outside the queue's retained backing arrays.
pub(crate) enum QueuedMetric {
    Owned(Box<(EventContext, MetricSample)>),
    Shared(Arc<(EventContext, MetricSample)>),
    /// A withdrawn series, exported as a point with no recorded value.
    Retired(Box<(EventContext, MetricSample)>),
}

impl QueuedMetric {
    pub(crate) fn pair(&self) -> (&EventContext, &MetricSample) {
        match self {
            Self::Owned(pair) | Self::Retired(pair) => (&pair.0, &pair.1),
            Self::Shared(shared) => (&shared.0, &shared.1),
        }
    }

    /// Returns whether this entry withdraws its series instead of reporting a value.
    pub(crate) fn is_retired(&self) -> bool {
        matches!(self, Self::Retired(_))
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct OtlpMetricQueueKey {
    endpoint_key: String,
    collector_type: &'static str,
    sample_name: String,
    sample_key: String,
    metric_type: String,
    unit: String,
}

const SINK_TYPE: &str = "otlp_sink";

#[cfg(not(feature = "bench-hooks"))]
pub(crate) struct OtlpSink {
    instrumentation: Instrumentation,
    queue: Arc<OtlpQueue>,
    metrics_queue: Arc<OtlpMetricsQueue>,
    replaced_total: Counter,
    metrics_replaced_total: Counter,
    target: ConfiguredOtlpTarget,
    mapper: Arc<dyn RedfishEventMapper>,
    include_diagnostics: bool,
}

#[cfg(feature = "bench-hooks")]
pub struct OtlpSink {
    instrumentation: Instrumentation,
    queue: Arc<OtlpQueue>,
    metrics_queue: Arc<OtlpMetricsQueue>,
    replaced_total: Counter,
    metrics_replaced_total: Counter,
    target: ConfiguredOtlpTarget,
    mapper: Arc<dyn RedfishEventMapper>,
    include_diagnostics: bool,
}

/// Returns whether an event belongs in the logs drain.
pub(crate) fn is_otlp_log_relevant(event: &CollectorEvent) -> bool {
    !matches!(
        event,
        CollectorEvent::Metric(_)
            | CollectorEvent::MetricCollectionStart
            | CollectorEvent::MetricCollectionEnd
            | CollectorEvent::CollectorRemoved
            | CollectorEvent::ResourceStatusObservation(_)
    )
}

pub(super) fn metric_queue_key(
    context: &EventContext,
    sample: &MetricSample,
) -> OtlpMetricQueueKey {
    OtlpMetricQueueKey {
        endpoint_key: context.endpoint_key.clone(),
        collector_type: context.collector_type,
        sample_name: sample.name.clone(),
        sample_key: sample.key.clone(),
        metric_type: sample.metric_type.clone(),
        unit: sample.unit.clone(),
    }
}

impl OtlpSink {
    /// Creates one independently queued sink for each configured OTLP target.
    ///
    /// The returned order matches `configs`. Each sink starts separate log and
    /// metric drain tasks, registered with `sink_workers` per target for the
    /// shutdown flush. Queue metrics identify the configured endpoint.
    /// Retain both the meter and instrumentation providers until the sinks,
    /// drains, and metric scrapes finish.
    ///
    /// # Errors
    ///
    /// Returns an error if no Tokio runtime is active, or if Prometheus metrics
    /// cannot be created, registered, or initialized for a target.
    pub(crate) fn new_many(
        configs: &[OtlpTargetConfig],
        mapper: Arc<dyn RedfishEventMapper>,
        metrics_manager: &MetricsManager,
        prefix: &str,
        sink_workers: &mut SinkWorkers,
        meter: &Meter,
        instrumentation: &Instrumentation,
    ) -> Result<Vec<Self>, HealthError> {
        let handle = tokio::runtime::Handle::try_current().map_err(|e| {
            HealthError::GenericError(format!("otlp sink requires active tokio runtime: {e}"))
        })?;

        let replaced_total = CounterVec::new(
            Opts::new(
                format!("{prefix}_otlp_sink_replaced_total"),
                "total log events replaced in the otlp queue before drain could process them, labeled by target",
            ),
            &["target"],
        )?;

        metrics_manager
            .global_registry()
            .register(Box::new(replaced_total.clone()))?;

        let metrics_replaced_total = CounterVec::new(
            Opts::new(
                format!("{prefix}_otlp_sink_metrics_replaced_total"),
                "total metric samples replaced in the otlp queue before drain could process them, labeled by target",
            ),
            &["target"],
        )?;

        metrics_manager
            .global_registry()
            .register(Box::new(metrics_replaced_total.clone()))?;

        let mut sinks = Vec::with_capacity(configs.len());

        for config in configs {
            let capacity = NonZeroUsize::new(config.queue_capacity).ok_or_else(|| {
                HealthError::GenericError("otlp queue capacity must be greater than 0".to_string())
            })?;

            let queue: Arc<OtlpQueue> = Arc::new(DedupQueue::bounded(capacity));
            let metrics_queue: Arc<OtlpMetricsQueue> = Arc::new(DedupQueue::sharded(
                capacity,
                config.metric_queue_shard_count(),
            ));

            let target = ConfiguredOtlpTarget(config.endpoint.clone());

            for signal in [OtlpSignal::Logs, OtlpSignal::Metrics] {
                let initialized = instrumentation.initialize_counter_series(&OtlpRecordAccepted {
                    target: target.clone(),
                    signal,
                });

                debug_assert!(initialized, "OTLP ingress Event must be a counter");

                let initialized = instrumentation.initialize_counter_series(&OtlpRecordsExported {
                    target: target.clone(),
                    signal,
                });

                debug_assert!(initialized, "OTLP egress Event must be a counter");
            }

            let replaced_total =
                replaced_total.get_metric_with_label_values(&[&config.endpoint])?;

            let metrics_replaced_total =
                metrics_replaced_total.get_metric_with_label_values(&[&config.endpoint])?;

            let counts = DeliveryCounts::default();

            let drain = OtlpDrainTask::new(
                queue.clone(),
                config.clone(),
                sink_workers.flush_token(),
                counts.clone(),
                instrumentation.clone(),
            );

            let drain = handle.spawn(drain.run());

            // Each target and signal owns a drain so a slow collector cannot
            // block delivery to another target or signal.
            let metrics_drain = OtlpMetricsDrainTask::new(
                metrics_queue.clone(),
                config.clone(),
                prefix.to_string(),
                sink_workers.flush_token(),
                counts.clone(),
                instrumentation.clone(),
            );

            let metrics_drain = handle.spawn(metrics_drain.run());

            let (logs, metrics) = (queue.clone(), metrics_queue.clone());

            sink_workers.register(
                SINK_TYPE,
                Some(config.endpoint.clone()),
                move || logs.len() + metrics.len(),
                counts,
                vec![drain, metrics_drain],
            );

            sinks.push(Self {
                instrumentation: instrumentation.clone(),
                queue,
                metrics_queue,
                replaced_total,
                metrics_replaced_total,
                target,
                mapper: mapper.clone(),
                include_diagnostics: config.include_diagnostics,
            });
        }

        register_queue_depth_metric(meter, &sinks);

        Ok(sinks)
    }

    /// Records the observable result of one log or metric queue insertion.
    fn record_save_outcome(&self, outcome: SaveOutcome, signal: OtlpSignal) {
        self.instrumentation.emit(OtlpRecordAccepted {
            target: self.target.clone(),
            signal,
        });

        match outcome {
            SaveOutcome::Inserted => {}
            SaveOutcome::Replaced => match signal {
                OtlpSignal::Logs => self.replaced_total.inc(),
                OtlpSignal::Metrics => self.metrics_replaced_total.inc(),
            },
            SaveOutcome::DroppedOldest => self.instrumentation.emit(OtlpQueueEntryDropped {
                target: self.target.clone(),
                signal,
            }),
        }
    }

    /// Enqueues the emitted log record using the parent event identity.
    fn enqueue_log_event(&self, context: &EventContext, record: &LogRecord) {
        let record = record.emitted_log_record(self.include_diagnostics);

        let key = self
            .mapper
            .queue_key(&context.endpoint_key, &record.attributes);

        let event = CollectorEvent::Log(Box::new(record.into_owned()));

        let outcome = self.queue.save_latest(key, (context.clone(), event));
        self.record_save_outcome(outcome, OtlpSignal::Logs);
    }
}

#[cfg(feature = "bench-hooks")]
impl OtlpSink {
    pub fn new_for_bench(mapper: Arc<dyn RedfishEventMapper>) -> Self {
        Self::new_for_bench_with_diagnostics(mapper, false)
    }
}

#[cfg(any(test, feature = "bench-hooks"))]
impl OtlpSink {
    /// Builds a bench sink with diagnostic emission explicitly configured.
    fn new_for_bench_with_diagnostics(
        mapper: Arc<dyn RedfishEventMapper>,
        include_diagnostics: bool,
    ) -> Self {
        let capacity = match NonZeroUsize::new(OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY) {
            Some(capacity) => capacity,
            None => NonZeroUsize::MIN,
        };

        Self {
            instrumentation: carbide_instrument::Instrumentation::noop(),
            queue: Arc::new(DedupQueue::bounded(capacity)),
            metrics_queue: Arc::new(DedupQueue::sharded(
                capacity,
                OtlpTargetConfig::default_metric_queue_shards(capacity.get()),
            )),
            replaced_total: Counter::new("bench_replaced", "bench").unwrap(),
            metrics_replaced_total: Counter::new("bench_metrics_replaced", "bench").unwrap(),
            target: ConfiguredOtlpTarget("bench".to_string()),
            mapper,
            include_diagnostics,
        }
    }
}

#[cfg(feature = "bench-hooks")]
impl OtlpSink {
    pub fn pop_for_bench(&self) -> Option<(EventContext, CollectorEvent)> {
        self.queue.pop().map(|(_key, value)| value)
    }

    pub fn pop_metric_for_bench(&self) -> Option<(EventContext, MetricSample)> {
        self.metrics_queue.pop().map(|(_key, value)| match value {
            QueuedMetric::Owned(pair) | QueuedMetric::Retired(pair) => *pair,
            QueuedMetric::Shared(shared) => Arc::unwrap_or_clone(shared),
        })
    }
}

impl DataSink for OtlpSink {
    fn sink_type(&self) -> &'static str {
        SINK_TYPE
    }

    fn accepts_shared_metric(&self) -> bool {
        true
    }

    /// Queues a staleness marker under the series' own key, replacing any
    /// value still waiting to be exported. OTLP keeps no exported state, so
    /// the marker is how a downstream store learns the series has ended.
    fn retire_metric(&self, context: &EventContext, sample: &MetricSample) {
        let outcome = self.metrics_queue.save_latest(
            Arc::new(metric_queue_key(context, sample)),
            QueuedMetric::Retired(Box::new((context.clone(), sample.clone()))),
        );

        self.record_save_outcome(outcome, OtlpSignal::Metrics);
    }

    fn try_handle_shared_metric(
        &self,
        context: &EventContext,
        event: &CollectorEvent,
        shared: &Arc<(EventContext, MetricSample)>,
    ) -> Result<(), HealthError> {
        if !matches!(event, CollectorEvent::Metric(_)) {
            return self.try_handle_event(context, event);
        }

        let key = Arc::new(metric_queue_key(&shared.0, &shared.1));

        let outcome = self
            .metrics_queue
            .save_latest(key, QueuedMetric::Shared(Arc::clone(shared)));

        self.record_save_outcome(outcome, OtlpSignal::Metrics);

        Ok(())
    }

    fn try_handle_shared_metric_with_identity(
        &self,
        context: &EventContext,
        event: &CollectorEvent,
        shared: &SharedMetric,
    ) -> Result<(), HealthError> {
        if !matches!(event, CollectorEvent::Metric(_)) {
            return self.try_handle_event(context, event);
        }

        let outcome = self.metrics_queue.save_latest(
            Arc::clone(&shared.key),
            QueuedMetric::Shared(Arc::clone(&shared.payload)),
        );

        self.record_save_outcome(outcome, OtlpSignal::Metrics);

        Ok(())
    }

    fn try_handle_event(
        &self,
        context: &EventContext,
        event: &CollectorEvent,
    ) -> Result<(), HealthError> {
        if let CollectorEvent::Metric(sample) = event {
            let key = Arc::new(metric_queue_key(context, sample));

            let outcome = self.metrics_queue.save_latest(
                key,
                QueuedMetric::Owned(Box::new((context.clone(), (**sample).clone()))),
            );

            self.record_save_outcome(outcome, OtlpSignal::Metrics);

            return Ok(());
        }

        if !is_otlp_log_relevant(event) {
            return Ok(());
        }

        let (key, event) = match event {
            CollectorEvent::Log(record) => {
                self.enqueue_log_event(context, record);
                return Ok(());
            }
            CollectorEvent::HealthReport(report) => {
                let key = format!(
                    "{}|health_report|{}",
                    context.endpoint_key,
                    report.source.as_str()
                );

                (key, event.clone())
            }
            CollectorEvent::Firmware(info) => {
                let key = format!("{}|firmware|{}", context.endpoint_key, info.component);
                (key, event.clone())
            }
            CollectorEvent::ResourceStatus(info) => {
                let key = format!(
                    "{}|resource_status|{}",
                    context.endpoint_key,
                    info.resource_type.as_str()
                );
                (key, event.clone())
            }
            _ => return Ok(()),
        };

        let outcome = self.queue.save_latest(key, (context.clone(), event));
        self.record_save_outcome(outcome, OtlpSignal::Logs);

        Ok(())
    }
}

/// Registers queue-depth observations for every configured OTLP target.
///
/// The callback runs only when OpenTelemetry collects metrics. It reads an
/// atomic depth snapshot without locking or scanning either queue. Weak
/// references avoid extending a sink or queue lifetime solely for metrics.
fn register_queue_depth_metric(meter: &Meter, sinks: &[OtlpSink]) {
    let queues = sinks
        .iter()
        .map(|sink| {
            (
                sink.target.0.clone(),
                Arc::downgrade(&sink.queue),
                Arc::downgrade(&sink.metrics_queue),
            )
        })
        .collect::<Vec<_>>();

    meter
        .u64_observable_gauge("carbide_health_otlp_queue_depth")
        .with_description("Number of entries waiting in an OTLP queue, by target and signal.")
        .with_callback(move |observer| {
            for (target, logs, metrics) in &queues {
                if let Some(logs) = logs.upgrade() {
                    observer.observe(
                        logs.len() as u64,
                        &[
                            KeyValue::new("target", target.clone()),
                            KeyValue::new("signal", "logs"),
                        ],
                    );
                }

                if let Some(metrics) = metrics.upgrade() {
                    observer.observe(
                        metrics.len() as u64,
                        &[
                            KeyValue::new("target", target.clone()),
                            KeyValue::new("signal", "metrics"),
                        ],
                    );
                }
            }
        })
        .build();
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::str::FromStr;
    use std::time::{Duration, SystemTime};

    use carbide_instrument::testing::{MetricsCapture, capture_logs_async};
    use mac_address::MacAddress;
    use opentelemetry::metrics::MeterProvider as _;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::otlp::collector_logs::logs_service_server::{LogsService, LogsServiceServer};
    use crate::otlp::collector_logs::{
        ExportLogsPartialSuccess, ExportLogsServiceRequest, ExportLogsServiceResponse,
    };
    use crate::otlp::collector_metrics::metrics_service_server::{
        MetricsService, MetricsServiceServer,
    };
    use crate::otlp::collector_metrics::{
        ExportMetricsPartialSuccess, ExportMetricsServiceRequest, ExportMetricsServiceResponse,
    };
    use crate::otlp::convert::{build_metrics_export_request, build_queued_metrics_export_request};
    use crate::sink::event_mapper::OpenBmcEventMapper;
    use crate::sink::{
        CompositeDataSink, DiagnosticLogRecord, LogRecord, LogSeverity, MetricSample,
        MetricSemantics, RedfishResourceType, ResourceStatusInfo, ResourceStatusReport,
    };

    fn test_context() -> EventContext {
        EventContext {
            endpoint_key: "10.85.14.144".to_string(),
            addr: crate::endpoint::BmcAddr {
                ip: "10.85.14.144".parse().unwrap(),
                port: Some(443),
                mac: Some(MacAddress::from_str("aa:bb:cc:dd:ee:ff").unwrap()),
            },
            collector_type: "test",
            metadata: None,
            rack_id: None,
            labels: Default::default(),
        }
    }

    fn log_event(message_id: &str, message_args: &str) -> CollectorEvent {
        log_event_with_diagnostic_record(message_id, message_args, None)
    }

    /// Builds a log event with an optional diagnostic carrier.
    fn log_event_with_diagnostic_record(
        message_id: &str,
        message_args: &str,
        diagnostic_record: Option<DiagnosticLogRecord>,
    ) -> CollectorEvent {
        CollectorEvent::Log(Box::new(LogRecord {
            body: "test".to_string(),
            severity: LogSeverity::Info,
            attributes: vec![
                (Cow::Borrowed("message_id"), message_id.to_string()),
                (Cow::Borrowed("message_args"), message_args.to_string()),
            ],
            diagnostic_record,
        }))
    }

    /// Builds a diagnostic carrier with stable parent metadata.
    fn diagnostic_log_record(body: &str) -> DiagnosticLogRecord {
        DiagnosticLogRecord {
            body: body.to_string(),
            attributes: vec![(
                Cow::Borrowed("redfish.parent.log_entry_id"),
                "42".to_string(),
            )],
        }
    }

    fn decoded_protobuf_event(test_value: &str) -> CollectorEvent {
        CollectorEvent::Log(Box::new(LogRecord {
            body: "Extended protobuf notification received".to_string(),
            severity: LogSeverity::Info,
            attributes: vec![
                (
                    Cow::Borrowed("notification"),
                    "extended_notification".to_string(),
                ),
                (
                    Cow::Borrowed("message_id"),
                    "Example.1.0.ExtendedNotification".to_string(),
                ),
                (
                    Cow::Borrowed("message_args"),
                    r#"["extended_notification"]"#.to_string(),
                ),
                (
                    Cow::Borrowed(LogRecord::DECODED_PROTOBUF_PAYLOAD_ATTRIBUTE),
                    serde_json::json!({ "testField": test_value }).to_string(),
                ),
                (
                    Cow::Borrowed("protobuf.message_type"),
                    "example.Notification".to_string(),
                ),
            ],
            diagnostic_record: None,
        }))
    }

    fn metric_event() -> CollectorEvent {
        metric_event_with("k", "gauge", "celsius")
    }

    fn metric_event_with(key: &str, metric_type: &str, unit: &str) -> CollectorEvent {
        metric_event_with_name("temp", key, metric_type, unit)
    }

    fn metric_event_with_name(
        name: &str,
        key: &str,
        metric_type: &str,
        unit: &str,
    ) -> CollectorEvent {
        CollectorEvent::Metric(Box::new(MetricSample {
            semantics: crate::sink::MetricSemantics::Gauge,
            key: key.to_string(),
            name: name.to_string(),
            metric_type: metric_type.to_string(),
            unit: unit.to_string(),
            value: 42.0,
            labels: vec![(Cow::Borrowed("sensor"), "temp1".to_string())],
            context: None,
        }))
    }

    fn test_sink() -> OtlpSink {
        OtlpSink::new_for_bench_with_diagnostics(Arc::new(OpenBmcEventMapper), false)
    }

    fn bounded_test_sink(capacity: usize) -> OtlpSink {
        let mut sink = test_sink();
        let capacity = NonZeroUsize::new(capacity).expect("test capacity must be nonzero");

        sink.queue = Arc::new(DedupQueue::bounded(capacity));
        sink.metrics_queue = Arc::new(DedupQueue::bounded(capacity));
        sink.target = ConfiguredOtlpTarget("http://bounded.example:4317".to_string());

        sink
    }

    #[test]
    fn is_otlp_log_relevant_excludes_metric_events() {
        assert!(!is_otlp_log_relevant(&metric_event()));
        assert!(!is_otlp_log_relevant(
            &CollectorEvent::MetricCollectionStart
        ));
        assert!(!is_otlp_log_relevant(&CollectorEvent::MetricCollectionEnd));
    }

    #[test]
    fn is_otlp_log_relevant_includes_log_events() {
        assert!(is_otlp_log_relevant(&log_event("OpenBMC.0.1.Test", "[]")));
    }

    #[test]
    fn metric_events_go_to_metrics_queue_not_logs_queue() {
        let sink = test_sink();
        let ctx = test_context();
        sink.handle_event(&ctx, &metric_event());
        assert!(sink.queue.pop().is_none(), "logs queue should be empty");
        assert!(
            sink.metrics_queue.pop().is_some(),
            "metrics queue should have the sample"
        );
    }

    #[test]
    fn metric_collection_sentinels_are_no_op() {
        let sink = test_sink();
        let ctx = test_context();
        sink.handle_event(&ctx, &CollectorEvent::MetricCollectionStart);
        sink.handle_event(&ctx, &CollectorEvent::MetricCollectionEnd);
        assert!(sink.queue.pop().is_none());
        assert!(sink.metrics_queue.pop().is_none());
    }

    #[test]
    fn counter_replacement_keeps_the_latest_value_and_epoch() {
        let sink = test_sink();
        let ctx = test_context();
        for (value, start_nanos) in [(42.0, 1), (3.0, 2)] {
            let CollectorEvent::Metric(mut sample) = metric_event_with_name(
                "hw_metric",
                "memory1/errors",
                "lifetime_correctable_ecc_errors",
                "count",
            ) else {
                panic!("fixture must contain a metric");
            };
            sample.value = value;
            sample.semantics = MetricSemantics::CumulativeCounter {
                description: "Number of correctable ECC errors over the memory lifetime",
                start_time: Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(start_nanos)),
            };
            sink.handle_event(&ctx, &CollectorEvent::Metric(sample));
        }

        let (_, latest) = sink
            .metrics_queue
            .pop()
            .expect("latest counter observation");
        assert!(sink.metrics_queue.pop().is_none(), "one entry per key");
        assert_eq!(sink.metrics_replaced_total.get() as u64, 1);
        assert_eq!(latest.pair().1.value, 3.0);
        assert_eq!(
            latest.pair().1.semantics,
            MetricSemantics::CumulativeCounter {
                description: "Number of correctable ECC errors over the memory lifetime",
                start_time: Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(2)),
            },
        );
    }

    #[test]
    fn retired_metric_replaces_a_pending_value_with_a_staleness_marker() {
        use crate::otlp::metrics::{DataPointFlags, metric};

        let sink = test_sink();
        let ctx = test_context();
        let CollectorEvent::Metric(sample) = metric_event() else {
            panic!("fixture must contain a metric");
        };
        sink.handle_event(&ctx, &CollectorEvent::Metric(sample.clone()));
        sink.retire_metric(&ctx, &sample);

        let (_, retired) = sink.metrics_queue.pop().expect("retired series");
        assert!(sink.metrics_queue.pop().is_none(), "one entry per key");
        assert!(retired.is_retired());

        let request = build_queued_metrics_export_request(&[retired], 123, "health");
        let metric = &request.resource_metrics[0].scope_metrics[0].metrics[0];
        assert_eq!(metric.name, "health_temp_gauge_celsius");
        let Some(metric::Data::Gauge(gauge)) = &metric.data else {
            panic!("retired gauge should export as a gauge");
        };
        let [point] = gauge.data_points.as_slice() else {
            panic!("one staleness marker");
        };
        assert_eq!(point.flags, DataPointFlags::NoRecordedValueMask as u32);
        assert_eq!(point.value, None);
        assert!(
            point
                .attributes
                .iter()
                .any(|attribute| attribute.key == "sensor"),
            "the marker carries the series labels",
        );
    }

    #[test]
    fn metric_events_with_same_sample_key_but_different_type_are_separate_entries() {
        let sink = test_sink();
        let ctx = test_context();
        sink.handle_event(&ctx, &metric_event_with("k", "voltage", "volts"));
        sink.handle_event(&ctx, &metric_event_with("k", "current", "volts"));

        let mut count = 0;
        while sink.metrics_queue.pop().is_some() {
            count += 1;
        }

        assert_eq!(count, 2, "metric type is part of metric identity");
        assert_eq!(sink.metrics_replaced_total.get() as u64, 0);
    }

    #[test]
    fn metric_events_with_same_sample_key_but_different_unit_are_separate_entries() {
        let sink = test_sink();
        let ctx = test_context();
        sink.handle_event(&ctx, &metric_event_with("k", "temperature", "celsius"));
        sink.handle_event(&ctx, &metric_event_with("k", "temperature", "fahrenheit"));

        let mut count = 0;
        while sink.metrics_queue.pop().is_some() {
            count += 1;
        }

        assert_eq!(count, 2, "unit is part of metric identity");
        assert_eq!(sink.metrics_replaced_total.get() as u64, 0);
    }

    #[test]
    fn metric_events_with_same_sample_identity_but_different_collector_are_separate_entries() {
        let sink = test_sink();
        let rest_ctx = EventContext {
            collector_type: "nvue_rest",
            ..test_context()
        };
        let gnmi_ctx = EventContext {
            collector_type: "nvue_gnmi",
            ..test_context()
        };
        sink.handle_event(&rest_ctx, &metric_event());
        sink.handle_event(&gnmi_ctx, &metric_event());

        let mut count = 0;
        while sink.metrics_queue.pop().is_some() {
            count += 1;
        }

        assert_eq!(count, 2, "collector type is part of metric identity");
        assert_eq!(sink.metrics_replaced_total.get() as u64, 0);
    }

    #[test]
    fn metric_events_with_same_key_type_and_unit_but_different_name_are_separate_entries() {
        let sink = test_sink();
        let ctx = test_context();
        sink.handle_event(
            &ctx,
            &metric_event_with_name("nvue_rest", "k", "status", "state"),
        );
        sink.handle_event(
            &ctx,
            &metric_event_with_name("nvue_gnmi", "k", "status", "state"),
        );

        let mut count = 0;
        while sink.metrics_queue.pop().is_some() {
            count += 1;
        }

        assert_eq!(count, 2, "metric name is part of metric identity");
        assert_eq!(sink.metrics_replaced_total.get() as u64, 0);
    }

    #[test]
    fn log_events_are_queued() {
        let sink = test_sink();
        let ctx = test_context();
        sink.handle_event(&ctx, &log_event("OpenBMC.0.1.Test", r#"["sensor1"]"#));
        assert!(sink.queue.pop().is_some());
    }

    #[test]
    fn resource_status_types_queue_separately_and_reports_keep_the_latest() {
        let sink = test_sink();
        let context = test_context();
        for resource_type in [RedfishResourceType::System, RedfishResourceType::Chassis] {
            sink.handle_event(
                &context,
                &CollectorEvent::ResourceStatus(Box::new(ResourceStatusReport {
                    resource_type,
                    resources: Vec::new(),
                })),
            );
        }
        assert_eq!(sink.queue.len(), 2);

        let sink = test_sink();
        for id in ["first", "second"] {
            sink.handle_event(
                &context,
                &CollectorEvent::ResourceStatus(Box::new(ResourceStatusReport {
                    resource_type: RedfishResourceType::Firmware,
                    resources: vec![ResourceStatusInfo {
                        id: id.to_string(),
                        name: id.to_string(),
                        status: None,
                    }],
                })),
            );
        }

        assert_eq!(sink.queue.len(), 1);
        let (_, (_, event)) = sink.queue.pop().expect("latest resource-status report");
        let CollectorEvent::ResourceStatus(report) = event else {
            panic!("resource-status queue entry");
        };
        assert_eq!(report.resources[0].id, "second");
    }

    #[test]
    fn ordinary_log_occurrences_queue_separately_and_replays_replace() {
        let occurrence = |entry_id: &str| {
            let CollectorEvent::Log(mut record) = log_event(
                "ResourceEvent.1.0.ResourceErrorsDetected",
                r#"["resource-1","detail"]"#,
            ) else {
                unreachable!("log_event always returns a log event");
            };

            record
                .attributes
                .push((Cow::Borrowed("service_id"), "EventLog".to_string()));

            record
                .attributes
                .push((Cow::Borrowed("entry_id"), entry_id.to_string()));

            CollectorEvent::Log(record)
        };

        let first = occurrence("41");
        let second = occurrence("42");
        let sink = test_sink();
        let context = test_context();

        sink.handle_event(&context, &first);
        sink.handle_event(&context, &second);

        assert_eq!(sink.queue.len(), 2);
        assert_eq!(sink.replaced_total.get() as u64, 0);

        sink.handle_event(&context, &second);

        assert_eq!(sink.queue.len(), 2);
        assert_eq!(sink.replaced_total.get() as u64, 1);
    }

    #[test]
    fn bounded_signal_queues_drop_oldest_and_report_depth() {
        let metrics_setup =
            metrics_endpoint::new_metrics_setup("health-otlp-test", "carbide", false)
                .expect("test metric provider should initialize");
        let metrics = MetricsCapture::for_registry(&metrics_setup.registry);
        let sink = OtlpSink {
            instrumentation: metrics_setup.instrumentation.clone(),
            ..bounded_test_sink(1)
        };
        let context = test_context();

        register_queue_depth_metric(&metrics_setup.meter, std::slice::from_ref(&sink));

        sink.handle_event(&context, &log_event("OpenBMC.0.1.First", "[]"));
        sink.handle_event(&context, &log_event("OpenBMC.0.1.Second", "[]"));
        sink.handle_event(&context, &log_event("OpenBMC.0.1.Second", "[]"));
        sink.handle_event(&context, &CollectorEvent::MetricCollectionEnd);

        sink.handle_event(
            &context,
            &metric_event_with_name("first", "a", "gauge", "state"),
        );

        sink.handle_event(
            &context,
            &metric_event_with_name("second", "b", "gauge", "state"),
        );

        sink.handle_event(
            &context,
            &metric_event_with_name("second", "b", "gauge", "state"),
        );

        let target = "http://bounded.example:4317";

        for signal in ["logs", "metrics"] {
            assert_eq!(
                metrics.counter_delta(
                    "carbide_health_otlp_ingress_records_total",
                    &[("target", target), ("signal", signal)],
                ),
                3.0,
                "{signal} ingress counts insertion, eviction and replacement",
            );

            assert_eq!(
                metrics.counter_delta(
                    "carbide_health_otlp_queue_dropped_total",
                    &[("target", target), ("signal", signal)],
                ),
                1.0,
                "{signal} queue should report one eviction",
            );

            assert_eq!(
                metrics.gauge_value(
                    "carbide_health_otlp_queue_depth",
                    &[("target", target), ("signal", signal)],
                ),
                1.0,
                "{signal} queue should remain at capacity",
            );
        }

        assert_eq!(sink.queue.len(), 1);
        assert_eq!(sink.metrics_queue.len(), 1);
    }

    /// Identical target labels in separate service instances must describe
    /// only that instance's queues, including empty queues.
    #[tokio::test]
    async fn new_many_keeps_queue_depth_isolated_by_meter() {
        const METRIC: &str = "carbide_health_otlp_queue_depth";
        const TARGET: &str = "http://shared.example:4317";

        let setups = ["otlp-queue-first", "otlp-queue-second"].map(|name| {
            metrics_endpoint::new_metrics_setup(name, "carbide", false)
                .expect("test metric provider should initialize")
        });
        let captures = setups
            .each_ref()
            .map(|setup| MetricsCapture::for_registry(&setup.registry));
        let configs = [OtlpTargetConfig {
            endpoint: TARGET.to_string(),
            batch_size: 512,
            queue_capacity: 4,
            max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
            max_concurrent_exports: OtlpTargetConfig::DEFAULT_MAX_CONCURRENT_EXPORTS,
            metric_queue_shards: None,
            flush_interval: Duration::from_secs(3600),
            include_diagnostics: false,
            include_alert_details: false,
            tls: None,
        }];
        let sinks = setups.each_ref().map(|setup| {
            let manager =
                MetricsManager::new("queue_depth_test").expect("metrics manager should initialize");
            OtlpSink::new_many(
                &configs,
                Arc::new(OpenBmcEventMapper),
                &manager,
                "queue_depth_test",
                &mut SinkWorkers::default(),
                &setup.meter,
                &setup.instrumentation,
            )
            .expect("OTLP sinks should initialize")
        });
        let context = test_context();

        // Do not yield: the current-thread runtime keeps the drains idle
        // while this test fills and scrapes their queues.
        for instance in &sinks {
            instance[0].handle_event(&context, &log_event("OpenBMC.0.1.First", "[]"));
        }
        sinks[1][0].handle_event(&context, &log_event("OpenBMC.0.1.Second", "[]"));
        sinks[1][0].handle_event(&context, &metric_event());

        for (capture, logs, metrics) in [(&captures[0], 1.0, 0.0), (&captures[1], 2.0, 1.0)] {
            let exposition = capture.render();
            assert_eq!(
                exposition
                    .lines()
                    .filter(|line| line.starts_with(&format!("{METRIC}{{")))
                    .count(),
                2,
                "both signal series must be exported, including zero depth",
            );
            for (signal, expected) in [("logs", logs), ("metrics", metrics)] {
                assert_eq!(
                    capture.gauge_value(METRIC, &[("target", TARGET), ("signal", signal)]),
                    expected,
                    "{signal} depth must come from this instance's queues",
                );
            }
        }

        assert!(sinks[0][0].queue.pop().is_some());
        for (capture, expected) in [(&captures[0], 0.0), (&captures[1], 2.0)] {
            assert_eq!(
                capture.gauge_value(METRIC, &[("target", TARGET), ("signal", "logs")]),
                expected,
                "draining one instance must not change another instance's depth",
            );
        }
    }

    /// With the default shard count these samples would leave the queue in an
    /// order unrelated to their arrival.
    #[tokio::test]
    async fn new_many_holds_the_metric_queue_in_the_configured_number_of_shards() {
        let setup = metrics_endpoint::new_metrics_setup("otlp-queue-shards", "carbide", false)
            .expect("test metric provider should initialize");
        let manager =
            MetricsManager::new("queue_shards_test").expect("metrics manager should initialize");
        let sinks = OtlpSink::new_many(
            &[OtlpTargetConfig {
                endpoint: "http://shards.example:4317".to_string(),
                batch_size: 512,
                queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                max_concurrent_exports: OtlpTargetConfig::DEFAULT_MAX_CONCURRENT_EXPORTS,
                metric_queue_shards: Some(NonZeroUsize::MIN),
                flush_interval: Duration::from_secs(3600),
                include_diagnostics: false,
                include_alert_details: false,
                tls: None,
            }],
            Arc::new(OpenBmcEventMapper),
            &manager,
            "queue_shards_test",
            &mut SinkWorkers::default(),
            &setup.meter,
            &setup.instrumentation,
        )
        .expect("OTLP sinks should initialize");
        let context = test_context();
        let keys: Vec<_> = (0..64).map(|index| format!("sensor-{index}")).collect();

        // Do not yield: the current-thread runtime keeps the drain idle while
        // this test fills and empties its queue.
        for key in &keys {
            sinks[0].handle_event(&context, &metric_event_with(key, "temperature", "celsius"));
        }

        let queued: Vec<_> = std::iter::from_fn(|| sinks[0].metrics_queue.pop())
            .map(|(_, queued)| queued.pair().1.key.clone())
            .collect();
        assert_eq!(queued, keys);
    }

    #[test]
    fn composite_fans_log_event_to_each_otlp_target_queue() {
        let first = Arc::new(test_sink());
        let second = Arc::new(test_sink());
        let sinks: Vec<Arc<dyn DataSink>> = vec![first.clone(), second.clone()];

        let metrics_manager = Arc::new(
            MetricsManager::new("otlp_multi_target_test")
                .expect("metrics manager should initialize"),
        );

        let composite = CompositeDataSink::new(sinks, metrics_manager);
        let context = test_context();
        let event = log_event("OpenBMC.0.1.Test", r#"["sensor1"]"#);

        composite.handle_event(&context, &event);

        assert!(first.queue.pop().is_some());
        assert!(second.queue.pop().is_some());
    }

    #[test]
    fn composite_shares_metric_payload_and_preserves_grouped_export() {
        let first = Arc::new(test_sink());
        let second = Arc::new(test_sink());
        let sinks: Vec<Arc<dyn DataSink>> = vec![first.clone(), second.clone()];
        let metrics_manager = Arc::new(MetricsManager::new("otlp_shared_payload_test").unwrap());
        let composite = CompositeDataSink::new(sinks, metrics_manager);
        let context = test_context();

        let events = [
            metric_event_with("a", "temperature", "celsius"),
            metric_event_with("b", "temperature", "celsius"),
        ];

        let mut samples = Vec::new();
        let mut queued = Vec::new();

        for event in events {
            composite.handle_event(&context, &event);

            let (first_key, QueuedMetric::Shared(first_value)) = first.metrics_queue.pop().unwrap()
            else {
                panic!("first target must retain a shared metric");
            };

            let (second_key, QueuedMetric::Shared(second_value)) =
                second.metrics_queue.pop().unwrap()
            else {
                panic!("second target must retain a shared metric");
            };

            assert!(Arc::ptr_eq(&first_value, &second_value));
            assert!(Arc::ptr_eq(&first_key, &second_key));

            let CollectorEvent::Metric(sample) = event else {
                panic!("fixture must contain a metric");
            };

            samples.push((context.clone(), *sample));
            queued.push(QueuedMetric::Shared(first_value));
        }

        let expected = build_metrics_export_request(&samples, 123, "health");
        let actual = build_queued_metrics_export_request(&queued, 123, "health");

        assert_eq!(actual, expected);

        let metrics = &actual.resource_metrics[0].scope_metrics[0].metrics;

        assert_eq!(metrics.len(), 1);

        let Some(crate::otlp::metrics::metric::Data::Gauge(gauge)) = &metrics[0].data else {
            panic!("grouped metric must be a gauge");
        };

        assert_eq!(gauge.data_points.len(), 2);
    }

    #[test]
    fn composite_excludes_gnmi_event_rows_only_from_prometheus() {
        let otlp = Arc::new(test_sink());
        let second_otlp = Arc::new(test_sink());
        let metrics = Arc::new(MetricsManager::new("test").unwrap());

        let prometheus =
            Arc::new(crate::sink::PrometheusSink::new(metrics.clone(), "custom").unwrap());

        let sinks: Vec<Arc<dyn DataSink>> = vec![prometheus, otlp.clone(), second_otlp.clone()];
        let composite = CompositeDataSink::new(sinks, metrics.clone());

        let context = EventContext {
            collector_type: "nvue_gnmi_events",
            ..test_context()
        };

        let mut samples = Vec::new();

        for (id, created, name, metric_type, unit, is_event_record) in [
            (
                "42",
                "2026-10-16T10:19:00Z",
                "nvue_gnmi_events",
                "on_change_row",
                "severity",
                false,
            ),
            (
                "43",
                "2026-10-16T10:20:00Z",
                "nvue_gnmi_extended",
                "custom_event",
                "info",
                true,
            ),
        ] {
            let sample = MetricSample {
                semantics: crate::sink::MetricSemantics::Gauge,
                key: format!("nvue_gnmi_events:{id}"),
                name: name.into(),
                metric_type: metric_type.into(),
                unit: unit.into(),
                value: 4.0,
                labels: vec![
                    ("instance_id".into(), id.into()),
                    ("event-id".into(), id.into()),
                    ("time-created".into(), created.into()),
                    ("severity".into(), "critical".into()),
                    ("text".into(), "link down".into()),
                ],
                context: None,
            };

            composite
                .try_handle_classified_event(
                    &context,
                    &CollectorEvent::Metric(Box::new(sample.clone())),
                    is_event_record,
                )
                .unwrap();

            samples.push((context.clone(), sample));
        }

        let hardware_context = test_context();
        let hardware_event = metric_event();

        composite
            .try_handle_event(&hardware_context, &hardware_event)
            .unwrap();

        let CollectorEvent::Metric(hardware_sample) = hardware_event else {
            panic!("fixture must contain a metric");
        };

        samples.push((hardware_context, *hardware_sample));

        let exposition = metrics.export_telemetry().unwrap();

        assert!(!exposition.contains("nvue_gnmi_events"), "{exposition}");
        assert!(!exposition.contains("nvue_gnmi_extended"), "{exposition}");

        assert!(
            exposition.contains("custom_temp_gauge_celsius"),
            "{exposition}"
        );

        // The metric queue does not order distinct identities.
        let in_emitted_order = |queue: &OtlpMetricsQueue| {
            let mut queued =
                std::iter::from_fn(|| queue.pop().map(|(_, sample)| sample)).collect::<Vec<_>>();
            queued.sort_by_key(|queued| {
                samples
                    .iter()
                    .position(|(_, sample)| sample.key == queued.pair().1.key)
            });
            queued
        };
        let queued = in_emitted_order(&otlp.metrics_queue);

        let expected = build_metrics_export_request(&samples, 123, "health");
        let actual = build_queued_metrics_export_request(&queued, 123, "health");

        assert_eq!(queued.len(), 3);

        let second_queued = in_emitted_order(&second_otlp.metrics_queue);

        assert_eq!(second_queued.len(), 3);
        let second_export = build_queued_metrics_export_request(&second_queued, 123, "health");

        for resource in &expected.resource_metrics {
            assert!(second_export.resource_metrics.contains(resource));
        }

        assert_eq!(
            actual.resource_metrics.len(),
            expected.resource_metrics.len()
        );

        for resource in expected.resource_metrics {
            assert!(actual.resource_metrics.contains(&resource));
        }
    }

    #[test]
    fn shared_metric_targets_replace_and_evict_independently() {
        let mut first = bounded_test_sink(1);
        first.target = ConfiguredOtlpTarget("http://independent-first.example:4317".into());
        let mut second = bounded_test_sink(2);
        second.target = ConfiguredOtlpTarget("http://independent-second.example:4317".into());
        let first = Arc::new(first);
        let second = Arc::new(second);
        let sinks: Vec<Arc<dyn DataSink>> = vec![first.clone(), second.clone()];

        let metrics_manager =
            Arc::new(MetricsManager::new("otlp_independent_queues_test").unwrap());

        let composite = CompositeDataSink::new(sinks, metrics_manager);
        let context = test_context();
        let mut refreshed_context = test_context();

        refreshed_context.labels.insert("rack".into(), "new".into());

        let initial = metric_event_with("a", "temperature", "celsius");
        let mut replacement = metric_event_with("a", "temperature", "celsius");

        let CollectorEvent::Metric(sample) = &mut replacement else {
            panic!("fixture must contain a metric");
        };

        sample.value = 7.0;
        sample.labels[0].1 = "updated".into();
        let other = metric_event_with("b", "temperature", "celsius");

        composite.handle_event(&context, &initial);
        composite.handle_event(&refreshed_context, &replacement);
        composite.handle_event(&context, &other);

        assert_eq!(first.metrics_replaced_total.get() as u64, 1);
        assert_eq!(second.metrics_replaced_total.get() as u64, 1);

        let (_, first_value) = first.metrics_queue.pop().unwrap();
        let (_, second_replacement) = second.metrics_queue.pop().unwrap();
        let (_, second_other) = second.metrics_queue.pop().unwrap();

        assert_eq!(first_value.pair().1.key, "b");
        assert_eq!(second_replacement.pair().1.key, "a");
        assert_eq!(second_replacement.pair().1.value, 7.0);
        assert_eq!(second_replacement.pair().1.labels[0].1, "updated");

        assert_eq!(
            second_replacement.pair().0.labels.get("rack").unwrap(),
            "new"
        );

        assert_eq!(second_other.pair().1.key, "b");
        assert!(first.metrics_queue.pop().is_none());
        assert!(second.metrics_queue.pop().is_none());
    }

    #[test]
    fn shared_metric_identity_preserves_existing_hook_and_releases_replaced_payloads() {
        struct SharedHookSink {
            payload: std::sync::Mutex<Option<std::sync::Weak<(EventContext, MetricSample)>>>,
        }

        impl DataSink for SharedHookSink {
            fn sink_type(&self) -> &'static str {
                "shared_hook_sink"
            }

            fn accepts_shared_metric(&self) -> bool {
                true
            }

            fn try_handle_event(
                &self,
                _context: &EventContext,
                _event: &CollectorEvent,
            ) -> Result<(), HealthError> {
                panic!("shared fanout must call the existing shared hook");
            }

            fn try_handle_shared_metric(
                &self,
                _context: &EventContext,
                _event: &CollectorEvent,
                shared: &Arc<(EventContext, MetricSample)>,
            ) -> Result<(), HealthError> {
                *self.payload.lock().unwrap() = Some(Arc::downgrade(shared));
                Ok(())
            }
        }

        let first = Arc::new(test_sink());
        let second = Arc::new(test_sink());

        let hook = Arc::new(SharedHookSink {
            payload: Default::default(),
        });

        let metrics_manager = Arc::new(MetricsManager::new("otlp_identity_lifetime_test").unwrap());

        let composite = CompositeDataSink::new(
            vec![first.clone(), second.clone(), hook.clone()],
            metrics_manager,
        );

        let context = test_context();
        let event = metric_event();

        composite.handle_event(&context, &event);

        let initial = hook.payload.lock().unwrap().take().unwrap();

        assert!(initial.upgrade().is_some());

        composite.handle_event(&context, &event);

        assert!(initial.upgrade().is_none());

        let replacement = hook.payload.lock().unwrap().take().unwrap();
        let (_, first_value) = first.metrics_queue.pop().unwrap();
        let (_, second_value) = second.metrics_queue.pop().unwrap();

        let QueuedMetric::Shared(first_value) = first_value else {
            panic!("first target must retain a shared metric");
        };

        let QueuedMetric::Shared(second_value) = second_value else {
            panic!("second target must retain a shared metric");
        };

        assert!(std::sync::Weak::ptr_eq(
            &replacement,
            &Arc::downgrade(&first_value)
        ));

        assert!(Arc::ptr_eq(&first_value, &second_value));
        assert_eq!(first.metrics_replaced_total.get() as u64, 1);
        assert_eq!(second.metrics_replaced_total.get() as u64, 1);
    }

    #[test]
    fn shared_metric_identity_preserves_nonmetric_dispatch() {
        let sink = test_sink();
        let context = test_context();

        let CollectorEvent::Metric(sample) = metric_event() else {
            panic!("fixture must contain a metric");
        };

        let shared = SharedMetric {
            key: Arc::new(metric_queue_key(&context, &sample)),
            payload: Arc::new((context.clone(), *sample)),
        };

        let event = log_event("OpenBMC.0.1.Test", r#"["sensor1"]"#);

        sink.try_handle_shared_metric_with_identity(&context, &event, &shared)
            .unwrap();

        assert!(sink.metrics_queue.pop().is_none());
        assert!(sink.queue.pop().is_some());
    }

    #[test]
    fn composite_single_otlp_target_retains_owned_metric() {
        let sink = Arc::new(test_sink());
        let sinks: Vec<Arc<dyn DataSink>> = vec![sink.clone()];
        let metrics_manager = Arc::new(MetricsManager::new("otlp_owned_payload_test").unwrap());
        let composite = CompositeDataSink::new(sinks, metrics_manager);

        composite.handle_event(&test_context(), &metric_event());

        assert!(matches!(
            sink.metrics_queue.pop(),
            Some((_, QueuedMetric::Owned(_)))
        ));
    }

    #[tokio::test]
    async fn new_many_labels_replacement_counters_by_target() {
        let metrics_setup =
            metrics_endpoint::new_metrics_setup("health-otlp-test", "carbide", false)
                .expect("test metric provider should initialize");
        let capture = MetricsCapture::for_registry(&metrics_setup.registry);

        let configs = vec![
            OtlpTargetConfig {
                endpoint: "http://first.example:4317".to_string(),
                batch_size: 512,
                queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                max_concurrent_exports: OtlpTargetConfig::DEFAULT_MAX_CONCURRENT_EXPORTS,
                metric_queue_shards: None,
                flush_interval: std::time::Duration::from_secs(2),
                include_diagnostics: false,
                include_alert_details: false,
                tls: None,
            },
            OtlpTargetConfig {
                endpoint: "http://second.example:4317".to_string(),
                batch_size: 512,
                queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                max_concurrent_exports: OtlpTargetConfig::DEFAULT_MAX_CONCURRENT_EXPORTS,
                metric_queue_shards: None,
                flush_interval: std::time::Duration::from_secs(2),
                include_diagnostics: false,
                include_alert_details: false,
                tls: None,
            },
        ];

        let metrics_manager = MetricsManager::new("otlp_replacement_manager")
            .expect("metrics manager should initialize");

        let sinks = OtlpSink::new_many(
            &configs,
            Arc::new(OpenBmcEventMapper),
            &metrics_manager,
            "otlp_replacement_test",
            &mut SinkWorkers::default(),
            &metrics_setup.meter,
            &metrics_setup.instrumentation,
        )
        .expect("OTLP sinks should initialize");

        let exposition = capture.render();

        for (name, help) in [
            (
                "carbide_health_otlp_ingress_records_total",
                "Number of log records or metric samples accepted into OTLP queues, including replacements and insertions that evict an older entry, by target and signal.",
            ),
            (
                "carbide_health_otlp_egress_records_total",
                "Number of OTLP log records or metric data points acknowledged by the receiver, excluding explicit partial-success rejections, by target and signal.",
            ),
        ] {
            assert!(exposition.contains(&format!("# TYPE {name} counter\n")));
            assert!(exposition.contains(&format!("# HELP {name} {help}\n")));
        }

        for config in &configs {
            for signal in ["logs", "metrics"] {
                for name in [
                    "carbide_health_otlp_ingress_records_total",
                    "carbide_health_otlp_egress_records_total",
                ] {
                    assert!(
                        exposition.lines().any(|line| {
                            line.starts_with(name)
                                && line.contains(&format!("target=\"{}\"", config.endpoint))
                                && line.contains(&format!("signal=\"{signal}\""))
                                && line.ends_with(" 0")
                        }),
                        "missing zero series: {name}, {}, {signal}",
                        config.endpoint
                    );
                }
            }
        }

        sinks[0].replaced_total.inc();
        sinks[1].metrics_replaced_total.inc();

        let metrics = metrics_manager
            .export_metrics()
            .expect("metrics should export");

        assert!(metrics.contains(
            "otlp_replacement_test_otlp_sink_replaced_total{target=\"http://first.example:4317\"} 1"
        ));

        assert!(
            metrics
                .contains("otlp_replacement_test_otlp_sink_replaced_total{target=\"http://second.example:4317\"} 0")
        );

        assert!(metrics.contains(
            "otlp_replacement_test_otlp_sink_metrics_replaced_total{target=\"http://first.example:4317\"} 0"
        ));

        assert!(metrics.contains(
            "otlp_replacement_test_otlp_sink_metrics_replaced_total{target=\"http://second.example:4317\"} 1"
        ));

        let sinks: Vec<Arc<dyn DataSink>> = sinks
            .into_iter()
            .map(|sink| Arc::new(sink) as Arc<dyn DataSink>)
            .collect();

        let composite = CompositeDataSink::new(sinks, Arc::new(metrics_manager));
        let context = test_context();

        composite.handle_event(&context, &log_event("OpenBMC.0.1.Test", "[]"));
        composite.handle_event(&context, &metric_event());

        for config in &configs {
            for signal in ["logs", "metrics"] {
                assert_eq!(
                    capture.counter_delta(
                        "carbide_health_otlp_ingress_records_total",
                        &[("target", &config.endpoint), ("signal", signal)],
                    ),
                    1.0,
                    "fan-out must count ingress once per target and signal",
                );
            }
        }
    }

    /// Verifies OTLP logs omit diagnostic payloads by default.
    #[test]
    fn diagnostic_log_record_is_skipped_by_default() {
        let sink = test_sink();
        let ctx = test_context();

        sink.handle_event(
            &ctx,
            &log_event_with_diagnostic_record(
                "OpenBMC.0.1.Test",
                "[]",
                Some(diagnostic_log_record("payload-a")),
            ),
        );

        let mut bodies = Vec::new();
        while let Some((_key, (_context, CollectorEvent::Log(record)))) = sink.queue.pop() {
            bodies.push(record.body);
        }

        assert_eq!(bodies, vec!["test"]);
        assert_eq!(sink.replaced_total.get() as u64, 0);
    }

    /// Verifies diagnostics are folded into the single latest parent log.
    #[test]
    fn diagnostic_log_record_uses_latest_wins_by_endpoint() {
        let sink = OtlpSink::new_for_bench_with_diagnostics(Arc::new(OpenBmcEventMapper), true);
        let ctx = test_context();

        sink.handle_event(
            &ctx,
            &log_event_with_diagnostic_record(
                "OpenBMC.0.1.Test",
                "[]",
                Some(diagnostic_log_record("payload-a")),
            ),
        );
        sink.handle_event(
            &ctx,
            &log_event_with_diagnostic_record(
                "OpenBMC.0.1.Test",
                "[]",
                Some(diagnostic_log_record("payload-b")),
            ),
        );
        sink.handle_event(
            &ctx,
            &log_event_with_diagnostic_record(
                "OpenBMC.0.1.Test",
                "[]",
                Some(diagnostic_log_record("payload-c")),
            ),
        );

        let mut records = Vec::new();
        while let Some((_key, (_context, CollectorEvent::Log(record)))) = sink.queue.pop() {
            records.push(record);
        }

        assert_eq!(records.len(), 1);

        let diagnostic_body: serde_json::Value =
            serde_json::from_str(&records[0].body).expect("valid diagnostic body");
        assert_eq!(diagnostic_body["message"].as_str(), Some("test"));
        assert_eq!(
            diagnostic_body["diagnostic_data"].as_str(),
            Some("payload-c")
        );
        assert_eq!(sink.replaced_total.get() as u64, 2);

        assert!(
            records[0]
                .attributes
                .iter()
                .any(|(key, _)| key.as_ref() == "redfish.parent.log_entry_id")
        );
    }

    #[test]
    fn decoded_protobuf_is_projected_for_all_otlp_targets() {
        let enabled = OtlpSink::new_for_bench_with_diagnostics(Arc::new(OpenBmcEventMapper), true);
        let context = test_context();

        enabled.handle_event(&context, &decoded_protobuf_event("first"));
        enabled.handle_event(&context, &decoded_protobuf_event("second"));
        enabled.handle_event(&context, &decoded_protobuf_event("second"));

        let mut records = Vec::new();

        while let Some((_key, (_context, CollectorEvent::Log(record)))) = enabled.queue.pop() {
            records.push(record);
        }

        assert_eq!(records.len(), 2, "distinct notifications remain queued");
        assert_eq!(enabled.replaced_total.get() as u64, 1);

        assert!(records.iter().all(|record| {
            record.attributes.iter().any(|(key, value)| {
                key.as_ref() == "protobuf.decoded_payload" && value.contains("testField")
            })
        }));

        assert!(records.iter().any(|record| {
            record
                .attributes
                .iter()
                .any(|(_, value)| value.contains("first"))
        }));

        assert!(records.iter().any(|record| {
            record
                .attributes
                .iter()
                .any(|(_, value)| value.contains("second"))
        }));

        let diagnostics_disabled =
            OtlpSink::new_for_bench_with_diagnostics(Arc::new(OpenBmcEventMapper), false);

        diagnostics_disabled.handle_event(&context, &decoded_protobuf_event("first"));
        diagnostics_disabled.handle_event(&context, &decoded_protobuf_event("second"));

        let mut diagnostics_disabled_records = Vec::new();

        while let Some((_key, (_context, CollectorEvent::Log(record)))) =
            diagnostics_disabled.queue.pop()
        {
            diagnostics_disabled_records.push(record);
        }

        assert_eq!(diagnostics_disabled_records.len(), 2);

        assert!(diagnostics_disabled_records.iter().all(|record| {
            record.attributes.iter().any(|(key, value)| {
                key.as_ref() == "protobuf.decoded_payload" && value.contains("testField")
            })
        }));
    }

    #[test]
    fn replaced_counter_increments_on_dedup() {
        let sink = test_sink();
        let ctx = test_context();

        sink.handle_event(
            &ctx,
            &log_event(
                "OpenBMC.0.1.SensorThresholdWarningLowGoingHigh",
                r#"["HGX_GPU_0_Temp_1","3.96","-0.05"]"#,
            ),
        );
        assert_eq!(sink.replaced_total.get() as u64, 0);

        sink.handle_event(
            &ctx,
            &log_event(
                "OpenBMC.0.1.SensorThresholdWarningHighGoingLow",
                r#"["HGX_GPU_0_Temp_1","3.96","-0.05"]"#,
            ),
        );
        assert_eq!(sink.replaced_total.get() as u64, 1);
    }

    #[test]
    fn different_sensors_are_separate_entries() {
        let sink = test_sink();
        let ctx = test_context();

        sink.handle_event(
            &ctx,
            &log_event(
                "OpenBMC.0.1.SensorThresholdWarningLowGoingHigh",
                r#"["HGX_GPU_0_Temp_1","3.96","-0.05"]"#,
            ),
        );
        sink.handle_event(
            &ctx,
            &log_event(
                "OpenBMC.0.1.SensorThresholdWarningLowGoingHigh",
                r#"["HGX_GPU_1_Temp_1","3.96","-0.05"]"#,
            ),
        );

        let mut count = 0;
        while sink.queue.pop().is_some() {
            count += 1;
        }
        assert_eq!(count, 2);
    }

    /// Records every export and rejects the first export of each signal with
    /// a retryable status.
    #[derive(Default)]
    struct FlakyCollector {
        partial_rejections: Option<i64>,
        logs: std::sync::Mutex<Vec<ExportLogsServiceRequest>>,
        metrics: std::sync::Mutex<Vec<ExportMetricsServiceRequest>>,
    }

    #[async_trait::async_trait]
    impl LogsService for FlakyCollector {
        async fn export(
            &self,
            request: tonic::Request<ExportLogsServiceRequest>,
        ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
            let mut logs = self.logs.lock().unwrap();
            logs.push(request.into_inner());
            if logs.len() == 1 {
                return Err(tonic::Status::unavailable("first export fails"));
            }

            Ok(tonic::Response::new(ExportLogsServiceResponse {
                partial_success: self.partial_rejections.map(|rejected_log_records| {
                    ExportLogsPartialSuccess {
                        rejected_log_records,
                        error_message: "one record rejected".to_string(),
                    }
                }),
            }))
        }
    }

    #[async_trait::async_trait]
    impl MetricsService for FlakyCollector {
        async fn export(
            &self,
            request: tonic::Request<ExportMetricsServiceRequest>,
        ) -> Result<tonic::Response<ExportMetricsServiceResponse>, tonic::Status> {
            let mut metrics = self.metrics.lock().unwrap();
            metrics.push(request.into_inner());
            if metrics.len() == 1 {
                return Err(tonic::Status::unavailable("first export fails"));
            }

            Ok(tonic::Response::new(ExportMetricsServiceResponse {
                partial_success: self.partial_rejections.map(|rejected_data_points| {
                    ExportMetricsPartialSuccess {
                        rejected_data_points,
                        error_message: "one point rejected".to_string(),
                    }
                }),
            }))
        }
    }

    /// Serves `router` on a loopback port and returns the OTLP endpoint URL.
    async fn serve_collector(router: tonic::transport::server::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind collector listener");
        let address = listener.local_addr().expect("collector address");
        tokio::spawn(
            router.serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        format!("http://{address}")
    }

    /// Starts an OTLP sink whose drains export to `endpoint`, returning it with
    /// the registry that flushes those drains.
    fn sink_exporting_to(
        endpoint: String,
        batch_size: usize,
        max_concurrent_exports: usize,
        flush_interval: std::time::Duration,
        name: &str,
        meter: &Meter,
        instrumentation: &Instrumentation,
    ) -> (OtlpSink, SinkWorkers) {
        sink_exporting_with(
            OtlpTargetConfig {
                endpoint,
                batch_size,
                queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                max_concurrent_exports,
                metric_queue_shards: None,
                flush_interval,
                include_diagnostics: false,
                include_alert_details: false,
                tls: None,
            },
            name,
            meter,
            instrumentation,
        )
    }

    /// Starts an OTLP sink for `target`, returning it with the registry that
    /// flushes its drains.
    fn sink_exporting_with(
        target: OtlpTargetConfig,
        name: &str,
        meter: &Meter,
        instrumentation: &Instrumentation,
    ) -> (OtlpSink, SinkWorkers) {
        let metrics_manager = MetricsManager::new(name).expect("metrics manager should initialize");
        let mut sink_workers = SinkWorkers::default();

        let sink = OtlpSink::new_many(
            &[target],
            Arc::new(OpenBmcEventMapper),
            &metrics_manager,
            name,
            &mut sink_workers,
            meter,
            instrumentation,
        )
        .expect("OTLP sink should initialize")
        .remove(0);

        (sink, sink_workers)
    }

    /// Waits up to ten seconds for `condition` to hold.
    async fn wait_until(condition: impl Fn() -> bool, what: &str) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !condition() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    #[tokio::test]
    async fn export_retry_resends_the_same_request() {
        let metrics_setup =
            metrics_endpoint::new_metrics_setup("health-otlp-test", "carbide", false)
                .expect("test metric provider should initialize");
        let capture = MetricsCapture::for_registry(&metrics_setup.registry);

        for partial_rejections in [None, Some(1)] {
            let collector = Arc::new(FlakyCollector {
                partial_rejections,
                ..Default::default()
            });

            let endpoint = serve_collector(
                tonic::transport::Server::builder()
                    .add_service(LogsServiceServer::from_arc(collector.clone()))
                    .add_service(MetricsServiceServer::from_arc(collector.clone())),
            )
            .await;

            let (sink, _sink_workers) = sink_exporting_to(
                endpoint.clone(),
                2,
                OtlpTargetConfig::DEFAULT_MAX_CONCURRENT_EXPORTS,
                std::time::Duration::from_secs(3600),
                "otlp_retry_test",
                &metrics_setup.meter,
                &metrics_setup.instrumentation,
            );

            let context = test_context();

            let rejected = partial_rejections.unwrap_or_default() as f64;
            let counter = CollectorEvent::Metric(Box::new(MetricSample {
                key: "first".to_string(),
                name: "hw_metric".to_string(),
                metric_type: "lifetime_correctable_ecc_errors".to_string(),
                unit: "count".to_string(),
                value: 42.0,
                semantics: MetricSemantics::CumulativeCounter {
                    description: "Number of correctable ECC errors over the memory lifetime",
                    start_time: Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)),
                },
                labels: vec![],
                context: None,
            }));

            for (key, event) in [
                ("first", counter),
                ("second", metric_event_with("second", "gauge", "celsius")),
            ] {
                sink.handle_event(&context, &log_event(key, "[]"));
                sink.handle_event(&context, &event);
            }

            wait_until(
                || {
                    [("logs", 2.0), ("metrics", 3.0)]
                        .into_iter()
                        .all(|(signal, points)| {
                            capture.counter_delta(
                                "carbide_health_otlp_egress_records_total",
                                &[("target", &endpoint), ("signal", signal)],
                            ) == points - rejected
                        })
                },
                "both signals count only acknowledged records",
            )
            .await;

            {
                let logs = collector.logs.lock().unwrap();
                assert_eq!(logs.len(), 2);
                assert_eq!(logs[1], logs[0], "retried logs export");

                let metrics = collector.metrics.lock().unwrap();
                assert_eq!(metrics.len(), 2);
                assert_eq!(metrics[1], metrics[0], "retried metrics export");

                let counter = metrics[0]
                    .resource_metrics
                    .iter()
                    .flat_map(|resource| &resource.scope_metrics)
                    .flat_map(|scope| &scope.metrics)
                    .find(|metric| metric.name.ends_with("_total"))
                    .expect("counter alias in the retried request");
                let Some(crate::otlp::metrics::metric::Data::Sum(sum)) = &counter.data else {
                    panic!("counter alias must be a Sum");
                };

                assert_eq!(sum.data_points[0].start_time_unix_nano, 1_000_000_000);
                assert_eq!(
                    sum.data_points[0].value,
                    Some(crate::otlp::metrics::number_data_point::Value::AsDouble(
                        42.0
                    )),
                );
            }

            for signal in ["logs", "metrics"] {
                assert_eq!(
                    capture.counter_delta(
                        "carbide_health_otlp_ingress_records_total",
                        &[("target", &endpoint), ("signal", signal)],
                    ),
                    2.0,
                    "{signal} ingress counts observations before compatibility aliases",
                );
            }

            if partial_rejections.is_none() {
                use crate::otlp::common::any_value::Value::StringValue;

                let CollectorEvent::Log(mut record) = log_event("OpenBMC.0.1.Repeated", "[]")
                else {
                    unreachable!("log_event always returns a log event");
                };
                // The full batch above reset the flush interval. Let each log
                // leave the queue so both reach staging separately with the same key.
                for body in ["first occurrence", "second occurrence"] {
                    record.body = body.to_string();
                    sink.handle_event(&context, &CollectorEvent::Log(record.clone()));
                    wait_until(|| sink.queue.len() == 0, "log reaches staging").await;
                }
                wait_until(
                    || {
                        capture.counter_delta(
                            "carbide_health_otlp_egress_records_total",
                            &[("target", &endpoint), ("signal", "logs")],
                        ) == 4.0
                    },
                    "both log records are exported",
                )
                .await;

                let logs = collector.logs.lock().unwrap();
                assert_eq!(logs.len(), 3);
                let bodies = logs[2]
                    .resource_logs
                    .iter()
                    .flat_map(|resource| &resource.scope_logs)
                    .flat_map(|scope| &scope.log_records)
                    .map(
                        |record| match record.body.as_ref().and_then(|body| body.value.as_ref()) {
                            Some(StringValue(body)) => body.as_str(),
                            _ => panic!("test expects string log bodies"),
                        },
                    )
                    .collect::<Vec<_>>();
                assert_eq!(bodies, ["first occurrence", "second occurrence"]);
            }
        }
    }

    #[tokio::test]
    async fn metrics_drain_replaces_staged_readings_after_an_export() {
        use crate::otlp::metrics::metric;
        use crate::otlp::metrics::number_data_point::Value::AsDouble;

        let metrics_setup =
            metrics_endpoint::new_metrics_setup("health-otlp-test", "carbide", false)
                .expect("test metric provider should initialize");
        let capture = MetricsCapture::for_registry(&metrics_setup.registry);
        let collector = Arc::new(FlakyCollector::default());
        let endpoint = serve_collector(
            tonic::transport::Server::builder()
                .add_service(MetricsServiceServer::from_arc(collector.clone())),
        )
        .await;
        let mut sink = OtlpSink {
            instrumentation: metrics_setup.instrumentation.clone(),
            ..bounded_test_sink(3)
        };
        sink.target = ConfiguredOtlpTarget(endpoint.clone());
        let drain = OtlpMetricsDrainTask::new(
            sink.metrics_queue.clone(),
            OtlpTargetConfig {
                endpoint: endpoint.clone(),
                batch_size: 2,
                queue_capacity: 3,
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                max_concurrent_exports: 1,
                metric_queue_shards: None,
                flush_interval: Duration::from_secs(3600),
                include_diagnostics: false,
                include_alert_details: false,
                tls: None,
            },
            "staging".to_string(),
            CancellationToken::new(),
            DeliveryCounts::default(),
            metrics_setup.instrumentation.clone(),
        )
        .run();
        tokio::pin!(drain);

        let context = test_context();
        let first = metric_event();
        let other = metric_event_with_name("fan", "other", "gauge", "rpm");
        let mut replacement = first.clone();
        let CollectorEvent::Metric(sample) = &mut replacement else {
            panic!("metric fixture must contain a metric");
        };
        sample.value = 7.0;

        // The full priming export resets the interval. Its first attempt returns
        // `UNAVAILABLE`, so wait for the retry before reusing a key in a partial
        // batch. The replacement and unrelated series then fill that batch.
        for (phase, events, exported) in [
            ("priming export", vec![first.clone(), other.clone()], 2.0),
            ("partial staging", vec![first], 2.0),
            ("replacement export", vec![replacement, other], 4.0),
        ] {
            for event in events {
                sink.handle_event(&context, &event);
            }
            tokio::select! {
                () = &mut drain => panic!("drain must keep running"),
                () = wait_until(
                    || sink.metrics_queue.len() == 0 && capture.counter_delta(
                        "carbide_health_otlp_egress_records_total",
                        &[("target", &endpoint), ("signal", "metrics")],
                    ) == exported,
                    phase,
                ) => {}
            }
        }

        let requests = collector.metrics.lock().unwrap();
        assert_eq!(requests.len(), 3, "priming attempt, retry, and next batch");
        let points = requests[2]
            .resource_metrics
            .iter()
            .flat_map(|resource| &resource.scope_metrics)
            .flat_map(|scope| &scope.metrics)
            .map(|metric| {
                let Some(metric::Data::Gauge(gauge)) = &metric.data else {
                    panic!("test expects gauge points");
                };
                (
                    metric.name.as_str(),
                    gauge
                        .data_points
                        .iter()
                        .map(|point| point.value)
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            points,
            vec![
                ("staging_temp_gauge_celsius", vec![Some(AsDouble(7.0))]),
                ("staging_fan_gauge_rpm", vec![Some(AsDouble(42.0))]),
            ]
        );
    }

    /// Holds each metrics export until the gate hands out a permit, and
    /// records how many exports were in flight at once.
    struct GatedCollector {
        gate: tokio::sync::Semaphore,
        in_flight: std::sync::atomic::AtomicUsize,
        max_in_flight: std::sync::atomic::AtomicUsize,
        exported_points: std::sync::Mutex<Vec<usize>>,
    }

    impl GatedCollector {
        fn new(open_permits: usize) -> Self {
            Self {
                gate: tokio::sync::Semaphore::new(open_permits),
                in_flight: Default::default(),
                max_in_flight: Default::default(),
                exported_points: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl MetricsService for GatedCollector {
        async fn export(
            &self,
            request: tonic::Request<ExportMetricsServiceRequest>,
        ) -> Result<tonic::Response<ExportMetricsServiceResponse>, tonic::Status> {
            use std::sync::atomic::Ordering::SeqCst;

            let in_flight = self.in_flight.fetch_add(1, SeqCst) + 1;
            self.max_in_flight.fetch_max(in_flight, SeqCst);
            self.gate.acquire().await.expect("gate is open").forget();
            self.in_flight.fetch_sub(1, SeqCst);
            let points = request
                .into_inner()
                .resource_metrics
                .iter()
                .flat_map(|rm| &rm.scope_metrics)
                .flat_map(|sm| &sm.metrics)
                .map(|metric| match metric.data.as_ref() {
                    Some(crate::otlp::metrics::metric::Data::Gauge(gauge)) => {
                        gauge.data_points.len()
                    }
                    _ => panic!("test collector expects gauge datapoints"),
                })
                .sum();
            self.exported_points.lock().unwrap().push(points);
            Ok(tonic::Response::new(ExportMetricsServiceResponse::default()))
        }
    }

    async fn serve_gated_collector(collector: &Arc<GatedCollector>) -> String {
        serve_collector(
            tonic::transport::Server::builder()
                .add_service(MetricsServiceServer::from_arc(collector.clone())),
        )
        .await
    }

    fn push_metrics(sink: &OtlpSink, count: usize) {
        let context = test_context();
        for index in 0..count {
            sink.handle_event(
                &context,
                &metric_event_with(&format!("k{index}"), "gauge", "celsius"),
            );
        }
    }

    #[tokio::test]
    async fn drain_exports_every_full_batch_without_waiting_for_the_flush_interval() {
        let collector = Arc::new(GatedCollector::new(tokio::sync::Semaphore::MAX_PERMITS));

        let (sink, _sink_workers) = sink_exporting_to(
            serve_gated_collector(&collector).await,
            2,
            1,
            std::time::Duration::from_secs(3600),
            "otlp_backlog_test",
            &opentelemetry::metrics::noop::NoopMeterProvider::new().meter("otlp-backlog-test"),
            &Instrumentation::noop(),
        );

        push_metrics(&sink, 6);

        wait_until(
            || collector.exported_points.lock().unwrap().len() >= 3,
            "three full batches are exported",
        )
        .await;
        assert_eq!(*collector.exported_points.lock().unwrap(), vec![2, 2, 2]);
    }

    #[tokio::test]
    async fn drain_keeps_at_most_max_concurrent_exports_in_flight() {
        use std::sync::atomic::Ordering::SeqCst;

        let collector = Arc::new(GatedCollector::new(0));
        let endpoint = serve_gated_collector(&collector).await;
        let mut sink = bounded_test_sink(3);
        sink.target = ConfiguredOtlpTarget(endpoint.clone());
        let drain = OtlpMetricsDrainTask::new(
            sink.metrics_queue.clone(),
            OtlpTargetConfig {
                endpoint,
                batch_size: 1,
                queue_capacity: 3,
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                max_concurrent_exports: 2,
                metric_queue_shards: None,
                flush_interval: Duration::from_secs(3600),
                include_diagnostics: false,
                include_alert_details: false,
                tls: None,
            },
            "otlp_concurrency_test".to_string(),
            CancellationToken::new(),
            DeliveryCounts::default(),
            carbide_instrument::Instrumentation::noop(),
        )
        .run();
        tokio::pin!(drain);

        push_metrics(&sink, 3);

        tokio::select! {
            () = &mut drain => panic!("drain must keep running"),
            () = wait_until(
                || collector.in_flight.load(SeqCst) >= 2,
                "two exports are in flight",
            ) => {}
        }

        // Both responses remain blocked while the drain is polled again. The
        // third full batch must remain queued until an export completes.
        let drain_poll =
            std::future::poll_fn(|cx| std::task::Poll::Ready(drain.as_mut().poll(cx))).await;
        assert!(drain_poll.is_pending());
        assert_eq!(sink.metrics_queue.len(), 1);
        assert_eq!(collector.in_flight.load(SeqCst), 2);
        assert_eq!(collector.max_in_flight.load(SeqCst), 2);

        collector.gate.add_permits(3);
        tokio::select! {
            () = &mut drain => panic!("drain must keep running"),
            () = wait_until(
                || collector.exported_points.lock().unwrap().len() == 3,
                "all three batches are exported",
            ) => {}
        }
        assert_eq!(sink.metrics_queue.len(), 0);
        assert_eq!(*collector.exported_points.lock().unwrap(), vec![1, 1, 1]);
        assert_eq!(collector.max_in_flight.load(SeqCst), 2);
    }

    /// Returns the flushed, dropped, and timed-out counts from the flush summary.
    fn flush_summary(logs: &[carbide_instrument::testing::CapturedLog]) -> [Option<&str>; 3] {
        let summary = logs
            .iter()
            .find(|log| log.message == "Sinks flushed")
            .expect("flush logs its summary");

        [
            summary.field("flushed_record_count"),
            summary.field("dropped_record_count"),
            summary.field("timed_out_sink_count"),
        ]
    }

    #[tokio::test]
    async fn shutdown_flush_counts_exported_records_of_partial_batches() {
        for (scenario, rounds, exported) in [
            (
                "partial batch is exported before the flush interval",
                vec![3],
                vec![3],
            ),
            (
                "replaced staged readings flush as one record",
                vec![1, 1, 1],
                vec![1],
            ),
        ] {
            let collector = Arc::new(GatedCollector::new(tokio::sync::Semaphore::MAX_PERMITS));

            let (sink, sink_workers) = sink_exporting_to(
                serve_gated_collector(&collector).await,
                10,
                1,
                Duration::from_secs(60),
                "otlp_flush_test",
                &opentelemetry::metrics::noop::NoopMeterProvider::new().meter("otlp-flush-test"),
                &Instrumentation::noop(),
            );

            // The drain's first interval tick fires at once; let it export a
            // primer so later readings wait in the staged batch.
            sink.handle_event(
                &test_context(),
                &metric_event_with("primer", "gauge", "celsius"),
            );

            wait_until(
                || collector.exported_points.lock().unwrap().len() == 1,
                "the first tick exports the primer",
            )
            .await;

            // Each round reaches the drain's staged batch before the next one
            // replaces it.
            for count in rounds {
                push_metrics(&sink, count);
                wait_until(|| sink.metrics_queue.len() == 0, "readings reach staging").await;
            }

            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let ((), logs) = capture_logs_async(sink_workers.flush(deadline)).await;

            let flushed = exported.iter().sum::<usize>().to_string();

            assert_eq!(
                collector.exported_points.lock().unwrap()[1..],
                exported,
                "{scenario}"
            );

            assert_eq!(
                flush_summary(&logs),
                [Some(flushed.as_str()), Some("0"), Some("0")],
                "{scenario}"
            );
        }
    }

    /// Rejects every metrics export with a non-retryable status.
    struct RejectingCollector;

    #[async_trait::async_trait]
    impl MetricsService for RejectingCollector {
        async fn export(
            &self,
            _request: tonic::Request<ExportMetricsServiceRequest>,
        ) -> Result<tonic::Response<ExportMetricsServiceResponse>, tonic::Status> {
            Err(tonic::Status::invalid_argument("collector rejects exports"))
        }
    }

    #[tokio::test]
    async fn shutdown_flush_counts_each_observation_once_by_outcome() {
        enum Observations {
            TwoGauges,
            OneCounter,
        }

        struct Case {
            scenario: &'static str,
            endpoint: String,
            max_request_bytes: usize,
            observations: Observations,
            summary: [&'static str; 3],
        }

        let flaky = Arc::new(FlakyCollector::default());
        let stalled = Arc::new(GatedCollector::new(0));
        let half_stalled = Arc::new(GatedCollector::new(1));

        let rejecting = serve_collector(
            tonic::transport::Server::builder()
                .add_service(MetricsServiceServer::new(RejectingCollector)),
        )
        .await;

        let cases = [
            Case {
                // Port zero cannot accept connections, so no listener can
                // race the test.
                scenario: "unreachable target",
                endpoint: "http://127.0.0.1:0".to_string(),
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                observations: Observations::TwoGauges,
                summary: ["0", "2", "0"],
            },
            Case {
                scenario: "rejected export",
                endpoint: rejecting.clone(),
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                observations: Observations::TwoGauges,
                summary: ["0", "2", "0"],
            },
            Case {
                scenario: "stalled export",
                endpoint: serve_gated_collector(&stalled).await,
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                observations: Observations::TwoGauges,
                summary: ["0", "2", "1"],
            },
            Case {
                // Every request exceeds the size limit, so the batch splits
                // into single observations; the gate admits only the first.
                scenario: "split batch stalls after its first part",
                endpoint: serve_gated_collector(&half_stalled).await,
                max_request_bytes: 1,
                observations: Observations::TwoGauges,
                summary: ["1", "1", "1"],
            },
            Case {
                scenario: "counter observation with two data points is flushed",
                endpoint: serve_collector(
                    tonic::transport::Server::builder()
                        .add_service(MetricsServiceServer::from_arc(flaky.clone())),
                )
                .await,
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                observations: Observations::OneCounter,
                summary: ["1", "0", "0"],
            },
            Case {
                scenario: "counter observation with two data points is rejected",
                endpoint: rejecting,
                max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
                observations: Observations::OneCounter,
                summary: ["0", "1", "0"],
            },
        ];

        for case in cases {
            let scenario = case.scenario;

            let (sink, sink_workers) = sink_exporting_with(
                OtlpTargetConfig {
                    endpoint: case.endpoint.clone(),
                    batch_size: 10,
                    queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
                    max_request_bytes: case.max_request_bytes,
                    max_concurrent_exports: 1,
                    metric_queue_shards: None,
                    flush_interval: Duration::from_secs(60),
                    include_diagnostics: false,
                    include_alert_details: false,
                    tls: None,
                },
                "otlp_flush_outcome_test",
                &opentelemetry::metrics::noop::NoopMeterProvider::new()
                    .meter("otlp-flush-outcome-test"),
                &Instrumentation::noop(),
            );

            match case.observations {
                Observations::TwoGauges => push_metrics(&sink, 2),
                Observations::OneCounter => {
                    let CollectorEvent::Metric(mut sample) = metric_event_with_name(
                        "hw_metric",
                        "memory1/errors",
                        "lifetime_correctable_ecc_errors",
                        "count",
                    ) else {
                        panic!("fixture must contain a metric");
                    };

                    sample.semantics = MetricSemantics::CumulativeCounter {
                        description: "Number of correctable ECC errors over the memory lifetime",
                        start_time: Some(SystemTime::UNIX_EPOCH),
                    };

                    sink.handle_event(&test_context(), &CollectorEvent::Metric(sample));
                }
            }

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            let ((), logs) = capture_logs_async(sink_workers.flush(deadline)).await;

            let [flushed, dropped, timed_out] = case.summary;

            assert_eq!(
                flush_summary(&logs),
                [Some(flushed), Some(dropped), Some(timed_out)],
                "{scenario}"
            );

            let dropped_log = logs
                .iter()
                .find(|log| log.message == "Sink dropped records at shutdown");

            assert_eq!(
                dropped_log.and_then(|log| log.field("dropped_record_count")),
                (dropped != "0").then_some(dropped),
                "{scenario}"
            );

            if let Some(dropped_log) = dropped_log {
                assert_eq!(
                    dropped_log.field("endpoint_address"),
                    Some(case.endpoint.as_str()),
                    "{scenario}"
                );
            }
        }

        let exported = flaky.metrics.lock().unwrap();

        let points = exported
            .last()
            .expect("the counter observation is exported")
            .resource_metrics
            .iter()
            .flat_map(|rm| &rm.scope_metrics)
            .flat_map(|sm| &sm.metrics)
            .count();

        assert_eq!(points, 2, "a counter observation encodes two data points");
    }
}
