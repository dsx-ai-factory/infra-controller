// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's client for `nico-rest-cert-manager`.
//!
//! Two endpoints are used: `POST /v1/pki/cloud-cert` issues a certificate, and
//! `GET /v1/pki/ca/pem` returns the CA that signed it. Site Manager calls the
//! first for its own serving certificate at startup and for a Site's client
//! certificate during the bootstrap handshake.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

/// Deadline for one Cert Manager request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Largest reply accepted. A certificate and key are a few KiB; the CA bundle
/// is smaller. The cap keeps a misrouted response from being buffered whole.
const MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// How often the mounted client identity is reread, as applicable to rotation.
const IDENTITY_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// Anything that stops a Cert Manager request from producing a certificate.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// The configured endpoint is not a URL Site Manager will talk to.
    #[error("invalid certificate manager URL: {0}")]
    Endpoint(String),
    /// The CA bundle could not be read or held no certificates.
    #[error("certificate manager CA bundle {path}: {reason}")]
    CaBundle {
        /// Path the bundle was read from.
        path: String,
        /// Why it is unusable.
        reason: String,
    },
    /// The client identity could not be read or built.
    #[error("certificate manager client identity: {0}")]
    Identity(String),
    /// The HTTPS client could not be built.
    #[error("build certificate manager client: {0}")]
    Build(String),
    /// The request did not complete.
    #[error("certificate manager request: {0}")]
    Request(String),
    /// Cert Manager answered, but not with success.
    #[error("certificate manager returned {status}: {body}")]
    Status {
        /// The status line, as Cert Manager sent it.
        status: String,
        /// The body, which usually names the reason.
        body: String,
    },
    /// Cert Manager answered with no body where one was required.
    #[error("certificate manager returned an empty response")]
    EmptyResponse,
    /// Cert Manager answered with a body larger than [`MAX_RESPONSE_BYTES`].
    #[error("certificate manager response exceeded {limit} bytes")]
    ResponseTooLarge {
        /// Maximum response size accepted, in bytes.
        limit: usize,
    },
    /// The reply did not deserialize into a [`Certificate`].
    #[error("decode certificate manager response: {0}")]
    Decode(String),
}

/// Body of `POST /v1/pki/cloud-cert`. Cert Manager builds the certificate's
/// DNS name from `name` and `app`.
#[derive(Debug, Serialize)]
struct CertificateRequest<'a> {
    /// Leading label of the DNS name to issue for.
    #[serde(skip_serializing_if = "str::is_empty")]
    name: &'a str,
    /// Application the certificate belongs to; empty for a serving cert.
    #[serde(skip_serializing_if = "str::is_empty")]
    app: &'a str,
    /// Validity in hours.
    #[serde(skip_serializing_if = "is_zero")]
    ttl: u32,
}

fn is_zero(ttl: &u32) -> bool {
    *ttl == 0
}

/// An issued certificate and the private key generated with it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct Certificate {
    /// PEM private key.
    #[serde(default)]
    pub(crate) key: String,
    /// PEM certificate for [`Self::key`].
    #[serde(default)]
    pub(crate) certificate: String,
}

/// Where the optional client identity is mounted.
#[derive(Clone, Debug)]
struct IdentityPaths {
    /// PEM client certificate.
    certificate: PathBuf,
    /// PEM private key for `certificate`.
    key: PathBuf,
}

/// The PEM pair a client was built from, used to notice a rotation.
#[derive(PartialEq, Eq)]
struct IdentityPem {
    certificate: Vec<u8>,
    key: Vec<u8>,
}

/// An HTTPS client and the identity it presents, held together because a
/// rotation replaces both.
struct TlsClient {
    client: reqwest::Client,
    /// `None` when no identity is configured, so no rotation can occur.
    identity: Option<IdentityPem>,
}

/// How the endpoint is verified and which identity is presented to it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Options {
    /// Cert Manager's base URL. Must be HTTPS.
    pub(crate) url: String,
    /// CA bundle that signed the endpoint's listener. Required: the endpoint's
    /// host name also has to appear in that certificate's SANs.
    pub(crate) ca_path: String,
    /// PEM client certificate. Requires `client_key_path`.
    pub(crate) client_cert_path: String,
    /// PEM client key. Requires `client_cert_path`.
    pub(crate) client_key_path: String,
}

/// Sends requests to Cert Manager at a verified base URL.
pub(crate) struct Client {
    /// Base URL, without a trailing slash.
    url: String,
    /// Shared with [`refresh_identity`], which swaps in a renewed identity.
    /// Never locked across an await.
    current: Arc<Mutex<TlsClient>>,
}

impl Client {
    /// Builds a client that verifies Cert Manager against `options.ca_path`.
    ///
    /// Only the bundle is trusted; the host's own roots are not, so a
    /// certificate from any other CA is rejected. A configured identity is
    /// loaded now and reread by a task that runs until `cancel`, so a renewal
    /// is presented without a restart.
    pub(crate) async fn new(options: &Options, cancel: CancellationToken) -> Result<Self, Error> {
        let url = validated_endpoint(&options.url)?;

        if options.ca_path.is_empty() {
            return Err(Error::CaBundle {
                path: String::new(),
                reason: "a CA bundle path is required to verify the endpoint".to_string(),
            });
        }
        let ca_pem = tokio::fs::read(&options.ca_path)
            .await
            .map_err(|error| Error::CaBundle {
                path: options.ca_path.clone(),
                reason: error.to_string(),
            })?;
        if reqwest::Certificate::from_pem_bundle(&ca_pem)
            .map_err(|error| Error::CaBundle {
                path: options.ca_path.clone(),
                reason: error.to_string(),
            })?
            .is_empty()
        {
            return Err(Error::CaBundle {
                path: options.ca_path.clone(),
                reason: "contains no certificates".to_string(),
            });
        }

        let identity_paths = identity_paths(options)?;
        let identity = match &identity_paths {
            Some(paths) => Some(read_identity(paths).await?),
            None => None,
        };
        let client = build_client(&ca_pem, identity.as_ref())?;
        let current = Arc::new(Mutex::new(TlsClient { client, identity }));

        if let Some(paths) = identity_paths {
            tokio::spawn(refresh_identity(
                Arc::clone(&current),
                ca_pem,
                paths,
                cancel,
            ));
        }

        Ok(Self { url, current })
    }

    /// Asks Cert Manager for a certificate for `name` and `app`, valid for
    /// `ttl_hours`.
    pub(crate) async fn issue_certificate(
        &self,
        name: &str,
        app: &str,
        ttl_hours: u32,
    ) -> Result<Certificate, Error> {
        let body = serde_json::to_vec(&CertificateRequest {
            name,
            app,
            ttl: ttl_hours,
        })
        .map_err(|error| Error::Decode(error.to_string()))?;

        let client = self.client();
        let request = client
            .post(format!("{}/v1/pki/cloud-cert", self.url))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);

        let content = self.send(request).await?.ok_or(Error::EmptyResponse)?;
        serde_json::from_slice(&content).map_err(|error| Error::Decode(error.to_string()))
    }

    /// Returns Cert Manager's CA certificate file in PEM, exactly as served.
    pub(crate) async fn get_ca(&self) -> Result<String, Error> {
        let client = self.client();
        let request = client.get(format!("{}/v1/pki/ca/pem", self.url));

        let content = self.send(request).await?.ok_or(Error::EmptyResponse)?;
        String::from_utf8(content).map_err(|error| Error::Decode(error.to_string()))
    }

    /// Sends `request` and returns its body. A status outside `200..=226` is an
    /// error carrying the status and a truncated body; `204` returns `None`.
    /// A successful body larger than [`MAX_RESPONSE_BYTES`] fails with
    /// [`Error::ResponseTooLarge`].
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Option<Vec<u8>>, Error> {
        let span = tracing::info_span!("cert-manager-client", otel.kind = "client");
        let mut trace_headers = reqwest::header::HeaderMap::new();
        span.in_scope(|| trace_propagation::inject_current_context(&mut trace_headers));
        let response = request
            .headers(trace_headers)
            .send()
            .instrument(span)
            .await
            .map_err(|error| Error::Request(error.to_string()))?;

        let status = response.status();
        let status_line = format!(
            "{} {}",
            status.as_u16(),
            status.canonical_reason().unwrap_or_default()
        );
        if status.as_u16() < 200 || status.as_u16() > 226 {
            let body = read_capped(response)
                .await
                .map(|body| body.bytes)
                .unwrap_or_default();
            return Err(Error::Status {
                status: status_line,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
        }
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }

        let body = read_capped(response)
            .await
            .map_err(|error| Error::Request(error.to_string()))?;
        if body.truncated {
            return Err(Error::ResponseTooLarge {
                limit: MAX_RESPONSE_BYTES,
            });
        }
        Ok(Some(body.bytes))
    }

    /// The client in use, which [`refresh_identity`] keeps current.
    ///
    /// Cloning shares the connection pool, so a request costs no setup.
    fn client(&self) -> reqwest::Client {
        lock(&self.current).client.clone()
    }
}

/// Locks the cached client. A panic while holding the lock would leave a
/// half-swapped client, which cannot be validated, so it is fatal.
fn lock(current: &Mutex<TlsClient>) -> std::sync::MutexGuard<'_, TlsClient> {
    current
        .lock()
        .expect("Cert Manager client mutex poisoned; the cached client may be half-swapped")
}

/// Rereads the mounted identity every [`IDENTITY_REFRESH_INTERVAL`], so a
/// renewal is presented without a restart.
///
/// cert-manager renews the client certificate in place and the pod is not
/// restarted for it, so the identity cannot be captured once at startup. A
/// read that fails, or a pair that will not build, leaves the client already
/// in use in place: an identity half-written by a rotation must not take Cert
/// Manager calls down until the next look.
///
/// `ca_pem` is the leaf's counterpart, and is not reread: it verifies Cert
/// Manager's own certificate, and rolling that root takes a restart, as it
/// does for the client CA in [`crate::authz`].
async fn refresh_identity(
    current: Arc<Mutex<TlsClient>>,
    ca_pem: Vec<u8>,
    paths: IdentityPaths,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(IDENTITY_REFRESH_INTERVAL) => {}
        }

        let identity = match read_identity(&paths).await {
            Ok(identity) => identity,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "failed to reread the Cert Manager client identity, keeping the one in use"
                );
                continue;
            }
        };
        if lock(&current).identity.as_ref() == Some(&identity) {
            // no change
            continue;
        }

        match build_client(&ca_pem, Some(&identity)) {
            Ok(client) => {
                let mut current = lock(&current);
                current.client = client;
                current.identity = Some(identity);
                tracing::info!("reloaded the rotated Cert Manager client identity");
            }
            Err(error) => tracing::warn!(
                %error,
                "the rotated Cert Manager client identity is unusable, keeping the one in use"
            ),
        }
    }
}

/// Result of reading a response body up to [`MAX_RESPONSE_BYTES`].
struct CappedBody {
    /// Bytes read, at most [`MAX_RESPONSE_BYTES`].
    bytes: Vec<u8>,
    /// Whether the response contained at least one byte beyond
    /// [`MAX_RESPONSE_BYTES`].
    truncated: bool,
}

/// Reads up to [`MAX_RESPONSE_BYTES`] of `response` and reports whether more
/// bytes followed.
///
/// Reaching the limit does not stop immediately: subsequent chunks are read
/// until either a non-empty chunk proves the body exceeded the limit or EOF
/// confirms it ended right at the limit.
async fn read_capped(mut response: reqwest::Response) -> reqwest::Result<CappedBody> {
    let mut bytes = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response.chunk().await? {
        if chunk.is_empty() {
            continue;
        }
        let remaining = MAX_RESPONSE_BYTES.saturating_sub(bytes.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        if chunk.len() > remaining {
            bytes.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(CappedBody { bytes, truncated })
}

/// Checks that `url` is an HTTPS endpoint Site Manager will present its
/// identity to, and returns it without a trailing slash.
fn validated_endpoint(url: &str) -> Result<String, Error> {
    let parsed = reqwest::Url::parse(url).map_err(|error| Error::Endpoint(error.to_string()))?;
    if parsed.scheme() != "https"
        || !parsed.has_host()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(Error::Endpoint(
            "must use HTTPS with a host and without user information".to_string(),
        ));
    }
    Ok(url.trim_end_matches('/').to_string())
}

/// The configured identity paths, requiring both or neither.
fn identity_paths(options: &Options) -> Result<Option<IdentityPaths>, Error> {
    match (
        options.client_cert_path.as_str(),
        options.client_key_path.as_str(),
    ) {
        ("", "") => Ok(None),
        ("", _) | (_, "") => Err(Error::Identity(
            "both the client certificate and key paths are required".to_string(),
        )),
        (certificate, key) => Ok(Some(IdentityPaths {
            certificate: PathBuf::from(certificate),
            key: PathBuf::from(key),
        })),
    }
}

/// Reads the identity pair. Both files are read before either is used, so a
/// certificate rotated ahead of its key is never paired with the stale key.
async fn read_identity(paths: &IdentityPaths) -> Result<IdentityPem, Error> {
    Ok(IdentityPem {
        certificate: read_pem(&paths.certificate).await?,
        key: read_pem(&paths.key).await?,
    })
}

async fn read_pem(path: &Path) -> Result<Vec<u8>, Error> {
    tokio::fs::read(path)
        .await
        .map_err(|error| Error::Identity(format!("read {}: {error}", path.display())))
}

/// Builds an HTTPS client trusting only `ca_pem`, presenting `identity`.
fn build_client(ca_pem: &[u8], identity: Option<&IdentityPem>) -> Result<reqwest::Client, Error> {
    let authorities =
        reqwest::Certificate::from_pem_bundle(ca_pem).map_err(|error| Error::CaBundle {
            path: String::new(),
            reason: error.to_string(),
        })?;

    let mut builder = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .tls_version_min(reqwest::tls::Version::TLS_1_2)
        // `_only` leaves the host's own roots out, as the Go client left them
        // out, so a certificate from any other CA is rejected even though the
        // endpoint is a public host name.
        .tls_certs_only(authorities)
        // A redirect would re-send the request, and with it this service's
        // client identity, to a host the CA bundle was never chosen for.
        .redirect(reqwest::redirect::Policy::none());

    if let Some(identity) = identity {
        let mut pem = identity.certificate.clone();
        pem.extend_from_slice(&identity.key);
        builder = builder.identity(
            reqwest::Identity::from_pem(&pem)
                .map_err(|error| Error::Identity(error.to_string()))?,
        );
    }

    builder
        .build()
        .map_err(|error| Error::Build(error.to_string()))
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;
    use tempfile::TempDir;

    use super::*;

    /// Writes a fresh self-signed identity over `directory`'s pair of paths,
    /// and a CA bundle beside them, returning the options that name all three.
    fn write_identity(directory: &TempDir) -> Options {
        let issued = rcgen::generate_simple_self_signed(vec!["site-manager".to_string()])
            .expect("a self-signed identity");

        let paths = |name: &str| directory.path().join(name).display().to_string();
        let (ca, certificate, key) = (paths("ca.crt"), paths("tls.crt"), paths("tls.key"));
        std::fs::write(&ca, issued.cert.pem()).expect("the CA bundle writes");
        std::fs::write(&certificate, issued.cert.pem()).expect("the certificate writes");
        std::fs::write(&key, issued.signing_key.serialize_pem()).expect("the key writes");

        Options {
            url: "https://localhost:8000".to_string(),
            ca_path: ca,
            client_cert_path: certificate,
            client_key_path: key,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_rotated_identity_is_presented_without_a_restart() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let options = write_identity(&directory);
        let cancel = CancellationToken::new();

        let client = Client::new(&options, cancel.clone())
            .await
            .expect("the identity is usable");
        let first = lock(&client.current)
            .identity
            .as_ref()
            .map(|identity| identity.certificate.clone())
            .expect("an identity was loaded");

        // An identity caught half-written leaves the client presenting the one
        // it already holds rather than failing every Cert Manager call.
        std::fs::write(&options.client_cert_path, b"-----BEGIN CERTIFICATE-----\n")
            .expect("the truncated certificate writes");
        tokio::time::sleep(IDENTITY_REFRESH_INTERVAL * 2).await;
        assert_eq!(
            lock(&client.current)
                .identity
                .as_ref()
                .map(|i| &i.certificate),
            Some(&first),
            "an unusable identity must not replace the one in use"
        );

        // The renewal lands on its own, without the pod being restarted.
        write_identity(&directory);
        tokio::time::sleep(IDENTITY_REFRESH_INTERVAL * 2).await;
        let second = lock(&client.current)
            .identity
            .as_ref()
            .map(|identity| identity.certificate.clone())
            .expect("an identity is still loaded");
        assert_ne!(second, first, "the renewed identity must be the one in use");

        cancel.cancel();
        tokio::time::sleep(IDENTITY_REFRESH_INTERVAL).await;

        // Nothing reloads once the task has stopped.
        write_identity(&directory);
        tokio::time::sleep(IDENTITY_REFRESH_INTERVAL * 2).await;
        assert_eq!(
            lock(&client.current)
                .identity
                .as_ref()
                .map(|i| &i.certificate),
            Some(&second),
            "the refresh stops when cancelled"
        );
    }

    #[tokio::test]
    async fn a_client_without_an_identity_refreshes_nothing() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let options = Options {
            client_cert_path: String::new(),
            client_key_path: String::new(),
            ..write_identity(&directory)
        };

        let client = Client::new(&options, CancellationToken::new())
            .await
            .expect("a client over a readable CA bundle");
        assert!(lock(&client.current).identity.is_none());
    }

    #[test]
    fn only_an_https_endpoint_with_a_host_is_accepted() {
        scenarios!(run = |url: &str| validated_endpoint(url).map_err(|e| e.to_string());
            "accepted" {
                "https://nico-rest-cert-manager:8000" =>
                    Yields("https://nico-rest-cert-manager:8000".to_string()),
                "https://localhost:8000/" => Yields("https://localhost:8000".to_string()),
            }

            "refused, because credentials ride on these requests" {
                "http://nico-rest-cert-manager:8000" => Fails,
                "https://user:pass@nico-rest-cert-manager:8000" => Fails,
                "https://:pass@nico-rest-cert-manager:8000" => Fails,
                "nico-rest-cert-manager:8000" => Fails,
                "" => Fails,
            }
        );
    }

    #[test]
    fn an_identity_needs_both_halves_or_neither() {
        scenarios!(run = |(cert, key): (&str, &str)| {
            let options = Options {
                client_cert_path: cert.to_string(),
                client_key_path: key.to_string(),
                ..Options::default()
            };
            identity_paths(&options)
                .map(|paths| paths.is_some())
                .map_err(drop)
        };
            "complete, or absent" {
                ("/etc/credsmgr-client/tls.crt", "/etc/credsmgr-client/tls.key") => Yields(true),
                ("", "") => Yields(false),
            }

            "half configured" {
                ("/etc/credsmgr-client/tls.crt", "") => Fails,
                ("", "/etc/credsmgr-client/tls.key") => Fails,
            }
        );
    }

    #[test]
    fn certificate_request_omits_the_fields_the_go_client_omitted() {
        let body = serde_json::to_value(CertificateRequest {
            name: "client",
            app: "site-uuid",
            ttl: 2160,
        })
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "name": "client", "app": "site-uuid", "ttl": 2160 })
        );

        let serving = serde_json::to_value(CertificateRequest {
            name: "sitemgr.forge.nvidia.com",
            app: "",
            ttl: 8760,
        })
        .unwrap();
        assert_eq!(
            serving,
            serde_json::json!({ "name": "sitemgr.forge.nvidia.com", "ttl": 8760 })
        );
    }

    /// Serves `router` over HTTPS on loopback and returns a [`Client`] trusting
    /// its self-signed certificate.
    async fn fake_cert_manager(
        router: axum::Router,
    ) -> (
        Client,
        TempDir,
        CancellationToken,
        tokio::task::JoinHandle<eyre::Result<()>>,
    ) {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let issued = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])
            .expect("a self-signed server certificate");

        let paths = |name: &str| directory.path().join(name).display().to_string();
        let (cert_path, key_path) = (paths("tls.crt"), paths("tls.key"));
        std::fs::write(&cert_path, issued.cert.pem()).expect("the server certificate writes");
        std::fs::write(&key_path, issued.signing_key.serialize_pem())
            .expect("the server key writes");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a bound port");
        let address = listener.local_addr().expect("the bound address");
        let cancel = CancellationToken::new();
        let tls_paths = crate::cli::TlsPaths {
            certificate: cert_path.clone(),
            key: key_path,
        };
        let serving = tokio::spawn({
            let cancel = cancel.clone();
            async move { crate::server::serve(listener, &tls_paths, router, cancel).await }
        });

        let client = Client::new(
            &Options {
                url: format!("https://{address}"),
                ca_path: cert_path,
                ..Options::default()
            },
            cancel.clone(),
        )
        .await
        .expect("a client trusting the fake server");

        (client, directory, cancel, serving)
    }

    /// Builds a chunked HTTP response from `chunks` with `status`.
    fn chunked_response(
        status: axum::http::StatusCode,
        chunks: Vec<Vec<u8>>,
    ) -> axum::response::Response {
        let stream = futures_util::stream::iter(
            chunks
                .into_iter()
                .map(|chunk| Ok::<_, std::io::Error>(axum::body::Bytes::from(chunk))),
        );
        axum::response::Response::builder()
            .status(status)
            .body(axum::body::Body::from_stream(stream))
            .expect("a valid response")
    }

    /// Builds a JSON [`Certificate`] body whose length is `target_len`.
    fn certificate_json_of_len(target_len: usize) -> Vec<u8> {
        let prefix = r#"{"key":"k","certificate":""#;
        let suffix = r#""}"#;
        let fill = target_len
            .checked_sub(prefix.len() + suffix.len())
            .expect("target_len accommodates the JSON envelope");
        let mut body = Vec::with_capacity(target_len);
        body.extend_from_slice(prefix.as_bytes());
        body.resize(prefix.len() + fill, b'c');
        body.extend_from_slice(suffix.as_bytes());
        assert_eq!(body.len(), target_len);
        body
    }

    #[tokio::test]
    async fn successful_responses_at_the_limit_succeed_after_eof() {
        let ca_exact = vec![b'a'; MAX_RESPONSE_BYTES];
        let cert_exact = certificate_json_of_len(MAX_RESPONSE_BYTES);
        let expected_cert_len = cert_exact.len() - r#"{"key":"k","certificate":""}"#.len();

        let router = axum::Router::new()
            .route(
                "/v1/pki/ca/pem",
                axum::routing::get({
                    let ca_exact = ca_exact.clone();
                    move || {
                        let first = ca_exact[..MAX_RESPONSE_BYTES / 2].to_vec();
                        let second = ca_exact[MAX_RESPONSE_BYTES / 2..].to_vec();
                        async move {
                            // Empty chunk before EOF must not be mistaken for overflow.
                            chunked_response(
                                axum::http::StatusCode::OK,
                                vec![first, second, Vec::new()],
                            )
                        }
                    }
                }),
            )
            .route(
                "/v1/pki/cloud-cert",
                axum::routing::post({
                    let cert_exact = cert_exact.clone();
                    move || {
                        let body = cert_exact.clone();
                        async move { chunked_response(axum::http::StatusCode::OK, vec![body]) }
                    }
                }),
            );

        let (client, _dir, cancel, serving) = fake_cert_manager(router).await;

        let ca = client
            .get_ca()
            .await
            .expect("a CA body at the exact limit succeeds after EOF");
        assert_eq!(ca.len(), MAX_RESPONSE_BYTES);

        let cert = client
            .issue_certificate("client", "site-uuid", 24)
            .await
            .expect("a certificate body at the exact limit succeeds after EOF");
        assert_eq!(cert.key, "k");
        assert_eq!(cert.certificate.len(), expected_cert_len);

        cancel.cancel();
        serving.await.expect("server task").expect("clean shutdown");
    }

    #[tokio::test]
    async fn successful_responses_over_the_limit_fail_with_size_error() {
        let cert_oversized = certificate_json_of_len(MAX_RESPONSE_BYTES + 1);
        let router = axum::Router::new()
            .route(
                "/v1/pki/ca/pem",
                axum::routing::get(|| async {
                    // Exact limit in the first chunk, one extra byte in a later chunk
                    // (after an empty chunk) to prove EOF is required.
                    chunked_response(
                        axum::http::StatusCode::OK,
                        vec![vec![b'a'; MAX_RESPONSE_BYTES], Vec::new(), vec![b'b']],
                    )
                }),
            )
            .route(
                "/v1/pki/cloud-cert",
                axum::routing::post(move || {
                    let body = cert_oversized.clone();
                    async move { chunked_response(axum::http::StatusCode::OK, vec![body]) }
                }),
            );

        let (client, _dir, cancel, serving) = fake_cert_manager(router).await;

        let ca_err = client
            .get_ca()
            .await
            .expect_err("a CA body exceeding the limit must fail");
        assert!(
            matches!(ca_err, Error::ResponseTooLarge { limit } if limit == MAX_RESPONSE_BYTES),
            "expected ResponseTooLarge, got: {ca_err:?}"
        );

        let cert_err = client
            .issue_certificate("client", "site-uuid", 24)
            .await
            .expect_err("a certificate body exceeding the limit must fail");
        assert!(
            matches!(cert_err, Error::ResponseTooLarge { limit } if limit == MAX_RESPONSE_BYTES),
            "expected ResponseTooLarge, got: {cert_err:?}"
        );

        cancel.cancel();
        serving.await.expect("server task").expect("clean shutdown");
    }

    #[tokio::test]
    async fn error_responses_over_the_limit_keep_truncated_diagnostics() {
        let diagnostic = "upstream failure: ";
        let mut oversized = Vec::with_capacity(MAX_RESPONSE_BYTES + 64);
        oversized.extend_from_slice(diagnostic.as_bytes());
        oversized.resize(MAX_RESPONSE_BYTES + 64, b'x');

        let router = axum::Router::new()
            .route(
                "/v1/pki/ca/pem",
                axum::routing::get({
                    let oversized = oversized.clone();
                    move || {
                        let body = oversized.clone();
                        async move {
                            chunked_response(
                                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                vec![body],
                            )
                        }
                    }
                }),
            )
            .route(
                "/v1/pki/cloud-cert",
                axum::routing::post(move || {
                    let body = oversized.clone();
                    async move {
                        chunked_response(
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            vec![
                                body[..MAX_RESPONSE_BYTES].to_vec(),
                                body[MAX_RESPONSE_BYTES..].to_vec(),
                            ],
                        )
                    }
                }),
            );

        let (client, _dir, cancel, serving) = fake_cert_manager(router).await;

        for result in [
            client.get_ca().await.map(|_| ()),
            client
                .issue_certificate("client", "site-uuid", 24)
                .await
                .map(|_| ()),
        ] {
            let err = result.expect_err("500 response must fail with Error::Status");
            match err {
                Error::Status { status, body } => {
                    assert_eq!(status, "500 Internal Server Error");
                    assert_eq!(body.len(), MAX_RESPONSE_BYTES);
                    assert!(body.starts_with(diagnostic));
                }
                other => panic!("expected Error::Status with truncated body, got: {other:?}"),
            }
        }

        cancel.cancel();
        serving.await.expect("server task").expect("clean shutdown");
    }

    #[tokio::test]
    async fn outbound_requests_propagate_trace_context_from_the_client_span() {
        use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
        use opentelemetry_sdk::propagation::TraceContextPropagator;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, Sampler, SdkTracerProvider};
        use tracing::instrument::WithSubscriber as _;
        use tracing_subscriber::layer::SubscriberExt as _;

        carbide_instrument::testing::keep_callsites_enabled();
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("certmanager-trace-propagation-test");
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(
                "nico_rest_site_manager=info",
            ))
            .with(tracing_opentelemetry::layer().with_tracer(tracer));

        let received = Arc::new(Mutex::new(Vec::<axum::http::HeaderMap>::new()));
        let router = axum::Router::new()
            .route(
                "/v1/pki/ca/pem",
                axum::routing::get({
                    let received = Arc::clone(&received);
                    move |headers: axum::http::HeaderMap| {
                        let received = Arc::clone(&received);
                        async move {
                            received.lock().expect("lock").push(headers);
                            (
                                [(axum::http::header::CONNECTION, "close")],
                                "-----BEGIN CERTIFICATE-----\nca\n-----END CERTIFICATE-----\n",
                            )
                        }
                    }
                }),
            )
            .route(
                "/v1/pki/cloud-cert",
                axum::routing::post({
                    let received = Arc::clone(&received);
                    move |headers: axum::http::HeaderMap| {
                        let received = Arc::clone(&received);
                        async move {
                            received.lock().expect("lock").push(headers);
                            (
                                [(axum::http::header::CONNECTION, "close")],
                                r#"{"key":"k","certificate":"c"}"#,
                            )
                        }
                    }
                }),
            );

        let (client, _dir, cancel, serving) = fake_cert_manager(router).await;

        let inbound_trace = "0af7651916cd43dd8448eb211c80319c";
        let inbound_span = "b7ad6b7169203331";
        let mut inbound_headers = axum::http::HeaderMap::new();
        inbound_headers.insert(
            "traceparent",
            format!("00-{inbound_trace}-{inbound_span}-01")
                .parse()
                .unwrap(),
        );
        inbound_headers.insert("tracestate", "vendor1=val1,vendor2=val2".parse().unwrap());

        async {
            let request_span = tracing::info_span!("request");
            trace_propagation::set_span_parent_from_headers(&request_span, &inbound_headers);
            async {
                client.get_ca().await.expect("get_ca succeeds");
                client
                    .issue_certificate("client", "site-uuid", 24)
                    .await
                    .expect("issue_certificate succeeds");
            }
            .instrument(request_span)
            .await;
        }
        .with_subscriber(subscriber)
        .await;

        drop(client);
        cancel.cancel();
        serving.await.expect("server task").expect("clean shutdown");

        let spans = exporter.get_finished_spans().expect("finished spans");
        let request_span = spans
            .iter()
            .find(|span| span.name == "request")
            .expect("request span exported");
        let client_spans: Vec<_> = spans
            .iter()
            .filter(|span| span.name == "cert-manager-client")
            .collect();
        assert_eq!(client_spans.len(), 2, "expected two client spans");

        let captured = received.lock().expect("lock");
        assert_eq!(captured.len(), 2, "expected two captured outbound requests");
        assert_eq!(
            captured[1]
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json"),
            "injecting trace headers must preserve existing request headers"
        );

        let mut matched_span_ids = std::collections::HashSet::new();
        for headers in captured.iter() {
            let extracted = trace_propagation::extract_context(headers);
            let extracted_span = extracted.span();
            let propagated = extracted_span.span_context();
            assert_eq!(
                propagated.trace_id().to_string(),
                inbound_trace,
                "outbound traceparent must continue the inbound trace"
            );

            let client_span = client_spans
                .iter()
                .find(|span| span.span_context.span_id() == propagated.span_id())
                .expect("outbound traceparent must carry a cert-manager-client span id");
            assert_eq!(
                client_span.parent_span_id,
                request_span.span_context.span_id(),
                "client span must be a child of the request span"
            );
            assert!(
                matched_span_ids.insert(propagated.span_id()),
                "each outbound request must carry its own cert-manager-client span id"
            );

            let tracestate = headers
                .get("tracestate")
                .expect("outbound request must carry tracestate")
                .to_str()
                .expect("utf-8 tracestate");
            assert!(
                tracestate.contains("vendor1=val1") && tracestate.contains("vendor2=val2"),
                "outbound tracestate must preserve inbound entries, got: {tracestate}"
            );
        }
    }
}
