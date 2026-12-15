// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The request metrics Site Manager exports from `/metrics` on its own port.
//!
//! Three series, two of which are the same counter published under two names.

use std::time::{Duration, Instant};

use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use prometheus::{CounterVec, HistogramOpts, HistogramVec, Opts, Registry};

/// Default prefix of every request metric name.
const DEFAULT_NAMESPACE: &str = "nico_rest_site_manager";

/// Environment variable that replaces [`DEFAULT_NAMESPACE`]. Site Manager
/// reads no config file, so this is the only override an operator has.
const NAMESPACE_ENV: &str = "METRICS_NAMESPACE";

/// The prefix request metric names are registered under.
pub(crate) fn namespace() -> String {
    match std::env::var(NAMESPACE_ENV) {
        Ok(namespace) if !namespace.is_empty() => namespace,
        _ => DEFAULT_NAMESPACE.to_string(),
    }
}

/// Site Manager's request metrics, registered once and shared by every route.
#[derive(Clone)]
pub(crate) struct RequestMetrics {
    /// `<namespace>_http_duration_seconds{path,method}`, in the `prometheus`
    /// crate's default buckets, which are the same eleven the Go client used.
    latency: HistogramVec,
    /// `<namespace>_http_requests_total{path,method,status_code}`.
    requests_total: CounterVec,
    /// The same counter under the legacy name
    /// `<namespace>_http_request_counts`, kept because dashboards and alerts
    /// still query it. One request increments both.
    request_counts: CounterVec,
}

impl RequestMetrics {
    /// Registers the three metrics with `registry`, named after `namespace`.
    ///
    /// Fails if `registry` already holds one of the names, which would mean
    /// two servers were built against the same registry.
    pub(crate) fn register(
        namespace: &str,
        registry: &Registry,
    ) -> Result<Self, prometheus::Error> {
        let latency = HistogramVec::new(
            HistogramOpts::new(
                format!("{namespace}_http_duration_seconds"),
                "Duration of HTTP requests.",
            ),
            &["path", "method"],
        )?;
        registry.register(Box::new(latency.clone()))?;

        Ok(Self {
            latency,
            requests_total: register_counter(namespace, "http_requests_total", registry)?,
            request_counts: register_counter(namespace, "http_request_counts", registry)?,
        })
    }

    /// Records one answered request.
    fn observe(&self, path: &str, method: &str, status: StatusCode, latency: Duration) {
        self.latency
            .with_label_values(&[path, method])
            .observe(latency.as_secs_f64());

        let labels = [path, method, status.as_str()];
        self.requests_total.with_label_values(&labels).inc();
        self.request_counts.with_label_values(&labels).inc();
    }
}

/// Registers `<namespace>_<name>{path,method,status_code}` with `registry`.
fn register_counter(
    namespace: &str,
    name: &str,
    registry: &Registry,
) -> Result<CounterVec, prometheus::Error> {
    let counter = CounterVec::new(
        Opts::new(format!("{namespace}_{name}"), "Counter of HTTP requests."),
        &["path", "method", "status_code"],
    )?;
    registry.register(Box::new(counter.clone()))?;
    Ok(counter)
}

/// Translates an Axum route template (`{uuid}`) into the legacy `:uuid`
/// label format. We don't want to use the concrete path for unvalidated
/// parameterized paths.
fn route_label(template: &str) -> &str {
    match template {
        "/v1/site/{uuid}" => "/v1/site/:uuid",
        "/v1/site/roll/{uuid}" => "/v1/site/roll/:uuid",
        "/v1/site/register/{uuid}" => "/v1/site/register/:uuid",
        other => other,
    }
}

/// Whether `method` is one of the standard `http::Method` constants.
///
/// `http::Method` accepts arbitrary HTTP token strings; restricting metric
/// labels to standard verbs keeps the `method` label bounded even when a
/// middleware (such as authorization) answers before Axum's `MethodRouter`.
fn is_standard_method(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET
            | Method::POST
            | Method::PUT
            | Method::DELETE
            | Method::HEAD
            | Method::OPTIONS
            | Method::CONNECT
            | Method::PATCH
            | Method::TRACE
    )
}

/// Times a request and counts its answer under its matched route template.
///
/// Install with `Router::route_layer` so unmatched `404` paths are not counted
/// and cannot inflate the series. `405` responses and non-standard HTTP method
/// tokens are skipped so callers cannot create unbounded `method` label values
/// even when authorization rejects a request before Axum's `MethodRouter`.
pub(crate) async fn record(
    State(metrics): State<RequestMetrics>,
    matched_path: Option<MatchedPath>,
    request: Request,
    next: Next,
) -> Response {
    let method = request.method().clone();

    let start = Instant::now();
    let response = next.run(request).await;
    if response.status() != StatusCode::METHOD_NOT_ALLOWED
        && is_standard_method(&method)
        && let Some(matched_path) = matched_path
    {
        let path = route_label(matched_path.as_str());
        metrics.observe(path, method.as_str(), response.status(), start.elapsed());
    }
    response
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    #[test]
    fn route_templates_translate_to_legacy_colon_parameters() {
        value_scenarios!(run = |template: &str| route_label(template);
            "parameterized Site routes" {
                "/v1/site/{uuid}" => "/v1/site/:uuid",
                "/v1/site/roll/{uuid}" => "/v1/site/roll/:uuid",
                "/v1/site/register/{uuid}" => "/v1/site/register/:uuid",
            }

            "static routes stay unchanged" {
                "/v1/site" => "/v1/site",
                "/v1/sitecreds" => "/v1/sitecreds",
                "/healthz" => "/healthz",
            }
        );
    }

    #[test]
    fn the_three_metric_names_are_registered_under_the_namespace() {
        let registry = Registry::new();
        let metrics = RequestMetrics::register("nico_rest_site_manager", &registry).unwrap();
        // A series appears in the scrape only once it has been observed.
        metrics.observe(
            "/v1/site/:uuid",
            "GET",
            StatusCode::OK,
            Duration::from_millis(12),
        );

        let mut names: Vec<_> = registry
            .gather()
            .iter()
            .map(|family| family.name().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "nico_rest_site_manager_http_duration_seconds",
                "nico_rest_site_manager_http_request_counts",
                "nico_rest_site_manager_http_requests_total",
            ]
        );
    }

    #[test]
    fn one_request_increments_both_counter_names_with_the_same_labels() {
        let registry = Registry::new();
        let metrics = RequestMetrics::register("test", &registry).unwrap();
        metrics.observe(
            "/v1/site/:uuid",
            "DELETE",
            StatusCode::NOT_FOUND,
            Duration::from_millis(3),
        );

        for name in ["test_http_request_counts", "test_http_requests_total"] {
            let family = registry
                .gather()
                .into_iter()
                .find(|family| family.name() == name)
                .unwrap_or_else(|| panic!("{name} is registered"));
            let metric = &family.get_metric()[0];
            let labels: Vec<_> = metric
                .get_label()
                .iter()
                .map(|label| (label.name(), label.value()))
                .collect();
            assert_eq!(
                labels,
                [
                    ("method", "DELETE"),
                    ("path", "/v1/site/:uuid"),
                    ("status_code", "404"),
                ]
            );
            assert_eq!(metric.get_counter().value(), 1.0);
        }
    }

    #[test]
    fn only_standard_http_methods_are_accepted_for_metrics() {
        for method in [
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::HEAD,
            Method::OPTIONS,
            Method::CONNECT,
            Method::PATCH,
            Method::TRACE,
        ] {
            assert!(is_standard_method(&method), "{method}");
        }

        for custom in ["BOGUS", "PROPFIND", "PURGE"] {
            let method = Method::from_bytes(custom.as_bytes()).expect("valid HTTP method token");
            assert!(!is_standard_method(&method), "{custom}");
        }
    }

    #[test]
    fn registering_the_same_namespace_twice_is_refused() {
        let registry = Registry::new();
        RequestMetrics::register("test", &registry).unwrap();
        assert!(RequestMetrics::register("test", &registry).is_err());
    }
}
