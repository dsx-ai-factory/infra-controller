// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Authenticates Site Manager's administrative callers by the SPIFFE workload
//! identity in their client certificate.
//!
//! The bootstrap route that hands out Site credentials is authenticated by its
//! OTP instead, so it is never gated on an identity.
//! See [`crate::api::router`] for which routes this wraps.
//!
//! The chain is verified here rather than during the handshake, because
//! the handshake does not support [`Mode::Audit`].

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use carbide_authn::spiffe_id::SpiffeId;
use eyre::{WrapErr, bail, eyre};
use rustls::RootCertStore;
use rustls::pki_types::UnixTime;
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::ClientCertVerifier;

use crate::api::error::ApiError;
use crate::server::PeerCertificates;

/// Stands in for the caller's identity in logs when none could be read.
const UNIDENTIFIED: &str = "unidentified";

/// What happens to a caller that fails authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Serve the administrative routes to anyone, i.e. no auth.
    Disabled,
    /// Log the rejection and still serve the request.
    Audit,
    /// Refuse the caller that fails authz.
    Enforce,
}

impl std::fmt::Display for Mode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Disabled => "DISABLED",
            Self::Audit => "AUDIT",
            Self::Enforce => "ENFORCE",
        })
    }
}

/// Authz configuration, as the command line supplies it.
#[derive(Clone, Debug, clap::Args)]
pub(crate) struct Config {
    /// AUDIT and ENFORCE require --client-ca-file
    #[arg(
        long = "authorization-mode",
        env = "SITE_AUTH_MODE",
        default_value = "DISABLED",
        value_parser = parse_mode
    )]
    pub(crate) mode: Mode,

    /// Exact SPIFFE workload URIs allowed to call the Site routes,
    /// comma-separate; required in ENFORCE
    #[arg(long, env = "SITE_AUTH_ALLOWED_IDENTITIES", value_delimiter = ',')]
    pub(crate) allowed_identities: Vec<String>,

    /// CA bundle that signs caller certificates; required unless
    /// --authorization-mode is DISABLED
    #[arg(long, env = "SITE_AUTH_CLIENT_CA_FILE", default_value = "")]
    pub(crate) client_ca_file: String,
}

/// Why a caller could not be identified. The text is what the rejection is
/// logged with, so it says what was wrong with the certificate rather than
/// what the caller is told.
#[derive(Debug, thiserror::Error)]
enum IdentityError {
    /// The caller completed the handshake without presenting a certificate,
    /// which the listener permits.
    #[error("client certificate is missing")]
    Missing,
    /// The chain does not lead to the configured client CA, has expired, or
    /// is not usable for client authentication.
    #[error("verify client certificate: {0}")]
    Untrusted(rustls::Error),
    /// The certificate is trusted but carries no single SPIFFE workload URI
    /// to authorize.
    #[error("client certificate requires one SPIFFE workload URI")]
    NotAWorkload,
}

/// Verifies a caller's certificate chain and checks the SPIFFE identity it
/// carries against an exact allowlist.
#[derive(Debug)]
pub(crate) struct Authorizer {
    /// What a failed caller gets. Never [`Mode::Disabled`]; that builds no
    /// `Authorizer` at all.
    mode: Mode,
    /// Canonical SPIFFE URIs allowed through.
    allowed: HashSet<String>,
    /// Checks a chain against the client CA bundle. Built once, so rotating
    /// that CA needs a restart.
    verifier: Arc<dyn ClientCertVerifier>,
}

impl Authorizer {
    /// Builds the `Authorizer` for `config`, or `None` when it names
    /// [`Mode::Disabled`], which leaves the administrative routes
    /// unauthenticated.
    pub(crate) fn new(config: &Config) -> eyre::Result<Option<Self>> {
        let mode = config.mode;
        if mode == Mode::Disabled {
            return Ok(None);
        }

        let ca_file = config.client_ca_file.trim();
        if ca_file.is_empty() {
            bail!(
                "{mode} requires a client CA bundle to authenticate callers, \
                 or {} to serve them unauthenticated",
                Mode::Disabled
            );
        }
        // The chart joins the allowlist into one variable, so one it left empty
        // arrives as a single blank entry rather than as no entries at all.
        let identities = config
            .allowed_identities
            .iter()
            .map(|identity| identity.trim())
            .filter(|identity| !identity.is_empty())
            .collect::<Vec<_>>();

        if mode == Mode::Enforce && identities.is_empty() {
            bail!(
                "{} requires at least one allowed SPIFFE identity",
                Mode::Enforce
            );
        }

        // Each refusal says what is wrong with the entry, because the operator
        // who wrote it has only this line to work from: the pod exits before
        // it serves anything.
        let mut allowed = HashSet::with_capacity(identities.len());
        for identity in identities {
            let parsed = SpiffeId::new(identity)
                .map_err(|error| eyre!("invalid SPIFFE workload identity {identity:?}: {error}"))?;

            if parsed.path().is_empty() {
                bail!(
                    "invalid SPIFFE workload identity {identity:?}: names the trust domain {} \
                     but no workload within it, so no caller can match it",
                    parsed.trust_domain()
                );
            }

            // Stored as `SpiffeId` renders it, which is how a caller's own
            // identity is read, so the two compare as written. Go rechecks
            // that here because its parser normalizes; ours does not, and
            // `a_parsed_identity_renders_exactly_as_it_was_written` is what
            // catches it starting to.
            if !allowed.insert(parsed.to_string()) {
                bail!("duplicate SPIFFE identity {identity:?}");
            }
        }

        Ok(Some(Self {
            mode,
            allowed,
            verifier: client_cert_verifier(ca_file)?,
        }))
    }

    /// The mode this `Authorizer` enforces.
    pub(crate) fn mode(&self) -> Mode {
        self.mode
    }

    /// How many identities are allowed through.
    pub(crate) fn allowed_identities(&self) -> usize {
        self.allowed.len()
    }

    /// The SPIFFE identity `peer` carries, once its chain checks out.
    fn identity(&self, peer: Option<&PeerCertificates>) -> Result<String, IdentityError> {
        let (leaf, intermediates) = peer
            .and_then(|certificates| certificates.split_first())
            .ok_or(IdentityError::Missing)?;

        self.verifier
            .verify_client_cert(leaf, intermediates, UnixTime::now())
            .map_err(IdentityError::Untrusted)?;

        let id = carbide_authn::validate_x509_certificate(leaf)
            .map_err(|_| IdentityError::NotAWorkload)?;
        if id.path().is_empty() {
            return Err(IdentityError::NotAWorkload);
        }
        Ok(id.to_string())
    }

    /// Whether `identity` may call the administrative routes.
    fn allows(&self, identity: &str) -> bool {
        self.allowed.contains(identity)
    }
}

/// Reads `path` as a PEM bundle and builds the verifier that checks callers
/// against it.
///
/// A certificate in the bundle that cannot be used fails the whole bundle,
/// which is more appropriate for a client CA. Text outside a PEM block is still
/// ignored.
fn client_cert_verifier(path: &str) -> eyre::Result<Arc<dyn ClientCertVerifier>> {
    let bundle = std::fs::read(path).wrap_err_with(|| format!("read client CA bundle {path:?}"))?;

    let mut reader = bundle.as_slice();
    let certificates = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .wrap_err_with(|| format!("read a certificate from the client CA bundle {path:?}"))?;

    let mut roots = RootCertStore::empty();
    for (position, certificate) in certificates.into_iter().enumerate() {
        roots.add(certificate).wrap_err_with(|| {
            format!(
                "use certificate {} of the client CA bundle {path:?}",
                position + 1
            )
        })?;
    }
    if roots.is_empty() {
        bail!("the client CA bundle {path:?} contains no certificates");
    }

    WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
    )
    .build()
    .wrap_err_with(|| format!("build a client verifier from the CA bundle {path:?}"))
}

/// Reads the mode `value` names, as the command line parses it.
///
/// The error is a `String` because that is what clap accepts; `eyre::Report`
/// is not a [`std::error::Error`].
fn parse_mode(value: &str) -> Result<Mode, String> {
    match value.trim() {
        "DISABLED" => Ok(Mode::Disabled),
        "AUDIT" => Ok(Mode::Audit),
        "ENFORCE" => Ok(Mode::Enforce),
        other => Err(format!(
            "authorization mode must be {:?}, {:?} or {:?}, got {other:?}",
            Mode::Disabled.to_string(),
            Mode::Audit.to_string(),
            Mode::Enforce.to_string(),
        )),
    }
}

/// Authenticates the caller of the routes it wraps.
///
/// [`Mode::Audit`] serves the request whatever the outcome, so it only records
/// what [`Mode::Enforce`] would have rejected.
pub(crate) async fn authorize(
    State(authorizer): State<Arc<Authorizer>>,
    request: Request,
    next: Next,
) -> Response {
    let route = request.uri().path();

    let outcome = authorizer.identity(request.extensions().get::<PeerCertificates>());
    let (identity, rejection) = match outcome {
        Ok(identity) if authorizer.allows(&identity) => (identity, None),
        Ok(identity) => (identity, Some(Rejection::not_allowed())),
        Err(error) => (String::new(), Some(Rejection::unidentified(&error))),
    };

    let Some(rejection) = rejection else {
        // Recorded on every call, because the request log carries no identity
        // and an audit rollout needs to see who got through as well as who did
        // not.
        tracing::info!(
            %route,
            authorization_mode = %authorizer.mode(),
            service_identity = %identity,
            "Site Manager authorization allowed caller"
        );
        return next.run(request).await;
    };

    tracing::warn!(
        %route,
        authorization_mode = %authorizer.mode(),
        service_identity = if identity.is_empty() { UNIDENTIFIED } else { identity.as_str() },
        rejection_reason = %rejection.reason,
        "Site Manager authorization rejected caller"
    );

    if authorizer.mode() == Mode::Enforce {
        return ApiError::new(rejection.status, rejection.message).into_response();
    }
    next.run(request).await
}

/// A caller [`Mode::Enforce`] would turn away: what it is told, and what the
/// log records about why.
struct Rejection {
    /// Status an enforcing deployment answers.
    status: StatusCode,
    /// What the caller is told, which says nothing a prober could use.
    message: &'static str,
    /// What the log records, which says exactly what was wrong.
    reason: String,
}

impl Rejection {
    /// A caller whose certificate could not be read or trusted.
    fn unidentified(error: &IdentityError) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: "A trusted client certificate is required",
            reason: error.to_string(),
        }
    }

    /// A trusted caller whose identity is not on the allowlist.
    fn not_allowed() -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: "SPIFFE identity is not allowed",
            reason: "SPIFFE identity is not allowed".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use axum::middleware::from_fn_with_state;
    use axum::routing::get;
    use rcgen::{
        BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
        KeyUsagePurpose, SanType, date_time_ymd,
    };
    use rustls::pki_types::CertificateDer;
    use tempfile::TempDir;
    use tower::ServiceExt;

    use super::*;

    /// The two identities a `nico-rest` release derives for its own callers.
    const API_IDENTITY: &str = "spiffe://nico.local/nico-rest/sa/nico-rest-api";
    const WORKFLOW_IDENTITY: &str = "spiffe://nico.local/nico-rest/sa/nico-rest-workflow";

    /// A CA that signs the client certificates of one test.
    struct TestCa {
        /// The CA's own certificate, as the bundle an `Authorizer` reads.
        pem: String,
        /// Signs the client certificates below.
        issuer: Issuer<'static, KeyPair>,
    }

    impl TestCa {
        fn new() -> Self {
            let mut params = CertificateParams::default();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
            let key = KeyPair::generate().expect("a CA key");
            let pem = params.self_signed(&key).expect("a CA certificate").pem();
            Self {
                pem,
                issuer: Issuer::new(params, key),
            }
        }

        /// Writes this CA where [`Authorizer::new`] reads it from.
        fn bundle(&self, directory: &TempDir) -> String {
            write(directory, "client-ca.crt", &self.pem)
        }

        /// A client certificate carrying `identity`.
        fn client(&self, identity: &str) -> Vec<CertificateDer<'static>> {
            self.issue(client_params(Some(identity)))
        }

        /// Signs `params`, which vary the parts the authorizer checks.
        fn issue(&self, params: CertificateParams) -> Vec<CertificateDer<'static>> {
            let key = KeyPair::generate().expect("a client key");
            vec![
                params
                    .signed_by(&key, &self.issuer)
                    .expect("a client certificate")
                    .der()
                    .clone(),
            ]
        }
    }

    /// A client certificate good in every respect but the ones a case varies.
    fn client_params(identity: Option<&str>) -> CertificateParams {
        let mut params = CertificateParams::default();
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        if let Some(identity) = identity {
            params.subject_alt_names =
                vec![SanType::URI(identity.try_into().expect("a literal URI"))];
        }
        params
    }

    /// Writes `contents` into `directory` and returns the path.
    fn write(directory: &TempDir, name: &str, contents: &str) -> String {
        let path = directory.path().join(name);
        std::fs::write(&path, contents).expect("the file writes");
        path.to_str().expect("a UTF-8 path").to_string()
    }

    fn config(mode: Mode, identities: &[&str], client_ca_file: &str) -> Config {
        Config {
            mode,
            allowed_identities: identities.iter().map(|id| (*id).to_string()).collect(),
            client_ca_file: client_ca_file.to_string(),
        }
    }

    /// The message `Authorizer::new` refused `config` with.
    fn refusal(config: &Config) -> String {
        let error = Authorizer::new(config).expect_err("the configuration is refused");
        format!("{error:#}")
    }

    /// Runs one request at `mode` through [`authorize`], and reports the status
    /// it was answered with and whether the handler behind it ran.
    async fn call(
        ca: &TestCa,
        directory: &TempDir,
        mode: Mode,
        chain: Option<Vec<CertificateDer<'static>>>,
    ) -> (StatusCode, bool) {
        let authorizer = Authorizer::new(&config(
            mode,
            &[API_IDENTITY, WORKFLOW_IDENTITY],
            &ca.bundle(directory),
        ))
        .expect("the configuration is valid")
        .expect("a mode other than DISABLED builds an authorizer");

        let served = Arc::new(AtomicBool::new(false));
        let reached = Arc::clone(&served);
        let router = Router::new()
            .route(
                "/v1/site/{uuid}",
                get(move || {
                    let reached = Arc::clone(&reached);
                    async move {
                        reached.store(true, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            )
            .route_layer(from_fn_with_state(Arc::new(authorizer), authorize));

        let mut request = Request::get("/v1/site/uuid")
            .body(Body::empty())
            .expect("a literal request");
        if let Some(chain) = chain {
            request
                .extensions_mut()
                .insert(PeerCertificates::new(chain));
        }

        let response = router.oneshot(request).await.expect("the router answers");
        (response.status(), served.load(Ordering::SeqCst))
    }

    #[test]
    fn only_the_three_spellings_name_a_mode() {
        for (value, mode) in [
            ("DISABLED", Mode::Disabled),
            ("AUDIT", Mode::Audit),
            (" ENFORCE ", Mode::Enforce),
        ] {
            assert_eq!(parse_mode(value), Ok(mode), "{value:?}");
        }

        // The command line defaults an unset mode, so a mode that arrives
        // empty is a blank value someone supplied, and reading it as DISABLED
        // would open the routes by accident.
        for value in ["", "enforce", "Disabled", "off"] {
            let error = parse_mode(value).expect_err("not a mode");
            assert!(error.contains("authorization mode must be"), "{value:?}");
        }
    }

    #[test]
    fn disabled_builds_no_authorizer_and_reads_nothing() {
        // Short-circuits before the allowlist and the CA, so neither has to be
        // usable: this is the only way to serve the routes unauthenticated.
        let authorizer = Authorizer::new(&config(
            Mode::Disabled,
            &["not-a-spiffe-id"],
            "/nonexistent",
        ))
        .expect("DISABLED is valid on its own");
        assert!(authorizer.is_none());
    }

    #[test]
    fn the_modes_that_authenticate_build_an_authorizer() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let bundle = TestCa::new().bundle(&directory);

        for (mode, identities) in [(Mode::Audit, &[][..]), (Mode::Enforce, &[API_IDENTITY][..])] {
            let authorizer = Authorizer::new(&config(mode, identities, &bundle))
                .expect("the configuration is valid")
                .expect("a mode other than DISABLED builds an authorizer");
            assert_eq!(authorizer.mode(), mode);
            assert_eq!(authorizer.allowed_identities(), identities.len());
        }
    }

    #[test]
    fn authenticating_without_a_client_ca_is_refused() {
        // Forgetting the CA must not quietly leave the routes open.
        for mode in [Mode::Audit, Mode::Enforce] {
            let refusal = refusal(&config(mode, &[API_IDENTITY], "  "));
            assert!(refusal.contains(&format!("{mode} requires a client CA bundle")));
            assert!(refusal.contains("DISABLED"));
        }
    }

    #[test]
    fn enforcing_without_an_allowlist_is_refused() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let bundle = TestCa::new().bundle(&directory);

        // The chart joins the allowlist into one variable, so one it left
        // empty arrives as a blank entry and has to be refused the same way an
        // absent one is, rather than as an unreadable identity.
        for identities in [&[][..], &[""][..], &["  "][..]] {
            assert!(
                refusal(&config(Mode::Enforce, identities, &bundle))
                    .contains("requires at least one allowed SPIFFE identity"),
                "{identities:?} names no identity"
            );
        }
    }

    /// The allowlist is matched against the identity read off a certificate
    /// by string, so a [`SpiffeId`] that rendered differently from the way it
    /// was written would quietly stop matching the caller it names. Nothing
    /// in `Authorizer::new` checks for that, because nothing here normalizes;
    /// this is what fails if that changes.
    #[test]
    fn a_parsed_identity_renders_exactly_as_it_was_written() {
        for identity in [
            API_IDENTITY,
            WORKFLOW_IDENTITY,
            "spiffe://nico.local/nico-rest/operator/site-roll",
            "spiffe://example.org/sa/api",
            "spiffe://nico-1.local/a_b/c-d/e.f",
            "spiffe://nico.local/sa/API",
        ] {
            let parsed = SpiffeId::new(identity).expect("a workload identity");
            assert_eq!(parsed.to_string(), identity);
        }
    }

    #[test]
    fn an_allowlist_entry_the_chart_left_blank_is_dropped() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let bundle = TestCa::new().bundle(&directory);

        let authorizer = Authorizer::new(&config(Mode::Audit, &["", API_IDENTITY], &bundle))
            .expect("a blank entry is dropped rather than refused")
            .expect("AUDIT builds an authorizer");
        assert_eq!(authorizer.allowed_identities(), 1);
    }

    #[test]
    fn an_allowlist_entry_that_is_not_a_workload_identity_is_refused() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let bundle = TestCa::new().bundle(&directory);

        // Every refusal names the entry and says what is wrong with it, so an
        // operator can fix the value without reading this crate.
        for (identity, reason) in [
            ("spiffe://nico.local", "but no workload within it"),
            (
                "https://example.test/sa/api",
                "scheme is missing or invalid",
            ),
            (
                "spiffe://nico.local/sa/api/",
                "path cannot have a trailing slash",
            ),
            (
                "spiffe://nico.local//sa/api",
                "path cannot contain empty segments",
            ),
            (
                "spiffe://NICO.local/sa/api",
                "trust domain characters are limited",
            ),
        ] {
            let refusal = refusal(&config(Mode::Audit, &[identity], &bundle));
            assert!(
                refusal.contains("invalid SPIFFE workload identity"),
                "{identity:?}: {refusal}"
            );
            assert!(refusal.contains(identity), "{identity:?}: {refusal}");
            assert!(refusal.contains(reason), "{identity:?}: {refusal}");
        }
    }

    #[test]
    fn a_repeated_allowlist_entry_is_refused() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let bundle = TestCa::new().bundle(&directory);

        assert!(
            refusal(&config(Mode::Audit, &[API_IDENTITY, API_IDENTITY], &bundle))
                .contains("duplicate SPIFFE identity")
        );
    }

    #[test]
    fn a_client_ca_that_cannot_be_used_is_refused() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let missing = directory.path().join("missing.crt");
        let empty = write(&directory, "empty.crt", "not a certificate");

        assert!(
            refusal(&config(
                Mode::Audit,
                &[],
                missing.to_str().expect("a UTF-8 path")
            ))
            .contains("read client CA bundle")
        );
        assert!(refusal(&config(Mode::Audit, &[], &empty)).contains("contains no certificates"));
    }

    #[test]
    fn a_broken_certificate_fails_the_whole_client_ca_bundle() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let good = TestCa::new().pem;

        // Each bundle pairs a usable CA with one an operator meant to trust
        // and cannot. Keeping the usable one and dropping the other would
        // answer every caller the broken one signs with a `401`, saying
        // nothing about why.
        for (name, broken, reasons) in [
            (
                "a body that is not base64",
                "-----BEGIN CERTIFICATE-----\nnot base64 at all!\n-----END CERTIFICATE-----\n"
                    .to_string(),
                &["read a certificate from the client CA bundle"][..],
            ),
            (
                "a section that never ends",
                "-----BEGIN CERTIFICATE-----\nMIIBhzCCAS2gAwIBAgIUAAAAAA==\n".to_string(),
                &["read a certificate from the client CA bundle"][..],
            ),
            (
                "base64 that is not a certificate",
                format!(
                    "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
                    base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        b"this decodes but is not a certificate"
                    )
                ),
                // Which one, and what rustls made of it.
                &["use certificate 2 of the client CA bundle", "BadEncoding"][..],
            ),
        ] {
            let bundle = write(&directory, "broken.crt", &format!("{good}{broken}"));
            let refusal = refusal(&config(Mode::Audit, &[], &bundle));
            for reason in reasons {
                assert!(refusal.contains(reason), "{name}: {refusal}");
            }
        }
    }

    #[test]
    fn a_client_ca_bundle_may_name_more_than_one_ca() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let (outgoing, incoming) = (TestCa::new(), TestCa::new());

        // What a CA rotation looks like while both halves are trusted, which
        // is the case the strictness above must not refuse.
        let bundle = write(
            &directory,
            "rotating.crt",
            &format!("{}{}", outgoing.pem, incoming.pem),
        );

        assert!(
            Authorizer::new(&config(Mode::Audit, &[API_IDENTITY], &bundle))
                .expect("both CAs are usable")
                .is_some()
        );
    }

    #[test]
    fn a_client_ca_bundle_may_be_annotated() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let ca = TestCa::new();

        // Text outside a PEM block is what tools that write bundles leave
        // behind, so it has to read the same as a bare bundle.
        let annotated = write(
            &directory,
            "annotated.crt",
            &format!(
                "# Site callers, issued by the nico-rest CA\nsubject=CN = nico-rest\n\n{}\n\
                 # end of bundle\n",
                ca.pem.trim()
            ),
        );

        let authorizer = Authorizer::new(&config(Mode::Audit, &[API_IDENTITY], &annotated))
            .expect("the annotations are ignored")
            .expect("AUDIT builds an authorizer");
        assert_eq!(authorizer.allowed_identities(), 1);
    }

    #[test]
    fn rolling_the_client_ca_takes_a_restart() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let original = TestCa::new();
        let bundle = original.bundle(&directory);
        let authorizer = Authorizer::new(&config(Mode::Enforce, &[API_IDENTITY], &bundle))
            .expect("the configuration is valid")
            .expect("ENFORCE builds an authorizer");

        // Replaced underneath a built `Authorizer`, the way a rolled CA Secret
        // reaches the mounted volume.
        let rolled = TestCa::new();
        std::fs::write(&bundle, &rolled.pem).expect("the bundle writes");

        // The serving keypair and the Cert Manager identity are reread on a
        // timer; this root is read once. Callers signed by the CA the process
        // started with keep working, and callers signed by the new one are
        // refused until it restarts. Pinned here so that changing it is a
        // decision rather than an accident.
        assert!(matches!(
            authorizer.identity(Some(&PeerCertificates::new(original.client(API_IDENTITY)))),
            Ok(identity) if identity == API_IDENTITY
        ));
        assert!(matches!(
            authorizer.identity(Some(&PeerCertificates::new(rolled.client(API_IDENTITY)))),
            Err(IdentityError::Untrusted(_))
        ));
    }

    #[tokio::test]
    async fn an_allowed_caller_reaches_the_handler() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let ca = TestCa::new();

        for identity in [API_IDENTITY, WORKFLOW_IDENTITY] {
            let chain = Some(ca.client(identity));
            assert_eq!(
                call(&ca, &directory, Mode::Enforce, chain).await,
                (StatusCode::OK, true),
                "{identity} is on the allowlist"
            );
        }
    }

    #[tokio::test]
    async fn a_trusted_caller_outside_the_allowlist_is_forbidden() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let ca = TestCa::new();
        let chain = Some(ca.client("spiffe://nico.local/nico-rest/sa/stranger"));

        assert_eq!(
            call(&ca, &directory, Mode::Enforce, chain).await,
            (StatusCode::FORBIDDEN, false)
        );
    }

    #[tokio::test]
    async fn a_caller_without_a_usable_certificate_is_unauthorized() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let ca = TestCa::new();
        let other_ca = TestCa::new();

        let mut expired = client_params(Some(API_IDENTITY));
        expired.not_before = date_time_ymd(2020, 1, 1);
        expired.not_after = date_time_ymd(2021, 1, 1);

        let mut server_only = client_params(Some(API_IDENTITY));
        server_only.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

        for (name, chain) in [
            ("no certificate at all", None),
            (
                "an empty chain, as a caller that presented none",
                Some(vec![]),
            ),
            (
                "a certificate from another CA",
                Some(other_ca.client(API_IDENTITY)),
            ),
            (
                "a certificate carrying no SPIFFE URI",
                Some(ca.issue(client_params(None))),
            ),
            ("an expired certificate", Some(ca.issue(expired))),
            (
                "a certificate that cannot be used for client auth",
                Some(ca.issue(server_only)),
            ),
        ] {
            assert_eq!(
                call(&ca, &directory, Mode::Enforce, chain).await,
                (StatusCode::UNAUTHORIZED, false),
                "{name} identifies no caller"
            );
        }
    }

    #[tokio::test]
    async fn audit_serves_every_caller_it_would_have_turned_away() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let ca = TestCa::new();
        let other_ca = TestCa::new();

        for (name, chain) in [
            ("no certificate at all", None),
            (
                "a certificate from another CA",
                Some(other_ca.client(API_IDENTITY)),
            ),
            (
                "an identity outside the allowlist",
                Some(ca.client("spiffe://nico.local/nico-rest/sa/stranger")),
            ),
            ("an allowed identity", Some(ca.client(API_IDENTITY))),
        ] {
            assert_eq!(
                call(&ca, &directory, Mode::Audit, chain).await,
                (StatusCode::OK, true),
                "audit records {name} and serves it anyway"
            );
        }
    }
}
