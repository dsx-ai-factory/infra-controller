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

pub mod convert;
pub mod drain;
pub mod metrics_drain;

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::Hash;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use carbide_instrument::LabelValue;
use opentelemetry::StringValue;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};

use crate::HealthError;
use crate::collectors::{BackoffConfig, ExponentialBackoff};
use crate::config::{OtlpTargetConfig, OtlpTlsConfig};
use crate::sink::{DedupQueue, DeliveryCounts};

/// Maximum time allowed to establish a replacement OTLP channel.
const OTLP_RELOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Which OTLP signal a drain exports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
pub(crate) enum OtlpSignal {
    Logs,
    Metrics,
}

/// An OTLP endpoint selected from the finite target list loaded at startup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ConfiguredOtlpTarget(pub(crate) String);

impl LabelValue for ConfiguredOtlpTarget {
    fn label_value(&self) -> StringValue {
        self.0.clone().into()
    }
}

/// An OTLP queue dropped its oldest entry to admit a new identity.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "otlp_queue_entry_dropped",
    metric_name = "carbide_health_otlp_queue_dropped_total",
    component = "nico-hardware-health",
    log = off,
    metric = counter,
    message = "otlp queue dropped its oldest entry",
    describe = "Number of OTLP queue entries dropped because a per-target queue reached capacity, by target and signal."
)]
pub(crate) struct OtlpQueueEntryDropped {
    #[label]
    pub(crate) target: ConfiguredOtlpTarget,
    #[label]
    pub(crate) signal: OtlpSignal,
}

/// A target queue accepted a log record or metric sample, including when the
/// insertion replaces an existing entry or evicts an older entry.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "otlp_record_accepted",
    metric_name = "carbide_health_otlp_ingress_records_total",
    component = "nico-hardware-health",
    log = off,
    metric = counter,
    describe = "Number of log records or metric samples accepted into OTLP queues, including replacements and insertions that evict an older entry, by target and signal."
)]
pub(crate) struct OtlpRecordAccepted {
    #[label]
    pub(crate) target: ConfiguredOtlpTarget,
    #[label]
    pub(crate) signal: OtlpSignal,
}

/// A receiver acknowledged log records or metric data points.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "otlp_records_exported",
    metric_name = "carbide_health_otlp_egress_records_total",
    component = "nico-hardware-health",
    log = off,
    metric = counter,
    describe = "Number of OTLP log records or metric data points acknowledged by the receiver, excluding explicit partial-success rejections, by target and signal."
)]
pub(crate) struct OtlpRecordsExported {
    #[label]
    pub(crate) target: ConfiguredOtlpTarget,
    #[label]
    pub(crate) signal: OtlpSignal,
}

/// Receiver rejection details shared by the log and metric export paths.
#[derive(Default)]
pub(crate) struct OtlpExportResponse {
    /// Rejected log records or metric data points, as reported by the receiver.
    pub(crate) rejected_records: i64,

    /// Receiver warning or explanation; an empty message carries no detail.
    pub(crate) error_message: String,
}

impl OtlpExportResponse {
    /// Counts acknowledged records, excluding rejections reported by the
    /// receiver, and returns that count. Invalid rejection counts produce a
    /// warning and no counter increment, and acknowledge no records.
    fn record(
        &self,
        target: &OtlpTargetConfig,
        signal: OtlpSignal,
        record_count: usize,
        instrumentation: &carbide_instrument::Instrumentation,
    ) -> usize {
        let accepted = usize::try_from(self.rejected_records)
            .ok()
            .and_then(|rejected| record_count.checked_sub(rejected));

        let Some(accepted) = accepted else {
            tracing::warn!(
                endpoint = %target.endpoint,
                ?signal,
                record_count,
                rejected_records = self.rejected_records,
                error = %self.error_message,
                "otlp receiver returned an invalid rejection count; export count omitted"
            );

            return 0;
        };

        if self.rejected_records > 0 || !self.error_message.is_empty() {
            tracing::warn!(
                endpoint = %target.endpoint,
                ?signal,
                rejected_records = self.rejected_records,
                error = %self.error_message,
                "otlp receiver reported partial success"
            );
        }

        instrumentation.emit_count(
            OtlpRecordsExported {
                target: ConfiguredOtlpTarget(target.endpoint.clone()),
                signal,
            },
            accepted as u64,
        );

        accepted
    }
}

/// Builds an OTLP endpoint with the target's current TLS or mTLS policy.
///
/// HTTPS targets without an explicit TLS profile use platform trust roots. An
/// explicit profile is reread on every call so reconnects can adopt rotated
/// certificate files.
///
/// # Errors
///
/// Returns an error when the endpoint URI is invalid or the configured TLS
/// material cannot be loaded, validated, or applied.
pub(crate) async fn target_endpoint(target: &OtlpTargetConfig) -> Result<Endpoint, HealthError> {
    let endpoint = Channel::from_shared(target.endpoint.clone()).map_err(|error| {
        HealthError::GenericError(format!(
            "invalid OTLP target endpoint {}: {error}",
            target.endpoint
        ))
    })?;

    let tls_config = match &target.tls {
        Some(tls) => crate::tls::otlp_tonic_tls_config(tls).await?,
        None if endpoint.uri().scheme_str() == Some("https") => {
            ClientTlsConfig::new().with_enabled_roots()
        }
        None => return Ok(endpoint),
    };

    endpoint.tls_config(tls_config).map_err(|error| {
        HealthError::GenericError(format!(
            "invalid TLS configuration for OTLP target {}: {error}",
            target.endpoint
        ))
    })
}

/// Establishes a replacement channel before a drain adopts refreshed TLS material.
///
/// The function returns only after the TCP and TLS handshakes succeed. Reload
/// failures and attempts exceeding ten seconds return an error, allowing the
/// caller to retain its current channel.
///
/// # Errors
///
/// Returns an error when endpoint construction fails, the connection cannot be
/// established, or the connection attempt exceeds its deadline.
pub(crate) async fn connect_replacement_target(
    target: &OtlpTargetConfig,
) -> Result<Channel, HealthError> {
    connect_replacement_target_with_timeout(target, OTLP_RELOAD_CONNECT_TIMEOUT).await
}

async fn connect_replacement_target_with_timeout(
    target: &OtlpTargetConfig,
    connect_timeout: Duration,
) -> Result<Channel, HealthError> {
    let endpoint = target_endpoint(target).await?;

    let channel = tokio::time::timeout(connect_timeout, endpoint.connect())
        .await
        .map_err(|_| {
            HealthError::GenericError(format!(
                "timed out connecting replacement channel for OTLP target {} after {:?}",
                target.endpoint, connect_timeout
            ))
        })?;

    channel.map_err(|error| {
        HealthError::GenericError(format!(
            "failed to connect replacement channel for OTLP target {}: {error}",
            target.endpoint
        ))
    })
}

/// A gRPC status code as a bounded metric label: one variant per
/// [`tonic::Code`], a set closed by the gRPC protocol itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
pub(crate) enum GrpcCode {
    Ok,
    Cancelled,
    Unknown,
    InvalidArgument,
    DeadlineExceeded,
    NotFound,
    AlreadyExists,
    PermissionDenied,
    ResourceExhausted,
    FailedPrecondition,
    Aborted,
    OutOfRange,
    Unimplemented,
    Internal,
    Unavailable,
    DataLoss,
    Unauthenticated,
}

impl From<tonic::Code> for GrpcCode {
    fn from(code: tonic::Code) -> Self {
        match code {
            tonic::Code::Ok => Self::Ok,
            tonic::Code::Cancelled => Self::Cancelled,
            tonic::Code::Unknown => Self::Unknown,
            tonic::Code::InvalidArgument => Self::InvalidArgument,
            tonic::Code::DeadlineExceeded => Self::DeadlineExceeded,
            tonic::Code::NotFound => Self::NotFound,
            tonic::Code::AlreadyExists => Self::AlreadyExists,
            tonic::Code::PermissionDenied => Self::PermissionDenied,
            tonic::Code::ResourceExhausted => Self::ResourceExhausted,
            tonic::Code::FailedPrecondition => Self::FailedPrecondition,
            tonic::Code::Aborted => Self::Aborted,
            tonic::Code::OutOfRange => Self::OutOfRange,
            tonic::Code::Unimplemented => Self::Unimplemented,
            tonic::Code::Internal => Self::Internal,
            tonic::Code::Unavailable => Self::Unavailable,
            tonic::Code::DataLoss => Self::DataLoss,
            tonic::Code::Unauthenticated => Self::Unauthenticated,
        }
    }
}

/// A drain dropped a whole export batch: the collector rejected it with a
/// non-retryable status, or the retry budget ran out.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "otlp_export_failed",
    metric_name = "carbide_health_otlp_export_failures_total",
    component = "nico-hardware-health",
    log = error,
    metric = counter,
    message = "otlp export failed, dropping batch",
    describe = "Number of OTLP export batches dropped after a send failure, by signal and gRPC status code."
)]
pub(crate) struct OtlpExportFailed {
    #[label]
    pub signal: OtlpSignal,
    #[label]
    pub code: GrpcCode,
    /// The status message the collector returned.
    #[context]
    pub error: String,
    /// How many log records or metric points the dropped batch held.
    #[context]
    pub record_count: usize,
    /// The attempt index the drop happened on (the retry cap for retryable
    /// statuses, earlier for non-retryable ones).
    #[context]
    pub attempt: usize,

    /// Configured endpoint that rejected or failed to accept the batch.
    #[context]
    pub endpoint: String,
}

/// One OTLP signal's export path to a target: how a drain turns queued items
/// into a request and sends it.
pub(crate) trait OtlpExport {
    type Item;
    type Request: Send;

    /// Builds the request for `items`, stamped with the batch's export time.
    fn build(&self, items: &[Self::Item], observed_nanos: u64) -> Self::Request;

    /// Number of log records or metric points in `request`.
    fn record_count(request: &Self::Request) -> usize;

    /// Encoded size of `request` in bytes.
    fn encoded_len(request: &Self::Request) -> usize;

    /// Sends the request and returns the receiver's rejection details.
    /// A response without partial-success details means zero rejections.
    fn send(
        &mut self,
        request: Self::Request,
    ) -> impl Future<Output = Result<OtlpExportResponse, tonic::Status>> + Send;
}

const MAX_EXPORT_RETRIES: usize = 5;

/// Exports `items` in order, in requests no larger than the target's
/// `max_request_bytes`.
///
/// A range whose request is too large, or that the target rejects with
/// `RESOURCE_EXHAUSTED`, is split in half at once until each part fits; a
/// single item is always sent. Other retryable failures, including
/// `RESOURCE_EXHAUSTED` for a single item, resend the same range, rebuilt with
/// the same export time, up to five times with a backoff that starts over for
/// each range. A range that still fails is dropped and reported with
/// [`OtlpExportFailed`].
///
/// Successful responses increment the egress counter by the acknowledged record
/// count. Partial-success responses exclude rejected records and are not retried.
///
/// Calls `settle` as each range finishes, with the outcome of its items. A range
/// that builds no records counts as delivered. When a partial-success response
/// rejects `n` wire records, `min(n, items)` of the range's items count as
/// failed, since one item can encode several wire records.
pub(crate) async fn export_items<E: OtlpExport>(
    export: &mut E,
    items: &[E::Item],
    target: &OtlpTargetConfig,
    signal: OtlpSignal,
    instrumentation: &carbide_instrument::Instrumentation,
    mut settle: impl FnMut(ExportOutcome),
) {
    let observed_nanos = convert::export_time_nanos();
    // Ranges waiting to be sent, the next one last.
    let mut pending: Vec<Range<usize>> = std::iter::once(0..items.len()).collect();

    while let Some(range) = pending.pop() {
        let request = export.build(&items[range.clone()], observed_nanos);
        let record_count = E::record_count(&request);

        if record_count == 0 {
            settle(ExportOutcome {
                delivered: range.len(),
                failed: 0,
            });

            continue;
        }
        if range.len() > 1 && E::encoded_len(&request) > target.max_request_bytes {
            push_halves(&mut pending, range);
            continue;
        }

        let mut backoff = ExponentialBackoff::new(&BackoffConfig {
            initial: Duration::from_millis(100),
            max: Duration::from_secs(10),
        });
        let mut request = Some(request);
        for attempt in 0..=MAX_EXPORT_RETRIES {
            // `send` consumes the request, so only a retry pays for another
            // one, rebuilt with the same export time.
            let request = request
                .take()
                .unwrap_or_else(|| export.build(&items[range.clone()], observed_nanos));

            match export.send(request).await {
                Ok(response) => {
                    let acknowledged =
                        response.record(target, signal, record_count, instrumentation);
                    let failed = (record_count - acknowledged).min(range.len());

                    settle(ExportOutcome {
                        delivered: range.len() - failed,
                        failed,
                    });

                    tracing::debug!(
                        endpoint = %target.endpoint,
                        ?signal,
                        record_count,
                        "exported to otlp target"
                    );
                    break;
                }
                Err(status)
                    if status.code() == tonic::Code::ResourceExhausted && range.len() > 1 =>
                {
                    tracing::warn!(
                        error = status.message(),
                        endpoint = %target.endpoint,
                        ?signal,
                        record_count,
                        "otlp target rejected export as resource exhausted, splitting it"
                    );
                    push_halves(&mut pending, range.clone());
                    break;
                }
                Err(status) if is_retryable(&status) && attempt < MAX_EXPORT_RETRIES => {
                    let delay = backoff.next_delay();
                    tracing::warn!(
                        grpc_status_code = ?status.code(),
                        error = status.message(),
                        endpoint = %target.endpoint,
                        ?signal,
                        attempt,
                        retry_in = ?delay,
                        "retryable otlp export error"
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(status) => {
                    instrumentation.emit(OtlpExportFailed {
                        signal,
                        code: status.code().into(),
                        error: status.message().to_string(),
                        record_count,
                        attempt,
                        endpoint: target.endpoint.clone(),
                    });

                    settle(ExportOutcome {
                        delivered: 0,
                        failed: range.len(),
                    });

                    break;
                }
            }
        }
    }
}

/// Items of one finished [`export_items`] range, by outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ExportOutcome {
    /// Items the receiver acknowledged.
    pub(crate) delivered: usize,

    /// Items the receiver rejected or that were dropped after a failed send.
    pub(crate) failed: usize,
}

/// Drains `queue` to `target` for one signal for as long as the task runs.
///
/// Whenever the queue is notified, an export finishes, or `flush_interval`
/// elapses, the drain starts an export for every full batch in the queue while
/// fewer than `max_concurrent_exports` are in flight. Each export runs as its
/// own task, so building and encoding requests uses several worker threads. A
/// partial batch is sent when `flush_interval` elapses without a full one.
/// Metric keys keep their latest complete observation until that batch is sent;
/// logs retain every staged event. Each queue pass consumes at most `batch_size`
/// entries so repeated replacements cannot prevent a return to the select loop.
/// Exports share one connection, which is replaced when the target's TLS
/// material is reloaded. Queue storage is converted to export items after
/// removal, so compact metric entries do not change batching or retries.
///
/// Once `flush_token` is cancelled, the drain stops reloading TLS material,
/// exports everything queued in batches without waiting for `flush_interval`,
/// still within `max_concurrent_exports`, and returns when those exports
/// finish. A drain that has not connected stops retrying and returns without
/// exporting. `counts` records the export items staged into batches, and
/// their outcomes once each export finishes.
async fn run_drain<K, Q, E>(
    queue: Arc<DedupQueue<K, Q>>,
    target: OtlpTargetConfig,
    signal: OtlpSignal,
    flush_token: CancellationToken,
    counts: DeliveryCounts,
    make_export: impl Fn(Channel) -> E,
    instrumentation: carbide_instrument::Instrumentation,
) where
    K: Eq + Hash + Clone,
    Q: IntoExportItem<E::Item>,
    E: OtlpExport + Clone + Send + 'static,
    E::Item: Send + Sync + 'static,
{
    let target = Arc::new(target);
    let Some(channel) = connect(&target, signal, &flush_token).await else {
        return;
    };

    let mut export = make_export(channel);
    let mut batch = Vec::with_capacity(target.batch_size);
    let mut metric_indices = HashMap::new();
    let mut interval = tokio::time::interval(target.flush_interval);

    // Non-TLS targets use the default only to construct a dormant interval;
    // the select guard below disables reloads for them. Start after one full
    // period and delay missed ticks so stalled drains do not initiate a
    // burst of replacement connections when they resume.
    let tls_reload_period = target
        .tls
        .as_ref()
        .map_or(OtlpTlsConfig::DEFAULT_RELOAD_INTERVAL, |tls| {
            tls.reload_interval
        });
    let mut tls_reload_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + tls_reload_period,
        tls_reload_period,
    );
    tls_reload_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut in_flight = JoinSet::new();
    let mut flushing = false;
    loop {
        let mut flush_partial = false;
        tokio::select! {
            () = flush_token.cancelled(), if !flushing => flushing = true,
            Some(result) = in_flight.join_next(), if !in_flight.is_empty() => {
                if let Err(error) = result {
                    tracing::error!(%error, endpoint = %target.endpoint, ?signal, "otlp export task failed");
                }
            }
            () = queue.notified(), if in_flight.len() < target.max_concurrent_exports => {}
            _ = interval.tick() => flush_partial = true,
            _ = tls_reload_interval.tick(), if target.tls.is_some() && !flushing => {
                match flush_token.run_until_cancelled(connect_replacement_target(&target)).await {
                    None => flushing = true,
                    Some(Ok(channel)) => {
                        export = make_export(channel);
                        tracing::debug!(
                            endpoint = %target.endpoint,
                            ?signal,
                            "refreshed otlp target TLS material"
                        );
                    }
                    Some(Err(error)) => {
                        tracing::warn!(
                            ?error,
                            endpoint = %target.endpoint,
                            ?signal,
                            "failed to reload otlp target TLS material, keeping current client"
                        );
                    }
                }
            }
        }

        while in_flight.len() < target.max_concurrent_exports {
            let staged = batch.len();
            drain_batch(
                std::iter::from_fn(|| queue.pop()),
                &mut batch,
                (signal == OtlpSignal::Metrics).then_some(&mut metric_indices),
                target.batch_size,
            );

            counts.start(batch.len() - staged);
            let full = batch.len() >= target.batch_size;
            let send_partial = (flush_partial || flushing) && !batch.is_empty();
            if !full && !send_partial {
                break;
            }
            let ready = std::mem::replace(&mut batch, Vec::with_capacity(target.batch_size));
            metric_indices.clear();
            in_flight.spawn(export_batch(
                export.clone(),
                ready,
                counts.clone(),
                target.clone(),
                signal,
                instrumentation.clone(),
            ));

            // A flush keeps draining after a partial batch: replacements can
            // end a pass before the queue is empty.
            if !full && !flushing {
                break;
            }
            interval.reset();
        }

        // The pass above stops early only when exports are saturated, so with
        // none in flight the queue and staging batch are both empty.
        if flushing && in_flight.is_empty() {
            return;
        }
    }
}

async fn export_batch<E: OtlpExport>(
    mut export: E,
    batch: Vec<E::Item>,
    counts: DeliveryCounts,
    target: Arc<OtlpTargetConfig>,
    signal: OtlpSignal,
    instrumentation: carbide_instrument::Instrumentation,
) {
    export_items(
        &mut export,
        &batch,
        &target,
        signal,
        &instrumentation,
        |outcome| {
            counts.finish(
                outcome.delivered + outcome.failed,
                outcome.delivered,
                outcome.failed,
            );
        },
    )
    .await;
}

/// Tops `batch` up to `batch_size`, consuming at most that many queue entries.
///
/// With `metric_indices`, an existing key replaces its complete observation;
/// `None` preserves the order and multiplicity of staged logs. The caller keeps
/// the index across partial drains and clears it when taking the batch to export.
fn drain_batch<K: Eq + Hash, Q: IntoExportItem<V>, V>(
    entries: impl Iterator<Item = (K, Q)>,
    batch: &mut Vec<V>,
    mut metric_indices: Option<&mut HashMap<K, usize>>,
    batch_size: usize,
) {
    let mut entries = entries.take(batch_size);
    while batch.len() < batch_size {
        match entries.next() {
            Some((key, value)) => {
                let value = value.into_export_item();
                // Two staged readings for one metric would become two points
                // with the same export timestamp.
                if let Some(indices) = metric_indices.as_deref_mut() {
                    match indices.entry(key) {
                        Entry::Occupied(index) => {
                            batch[*index.get()] = value;
                            continue;
                        }
                        Entry::Vacant(index) => {
                            index.insert(batch.len());
                        }
                    }
                }
                batch.push(value);
            }
            None => break,
        }
    }
}

/// Converts a queue's retained representation into an export batch item.
trait IntoExportItem<T> {
    fn into_export_item(self) -> T;
}

impl<T> IntoExportItem<T> for T {
    fn into_export_item(self) -> T {
        self
    }
}

impl<T> IntoExportItem<T> for Box<T> {
    fn into_export_item(self) -> T {
        *self
    }
}

/// Connects to `target`, retrying with backoff until it succeeds.
///
/// Returns `None` instead of retrying once `flush_token` is cancelled; an
/// attempt already in progress still completes.
async fn connect(
    target: &OtlpTargetConfig,
    signal: OtlpSignal,
    flush_token: &CancellationToken,
) -> Option<Channel> {
    let mut backoff = ExponentialBackoff::new(&BackoffConfig {
        initial: Duration::from_secs(1),
        max: Duration::from_secs(30),
    });

    loop {
        let endpoint = match target_endpoint(target).await {
            Ok(endpoint) => endpoint,
            Err(error) => {
                let delay = backoff.next_delay();
                tracing::warn!(
                    ?error,
                    endpoint = %target.endpoint,
                    ?signal,
                    retry_in = ?delay,
                    "failed to configure otlp target connection"
                );

                flush_token
                    .run_until_cancelled(tokio::time::sleep(delay))
                    .await?;

                continue;
            }
        };

        match endpoint.connect().await {
            Ok(channel) => {
                tracing::info!(endpoint = %target.endpoint, ?signal, "connected to otlp target");
                return Some(channel);
            }
            Err(error) => {
                let delay = backoff.next_delay();
                tracing::warn!(
                    ?error,
                    endpoint = %target.endpoint,
                    ?signal,
                    retry_in = ?delay,
                    "failed to connect to otlp target"
                );

                flush_token
                    .run_until_cancelled(tokio::time::sleep(delay))
                    .await?;
            }
        }
    }
}

/// Queues both halves of `range` so its first half is sent next.
fn push_halves(pending: &mut Vec<Range<usize>>, range: Range<usize>) {
    let middle = range.start + range.len() / 2;
    pending.push(middle..range.end);
    pending.push(range.start..middle);
}

fn is_retryable(status: &tonic::Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::Unavailable
            | tonic::Code::DeadlineExceeded
            | tonic::Code::ResourceExhausted
            | tonic::Code::Aborted
            | tonic::Code::Internal
    )
}

pub use opentelemetry_proto::tonic::collector::logs::v1 as collector_logs;
pub use opentelemetry_proto::tonic::collector::metrics::v1 as collector_metrics;
pub use opentelemetry_proto::tonic::common::v1 as common;
pub use opentelemetry_proto::tonic::logs::v1 as logs;
pub use opentelemetry_proto::tonic::metrics::v1 as metrics;
pub use opentelemetry_proto::tonic::resource::v1 as resource;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::{Duration, SystemTime};

    use carbide_instrument::testing::{MetricsCapture, capture_logs};
    use carbide_test_support::Outcome::Yields;
    use carbide_test_support::{Case, check_cases_async, value_scenarios};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use super::{
        OtlpExport, OtlpExportFailed, OtlpSignal, connect_replacement_target_with_timeout,
        drain_batch, export_items, target_endpoint,
    };
    use crate::HealthError;
    use crate::config::OtlpTargetConfig;
    use crate::endpoint::BmcAddr;
    use crate::otlp::common::any_value;
    use crate::otlp::convert::build_queued_metrics_export_request;
    use crate::otlp::metrics::{metric, number_data_point};
    use crate::sink::otlp::QueuedMetric;
    use crate::sink::{EventContext, MetricSample, MetricSemantics};

    #[test]
    fn partial_metric_batch_request_keeps_latest_complete_observation() {
        let context = EventContext {
            endpoint_key: "switch".to_string(),
            addr: BmcAddr {
                ip: "192.0.2.1".parse().unwrap(),
                port: None,
                mac: None,
            },
            collector_type: "nvue_gnmi",
            metadata: None,
            rack_id: None,
            labels: Default::default(),
        };
        let sample = |key: &str, value, semantics| {
            (
                key.to_string(),
                QueuedMetric::Owned(Box::new((
                    context.clone(),
                    MetricSample {
                        key: key.to_string(),
                        name: "nvue_gnmi".to_string(),
                        metric_type: "packets".to_string(),
                        unit: "count".to_string(),
                        value,
                        semantics,
                        labels: vec![("interface_name".into(), key.to_string())],
                        context: None,
                    },
                ))),
            )
        };
        let counter = |start| MetricSemantics::CumulativeCounter {
            description: "Number of packets reported by the interface",
            start_time: Some(SystemTime::UNIX_EPOCH + Duration::from_nanos(start)),
        };
        let mut batch = Vec::new();
        let mut metric_indices = HashMap::new();

        drain_batch(
            [
                sample("swp1", 100.0, counter(100)),
                sample("swp2", 20.0, MetricSemantics::Gauge),
            ]
            .into_iter(),
            &mut batch,
            Some(&mut metric_indices),
            3,
        );
        assert_eq!(batch.len(), 2);

        // The first reading has left the queue, but its batch has not flushed.
        // A device reset supplies a lower value and a newer accumulation start.
        let mut replacements = [
            sample("swp1", 3.0, counter(200)),
            sample("swp3", 30.0, MetricSemantics::Gauge),
            sample("swp4", 40.0, MetricSemantics::Gauge),
        ]
        .into_iter();
        drain_batch(
            replacements.by_ref(),
            &mut batch,
            Some(&mut metric_indices),
            3,
        );
        assert_eq!(replacements.next().unwrap().0, "swp4");

        let request = build_queued_metrics_export_request(&batch, 300, "health");
        assert_eq!(request.resource_metrics.len(), 1);
        let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 2);

        let exported_points = |(name, expected_counter): (&str, bool)| {
            let metric = metrics.iter().find(|metric| metric.name == name).unwrap();
            let points = match (expected_counter, metric.data.as_ref()) {
                (false, Some(metric::Data::Gauge(gauge))) => &gauge.data_points,
                (true, Some(metric::Data::Sum(sum))) => &sum.data_points,
                _ => panic!("unexpected metric type for {name}"),
            };
            points
                .iter()
                .map(|point| {
                    let interface = point
                        .attributes
                        .iter()
                        .find(|attribute| attribute.key == "interface_name")
                        .unwrap();
                    let Some(any_value::Value::StringValue(key)) =
                        &interface.value.as_ref().unwrap().value
                    else {
                        panic!("interface label must be a string");
                    };
                    let Some(number_data_point::Value::AsDouble(value)) = point.value else {
                        panic!("metric point must contain a double");
                    };
                    (
                        key.as_str(),
                        value,
                        point.start_time_unix_nano,
                        point.time_unix_nano,
                    )
                })
                .collect::<Vec<_>>()
        };
        value_scenarios!(run = exported_points;
            "legacy gauge keeps latest reading and unrelated series" {
                ("health_nvue_gnmi_packets_count", false) =>
                    vec![("swp1", 3.0, 0, 300), ("swp2", 20.0, 0, 300), ("swp3", 30.0, 0, 300)]
            }
            "counter alias keeps the replacement accumulation start" {
                ("health_nvue_gnmi_packets_count_total", true) =>
                    vec![("swp1", 3.0, 200, 300)]
            }
        );
    }

    #[test]
    fn metric_batch_limits_replacement_work_per_drain() {
        let mut queue = (1..=5).map(|value| ("metric", value));
        let mut batch = Vec::new();
        let mut metric_indices = HashMap::new();

        drain_batch(queue.by_ref(), &mut batch, Some(&mut metric_indices), 3);

        assert_eq!(batch, [3]);
        assert_eq!(queue.next(), Some(("metric", 4)));
    }

    #[tokio::test]
    async fn https_target_without_tls_profile_starts_tls_handshake()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;

        let target = OtlpTargetConfig {
            endpoint: format!("https://{address}"),
            tls: None,
            batch_size: 1,
            queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
            max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
            max_concurrent_exports: OtlpTargetConfig::DEFAULT_MAX_CONCURRENT_EXPORTS,
            metric_queue_shards: None,
            flush_interval: Duration::from_secs(1),
            include_diagnostics: false,
            include_alert_details: false,
        };

        let endpoint = target_endpoint(&target).await?;

        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await?;
            let mut content_type = [0_u8; 1];

            stream.read_exact(&mut content_type).await?;

            Ok::<_, std::io::Error>(content_type[0])
        });

        let _connect_result = timeout(Duration::from_secs(1), endpoint.connect()).await?;

        let content_type = timeout(Duration::from_secs(1), peer).await??;

        assert_eq!(
            content_type?, 0x16,
            "connection must start with a TLS record"
        );

        Ok(())
    }

    #[tokio::test]
    async fn replacement_connection_times_out_without_tls_handshake()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel::<()>();

        let target = OtlpTargetConfig {
            endpoint: format!("https://{address}"),
            tls: None,
            batch_size: 1,
            queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
            max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
            max_concurrent_exports: OtlpTargetConfig::DEFAULT_MAX_CONCURRENT_EXPORTS,
            metric_queue_shards: None,
            flush_interval: Duration::from_secs(1),
            include_diagnostics: false,
            include_alert_details: false,
        };

        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await?;

            accepted_tx
                .send(())
                .map_err(|_| std::io::Error::other("replacement connection task stopped"))?;

            let _ = release_rx.await;

            drop(stream);

            Ok::<_, std::io::Error>(())
        });

        let replacement = tokio::spawn(async move {
            connect_replacement_target_with_timeout(&target, Duration::from_millis(100)).await
        });

        accepted_rx.await?;

        let result = replacement.await?;

        drop(release_tx);
        peer.await??;

        assert!(
            matches!(result, Err(HealthError::GenericError(message)) if message.contains("timed out connecting replacement channel"))
        );

        Ok(())
    }

    /// A dropped logs batch writes one ERROR line and ticks the counter's
    /// logs-signal series, labelled with the gRPC status code.
    #[test]
    fn otlp_export_failure_logs_error_and_ticks_counter() {
        let metrics = MetricsCapture::owned();
        let logs = capture_logs(|| {
            metrics.instrumentation().emit(OtlpExportFailed {
                signal: OtlpSignal::Logs,
                code: tonic::Code::Unavailable.into(),
                error: "connection refused".to_string(),
                record_count: 17,
                attempt: 5,
                endpoint: "http://localhost:4317".to_string(),
            });
        });

        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].level, tracing::Level::ERROR);
        assert_eq!(logs[0].message, "otlp export failed, dropping batch");
        assert_eq!(
            metrics.counter_delta(
                "carbide_health_otlp_export_failures_total",
                &[("signal", "logs"), ("code", "unavailable")],
            ),
            1.0
        );
    }

    /// The metrics drain counts on its own signal series, and multi-word
    /// gRPC codes render as snake_case label values.
    #[test]
    fn otlp_metrics_export_failure_counts_on_the_metrics_signal_series() {
        let metrics = MetricsCapture::owned();
        metrics.instrumentation().emit(OtlpExportFailed {
            signal: OtlpSignal::Metrics,
            code: tonic::Code::DeadlineExceeded.into(),
            error: "deadline exceeded".to_string(),
            record_count: 3,
            attempt: 0,
            endpoint: "http://localhost:4317".to_string(),
        });

        assert_eq!(
            metrics.counter_delta(
                "carbide_health_otlp_export_failures_total",
                &[("signal", "metrics"), ("code", "deadline_exceeded")],
            ),
            1.0
        );
    }

    /// Items are their encoded sizes in bytes; every request the target sees
    /// is recorded.
    struct FakeExport {
        reject_multi_item_requests: bool,
        /// Answer the first attempt of every distinct request `UNAVAILABLE`.
        fail_first_attempt: bool,
        failure: Option<tonic::Code>,
        sent: Vec<Vec<usize>>,
    }

    impl OtlpExport for FakeExport {
        type Item = usize;
        type Request = Vec<usize>;

        fn build(&self, items: &[usize], _observed_nanos: u64) -> Vec<usize> {
            items.to_vec()
        }

        fn record_count(request: &Vec<usize>) -> usize {
            request.len()
        }

        fn encoded_len(request: &Vec<usize>) -> usize {
            request.iter().sum()
        }

        async fn send(
            &mut self,
            request: Vec<usize>,
        ) -> Result<super::OtlpExportResponse, tonic::Status> {
            let rejected = self.reject_multi_item_requests && request.len() > 1;
            let first_attempt = !self.sent.contains(&request);

            self.sent.push(request);

            if let Some(code) = self.failure {
                return Err(tonic::Status::new(code, "collector rejected export"));
            }

            if rejected {
                return Err(tonic::Status::resource_exhausted("message too large"));
            }
            if self.fail_first_attempt && first_attempt {
                return Err(tonic::Status::unavailable("collector restarting"));
            }

            Ok(super::OtlpExportResponse::default())
        }
    }

    struct ExportCase {
        items: Vec<usize>,
        reject_multi_item_requests: bool,
        fail_first_attempt: bool,
    }

    async fn requests_sent(case: ExportCase) -> Result<Vec<Vec<usize>>, std::convert::Infallible> {
        Ok(run_export(case).await.0)
    }

    /// Runs `export_items` against a fake target that accepts at most 10
    /// bytes, returning every request it saw and the (virtual) time it took.
    async fn run_export(case: ExportCase) -> (Vec<Vec<usize>>, Duration) {
        let metrics = MetricsCapture::owned();

        let mut export = FakeExport {
            reject_multi_item_requests: case.reject_multi_item_requests,
            fail_first_attempt: case.fail_first_attempt,
            failure: None,
            sent: Vec::new(),
        };
        let target = OtlpTargetConfig {
            endpoint: "http://collector.example:4317".to_string(),
            tls: None,
            batch_size: 512,
            queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
            max_request_bytes: 10,
            max_concurrent_exports: 1,
            metric_queue_shards: None,
            flush_interval: Duration::from_secs(2),
            include_diagnostics: false,
            include_alert_details: false,
        };

        let started = tokio::time::Instant::now();
        let mut outcome = super::ExportOutcome::default();

        export_items(
            &mut export,
            &case.items,
            &target,
            OtlpSignal::Logs,
            metrics.instrumentation(),
            |range| {
                outcome.delivered += range.delivered;
                outcome.failed += range.failed;
            },
        )
        .await;

        assert_eq!(
            outcome,
            super::ExportOutcome {
                delivered: case.items.len(),
                failed: 0,
            },
            "splitting and retries must settle each record once",
        );

        assert_eq!(
            metrics.counter_delta(
                "carbide_health_otlp_egress_records_total",
                &[("target", &target.endpoint), ("signal", "logs")],
            ),
            case.items.len() as f64,
            "splitting and retries must count each acknowledged record once",
        );

        (export.sent, started.elapsed())
    }

    #[test]
    fn export_response_counts_only_acknowledged_records() {
        let metrics = MetricsCapture::owned();

        let target = OtlpTargetConfig {
            endpoint: "http://response-accounting.example:4317".to_string(),
            tls: None,
            batch_size: 512,
            queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
            max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
            max_concurrent_exports: 1,
            metric_queue_shards: None,
            flush_interval: Duration::from_secs(2),
            include_diagnostics: false,
            include_alert_details: false,
        };

        for (scenario, rejected_records, error_message, accepted, warning) in [
            ("full success", 0, "", 3.0, false),
            ("warning only", 0, "receiver warning", 3.0, true),
            ("partial rejection", 1, "rejected one", 2.0, true),
            ("full rejection", 3, "rejected all", 0.0, true),
            ("negative count", -1, "invalid", 0.0, true),
            ("excess count", 4, "invalid", 0.0, true),
        ] {
            let labels = [("target", target.endpoint.as_str()), ("signal", "logs")];

            let before = metrics.counter_delta("carbide_health_otlp_egress_records_total", &labels);

            let response = super::OtlpExportResponse {
                rejected_records,
                error_message: error_message.to_string(),
            };

            let mut acknowledged = None;

            let logs = capture_logs(|| {
                acknowledged =
                    Some(response.record(&target, OtlpSignal::Logs, 3, metrics.instrumentation()));
            });

            assert_eq!(
                metrics.counter_delta("carbide_health_otlp_egress_records_total", &labels) - before,
                accepted,
                "{scenario}",
            );

            assert_eq!(acknowledged, Some(accepted as usize), "{scenario}");

            assert_eq!(!logs.is_empty(), warning, "{scenario}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_exports_do_not_count_as_acknowledged() {
        let metrics = MetricsCapture::owned();

        let target = OtlpTargetConfig {
            endpoint: "http://failed-export.example:4317".to_string(),
            tls: None,
            batch_size: 512,
            queue_capacity: OtlpTargetConfig::DEFAULT_QUEUE_CAPACITY,
            max_request_bytes: OtlpTargetConfig::DEFAULT_MAX_REQUEST_BYTES,
            max_concurrent_exports: 1,
            metric_queue_shards: None,
            flush_interval: Duration::from_secs(2),
            include_diagnostics: false,
            include_alert_details: false,
        };

        for (code, attempts) in [
            (tonic::Code::InvalidArgument, 1),
            (tonic::Code::Unavailable, 6),
        ] {
            let mut export = FakeExport {
                reject_multi_item_requests: false,
                fail_first_attempt: false,
                failure: Some(code),
                sent: Vec::new(),
            };

            let mut outcomes = Vec::new();

            export_items(
                &mut export,
                &[1, 2, 3],
                &target,
                OtlpSignal::Logs,
                metrics.instrumentation(),
                |outcome| outcomes.push(outcome),
            )
            .await;

            assert_eq!(export.sent.len(), attempts, "{code:?}");

            assert_eq!(
                outcomes,
                [super::ExportOutcome {
                    delivered: 0,
                    failed: 3,
                }],
                "{code:?}",
            );

            assert_eq!(
                metrics.counter_delta(
                    "carbide_health_otlp_egress_records_total",
                    &[("target", &target.endpoint), ("signal", "logs")],
                ),
                0.0,
                "{code:?}",
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn export_items_bounds_request_size_cases() {
        check_cases_async(
            [
                Case {
                    scenario: "batch within the limit is sent whole",
                    input: ExportCase {
                        items: vec![3, 3, 4],
                        reject_multi_item_requests: false,
                        fail_first_attempt: false,
                    },
                    expect: Yields(vec![vec![3, 3, 4]]),
                },
                Case {
                    scenario: "oversized batch is halved until each part fits, in order",
                    input: ExportCase {
                        items: vec![6, 7, 8],
                        reject_multi_item_requests: false,
                        fail_first_attempt: false,
                    },
                    expect: Yields(vec![vec![6], vec![7], vec![8]]),
                },
                Case {
                    scenario: "single item over the limit is still sent",
                    input: ExportCase {
                        items: vec![20],
                        reject_multi_item_requests: false,
                        fail_first_attempt: false,
                    },
                    expect: Yields(vec![vec![20]]),
                },
                Case {
                    scenario: "batch rejected as resource exhausted is halved",
                    input: ExportCase {
                        items: vec![1, 2, 3],
                        reject_multi_item_requests: true,
                        fail_first_attempt: false,
                    },
                    expect: Yields(vec![vec![1, 2, 3], vec![1], vec![2, 3], vec![2], vec![3]]),
                },
            ],
            requests_sent,
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn export_items_retry_timing() {
        struct TimingCase {
            scenario: &'static str,
            input: ExportCase,
            expect: std::ops::Range<Duration>,
        }

        for case in [
            TimingCase {
                scenario: "a batch rejected as resource exhausted is split without waiting",
                input: ExportCase {
                    items: vec![1, 2, 3],
                    reject_multi_item_requests: true,
                    fail_first_attempt: false,
                },
                expect: Duration::ZERO..Duration::from_nanos(1),
            },
            TimingCase {
                // Each range waits one fresh 100-200 ms first delay; a backoff
                // shared across ranges would wait at least 700 ms.
                scenario: "each range starts its own backoff",
                input: ExportCase {
                    items: vec![6, 7, 8],
                    reject_multi_item_requests: false,
                    fail_first_attempt: true,
                },
                expect: Duration::from_millis(300)..Duration::from_millis(600),
            },
        ] {
            let (_sent, elapsed) = run_export(case.input).await;
            assert!(
                case.expect.contains(&elapsed),
                "{}: took {elapsed:?}, expected {:?}",
                case.scenario,
                case.expect
            );
        }
    }
}
