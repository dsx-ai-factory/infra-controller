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

use std::path::PathBuf;

pub use carbide_resource_pool::grpc::ResourcePoolTlsConfig;
use carbide_resource_pool::grpc::validate_endpoint;
use carbide_resource_pool_api::validate_identifier;
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};
use url::Url;

mod postgres;
pub(crate) use postgres::connect_postgres;
pub use postgres::initialize_postgres;

/// `ResourcePoolBackendConfig` defines a named allocator available to pools.
/// Defining a backend does not connect to it or select it for allocation.
/// Definitions may remain unused, regardless of their backend type.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResourcePoolBackendConfig {
    /// Allocate through the local database in the caller's transaction.
    Integrated,
    /// Allocate through a gRPC provider. Core calls `Describe` before binding
    /// a new pool and retains the issuing authority on restart.
    Grpc {
        /// HTTP or HTTPS origin with a host, no credentials, query, fragment,
        /// or path other than `/`.
        endpoint: Url,
        /// Optional certificate paths. Any configured certificate or key
        /// requires HTTPS; client certificate and key must be set together.
        tls: Option<ResourcePoolTlsConfig>,
    },
    /// Allocate through the PostgreSQL provider in this process, using its own
    /// database. Initialize its schema and inventory with the `migrate` command's
    /// `--resource-pool-config` and `--resource-pool-datastore` options before
    /// selecting it. Changes require a restart.
    Postgres {
        /// Stable provider identity for every pool selecting this backend.
        /// Renaming the backend configuration does not change this identity.
        authority_id: String,
        /// File containing the runtime PostgreSQL URL, including credentials and
        /// SQLx connection options, limited to 64 KiB of UTF-8 text. Leading and
        /// trailing whitespace is ignored; unsupported URL options are rejected.
        /// Read only for selected or retained bindings; never used for migrations.
        database_url_file: PathBuf,
    },
}

/// `BackendKind` reads the `type` field of a named backend definition.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum BackendKind {
    Integrated,
    Grpc,
    Postgres,
}

/// `BackendInput` reads backend fields before checking which ones its type
/// accepts. Reading TLS fields directly preserves the nested paths the
/// configuration loader needs to report unknown fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BackendInput {
    #[serde(rename = "type")]
    kind: BackendKind,
    // `Url`'s deserializer echoes invalid input, including credentials.
    endpoint: Option<String>,
    tls: Option<ResourcePoolTlsConfig>,
    authority_id: Option<String>,
    database_url_file: Option<PathBuf>,
}

impl<'de> Deserialize<'de> for ResourcePoolBackendConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let input = BackendInput::deserialize(deserializer)?;
        match input.kind {
            BackendKind::Integrated => {
                if input.endpoint.is_some()
                    || input.tls.is_some()
                    || input.authority_id.is_some()
                    || input.database_url_file.is_some()
                {
                    return Err(D::Error::custom(
                        "integrated backend does not accept provider connection fields",
                    ));
                }
                Ok(Self::Integrated)
            }
            BackendKind::Grpc => {
                if input.authority_id.is_some() || input.database_url_file.is_some() {
                    return Err(D::Error::custom(
                        "grpc backend does not accept PostgreSQL connection fields",
                    ));
                }
                let endpoint = input
                    .endpoint
                    .ok_or_else(|| D::Error::missing_field("endpoint"))?;
                let endpoint = Url::parse(&endpoint)
                    .map_err(|error| D::Error::custom(format!("invalid endpoint URL: {error}")))?;
                Ok(Self::Grpc {
                    endpoint,
                    tls: input
                        .tls
                        .filter(|tls| *tls != ResourcePoolTlsConfig::default()),
                })
            }
            BackendKind::Postgres => {
                if input.endpoint.is_some() || input.tls.is_some() {
                    return Err(D::Error::custom(
                        "postgres backend uses connection options from database_url_file",
                    ));
                }
                Ok(Self::Postgres {
                    authority_id: input
                        .authority_id
                        .ok_or_else(|| D::Error::missing_field("authority_id"))?,
                    database_url_file: input
                        .database_url_file
                        .ok_or_else(|| D::Error::missing_field("database_url_file"))?,
                })
            }
        }
    }
}

impl ResourcePoolBackendConfig {
    pub(super) fn validate(&self) -> eyre::Result<()> {
        match self {
            Self::Integrated => Ok(()),
            Self::Grpc { endpoint, tls } => Ok(validate_endpoint(endpoint, tls.as_ref())?),
            Self::Postgres {
                authority_id,
                database_url_file,
            } => {
                validate_identifier(authority_id, "authority_id")?;
                eyre::ensure!(
                    !database_url_file.as_os_str().is_empty(),
                    "database_url_file must not be empty"
                );
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_resource_pool::grpc::GrpcResourcePoolConfigError;
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;

    use super::*;

    #[test]
    fn backend_config_parser() {
        scenarios!(
            run = |input| toml::from_str::<ResourcePoolBackendConfig>(input).map_err(drop);
            "backend definitions" {
                "type = \"integrated\"" => Yields(ResourcePoolBackendConfig::Integrated),
                "type = \"grpc\"\nendpoint = \"https://allocator.example\"" => Yields(ResourcePoolBackendConfig::Grpc {
                    endpoint: "https://allocator.example".parse().unwrap(),
                    tls: None,
                }),
                "type = \"grpc\"\nendpoint = \"https://allocator.example\"\ntls = {}" => Yields(ResourcePoolBackendConfig::Grpc {
                    endpoint: "https://allocator.example".parse().unwrap(),
                    tls: None,
                }),
                r#"
                type = "grpc"
                endpoint = "https://allocator.example"
                [tls]
                ca_cert_file = "ca.pem"
                client_cert_file = "client.pem"
                client_key_file = "client.key"
                "# => Yields(ResourcePoolBackendConfig::Grpc {
                    endpoint: "https://allocator.example".parse().unwrap(),
                    tls: Some(ResourcePoolTlsConfig {
                        ca_cert_file: Some("ca.pem".into()),
                        client_cert_file: Some("client.pem".into()),
                        client_key_file: Some("client.key".into()),
                    }),
                }),
                "type = \"postgres\"\nauthority_id = \"site-pools\"\ndatabase_url_file = \"/run/secrets/pools-url\"" => Yields(ResourcePoolBackendConfig::Postgres {
                    authority_id: "site-pools".to_owned(),
                    database_url_file: "/run/secrets/pools-url".into(),
                }),
            }
            "invalid backend definitions" {
                "type = \"other\"" => Fails,
                "type = \"grpc\"" => Fails,
                "type = \"grpc\"\nendpoint = \"not a URL\"" => Fails,
                "type = \"integrated\"\nendpoint = \"https://allocator.example\"" => Fails,
                "type = \"postgres\"\nauthority_id = \"site-pools\"" => Fails,
                "type = \"postgres\"\ndatabase_url_file = \"/run/secrets/pools-url\"" => Fails,
                "type = \"grpc\"\nendpoint = \"https://allocator.example\"\ndatabase_url_file = \"/run/secrets/pools-url\"" => Fails,
                "type = \"grpc\"\nendpoint = \"https://allocator.example\"\nauthority_id = \"site-pools\"" => Fails,
                "type = \"postgres\"\nauthority_id = \"site-pools\"\ndatabase_url_file = \"/run/secrets/pools-url\"\nendpoint = \"https://allocator.example\"" => Fails,
                "type = \"postgres\"\nauthority_id = \"site-pools\"\ndatabase_url_file = \"/run/secrets/pools-url\"\ntls = {}" => Fails,
            }
        );
    }

    #[test]
    fn backend_validation_delegates_grpc_settings() {
        let backend = ResourcePoolBackendConfig::Grpc {
            endpoint: "http://allocator.example"
                .parse()
                .expect("test endpoint URL"),
            tls: Some(ResourcePoolTlsConfig {
                ca_cert_file: Some("ca.pem".into()),
                ..Default::default()
            }),
        };
        let error = backend.validate().expect_err("TLS requires HTTPS");
        assert_eq!(
            error.downcast_ref::<GrpcResourcePoolConfigError>(),
            Some(&GrpcResourcePoolConfigError::TlsRequiresHttps),
        );
    }

    #[test]
    fn postgres_validation_does_not_read_credentials() {
        scenarios!(
            run = |(authority, path)| ResourcePoolBackendConfig::Postgres {
                authority_id: authority.to_owned(),
                database_url_file: PathBuf::from(path),
            }.validate().map_err(drop);
            "unused providers need valid declarations, not available credentials" {
                ("site-pools", "/unavailable/provider-url") => Yields(()),
                ("", "/unavailable/provider-url") => Fails,
                ("site-pools", "") => Fails,
            }
        );
    }
}
