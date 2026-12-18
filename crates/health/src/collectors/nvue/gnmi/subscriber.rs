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

mod snapshot;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;

use carbide_uuid::rack::RackId;
use futures::stream::FuturesUnordered;
use prometheus::{Counter, Gauge, Histogram, HistogramOpts, IntGauge, Opts};
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;
use tokio::time::{Instant, Sleep};
use tokio_stream::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;

use self::snapshot::{Reconciliation, ReconciliationProcessor};
use super::client::{
    GnmiClient, GnmiClientConfig, GnmiSubscription, build_extended_subscribe_request,
    build_on_change_subscribe_request, build_sample_subscribe_request, build_snapshot_request,
    nvue_interface_subscribe_paths, nvue_leak_sensor_subscribe_path, nvue_subscribe_paths,
    system_events_prefix, system_events_subscribe_path,
};
use super::extended_processor::{EXTENDED_GNMI_STREAM_ID, ExtendedGnmiProcessor};
use super::on_change_processor::{
    GnmiOnChangeProcessor, ON_CHANGE_STREAM_ID_SYSTEM_EVENTS, OnChangeStreamMetrics,
};
use super::proto;
use super::sample_processor::{
    GnmiSampleProcessor, NVUE_GNMI_SAMPLE_STREAM_ID, now_unix_secs, supports_interface_path,
};
use crate::HealthError;
use crate::bmc::{CREDENTIAL_REFRESH_TIMEOUT, CredentialProvider};
use crate::collectors::runtime::{
    BackoffConfig, ExponentialBackoff, StreamingConnectionGuard, collector_metric_labels,
};
use crate::collectors::{Collector, ReachabilityService, endpoint_credential_rejected};
use crate::config::{MtlsProfileConfig, NvueGnmiConfig};
use crate::endpoint::{BmcAddr, BmcCredentials, BmcEndpoint};
use crate::metrics::CollectorRegistry;
use crate::sink::{CollectorEvent, DataSink, EventContext};

const INITIAL_RETRY_DELAY: Duration = Duration::from_secs(2);

// gRPC ConnectivityState values for `connection_state`. 0 (UNKNOWN) is the gauge default.
const IDLE: i64 = 1;
const CONNECTING: i64 = 2;
const READY: i64 = 3;
const TRANSIENT_FAILURE: i64 = 4;
const SHUTDOWN: i64 = 5;
const LEAK_SENSOR_STREAM_NAME: &str = "leak_sensors";
const LEAK_SENSOR_METRICS_SUFFIX: &str = "_leak_sensors";
const INTERFACE_STREAM_NAME: &str = "interfaces";
const INTERFACE_METRICS_SUFFIX: &str = "_interfaces";

pub(crate) struct GnmiStreamMetrics {
    pub(crate) connection_state: IntGauge,
    /// binary "is this stream live right now?" -- guard-managed, mirrors SSE's `connected` gauge
    pub(crate) connected: IntGauge,

    /// Binary readiness signal set after the current stream completes initial synchronization.
    pub(crate) synchronized: IntGauge,
    pub(crate) reconnections_total: Counter,
    pub(crate) server_initiated_closures_total: Counter,
    pub(crate) connection_established_timestamp: Gauge,
    pub(crate) connection_established_timestamp_seconds: Gauge,
    pub(crate) notifications_received_total: Counter,
    pub(crate) last_notification_timestamp: Gauge,
    pub(crate) last_notification_timestamp_seconds: Gauge,
    pub(crate) notification_processing_seconds: Histogram,
    pub(crate) stream_errors_total: Counter,
    pub(crate) monitored_entities: Gauge,
}

impl GnmiStreamMetrics {
    fn set_connection_established_timestamp(&self, timestamp: f64) {
        self.connection_established_timestamp.set(timestamp);
        self.connection_established_timestamp_seconds.set(timestamp);
    }

    pub(crate) fn set_last_notification_timestamp(&self, timestamp: f64) {
        self.last_notification_timestamp.set(timestamp);
        self.last_notification_timestamp_seconds.set(timestamp);
    }

    fn new(
        registry: &prometheus::Registry,
        prefix: &str,
        stream_name: &str,
        const_labels: HashMap<String, String>,
    ) -> Result<Self, HealthError> {
        let connection_state = IntGauge::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_connection_state"),
                "gRPC connection state: 0=UNKNOWN, 1=IDLE, 2=CONNECTING, 3=READY, 4=TRANSIENT_FAILURE, 5=SHUTDOWN",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(connection_state.clone()))?;

        let connected = IntGauge::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_stream_connected"),
                "1 while the stream is connected (READY), 0 otherwise. Mirrors the SSE collector's stream_connected gauge for aggregate streaming dashboards.",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(connected.clone()))?;

        let synchronized = IntGauge::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_stream_synchronized"),
                "1 after the current stream receives sync_response=true, 0 otherwise",
            )
            .const_labels(const_labels.clone()),
        )?;

        registry.register(Box::new(synchronized.clone()))?;

        let reconnections_total = Counter::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_reconnections_total"),
                "Total reconnection attempts",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(reconnections_total.clone()))?;

        let server_initiated_closures_total = Counter::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_server_initiated_closures_total"),
                "Total times the server closed the stream cleanly",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(server_initiated_closures_total.clone()))?;

        let connection_established_timestamp = Gauge::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_connection_established_timestamp"),
                "Unix timestamp when current connection was established. Compute uptime via time() - this_metric.",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(connection_established_timestamp.clone()))?;

        let connection_established_timestamp_seconds = Gauge::with_opts(
            Opts::new(
                format!(
                    "{prefix}_nvue_gnmi{stream_name}_connection_established_timestamp_seconds"
                ),
                "Unix timestamp in seconds when current connection was established. Compute uptime via time() - this_metric.",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(connection_established_timestamp_seconds.clone()))?;

        let notifications_received_total = Counter::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_notifications_received_total"),
                "Total notification messages received",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(notifications_received_total.clone()))?;

        let last_notification_timestamp = Gauge::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_last_notification_timestamp"),
                "Unix timestamp of most recent notification",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(last_notification_timestamp.clone()))?;

        let last_notification_timestamp_seconds = Gauge::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_last_notification_timestamp_seconds"),
                "Unix timestamp in seconds of most recent notification",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(last_notification_timestamp_seconds.clone()))?;

        let notification_processing_seconds = Histogram::with_opts(
            HistogramOpts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_notification_processing_seconds"),
                "Per-notification processing time",
            )
            .const_labels(const_labels.clone())
            .buckets(vec![0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0]),
        )?;
        registry.register(Box::new(notification_processing_seconds.clone()))?;

        let stream_errors_total = Counter::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_stream_errors_total"),
                "Total stream errors",
            )
            .const_labels(const_labels.clone()),
        )?;
        registry.register(Box::new(stream_errors_total.clone()))?;

        let monitored_entities = Gauge::with_opts(
            Opts::new(
                format!("{prefix}_nvue_gnmi{stream_name}_monitored_entities"),
                "Unique entities in most recent notification batch",
            )
            .const_labels(const_labels),
        )?;
        registry.register(Box::new(monitored_entities.clone()))?;

        Ok(Self {
            connection_state,
            connected,
            synchronized,
            reconnections_total,
            server_initiated_closures_total,
            connection_established_timestamp,
            connection_established_timestamp_seconds,
            notifications_received_total,
            last_notification_timestamp,
            last_notification_timestamp_seconds,
            notification_processing_seconds,
            stream_errors_total,
            monitored_entities,
        })
    }
}

#[cfg(test)]
pub(super) fn test_gnmi_stream_metrics() -> GnmiStreamMetrics {
    GnmiStreamMetrics::new(
        &prometheus::Registry::new(),
        "test",
        "_extended",
        HashMap::new(),
    )
    .unwrap()
}

struct GnmiStreamConfig {
    client_provider: GnmiClientProvider,
    paths: Vec<proto::Path>,
    sample_interval_nanos: u64,
    reconcile_interval: Duration,
}

fn request_path_names(paths: &[proto::Path]) -> Vec<String> {
    paths
        .iter()
        .map(|path| {
            let mut name = String::from("/");
            for (index, element) in path.elem.iter().enumerate() {
                if index > 0 {
                    name.push('/');
                }
                name.push_str(&element.name);
            }
            name
        })
        .collect()
}

struct GnmiSampleStreamState {
    config: GnmiStreamConfig,
    stream_metrics: GnmiStreamMetrics,
    processor: GnmiSampleProcessor,
}

struct GnmiOnChangeStreamState {
    reconcile_interval: Duration,
    client_provider: GnmiClientProvider,
    stream_metrics: GnmiStreamMetrics,
    processor: GnmiOnChangeProcessor,
}

struct ExtendedGnmiStreamState {
    reconcile_interval: Duration,
    client_provider: GnmiClientProvider,
    request: proto::SubscribeRequest,
    stream_metrics: GnmiStreamMetrics,
    processor: ExtendedGnmiProcessor,
}

enum GnmiStream {
    Sample,
    Interfaces,
    LeakSensors,
    SystemEvents,
    Additional { subscription: String },
}

struct GnmiStreamTask {
    stream: GnmiStream,
    handle: JoinHandle<()>,
}

/// Endpoint-owned incremental readings retained across collector replacement.
#[derive(Default)]
pub(crate) struct GnmiRetainedCache {
    event_rows: super::on_change_processor::SharedEventRows,
    extended: HashMap<String, super::reconciliation::SharedMetricSources>,
}

#[cfg(test)]
impl GnmiRetainedCache {
    /// Seeds a retained reading to exercise discovery's cache handoff without a live stream.
    pub(crate) fn seed_metric(&mut self, subscription: &str, sample: crate::sink::MetricSample) {
        let key = (
            sample.key.clone(),
            sample.metric_type.clone(),
            sample.unit.clone(),
        );

        let sources = self.extended.entry(subscription.to_string()).or_default();

        sources
            .lock()
            .unwrap()
            .insert(key, (Vec::new(), Some(sample)));
    }
}

struct GnmiCollectorPlan {
    sample: GnmiSampleStreamState,
    interface: Option<GnmiSampleStreamState>,
    leak_sensor: Option<GnmiSampleStreamState>,
    on_change: Option<GnmiOnChangeStreamState>,
    extended: Vec<ExtendedGnmiStreamState>,
    sample_event_context: EventContext,
    on_change_event_context: Option<EventContext>,
    extended_event_context: Option<EventContext>,
}

#[derive(Clone)]
struct GnmiClientProvider {
    switch_id: String,
    rack_id: Option<RackId>,
    switch_connect_host: String,
    port: u16,
    request_timeout: Duration,
    initial_retry_delay: Duration,
    dangerously_skip_tls_verification: bool,

    // Streaming subscriptions build a fresh gNMI client on reconnect, so
    // rotated mTLS profile files are adopted after the stream reconnects.
    tls_config: Option<MtlsProfileConfig>,
    credentials: Arc<GnmiCredentialCache>,
}

struct GnmiCredentialCache {
    credential_provider: Arc<dyn CredentialProvider>,
    addr: BmcAddr,
    init: OnceCell<()>,
    cached: RwLock<Option<InstalledGnmiCredentials>>,
    credential_rejection_sink: Option<(Arc<dyn DataSink>, EventContext)>,
}

struct InstalledGnmiCredentials {
    credentials: GnmiUsernamePassword,
    generation: u64,

    // Allows one warning if refreshed credentials are rejected before this generation syncs.
    check_after_refresh: bool,

    // Shared rejection evidence survives failed or cancelled refreshes until
    // this generation synchronizes or is replaced.
    observed_rejection: bool,
}

#[derive(Clone, Debug)]
struct GnmiUsernamePassword {
    username: Option<String>,
    password: Option<String>,
}

/// Carries built-in or additional stream identity and requested paths into logs.
#[derive(Clone, Copy)]
struct StreamDiagnostics<'a> {
    switch_id: &'a str,
    stream: Option<&'a str>,
    subscription: Option<&'a str>,
    paths: Option<&'a [proto::Path]>,
}

/// Owns an RPC and its initial-sync deadline across every subscription mode.
///
/// Terminal responses release both RPC directions before yielding the failure.
/// EOF is emitted once so callers distinguish a clean closure from a failure.
/// In-band errors terminate the RPC before and after synchronization.
struct SubscriptionResponses<S> {
    stream: Option<S>,
    sync_timer: Option<Pin<Box<Sleep>>>,
    sync_timeout: Duration,
}

impl<S> SubscriptionResponses<S> {
    fn new(stream: S, sync_timeout: Duration) -> Self {
        Self {
            stream: Some(stream),
            sync_timer: Some(Box::pin(tokio::time::sleep(sync_timeout))),
            sync_timeout,
        }
    }

    /// Releases the RPC when its cumulative initial-sync deadline expires.
    fn expire(&mut self, now: Instant) -> Option<tonic::Status> {
        if self.sync_timer.as_ref()?.deadline() > now {
            return None;
        }

        self.stream = None;
        self.sync_timer = None;

        Some(tonic::Status::deadline_exceeded(format!(
            "gNMI stream did not synchronize within {:?}",
            self.sync_timeout
        )))
    }
}

impl<S> Stream for SubscriptionResponses<S>
where
    S: Stream<Item = Result<proto::SubscribeResponse, tonic::Status>> + Unpin,
{
    type Item = Result<Option<proto::SubscribeResponse>, tonic::Status>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let owner = self.get_mut();

        if let Some(timer) = &mut owner.sync_timer
            && timer.as_mut().poll(cx).is_ready()
            && let Some(error) = owner.expire(Instant::now())
        {
            return Poll::Ready(Some(Err(error)));
        }

        let Some(stream) = owner.stream.as_mut() else {
            return Poll::Ready(None);
        };

        let result = match Pin::new(stream).poll_next(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Some(Ok(response))) => {
                match response.response.as_ref() {
                    Some(proto::subscribe_response::Response::SyncResponse(true)) => {
                        owner.sync_timer = None;
                    }
                    #[allow(deprecated, reason = "accept legacy in-band gNMI errors")]
                    Some(proto::subscribe_response::Response::Error(error)) => {
                        let code = i32::try_from(error.code)
                            .map(tonic::Code::from_i32)
                            .unwrap_or(tonic::Code::Unknown);

                        owner.stream = None;
                        owner.sync_timer = None;

                        return Poll::Ready(Some(Err(tonic::Status::new(
                            code,
                            error.message.clone(),
                        ))));
                    }
                    _ => {}
                }

                return Poll::Ready(Some(Ok(Some(response))));
            }
            Poll::Ready(Some(Err(error))) => Err(error),
            Poll::Ready(None) => Ok(None),
        };

        owner.stream = None;
        owner.sync_timer = None;

        Poll::Ready(Some(result))
    }
}

/// Processes responses until `sync_response=true` completes initial synchronization.
///
/// The timeout covers the complete synchronization period; updates received
/// before synchronization are processed without extending it. EOF records a
/// clean server closure, while a timeout or error records a stream failure and
/// refreshes rejected credentials. Every non-ready exit returns `None` so the
/// caller can apply reconnect backoff. The helper owns the connection guard
/// during synchronization and releases it before credential refresh can block.
/// Success returns the connection and synchronization guards for the caller to
/// hold until that stream ends; every other exit releases the connection guard.
async fn await_stream_synchronization<S, F>(
    cancel_token: &CancellationToken,
    responses: &mut SubscriptionResponses<S>,
    client_provider: &GnmiClientProvider,
    credential_generation: u64,
    stream_metrics: &GnmiStreamMetrics,
    diagnostics: StreamDiagnostics<'_>,
    mut process_response: F,
) -> Option<(StreamingConnectionGuard, StreamingConnectionGuard)>
where
    S: Stream<Item = Result<proto::SubscribeResponse, tonic::Status>> + Unpin,
    F: FnMut(&proto::SubscribeResponse) -> Result<(), tonic::Status>,
{
    let connection_guard = StreamingConnectionGuard::inc(stream_metrics.connected.clone());

    let receive_until_synchronized = async {
        loop {
            let Some(response) = responses.next().await.transpose()?.flatten() else {
                return Ok(false);
            };

            match response.response.as_ref() {
                Some(proto::subscribe_response::Response::SyncResponse(true)) => {
                    return Ok(true);
                }
                Some(proto::subscribe_response::Response::SyncResponse(false)) => continue,
                _ => process_response(&response)?,
            }
        }
    };

    let Some(result) = cancel_token
        .run_until_cancelled(receive_until_synchronized)
        .await
    else {
        stream_metrics.connection_state.set(SHUTDOWN);

        tracing::info!(
            switch_id = %diagnostics.switch_id,
            stream = diagnostics.stream,
            subscription = diagnostics.subscription,
            requested_paths = ?diagnostics.paths.map(request_path_names),
            rack_id = client_provider.rack_id.as_ref().map(tracing::field::display),
            "gNMI stream synchronization cancelled"
        );

        return None;
    };

    match result {
        Ok(true) => {
            client_provider
                .credentials
                .observe_sync(credential_generation);

            Some((
                connection_guard,
                StreamingConnectionGuard::inc(stream_metrics.synchronized.clone()),
            ))
        }
        Ok(false) => {
            stream_metrics.connection_state.set(IDLE);
            stream_metrics.server_initiated_closures_total.inc();
            None
        }
        Err(error) => {
            stream_metrics.connection_state.set(TRANSIENT_FAILURE);
            stream_metrics.stream_errors_total.inc();
            stream_metrics.reconnections_total.inc();

            // Keep `connected` at zero while the failed stream refreshes credentials.
            drop(connection_guard);

            cancel_token
                .run_until_cancelled(
                    client_provider.refresh_status_auth_if_needed(&error, credential_generation),
                )
                .await;

            tracing::warn!(
                error = ?error,
                switch_id = %diagnostics.switch_id,
                stream = diagnostics.stream,
                subscription = diagnostics.subscription,
                requested_paths = ?diagnostics.paths.map(request_path_names),
                rack_id = client_provider.rack_id.as_ref().map(tracing::field::display),
                "gNMI stream failed before synchronization; backing off"
            );

            None
        }
    }
}

impl GnmiClientProvider {
    async fn new_client(&self) -> Result<(GnmiClient, u64), HealthError> {
        let (credentials, generation) = self.credentials.ensure().await?;
        Ok((
            GnmiClient::new(GnmiClientConfig {
                switch_id: self.switch_id.clone(),
                rack_id: self.rack_id.clone(),
                host: self.switch_connect_host.clone(),
                port: self.port,
                username: credentials.username,
                password: credentials.password,
                request_timeout: self.request_timeout,
                dangerously_skip_tls_verification: self.dangerously_skip_tls_verification,
                tls_config: self.tls_config.clone(),
            }),
            generation,
        ))
    }

    async fn refresh_auth_if_needed(&self, error: &HealthError, observed_generation: u64) {
        if let HealthError::GnmiStatus(status) = error {
            self.refresh_status_auth_if_needed(status, observed_generation)
                .await;
        }
    }

    async fn refresh_status_auth_if_needed(
        &self,
        status: &tonic::Status,
        observed_generation: u64,
    ) {
        if is_gnmi_auth_status(status)
            && let Err(refresh_error) = self.credentials.refresh(observed_generation, status).await
        {
            tracing::error!(
                error = ?refresh_error,
                original_error = ?status,
                switch_id = %self.switch_id,
                rack_id = self.rack_id.as_ref().map(tracing::field::display),
                "Failed to refresh NVUE gNMI credentials after authentication error"
            );
        }
    }
}

fn is_gnmi_auth_status(status: &tonic::Status) -> bool {
    matches!(
        status.code(),
        tonic::Code::Unauthenticated | tonic::Code::PermissionDenied
    )
}

struct GnmiStreamOpenError {
    error: HealthError,
    credential_generation: Option<u64>,
}

async fn subscribe_with_cached_credentials(
    client_provider: &GnmiClientProvider,
    request: proto::SubscribeRequest,
) -> Result<(GnmiSubscription, u64), GnmiStreamOpenError> {
    let (client, credential_generation) =
        client_provider
            .new_client()
            .await
            .map_err(|error| GnmiStreamOpenError {
                error,
                credential_generation: None,
            })?;

    let stream = client
        .subscribe_request(request)
        .await
        .map_err(|error| GnmiStreamOpenError {
            error,
            credential_generation: Some(credential_generation),
        })?;

    Ok((stream, credential_generation))
}

impl GnmiCredentialCache {
    fn new(
        credential_provider: Arc<dyn CredentialProvider>,
        addr: BmcAddr,
        credential_rejection_sink: Option<(Arc<dyn DataSink>, EventContext)>,
    ) -> Self {
        Self {
            credential_provider,
            addr,
            init: OnceCell::new(),
            cached: RwLock::new(None),
            credential_rejection_sink,
        }
    }

    async fn ensure(&self) -> Result<(GnmiUsernamePassword, u64), HealthError> {
        if let Some(credentials) = self.cached_credentials()? {
            return Ok(credentials);
        }

        self.init
            .get_or_try_init(|| async {
                let credentials =
                    fetch_gnmi_username_password(self.credential_provider.clone(), &self.addr)
                        .await?;
                self.store_credentials(credentials)?;
                Ok::<_, HealthError>(())
            })
            .await?;

        let credentials = self.cached_credentials()?.ok_or_else(|| {
            HealthError::GnmiError("NVUE gNMI credential cache initialized empty".to_string())
        })?;
        Ok(credentials)
    }

    async fn refresh(
        &self,
        observed_generation: u64,
        status: &tonic::Status,
    ) -> Result<(), HealthError> {
        let rejected = status.code() == tonic::Code::Unauthenticated;

        let warn = {
            let mut cached = self.cached.write().map_err(|_| {
                HealthError::GnmiError("NVUE gNMI credential cache lock poisoned".to_string())
            })?;

            let Some(installed) = cached
                .as_mut()
                .filter(|item| item.generation == observed_generation)
            else {
                return Ok(());
            };

            installed.observed_rejection |= rejected;

            rejected && std::mem::take(&mut installed.check_after_refresh)
        };

        if warn && let Some((sink, context)) = &self.credential_rejection_sink {
            sink.handle_event(
                context,
                &endpoint_credential_rejected(ReachabilityService::Gnmi),
            );
        }

        tracing::warn!(
            error = ?status,
            endpoint = ?self.addr,
            "NVUE gNMI authentication failed, refreshing credentials"
        );

        let credentials = fetch_gnmi_username_password(
            self.credential_provider.clone(),
            &self.addr,
        )
        .await
        .map_err(|refresh_error| {
            HealthError::GnmiError(format!(
                "Failed to refresh NVUE gNMI credentials after auth error {status}: {refresh_error}"
            ))
        })?;

        let mut cached = self.cached.write().map_err(|_| {
            HealthError::GnmiError("NVUE gNMI credential cache lock poisoned".to_string())
        })?;

        if let Some(installed) = cached
            .as_mut()
            .filter(|item| item.generation == observed_generation)
        {
            *installed = InstalledGnmiCredentials {
                credentials,
                generation: observed_generation.wrapping_add(1),
                check_after_refresh: rejected || installed.observed_rejection,
                observed_rejection: false,
            };
        }

        Ok(())
    }

    fn cached_credentials(&self) -> Result<Option<(GnmiUsernamePassword, u64)>, HealthError> {
        let cached = self.cached.read().map_err(|_| {
            HealthError::GnmiError("NVUE gNMI credential cache lock poisoned".to_string())
        })?;

        Ok(cached
            .as_ref()
            .map(|installed| (installed.credentials.clone(), installed.generation)))
    }

    fn store_credentials(&self, credentials: GnmiUsernamePassword) -> Result<(), HealthError> {
        let mut cached = self.cached.write().map_err(|_| {
            HealthError::GnmiError("NVUE gNMI credential cache lock poisoned".to_string())
        })?;

        *cached = Some(InstalledGnmiCredentials {
            credentials,
            generation: 1,
            check_after_refresh: false,
            observed_rejection: false,
        });

        Ok(())
    }

    fn observe_sync(&self, generation: u64) {
        if let Ok(mut cached) = self.cached.write()
            && let Some(installed) = cached.as_mut().filter(|item| item.generation == generation)
        {
            installed.check_after_refresh = false;
            installed.observed_rejection = false;
        }
    }
}

async fn fetch_gnmi_username_password(
    provider: Arc<dyn CredentialProvider>,
    addr: &BmcAddr,
) -> Result<GnmiUsernamePassword, HealthError> {
    let credentials =
        tokio::time::timeout(CREDENTIAL_REFRESH_TIMEOUT, provider.fetch_credentials(addr))
            .await
            .map_err(|_elapsed| {
                HealthError::GnmiError(format!(
                    "Timed out after {}s fetching NVUE gNMI credentials",
                    CREDENTIAL_REFRESH_TIMEOUT.as_secs(),
                ))
            })??;

    match credentials {
        BmcCredentials::UsernamePassword { username, password } => Ok(GnmiUsernamePassword {
            username: Some(username),
            password,
        }),
        BmcCredentials::SessionToken { .. } => Err(HealthError::GnmiError(
            "NVUE gNMI collector requires username/password credentials".to_string(),
        )),
    }
}

fn build_gnmi_collector_plan(
    endpoint: &BmcEndpoint,
    gnmi_config: &NvueGnmiConfig,
    client_provider: GnmiClientProvider,
    collector_registry: &CollectorRegistry,
    data_sink: Option<Arc<dyn DataSink>>,
    switch_id: String,
    retained: &mut GnmiRetainedCache,
) -> Result<GnmiCollectorPlan, HealthError> {
    gnmi_config.validate().map_err(HealthError::GnmiError)?;

    if let Some(paths) = &gnmi_config.paths.interface_paths {
        for (index, path) in paths.iter().enumerate() {
            if !supports_interface_path(path) {
                return Err(HealthError::GnmiError(format!(
                    "collectors.nvue.gnmi.paths.interface_paths[{index}] /interfaces/interface/{} has no built-in interface metric mapping",
                    path.join("/")
                )));
            }
        }
    }

    let registry = collector_registry.registry();
    let prefix = collector_registry.prefix();
    let endpoint_key = endpoint.key();
    let sample_event_context = EventContext::from_endpoint(endpoint, NVUE_GNMI_SAMPLE_STREAM_ID);
    let extended_context = EventContext::from_endpoint(endpoint, EXTENDED_GNMI_STREAM_ID);
    let reconcile_interval = gnmi_config.reconcile_interval.unwrap_or_default();

    let extended_event_context =
        (!gnmi_config.additional_subscriptions.is_empty()).then(|| extended_context.clone());

    let sample_labels =
        collector_metric_labels(NVUE_GNMI_SAMPLE_STREAM_ID, endpoint_key.clone(), endpoint);

    let sample_stream_metrics = GnmiStreamMetrics::new(registry, prefix, "", sample_labels)?;

    let sample_config = GnmiStreamConfig {
        client_provider: client_provider.clone(),
        paths: nvue_subscribe_paths(&gnmi_config.paths),
        sample_interval_nanos: gnmi_config.sample_interval.as_nanos() as u64,
        reconcile_interval,
    };

    let sample = GnmiSampleStreamState {
        config: sample_config,
        stream_metrics: sample_stream_metrics,
        processor: GnmiSampleProcessor::new(
            data_sink.clone(),
            sample_event_context.clone(),
            switch_id.clone(),
            None,
            !reconcile_interval.is_zero(),
        ),
    };

    // Keep selected paths on their own stream so a rejected leaf does not
    // interrupt component or platform telemetry on the primary stream.
    let interface = if gnmi_config.paths.interface_paths.is_some() {
        let labels =
            collector_metric_labels(NVUE_GNMI_SAMPLE_STREAM_ID, endpoint_key.clone(), endpoint);

        let stream_metrics =
            GnmiStreamMetrics::new(registry, prefix, INTERFACE_METRICS_SUFFIX, labels)?;

        Some(GnmiSampleStreamState {
            config: GnmiStreamConfig {
                client_provider: client_provider.clone(),
                paths: nvue_interface_subscribe_paths(&gnmi_config.paths),
                sample_interval_nanos: gnmi_config.sample_interval.as_nanos() as u64,
                reconcile_interval,
            },
            stream_metrics,
            processor: GnmiSampleProcessor::new(
                data_sink.clone(),
                sample_event_context.clone(),
                switch_id.clone(),
                Some(INTERFACE_STREAM_NAME),
                !reconcile_interval.is_zero(),
            ),
        })
    } else {
        None
    };

    let leak_sensor = if gnmi_config.paths.leak_sensors_enabled {
        let labels =
            collector_metric_labels(NVUE_GNMI_SAMPLE_STREAM_ID, endpoint_key.clone(), endpoint);

        let stream_metrics =
            GnmiStreamMetrics::new(registry, prefix, LEAK_SENSOR_METRICS_SUFFIX, labels)?;

        Some(GnmiSampleStreamState {
            config: GnmiStreamConfig {
                client_provider: client_provider.clone(),
                paths: vec![nvue_leak_sensor_subscribe_path()],
                sample_interval_nanos: gnmi_config.sample_interval.as_nanos() as u64,
                reconcile_interval,
            },
            stream_metrics,
            processor: GnmiSampleProcessor::new(
                data_sink.clone(),
                sample_event_context.clone(),
                switch_id.clone(),
                Some(LEAK_SENSOR_STREAM_NAME),
                !reconcile_interval.is_zero(),
            ),
        })
    } else {
        None
    };

    let mut extended = Vec::with_capacity(gnmi_config.additional_subscriptions.len());

    for subscription in &gnmi_config.additional_subscriptions {
        let mut labels =
            collector_metric_labels(EXTENDED_GNMI_STREAM_ID, endpoint_key.clone(), endpoint);

        labels.insert("subscription".to_string(), subscription.name.clone());

        extended.push(ExtendedGnmiStreamState {
            reconcile_interval,
            client_provider: client_provider.clone(),
            request: build_extended_subscribe_request(subscription)?,
            stream_metrics: GnmiStreamMetrics::new(registry, prefix, "_extended", labels)?,
            processor: ExtendedGnmiProcessor::new(
                subscription,
                data_sink.clone(),
                extended_context.clone(),
                switch_id.clone(),
                Some(
                    retained
                        .extended
                        .entry(subscription.name.clone())
                        .or_default()
                        .clone(),
                ),
            ),
        });
    }

    let mut on_change_event_context = None;

    let on_change = if gnmi_config.system_events_enabled {
        let labels =
            collector_metric_labels(ON_CHANGE_STREAM_ID_SYSTEM_EVENTS, endpoint_key, endpoint);

        let stream_metrics = GnmiStreamMetrics::new(registry, prefix, "_events", labels.clone())?;

        let row_metrics = OnChangeStreamMetrics::new(
            registry,
            prefix,
            ON_CHANGE_STREAM_ID_SYSTEM_EVENTS,
            labels,
        )?;

        let event_context =
            EventContext::from_endpoint(endpoint, ON_CHANGE_STREAM_ID_SYSTEM_EVENTS);

        on_change_event_context = Some(event_context.clone());

        Some(GnmiOnChangeStreamState {
            reconcile_interval,
            client_provider,
            stream_metrics,
            processor: GnmiOnChangeProcessor::new(
                ON_CHANGE_STREAM_ID_SYSTEM_EVENTS.to_string(),
                row_metrics,
                data_sink,
                event_context,
                switch_id,
                Some(retained.event_rows.clone()),
            ),
        })
    } else {
        None
    };

    Ok(GnmiCollectorPlan {
        sample,
        interface,
        leak_sensor,
        on_change,
        extended,
        sample_event_context,
        on_change_event_context,
        extended_event_context,
    })
}

pub(crate) fn spawn_gnmi_collector(
    endpoint: &BmcEndpoint,
    gnmi_config: &NvueGnmiConfig,
    credential_provider: Arc<dyn CredentialProvider>,
    collector_registry: Arc<CollectorRegistry>,
    data_sink: Option<Arc<dyn DataSink>>,
    tls_config: Option<MtlsProfileConfig>,
    retained: &mut GnmiRetainedCache,
) -> Result<Collector, HealthError> {
    spawn_gnmi_collector_with_settings(
        endpoint,
        GnmiCollectorSettings {
            gnmi_config,
            initial_retry_delay: INITIAL_RETRY_DELAY,
        },
        credential_provider,
        collector_registry,
        data_sink,
        tls_config,
        retained,
    )
}

pub(super) struct GnmiCollectorSettings<'a> {
    pub(super) gnmi_config: &'a NvueGnmiConfig,
    pub(super) initial_retry_delay: Duration,
}

pub(super) fn spawn_gnmi_collector_with_settings(
    endpoint: &BmcEndpoint,
    settings: GnmiCollectorSettings<'_>,
    credential_provider: Arc<dyn CredentialProvider>,
    collector_registry: Arc<CollectorRegistry>,
    data_sink: Option<Arc<dyn DataSink>>,
    tls_config: Option<MtlsProfileConfig>,
    retained: &mut GnmiRetainedCache,
) -> Result<Collector, HealthError> {
    let GnmiCollectorSettings {
        gnmi_config,
        initial_retry_delay,
    } = settings;

    let switch_id = endpoint.log_identity().into_owned();

    let switch_connect_host = endpoint.switch_connect_host_for_uri().into_owned();

    let client_provider = GnmiClientProvider {
        switch_id: switch_id.clone(),
        rack_id: endpoint.rack_id.clone(),
        switch_connect_host,
        port: gnmi_config.gnmi_port,
        request_timeout: gnmi_config.request_timeout,
        initial_retry_delay,
        dangerously_skip_tls_verification: gnmi_config.dangerously_skip_tls_verification,
        tls_config,
        credentials: Arc::new(GnmiCredentialCache::new(
            credential_provider,
            endpoint.addr.clone(),
            data_sink.as_ref().map(|sink| {
                (
                    sink.clone(),
                    EventContext::from_endpoint(endpoint, ReachabilityService::Gnmi.as_str()),
                )
            }),
        )),
    };

    let plan = build_gnmi_collector_plan(
        endpoint,
        gnmi_config,
        client_provider,
        &collector_registry,
        data_sink.clone(),
        switch_id.clone(),
        retained,
    )?;

    let sample_enabled = !plan.sample.config.paths.is_empty();

    let sample_collector_enabled =
        sample_enabled || plan.interface.is_some() || plan.leak_sensor.is_some();

    let GnmiCollectorPlan {
        sample,
        interface,
        leak_sensor,
        on_change,
        extended,
        sample_event_context,
        on_change_event_context,
        extended_event_context,
    } = plan;

    let collector_removed_data_sink = data_sink;

    Ok(Collector::spawn_task(move |cancel_token| async move {
        // Keep the subregistry registered until all gNMI stream tasks finish.
        let _collector_registry = collector_registry;

        let sample_task = sample_enabled.then(|| GnmiStreamTask {
            stream: GnmiStream::Sample,
            handle: tokio::spawn(gnmi_sample_task(
                cancel_token.clone(),
                sample.config,
                sample.stream_metrics,
                sample.processor,
            )),
        });

        let interface_task = interface.map(|state| GnmiStreamTask {
            stream: GnmiStream::Interfaces,
            handle: tokio::spawn(gnmi_sample_task(
                cancel_token.clone(),
                state.config,
                state.stream_metrics,
                state.processor,
            )),
        });

        let leak_sensor_task = leak_sensor.map(|state| GnmiStreamTask {
            stream: GnmiStream::LeakSensors,
            handle: tokio::spawn(gnmi_sample_task(
                cancel_token.clone(),
                state.config,
                state.stream_metrics,
                state.processor,
            )),
        });

        let on_change_task = on_change.map(|state| GnmiStreamTask {
            stream: GnmiStream::SystemEvents,
            handle: tokio::spawn(gnmi_on_change_task(
                cancel_token.clone(),
                state.client_provider,
                state.stream_metrics,
                state.processor,
                state.reconcile_interval,
            )),
        });

        let tasks = [
            sample_task,
            interface_task,
            leak_sensor_task,
            on_change_task,
        ]
        .into_iter()
        .flatten()
        .chain(extended.into_iter().map(|state| GnmiStreamTask {
            stream: GnmiStream::Additional {
                subscription: state.processor.subscription_name.clone(),
            },
            handle: tokio::spawn(gnmi_extended_task(cancel_token.clone(), state)),
        }))
        .collect();

        supervise_gnmi_tasks(&cancel_token, &switch_id, tasks).await;

        if let Some(data_sink) = collector_removed_data_sink.as_deref() {
            if sample_collector_enabled {
                data_sink.handle_event(&sample_event_context, &CollectorEvent::CollectorRemoved);
            }

            if let Some(event_context) = &on_change_event_context {
                data_sink.handle_event(event_context, &CollectorEvent::CollectorRemoved);
            }

            if let Some(event_context) = &extended_event_context {
                data_sink.handle_event(event_context, &CollectorEvent::CollectorRemoved);
            }
        }
    }))
}

/// Joins all stream tasks concurrently, including during normal cancellation.
/// An unexpected exit cancels siblings; an empty plan waits for cancellation.
/// The caller then removes telemetry and releases its registry. Discovery replaces
/// the finished collector on its next successful pass, using its retained readings.
/// A persistent replay failure can fail each replacement; it does not request an
/// immediate pass, so retries remain bounded by the discovery cadence.
async fn supervise_gnmi_tasks(
    cancel_token: &CancellationToken,
    switch_id: &str,
    tasks: Vec<GnmiStreamTask>,
) {
    // An enabled collector may have no streams. Keep its registration until
    // cancellation so discovery does not repeatedly recreate the empty plan.
    if tasks.is_empty() {
        cancel_token.cancelled().await;
        return;
    }

    // Keep each identity outside its task so the failure log can name a panicked stream.
    let mut running = tasks
        .into_iter()
        .map(|task| async move { (task.stream, task.handle.await) })
        .collect::<FuturesUnordered<_>>();

    while let Some((identity, result)) = running.next().await {
        let (stream, subscription) = match &identity {
            GnmiStream::Sample => (NVUE_GNMI_SAMPLE_STREAM_ID, None),
            GnmiStream::Interfaces => (INTERFACE_STREAM_NAME, None),
            GnmiStream::LeakSensors => (LEAK_SENSOR_STREAM_NAME, None),
            GnmiStream::SystemEvents => (ON_CHANGE_STREAM_ID_SYSTEM_EVENTS, None),
            GnmiStream::Additional { subscription } => {
                (EXTENDED_GNMI_STREAM_ID, Some(subscription.as_str()))
            }
        };
        match result {
            Err(error) => {
                tracing::error!(
                    %switch_id,
                    stream,
                    subscription,
                    ?error,
                    "gNMI stream task failed; stopping collector"
                );
                cancel_token.cancel();
            }
            Ok(()) if !cancel_token.is_cancelled() => {
                tracing::error!(
                    %switch_id,
                    stream,
                    subscription,
                    "gNMI stream task exited unexpectedly; stopping collector"
                );
                cancel_token.cancel();
            }
            Ok(()) => {}
        }
    }
}

async fn gnmi_extended_task(cancel_token: CancellationToken, mut state: ExtendedGnmiStreamState) {
    let subscription_name = state.processor.subscription_name.clone();
    let reconciliation = state.processor.reconciliation.clone();

    // Replay inside the supervised stream so a repeated sink panic cannot
    // unwind discovery while it replaces this collector.
    reconciliation.republish();

    run_subscription(
        &cancel_token,
        &state.client_provider,
        &state.stream_metrics,
        StreamDiagnostics {
            switch_id: &state.client_provider.switch_id,
            stream: None,
            subscription: Some(&subscription_name),
            paths: None,
        },
        Some(Reconciliation {
            processor: ReconciliationProcessor::Metrics(&reconciliation),
            interval: state.reconcile_interval,
            request: build_snapshot_request(state.request.clone()),
            stream_name: &subscription_name,
        }),
        || subscribe_with_cached_credentials(&state.client_provider, state.request.clone()),
        |response| {
            state
                .processor
                .process_subscribe_response(response, &state.stream_metrics)
        },
    )
    .await;
}

async fn gnmi_sample_task(
    cancel_token: CancellationToken,
    config: GnmiStreamConfig,
    stream_metrics: GnmiStreamMetrics,
    sample_processor: GnmiSampleProcessor,
) {
    let request = build_sample_subscribe_request(&config.paths, config.sample_interval_nanos);

    run_gnmi_sample_task(
        &cancel_token,
        &config,
        &stream_metrics,
        &sample_processor,
        || subscribe_with_cached_credentials(&config.client_provider, request.clone()),
    )
    .await;
}

/// Adapts the SAMPLE processor to the same runtime used by additional streams.
/// Clears retained counter metadata before each attempt, including retries.
async fn run_gnmi_sample_task<S, F, Fut>(
    cancel_token: &CancellationToken,
    config: &GnmiStreamConfig,
    stream_metrics: &GnmiStreamMetrics,
    sample_processor: &GnmiSampleProcessor,
    mut subscribe: F,
) where
    S: Stream<Item = Result<proto::SubscribeResponse, tonic::Status>> + Send + Unpin,
    F: FnMut() -> Fut + Send,
    Fut: Future<Output = Result<(S, u64), GnmiStreamOpenError>> + Send,
{
    // Selected interface diagnostics identify the leaves rejected by the switch.
    let paths = (sample_processor.diagnostic_stream == Some(INTERFACE_STREAM_NAME))
        .then_some(config.paths.as_slice());

    run_subscription(
        cancel_token,
        &config.client_provider,
        stream_metrics,
        StreamDiagnostics {
            switch_id: &sample_processor.switch_id,
            stream: sample_processor.diagnostic_stream,
            subscription: None,
            paths,
        },
        sample_processor
            .reconciliation
            .as_deref()
            .map(|_| Reconciliation {
                processor: ReconciliationProcessor::Samples(sample_processor),
                interval: config.reconcile_interval,
                request: build_snapshot_request(build_sample_subscribe_request(
                    &config.paths,
                    config.sample_interval_nanos,
                )),
                stream_name: sample_processor
                    .diagnostic_stream
                    .unwrap_or(NVUE_GNMI_SAMPLE_STREAM_ID),
            }),
        || {
            // Earlier epochs and delete history may no longer describe the source.
            // Learn them from the new stream, including updates before `SyncResponse`.
            sample_processor.clear_counter_epochs();
            subscribe()
        },
        |response| {
            sample_processor.process_subscribe_response(response, stream_metrics);
            Ok(false)
        },
    )
    .await;
}

async fn gnmi_on_change_task(
    cancel_token: CancellationToken,
    client_provider: GnmiClientProvider,
    stream_metrics: GnmiStreamMetrics,
    on_change_processor: GnmiOnChangeProcessor,
    reconcile_interval: Duration,
) {
    let request =
        build_on_change_subscribe_request(&system_events_prefix(), &system_events_subscribe_path());

    on_change_processor.republish();

    run_subscription(
        &cancel_token,
        &client_provider,
        &stream_metrics,
        StreamDiagnostics {
            switch_id: &on_change_processor.switch_id,
            stream: Some(&on_change_processor.collector_name),
            subscription: None,
            paths: None,
        },
        Some(Reconciliation {
            processor: ReconciliationProcessor::Events(&on_change_processor, &stream_metrics),
            interval: reconcile_interval,
            request: build_snapshot_request(request.clone()),
            stream_name: &on_change_processor.collector_name,
        }),
        || subscribe_with_cached_credentials(&client_provider, request.clone()),
        |response| {
            on_change_processor.process_subscribe_response(response, &stream_metrics);
            Ok(false)
        },
    )
    .await;
}

/// Runs opening, initial synchronization, telemetry delivery and reconnects.
///
/// The opener applies each processor's per-attempt reset before telemetry resumes.
/// Connection and synchronization guards are released before credential refresh.
/// Credential refresh observes cancellation so shutdown does not wait for its timeout.
async fn run_subscription<S, F, Fut, P>(
    cancel_token: &CancellationToken,
    client_provider: &GnmiClientProvider,
    stream_metrics: &GnmiStreamMetrics,
    diagnostics: StreamDiagnostics<'_>,
    reconciliation: Option<Reconciliation<'_>>,
    mut subscribe: F,
    mut process_response: P,
) where
    S: Stream<Item = Result<proto::SubscribeResponse, tonic::Status>> + Send + Unpin,
    F: FnMut() -> Fut + Send,
    Fut: Future<Output = Result<(S, u64), GnmiStreamOpenError>> + Send,
    P: FnMut(&proto::SubscribeResponse) -> Result<bool, tonic::Status>,
{
    let mut backoff = ExponentialBackoff::new(&BackoffConfig {
        initial: client_provider.initial_retry_delay,
        max: Duration::from_secs(60),
    });

    loop {
        stream_metrics.connection_state.set(CONNECTING);

        let Some(stream) = cancel_token.run_until_cancelled(subscribe()).await else {
            stream_metrics.connection_state.set(SHUTDOWN);
            return;
        };

        match stream {
            Err(error) => {
                stream_metrics.connection_state.set(TRANSIENT_FAILURE);
                stream_metrics.reconnections_total.inc();

                if let Some(generation) = error.credential_generation {
                    cancel_token
                        .run_until_cancelled(
                            client_provider.refresh_auth_if_needed(&error.error, generation),
                        )
                        .await;
                }

                tracing::warn!(
                    error = ?error.error,
                    switch_id = %diagnostics.switch_id,
                    stream = diagnostics.stream,
                    subscription = diagnostics.subscription,
                    requested_paths = ?diagnostics.paths.map(request_path_names),
                    rack_id = client_provider.rack_id.as_ref().map(tracing::field::display),
                    "gNMI stream connection failed; backing off"
                );
            }
            Ok((stream, generation)) => 'connected: {
                let mut stream =
                    SubscriptionResponses::new(stream, client_provider.request_timeout);

                stream_metrics.connection_state.set(READY);
                stream_metrics.set_connection_established_timestamp(now_unix_secs());

                let Some((connection_guard, synchronization_guard)) = await_stream_synchronization(
                    cancel_token,
                    &mut stream,
                    client_provider,
                    generation,
                    stream_metrics,
                    diagnostics,
                    |response| process_response(response).map(|_| ()),
                )
                .await
                else {
                    break 'connected;
                };

                backoff.reset();

                tracing::info!(
                    switch_id = %diagnostics.switch_id,
                    stream = diagnostics.stream,
                    subscription = diagnostics.subscription,
                    rack_id = client_provider.rack_id.as_ref().map(tracing::field::display),
                    "gNMI stream synchronized"
                );

                let live = consume_subscription(
                    cancel_token,
                    &mut stream,
                    client_provider,
                    stream_metrics,
                    diagnostics,
                    |response| {
                        let processed = process_response(response)?;

                        if processed {
                            backoff.reset();
                        }

                        Ok(())
                    },
                );

                let result = if let Some(reconciliation) = &reconciliation {
                    reconciliation.consume(live, client_provider).await
                } else {
                    live.await
                };

                // Release readiness and the failed RPC before credential refresh can block.
                drop(stream);
                drop(synchronization_guard);
                drop(connection_guard);

                if let Err(error) = result {
                    cancel_token
                        .run_until_cancelled(
                            client_provider.refresh_status_auth_if_needed(&error, generation),
                        )
                        .await;
                }
            }
        }

        if cancel_token
            .run_until_cancelled(tokio::time::sleep(backoff.next_delay()))
            .await
            .is_none()
        {
            stream_metrics.connection_state.set(SHUTDOWN);
            return;
        }
    }
}

/// Consumes synchronized telemetry without changing the processor's error counts.
/// The caller releases the RPC and readiness guards before refreshing credentials.
async fn consume_subscription<S, P>(
    cancel_token: &CancellationToken,
    stream: &mut SubscriptionResponses<S>,
    client_provider: &GnmiClientProvider,
    stream_metrics: &GnmiStreamMetrics,
    diagnostics: StreamDiagnostics<'_>,
    mut process_response: P,
) -> Result<(), tonic::Status>
where
    S: Stream<Item = Result<proto::SubscribeResponse, tonic::Status>> + Unpin,
    P: FnMut(&proto::SubscribeResponse) -> Result<(), tonic::Status>,
{
    loop {
        let Some(message) = cancel_token.run_until_cancelled(stream.next()).await else {
            stream_metrics.connection_state.set(SHUTDOWN);

            tracing::info!(
                switch_id = %diagnostics.switch_id,
                stream = diagnostics.stream,
                subscription = diagnostics.subscription,
                rack_id = client_provider.rack_id.as_ref().map(tracing::field::display),
                "gNMI stream cancelled"
            );

            return Ok(());
        };

        match message.unwrap_or(Ok(None)) {
            Ok(Some(response)) => {
                if let Err(error) = process_response(&response) {
                    stream_metrics.connection_state.set(TRANSIENT_FAILURE);
                    stream_metrics.reconnections_total.inc();
                    return Err(error);
                }
            }
            Ok(None) => {
                stream_metrics.connection_state.set(IDLE);
                stream_metrics.server_initiated_closures_total.inc();

                tracing::info!(
                    switch_id = %diagnostics.switch_id,
                    stream = diagnostics.stream,
                    subscription = diagnostics.subscription,
                    rack_id = client_provider.rack_id.as_ref().map(tracing::field::display),
                    "gNMI stream closed by server; reconnecting"
                );

                return Ok(());
            }
            Err(error) => {
                stream_metrics.connection_state.set(TRANSIENT_FAILURE);
                stream_metrics.stream_errors_total.inc();
                stream_metrics.reconnections_total.inc();

                tracing::warn!(
                    error = ?error,
                    switch_id = %diagnostics.switch_id,
                    stream = diagnostics.stream,
                    subscription = diagnostics.subscription,
                    requested_paths = ?diagnostics.paths.map(request_path_names),
                    rack_id = client_provider.rack_id.as_ref().map(tracing::field::display),
                    "gNMI stream error; reconnecting"
                );

                return Err(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::{IpAddr, Ipv4Addr};
    use std::pin::Pin;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::SystemTime;

    use carbide_instrument::testing::capture_logs_async;
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Case, check_cases_async};
    use carbide_uuid::rack::RackId;
    use mac_address::MacAddress;

    use super::super::sample_processor::test_interface_update;
    use super::*;
    use crate::bmc::{BoxFuture, CredentialProvider};
    use crate::endpoint::test_support::test_endpoint as test_bmc_endpoint;
    use crate::endpoint::{BmcAddr, BmcCredentials};
    use crate::metrics::MetricsManager;
    use crate::sink::{MetricSample, MetricSemantics};

    type TestStream =
        Pin<Box<dyn Stream<Item = Result<proto::SubscribeResponse, tonic::Status>> + Send>>;

    #[derive(Default)]
    struct CollectorRemovalSink(StdMutex<Vec<&'static str>>);

    impl DataSink for CollectorRemovalSink {
        fn sink_type(&self) -> &'static str {
            "collector-removal"
        }

        fn try_handle_event(
            &self,
            context: &EventContext,
            event: &CollectorEvent,
        ) -> Result<(), HealthError> {
            if matches!(event, CollectorEvent::CollectorRemoved) {
                self.0.lock().unwrap().push(context.collector_type);
            }

            Ok(())
        }
    }

    enum ProviderResponse {
        Credentials(BmcCredentials),
        CredentialsThenPaused(BmcCredentials),
        Error(&'static str),
        Pending,
    }

    enum RefreshInput {
        ReconnectError(HealthError),
        StreamStatus(tonic::Status),
    }

    struct RecordingProvider {
        calls: AtomicUsize,
        observed_addrs: StdMutex<Vec<BmcAddr>>,
        response: ProviderResponse,
        resume_refresh: tokio::sync::Notify,
    }

    impl RecordingProvider {
        fn new(credentials: BmcCredentials) -> Arc<Self> {
            Self::responding_with(ProviderResponse::Credentials(credentials))
        }

        fn responding_with(response: ProviderResponse) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                observed_addrs: StdMutex::new(Vec::new()),
                response,
                resume_refresh: tokio::sync::Notify::new(),
            })
        }
    }

    impl CredentialProvider for RecordingProvider {
        fn fetch_credentials<'a>(
            &'a self,
            endpoint: &'a BmcAddr,
        ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>> {
            let previous_calls = self.calls.fetch_add(1, Ordering::SeqCst);
            self.observed_addrs.lock().unwrap().push(endpoint.clone());

            let response = match &self.response {
                ProviderResponse::Credentials(credentials) => Ok(credentials.clone()),
                ProviderResponse::CredentialsThenPaused(credentials) => {
                    if previous_calls > 0 {
                        return Box::pin(async move {
                            self.resume_refresh.notified().await;
                            Ok(credentials.clone())
                        });
                    }

                    Ok(credentials.clone())
                }
                ProviderResponse::Error(message) => {
                    Err(HealthError::GenericError((*message).to_string()))
                }
                ProviderResponse::Pending => return Box::pin(std::future::pending()),
            };
            Box::pin(async move { response })
        }
    }

    #[test]
    fn extended_stream_metrics_share_families_by_subscription_label() {
        let registry = prometheus::Registry::new();

        for subscription in ["first", "second"] {
            GnmiStreamMetrics::new(
                &registry,
                "test",
                "_extended",
                HashMap::from([("subscription".to_string(), subscription.to_string())]),
            )
            .expect("distinct subscription labels should share metric families");
        }

        let families = registry.gather();

        let connection = families
            .iter()
            .find(|family| family.name() == "test_nvue_gnmi_extended_connection_state")
            .expect("extended connection metric should be registered");

        assert_eq!(connection.get_metric().len(), 2);
    }

    #[test]
    fn timestamp_gauges_expose_seconds_names_with_legacy_values() {
        let registry = prometheus::Registry::new();
        let metrics = GnmiStreamMetrics::new(&registry, "test", "", test_labels()).unwrap();

        metrics.set_connection_established_timestamp(123.0);
        metrics.set_last_notification_timestamp(456.0);

        let families = registry.gather();
        let exposed = |name: &str| {
            families
                .iter()
                .find(|family| family.name() == name)
                .unwrap_or_else(|| panic!("{name} should be registered"))
                .get_metric()[0]
                .get_gauge()
                .value()
        };

        for (legacy, expected) in [
            ("test_nvue_gnmi_connection_established_timestamp", 123.0),
            ("test_nvue_gnmi_last_notification_timestamp", 456.0),
        ] {
            assert_eq!(exposed(legacy), expected);
            assert_eq!(exposed(&format!("{legacy}_seconds")), expected);
        }
    }

    #[tokio::test]
    async fn gnmi_metric_labels_use_endpoint_identity_instead_of_rack_identity() {
        let metrics_manager = MetricsManager::new("test")
            .expect("metrics manager should initialize for the gNMI label test");

        let mut collectors = Vec::new();

        for (index, mac) in ["55:66:77:88:99:cc", "55:66:77:88:99:dd"]
            .into_iter()
            .enumerate()
        {
            let mut endpoint =
                test_bmc_endpoint(mac.parse().expect("test MAC address should parse"));

            endpoint.rack_id = Some(RackId::new("rack-1"));

            let collector_registry = Arc::new(
                metrics_manager
                    .create_collector_registry(format!("gnmi_test_{index}"), "test")
                    .expect("collector registry should initialize"),
            );

            let credentials = BmcCredentials::UsernamePassword {
                username: "admin".to_string(),
                password: Some("password".to_string()),
            };

            let collector = spawn_gnmi_collector(
                &endpoint,
                &NvueGnmiConfig::default(),
                RecordingProvider::new(credentials),
                collector_registry,
                None,
                None,
                &mut Default::default(),
            )
            .expect("gNMI collector should initialize");

            collectors.push(collector);
        }

        let family = metrics_manager
            .global_registry()
            .gather()
            .into_iter()
            .find(|family| family.name() == "test_nvue_gnmi_connection_state")
            .expect("gNMI connection metrics should be registered");

        let metrics = family.get_metric();

        let mut endpoint_keys = metrics
            .iter()
            .flat_map(|metric| metric.get_label())
            .filter(|label| label.name() == "endpoint_key")
            .map(|label| label.value())
            .collect::<Vec<_>>();

        endpoint_keys.sort_unstable();

        assert_eq!(metrics.len(), 2);
        assert_eq!(endpoint_keys, ["55:66:77:88:99:CC", "55:66:77:88:99:DD"]);

        assert!(metrics.iter().all(|metric| {
            metric
                .get_label()
                .iter()
                .any(|label| label.name() == "rack_id" && label.value() == "rack-1")
        }));

        for collector in collectors {
            collector.stop().await;
        }
    }

    fn test_addr() -> BmcAddr {
        BmcAddr {
            ip: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9)),
            port: Some(443),
            mac: Some(
                "55:66:77:88:99:cc"
                    .parse::<MacAddress>()
                    .expect("valid mac"),
            ),
        }
    }

    #[derive(Debug, PartialEq)]
    struct CredentialFetchProjection {
        result: Result<(Option<String>, Option<String>), String>,
        calls: usize,
        observed_addrs: Vec<(IpAddr, Option<u16>, Option<MacAddress>)>,
    }

    fn expected_credential_fetch(
        result: Result<(Option<String>, Option<String>), String>,
    ) -> CredentialFetchProjection {
        let addr = test_addr();
        CredentialFetchProjection {
            result,
            calls: 1,
            observed_addrs: vec![(addr.ip, addr.port, addr.mac)],
        }
    }

    fn project_credential_fetch(
        provider: &RecordingProvider,
        result: Result<GnmiUsernamePassword, HealthError>,
    ) -> CredentialFetchProjection {
        let result = result
            .map(|credentials| (credentials.username, credentials.password))
            .map_err(|error| error.to_string());
        let observed_addrs = provider
            .observed_addrs
            .lock()
            .unwrap()
            .iter()
            .map(|addr| (addr.ip, addr.port, addr.mac))
            .collect();

        CredentialFetchProjection {
            result,
            calls: provider.calls.load(Ordering::SeqCst),
            observed_addrs,
        }
    }

    fn test_client_provider(provider: Arc<dyn CredentialProvider>) -> GnmiClientProvider {
        let addr = test_addr();
        GnmiClientProvider {
            switch_id: "switch-1".to_string(),
            rack_id: None,
            switch_connect_host: addr.ip.to_string(),
            port: 9339,
            request_timeout: Duration::from_secs(1),
            initial_retry_delay: INITIAL_RETRY_DELAY,
            dangerously_skip_tls_verification: false,
            tls_config: None,
            credentials: Arc::new(GnmiCredentialCache::new(provider, addr, None)),
        }
    }

    fn test_sample_processor(diagnostic_stream: Option<&'static str>) -> GnmiSampleProcessor {
        GnmiSampleProcessor::new(
            None,
            EventContext {
                endpoint_key: "test-endpoint".to_string(),
                addr: test_addr(),
                collector_type: NVUE_GNMI_SAMPLE_STREAM_ID,
                metadata: None,
                rack_id: None,
                labels: Default::default(),
            },
            "switch-1".to_string(),
            diagnostic_stream,
            false,
        )
    }

    fn test_labels() -> HashMap<String, String> {
        HashMap::from([
            ("switch_id".to_string(), "test-switch".to_string()),
            ("switch_ip".to_string(), "10.0.0.1".to_string()),
        ])
    }

    #[tokio::test]
    async fn stream_task_supervision_cancels_and_joins_siblings() {
        // Healthy tasks surround the failing task so sequential joins in either
        // direction block. Hold both siblings after cancellation to prove every join.
        #[derive(Clone, Copy)]
        enum Completion {
            CleanExit,
            Panic,
            Cancellation,
        }

        for (scenario, completion) in [
            ("unexpected clean exit", Completion::CleanExit),
            ("stream panic between healthy siblings", Completion::Panic),
            ("ordinary cancellation", Completion::Cancellation),
        ] {
            let (_, logs) = capture_logs_async(async {
                let cancel_token = CancellationToken::new();
                let sibling_token = cancel_token.clone();
                let late_token = cancel_token.clone();
                let trailing_token = cancel_token.clone();
                let joined = Arc::new(AtomicUsize::new(0));
                let sibling_joined = joined.clone();
                let trailing_joined = joined.clone();
                let (ready, started) = tokio::sync::oneshot::channel();
                let (cancelled, observed_cancellation) = tokio::sync::oneshot::channel();
                let (release, finish) = tokio::sync::oneshot::channel();
                let (exit, should_exit) = tokio::sync::oneshot::channel();
                let (sample_done, sample_finished) = tokio::sync::oneshot::channel();
                let (trailing_cancelled, trailing_observed_cancellation) =
                    tokio::sync::oneshot::channel();
                let (release_trailing, trailing_finish) = tokio::sync::oneshot::channel();

                let tasks = vec![
                    GnmiStreamTask {
                        stream: GnmiStream::Sample,
                        handle: tokio::spawn(async move {
                            ready.send(()).unwrap();
                            sibling_token.cancelled().await;
                            cancelled.send(()).unwrap();
                            finish.await.unwrap();
                            sibling_joined.fetch_add(1, Ordering::SeqCst);
                            sample_done.send(()).unwrap();
                        }),
                    },
                    GnmiStreamTask {
                        stream: GnmiStream::Additional {
                            subscription: "late-subscription".into(),
                        },
                        handle: tokio::spawn(async move {
                            should_exit.await.unwrap();

                            match completion {
                                Completion::CleanExit => {}
                                Completion::Panic => panic!("injected stream task panic"),
                                Completion::Cancellation => late_token.cancelled().await,
                            }
                        }),
                    },
                    GnmiStreamTask {
                        stream: GnmiStream::SystemEvents,
                        handle: tokio::spawn(async move {
                            trailing_token.cancelled().await;
                            trailing_cancelled.send(()).unwrap();
                            trailing_finish.await.unwrap();
                            trailing_joined.fetch_add(1, Ordering::SeqCst);
                        }),
                    },
                ];

                started.await.unwrap();
                exit.send(()).unwrap();

                let supervision = supervise_gnmi_tasks(&cancel_token, "test-switch", tasks);
                tokio::pin!(supervision);

                if matches!(completion, Completion::Cancellation) {
                    futures::future::poll_fn(|cx| {
                        assert!(supervision.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    cancel_token.cancel();
                }

                tokio::time::timeout(Duration::from_secs(5), async {
                    tokio::select! {
                        () = &mut supervision => panic!("{scenario}: supervision finished before sibling cancellation"),
                        result = async {
                            observed_cancellation.await.unwrap();
                            trailing_observed_cancellation.await.unwrap();
                        } => result,
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    panic!("{scenario}: healthy sibling did not observe cancellation")
                });

                assert!(cancel_token.is_cancelled(), "{scenario}");
                assert_eq!(joined.load(Ordering::SeqCst), 0, "{scenario}");
                release.send(()).unwrap();
                tokio::time::timeout(Duration::from_secs(5), sample_finished)
                    .await
                    .expect("sample sibling must finish")
                    .unwrap();
                assert_eq!(joined.load(Ordering::SeqCst), 1, "{scenario}");
                futures::future::poll_fn(|cx| {
                    assert!(supervision.as_mut().poll(cx).is_pending(), "{scenario}");
                    Poll::Ready(())
                })
                .await;
                release_trailing.send(()).unwrap();

                tokio::time::timeout(Duration::from_secs(5), &mut supervision)
                    .await
                    .unwrap_or_else(|_| {
                        panic!("{scenario}: supervisor did not drain its children")
                    });

                assert_eq!(joined.load(Ordering::SeqCst), 2, "{scenario}");
            })
            .await;
            let logs = logs
                .iter()
                .filter(|log| log.level == tracing::Level::ERROR)
                .collect::<Vec<_>>();

            let (message, error) = match completion {
                Completion::CleanExit => (Some("exited unexpectedly"), None),
                Completion::Panic => (Some("task failed"), Some("injected stream task panic")),
                Completion::Cancellation => (None, None),
            };
            match message {
                None => assert!(logs.is_empty(), "{scenario}: {logs:?}"),
                Some(message) => {
                    assert_eq!(logs.len(), 1, "{scenario}: {logs:?}");
                    let log = &logs[0];
                    assert_eq!(log.field("switch_id"), Some("test-switch"));
                    assert_eq!(log.field("stream"), Some(EXTENDED_GNMI_STREAM_ID));
                    assert_eq!(log.field("subscription"), Some("late-subscription"));
                    assert!(log.message.contains(message));

                    match error {
                        Some(error) => assert!(log.field("error").unwrap().contains(error)),
                        None => assert_eq!(log.field("error"), None),
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn empty_stream_plan_stays_idle_until_cancelled() {
        // Poll inline so a panic in empty supervision cannot be hidden by the
        // collector's completion helper discarding a parent JoinError.
        let token = CancellationToken::new();
        let supervision = supervise_gnmi_tasks(&token, "empty-switch", Vec::new());
        tokio::pin!(supervision);
        futures::future::poll_fn(|cx| {
            assert!(supervision.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(!token.is_cancelled());
        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), supervision)
            .await
            .expect("empty supervision must finish after cancellation");

        let endpoint = test_bmc_endpoint("55:66:77:88:99:cc".parse().unwrap());
        let metrics = MetricsManager::new("test").unwrap();
        let registry = Arc::new(
            metrics
                .create_collector_registry("empty_gnmi".into(), "test")
                .unwrap(),
        );
        let sink = Arc::new(CollectorRemovalSink::default());
        let mut config = NvueGnmiConfig {
            system_events_enabled: false,
            ..Default::default()
        };
        config.paths.components_enabled = false;
        config.paths.interfaces_enabled = false;
        config.paths.platform_general_enabled = false;
        config.paths.leak_sensors_enabled = false;

        let collector = spawn_gnmi_collector(
            &endpoint,
            &config,
            RecordingProvider::responding_with(ProviderResponse::Pending),
            registry,
            Some(sink.clone()),
            None,
            &mut Default::default(),
        )
        .unwrap();

        assert!(
            metrics
                .export_metrics()
                .unwrap()
                .contains("nvue_gnmi_connection_state")
        );
        tokio::task::yield_now().await;
        assert!(!collector.is_finished());
        tokio::time::timeout(Duration::from_secs(5), collector.stop())
            .await
            .expect("empty collector must stop on cancellation");
        assert!(sink.0.lock().unwrap().is_empty());
        assert!(!metrics.export_metrics().unwrap().contains("nvue_gnmi"));
    }

    #[tokio::test]
    #[allow(deprecated, reason = "exercise legacy in-band gNMI error handling")]
    async fn synchronized_stream_releases_rpc_on_in_band_error() {
        let responses = tokio_stream::iter([
            Ok(proto::SubscribeResponse {
                response: Some(proto::subscribe_response::Response::SyncResponse(true)),
                ..Default::default()
            }),
            Ok(proto::SubscribeResponse {
                response: Some(proto::subscribe_response::Response::Error(proto::Error {
                    code: tonic::Code::NotFound as u32,
                    message: "unsupported leaf".into(),
                    ..Default::default()
                })),
                ..Default::default()
            }),
            Ok(proto::SubscribeResponse {
                response: Some(proto::subscribe_response::Response::Update(
                    proto::Notification::default(),
                )),
                ..Default::default()
            }),
        ]);

        let mut owner = SubscriptionResponses::new(responses, Duration::from_secs(1));

        assert!(owner.next().await.unwrap().is_ok());
        assert!(owner.sync_timer.is_none());

        let error = owner.next().await.unwrap().unwrap_err();

        assert_eq!(error.code(), tonic::Code::NotFound);

        assert!(
            owner.stream.is_none(),
            "release RPC before returning failure"
        );

        assert!(owner.next().await.is_none(), "report failure only once");
    }

    #[tokio::test(start_paused = true)]
    async fn initial_stream_without_sync_times_out() {
        let responses = tokio_stream::pending();
        let metrics = test_gnmi_stream_metrics();

        let client_provider = test_client_provider(RecordingProvider::responding_with(
            ProviderResponse::Pending,
        ));

        let mut responses = SubscriptionResponses::new(responses, client_provider.request_timeout);

        let result = await_stream_synchronization(
            &CancellationToken::new(),
            &mut responses,
            &client_provider,
            0,
            &metrics,
            StreamDiagnostics {
                switch_id: &client_provider.switch_id,
                subscription: None,
                stream: None,
                paths: None,
            },
            |_| Ok(()),
        )
        .await;

        assert!(result.is_none());
        assert_eq!(metrics.connection_state.get(), TRANSIENT_FAILURE);
        assert_eq!(metrics.connected.get(), 0);
        assert_eq!(metrics.synchronized.get(), 0);
        assert_eq!(metrics.stream_errors_total.get(), 1.0);
        assert_eq!(metrics.reconnections_total.get(), 1.0);
    }

    #[tokio::test]
    async fn initial_stream_eof_is_recorded_as_server_closure() {
        let responses = tokio_stream::empty();
        let metrics = test_gnmi_stream_metrics();

        let client_provider = test_client_provider(RecordingProvider::responding_with(
            ProviderResponse::Pending,
        ));

        let mut responses = SubscriptionResponses::new(responses, client_provider.request_timeout);

        let result = await_stream_synchronization(
            &CancellationToken::new(),
            &mut responses,
            &client_provider,
            0,
            &metrics,
            StreamDiagnostics {
                switch_id: &client_provider.switch_id,
                subscription: None,
                stream: None,
                paths: None,
            },
            |_| Ok(()),
        )
        .await;

        assert!(result.is_none());
        assert_eq!(metrics.connection_state.get(), IDLE);
        assert_eq!(metrics.connected.get(), 0);
        assert_eq!(metrics.synchronized.get(), 0);
        assert_eq!(metrics.server_initiated_closures_total.get(), 1.0);
        assert_eq!(metrics.stream_errors_total.get(), 0.0);
        assert_eq!(metrics.reconnections_total.get(), 0.0);
    }

    #[tokio::test]
    #[allow(deprecated, reason = "exercise legacy in-band gNMI error handling")]
    async fn initial_stream_auth_status_refreshes_credentials() {
        let provider = RecordingProvider::new(BmcCredentials::UsernamePassword {
            username: "nvos-admin".to_string(),
            password: Some("nvos-secret".to_string()),
        });

        let client_provider = test_client_provider(provider.clone());

        let (_client, credential_generation) =
            client_provider.new_client().await.expect("client builds");

        let responses = tokio_stream::once(Ok(proto::SubscribeResponse {
            response: Some(proto::subscribe_response::Response::Error(proto::Error {
                code: tonic::Code::Unauthenticated as u32,
                message: "expired gNMI credentials".to_string(),
                ..Default::default()
            })),
            ..Default::default()
        }));

        let metrics = test_gnmi_stream_metrics();

        let mut responses = SubscriptionResponses::new(responses, client_provider.request_timeout);

        let result = await_stream_synchronization(
            &CancellationToken::new(),
            &mut responses,
            &client_provider,
            credential_generation,
            &metrics,
            StreamDiagnostics {
                switch_id: &client_provider.switch_id,
                subscription: None,
                stream: None,
                paths: None,
            },
            |_| Ok(()),
        )
        .await;

        assert!(result.is_none());
        assert_eq!(metrics.connection_state.get(), TRANSIENT_FAILURE);
        assert_eq!(metrics.connected.get(), 0);
        assert_eq!(metrics.synchronized.get(), 0);
        assert_eq!(metrics.stream_errors_total.get(), 1.0);
        assert_eq!(metrics.reconnections_total.get(), 1.0);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn initial_stream_processes_updates_until_true_sync() {
        let responses = tokio_stream::iter([
            Ok(proto::SubscribeResponse {
                response: Some(proto::subscribe_response::Response::Update(
                    proto::Notification::default(),
                )),
                ..Default::default()
            }),
            Ok(proto::SubscribeResponse {
                response: Some(proto::subscribe_response::Response::SyncResponse(false)),
                ..Default::default()
            }),
            Ok(proto::SubscribeResponse {
                response: Some(proto::subscribe_response::Response::SyncResponse(true)),
                ..Default::default()
            }),
        ]);

        let metrics = test_gnmi_stream_metrics();

        let client_provider = test_client_provider(RecordingProvider::responding_with(
            ProviderResponse::Pending,
        ));

        let mut processed_updates = 0;

        let mut responses = SubscriptionResponses::new(responses, client_provider.request_timeout);

        let result = await_stream_synchronization(
            &CancellationToken::new(),
            &mut responses,
            &client_provider,
            0,
            &metrics,
            StreamDiagnostics {
                switch_id: &client_provider.switch_id,
                subscription: None,
                stream: None,
                paths: None,
            },
            |_| {
                processed_updates += 1;
                Ok(())
            },
        )
        .await;

        assert!(result.is_some());
        assert_eq!(processed_updates, 1);
        assert_eq!(metrics.connected.get(), 1);
        assert_eq!(metrics.synchronized.get(), 1);

        drop(result);

        assert_eq!(metrics.connected.get(), 0);
        assert_eq!(metrics.synchronized.get(), 0);
    }

    #[tokio::test]
    async fn initial_stream_cancellation_sets_shutdown() {
        let cancel_token = CancellationToken::new();
        cancel_token.cancel();

        let responses = tokio_stream::pending();
        let metrics = test_gnmi_stream_metrics();

        let client_provider = test_client_provider(RecordingProvider::responding_with(
            ProviderResponse::Pending,
        ));

        let mut responses = SubscriptionResponses::new(responses, client_provider.request_timeout);

        let result = await_stream_synchronization(
            &cancel_token,
            &mut responses,
            &client_provider,
            0,
            &metrics,
            StreamDiagnostics {
                switch_id: &client_provider.switch_id,
                subscription: None,
                stream: None,
                paths: None,
            },
            |_| Ok(()),
        )
        .await;

        assert!(result.is_none());
        assert_eq!(metrics.connection_state.get(), SHUTDOWN);
        assert_eq!(metrics.connected.get(), 0);
        assert_eq!(metrics.synchronized.get(), 0);
        assert_eq!(metrics.stream_errors_total.get(), 0.0);
        assert_eq!(metrics.reconnections_total.get(), 0.0);
    }

    #[tokio::test(start_paused = true)]
    async fn sample_task_relearns_epochs_after_sync_timeout_and_live_stream_failure() {
        #[derive(Default)]
        struct RecordingSink(StdMutex<Vec<MetricSample>>);

        impl DataSink for RecordingSink {
            fn sink_type(&self) -> &'static str {
                "recording-metric"
            }

            fn try_handle_event(
                &self,
                _context: &EventContext,
                event: &CollectorEvent,
            ) -> Result<(), HealthError> {
                if let CollectorEvent::Metric(sample) = event {
                    self.0
                        .lock()
                        .expect("recorded metrics")
                        .push((**sample).clone());
                }

                Ok(())
            }
        }

        let cancel_token = CancellationToken::new();

        let client_provider = test_client_provider(RecordingProvider::responding_with(
            ProviderResponse::Pending,
        ));

        let config = GnmiStreamConfig {
            client_provider,
            paths: Vec::new(),
            sample_interval_nanos: 1,
            reconcile_interval: Duration::ZERO,
        };

        let metrics = test_gnmi_stream_metrics();
        let sink = Arc::new(RecordingSink::default());
        let mut processor = test_sample_processor(None);
        processor.data_sink = Some(sink.clone());

        let counter_update =
            |value: u64, last_clear: Option<u64>, observed_at: i64| proto::SubscribeResponse {
                response: Some(proto::subscribe_response::Response::Update(
                    proto::Notification {
                        timestamp: observed_at,
                        update: last_clear
                            .map(|epoch| ("last-clear", epoch))
                            .into_iter()
                            .chain([("in-errors", value)])
                            .map(|(leaf, value)| {
                                test_interface_update(
                                    "counter-port",
                                    &["state", "counters", leaf],
                                    proto::TypedValue {
                                        value: Some(proto::typed_value::Value::UintVal(value)),
                                    },
                                )
                            })
                            .collect(),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            };

        let synchronized = proto::SubscribeResponse {
            response: Some(proto::subscribe_response::Response::SyncResponse(true)),
            ..Default::default()
        };

        // The first stream supplies a deletion boundary and a later epoch but
        // never finishes its initial sync.
        let stalled: TestStream = Box::pin(
            tokio_stream::iter([
                Ok(proto::SubscribeResponse {
                    response: Some(proto::subscribe_response::Response::Update(
                        proto::Notification {
                            timestamp: 3_000,
                            delete: vec![proto::Path::default()],
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }),
                Ok(counter_update(10, Some(100), 4_000)),
            ])
            .chain(tokio_stream::pending()),
        );

        // The retry must discard the old epoch and deletion boundary, allowing
        // earlier metadata to establish an epoch that survives synchronization.
        let (failure_tx, failure_rx) = tokio::sync::mpsc::channel(1);
        let recovered: TestStream = Box::pin(
            tokio_stream::iter([
                Ok(counter_update(13, None, 5_000)),
                Ok(counter_update(14, Some(200), 2_001)),
                Ok(synchronized.clone()),
                Ok(counter_update(15, None, 2_002)),
            ])
            .chain(tokio_stream::wrappers::ReceiverStream::new(failure_rx)),
        );

        // A retry after synchronization must also start with an unknown epoch.
        let reconnected: TestStream = Box::pin(
            tokio_stream::iter([
                Ok(counter_update(16, None, 6_000)),
                Ok(counter_update(17, Some(300), 6_001)),
                Ok(synchronized),
            ])
            .chain(tokio_stream::pending()),
        );

        let mut streams = VecDeque::from([stalled, recovered, reconnected]);
        let (attempt_tx, mut attempt_rx) = tokio::sync::mpsc::unbounded_channel();

        let run = run_gnmi_sample_task(&cancel_token, &config, &metrics, &processor, || {
            assert_eq!(
                processor.counter_epoch_start("counter-port", i64::MAX),
                None
            );
            attempt_tx.send(()).expect("attempt receiver remains open");
            std::future::ready(Ok((
                streams.pop_front().expect("test stream is available"),
                0,
            )))
        });

        let observe = async {
            attempt_rx.recv().await.expect("first subscription attempt");

            wait_for_stream_condition(|| sink.0.lock().expect("recorded metrics").len() == 1).await;
            assert_eq!(metrics.connection_state.get(), READY);
            assert_eq!(metrics.connected.get(), 1);
            assert_eq!(metrics.synchronized.get(), 0);

            attempt_rx.recv().await.expect("retry subscription attempt");

            wait_for_stream_condition(|| sink.0.lock().expect("recorded metrics").len() == 4).await;
            assert_eq!(metrics.connection_state.get(), READY);
            assert_eq!(metrics.connected.get(), 1);
            assert_eq!(metrics.synchronized.get(), 1);
            assert_eq!(metrics.reconnections_total.get(), 1.0);

            // Inject the second failure only after the live stream is synchronized.
            failure_tx
                .send(Err(tonic::Status::unavailable("stream interrupted")))
                .await
                .expect("live stream receives the failure");

            attempt_rx.recv().await.expect("live stream retry attempt");

            wait_for_stream_condition(|| {
                sink.0.lock().expect("recorded metrics").len() == 6
                    && metrics.synchronized.get() == 1
            })
            .await;
            assert_eq!(metrics.connection_state.get(), READY);
            assert_eq!(metrics.connected.get(), 1);
            assert_eq!(metrics.reconnections_total.get(), 2.0);

            cancel_token.cancel();
        };

        // Allow the sync deadline, two backoffs under 4s each with jitter,
        // three 1s observation waits, and 1s for cancellation.
        tokio::time::timeout(
            config.client_provider.request_timeout + Duration::from_secs(12),
            async {
                tokio::join!(run, observe);
            },
        )
        .await
        .expect("sample task should retry twice and shut down");

        assert_eq!(metrics.connection_state.get(), SHUTDOWN);
        assert_eq!(metrics.connected.get(), 0);
        assert_eq!(metrics.synchronized.get(), 0);

        let samples = sink.0.lock().expect("recorded metrics");
        assert_eq!(samples.len(), 6);

        for (sample, (value, epoch)) in samples.iter().zip([
            (10.0, Some(100)),
            (13.0, None),
            (14.0, Some(200)),
            (15.0, Some(200)),
            (16.0, None),
            (17.0, Some(300)),
        ]) {
            assert_eq!(sample.value, value);
            assert_eq!(sample.key, "interface_in_errors:counter-port");
            assert_eq!(sample.name, "nvue_gnmi");
            assert_eq!(sample.metric_type, "interface_in_errors");
            assert_eq!(sample.unit, "count");
            assert_eq!(
                sample.labels,
                vec![(
                    std::borrow::Cow::Borrowed("interface_name"),
                    "counter-port".to_string(),
                )]
            );
            let MetricSemantics::CumulativeCounter { start_time, .. } = sample.semantics else {
                panic!("expected cumulative counter semantics");
            };
            assert_eq!(
                start_time,
                epoch.map(|nanos| SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos)),
                "counter value {value}"
            );
        }
    }

    async fn wait_for_stream_condition(condition: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while !condition() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("stream condition should become observable");
    }

    #[tokio::test(start_paused = true)]
    async fn startup_auth_refresh_releases_readiness_before_cancellation_or_recovery() {
        struct Case {
            phase: &'static str,
            opening_failure: bool,
            status: tonic::Code,
            recover: bool,
            expected_errors: f64,
            expected_attempts: usize,
            timeout: Duration,
        }

        for case in [
            Case {
                phase: "opening cancellation",
                opening_failure: true,
                status: tonic::Code::Unauthenticated,
                recover: false,
                expected_errors: 0.0,
                expected_attempts: 1,
                timeout: Duration::from_secs(1),
            },
            Case {
                phase: "pre-sync cancellation",
                opening_failure: false,
                status: tonic::Code::Unauthenticated,
                recover: false,
                expected_errors: 1.0,
                expected_attempts: 1,
                timeout: Duration::from_secs(1),
            },
            Case {
                phase: "pre-sync recovery",
                opening_failure: false,
                status: tonic::Code::PermissionDenied,
                recover: true,
                expected_errors: 1.0,
                expected_attempts: 2,
                timeout: Duration::from_secs(15),
            },
        ] {
            let phase = case.phase;
            let cancel_token = CancellationToken::new();

            let provider = RecordingProvider::responding_with(
                ProviderResponse::CredentialsThenPaused(BmcCredentials::UsernamePassword {
                    username: "admin".to_string(),
                    password: None,
                }),
            );

            let client_provider = test_client_provider(provider.clone());
            let metrics = test_gnmi_stream_metrics();

            let (_, generation) = client_provider
                .new_client()
                .await
                .expect("initial credentials");

            let attempts = AtomicUsize::new(0);
            let status = tonic::Status::new(case.status, "expired credentials");

            let (failed_tx, mut failed_stream) = if case.opening_failure {
                (None, None)
            } else {
                let (failed_tx, failed_rx) = tokio::sync::mpsc::channel(1);
                failed_tx
                    .try_send(Err(status.clone()))
                    .expect("initial failure");
                let stream: TestStream =
                    Box::pin(tokio_stream::wrappers::ReceiverStream::new(failed_rx));
                (Some(failed_tx), Some(stream))
            };
            let (attempt_tx, mut attempt_rx) = tokio::sync::mpsc::channel(2);

            let run = run_subscription(
                &cancel_token,
                &client_provider,
                &metrics,
                StreamDiagnostics {
                    switch_id: &client_provider.switch_id,
                    stream: None,
                    subscription: None,
                    paths: None,
                },
                None,
                || {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    attempt_tx.try_send(()).expect("subscription attempt");

                    let result = if attempt > 1 {
                        let (_, refreshed_generation) = client_provider
                            .credentials
                            .cached_credentials()
                            .expect("credential cache lock")
                            .expect("refreshed credentials");
                        assert_eq!(refreshed_generation, generation + 1, "{phase}");

                        let stream: TestStream = Box::pin(
                            tokio_stream::once(Ok(proto::SubscribeResponse {
                                response: Some(proto::subscribe_response::Response::SyncResponse(
                                    true,
                                )),
                                ..Default::default()
                            }))
                            .chain(tokio_stream::pending()),
                        );
                        Ok((stream, refreshed_generation))
                    } else if case.opening_failure {
                        Err(GnmiStreamOpenError {
                            error: HealthError::GnmiStatus(status.clone()),
                            credential_generation: Some(generation),
                        })
                    } else {
                        Ok((failed_stream.take().expect("failed stream"), generation))
                    };

                    std::future::ready(result)
                },
                |_| Ok(false),
            );

            let drive_refresh = async {
                wait_for_stream_condition(|| provider.calls.load(Ordering::SeqCst) == 2).await;
                attempt_rx.recv().await.expect("initial subscription");

                if case.recover {
                    // Cross the first 2–4s backoff while credentials remain blocked.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }

                assert!(
                    matches!(
                        attempt_rx.try_recv(),
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                    ),
                    "{phase} must wait for credential refresh before reconnecting",
                );
                assert_eq!(attempts.load(Ordering::SeqCst), 1, "{phase} during refresh");

                assert_eq!(metrics.connection_state.get(), TRANSIENT_FAILURE, "{phase}");
                assert_eq!(metrics.connected.get(), 0, "{phase} during refresh");
                assert_eq!(metrics.synchronized.get(), 0, "{phase} during refresh");
                assert_eq!(metrics.reconnections_total.get(), 1.0, "{phase}");
                assert_eq!(
                    metrics.stream_errors_total.get(),
                    case.expected_errors,
                    "{phase}",
                );

                if let Some(failed_tx) = &failed_tx {
                    assert!(failed_tx.is_closed(), "{phase} must release failed RPC");
                }

                if case.recover {
                    provider.resume_refresh.notify_one();
                    attempt_rx.recv().await.expect("replacement subscription");
                    wait_for_stream_condition(|| metrics.synchronized.get() == 1).await;
                    assert_eq!(metrics.connection_state.get(), READY, "{phase}");
                    assert_eq!(metrics.connected.get(), 1, "{phase}");
                    assert_eq!(metrics.reconnections_total.get(), 1.0, "{phase}");
                    assert_eq!(
                        metrics.stream_errors_total.get(),
                        case.expected_errors,
                        "{phase}",
                    );
                }

                cancel_token.cancel();
            };

            // Recovery covers 5s blocked refresh, a backoff under 4s, and observations.
            // Cancellation rows must finish within 1s.
            tokio::time::timeout(case.timeout, async {
                tokio::join!(run, drive_refresh);
            })
            .await
            .unwrap_or_else(|_| panic!("{phase} refresh must permit recovery and prompt shutdown"));

            assert_eq!(metrics.connection_state.get(), SHUTDOWN, "{phase}");
            assert_eq!(metrics.connected.get(), 0, "{phase}");
            assert_eq!(metrics.synchronized.get(), 0, "{phase}");
            assert_eq!(provider.calls.load(Ordering::SeqCst), 2, "{phase}");
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                case.expected_attempts,
                "{phase} attempts",
            );
        }
    }

    #[tokio::test(start_paused = true)]
    #[allow(deprecated, reason = "exercise legacy in-band gNMI error recovery")]
    async fn sample_post_sync_errors_release_readiness_and_retry() {
        for (diagnostic_stream, code, expected_fetches) in [
            (None, tonic::Code::Unavailable, 1),
            (Some(INTERFACE_STREAM_NAME), tonic::Code::Unavailable, 1),
            (Some(LEAK_SENSOR_STREAM_NAME), tonic::Code::Unimplemented, 1),
            (None, tonic::Code::Unauthenticated, 2),
        ] {
            let cancel_token = CancellationToken::new();

            let provider = RecordingProvider::responding_with(
                ProviderResponse::CredentialsThenPaused(BmcCredentials::UsernamePassword {
                    username: "nvos-admin".to_string(),
                    password: None,
                }),
            );

            let config = GnmiStreamConfig {
                client_provider: test_client_provider(provider.clone()),
                paths: Vec::new(),
                sample_interval_nanos: 1,
                reconcile_interval: Duration::ZERO,
            };

            let (_, generation) = config
                .client_provider
                .new_client()
                .await
                .expect("initial credentials");

            let metrics = test_gnmi_stream_metrics();
            let processor = test_sample_processor(diagnostic_stream);

            let sync = proto::SubscribeResponse {
                response: Some(proto::subscribe_response::Response::SyncResponse(true)),
                ..Default::default()
            };

            let update = proto::SubscribeResponse {
                response: Some(proto::subscribe_response::Response::Update(
                    Default::default(),
                )),
                ..Default::default()
            };

            let (first_tx, first_rx) = tokio::sync::mpsc::channel(4);
            let (retry_tx, retry_rx) = tokio::sync::mpsc::channel(4);
            let (attempt_tx, mut attempt_rx) = tokio::sync::mpsc::channel(2);

            let mut streams: VecDeque<TestStream> = VecDeque::from([
                Box::pin(tokio_stream::wrappers::ReceiverStream::new(first_rx)) as TestStream,
                Box::pin(tokio_stream::wrappers::ReceiverStream::new(retry_rx)) as TestStream,
            ]);

            let run = run_gnmi_sample_task(&cancel_token, &config, &metrics, &processor, || {
                attempt_tx.try_send(()).expect("subscription attempt");

                std::future::ready(Ok((streams.pop_front().expect("test stream"), generation)))
            });

            let observe = async {
                attempt_rx.recv().await.expect("initial subscription");
                first_tx.send(Ok(sync.clone())).await.expect("initial sync");
                first_tx
                    .send(Ok(update.clone()))
                    .await
                    .expect("initial update");

                wait_for_stream_condition(|| metrics.notifications_received_total.get() == 1.0)
                    .await;

                assert_eq!(metrics.connected.get(), 1);
                assert_eq!(metrics.synchronized.get(), 1);
                assert_eq!(metrics.notifications_received_total.get(), 1.0);

                first_tx
                    .send(Ok(proto::SubscribeResponse {
                        response: Some(proto::subscribe_response::Response::Error(proto::Error {
                            code: code as u32,
                            message: "post-sync subscription failure".to_string(),
                            ..Default::default()
                        })),
                        ..Default::default()
                    }))
                    .await
                    .expect("in-band error");

                wait_for_stream_condition(|| metrics.stream_errors_total.get() == 1.0).await;

                assert_eq!(metrics.connection_state.get(), TRANSIENT_FAILURE);
                assert_eq!(metrics.connected.get(), 0);
                assert_eq!(metrics.synchronized.get(), 0);
                assert_eq!(metrics.stream_errors_total.get(), 1.0);
                assert_eq!(metrics.reconnections_total.get(), 1.0);
                assert_eq!(metrics.server_initiated_closures_total.get(), 0.0);
                assert!(first_tx.is_closed(), "failed subscription must be dropped");

                if code == tonic::Code::Unauthenticated {
                    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);

                    cancel_token.cancel();
                    return;
                }

                attempt_rx.recv().await.expect("replacement subscription");
                wait_for_stream_condition(|| metrics.connected.get() == 1).await;

                assert_eq!(metrics.connected.get(), 1);
                assert_eq!(metrics.synchronized.get(), 0);

                retry_tx.send(Ok(sync)).await.expect("replacement sync");
                retry_tx.send(Ok(update)).await.expect("replacement update");

                wait_for_stream_condition(|| metrics.notifications_received_total.get() == 2.0)
                    .await;

                assert_eq!(metrics.connection_state.get(), READY);
                assert_eq!(metrics.synchronized.get(), 1);
                assert_eq!(metrics.notifications_received_total.get(), 2.0);
                assert_eq!(metrics.stream_errors_total.get(), 1.0);
                assert_eq!(metrics.reconnections_total.get(), 1.0);

                cancel_token.cancel();
            };

            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(run, observe);
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "post-sync {diagnostic_stream:?} failure {code:?} must permit retry or cancellation"
                )
            });

            assert_eq!(metrics.connection_state.get(), SHUTDOWN);
            assert_eq!(metrics.connected.get(), 0);
            assert_eq!(metrics.synchronized.get(), 0);
            assert_eq!(provider.calls.load(Ordering::SeqCst), expected_fetches);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unsupported_leak_stream_retries_without_interrupting_primary_stream() {
        let cancel_token = CancellationToken::new();

        let client_provider = test_client_provider(RecordingProvider::responding_with(
            ProviderResponse::Pending,
        ));

        let config = GnmiStreamConfig {
            client_provider,
            paths: Vec::new(),
            sample_interval_nanos: 1,
            reconcile_interval: Duration::ZERO,
        };

        let primary_metrics = test_gnmi_stream_metrics();
        let leak_metrics = test_gnmi_stream_metrics();
        let processor = test_sample_processor(None);

        let synchronized = proto::SubscribeResponse {
            response: Some(proto::subscribe_response::Response::SyncResponse(true)),
            ..Default::default()
        };

        let primary_stream: TestStream =
            Box::pin(tokio_stream::once(Ok(synchronized)).chain(tokio_stream::pending()));

        let unsupported_leak_stream: TestStream = Box::pin(tokio_stream::once(Err(
            tonic::Status::unimplemented("leak sensor path is unsupported"),
        )));

        let retrying_leak_stream: TestStream = Box::pin(tokio_stream::pending());

        let mut primary_stream = Some(primary_stream);
        let mut leak_streams = VecDeque::from([unsupported_leak_stream, retrying_leak_stream]);
        let (leak_attempt_tx, mut leak_attempt_rx) = tokio::sync::mpsc::unbounded_channel();

        let run_primary =
            run_gnmi_sample_task(&cancel_token, &config, &primary_metrics, &processor, || {
                std::future::ready(Ok((primary_stream.take().expect("primary test stream"), 0)))
            });

        let run_leak =
            run_gnmi_sample_task(&cancel_token, &config, &leak_metrics, &processor, || {
                leak_attempt_tx
                    .send(())
                    .expect("leak attempt receiver remains open");

                std::future::ready(Ok((
                    leak_streams
                        .pop_front()
                        .expect("leak test stream is available"),
                    0,
                )))
            });

        let observe = async {
            leak_attempt_rx
                .recv()
                .await
                .expect("initial leak subscription attempt");

            leak_attempt_rx
                .recv()
                .await
                .expect("retry leak subscription attempt");

            tokio::task::yield_now().await;

            assert_eq!(primary_metrics.connection_state.get(), READY);
            assert_eq!(primary_metrics.connected.get(), 1);
            assert_eq!(primary_metrics.synchronized.get(), 1);
            assert_eq!(primary_metrics.reconnections_total.get(), 0.0);
            assert_eq!(primary_metrics.stream_errors_total.get(), 0.0);
            assert_eq!(leak_metrics.reconnections_total.get(), 1.0);
            assert_eq!(leak_metrics.stream_errors_total.get(), 1.0);

            cancel_token.cancel();
        };

        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run_primary, run_leak, observe);
        })
        .await
        .expect("unsupported leak stream must retry and both streams must shut down");

        assert_eq!(primary_metrics.connection_state.get(), SHUTDOWN);
        assert_eq!(leak_metrics.connection_state.get(), SHUTDOWN);
    }

    #[test]
    fn test_stream_metrics_registers_all_counters() {
        let registry = prometheus::Registry::new();
        let metrics = GnmiStreamMetrics::new(&registry, "test", "", test_labels()).unwrap();

        metrics.reconnections_total.inc();
        assert_eq!(metrics.reconnections_total.get(), 1.0);

        metrics.server_initiated_closures_total.inc();
        assert_eq!(metrics.server_initiated_closures_total.get(), 1.0);

        metrics.stream_errors_total.inc();
        assert_eq!(metrics.stream_errors_total.get(), 1.0);
    }

    #[test]
    fn test_stream_metrics_server_closures_independent_from_reconnections() {
        let registry = prometheus::Registry::new();
        let metrics = GnmiStreamMetrics::new(&registry, "test", "", test_labels()).unwrap();

        metrics.server_initiated_closures_total.inc();
        metrics.server_initiated_closures_total.inc();
        assert_eq!(metrics.server_initiated_closures_total.get(), 2.0);
        assert_eq!(metrics.reconnections_total.get(), 0.0);

        metrics.reconnections_total.inc();
        assert_eq!(metrics.reconnections_total.get(), 1.0);
        assert_eq!(metrics.server_initiated_closures_total.get(), 2.0);
    }

    #[test]
    fn test_stream_metrics_duplicate_registration_fails() {
        let registry = prometheus::Registry::new();
        let _ = GnmiStreamMetrics::new(&registry, "test", "", test_labels()).unwrap();
        let result = GnmiStreamMetrics::new(&registry, "test", "", test_labels());
        assert!(result.is_err());
    }

    #[test]
    fn test_stream_metrics_distinct_stream_names_coexist() {
        let registry = prometheus::Registry::new();
        let sample = GnmiStreamMetrics::new(&registry, "test", "", test_labels()).unwrap();
        let events_labels = HashMap::from([
            ("switch_id".to_string(), "test-switch".to_string()),
            ("switch_ip".to_string(), "10.0.0.2".to_string()),
        ]);
        let events = GnmiStreamMetrics::new(&registry, "test", "_events", events_labels).unwrap();

        sample.server_initiated_closures_total.inc();
        assert_eq!(sample.server_initiated_closures_total.get(), 1.0);
        assert_eq!(events.server_initiated_closures_total.get(), 0.0);
    }

    #[tokio::test]
    async fn leak_sensor_metrics_are_registered_only_when_enabled() {
        let endpoint = test_bmc_endpoint(
            "55:66:77:88:99:cc"
                .parse()
                .expect("test MAC address should parse"),
        );

        for (leak_sensors_enabled, registry_id) in [
            (false, "leak_metrics_disabled"),
            (true, "leak_metrics_enabled"),
        ] {
            let metrics = MetricsManager::new("test")
                .expect("metrics manager should initialize for leak sensor metrics");

            let collector_registry = Arc::new(
                metrics
                    .create_collector_registry(registry_id.to_string(), "test")
                    .expect("collector registry should initialize"),
            );

            let mut config = NvueGnmiConfig {
                system_events_enabled: false,
                ..NvueGnmiConfig::default()
            };

            config.paths.leak_sensors_enabled = leak_sensors_enabled;

            let collector = spawn_gnmi_collector(
                &endpoint,
                &config,
                RecordingProvider::responding_with(ProviderResponse::Pending),
                collector_registry,
                None,
                None,
                &mut Default::default(),
            )
            .expect("gNMI collector should initialize for leak sensor metrics");

            let leak_metrics_registered = metrics
                .global_registry()
                .gather()
                .iter()
                .any(|family| family.name() == "test_nvue_gnmi_leak_sensors_connection_state");

            assert_eq!(leak_metrics_registered, leak_sensors_enabled);

            collector.stop().await;
        }
    }

    #[tokio::test]
    async fn leak_only_collector_emits_sample_removal_once() {
        let endpoint = test_bmc_endpoint(
            "55:66:77:88:99:cc"
                .parse()
                .expect("test MAC address should parse"),
        );

        let metrics = MetricsManager::new("test")
            .expect("metrics manager should initialize for leak-only cleanup");

        let collector_registry = Arc::new(
            metrics
                .create_collector_registry("leak_only_cleanup".to_string(), "test")
                .expect("collector registry should initialize"),
        );

        let sink = Arc::new(CollectorRemovalSink::default());

        let mut config = NvueGnmiConfig {
            system_events_enabled: false,
            ..NvueGnmiConfig::default()
        };

        config.paths.components_enabled = false;
        config.paths.interfaces_enabled = false;
        config.paths.platform_general_enabled = false;
        config.paths.leak_sensors_enabled = true;

        let collector = spawn_gnmi_collector(
            &endpoint,
            &config,
            RecordingProvider::responding_with(ProviderResponse::Pending),
            collector_registry,
            Some(sink.clone()),
            None,
            &mut Default::default(),
        )
        .expect("leak-only gNMI collector should initialize");

        collector.stop().await;

        assert_eq!(
            *sink.0.lock().expect("collector removal sink mutex"),
            [NVUE_GNMI_SAMPLE_STREAM_ID]
        );
    }

    #[tokio::test]
    async fn selected_interface_stream_is_independent_and_removes_sample_once() {
        let endpoint = test_bmc_endpoint(
            "55:66:77:88:99:cc"
                .parse()
                .expect("test MAC address should parse"),
        );

        let metrics = MetricsManager::new("test").expect("metrics manager");

        let registry = Arc::new(
            metrics
                .create_collector_registry("selective_interface".to_string(), "test")
                .expect("collector registry"),
        );

        let sink = Arc::new(CollectorRemovalSink::default());

        let mut config = NvueGnmiConfig {
            system_events_enabled: false,
            ..NvueGnmiConfig::default()
        };

        config.paths.components_enabled = false;
        config.paths.platform_general_enabled = false;
        config.paths.interface_paths = Some(vec![vec!["state".into(), "oper-status".into()]]);

        let collector = spawn_gnmi_collector(
            &endpoint,
            &config,
            RecordingProvider::responding_with(ProviderResponse::Pending),
            registry,
            Some(sink.clone()),
            None,
            &mut Default::default(),
        )
        .expect("selected interface collector");

        let names = metrics
            .global_registry()
            .gather()
            .into_iter()
            .map(|family| family.name().to_string())
            .collect::<Vec<_>>();

        assert!(
            names
                .iter()
                .any(|name| name == "test_nvue_gnmi_interfaces_connection_state")
        );

        collector.stop().await;

        assert_eq!(
            *sink.0.lock().expect("collector removal sink mutex"),
            [NVUE_GNMI_SAMPLE_STREAM_ID]
        );
    }

    #[tokio::test]
    async fn invalid_gnmi_config_is_rejected_before_subscription() {
        let endpoint = test_bmc_endpoint(
            "55:66:77:88:99:cc"
                .parse()
                .expect("test MAC address should parse"),
        );

        let metrics = MetricsManager::new("test").expect("metrics manager");

        let registry = Arc::new(
            metrics
                .create_collector_registry("unmapped_interface".to_string(), "test")
                .expect("collector registry"),
        );

        let mut unmapped = NvueGnmiConfig::default();
        unmapped.paths.interface_paths = Some(vec![vec!["state".into(), "not-mapped".into()]]);

        let overflow = NvueGnmiConfig {
            reconcile_interval: Some(Duration::MAX),
            ..Default::default()
        };

        for (config, expected) in [
            (
                unmapped,
                [
                    "interface_paths[0]",
                    "/interfaces/interface/state/not-mapped",
                ],
            ),
            (overflow, ["reconcile_interval", "366 days"]),
        ] {
            let provider = RecordingProvider::responding_with(ProviderResponse::Pending);

            let result = spawn_gnmi_collector(
                &endpoint,
                &config,
                provider.clone(),
                registry.clone(),
                None,
                None,
                &mut Default::default(),
            );

            let error = result.err().expect("invalid config must fail").to_string();

            for message in expected {
                assert!(error.contains(message), "{error}");
            }

            assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn file_rotation_refreshes_gnmi_cache_after_authentication_failure() {
        use crate::static_credentials::test_support::{
            provider_for_credentials_file, wait_for_password, write_credentials,
        };

        let file = tempfile::NamedTempFile::new().unwrap();
        write_credentials(file.path(), "first");
        let addr = test_addr();
        let provider = provider_for_credentials_file(addr.clone(), file.path().to_owned()).await;
        let cache = GnmiCredentialCache::new(provider.clone(), addr.clone(), None);
        let (first, generation) = cache.ensure().await.unwrap();
        assert_eq!(first.password.as_deref(), Some("first"));
        assert_eq!(cache.ensure().await.unwrap().1, generation);
        write_credentials(file.path(), "second");
        wait_for_password(&*provider, &addr, "second").await;
        assert_eq!(
            cache.ensure().await.unwrap().0.password.as_deref(),
            Some("first")
        );
        cache
            .refresh(
                generation,
                &tonic::Status::unauthenticated("rotated credentials"),
            )
            .await
            .unwrap();
        let (second, updated) = cache.ensure().await.unwrap();
        assert_eq!(second.password.as_deref(), Some("second"));
        assert_eq!(updated, generation + 1);
    }

    #[tokio::test]
    async fn gnmi_credential_fetch_cases() {
        check_cases_async(
            [
                Case {
                    scenario: "username and password",
                    input: ProviderResponse::Credentials(BmcCredentials::UsernamePassword {
                        username: "nvos-admin".to_string(),
                        password: Some("nvos-secret".to_string()),
                    }),
                    expect: Yields(expected_credential_fetch(Ok((
                        Some("nvos-admin".to_string()),
                        Some("nvos-secret".to_string()),
                    )))),
                },
                Case {
                    scenario: "username without password",
                    input: ProviderResponse::Credentials(BmcCredentials::UsernamePassword {
                        username: "nvos-admin".to_string(),
                        password: None,
                    }),
                    expect: Yields(expected_credential_fetch(Ok((
                        Some("nvos-admin".to_string()),
                        None,
                    )))),
                },
                Case {
                    scenario: "session token",
                    input: ProviderResponse::Credentials(BmcCredentials::SessionToken {
                        token: "redfish-session-token".to_string(),
                    }),
                    expect: Yields(expected_credential_fetch(Err(
                        "gNMI error: NVUE gNMI collector requires username/password credentials"
                            .to_string(),
                    ))),
                },
                Case {
                    scenario: "credential provider error",
                    input: ProviderResponse::Error("credential provider unavailable"),
                    expect: Yields(expected_credential_fetch(Err(
                        "generic error: credential provider unavailable".to_string(),
                    ))),
                },
            ],
            |response| async move {
                let addr = test_addr();
                let provider = RecordingProvider::responding_with(response);
                let result = fetch_gnmi_username_password(provider.clone(), &addr).await;

                Ok::<_, ()>(project_credential_fetch(&provider, result))
            },
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn gnmi_credential_fetch_times_out() {
        let addr = test_addr();
        let provider = RecordingProvider::responding_with(ProviderResponse::Pending);
        let fetch_provider = provider.clone();
        let fetch_addr = addr.clone();
        let fetch =
            tokio::spawn(
                async move { fetch_gnmi_username_password(fetch_provider, &fetch_addr).await },
            );

        tokio::time::advance(CREDENTIAL_REFRESH_TIMEOUT + Duration::from_secs(1)).await;
        let result = fetch.await.expect("credential fetch task should join");

        assert_eq!(
            project_credential_fetch(&provider, result),
            expected_credential_fetch(Err(format!(
                "gNMI error: Timed out after {}s fetching NVUE gNMI credentials",
                CREDENTIAL_REFRESH_TIMEOUT.as_secs()
            )))
        );
    }

    #[tokio::test]
    async fn gnmi_auth_refresh_cases() {
        check_cases_async(
            [
                Case {
                    scenario: "reconnect unauthenticated",
                    input: RefreshInput::ReconnectError(HealthError::GnmiStatus(
                        tonic::Status::unauthenticated("expired gNMI credentials"),
                    )),
                    expect: Yields(2),
                },
                Case {
                    scenario: "reconnect permission denied",
                    input: RefreshInput::ReconnectError(HealthError::GnmiStatus(
                        tonic::Status::permission_denied("rejected gNMI credentials"),
                    )),
                    expect: Yields(2),
                },
                Case {
                    scenario: "reconnect unavailable",
                    input: RefreshInput::ReconnectError(HealthError::GnmiStatus(
                        tonic::Status::unavailable("connection timed out"),
                    )),
                    expect: Yields(1),
                },
                Case {
                    scenario: "non-gNMI error",
                    input: RefreshInput::ReconnectError(HealthError::GenericError(
                        "connection setup failed".to_string(),
                    )),
                    expect: Yields(1),
                },
                Case {
                    scenario: "stream unauthenticated",
                    input: RefreshInput::StreamStatus(tonic::Status::unauthenticated(
                        "expired gNMI credentials",
                    )),
                    expect: Yields(2),
                },
                Case {
                    scenario: "stream permission denied",
                    input: RefreshInput::StreamStatus(tonic::Status::permission_denied(
                        "rejected gNMI credentials",
                    )),
                    expect: Yields(2),
                },
                Case {
                    scenario: "stream unavailable",
                    input: RefreshInput::StreamStatus(tonic::Status::unavailable(
                        "connection timed out",
                    )),
                    expect: Yields(1),
                },
            ],
            |input| async move {
                let provider = RecordingProvider::new(BmcCredentials::UsernamePassword {
                    username: "nvos-admin".to_string(),
                    password: Some("nvos-secret".to_string()),
                });
                let client_provider = test_client_provider(provider.clone());
                let (_client, generation) =
                    client_provider.new_client().await.expect("client builds");

                match input {
                    RefreshInput::ReconnectError(error) => {
                        client_provider
                            .refresh_auth_if_needed(&error, generation)
                            .await;
                    }
                    RefreshInput::StreamStatus(status) => {
                        client_provider
                            .refresh_status_auth_if_needed(&status, generation)
                            .await;
                    }
                }
                client_provider
                    .new_client()
                    .await
                    .expect("cached credentials are reused");

                Ok::<_, ()>(provider.calls.load(Ordering::SeqCst))
            },
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn gnmi_denial_refresh_preserves_concurrent_rejection() {
        let provider = RecordingProvider::responding_with(ProviderResponse::CredentialsThenPaused(
            BmcCredentials::UsernamePassword {
                username: "test-user".into(),
                password: None,
            },
        ));

        let cache = GnmiCredentialCache::new(provider.clone(), test_addr(), None);
        let (_, generation) = cache.ensure().await.unwrap();

        let denial = tonic::Status::permission_denied("request forbidden");
        let rejection = tonic::Status::unauthenticated("credentials rejected");
        let denial_refresh = cache.refresh(generation, &denial);
        let rejection_refresh = cache.refresh(generation, &rejection);

        tokio::pin!(denial_refresh, rejection_refresh);

        std::future::poll_fn(|cx| {
            assert!(denial_refresh.as_mut().poll(cx).is_pending());
            assert!(rejection_refresh.as_mut().poll(cx).is_pending());

            Poll::Ready(())
        })
        .await;

        provider.resume_refresh.notify_one();
        denial_refresh.await.unwrap();

        cache.observe_sync(generation);
        provider.resume_refresh.notify_one();
        rejection_refresh.await.unwrap();

        cache.refresh(generation, &rejection).await.unwrap();

        assert_eq!(provider.calls.load(Ordering::SeqCst), 3);

        let cached = cache.cached.read().unwrap();
        let installed = cached.as_ref().unwrap();

        assert_eq!(installed.generation, generation + 1);
        assert!(installed.check_after_refresh);
    }
}
