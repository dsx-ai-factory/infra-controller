// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's startup: the dependencies its handlers are built from, and
//! the TLS certificate it presents.
//!
//! Nothing here serves a request; [`run`] assembles the pieces and hands them
//! to [`crate::server::serve`].

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use eyre::WrapErr;
use kube::{Api, Client};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::api::handler::site::Sites;
use crate::api::handler::sitecreds::SiteCreds;
use crate::api::handler::system::System;
use crate::cli::{Cli, TlsPaths};
use crate::crds::api_resource;
use crate::middleware::metrics::{self, RequestMetrics};
use crate::{api, authz, certmanager, server};

/// Where a self-issued certificate and its key are written.
///
/// `/tmp` is the container's own writable layer, so the key never leaves the
/// pod and disappears with it.
const SELF_ISSUED_CERTIFICATE: &str = "/tmp/mgr.cert";
/// Key for [`SELF_ISSUED_CERTIFICATE`].
const SELF_ISSUED_KEY: &str = "/tmp/mgr.key";

/// Validity of a self-issued TLS certificate, one year. Nothing renews it, so
/// a pod that somehow runs longer than this stops being trusted; in practice a
/// deploy replaces it long before.
const SELF_ISSUED_TTL_HOURS: u32 = 365 * 24;

/// How long to wait before asking Cert Manager for a certificate again.
///
/// Site Manager cannot serve at all without one, so it retries rather than
/// exiting: Cert Manager is usually starting up alongside it, and a crash loop
/// would only make the wait less legible.
const CERTIFICATE_RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// Builds Site Manager and serves it until `cancel` is triggered.
pub(crate) async fn run(cli: Cli, cancel: CancellationToken) -> eyre::Result<()> {
    tracing::info!("configuring Site Manager server");

    // Read before anything waits on the network: self-issuing a certificate
    // retries until Cert Manager answers, so an allowlist the chart spelled
    // wrong would otherwise go unreported for as long as that takes.
    let authorizer = site_route_authorizer(&cli.authorization)?;

    let cert_manager = Arc::new(
        certmanager::Client::new(&cli.cert_manager(), cancel.clone())
            .await
            .wrap_err("connect to Cert Manager")?,
    );

    let tls_paths = match cli.tls_paths() {
        Some(paths) => {
            tracing::info!(
                cert_path = paths.certificate,
                key_path = paths.key,
                "using the TLS certificate and key passed on the command line"
            );
            paths
        }
        None => match self_issued_tls(&cert_manager, &cli.ingress_host, &cancel).await? {
            Some(paths) => paths,
            None => return Ok(()),
        },
    };
    let kube = Client::try_default()
        .await
        .wrap_err("build the Kubernetes client")?;
    let sites: Api<_> = Api::namespaced_with(kube, &cli.namespace, &api_resource());

    // The default registry carries the `process_*` series a scrape of this
    // service has always returned, so the request metrics join it rather than
    // replacing it with a registry of their own.
    let registry = prometheus::default_registry().clone();
    let request_metrics = RequestMetrics::register(&metrics::namespace(), &registry)
        .wrap_err("register the request metrics")?;

    let app = server::app(api::router(
        System {
            version: carbide_version::v!(build_version),
            registry,
        },
        Sites {
            api: sites.clone(),
            otp_validity: cli.otp_validity(),
        },
        SiteCreds {
            sites,
            cert_manager,
        },
        request_metrics,
        authorizer,
    ));

    tracing::info!("starting Site Manager server");
    server::serve(listener(cli.listen_port)?, &tls_paths, app, cancel).await
}

/// Builds the authorizer for the Site routes, or `None` when `config` disables
/// authorization.
///
/// Only an explicit `DISABLED` mode leaves the routes open; a missing client
/// CA is an error rather than a quiet fallback.
fn site_route_authorizer(config: &authz::Config) -> eyre::Result<Option<Arc<authz::Authorizer>>> {
    let authorizer =
        authz::Authorizer::new(config).wrap_err("configure Site route authorization")?;

    let Some(authorizer) = authorizer else {
        tracing::warn!(
            authorization_mode = %authz::Mode::Disabled,
            "serving the Site routes without authentication"
        );
        return Ok(None);
    };

    tracing::info!(
        authorization_mode = %authorizer.mode(),
        allowed_identities = authorizer.allowed_identities(),
        "authenticating the Site routes by SPIFFE identity"
    );
    Ok(Some(Arc::new(authorizer)))
}

/// Binds every interface on `port`
///
/// The IPv6 wildcard comes first because it also accepts IPv4 through
/// v4-mapped addresses wherever `bindv6only` is off; a cluster without IPv6
/// at all falls through to the IPv4 wildcard.
fn listener(port: u16) -> eyre::Result<std::net::TcpListener> {
    let addresses = [
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)),
    ];
    std::net::TcpListener::bind(&addresses[..]).wrap_err_with(|| format!("bind port {port}"))
}

/// Asks Cert Manager for a TLS certificate under `ingress_host` and writes it
/// where the server reads it from.
///
/// Retries until one is issued or `cancel` is triggered; returns `Ok(None)`
/// when cancelled so startup exits through the normal shutdown path. This is
/// the normal path: no deployment passes `--tls-cert-path`.
async fn self_issued_tls(
    cert_manager: &certmanager::Client,
    ingress_host: &str,
    cancel: &CancellationToken,
) -> eyre::Result<Option<TlsPaths>> {
    tracing::info!(ingress_host, "getting a TLS certificate from Cert Manager");

    let certificate = loop {
        let attempt = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(None),
            result = cert_manager.issue_certificate(ingress_host, "", SELF_ISSUED_TTL_HOURS) => {
                result
            }
        };

        match attempt {
            Ok(certificate) => break certificate,
            Err(error) => tracing::info!(
                %error,
                retry_interval_seconds = CERTIFICATE_RETRY_INTERVAL.as_secs(),
                "failed to get a TLS certificate from Cert Manager, retrying"
            ),
        }

        tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(None),
            () = tokio::time::sleep(CERTIFICATE_RETRY_INTERVAL) => {}
        }
    };

    // The certificate is public; the key is not, and nothing else in the pod
    // reads either of them.
    write_pem(SELF_ISSUED_CERTIFICATE, &certificate.certificate, 0o644)
        .await
        .wrap_err("write the TLS certificate")?;
    write_pem(SELF_ISSUED_KEY, &certificate.key, 0o600)
        .await
        .wrap_err("write the TLS key")?;

    Ok(Some(TlsPaths {
        certificate: SELF_ISSUED_CERTIFICATE.to_string(),
        key: SELF_ISSUED_KEY.to_string(),
    }))
}

/// Writes `pem` to `path` with `mode`.
///
/// The mode is set on the open as well as afterwards: the first covers a fresh
/// file, and the second a file this process wrote on an earlier run, whose
/// mode an open does not change.
async fn write_pem(path: &str, pem: &str, mode: u32) -> std::io::Result<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)
        .await?;
    file.write_all(pem.as_bytes()).await?;
    file.sync_all().await?;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).await
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;

    use super::*;

    #[tokio::test]
    async fn a_written_key_is_readable_only_by_its_owner() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("mgr.key");
        let path = path.to_str().expect("a UTF-8 temporary path");

        write_pem(path, "KEY PEM", 0o600).await.expect("write");

        assert_eq!(std::fs::read_to_string(path).expect("read"), "KEY PEM");
        assert_eq!(mode_of(path), 0o600);
    }

    #[tokio::test]
    async fn rewriting_a_key_left_world_readable_tightens_it() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("mgr.key");
        let path = path.to_str().expect("a UTF-8 temporary path");

        // Stand in for a key the Go service wrote before this process started.
        std::fs::write(path, "OLD PEM").expect("seed the old key");
        std::fs::set_permissions(path, Permissions::from_mode(0o644)).expect("loosen it");

        write_pem(path, "NEW PEM", 0o600).await.expect("write");

        assert_eq!(std::fs::read_to_string(path).expect("read"), "NEW PEM");
        assert_eq!(mode_of(path), 0o600);
    }

    fn mode_of(path: &str) -> u32 {
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    }

    /// Serves `router` over HTTPS on loopback and returns a `certmanager::Client`
    /// trusting its self-signed certificate.
    async fn fake_cert_manager(
        router: axum::Router,
    ) -> (
        certmanager::Client,
        tempfile::TempDir,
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
        let server_cancel = CancellationToken::new();
        let tls_paths = TlsPaths {
            certificate: cert_path.clone(),
            key: key_path,
        };
        let serving = tokio::spawn({
            let server_cancel = server_cancel.clone();
            async move { server::serve(listener, &tls_paths, router, server_cancel).await }
        });

        let client = certmanager::Client::new(
            &certmanager::Options {
                url: format!("https://{address}"),
                ca_path: cert_path,
                ..certmanager::Options::default()
            },
            server_cancel.clone(),
        )
        .await
        .expect("a client trusting the fake server");

        (client, directory, server_cancel, serving)
    }

    #[tokio::test]
    async fn self_issued_tls_cancels_an_in_flight_request() {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let router = axum::Router::new().route(
            "/v1/pki/cloud-cert",
            axum::routing::post({
                let arrived = Arc::clone(&arrived);
                move || {
                    let arrived = Arc::clone(&arrived);
                    async move {
                        arrived.notify_one();
                        std::future::pending::<&'static str>().await
                    }
                }
            }),
        );

        let (client, _dir, server_cancel, serving) = fake_cert_manager(router).await;
        let cancel = CancellationToken::new();

        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move { self_issued_tls(&client, "sitemgr.example.com", &cancel).await }
        });

        tokio::time::timeout(Duration::from_secs(2), arrived.notified())
            .await
            .expect("request reaches Cert Manager");
        cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("in-flight issuance cancels without waiting for REQUEST_TIMEOUT")
            .expect("task joins")
            .expect("cancellation returns cleanly");
        assert!(result.is_none());

        server_cancel.cancel();
        let _ = serving.await;
    }

    #[tokio::test]
    async fn self_issued_tls_prefers_cancellation_when_already_cancelled() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let requests = Arc::new(AtomicUsize::new(0));
        let router = axum::Router::new().route(
            "/v1/pki/cloud-cert",
            axum::routing::post({
                let requests = Arc::clone(&requests);
                move || {
                    let requests = Arc::clone(&requests);
                    async move {
                        requests.fetch_add(1, Ordering::SeqCst);
                        r#"{"key":"k","certificate":"c"}"#
                    }
                }
            }),
        );

        let (client, _dir, server_cancel, serving) = fake_cert_manager(router).await;
        let cancel = CancellationToken::new();
        cancel.cancel();

        let result = self_issued_tls(&client, "sitemgr.example.com", &cancel)
            .await
            .expect("cancellation returns cleanly");
        assert!(result.is_none());
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        server_cancel.cancel();
        serving.await.expect("server task").expect("clean shutdown");
    }

    #[tokio::test]
    async fn self_issued_tls_cancels_during_retry_backoff() {
        let failed = Arc::new(tokio::sync::Notify::new());
        let router = axum::Router::new().route(
            "/v1/pki/cloud-cert",
            axum::routing::post({
                let failed = Arc::clone(&failed);
                move || {
                    let failed = Arc::clone(&failed);
                    async move {
                        failed.notify_one();
                        (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            "temporary error",
                        )
                    }
                }
            }),
        );

        let (client, _dir, server_cancel, serving) = fake_cert_manager(router).await;
        let cancel = CancellationToken::new();

        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move { self_issued_tls(&client, "sitemgr.example.com", &cancel).await }
        });

        tokio::time::timeout(Duration::from_secs(2), failed.notified())
            .await
            .expect("first attempt reaches Cert Manager");
        cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("retry backoff cancels without waiting for CERTIFICATE_RETRY_INTERVAL")
            .expect("task joins")
            .expect("cancellation returns cleanly");
        assert!(result.is_none());

        server_cancel.cancel();
        serving.await.expect("server task").expect("clean shutdown");
    }
}
