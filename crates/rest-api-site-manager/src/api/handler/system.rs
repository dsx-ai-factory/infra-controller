// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The routes that answer the platform rather than a client: the readiness
//! probe, the build version, and the Prometheus scrape.

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use prometheus::{Encoder, Registry, TextEncoder};

/// What the system handlers answer with.
#[derive(Clone)]
pub(crate) struct System {
    /// Build version reported by [`version`], from `carbide_version`.
    pub(crate) version: &'static str,
    /// The registry [`metrics`] serves. Site Manager uses the `prometheus`
    /// crate's default registry, which also carries the `process_*` series
    pub(crate) registry: Registry,
}

/// Answers the Kubernetes probes.
///
/// A reply means the process is up and serving TLS.
pub(crate) async fn healthz() -> &'static str {
    "ok\n"
}

/// Returns the build version, with the trailing newline the Go service sent.
pub(crate) async fn version(State(system): State<System>) -> String {
    format!("{}\n", system.version)
}

/// Returns the registry in the Prometheus text exposition format.
pub(crate) async fn metrics(State(system): State<System>) -> Response {
    let encoder = TextEncoder::new();
    let mut body = Vec::new();
    if let Err(error) = encoder.encode(&system.registry.gather(), &mut body) {
        // Encoding writes into a Vec, so this is a malformed metric rather
        // than a full disk. Answering empty would read as "no series".
        tracing::error!(%error, "failed to encode the metrics");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    ([(header::CONTENT_TYPE, encoder.format_type())], body).into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;

    use super::*;

    fn system() -> System {
        System {
            version: "v1.2.3",
            registry: Registry::new(),
        }
    }

    #[tokio::test]
    async fn the_probe_answers_with_the_body_kubernetes_has_always_seen() {
        assert_eq!(healthz().await, "ok\n");
    }

    #[tokio::test]
    async fn the_version_carries_a_trailing_newline() {
        assert_eq!(version(State(system())).await, "v1.2.3\n");
    }

    #[tokio::test]
    async fn an_empty_registry_scrapes_as_an_empty_body() {
        let response = metrics(State(system())).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/plain; version=0.0.4")
        );
        assert!(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_registered_series_appears_in_the_scrape() {
        let system = system();
        let counter = prometheus::IntCounter::new("test_total", "A test counter.").unwrap();
        system.registry.register(Box::new(counter.clone())).unwrap();
        counter.inc();

        let body = to_bytes(metrics(State(system)).await.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&body),
            "# HELP test_total A test counter.\n# TYPE test_total counter\ntest_total 1\n"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_default_registry_includes_process_series() {
        let system = System {
            version: "v1.2.3",
            registry: prometheus::default_registry().clone(),
        };

        let response = metrics(State(system)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let scrape = String::from_utf8_lossy(&body);
        assert!(
            scrape.contains("process_resident_memory_bytes"),
            "expected process_* series in default registry scrape:\n{scrape}"
        );
    }
}
