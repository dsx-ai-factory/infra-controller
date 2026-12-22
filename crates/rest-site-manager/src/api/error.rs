// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The error body every Site Manager failure answers with.
//!
//! The shape comes from `rest-api/common/pkg/util.APIError`, which the REST
//! API, Workflow and Site Agent already read: a `source` naming the API, a
//! human-readable `message`, and `data`. Site Manager never sets an API name
//! and never attaches error data, so `source` is always empty and `data` is
//! always null. Keep all three fields: dropping one changes the contract.

use std::borrow::Cow;

use axum::Json;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

/// Largest error body re-read by [`envelope`] before it is replaced. A
/// framework rejection writes a short reason phrase; anything longer is a
/// handler response, which [`envelope`] leaves alone anyway.
const REJECTION_TEXT_LIMIT: usize = 4 * 1024;

/// An error reply: an HTTP status and the message that goes with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ApiError {
    status: StatusCode,
    message: Cow<'static, str>,
}

impl ApiError {
    /// An error answering `status` with `message`.
    pub(crate) fn new(status: StatusCode, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    /// `400`, for a body that could not be read or a path missing a Site UUID.
    pub(crate) fn bad_request(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    /// `404`
    pub(crate) fn not_found(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    /// `500`
    pub(crate) fn internal(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }

    /// The error a bare `status` becomes when no handler supplied a message.
    pub(crate) fn for_status(status: StatusCode) -> Self {
        let message = match status {
            StatusCode::NOT_FOUND => "The requested path was not found",
            StatusCode::INTERNAL_SERVER_ERROR => {
                "An unexpected error occurred while processing the request"
            }
            // Axum's reason phrase for 413 is "Payload Too Large"; Echo sent
            // the older spelling and clients may match on it.
            StatusCode::PAYLOAD_TOO_LARGE => "Request Entity Too Large",
            other => other.canonical_reason().unwrap_or("Request failed"),
        };
        Self::new(status, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorBody {
            source: "",
            message: &self.message,
            data: None,
        };
        (self.status, Json(body)).into_response()
    }
}

/// The serialized error, field for field as the Go service wrote it.
#[derive(Debug, Serialize)]
struct ErrorBody<'a> {
    /// Name of the API that failed. Site Manager never sets one.
    source: &'a str,
    /// What went wrong, for an operator reading a client's logs.
    message: &'a str,
    /// Structured detail. Site Manager never attaches any.
    data: Option<serde_json::Value>,
}

/// Gives every error response the [`ErrorBody`] shape, including the ones Axum
/// produces before a handler runs.
///
/// A rejected route, an oversized body or an expired handler timeout never
/// reaches a handler, so without this they would answer plain text while we
/// prefer JSON. Responses that already carry JSON pass through
/// untouched, so a handler's own [`ApiError`] keeps its message. `HEAD` keeps
/// an empty body, matching Echo.
pub(crate) async fn envelope(request: Request, next: Next) -> Response {
    let is_head = request.method() == Method::HEAD;
    let response = next.run(request).await;
    let status = response.status();

    if !status.is_client_error() && !status.is_server_error() {
        return response;
    }
    if is_head {
        let (mut parts, _) = response.into_parts();
        parts.headers.remove(header::CONTENT_TYPE);
        parts.headers.remove(header::CONTENT_LENGTH);
        return Response::from_parts(parts, axum::body::Body::empty());
    }
    if is_json(&response) {
        return response;
    }

    // A rejection's own text is discarded: Echo answered the status reason
    // phrase, not the framework's wording.
    let (_, body) = response.into_parts();
    drop(axum::body::to_bytes(body, REJECTION_TEXT_LIMIT).await);
    ApiError::for_status(status).into_response()
}

/// Whether `response` already carries a JSON body, which means a handler built
/// it and its message must survive.
fn is_json(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let media_type = value.split(';').next().unwrap_or_default().trim();
            media_type.eq_ignore_ascii_case("application/json")
        })
}

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;
    use carbide_test_support::value_scenarios;
    use serde_json::json;

    use super::*;

    async fn body_of(error: ApiError) -> serde_json::Value {
        let response = error.into_response();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn error_body_keeps_the_fields_clients_already_parse() {
        assert_eq!(
            body_of(ApiError::internal("Failed to create Site")).await,
            json!({ "source": "", "message": "Failed to create Site", "data": null })
        );
    }

    #[test]
    fn bare_statuses_keep_echos_messages() {
        value_scenarios!(run = |status: StatusCode| ApiError::for_status(status).message.to_string();
            "rewritten by Echo's error handler" {
                StatusCode::NOT_FOUND => "The requested path was not found".to_string(),
                StatusCode::INTERNAL_SERVER_ERROR =>
                    "An unexpected error occurred while processing the request".to_string(),
            }

            "Echo's reason phrase, which Axum spells differently" {
                StatusCode::PAYLOAD_TOO_LARGE => "Request Entity Too Large".to_string(),
            }

            "Echo's reason phrase, which Axum agrees with" {
                StatusCode::METHOD_NOT_ALLOWED => "Method Not Allowed".to_string(),
                StatusCode::REQUEST_TIMEOUT => "Request Timeout".to_string(),
                StatusCode::SERVICE_UNAVAILABLE => "Service Unavailable".to_string(),
            }
        );
    }

    #[test]
    fn json_responses_are_recognized_with_or_without_a_charset() {
        value_scenarios!(run = |content_type: Option<&str>| {
            let mut response = StatusCode::BAD_REQUEST.into_response();
            response.headers_mut().remove(header::CONTENT_TYPE);
            if let Some(content_type) = content_type {
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_str(content_type).unwrap(),
                );
            }
            is_json(&response)
        };
            "built by a handler" {
                Some("application/json") => true,
                Some("application/json; charset=utf-8") => true,
                Some("APPLICATION/JSON") => true,
            }

            "built by a framework rejection" {
                Some("text/plain; charset=utf-8") => false,
                None => false,
            }
        );
    }
}
