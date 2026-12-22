// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! One log line per answered Site request, plus the span the handler's own
//! logs hang off.
//!
//! A `traceparent` header continues the caller's trace, so a Site create
//! started by the REST API shows up under the same trace as the call that
//! triggered it. The field names are logfmt keys rather than the Go service's
//! `Latency Human` style, which `tracing` cannot express.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, header};
use axum::middleware::Next;
use axum::response::Response;
use tracing::Instrument;
use tracing::field::Empty;

/// Header Echo's `RealIP` consulted first, set by the ingress in front of
/// Site Manager.
const FORWARDED_FOR: &str = "x-forwarded-for";

/// Header carrying a caller-supplied correlation ID, logged when present.
const REQUEST_ID: &str = "x-request-id";

/// Logs `request` once it is answered, at a level set by the status.
///
/// A `4xx` logs at warn and a `5xx` at error, so a Site Agent retrying against
/// a spent OTP is visible without reading the `2xx` traffic around it. The
/// handler's own failure logs carry the detail; this line carries the shape of
/// the request.
pub(crate) async fn logger(
    ConnectInfo(socket_addr): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let span = tracing::info_span!(
        "request",
        request_method = %request.method(),
        request_path = request.uri().path(),
        request_uri = %request.uri(),
        remote_ip = %remote_ip(request.headers(), socket_addr),
        request_id = Empty,
        request_headers_host = Empty,
        "request_headers_user-agent" = Empty,
        "request_headers_content-length" = Empty,
        response_status = Empty,
        "response_headers_content-length" = Empty,
        latency_milliseconds = Empty,
    );

    // Set the parent before entering the span; started spans cannot change it.
    trace_propagation::set_span_parent_from_headers(&span, request.headers());

    // An absent header leaves its `Empty` placeholder unset, so logfmt omits it.
    for (field, name) in [
        ("request_id", REQUEST_ID),
        ("request_headers_host", header::HOST.as_str()),
        ("request_headers_user-agent", header::USER_AGENT.as_str()),
        (
            "request_headers_content-length",
            header::CONTENT_LENGTH.as_str(),
        ),
    ] {
        if let Some(value) = header_value(request.headers(), name) {
            span.record(field, value);
        }
    }

    let start = std::time::Instant::now();
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status();

    span.record("response_status", status.as_u16());
    span.record(
        "latency_milliseconds",
        start.elapsed().as_secs_f64() * 1_000.0,
    );
    if let Some(value) = header_value(response.headers(), header::CONTENT_LENGTH.as_str()) {
        span.record("response_headers_content-length", value);
    }

    // Emitted inside the span so the fields above travel with the line.
    span.in_scope(|| match status.as_u16() {
        500.. => tracing::error!("HTTP request"),
        400.. => tracing::warn!("HTTP request"),
        _ => tracing::info!("HTTP request"),
    });

    response
}

/// The client address to log.
///
/// Prefers the first hop in `X-Forwarded-For`, as Echo's `RealIP` did, because
/// every production request arrives through an ingress and the socket address
/// would only ever name that ingress. The header is caller-controlled, so this
/// value is for diagnosis only and never for authorization.
fn remote_ip(headers: &HeaderMap, socket_addr: SocketAddr) -> String {
    header_value(headers, FORWARDED_FOR)
        .and_then(|forwarded| forwarded.split(',').next())
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .map_or_else(
            || socket_addr.ip().to_canonical().to_string(),
            str::to_string,
        )
}

/// The value of `name`, when it is present and printable.
fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    /// A socket address standing in for the ingress Site Manager sits behind.
    fn ingress() -> SocketAddr {
        "10.0.0.1:54321".parse().expect("a literal socket address")
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                header::HeaderName::from_bytes(name.as_bytes()).expect("a literal header name"),
                value.parse().expect("a literal header value"),
            );
        }
        headers
    }

    #[test]
    fn the_logged_address_prefers_the_forwarded_client() {
        value_scenarios!(run = |pairs: Vec<(&str, &str)>| remote_ip(&headers(&pairs), ingress());
            "forwarded by the ingress" {
                vec![("x-forwarded-for", "203.0.113.7")] => "203.0.113.7".to_string(),
                vec![("x-forwarded-for", "203.0.113.7, 10.0.0.1")] => "203.0.113.7".to_string(),
                vec![("x-forwarded-for", " 203.0.113.7 ")] => "203.0.113.7".to_string(),
            }

            "no usable header, so the connection itself" {
                vec![] => "10.0.0.1".to_string(),
                vec![("x-forwarded-for", "")] => "10.0.0.1".to_string(),
                vec![("x-forwarded-for", " , 10.0.0.1")] => "10.0.0.1".to_string(),
            }
        );
    }

    #[test]
    fn an_ipv4_mapped_connection_logs_its_ipv4_form() {
        let mapped: SocketAddr = "[::ffff:198.51.100.4]:443"
            .parse()
            .expect("a literal socket address");
        assert_eq!(remote_ip(&HeaderMap::new(), mapped), "198.51.100.4");
    }
}
