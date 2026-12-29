/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::json::JsonExt;

pub(crate) fn not_found() -> Response {
    redfish_error(StatusCode::NOT_FOUND, "resource not found")
}

pub(crate) fn bad_request(message: &str) -> Response {
    redfish_error(StatusCode::BAD_REQUEST, message)
}

pub(crate) fn ok_no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// `200 OK` with the Base `Success` message, which bmcweb and AMI send for a
/// completed action or update instead of `204 No Content`. An empty object is
/// neither the resource nor a success message, so Redfish clients that decode
/// responses reject it.
pub(crate) fn ok_success() -> Response {
    json!({"@Message.ExtendedInfo": [{
        "@odata.type": "#Message.v1_1_1.Message",
        "Message": "The request completed successfully.",
        "MessageArgs": [],
        "MessageId": "Base.1.13.0.Success",
        "MessageSeverity": "OK",
        "Resolution": "None",
    }]})
    .into_ok_response()
}

/// Redfish error envelope (DSP0266 section 7.12) with the given status.
pub(crate) fn redfish_error(status: StatusCode, message: &str) -> Response {
    json!({"error": {"code": "Base.1.0.GeneralError", "message": message}}).into_response(status)
}

/// A Base message registry entry as the Redfish error envelope, the
/// `code` naming the message and `@Message.ExtendedInfo` carrying its
/// record, so a client can act on the `MessageId` rather than the prose.
pub(crate) fn registry_error(
    status: StatusCode,
    message_id: &str,
    message: &str,
    args: &[&str],
    resolution: &str,
) -> Response {
    json!({
        "error": {
            "code": message_id,
            "message": message,
            "@Message.ExtendedInfo": [{
                "@odata.type": "#Message.v1_1_2.Message",
                "MessageId": message_id,
                "Message": message,
                "MessageArgs": args,
                "Severity": "Warning",
                "Resolution": resolution,
            }],
        }
    })
    .into_response(status)
}

/// Largest plain-text error body carried into the envelope's `message`.
const ERROR_TEXT_LIMIT: usize = 16 * 1024;

/// Outermost router layer. Authentication, extraction, availability, and
/// status injection can answer without reaching a handler; keep their status
/// and headers, and give bodiless or non-JSON client and server errors the
/// Redfish envelope clients expect from a real BMC. An existing plain-text
/// diagnostic, such as an extractor rejection, becomes the envelope's
/// `message`. JSON error bodies are preserved and HEAD responses stay bodiless.
pub async fn redfish_error_envelope(request: Request, next: Next) -> Response {
    let head = request.method() == Method::HEAD;
    let response = next.run(request).await;
    let status = response.status();
    if head
        || !(status.is_client_error() || status.is_server_error())
        || carbide_axum_utils::is_json_response(&response)
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let text = match axum::body::to_bytes(body, ERROR_TEXT_LIMIT).await {
        Ok(bytes) => String::from_utf8(bytes.to_vec())
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty()),
        Err(_) => None,
    };
    let message = text.unwrap_or_else(|| {
        status
            .canonical_reason()
            .unwrap_or("request failed")
            .to_owned()
    });
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::CONTENT_ENCODING);
    Response::from_parts(parts, redfish_error(status, &message).into_body())
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn envelopes_bodiless_and_plain_text_errors_only() {
        let original =
            json!({"error":{"code":"Mock.SpecificFailure","message":"Useful diagnostic"}});
        let router = Router::new()
            .route(
                "/bodiless",
                get(|| async { (StatusCode::UNAUTHORIZED, [("www-authenticate", "Basic")]) }),
            )
            .route(
                "/text",
                get(|| async { (StatusCode::BAD_REQUEST, "Invalid URL") }),
            )
            .route("/json", {
                let body = original.to_string();
                get(move || async move {
                    (
                        StatusCode::BAD_REQUEST,
                        [("content-type", "application/json; charset=utf-8")],
                        body,
                    )
                })
            })
            .route("/ok", get(|| async { "plain success" }))
            .layer(axum::middleware::from_fn(redfish_error_envelope));
        let envelope = |code: &str, message: &str| Some((code.to_owned(), message.to_owned()));
        for (scenario, (method, path), expected) in [
            (
                "bodiless auth error gains an envelope and keeps headers",
                ("GET", "/bodiless"),
                (
                    StatusCode::UNAUTHORIZED,
                    true,
                    envelope("Base.1.0.GeneralError", "Unauthorized"),
                ),
            ),
            (
                "plain-text rejection keeps its diagnostic",
                ("GET", "/text"),
                (
                    StatusCode::BAD_REQUEST,
                    false,
                    envelope("Base.1.0.GeneralError", "Invalid URL"),
                ),
            ),
            (
                "parameterized JSON error is preserved",
                ("GET", "/json"),
                (
                    StatusCode::BAD_REQUEST,
                    false,
                    envelope("Mock.SpecificFailure", "Useful diagnostic"),
                ),
            ),
            (
                "HEAD error stays bodiless",
                ("HEAD", "/text"),
                (StatusCode::BAD_REQUEST, false, None),
            ),
            (
                "success is untouched",
                ("GET", "/ok"),
                (StatusCode::OK, false, None),
            ),
        ] {
            let actual = {
                let router = router.clone();
                {
                    let response = router
                        .oneshot(
                            axum::http::Request::builder()
                                .method(method)
                                .uri(path)
                                .body(Body::empty())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    let status = response.status();
                    let authenticate = response.headers().contains_key("www-authenticate");
                    let json = response
                        .headers()
                        .get("content-type")
                        .is_some_and(|v| v.to_str().unwrap().starts_with("application/json"));
                    let bytes = axum::body::to_bytes(response.into_body(), 4096)
                        .await
                        .unwrap();
                    let error = json
                        .then(|| serde_json::from_slice::<Value>(&bytes).unwrap())
                        .and_then(|v| {
                            Some((
                                v["error"]["code"].as_str()?.to_owned(),
                                v["error"]["message"].as_str()?.to_owned(),
                            ))
                        });
                    if method == "HEAD" {
                        assert!(bytes.is_empty());
                    }
                    (status, authenticate, error)
                }
            };
            assert_eq!(actual, expected, "{scenario}");
        }
    }
}
