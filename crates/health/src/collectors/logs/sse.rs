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

use std::any::Any;
use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use nv_redfish::ServiceRoot;
use nv_redfish::core::{Bmc, BmcError as _, BmcErrorClass, EntityTypeRef, NavProperty, ODataId};
use nv_redfish::event_service::{Event, EventDestination, EventStreamPayload, SubscriptionType};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::diagnostic::{
    DiagnosticPayload, make_diagnostic_record, nullable_ref, nullable_str, redfish_enum_string,
};
use super::redfish::{
    RedfishLogFields, RedfishSeverity, add_redfish_analyzer_attributes, event_diagnostic_is_cper,
    nvidia_error_id, push_message_identity, redfish_event_type_string, redfish_log_type,
};
use crate::HealthError;
use crate::bmc::BmcClient;
use crate::collectors::inventory::{
    EntityInventory, GpuIdentity, SharedInventory, normalize_odata_id,
};
use crate::collectors::runtime::{
    CloseReason, EventStream, OpenedDestination, SseOpenError, StreamingCollector,
    StreamingConnectResult, open_sse_stream,
};
use crate::config::SseLogConfig;
use crate::endpoint::BmcEndpoint;
use crate::metrics::MetricLabel;
use crate::sink::{CollectorEvent, LogRecord};

const EVENT_RECORD_RESOLUTION_TIMEOUT: Duration = Duration::from_secs(10);
const EVENT_RECORD_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const EVENT_RECORD_RETRY_MAX_BACKOFF: Duration = Duration::from_secs(1);

/// A stream that ends empty this soon after an open that created no destination
/// reads as a BMC at its SSE subscription cap.
const EARLY_END_WINDOW: Duration = Duration::from_secs(10);
/// Minimum spacing between cap warnings, and between `reap_on_cap` sweeps.
const CAP_WARNING_INTERVAL: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, carbide_instrument::LabelValue)]
enum EventRecordResolutionFailure {
    Fetch,
    Timeout,
}

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "redfish_sse_event_record_resolution_failed",
    metric_name = "carbide_health_redfish_sse_event_record_resolution_failures_total",
    component = "nico-hardware-health",
    log = warn,
    metric = counter,
    message = "failed to resolve Redfish SSE event record",
    describe = "Number of Redfish SSE event records dropped after a referenced record could not be resolved, by failure reason."
)]
struct EventRecordResolutionFailed {
    #[label]
    reason: EventRecordResolutionFailure,
    #[context]
    odata_id: String,
    #[context]
    error: String,
}

/// What closing an SSE stream did to the `EventDestination` it opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, carbide_instrument::LabelValue)]
enum SseCloseOutcome {
    SocketOnly,
    Deleted,
    AlreadyGone,
    DeleteFailed,
    TimedOut,
}

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "redfish_sse_subscription_closed",
    metric_name = "carbide_health_redfish_sse_subscription_close_total",
    component = "nico-hardware-health",
    log = debug,
    metric = counter,
    message = "closed a Redfish SSE subscription",
    describe = "Number of Redfish SSE streams closed, by what happened to the EventDestination each opened."
)]
struct SseSubscriptionClosed {
    #[label]
    outcome: SseCloseOutcome,
    #[context]
    odata_id: String,
    #[context]
    endpoint_address: String,
    #[context]
    error: String,
}

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "redfish_sse_capacity_exhausted",
    metric_name = "carbide_health_redfish_sse_capacity_exhausted_total",
    component = "nico-hardware-health",
    log = warn,
    metric = counter,
    message = "BMC SSE subscription cap reached; stale SSE EventDestinations may need DELETE (or set [collectors.logs.sse] reap_on_cap)",
    describe = "Number of SSE subscription cap warnings, rate limited to one per BMC per 30 minutes while the cap persists."
)]
struct SseCapacityExhausted {
    #[context]
    endpoint_address: String,
    #[context]
    sse_destinations: String,
    #[context]
    sse_destination_count: usize,
    #[context]
    tracked_destination: String,
}

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "redfish_sse_subscriptions_reaped",
    metric_name = "carbide_health_redfish_sse_subscriptions_reaped_total",
    component = "nico-hardware-health",
    log = warn,
    metric = counter,
    message = "deleted an SSE EventDestination on a BMC at its subscription cap",
    describe = "Number of SSE EventDestinations the reap_on_cap sweep tried to delete on BMCs at their SSE subscription cap, by outcome."
)]
struct SseSubscriptionReaped {
    #[label]
    outcome: SseCloseOutcome,
    #[context]
    odata_id: String,
    #[context]
    endpoint_address: String,
    #[context]
    error: String,
}

/// Returns the outcome with the error of a failed DELETE. A task the BMC
/// returns for the DELETE is not polled.
async fn delete_destination<B: Bmc>(
    destination: EventDestination<B>,
    timeout: Duration,
) -> (SseCloseOutcome, String) {
    match tokio::time::timeout(timeout, destination.delete()).await {
        Ok(Ok(_)) => (SseCloseOutcome::Deleted, String::new()),
        Ok(Err(nv_redfish::Error::Bmc(cause)))
            if cause.error_class() == BmcErrorClass::HttpResponse { status: 404 } =>
        {
            (SseCloseOutcome::AlreadyGone, String::new())
        }
        Ok(Err(error)) => (SseCloseOutcome::DeleteFailed, error.to_string()),
        Err(_) => (SseCloseOutcome::TimedOut, String::new()),
    }
}

/// Configuration for the Redfish SSE log collector.
pub struct SseLogCollectorConfig<B: Bmc> {
    /// Destination for subscription and event-record resolution metrics.
    /// Retain its provider until the collector stops.
    pub instrumentation: carbide_instrument::Instrumentation,
    /// Attach Redfish diagnostic payloads to emitted log records.
    pub include_diagnostics: bool,

    /// Bounds event-record resolution to the endpoint Redfish operation limit.
    pub request_concurrency: NonZeroUsize,

    /// Entity inventory used to resolve `origin_of_condition` to the GPU
    /// currently occupying that chassis slot. `None` disables enrichment.
    pub(crate) gpu_inventory: Option<SharedInventory<B>>,

    /// Deadline for deleting the `EventDestination` a closed stream opened, and
    /// for each cap diagnosis, including its `reap_on_cap` sweep.
    pub close_timeout: Duration,

    /// Idle time before checking an identified subscription.
    pub(crate) subscription_idle_interval: Duration,

    /// Deadline for verification, including admission.
    pub(crate) subscription_verification_timeout: Duration,

    /// Delete every SSE destination on a BMC at its cap, at most once per 30 minutes.
    pub reap_on_cap: bool,
}

enum SseDestination<B: Bmc> {
    Tracked(EventDestination<B>),
    Missing(ODataId),
}

/// Collects Redfish event logs over server-sent events (SSE).
///
/// With a [`BmcClient`], checks an identified subscription after the configured
/// idle interval. A missing subscription ends the stream for reconnect.
pub struct SseLogCollector<B: Bmc> {
    instrumentation: carbide_instrument::Instrumentation,
    bmc: Arc<B>,
    endpoint: Arc<BmcEndpoint>,
    include_diagnostics: bool,
    request_concurrency: usize,
    gpu_inventory: Option<SharedInventory<B>>,
    close_timeout: Duration,
    subscription_idle_interval: Duration,
    subscription_verification_timeout: Duration,
    reap_on_cap: bool,
    destination: Option<SseDestination<B>>,
    none_created: bool,
    undeleted_destination: Option<String>,
    last_cap_warning: Option<Instant>,
    last_sweep: Option<Instant>,
}

impl<B: Bmc + 'static> SseLogCollector<B> {
    async fn report_capacity_exhausted(&mut self) {
        let recent =
            |last: Option<Instant>| last.is_some_and(|at| at.elapsed() < CAP_WARNING_INTERVAL);

        let warn = !recent(self.last_cap_warning);
        let sweep = self.reap_on_cap && !recent(self.last_sweep);

        if !warn && !sweep {
            return;
        }

        // Listing and every sweep DELETE share one deadline.
        let deadline = Instant::now() + self.close_timeout;

        let listed = tokio::time::timeout_at(deadline, async {
            let root = ServiceRoot::new(Arc::clone(&self.bmc)).await.ok()?;

            root.event_service().await.ok()??.subscriptions().await.ok()
        })
        .await;

        let Ok(Some(listed)) = listed else {
            return;
        };

        let sse: Vec<EventDestination<B>> = listed
            .into_iter()
            .filter(|listed| listed.subscription_type() == Some(SubscriptionType::Sse))
            .collect();

        let ids: Vec<String> = sse
            .iter()
            .map(|listed| listed.raw().odata_id().to_string())
            .collect();

        self.undeleted_destination = self
            .undeleted_destination
            .take()
            .filter(|id| ids.contains(id));

        if sse.is_empty() {
            return;
        }

        let endpoint_address = format!("{:?}", self.endpoint.addr);

        if warn {
            self.last_cap_warning = Some(Instant::now());

            self.instrumentation.emit(SseCapacityExhausted {
                endpoint_address: endpoint_address.clone(),
                sse_destination_count: ids.len(),
                sse_destinations: ids.join(","),
                tracked_destination: self.undeleted_destination.clone().unwrap_or_default(),
            });
        }

        if !sweep {
            return;
        }

        // Set before deleting so a sweep the deadline cuts short still waits out the interval.
        self.last_sweep = Some(Instant::now());

        for (destination, odata_id) in sse.into_iter().zip(ids) {
            let remaining = deadline.saturating_duration_since(Instant::now());

            if remaining.is_zero() {
                break;
            }

            let (outcome, error) = delete_destination(destination, remaining).await;

            self.instrumentation.emit(SseSubscriptionReaped {
                outcome,
                odata_id,
                endpoint_address: endpoint_address.clone(),
                error,
            });
        }
    }
}

#[async_trait]
impl<B: Bmc + 'static> StreamingCollector<B> for SseLogCollector<B> {
    type Config = SseLogCollectorConfig<B>;

    fn new_runner(
        bmc: Arc<B>,
        endpoint: Arc<BmcEndpoint>,
        config: Self::Config,
    ) -> Result<Self, HealthError> {
        SseLogConfig::validate_subscription_timers(
            config.subscription_idle_interval,
            config.subscription_verification_timeout,
        )
        .map_err(HealthError::GenericError)?;

        Ok(Self {
            bmc,
            endpoint,
            instrumentation: config.instrumentation,
            include_diagnostics: config.include_diagnostics,
            request_concurrency: config.request_concurrency.get(),
            gpu_inventory: config.gpu_inventory,
            close_timeout: config.close_timeout,
            subscription_idle_interval: config.subscription_idle_interval,
            subscription_verification_timeout: config.subscription_verification_timeout,
            reap_on_cap: config.reap_on_cap,
            destination: None,
            none_created: false,
            undeleted_destination: None,
            last_cap_warning: None,
            last_sweep: None,
        })
    }

    async fn connect(&mut self) -> Result<StreamingConnectResult<'_>, HealthError> {
        let (sse_stream, opened) = match open_sse_stream(Arc::clone(&self.bmc)).await {
            Ok(opened) => opened,
            Err(error) => {
                // Only a refused SSE GET right after a successful listing points at the cap.
                let refused = matches!(
                    error,
                    SseOpenError::Open {
                        class: BmcErrorClass::HttpResponse { status: 503 },
                        before_listed: true,
                        ..
                    }
                );

                if refused {
                    self.report_capacity_exhausted().await;
                }

                return Err(error.into());
            }
        };

        self.none_created = matches!(opened, OpenedDestination::NoneCreated);

        self.destination = match opened {
            OpenedDestination::Identified(destination) => {
                Some(SseDestination::Tracked(destination))
            }
            OpenedDestination::NoneCreated | OpenedDestination::Unknown => None,
        };

        // A bmcweb open at the cap also succeeds, so only an identified destination
        // shows the cap has cleared.
        if self.destination.is_some() && self.last_cap_warning.take().is_some() {
            tracing::info!(endpoint_address = ?self.endpoint.addr, "BMC SSE subscription cap cleared");
        }

        let event_stream = map_event_stream(
            watch_subscription(
                sse_stream,
                self.bmc.as_ref(),
                &mut self.destination,
                self.subscription_idle_interval,
                self.subscription_verification_timeout,
            ),
            Arc::clone(&self.bmc),
            self.include_diagnostics,
            self.request_concurrency,
            self.gpu_inventory.clone(),
            self.instrumentation.clone(),
        );

        Ok(StreamingConnectResult::Connected(event_stream))
    }

    /// Deletes the stream's destination if it may still exist.
    async fn disconnect(&mut self, reason: CloseReason) {
        let endpoint_address = format!("{:?}", self.endpoint.addr);

        let Some(destination) = self.destination.take() else {
            self.instrumentation.emit(SseSubscriptionClosed {
                outcome: SseCloseOutcome::SocketOnly,
                odata_id: String::new(),
                endpoint_address,
                error: String::new(),
            });

            let early_end = matches!(
                reason,
                CloseReason::Ended { received: false, connected_for }
                    if connected_for < EARLY_END_WINDOW
            );

            if early_end && self.none_created {
                self.report_capacity_exhausted().await;
            }

            return;
        };

        let (outcome, odata_id, error) = match destination {
            SseDestination::Tracked(destination) => {
                let odata_id = destination.raw().odata_id().to_string();
                let (outcome, error) = delete_destination(destination, self.close_timeout).await;
                (outcome, odata_id, error)
            }
            SseDestination::Missing(id) => {
                (SseCloseOutcome::AlreadyGone, id.to_string(), String::new())
            }
        };

        if matches!(
            outcome,
            SseCloseOutcome::DeleteFailed | SseCloseOutcome::TimedOut
        ) {
            self.undeleted_destination = Some(odata_id.clone());
        }

        self.instrumentation.emit(SseSubscriptionClosed {
            outcome,
            odata_id,
            endpoint_address,
            error,
        });
    }

    fn collector_type(&self) -> &'static str {
        "sse_logs"
    }
}

fn watch_subscription<'a, B, S>(
    stream: S,
    bmc: &'a B,
    destination: &'a mut Option<SseDestination<B>>,
    idle_interval: Duration,
    verification_timeout: Duration,
) -> impl Stream<Item = Result<EventStreamPayload, HealthError>> + Send + 'a
where
    B: Bmc + 'static,
    S: Stream<Item = Result<EventStreamPayload, HealthError>> + Send + Unpin + 'a,
{
    let bmc = (bmc as &dyn Any).downcast_ref::<BmcClient>();
    let verify_at = Instant::now() + idle_interval;

    futures::stream::try_unfold(
        (stream, destination, verify_at),
        move |(mut stream, destination, mut verify_at)| async move {
            let item = loop {
                let (Some(bmc), Some(SseDestination::Tracked(active))) =
                    (bmc, destination.as_ref())
                else {
                    break stream.next().await;
                };

                let raw = active.raw();
                let id = raw.odata_id();
                let verify = async {
                    tokio::time::sleep_until(verify_at).await;

                    bmc.is_sse_subscription_missing(id, Instant::now() + verification_timeout)
                        .await
                };

                // Poll the stream first so activity cancels even an in-flight check.
                let missing = tokio::select! {
                    biased;
                    item = stream.next() => break item,
                    missing = verify => missing,
                };

                if missing {
                    *destination = Some(SseDestination::Missing(id.clone()));

                    return Err(HealthError::SseNotAvailable(format!(
                        "BMC removed SSE subscription {id}"
                    )));
                }

                verify_at = Instant::now() + idle_interval;
            };

            // Preserve upstream errors as items. The verification error ends the stream.
            Ok(item.map(|item| {
                if item.is_ok() {
                    verify_at = Instant::now() + idle_interval;
                }

                (item, (stream, destination, verify_at))
            }))
        },
    )
    .map(Result::flatten)
}

fn map_event_stream<'a, B, S>(
    sse_stream: S,
    bmc: Arc<B>,
    include_diagnostics: bool,
    request_concurrency: usize,
    gpu_inventory: Option<SharedInventory<B>>,
    instrumentation: carbide_instrument::Instrumentation,
) -> EventStream<'a>
where
    B: Bmc + 'static,
    S: futures::Stream<Item = Result<EventStreamPayload, HealthError>> + Send + 'a,
{
    let fetch_permits = Arc::new(Semaphore::new(request_concurrency));

    sse_stream
        .map(move |result| {
            let bmc = Arc::clone(&bmc);
            let fetch_permits = Arc::clone(&fetch_permits);
            let gpu_inventory = gpu_inventory.clone();
            let instrumentation = instrumentation.clone();
            async move {
                map_payload(
                    result,
                    bmc.as_ref(),
                    include_diagnostics,
                    fetch_permits.as_ref(),
                    gpu_inventory.as_ref(),
                    &instrumentation,
                )
                .await
            }
        })
        .buffered(request_concurrency)
        .flat_map(futures::stream::iter)
        .boxed()
}

async fn map_payload<B: Bmc>(
    result: Result<EventStreamPayload, HealthError>,
    bmc: &B,
    include_diagnostics: bool,
    fetch_permits: &Semaphore,
    gpu_inventory: Option<&SharedInventory<B>>,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Vec<Result<CollectorEvent, HealthError>> {
    match result {
        Ok(EventStreamPayload::Event(event)) => {
            event_to_logs(
                &event,
                bmc,
                include_diagnostics,
                fetch_permits,
                EVENT_RECORD_RESOLUTION_TIMEOUT,
                gpu_inventory,
                instrumentation,
            )
            .await
        }
        Ok(EventStreamPayload::MetricReport(_)) => Vec::new(),
        Err(e) => vec![Err(e)],
    }
}

/// Converts one Redfish SSE event into collector log events.
async fn event_to_logs<B: Bmc>(
    event: &Event,
    bmc: &B,
    include_diagnostics: bool,
    fetch_permits: &Semaphore,
    resolution_timeout: Duration,
    gpu_inventory: Option<&SharedInventory<B>>,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Vec<Result<CollectorEvent, HealthError>> {
    let deadline = tokio::time::Instant::now() + resolution_timeout;

    futures::future::join_all(
        event
            .events
            .iter()
            .map(|nav| resolve_event_record(nav, bmc, fetch_permits, deadline, instrumentation)),
    )
    .await
    .into_iter()
    .flatten()
    .map(|record| {
        let gpu = gpu_attributes_for_record(gpu_inventory, &record);
        Ok(record_to_log(&record, include_diagnostics, gpu))
    })
    .collect()
}

/// Resolves the GPU an event came from, against the current inventory snapshot.
///
/// A GPU event names its GPU by location rather than by identity, and the two
/// places it can do so need different lookups:
///
/// - `origin_of_condition` is a path (`/redfish/v1/Chassis/HGX_GPU_SXM_1`) that
///   survives a GPU swap while the silicon behind it changes.
/// - A driver event — the shape an Xid arrives in — reports the *baseboard* as
///   its origin and names the GPU only in its message arguments, so the origin
///   alone cannot identify it. See [`gpu_slot_from_message_args`].
///
/// Every step is best-effort. Non-GPU origins are common, and the snapshot is
/// absent until the first discovery pass completes; both degrade to an
/// unenriched record rather than a dropped one.
fn gpu_attributes_for_record<B: Bmc>(
    gpu_inventory: Option<&SharedInventory<B>>,
    record: &nv_redfish::schema::event::EventRecord,
) -> Vec<MetricLabel> {
    let Some(shared) = gpu_inventory else {
        return Vec::new();
    };
    let Some(snapshot) = shared.load_full() else {
        return Vec::new();
    };

    gpu_identity_by_origin(&snapshot, record)
        .or_else(|| gpu_identity_by_message_args(&snapshot, record))
        .map(|gpu| gpu.attributes())
        .unwrap_or_default()
}

/// GPU named by an event's `origin_of_condition`, when that path is a GPU.
fn gpu_identity_by_origin<'a, B: Bmc>(
    snapshot: &'a EntityInventory<B>,
    record: &nv_redfish::schema::event::EventRecord,
) -> Option<&'a GpuIdentity> {
    let odata_id = record.origin_of_condition.as_ref()?.odata_id.to_string();
    let origin_path = normalize_odata_id(&odata_id);

    snapshot
        .entities
        .iter()
        .find(|entity| entity.gpu_origin_path().as_deref() == Some(origin_path))
        .and_then(|entity| entity.gpu_identity())
}

/// GPU named in a driver event's message arguments.
///
/// Only consulted when the origin did not resolve, which is the case that
/// matters for Xid errors: they arrive with `MessageId`
/// `ResourceEvent.1.0.ResourceErrorsDetected` and the HGX baseboard as their
/// origin, so the GPU appears nowhere but the message.
fn gpu_identity_by_message_args<'a, B: Bmc>(
    snapshot: &'a EntityInventory<B>,
    record: &nv_redfish::schema::event::EventRecord,
) -> Option<&'a GpuIdentity> {
    let slot = gpu_slot_from_message_args(record.message_args.as_deref()?)?;

    snapshot
        .entities
        .iter()
        .filter(|entity| entity.gpu_identity().is_some())
        .find(|entity| entity.gpu_slot_id().as_deref() == Some(slot))
        .and_then(|entity| entity.gpu_identity())
}

/// The slot a driver event's first message argument names.
///
/// The argument reads `"GPU_SXM_1 Driver Event Message"` on HGX H100 and
/// `"GPU_1 Driver Event Message"` on GB200-class hardware, so the slot is its
/// leading word. Matching that word against a slot id by equality rather than
/// by substring is what keeps `GPU_SXM_1` from also matching `GPU_SXM_10`; the
/// caller additionally requires the match to be an entity discovery already
/// classified as a GPU, so a non-GPU subject resolves to nothing.
fn gpu_slot_from_message_args(args: &[String]) -> Option<&str> {
    args.first()?.split_whitespace().next()
}

async fn resolve_event_record<B: Bmc>(
    nav: &nv_redfish::core::NavProperty<nv_redfish::schema::event::EventRecord>,
    bmc: &B,
    fetch_permits: &Semaphore,
    deadline: tokio::time::Instant,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Option<Arc<nv_redfish::schema::event::EventRecord>> {
    let odata_id = nav.odata_id().to_string();
    let is_reference = matches!(nav, NavProperty::Reference(_));
    let mut retry_backoff = EVENT_RECORD_RETRY_INITIAL_BACKOFF;

    loop {
        let get_record = async {
            let _permit = if is_reference {
                Some(
                    fetch_permits
                        .acquire()
                        .await
                        .expect("event record fetch semaphore remains open"),
                )
            } else {
                None
            };
            nav.get(bmc).await
        };

        match tokio::time::timeout_at(deadline, get_record).await {
            Ok(Ok(record)) => return Some(record),
            Ok(Err(error)) if is_reference => {
                let retry_at = (tokio::time::Instant::now() + retry_backoff).min(deadline);
                tokio::time::sleep_until(retry_at).await;
                if retry_at == deadline {
                    instrumentation.emit(EventRecordResolutionFailed {
                        reason: EventRecordResolutionFailure::Fetch,
                        odata_id,
                        error: error.to_string(),
                    });
                    return None;
                }
                retry_backoff = (retry_backoff * 2).min(EVENT_RECORD_RETRY_MAX_BACKOFF);
            }
            Ok(Err(error)) => {
                instrumentation.emit(EventRecordResolutionFailed {
                    reason: EventRecordResolutionFailure::Fetch,
                    odata_id,
                    error: error.to_string(),
                });
                return None;
            }
            Err(error) => {
                instrumentation.emit(EventRecordResolutionFailed {
                    reason: EventRecordResolutionFailure::Timeout,
                    odata_id,
                    error: error.to_string(),
                });
                return None;
            }
        }
    }
}

fn record_to_log(
    record: &nv_redfish::schema::event::EventRecord,
    include_diagnostics: bool,
    gpu_attributes: Vec<MetricLabel>,
) -> CollectorEvent {
    let diagnostic_data_type =
        nullable_ref(&record.diagnostic_data_type).and_then(redfish_enum_string);
    let redfish_fields = RedfishLogFields {
        message: record.message.as_deref(),
        message_args: record.message_args.as_deref(),
        has_cper: record.cper.is_some()
            || nullable_ref(&record.diagnostic_data_type).is_some_and(event_diagnostic_is_cper),
    };
    let log_type = redfish_log_type(redfish_fields);
    let body = record.message.as_deref().unwrap_or_default().to_string();

    // Fallback for a missing or unreadable Severity
    let severity = record
        .message_severity
        .as_ref()
        .and_then(RedfishSeverity::from_health)
        .or_else(|| record.severity.as_deref().map(RedfishSeverity::from_raw))
        .unwrap_or(RedfishSeverity::Unknown);

    // Reuse the same Redfish log-entry reference for the parent log attribute
    // and the diagnostic correlation attribute.
    let log_entry_id = record
        .log_entry
        .as_ref()
        .map(|log_entry_ref| log_entry_ref.odata_id().to_string());

    let mut attributes = vec![(
        Cow::Borrowed("event_record_id"),
        record.odata_id.to_string(),
    )];
    push_message_identity(
        &mut attributes,
        Some(&record.message_id),
        record.message.as_deref(),
    );

    if let Some(event_type) = redfish_event_type_string(Some(&record.event_type)) {
        attributes.push((Cow::Borrowed("event_type"), event_type));
    }
    add_redfish_analyzer_attributes(
        &mut attributes,
        log_type,
        severity,
        nvidia_error_id(record.oem.as_ref()),
    );
    if let Some(event_id) = &record.event_id {
        attributes.push((Cow::Borrowed("event_id"), event_id.clone()));
    }
    if let Some(timestamp) = &record.event_timestamp {
        attributes.push((Cow::Borrowed("event_timestamp"), timestamp.to_string()));
    }
    if let Some(args) = &record.message_args {
        attributes.push((
            Cow::Borrowed("message_args"),
            serde_json::to_string(args).unwrap_or_default(),
        ));
    }
    if let Some(message_severity) = record
        .message_severity
        .as_ref()
        .and_then(RedfishSeverity::from_health)
    {
        attributes.push((
            Cow::Borrowed("message_severity"),
            message_severity.as_str().to_string(),
        ));
    }
    if let Some(origin) = &record.origin_of_condition {
        attributes.push((
            Cow::Borrowed("origin_of_condition"),
            origin.odata_id.to_string(),
        ));
    }
    attributes.extend(gpu_attributes);
    if let Some(log_entry_id) = &log_entry_id {
        attributes.push((Cow::Borrowed("log_entry_id"), log_entry_id.clone()));
    }
    if let Some(group_id) = record.event_group_id {
        attributes.push((Cow::Borrowed("event_group_id"), group_id.to_string()));
    }
    if let Some(resolution) = &record.resolution {
        attributes.push((Cow::Borrowed("resolution"), resolution.clone()));
    }
    if let Some(oem) = &record.oem {
        attributes.push((
            Cow::Borrowed("redfish.oem"),
            oem.additional_properties.to_string(),
        ));
    }

    // Without either optional identifier, an EventRecord URI can recur across
    // payloads. Hash the occurrence fields before sink-specific projection;
    // inventory enrichment must not change the identity of an exact replay.
    if record.event_id.as_deref().is_none_or(str::is_empty)
        && log_entry_id.as_deref().is_none_or(str::is_empty)
    {
        let timestamp = attributes
            .iter()
            .find_map(|(key, value)| (key == "event_timestamp").then_some(value.as_str()));

        let mut hasher = DefaultHasher::new();
        (body.as_str(), timestamp, record.message_args.as_deref()).hash(&mut hasher);

        attributes.push((
            Cow::Borrowed("event_record_fingerprint"),
            hasher.finish().to_string(),
        ));
    }

    let diagnostic_record = if include_diagnostics {
        make_diagnostic_record(DiagnosticPayload {
            diagnostic_data: nullable_str(&record.diagnostic_data),
            diagnostic_data_type,
            oem_diagnostic_data_type: nullable_str(&record.oem_diagnostic_data_type),
            additional_data_uri: nullable_str(&record.additional_data_uri),
            additional_data_size_bytes: nullable_ref(&record.additional_data_size_bytes).copied(),
            message_id: Some(record.message_id.as_str()),
            event_id: record.event_id.as_deref(),
            log_entry_id: log_entry_id.as_deref(),
        })
    } else {
        None
    };

    CollectorEvent::Log(Box::new(LogRecord {
        body,
        severity: severity.into(),
        attributes,
        diagnostic_record,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::{Json, Router};
    use bmc_mock::test_support::axum_http_client::AxumRouterHttpClient;
    use futures::FutureExt;
    use nv_redfish::bmc_http::{BmcCredentials, CacheSettings, HttpBmc};
    use serde_json::{Value, json};
    use url::Url;

    use super::*;
    use crate::endpoint::test_support::{mac, test_endpoint};
    use crate::sink::LogSeverity;

    #[tokio::test]
    async fn sse_envelopes_preserve_content_through_the_health_client() {
        use bmc_mock::test_support::serve_https;

        use crate::endpoint::test_support::endpoint_with_creds;
        use crate::endpoint::{BmcAddr, BmcCredentials as HealthCredentials};

        let app = Router::new()
            .route(
                "/redfish/v1",
                get(|| async {
                    Json(json!({
                        "@odata.type": "#ServiceRoot.ServiceRoot",
                        "@odata.id": "/redfish/v1", "Id": "RootService", "Name": "Root",
                        "Links": {
                            "Sessions": {
                                "@odata.id": "/redfish/v1/SessionService/Sessions"
                            }
                        },
                        "EventService": {"@odata.id": "/redfish/v1/EventService"}
                    }))
                }),
            )
            .route(
                "/redfish/v1/EventService",
                get(|| async {
                    Json(json!({
                        "@odata.type": "#EventService.EventService",
                        "@odata.id": "/redfish/v1/EventService", "Id": "EventService",
                        "Name": "Event service", "ServerSentEventUri": "/events"
                    }))
                }),
            );

        let cases = [
            (
                "missing record identifier",
                false,
                "/redfish/v1/EventService/SSE#/Events/record-7",
            ),
            (
                "explicit record identifier",
                true,
                "/redfish/v1/EventService/Events/control/Events/record-7",
            ),
        ];

        for (name, explicit_record_id, expected_record_id) in cases {
            let mut payload = json!({
                "@odata.type": "#Event.Event", "Name": "Synthetic health event",
                "Id": "control", "@odata.id": "/redfish/v1/EventService/Events/control",
                "Events": [{
                    "MemberId": "record-7", "EventId": "event-7", "EventType": "Alert",
                    "MessageId": "Example.Fault", "Message": "synthetic failure",
                    "MessageSeverity": "Critical", "Oem": {"Example": {"ErrorId": "error-7"}}
                }]
            });

            if explicit_record_id {
                payload["Events"][0]["@odata.id"] =
                    json!("/redfish/v1/EventService/Events/control/Events/record-7");
            }

            let frame = format!("id: 42\ndata: {payload}\n\n");

            let router = app.clone().route(
                "/events",
                get(move || {
                    let frame = frame.clone();

                    async move { ([("content-type", "text/event-stream")], frame) }
                }),
            );
            let (mut server, base_url) = serve_https("health-sse", router);

            let endpoint = Arc::new(endpoint_with_creds(
                BmcAddr {
                    ip: "127.0.0.1".parse().unwrap(),
                    port: base_url.port(),
                    mac: None,
                },
                HealthCredentials::SessionToken {
                    token: "fixture-token".into(),
                },
                None,
                None,
            ));

            let defaults = SseLogConfig::default();

            let mut collector = SseLogCollector::new_runner(
                Arc::clone(endpoint.bmc()),
                endpoint,
                SseLogCollectorConfig {
                    instrumentation: carbide_instrument::Instrumentation::noop(),
                    include_diagnostics: false,
                    request_concurrency: NonZeroUsize::MIN,
                    gpu_inventory: None,
                    close_timeout: Duration::from_secs(5),
                    subscription_idle_interval: defaults.subscription_idle_interval,
                    subscription_verification_timeout: defaults.subscription_verification_timeout,
                    reap_on_cap: false,
                },
            )
            .expect("collector builds");

            let result = tokio::time::timeout(Duration::from_secs(10), async {
                let StreamingConnectResult::Connected(mut stream) =
                    collector.connect().await.expect("collector connects")
                else {
                    panic!("connected stream expected");
                };

                stream.next().await.expect("one collector result exists")
            })
            .await
            .expect("collector receives an event within its deadline");

            let event = result.unwrap_or_else(|error| panic!("{name}: {error}"));
            let record = log_record(&event);

            assert_eq!(record.body, "synthetic failure", "{name}");
            assert_eq!(record.severity, LogSeverity::Fatal, "{name}");

            for (key, expected) in [
                ("event_record_id", expected_record_id),
                ("event_id", "event-7"),
                ("message_id", "Example.Fault"),
                ("redfish.oem", r#"{"Example":{"ErrorId":"error-7"}}"#),
            ] {
                assert_eq!(attribute(record, key), Some(expected), "{name}: {key}");
            }

            server.stop().await.expect("server stops");
        }
    }

    #[tokio::test]
    async fn deleting_each_opened_subscription_keeps_a_leaking_bmc_below_its_cap() {
        use bmc_mock::test_support::{dell_poweredge_r750_router_with_event_limits, serve_https};
        use bmc_mock::{EventServiceConfig, EventServiceLimits};

        use crate::endpoint::test_support::endpoint_with_creds;
        use crate::endpoint::{BmcAddr, BmcCredentials as HealthCredentials};

        let limits = EventServiceConfig::try_from(EventServiceLimits {
            max_subscribers: 2,
            reap_on_close: false,
            heartbeat: None,
            ..Default::default()
        })
        .expect("valid limits");

        let (router, state) = dell_poweredge_r750_router_with_event_limits(limits);
        let events = Arc::clone(state.event_service.as_ref().expect("event service"));
        let (mut server, base_url) = serve_https("health-sse-cleanup", router);

        let endpoint = Arc::new(endpoint_with_creds(
            BmcAddr {
                ip: "127.0.0.1".parse().unwrap(),
                port: base_url.port(),
                mac: None,
            },
            HealthCredentials::SessionToken {
                token: "fixture-token".into(),
            },
            None,
            None,
        ));

        let defaults = SseLogConfig::default();

        let mut collector = SseLogCollector::new_runner(
            Arc::clone(endpoint.bmc()),
            endpoint,
            SseLogCollectorConfig {
                instrumentation: carbide_instrument::Instrumentation::noop(),
                include_diagnostics: false,
                request_concurrency: NonZeroUsize::MIN,
                gpu_inventory: None,
                close_timeout: Duration::from_secs(5),
                subscription_idle_interval: defaults.subscription_idle_interval,
                subscription_verification_timeout: defaults.subscription_verification_timeout,
                reap_on_cap: false,
            },
        )
        .expect("collector builds");

        tokio::time::timeout(Duration::from_secs(30), async {
            for cycle in 0..10 {
                match collector.connect().await {
                    Ok(StreamingConnectResult::Connected(_)) => {}
                    Ok(StreamingConnectResult::Failed { error, .. }) | Err(error) => {
                        panic!("cycle {cycle}: {error}")
                    }
                }

                collector
                    .disconnect(CloseReason::Ended {
                        received: false,
                        connected_for: Duration::ZERO,
                    })
                    .await;

                // The mock frees a stream's slot once it sees the connection close.
                while events.stats().streams != 0 {
                    tokio::task::yield_now().await;
                }
            }
        })
        .await
        .expect("ten connect and disconnect cycles finish within their deadline");

        assert_eq!(events.stats().subscribers, 0);

        server.stop().await.expect("server stops");
    }

    const CAPACITY_EXHAUSTED: &str = "carbide_health_redfish_sse_capacity_exhausted_total";
    const REAPED: &str = "carbide_health_redfish_sse_subscriptions_reaped_total";
    const TEST_SUBSCRIPTION_IDLE_INTERVAL: Duration = Duration::from_secs(30);
    const TEST_SUBSCRIPTION_VERIFICATION_TIMEOUT: Duration = Duration::from_secs(1);

    #[tokio::test]
    async fn deleted_idle_subscription_errors_with_the_response_body_open() {
        use axum::body::Body;
        use axum::extract::Request;
        use axum::http::Method;
        use axum::middleware::{self, Next};
        use bmc_mock::EventServiceConfig;
        use bmc_mock::test_support::{dell_poweredge_r750_router_with_event_limits, serve_https};

        let (router, state) =
            dell_poweredge_r750_router_with_event_limits(EventServiceConfig::default());
        let events = state.event_service.as_ref().unwrap();
        let deletes = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&deletes);
        let delay_first_check = Arc::new(AtomicBool::new(false));
        let delay = Arc::clone(&delay_first_check);

        let router = router.layer(middleware::from_fn(move |req: Request, next: Next| {
            if req.method() == Method::DELETE {
                count.fetch_add(1, Ordering::Relaxed);
            }

            let path = req.uri().path();
            let sse = path == "/redfish/v1/EventService/SSE";

            let slow_check = req.method() == Method::GET
                && path.starts_with("/redfish/v1/EventService/Subscriptions/")
                && delay.swap(false, Ordering::Relaxed);

            async move {
                if slow_check {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }

                let response = next.run(req).await;

                if sse {
                    // Simulate a BMC that stops sending events but keeps the socket open.
                    let (parts, body) = response.into_parts();
                    let body = body.into_data_stream().chain(futures::stream::pending());
                    return axum::response::Response::from_parts(parts, Body::from_stream(body));
                }

                response
            }
        }));
        let (mut server, base_url) = serve_https("health-sse-vanished", router);
        let mut collector = sse_collector(
            &base_url,
            Duration::from_secs(2),
            carbide_instrument::Instrumentation::noop(),
        );

        let StreamingConnectResult::Connected(mut stream) = collector.connect().await.unwrap()
        else {
            panic!("collector connects");
        };

        let connected_at = Instant::now();

        assert_eq!(events.stats().subscribers, 1);
        events.close_subscribers();

        assert_eq!(events.stats().subscribers, 0);
        delay_first_check.store(true, Ordering::Relaxed);

        tokio::time::pause();
        tokio::time::advance(TEST_SUBSCRIPTION_IDLE_INTERVAL).await;
        tokio::time::resume();

        // The first GET times out before the BMC returns 404. The watcher
        // keeps the same stream open until the next check.
        assert!(
            tokio::time::timeout(Duration::from_secs(4), stream.next())
                .await
                .is_err()
        );

        assert!(!delay_first_check.load(Ordering::Relaxed));

        tokio::time::pause();
        tokio::time::advance(TEST_SUBSCRIPTION_IDLE_INTERVAL).await;
        tokio::time::resume();

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), stream.next()).await.unwrap(),
            Some(Err(HealthError::SseNotAvailable(message))) if message.starts_with("BMC removed SSE subscription ")
        ));
        drop(stream);

        collector
            .disconnect(CloseReason::Ended {
                received: false,
                connected_for: connected_at.elapsed(),
            })
            .await;
        assert_eq!(deletes.load(Ordering::Relaxed), 0);

        let StreamingConnectResult::Connected(mut replacement) = collector.connect().await.unwrap()
        else {
            panic!("collector reconnects");
        };
        let path = "/redfish/v1/EventService/Events/replacement";
        events
            .publish(json!({
                "@odata.type": "#Event.Event", "@odata.id": path,
                "Id": "replacement", "Name": "replacement", "Events": [c12_platform_record(path)]
            }))
            .unwrap();

        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), replacement.next())
                .await
                .unwrap(),
            Some(Ok(CollectorEvent::Log(_)))
        ));
        drop(replacement);
        collector.disconnect(CloseReason::Cancelled).await;
        server.stop().await.unwrap();
    }

    fn sse_collector(
        base_url: &Url,
        close_timeout: Duration,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> SseLogCollector<crate::bmc::BmcClient> {
        use crate::endpoint::test_support::endpoint_with_creds;
        use crate::endpoint::{BmcAddr, BmcCredentials as HealthCredentials};

        let endpoint = Arc::new(endpoint_with_creds(
            BmcAddr {
                ip: "127.0.0.1".parse().unwrap(),
                port: base_url.port(),
                mac: None,
            },
            HealthCredentials::SessionToken {
                token: "fixture-token".into(),
            },
            None,
            None,
        ));

        SseLogCollector::new_runner(
            Arc::clone(endpoint.bmc()),
            endpoint,
            SseLogCollectorConfig {
                instrumentation,
                include_diagnostics: false,
                request_concurrency: NonZeroUsize::MIN,
                gpu_inventory: None,
                close_timeout,
                subscription_idle_interval: TEST_SUBSCRIPTION_IDLE_INTERVAL,
                subscription_verification_timeout: TEST_SUBSCRIPTION_VERIFICATION_TIMEOUT,
                reap_on_cap: false,
            },
        )
        .expect("collector builds")
    }

    /// A BMC with one other consumer's destination, `/Subscriptions/other`.
    #[derive(Clone)]
    struct CapacityBmc {
        service_root: StatusCode,
        listing: StatusCode,
        sse: StatusCode,

        /// `SubscriptionType` of the other consumer's destination; `None` omits it.
        other_type: Option<&'static str>,

        /// `SubscriptionType` of the destination a successful SSE open adds,
        /// `/Subscriptions/ours`; `None` adds none.
        creates_destination: Option<&'static str>,
        listings_answered: usize,

        listings: Arc<AtomicUsize>,
        opened: Arc<std::sync::atomic::AtomicBool>,
        deletes: Arc<AtomicUsize>,
        delete_stalls: bool,
    }

    impl Default for CapacityBmc {
        fn default() -> Self {
            Self {
                service_root: StatusCode::OK,
                listing: StatusCode::OK,
                sse: StatusCode::OK,
                other_type: Some("SSE"),
                creates_destination: None,
                listings_answered: usize::MAX,
                listings: Arc::default(),
                opened: Arc::default(),
                deletes: Arc::default(),
                delete_stalls: false,
            }
        }
    }

    impl CapacityBmc {
        fn router(self) -> Router {
            use axum::extract::Path;
            use axum::routing::delete;

            const SUBSCRIPTIONS: &str = "/redfish/v1/EventService/Subscriptions";

            let root = self.service_root;
            let deletes = Arc::clone(&self.deletes);
            let delete_stalls = self.delete_stalls;
            let listing = self.clone();
            let member = self.clone();
            let sse = self;

            Router::new()
                .route(
                    "/redfish/v1",
                    get(move || async move {
                        let body = json!({
                            "@odata.type": "#ServiceRoot.ServiceRoot",
                            "@odata.id": "/redfish/v1", "Id": "RootService", "Name": "Root",
                            "Links": {
                                "Sessions": {"@odata.id": "/redfish/v1/SessionService/Sessions"}
                            },
                            "EventService": {"@odata.id": "/redfish/v1/EventService"}
                        });

                        (root, Json(body))
                    }),
                )
                .route(
                    "/redfish/v1/EventService",
                    get(|| async {
                        Json(json!({
                            "@odata.type": "#EventService.EventService",
                            "@odata.id": "/redfish/v1/EventService", "Id": "EventService",
                            "Name": "Event service", "ServerSentEventUri": "/events",
                            "Subscriptions": {"@odata.id": SUBSCRIPTIONS}
                        }))
                    }),
                )
                .route(
                    SUBSCRIPTIONS,
                    get(move || async move {
                        if listing.listings.fetch_add(1, Ordering::SeqCst)
                            >= listing.listings_answered
                        {
                            futures::future::pending::<()>().await;
                        }

                        let mut members =
                            vec![json!({"@odata.id": format!("{SUBSCRIPTIONS}/other")})];

                        if listing.creates_destination.is_some()
                            && listing.opened.load(Ordering::SeqCst)
                        {
                            members.push(json!({"@odata.id": format!("{SUBSCRIPTIONS}/ours")}));
                        }

                        let body = json!({
                            "@odata.type": "#EventDestinationCollection.EventDestinationCollection",
                            "@odata.id": SUBSCRIPTIONS, "Name": "Subscriptions",
                            "Members@odata.count": members.len(), "Members": members
                        });

                        (listing.listing, Json(body))
                    }),
                )
                .route(
                    &format!("{SUBSCRIPTIONS}/{{id}}"),
                    get(move |Path(id): Path<String>| async move {
                        let mut body = json!({
                            "@odata.type": "#EventDestination.v1_15_0.EventDestination",
                            "@odata.id": format!("{SUBSCRIPTIONS}/{id}"), "Id": id,
                            "Name": "Subscription", "Context": "fixture", "Protocol": "Redfish",
                            "SubscriptionType": "SSE"
                        });

                        let subscription_type = match id.as_str() {
                            "other" => member.other_type,
                            _ => member.creates_destination,
                        };

                        match subscription_type {
                            Some(subscription_type) => {
                                body["SubscriptionType"] = json!(subscription_type)
                            }
                            None => {
                                body.as_object_mut()
                                    .expect("JSON object")
                                    .remove("SubscriptionType");
                            }
                        }

                        Json(body)
                    })
                    .merge(delete(move || {
                        deletes.fetch_add(1, Ordering::SeqCst);

                        async move {
                            if delete_stalls {
                                futures::future::pending::<()>().await;
                            }

                            StatusCode::NO_CONTENT
                        }
                    })),
                )
                .route(
                    "/events",
                    get(move || async move {
                        sse.opened.store(true, Ordering::SeqCst);

                        (sse.sse, [("content-type", "text/event-stream")], "")
                    }),
                )
        }
    }

    #[tokio::test]
    async fn a_leaked_subscription_warns_once_per_interval_until_the_cap_clears() {
        use bmc_mock::test_support::{dell_poweredge_r750_router_with_event_limits, serve_https};
        use bmc_mock::{EventServiceConfig, EventServiceLimits};
        use carbide_instrument::testing::MetricsCapture;

        let metrics = MetricsCapture::owned();

        let limits = EventServiceConfig::try_from(EventServiceLimits {
            max_subscribers: 1,
            reap_on_close: false,
            heartbeat: None,
            ..Default::default()
        })
        .expect("valid limits");

        let (router, state) = dell_poweredge_r750_router_with_event_limits(limits);
        let events = Arc::clone(state.event_service.as_ref().expect("event service"));
        let (mut server, base_url) = serve_https("health-sse-cap", router);
        let mut collector = sse_collector(
            &base_url,
            Duration::from_secs(5),
            metrics.instrumentation().clone(),
        );
        let bmc = Arc::clone(&collector.bmc);

        tokio::time::timeout(Duration::from_secs(30), async {
            for leak in 1..=2 {
                // Dropping the stream without `disconnect` leaks its subscription.
                assert!(matches!(
                    collector.connect().await,
                    Ok(StreamingConnectResult::Connected(_))
                ));

                while events.stats().streams != 0 {
                    tokio::task::yield_now().await;
                }

                for _ in 0..2 {
                    assert!(collector.connect().await.is_err());
                }

                assert_eq!(events.stats().subscribers, 1, "reap_on_cap is off");

                assert_eq!(
                    metrics.counter_delta(CAPACITY_EXHAUSTED, &[]),
                    f64::from(leak)
                );

                let event_service = ServiceRoot::new(Arc::clone(&bmc))
                    .await
                    .expect("service root")
                    .event_service()
                    .await
                    .expect("event service")
                    .expect("event service exists");

                for leaked in event_service.subscriptions().await.expect("listing") {
                    assert!(leaked.delete().await.is_ok(), "leaked subscription deletes");
                }
            }
        })
        .await
        .expect("the leak cycles finish within their deadline");

        server.stop().await.expect("server stops");
    }

    #[tokio::test]
    async fn only_a_refused_sse_open_while_the_bmc_lists_sse_destinations_warns() {
        use bmc_mock::test_support::serve_https;
        use carbide_instrument::testing::MetricsCapture;

        let unavailable = StatusCode::SERVICE_UNAVAILABLE;

        let cases = [
            (
                "SSE open refused with 503",
                CapacityBmc {
                    sse: unavailable,
                    ..Default::default()
                },
                1.0,
            ),
            (
                "SSE open fails with 500",
                CapacityBmc {
                    sse: StatusCode::INTERNAL_SERVER_ERROR,
                    ..Default::default()
                },
                0.0,
            ),
            (
                "ServiceRoot answers 503",
                CapacityBmc {
                    service_root: unavailable,
                    sse: unavailable,
                    ..Default::default()
                },
                0.0,
            ),
            (
                "the listing answers 503",
                CapacityBmc {
                    listing: unavailable,
                    sse: unavailable,
                    ..Default::default()
                },
                0.0,
            ),
            (
                "the only destination is RedfishEvent",
                CapacityBmc {
                    other_type: Some("RedfishEvent"),
                    sse: unavailable,
                    ..Default::default()
                },
                0.0,
            ),
            (
                "the only destination omits SubscriptionType",
                CapacityBmc {
                    other_type: None,
                    sse: unavailable,
                    ..Default::default()
                },
                0.0,
            ),
        ];

        for (name, bmc, expected) in cases {
            let metrics = MetricsCapture::owned();
            let (mut server, base_url) = serve_https("health-sse-refused", bmc.router());
            let mut collector = sse_collector(
                &base_url,
                Duration::from_secs(5),
                metrics.instrumentation().clone(),
            );

            let connected = tokio::time::timeout(Duration::from_secs(10), collector.connect())
                .await
                .expect("connect finishes within its deadline");

            assert!(connected.is_err(), "{name}");

            assert_eq!(
                metrics.counter_delta(CAPACITY_EXHAUSTED, &[]),
                expected,
                "{name}"
            );

            server.stop().await.expect("server stops");
        }
    }

    #[tokio::test]
    async fn only_an_early_empty_end_after_an_open_that_created_nothing_warns() {
        use bmc_mock::test_support::serve_https;
        use carbide_instrument::testing::MetricsCapture;

        let early = CloseReason::Ended {
            received: false,
            connected_for: Duration::from_secs(1),
        };

        let cases = [
            ("an early empty end", None, early, 1),
            (
                "an empty end after the window",
                None,
                CloseReason::Ended {
                    received: false,
                    connected_for: EARLY_END_WINDOW,
                },
                0,
            ),
            (
                "an early empty end after the open created our destination",
                Some("SSE"),
                early,
                0,
            ),
            (
                "an early empty end after the open created a destination of another type",
                Some("RedfishEvent"),
                early,
                0,
            ),
            ("cancellation", None, CloseReason::Cancelled, 0),
        ];

        for (name, creates_destination, reason, expected) in cases {
            let metrics = MetricsCapture::owned();

            let bmc = CapacityBmc {
                creates_destination,
                ..Default::default()
            };

            let listings = Arc::clone(&bmc.listings);
            let (mut server, base_url) = serve_https("health-sse-early-end", bmc.router());
            let mut collector = sse_collector(
                &base_url,
                Duration::from_secs(5),
                metrics.instrumentation().clone(),
            );

            tokio::time::timeout(Duration::from_secs(10), async {
                assert!(matches!(
                    collector.connect().await,
                    Ok(StreamingConnectResult::Connected(_))
                ));

                let listed_before = listings.load(Ordering::SeqCst);
                collector.disconnect(reason).await;

                assert_eq!(
                    listings.load(Ordering::SeqCst) - listed_before,
                    expected,
                    "{name}: listings during disconnect"
                );
            })
            .await
            .expect("connect and disconnect finish within their deadline");

            assert_eq!(
                metrics.counter_delta(CAPACITY_EXHAUSTED, &[]),
                expected as f64,
                "{name}"
            );

            server.stop().await.expect("server stops");
        }
    }

    #[tokio::test]
    async fn a_stalled_listing_ends_the_diagnosis_at_close_timeout() {
        use bmc_mock::test_support::serve_https;
        use carbide_instrument::testing::MetricsCapture;

        let metrics = MetricsCapture::owned();
        let close_timeout = Duration::from_millis(300);

        // `connect` lists before and after the open; the diagnosis listing never answers.
        let bmc = CapacityBmc {
            listings_answered: 2,
            ..Default::default()
        };

        let (mut server, base_url) = serve_https("health-sse-stalled", bmc.router());
        let mut collector =
            sse_collector(&base_url, close_timeout, metrics.instrumentation().clone());

        assert!(matches!(
            collector.connect().await,
            Ok(StreamingConnectResult::Connected(_))
        ));

        let disconnecting = Instant::now();

        tokio::time::timeout(
            close_timeout * 10,
            collector.disconnect(CloseReason::Ended {
                received: false,
                connected_for: Duration::ZERO,
            }),
        )
        .await
        .expect("disconnect returns once the diagnosis deadline passes");

        assert!(disconnecting.elapsed() >= close_timeout);
        assert_eq!(metrics.counter_delta(CAPACITY_EXHAUSTED, &[]), 0.0);

        server.stop().await.expect("server stops");
    }

    #[tokio::test]
    async fn reap_on_cap_deletes_a_leaked_subscription_once_per_interval() {
        use bmc_mock::test_support::{dell_poweredge_r750_router_with_event_limits, serve_https};
        use bmc_mock::{EventServiceConfig, EventServiceLimits};
        use carbide_instrument::testing::MetricsCapture;

        let metrics = MetricsCapture::owned();

        let limits = EventServiceConfig::try_from(EventServiceLimits {
            max_subscribers: 1,
            reap_on_close: false,
            heartbeat: None,
            ..Default::default()
        })
        .expect("valid limits");

        let (router, state) = dell_poweredge_r750_router_with_event_limits(limits);
        let events = Arc::clone(state.event_service.as_ref().expect("event service"));
        let (mut server, base_url) = serve_https("health-sse-reap", router);
        let mut collector = sse_collector(
            &base_url,
            Duration::from_secs(5),
            metrics.instrumentation().clone(),
        );
        collector.reap_on_cap = true;

        tokio::time::timeout(Duration::from_secs(30), async {
            // The first sweep frees the slot, so the second leak can happen at all.
            for (episode, left) in [("first leak", 0), ("second leak", 1)] {
                assert!(matches!(
                    collector.connect().await,
                    Ok(StreamingConnectResult::Connected(_))
                ));

                while events.stats().streams != 0 {
                    tokio::task::yield_now().await;
                }

                assert!(collector.connect().await.is_err());
                assert_eq!(events.stats().subscribers, left, "{episode}");
            }
        })
        .await
        .expect("the leak cycles finish within their deadline");

        assert_eq!(
            metrics.counter_delta(REAPED, &[("outcome", "deleted")]),
            1.0
        );

        server.stop().await.expect("server stops");
    }

    #[tokio::test]
    async fn reap_on_cap_deletes_only_listed_sse_destinations_on_a_cap_trigger() {
        use bmc_mock::test_support::serve_https;
        use carbide_instrument::testing::MetricsCapture;

        let cases = [
            (
                "an early empty end after an open that created nothing",
                CapacityBmc::default(),
                Some(CloseReason::Ended {
                    received: false,
                    connected_for: Duration::from_secs(1),
                }),
                1,
            ),
            (
                "a refused open while only a RedfishEvent destination is listed",
                CapacityBmc {
                    other_type: Some("RedfishEvent"),
                    sse: StatusCode::SERVICE_UNAVAILABLE,
                    ..Default::default()
                },
                None,
                0,
            ),
            (
                "cancellation",
                CapacityBmc::default(),
                Some(CloseReason::Cancelled),
                0,
            ),
        ];

        for (name, bmc, reason, expected) in cases {
            let metrics = MetricsCapture::owned();
            let deletes = Arc::clone(&bmc.deletes);
            let (mut server, base_url) = serve_https("health-sse-reap-trigger", bmc.router());
            let mut collector = sse_collector(
                &base_url,
                Duration::from_secs(5),
                metrics.instrumentation().clone(),
            );
            collector.reap_on_cap = true;

            tokio::time::timeout(Duration::from_secs(10), async {
                match reason {
                    Some(reason) => {
                        assert!(
                            matches!(
                                collector.connect().await,
                                Ok(StreamingConnectResult::Connected(_))
                            ),
                            "{name}"
                        );

                        collector.disconnect(reason).await;
                    }
                    None => assert!(collector.connect().await.is_err(), "{name}"),
                }
            })
            .await
            .expect("connect and disconnect finish within their deadline");

            assert_eq!(deletes.load(Ordering::SeqCst), expected, "{name}");

            assert_eq!(
                metrics.counter_delta(REAPED, &[("outcome", "deleted")]),
                expected as f64,
                "{name}"
            );

            server.stop().await.expect("server stops");
        }
    }

    #[tokio::test]
    async fn a_stalled_sweep_delete_counts_as_timed_out_at_close_timeout() {
        use bmc_mock::test_support::serve_https;
        use carbide_instrument::testing::MetricsCapture;

        let metrics = MetricsCapture::owned();
        let close_timeout = Duration::from_millis(300);

        let bmc = CapacityBmc {
            delete_stalls: true,
            ..Default::default()
        };

        let deletes = Arc::clone(&bmc.deletes);
        let (mut server, base_url) = serve_https("health-sse-reap-stalled", bmc.router());
        let mut collector =
            sse_collector(&base_url, close_timeout, metrics.instrumentation().clone());
        collector.reap_on_cap = true;

        assert!(matches!(
            collector.connect().await,
            Ok(StreamingConnectResult::Connected(_))
        ));

        tokio::time::timeout(
            close_timeout * 10,
            collector.disconnect(CloseReason::Ended {
                received: false,
                connected_for: Duration::ZERO,
            }),
        )
        .await
        .expect("disconnect returns once the sweep deadline passes");

        assert_eq!(deletes.load(Ordering::SeqCst), 1);

        assert_eq!(
            metrics.counter_delta(REAPED, &[("outcome", "timed_out")]),
            1.0
        );

        server.stop().await.expect("server stops");
    }

    async fn event_to_logs_with_timeout<B: Bmc>(
        event: &Event,
        bmc: &B,
        include_diagnostics: bool,
        resolution_timeout: Duration,
    ) -> Vec<Result<CollectorEvent, HealthError>> {
        let fetch_permits = Semaphore::new(event.events.len().max(1));
        event_to_logs(
            event,
            bmc,
            include_diagnostics,
            &fetch_permits,
            resolution_timeout,
            None,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await
    }

    #[tokio::test]
    async fn sse_event_preserves_oem_extensions() -> Result<(), HealthError> {
        let payload = serde_json::from_value(serde_json::json!({
            "@odata.id": "/redfish/v1/EventService/SSE#/Event1",
            "@odata.type": "#Event.v1_0_0.Event",
            "Id": "1",
            "Name": "Event Array",
            "Events": [
                {
                    "@odata.id": "/redfish/v1/EventService/SSE#/Events/1",
                    "MemberId": "1",
                    "EventType": "Alert",
                    "MessageId": "Example.1.0.Event",
                    "Oem": {
                        "Nvidia": {
                            "ErrorId": "example-error-id"
                        }
                    }
                }
            ]
        }))?;

        let endpoint = test_endpoint(mac("00:11:22:33:44:55"));

        let fetch_permits = Semaphore::new(1);
        let events = map_payload(
            Ok(payload),
            endpoint.bmc().as_ref(),
            false,
            &fetch_permits,
            None,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await;

        let [Ok(CollectorEvent::Log(record))] = events.as_slice() else {
            panic!("expected one SSE log record");
        };

        let oem = record
            .attributes
            .iter()
            .find_map(|(key, value)| (key.as_ref() == "redfish.oem").then_some(value));

        assert_eq!(
            oem.map(String::as_str),
            Some(r#"{"Nvidia":{"ErrorId":"example-error-id"}}"#)
        );

        Ok(())
    }

    type TestBmc = HttpBmc<AxumRouterHttpClient>;

    fn test_bmc(router: Router) -> TestBmc {
        HttpBmc::new(
            AxumRouterHttpClient::new(router),
            Url::parse("https://bmc-mock.local").expect("valid test URL"),
            BmcCredentials::new("root".to_string(), "password".to_string()),
            CacheSettings::with_capacity(8),
        )
    }

    fn referenced_event(paths: &[&str]) -> Event {
        serde_json::from_value(json!({
            "@odata.id": "/redfish/v1/EventService/Events/1",
            "Id": "1",
            "Name": "Test event",
            "Events": paths
                .iter()
                .map(|path| json!({"@odata.id": path}))
                .collect::<Vec<_>>(),
        }))
        .expect("valid referenced Redfish event")
    }

    fn c12_platform_record(path: &str) -> Value {
        json!({
            "@odata.id": path,
            "MemberId": "0",
            "EventType": "Alert",
            "MessageId": "IANA.0.1.CPLD-PSEQ-FAULT",
            "MessageSeverity": "Critical",
            "MessageArgs": ["CPLD_0", ""],
            "Message": "",
            "Oem": {
                "Nvidia": {
                    "ErrorId": "CPLD-PSEQ-FAULT"
                }
            },
            "OriginOfCondition": {
                "@odata.id": "/redfish/v1/Chassis/HGX_Baseboard_0"
            }
        })
    }

    fn log_record(event: &CollectorEvent) -> &LogRecord {
        let CollectorEvent::Log(record) = event else {
            panic!("expected log event");
        };
        record
    }

    fn attribute<'a>(record: &'a LogRecord, key: &str) -> Option<&'a str> {
        record
            .attributes
            .iter()
            .find(|(candidate, _)| candidate.as_ref() == key)
            .map(|(_, value)| value.as_str())
    }

    #[tokio::test]
    async fn referenced_event_record_is_awaited_and_emitted() {
        let path = "/redfish/v1/EventService/Events/records/1";
        let payload = c12_platform_record(path);
        let router = Router::new().route(
            path,
            get(move || {
                let payload = payload.clone();
                async move { Json(payload) }
            }),
        );
        let bmc = test_bmc(router);

        let logs = event_to_logs_with_timeout(
            &referenced_event(&[path]),
            &bmc,
            false,
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(logs.len(), 1);
        let event = logs[0].as_ref().expect("resolved record should be emitted");
        let record = log_record(event);
        assert_eq!(record.body, "");
        assert_eq!(
            attribute(record, "oem.nvidia.error_id"),
            Some("CPLD-PSEQ-FAULT")
        );
        assert_eq!(
            attribute(record, "redfish.event.type"),
            Some("redfish_event")
        );
        assert_eq!(
            attribute(record, "redfish.event.severity"),
            Some("Critical")
        );

        assert_eq!(attribute(record, "event_type"), Some("Alert"));
        assert_eq!(attribute(record, "event_record_id"), Some(path));
    }

    #[tokio::test(start_paused = true)]
    async fn referenced_event_record_is_retried_until_available() {
        let path = "/redfish/v1/EventService/Events/records/delayed";
        let payload = c12_platform_record(path);
        let request_count = Arc::new(AtomicUsize::new(0));
        let handler_request_count = Arc::clone(&request_count);
        let router = Router::new().route(
            path,
            get(move || {
                let payload = payload.clone();
                let request_count = Arc::clone(&handler_request_count);
                async move {
                    if request_count.fetch_add(1, Ordering::SeqCst) == 0 {
                        StatusCode::NOT_FOUND.into_response()
                    } else {
                        Json(payload).into_response()
                    }
                }
            }),
        );
        let bmc = test_bmc(router);

        let logs = event_to_logs_with_timeout(
            &referenced_event(&[path]),
            &bmc,
            false,
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(request_count.load(Ordering::SeqCst), 2);
        assert_eq!(logs.len(), 1);
        let event = logs[0]
            .as_ref()
            .expect("record should be emitted after retry");
        assert_eq!(
            attribute(log_record(event), "oem.nvidia.error_id"),
            Some("CPLD-PSEQ-FAULT")
        );
    }

    #[tokio::test]
    async fn failed_reference_does_not_drop_sibling_record() {
        let missing_path = "/redfish/v1/EventService/Events/records/missing";
        let good_path = "/redfish/v1/EventService/Events/records/good";
        let payload = c12_platform_record(good_path);
        let router = Router::new().route(
            good_path,
            get(move || {
                let payload = payload.clone();
                async move { Json(payload) }
            }),
        );
        let bmc = test_bmc(router);

        let logs = event_to_logs_with_timeout(
            &referenced_event(&[missing_path, good_path]),
            &bmc,
            false,
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(logs.len(), 1);
        let event = logs[0].as_ref().expect("good sibling should be emitted");
        assert_eq!(
            attribute(log_record(event), "oem.nvidia.error_id"),
            Some("CPLD-PSEQ-FAULT")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hung_reference_does_not_drop_ready_sibling_record() {
        let hung_path = "/redfish/v1/EventService/Events/records/hung";
        let good_path = "/redfish/v1/EventService/Events/records/good";
        let payload = c12_platform_record(good_path);
        let router = Router::new()
            .route(
                hung_path,
                get(|| async { std::future::pending::<Json<Value>>().await }),
            )
            .route(
                good_path,
                get(move || {
                    let payload = payload.clone();
                    async move { Json(payload) }
                }),
            );
        let bmc = test_bmc(router);
        let resolution_timeout = Duration::from_secs(1);
        let started_at = tokio::time::Instant::now();

        let logs = event_to_logs_with_timeout(
            &referenced_event(&[hung_path, good_path]),
            &bmc,
            false,
            resolution_timeout,
        )
        .await;

        assert_eq!(tokio::time::Instant::now() - started_at, resolution_timeout);
        assert_eq!(logs.len(), 1);
        let event = logs[0].as_ref().expect("ready sibling should be emitted");
        assert_eq!(
            attribute(log_record(event), "oem.nvidia.error_id"),
            Some("CPLD-PSEQ-FAULT")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn request_concurrency_limits_event_record_gets() {
        let first_path = "/redfish/v1/EventService/Events/records/hung";
        let second_path = "/redfish/v1/EventService/Events/records/waiting";
        let first_request_started = Arc::new(tokio::sync::Notify::new());
        let second_request_started = Arc::new(tokio::sync::Notify::new());
        let first_notification = Arc::clone(&first_request_started);
        let second_notification = Arc::clone(&second_request_started);
        let payload = c12_platform_record(second_path);
        let router = Router::new()
            .route(
                first_path,
                get(move || {
                    let first_notification = Arc::clone(&first_notification);
                    async move {
                        first_notification.notify_one();
                        std::future::pending::<Json<Value>>().await
                    }
                }),
            )
            .route(
                second_path,
                get(move || {
                    let second_notification = Arc::clone(&second_notification);
                    let payload = payload.clone();
                    async move {
                        second_notification.notify_one();
                        Json(payload)
                    }
                }),
            );
        let bmc = test_bmc(router);
        let event = referenced_event(&[first_path, second_path]);
        let fetch_permits = Arc::new(Semaphore::new(1));
        let task_permits = Arc::clone(&fetch_permits);

        let task = tokio::spawn(async move {
            event_to_logs(
                &event,
                &bmc,
                false,
                task_permits.as_ref(),
                Duration::from_secs(1),
                None,
                &carbide_instrument::Instrumentation::noop(),
            )
            .await
        });

        first_request_started.notified().await;
        assert_eq!(fetch_permits.available_permits(), 0);
        assert!(second_request_started.notified().now_or_never().is_none());

        task.await.expect("event resolution task should complete");
    }

    #[tokio::test(start_paused = true)]
    async fn referenced_event_record_batch_fetch_is_bounded() {
        let first_path = "/redfish/v1/EventService/Events/records/hung-1";
        let second_path = "/redfish/v1/EventService/Events/records/hung-2";
        let router = Router::new()
            .route(
                first_path,
                get(|| async { std::future::pending::<Json<Value>>().await }),
            )
            .route(
                second_path,
                get(|| async { std::future::pending::<Json<Value>>().await }),
            );
        let bmc = test_bmc(router);
        let started_at = tokio::time::Instant::now();

        let logs = event_to_logs_with_timeout(
            &referenced_event(&[first_path, second_path]),
            &bmc,
            false,
            EVENT_RECORD_RESOLUTION_TIMEOUT,
        )
        .await;

        assert!(logs.is_empty());
        assert_eq!(EVENT_RECORD_RESOLUTION_TIMEOUT, Duration::from_secs(10));
        assert_eq!(
            tokio::time::Instant::now() - started_at,
            EVENT_RECORD_RESOLUTION_TIMEOUT
        );
    }

    #[tokio::test(start_paused = true)]
    async fn slow_payload_does_not_block_sse_stream_polling() {
        let hung_path = "/redfish/v1/EventService/Events/records/hung";
        let good_path = "/redfish/v1/EventService/Events/records/good";
        let good_request_started = Arc::new(tokio::sync::Notify::new());
        let request_notification = Arc::clone(&good_request_started);
        let payload = c12_platform_record(good_path);
        let router = Router::new()
            .route(
                hung_path,
                get(|| async { std::future::pending::<Json<Value>>().await }),
            )
            .route(
                good_path,
                get(move || {
                    let request_notification = Arc::clone(&request_notification);
                    let payload = payload.clone();
                    async move {
                        request_notification.notify_one();
                        Json(payload)
                    }
                }),
            );
        let bmc = Arc::new(test_bmc(router));
        let sse_stream = futures::stream::iter([
            Ok(EventStreamPayload::Event(referenced_event(&[hung_path]))),
            Ok(EventStreamPayload::Event(referenced_event(&[good_path]))),
        ]);
        let mut event_stream = map_event_stream(
            sse_stream,
            bmc,
            false,
            2,
            None,
            carbide_instrument::Instrumentation::noop(),
        );
        let next_event = tokio::spawn(async move { event_stream.next().await });

        tokio::time::timeout(Duration::from_secs(1), good_request_started.notified())
            .await
            .expect("later SSE payload should be polled before the first payload times out");

        let event = next_event
            .await
            .expect("event stream task should complete")
            .expect("ready payload should emit an event")
            .expect("ready payload should emit a log");
        assert_eq!(
            attribute(log_record(&event), "oem.nvidia.error_id"),
            Some("CPLD-PSEQ-FAULT")
        );
    }

    #[test]
    fn fallback_occurrences_preserve_content_changes_and_exact_replays() {
        use crate::sink::event_mapper::{OpenBmcEventMapper, RedfishEventMapper};

        let payload = json!({
            "@odata.id": "/redfish/v1/EventService/SSE#/Events/0", "MemberId": "0",
            "EventType": "Alert", "MessageId": "Example.1.0.Event", "Message": "first",
            "MessageArgs": ["resource", "detail"], "EventTimestamp": "2026-10-03T00:00:01Z"
        });

        let record = serde_json::from_value(payload.clone()).unwrap();
        let event = record_to_log(&record, false, Vec::new());
        let expected = OpenBmcEventMapper.queue_key("bmc", &log_record(&event).attributes);

        for (field, value, same) in [
            ("Message", json!("first"), true),
            ("EventTimestamp", json!("2026-10-03T00:00:02Z"), false),
            ("Message", json!("second"), false),
            (
                "MessageArgs",
                json!(["resource", "changed later argument"]),
                false,
            ),
        ] {
            let mut changed = payload.clone();
            changed[field] = value;

            let record = serde_json::from_value(changed).unwrap();

            let event = record_to_log(
                &record,
                false,
                vec![(Cow::Borrowed("gpu_uuid"), "new enrichment".into())],
            );

            let record = log_record(&event);

            assert_eq!(
                OpenBmcEventMapper.queue_key("bmc", &record.attributes) == expected,
                same,
                "{field}"
            );
        }
    }

    #[test]
    fn diagnostic_payload_remains_behind_sink_gate() {
        let record: nv_redfish::schema::event::EventRecord = serde_json::from_value(json!({
            "@odata.id": "/redfish/v1/EventService/Events/records/cper",
            "MemberId": "0",
            "EventType": "Alert",
            "MessageId": "ResourceEvent.1.0.ResourceErrorsDetected",
            "Message": "PCIe error",
            "MessageSeverity": "Critical",
            "DiagnosticData": "base64-cper-payload",
            "DiagnosticDataType": "CPER",
            "CPER": {}
        }))
        .expect("valid CPER event record");

        let without_diagnostics = record_to_log(&record, false, Vec::new());
        let without_diagnostics = log_record(&without_diagnostics);
        assert_eq!(without_diagnostics.body, "PCIe error");
        assert!(without_diagnostics.diagnostic_record.is_none());

        let with_diagnostics = record_to_log(&record, true, Vec::new());
        let with_diagnostics = log_record(&with_diagnostics);
        assert_eq!(with_diagnostics.body, "PCIe error");
        assert!(with_diagnostics.diagnostic_record.is_some());
        assert_eq!(
            with_diagnostics.emitted_log_record(false).body,
            "PCIe error"
        );

        let emitted = with_diagnostics.emitted_log_record(true);
        let body: Value = serde_json::from_str(&emitted.body).expect("diagnostic body is JSON");
        assert_eq!(body["message"], "PCIe error");
        assert_eq!(body["diagnostic_data"], "base64-cper-payload");
    }

    fn severity_record(
        message_severity: Option<&str>,
        severity: Option<&str>,
    ) -> nv_redfish::schema::event::EventRecord {
        let mut value = json!({
            "@odata.id": "/redfish/v1/EventService/Events/records/1",
            "MemberId": "0",
            "EventType": "Alert",
            "MessageId": "Example.1.0.Event",
        });
        if let Some(message_severity) = message_severity {
            value["MessageSeverity"] = json!(message_severity);
        }
        if let Some(severity) = severity {
            value["Severity"] = json!(severity);
        }
        serde_json::from_value(value).expect("valid event record")
    }

    /// A LiteOn-shaped event with an empty `MessageId` carries the same derived
    /// identity over SSE as the periodic path derives for a null `MessageId`.
    #[test]
    fn empty_message_id_derives_identity_from_message() {
        let record: nv_redfish::schema::event::EventRecord = serde_json::from_value(json!({
            "@odata.id": "/redfish/v1/EventService/Events/records/1",
            "MemberId": "0",
            "EventType": "Alert",
            "MessageId": "",
            "Message": "PowerDevicePresence ( powerdevice1 chassis_SN: 613337RXX01X75101UG Assert )",
        }))
        .expect("valid event record");

        let event = record_to_log(&record, false, Vec::new());
        let log = log_record(&event);
        assert_eq!(attribute(log, "message_id"), None);
        assert_eq!(
            attribute(log, "message_family"),
            Some("PowerDevicePresence")
        );
        assert_eq!(attribute(log, "redfish.component"), Some("powerdevice1"));

        let event = record_to_log(&severity_record(None, None), false, Vec::new());
        let log = log_record(&event);
        assert_eq!(attribute(log, "message_id"), Some("Example.1.0.Event"));
        assert_eq!(attribute(log, "message_family"), None);
    }

    /// Exercises the severity chain through `record_to_log`: the schema field
    /// wins, a value the schema could not parse falls back to the raw
    /// `Severity` string, and `message_severity` is emitted only when the
    /// schema field parsed.
    #[test]
    fn severity_resolution_chain() {
        let event = record_to_log(
            &severity_record(Some("Critical"), Some("WARNING")),
            false,
            Vec::new(),
        );
        let record = log_record(&event);
        assert_eq!(record.severity, LogSeverity::Fatal);
        assert_eq!(
            attribute(record, "redfish.event.severity"),
            Some("Critical")
        );
        assert_eq!(attribute(record, "message_severity"), Some("Critical"));

        // "CRITICAL" is outside the schema, so MessageSeverity lands on
        // UnsupportedValue and the raw Severity string carries the value.
        let event = record_to_log(
            &severity_record(Some("CRITICAL"), Some("Critical")),
            false,
            Vec::new(),
        );
        let record = log_record(&event);
        assert_eq!(record.severity, LogSeverity::Fatal);
        assert_eq!(
            attribute(record, "redfish.event.severity"),
            Some("Critical")
        );
        assert_eq!(attribute(record, "message_severity"), None);

        let event = record_to_log(&severity_record(None, None), false, Vec::new());
        let record = log_record(&event);
        assert_eq!(record.severity, LogSeverity::Unspecified);
        assert_eq!(attribute(record, "redfish.event.severity"), Some("Unknown"));
        assert_eq!(attribute(record, "message_severity"), None);

        let event = record_to_log(&severity_record(Some("Meltdown"), None), false, Vec::new());
        let record = log_record(&event);
        assert_eq!(record.severity, LogSeverity::Unspecified);
        assert_eq!(attribute(record, "redfish.event.severity"), Some("Unknown"));
        assert_eq!(attribute(record, "message_severity"), None);
    }
}

/// Verifies the join that gives an SSE log record its GPU identity: discovery
/// records what occupies each chassis slot, and a log record naming that slot
/// in `OriginOfCondition` is attributed to the device found there.
#[cfg(test)]
mod gpu_enrichment_tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Instant;

    use arc_swap::ArcSwapOption;
    use bmc_mock::test_support::{TestBmc, nvidia_dgx_h100_bmc};
    use serde_json::json;

    use super::{gpu_attributes_for_record, gpu_slot_from_message_args};
    use crate::collectors::discovery::{
        gpu_identity_from_chassis, gpu_identity_from_processor, gpu_processor_ids,
    };
    use crate::collectors::inventory::{DiscoveredEntity, EntityInventory, SharedInventory};

    /// Build the inventory snapshot the way the discovery collector does —
    /// processors first, then chassis matched against them — so the join is
    /// exercised against identities the mock BMC actually serves.
    async fn h100_inventory() -> SharedInventory<TestBmc> {
        let h = nvidia_dgx_h100_bmc().await;

        let mut entities = Vec::new();

        let systems = h
            .service_root
            .systems()
            .await
            .expect("systems collection")
            .expect("systems collection is present");
        for system in systems.members().await.expect("system members") {
            let system = Arc::new(system);
            for processor in system
                .processors()
                .await
                .expect("processors")
                .unwrap_or_default()
            {
                let gpu = gpu_identity_from_processor::<TestBmc>(&processor);
                entities.push(DiscoveredEntity::Processor {
                    entity: Arc::new(processor),
                    system: system.clone(),
                    sensors: Vec::new(),
                    gpu,
                });
            }
        }

        let gpu_processors = gpu_processor_ids(&entities);

        let chassis_list = h
            .service_root
            .chassis()
            .await
            .expect("chassis collection")
            .expect("chassis collection is present");
        for chassis in chassis_list.members().await.expect("chassis members") {
            let gpu = gpu_identity_from_chassis::<TestBmc>(&chassis, &gpu_processors);
            entities.push(DiscoveredEntity::Chassis {
                entity: Arc::new(chassis),
                sensors: Vec::new(),
                shelf_power: None,
                gpu,
            });
        }

        Arc::new(ArcSwapOption::from_pointee(EntityInventory {
            entities,
            discovered_at: Instant::now(),
            generation: 1,
        }))
    }

    fn xid_record(origin: Option<&str>) -> nv_redfish::schema::event::EventRecord {
        let mut value = json!({
            "@odata.id": "/redfish/v1/EventService/SSE#/Events/1",
            "MemberId": "1",
            "EventType": "Alert",
            "MessageId": "Nvidia.1.0.XidError",
            "Message": "Xid 79: GPU has fallen off the bus",
            "MessageSeverity": "Critical",
        });
        if let Some(origin) = origin {
            value["OriginOfCondition"] = json!({ "@odata.id": origin });
        }
        serde_json::from_value(value).expect("valid event record")
    }

    fn attributes_of(
        inventory: Option<&SharedInventory<TestBmc>>,
        origin: Option<&str>,
    ) -> HashMap<String, String> {
        gpu_attributes_for_record(inventory, &xid_record(origin))
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect()
    }

    /// A driver event in the shape HGX firmware reports an Xid: the baseboard
    /// as origin, with the GPU named only in the message arguments.
    fn driver_event_record(origin: &str, args: &[&str]) -> nv_redfish::schema::event::EventRecord {
        serde_json::from_value(json!({
            "@odata.id": "/redfish/v1/EventService/SSE#/Events/1",
            "MemberId": "1",
            "EventType": "Alert",
            "MessageId": "ResourceEvent.1.0.ResourceErrorsDetected",
            "Message": "The resource property has detected errors.",
            "MessageArgs": args,
            "MessageSeverity": "Critical",
            "OriginOfCondition": { "@odata.id": origin },
        }))
        .expect("valid event record")
    }

    fn attributes_of_driver_event(
        inventory: &SharedInventory<TestBmc>,
        origin: &str,
        args: &[&str],
    ) -> HashMap<String, String> {
        gpu_attributes_for_record(Some(inventory), &driver_event_record(origin, args))
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect()
    }

    #[tokio::test]
    async fn gpu_origin_resolves_uuid_serial_and_model() {
        let inventory = h100_inventory().await;

        let attributes = attributes_of(Some(&inventory), Some("/redfish/v1/Chassis/HGX_GPU_SXM_3"));

        assert_eq!(
            attributes.get("gpu_model").map(String::as_str),
            Some("H100 80GB HBM3")
        );
        for key in ["gpu_uuid", "gpu_serial", "gpu_chassis_serial"] {
            assert!(
                attributes.contains_key(key),
                "expected a {key} attribute, got {attributes:?}"
            );
        }
    }

    /// A GPU event can name the GPU's processor rather than its chassis, so both
    /// origin shapes must resolve to the same device.
    #[tokio::test]
    async fn processor_origin_resolves_the_same_gpu_as_its_chassis() {
        let inventory = h100_inventory().await;

        let via_processor = attributes_of(
            Some(&inventory),
            Some("/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_SXM_3"),
        );
        let via_chassis =
            attributes_of(Some(&inventory), Some("/redfish/v1/Chassis/HGX_GPU_SXM_3"));

        assert!(
            via_processor.contains_key("gpu_uuid"),
            "got {via_processor:?}"
        );
        assert_eq!(via_processor.get("gpu_uuid"), via_chassis.get("gpu_uuid"));
        assert_eq!(
            via_processor.get("gpu_serial"),
            via_chassis.get("gpu_serial")
        );
    }

    /// The lookup key is the whole `@odata.id` rather than its last segment. A
    /// bare id would let a chassis origin resolve to a processor on a platform
    /// that reuses one id across the two collections.
    #[tokio::test]
    async fn gpu_origin_keys_are_whole_odata_ids() {
        let inventory = h100_inventory().await;
        let snapshot = inventory.load_full().expect("inventory snapshot");

        let keys: Vec<String> = snapshot
            .entities
            .iter()
            .filter(|entity| entity.gpu_identity().is_some())
            .filter_map(|entity| entity.gpu_origin_path())
            .collect();

        for expected in [
            "/redfish/v1/Chassis/HGX_GPU_SXM_1",
            "/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_SXM_1",
        ] {
            assert!(
                keys.iter().any(|key| key == expected),
                "expected {expected} among {keys:?}"
            );
        }
    }

    /// Each origin shape must resolve to its own variant. Only the chassis
    /// reports the enclosing module's serial, so resolving a chassis origin to a
    /// processor would silently drop `gpu_chassis_serial`.
    #[tokio::test]
    async fn each_origin_shape_resolves_its_own_variant() {
        let inventory = h100_inventory().await;

        let via_chassis =
            attributes_of(Some(&inventory), Some("/redfish/v1/Chassis/HGX_GPU_SXM_3"));
        let via_processor = attributes_of(
            Some(&inventory),
            Some("/redfish/v1/Systems/HGX_Baseboard_0/Processors/GPU_SXM_3"),
        );

        assert!(
            via_chassis.contains_key("gpu_chassis_serial"),
            "a chassis origin must resolve the chassis, got {via_chassis:?}"
        );
        assert!(
            !via_processor.contains_key("gpu_chassis_serial"),
            "a processor origin must resolve the processor, got {via_processor:?}"
        );
    }

    /// Two slots must not be attributed to the same physical GPU, which is the
    /// whole reason the label carries a UUID rather than the slot name.
    #[tokio::test]
    async fn distinct_slots_resolve_distinct_uuids() {
        let inventory = h100_inventory().await;

        let first = attributes_of(Some(&inventory), Some("/redfish/v1/Chassis/HGX_GPU_SXM_1"));
        let second = attributes_of(Some(&inventory), Some("/redfish/v1/Chassis/HGX_GPU_SXM_2"));

        assert_ne!(first.get("gpu_uuid"), second.get("gpu_uuid"));
        assert!(first.contains_key("gpu_uuid"));
    }

    #[tokio::test]
    async fn trailing_slash_in_origin_still_resolves() {
        let inventory = h100_inventory().await;

        let attributes =
            attributes_of(Some(&inventory), Some("/redfish/v1/Chassis/HGX_GPU_SXM_4/"));

        assert!(attributes.contains_key("gpu_uuid"), "got {attributes:?}");
    }

    #[tokio::test]
    async fn non_gpu_origin_yields_no_attributes() {
        let inventory = h100_inventory().await;

        assert!(
            attributes_of(Some(&inventory), Some("/redfish/v1/Chassis/HGX_Chassis_0")).is_empty()
        );
        assert!(
            attributes_of(Some(&inventory), Some("/redfish/v1/Systems/System_0")).is_empty(),
            "an origin outside the chassis collection must not match a chassis id"
        );
    }

    /// The case the origin lookup alone cannot serve: an Xid names the HGX
    /// baseboard as its origin, which holds eight GPUs, so the identity has to
    /// come from the GPU named in the message arguments.
    #[tokio::test]
    async fn baseboard_origin_xid_resolves_the_gpu_named_in_message_args() {
        let inventory = h100_inventory().await;

        let from_xid = attributes_of_driver_event(
            &inventory,
            "/redfish/v1/Systems/HGX_Baseboard_0",
            &[
                "GPU_SXM_1 Driver Event Message",
                "[Tue Apr 22 23:22:23 UTC 2025][7][00] XID 95 Uncontained: FBHUB. RST: Yes; D-RST: No",
            ],
        );

        assert!(
            from_xid.contains_key("gpu_uuid"),
            "an Xid must resolve its GPU, got {from_xid:?}"
        );

        // Must be the same device the slot's own chassis origin resolves to.
        let from_chassis =
            attributes_of(Some(&inventory), Some("/redfish/v1/Chassis/HGX_GPU_SXM_1"));
        assert_eq!(from_xid.get("gpu_uuid"), from_chassis.get("gpu_uuid"));
        assert_eq!(from_xid.get("gpu_serial"), from_chassis.get("gpu_serial"));
    }

    /// Two Xids from different slots must not collapse onto one GPU.
    #[tokio::test]
    async fn xids_from_different_slots_resolve_different_gpus() {
        let inventory = h100_inventory().await;
        let origin = "/redfish/v1/Systems/HGX_Baseboard_0";

        let first =
            attributes_of_driver_event(&inventory, origin, &["GPU_SXM_1 Driver Event Message", ""]);
        let second =
            attributes_of_driver_event(&inventory, origin, &["GPU_SXM_2 Driver Event Message", ""]);

        assert!(first.contains_key("gpu_uuid"));
        assert_ne!(first.get("gpu_uuid"), second.get("gpu_uuid"));
    }

    /// A resolvable origin is the better signal and must not be overridden by
    /// whatever the message text happens to name.
    #[tokio::test]
    async fn origin_takes_precedence_over_message_args() {
        let inventory = h100_inventory().await;

        let resolved = attributes_of_driver_event(
            &inventory,
            "/redfish/v1/Chassis/HGX_GPU_SXM_3",
            &["GPU_SXM_1 Driver Event Message", ""],
        );
        let slot_three = attributes_of(Some(&inventory), Some("/redfish/v1/Chassis/HGX_GPU_SXM_3"));

        assert_eq!(resolved.get("gpu_uuid"), slot_three.get("gpu_uuid"));
    }

    /// The fallback must not label events whose subject is not a discovered GPU,
    /// which is why the slot is compared by equality against inventory rather
    /// than by searching the message for a `GPU` substring.
    #[tokio::test]
    async fn message_args_naming_no_discovered_gpu_yield_no_attributes() {
        let inventory = h100_inventory().await;
        let origin = "/redfish/v1/Systems/HGX_Baseboard_0";

        for args in [
            // A sensor threshold event: names a GPU sensor, not a GPU.
            vec!["HGX_GPU_0_Temp_1", "3.96", "-0.05"],
            // A slot that does not exist on this baseboard.
            vec!["GPU_SXM_99 Driver Event Message", ""],
            // The root-of-trust component, which reports its own unrelated UUID.
            vec!["HGX_ERoT_GPU_SXM_1 Driver Event Message", ""],
            vec![],
        ] {
            let attributes = attributes_of_driver_event(&inventory, origin, &args);
            assert!(
                attributes.is_empty(),
                "args {args:?} must not resolve a GPU, got {attributes:?}"
            );
        }
    }

    /// The slot is the leading word, and is matched whole: a prefix test would
    /// let `GPU_SXM_1` also claim events belonging to `GPU_SXM_10`.
    #[test]
    fn slot_is_the_leading_word_of_the_first_argument() {
        let cases = [
            ("GPU_SXM_1 Driver Event Message", Some("GPU_SXM_1")),
            ("GPU_1 Driver Event Message", Some("GPU_1")),
            ("GPU_SXM_10 Driver Event Message", Some("GPU_SXM_10")),
        ];

        for (arg, expected) in cases {
            let args = vec![arg.to_string()];
            assert_eq!(gpu_slot_from_message_args(&args), expected, "{arg}");
        }

        assert_eq!(gpu_slot_from_message_args(&[]), None);
    }

    #[tokio::test]
    async fn records_without_origin_or_inventory_are_left_unenriched() {
        let inventory = h100_inventory().await;

        assert!(attributes_of(Some(&inventory), None).is_empty());
        assert!(attributes_of(None, Some("/redfish/v1/Chassis/HGX_GPU_SXM_1")).is_empty());

        // Before the first discovery pass completes the snapshot is empty.
        let empty: SharedInventory<TestBmc> = Arc::new(ArcSwapOption::empty());
        assert!(attributes_of(Some(&empty), Some("/redfish/v1/Chassis/HGX_GPU_SXM_1")).is_empty());
    }
}
