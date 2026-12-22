// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's HTTPS server: the limits every request is subject to, and
//! the drain that ends them.
//!
//! The limits exist because `/v1/sitecreds` is reachable without a client
//! certificate, so an unauthenticated caller can open connections and send
//! bodies. Each one below names what it bounds.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Request};
use axum::http::StatusCode;
use axum::middleware::{AddExtension, Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Router};
use axum_server::accept::Accept;
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use eyre::{WrapErr, bail, eyre};
use futures_util::future::BoxFuture;
use hyper_util::rt::TokioTimer;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;
use tower::Layer;

use crate::api::error::{self, ApiError};
use crate::cli::TlsPaths;

/// How long a connection may sit without delivering a complete request head,
/// whether it is new or idle between keep-alive requests.
///
/// A client that has already been answered may come back on the same
/// connection for two minutes. Reading a request *body* is bounded by
/// [`REQUEST_DEADLINE`] instead, so a slow upload cannot use this window.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a TLS handshake may take before the connection is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one request has, from the moment its head is parsed until its
/// response is built. Covers reading the body, so a client that dribbles out
/// its `POST` is cut off here rather than at [`HEADER_READ_TIMEOUT`].
const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

/// Largest request body accepted, 1 MiB. Every body this service reads is a
/// handful of short strings, so the limit is three orders of magnitude of
/// headroom and still bounds what one connection can make it buffer.
const REQUEST_BODY_LIMIT: usize = 1024 * 1024;

/// How long requests in flight may finish once shutdown starts. Connections
/// still open after it are closed. The command waits `5s` after cancellation
/// before it returns, so this drain fits inside that wait.
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(3);

/// How often the serving keypair is reread, covers rotation.
const CERTIFICATE_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// The chain the caller presented during the handshake, leaf first.
///
/// Empty when the caller presented none, which the listener permits because
/// `/v1/sitecreds` is reachable without an identity.
#[derive(Clone, Debug, Default)]
pub(crate) struct PeerCertificates(Vec<CertificateDer<'static>>);

impl PeerCertificates {
    /// The chain `certificates`, leaf first.
    pub(crate) fn new(certificates: Vec<CertificateDer<'static>>) -> Self {
        Self(certificates)
    }
}

impl std::ops::Deref for PeerCertificates {
    type Target = [CertificateDer<'static>];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Wraps `routes` in the body limit and error envelope every request shares.
///
/// Listed innermost first, so the envelope applied last is the one that wraps
/// the rest. It has to see the replies the layers under it produce, so a
/// rejected route or an oversized body is answered in the same JSON shape a
/// handler would have used. These stay outside the metrics/logging layers
/// on purpose, as they do not alter request/response behavior directly.
pub(crate) fn app(routes: Router) -> Router {
    routes
        .layer(DefaultBodyLimit::max(REQUEST_BODY_LIMIT))
        .layer(from_fn(error::envelope))
}

/// Serves `app` on `listener` until `cancel` is triggered, then drains.
///
/// `listener` arrives already bound.
pub(crate) async fn serve(
    listener: std::net::TcpListener,
    tls_paths: &TlsPaths,
    app: Router,
    cancel: CancellationToken,
) -> eyre::Result<()> {
    let listen_address = listener
        .local_addr()
        .wrap_err("read the listener address")?;
    // axum needs a non-blocking listener
    listener
        .set_nonblocking(true)
        .wrap_err("set the listener nonblocking")?;

    // Loaded before anything is served, so an unusable keypair fails the
    // command rather than every request to a listening server.
    let keypair = Keypair::read(tls_paths)?;
    let tls = RustlsConfig::from_config(serving_config(&keypair)?);
    tokio::spawn(refresh_serving_certificate(
        tls.clone(),
        tls_paths.clone(),
        keypair,
        cancel.clone(),
    ));

    let handle = axum_server::Handle::new();
    let mut server = axum_server::from_tcp(listener)
        .wrap_err("build the TLS server")?
        .acceptor(PeerCertificateAcceptor {
            inner: RustlsAcceptor::new(tls).handshake_timeout(HANDSHAKE_TIMEOUT),
        })
        .handle(handle.clone());
    // `header_read_timeout` needs a timer, which axum-server does not install.
    server
        .http_builder()
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT);

    tracing::info!(%listen_address, "serving HTTPS");
    let serving = server.serve(app.into_make_service_with_connect_info::<SocketAddr>());
    tokio::pin!(serving);

    let result = tokio::select! {
        result = &mut serving => result,
        () = cancel.cancelled() => {
            tracing::info!(%listen_address, "shutting down the server");
            handle.graceful_shutdown(Some(SHUTDOWN_GRACE_PERIOD));
            serving.await
        }
    };
    result.wrap_err("serve HTTPS")?;

    tracing::info!(%listen_address, "shut down the server");
    Ok(())
}

/// Hands each connection's client certificate chain to the handlers that run
/// on it.
///
/// Rustls knows the chain only while the connection is being established, so
/// it is read here, once per connection, and carried as a request extension.
#[derive(Clone)]
struct PeerCertificateAcceptor {
    /// Performs the handshake this reads the chain from.
    inner: RustlsAcceptor,
}

impl<I, S> Accept<I, S> for PeerCertificateAcceptor
where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Send + 'static,
{
    type Stream = TlsStream<I>;
    type Service = AddExtension<S, PeerCertificates>;
    type Future = BoxFuture<'static, std::io::Result<(Self::Stream, Self::Service)>>;

    /// accept is a per-connection hook that performs the handshake and then
    /// pre-wraps the connection's service with an extension carrying that
    /// connection's identity, so the per-request layers downstream can just
    /// read it.
    fn accept(&self, stream: I, service: S) -> Self::Future {
        let inner = self.inner.clone();
        Box::pin(async move {
            let (stream, service) = inner.accept(stream, service).await?;
            let certificates = stream
                .get_ref()
                .1
                .peer_certificates()
                .map(<[CertificateDer<'_>]>::to_vec)
                .unwrap_or_default();
            Ok((
                stream,
                Extension(PeerCertificates::new(certificates)).layer(service),
            ))
        })
    }
}

/// The PEM bytes of the keypair the listener serves with.
///
/// Kept so a refresh can tell a renewal from an unchanged file without
/// rebuilding the TLS configuration every time it looks.
#[derive(PartialEq, Eq)]
struct Keypair {
    /// PEM certificate chain presented to clients.
    certificate: Vec<u8>,
    /// PEM private key for `certificate`.
    key: Vec<u8>,
}

impl Keypair {
    /// Reads the pair `paths` names.
    fn read(paths: &TlsPaths) -> eyre::Result<Self> {
        Ok(Self {
            certificate: std::fs::read(&paths.certificate)
                .wrap_err_with(|| format!("read the TLS certificate {:?}", paths.certificate))?,
            key: std::fs::read(&paths.key)
                .wrap_err_with(|| format!("read the TLS key {:?}", paths.key))?,
        })
    }
}

/// Builds the TLS configuration the listener serves `keypair` with.
fn serving_config(keypair: &Keypair) -> eyre::Result<Arc<ServerConfig>> {
    let mut certificate_pem = keypair.certificate.as_slice();
    let certificates = rustls_pemfile::certs(&mut certificate_pem)
        .collect::<Result<Vec<_>, _>>()
        .wrap_err("read the TLS certificate chain")?;
    if certificates.is_empty() {
        bail!("the TLS certificate holds no certificates");
    }

    let mut key_pem = keypair.key.as_slice();
    let key = rustls_pemfile::private_key(&mut key_pem)
        .wrap_err("read the TLS key")?
        .ok_or_else(|| eyre!("the TLS key holds no private key"))?;

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = Arc::new(RequestClientCertificate {
        supported: provider.signature_verification_algorithms,
    });

    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .wrap_err("select the TLS protocol versions")?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certificates, key)
        .wrap_err("build the TLS configuration")?;
    Ok(Arc::new(config))
}

/// Rereads the serving keypair every [`CERTIFICATE_REFRESH_INTERVAL`], so a
/// renewal is served without a restart.
///
/// A read that fails, or a pair that will not build, leaves the one already in
/// use in place: a certificate half-written by a rotation must not take the
/// listener down until the next look.
async fn refresh_serving_certificate(
    tls: RustlsConfig,
    paths: TlsPaths,
    mut current: Keypair,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(CERTIFICATE_REFRESH_INTERVAL) => {}
        }

        let next = match Keypair::read(&paths) {
            Ok(next) if next == current => continue,
            Ok(next) => next,
            Err(error) => {
                tracing::warn!(
                    error = format!("{error:#}"),
                    "failed to reread the serving certificate, keeping the one in use"
                );
                continue;
            }
        };

        match serving_config(&next) {
            Ok(config) => {
                tls.reload_from_config(config);
                current = next;
                tracing::info!("reloaded the renewed serving certificate");
            }
            Err(error) => tracing::warn!(
                error = format!("{error:#}"),
                "the renewed serving certificate is unusable, keeping the one in use"
            ),
        }
    }
}

/// Asks every caller for a client certificate without requiring one, and
/// without judging the one it gets.
///
/// Trust is decided in [`crate::authz`] against its own CA bundle instead. A
/// listener that rejected an untrusted chain would close the connection before
/// `AUDIT` mode could record the caller it exists to discover. The handshake
/// signature is still checked below, so a chain that arrives here was
/// presented by something holding its private key.
#[derive(Debug)]
struct RequestClientCertificate {
    /// Signature algorithms the provider verifies the handshake with.
    supported: WebPkiSupportedAlgorithms,
}

impl ClientCertVerifier for RequestClientCertificate {
    /// Naming no acceptable issuers lets a caller offer whatever identity it
    /// holds; the allowlist decides afterwards.
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    /// `/v1/sitecreds` is reachable without an identity, so a caller that
    /// presents nothing still has to finish the handshake.
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        // assume success here as the actual
        // chain verification is deferred to authz
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// Fails a request that outlives [`REQUEST_DEADLINE`].
///
/// Dropping the handler's future cancels the Kubernetes and Cert Manager calls
/// it was waiting on, so a stalled dependency cannot accumulate requests.
/// Installed inside [`crate::api::router`] so timed-out requests still record
/// metrics and emit their `"HTTP request"` log line.
pub(crate) async fn deadline(request: Request, next: Next) -> Response {
    match tokio::time::timeout(REQUEST_DEADLINE, next.run(request)).await {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(
                request_deadline_seconds = REQUEST_DEADLINE.as_secs(),
                "request exceeded its deadline"
            );
            ApiError::for_status(StatusCode::SERVICE_UNAVAILABLE).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::body::{Body, to_bytes};
    use axum::routing::{get, post};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::ServiceExt;

    use super::*;

    /// Routes exercising each limit: one that answers at once, and one that
    /// never answers.
    fn test_app() -> Router {
        app(Router::new()
            .route("/fast", get(|| async { "ok\n" }))
            .route(
                "/body",
                post(|body: axum::body::Bytes| async move { format!("{}\n", body.len()) }),
            )
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(3600)).await;
                    "never"
                }),
            )
            .route_layer(from_fn(deadline)))
    }

    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn a_request_inside_every_limit_is_answered() {
        let response = test_app()
            .oneshot(Request::get("/fast").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_past_its_deadline_is_refused_as_json() {
        let response = test_app()
            .oneshot(Request::get("/slow").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            json_body(response).await,
            json!({ "source": "", "message": "Service Unavailable", "data": null })
        );
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_refused_as_json() {
        let oversized = vec![b'x'; REQUEST_BODY_LIMIT + 1];
        let response = test_app()
            .oneshot(Request::post("/body").body(Body::from(oversized)).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            json_body(response).await,
            json!({
                "source": "",
                "message": "Request Entity Too Large",
                "data": null,
            })
        );
    }

    #[tokio::test]
    async fn a_body_at_the_limit_is_accepted() {
        let response = test_app()
            .oneshot(
                Request::post("/body")
                    .body(Body::from(vec![b'x'; REQUEST_BODY_LIMIT]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn an_unrouted_path_keeps_echos_not_found_message() {
        let response = test_app()
            .oneshot(Request::get("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            json_body(response).await,
            json!({
                "source": "",
                "message": "The requested path was not found",
                "data": null,
            })
        );
    }

    /// Writes a fresh self-signed serving keypair for `localhost` to the pair
    /// of paths `directory` holds, replacing whatever was there.
    fn write_keypair(directory: &Path) -> TlsPaths {
        let params = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .expect("a serving certificate for localhost");
        let key = rcgen::KeyPair::generate().expect("a serving key");
        let certificate = params.self_signed(&key).expect("a serving certificate");

        let paths = TlsPaths {
            certificate: directory.join("tls.crt").display().to_string(),
            key: directory.join("tls.key").display().to_string(),
        };
        std::fs::write(&paths.certificate, certificate.pem()).expect("the certificate writes");
        std::fs::write(&paths.key, key.serialize_pem()).expect("the key writes");
        paths
    }

    #[tokio::test]
    async fn a_keypair_that_cannot_be_read_fails_before_anything_is_served() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a bound port");
        let missing = TlsPaths {
            certificate: directory.path().join("absent.crt").display().to_string(),
            key: directory.path().join("absent.key").display().to_string(),
        };

        let error = serve(listener, &missing, Router::new(), CancellationToken::new())
            .await
            .expect_err("a listener without a keypair must fail rather than serve");

        assert!(
            format!("{error:#}").contains("read the TLS certificate"),
            "{error:#}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_renewed_keypair_is_served_without_a_restart() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let paths = write_keypair(directory.path());
        let keypair = Keypair::read(&paths).expect("the pair reads");
        let tls = RustlsConfig::from_config(serving_config(&keypair).expect("a usable pair"));
        let first = tls.get_inner();

        let cancel = CancellationToken::new();
        let refreshing = tokio::spawn(refresh_serving_certificate(
            tls.clone(),
            paths.clone(),
            keypair,
            cancel.clone(),
        ));

        // An unchanged pair is not rebuilt, so a listener whose certificate
        // outlives many refreshes keeps serving the configuration it has.
        tokio::time::sleep(CERTIFICATE_REFRESH_INTERVAL * 3).await;
        assert!(Arc::ptr_eq(&tls.get_inner(), &first), "nothing changed");

        // A rotation caught half-written leaves the listener serving the pair
        // it already holds rather than taking it down.
        std::fs::write(&paths.certificate, b"-----BEGIN CERTIFICATE-----\n")
            .expect("the truncated certificate writes");
        tokio::time::sleep(CERTIFICATE_REFRESH_INTERVAL * 2).await;
        assert!(
            Arc::ptr_eq(&tls.get_inner(), &first),
            "an unusable pair must not replace the one in use"
        );

        // The renewal lands on its own, without the command being restarted.
        write_keypair(directory.path());
        tokio::time::sleep(CERTIFICATE_REFRESH_INTERVAL * 2).await;
        assert!(
            !Arc::ptr_eq(&tls.get_inner(), &first),
            "the renewed pair must be the one served"
        );

        cancel.cancel();
        tokio::time::sleep(CERTIFICATE_REFRESH_INTERVAL).await;
        refreshing.await.expect("the refresh stops when cancelled");
    }

    /// A client that reports whether the listener asked it for a certificate,
    /// and presents `certified` when it does.
    #[derive(Debug)]
    struct AskedForACertificate {
        /// Set when the listener requests a client certificate.
        asked: Arc<AtomicBool>,
        /// What to present, or `None` to present nothing.
        certified: Option<Arc<rustls::sign::CertifiedKey>>,
    }

    impl rustls::client::ResolvesClientCert for AskedForACertificate {
        fn resolve(
            &self,
            _root_hint_subjects: &[&[u8]],
            _sigschemes: &[SignatureScheme],
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            self.asked.store(true, Ordering::SeqCst);
            self.certified.clone()
        }

        fn has_certs(&self) -> bool {
            self.certified.is_some()
        }
    }

    /// Accepts whatever the listener serves, because these tests check which
    /// keypair arrived rather than whether it is trusted.
    #[derive(Debug)]
    struct AcceptAnyServer(WebPkiSupportedAlgorithms);

    impl rustls::client::danger::ServerCertVerifier for AcceptAnyServer {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &rustls::pki_types::ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.supported_schemes()
        }
    }

    /// A client certificate the listener has no reason to trust, which is
    /// enough to show it accepts one and hands it to the handlers.
    fn client_certificate() -> Arc<rustls::sign::CertifiedKey> {
        let params = rcgen::CertificateParams::new(Vec::new()).expect("client parameters");
        let key = rcgen::KeyPair::generate().expect("a client key");
        let certificate = params.self_signed(&key).expect("a client certificate");

        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let signing = provider
            .key_provider
            .load_private_key(
                rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .expect("a usable client key");
        Arc::new(rustls::sign::CertifiedKey::new(
            vec![certificate.der().clone()],
            signing,
        ))
    }

    /// Answers with the number of client certificates the handshake carried
    /// into the request.
    async fn count_certificates(Extension(peer): Extension<PeerCertificates>) -> String {
        format!("{}\n", peer.len())
    }

    /// Serves [`count_certificates`] over TLS and asks it how many
    /// certificates a caller presenting `certified` arrived with, along with
    /// whether the listener asked for one at all.
    async fn certificates_seen(
        certified: Option<Arc<rustls::sign::CertifiedKey>>,
    ) -> (bool, String) {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let paths = write_keypair(directory.path());

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a bound port");
        let address = listener.local_addr().expect("the bound address");
        let cancel = CancellationToken::new();
        let serving = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                serve(
                    listener,
                    &paths,
                    Router::new().route("/certificates", get(count_certificates)),
                    cancel,
                )
                .await
            }
        });

        let provider = rustls::crypto::aws_lc_rs::default_provider();
        let algorithms = provider.signature_verification_algorithms;
        let asked = Arc::new(AtomicBool::new(false));
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("the client protocol versions")
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServer(algorithms)))
            .with_client_cert_resolver(Arc::new(AskedForACertificate {
                asked: Arc::clone(&asked),
                certified,
            }));

        let stream = tokio::net::TcpStream::connect(address)
            .await
            .expect("the listener accepts the connection");
        let mut stream = tokio_rustls::TlsConnector::from(Arc::new(client))
            .connect(
                rustls::pki_types::ServerName::try_from("localhost").expect("a server name"),
                stream,
            )
            .await
            .expect("the handshake completes");

        // `Connection: close` ends the body at EOF, so the whole exchange is a
        // write and a read to end rather than an HTTP client.
        stream
            .write_all(
                b"GET /certificates HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("the request writes");
        let mut exchange = String::new();
        stream
            .read_to_string(&mut exchange)
            .await
            .expect("the listener answers");

        cancel.cancel();
        serving
            .await
            .expect("the server task")
            .expect("a clean shutdown");

        assert!(
            exchange.starts_with("HTTP/1.1 200 OK\r\n"),
            "{exchange:?} is not an answered request"
        );
        let (_, body) = exchange
            .split_once("\r\n\r\n")
            .expect("a complete response");
        (asked.load(Ordering::SeqCst), body.to_string())
    }

    #[tokio::test]
    async fn a_caller_presenting_no_certificate_is_still_asked_and_still_served() {
        // Site Agent bootstraps over `/v1/sitecreds` holding nothing but its
        // OTP, so a handshake that required an identity would lock it out.
        assert_eq!(certificates_seen(None).await, (true, "0\n".to_string()));
    }

    #[tokio::test]
    async fn a_caller_presenting_a_certificate_hands_it_to_the_handlers() {
        // The listener does not judge the chain -- `crate::authz` does -- so an
        // untrusted one still has to reach the handler to be turned away there.
        assert_eq!(
            certificates_seen(Some(client_certificate())).await,
            (true, "1\n".to_string())
        );
    }
}
