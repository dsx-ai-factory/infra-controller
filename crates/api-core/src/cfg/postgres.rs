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

use std::net::Ipv6Addr;

use sqlx::ConnectOptions;
use sqlx::postgres::PgConnectOptions;
use tracing::subscriber::NoSubscriber;
use url::Url;

/// `postgres_connect_options` parses provider PostgreSQL connection options
/// without exposing credentials through parser errors or diagnostics. SQLx
/// environment, passfile, and supported URL option precedence are preserved.
/// Unsupported query keys and invalid values return static errors.
/// SQLx reads pgpass synchronously when no URL/query password or `PGPASSWORD` is
/// available. This lookup is outside provider I/O deadlines and can delay startup,
/// initialization, and cancellation.
/// Brackets are removed from the effective IPv6 host for SQLx's Tokio transport.
pub fn postgres_connect_options(database_url: &str) -> Result<PgConnectOptions, sqlx::Error> {
    let url = Url::parse(database_url)
        .map_err(|_| sqlx::Error::Configuration("invalid PostgreSQL database URL".into()))?;

    if !matches!(url.scheme(), "postgres" | "postgresql") || url.fragment().is_some() {
        return Err(sqlx::Error::Configuration(
            "invalid PostgreSQL database URL".into(),
        ));
    }

    // SQLx 0.9 logs unknown keys and their values before ignoring them. Reject
    // them here, keeping its supported options and aliases in sync below.
    for (key, _) in url.query_pairs() {
        if !postgres_url_option_supported(&key) {
            return Err(sqlx::Error::Configuration(
                "unsupported PostgreSQL database URL option".into(),
            ));
        }
    }

    // Passfile diagnostics can also include credential paths and contents.
    // Suppress only this synchronous parse, leaving the caller's tracing intact.
    let mut options = tracing::subscriber::with_default(NoSubscriber::default(), || {
        PgConnectOptions::from_url(&url)
    })
    .map_err(|_| sqlx::Error::Configuration("invalid PostgreSQL database URL".into()))?;
    if let Some(address) = options
        .get_host()
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .and_then(|host| host.parse::<Ipv6Addr>().ok())
    {
        options = options.host(&address.to_string());
    }
    Ok(options)
}

/// `postgres_url_option_supported` identifies SQLx query keys accepted by provider URLs.
/// Tests that derive provider credentials from Core's more permissive URL use
/// this same filter while preserving the values of accepted options.
pub(crate) fn postgres_url_option_supported(key: &str) -> bool {
    matches!(
        key,
        "sslmode"
            | "ssl-mode"
            | "sslrootcert"
            | "ssl-root-cert"
            | "ssl-ca"
            | "sslcert"
            | "ssl-cert"
            | "sslkey"
            | "ssl-key"
            | "statement-cache-capacity"
            | "host"
            | "hostaddr"
            | "port"
            | "dbname"
            | "user"
            | "password"
            | "application_name"
            | "options"
    ) || (key.starts_with("options[") && key.ends_with(']'))
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use sqlx::postgres::PgSslMode;
    use tracing_subscriber::prelude::*;

    use super::*;
    use crate::logging::stream::{LogStream, LogStreamLayer};

    #[test]
    fn postgres_url_errors_do_not_expose_credentials() {
        const CANARY: &str = "database-url-canary";
        value_scenarios!(run = |query: &str| {
            let stream = LogStream::new(16, 64 * 1024);
            let subscriber = tracing_subscriber::registry().with(LogStreamLayer::new(stream.clone()));
            let error = tracing::subscriber::with_default(subscriber, || {
                let error = postgres_connect_options(&format!(
                    "postgres://{CANARY}:{CANARY}@localhost/{CANARY}?{query}"
                ))
                .expect_err("reject invalid connection options");
                tracing::info!("PostgreSQL URL validation finished");
                error
            });

            assert!(!format!("{error:?}").contains(CANARY));
            let logs = stream.latest(16);
            assert_eq!(logs.len(), 1);
            assert_eq!(logs[0].message, "PostgreSQL URL validation finished");
            error.to_string()
        };
            "unknown decoded option" {
                "connect%5Ftimeout=database-url-canary" =>
                    "error with configuration: unsupported PostgreSQL database URL option".to_owned(),
            }
            "invalid recognized value" {
                "sslmode=database-url-canary" =>
                    "error with configuration: invalid PostgreSQL database URL".to_owned(),
            }
        );
    }

    /// Provider URLs reject schemes and fragments that SQLx would otherwise ignore.
    #[test]
    fn postgres_url_rejects_non_postgres_schemes_and_fragments() {
        value_scenarios!(run = |url| postgres_connect_options(url).is_ok();
            "accepted scheme" {
                "postgres://localhost/inventory" => true,
                "postgresql://localhost/inventory" => true,
            }
            "invalid URL components" {
                "https://localhost/inventory" => false,
                "mysql://localhost/inventory" => false,
                "postgres://localhost/inventory#ignored" => false,
                "postgres://localhost/inventory#" => false,
            }
        );
    }

    #[test]
    fn postgres_url_preserves_supported_options() {
        let options = postgres_connect_options(concat!(
            "postgres://original:original@[::1]:5432/original?",
            "host=pool-db.example&port=5433&user=pool&password=poolpassword&dbname=inventory&",
            "%73sl-mode=verify-full&ssl-ca=ca.pem&ssl-cert=client.pem&ssl-key=client.key&",
            "statement-cache-capacity=32&application_name=pool-provider&",
            "options=-c%20statement_timeout%3D5000&options%5Bsearch_path%5D=public",
        ))
        .expect("parse supported connection options");

        assert_eq!(options.get_host(), "pool-db.example");
        assert_eq!(options.get_port(), 5433);
        assert_eq!(options.get_username(), "pool");
        assert_eq!(options.get_database(), Some("inventory"));
        assert!(matches!(options.get_ssl_mode(), PgSslMode::VerifyFull));
        assert_eq!(options.get_application_name(), Some("pool-provider"));
        assert!(
            options
                .get_options()
                .expect("startup options")
                .ends_with("-c statement_timeout=5000 -c search_path=public")
        );
        let parsed_url = options.to_url_lossy();
        assert_eq!(parsed_url.password(), Some("poolpassword"));
        let query: std::collections::HashMap<_, _> = parsed_url.query_pairs().collect();
        assert_eq!(
            query.get("sslrootcert").map(|value| value.as_ref()),
            Some("file: ca.pem")
        );
        assert_eq!(
            query.get("sslcert").map(|value| value.as_ref()),
            Some("file: client.pem")
        );
        assert_eq!(
            query.get("sslkey").map(|value| value.as_ref()),
            Some("file: client.key")
        );
        assert_eq!(
            query
                .get("statement-cache-capacity")
                .map(|value| value.as_ref()),
            Some("32")
        );
    }
}
