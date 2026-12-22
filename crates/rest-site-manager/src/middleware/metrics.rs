// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The request metrics Site Manager exports from `/metrics` on its own port.
//!
//! Three series, two of which are the same counter published under two names.

use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::StatusCode;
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

/// Times a request and counts its answer.
///
/// Install with `Router::route_layer` so unmatched `404` paths are not counted
/// and cannot inflate the series. `405` responses are skipped here because
/// `Router::route_layer` runs before Axum's `MethodRouter` rejects unknown
/// verbs, and `http::Method` accepts arbitrary token strings.
pub(crate) async fn record(
    State(metrics): State<RequestMetrics>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let method = request.method().clone();

    let start = Instant::now();
    let response = next.run(request).await;
    if response.status() != StatusCode::METHOD_NOT_ALLOWED {
        metrics.observe(&path, method.as_str(), response.status(), start.elapsed());
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_three_metric_names_are_registered_under_the_namespace() {
        let registry = Registry::new();
        let metrics = RequestMetrics::register("nico_rest_site_manager", &registry).unwrap();
        // A series appears in the scrape only once it has been observed.
        metrics.observe(
            "/v1/site/00000000-0000-0000-0000-000000000001",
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
            "/v1/site/00000000-0000-0000-0000-000000000001",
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
                    ("path", "/v1/site/00000000-0000-0000-0000-000000000001"),
                    ("status_code", "404"),
                ]
            );
            assert_eq!(metric.get_counter().value(), 1.0);
        }
    }

    #[test]
    fn registering_the_same_namespace_twice_is_refused() {
        let registry = Registry::new();
        RequestMetrics::register("test", &registry).unwrap();
        assert!(RequestMetrics::register("test", &registry).is_err());
    }
}
