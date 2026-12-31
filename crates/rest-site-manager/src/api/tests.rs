// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The routes end to end, over a fake Kubernetes API.
//!
//! These pin the contract the REST API, Workflow and Site Agent read: the
//! status code, the body, and what the Site resource looks like afterwards.
//! The scenarios that reach Cert Manager are not here -- every case below is
//! answered before the first certificate request.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use prometheus::Registry;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::{
    SiteCreds, Sites, System, decode_body, is_already_exists, is_not_found, site_error,
    site_resource_name,
};
use crate::api::error::ApiError;
use crate::authz::{self, Authorizer};
use crate::middleware::metrics::RequestMetrics;
use crate::{certmanager, crds, server};

/// Namespace the handlers are built against, as the chart's default.
const NAMESPACE: &str = "nico-rest";

/// A Site UUID in the shape the REST API sends.
const SITE_UUID: &str = "11111111-2222-3333-4444-555555555555";

/// Where the fake API server serves `sites.forge.nvidia.io/v1` from.
const SITES_PATH: &str = "/apis/forge.nvidia.io/v1/namespaces/nico-rest/sites";

/// A Kubernetes API server holding Sites in memory.
///
/// It answers the four calls the handlers make -- create, get, delete and a
/// status replace -- and nothing else, so an unexpected call shows up as a
/// `500` rather than passing silently.
#[derive(Clone, Default)]
struct FakeKube {
    sites: Arc<Mutex<BTreeMap<String, Value>>>,
    requests: Arc<Mutex<usize>>,
}

impl FakeKube {
    /// A server holding `sites`, each keyed by its `metadata.name`.
    fn holding(sites: impl IntoIterator<Item = Value>) -> Self {
        let fake = Self::default();
        for site in sites {
            let name = site["metadata"]["name"]
                .as_str()
                .expect("a fixture names its Site")
                .to_string();
            fake.sites
                .lock()
                .expect("the store is not poisoned")
                .insert(name, site);
        }
        fake
    }

    /// The stored Site called `name`.
    fn site(&self, name: &str) -> Option<Value> {
        self.sites
            .lock()
            .expect("the store is not poisoned")
            .get(name)
            .cloned()
    }

    /// How many Sites are stored.
    fn len(&self) -> usize {
        self.sites.lock().expect("the store is not poisoned").len()
    }

    /// How many HTTP requests reached this server.
    fn request_count(&self) -> usize {
        *self.requests.lock().expect("the counter is not poisoned")
    }

    /// A `kube::Client` whose requests this server answers.
    fn client(&self) -> kube::Client {
        let fake = self.clone();
        let service = tower::service_fn(move |request: Request<kube::client::Body>| {
            let fake = fake.clone();
            async move {
                *fake.requests.lock().expect("the counter is not poisoned") += 1;
                let (parts, body) = request.into_parts();
                let bytes = body
                    .collect()
                    .await
                    .expect("the client sends a complete body")
                    .to_bytes();
                let (status, payload) = fake.answer(&parts.method, parts.uri.path(), &bytes);
                Ok::<_, std::convert::Infallible>(
                    Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(payload.to_string().into_bytes()))
                        .expect("a literal response"),
                )
            }
        });
        kube::Client::new(service, NAMESPACE)
    }

    /// The reply to one API call.
    fn answer(&self, method: &Method, path: &str, body: &[u8]) -> (StatusCode, Value) {
        let mut sites = self.sites.lock().expect("the store is not poisoned");

        let Some(rest) = path.strip_prefix(SITES_PATH) else {
            return failure(StatusCode::NOT_FOUND, "no such path", "NotFound");
        };
        let (name, is_status) = match rest.strip_prefix('/') {
            None | Some("") => (String::new(), false),
            Some(tail) => match tail.strip_suffix("/status") {
                Some(name) => (name.to_string(), true),
                None => (tail.to_string(), false),
            },
        };

        match (method, is_status) {
            (&Method::POST, false) => {
                let site: Value = serde_json::from_slice(body).expect("the client sends JSON");
                let name = site["metadata"]["name"]
                    .as_str()
                    .expect("the handler names its Site")
                    .to_string();
                if sites.contains_key(&name) {
                    return failure(
                        StatusCode::CONFLICT,
                        &format!("sites.forge.nvidia.io \"{name}\" already exists"),
                        "AlreadyExists",
                    );
                }
                sites.insert(name, site.clone());
                (StatusCode::CREATED, site)
            }
            (&Method::GET, false) => match sites.get(&name) {
                Some(site) => (StatusCode::OK, site.clone()),
                None => not_found(&name),
            },
            (&Method::DELETE, false) => match sites.remove(&name) {
                Some(site) => (StatusCode::OK, site),
                None => not_found(&name),
            },
            (&Method::PUT, true) => {
                if !sites.contains_key(&name) {
                    return not_found(&name);
                }
                let submitted: Value = serde_json::from_slice(body).expect("the client sends JSON");
                // Only the status subresource is writable through this path,
                // which is what makes the handlers' spec writes impossible.
                let site = sites.get_mut(&name).expect("checked just above");
                site["status"] = submitted["status"].clone();
                (StatusCode::OK, site.clone())
            }
            _ => failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("the fake API does not serve {method} {path}"),
                "InternalError",
            ),
        }
    }
}

/// The reply Kubernetes sends for an absent Site.
fn not_found(name: &str) -> (StatusCode, Value) {
    failure(
        StatusCode::NOT_FOUND,
        &format!("sites.forge.nvidia.io \"{name}\" not found"),
        "NotFound",
    )
}

/// A Kubernetes `Status` carrying a failure.
fn failure(status: StatusCode, message: &str, reason: &str) -> (StatusCode, Value) {
    (
        status,
        json!({
            "kind": "Status",
            "apiVersion": "v1",
            "status": "Failure",
            "message": message,
            "reason": reason,
            "code": status.as_u16(),
        }),
    )
}

/// A Site resource as the create handler leaves one.
fn stored_site(bootstrap_state: &str, passcode: &str, expiry: &str) -> Value {
    json!({
        "apiVersion": "forge.nvidia.io/v1",
        "kind": "Site",
        "metadata": { "name": format!("site-{SITE_UUID}"), "namespace": NAMESPACE },
        "spec": {
            "uuid": SITE_UUID,
            "sitename": "site-a",
            "provider": "provider-a",
            "fcorg": "org-a",
        },
        "status": {
            "otp": { "passcode": passcode, "timestamp": expiry },
            "bootstrapstate": bootstrap_state,
            "controlplanestatus": "Ready",
        },
    })
}

/// An RFC 3339 instant `hours` from now, as a stored expiry.
fn expiry_in(hours: i64) -> String {
    (time::OffsetDateTime::now_utc() + time::Duration::hours(hours))
        .format(&time::format_description::well_known::Rfc3339)
        .expect("a near-future instant formats")
}

/// Site Manager's routes over `kube`, with its limits and error envelope.
///
/// The Cert Manager client points at a port nothing listens on: it exists so
/// the credentials handler can be built, and every case here is answered
/// before it would be used.
async fn app(kube: &FakeKube, directory: &Path) -> Router {
    app_authorized_by(kube, directory, None).await
}

/// Site Manager's routes over `kube`, with `authorizer` gating the Site
/// routes. `None` leaves them open, as a `DISABLED` deployment does.
async fn app_authorized_by(
    kube: &FakeKube,
    directory: &Path,
    authorizer: Option<Arc<Authorizer>>,
) -> Router {
    let sites = kube::Api::namespaced_with(kube.client(), NAMESPACE, &crds::api_resource());
    let registry = Registry::new();
    let request_metrics =
        RequestMetrics::register("test", &registry).expect("a fresh registry is empty");

    let routes = super::router(
        System {
            version: "v0.0.0-test",
            registry,
        },
        Sites {
            api: sites.clone(),
            otp_validity: Duration::from_secs(24 * 3600),
        },
        SiteCreds {
            sites,
            cert_manager: Arc::new(unreachable_cert_manager(directory).await),
        },
        request_metrics,
        authorizer,
    );

    // `axum_server` supplies this per connection; `oneshot` has none.
    server::app(routes).layer(axum::Extension(ConnectInfo(
        "127.0.0.1:54321"
            .parse::<SocketAddr>()
            .expect("a literal socket address"),
    )))
}

/// A Cert Manager client that is configured but cannot be reached.
async fn unreachable_cert_manager(directory: &Path) -> certmanager::Client {
    let authority = rcgen::generate_simple_self_signed(vec!["cert-manager".to_string()])
        .expect("a self-signed CA");
    let ca_path = directory.join("ca.crt");
    std::fs::write(&ca_path, authority.cert.pem()).expect("write the CA bundle");

    certmanager::Client::new(
        &certmanager::Options {
            // Port 1 is reserved and unbound, so a request fails rather than
            // reaching something else on the test machine.
            url: "https://127.0.0.1:1".to_string(),
            ca_path: ca_path.to_string_lossy().into_owned(),
            ..certmanager::Options::default()
        },
        // No identity is configured, so nothing refreshes one.
        CancellationToken::new(),
    )
    .await
    .expect("a client over a readable CA bundle")
}

/// Sends `request` and returns its status and body.
async fn call(app: Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a complete body");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, body)
}

/// A `POST` with `body` and no `Content-Type`, as the REST API sends.
fn post(path: &str, body: Value) -> Request<Body> {
    Request::post(path)
        .body(Body::from(body.to_string()))
        .expect("a literal request")
}

#[tokio::test]
async fn creating_a_site_stores_its_spec_and_an_unspent_otp() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::default();
    let (status, body) = call(
        app(&kube, directory.path()).await,
        post(
            "/v1/site",
            json!({
                "siteuuid": SITE_UUID,
                "name": "site-a",
                "provider": "provider-a",
                "fcorg": "org-a",
            }),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, Value::Null, "create answers with no body");

    let site = kube
        .site(&format!("site-{SITE_UUID}"))
        .expect("the Site was stored");
    assert_eq!(
        site["spec"],
        json!({
            "uuid": SITE_UUID,
            "sitename": "site-a",
            "provider": "provider-a",
            "fcorg": "org-a",
        })
    );
    assert_eq!(site["status"]["bootstrapstate"], "AwaitHandshake");
    // 20 random bytes, URL-safe base64 with padding.
    assert_eq!(
        site["status"]["otp"]["passcode"]
            .as_str()
            .expect("a passcode")
            .len(),
        28
    );
    assert!(
        site["status"]["otp"]["timestamp"]
            .as_str()
            .expect("an expiry")
            .ends_with('Z'),
        "the stored expiry is RFC 3339 in UTC"
    );
}

#[tokio::test]
async fn creating_a_site_that_already_exists_is_a_bad_request() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("AwaitHandshake", "passcode", &expiry_in(24))]);

    let (status, body) = call(
        app(&kube, directory.path()).await,
        post("/v1/site", json!({ "siteuuid": SITE_UUID })),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["message"], "Site already exists");
}

#[tokio::test]
async fn creating_a_site_from_an_unreadable_body_is_a_bad_request() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::default();

    let (status, body) = call(
        app(&kube, directory.path()).await,
        Request::post("/v1/site")
            .body(Body::from("not json"))
            .expect("a literal request"),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["message"],
        "Failed to parse request data, potentially invalid structure"
    );
    assert_eq!(kube.len(), 0, "nothing is stored for a rejected body");
}

#[tokio::test]
async fn reading_a_site_returns_every_field_the_rest_api_expects() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site(
        "AwaitHandshake",
        "passcode",
        "2026-11-24T04:00:00Z",
    )]);

    let (status, body) = call(
        app(&kube, directory.path()).await,
        Request::get(format!("/v1/site/{SITE_UUID}"))
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "siteuuid": SITE_UUID,
            "name": "site-a",
            "provider": "provider-a",
            "fcorg": "org-a",
            "bootstrapstate": "AwaitHandshake",
            "controlplanestatus": "Ready",
            "otp": "passcode",
            "otpexpiry": "2026-11-24T04:00:00Z",
        })
    );
}

#[tokio::test]
async fn reading_a_site_with_an_unreadable_expiry_returns_a_null_one() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("AwaitHandshake", "passcode", "not-a-timestamp")]);

    let (status, body) = call(
        app(&kube, directory.path()).await,
        Request::get(format!("/v1/site/{SITE_UUID}"))
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["otp"], "passcode");
    assert_eq!(body["otpexpiry"], serde_json::Value::Null);
}

#[tokio::test]
async fn reading_a_site_that_does_not_exist_is_a_not_found() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::default();

    let (status, body) = call(
        app(&kube, directory.path()).await,
        Request::get(format!("/v1/site/{SITE_UUID}"))
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["message"], "Site not found");
}

#[tokio::test]
async fn deleting_a_site_removes_it() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("HandshakeComplete", "passcode", &expiry_in(-1))]);

    let (status, _) = call(
        app(&kube, directory.path()).await,
        Request::delete(format!("/v1/site/{SITE_UUID}"))
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(kube.len(), 0);
}

#[tokio::test]
async fn deleting_a_site_that_does_not_exist_is_a_not_found() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::default();

    let (status, body) = call(
        app(&kube, directory.path()).await,
        Request::delete(format!("/v1/site/{SITE_UUID}"))
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["message"], "Site not found");
}

#[tokio::test]
async fn registering_a_site_completes_its_bootstrap_state() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("HandshakeComplete", "passcode", &expiry_in(24))]);

    let (status, _) = call(
        app(&kube, directory.path()).await,
        post(&format!("/v1/site/register/{SITE_UUID}"), json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let site = kube.site(&format!("site-{SITE_UUID}")).expect("the Site");
    assert_eq!(site["status"]["bootstrapstate"], "RegistrationComplete");
    // The passcode is left as it was; registration does not reissue one.
    assert_eq!(site["status"]["otp"]["passcode"], "passcode");
    assert_eq!(site["status"]["controlplanestatus"], "Ready");
}

#[tokio::test]
async fn rolling_a_site_replaces_its_passcode_and_reopens_the_handshake() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("HandshakeComplete", "spent", &expiry_in(-1))]);

    let (status, _) = call(
        app(&kube, directory.path()).await,
        post(&format!("/v1/site/roll/{SITE_UUID}"), json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let site = kube.site(&format!("site-{SITE_UUID}")).expect("the Site");
    assert_eq!(site["status"]["bootstrapstate"], "AwaitHandshake");
    assert_ne!(site["status"]["otp"]["passcode"], "spent");
    assert_eq!(
        site["status"]["controlplanestatus"], "Ready",
        "a roll leaves the control plane status another writer owns"
    );
}

#[tokio::test]
async fn a_method_the_site_route_does_not_serve_is_refused() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::default();
    let app = app(&kube, directory.path()).await;

    let (status, body) = call(
        app.clone(),
        Request::put(format!("/v1/site/{SITE_UUID}"))
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;

    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["message"], "Method Not Allowed");

    let custom_method = Method::from_bytes(b"BOGUS").expect("valid RFC 9110 method token");
    let (bogus_status, _) = call(
        app.clone(),
        Request::builder()
            .method(custom_method)
            .uri("/healthz")
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;
    assert_eq!(bogus_status, StatusCode::METHOD_NOT_ALLOWED);

    let (ok_status, _) = call(
        app.clone(),
        Request::get("/healthz")
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;
    assert_eq!(ok_status, StatusCode::OK);

    let (_, scrape) = call(
        app,
        Request::get("/metrics")
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;
    let scrape = scrape.as_str().expect("the scrape is text");
    assert!(
        scrape.contains(
            r#"test_http_requests_total{method="GET",path="/healthz",status_code="200"} 1"#
        ),
        "{scrape}"
    );
    assert!(!scrape.contains(r#"status_code="405""#), "{scrape}");
    assert!(!scrape.contains(r#"method="BOGUS""#), "{scrape}");
    assert!(!scrape.contains(r#"method="PUT""#), "{scrape}");
}

#[tokio::test]
async fn credentials_for_a_site_that_does_not_exist_name_its_uuid() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::default();

    let (status, body) = call(
        app(&kube, directory.path()).await,
        post(
            "/v1/sitecreds",
            json!({ "siteuuid": SITE_UUID, "otp": "passcode" }),
        ),
    )
    .await;

    // A `500`, not a `404`: Site Agent retries on `5xx` and gives up on `4xx`,
    // and a Site whose status has not been written yet has to be retried.
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["message"], format!("Site {SITE_UUID} not found"));
}

#[tokio::test]
async fn credentials_for_a_spent_otp_are_refused() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("HandshakeComplete", "passcode", &expiry_in(24))]);

    let (status, body) = call(
        app(&kube, directory.path()).await,
        post(
            "/v1/sitecreds",
            json!({ "siteuuid": SITE_UUID, "otp": "passcode" }),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["message"], "OTP already used");
}

#[tokio::test]
async fn credentials_for_a_wrong_otp_are_refused() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("AwaitHandshake", "passcode", &expiry_in(24))]);

    let (status, body) = call(
        app(&kube, directory.path()).await,
        post(
            "/v1/sitecreds",
            json!({ "siteuuid": SITE_UUID, "otp": "guessed" }),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["message"], "Bad OTP");
    assert_eq!(
        kube.site(&format!("site-{SITE_UUID}")).expect("the Site")["status"]["bootstrapstate"],
        "AwaitHandshake",
        "a wrong passcode does not spend the real one"
    );
}

#[tokio::test]
async fn credentials_for_an_expired_otp_are_refused() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("AwaitHandshake", "passcode", &expiry_in(-1))]);

    let (status, body) = call(
        app(&kube, directory.path()).await,
        post(
            "/v1/sitecreds",
            json!({ "siteuuid": SITE_UUID, "otp": "passcode" }),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["message"], "OTP expired");
}

#[tokio::test]
async fn credentials_for_an_unreadable_expiry_are_refused() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("AwaitHandshake", "passcode", "")]);

    let (status, body) = call(
        app(&kube, directory.path()).await,
        post(
            "/v1/sitecreds",
            json!({ "siteuuid": SITE_UUID, "otp": "passcode" }),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["message"], "Failed to parse OTP expiry, check logs");
}

#[tokio::test]
async fn the_system_routes_answer_without_a_kubernetes_call() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::default();

    for (path, expected) in [("/healthz", "ok\n"), ("/version", "v0.0.0-test\n")] {
        let (status, body) = call(
            app(&kube, directory.path()).await,
            Request::get(path)
                .body(Body::empty())
                .expect("a literal request"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, Value::String(expected.to_string()), "{path}");
    }
}

/// An authorizer that enforces against a CA nothing here holds a certificate
/// from, so every gated route answers without running its handler.
fn enforcing_authorizer(directory: &Path) -> Option<Arc<Authorizer>> {
    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let key = rcgen::KeyPair::generate().expect("a CA key");
    let pem = params.self_signed(&key).expect("a CA certificate").pem();

    let path = directory.join("client-ca.crt");
    std::fs::write(&path, pem).expect("the bundle writes");

    let authorizer = Authorizer::new(&authz::Config {
        mode: authz::Mode::Enforce,
        allowed_identities: vec!["spiffe://nico.local/nico-rest/sa/nico-rest-api".to_string()],
        client_ca_file: path.to_str().expect("a UTF-8 path").to_string(),
    })
    .expect("the configuration is valid")
    .expect("ENFORCE builds an authorizer");
    Some(Arc::new(authorizer))
}

#[tokio::test]
async fn the_site_routes_refuse_a_caller_carrying_no_identity() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("AwaitHandshake", "passcode", &expiry_in(24))]);
    let authorizer = enforcing_authorizer(directory.path());
    let app = app_authorized_by(&kube, directory.path(), authorizer).await;

    for (method, path) in [
        (Method::POST, "/v1/site".to_string()),
        (Method::GET, format!("/v1/site/{SITE_UUID}")),
        (Method::DELETE, format!("/v1/site/{SITE_UUID}")),
        (Method::POST, format!("/v1/site/roll/{SITE_UUID}")),
        (Method::POST, format!("/v1/site/register/{SITE_UUID}")),
        (
            Method::from_bytes(b"BOGUS").expect("valid RFC 9110 method token"),
            format!("/v1/site/{SITE_UUID}"),
        ),
    ] {
        let (status, body) = call(
            app.clone(),
            Request::builder()
                .method(method.clone())
                .uri(&path)
                .body(Body::empty())
                .expect("a literal request"),
        )
        .await;

        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(
            body["message"], "A trusted client certificate is required",
            "{method} {path}"
        );
    }

    let (_, scrape) = call(
        app,
        Request::get("/metrics")
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;
    let scrape = scrape.as_str().expect("the scrape is text");
    assert!(
        scrape.contains(
            r#"test_http_requests_total{method="GET",path="/v1/site/:uuid",status_code="401"} 1"#
        ),
        "{scrape}"
    );
    assert!(!scrape.contains(r#"method="BOGUS""#), "{scrape}");

    assert_eq!(
        kube.site(&format!("site-{SITE_UUID}")).expect("the Site")["status"]["bootstrapstate"],
        "AwaitHandshake",
        "a refused caller changed nothing"
    );
}

#[tokio::test]
async fn the_bootstrap_and_system_routes_stay_open_to_a_caller_carrying_no_identity() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("AwaitHandshake", "passcode", &expiry_in(24))]);
    let authorizer = enforcing_authorizer(directory.path());

    // A Site bootstrapping itself has only its OTP, so the handler answers --
    // here refusing a wrong one, which proves it ran.
    let (status, body) = call(
        app_authorized_by(&kube, directory.path(), authorizer.clone()).await,
        post(
            "/v1/sitecreds",
            json!({ "siteuuid": SITE_UUID, "otp": "guessed" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["message"], "Bad OTP");

    // The kubelet and Prometheus hold no certificate either.
    for (path, expected) in [("/healthz", "ok\n"), ("/version", "v0.0.0-test\n")] {
        let (status, body) = call(
            app_authorized_by(&kube, directory.path(), authorizer.clone()).await,
            Request::get(path)
                .body(Body::empty())
                .expect("a literal request"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, Value::String(expected.to_string()), "{path}");
    }
}

#[tokio::test]
async fn answered_site_requests_are_counted_under_the_route_template() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::default();
    let app = app(&kube, directory.path()).await;
    let other_uuid = "22222222-3333-4444-5555-666666666666";

    for uuid in [SITE_UUID, other_uuid] {
        let (status, _) = call(
            app.clone(),
            Request::get(format!("/v1/site/{uuid}"))
                .body(Body::empty())
                .expect("a literal request"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    let (_, scrape) = call(
        app,
        Request::get("/metrics")
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;
    let scrape = scrape.as_str().expect("the scrape is text");

    assert!(
        scrape.contains(
            r#"test_http_requests_total{method="GET",path="/v1/site/:uuid",status_code="404"} 2"#
        ),
        "{scrape}"
    );
    assert!(
        scrape
            .contains(r#"test_http_duration_seconds_count{method="GET",path="/v1/site/:uuid"} 2"#),
        "{scrape}"
    );
    assert!(!scrape.contains(SITE_UUID), "{scrape}");
    assert!(!scrape.contains(other_uuid), "{scrape}");
}

#[tokio::test(start_paused = true)]
async fn a_deadline_timeout_is_counted_and_logged_while_unmatched_paths_are_not_counted() {
    use std::io::Write;

    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::layer::SubscriberExt;

    #[derive(Clone, Default)]
    struct BufferWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for BufferWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("log buffer lock")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let directory = tempfile::tempdir().expect("a temporary directory");
    let stalling_kube = kube::Client::new(
        tower::service_fn(|_request: Request<kube::client::Body>| async {
            std::future::pending::<Result<Response<kube::client::Body>, std::convert::Infallible>>()
                .await
        }),
        NAMESPACE,
    );
    let sites = kube::Api::namespaced_with(stalling_kube, NAMESPACE, &crds::api_resource());
    let registry = Registry::new();
    let request_metrics =
        RequestMetrics::register("test", &registry).expect("a fresh registry is empty");
    let routes = super::router(
        System {
            version: "v0.0.0-test",
            registry,
        },
        Sites {
            api: sites.clone(),
            otp_validity: Duration::from_secs(24 * 3600),
        },
        SiteCreds {
            sites,
            cert_manager: Arc::new(unreachable_cert_manager(directory.path()).await),
        },
        request_metrics,
        None,
    );
    let app = server::app(routes).layer(axum::Extension(ConnectInfo(
        "127.0.0.1:54321"
            .parse::<SocketAddr>()
            .expect("a literal socket address"),
    )));

    carbide_instrument::testing::keep_callsites_enabled();
    let logs = BufferWriter::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::registry().with(
        logfmt::layer().with_writer(Arc::new(move || Box::new(writer.clone()) as Box<dyn Write>)),
    );

    let site_path = format!("/v1/site/{SITE_UUID}");
    let (status, body) = call(
        app.clone(),
        Request::get(&site_path)
            .body(Body::empty())
            .expect("a literal request"),
    )
    .with_subscriber(subscriber)
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        json!({ "source": "", "message": "Service Unavailable", "data": null })
    );

    let (not_found_status, _) = call(
        app.clone(),
        Request::get("/does-not-exist")
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;
    assert_eq!(not_found_status, StatusCode::NOT_FOUND);

    let (_, scrape) = call(
        app,
        Request::get("/metrics")
            .body(Body::empty())
            .expect("a literal request"),
    )
    .await;
    let scrape = scrape.as_str().expect("the scrape is text");

    assert!(
        scrape.contains(
            r#"test_http_requests_total{method="GET",path="/v1/site/:uuid",status_code="503"} 1"#
        ),
        "{scrape}"
    );
    assert!(
        scrape.contains(
            r#"test_http_request_counts{method="GET",path="/v1/site/:uuid",status_code="503"} 1"#
        ),
        "{scrape}"
    );
    assert!(!scrape.contains(SITE_UUID), "{scrape}");
    assert!(!scrape.contains("/does-not-exist"), "{scrape}");

    let captured = String::from_utf8(logs.0.lock().expect("log buffer lock").clone())
        .expect("logfmt writes UTF-8");
    let request_event = captured
        .lines()
        .find(|line| line.contains(r#"msg="HTTP request""#))
        .unwrap_or_else(|| panic!("expected HTTP request log line in:\n{captured}"));
    assert!(request_event.contains("level=ERROR"), "{request_event}");

    let request_span = captured
        .lines()
        .find(|line| line.contains("level=SPAN") && line.contains("name=request"))
        .unwrap_or_else(|| panic!("expected request span log line in:\n{captured}"));
    assert!(
        request_span.contains("response_status=503"),
        "{request_span}"
    );
    assert!(
        request_span.contains("latency_milliseconds="),
        "{request_span}"
    );
    assert!(
        request_span.contains(&format!("request_path={site_path}")),
        "{request_span}"
    );
}

#[test]
fn a_site_resource_is_named_for_its_uuid() {
    carbide_test_support::value_scenarios!(run = |uuid: &str| site_resource_name(uuid);
        "valid RFC 1123 DNS subdomains" {
            "11111111-2222-3333-4444-555555555555" =>
                Some("site-11111111-2222-3333-4444-555555555555".to_string()),
            "site-uuid" => Some("site-site-uuid".to_string()),
            "a.b-1.c" => Some("site-a.b-1.c".to_string()),
        }

        "invalid resource names are rejected" {
            "" => None,
            "trailing-dash-" => None,
            ".leading-dot" => None,
            "trailing-dot." => None,
            "empty..label" => None,
            "a.-leading" => None,
            "a.trailing-" => None,
            "UPPERCASE" => None,
            "x?watch=true" => None,
            "11111111-2222-3333-4444-555555555555?pretty=false" => None,
            "../configmaps/secret" => None,
            "a/b" => None,
            "a#b" => None,
            "a%2fb" => None,
        }
    );

    let max_uuid = "a".repeat(253 - "site-".len());
    assert_eq!(
        site_resource_name(&max_uuid),
        Some(format!("site-{max_uuid}"))
    );
    let over_max_uuid = "a".repeat(253 - "site-".len() + 1);
    assert_eq!(site_resource_name(&over_max_uuid), None);
}

#[tokio::test]
async fn invalid_site_uuids_are_rejected_without_calling_kubernetes() {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let kube = FakeKube::holding([stored_site("AwaitHandshake", "passcode", &expiry_in(24))]);
    let app = app(&kube, directory.path()).await;

    for bad_uuid in [
        "",
        "x?watch=true",
        &format!("{SITE_UUID}?pretty=false"),
        "../configmaps/x",
        "UPPERCASE",
    ] {
        let (status, body) = call(
            app.clone(),
            post("/v1/site", json!({ "siteuuid": bad_uuid })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "create {bad_uuid}");
        assert_eq!(body["message"], "Invalid site UUID", "create {bad_uuid}");

        let (status, body) = call(
            app.clone(),
            post(
                "/v1/sitecreds",
                json!({ "siteuuid": bad_uuid, "otp": "passcode" }),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "sitecreds {bad_uuid}"
        );
        assert_eq!(
            body["message"],
            format!("Site {bad_uuid} not found"),
            "sitecreds {bad_uuid}"
        );
    }

    // Axum percent-decodes `%2f` and `%3f` in `Path<String>`, so these reach
    // the handlers with raw `/` and `?`.
    for encoded_uuid in ["x%3Fwatch=true", "a%2Fb", "UPPERCASE", "trailing-"] {
        for (method, path) in [
            (Method::GET, format!("/v1/site/{encoded_uuid}")),
            (Method::DELETE, format!("/v1/site/{encoded_uuid}")),
            (Method::POST, format!("/v1/site/register/{encoded_uuid}")),
            (Method::POST, format!("/v1/site/roll/{encoded_uuid}")),
        ] {
            let (status, body) = call(
                app.clone(),
                Request::builder()
                    .method(method.clone())
                    .uri(&path)
                    .body(Body::empty())
                    .expect("a literal request"),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
            assert_eq!(body["message"], "Site not found", "{method} {path}");
        }
    }

    assert_eq!(
        kube.request_count(),
        0,
        "invalid UUIDs must never reach kube::Api"
    );
    assert_eq!(
        kube.site(&format!("site-{SITE_UUID}")).expect("the Site")["status"]["bootstrapstate"],
        "AwaitHandshake",
        "the real Site's OTP must remain unspent"
    );
}

#[test]
fn a_body_without_a_content_type_still_decodes() {
    #[derive(serde::Deserialize)]
    struct Sample {
        siteuuid: String,
    }

    let request: Sample = decode_body(&axum::body::Bytes::from_static(
        br#"{"siteuuid":"site-uuid"}"#,
    ))
    .unwrap();
    assert_eq!(request.siteuuid, "site-uuid");
}

#[test]
fn an_empty_body_is_a_decode_failure() {
    assert!(decode_body::<Value>(&axum::body::Bytes::new()).is_err());
}

#[test]
fn kubernetes_statuses_are_classified_for_the_reply_they_become() {
    let not_found = kube::Error::Api(Box::new(
        kube::core::Status::failure("not found", "NotFound").with_code(404),
    ));
    let already_exists = kube::Error::Api(Box::new(
        kube::core::Status::failure("already exists", "AlreadyExists").with_code(409),
    ));

    assert!(is_not_found(&not_found));
    assert!(!is_already_exists(&not_found));
    assert!(is_already_exists(&already_exists));
    assert!(!is_not_found(&already_exists));

    assert_eq!(
        site_error(&not_found, "Failed to retrieve Site"),
        ApiError::not_found("Site not found")
    );
    assert_eq!(
        site_error(&already_exists, "Failed to retrieve Site"),
        ApiError::internal("Failed to retrieve Site")
    );
}
