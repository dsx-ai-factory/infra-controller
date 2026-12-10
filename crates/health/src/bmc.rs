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

use std::any::{Any, type_name};
use std::error::Error as _;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;
use carbide_instrument::Instrumentation;
use carbide_utils::redfish::{
    format_forwarded_host_parameter, log_redfish_http_error, redact_redfish_response_body,
    redfish_basic_authorization_context,
};
use carbide_uuid::rack::RackId;
use futures::TryStreamExt;
use http::HeaderMap;
use http::header::{self, InvalidHeaderValue};
use nv_redfish::bmc_http::reqwest::{BmcError, Client as ReqwestClient};
use nv_redfish::bmc_http::{
    BmcCredentials as NvBmcCredentials, CacheSettings, HttpBmc, HttpClient,
};
use nv_redfish::core::query::{ExpandQuery, FilterQuery};
use nv_redfish::core::repair::decode;
use nv_redfish::core::upload::{HttpPushUriUpdateRequest, MultipartUpdateRequest, UploadReader};
use nv_redfish::core::{
    Action, Bmc, BoxTryStream, EdmGuid, EntityTypeRef, Expandable, ModificationResponse, ODataETag,
    ODataId, Raw, Repair, RepairError, SessionCreateResponse, StreamEvent,
};
use nv_redfish::schema::sensor::Sensor;
use nv_telemetry_redfish::TransportFault;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, OnceCell, RwLock, Semaphore};
use url::Url;

use crate::HealthError;
use crate::endpoint::{BmcAddr, BmcCredentials, EndpointMetadata};
use crate::metrics::{BmcLatencyMetrics, BmcLatencyObservation};

pub(crate) const CREDENTIAL_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the per-endpoint circuit stays open after the first connect-level
/// failure. Subsequent failed probes double this up to [`CIRCUIT_MAX_BACKOFF`].
const CIRCUIT_INITIAL_BACKOFF: Duration = Duration::from_secs(5);
/// Upper bound on the circuit backoff window.
const CIRCUIT_MAX_BACKOFF: Duration = Duration::from_secs(300);
/// How long a single half-open probe is allowed to run before the circuit lets
/// another caller probe. This only matters if a probe is lost (e.g. its future
/// is cancelled) — it stops the circuit from latching half-open forever. It is
/// deliberately longer than a BMC connect timeout.
const CIRCUIT_PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// First per-BMC authentication cooldown after rejected credentials or an
/// inconclusive recovery. Each failed recovery doubles it up to
/// [`CIRCUIT_MAX_BACKOFF`], so an account that stays rejected costs fewer login
/// attempts than a BMC lockout threshold allows.
const AUTH_CIRCUIT_INITIAL_BACKOFF: Duration = Duration::from_secs(60);

/// How long a credential fetch the provider failed is remembered before another
/// caller may drive the provider again for this endpoint.
///
/// Nothing else damps a provider failure: no request reaches the BMC, so the
/// connection circuit never trips. The value matches
/// [`AUTH_CIRCUIT_INITIAL_BACKOFF`]: a sweep against
/// an endpoint whose credentials cannot be issued costs one provider call, and a
/// provider that recovers is noticed within a couple of collection intervals.
const CREDENTIAL_FETCH_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);

/// Per-endpoint connection circuit breaker state.
///
/// When a BMC stops answering at the network level, every collector sharing the
/// endpoint's [`BmcClient`] would otherwise keep firing requests that each block
/// for a full TCP connect timeout — hundreds of them per sensor sweep — and log
/// a warning apiece. The breaker short-circuits those requests after the first
/// connect-level failure so a dead endpoint costs one failed probe per backoff
/// window instead of a flood. See NVBug 6036327.
#[derive(Debug)]
enum CircuitState {
    /// Requests flow normally.
    Closed,
    /// Requests fast-fail until `until`; `backoff` is the window that was applied.
    Open { until: Instant, backoff: Duration },
    /// A single probe has been let through and is in flight until `deadline`;
    /// other callers fast-fail. `backoff` is the window to escalate from if the
    /// probe fails.
    Probing {
        deadline: Instant,
        backoff: Duration,
    },
}

/// A BMC's connection circuit opened after a connect-level failure.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "bmc_connection_circuit_opened",
    metric_name = "carbide_health_bmc_connection_circuit_opened_total",
    component = "nico-hardware-health",
    log = warn,
    metric = counter,
    message = "BMC connect failure; opening connection circuit to stop request flood",
    describe = "Number of times a BMC connection circuit opened after a connect-level failure."
)]
struct ConnectionCircuitOpened {
    #[context]
    bmc_ip: std::net::IpAddr,
    #[context]
    backoff_seconds: u64,
    #[context]
    error: String,
}

/// A BMC's connection circuit closed because the BMC answered again.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "bmc_connection_circuit_closed",
    metric_name = "carbide_health_bmc_connection_circuit_closed_total",
    component = "nico-hardware-health",
    log = info,
    metric = counter,
    message = "BMC is reachable again; closing connection circuit",
    describe = "Number of times a BMC connection circuit closed because the BMC answered again."
)]
struct ConnectionCircuitClosed {
    #[context]
    bmc_ip: std::net::IpAddr,
}

/// What a batch-oriented collector should do this iteration, derived from the
/// endpoint's circuit state via [`BmcClient::collector_sweep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorSweep {
    /// Both circuits closed — run the full batch as normal.
    Full,
    /// Recovery is due — try a single read instead of the full fan-out.
    Probe,
    /// Circuit open within the backoff window — skip entirely.
    Skip,
}

/// Uses the same closed/open/probing model as reachability, independently of
/// it: a reachable BMC can still reject every authenticated operation.
struct AuthenticationCircuit {
    state: CircuitState,
    epoch: u64,
    /// A public-root probe can supply discovery links, but cannot validate the
    /// credentials. Its next protected read may probe without another cooldown.
    protected_probe_pending: bool,
    /// The provider changed credentials while a probe was in flight, possibly
    /// after it fetched the old ones. Its cooldown ends at once.
    credentials_changed: bool,
}

impl AuthenticationCircuit {
    fn open(&mut self, backoff: Duration) {
        let cooldown = if std::mem::take(&mut self.credentials_changed) {
            Duration::ZERO
        } else {
            backoff
        };
        self.state = CircuitState::Open {
            until: Instant::now() + cooldown,
            backoff,
        };
    }
}

/// Owns refresh and probe together. Dropping a cancelled or rejected probe
/// restores an escalated cooldown, so recovery cannot latch or fan out across
/// collectors. Outcomes that say nothing about the credentials are recorded
/// explicitly and do not escalate.
struct AuthenticationProbe<'a> {
    client: &'a BmcClient,
    epoch: u64,
    /// Cooldown to restore when the probe never tested the credentials.
    previous_backoff: Duration,
}

impl AuthenticationProbe<'_> {
    /// Finish the probe if it still owns the circuit.
    fn finish(&self, finish: impl FnOnce(&mut AuthenticationCircuit, Duration)) {
        let mut circuit = self
            .client
            .authentication
            .lock()
            .expect("auth circuit poisoned");
        let CircuitState::Probing { backoff, .. } = circuit.state else {
            return;
        };
        if circuit.epoch == self.epoch {
            finish(&mut circuit, backoff);
        }
    }

    /// The BMC answered without a 401. Only a protected resource proves the
    /// credentials; a public root leaves that to the next protected read.
    fn succeeded(&self, protected: bool) {
        if !protected {
            self.await_protected_read();
            return;
        }
        self.finish(|circuit, _| {
            tracing::info!(endpoint = ?self.client.addr,
                "BMC accepted credentials; closing authentication circuit");
            circuit.protected_probe_pending = false;
            circuit.credentials_changed = false;
            circuit.state = CircuitState::Closed;
        });
    }

    /// Let the next protected read probe without waiting out the cooldown.
    fn await_protected_read(&self) {
        self.finish(|circuit, backoff| {
            circuit.protected_probe_pending = true;
            circuit.open(backoff);
        });
    }

    /// The probe gave no verdict on the credentials, so restore the cooldown
    /// without escalating it. A public-root handoff the probe used stays spent,
    /// so later protected reads wait out the cooldown.
    fn inconclusive(&self) {
        self.finish(|circuit, _| circuit.open(self.previous_backoff));
    }
}

impl Drop for AuthenticationProbe<'_> {
    fn drop(&mut self) {
        let mut circuit = self
            .client
            .authentication
            .lock()
            .expect("auth circuit poisoned");
        if circuit.epoch != self.epoch {
            return;
        }
        if let CircuitState::Probing { backoff, .. } = circuit.state {
            circuit.open(backoff);
            tracing::info!(endpoint = ?self.client.addr, backoff_seconds = backoff.as_secs(),
                "BMC authentication not recovered; authentication circuit stays open");
        }
    }
}

struct AttemptFailure<'a> {
    error: HealthError,
    generation: u64,
    probe: Option<AuthenticationProbe<'a>>,
    /// The request reached the BMC and got an HTTP-level answer.
    answered: bool,
}

/// The most recent credential fetch the provider failed for this endpoint.
///
/// Both paths that drive the provider retry on every read unless something
/// remembers the failure: a failed initial fetch leaves the init cell empty, and
/// a failed refresh leaves the generation unchanged. Every collector sharing the
/// client then pays a provider call per resource, so one endpoint whose
/// credentials Core refuses to issue turns each sweep into hundreds of failed
/// `GetBmcCredentials` RPCs, each a database lookup and an error span on the
/// Core side. Remembering the failure fast-fails those callers locally and
/// admits one per cooldown to try the provider again.
#[derive(Debug)]
struct CredentialFetchFailure {
    failed_at: Instant,
    /// The provider's error, rendered, so the fast-fail error still says why
    /// credentials are unavailable and not only that a fetch was skipped.
    error: String,
}

/// Whether `cooldown` has elapsed since `since`, admitting the caller that
/// observes it and restarting the window for everyone else.
///
/// Restarting rather than clearing matters under the collectors' concurrent
/// fan-out: clearing would let every caller queued behind the owning lock
/// through at once, turning the single revalidation back into the flood the
/// cooldown exists to prevent. The admitted caller either moves past the record
/// or records a fresh verdict.
fn admit_one_after_cooldown(since: &mut Instant, cooldown: Duration) -> bool {
    if since.elapsed() < cooldown {
        return false;
    }
    *since = Instant::now();
    true
}

pub type BoxFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub trait CredentialProvider: Send + Sync {
    fn fetch_credentials<'a>(
        &'a self,
        endpoint: &'a BmcAddr,
    ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>>;
}

#[derive(Clone)]
pub struct FixedCredentialProvider {
    credentials: BmcCredentials,
}

impl FixedCredentialProvider {
    pub fn new(credentials: BmcCredentials) -> Self {
        Self { credentials }
    }
}

impl CredentialProvider for FixedCredentialProvider {
    fn fetch_credentials<'a>(
        &'a self,
        _endpoint: &'a BmcAddr,
    ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>> {
        let credentials = self.credentials.clone();
        Box::pin(async move { Ok(credentials) })
    }
}

#[derive(Clone, Debug, Default)]
struct BmcIdentity {
    vendor: Option<String>,
    model: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BmcLatencyEndpointLabels {
    pub(crate) machine_id: Option<String>,
    pub(crate) rack_id: Option<String>,
}

impl BmcLatencyEndpointLabels {
    pub(crate) fn new(machine_id: Option<String>, rack_id: Option<String>) -> Self {
        Self {
            machine_id,
            rack_id,
        }
    }
}

#[derive(Clone)]
pub(crate) struct BmcLatencyInstrumentation {
    metrics: Arc<BmcLatencyMetrics>,
    endpoint_labels: BmcLatencyEndpointLabels,
}

impl BmcLatencyInstrumentation {
    pub(crate) fn new(
        metrics: Arc<BmcLatencyMetrics>,
        endpoint_labels: BmcLatencyEndpointLabels,
    ) -> Self {
        Self {
            metrics,
            endpoint_labels,
        }
    }
}

pub(crate) fn bmc_latency_endpoint_labels(
    metadata: Option<&EndpointMetadata>,
    rack_id: Option<&RackId>,
) -> BmcLatencyEndpointLabels {
    let machine_id = match metadata {
        Some(EndpointMetadata::Machine(machine)) => machine.machine_id.map(|id| id.to_string()),
        _ => None,
    };
    BmcLatencyEndpointLabels::new(machine_id, rack_id.map(ToString::to_string))
}

/// Event and optional HTTP-latency destinations shared by an endpoint source.
/// Keep their providers alive until its BMC clients stop.
#[derive(Clone)]
pub struct BmcInstrumentation {
    events: Instrumentation,
    latency: Option<BmcLatencyInstrumentation>,
}

impl BmcInstrumentation {
    /// Records Events through `events` and optionally records HTTP latency.
    pub fn new(events: Instrumentation, latency_metrics: Option<Arc<BmcLatencyMetrics>>) -> Self {
        Self {
            events,
            latency: latency_metrics.map(|metrics| {
                BmcLatencyInstrumentation::new(metrics, BmcLatencyEndpointLabels::new(None, None))
            }),
        }
    }

    pub(crate) fn for_endpoint(&self, labels: BmcLatencyEndpointLabels) -> Self {
        Self {
            events: self.events.clone(),
            latency: self
                .latency
                .as_ref()
                .map(|latency| BmcLatencyInstrumentation::new(latency.metrics.clone(), labels)),
        }
    }
}

pub struct BmcClient {
    instrumentation: Instrumentation,
    inner: HttpBmc<InstrumentedHttpClient>,
    /// Bounds complete operations, releasing stream capacity after handshake.
    request_slots: Semaphore,
    /// Refresh cannot change credentials or their generation while an operation
    /// is using them; a late response therefore cannot condemn newer credentials.
    credential_use: RwLock<()>,
    addr: BmcAddr,
    provider: Arc<dyn CredentialProvider>,
    credential_generation: AtomicU64,
    init: OnceCell<()>,
    refresh_lock: Mutex<()>,

    circuit: StdMutex<CircuitState>,
    /// Lock-free fast-path hint mirroring `circuit`: `false` iff the circuit is
    /// `Closed`. Lets the healthy request path (the overwhelmingly common case)
    /// skip the mutex entirely. It is only ever set to `true` while holding the
    /// `circuit` lock as the state leaves `Closed`, and cleared while holding it
    /// as the state returns to `Closed`, so the invariant "circuit is blocking
    /// ⟹ `circuit_tripped` is `true`" always holds. A stale `false` read just
    /// means a request that was already racing an open-transition proceeds —
    /// harmless, identical to a request already in flight when the circuit trips.
    circuit_tripped: AtomicBool,
    authentication: StdMutex<AuthenticationCircuit>,
    /// Set while the provider's last fetch for this endpoint failed; see
    /// [`CredentialFetchFailure`]. Only touched around a fetch attempt, so the
    /// healthy request path never takes this lock.
    credential_fetch_failure: StdMutex<Option<CredentialFetchFailure>>,
    bmc_identity: Arc<StdMutex<BmcIdentity>>,
    service_root: ArcSwapOption<Raw>,
}

// Preserve source fields while validating the shape used by the Sensor latency series.
struct SensorSourceDocument(Raw);

impl EntityTypeRef for SensorSourceDocument {
    fn odata_id(&self) -> &ODataId {
        self.0.odata_id()
    }

    fn etag(&self) -> Option<&ODataETag> {
        self.0.etag()
    }
}

impl<'de> Deserialize<'de> for SensorSourceDocument {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Raw::deserialize(deserializer)?;

        if Sensor::deserialize(raw.value()).is_ok() {
            return Ok(Self(raw));
        }

        // Track the schema path on failure. The underlying message can contain the rejected value.
        let message = "Redfish response did not match the Sensor schema";

        let diagnostic = match decode::<Sensor>(raw.into_value()) {
            Err(error) if error.path().iter().next().is_some() => {
                format!("{message} at {}", error.path())
            }
            _ => message.to_owned(),
        };

        Err(serde::de::Error::custom(diagnostic))
    }
}

impl BmcClient {
    /// Returns the last successful service-root document for sensor classification.
    pub(crate) fn service_root_snapshot(&self) -> Option<Arc<Raw>> {
        self.service_root.load_full()
    }

    /// Reads a sensor document through the regular request admission and HTTP metrics.
    pub(crate) async fn get_sensor_document(
        &self,
        id: &ODataId,
    ) -> Result<serde_json::Value, HealthError> {
        let document = self.get::<SensorSourceDocument>(id).await?;

        Ok(Arc::try_unwrap(document).map_or_else(
            |shared| shared.0.value().clone(),
            |owned| owned.0.into_value(),
        ))
    }

    pub(crate) fn new(
        reqwest: ReqwestClient,
        addr: BmcAddr,
        provider: Arc<dyn CredentialProvider>,
        proxy_url: Option<Url>,
        cache_size: usize,
        request_concurrency: NonZeroUsize,
        instrumentation: BmcInstrumentation,
    ) -> Result<Self, HealthError> {
        let server_address = bmc_server_address(&addr);
        let url_scheme = bmc_url_scheme(&addr).to_string();
        let bmc_url = bmc_url(&addr, proxy_url.as_ref())?;
        let headers = bmc_headers(&addr, proxy_url.as_ref())?;
        let bmc_identity = Arc::new(StdMutex::new(BmcIdentity::default()));
        let http_client = InstrumentedHttpClient::new(
            reqwest,
            instrumentation.latency,
            server_address,
            url_scheme,
            Arc::clone(&bmc_identity),
        );

        // Currently nv-redfish BMC requires credentials, so this placeholder is used;
        // they will be replaced as soon as we call ensure_credentials.
        let placeholder =
            nv_redfish::bmc_http::BmcCredentials::username_password(String::new(), None::<String>);
        let inner = HttpBmc::with_custom_headers(
            http_client,
            bmc_url,
            placeholder,
            CacheSettings::with_capacity(cache_size),
            headers,
        );

        Ok(Self {
            instrumentation: instrumentation.events,
            inner,
            request_slots: Semaphore::new(request_concurrency.get().min(Semaphore::MAX_PERMITS)),
            credential_use: RwLock::new(()),
            addr,
            provider,
            credential_generation: AtomicU64::new(0),
            init: OnceCell::new(),
            refresh_lock: Mutex::new(()),
            circuit: StdMutex::new(CircuitState::Closed),
            circuit_tripped: AtomicBool::new(false),
            authentication: StdMutex::new(AuthenticationCircuit {
                state: CircuitState::Closed,
                epoch: 0,
                protected_probe_pending: false,
                credentials_changed: false,
            }),
            credential_fetch_failure: StdMutex::new(None),
            bmc_identity,
            service_root: ArcSwapOption::empty(),
        })
    }

    fn note_bmc_identity_from<T: 'static>(&self, value: &T) {
        if let Some(root) =
            (value as &dyn Any).downcast_ref::<nv_redfish::schema::service_root::ServiceRoot>()
        {
            self.note_bmc_identity(
                root.vendor.as_ref().and_then(Option::as_deref),
                root.product.as_ref().and_then(Option::as_deref),
            );
        }
    }

    fn note_bmc_identity(&self, vendor: Option<&str>, model: Option<&str>) {
        let vendor = vendor.and_then(normalize_identity_value);
        let model = model.and_then(normalize_identity_value);
        if vendor.is_none() && model.is_none() {
            return;
        }

        let mut identity = self
            .bmc_identity
            .lock()
            .expect("BMC identity mutex poisoned");
        if let Some(vendor) = vendor {
            identity.vendor = Some(vendor);
        }
        if let Some(model) = model {
            identity.model = Some(model);
        }
    }

    fn finish<T>(
        &self,
        operation: &'static str,
        result: Result<T, HealthError>,
    ) -> Result<T, HealthError> {
        if let Err(error) = &result
            && let Some(error) = bmc_source_error(error)
        {
            log_bmc_error(operation, error);
        }
        result
    }

    fn finish_repaired<T>(
        &self,
        operation: &'static str,
        result: Result<T, RepairError<HealthError>>,
    ) -> Result<T, RepairError<HealthError>> {
        if let Err(RepairError::Transport(error)) = &result
            && let Some(error) = bmc_source_error(error)
        {
            log_bmc_error(operation, error);
        }
        result
    }

    pub async fn ensure_credentials(&self) -> Result<(), HealthError> {
        self.init
            .get_or_try_init(|| async {
                // The cell runs one initializer at a time, so a fan-out that
                // arrives while the provider is failing queues here, and each
                // queued caller then observes the recorded failure instead of
                // driving the provider again.
                let credentials = self.fetch_credentials().await.map_err(|error| {
                    HealthError::GenericError(format!(
                        "failed to fetch initial BMC credentials: {error}"
                    ))
                })?;
                self.inner.set_credentials(credentials.into());
                self.credential_generation.fetch_add(1, Ordering::AcqRel);
                Ok::<_, HealthError>(())
            })
            .await?;
        Ok(())
    }

    pub fn credential_provider(&self) -> Arc<dyn CredentialProvider> {
        self.provider.clone()
    }

    async fn refresh_credentials(
        &self,
        error: &HealthError,
        observed_generation: Option<u64>,
    ) -> Result<(), HealthError> {
        let _guard = self.refresh_lock.lock().await;
        if observed_generation.is_some_and(|generation| {
            generation != self.credential_generation.load(Ordering::Acquire)
        }) {
            return Ok(());
        }

        // Debug, not warn: the caller replays the request after this, so a first
        // auth failure is an expected consequence of credential rotation and is
        // recovered from silently. Only a retry that fails *after* the refresh
        // warrants operator attention.
        tracing::debug!(
            error = ?error,
            endpoint = ?self.addr,
            "Authentication failed, refreshing BMC credentials"
        );

        let credentials = self.fetch_credentials().await.map_err(|refresh_error| {
            HealthError::GenericError(format!(
                "failed to refresh BMC credentials after auth error {error}: {refresh_error}"
            ))
        })?;
        // A writer queued on this fair lock also holds back new operations, so
        // an operation that never finishes must not stall the client.
        let _credentials =
            tokio::time::timeout(CREDENTIAL_REFRESH_TIMEOUT, self.credential_use.write())
                .await
                .map_err(|_elapsed| {
                    HealthError::GenericError(format!(
                        "timed out after {}s waiting for in-flight BMC operations to install refreshed credentials",
                        CREDENTIAL_REFRESH_TIMEOUT.as_secs(),
                    ))
                })?;
        self.inner.set_credentials(credentials.into());
        self.credential_generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Drive the provider for this endpoint, bounded by
    /// [`CREDENTIAL_REFRESH_TIMEOUT`] and damped by the fetch-failure cooldown.
    ///
    /// Callers hold whichever lock serialises their path, the init cell or
    /// `refresh_lock`, so the cooldown check and the fetch it admits cannot
    /// interleave with another caller's fetch through this client.
    async fn fetch_credentials(&self) -> Result<BmcCredentials, HealthError> {
        self.check_credential_fetch_cooldown()?;
        let result = match tokio::time::timeout(
            CREDENTIAL_REFRESH_TIMEOUT,
            self.provider.fetch_credentials(&self.addr),
        )
        .await
        {
            Ok(result) => result,
            Err(_elapsed) => Err(HealthError::GenericError(format!(
                "timed out after {}s fetching BMC credentials",
                CREDENTIAL_REFRESH_TIMEOUT.as_secs(),
            ))),
        };
        // A success clears the record rather than leaving the restarted window
        // behind: the admitted retry can be followed at once by a 401 on the
        // credentials it just fetched, and that refresh has to be allowed to run.
        *self
            .credential_fetch_failure
            .lock()
            .expect("credential fetch failure mutex poisoned") =
            result.as_ref().err().map(|error| CredentialFetchFailure {
                failed_at: Instant::now(),
                error: error.to_string(),
            });
        result
    }

    /// Fail fast while the provider's last failure for this endpoint is inside
    /// the cooldown. Once it elapses, exactly one caller is admitted to retry.
    fn check_credential_fetch_cooldown(&self) -> Result<(), HealthError> {
        let mut failure = self
            .credential_fetch_failure
            .lock()
            .expect("credential fetch failure mutex poisoned");
        let Some(failure) = failure.as_mut() else {
            return Ok(());
        };
        let elapsed = failure.failed_at.elapsed();
        if admit_one_after_cooldown(&mut failure.failed_at, CREDENTIAL_FETCH_FAILURE_COOLDOWN) {
            return Ok(());
        }
        Err(HealthError::GenericError(format!(
            "BMC credential fetch skipped: the provider failed {}s ago and is retried after {}s: {}",
            elapsed.as_secs(),
            CREDENTIAL_FETCH_FAILURE_COOLDOWN.as_secs(),
            failure.error,
        )))
    }

    /// After the first 401, one caller owns credential refresh and a read-only
    /// retry. Other reads, writes and SSE handshakes fail locally until a
    /// protected probe is answered after authentication: a success, a 403, a
    /// 404 or a body that does not decode. A 403 remains a resource-specific
    /// failure.
    async fn read_with_auth_retry<T, Op, Fut>(
        &self,
        protected: bool,
        op: Op,
    ) -> Result<T, HealthError>
    where
        Op: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, HealthError>>,
    {
        self.ensure_credentials().await?;
        if let Some(probe) = self.authentication_probe(protected)? {
            return self
                .recover_read(protected, op, probe, None, self.authentication_error())
                .await;
        }
        match self.attempt(&op, None).await {
            Ok(value) => Ok(value),
            Err(AttemptFailure {
                error,
                generation,
                probe,
                ..
            }) => {
                if let Some(probe) = probe {
                    return self
                        .recover_read(protected, op, probe, Some(generation), error)
                        .await;
                }
                if !is_auth_error(&error) {
                    return Err(error);
                }
                // Preserve one refresh on 403 for account rotation. It does not
                // open an endpoint-wide authentication circuit.
                self.check_authentication(None)?;
                if let Err(refresh_error) = self.refresh_credentials(&error, Some(generation)).await
                {
                    tracing::warn!(error = ?refresh_error, endpoint = ?self.addr,
                        "Failed to refresh BMC credentials after authentication error");
                    return Err(error);
                }
                self.attempt(&op, None)
                    .await
                    .map_err(|failure| failure.error)
            }
        }
    }

    async fn recover_read<T, Op, Fut>(
        &self,
        protected: bool,
        op: Op,
        probe: AuthenticationProbe<'_>,
        generation: Option<u64>,
        original_error: HealthError,
    ) -> Result<T, HealthError>
    where
        Op: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, HealthError>>,
    {
        if let Err(error) = self.refresh_credentials(&original_error, generation).await {
            tracing::warn!(error = ?error, endpoint = ?self.addr, "BMC authentication recovery failed");
            probe.inconclusive();
            return Err(original_error);
        }
        match self.attempt(op, Some(&probe)).await {
            Ok(value) => {
                probe.succeeded(protected);
                Ok(value)
            }
            Err(failure) => {
                // Only another 401 is a verdict on the credentials. Dropping the
                // probe then escalates the cooldown.
                if is_credential_rejection(&failure.error) {
                    tracing::warn!(error = ?failure.error, endpoint = ?self.addr,
                        "BMC rejected refreshed credentials");
                } else if failure.answered && !is_unauthenticated_refusal(&failure.error) {
                    probe.succeeded(protected);
                } else {
                    probe.inconclusive();
                }
                Err(failure.error)
            }
        }
    }

    fn authentication_probe(
        &self,
        protected: bool,
    ) -> Result<Option<AuthenticationProbe<'_>>, HealthError> {
        // A probe the connection circuit would refuse cannot test credentials;
        // leave the authentication cooldown untouched until the BMC is reachable.
        let unreachable = self.connection_sweep() == CollectorSweep::Skip;
        let mut circuit = self.authentication.lock().expect("auth circuit poisoned");
        match circuit.state {
            CircuitState::Closed => Ok(None),
            CircuitState::Open { .. } if unreachable => Err(self.circuit_open_error()),
            CircuitState::Open { until, .. }
                if Instant::now() >= until || (protected && circuit.protected_probe_pending) =>
            {
                Ok(Some(self.start_authentication_probe(&mut circuit)))
            }
            _ => Err(self.authentication_error()),
        }
    }

    fn start_authentication_probe<'a>(
        &'a self,
        circuit: &mut AuthenticationCircuit,
    ) -> AuthenticationProbe<'a> {
        // `backoff` is the cooldown applied if this probe fails. A protected read
        // that follows a public-root success continues the same attempt, so it
        // does not escalate.
        let previous_backoff = match circuit.state {
            CircuitState::Open { backoff, .. } => backoff,
            CircuitState::Closed | CircuitState::Probing { .. } => AUTH_CIRCUIT_INITIAL_BACKOFF,
        };
        let previous_protected_probe_pending = circuit.protected_probe_pending;
        let backoff = match circuit.state {
            CircuitState::Open { .. } if !previous_protected_probe_pending => {
                (previous_backoff * 2).min(CIRCUIT_MAX_BACKOFF)
            }
            _ => previous_backoff,
        };
        circuit.epoch += 1;
        circuit.protected_probe_pending = false;
        // Unlike connection probes, an authentication probe has a Drop owner.
        // Its lease cannot expire while refresh or the request is still active.
        circuit.state = CircuitState::Probing {
            deadline: Instant::now() + CIRCUIT_PROBE_TIMEOUT,
            backoff,
        };
        AuthenticationProbe {
            client: self,
            epoch: circuit.epoch,
            previous_backoff,
        }
    }

    fn check_authentication(
        &self,
        probe: Option<&AuthenticationProbe<'_>>,
    ) -> Result<(), HealthError> {
        let circuit = self.authentication.lock().expect("auth circuit poisoned");
        if matches!(circuit.state, CircuitState::Closed)
            || probe.is_some_and(|probe| probe.epoch == circuit.epoch)
        {
            Ok(())
        } else {
            Err(self.authentication_error())
        }
    }

    /// The provider now issues different credentials. End any authentication
    /// cooldown so the next read tests them, or the one an in-flight probe is
    /// about to restore. Escalation is kept in case they are rejected too.
    pub(crate) fn credentials_changed(&self) {
        let mut circuit = self.authentication.lock().expect("auth circuit poisoned");
        match circuit.state {
            CircuitState::Closed => {}
            CircuitState::Open { backoff, .. } => {
                circuit.credentials_changed = true;
                circuit.open(backoff);
            }
            CircuitState::Probing { .. } => circuit.credentials_changed = true,
        }
    }

    fn authentication_error(&self) -> HealthError {
        HealthError::GenericError(format!(
            "BMC {} authentication circuit is open; request skipped during recovery or cooldown",
            self.addr.ip
        ))
    }

    /// Recheck admission after capacity becomes available. A rejection is
    /// published before releasing capacity, blocking callers already queued.
    async fn attempt<T, Op, Fut>(
        &self,
        op: Op,
        probe: Option<&AuthenticationProbe<'_>>,
    ) -> Result<T, AttemptFailure<'_>>
    where
        Op: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, HealthError>>,
    {
        let _slot = self
            .request_slots
            .acquire()
            .await
            .expect("request semaphore is never closed");
        let _credentials = self.credential_use.read().await;
        let generation = self.credential_generation.load(Ordering::Acquire);
        if let Err(error) = self
            .check_authentication(probe)
            .and_then(|()| self.check_circuit())
        {
            return Err(AttemptFailure {
                error,
                generation,
                probe: None,
                answered: false,
            });
        }
        let result = op().await;
        let answered = !result.as_ref().is_err_and(is_connection_error);
        if let Err(error) = &result
            && !answered
        {
            self.trip_circuit(error);
        } else {
            self.note_reachable();
        }
        result.map_err(|error| {
            let mut circuit = self.authentication.lock().expect("auth circuit poisoned");
            let recovery = if is_credential_rejection(&error)
                && generation == self.credential_generation.load(Ordering::Acquire)
                && matches!(circuit.state, CircuitState::Closed)
            {
                Some(self.start_authentication_probe(&mut circuit))
            } else {
                None
            };
            AttemptFailure {
                error,
                generation,
                probe: recovery,
                answered,
            }
        })
    }

    /// [`Self::read_with_auth_retry`] for a repaired read, which fails with a
    /// [`RepairError`] rather than a [`HealthError`].
    ///
    /// A document that does not deserialize is not an authentication failure,
    /// so it passes through the retry as a BMC error and is handed back as the
    /// [`RepairError::Decode`] it was.
    async fn read_repaired_with_auth_retry<T, E, Op, Fut>(
        &self,
        protected: bool,
        op: Op,
    ) -> Result<T, RepairError<HealthError>>
    where
        HealthError: From<E>,
        Op: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, RepairError<E>>>,
    {
        let decode_error = StdMutex::new(None);
        let result = self
            .read_with_auth_retry(protected, || async {
                match op().await {
                    Ok(value) => Ok(value),
                    Err(RepairError::Transport(error)) => Err(HealthError::from(error)),
                    Err(RepairError::Decode(error)) => {
                        let message = error.to_string();
                        *decode_error.lock().expect("decode error mutex poisoned") = Some(error);
                        Err(HealthError::BmcError(message.into()))
                    }
                }
            })
            .await;
        result.map_err(|error| {
            match decode_error
                .into_inner()
                .expect("decode error mutex poisoned")
            {
                Some(decode) => RepairError::Decode(decode),
                None => RepairError::Transport(error),
            }
        })
    }

    /// Writes share admission and rejection handling, but never replay. A 401
    /// still refreshes credentials, so the next protected read can test them
    /// without waiting out the cooldown.
    async fn guarded<T>(
        &self,
        op: impl std::future::Future<Output = Result<T, HealthError>>,
    ) -> Result<T, HealthError> {
        let failure = match self.attempt(|| op, None).await {
            Ok(value) => return Ok(value),
            Err(failure) => failure,
        };
        if let Some(probe) = failure.probe {
            match self
                .refresh_credentials(&failure.error, Some(failure.generation))
                .await
            {
                Ok(()) => probe.await_protected_read(),
                Err(error) => tracing::warn!(error = ?error, endpoint = ?self.addr,
                    "Failed to refresh BMC credentials after a rejected write"),
            }
        }
        Err(failure.error)
    }

    /// Gate an attempt against the circuit. Returns the fast-fail error while the
    /// circuit is open, and otherwise lets the caller proceed — promoting an
    /// expired `Open` (or a lost `Probing`) circuit to a fresh half-open probe.
    fn check_circuit(&self) -> Result<(), HealthError> {
        // Fast path: a healthy (closed) circuit never touches the mutex.
        if !self.circuit_tripped.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut state = self.circuit.lock().expect("circuit mutex poisoned");
        match *state {
            CircuitState::Closed => Ok(()),
            CircuitState::Open { until, backoff } => {
                if Instant::now() >= until {
                    *state = CircuitState::Probing {
                        deadline: Instant::now() + CIRCUIT_PROBE_TIMEOUT,
                        backoff,
                    };
                    Ok(())
                } else {
                    Err(self.circuit_open_error())
                }
            }
            CircuitState::Probing { deadline, backoff } => {
                // A probe is already in flight; everyone else waits. If the probe
                // was lost (deadline passed without a result), let a new one run.
                if Instant::now() >= deadline {
                    *state = CircuitState::Probing {
                        deadline: Instant::now() + CIRCUIT_PROBE_TIMEOUT,
                        backoff,
                    };
                    Ok(())
                } else {
                    Err(self.circuit_open_error())
                }
            }
        }
    }

    /// Record that the BMC answered, closing the circuit if it was open.
    fn note_reachable(&self) {
        // Fast path: already closed — nothing to do, no lock.
        if !self.circuit_tripped.load(Ordering::Acquire) {
            return;
        }
        let mut state = self.circuit.lock().expect("circuit mutex poisoned");
        if !matches!(*state, CircuitState::Closed) {
            self.instrumentation.emit(ConnectionCircuitClosed {
                bmc_ip: self.addr.ip,
            });
            *state = CircuitState::Closed;
        }
        // Clear the hint while still holding the lock so it can never lag the
        // state into a `Closed`-but-`tripped` window that the fast path would
        // wrongly treat as blocking.
        self.circuit_tripped.store(false, Ordering::Release);
    }

    /// Open (or escalate) the circuit after a connect-level failure.
    fn trip_circuit(&self, error: &HealthError) {
        let mut state = self.circuit.lock().expect("circuit mutex poisoned");
        match *state {
            CircuitState::Closed => {
                *state = CircuitState::Open {
                    until: Instant::now() + CIRCUIT_INITIAL_BACKOFF,
                    backoff: CIRCUIT_INITIAL_BACKOFF,
                };
                self.instrumentation.emit(ConnectionCircuitOpened {
                    bmc_ip: self.addr.ip,
                    backoff_seconds: CIRCUIT_INITIAL_BACKOFF.as_secs(),
                    error: error.to_string(),
                });
            }
            CircuitState::Probing { backoff, .. } => {
                // The half-open probe failed: keep the circuit open and back off
                // further before the next probe.
                let next = (backoff * 2).min(CIRCUIT_MAX_BACKOFF);
                *state = CircuitState::Open {
                    until: Instant::now() + next,
                    backoff: next,
                };
                tracing::debug!(
                    endpoint = ?self.addr,
                    backoff_seconds = next.as_secs(),
                    "BMC still unreachable; extending connection circuit backoff"
                );
            }
            // Already open: this is a request that was in flight before the
            // circuit opened. Leave the existing window untouched.
            CircuitState::Open { .. } => {}
        }
        // Every branch above leaves the circuit non-`Closed`; publish the hint
        // while still holding the lock so the fast path observes it.
        self.circuit_tripped.store(true, Ordering::Release);
    }

    /// Choose a full batch, a single recovery read, or no work based on both
    /// connection and authentication state. Either circuit can veto the sweep,
    /// so an authentication probe is not offered while the BMC is unreachable.
    /// During authentication cooldown or an active recovery, skip the batch to
    /// avoid a warning for each resource.
    pub fn collector_sweep(&self) -> CollectorSweep {
        let authentication = {
            let circuit = self.authentication.lock().expect("auth circuit poisoned");
            match circuit.state {
                CircuitState::Closed => CollectorSweep::Full,
                CircuitState::Open { until, .. }
                    if Instant::now() >= until || circuit.protected_probe_pending =>
                {
                    CollectorSweep::Probe
                }
                _ => CollectorSweep::Skip,
            }
        };
        match (authentication, self.connection_sweep()) {
            (CollectorSweep::Skip, _) | (_, CollectorSweep::Skip) => CollectorSweep::Skip,
            (CollectorSweep::Probe, _) | (_, CollectorSweep::Probe) => CollectorSweep::Probe,
            (CollectorSweep::Full, CollectorSweep::Full) => CollectorSweep::Full,
        }
    }

    /// The connection circuit's sweep decision, without claiming its probe.
    fn connection_sweep(&self) -> CollectorSweep {
        // Fast path: a closed circuit runs normally and never takes the lock.
        if !self.circuit_tripped.load(Ordering::Acquire) {
            return CollectorSweep::Full;
        }
        let state = self.circuit.lock().expect("circuit mutex poisoned");
        match *state {
            CircuitState::Closed => CollectorSweep::Full,
            CircuitState::Open { until, .. } => {
                if Instant::now() < until {
                    CollectorSweep::Skip
                } else {
                    CollectorSweep::Probe
                }
            }
            CircuitState::Probing { deadline, .. } => {
                if Instant::now() < deadline {
                    CollectorSweep::Skip
                } else {
                    CollectorSweep::Probe
                }
            }
        }
    }

    fn circuit_open_error(&self) -> HealthError {
        HealthError::BmcCircuitOpen(self.addr.ip)
    }

    /// Seed the circuit state and its fast-path hint coherently. Tests use this
    /// instead of writing the mutex directly so the `circuit_tripped` invariant
    /// is never violated.
    #[cfg(test)]
    fn set_circuit_for_test(&self, state: CircuitState) {
        let tripped = !matches!(state, CircuitState::Closed);
        *self.circuit.lock().expect("circuit mutex poisoned") = state;
        self.circuit_tripped.store(tripped, Ordering::Release);
    }

    /// Put the client in authentication cooldown, as after rejected credentials.
    #[cfg(test)]
    pub(crate) fn reject_credentials_for_test(&self) {
        self.authentication
            .lock()
            .expect("auth circuit poisoned")
            .state = CircuitState::Open {
            until: Instant::now() + AUTH_CIRCUIT_INITIAL_BACKOFF,
            backoff: AUTH_CIRCUIT_INITIAL_BACKOFF,
        };
    }

    /// Backdate the fetch-failure record without sleeping in tests.
    #[cfg(test)]
    fn set_credential_fetch_failure_for_test(&self, record: Option<CredentialFetchFailure>) {
        *self
            .credential_fetch_failure
            .lock()
            .expect("credential fetch failure mutex poisoned") = record;
    }
}

#[derive(Clone)]
struct InstrumentedHttpClient {
    inner: ReqwestClient,
    bmc_latency_instrumentation: Option<BmcLatencyInstrumentation>,
    server_address: String,
    url_scheme: String,
    bmc_identity: Arc<StdMutex<BmcIdentity>>,
}

impl InstrumentedHttpClient {
    fn new(
        inner: ReqwestClient,
        bmc_latency_instrumentation: Option<BmcLatencyInstrumentation>,
        server_address: String,
        url_scheme: String,
        bmc_identity: Arc<StdMutex<BmcIdentity>>,
    ) -> Self {
        Self {
            inner,
            bmc_latency_instrumentation,
            server_address,
            url_scheme,
            bmc_identity,
        }
    }

    fn observe(
        &self,
        method: &str,
        url: &Url,
        status_code: &str,
        entity_type: &str,
        duration: Duration,
    ) {
        let Some(instrumentation) = &self.bmc_latency_instrumentation else {
            return;
        };

        let identity = self
            .bmc_identity
            .lock()
            .expect("BMC identity mutex poisoned")
            .clone();
        let endpoint_labels = &instrumentation.endpoint_labels;
        instrumentation.metrics.observe(BmcLatencyObservation {
            status_code,
            method,
            path: url.path(),
            server_address: &self.server_address,
            url_scheme: &self.url_scheme,
            bmc_vendor: identity.vendor.as_deref(),
            bmc_model: identity.model.as_deref(),
            entity_type,
            machine_id: endpoint_labels.machine_id.as_deref(),
            rack_id: endpoint_labels.rack_id.as_deref(),
            duration,
        });
    }

    fn observe_result<T>(
        &self,
        method: &str,
        url: &Url,
        result: &Result<T, BmcError>,
        success_status_code: &str,
        duration: Duration,
    ) {
        let status_code = result_status_code(result, success_status_code);
        self.observe(method, url, &status_code, entity_type_name::<T>(), duration);
    }

    fn observe_modification_result<T>(
        &self,
        method: &str,
        url: &Url,
        result: &Result<ModificationResponse<T>, BmcError>,
        entity_status_code: &str,
        duration: Duration,
    ) {
        let status_code = modification_result_status_code(result, entity_status_code);
        self.observe(method, url, &status_code, entity_type_name::<T>(), duration);
    }
}

/// Redacts an HTTP error with the credentials used by this exact request.
///
/// `HttpBmc` snapshots credentials before sending a request, while the health
/// client may refresh its shared credentials concurrently. Sanitizing at this
/// boundary avoids consulting a newer credential after an older request has
/// completed.
fn redact_request_credential<T>(
    result: Result<T, BmcError>,
    credentials: &NvBmcCredentials,
) -> Result<T, BmcError> {
    // Retain every directly reusable Basic representation generated inside
    // nv-redfish; tokens are already sent verbatim.
    let sensitive_values = match credentials {
        NvBmcCredentials::UsernamePassword { username, password } => {
            let (_, sensitive_values) =
                redfish_basic_authorization_context(username, password.as_deref());
            sensitive_values
        }
        NvBmcCredentials::Token { token } if !token.is_empty() => {
            vec![token.clone()]
        }
        NvBmcCredentials::Token { .. } | NvBmcCredentials::Anonymous => Vec::new(),
    };

    if sensitive_values.is_empty() {
        return result;
    }

    // Sanitize only response-bearing failures; transport errors contain no BMC body.
    result.map_err(|error| match error {
        BmcError::InvalidResponse { url, status, text } => BmcError::InvalidResponse {
            url,
            status,
            text: redact_redfish_response_body(&text, sensitive_values.iter().map(String::as_str)),
        },
        error => error,
    })
}

/// Redacts values carried in a session-creation body from an HTTP error.
///
/// Session creation is the one `HttpClient` operation that sends credentials
/// in its JSON body instead of receiving a `BmcCredentials` argument. Treat
/// every non-empty string in that small credential document as sensitive so a
/// BMC cannot echo a username, password, or token into a returned or logged
/// error.
fn redact_session_request_values<T, B>(result: Result<T, BmcError>, body: &B) -> Result<T, BmcError>
where
    B: Serialize,
{
    let (url, status, text) = match result {
        Err(BmcError::InvalidResponse { url, status, text }) => (url, status, text),
        result => return result,
    };
    let Ok(body) = serde_json::to_value(body) else {
        return Err(BmcError::InvalidResponse { url, status, text });
    };
    let mut sensitive_values = Vec::new();
    collect_nonempty_json_strings(&body, &mut sensitive_values);
    sensitive_values.sort_unstable();
    sensitive_values.dedup();

    if sensitive_values.is_empty() {
        return Err(BmcError::InvalidResponse { url, status, text });
    }

    Err(BmcError::InvalidResponse {
        url,
        status,
        text: redact_redfish_response_body(&text, sensitive_values.iter().copied()),
    })
}

fn collect_nonempty_json_strings<'a>(value: &'a serde_json::Value, strings: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(value) if !value.is_empty() => strings.push(value),
        serde_json::Value::Array(values) => {
            for value in values {
                collect_nonempty_json_strings(value, strings);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                collect_nonempty_json_strings(value, strings);
            }
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

enum ChassisRead {
    Collection,
    Member,
}

impl ChassisRead {
    fn from_path(path: &str) -> Option<Self> {
        match path
            .trim_end_matches('/')
            .strip_prefix("/redfish/v1/Chassis")?
        {
            "" => Some(Self::Collection),
            member if member.strip_prefix('/').is_some_and(|id| !id.contains('/')) => {
                Some(Self::Member)
            }
            _ => None,
        }
    }
}

struct ChassisUuidRepair<'a, R> {
    upstream: &'a R,
    read: Option<ChassisRead>,
    request_path: &'a str,
    bmc_address: &'a str,
}

impl<R> ChassisUuidRepair<'_, R> {
    fn repair_member(&self, document: &mut Value) {
        let Some(uuid) = document.get_mut("UUID") else {
            return;
        };
        if uuid
            .as_str()
            .is_some_and(|uuid| EdmGuid::parse_str(uuid).is_err())
        {
            *uuid = Value::Null;
            let resource_uri = document
                .get("@odata.id")
                .and_then(Value::as_str)
                .unwrap_or(self.request_path);
            tracing::warn!(
                bmc_address = self.bmc_address,
                resource_uri,
                field = "UUID",
                "Ignoring malformed optional chassis UUID"
            );
        }
    }
}

impl<R: Repair> Repair for ChassisUuidRepair<'_, R> {
    fn repair(&self, document: &mut Value) {
        self.upstream.repair(document);
        match self.read {
            Some(ChassisRead::Member) => self.repair_member(document),
            Some(ChassisRead::Collection) => {
                if let Some(members) = document.get_mut("Members").and_then(Value::as_array_mut) {
                    for member in members {
                        self.repair_member(member);
                    }
                }
            }
            None => {}
        }
    }
}

impl HttpClient for InstrumentedHttpClient {
    type Error = BmcError;

    async fn get<T>(
        &self,
        url: Url,
        credentials: &nv_redfish::bmc_http::BmcCredentials,
        etag: Option<ODataETag>,
        custom_headers: &HeaderMap,
        repair: &impl Repair,
    ) -> Result<T, Self::Error>
    where
        T: DeserializeOwned + Send + Sync,
    {
        let request_url = url.clone();
        // Apply the same repair on direct and expanded Chassis reads before the
        // transport decodes and caches them. Other GETs use the SDK repair alone.
        let repair = ChassisUuidRepair {
            upstream: repair,
            read: ChassisRead::from_path(request_url.path()),
            request_path: request_url.path(),
            bmc_address: &self.server_address,
        };
        // Measure only the transport future and stop as soon as it resolves.
        let started = Instant::now();
        let result = self
            .inner
            .get::<T>(url, credentials, etag, custom_headers, &repair)
            .await;
        let external_duration = started.elapsed();

        // Sanitize and classify locally without charging that work to BMC latency.
        let result = redact_request_credential(result, credentials);
        self.observe_result("GET", &request_url, &result, "200", external_duration);
        result
    }

    async fn poll<T>(
        &self,
        url: Url,
        credentials: &NvBmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        T: DeserializeOwned + Send + Sync,
    {
        let request_url = url.clone();

        // Exclude local redaction and metric recording from BMC latency.
        let started = Instant::now();
        let result = self.inner.poll(url, credentials, custom_headers).await;
        let external_duration = started.elapsed();

        let result = redact_request_credential(result, credentials);

        // nv-redfish preserves 202 as a task but discards completed response statuses.
        let status_code = match &result {
            Ok(ModificationResponse::Task(_)) => http::StatusCode::ACCEPTED.as_u16().to_string(),
            _ => result_status_code(&result, UNKNOWN_HTTP_STATUS_CODE),
        };

        self.observe(
            "GET",
            &request_url,
            &status_code,
            entity_type_name::<T>(),
            external_duration,
        );

        result
    }

    async fn post<B, T>(
        &self,
        url: Url,
        body: &B,
        credentials: &nv_redfish::bmc_http::BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        B: Serialize + Send + Sync,
        T: DeserializeOwned + Send + Sync,
    {
        let request_url = url.clone();
        let entity_status_code = post_entity_status_code(&request_url);
        // Measure only the transport future and stop as soon as it resolves.
        let started = Instant::now();
        let result = self
            .inner
            .post::<B, T>(url, body, credentials, custom_headers)
            .await;
        let external_duration = started.elapsed();

        // Sanitize and classify locally without charging that work to BMC latency.
        let result = redact_request_credential(result, credentials);
        self.observe_modification_result(
            "POST",
            &request_url,
            &result,
            entity_status_code,
            external_duration,
        );
        result
    }

    async fn post_session<B, T>(
        &self,
        url: Url,
        body: &B,
        custom_headers: &HeaderMap,
    ) -> Result<SessionCreateResponse<T>, Self::Error>
    where
        B: Serialize + Send + Sync,
        T: DeserializeOwned + Send + Sync,
    {
        let request_url = url.clone();
        // Measure only the transport future and stop as soon as it resolves.
        let started = Instant::now();
        let result = self
            .inner
            .post_session::<B, T>(url, body, custom_headers)
            .await;
        let external_duration = started.elapsed();

        // Sanitize and classify locally without charging that work to BMC latency.
        let result = redact_session_request_values(result, body);
        self.observe_result("POST", &request_url, &result, "201", external_duration);
        result
    }

    async fn post_multipart_update<U, V, T>(
        &self,
        url: Url,
        request: MultipartUpdateRequest<'_, U, V>,
        credentials: &nv_redfish::bmc_http::BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        U: UploadReader,
        T: DeserializeOwned + Send + Sync,
        V: Serialize + Send + Sync,
    {
        let request_url = url.clone();
        // Measure only the transport future and stop as soon as it resolves.
        let started = Instant::now();
        let result = self
            .inner
            .post_multipart_update::<U, V, T>(url, request, credentials, custom_headers)
            .await;
        let external_duration = started.elapsed();

        // Sanitize and classify locally without charging that work to BMC latency.
        let result = redact_request_credential(result, credentials);
        self.observe_modification_result("POST", &request_url, &result, "200", external_duration);
        result
    }

    async fn post_http_push_uri_update<U, T>(
        &self,
        url: Url,
        request: HttpPushUriUpdateRequest<U>,
        credentials: &nv_redfish::bmc_http::BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        U: UploadReader,
        T: DeserializeOwned + Send + Sync,
    {
        let request_url = url.clone();
        // Measure only the transport future and stop as soon as it resolves.
        let started = Instant::now();
        let result = self
            .inner
            .post_http_push_uri_update::<U, T>(url, request, credentials, custom_headers)
            .await;
        let external_duration = started.elapsed();

        // Sanitize and classify locally without charging that work to BMC latency.
        let result = redact_request_credential(result, credentials);
        self.observe_modification_result("POST", &request_url, &result, "200", external_duration);
        result
    }

    async fn patch<B, T>(
        &self,
        url: Url,
        etag: ODataETag,
        body: &B,
        credentials: &nv_redfish::bmc_http::BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        B: Serialize + Send + Sync,
        T: DeserializeOwned + Send + Sync,
    {
        let request_url = url.clone();
        // Measure only the transport future and stop as soon as it resolves.
        let started = Instant::now();
        let result = self
            .inner
            .patch::<B, T>(url, etag, body, credentials, custom_headers)
            .await;
        let external_duration = started.elapsed();

        // Sanitize and classify locally without charging that work to BMC latency.
        let result = redact_request_credential(result, credentials);
        self.observe_modification_result("PATCH", &request_url, &result, "200", external_duration);
        result
    }

    async fn delete<T>(
        &self,
        url: Url,
        credentials: &nv_redfish::bmc_http::BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<ModificationResponse<T>, Self::Error>
    where
        T: DeserializeOwned + Send + Sync,
    {
        let request_url = url.clone();
        // Measure only the transport future and stop as soon as it resolves.
        let started = Instant::now();
        let result = self
            .inner
            .delete::<T>(url, credentials, custom_headers)
            .await;
        let external_duration = started.elapsed();

        // Sanitize and classify locally without charging that work to BMC latency.
        let result = redact_request_credential(result, credentials);
        self.observe_modification_result("DELETE", &request_url, &result, "200", external_duration);
        result
    }

    async fn sse<T: Sized + for<'de> Deserialize<'de> + Send>(
        &self,
        url: Url,
        credentials: &nv_redfish::bmc_http::BmcCredentials,
        custom_headers: &HeaderMap,
    ) -> Result<BoxTryStream<T, Self::Error>, Self::Error> {
        let request_url = url.clone();
        // Measure only the transport future and stop as soon as it resolves.
        let started = Instant::now();
        let result = self.inner.sse::<T>(url, credentials, custom_headers).await;
        let external_duration = started.elapsed();

        // Sanitize and classify locally without charging that work to BMC latency.
        let result = redact_request_credential(result, credentials);
        self.observe_result("GET", &request_url, &result, "200", external_duration);
        result
    }

    async fn sse_events<T: Sized + for<'de> Deserialize<'de> + Send + 'static>(
        &self,
        url: Url,
        credentials: &NvBmcCredentials,
        custom_headers: &HeaderMap,
        last_event_id: Option<&str>,
    ) -> Result<BoxTryStream<StreamEvent<T>, Self::Error>, Self::Error> {
        let request_url = url.clone();

        // Exclude local redaction and metric recording from BMC latency.
        let started = Instant::now();

        let result = self
            .inner
            .sse_events::<T>(url, credentials, custom_headers, last_event_id)
            .await;

        let external_duration = started.elapsed();

        let result = redact_request_credential(result, credentials);

        self.observe_result("GET", &request_url, &result, "200", external_duration);

        result
    }
}

fn bmc_server_address(addr: &BmcAddr) -> String {
    addr.ip.to_string()
}

fn bmc_url_scheme(addr: &BmcAddr) -> &'static str {
    if addr.port.is_some_and(|port| port == 80) {
        "http"
    } else {
        "https"
    }
}

fn bmc_url(addr: &BmcAddr, proxy_url: Option<&Url>) -> Result<Url, HealthError> {
    match proxy_url {
        Some(url) => Ok(url.clone()),
        None => addr
            .to_url()
            .map_err(|e| HealthError::GenericError(e.to_string())),
    }
}

fn bmc_headers(addr: &BmcAddr, proxy_url: Option<&Url>) -> Result<HeaderMap, HealthError> {
    let mut headers = HeaderMap::new();
    if proxy_url.is_some() {
        headers.insert(
            header::FORWARDED,
            format_forwarded_host_parameter(&addr.ip.to_string())
                .parse()
                .map_err(|e: InvalidHeaderValue| HealthError::GenericError(e.to_string()))?,
        );
    }
    Ok(headers)
}

const UNKNOWN_HTTP_STATUS_CODE: &str = "unknown";

fn normalize_identity_value(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn result_status_code<T>(result: &Result<T, BmcError>, success_status_code: &str) -> String {
    match result {
        Ok(_) => success_status_code.to_string(),
        Err(error) => {
            bmc_error_status_code(error).unwrap_or_else(|| UNKNOWN_HTTP_STATUS_CODE.to_string())
        }
    }
}

fn modification_result_status_code<T>(
    result: &Result<ModificationResponse<T>, BmcError>,
    entity_status_code: &str,
) -> String {
    match result {
        // nv-redfish returns a success message for the same 200/201 statuses as an entity.
        Ok(ModificationResponse::Entity(_) | ModificationResponse::Message(_)) => {
            entity_status_code.to_string()
        }
        Ok(ModificationResponse::Task(_)) => http::StatusCode::ACCEPTED.as_u16().to_string(),
        Ok(ModificationResponse::Empty) => http::StatusCode::NO_CONTENT.as_u16().to_string(),
        Err(error) => {
            bmc_error_status_code(error).unwrap_or_else(|| UNKNOWN_HTTP_STATUS_CODE.to_string())
        }
    }
}

fn bmc_error_status_code(error: &BmcError) -> Option<String> {
    if let BmcError::InvalidResponse { status, .. } = error {
        return Some(status.as_u16().to_string());
    }

    None
}

fn post_entity_status_code(url: &Url) -> &'static str {
    if url.path().contains("/Actions/") {
        "200"
    } else {
        "201"
    }
}

fn entity_type_name<T>() -> &'static str {
    let type_name = type_name::<T>();

    if type_name == std::any::type_name::<SensorSourceDocument>() {
        return "Sensor";
    }

    let without_generics = type_name.split('<').next().unwrap_or(type_name);
    without_generics
        .rsplit("::")
        .next()
        .unwrap_or(without_generics)
}

impl nv_redfish::core::BmcError for HealthError {
    fn error_class(&self) -> nv_redfish::core::BmcErrorClass {
        bmc_source_error(self).map_or(nv_redfish::core::BmcErrorClass::Other, |error| {
            error.error_class()
        })
    }
}

// Service-root discovery may be public and must not validate credentials.
fn is_protected_path(uri: &str) -> bool {
    let url = Url::parse(uri).ok();
    let path = url
        .as_ref()
        .map_or_else(|| uri.split('?').next().unwrap_or(uri), Url::path);
    path.trim_end_matches('/') != "/redfish/v1"
}

impl Bmc for BmcClient {
    type Error = HealthError;

    async fn expand<T: Expandable>(
        &self,
        id: &ODataId,
        query: ExpandQuery,
    ) -> Result<Arc<T>, Self::Error> {
        let result = self
            .read_with_auth_retry(is_protected_path(&id.to_string()), || async {
                self.inner
                    .expand(id, query.clone())
                    .await
                    .map_err(HealthError::from)
            })
            .await;
        self.finish("expand", result)
    }

    async fn get<T: EntityTypeRef + for<'de> Deserialize<'de> + 'static>(
        &self,
        id: &ODataId,
    ) -> Result<Arc<T>, Self::Error> {
        let result = self
            .read_with_auth_retry(is_protected_path(&id.to_string()), || async move {
                let result = self.inner.get::<T>(id).await.map_err(HealthError::from);
                if let Ok(value) = &result {
                    self.note_bmc_identity_from(value.as_ref());
                    if let Some(root) = (value as &dyn Any).downcast_ref::<Arc<Raw>>()
                        && *id == ODataId::service_root()
                    {
                        self.service_root.store(Some(root.clone()));
                    }
                }
                result
            })
            .await;
        self.finish("get", result)
    }

    async fn get_repaired<T: EntityTypeRef + for<'de> Deserialize<'de> + 'static>(
        &self,
        id: &ODataId,
        repair: &impl Repair,
    ) -> Result<Arc<T>, RepairError<Self::Error>> {
        let result = self
            .read_repaired_with_auth_retry(is_protected_path(&id.to_string()), || async move {
                let result = self.inner.get_repaired::<T>(id, repair).await;
                if let Ok(value) = &result {
                    self.note_bmc_identity_from(value.as_ref());
                }
                result
            })
            .await;
        self.finish_repaired("get", result)
    }

    async fn expand_repaired<T: Expandable>(
        &self,
        id: &ODataId,
        query: ExpandQuery,
        repair: &impl Repair,
    ) -> Result<Arc<T>, RepairError<Self::Error>> {
        let result = self
            .read_repaired_with_auth_retry(is_protected_path(&id.to_string()), || async {
                self.inner.expand_repaired(id, query.clone(), repair).await
            })
            .await;
        self.finish_repaired("expand", result)
    }

    async fn filter_repaired<T: EntityTypeRef + for<'de> Deserialize<'de> + 'static>(
        &self,
        id: &ODataId,
        query: FilterQuery,
        repair: &impl Repair,
    ) -> Result<Arc<T>, RepairError<Self::Error>> {
        let result = self
            .read_repaired_with_auth_retry(is_protected_path(&id.to_string()), || async {
                self.inner.filter_repaired(id, query.clone(), repair).await
            })
            .await;
        self.finish_repaired("filter", result)
    }

    async fn poll<R: Send + Sync + for<'de> Deserialize<'de>>(
        &self,
        id: &ODataId,
    ) -> Result<ModificationResponse<R>, Self::Error> {
        let result = self
            .read_with_auth_retry(is_protected_path(&id.to_string()), || async {
                self.inner.poll(id).await.map_err(HealthError::from)
            })
            .await;

        self.finish("poll", result)
    }

    async fn filter<T: EntityTypeRef + for<'de> Deserialize<'de> + 'static>(
        &self,
        id: &ODataId,
        query: FilterQuery,
    ) -> Result<Arc<T>, Self::Error> {
        let result = self
            .read_with_auth_retry(is_protected_path(&id.to_string()), || async {
                self.inner
                    .filter(id, query.clone())
                    .await
                    .map_err(HealthError::from)
            })
            .await;
        self.finish("filter", result)
    }

    async fn create<V: Send + Sync + Serialize, R: Send + Sync + for<'de> Deserialize<'de>>(
        &self,
        id: &ODataId,
        query: &V,
    ) -> Result<ModificationResponse<R>, Self::Error> {
        self.ensure_credentials().await?;
        let result = self
            .guarded(async {
                self.inner
                    .create(id, query)
                    .await
                    .map_err(HealthError::from)
            })
            .await;
        self.finish("create", result)
    }

    async fn update<
        V: Sync + Send + Serialize,
        R: Send + Sync + Sized + for<'de> Deserialize<'de>,
    >(
        &self,
        id: &ODataId,
        etag: Option<&ODataETag>,
        update: &V,
    ) -> Result<ModificationResponse<R>, Self::Error> {
        self.ensure_credentials().await?;
        let result = self
            .guarded(async {
                self.inner
                    .update(id, etag, update)
                    .await
                    .map_err(HealthError::from)
            })
            .await;
        self.finish("update", result)
    }

    async fn multipart_update<U, V, R>(
        &self,
        uri: &str,
        request: MultipartUpdateRequest<'_, U, V>,
    ) -> Result<ModificationResponse<R>, Self::Error>
    where
        U: UploadReader,
        R: Send + Sync + for<'de> Deserialize<'de>,
        V: Send + Sync + Serialize,
    {
        self.ensure_credentials().await?;
        let result = self
            .guarded(async {
                self.inner
                    .multipart_update(uri, request)
                    .await
                    .map_err(HealthError::from)
            })
            .await;
        self.finish("multipart_update", result)
    }

    async fn http_push_uri_update<U, R>(
        &self,
        uri: &str,
        request: HttpPushUriUpdateRequest<U>,
    ) -> Result<ModificationResponse<R>, Self::Error>
    where
        U: UploadReader,
        R: Send + Sync + for<'de> Deserialize<'de>,
    {
        self.ensure_credentials().await?;
        let result = self
            .guarded(async {
                self.inner
                    .http_push_uri_update(uri, request)
                    .await
                    .map_err(HealthError::from)
            })
            .await;
        self.finish("http_push_uri_update", result)
    }

    async fn delete<R: EntityTypeRef + for<'de> Deserialize<'de>>(
        &self,
        id: &ODataId,
    ) -> Result<ModificationResponse<R>, Self::Error> {
        self.ensure_credentials().await?;
        let result = self
            .guarded(async { self.inner.delete(id).await.map_err(HealthError::from) })
            .await;
        self.finish("delete", result)
    }

    async fn action<
        T: Send + Sync + Serialize,
        R: Send + Sync + Sized + for<'de> Deserialize<'de>,
    >(
        &self,
        action: &Action<T, R>,
        params: &T,
    ) -> Result<ModificationResponse<R>, Self::Error> {
        self.ensure_credentials().await?;
        let result = self
            .guarded(async {
                self.inner
                    .action(action, params)
                    .await
                    .map_err(HealthError::from)
            })
            .await;
        self.finish("action", result)
    }

    async fn stream<T: Sized + for<'de> Deserialize<'de> + Send + 'static>(
        &self,
        uri: &str,
    ) -> Result<BoxTryStream<T, Self::Error>, Self::Error> {
        // Only stream *establishment* runs through the breaker and the auth
        // retry. Per-item errors on the returned long-lived stream (e.g. a
        // mid-stream SSE disconnect) are intentionally not fed back into them:
        // streaming collectors own a reconnect loop with their own exponential
        // backoff, and the breaker is scoped to the periodic-collector request
        // flood — many short requests against a dead endpoint — not a single
        // long-lived connection. Routing item errors here would also couple
        // log-stream health to sensor/discovery collection.
        let result = self
            .read_with_auth_retry(is_protected_path(uri), || async {
                self.inner.stream(uri).await.map_err(HealthError::from)
            })
            .await;
        let stream = self.finish("stream", result)?;
        Ok(Box::pin(stream.map_err(HealthError::from)))
    }

    async fn stream_events<T: Sized + for<'de> Deserialize<'de> + Send + 'static>(
        &self,
        uri: &str,
        last_event_id: Option<&str>,
    ) -> Result<BoxTryStream<StreamEvent<T>, Self::Error>, Self::Error> {
        // Preserve SSE IDs for vendor envelope repairs and resume cursors. Only
        // establishment uses auth retry and the breaker; collectors own item failures.
        let result = self
            .read_with_auth_retry(is_protected_path(uri), || async {
                self.inner
                    .stream_events(uri, last_event_id)
                    .await
                    .map_err(HealthError::from)
            })
            .await;

        let stream = self.finish("stream", result)?;

        Ok(Box::pin(stream.map_err(HealthError::from)))
    }

    async fn create_session<
        V: Send + Sync + Serialize,
        R: Send + Sync + for<'de> Deserialize<'de>,
    >(
        &self,
        id: &ODataId,
        query: &V,
    ) -> Result<SessionCreateResponse<R>, Self::Error> {
        self.ensure_credentials().await?;
        let result = self
            .guarded(async {
                self.inner
                    .create_session(id, query)
                    .await
                    .map_err(HealthError::from)
            })
            .await;
        self.finish("create_session", result)
    }
}

fn bmc_source_error(error: &HealthError) -> Option<&BmcError> {
    let HealthError::BmcError(source) = error else {
        return None;
    };

    source.downcast_ref::<BmcError>().or_else(|| {
        source
            .downcast_ref::<HealthError>()
            .and_then(bmc_source_error)
    })
}

/// Classifies a sensor request and keeps safe details for the collector warning.
pub(crate) fn sensor_transport_failure(
    error: HealthError,
) -> (TransportFault, Option<HealthError>) {
    let source = match error {
        HealthError::BmcError(source) => source,
        HealthError::BmcCircuitOpen(_) | HealthError::GenericError(_) => {
            return (TransportFault::Client, Some(error));
        }
        _ => return (TransportFault::Client, None),
    };

    let Ok(source) = source.downcast::<BmcError>() else {
        return (TransportFault::Client, None);
    };

    match *source {
        BmcError::InvalidResponse { status, .. } => (TransportFault::Status(status.as_u16()), None),
        BmcError::ReqwestError(error) if error.is_builder() => {
            let invalid_header = error
                .source()
                .and_then(|cause| cause.downcast_ref::<http::Error>())
                .is_some_and(http::Error::is::<InvalidHeaderValue>);

            let detail = invalid_header.then(|| {
                HealthError::GenericError(
                    "Redfish request contained an invalid HTTP header value".to_owned(),
                )
            });

            (TransportFault::Client, detail)
        }
        BmcError::ReqwestError(error) => {
            let fault = if error.is_connect() {
                TransportFault::Connect
            } else if error.is_timeout() {
                TransportFault::Timeout
            } else if error.is_redirect() {
                TransportFault::Redirect
            } else {
                TransportFault::Transfer
            };

            (
                fault,
                Some(BmcError::ReqwestError(error.without_url()).into()),
            )
        }
        BmcError::JsonError(error) => (
            TransportFault::Body,
            Some(HealthError::GenericError(error.into_inner().to_string())),
        ),
        BmcError::DecodeError(error) => (
            TransportFault::Body,
            Some(BmcError::DecodeError(error).into()),
        ),
        BmcError::CacheMiss => (TransportFault::CacheMiss, None),
        _ => (TransportFault::Client, None),
    }
}

fn log_bmc_error(operation: &str, error: &BmcError) {
    if let BmcError::InvalidResponse { url, status, text } = error {
        log_redfish_http_error(
            "nv-redfish",
            operation,
            url.as_str(),
            status.as_u16(),
            text,
            std::iter::empty(),
        );
    }
}

pub(crate) fn is_auth_error(error: &HealthError) -> bool {
    match error {
        HealthError::HttpError(message) => {
            message.contains("HTTP 401") || message.contains("HTTP 403")
        }
        HealthError::BmcError(inner) => is_auth_bmc_source_error(inner.as_ref()),
        _ => false,
    }
}

/// Whether the BMC rejected the *credentials themselves*, as opposed to
/// refusing this identity access to one resource.
///
/// Strictly narrower than [`is_auth_error`]: 401 says the credentials are not
/// valid, which is true of the endpoint as a whole, while 403 says they are
/// valid but not privileged for the resource that was asked for. Only the
/// former generalises, so only the former may be recorded as an endpoint-wide
/// verdict. Retrying still uses the wider predicate — a rotation can change
/// which account is in play, so replaying a 403 once is harmless.
pub(crate) fn is_credential_rejection(error: &HealthError) -> bool {
    match error {
        HealthError::HttpError(message) => message.contains("HTTP 401"),
        HealthError::BmcError(inner) => is_credential_rejection_bmc_source_error(inner.as_ref()),
        _ => false,
    }
}

fn is_credential_rejection_bmc_source_error(error: &(dyn std::error::Error + 'static)) -> bool {
    error.downcast_ref::<BmcError>().is_some_and(|inner| {
        matches!(
            inner,
            BmcError::InvalidResponse { status, .. } if *status == http::StatusCode::UNAUTHORIZED
        )
    }) || error
        .downcast_ref::<HealthError>()
        .is_some_and(is_credential_rejection)
}

/// Whether the BMC refused a request without necessarily checking its
/// credentials. An overloaded BMC or a proxy can answer 429 or a 5xx before
/// authentication, so such an answer must not close the authentication circuit.
fn is_unauthenticated_refusal(error: &HealthError) -> bool {
    let status = match error {
        HealthError::HttpError(message) => message
            .split_once("HTTP ")
            .and_then(|(_, rest)| rest.get(..3))
            .and_then(|code| code.parse::<u16>().ok()),
        _ => bmc_source_error(error).and_then(|error| match error {
            BmcError::InvalidResponse { status, .. } => Some(status.as_u16()),
            _ => None,
        }),
    };
    status.is_some_and(|status| status == 429 || status >= 500)
}

pub(crate) fn is_auth_bmc_source_error(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<BmcError>()
        .is_some_and(is_auth_bmc_error)
        || error
            .downcast_ref::<HealthError>()
            .is_some_and(is_auth_error)
}

fn is_auth_bmc_error(error: &BmcError) -> bool {
    matches!(
        error,
        BmcError::InvalidResponse { status, .. }
            if *status == http::StatusCode::UNAUTHORIZED || *status == http::StatusCode::FORBIDDEN
    )
}

/// Whether an error represents the BMC being unreachable at the transport layer
/// (TCP connect refused/timed out, a request that timed out, or one skipped
/// while the circuit is open) — as opposed to the BMC answering with an error.
/// Only these trip the connection circuit breaker; an HTTP 404 or a decode
/// error means the BMC is alive and talking.
pub(crate) fn is_connection_error(error: &HealthError) -> bool {
    match error {
        HealthError::BmcError(inner) => is_connection_bmc_source_error(inner.as_ref()),
        HealthError::BmcCircuitOpen(_) => true,
        _ => false,
    }
}

pub(crate) fn is_connection_bmc_source_error(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<BmcError>()
        .is_some_and(is_connection_bmc_error)
        || error
            .downcast_ref::<HealthError>()
            .is_some_and(is_connection_error)
}

fn is_connection_bmc_error(error: &BmcError) -> bool {
    matches!(error, BmcError::ReqwestError(e) if e.is_connect() || e.is_timeout())
}

#[cfg(test)]
mod tests {
    mod authentication;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Duration;

    use carbide_instrument::testing::{CapturedFieldKind, capture_logs, capture_logs_async};
    use carbide_test_support::value_scenarios;
    use mac_address::MacAddress;
    use nv_redfish::bmc_http::reqwest::ClientParams as ReqwestClientParams;
    use prometheus::{Encoder, Registry, TextEncoder};

    use super::*;
    use crate::endpoint::BmcAddr;
    use crate::metrics::BmcLatencyAttribute;

    const TEST_REQUEST_CONCURRENCY: NonZeroUsize = NonZeroUsize::MIN;

    struct CountingProvider {
        calls: Arc<AtomicUsize>,
        delay: Option<Duration>,
        credentials: BmcCredentials,
    }

    impl CountingProvider {
        fn new(
            credentials: BmcCredentials,
            delay: Option<Duration>,
        ) -> (Arc<Self>, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let provider = Arc::new(Self {
                calls: calls.clone(),
                delay,
                credentials,
            });
            (provider, calls)
        }
    }

    impl CredentialProvider for CountingProvider {
        fn fetch_credentials<'a>(
            &'a self,
            _endpoint: &'a BmcAddr,
        ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>> {
            let delay = self.delay;
            let credentials = self.credentials.clone();
            self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            Box::pin(async move {
                if let Some(d) = delay {
                    tokio::time::sleep(d).await;
                }
                Ok(credentials)
            })
        }
    }

    /// Fails the first fetch and succeeds every fetch after it.
    struct FlakyProvider {
        attempts: AtomicUsize,
    }

    impl CredentialProvider for FlakyProvider {
        fn fetch_credentials<'a>(
            &'a self,
            _endpoint: &'a BmcAddr,
        ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>> {
            let attempt = self.attempts.fetch_add(1, AtomicOrdering::SeqCst);
            Box::pin(async move {
                if attempt == 0 {
                    Err(HealthError::GenericError("transient".to_string()))
                } else {
                    Ok(BmcCredentials::SessionToken {
                        token: "t".to_string(),
                    })
                }
            })
        }
    }

    /// Succeeds the first fetch (the initial load) and fails every fetch after
    /// it, standing in for a provider that can no longer issue credentials.
    struct InitOnceThenFailingProvider {
        calls: AtomicUsize,
    }

    impl CredentialProvider for InitOnceThenFailingProvider {
        fn fetch_credentials<'a>(
            &'a self,
            _endpoint: &'a BmcAddr,
        ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>> {
            let call = self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            Box::pin(async move {
                if call == 0 {
                    Ok(BmcCredentials::SessionToken {
                        token: "t".to_string(),
                    })
                } else {
                    Err(HealthError::GenericError("vault down".to_string()))
                }
            })
        }
    }

    /// A fetch-failure record old enough that the next check admits a retry.
    fn expired_fetch_failure() -> Option<CredentialFetchFailure> {
        Some(CredentialFetchFailure {
            failed_at: Instant::now() - CREDENTIAL_FETCH_FAILURE_COOLDOWN - Duration::from_secs(1),
            error: "expired".to_string(),
        })
    }

    fn test_addr() -> BmcAddr {
        BmcAddr {
            ip: "10.0.0.1".parse().unwrap(),
            port: Some(443),
            mac: Some(MacAddress::from_str("00:11:22:33:44:55").unwrap()),
        }
    }

    #[test]
    fn proxy_forwarded_header_formats_ip_literals() {
        value_scenarios!(run = |ip: &str| {
            let addr = BmcAddr {
                ip: ip.parse().unwrap(),
                port: Some(443),
                mac: Some(MacAddress::from_str("00:11:22:33:44:55").unwrap()),
            };
            let proxy_url = Url::parse("https://proxy.example.com").unwrap();

            bmc_headers(&addr, Some(&proxy_url))
                .unwrap()
                .get(header::FORWARDED)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string()
        };
            "Forwarded host parameter" {
                "192.0.2.10" => "host=192.0.2.10".to_string(),
                "2001:db8::10" => "host=\"[2001:db8::10]\"".to_string(),
            }
        );
    }

    fn reqwest() -> ReqwestClient {
        ReqwestClient::with_params(ReqwestClientParams::new().accept_invalid_certs(true))
            .expect("reqwest client builds")
    }

    fn reqwest_with_timeout(timeout: Duration) -> ReqwestClient {
        ReqwestClient::with_params(
            ReqwestClientParams::new()
                .accept_invalid_certs(true)
                .timeout(timeout),
        )
        .expect("reqwest client builds")
    }

    fn test_bmc(
        reqwest: ReqwestClient,
        addr: BmcAddr,
        provider: Arc<dyn CredentialProvider>,
        proxy_url: Option<Url>,
        cache_size: usize,
        bmc_latency_instrumentation: Option<BmcLatencyInstrumentation>,
    ) -> Result<BmcClient, HealthError> {
        BmcClient::new(
            reqwest,
            addr,
            provider,
            proxy_url,
            cache_size,
            TEST_REQUEST_CONCURRENCY,
            BmcInstrumentation {
                events: carbide_instrument::Instrumentation::noop(),
                latency: bmc_latency_instrumentation,
            },
        )
    }

    fn bmc_status_error(status: http::StatusCode) -> BmcError {
        BmcError::InvalidResponse {
            url: Url::parse("https://127.0.0.1/redfish/v1").expect("valid url"),
            status,
            text: String::new(),
        }
    }

    /// Verifies the health client's final diagnostic removes plaintext, full
    /// Basic header, and bare payload forms before reaching shared logging.
    #[test]
    fn final_http_failure_logs_request_redacted_context() {
        // Build a representative error that echoes the reusable credential
        // forms derived for one exact nv-redfish request.
        let client = test_client();
        let (basic_authorization, sensitive_values) =
            redfish_basic_authorization_context("root", Some("secret"));
        let basic_payload = &sensitive_values[1];
        let credentials = NvBmcCredentials::new("root".to_string(), "secret".to_string());
        let error = redact_request_credential::<()>(
            Err(BmcError::InvalidResponse {
                url: Url::parse("https://127.0.0.1/redfish/v1/Systems/1").expect("valid test URL"),
                status: http::StatusCode::INTERNAL_SERVER_ERROR,
                text: format!(
                    r#"{{
                    "error": {{
                        "@Message.ExtendedInfo": [{{
                            "Message": "s\u0065cret or {basic_authorization} or basic {basic_payload} rejected"
                        }}]
                    }}
                }}"#,
                ),
            }),
            &credentials,
        )
        .expect_err("HTTP failure remains an error after request-boundary redaction");
        let error = HealthError::from(error);

        // Run the ordinary finalization path that emits the operator diagnostic.
        let (result, logs) = {
            let mut result = None;
            let logs = capture_logs(|| {
                result = Some(client.finish::<()>("get", Err(error)));
            });
            (result.expect("captured result"), logs)
        };

        // The operation still fails, but its log contains no reusable credential form.
        assert!(result.is_err(), "the original failure must still propagate");
        let log = logs.first().expect("one final Redfish failure log");
        assert_eq!(logs.len(), 1);
        assert_eq!(log.field("backend"), Some("nv-redfish"));
        assert_eq!(log.field("operation"), Some("get"));
        assert_eq!(
            log.field("url"),
            Some("https://127.0.0.1/redfish/v1/Systems/1")
        );
        assert_eq!(log.field("http_status"), Some("500"));
        assert_eq!(log.field_kind("http_status"), Some(CapturedFieldKind::U64));
        assert_eq!(
            log.field("error"),
            Some("REDACTED or REDACTED or basic REDACTED rejected")
        );
    }

    #[tokio::test]
    async fn session_failure_redacts_request_body_values_before_returning() {
        let response_body = r#"{
            "error": {
                "@Message.ExtendedInfo": [{"Message": "credential s\u0065cret rejected"}]
            }
        }"#;
        let (base_url, requests, server) = spawn_scripted_http_server(vec![(500, response_body)]);
        let client = InstrumentedHttpClient::new(
            reqwest(),
            None,
            "127.0.0.1".to_string(),
            "http".to_string(),
            Arc::new(StdMutex::new(BmcIdentity::default())),
        );
        let url = base_url
            .join("/redfish/v1/SessionService/Sessions")
            .expect("session URL joins");
        let body = serde_json::json!({
            "UserName": "root",
            "Password": "secret",
        });

        let error = client
            .post_session::<_, serde_json::Value>(url, &body, &HeaderMap::new())
            .await
            .expect_err("HTTP 500 remains an error after redaction");

        let BmcError::InvalidResponse { text, .. } = error else {
            panic!("expected an HTTP response error");
        };
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 1);
        assert!(!text.contains("secret"));
        assert!(!text.contains(r"s\u0065cret"));
        assert!(text.contains("credential REDACTED rejected"));
        server.join().expect("test server thread");
    }

    fn test_client() -> BmcClient {
        let (provider, _) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        test_bmc(reqwest(), test_addr(), provider, None, 10, None).expect("constructor ok")
    }

    fn dummy_error() -> HealthError {
        HealthError::GenericError("boom".to_string())
    }

    #[test]
    fn non_connection_errors_do_not_trip_the_circuit() {
        // 401/403, 404, and generic errors mean the BMC answered (or the failure
        // is unrelated to reachability) — they must not open the breaker.
        assert!(!is_connection_error(&HealthError::BmcError(Box::new(
            bmc_status_error(http::StatusCode::UNAUTHORIZED)
        ))));
        assert!(!is_connection_error(&HealthError::BmcError(Box::new(
            bmc_status_error(http::StatusCode::NOT_FOUND)
        ))));
        assert!(!is_connection_error(&HealthError::HttpError(
            "HTTP 404".to_string()
        )));
        assert!(!is_connection_error(&dummy_error()));
    }

    #[tokio::test]
    async fn real_connect_failure_is_classified_and_trips_the_circuit() {
        // Reserve an ephemeral port, then release it, so connecting to it is
        // refused — a real, deterministic transport-level failure with no
        // fixed-port collision and no waiting on a timeout. This exercises the
        // whole chain end to end (reqwest error -> BmcError -> HealthError ->
        // is_connection_error -> trip_circuit), guarding the assumption that a
        // genuine connect failure — the production flood was `Connect, TimedOut`
        // — is actually classified as a connection error. See NVBug 6036327.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let (provider, _) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        let addr = BmcAddr {
            ip: "127.0.0.1".parse().expect("loopback ip"),
            port: Some(port),
            mac: Some(MacAddress::from_str("00:11:22:33:44:55").expect("mac")),
        };
        let client =
            Arc::new(test_bmc(reqwest(), addr, provider, None, 10, None).expect("constructor ok"));

        assert_eq!(
            client.collector_sweep(),
            CollectorSweep::Full,
            "circuit starts closed"
        );

        // Any real Redfish read against the closed port fails to connect.
        let result = nv_redfish::ServiceRoot::new(client.clone()).await;
        assert!(result.is_err(), "connecting to a closed port must fail");

        assert_eq!(
            client.collector_sweep(),
            CollectorSweep::Skip,
            "a genuine connect failure must be classified as a connection error and open the breaker"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn request_concurrency_limits_parallel_transport_attempts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn respond(connection: &mut tokio::net::TcpStream, response: &str) {
            // Read the GET headers before replying so Hyper cannot see an unsolicited response.
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(connection.read_u8().await.expect("read request headers"));
            }
            connection
                .write_all(response.as_bytes())
                .await
                .expect("write response");
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test listener");

        let proxy_url = Url::parse(&format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        ))
        .expect("test proxy URL");

        let (provider, _) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );

        let client = Arc::new(
            BmcClient::new(
                reqwest_with_timeout(Duration::from_secs(2)),
                test_addr(),
                provider,
                Some(proxy_url),
                10,
                NonZeroUsize::MIN,
                BmcInstrumentation {
                    events: carbide_instrument::Instrumentation::noop(),
                    latency: None,
                },
            )
            .expect("constructor succeeds"),
        );

        client.ensure_credentials().await.expect("credentials load");

        let first_client = Arc::clone(&client);

        let first = tokio::spawn(async move {
            first_client
                .get::<nv_redfish::schema::service_root::ServiceRoot>(&ODataId::from(
                    "/redfish/v1/".to_string(),
                ))
                .await
        });

        let (mut first_connection, _) =
            tokio::time::timeout(Duration::from_secs(1), listener.accept())
                .await
                .expect("first request reaches transport")
                .expect("accept first request");

        let second_client = Arc::clone(&client);

        let second = tokio::spawn(async move {
            second_client
                .get::<nv_redfish::schema::service_root::ServiceRoot>(&ODataId::from(
                    "/redfish/v1/".to_string(),
                ))
                .await
        });

        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "second request must wait while the first holds the only permit"
        );

        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            SERVICE_ROOT_BODY.len(),
            SERVICE_ROOT_BODY,
        );
        respond(&mut first_connection, &response).await;
        first
            .await
            .expect("first task joins")
            .expect("first request succeeds");

        let (mut second_connection, _) =
            tokio::time::timeout(Duration::from_secs(1), listener.accept())
                .await
                .expect("second request reaches transport after permit release")
                .expect("accept second request");

        respond(&mut second_connection, &response).await;
        second
            .await
            .expect("second task joins")
            .expect("second request succeeds");
    }

    #[test]
    fn circuit_opens_on_failure_then_closes_on_success() {
        let client = test_client();

        // Starts closed: requests flow.
        assert_eq!(client.collector_sweep(), CollectorSweep::Full);
        assert!(client.check_circuit().is_ok());

        // A connect-level failure opens the circuit.
        client.trip_circuit(&dummy_error());
        assert_eq!(client.collector_sweep(), CollectorSweep::Skip);
        assert!(
            client
                .check_circuit()
                .is_err_and(|error| is_connection_error(&error)),
            "open circuit must fast-fail with a connection error"
        );

        // A success closes it again.
        client.note_reachable();
        assert_eq!(client.collector_sweep(), CollectorSweep::Full);
        assert!(client.check_circuit().is_ok());
    }

    #[test]
    fn circuit_open_and_close_are_emitted_once_per_transition() {
        let setup = metrics_endpoint::new_metrics_setup("bmc-test", "forge-system", false).unwrap();
        let metrics = carbide_instrument::testing::MetricsCapture::for_registry(&setup.registry);
        let (provider, _) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        let client = BmcClient::new(
            reqwest(),
            test_addr(),
            provider,
            None,
            10,
            TEST_REQUEST_CONCURRENCY,
            BmcInstrumentation::new(setup.instrumentation, None),
        )
        .expect("constructor ok");
        let logs = capture_logs(|| {
            client.trip_circuit(&dummy_error());
            client.trip_circuit(&dummy_error());
            client.note_reachable();
        });

        let messages: Vec<&str> = logs.iter().map(|log| log.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "BMC connect failure; opening connection circuit to stop request flood",
                "BMC is reachable again; closing connection circuit",
            ],
            "a failure while the circuit is already open is not another trip"
        );
        for name in [
            "carbide_health_bmc_connection_circuit_opened_total",
            "carbide_health_bmc_connection_circuit_closed_total",
        ] {
            assert_eq!(metrics.counter_delta(name, &[]), 1.0);
        }
    }

    #[tokio::test]
    async fn non_connection_error_during_probe_closes_circuit() {
        let client = test_client();

        // An open window that has elapsed: the next caller through `guarded`
        // becomes the half-open probe.
        client.set_circuit_for_test(CircuitState::Open {
            until: Instant::now() - Duration::from_secs(1),
            backoff: CIRCUIT_INITIAL_BACKOFF,
        });

        // The probe reaches the BMC and gets a real (non-connection) error.
        let result: Result<(), HealthError> = client
            .guarded(async {
                Err(HealthError::BmcError(Box::new(bmc_status_error(
                    http::StatusCode::NOT_FOUND,
                ))))
            })
            .await;
        assert!(result.is_err());

        assert_eq!(
            client.collector_sweep(),
            CollectorSweep::Full,
            "a non-connection response proves reachability and must close the circuit, \
             not leave it half-open until the probe deadline"
        );
    }

    #[test]
    fn collector_sweep_probes_once_window_elapses() {
        let client = test_client();
        client.set_circuit_for_test(CircuitState::Open {
            until: Instant::now() - Duration::from_secs(1),
            backoff: CIRCUIT_INITIAL_BACKOFF,
        });
        assert_eq!(
            client.collector_sweep(),
            CollectorSweep::Probe,
            "an elapsed backoff window should admit a single probe, not a full sweep"
        );
    }

    #[test]
    fn fast_path_hint_tracks_circuit_state() {
        let client = test_client();

        // Closed: hint clear.
        assert!(!client.circuit_tripped.load(Ordering::Acquire));

        // Tripped: hint set so the lock-free fast path consults the lock.
        client.trip_circuit(&dummy_error());
        assert!(client.circuit_tripped.load(Ordering::Acquire));

        // Reachable again: hint cleared so the fast path stays lock-free.
        client.note_reachable();
        assert!(!client.circuit_tripped.load(Ordering::Acquire));

        // Promoting an expired Open to a half-open probe keeps the hint set
        // (still non-closed).
        client.set_circuit_for_test(CircuitState::Open {
            until: Instant::now() - Duration::from_secs(1),
            backoff: CIRCUIT_INITIAL_BACKOFF,
        });
        assert!(client.check_circuit().is_ok());
        assert!(client.circuit_tripped.load(Ordering::Acquire));
    }

    #[test]
    fn expired_open_circuit_admits_exactly_one_probe() {
        let client = test_client();

        // Simulate an open window that has already elapsed.
        client.set_circuit_for_test(CircuitState::Open {
            until: Instant::now() - Duration::from_secs(1),
            backoff: CIRCUIT_INITIAL_BACKOFF,
        });

        // The first caller is let through as the probe...
        assert!(client.check_circuit().is_ok(), "probe should be admitted");
        assert!(
            matches!(
                *client.circuit.lock().unwrap(),
                CircuitState::Probing { .. }
            ),
            "circuit should be half-open after admitting a probe"
        );
        // ...and everyone else keeps fast-failing while the probe is in flight.
        assert!(client.check_circuit().is_err());
        assert_eq!(client.collector_sweep(), CollectorSweep::Skip);
    }

    #[test]
    fn failed_probe_escalates_backoff() {
        let client = test_client();

        client.set_circuit_for_test(CircuitState::Probing {
            deadline: Instant::now() + CIRCUIT_PROBE_TIMEOUT,
            backoff: CIRCUIT_INITIAL_BACKOFF,
        });

        client.trip_circuit(&dummy_error());

        match *client.circuit.lock().unwrap() {
            CircuitState::Open { backoff, .. } => assert_eq!(
                backoff,
                (CIRCUIT_INITIAL_BACKOFF * 2).min(CIRCUIT_MAX_BACKOFF),
                "a failed probe must double the backoff window"
            ),
            ref other => panic!("expected Open after failed probe, got {other:?}"),
        }
    }

    #[test]
    fn stale_failure_while_open_does_not_extend_backoff() {
        let client = test_client();

        client.set_circuit_for_test(CircuitState::Open {
            until: Instant::now() + CIRCUIT_INITIAL_BACKOFF,
            backoff: CIRCUIT_INITIAL_BACKOFF,
        });

        // A request that was already in flight when the circuit opened fails. It
        // must not push the backoff window out further.
        client.trip_circuit(&dummy_error());

        match *client.circuit.lock().unwrap() {
            CircuitState::Open { backoff, .. } => {
                assert_eq!(
                    backoff, CIRCUIT_INITIAL_BACKOFF,
                    "backoff must be unchanged"
                )
            }
            ref other => panic!("expected Open, got {other:?}"),
        }
    }

    #[test]
    fn detects_auth_bmc_errors() {
        assert!(is_auth_bmc_error(&bmc_status_error(
            http::StatusCode::UNAUTHORIZED
        )));
        assert!(is_auth_bmc_error(&bmc_status_error(
            http::StatusCode::FORBIDDEN
        )));
        assert!(!is_auth_bmc_error(&bmc_status_error(
            http::StatusCode::NOT_FOUND
        )));
    }

    #[test]
    fn detects_auth_health_errors() {
        assert!(is_auth_error(&HealthError::BmcError(Box::new(
            bmc_status_error(http::StatusCode::UNAUTHORIZED),
        ))));
        assert!(is_auth_error(&HealthError::HttpError(
            "request failed with HTTP 403".to_string(),
        )));
        assert!(!is_auth_error(&HealthError::HttpError(
            "request failed with HTTP 404".to_string(),
        )));
    }

    #[tokio::test]
    async fn new_does_not_fetch_credentials_eagerly() {
        let (provider, calls) = CountingProvider::new(
            BmcCredentials::UsernamePassword {
                username: "u".to_string(),
                password: Some("p".to_string()),
            },
            None,
        );
        let client = test_bmc(reqwest(), test_addr(), provider, None, 10, None)
            .expect("constructor succeeds");

        assert_eq!(
            calls.load(AtomicOrdering::SeqCst),
            0,
            "construction must not call the credential provider"
        );
        assert_eq!(
            client.credential_generation.load(Ordering::Acquire),
            0,
            "generation stays 0 until first successful fetch"
        );
    }

    #[tokio::test]
    async fn ensure_credentials_calls_provider_exactly_once_under_concurrency() {
        let (provider, calls) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            Some(Duration::from_millis(50)),
        );
        let client =
            Arc::new(test_bmc(reqwest(), test_addr(), provider, None, 10, None).expect("ok"));

        let mut handles = Vec::new();
        for _ in 0..16 {
            let client = client.clone();
            handles.push(tokio::spawn(
                async move { client.ensure_credentials().await },
            ));
        }
        for h in handles {
            h.await.expect("task").expect("ensure ok");
        }

        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(client.credential_generation.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn failed_initial_fetch_is_not_retried_until_the_cooldown_elapses() {
        // A failed `get_or_try_init` leaves the cell empty, so without the
        // cooldown every collector read re-drives the provider: one endpoint
        // whose credentials Core refused to issue cost hundreds of failed
        // GetBmcCredentials RPCs per minute.
        let provider = Arc::new(FlakyProvider {
            attempts: AtomicUsize::new(0),
        });
        let client = Arc::new(
            test_bmc(reqwest(), test_addr(), provider.clone(), None, 10, None)
                .expect("constructor succeeds"),
        );

        // A concurrent fan-out arriving while the provider fails costs one call.
        let mut handles = Vec::new();
        for _ in 0..16 {
            let client = client.clone();
            handles.push(tokio::spawn(
                async move { client.ensure_credentials().await },
            ));
        }
        for handle in handles {
            handle
                .await
                .expect("task")
                .expect_err("the provider failure surfaces to every caller");
        }
        assert_eq!(provider.attempts.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(client.credential_generation.load(Ordering::Acquire), 0);

        // A later read inside the cooldown fast-fails and still names the cause.
        let error = client
            .ensure_credentials()
            .await
            .expect_err("still inside the cooldown");
        assert!(
            error.to_string().contains("transient"),
            "the fast-fail error must carry the provider's error: {error}"
        );
        assert_eq!(provider.attempts.load(AtomicOrdering::SeqCst), 1);

        // Once the cooldown elapses one caller gets to try the provider again.
        client.set_credential_fetch_failure_for_test(expired_fetch_failure());
        client
            .ensure_credentials()
            .await
            .expect("the retry after the cooldown succeeds");
        assert_eq!(provider.attempts.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(client.credential_generation.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn successful_fetch_clears_the_failure_record() {
        // The admitted retry restarts the window before it runs. If its success
        // left the record in place, a 401 on the freshly fetched credentials
        // would find the refresh suppressed and go unreplayed.
        let provider = Arc::new(FlakyProvider {
            attempts: AtomicUsize::new(0),
        });
        let client = test_bmc(reqwest(), test_addr(), provider.clone(), None, 10, None)
            .expect("constructor succeeds");
        client
            .ensure_credentials()
            .await
            .expect_err("the first fetch fails");
        client.set_credential_fetch_failure_for_test(expired_fetch_failure());

        let (op, attempts) = scripted_op(vec![Err(auth_error()), Ok("body")]);
        let value = client
            .read_with_auth_retry(true, op)
            .await
            .expect("a refresh right after a recovered fetch must run");

        assert_eq!(value, "body");
        assert_eq!(attempts.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(
            provider.attempts.load(AtomicOrdering::SeqCst),
            3,
            "failed fetch, recovered fetch, refresh"
        );
    }

    #[tokio::test]
    async fn concurrent_refresh_collapses_to_a_single_provider_call() {
        let (provider, calls) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            Some(Duration::from_millis(50)),
        );
        let client =
            Arc::new(test_bmc(reqwest(), test_addr(), provider, None, 10, None).expect("ok"));
        client.ensure_credentials().await.expect("init ok");
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);

        let observed = client.credential_generation.load(Ordering::Acquire);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let client = client.clone();
            handles.push(tokio::spawn(async move {
                client
                    .refresh_credentials(
                        &HealthError::HttpError("HTTP 401".to_string()),
                        Some(observed),
                    )
                    .await
            }));
        }
        for h in handles {
            h.await.expect("task").expect("refresh ok");
        }

        // One init fetch + exactly one refresh fetch.
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(client.credential_generation.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn refresh_consumes_provider_and_bumps_generation() {
        struct SequenceProvider {
            tokens: StdMutex<Vec<&'static str>>,
            handed_out: StdMutex<Vec<&'static str>>,
            calls: Arc<AtomicUsize>,
        }

        impl CredentialProvider for SequenceProvider {
            fn fetch_credentials<'a>(
                &'a self,
                _endpoint: &'a BmcAddr,
            ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>> {
                self.calls.fetch_add(1, AtomicOrdering::SeqCst);
                let token = self
                    .tokens
                    .lock()
                    .unwrap()
                    .pop()
                    .expect("token sequence exhausted");
                self.handed_out.lock().unwrap().push(token);
                Box::pin(async move {
                    Ok(BmcCredentials::SessionToken {
                        token: token.to_string(),
                    })
                })
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(SequenceProvider {
            tokens: StdMutex::new(vec!["second", "first"]),
            handed_out: StdMutex::new(Vec::new()),
            calls: calls.clone(),
        });
        let client = test_bmc(reqwest(), test_addr(), provider.clone(), None, 10, None)
            .expect("constructor ok");

        client.ensure_credentials().await.expect("init ok");
        assert_eq!(client.credential_generation.load(Ordering::Acquire), 1);

        client
            .refresh_credentials(&HealthError::HttpError("HTTP 401".to_string()), None)
            .await
            .expect("refresh ok");

        assert_eq!(client.credential_generation.load(Ordering::Acquire), 2);
        assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(
            provider.handed_out.lock().unwrap().as_slice(),
            &["first", "second"],
            "init must consume the first token, refresh the second"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_credentials_respects_timeout() {
        struct HangingProvider;

        impl CredentialProvider for HangingProvider {
            fn fetch_credentials<'a>(
                &'a self,
                _endpoint: &'a BmcAddr,
            ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>> {
                Box::pin(std::future::pending())
            }
        }

        let client = Arc::new(
            test_bmc(
                reqwest(),
                test_addr(),
                Arc::new(HangingProvider),
                None,
                10,
                None,
            )
            .expect("constructor ok"),
        );
        let refresh_client = client.clone();
        let refresh = tokio::spawn(async move {
            refresh_client
                .refresh_credentials(&HealthError::HttpError("HTTP 401".to_string()), None)
                .await
        });

        // Sleep just past the timeout so the timer fires; tokio's paused
        // clock auto-advances via tokio::time::advance.
        tokio::time::advance(CREDENTIAL_REFRESH_TIMEOUT + Duration::from_secs(1)).await;
        let result = refresh.await.expect("task joined");
        assert!(result.is_err(), "hanging provider must surface as timeout");
    }

    #[tokio::test(start_paused = true)]
    async fn refresh_does_not_wait_forever_for_an_operation_using_credentials() {
        let client = Arc::new(test_client());
        let in_flight = client.credential_use.read().await;
        let refresh_client = client.clone();
        let refresh = tokio::spawn(async move {
            refresh_client
                .refresh_credentials(&HealthError::HttpError("HTTP 401".to_string()), None)
                .await
        });
        tokio::time::advance(CREDENTIAL_REFRESH_TIMEOUT + Duration::from_secs(1)).await;
        assert!(
            refresh.await.expect("task joined").is_err(),
            "a stuck operation must surface as a timeout"
        );
        assert_eq!(
            client.credential_generation.load(Ordering::Acquire),
            0,
            "credentials are not replaced while still in use"
        );
        drop(in_flight);
    }

    #[tokio::test(start_paused = true)]
    async fn ensure_credentials_respects_timeout() {
        struct HangingProvider;

        impl CredentialProvider for HangingProvider {
            fn fetch_credentials<'a>(
                &'a self,
                _endpoint: &'a BmcAddr,
            ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>> {
                Box::pin(std::future::pending())
            }
        }

        let client = Arc::new(
            test_bmc(
                reqwest(),
                test_addr(),
                Arc::new(HangingProvider),
                None,
                10,
                None,
            )
            .expect("constructor ok"),
        );
        let ensure_client = client.clone();
        let ensure = tokio::spawn(async move { ensure_client.ensure_credentials().await });

        tokio::time::advance(CREDENTIAL_REFRESH_TIMEOUT + Duration::from_secs(1)).await;
        let result = ensure.await.expect("task joined");
        let error = result.expect_err("hanging provider must surface as timeout");
        match error {
            HealthError::GenericError(msg) => assert!(
                msg.contains("timed out") && msg.contains("initial BMC credentials"),
                "expected timeout message, got: {msg}"
            ),
            other => panic!("unexpected error variant: {other:?}"),
        }

        // OnceCell must not have latched the failure — a subsequent call
        // with a working provider has to be able to succeed.
        let (recovery_provider, recovery_calls) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        let recovered = test_bmc(reqwest(), test_addr(), recovery_provider, None, 10, None)
            .expect("constructor ok");
        recovered.ensure_credentials().await.expect("recovery ok");
        assert_eq!(recovery_calls.load(AtomicOrdering::SeqCst), 1);
    }

    /// Records how many times the operation ran and replays a scripted outcome
    /// per attempt, so a test can assert both the result and the attempt count.
    fn scripted_op(
        outcomes: Vec<Result<&'static str, HealthError>>,
    ) -> (
        impl Fn() -> std::future::Ready<Result<&'static str, HealthError>>,
        Arc<AtomicUsize>,
    ) {
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let outcomes = Arc::new(StdMutex::new(outcomes.into_iter()));
        let op = move || {
            counter.fetch_add(1, AtomicOrdering::SeqCst);
            let outcome = outcomes
                .lock()
                .unwrap()
                .next()
                .expect("operation ran more times than the test scripted");
            std::future::ready(outcome)
        };
        (op, attempts)
    }

    fn auth_error() -> HealthError {
        HealthError::BmcError(Box::new(bmc_status_error(http::StatusCode::UNAUTHORIZED)))
    }

    fn forbidden_error() -> HealthError {
        HealthError::BmcError(Box::new(bmc_status_error(http::StatusCode::FORBIDDEN)))
    }

    #[tokio::test]
    async fn read_retries_once_after_refreshing_on_auth_error() {
        // NVBug 6506008: a 401 that only reflects rotated credentials must not
        // surface to the collector — otherwise the resource's series drop out of
        // the interval and reappear on the next one.
        let (provider, provider_calls) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        let client = test_bmc(reqwest(), test_addr(), provider, None, 10, None).expect("ok");
        let (op, attempts) = scripted_op(vec![Err(auth_error()), Ok("body")]);

        let value = client
            .read_with_auth_retry(true, op)
            .await
            .expect("retry with refreshed credentials succeeds");

        assert_eq!(value, "body");
        assert_eq!(attempts.load(AtomicOrdering::SeqCst), 2, "one retry");
        assert_eq!(
            provider_calls.load(AtomicOrdering::SeqCst),
            2,
            "initial fetch plus one refresh"
        );
        assert_eq!(client.credential_generation.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn read_does_not_retry_non_auth_errors() {
        let (provider, provider_calls) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        let client = test_bmc(reqwest(), test_addr(), provider, None, 10, None).expect("ok");
        let (op, attempts) = scripted_op(vec![Err(HealthError::HttpError(
            "request failed with HTTP 404".to_string(),
        ))]);

        client
            .read_with_auth_retry(true, op)
            .await
            .expect_err("404 must surface");

        assert_eq!(attempts.load(AtomicOrdering::SeqCst), 1, "no retry");
        assert_eq!(
            provider_calls.load(AtomicOrdering::SeqCst),
            1,
            "no credential refresh for a non-auth failure"
        );
    }

    #[tokio::test]
    async fn read_retries_at_most_once() {
        // Genuinely wrong credentials must not turn every read into a request
        // storm against a BMC that is already refusing us.
        let (provider, provider_calls) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        let client = test_bmc(reqwest(), test_addr(), provider, None, 10, None).expect("ok");
        let (op, attempts) = scripted_op(vec![Err(auth_error()), Err(auth_error())]);

        client
            .read_with_auth_retry(true, op)
            .await
            .expect_err("second auth failure surfaces");

        assert_eq!(attempts.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(
            provider_calls.load(AtomicOrdering::SeqCst),
            2,
            "exactly one refresh, no refresh after the retry"
        );
    }

    #[tokio::test]
    async fn read_surfaces_original_error_when_refresh_fails() {
        let provider = Arc::new(InitOnceThenFailingProvider {
            calls: AtomicUsize::new(0),
        });
        let client = test_bmc(reqwest(), test_addr(), provider, None, 10, None).expect("ok");
        let (op, attempts) = scripted_op(vec![Err(auth_error())]);

        let error = client
            .read_with_auth_retry(true, op)
            .await
            .expect_err("unrefreshable auth failure surfaces");

        assert!(
            is_auth_error(&error),
            "the original 401 must surface, not the refresh failure: {error:?}"
        );
        assert_eq!(
            attempts.load(AtomicOrdering::SeqCst),
            1,
            "no retry when the refresh could not produce new credentials"
        );
    }

    #[tokio::test]
    async fn failed_refresh_is_not_retried_until_the_cooldown_elapses() {
        // A failed refresh leaves the generation unchanged, so without the
        // cooldown every 401 pays a provider call: the same fan-out as the
        // initial fetch once an endpoint's credentials stop being issuable.
        let provider = Arc::new(InitOnceThenFailingProvider {
            calls: AtomicUsize::new(0),
        });
        let client =
            test_bmc(reqwest(), test_addr(), provider.clone(), None, 10, None).expect("ok");

        for read in 0..3 {
            let (op, attempts) = scripted_op(vec![Err(auth_error())]);
            let error = client
                .read_with_auth_retry(true, op)
                .await
                .expect_err("the refresh cannot produce credentials");
            if read == 0 {
                assert!(is_auth_error(&error), "initial 401 surfaces: {error:?}");
            }
            assert_eq!(
                attempts.load(AtomicOrdering::SeqCst),
                usize::from(read == 0),
                "read {read} must not reach the BMC again"
            );
        }
        assert_eq!(
            provider.calls.load(AtomicOrdering::SeqCst),
            2,
            "the initial fetch plus the one refresh that failed"
        );

        client.set_credential_fetch_failure_for_test(expired_fetch_failure());
        authentication::expire(&client);
        let (op, _) = scripted_op(vec![Err(auth_error())]);
        client
            .read_with_auth_retry(true, op)
            .await
            .expect_err("the provider is still failing");
        assert_eq!(
            provider.calls.load(AtomicOrdering::SeqCst),
            3,
            "the elapsed cooldown admits one refresh"
        );
    }

    #[tokio::test]
    async fn read_retries_when_a_concurrent_caller_already_refreshed() {
        // `refresh_credentials` is a no-op when another caller has already
        // rotated past the observed generation. That still means the credentials
        // now in place are newer than the rejected ones, so the retry must run.
        let (provider, provider_calls) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        let client = test_bmc(reqwest(), test_addr(), provider, None, 10, None).expect("ok");
        client.ensure_credentials().await.expect("init ok");

        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        let value = client
            .read_with_auth_retry(true, || {
                let attempt = counter.fetch_add(1, AtomicOrdering::SeqCst);
                if attempt == 0 {
                    // Stand in for a concurrent caller finishing its own refresh
                    // between our generation read and our refresh attempt.
                    client.credential_generation.fetch_add(1, Ordering::AcqRel);
                }
                std::future::ready(if attempt == 0 {
                    Err(auth_error())
                } else {
                    Ok("body")
                })
            })
            .await
            .expect("retry runs against the concurrently refreshed credentials");

        assert_eq!(value, "body");
        assert_eq!(attempts.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(
            provider_calls.load(AtomicOrdering::SeqCst),
            1,
            "the no-op refresh must not re-fetch"
        );
        assert_eq!(client.credential_generation.load(Ordering::Acquire), 2);
    }

    #[tokio::test]
    async fn a_forbidden_resource_does_not_condemn_the_endpoints_credentials() {
        // 403 means this identity may not read this *resource*; the credentials
        // themselves are fine. Condemning them would let one forbidden resource
        // suppress the refresh-and-replay for every other resource on the
        // endpoint — and since it is polled every interval, it would re-condemn
        // them as fast as the cooldown expired, disabling the retry for good.
        let (provider, _) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        let client = test_bmc(reqwest(), test_addr(), provider, None, 10, None).expect("ok");
        let (op, attempts) = scripted_op(vec![Err(forbidden_error()), Err(forbidden_error())]);

        client
            .read_with_auth_retry(true, op)
            .await
            .expect_err("the 403 surfaces");

        assert_eq!(
            attempts.load(AtomicOrdering::SeqCst),
            2,
            "a 403 is still replayed once, since a rotation can change the account"
        );
        assert!(client.check_authentication(None).is_ok());
        let (op, _) = scripted_op(vec![Ok("allowed")]);
        assert_eq!(
            client.read_with_auth_retry(true, op).await.unwrap(),
            "allowed"
        );
    }

    #[test]
    fn credential_rejection_is_narrower_than_auth_failure() {
        for error in [
            HealthError::BmcError(Box::new(bmc_status_error(http::StatusCode::UNAUTHORIZED))),
            HealthError::HttpError("request failed with HTTP 401".to_string()),
        ] {
            assert!(is_auth_error(&error), "401 is an auth failure: {error:?}");
            assert!(
                is_credential_rejection(&error),
                "401 rejects the credentials: {error:?}"
            );
        }

        for error in [
            HealthError::BmcError(Box::new(bmc_status_error(http::StatusCode::FORBIDDEN))),
            HealthError::HttpError("request failed with HTTP 403".to_string()),
        ] {
            assert!(is_auth_error(&error), "403 is an auth failure: {error:?}");
            assert!(
                !is_credential_rejection(&error),
                "403 does not reject the credentials: {error:?}"
            );
        }

        let other = HealthError::HttpError("request failed with HTTP 404".to_string());
        assert!(!is_auth_error(&other));
        assert!(!is_credential_rejection(&other));
    }

    const ENTITY_BODY: &str = r#"{"@odata.id":"/redfish/v1"}"#;
    const SERVICE_ROOT_BODY: &str = r##"{
        "@odata.id": "/redfish/v1",
        "@odata.type": "#ServiceRoot.v1_15_0.ServiceRoot",
        "Id": "RootService",
        "Name": "Root Service",
        "Links": {
            "Sessions": {
                "@odata.id": "/redfish/v1/SessionService/Sessions"
            }
        },
        "Product": "GB200 BMC",
        "RedfishVersion": "1.15.0",
        "Vendor": "NVIDIA"
    }"##;

    /// Minimal Redfish entity, so the wire-level tests below can drive the real
    /// `get`/`delete` implementations without depending on the shape of any
    /// particular generated schema type.
    #[derive(Debug, Deserialize)]
    struct TestEntity {
        #[serde(rename = "@odata.id")]
        odata_id: ODataId,
    }

    impl EntityTypeRef for TestEntity {
        fn odata_id(&self) -> &ODataId {
            &self.odata_id
        }

        fn etag(&self) -> Option<&ODataETag> {
            None
        }
    }

    /// Serve a scripted sequence of raw HTTP responses on an ephemeral port,
    /// one per connection, counting the requests actually received.
    ///
    /// Each response closes its connection so the client opens a fresh one per
    /// request, making the count an exact measure of how many times the caller
    /// hit the wire. Follows the local-server pattern used by the NVUE REST
    /// collector tests.
    fn spawn_scripted_http_server(
        responses: Vec<(u16, &'static str)>,
    ) -> (Url, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("test server binds local port");
        let addr = listener.local_addr().expect("test server local addr");
        let base_url = Url::parse(&format!("http://{addr}")).expect("test server url parses");

        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let handle = std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut buffer = [0_u8; 4096];
                if stream.read(&mut buffer).is_err() {
                    return;
                }
                counter.fetch_add(1, AtomicOrdering::SeqCst);

                let reason = match status {
                    200 => "OK",
                    202 => "Accepted",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    500 => "Internal Server Error",
                    503 => "Service Unavailable",
                    _ => panic!("unsupported test response status {status}"),
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        (base_url, requests, handle)
    }

    fn client_against(base_url: Url) -> (BmcClient, Arc<AtomicUsize>) {
        client_against_with_metrics(base_url, None)
    }

    #[tokio::test]
    async fn chassis_reads_tolerate_malformed_uuid_strings() {
        use axum::extract::OriginalUri;
        use axum::routing::get;
        use axum::{Json, Router};
        use bmc_mock::test_support::serve_https;
        use nv_redfish::schema::chassis::Chassis;
        use nv_redfish::schema::computer_system::ComputerSystem;
        use serde_json::json;

        let root: Value = serde_json::from_str(SERVICE_ROOT_BODY).expect("valid service root");
        let mut root = root.as_object().expect("service root object").clone();
        root.remove("Vendor");
        root.remove("Product");
        root.insert(
            "Chassis".into(),
            json!({ "@odata.id": "/redfish/v1/Chassis" }),
        );
        root.insert(
            "ProtocolFeaturesSupported".into(),
            json!({ "ExpandQuery": { "NoLinks": true } }),
        );
        let chassis = json!({
            "@odata.id": "/redfish/v1/Chassis/1",
            "@odata.type": "#Chassis.v1_22_0.Chassis",
            "Id": "1",
            "Name": "Chassis 1",
            "ChassisType": "RackMount",
            "ThermalSubsystem": { "@odata.id": "/redfish/v1/Chassis/1/ThermalSubsystem" },
            "UUID": "N/A",
        });
        let collection = json!({
            "@odata.id": "/redfish/v1/Chassis",
            "@odata.type": "#ChassisCollection.ChassisCollection",
            "Name": "Chassis collection",
            "Members": [chassis.clone()],
        });
        let mut wrong_type = chassis.clone();
        wrong_type["@odata.id"] = json!("/redfish/v1/Chassis/2");
        wrong_type["UUID"] = json!(42);
        let app = Router::new()
            .route("/redfish/v1", get(|| async { Json(root) }))
            .route(
                "/redfish/v1/Chassis",
                get(|OriginalUri(uri): OriginalUri| async move {
                    assert_eq!(uri.query(), Some("$expand=."));
                    Json(collection)
                }),
            )
            .route("/redfish/v1/Chassis/1", get(|| async { Json(chassis) }))
            .route("/redfish/v1/Chassis/2", get(|| async { Json(wrong_type) }))
            .route(
                "/redfish/v1/Systems/1",
                get(|| async {
                    Json(json!({
                        "@odata.id": "/redfish/v1/Systems/1",
                        "@odata.type": "#ComputerSystem.v1_19_0.ComputerSystem",
                        "Id": "1",
                        "Name": "Computer system",
                        "UUID": "N/A",
                    }))
                }),
            );
        let (_server, base_url) = serve_https("chassis-uuid", app);
        let (client, _) = client_against(base_url);
        let client = Arc::new(client);

        let (_, logs) = capture_logs_async(async {
            let root = nv_redfish::ServiceRoot::new(client.clone())
                .await
                .expect("read service root");
            let members = root
                .chassis()
                .await
                .expect("read expanded chassis collection")
                .expect("chassis collection exists")
                .members()
                .await
                .expect("decode expanded chassis");
            assert_eq!(members.len(), 1);
            let standalone = client
                .get::<Chassis>(&"/redfish/v1/Chassis/1".to_string().into())
                .await
                .expect("decode standalone chassis");
            for chassis in [members[0].raw(), standalone] {
                assert_eq!(chassis.uuid, Some(None));
                assert_eq!(
                    chassis
                        .thermal_subsystem
                        .as_ref()
                        .map(|link| link.id().to_string()),
                    Some("/redfish/v1/Chassis/1/ThermalSubsystem".to_string())
                );
            }
        })
        .await;
        let warnings: Vec<_> = logs
            .iter()
            .filter(|log| log.message == "Ignoring malformed optional chassis UUID")
            .collect();
        assert_eq!(warnings.len(), 2);
        for log in warnings {
            assert_eq!(log.level, tracing::Level::WARN);
            assert_eq!(log.field("resource_uri"), Some("/redfish/v1/Chassis/1"));
            assert_eq!(log.field("field"), Some("UUID"));
        }

        let bad_chassis = client
            .get::<Chassis>(&"/redfish/v1/Chassis/2".to_string().into())
            .await
            .expect_err("a numeric chassis UUID is a schema type error");
        let bad_system = client
            .get::<ComputerSystem>(&"/redfish/v1/Systems/1".to_string().into())
            .await
            .expect_err("the chassis repair must not normalize a ComputerSystem UUID");
        for error in [bad_chassis, bad_system] {
            assert!(matches!(
                bmc_source_error(&error),
                Some(BmcError::JsonError(error)) if error.path().to_string() == "UUID"
            ));
        }
    }

    fn client_against_with_metrics(
        base_url: Url,
        bmc_latency_metrics: Option<Arc<BmcLatencyMetrics>>,
    ) -> (BmcClient, Arc<AtomicUsize>) {
        let (provider, provider_calls) = CountingProvider::new(
            BmcCredentials::SessionToken {
                token: "t".to_string(),
            },
            None,
        );
        // `bmc_url` returns a proxy URL verbatim, so this points the client at
        // the local server over plain HTTP without needing TLS.
        let bmc_latency_instrumentation = bmc_latency_metrics.map(|metrics| {
            BmcLatencyInstrumentation::new(
                metrics,
                BmcLatencyEndpointLabels::new(
                    Some("fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg".to_string()),
                    Some("rack-1".to_string()),
                ),
            )
        });
        let client = test_bmc(
            reqwest(),
            test_addr(),
            provider,
            Some(base_url),
            10,
            bmc_latency_instrumentation,
        )
        .expect("constructor ok");
        (client, provider_calls)
    }

    fn bmc_latency_metrics(prefix: &str) -> (Registry, Arc<BmcLatencyMetrics>) {
        bmc_latency_metrics_with_attributes(prefix, &BmcLatencyAttribute::ATTRIBUTES)
    }

    fn bmc_latency_metrics_with_attributes(
        prefix: &str,
        attributes: &[BmcLatencyAttribute],
    ) -> (Registry, Arc<BmcLatencyMetrics>) {
        let registry = Registry::new();
        let metrics = Arc::new(
            BmcLatencyMetrics::new_with_attributes(&registry, prefix, attributes)
                .expect("BMC latency metrics register"),
        );
        (registry, metrics)
    }

    fn render_metrics(registry: &Registry) -> String {
        let encoder = TextEncoder::new();
        let mut buffer = Vec::new();
        encoder
            .encode(&registry.gather(), &mut buffer)
            .expect("metrics encode");
        String::from_utf8(buffer).expect("prometheus text is UTF-8")
    }

    fn assert_bmc_latency_series(metrics: &str, labels: &[&str]) {
        assert!(
            metrics.lines().any(|line| {
                line.starts_with("test_health_bmc_latency_ms_bucket")
                    && labels.iter().all(|label| line.contains(label))
            }),
            "missing BMC latency series with labels {labels:?}; metrics:
{metrics}",
        );
    }

    #[tokio::test]
    async fn stream_events_preserves_ids_across_auth_retry_and_records_handshakes() {
        use axum::Router;
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::get;
        use bmc_mock::test_support::serve_https;
        use futures::StreamExt;
        use serde_json::Value;

        tokio::time::timeout(Duration::from_secs(10), async {
            struct RotatingProvider(AtomicUsize);

            impl CredentialProvider for RotatingProvider {
                fn fetch_credentials<'a>(
                    &'a self,
                    _endpoint: &'a BmcAddr,
                ) -> BoxFuture<'a, Result<BmcCredentials, HealthError>> {
                    let token = if self.0.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                        "stale-token"
                    } else {
                        "fresh-token"
                    };

                    Box::pin(async move {
                        Ok(BmcCredentials::SessionToken {
                            token: token.into(),
                        })
                    })
                }
            }

            let provider = Arc::new(RotatingProvider(AtomicUsize::new(0)));
            let requests = Arc::new(StdMutex::new(Vec::new()));
            let captured_requests = Arc::clone(&requests);
            let (registry, metrics) = bmc_latency_metrics("test_health");

            let app = Router::new().route(
                "/events",
                get(move |headers: HeaderMap| {
                    let token = headers.get("x-auth-token").cloned();
                    let cursor = headers.get("last-event-id").cloned();
                    captured_requests
                        .lock()
                        .unwrap()
                        .push((token.clone(), cursor));

                    async move {
                        if token.as_ref().and_then(|value| value.to_str().ok())
                            != Some("fresh-token")
                        {
                            return (StatusCode::UNAUTHORIZED, "stale-token rejected")
                                .into_response();
                        }

                        (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            "id: 42\ndata: {\"Message\":\"probe\"}\n\ndata: invalid-json\n\n",
                        )
                            .into_response()
                    }
                }),
            );
            let (mut server, base_url) = serve_https("health-sse-auth", app);

            let client = test_bmc(
                reqwest(),
                test_addr(),
                provider.clone(),
                Some(base_url),
                10,
                Some(BmcLatencyInstrumentation::new(
                    metrics,
                    BmcLatencyEndpointLabels::new(None, None),
                )),
            )
            .expect("client builds");

            let mut stream = client
                .stream_events::<Value>("/events", Some("41"))
                .await
                .expect("authentication retry opens stream");

            let handshake_metrics = render_metrics(&registry);

            let event = stream
                .next()
                .await
                .expect("event exists")
                .expect("event decodes");

            let error = stream
                .next()
                .await
                .expect("malformed frame exists")
                .expect_err("malformed frame fails decoding");

            assert_eq!(event.last_event_id.as_deref(), Some("42"));
            assert_eq!(event.data["Message"], "probe");

            assert!(matches!(
                bmc_source_error(&error),
                Some(BmcError::JsonError(_))
            ));

            assert_eq!(provider.0.load(AtomicOrdering::SeqCst), 2);

            assert_eq!(
                requests.lock().unwrap().as_slice(),
                &[
                    (
                        Some("stale-token".parse().unwrap()),
                        Some("41".parse().unwrap())
                    ),
                    (
                        Some("fresh-token".parse().unwrap()),
                        Some("41".parse().unwrap())
                    ),
                ]
            );

            assert_eq!(render_metrics(&registry), handshake_metrics);
            assert!(!client.circuit_tripped.load(Ordering::Acquire));

            for status in ["401", "200"] {
                assert_bmc_latency_series(
                    &handshake_metrics,
                    &[
                        &format!("http_response_status_code=\"{status}\""),
                        "http_request_method=\"GET\"",
                        "http_path=\"/events\"",
                    ],
                );
            }

            drop(stream);
            server.stop().await.expect("server stops");
        })
        .await
        .expect("SSE adapter test completes within its deadline");
    }

    #[tokio::test]
    async fn bmc_latency_metric_records_status_method_path_and_identity() {
        let (registry, metrics) = bmc_latency_metrics("test_health");
        let (base_url, requests, server) =
            spawn_scripted_http_server(vec![(200, SERVICE_ROOT_BODY), (200, SERVICE_ROOT_BODY)]);
        let (client, _provider_calls) = client_against_with_metrics(base_url, Some(metrics));

        let root = client
            .get::<nv_redfish::schema::service_root::ServiceRoot>(&ODataId::service_root())
            .await
            .expect("service root response decodes");
        assert_eq!(
            root.vendor.as_ref().and_then(Option::as_deref),
            Some("NVIDIA")
        );

        // The HTTP wrapper observes before the BmcClient sees the decoded
        // ServiceRoot, so the first ServiceRoot request seeds identity and the
        // next upstream request carries it as metric labels.
        client
            .get::<nv_redfish::schema::service_root::ServiceRoot>(&ODataId::service_root())
            .await
            .expect("second service root response decodes");
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 2);

        let metrics = render_metrics(&registry);
        assert!(metrics.contains("# HELP test_health_bmc_latency_ms"));
        assert_bmc_latency_series(
            &metrics,
            &[
                "http_response_status_code=\"200\"",
                "http_request_method=\"GET\"",
                "http_path=\"/redfish/v1\"",
                "server_address=\"10.0.0.1\"",
                "url_scheme=\"https\"",
                "bmc_vendor=\"NVIDIA\"",
                "bmc_model=\"GB200 BMC\"",
                "entity_type=\"ServiceRoot\"",
                "machine_id=\"fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg\"",
                "rack_id=\"rack-1\"",
            ],
        );
        server.join().expect("test server thread");
    }

    #[tokio::test]
    async fn bmc_latency_metric_records_http_error_status() {
        let (registry, metrics) = bmc_latency_metrics("test_health");
        let (base_url, _requests, server) = spawn_scripted_http_server(vec![(503, "{}")]);
        let (client, _provider_calls) = client_against_with_metrics(base_url, Some(metrics));

        client
            .get::<TestEntity>(&ODataId::service_root())
            .await
            .expect_err("503 must surface to the caller");

        let metrics = render_metrics(&registry);
        assert_bmc_latency_series(
            &metrics,
            &[
                "http_response_status_code=\"503\"",
                "http_request_method=\"GET\"",
                "http_path=\"/redfish/v1\"",
                "server_address=\"10.0.0.1\"",
                "url_scheme=\"https\"",
                "bmc_vendor=\"unknown\"",
                "bmc_model=\"unknown\"",
                "entity_type=\"TestEntity\"",
                "machine_id=\"fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg\"",
                "rack_id=\"rack-1\"",
            ],
        );
        server.join().expect("test server thread");
    }

    #[tokio::test]
    async fn selected_sensor_interrupted_response_preserves_transfer_cause() {
        use std::error::Error;

        use tokio::io::{AsyncBufReadExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();

        let server = tokio::spawn(async move {
            let (connection, _) = listener.accept().await.unwrap();
            let mut request_line = String::new();

            BufReader::new(connection)
                .read_line(&mut request_line)
                .await
                .unwrap();

            assert!(request_line.starts_with("GET /redfish/v1/Chassis/1/Sensors/Power "));
        });

        let (client, _) = client_against(base_url);
        let id = ODataId::from("/redfish/v1/Chassis/1/Sensors/Power".to_string());

        let error = client
            .get_sensor_document(&id)
            .await
            .expect_err("server closed before responding");

        let Some(BmcError::ReqwestError(transfer)) = bmc_source_error(&error) else {
            panic!("expected a reqwest transfer error: {error:?}");
        };

        assert!(transfer.url().is_some());
        let original_cause = format!("{:?}", transfer.source().expect("transfer cause"));

        let (fault, detail) = sensor_transport_failure(error);
        let detail = detail.expect("transfer diagnostic");

        let Some(BmcError::ReqwestError(transfer)) = bmc_source_error(&detail) else {
            panic!("expected a sanitized reqwest transfer error: {detail:?}");
        };

        let preserved_cause = format!("{:?}", transfer.source().expect("preserved transfer cause"));

        assert_eq!(fault, TransportFault::Transfer);
        assert!(transfer.url().is_none());
        assert_eq!(preserved_cause, original_cause);

        server.await.unwrap();
    }

    #[tokio::test]
    async fn selected_sensor_preserves_redacted_redirect_cause() {
        const SENSOR: &str = "/redfish/v1/Chassis/1/Sensors/Power";

        let router = axum::Router::new().route(
            SENSOR,
            axum::routing::get(|| async {
                (
                    http::StatusCode::FOUND,
                    [(header::LOCATION, "http://127.0.0.1:1/")],
                )
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let (client, _) = client_against(base_url);

        let error = client
            .get_sensor_document(&ODataId::from(SENSOR.to_owned()))
            .await
            .expect_err("cross-origin redirect must fail");

        let (fault, detail) = sensor_transport_failure(error);
        let diagnostic = format!("{:?}", detail.expect("redirect diagnostic"));

        assert_eq!(fault, TransportFault::Redirect);
        assert!(diagnostic.contains("cross-origin redirects are not allowed"));
        assert!(!diagnostic.contains("http://"));

        server.abort();
    }

    #[tokio::test]
    async fn selected_sensor_reports_an_invalid_cached_header_safely() {
        const SENSOR_PATH: &str = "/redfish/v1/Chassis/1/Sensors/Power";

        const SENSOR: &str = r#"{
            "@odata.id": "/redfish/v1/Chassis/1/Sensors/Power",
            "@odata.etag": "invalid\nfixture-etag",
            "Id": "Power",
            "Name": "Power"
        }"#;

        let (base_url, requests, server) = spawn_scripted_http_server(vec![(200, SENSOR)]);
        let (client, _) = client_against(base_url);
        let id = ODataId::from(SENSOR_PATH.to_owned());

        client.get_sensor_document(&id).await.expect("cache sensor");

        let error = client
            .get_sensor_document(&id)
            .await
            .expect_err("the cached ETag cannot be used as an HTTP header");

        let (fault, detail) = sensor_transport_failure(error);

        assert_eq!(fault, TransportFault::Client);

        assert!(matches!(
            detail,
            Some(HealthError::GenericError(message))
                if message == "Redfish request contained an invalid HTTP header value"
        ));

        assert_eq!(requests.load(AtomicOrdering::SeqCst), 1);
        server.join().expect("test server thread");
    }

    #[tokio::test]
    async fn sensor_source_document_keeps_sensor_latency_labels() {
        const SENSOR: &str = r##"{
          "@odata.id": "/redfish/v1/Chassis/1/Sensors/Power",
          "@odata.type": "#Sensor.v1_2_0.Sensor",
          "Id": "Power", "Name": "Power", "PhysicalContext": "GPU"
        }"##;

        let (registry, metrics) = bmc_latency_metrics("test_health");

        let (base_url, requests, server) = spawn_scripted_http_server(vec![
            (200, SENSOR),
            (200, "{}"),
            (200, "{"),
            (403, "{}"),
            (403, "{}"),
        ]);

        let (client, _) = client_against_with_metrics(base_url, Some(metrics));
        let id = ODataId::from("/redfish/v1/Chassis/1/Sensors/Power".to_string());

        let assert_latency_count = |status, count| {
            let metrics = render_metrics(&registry);
            let status_label = format!("http_response_status_code=\"{status}\"");
            let sample_count = format!("}} {count}");

            assert!(
                metrics.lines().any(|line| {
                    line.starts_with("test_health_bmc_latency_ms_count{")
                        && line.contains("entity_type=\"Sensor\"")
                        && line.contains("http_path=\"/redfish/v1/Chassis/1/Sensors/Power\"")
                        && line.contains(&status_label)
                        && line.ends_with(&sample_count)
                }),
                "expected {count} Sensor observations for {status}; metrics:\n{metrics}"
            );
        };

        let document = client
            .get_sensor_document(&id)
            .await
            .expect("sensor document");

        assert_latency_count("200", 1);

        let error = client
            .get_sensor_document(&id)
            .await
            .expect_err("invalid Sensor shape");

        assert_latency_count("unknown", 1);

        let malformed = client
            .get_sensor_document(&id)
            .await
            .expect_err("invalid JSON");

        assert_latency_count("unknown", 2);

        let forbidden = client
            .get_sensor_document(&id)
            .await
            .expect_err("the selected sensor is forbidden");

        assert_latency_count("200", 1);
        assert_latency_count("403", 2);

        assert_eq!(
            document,
            serde_json::from_str::<serde_json::Value>(SENSOR).unwrap()
        );

        let (fault, detail) = sensor_transport_failure(error);

        assert_eq!(fault, TransportFault::Body);
        assert!(matches!(detail, Some(HealthError::GenericError(_))));

        let (fault, detail) = sensor_transport_failure(malformed);
        let detail = detail.expect("JSON parser diagnostic");

        assert_eq!(fault, TransportFault::Body);

        assert!(matches!(
            bmc_source_error(&detail),
            Some(BmcError::DecodeError(error)) if error.is_eof() && (error.line(), error.column()) == (1, 1)
        ));

        let (fault, detail) = sensor_transport_failure(forbidden);

        assert_eq!(fault, TransportFault::Status(403));
        assert!(detail.is_none());
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 5);

        server.join().expect("test server thread");
    }

    #[tokio::test]
    async fn bmc_latency_metric_uses_configured_attributes_only() {
        let (registry, metrics) = bmc_latency_metrics_with_attributes(
            "test_health",
            &[
                BmcLatencyAttribute::HttpResponseStatusCode,
                BmcLatencyAttribute::ServerAddress,
                BmcLatencyAttribute::UrlScheme,
            ],
        );
        let (base_url, _requests, server) =
            spawn_scripted_http_server(vec![(200, SERVICE_ROOT_BODY)]);
        let (client, _provider_calls) = client_against_with_metrics(base_url, Some(metrics));

        client
            .get::<nv_redfish::schema::service_root::ServiceRoot>(&ODataId::service_root())
            .await
            .expect("service root response decodes");

        let metrics = render_metrics(&registry);
        assert_bmc_latency_series(
            &metrics,
            &[
                "http_response_status_code=\"200\"",
                "server_address=\"10.0.0.1\"",
                "url_scheme=\"https\"",
            ],
        );
        assert!(!metrics.contains("http_request_method="));
        assert!(!metrics.contains("http_path="));
        assert!(!metrics.contains("bmc_vendor="));
        assert!(!metrics.contains("bmc_model="));
        assert!(!metrics.contains("entity_type="));
        assert!(!metrics.contains("machine_id="));
        assert!(!metrics.contains("rack_id="));
        server.join().expect("test server thread");
    }

    #[tokio::test]
    async fn task_poll_refreshes_credentials_and_records_pending_and_completed_responses() {
        let (registry, metrics) = bmc_latency_metrics("test_health");

        let (base_url, requests, server) =
            spawn_scripted_http_server(vec![(401, "{}"), (202, ""), (200, ENTITY_BODY)]);

        let (client, provider_calls) = client_against_with_metrics(base_url, Some(metrics));
        let id = ODataId::from("/redfish/v1/TaskService/TaskMonitors/1".to_string());

        let pending = client.poll::<TestEntity>(&id).await.unwrap();

        let ModificationResponse::Task(task) = pending else {
            panic!("202 must preserve the pending task");
        };

        assert_eq!(task.location.0, id);
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 2);
        assert_eq!(provider_calls.load(AtomicOrdering::SeqCst), 2);

        let completed = client.poll::<TestEntity>(&id).await.unwrap();

        let ModificationResponse::Entity(entity) = completed else {
            panic!("200 must return the completed entity");
        };

        assert_eq!(entity.odata_id().to_string(), "/redfish/v1");
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 3);

        let metrics = render_metrics(&registry);

        for status in ["401", "202", "unknown"] {
            assert_bmc_latency_series(
                &metrics,
                &[
                    &format!("http_response_status_code=\"{status}\""),
                    "http_request_method=\"GET\"",
                    "http_path=\"/redfish/v1/TaskService/TaskMonitors/1\"",
                ],
            );
        }

        server.join().unwrap();
    }

    #[tokio::test]
    async fn task_poll_does_not_infer_completion_status_from_response_shape() {
        use axum::Router;
        use axum::http::StatusCode;
        use axum::routing::get;

        let cases = [
            (
                "entity from location",
                StatusCode::NO_CONTENT,
                Some("/redfish/v1"),
            ),
            ("empty completion", StatusCode::OK, None),
        ];

        for (scenario, status, location) in cases {
            let (registry, metrics) = bmc_latency_metrics("test_health");

            let app = Router::new().route(
                "/task",
                get(move || async move {
                    let mut headers = HeaderMap::new();

                    if let Some(location) = location {
                        headers.insert(header::LOCATION, location.parse().unwrap());
                    }

                    (status, headers, "")
                }),
            );

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await });

            let (client, _) = client_against_with_metrics(
                Url::parse(&format!("http://{address}")).unwrap(),
                Some(metrics),
            );

            let result = client
                .poll::<TestEntity>(&ODataId::from("/task".to_string()))
                .await
                .unwrap();

            match (result, location) {
                (ModificationResponse::Entity(entity), Some(location)) => {
                    assert_eq!(entity.odata_id().to_string(), location, "{scenario}");
                }
                (ModificationResponse::Empty, None) => {}
                _ => panic!("{scenario}: unexpected polling response"),
            }

            let metrics = render_metrics(&registry);

            assert_bmc_latency_series(
                &metrics,
                &[
                    "http_response_status_code=\"unknown\"",
                    "http_request_method=\"GET\"",
                    "http_path=\"/task\"",
                ],
            );

            assert!(
                !metrics.contains("http_response_status_code=\"200\""),
                "{scenario}"
            );

            assert!(
                !metrics.contains("http_response_status_code=\"204\""),
                "{scenario}"
            );

            server.abort();

            assert!(server.await.unwrap_err().is_cancelled());
        }
    }

    #[test]
    fn bmc_error_classification_preserves_wrapped_bmc_errors() {
        use carbide_test_support::{Check, check_values};
        use nv_redfish::core::{BmcError as _, BmcErrorClass};

        let cases = [
            Check {
                scenario: "server error",
                input: HealthError::from(bmc_status_error(http::StatusCode::SERVICE_UNAVAILABLE)),
                expect: BmcErrorClass::HttpResponse { status: 503 },
            },
            Check {
                scenario: "nested authentication error",
                input: HealthError::BmcError(Box::new(HealthError::from(bmc_status_error(
                    http::StatusCode::UNAUTHORIZED,
                )))),
                expect: BmcErrorClass::HttpResponse { status: 401 },
            },
            Check {
                scenario: "response parse error",
                input: HealthError::from(BmcError::DecodeError(
                    serde_json::from_str::<bool>("invalid").unwrap_err(),
                )),
                expect: BmcErrorClass::ResponseParse,
            },
            Check {
                scenario: "unclassified error",
                input: HealthError::GenericError("unclassified failure".to_string()),
                expect: BmcErrorClass::Other,
            },
        ];

        check_values(cases, |error| error.error_class());
    }

    #[tokio::test]
    async fn static_file_rotation_replays_after_authentication_failure() {
        use base64::Engine;

        use crate::static_credentials::test_support::{
            provider_for_credentials_file, wait_for_password, write_credentials,
        };

        let recorded = Arc::new(StdMutex::new(Vec::new()));
        let captured = recorded.clone();
        let router = axum::Router::new().route(
            "/redfish/v1",
            axum::routing::get(move |headers: HeaderMap| {
                let captured = captured.clone();
                async move {
                    let mut captured = captured.lock().unwrap();
                    captured.push(headers[header::AUTHORIZATION].to_str().unwrap().to_owned());
                    let status = if captured.len() == 2 {
                        axum::http::StatusCode::UNAUTHORIZED
                    } else {
                        axum::http::StatusCode::OK
                    };
                    (
                        status,
                        axum::Json(serde_json::json!({"@odata.id": "/redfish/v1"})),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let password = dir.path().join("password");
        write_credentials(&password, "first");
        let addr = test_addr();
        let provider = provider_for_credentials_file(addr.clone(), password.clone()).await;
        let client = test_bmc(
            reqwest(),
            addr.clone(),
            provider.clone(),
            Some(base_url),
            0,
            None,
        )
        .unwrap();
        client
            .get::<TestEntity>(&ODataId::service_root())
            .await
            .unwrap();
        write_credentials(&password, "second");
        wait_for_password(&*provider, &addr, "second").await;
        client
            .get::<TestEntity>(&ODataId::service_root())
            .await
            .unwrap();
        assert_eq!(
            *recorded.lock().unwrap(),
            ["admin:first", "admin:first", "admin:second"].map(|value| {
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD.encode(value)
                )
            })
        );
        server.abort();
    }

    #[tokio::test]
    async fn public_read_replays_over_the_wire_after_a_401() {
        // The helper-level tests above pin the retry logic; this one pins the
        // wiring, end to end over real HTTP. Without it, reverting `get` to the
        // old non-retrying body would leave every other test in this file
        // passing. See NVBug 6506008.
        let (base_url, requests, server) =
            spawn_scripted_http_server(vec![(401, "{}"), (200, ENTITY_BODY)]);
        let (client, provider_calls) = client_against(base_url);

        let entity = client
            .get::<TestEntity>(&ODataId::service_root())
            .await
            .map(|entity| entity.odata_id().to_string());

        assert_eq!(
            entity.as_deref().ok(),
            Some("/redfish/v1"),
            "the read must succeed on the replay after the refresh: {entity:?}"
        );
        assert_eq!(
            requests.load(AtomicOrdering::SeqCst),
            2,
            "the 401 must be replayed on the wire, not just refreshed"
        );
        assert_eq!(
            provider_calls.load(AtomicOrdering::SeqCst),
            2,
            "initial fetch plus one refresh"
        );
        server.join().expect("test server thread");
    }

    #[tokio::test]
    async fn public_mutating_call_does_not_replay_after_a_401() {
        // The read-only boundary is a safety property, not just a comment: a
        // replayed write could apply twice.
        let (base_url, requests, server) = spawn_scripted_http_server(vec![(401, "{}")]);
        let (client, provider_calls) = client_against(base_url);

        let result = client.delete::<TestEntity>(&ODataId::service_root()).await;

        assert!(result.is_err(), "the 401 must surface to the caller");
        assert_eq!(
            requests.load(AtomicOrdering::SeqCst),
            1,
            "a mutating call must never be replayed"
        );
        assert_eq!(
            provider_calls.load(AtomicOrdering::SeqCst),
            2,
            "a rejected write refreshes credentials without replaying"
        );
        server.join().expect("test server thread");
    }
}
