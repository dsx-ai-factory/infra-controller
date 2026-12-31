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
use std::io;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use carbide_http_connector::connector::CarbideHttpConnector;
use carbide_http_connector::resolver::{CarbideResolver, CarbideResolverOpts};
use carbide_tls::client_config::{ClientCert, SocksProxy};
use carbide_tls::dummy_tls_verifier::DummyTlsVerifier;
use eyre::Result;
use hickory_resolver::config::ResolverConfig;
use hyper_util::client::legacy;
use hyper_util::rt::TokioTimer;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ClientConfig, RootCertStore};
use tonic::body::Body;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::Uri;
use tower::ServiceExt;
use tower::util::BoxCloneService;
use tryhard::backoff_strategies::FixedBackoff;
use tryhard::{NoOnRetry, RetryFutureConfig};
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::carbide_tls_client::ConfigurationError::CouldNotReadRootCa;
use crate::forge::VersionRequest;
use crate::forge_resolver::resolver::ResolverError;
use crate::node_jwt::{BearerAuthService, NodeJwtMinter, NodeTokenProvider};
use crate::protos::forge::forge_client::ForgeClient;
use crate::protos::nmx_c::nmx_controller_client::NmxControllerClient;
use crate::{forge_resolver, protos};

/// Formats an error as `"{top}: {root}"` using the deepest source in its chain,
/// since `Display` alone doesn't walk `source()` and would hide the root cause.
fn format_error_chain<E: std::error::Error + ?Sized>(err: &E) -> String {
    // Bound the walk so a cyclic or pathologically deep `source()` chain can't hang us.
    let max_depth = 16;
    let out = err.to_string();
    let source = std::iter::successors(err.source(), |e| e.source())
        .take(max_depth)
        .last()
        .map(|e| e.to_string())
        .unwrap_or_else(|| out.clone());

    if out != source {
        format!("{out}: {source}")
    } else {
        out
    }
}

/// Concrete, non-trait-object wrapper around a transport-level `tower::BoxError` (which includes
/// a request having hit `REQUEST_TIMEOUT`). `CarbideClientT`/`NmxCClientT` carry this as their
/// `BoxCloneService` error type instead of a bare `tower::BoxError` (`Box<dyn Error + Send +
/// Sync>`) alias, because that raw trait-object alias trips a known rustc/async_trait HRTB
/// inference bug ("implementation of `From` is not general enough", rust-lang/rust#102211) in
/// every `#[async_trait]` fn that returns `Result<CarbideClientT, _>` (e.g.
/// `ConnectionProvider::provide_connection`). A concrete newtype sidesteps it.
#[derive(Debug)]
pub struct TransportError(tower::BoxError);

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for TransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // The wrapped error itself, not its own source -- skipping straight to
        // `self.0.source()` would hide `self.0` from any downstream source-chain walk (e.g.
        // tonic's `Status::try_from_error`, which downcasts each link looking for a nested
        // `tonic::Status` to recover its gRPC code). A transparent wrapper must expose what it
        // wraps as the very next link, not jump past it.
        Some(&*self.0)
    }
}

impl From<tower::BoxError> for TransportError {
    fn from(e: tower::BoxError) -> Self {
        Self(e)
    }
}

pub type NmxCClientT = NmxControllerClient<
    BoxCloneService<hyper::Request<Body>, hyper::Response<Body>, TransportError>,
>;

pub type CarbideClientT =
    ForgeClient<BoxCloneService<hyper::Request<Body>, hyper::Response<Body>, TransportError>>;

/// HTTP/2 GETs confined to one configured Core origin.
///
/// `get` accepts only a path and query, so a firmware source cannot redirect
/// the client's certificate or node-auth token to a different authority.
/// Responses are returned unchanged, including redirects; callers must bound
/// response-body consumption separately from the transport's header deadline.
pub struct CarbideHttpClient {
    origin: Uri,
    service: BoxCloneService<hyper::Request<Body>, hyper::Response<Body>, TransportError>,
}

impl CarbideHttpClient {
    /// Sends one GET to the configured scheme and authority without following
    /// redirects. The supplied path cannot replace that authenticated origin.
    pub async fn get(
        &mut self,
        path: PathAndQuery,
    ) -> Result<hyper::Response<Body>, TransportError> {
        let uri = Uri::builder()
            .scheme(
                self.origin
                    .scheme()
                    .cloned()
                    .ok_or_else(|| TransportError("core HTTP origin has no scheme".into()))?,
            )
            .authority(
                self.origin
                    .authority()
                    .cloned()
                    .ok_or_else(|| TransportError("core HTTP origin has no authority".into()))?,
            )
            .path_and_query(path)
            .build()
            .map_err(|error| TransportError(error.into()))?;
        let request = hyper::Request::get(uri)
            .body(Body::empty())
            .map_err(|error| TransportError(error.into()))?;
        self.service.clone().oneshot(request).await
    }
}

/// Default ceiling on connection acquisition + time-to-response-headers for a Core HTTP/2
/// request, applied at the transport layer so a connection that's accepted but never answered
/// can't block a caller (and its admission-retry budget) forever. Overridable via
/// [`CarbideClientConfig::request_timeout`] for callers that need to exceed it (e.g. a
/// server-side `pending_timeout` configured above this default -- see that field's doc comment).
///
/// Doesn't bound the body/trailer phase after headers arrive, and the HTTP/2 keepalive PING
/// above doesn't either: PING is connection-scoped, so a peer can keep acking it while one
/// individual gRPC stream on that connection stalls after sending its headers. Set comfortably
/// above the largest admission-retry cumulative backoff used anywhere in admin-cli (120s) and
/// above legitimate large-batch call latency, so it should never fire against a healthy,
/// just-slow server.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

pub const DEFAULT_DOMAIN: &str = "forge.local";

const VRF_NAME: &str = "mgmt";

#[derive(Clone, Debug, Default)]
pub struct CarbideClientConfig {
    pub root_ca_path: String,
    pub client_cert: Option<ClientCert>,
    pub enforce_tls: bool,
    #[cfg(feature = "test-support")]
    pub suppress_insecure_tls_warning: bool,
    pub use_mgmt_vrf: bool,
    pub max_decoding_message_size: Option<usize>,
    /// Overrides [`REQUEST_TIMEOUT`]. `None` (the default) keeps the built-in ceiling. Exists
    /// because `api_admission_control.pending_timeout` (`crates/api-core/src/cfg`) has no
    /// enforced upper bound -- an operator can legally configure a server-side admission wait
    /// longer than the client's default transport timeout, which would otherwise cancel the
    /// call before the server's own deadline.
    ///
    /// [`CarbideClientConfig::new`] seeds this from `FORGE_CLIENT_REQUEST_TIMEOUT_SECS` (whole
    /// seconds; zero and non-numeric values are rejected -- logged and ignored, falling back to
    /// [`REQUEST_TIMEOUT`] -- since a zero timeout would fail every request immediately). A
    /// value assigned directly to this field after construction takes precedence over the
    /// environment, same as every other knob on this struct.
    pub request_timeout: Option<Duration>,
    pub socks_proxy: Option<SocksProxy>,
    pub connect_retries_max: Option<u32>,
    pub connect_retries_interval: Option<Duration>,
    /// Optional node-auth token provider (issue #355). When set, each request
    /// carries an `Authorization: Bearer <jwt>` — either self-signed with the
    /// client certificate's own private key ([`NodeJwtMinter`]) or fetched
    /// from the dpu-agent's local API (`SocketTokenSource`). Independent of
    /// mTLS: the channel may present a client cert, a token, or both.
    pub node_token_provider: Option<Arc<dyn NodeTokenProvider>>,
    /// Fail the connection when the configured client certificate or key
    /// does not load, instead of connecting without a client certificate.
    /// Off by default. See [`CarbideClientConfig::require_client_cert`].
    pub require_client_cert: bool,
}

impl CarbideClientConfig {
    pub fn new(root_ca_path: String, client_cert: Option<ClientCert>) -> Self {
        let mut disabled = std::env::var("DISABLE_TLS_ENFORCEMENT").is_ok();
        if client_cert.is_none() {
            disabled = true;
        }
        let max_decoding_message_size = std::env::var("TONIC_MAX_DECODING_MESSAGE_SIZE")
            .ok()
            .and_then(|ms| ms.parse::<usize>().ok());
        let request_timeout = std::env::var("FORGE_CLIENT_REQUEST_TIMEOUT_SECS")
            .ok()
            .and_then(|raw| match raw.parse::<u64>() {
                Ok(secs) if secs > 0 => Some(Duration::from_secs(secs)),
                _ => {
                    tracing::warn!(
                        env_var = "FORGE_CLIENT_REQUEST_TIMEOUT_SECS",
                        value = %raw,
                        default_secs = REQUEST_TIMEOUT.as_secs(),
                        "ignoring invalid request timeout override, a zero or malformed value \
                         would fail every request immediately"
                    );
                    None
                }
            });

        Self {
            root_ca_path,
            client_cert,
            enforce_tls: !disabled,
            #[cfg(feature = "test-support")]
            suppress_insecure_tls_warning: false,
            use_mgmt_vrf: false,
            max_decoding_message_size,
            request_timeout,
            socks_proxy: None,

            // Default connect retry configuration to start.
            // We can change this if needed, or just make it
            // easier to set at initialization time (callers
            // can also call set_connect_retries_max and
            // set_connect_retries_interval on the CarbideHttpConnector
            // to override).
            //
            // TODO(chet): Really, what would be nice here is,
            // when I go and clean up the previous retry_build
            // stuff, to leverage the prevalance of ApiConfig
            // across the codebase (which has a RetryConfig), and
            // leverage that as the driver for this config, which
            // was the point anyway. It'l be cleaner as a separate
            // MR though, I think.
            connect_retries_max: Some(3),
            connect_retries_interval: Some(Duration::from_secs(20)),
            node_token_provider: None,
            require_client_cert: false,
        }
    }

    /// The configured request timeout, or the default client ceiling.
    pub fn effective_request_timeout(&self) -> Duration {
        self.request_timeout.unwrap_or(REQUEST_TIMEOUT)
    }

    /// Restores server-certificate validation on a config built without a
    /// client certificate.
    ///
    /// [`CarbideClientConfig::new`] disables TLS enforcement whenever
    /// `client_cert` is `None`, which predates node-auth: back then "no client
    /// cert" meant "no credentials at all", and such callers were not expected
    /// to reach the API over verified TLS. A node-token client does hold
    /// credentials — a bearer JWT brokered by the dpu-agent (issue #355) — and
    /// must still authenticate the server against `root_ca_path` rather than
    /// fall back to [`DummyTlsVerifier`]. Callers that never opt in keep the
    /// previous behavior.
    ///
    /// `DISABLE_TLS_ENFORCEMENT` continues to win, so local-development
    /// overrides work the same as they do for mTLS clients.
    #[must_use]
    pub fn require_tls_enforcement(mut self) -> Self {
        self.enforce_tls = std::env::var("DISABLE_TLS_ENFORCEMENT").is_err();
        self
    }

    /// Makes every connection present the configured client certificate.
    /// The certificate and key are read each time a client is built, and by
    /// default a pair that does not load builds a client that connects
    /// without a client certificate. With this set, such a pair makes client
    /// construction fail instead, and plaintext `http://` URLs are refused
    /// because they carry no client certificate.
    #[must_use]
    pub fn require_client_cert(mut self) -> Self {
        self.require_client_cert = true;
        self
    }

    /// Enables node-auth JWTs: requests built from this config mint and carry
    /// short-lived bearer tokens signed with the configured client cert's key.
    /// A no-op when no client cert is configured.
    #[must_use]
    pub fn with_node_jwt(mut self) -> Self {
        self.node_token_provider = self.client_cert.as_ref().map(|client_cert| {
            NodeJwtMinter::new(client_cert.cert_path.clone(), client_cert.key_path.clone())
                as Arc<dyn NodeTokenProvider>
        });
        self
    }

    /// True if `root_ca_path` is a readable PEM file from which
    /// [`RootCertStore::add_parsable_certificates`] accepts at least one
    /// certificate, i.e. one that will populate the root store when
    /// connecting. Lets a caller decide up front whether to opt in to
    /// [`require_tls_enforcement`](Self::require_tls_enforcement) without
    /// breaking when the CA is missing or malformed.
    pub fn root_ca_is_usable(&self) -> bool {
        std::fs::read(&self.root_ca_path)
            .map(|pem| {
                let mut roots = RootCertStore::empty();
                let (added, _ignored) = roots.add_parsable_certificates(
                    rustls_pemfile::certs(&mut &pem[..]).filter_map(|cert| cert.ok()),
                );
                added > 0
            })
            .unwrap_or(false)
    }

    /// Attaches an explicit node-auth token provider — e.g. a pre-built
    /// [`NodeJwtMinter`] the caller also serves through the agent's local
    /// API, or a `SocketTokenSource` in a process that holds no key at all.
    ///
    /// Implies [`require_tls_enforcement`](Self::require_tls_enforcement).
    /// A bearer token IS the client's credential, so the server must always
    /// be authenticated before one is handed over — a token-only config
    /// (no client cert) would otherwise sit on [`DummyTlsVerifier`] and
    /// present its token to whatever answered. Enforcing it here rather than
    /// asking every caller to remember the pairing keeps the type hard to
    /// misuse; `DISABLE_TLS_ENFORCEMENT` still wins for local development.
    #[must_use]
    pub fn with_token_provider(mut self, provider: Arc<dyn NodeTokenProvider>) -> Self {
        self.node_token_provider = Some(provider);
        self.require_tls_enforcement()
    }

    /// This is required when using `ForgeTlsConfig` on a DPU to communicate with site-controller.
    /// The mgmt interface exists in the mgmt VRF. `use_mgmt_vrf` sets the
    /// `SO_BINDTODEVICE` socket option on the client socket used when performing DNS queries
    /// and establishing a TCP connection with site-controller.
    pub fn use_mgmt_vrf(self) -> Result<Self, eyre::Report> {
        let ignore_mgmt_vrf = std::env::var("IGNORE_MGMT_VRF").is_ok();

        let use_mgmt_vrf = match ignore_mgmt_vrf {
            true => {
                log::debug!("ignore_mgmt_vrf is {ignore_mgmt_vrf} not using mgmt vrf: {VRF_NAME}");
                false
            }

            false => {
                log::debug!("ignore_mgmt_vrf is {ignore_mgmt_vrf} using mgmt vrf: {VRF_NAME}");
                true
            }
        };

        let max_decoding_message_size = std::env::var("TONIC_MAX_DECODING_MESSAGE_SIZE")
            .ok()
            .and_then(|ms| ms.parse::<usize>().ok());

        let res = Self {
            use_mgmt_vrf,
            max_decoding_message_size,
            ..self
        };

        log::debug!("CarbideClientConfig {res:?}");

        Ok(res)
    }

    pub fn client_cert_expiry(&self) -> Option<i64> {
        if let Some((client_certs, _key)) = self.read_client_cert() {
            if let Some(client_public_key) = client_certs.first() {
                if let Ok((_rem, cert)) = X509Certificate::from_der(client_public_key) {
                    Some(cert.validity.not_after.timestamp())
                } else {
                    None // couldn't parse certificate to x509
                }
            } else {
                None // no cert in client certs vec
            }
        } else {
            None // no certs parsed from disk
        }
    }

    pub fn read_client_cert(
        &self,
    ) -> Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
        if let Some(client_cert) = self.client_cert.as_ref() {
            let certs = {
                let fd = match std::fs::File::open(&client_cert.cert_path) {
                    Ok(fd) => fd,
                    Err(_) => return None,
                };
                let mut buf = std::io::BufReader::new(&fd);

                let mut errors = vec![];

                let valid_certificates = rustls_pemfile::certs(&mut buf)
                    .filter_map(|result| match result {
                        Ok(v) => Some(Ok(v)),
                        Err(err) => match err.kind() {
                            std::io::ErrorKind::InvalidData => {
                                errors.push(err);
                                None
                            }
                            _ => Some(Err(err)),
                        },
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap_or_else(|err| {
                        errors.push(err);
                        vec![]
                    });

                if !errors.is_empty() {
                    tracing::warn!(error = ?errors, "Found error parsing one or more certificates");
                }

                valid_certificates
            };

            let key = {
                let fd = match std::fs::File::open(&client_cert.key_path) {
                    Ok(fd) => fd,
                    Err(_) => return None,
                };
                let mut buf = std::io::BufReader::new(&fd);

                use rustls_pemfile::Item;

                match rustls_pemfile::read_one(&mut buf) {
                    Ok(Some(item)) => match item {
                        Item::Pkcs1Key(key) => Some(key.into()),
                        Item::Pkcs8Key(key) => Some(key.into()),
                        Item::Sec1Key(key) => Some(key.into()),
                        _ => None,
                    },
                    _ => None,
                }
            };

            let key = match key {
                Some(key) => key,
                None => {
                    // tracing::error!("Rustls error: no keys?");
                    return None;
                }
            };

            Some((certs, key))
        } else {
            None
        }
    }

    pub fn socks_proxy(&mut self, socks_proxy: Option<SocksProxy>) {
        self.socks_proxy = socks_proxy;
    }
}

// RetryConfig is intended to be a generic
// set of parameters used for defining retries.
// Since the use cases right now all seem to fit
// into a fixed retry interval, this supports
// as such. If this ends up evolving into
// something where we also want exponential
// backoff, we can add it.
#[derive(Debug, Clone, Copy)]
pub struct RetryConfig {
    pub retries: u32,
    pub interval: Duration,
}

impl Default for RetryConfig {
    // default returns the default retry configuration,
    // which is 10 second intervals up to 60 times.
    // The initial use case for this was connect failures,
    // where if we're in a situation with connection
    // failures, we don't want to be overly aggressive
    // with retries (but probably want to be persistent).
    fn default() -> Self {
        Self {
            retries: 60,
            interval: Duration::from_secs(10),
        }
    }
}

// ApiConfig holds configuration used to connect
// to a given Carbide API URL, including the client
// configuration itself, as well as retry config.
#[derive(Debug, Clone, Copy)]
pub struct ApiConfig<'a> {
    pub url: &'a str,
    pub additional_urls: &'a [String],
    pub client_config: &'a CarbideClientConfig,
    pub retry_config: RetryConfig,
}

impl<'a> ApiConfig<'a> {
    // new creates a new ApiConfig, for the given
    // Carbide API URL and CarbideClientConfig, with
    // a default retry configuration.
    pub fn new(url: &'a str, client_config: &'a CarbideClientConfig) -> Self {
        Self {
            url,
            additional_urls: &[],
            client_config,
            retry_config: RetryConfig::default(),
        }
    }

    pub fn new_with_multiple_urls(
        url: &'a str,
        additional_urls: &'a [String],
        client_config: &'a CarbideClientConfig,
        retry_config: RetryConfig,
    ) -> Self {
        Self {
            url,
            additional_urls,
            client_config,
            retry_config,
        }
    }

    // with_retry_config allows a caller to set their
    // own RetryConfig beyond the default.
    pub fn with_retry_config(self, retry_config: RetryConfig) -> Self {
        Self {
            url: self.url,
            additional_urls: self.additional_urls,
            client_config: self.client_config,
            retry_config,
        }
    }

    // retry_config converts the generic RetryConfig into the
    // implementation-specific retry type, which as of now is
    // a tryhard::RetryFutureConfig.
    fn retry_config(&self) -> RetryFutureConfig<FixedBackoff, NoOnRetry> {
        RetryFutureConfig::new(self.retry_config.retries).fixed_backoff(self.retry_config.interval)
    }
}

/// Runs hyper's connection tasks outside the caller's span.
#[derive(Clone, Copy, Debug, Default)]
struct DetachedExecutor;

impl<F> hyper::rt::Executor<F> for DetachedExecutor
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    fn execute(&self, future: F) {
        tokio::spawn(future);
    }
}

#[derive(Clone, Debug)]
pub struct CarbideTlsClient<'a> {
    carbide_client_config: &'a CarbideClientConfig,
}

impl<'a> CarbideTlsClient<'a> {
    pub fn new(carbide_client_config: &'a CarbideClientConfig) -> Self {
        Self {
            carbide_client_config,
        }
    }

    /// retry_build creates a new CarbideTlsClient from
    /// the given API URL and CarbideClientConfig, then attempts to build
    /// and return a client, integrating retries into the
    /// building attempts.
    pub async fn retry_build(api_config: &ApiConfig<'a>) -> CarbideTlsClientResult<CarbideClientT> {
        // In the retrying function, if the CarbideTlsClient just fails to even build, return _that_
        // error early by putting it in the Ok(Err(e)) variant, so that tryhard doesn't keep
        // retrying a configuration error.
        let result: Result<Result<CarbideClientT, CarbideTlsClientError>, CarbideTlsClientError> =
            tryhard::retry_fn(|| async move {
                let mut client = match CarbideTlsClient::new(api_config.client_config)
                    .build(api_config.url)
                    .await
                {
                    Ok(client) => client,
                    // Don't let tryhard retry this, just push the error into the Ok variant
                    Err(e) => return Ok(Err(e)),
                };

                // The thing we actually want to retry is a test connection
                client
                    .version(tonic::Request::new(VersionRequest {
                        display_config: false,
                    }))
                    .await
                    .inspect_err(|err| {
                        tracing::error!(
                            url = %api_config.url,
                            error = %format_error_chain(err),
                            "Failed to connect client to Forge API; retrying",
                        );
                    })
                    .map_err(|e| CarbideTlsClientError::Connection(format_error_chain(&e)))?;

                // ok, ok
                Ok(Ok(client))
            })
            .with_config(api_config.retry_config())
            .await
            .inspect_err(|err| {
                tracing::error!(
                    url = %api_config.url,
                    retries = api_config.retry_config.retries,
                    error = %err,
                    "Failed to connect client to Forge API after retries",
                );
            });

        match result {
            Ok(Ok(client)) => Ok(client),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e),
        }
    }

    /// Builds a new Client for for the Forge API which uses a HTTPS/TLS connector
    /// and appropriate certificates for connecting to the API server.
    ///
    /// Note that calling this API will not establish any connection.
    /// The connection attempt happens lazily at the first request.
    /// Note also that if TLS certificates would not change, only a single client
    /// would be required for the whole application - since hyper already manages
    /// connection establishment internally.
    /// However using a fresh client could avoid getting a stale connection from
    /// a pool.
    pub async fn build<S: AsRef<str>>(&self, url: S) -> CarbideTlsClientResult<CarbideClientT> {
        let CarbideHttpClient { origin, service } = self.build_http(url).await?;
        let mut forge_client = ForgeClient::with_origin(service, origin);

        if let Some(max_decoding_message_size) =
            self.carbide_client_config.max_decoding_message_size
        {
            forge_client = forge_client.max_decoding_message_size(max_decoding_message_size);
        }

        Ok(forge_client)
    }

    /// Builds the HTTP/2 transport shared by gRPC and Core artifact GETs.
    ///
    /// Each build rereads configured certificate and root files. TLS, node-auth,
    /// resolver, VRF, proxy, tracing and request-header deadlines follow the same
    /// configuration as `build`. No connection is made until the first request.
    pub async fn build_http<S: AsRef<str>>(
        &self,
        url: S,
    ) -> CarbideTlsClientResult<CarbideHttpClient> {
        let uri = Uri::from_str(url.as_ref()).map_err(|e| ConfigurationError::InvalidUri {
            uri_string: url.as_ref().to_string(),
            error: e,
        })?;

        // A bearer token is the client's credential, so it may only be sent to
        // a server this client has authenticated. Both ways that can fail are
        // checked here rather than in the builders: `enforce_tls` and
        // `node_token_provider` are public fields, so a caller can clear
        // enforcement after `with_token_provider` or build the struct
        // literally, and the handshake only happens at all for an https:// URL
        // — a plaintext one skips TLS setup entirely while `BearerAuthService`
        // below still stamps the token. `DISABLE_TLS_ENFORCEMENT` is honored
        // for parity with the rest of this config so local development works.
        if self.carbide_client_config.node_token_provider.is_some()
            && std::env::var("DISABLE_TLS_ENFORCEMENT").is_err()
        {
            if uri.scheme() != Some(&tonic::codegen::http::uri::Scheme::HTTPS) {
                return Err(ConfigurationError::BearerTokenOverPlaintext {
                    uri_string: url.as_ref().to_string(),
                }
                .into());
            }
            if !self.carbide_client_config.enforce_tls {
                return Err(ConfigurationError::BearerTokenWithoutTlsEnforcement {
                    uri_string: url.as_ref().to_string(),
                }
                .into());
            }
        }

        let connector = self.build_https_client(url.as_ref()).await?;

        // ping interval + ping timeout should add up to less than tcp_user_timeout,
        // so that the application gets a chance to fix things before the kernel.
        let hyper_client = legacy::Client::builder(DetachedExecutor)
            .http2_only(true)
            // Send a PING frame every this
            .http2_keep_alive_interval(Some(Duration::from_secs(10)))
            // The server will have this much time to respond with a PONG
            .http2_keep_alive_timeout(Duration::from_secs(15))
            // Send PING even when no active http2 streams
            .http2_keep_alive_while_idle(true)
            // How many connections will be kept open, per host.
            // We never make more than a single connection to carbide at a time.
            .pool_max_idle_per_host(2)
            .timer(TokioTimer::new())
            .build(connector);
        // Stamp a freshly-minted node-auth bearer token onto each request when
        // configured (issue #355). A `None` minter is a transparent pass-through,
        // so the boxed service type is identical in both modes.
        let hyper_client = BearerAuthService::new(
            hyper_client,
            self.carbide_client_config.node_token_provider.clone(),
        );
        let request_timeout = self.carbide_client_config.effective_request_timeout();
        let hyper_client =
            crate::grpc_client_tracing::traced_transport(hyper_client, request_timeout);

        Ok(CarbideHttpClient {
            origin: uri,
            service: hyper_client,
        })
    }

    pub async fn build_https_client<S: AsRef<str>>(
        &self,
        url: S,
    ) -> CarbideHttpsClientResult<hyper_rustls::HttpsConnector<CarbideHttpConnector>> {
        let mut roots = RootCertStore::empty();
        let uri = Uri::from_str(url.as_ref()).map_err(|e| ConfigurationError::InvalidUri {
            uri_string: url.as_ref().to_string(),
            error: e,
        })?;

        // Only check the root and client certs if the uri we were given is actually HTTPS.
        // That lets tests and plaintext-HTTP environments function properly.
        if let Some(scheme) = uri.scheme()
            && scheme == &tonic::codegen::http::uri::Scheme::HTTPS
        {
            // TODO: by reading the pemfile every time, we're automatically getting hot-reload
            // TODO: -- but we could use inotify in order to make this more performant.
            match tokio::fs::read(&self.carbide_client_config.root_ca_path).await {
                Ok(pem_file) => {
                    let mut cert_cursor = std::io::Cursor::new(&pem_file[..]);
                    let (_added, _ignored) = roots.add_parsable_certificates(
                        rustls_pemfile::certs(&mut cert_cursor).filter_map(|cert| cert.ok()),
                    );
                }
                Err(error) => {
                    return Err(CouldNotReadRootCa {
                        path: self.carbide_client_config.root_ca_path.clone(),
                        error,
                    }
                    .into());
                }
            }

            if let Some(cert_expiry) = self.carbide_client_config.client_cert_expiry() {
                let start = SystemTime::now();
                let current_time = start
                    .duration_since(UNIX_EPOCH)
                    .expect("Time went backwards");
                if u64::try_from(cert_expiry)
                    .ok()
                    .is_none_or(|v| current_time.as_secs() > v)
                {
                    tracing::error!(
                        "Client certificate is expired, perhaps you need to regenerate your cert?"
                    );
                    return Err(ConfigurationError::InvalidClientCert(
                        rustls::Error::InvalidCertificate(rustls::CertificateError::Expired),
                    )
                    .into());
                }
            }
        }

        let base_config_builder = || {
            ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
        };

        let tls = {
            let builder = || {
                if self.carbide_client_config.enforce_tls {
                    base_config_builder().with_root_certificates(roots)
                } else {
                    #[cfg(feature = "test-support")]
                    let verifier = if self.carbide_client_config.suppress_insecure_tls_warning {
                        DummyTlsVerifier::new_for_tests()
                    } else {
                        DummyTlsVerifier::new_for_prod()
                    };
                    #[cfg(not(feature = "test-support"))]
                    let verifier = DummyTlsVerifier::new_for_prod();
                    base_config_builder()
                        .dangerous()
                        .with_custom_certificate_verifier(Arc::new(verifier))
                }
            };

            if let Some((certs, key)) = self.carbide_client_config.read_client_cert() {
                builder()
                    .with_client_auth_cert(certs, key)
                    .map_err(ConfigurationError::InvalidClientCert)?
            } else if self.carbide_client_config.require_client_cert {
                return Err(ConfigurationError::ClientCertNotLoaded.into());
            } else {
                builder().with_no_client_auth()
            }
        };

        let forge_resolv_config =
            forge_resolver::resolver::ForgeResolveConf::with_system_resolv_conf()
                .map_err(ConfigurationError::Resolver)?;
        let forge_resolver_config = forge_resolver::resolver::into_forge_resolver_config(
            forge_resolv_config.parsed_configuration(),
        )
        .map_err(ConfigurationError::Resolver)?;

        let resolver_config = ResolverConfig::from_parts(
            forge_resolver_config.0.domain,
            forge_resolver_config.0.search_domain,
            forge_resolver_config.0.inner,
        );
        // Five seconds is the default, but setting anyway for documentation and future proofing
        let mut resolver_opts = CarbideResolverOpts::default().timeout(Duration::from_secs(5));
        if self.carbide_client_config.use_mgmt_vrf {
            resolver_opts = resolver_opts.use_mgmt_vrf();
        }
        let resolver = CarbideResolver::with_config_and_options(resolver_config, resolver_opts);
        let mut http = CarbideHttpConnector::new_with_resolver(resolver);
        if self.carbide_client_config.use_mgmt_vrf {
            http.set_interface("mgmt".to_string());
        }
        if let Some(proxy) = &self.carbide_client_config.socks_proxy {
            http.set_socks5_proxy(Some(proxy.address.clone()));
            http.set_socks5_remote_dns(proxy.remote_dns);
        }
        http.enforce_http(false);

        // Configure the TCP timeout; CarbideHttpConnector::set_connect_timeout
        // documents how pending DNS and address families share that budget.
        // DNS queries and retry backoff have separate limits, so callers needing
        // an overall deadline must bound the request, as the site probe and DHCP do.
        http.set_connect_timeout(Some(Duration::from_secs(5)));

        // Set TCP timeouts. The interactions are non-obvious, but here are the basics:
        // - An established socket with in-flight data will timeout exactly TCP_USER_TIMEOUT
        // after data is first lost.
        // - An idle socket will send its first probe when it's been idle for TCP_KEEPIDLE. If
        // the probe is not ACKed, it will timeout about TCP_USER_TIMEOUT after first data loss.
        // - This formula should be maintained: TCP_USER_TIMEOUT < TCP_KEEPIDLE + TCP_KEEPINTVL * TCP_KEEPCNT
        // where `<` means "just slightly lower than".
        //
        // The values below mean:
        // - Disconnect broken active sockets after 30s
        // - Disconnect broken idle sockets after 32s (first retry wakeup that's > tcp_user_time)
        //
        // If HTTP/2 PING (further down) is working the keepalive should never trigger, but if tokio borks the
        // kernel should unwedge the socket.
        //
        // All the details: https://blog.cloudflare.com/when-tcp-sockets-refuse-to-die/
        http.set_tcp_user_timeout(Some(Duration::from_secs(30)));
        http.set_keepalive_time(Some(Duration::from_secs(20))); // TCP_KEEPIDLE
        http.set_keepalive_interval(Some(Duration::from_secs(4)));
        http.set_keepalive_retries(Some(3)); // initial probe at 20s, then 24s, 28s and 32s

        http.set_connect_retries_max(self.carbide_client_config.connect_retries_max);
        http.set_connect_retries_interval(self.carbide_client_config.connect_retries_interval);

        let require_cert = self.carbide_client_config.require_client_cert;
        let connector = tower::ServiceBuilder::new()
            .layer_fn(move |s| {
                let tls = tls.clone();

                let builder = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(tls);
                // A plaintext connection carries no client cert, so a required
                // one must not be allowed to fall back to it.
                let builder = if require_cert {
                    builder.https_only()
                } else {
                    builder.https_or_http()
                };
                builder.enable_http2().wrap_connector(s)
            })
            .service(http);
        Ok(connector)
    }

    /// Builds a new Client for the NMX-C API which uses a HTTPS/TLS connector
    ///
    /// Note that calling this API will not establish any connection.
    /// The connection attempt happens lazily at the first request.
    /// Note also that if TLS certificates would not change, only a single client
    /// would be required for the whole application - since hyper already manages
    /// connection establishment internally.
    /// However using a fresh client could avoid getting a stale connection from
    /// a pool.
    pub async fn build_nmx_c_client<S: AsRef<str>>(
        &self,
        url: S,
    ) -> CarbideTlsClientResult<NmxCClientT> {
        let uri = Uri::from_str(url.as_ref()).map_err(|e| ConfigurationError::InvalidUri {
            uri_string: url.as_ref().to_string(),
            error: e,
        })?;
        let connector = self.build_https_client(url.as_ref()).await?;

        // ping interval + ping timeout should add up to less than tcp_user_timeout,
        // so that the application gets a chance to fix things before the kernel.
        let hyper_client = legacy::Client::builder(DetachedExecutor)
            .http2_only(true)
            // Send a PING frame every this
            .http2_keep_alive_interval(Some(Duration::from_secs(10)))
            // The server will have this much time to respond with a PONG
            .http2_keep_alive_timeout(Duration::from_secs(15))
            // Send PING even when no active http2 streams
            .http2_keep_alive_while_idle(true)
            // How many connections will be kept open, per host.
            // We never make more than a single connection to carbide at a time.
            .pool_max_idle_per_host(2)
            .timer(TokioTimer::new())
            .build(connector);
        let request_timeout = self.carbide_client_config.effective_request_timeout();
        let hyper_client =
            crate::grpc_client_tracing::traced_transport(hyper_client, request_timeout);

        let mut nmx_c_client = NmxControllerClient::with_origin(hyper_client, uri);

        if let Some(max_decoding_message_size) =
            self.carbide_client_config.max_decoding_message_size
        {
            nmx_c_client = nmx_c_client.max_decoding_message_size(max_decoding_message_size);
        }

        Ok(nmx_c_client)
    }

    pub async fn retry_build_nmx_c(
        api_config: &ApiConfig<'a>,
    ) -> CarbideTlsClientResult<NmxCClientT> {
        // In the retrying function, if the CarbideTlsClient just fails to even build, return _that_
        // error early by putting it in the Ok(Err(e)) variant, so that tryhard doesn't keep
        // retrying a configuration error.
        let result: Result<Result<NmxCClientT, CarbideTlsClientError>, CarbideTlsClientError> =
            tryhard::retry_fn(|| async move {
                let mut client = match CarbideTlsClient::new(api_config.client_config)
                    .build_nmx_c_client(api_config.url)
                    .await
                {
                    Ok(client) => client,
                    // Don't let tryhard retry this, just push the error into the Ok variant
                    Err(e) => return Ok(Err(e)),
                };

                // The thing we actually want to retry is a test connection
                client
                    .hello(tonic::Request::new(protos::nmx_c::ClientHello {
                        gateway_id: "".to_string(),
                        major_version: i32::from(
                            protos::nmx_c::ProtoMsgMajorVersion::ProtoMsgMajorVersion,
                        ),
                        minor_version: i32::from(
                            protos::nmx_c::ProtoMsgMinorVersion::ProtoMsgMinorVersion,
                        ),
                    }))
                    .await
                    .inspect_err(|err| {
                        tracing::error!(
                            url = %api_config.url,
                            error = %format_error_chain(err),
                            "Failed to connect client to NMX-C API; retrying",
                        );
                    })
                    .map_err(|e| CarbideTlsClientError::Connection(format_error_chain(&e)))?;

                // ok, ok
                Ok(Ok(client))
            })
            .with_config(api_config.retry_config())
            .await
            .inspect_err(|err| {
                tracing::error!(
                    url = %api_config.url,
                    retries = api_config.retry_config.retries,
                    error = %err,
                    "Failed to connect client to NMX-C API after retries",
                );
            });

        match result {
            Ok(Ok(client)) => Ok(client),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e),
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum CarbideTlsClientError {
    #[error("ConnectError error: {0}")]
    Connection(String),
    #[error("configuration error: {0}")]
    Configuration(#[from] ConfigurationError),
}

#[derive(thiserror::Error, Debug)]
pub enum ConfigurationError {
    #[error("invalid URI {uri_string}: {error}")]
    InvalidUri {
        uri_string: String,
        error: hyper::http::uri::InvalidUri,
    },
    #[error("could not read root CA cert at {path}: {error}")]
    CouldNotReadRootCa { path: String, error: io::Error },
    #[error(
        "refusing to send node-auth bearer tokens to non-HTTPS URL {uri_string}: \
         the token would travel in cleartext"
    )]
    BearerTokenOverPlaintext { uri_string: String },
    #[error(
        "refusing to send node-auth bearer tokens to {uri_string} with TLS enforcement \
         disabled: the server's certificate would not be verified, so the token could \
         be handed to an impersonator"
    )]
    BearerTokenWithoutTlsEnforcement { uri_string: String },
    #[error("invalid client cert: {0}")]
    InvalidClientCert(rustls::Error),
    #[error("the required client certificate and key do not load")]
    ClientCertNotLoaded,
    #[error("error configuring resolver: {0}")]
    Resolver(#[from] ResolverError),
}

impl From<CarbideTlsClientError> for tonic::Status {
    fn from(value: CarbideTlsClientError) -> Self {
        tonic::Status::unavailable(value.to_string())
    }
}

pub type CarbideTlsClientResult<T> = Result<T, CarbideTlsClientError>;
pub type CarbideHttpsClientResult<T> = Result<T, CarbideTlsClientError>;

#[cfg(test)]
mod tests {
    use std::error::Error as _;
    use std::net::SocketAddr;

    use carbide_http_connector::connector::ConnectorMetrics;
    use carbide_test_support::value_scenarios;
    use hyper::rt::Executor as _;
    use hyper_rustls::HttpsConnector;
    use hyper_util::rt::TokioExecutor;
    use tracing::Instrument as _;

    use super::*;

    /// A network-path reference must not replace the authority whose client
    /// certificate and bearer token the transport will use.
    #[tokio::test]
    async fn http_get_keeps_the_configured_origin() {
        let captured = Arc::new(std::sync::Mutex::new(None));
        let requests = captured.clone();
        let service = tower::service_fn(move |request: hyper::Request<Body>| {
            *requests.lock().unwrap() = Some((request.method().clone(), request.uri().clone()));
            std::future::ready(Err::<hyper::Response<Body>, _>(TransportError(
                "request captured".into(),
            )))
        });
        let mut client = CarbideHttpClient {
            origin: "https://core.example.test:1079".parse().unwrap(),
            service: service.boxed_clone(),
        };
        for (scenario, path) in [
            (
                "artifact query",
                "/firmware/nic/abcd/image?operation_id=op%2F1",
            ),
            ("network-path reference", "//other.example.test/firmware"),
        ] {
            assert!(client.get(path.parse().unwrap()).await.is_err());
            let (method, uri) = captured.lock().unwrap().take().unwrap();
            assert_eq!(method, hyper::Method::GET, "{scenario}");
            assert_eq!(
                uri.to_string(),
                format!("https://core.example.test:1079{path}"),
                "{scenario}"
            );
        }
    }

    /// Writes a self-signed root CA and client cert pair into `dir` and returns
    /// a config that points at them.
    fn config_with_client_cert(dir: &std::path::Path) -> CarbideClientConfig {
        let path = |name: &str| dir.join(name).display().to_string();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::default()
            .self_signed(&key)
            .unwrap();
        std::fs::write(path("ca.crt"), cert.pem()).unwrap();
        std::fs::write(path("tls.crt"), cert.pem()).unwrap();
        std::fs::write(path("tls.key"), key.serialize_pem()).unwrap();
        let mut config = CarbideClientConfig::new(
            path("ca.crt"),
            Some(ClientCert {
                cert_path: path("tls.crt"),
                key_path: path("tls.key"),
            }),
        );
        config.enforce_tls = true;
        config
    }

    /// A client whose certificate or key no longer loads connects without a
    /// client certificate by default, and refuses to when it requires one.
    #[tokio::test]
    async fn required_client_cert_that_does_not_load_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        let config = config_with_client_cert(dir.path());
        let required = config.clone().require_client_cert();
        let url = "https://127.0.0.1:1";
        let build =
            |config| async move { CarbideTlsClient::new(config).build_https_client(url).await };

        assert!(build(&required).await.is_ok(), "the pair loads");
        std::fs::remove_file(path("tls.key")).unwrap();
        assert!(
            build(&config).await.is_ok(),
            "by default it would connect without a client certificate"
        );
        let refused = build(&required).await.err().unwrap();
        assert_eq!(
            refused.to_string(),
            "configuration error: the required client certificate and key do not load"
        );
    }

    /// A plaintext URL carries no client certificate, so a client that
    /// requires one refuses it where the default config still connects.
    #[tokio::test]
    async fn required_client_cert_refuses_plaintext_urls() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_client_cert(dir.path());
        let required = config.clone().require_client_cert();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let connect = |config| {
            let (url, uri) = (url.clone(), url.parse::<Uri>().unwrap());
            async move {
                let connector = CarbideTlsClient::new(config)
                    .build_https_client(url)
                    .await
                    .unwrap();
                connector.oneshot(uri).await
            }
        };

        assert!(
            connect(&config).await.is_ok(),
            "by default a plaintext URL connects"
        );
        tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("the default config reaches the listener")
            .unwrap();

        assert!(
            connect(&required).await.is_err(),
            "a required client cert is not bypassed over plaintext"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "the refused connection never reaches the listener"
        );
    }

    #[tokio::test]
    async fn socks5h_proxy_receives_the_api_host_name() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = CarbideClientConfig::new(String::new(), None);
        config.socks_proxy(Some(SocksProxy {
            address: proxy.local_addr().unwrap().to_string(),
            remote_dns: true,
        }));
        let url = "http://nico-api.invalid:1079";
        let connector = CarbideTlsClient::new(&config)
            .build_https_client(url)
            .await
            .unwrap();
        let serve_proxy = async {
            let (mut socket, _) = proxy.accept().await.unwrap();
            let mut greeting = [0; 3];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            socket.write_all(&[5, 0]).await.unwrap();
            let name = b"nico-api.invalid";
            let mut expected = vec![5, 1, 0, 3, name.len() as u8];
            expected.extend_from_slice(name);
            expected.extend_from_slice(&1079_u16.to_be_bytes());
            let mut request = vec![0; expected.len()];
            socket.read_exact(&mut request).await.unwrap();
            assert_eq!(request, expected);
            socket
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1])
                .await
                .unwrap();
            socket
        };
        let (_socket, connection) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve_proxy, connector.oneshot(url.parse::<Uri>().unwrap()))
        })
        .await
        .expect("the proxy receives the connection");
        assert!(connection.is_ok());
    }

    // Tests that install tracing subscribers or issue traced transport requests
    // share the grpc_client_tracing lock: callsite interest is cached globally.

    // TODO: We should be able to drop the `serial_test` annotations once this issue is fixed:
    // https://github.com/tokio-rs/tracing/issues/3611

    /// A connection task spawned while a call's span is current runs outside
    /// it, where a task spawned in the current span, as hyper-util's
    /// `TokioExecutor` spawns under its `tracing` feature, runs inside it.
    #[tokio::test]
    #[serial_test::serial(grpc_client_tracing)]
    async fn connection_tasks_run_outside_the_callers_span() {
        let _subscriber = tracing::subscriber::set_default(tracing_subscriber::registry());
        let call = tracing::info_span!("call");
        let span_seen = || {
            let (seen, seen_in) = tokio::sync::oneshot::channel();
            let task = async move {
                seen.send(tracing::Span::current().id()).ok();
            };
            (task, seen_in)
        };

        let (task, seen_in) = span_seen();
        call.in_scope(|| tokio::spawn(task.in_current_span()));
        assert_eq!(seen_in.await.unwrap(), call.id(), "spawned in the span");

        // Under `tokio_unstable`, tokio runs each task in a root span of its
        // own, so a detached task's span is not none, only not the call's.
        let (task, seen_in) = span_seen();
        call.in_scope(|| DetachedExecutor.execute(task));
        assert_ne!(seen_in.await.unwrap(), call.id(), "spawned detached");
    }

    /// The public wrapper's version probe and RPC each propagate their own
    /// client span, and neither span is retained by the pooled HTTP/2 connection.
    /// The public RPC records RED metrics in its explicitly supplied provider.
    #[tokio::test]
    #[serial_test::serial(grpc_client_tracing)]
    async fn carbide_api_client_traces_each_wire_request() {
        use http_body_util::StreamBody;
        use hyper::body::{Bytes, Frame};
        use hyper_util::rt::TokioIo;
        use opentelemetry::trace::{SpanKind, TraceContextExt, TracerProvider};
        use opentelemetry_sdk::propagation::TraceContextPropagator;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
        use tracing::instrument::WithSubscriber;
        use tracing_subscriber::layer::SubscriberExt;

        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("proxy-test")));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (seen_tx, mut seen_rx) = tokio::sync::mpsc::channel(4);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(
                    TokioIo::new(socket),
                    hyper::service::service_fn(
                        move |request: hyper::Request<hyper::body::Incoming>| {
                            let seen_tx = seen_tx.clone();
                            async move {
                                seen_tx.send(request.headers().clone()).await.unwrap();
                                let mut trailers = hyper::HeaderMap::new();
                                trailers.insert("grpc-status", "0".parse().unwrap());
                                let body = StreamBody::new(tokio_stream::iter([
                                    Ok::<_, std::convert::Infallible>(Frame::data(
                                        Bytes::from_static(&[0, 0, 0, 0, 0]),
                                    )),
                                    Ok(Frame::trailers(trailers)),
                                ]));
                                Ok::<_, std::convert::Infallible>(
                                    hyper::Response::builder()
                                        .header("content-type", "application/grpc")
                                        .body(body)
                                        .unwrap(),
                                )
                            }
                        },
                    ),
                )
                .await
                .unwrap();
        });
        let metric_exporter = opentelemetry_sdk::metrics::InMemoryMetricExporter::default();
        let metric_provider = opentelemetry_sdk::metrics::SdkMeterProvider::builder()
            .with_periodic_exporter(metric_exporter.clone())
            .build();
        let config = CarbideClientConfig::default();
        let client = crate::carbide_api_client::CarbideApiClient::new(
            &ApiConfig::new(&url, &config),
            carbide_instrument::Instrumentation::from_meter_provider(&metric_provider),
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            async {
                let caller = tracing::info_span!("proxy_request", otel.kind = "server");
                client
                    .version(VersionRequest {
                        display_config: false,
                    })
                    .instrument(caller)
                    .await
                    .unwrap();
            }
            .with_subscriber(subscriber),
        )
        .await
        .unwrap();

        let spans = exporter.get_finished_spans().unwrap();
        let caller = spans
            .iter()
            .find(|span| span.name == "proxy_request")
            .expect("caller closes with the connection still open");
        let clients: Vec<_> = spans
            .iter()
            .filter(|span| span.name == "grpc_client_request")
            .collect();
        assert_eq!(clients.len(), 2, "connection probe and public RPC");
        for client in clients {
            let received = trace_propagation::extract_context(&seen_rx.try_recv().unwrap());
            assert_eq!(client.span_kind, SpanKind::Client);
            assert_eq!(client.parent_span_id, caller.span_context.span_id());
            assert_eq!(
                received.span().span_context().span_id(),
                client.span_context.span_id()
            );
            assert_eq!(
                client.span_context.trace_id(),
                caller.span_context.trace_id()
            );
        }
        metric_provider.force_flush().unwrap();
        let exported = metric_exporter.get_finished_metrics().unwrap();
        let metric = exported
            .iter()
            .flat_map(|resource| resource.scope_metrics())
            .flat_map(|scope| scope.metrics())
            .find(|metric| metric.name() == "carbide_external_call_duration")
            .expect("generated client records into its supplied provider");
        assert_eq!(metric.unit(), "ms");
        let opentelemetry_sdk::metrics::data::AggregatedMetrics::F64(
            opentelemetry_sdk::metrics::data::MetricData::Histogram(histogram),
        ) = metric.data()
        else {
            panic!("RED is an f64 histogram")
        };
        let points: Vec<_> = histogram.data_points().collect();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].count(), 1);
        let labels: std::collections::BTreeMap<_, _> = points[0]
            .attributes()
            .map(|label| (label.key.as_str(), label.value.to_string()))
            .collect();
        assert_eq!(
            labels,
            std::collections::BTreeMap::from([
                ("backend", "forge".to_string()),
                ("operation", "version".to_string()),
                ("outcome", "ok".to_string()),
            ])
        );
        server.abort();
    }

    /// A node-token client presents no client certificate, which by itself
    /// drops the channel onto `DummyTlsVerifier`. `require_tls_enforcement`
    /// puts it back on root-CA validation.
    #[test]
    fn require_tls_enforcement_restores_validation_without_a_client_cert() {
        if std::env::var("DISABLE_TLS_ENFORCEMENT").is_ok() {
            // The override wins by design; the assertions below would not hold.
            return;
        }

        let config = CarbideClientConfig::new("/etc/carbide/root-ca.pem".to_string(), None);
        assert!(
            !config.enforce_tls,
            "a config without a client cert starts out unenforced"
        );

        let config = config.require_tls_enforcement();
        assert!(
            config.enforce_tls,
            "opting in must restore server certificate validation"
        );
    }

    #[test]
    fn root_ca_is_usable_requires_a_parseable_certificate() {
        let valid = include_str!("../../../dev/certs/forge_root.pem");
        let cases: [(&str, Option<String>, bool); 7] = [
            ("missing file", None, false),
            ("empty file", Some(String::new()), false),
            ("not PEM", Some("not a certificate".to_string()), false),
            (
                "certificate block with invalid DER",
                Some("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n".to_string()),
                false,
            ),
            ("valid cert", Some(valid.to_string()), true),
            ("valid bundle", Some(format!("{valid}\n{valid}")), true),
            (
                "valid cert after junk",
                Some(format!("junk\n{valid}")),
                true,
            ),
        ];

        let dir = tempfile::tempdir().unwrap();
        for (name, contents, expected) in cases {
            let path = dir.path().join(name.replace(' ', "_"));
            if let Some(contents) = contents {
                std::fs::write(&path, contents).unwrap();
            }
            let config = CarbideClientConfig::new(path.to_string_lossy().into_owned(), None);
            assert_eq!(config.root_ca_is_usable(), expected, "{name}");
        }
    }

    #[derive(Debug)]
    struct FixedToken;

    impl NodeTokenProvider for FixedToken {
        fn current(&self) -> Option<String> {
            Some("a.b.c".to_string())
        }
    }

    /// The bearer token IS the credential, so the server must be authenticated
    /// before one is sent. Callers must not have to remember to pair
    /// `with_token_provider` with `require_tls_enforcement` — forgetting it
    /// would hand tokens to whatever answered the connection.
    #[test]
    fn with_token_provider_enforces_tls_without_being_asked() {
        if std::env::var("DISABLE_TLS_ENFORCEMENT").is_ok() {
            // The override wins by design; the assertion below would not hold.
            return;
        }

        let config = CarbideClientConfig::new("/etc/carbide/root-ca.pem".to_string(), None)
            .with_token_provider(Arc::new(FixedToken));

        assert!(
            config.enforce_tls,
            "attaching a token provider must restore server validation by itself"
        );
    }

    /// TLS setup only runs for an https:// URL, so `enforce_tls` alone does not
    /// cover a plaintext one — the token would still be stamped and travel in
    /// the clear. Building such a client has to fail.
    #[tokio::test]
    async fn bearer_tokens_are_refused_over_plaintext() {
        if std::env::var("DISABLE_TLS_ENFORCEMENT").is_ok() {
            // The override deliberately permits plaintext development.
            return;
        }

        let config = CarbideClientConfig::new("/etc/carbide/root-ca.pem".to_string(), None)
            .with_token_provider(Arc::new(FixedToken));

        let error = CarbideTlsClient::new(&config)
            .build("http://carbide-api.local:8080")
            .await
            .expect_err("a token client must refuse a plaintext endpoint");

        assert!(
            error.to_string().contains("cleartext"),
            "the error should explain the refusal, got: {error}"
        );
    }

    /// `enforce_tls` and `node_token_provider` are both public, so the builder
    /// pairing is not the last word: a caller can clear enforcement afterwards
    /// or build the struct literally. Over https:// that still selects
    /// `DummyTlsVerifier`, so the check has to live at client construction.
    #[tokio::test]
    async fn bearer_tokens_are_refused_when_tls_enforcement_is_cleared() {
        if std::env::var("DISABLE_TLS_ENFORCEMENT").is_ok() {
            // The override deliberately permits unverified development setups.
            return;
        }

        let mut config = CarbideClientConfig::new("/etc/carbide/root-ca.pem".to_string(), None)
            .with_token_provider(Arc::new(FixedToken));
        // Exactly what a caller ordering the builders the other way round, or
        // assigning the public field, would end up with.
        config.enforce_tls = false;

        let error = CarbideTlsClient::new(&config)
            .build("https://carbide-api.local:8080")
            .await
            .expect_err("an unverified token client must be refused");

        assert!(
            error.to_string().contains("TLS enforcement disabled"),
            "the error should explain the refusal, got: {error}"
        );
    }

    /// The same client over https:// must still build — the guard above is
    /// scoped to the scheme, not to token clients in general.
    #[tokio::test]
    async fn bearer_tokens_are_allowed_over_https() {
        let config = CarbideClientConfig::new("/etc/carbide/root-ca.pem".to_string(), None)
            .with_token_provider(Arc::new(FixedToken));

        // Reaching a root-CA read means the plaintext guard let it through;
        // the file itself need not exist in a unit test.
        let result = CarbideTlsClient::new(&config)
            .build("https://carbide-api.local:8080")
            .await;

        if let Err(error) = result {
            assert!(
                !error.to_string().contains("cleartext"),
                "https must not trip the plaintext guard, got: {error}"
            );
        }
    }

    /// The Hyper client must honor the connector's retry limit and metrics.
    /// Use a literal address here; DNS-family retry coverage lives with the resolver.
    #[tokio::test]
    async fn test_max_retries() {
        let max_retries = 3; // 4 total attempts

        // Create the ConnectorMetrics instance used for
        // collecting some stats for connections that go
        // through the CarbideHttpConnector.
        let mut metrics = ConnectorMetrics::default();

        // Now create the CarbideHttpConnector, setting our
        // test-specific `max_retries` with a 1 second interval,
        // and passing it our Connectormetrics.
        let mut http = CarbideHttpConnector::new_with_resolver(CarbideResolver::default());
        http.set_connect_retries_max(Some(max_retries));
        http.set_connect_retries_interval(Some(Duration::from_secs(1)));
        http.set_metrics(metrics.clone());

        // And now make our new connector, which is an
        // implementation of tower_service::Service.
        let connector = tower::ServiceBuilder::new()
            .layer_fn(move |s| {
                let tls = ClientConfig::builder_with_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(DummyTlsVerifier::new_for_tests()))
                .with_no_client_auth();

                hyper_rustls::HttpsConnectorBuilder::new()
                    .with_tls_config(tls)
                    .https_or_http()
                    .enable_http2()
                    .wrap_connector(s)
            })
            .service(http);

        // And then create a new hyper HTTP client with the connector.
        let hyper_client: legacy::Client<HttpsConnector<CarbideHttpConnector>, Body> =
            legacy::Client::builder(TokioExecutor::new()).build(connector);

        // Reserve the destination without listening so every attempt is refused,
        // even if another test or service is running on this machine.
        let reservation = tokio::net::TcpSocket::new_v4().expect("create refused destination");
        reservation
            .bind("127.0.0.1:0".parse().expect("loopback address"))
            .expect("reserve refused destination");
        let addr = reservation.local_addr().expect("reserved address");
        let uri = format!("http://{addr}").parse::<Uri>().expect("retry URI");
        tokio::time::timeout(Duration::from_secs(10), hyper_client.get(uri))
            .await
            .expect("HTTP retry request did not finish")
            .expect_err("reserved destination must refuse connections");

        // Make sure attempts, errors, and successes are all as expected.
        assert_eq!(metrics.get_total_attempts(), max_retries + 1);
        assert_eq!(metrics.get_total_errors(), max_retries + 1);
        assert_eq!(metrics.get_total_successes(), 0);

        // And make sure by_addr metrics are working as well.
        let attempts_for_addr = metrics.get_attempts_for_addr(&addr);
        let successes_for_addr = metrics.get_successes_for_addr(&addr);
        let errors_for_addr = metrics.get_errors_for_addr(&addr);

        assert!(attempts_for_addr.is_some());
        assert!(errors_for_addr.is_some());

        // This one *is* none!
        assert!(successes_for_addr.is_none());

        assert_eq!(attempts_for_addr.unwrap(), max_retries + 1);
        assert_eq!(errors_for_addr.unwrap(), max_retries + 1);
    }

    #[test]
    fn format_error_chain_formats_each_error() {
        #[derive(thiserror::Error, Debug)]
        #[error("invalid peer certificate: UnknownIssuer")]
        struct Inner;

        #[derive(thiserror::Error, Debug)]
        #[error("client error (connect)")]
        struct Outer(#[from] Inner);

        #[derive(thiserror::Error, Debug)]
        #[error("only message")]
        struct Plain;

        // `format_error_chain` appends the deepest `source()` when it differs
        // from the top-level message, otherwise returns the top message alone.
        value_scenarios!(
            run = |err| format_error_chain(err.as_ref());
            "walks source chain to the root cause" {
                Box::new(Outer::from(Inner)) as Box<dyn std::error::Error> => "client error (connect): invalid peer certificate: UnknownIssuer"
                .to_string(),
            }

            "no source returns top message" {
                Box::new(Plain) as Box<dyn std::error::Error> => "only message".to_string(),
            }
        );
    }

    /// Binds a listener that accepts TCP connections and then holds each one open forever
    /// without writing a single byte back -- no HTTP/2 preface ack, no headers, nothing. Used to
    /// prove `REQUEST_TIMEOUT`/`request_timeout` actually bounds a real RPC against a peer that
    /// never answers, not just client construction.
    async fn spawn_silent_peer() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binding a loopback listener must not fail in a test");
        let addr = listener
            .local_addr()
            .expect("bound listener has a local addr");
        tokio::spawn(async move {
            // Hold each socket open (never write, never close) so the client's read side
            // blocks indefinitely -- exactly the "accepted but never answered" scenario
            // REQUEST_TIMEOUT exists for. Leaking each connection is fine: the listener task,
            // and every connection it's holding, dies with the test process.
            while let Ok((socket, _)) = listener.accept().await {
                std::mem::forget(socket);
            }
        });
        addr
    }

    /// A silent peer must not hang a Forge RPC forever -- `request_timeout` (here overridden far
    /// below the 300s default so the test itself stays fast) has to fire and return an error
    /// within roughly that bound.
    #[tokio::test]
    #[serial_test::serial(grpc_client_tracing)]
    async fn version_call_times_out_against_a_silent_peer() {
        let addr = spawn_silent_peer().await;
        let mut config = CarbideClientConfig::new("/etc/carbide/root-ca.pem".to_string(), None);
        config.request_timeout = Some(Duration::from_millis(300));

        let mut client = CarbideTlsClient::new(&config)
            .build(format!("http://{addr}"))
            .await
            .expect("building a client against a plaintext loopback URL must not fail");

        let started = tokio::time::Instant::now();
        let result = client
            .version(tonic::Request::new(VersionRequest {
                display_config: false,
            }))
            .await;
        let elapsed = started.elapsed();

        let error = result.expect_err("a peer that never answers must not yield a response");
        // Bounded on both ends and keyed to the timeout's own error text -- an upper bound
        // alone would also pass for an unrelated early transport/handshake failure, which
        // wouldn't prove `request_timeout` is what's actually stopping the call.
        assert!(
            elapsed >= Duration::from_millis(250) && elapsed < Duration::from_secs(5),
            "expected the 300ms request_timeout override to bound the call, took {elapsed:?}: {error}"
        );
        assert!(
            format_error_chain(&error).contains("timed out"),
            "the failure must come from the transport deadline (tower::timeout::error::Elapsed), got: {error}"
        );
    }

    /// Same guarantee as `version_call_times_out_against_a_silent_peer`, for the NMX-C client
    /// built by `build_nmx_c_client` -- CodeRabbit review r3962056313 asked for coverage on both
    /// builders, not just the Forge one, since they duplicate the same timeout-wrapping logic.
    #[tokio::test]
    #[serial_test::serial(grpc_client_tracing)]
    async fn hello_call_times_out_against_a_silent_peer() {
        let addr = spawn_silent_peer().await;
        let mut config = CarbideClientConfig::new("/etc/carbide/root-ca.pem".to_string(), None);
        config.request_timeout = Some(Duration::from_millis(300));

        let mut client = CarbideTlsClient::new(&config)
            .build_nmx_c_client(format!("http://{addr}"))
            .await
            .expect("building a client against a plaintext loopback URL must not fail");

        let started = tokio::time::Instant::now();
        let result = client
            .hello(tonic::Request::new(protos::nmx_c::ClientHello {
                gateway_id: String::new(),
                major_version: i32::from(protos::nmx_c::ProtoMsgMajorVersion::ProtoMsgMajorVersion),
                minor_version: i32::from(protos::nmx_c::ProtoMsgMinorVersion::ProtoMsgMinorVersion),
            }))
            .await;
        let elapsed = started.elapsed();

        let error = result.expect_err("a peer that never answers must not yield a response");
        // Bounded on both ends and keyed to the timeout's own error text -- an upper bound
        // alone would also pass for an unrelated early transport/handshake failure, which
        // wouldn't prove `request_timeout` is what's actually stopping the call.
        assert!(
            elapsed >= Duration::from_millis(250) && elapsed < Duration::from_secs(5),
            "expected the 300ms request_timeout override to bound the call, took {elapsed:?}: {error}"
        );
        assert!(
            format_error_chain(&error).contains("timed out"),
            "the failure must come from the transport deadline (tower::timeout::error::Elapsed), got: {error}"
        );
    }

    /// `TransportError::source()` must expose the wrapped error itself as the next link in the
    /// chain, not skip past it to *its* source -- otherwise a `tonic::Status` boxed inside
    /// `tower::BoxError` (as tonic's own transport-error path can produce) becomes unreachable
    /// to anything walking `Error::source()`, e.g. tonic's own `Status::try_from_error`, which
    /// downcasts each link looking for a nested `Status` to recover its original gRPC code.
    #[test]
    fn transport_error_source_exposes_the_wrapped_error() {
        let status = tonic::Status::unavailable("backend down");
        let boxed: tower::BoxError = Box::new(status.clone());
        let wrapped = TransportError::from(boxed);

        let source = wrapped
            .source()
            .expect("a non-empty TransportError must expose its wrapped error as its source");
        let recovered = source
            .downcast_ref::<tonic::Status>()
            .expect("the wrapped tonic::Status must be reachable via source(), not skipped over");
        assert_eq!(recovered.code(), status.code());
        assert_eq!(recovered.message(), status.message());
    }
}
