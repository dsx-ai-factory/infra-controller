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

//! Carbide API admission policy and middleware integration.
//!
//! The engine, limits, and retry modules own application-independent admission.
//! This module supplies Carbide configuration, route classification, transport
//! responses, metrics, and rate-limited diagnostics.

mod engine;
mod in_flight;
mod limits;
mod peak_ewma;
mod rejections;
mod retry;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{OriginalUri, Request, State};
use axum::http::{HeaderValue, Response, StatusCode, header};
use axum::middleware::Next;
use axum::response::IntoResponse;
use carbide_instrument::LabelValue;
use engine::{AdmissionObserver, AdmissionRejection, ClientKeyRef, FairAdmission, RejectionReason};
use in_flight::{ClientKindLabel, ExecutionRegistry, client_identifier, parse_grpc_timeout};
pub(crate) use limits::{AdmissionLimits, ClientLimits};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Meter, ObservableGauge};
use rejections::{REJECTION_WINDOW, RejectionWindow, SustainedRejection, TopCounts};
use retry::{RejectionScope, RetryAdvice};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::auth::AuthContext;
use crate::cfg::file::ApiAdmissionControlConfig;
use crate::logging::log_limiter::LogLimiter;

const EXCLUDED_ADMIN_PATHS: &[&str] = &["/admin/static", "/admin/auth-callback", "/admin/logs"];
const GRPC_RETRY_PUSHBACK_HEADER: &str = "grpc-retry-pushback-ms";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, carbide_instrument::LabelValue)]
enum RequestTransport {
    Grpc,
    Http,
}

const EXECUTION_WATCHDOG_INTERVAL: Duration = Duration::from_secs(30);

impl RequestTransport {
    fn classify(path: &str) -> Option<Self> {
        // Keep these route prefixes in sync with the gRPC services and admin
        // routes mounted by the listener. The descriptor-backed test below
        // makes adding a gRPC service without updating this policy fail in CI;
        // the table test documents intentional bypasses. NIC firmware HTTP
        // streams use their handler's separate bounded request admission.
        if path.starts_with(::rpc::service_path!("")) {
            return Some(Self::Grpc);
        }

        if !is_path_or_child(path, "/admin")
            || EXCLUDED_ADMIN_PATHS
                .iter()
                .any(|excluded_path| is_path_or_child(path, excluded_path))
        {
            return None;
        }

        Some(Self::Http)
    }

    fn execution_timeout_response(self) -> Response<Body> {
        match self {
            Self::Grpc => {
                tonic::Status::deadline_exceeded("API admission execution deadline exceeded")
                    .into_http::<Body>()
            }
            Self::Http => (
                StatusCode::GATEWAY_TIMEOUT,
                "API admission execution deadline exceeded",
            )
                .into_response(),
        }
    }

    fn overloaded_response(self, retry: RetryAdvice) -> Response<Body> {
        match self {
            Self::Grpc => {
                let mut status =
                    tonic::Status::resource_exhausted("API admission capacity exhausted");
                // gRPC retry pushback is the transport-native equivalent of
                // Retry-After. Use the same normalized delay (expressed in
                // milliseconds) so HTTP and gRPC clients receive one policy.
                let pushback_milliseconds = retry.delay_seconds().saturating_mul(1_000);
                status.metadata_mut().insert(
                    GRPC_RETRY_PUSHBACK_HEADER,
                    tonic::metadata::MetadataValue::from(pushback_milliseconds),
                );
                status.into_http::<Body>()
            }
            Self::Http => {
                let retry_after = HeaderValue::from(retry.delay_seconds());
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [(header::RETRY_AFTER, retry_after)],
                    "API admission capacity exhausted",
                )
                    .into_response()
            }
        }
    }
}

fn is_path_or_child(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, carbide_instrument::LabelValue)]
enum RejectionReasonLabel {
    QueueFull,
    EstimatedQueueDelay,
    QueueTimeout,
    ControllerUnavailable,
    ShuttingDown,
}

impl From<RejectionReason> for RejectionReasonLabel {
    fn from(reason: RejectionReason) -> Self {
        match reason {
            RejectionReason::QueueFull(_) => Self::QueueFull,
            RejectionReason::EstimatedQueueDelay(_) => Self::EstimatedQueueDelay,
            RejectionReason::QueueTimeout => Self::QueueTimeout,
            RejectionReason::ControllerUnavailable => Self::ControllerUnavailable,
            RejectionReason::ShuttingDown => Self::ShuttingDown,
        }
    }
}

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "api_admission_request_admitted",
    metric_name = "carbide_api_admission_admitted_total",
    component = "nico-api",
    log = off,
    metric = counter,
    describe = "Number of API requests admitted for execution"
)]
struct RequestAdmitted;

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "api_admission_request_rejected",
    metric_name = "carbide_api_admission_rejected_total",
    component = "nico-api",
    log = off,
    metric = counter,
    describe = "Number of API requests rejected before handler execution"
)]
struct RequestRejected {
    #[label]
    reason: RejectionReasonLabel,
    #[label]
    scope: RejectionScopeLabel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, carbide_instrument::LabelValue)]
enum RejectionScopeLabel {
    Global,
    Client,
    Other,
}

impl From<Option<RejectionScope>> for RejectionScopeLabel {
    fn from(scope: Option<RejectionScope>) -> Self {
        match scope {
            Some(RejectionScope::Global) => Self::Global,
            Some(RejectionScope::Client) => Self::Client,
            None => Self::Other,
        }
    }
}

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "api_admission_pending_wait_finished",
    metric_name = "carbide_api_admission_pending_wait_duration_seconds",
    component = "nico-api",
    log = off,
    metric = histogram,
    describe = "Duration API requests spent waiting for admission"
)]
struct PendingWaitFinished {
    #[observation]
    duration: Duration,
}

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "api_admission_handler_execution_finished",
    metric_name = "carbide_api_admission_handler_execution_duration_seconds",
    component = "nico-api",
    log = off,
    metric = histogram,
    describe = "Duration of admitted API request handler execution"
)]
struct HandlerExecutionFinished {
    #[observation]
    duration: Duration,
}

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "api_admission_execution_timed_out",
    metric_name = "carbide_api_admission_execution_timeouts_total",
    component = "nico-api",
    log = warn,
    metric = counter,
    message = "API request exceeded its admission execution deadline",
    describe = "Number of admitted API requests whose handler exceeded the execution deadline"
)]
struct ExecutionTimedOut {
    #[label]
    transport: RequestTransport,
    #[label]
    client_kind: ClientKindLabel,
    #[context]
    route: String,
    #[context]
    client_identifier: String,
}

#[derive(carbide_instrument::Event)]
#[event(
    event_name = "api_admission_rejection_sustained",
    metric_name = "carbide_api_admission_sustained_rejection_windows_total",
    component = "nico-api",
    log = error,
    metric = counter,
    message = "API admission control is rejecting at least half of all requests",
    describe = "Number of one-minute windows in which API admission control rejected at least 100 requests and at least as many as it admitted, counted from the third consecutive such window"
)]
struct RejectionSustained {
    #[label]
    scope: RejectionScopeLabel,
    #[context]
    consecutive_window_count: u32,
    #[context]
    rejected_request_count: u64,
    #[context]
    admitted_request_count: u64,
    #[context]
    top_rejected_services: TopCounts,
    #[context]
    top_rejected_routes: TopCounts,
}

/// The request an admission rejection is attributed to.
struct RejectedRequest<'a> {
    route: &'a str,
    client_kind: ClientKindLabel,
    client_identifier: &'a str,
}

struct CarbideAdmissionObserver {
    instrumentation: carbide_instrument::Instrumentation,
}

impl AdmissionObserver for CarbideAdmissionObserver {
    fn admitted(&self) {
        self.instrumentation.emit(RequestAdmitted);
    }

    fn pending_finished(&self, duration: Duration) {
        self.instrumentation.emit(PendingWaitFinished { duration });
    }

    fn execution_finished(&self, duration: Duration) {
        self.instrumentation
            .emit(HandlerExecutionFinished { duration });
    }
}

pub(crate) struct ApiAdmissionControl {
    instrumentation: carbide_instrument::Instrumentation,
    engine: Arc<FairAdmission>,
    default_client_limits: ClientLimits,
    service_limits: HashMap<String, ClientLimits>,
    in_flight: Arc<ExecutionRegistry>,
    rejections: RejectionWindow,
    rejection_log_limiter: LogLimiter<(RejectionReason, RequestTransport)>,
    execution_watchdog_log_limiter: LogLimiter<(String, String)>,
    _work_in_flight_gauge: ObservableGauge<u64>,
    _pending_requests_gauge: ObservableGauge<u64>,
    _oldest_execution_age_gauge: ObservableGauge<u64>,
    _work_in_flight_by_client_kind_gauge: ObservableGauge<u64>,
}

/// Shared admission handle installed inside the authenticated admin router.
///
/// The admin UI owns its OAuth middleware, so admission must be layered inside
/// that crate after authentication has populated [`AuthContext`]. Keeping this
/// as an opaque handle lets the web crate place the middleware correctly
/// without exposing the transport-independent engine or Carbide policy.
#[derive(Clone)]
pub struct AdminAdmissionControl(Arc<ApiAdmissionControl>);

impl AdminAdmissionControl {
    pub(crate) fn new(control: Arc<ApiAdmissionControl>) -> Self {
        Self(control)
    }

    pub async fn middleware(
        State(control): State<Option<Self>>,
        request: Request,
        next: Next,
    ) -> Response<Body> {
        let Some(control) = control else {
            return next.run(request).await;
        };
        if classify_request(&request) != Some(RequestTransport::Http) {
            return next.run(request).await;
        }
        enforce_transport(control.0, request, next, RequestTransport::Http).await
    }
}

impl ApiAdmissionControl {
    pub(crate) fn from_config(
        config: &ApiAdmissionControlConfig,
        meter: &Meter,
        instrumentation: carbide_instrument::Instrumentation,
        shutdown: CancellationToken,
        join_set: &mut JoinSet<()>,
    ) -> eyre::Result<Option<Arc<Self>>> {
        let Some(limits) = config.admission_limits()? else {
            return Ok(None);
        };

        let global_max_execution = config.max_execution_time;
        let service_limits = config
            .service_limits
            .iter()
            .map(|(service_id, service_limits)| {
                ClientLimits::new(
                    service_limits.max_work_in_flight,
                    service_limits.max_pending,
                    service_limits.pending_timeout,
                    service_limits
                        .max_execution_time
                        .unwrap_or(global_max_execution),
                    limits.max_work_in_flight(),
                    limits.max_pending(),
                )
                .map(|limits| (service_id.clone(), limits))
                .map_err(|error| {
                    eyre::eyre!("api_admission_control.service_limits.{service_id}.{error}")
                })
            })
            .collect::<eyre::Result<HashMap<_, _>>>()?;

        let observer: Arc<dyn AdmissionObserver> = Arc::new(CarbideAdmissionObserver {
            instrumentation: instrumentation.clone(),
        });
        let in_flight = Arc::new(ExecutionRegistry::new());
        let engine = FairAdmission::start(limits, shutdown.clone(), observer, join_set);
        let work_in_flight_gauge = register_occupancy_gauge(
            meter,
            "carbide_api_admission_work_in_flight",
            "Number of API requests currently holding an execution slot",
            Arc::clone(&engine),
            |snapshot| snapshot.work_in_flight,
        );
        let pending_requests_gauge = register_occupancy_gauge(
            meter,
            "carbide_api_admission_pending_requests",
            "Number of API requests currently waiting for an execution slot",
            Arc::clone(&engine),
            |snapshot| snapshot.pending,
        );
        let oldest_execution_age_gauge =
            register_oldest_execution_age_gauge(meter, Arc::clone(&in_flight));
        let work_in_flight_by_client_kind_gauge =
            register_work_in_flight_by_client_kind_gauge(meter, Arc::clone(&in_flight));
        for scope in [
            RejectionScopeLabel::Global,
            RejectionScopeLabel::Client,
            RejectionScopeLabel::Other,
        ] {
            let initialized = instrumentation.initialize_counter_series(&RejectionSustained {
                scope,
                consecutive_window_count: 0,
                rejected_request_count: 0,
                admitted_request_count: 0,
                top_rejected_services: TopCounts::default(),
                top_rejected_routes: TopCounts::default(),
            });
            debug_assert!(initialized, "sustained rejection Event must be a counter");
        }
        let control = Arc::new(Self {
            instrumentation,
            engine,
            default_client_limits: limits.default_client(),
            service_limits,
            in_flight,
            rejections: RejectionWindow::new(),
            rejection_log_limiter: LogLimiter::default(),
            execution_watchdog_log_limiter: LogLimiter::default(),
            _work_in_flight_gauge: work_in_flight_gauge,
            _pending_requests_gauge: pending_requests_gauge,
            _oldest_execution_age_gauge: oldest_execution_age_gauge,
            _work_in_flight_by_client_kind_gauge: work_in_flight_by_client_kind_gauge,
        });
        let watchdog_control = Arc::clone(&control);
        let watchdog_shutdown = shutdown.clone();
        join_set
            .build_task()
            .name("API admission execution watchdog")
            .spawn(async move { run_execution_watchdog(watchdog_control, watchdog_shutdown).await })
            .expect("spawning API admission execution watchdog must succeed");
        let monitor_control = Arc::clone(&control);
        join_set
            .build_task()
            .name("API admission rejection monitor")
            .spawn(async move { run_rejection_monitor(monitor_control, shutdown).await })
            .expect("spawning API admission rejection monitor must succeed");
        Ok(Some(control))
    }

    fn rejection_response(
        &self,
        transport: RequestTransport,
        rejection: AdmissionRejection,
        request: RejectedRequest<'_>,
    ) -> Response<Body> {
        let AdmissionRejection { reason, retry } = rejection;
        self.instrumentation.emit(RequestRejected {
            reason: reason.into(),
            scope: reason.scope().into(),
        });
        let service = match request.client_kind {
            ClientKindLabel::Service => Some(request.client_identifier),
            ClientKindLabel::ExternalUser | ClientKindLabel::Machine | ClientKindLabel::Default => {
                None
            }
        };
        self.rejections
            .record_rejected(reason.scope().into(), service, request.route);
        if self.rejection_log_limiter.should_log(
            &(reason, transport),
            "API request rejected by admission control",
        ) {
            tracing::warn!(
                rejection_reason = ?reason,
                rejection_scope = ?reason.scope(),
                retry_pressure_scope = ?retry.pressure_scope(),
                retry_delay_seconds = retry.delay_seconds(),
                request_transport = ?transport,
                route = request.route,
                client_kind = request.client_kind.label_value().as_str(),
                client_identifier = request.client_identifier,
                "API request rejected by admission control"
            );
        }
        transport.overloaded_response(retry)
    }

    /// Closes the current rejection window and reports it when it extends a
    /// sustained run of rejecting windows.
    fn close_rejection_window(&self, sustained: &mut SustainedRejection) {
        let window = self.rejections.close();
        let Some(consecutive_window_count) = sustained.observe(window.admitted, window.rejected)
        else {
            return;
        };
        self.instrumentation.emit(RejectionSustained {
            scope: window.scope,
            consecutive_window_count,
            rejected_request_count: window.rejected,
            admitted_request_count: window.admitted,
            top_rejected_services: window.top_services,
            top_rejected_routes: window.top_routes,
        });
    }

    #[cfg(test)]
    fn snapshot(&self) -> engine::AdmissionSnapshot {
        self.engine.snapshot()
    }

    fn client<'a>(&self, request: &'a Request) -> (ClientKeyRef<'a>, ClientLimits) {
        let auth_context = request.extensions().get::<AuthContext>();
        if let Some(external_user) = auth_context.and_then(AuthContext::get_external_user_info) {
            let key = ClientKeyRef::ExternalUser(external_user);
            return (key, self.default_client_limits);
        }
        if let Some(service_id) = auth_context.and_then(AuthContext::get_spiffe_service_id) {
            let limits = self
                .service_limits
                .get(service_id)
                .copied()
                .unwrap_or(self.default_client_limits);
            return (ClientKeyRef::ServiceId(service_id), limits);
        }
        if let Some(machine_id) = auth_context.and_then(AuthContext::get_spiffe_machine_id) {
            return (
                ClientKeyRef::MachineId(machine_id),
                self.default_client_limits,
            );
        }
        (ClientKeyRef::Default, self.default_client_limits)
    }
}

fn register_oldest_execution_age_gauge(
    meter: &Meter,
    in_flight: Arc<ExecutionRegistry>,
) -> ObservableGauge<u64> {
    meter
        .u64_observable_gauge("carbide_api_admission_oldest_execution_age_seconds")
        .with_description(
            "Age in seconds of the oldest API request currently holding an execution slot",
        )
        .with_callback(move |observer| {
            observer.observe(in_flight.oldest_execution_age().as_secs(), &[]);
        })
        .build()
}

fn register_work_in_flight_by_client_kind_gauge(
    meter: &Meter,
    in_flight: Arc<ExecutionRegistry>,
) -> ObservableGauge<u64> {
    meter
        .u64_observable_gauge("carbide_api_admission_work_in_flight_by_client_kind")
        .with_description(
            "Number of API requests currently holding an execution slot, grouped by client kind",
        )
        .with_callback(move |observer| {
            let counts = in_flight.work_in_flight_by_client_kind();
            for kind in [
                ClientKindLabel::ExternalUser,
                ClientKindLabel::Service,
                ClientKindLabel::Machine,
                ClientKindLabel::Default,
            ] {
                let count = counts.get(&kind).copied().unwrap_or(0);
                observer.observe(count, &[KeyValue::new("client_kind", kind.label_value())]);
            }
        })
        .build()
}

async fn run_execution_watchdog(control: Arc<ApiAdmissionControl>, shutdown: CancellationToken) {
    let mut interval = tokio::time::interval(EXECUTION_WATCHDOG_INTERVAL);
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            _ = interval.tick() => {
                for (route, client, elapsed) in control.in_flight.entries_older_than_half_deadline() {
                    if control.execution_watchdog_log_limiter.should_log(
                        &(route.clone(), client.clone()),
                        "API request holding an admission execution slot longer than half its deadline",
                    ) {
                        tracing::warn!(
                            route = %route,
                            client = %client,
                            elapsed_seconds = elapsed.as_secs_f64(),
                            "API request holding an admission execution slot longer than half its deadline"
                        );
                    }
                }
            }
        }
    }
}

async fn run_rejection_monitor(control: Arc<ApiAdmissionControl>, shutdown: CancellationToken) {
    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + REJECTION_WINDOW,
        REJECTION_WINDOW,
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sustained = SustainedRejection::default();
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => return,
            _ = interval.tick() => control.close_rejection_window(&mut sustained),
        }
    }
}

fn register_occupancy_gauge(
    meter: &Meter,
    name: &'static str,
    description: &'static str,
    engine: Arc<FairAdmission>,
    value: fn(engine::AdmissionSnapshot) -> usize,
) -> ObservableGauge<u64> {
    meter
        .u64_observable_gauge(name)
        .with_description(description)
        .with_callback(move |observer| {
            observer.observe(value(engine.snapshot()) as u64, &[]);
        })
        .build()
}

#[cfg(test)]
pub(crate) async fn enforce(
    State(control): State<Arc<ApiAdmissionControl>>,
    request: Request,
    next: Next,
) -> Response<Body> {
    let Some(transport) = classify_request(&request) else {
        return next.run(request).await;
    };

    enforce_transport(control, request, next, transport).await
}

pub(crate) async fn enforce_grpc(
    State(control): State<Arc<ApiAdmissionControl>>,
    request: Request,
    next: Next,
) -> Response<Body> {
    if classify_request(&request) != Some(RequestTransport::Grpc) {
        return next.run(request).await;
    }
    enforce_transport(control, request, next, RequestTransport::Grpc).await
}

fn classify_request(request: &Request) -> Option<RequestTransport> {
    let path = request
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| request.uri().path(), |uri| uri.path());
    RequestTransport::classify(path)
}

fn request_route(request: &Request) -> String {
    request
        .extensions()
        .get::<OriginalUri>()
        .map(|uri| uri.path().to_owned())
        .unwrap_or_else(|| request.uri().path().to_owned())
}

// `grpc-timeout` is the client's budget from when it sent the request, so the time the
// request already spent pending comes out of it. `max_execution_time` caps execution alone.
fn execution_deadline(
    request: &Request,
    transport: RequestTransport,
    client_limits: ClientLimits,
    pending: Duration,
) -> Duration {
    let max_execution_time = client_limits.max_execution_time();
    if transport != RequestTransport::Grpc {
        return max_execution_time;
    }
    request
        .headers()
        .get("grpc-timeout")
        .and_then(|header| header.to_str().ok())
        .and_then(parse_grpc_timeout)
        .map_or(max_execution_time, |requested| {
            requested.saturating_sub(pending).min(max_execution_time)
        })
}

async fn enforce_transport(
    control: Arc<ApiAdmissionControl>,
    request: Request,
    next: Next,
    transport: RequestTransport,
) -> Response<Body> {
    let route = request_route(&request);
    let (client_key, client_limits) = control.client(&request);
    let client_kind = ClientKindLabel::from(client_key);
    let client_id = client_identifier(client_key);
    let arrived = tokio::time::Instant::now();
    let permit = match control.engine.acquire(client_key, client_limits).await {
        Ok(permit) => {
            control.rejections.record_admitted();
            permit
        }
        Err(rejection) => {
            return control.rejection_response(
                transport,
                rejection,
                RejectedRequest {
                    route: &route,
                    client_kind,
                    client_identifier: &client_id,
                },
            );
        }
    };
    let deadline = execution_deadline(&request, transport, client_limits, arrived.elapsed());
    let in_flight =
        control
            .in_flight
            .register(route.clone(), client_kind, client_id.clone(), deadline);
    let handler = next.run(request);
    let response = match tokio::time::timeout(deadline, handler).await {
        Ok(response) => response,
        Err(_) => {
            control.instrumentation.emit(ExecutionTimedOut {
                transport,
                client_kind,
                route,
                client_identifier: client_id,
            });
            transport.execution_timeout_response()
        }
    };
    drop(in_flight);
    drop(permit);
    response
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::http::Request;
    use axum::routing::get;
    use carbide_authn::middleware::Principal;
    use carbide_instrument::testing::{MetricsCapture, capture_logs};
    use futures::poll;
    use prost::Message;
    use prost_types::FileDescriptorSet;
    use tokio::sync::Notify;
    use tower::ServiceExt;

    use super::*;

    static ADMISSION_TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn controller(
        max_work_in_flight: usize,
        max_pending: usize,
        pending_timeout: Duration,
        shutdown: CancellationToken,
    ) -> (
        Arc<ApiAdmissionControl>,
        JoinSet<()>,
        carbide_utils::test_support::test_meter::TestMeter,
    ) {
        let mut join_set = JoinSet::new();
        let test_meter = carbide_utils::test_support::test_meter::TestMeter::default();
        let control = ApiAdmissionControl::from_config(
            &ApiAdmissionControlConfig {
                enabled: true,
                max_work_in_flight,
                max_pending,
                max_work_in_flight_per_client: max_work_in_flight,
                max_pending_per_client: max_pending,
                pending_timeout,
                max_execution_time: Duration::from_secs(120),
                client_idle_timeout: Duration::from_secs(60),
                service_limits: Default::default(),
            },
            &test_meter.meter(),
            carbide_instrument::Instrumentation::new(test_meter.meter()),
            shutdown,
            &mut join_set,
        )
        .expect("test admission config is valid")
        .expect("test admission is enabled");
        (control, join_set, test_meter)
    }

    fn test_client(control: &ApiAdmissionControl) -> (ClientKeyRef<'_>, ClientLimits) {
        (
            ClientKeyRef::ServiceId("test-client"),
            control.default_client_limits,
        )
    }

    #[test]
    fn client_keys_distinguish_identity_kinds() {
        assert_ne!(
            ClientKeyRef::ServiceId("same-identifier"),
            ClientKeyRef::MachineId("same-identifier"),
        );
        assert_ne!(ClientKeyRef::ServiceId("default"), ClientKeyRef::Default,);
    }

    fn rejection(reason: RejectionReason, seconds: u64) -> AdmissionRejection {
        AdmissionRejection {
            reason,
            retry: RetryAdvice::for_test(seconds, reason.scope().unwrap_or(RejectionScope::Global)),
        }
    }

    fn rejected_request<'a>(service_id: &'a str, route: &'a str) -> RejectedRequest<'a> {
        RejectedRequest {
            route,
            client_kind: ClientKindLabel::Service,
            client_identifier: service_id,
        }
    }

    #[test]
    fn request_classification_covers_business_and_infrastructure_routes() {
        let cases = [
            (
                ::rpc::service_path!("FindMachines"),
                Some(RequestTransport::Grpc),
            ),
            ("/admin", Some(RequestTransport::Http)),
            ("/admin/machine", Some(RequestTransport::Http)),
            ("/", None),
            ("/firmware/nic/digest/image", None),
            (
                "/grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo",
                None,
            ),
            ("/administrator", None),
            ("/admin/staticity", Some(RequestTransport::Http)),
            ("/unrecognized", None),
        ];

        for (path, expected) in cases {
            assert_eq!(RequestTransport::classify(path), expected, "path: {path}");
        }

        for excluded_path in EXCLUDED_ADMIN_PATHS {
            assert!(
                is_path_or_child(excluded_path, "/admin"),
                "excluded path must be an admin path: {excluded_path}"
            );
            assert_eq!(RequestTransport::classify(excluded_path), None);
            let child_path = format!("{excluded_path}/child");
            assert_eq!(RequestTransport::classify(&child_path), None);
        }
    }

    #[test]
    fn nested_admin_classification_uses_original_uri() {
        let cases = [
            ("/machine", "/admin/machine", Some(RequestTransport::Http)),
            ("/static/app.css", "/admin/static/app.css", None),
        ];

        for (nested_path, original_path, expected) in cases {
            let mut request = Request::builder()
                .uri(nested_path)
                .body(Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(OriginalUri(original_path.parse().unwrap()));
            assert_eq!(
                classify_request(&request),
                expected,
                "original path: {original_path}"
            );
        }
    }

    #[test]
    fn every_forge_grpc_route_is_classified_for_admission() {
        let descriptor = FileDescriptorSet::decode(::rpc::REFLECTION_API_SERVICE_DESCRIPTOR)
            .expect("API service descriptor is valid");
        let mut route_count = 0;

        for file in descriptor.file {
            let package = file.package.unwrap_or_default();
            // The reflection descriptor also contains protocols used by API
            // clients. Only the forge package is mounted by this listener.
            if package != "forge" {
                continue;
            }

            for service in file.service {
                let service_name = service.name.clone().expect("service has a name");
                let qualified_service = if package.is_empty() {
                    service_name
                } else {
                    format!("{package}.{service_name}")
                };

                for method in service.method {
                    let method = method.name.expect("method has a name");
                    let path = format!("/{qualified_service}/{method}");
                    route_count += 1;
                    assert_eq!(
                        RequestTransport::classify(&path),
                        Some(RequestTransport::Grpc),
                        "gRPC route {path} bypasses admission; update the route policy"
                    );
                }
            }
        }

        assert!(route_count > 0, "API descriptor contains no gRPC routes");
    }

    #[test]
    fn overload_responses_match_the_request_transport() {
        let retry = RetryAdvice::for_test(7, RejectionScope::Client);
        let grpc = RequestTransport::Grpc.overloaded_response(retry);
        assert_eq!(grpc.status(), StatusCode::OK);
        assert_eq!(grpc.headers().get("grpc-status").unwrap(), "8");
        assert_eq!(
            grpc.headers().get(GRPC_RETRY_PUSHBACK_HEADER).unwrap(),
            "7000"
        );

        let http = RequestTransport::Http.overloaded_response(retry);
        assert_eq!(http.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(http.headers().get(header::RETRY_AFTER).unwrap(), "7");
    }

    #[tokio::test(start_paused = true)]
    async fn rejection_reason_is_preserved_in_metrics() {
        let _serial = ADMISSION_TEST_SERIAL.lock().await;
        let (control, _join_set, test_meter) =
            controller(1, 1, Duration::from_secs(5), CancellationToken::new());
        let metrics = MetricsCapture::for_registry(test_meter.registry());
        let (client_key, client_limits) = test_client(&control);
        let executing = control
            .engine
            .acquire(client_key, client_limits)
            .await
            .expect("first work is admitted");
        let pending = control.engine.acquire(client_key, client_limits);
        tokio::pin!(pending);
        assert!(poll!(&mut pending).is_pending());

        tokio::time::advance(Duration::from_secs(5)).await;
        let timeout_rejection = pending.await.expect_err("pending work must time out");
        let response = control.rejection_response(
            RequestTransport::Grpc,
            timeout_rejection,
            rejected_request("test-client", ::rpc::service_path!("Test")),
        );
        assert_eq!(response.headers().get("grpc-status").unwrap(), "8");
        drop(executing);

        assert_eq!(
            metrics.counter_delta(
                "carbide_api_admission_rejected_total",
                &[("reason", "queue_timeout"), ("scope", "other")],
            ),
            1.0
        );
        assert_eq!(
            metrics
                .histogram_count_delta("carbide_api_admission_pending_wait_duration_seconds", &[]),
            1
        );
        let cases = [
            (
                RejectionReason::QueueFull(RejectionScope::Global),
                "queue_full",
                "global",
            ),
            (
                RejectionReason::ControllerUnavailable,
                "controller_unavailable",
                "other",
            ),
            (RejectionReason::ShuttingDown, "shutting_down", "other"),
        ];
        for (reason, label, scope) in cases {
            let response = control.rejection_response(
                RequestTransport::Http,
                rejection(reason, 3),
                rejected_request("test-client", "/admin/machine"),
            );
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                metrics.counter_delta(
                    "carbide_api_admission_rejected_total",
                    &[("reason", label), ("scope", scope)],
                ),
                1.0,
                "rejection reason {reason:?} must be preserved"
            );
        }
    }

    #[tokio::test]
    async fn rejection_log_limiter_distinguishes_reason_and_transport() {
        let (control, _join_set, _test_meter) =
            controller(1, 1, Duration::from_secs(1), CancellationToken::new());
        let summary = "API request rejected by admission control";

        assert!(control.rejection_log_limiter.should_log(
            &(
                RejectionReason::QueueFull(RejectionScope::Global),
                RequestTransport::Grpc,
            ),
            summary
        ));
        assert!(!control.rejection_log_limiter.should_log(
            &(
                RejectionReason::QueueFull(RejectionScope::Global),
                RequestTransport::Grpc,
            ),
            summary
        ));
        assert!(control.rejection_log_limiter.should_log(
            &(
                RejectionReason::QueueFull(RejectionScope::Global),
                RequestTransport::Http,
            ),
            summary
        ));
        assert!(control.rejection_log_limiter.should_log(
            &(RejectionReason::QueueTimeout, RequestTransport::Grpc),
            summary
        ));
    }

    #[tokio::test]
    async fn sustained_rejection_reports_the_saturated_service() {
        let _serial = ADMISSION_TEST_SERIAL.lock().await;
        let (control, _join_set, test_meter) =
            controller(1, 1, Duration::from_secs(5), CancellationToken::new());
        let metrics = MetricsCapture::for_registry(test_meter.registry());
        let route = ::rpc::service_path!("GetManagedHostNetworkConfig");
        let queue_full = rejection(RejectionReason::QueueFull(RejectionScope::Client), 1);
        let mut sustained = SustainedRejection::default();
        let mut close_saturated_window = || {
            for _ in 0..100 {
                control.rejection_response(
                    RequestTransport::Grpc,
                    queue_full,
                    rejected_request("machine-a-tron", route),
                );
            }
            // A rejected machine is counted but not named.
            control.rejection_response(
                RequestTransport::Grpc,
                queue_full,
                RejectedRequest {
                    route,
                    client_kind: ClientKindLabel::Machine,
                    client_identifier: "test-machine",
                },
            );
            capture_logs(|| control.close_rejection_window(&mut sustained))
        };

        assert!(close_saturated_window().is_empty());
        assert!(close_saturated_window().is_empty());
        let logs = close_saturated_window();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].level, tracing::Level::ERROR);
        let top_routes = format!("{route}=101");
        for (field, value) in [
            ("event_name", "api_admission_rejection_sustained"),
            ("scope", "client"),
            ("consecutive_window_count", "3"),
            ("rejected_request_count", "101"),
            ("admitted_request_count", "0"),
            ("top_rejected_services", "machine-a-tron=100"),
            ("top_rejected_routes", top_routes.as_str()),
        ] {
            assert_eq!(logs[0].field(field), Some(value), "log field {field}");
        }
        assert_eq!(
            metrics.counter_delta(
                "carbide_api_admission_sustained_rejection_windows_total",
                &[("scope", "client")],
            ),
            1.0
        );
    }

    #[tokio::test]
    async fn sustained_rejection_series_start_at_zero() {
        let (_control, _join_set, test_meter) =
            controller(1, 1, Duration::from_secs(1), CancellationToken::new());
        assert_eq!(
            test_meter.formatted_metrics("carbide_api_admission_sustained_rejection_windows_total"),
            [
                r#"{scope="client"} 0"#,
                r#"{scope="global"} 0"#,
                r#"{scope="other"} 0"#,
            ]
        );
    }

    #[tokio::test]
    async fn grpc_and_admin_routes_share_capacity_and_bypasses_remain_available() {
        let _serial = ADMISSION_TEST_SERIAL.lock().await;
        let (controller, _join_set, _test_meter) =
            controller(1, 1, Duration::from_secs(1), CancellationToken::new());
        let handler_calls = Arc::new(AtomicUsize::new(0));
        let handler_started = Arc::new(Notify::new());
        let release_handler = Arc::new(Notify::new());
        let blocking_handler = {
            let handler_calls = Arc::clone(&handler_calls);
            let handler_started = Arc::clone(&handler_started);
            let release_handler = Arc::clone(&release_handler);
            move || {
                let handler_calls = Arc::clone(&handler_calls);
                let handler_started = Arc::clone(&handler_started);
                let release_handler = Arc::clone(&release_handler);
                async move {
                    handler_calls.fetch_add(1, Ordering::SeqCst);
                    handler_started.notify_one();
                    release_handler.notified().await;
                    "business response"
                }
            }
        };
        let immediate_handler = {
            let handler_calls = Arc::clone(&handler_calls);
            move || {
                let handler_calls = Arc::clone(&handler_calls);
                async move {
                    handler_calls.fetch_add(1, Ordering::SeqCst);
                    "business response"
                }
            }
        };
        let grpc_router = Router::new()
            .route(::rpc::service_path!("Test"), get(immediate_handler))
            .layer(axum::middleware::from_fn_with_state(
                Arc::clone(&controller),
                enforce_grpc,
            ));
        let admin_router = Router::new()
            .route("/business", get(blocking_handler))
            .route("/static/test.css", get(|| async { "static" }))
            .layer(axum::middleware::from_fn_with_state(
                Some(AdminAdmissionControl::new(Arc::clone(&controller))),
                AdminAdmissionControl::middleware,
            ));
        let router = Router::new()
            .merge(grpc_router)
            .nest("/admin", admin_router);

        let executing_router = router.clone();
        let executing = tokio::spawn(async move {
            executing_router
                .oneshot(
                    Request::builder()
                        .uri("/admin/business")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        handler_started.notified().await;
        assert_eq!(handler_calls.load(Ordering::SeqCst), 1);

        let pending_router = router.clone();
        let pending = tokio::spawn(async move {
            pending_router
                .oneshot(
                    Request::builder()
                        .uri(::rpc::service_path!("Test"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        for _ in 0..100 {
            if controller.snapshot().pending == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(controller.snapshot().pending, 1);

        let bypass = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/static/test.css")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bypass.status(), StatusCode::OK);

        let rejected = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/business")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::SERVICE_UNAVAILABLE);
        let http_retry_seconds = rejected
            .headers()
            .get(header::RETRY_AFTER)
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!((1..=30).contains(&http_retry_seconds));
        assert_eq!(handler_calls.load(Ordering::SeqCst), 1);

        let rejected_grpc = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(::rpc::service_path!("Test"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected_grpc.headers().get("grpc-status").unwrap(), "8");
        let grpc_pushback_milliseconds = rejected_grpc
            .headers()
            .get(GRPC_RETRY_PUSHBACK_HEADER)
            .unwrap()
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert_eq!(grpc_pushback_milliseconds % 1_000, 0);
        assert!((1_000..=30_000).contains(&grpc_pushback_milliseconds));
        assert_eq!(handler_calls.load(Ordering::SeqCst), 1);

        release_handler.notify_one();
        let executing = executing.await.unwrap();
        let admitted_grpc = pending.await.unwrap();
        assert_eq!(executing.status(), StatusCode::OK);
        assert_eq!(admitted_grpc.status(), StatusCode::OK);
        assert_eq!(handler_calls.load(Ordering::SeqCst), 2);
        // Capacity is released when handlers return, even while their response
        // bodies remain alive and unconsumed.
        assert_eq!(controller.snapshot().work_in_flight, 0);
    }
    fn controller_with_execution_time(
        max_work_in_flight: usize,
        max_pending: usize,
        pending_timeout: Duration,
        max_execution_time: Duration,
        shutdown: CancellationToken,
    ) -> (
        Arc<ApiAdmissionControl>,
        JoinSet<()>,
        carbide_utils::test_support::test_meter::TestMeter,
    ) {
        let mut join_set = JoinSet::new();
        let test_meter = carbide_utils::test_support::test_meter::TestMeter::default();
        let control = ApiAdmissionControl::from_config(
            &ApiAdmissionControlConfig {
                enabled: true,
                max_work_in_flight,
                max_pending,
                max_work_in_flight_per_client: max_work_in_flight,
                max_pending_per_client: max_pending,
                pending_timeout,
                max_execution_time,
                client_idle_timeout: Duration::from_secs(60),
                service_limits: Default::default(),
            },
            &test_meter.meter(),
            carbide_instrument::Instrumentation::new(test_meter.meter()),
            shutdown,
            &mut join_set,
        )
        .expect("test admission config is valid")
        .expect("test admission is enabled");
        (control, join_set, test_meter)
    }

    /// A gRPC router with a `Stuck` handler that never returns and a `Ready`
    /// handler that returns at once, both behind admission. `stuck_started` is
    /// notified when a `Stuck` handler begins executing.
    fn stuck_and_ready_router(
        control: &Arc<ApiAdmissionControl>,
        stuck_started: Arc<Notify>,
    ) -> Router {
        Router::new()
            .route(
                ::rpc::service_path!("Stuck"),
                get(move || {
                    let stuck_started = Arc::clone(&stuck_started);
                    async move {
                        stuck_started.notify_one();
                        std::future::pending::<&'static str>().await
                    }
                }),
            )
            .route(::rpc::service_path!("Ready"), get(|| async { "ready" }))
            .layer(axum::middleware::from_fn_with_state(
                Arc::clone(control),
                enforce_grpc,
            ))
    }

    /// Builds a gRPC request, authenticated as `service_id` when one is given.
    fn grpc_request(path: &'static str, service_id: Option<&str>) -> Request<Body> {
        let mut request = Request::builder().uri(path).body(Body::empty()).unwrap();
        if let Some(service_id) = service_id {
            request.extensions_mut().insert(AuthContext {
                principals: vec![Principal::SpiffeServiceIdentifier(service_id.to_owned())],
                authorization: None,
            });
        }
        request
    }

    fn grpc_status(response: &Response<Body>) -> Option<&str> {
        response
            .headers()
            .get("grpc-status")
            .map(|status| status.to_str().expect("grpc-status is ASCII"))
    }

    fn in_flight_total(control: &ApiAdmissionControl) -> u64 {
        control
            .in_flight
            .work_in_flight_by_client_kind()
            .values()
            .sum()
    }

    /// Awaits a request that only the execution deadline can end. Paused test
    /// time jumps straight to this guard when nothing else is pending, so a
    /// missing deadline fails here instead of hanging the test.
    async fn deadline_bounded<F: std::future::Future>(request: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(60 * 60), request)
            .await
            .expect("only the execution deadline can end this request")
    }

    /// Waits for the dispatcher to account for released permits and drained
    /// queue entries, which it does asynchronously.
    async fn wait_until_idle(control: &ApiAdmissionControl) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while control.snapshot()
                != (engine::AdmissionSnapshot {
                    work_in_flight: 0,
                    pending: 0,
                })
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("admission becomes idle");
    }

    #[tokio::test(start_paused = true)]
    async fn execution_deadline_releases_slot() {
        let _serial = ADMISSION_TEST_SERIAL.lock().await;
        let (controller, _join_set, test_meter) = controller_with_execution_time(
            1,
            1,
            Duration::from_secs(5),
            Duration::from_secs(1),
            CancellationToken::new(),
        );
        let metrics = MetricsCapture::for_registry(test_meter.registry());
        let router = stuck_and_ready_router(&controller, Arc::new(Notify::new()));

        let timed_out = deadline_bounded(
            router
                .clone()
                .oneshot(grpc_request(::rpc::service_path!("Stuck"), None)),
        )
        .await
        .unwrap();
        assert_eq!(grpc_status(&timed_out), Some("4"));
        assert_eq!(
            metrics.counter_delta(
                "carbide_api_admission_execution_timeouts_total",
                &[("transport", "grpc"), ("client_kind", "default")],
            ),
            1.0
        );
        assert_eq!(in_flight_total(&controller), 0);

        let admitted = router
            .oneshot(grpc_request(::rpc::service_path!("Ready"), None))
            .await
            .unwrap();
        assert_eq!(admitted.status(), StatusCode::OK);
        assert_eq!(grpc_status(&admitted), None);
    }

    #[tokio::test]
    async fn cancelled_request_releases_slot_and_in_flight_entry() {
        let _serial = ADMISSION_TEST_SERIAL.lock().await;
        let (controller, _join_set, _test_meter) = controller_with_execution_time(
            1,
            1,
            Duration::from_secs(5),
            Duration::from_secs(120),
            CancellationToken::new(),
        );
        let stuck_started = Arc::new(Notify::new());
        let router = stuck_and_ready_router(&controller, Arc::clone(&stuck_started));

        let mut request =
            Box::pin(router.oneshot(grpc_request(::rpc::service_path!("Stuck"), None)));
        tokio::select! {
            _ = &mut request => panic!("the stuck handler must not return"),
            () = stuck_started.notified() => {}
        }
        assert_eq!(
            controller
                .in_flight
                .work_in_flight_by_client_kind()
                .get(&ClientKindLabel::Default),
            Some(&1)
        );

        // Hyper drops the request future this way when the client resets the
        // stream, so neither the permit nor the in-flight entry may outlive it.
        drop(request);
        assert_eq!(in_flight_total(&controller), 0);
        assert_eq!(controller.in_flight.oldest_execution_age(), Duration::ZERO);
        wait_until_idle(&controller).await;
    }

    /// The production failure: one client's execution slots held by handlers
    /// that never return, and its queue full of entries whose callers already
    /// timed out. Other clients keep working, and the stuck client recovers
    /// once the execution deadline frees its slot.
    #[tokio::test(start_paused = true)]
    async fn stuck_client_lane_recovers_after_execution_deadline() {
        let _serial = ADMISSION_TEST_SERIAL.lock().await;
        let mut join_set = JoinSet::new();
        let test_meter = carbide_utils::test_support::test_meter::TestMeter::default();
        let controller = ApiAdmissionControl::from_config(
            &ApiAdmissionControlConfig {
                enabled: true,
                max_work_in_flight: 4,
                max_pending: 16,
                max_work_in_flight_per_client: 1,
                max_pending_per_client: 2,
                pending_timeout: Duration::from_secs(5),
                max_execution_time: Duration::from_secs(60),
                client_idle_timeout: Duration::from_secs(600),
                service_limits: Default::default(),
            },
            &test_meter.meter(),
            carbide_instrument::Instrumentation::new(test_meter.meter()),
            CancellationToken::new(),
            &mut join_set,
        )
        .expect("test admission config is valid")
        .expect("test admission is enabled");
        let stuck_started = Arc::new(Notify::new());
        let router = stuck_and_ready_router(&controller, Arc::clone(&stuck_started));

        let stuck = tokio::spawn(router.clone().oneshot(grpc_request(
            ::rpc::service_path!("Stuck"),
            Some("service-a"),
        )));
        stuck_started.notified().await;

        // These queue behind the stuck handler and time out waiting. Their
        // entries stay queued until the dispatcher can dequeue them.
        let queued: Vec<_> = (0..2)
            .map(|_| {
                tokio::spawn(router.clone().oneshot(grpc_request(
                    ::rpc::service_path!("Ready"),
                    Some("service-a"),
                )))
            })
            .collect();
        for waiter in queued {
            let response = waiter.await.unwrap().unwrap();
            assert_eq!(grpc_status(&response), Some("8"));
        }
        let rejected = router
            .clone()
            .oneshot(grpc_request(
                ::rpc::service_path!("Ready"),
                Some("service-a"),
            ))
            .await
            .unwrap();
        assert_eq!(grpc_status(&rejected), Some("8"));

        let other_client = router
            .clone()
            .oneshot(grpc_request(
                ::rpc::service_path!("Ready"),
                Some("service-b"),
            ))
            .await
            .unwrap();
        assert_eq!(other_client.status(), StatusCode::OK);
        assert_eq!(grpc_status(&other_client), None);

        let timed_out = deadline_bounded(stuck).await.unwrap().unwrap();
        assert_eq!(grpc_status(&timed_out), Some("4"));
        wait_until_idle(&controller).await;

        let recovered = router
            .oneshot(grpc_request(
                ::rpc::service_path!("Ready"),
                Some("service-a"),
            ))
            .await
            .unwrap();
        assert_eq!(recovered.status(), StatusCode::OK);
        assert_eq!(grpc_status(&recovered), None);
        assert_eq!(in_flight_total(&controller), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn requests_through_the_middleware_feed_the_rejection_window() {
        let _serial = ADMISSION_TEST_SERIAL.lock().await;
        let (control, _join_set, _test_meter) =
            controller(1, 1, Duration::from_secs(5), CancellationToken::new());
        let stuck_started = Arc::new(Notify::new());
        let router = stuck_and_ready_router(&control, Arc::clone(&stuck_started));

        let _stuck = tokio::spawn(router.clone().oneshot(grpc_request(
            ::rpc::service_path!("Stuck"),
            Some("service-a"),
        )));
        stuck_started.notified().await;
        // Queues behind the stuck handler and times out after 5 s, before the
        // rejection monitor closes the first window at 60 s.
        let rejected = router
            .oneshot(grpc_request(
                ::rpc::service_path!("Ready"),
                Some("service-a"),
            ))
            .await
            .unwrap();
        assert_eq!(grpc_status(&rejected), Some("8"));

        let window = control.rejections.close();
        assert_eq!(
            (
                window.admitted,
                window.rejected,
                window.top_services.to_string()
            ),
            (1, 1, "service-a=1".to_owned())
        );
    }

    #[test]
    fn execution_deadline_uses_a_shorter_grpc_timeout() {
        let max_execution_time = Duration::from_secs(120);
        let limits = ClientLimits::new(1, 1, Duration::from_secs(5), max_execution_time, 1, 1)
            .expect("test limits are valid");
        let cases = [
            (
                "shorter header wins",
                RequestTransport::Grpc,
                Some("1S"),
                Duration::ZERO,
                Duration::from_secs(1),
            ),
            (
                "longer header does not",
                RequestTransport::Grpc,
                Some("10M"),
                Duration::ZERO,
                max_execution_time,
            ),
            (
                "malformed header falls back",
                RequestTransport::Grpc,
                Some("soon"),
                Duration::ZERO,
                max_execution_time,
            ),
            (
                "missing header falls back",
                RequestTransport::Grpc,
                None,
                Duration::ZERO,
                max_execution_time,
            ),
            (
                "HTTP ignores the header",
                RequestTransport::Http,
                Some("1S"),
                Duration::from_secs(2),
                max_execution_time,
            ),
            (
                "time spent pending reduces the header budget",
                RequestTransport::Grpc,
                Some("10S"),
                Duration::from_secs(4),
                Duration::from_secs(6),
            ),
            (
                "pending past the header budget leaves none",
                RequestTransport::Grpc,
                Some("1S"),
                Duration::from_secs(2),
                Duration::ZERO,
            ),
        ];
        for (name, transport, header, pending, expected) in cases {
            let mut request = Request::builder().uri(::rpc::service_path!("Ready"));
            if let Some(header) = header {
                request = request.header("grpc-timeout", header);
            }
            let request = request.body(Body::empty()).unwrap();
            assert_eq!(
                execution_deadline(&request, transport, limits, pending),
                expected,
                "{name}"
            );
        }
    }
}
