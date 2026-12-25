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

use std::fmt;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::time::Duration;

use carbide_tls::dummy_tls_verifier::DummyTlsVerifier;
use http_body_util::BodyExt;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use hyper::http::StatusCode;
use hyper::{Method, Uri};
use hyper_rustls::HttpsConnector;
use hyper_timeout::TimeoutConnector;
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use rustls::{ClientConfig, ConfigBuilder, RootCertStore, WantsVerifier};
use thiserror::Error;

use crate::ib::ufmclient::AuthMethod;

#[derive(Error, Debug)]
pub(super) enum RestError {
    #[error("invalid configuration: '{0}'")]
    InvalidConfig(String),
    #[error("response body can not be deserialized: {body}")]
    MalformedResponse {
        status_code: u16,
        body: String,
        headers: Box<http::HeaderMap>,
    },
    #[error("failed to execute HTTP request: {0}")]
    HttpConnectionError(String),
    #[error("HTTP error code {status_code}")]
    HttpError {
        status_code: u16,
        body: String,
        headers: Box<http::HeaderMap>,
    },
    /// This error type is just needed because UFM in some cases does not return a 404 status
    /// code but a 200 status code with a body containing {}
    #[error(
        "resource at path {path} was not found. UFM returned: '{body}'. status code: {status_code}"
    )]
    NotFound {
        path: String,
        status_code: u16,
        body: String,
        headers: Box<http::HeaderMap>,
    },
}

impl From<hyper::Error> for RestError {
    fn from(value: hyper::Error) -> Self {
        RestError::HttpConnectionError(value.to_string())
    }
}

#[derive(Clone, Debug)]
pub(super) enum RestScheme {
    Http,
    Https,
}

impl From<String> for RestScheme {
    fn from(value: String) -> Self {
        match value.to_uppercase().as_str() {
            "HTTP" => RestScheme::Http,
            "HTTPS" => RestScheme::Https,
            _ => RestScheme::Http,
        }
    }
}

impl Display for RestScheme {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            RestScheme::Http => write!(f, "http"),
            RestScheme::Https => write!(f, "https"),
        }
    }
}

pub(super) struct RestClientConfig {
    pub(super) address: String,
    pub(super) port: Option<u16>,
    pub(super) scheme: RestScheme,
    pub(super) auth: AuthMethod,
    pub(super) base_path: String,
    /// Limit for each connect, read, and write of a request.
    pub(super) timeout: Duration,
}

pub(super) struct RestClient {
    base_url: String,
    auth_info: String,
    scheme: RestScheme,
    http_client: HyperClient<TimeoutConnector<HttpConnector>, String>,
    https_client: HyperClient<TimeoutConnector<HttpsConnector<HttpConnector>>, String>,
}

impl RestClient {
    pub(super) fn new(conf: &RestClientConfig) -> Result<RestClient, RestError> {
        // A certificate authenticates during the TLS handshake, so its
        // requests send an empty Authorization header.
        let (auth_info, auto_cert) = match &conf.auth {
            AuthMethod::Token(token) => (format!("Basic {}", token.trim()), None),
            AuthMethod::Cert(cert) => (String::new(), Some(cert)),
        };

        let base_url = match &conf.port {
            None => format!(
                "{}://{}/{}",
                conf.scheme,
                conf.address,
                conf.base_path.trim_matches('/')
            ),
            Some(p) => format!(
                "{}://{}:{}/{}",
                conf.scheme,
                conf.address,
                p,
                conf.base_path.trim_matches('/')
            ),
        };

        let _ = base_url
            .parse::<Uri>()
            .map_err(|_| RestError::InvalidConfig("invalid rest address".to_string()))?;

        let mut http_connector = TimeoutConnector::new(HttpConnector::new());
        http_connector.set_connect_timeout(Some(conf.timeout));
        http_connector.set_read_timeout(Some(conf.timeout));
        http_connector.set_write_timeout(Some(conf.timeout));

        let config = if let Some(auto_cert) = auto_cert {
            // Get CA root
            let mut roots = RootCertStore::empty();
            let fd = match std::fs::File::open(&auto_cert.ca_crt) {
                Ok(fd) => fd,
                Err(_) => {
                    return Err(RestError::InvalidConfig(format!(
                        "Root CA file not found at '{}'",
                        auto_cert.ca_crt
                    )));
                }
            };
            let mut buf = std::io::BufReader::new(&fd);
            let root_ca_certs = rustls_pemfile::certs(&mut buf)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| {
                    RestError::InvalidConfig(format!(
                        "Error reading Root CA file at '{}': {}",
                        auto_cert.tls_crt, e
                    ))
                })?;
            let (_added, _ignored) = roots.add_parsable_certificates(root_ca_certs);

            // Get client certificate
            let certs = std::fs::File::open(&auto_cert.tls_crt)
                .and_then(|fd| {
                    let mut buf = std::io::BufReader::new(&fd);
                    rustls_pemfile::certs(&mut buf).collect::<Result<Vec<_>, _>>()
                })
                .map_err(|e| {
                    RestError::InvalidConfig(format!(
                        "Error reading client cert at '{}': {}",
                        auto_cert.tls_crt, e
                    ))
                })?;

            // Get client private key
            let key = {
                let fd = match std::fs::File::open(&auto_cert.tls_key) {
                    Ok(fd) => fd,
                    Err(_) => {
                        return Err(RestError::InvalidConfig(format!(
                            "Client Private Key file not found at '{}'",
                            auto_cert.tls_key
                        )));
                    }
                };
                let mut buf = std::io::BufReader::new(&fd);
                use rustls_pemfile::Item;
                match rustls_pemfile::read_one(&mut buf) {
                    Ok(Some(item)) => match item {
                        Item::Pkcs1Key(key) => Some(key.into()),
                        Item::Pkcs8Key(key) => Some(key.into()),
                        Item::Sec1Key(key) => Some(key.into()),
                        Item::X509Certificate(_) => {
                            return Err(RestError::InvalidConfig(format!(
                                "Expected Client Private Key but certificate is found '{}'",
                                auto_cert.tls_key
                            )));
                        }
                        Item::Crl(_) => {
                            return Err(RestError::InvalidConfig(format!(
                                "Expected Client Private Key but certificate revocation list is found '{}'",
                                auto_cert.tls_key
                            )));
                        }
                        _ => {
                            return Err(RestError::InvalidConfig(format!(
                                "Client Private Key is corrupted '{}'",
                                auto_cert.tls_key
                            )));
                        }
                    },
                    _ => {
                        return Err(RestError::InvalidConfig(format!(
                            "Client Private Key file not found at '{}'",
                            auto_cert.tls_key
                        )));
                    }
                }
            };

            let build_no_client_auth_config = || {
                rustls_client_builder()
                    .with_root_certificates(roots.clone())
                    .with_no_client_auth()
            };

            if !certs.is_empty()
                && let Some(key) = key
            {
                if let Ok(config) = rustls_client_builder()
                    .with_root_certificates(roots.clone())
                    .with_client_auth_cert(certs, key)
                {
                    // Use TLS flow with client authentication
                    config
                } else {
                    // Client creation failure
                    build_no_client_auth_config()
                }
            } else {
                // Unable to use client cert/key pair
                build_no_client_auth_config()
            }
        } else {
            rustls_client_builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(DummyTlsVerifier::new_for_prod()))
                .with_no_client_auth()
        };

        let mut https_connector = TimeoutConnector::new(
            hyper_rustls::HttpsConnectorBuilder::new()
                .with_tls_config(config)
                .https_or_http()
                .enable_http1()
                .enable_http2()
                .build(),
        );
        https_connector.set_connect_timeout(Some(conf.timeout));
        https_connector.set_read_timeout(Some(conf.timeout));
        https_connector.set_write_timeout(Some(conf.timeout));

        Ok(Self {
            base_url,
            auth_info,
            scheme: conf.scheme.clone(),
            http_client: HyperClient::builder(TokioExecutor::new()).build(http_connector),
            https_client: HyperClient::builder(TokioExecutor::new()).build(https_connector),
        })
    }

    pub(super) async fn get<'a, T: serde::de::DeserializeOwned>(
        &'a self,
        path: &'a str,
    ) -> Result<(T, ResponseDetails), RestError> {
        let resp = self.execute_request(Method::GET, path, None).await?;
        // UFM uses {} with a 200 status code to indicate "Not Found"
        if resp.body == "{}" {
            return Err(RestError::NotFound {
                path: path.to_string(),
                status_code: resp.details.status_code,
                body: resp.body,
                headers: Box::new(resp.details.headers),
            });
        }

        let data = match serde_json::from_str(&resp.body) {
            Ok(data) => data,
            Err(_) => {
                return Err(RestError::MalformedResponse {
                    status_code: resp.details.status_code,
                    headers: Box::new(resp.details.headers),
                    body: resp.body,
                });
            }
        };

        Ok((data, resp.details))
    }

    /// Performs a HTTP GET request anad returns the response directly without trying to deserialize it
    pub(super) async fn get_raw<'a>(
        &'a self,
        path: &'a str,
    ) -> Result<(String, ResponseDetails), RestError> {
        let resp = self.execute_request(Method::GET, path, None).await?;
        Ok((resp.body, resp.details))
    }

    pub(super) async fn list<'a, T: serde::de::DeserializeOwned>(
        &'a self,
        path: &'a str,
    ) -> Result<(T, ResponseDetails), RestError> {
        let resp = self.execute_request(Method::GET, path, None).await?;

        let data = match serde_json::from_str(&resp.body) {
            Ok(data) => data,
            Err(_) => {
                return Err(RestError::MalformedResponse {
                    status_code: resp.details.status_code,
                    headers: Box::new(resp.details.headers),
                    body: resp.body,
                });
            }
        };

        Ok((data, resp.details))
    }

    pub(super) async fn post(
        &self,
        path: &str,
        data: String,
    ) -> Result<ResponseDetails, RestError> {
        let resp = self.execute_request(Method::POST, path, Some(data)).await?;

        Ok(resp.details)
    }

    pub(super) async fn put(&self, path: &str, data: String) -> Result<ResponseDetails, RestError> {
        let resp = self.execute_request(Method::PUT, path, Some(data)).await?;

        Ok(resp.details)
    }

    async fn execute_request(
        &self,
        method: Method,
        path: &str,
        data: Option<String>,
    ) -> Result<ExecuteRequestResult, RestError> {
        let url = format!("{}/{}", self.base_url, path.trim_matches('/'));
        let uri = url
            .parse::<Uri>()
            .map_err(|_| RestError::InvalidConfig("invalid path".to_string()))?;

        let body = data.unwrap_or_default();

        let req = hyper::Request::builder()
            .method(method)
            .uri(uri)
            .header(USER_AGENT, env!("CARGO_PKG_NAME"))
            .header(CONTENT_TYPE, "application/json")
            .header(AUTHORIZATION, self.auth_info.as_str())
            .body(body)
            .map_err(|_| RestError::InvalidConfig("invalid rest request".to_string()))?;

        let response = match &self.scheme {
            RestScheme::Http => self.http_client.request(req).await.map_err(|e| {
                RestError::HttpConnectionError(format!("Rest request failure: {e:?}"))
            })?,
            RestScheme::Https => self.https_client.request(req).await.map_err(|e| {
                RestError::HttpConnectionError(format!("Rest request failure: {e:?}"))
            })?,
        };

        let status = response.status();
        let headers = response.headers().clone();
        let body =
            String::from_utf8(response.into_body().collect().await?.to_bytes().into()).unwrap();

        match status {
            StatusCode::OK | StatusCode::CREATED => Ok(ExecuteRequestResult {
                details: ResponseDetails {
                    status_code: status.as_u16(),
                    headers,
                },
                body,
            }),
            status => Err(RestError::HttpError {
                status_code: status.as_u16(),
                body,
                headers: Box::new(headers),
            }),
        }
    }
}

pub(in crate::ib) struct ResponseDetails {
    pub(in crate::ib) status_code: u16,
    pub(in crate::ib) headers: http::HeaderMap,
}

struct ExecuteRequestResult {
    body: String,
    details: ResponseDetails,
}

// Wrap ClientConfig::builder_with_provider() with defaults
fn rustls_client_builder() -> ConfigBuilder<ClientConfig, WantsVerifier> {
    ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        // unwrap safety: the error only comes if the configured protocol versions are
        // invalid, which should never happen with the safe defaults.
        .unwrap()
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Case, check_cases_async};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use super::*;

    /// Starts a server that reads one request, then answers it after `delay`, or closes the
    /// connection without an answer when `delay` is `None`. The handle ends with the server, and a
    /// failed check in it is an error.
    async fn test_server(delay: Option<Duration>) -> (SocketAddr, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server address");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept request");
            let mut request = [0u8; 4096];
            let read = stream.read(&mut request).await.expect("read request");
            assert!(read > 0, "client sent an empty request");
            let Some(delay) = delay else {
                return;
            };
            tokio::time::sleep(delay).await;
            // The client may already have timed out and closed the connection,
            // so a failed write is expected in that case.
            if let Err(error) = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n[]")
                .await
            {
                tracing::debug!(%error, "test server could not write its delayed response");
            }
        });
        (addr, server)
    }

    #[derive(Debug, PartialEq)]
    enum RequestOutcome {
        Answered,
        /// The connection failed because the configured timeout elapsed.
        TimedOut,
        /// The connection failed for another reason.
        OtherConnectionError,
    }

    /// Verifies that a request fails with a timeout once the server takes longer than the
    /// configured timeout, succeeds when the server answers within it, and that a connection
    /// that fails for another reason is not taken for a timeout.
    #[tokio::test]
    async fn rest_client_applies_configured_timeout() {
        check_cases_async(
            [
                // A response slower than the timeout must fail the request with a timeout.
                Case {
                    scenario: "server slower than the timeout",
                    input: (Duration::from_millis(100), Some(Duration::from_millis(500))),
                    expect: Yields(RequestOutcome::TimedOut),
                },
                // A response within the timeout must still succeed.
                Case {
                    scenario: "server within the timeout",
                    input: (Duration::from_secs(2), Some(Duration::from_millis(100))),
                    expect: Yields(RequestOutcome::Answered),
                },
                // A connection closed without an answer fails, but not as a timeout.
                Case {
                    scenario: "server closes without answering",
                    input: (Duration::from_secs(2), None),
                    expect: Yields(RequestOutcome::OtherConnectionError),
                },
            ],
            |(timeout, delay)| async move {
                let (addr, server) = test_server(delay).await;
                let client = RestClient::new(&RestClientConfig {
                    address: addr.ip().to_string(),
                    port: Some(addr.port()),
                    scheme: RestScheme::Http,
                    auth: AuthMethod::Token("token".to_string()),
                    base_path: "/ufmRestV3".to_string(),
                    timeout,
                })
                .map_err(|error| error.to_string())?;

                let outcome = match client.get_raw("/resources/ports").await {
                    Ok(_) => RequestOutcome::Answered,
                    // hyper-timeout reports an elapsed timer as an `io::Error` of kind
                    // `TimedOut`, which the error's debug form names.
                    Err(RestError::HttpConnectionError(message))
                        if message.contains("TimedOut") =>
                    {
                        RequestOutcome::TimedOut
                    }
                    Err(RestError::HttpConnectionError(_)) => RequestOutcome::OtherConnectionError,
                    Err(error) => return Err(error.to_string()),
                };
                server
                    .await
                    .map_err(|error| format!("test server failed: {error}"))?;
                Ok(outcome)
            },
        )
        .await;
    }
}
