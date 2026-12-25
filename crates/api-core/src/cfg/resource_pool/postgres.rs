// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Read provider credentials separately from Core configuration and initialize
//! explicit provider inventory with the migration command's credentials.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use carbide_resource_pool::value::{ResourcePoolEligibility, wire_domain};
use carbide_resource_pool_api::validate_identifier;
use carbide_resource_pool_postgres::{PostgresResourcePool, PostgresResourcePoolError};
use eyre::WrapErr;
use model::resource_pool::ResourcePoolDef;
use serde::Deserialize;
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection};
use tokio::io::AsyncReadExt;

use crate::cfg::postgres_connect_options;

// File and initial connection attempts use the provider's five-second budget.
const PREPARATION_TIMEOUT: Duration = Duration::from_secs(5);
// Provider schema initialization is an administrative command, with a separate
// one-minute migration budget. Each inventory insertion has the store's budget.
const MIGRATION_TIMEOUT: Duration = Duration::from_secs(60);
// URLs include connection options and certificate paths, but not inventory.
const MAX_CREDENTIAL_BYTES: usize = 64 * 1024;
// Keep one administrative inventory file within the shared definition budget.
const MAX_INVENTORY_BYTES: usize = 4 * 1024 * 1024;

/// `ProviderInventory` is an explicit administrative input, separate from the
/// consumer eligibility submitted by Core. Pool names are provider pool IDs.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderInventory {
    authority_id: String,
    pools: BTreeMap<String, ResourcePoolDef>,
}

/// `connect_postgres` reads a runtime URL only when this provider is selected.
/// The UTF-8 file is limited to 64 KiB and a five-second read deadline; connecting
/// has the store's separate five-second deadline. Diagnostics omit credential text.
pub(crate) async fn connect_postgres(path: &Path) -> eyre::Result<PostgresResourcePool> {
    let url = read_limited(path, MAX_CREDENTIAL_BYTES, "credentials").await?;
    let options = postgres_connect_options(url.trim())?;
    PostgresResourcePool::connect(options)
        .await
        .map_err(provider_diagnostic)
        .wrap_err("could not connect to PostgreSQL resource-pool database")
}

/// `initialize_postgres` migrates a dedicated provider database and installs
/// immutable inventory from a TOML file containing `authority_id` and `pools`.
/// Each pool uses `ResourcePoolDef`'s type/range/prefix syntax. Assignment modes
/// belong to client eligibility, so inventory ranges must use `auto_assign = true`
/// (the default). An empty `pools` table applies only the schema.
///
/// `options` must use schema-owner credentials, independently of runtime config.
/// The UTF-8 inventory file is limited to 4 MiB. File reads and the initial
/// connection each have a five-second deadline;
/// migrations have one minute, and each pool insertion has five seconds.
/// Pools commit independently. Repeating identical inventory succeeds; changed
/// inventory fails without altering that pool or undoing earlier insertions.
pub async fn initialize_postgres(
    options: PgConnectOptions,
    inventory_path: &Path,
) -> eyre::Result<()> {
    let text = read_limited(inventory_path, MAX_INVENTORY_BYTES, "inventory").await?;
    let inventory: ProviderInventory =
        toml::from_str(&text).wrap_err("invalid PostgreSQL resource-pool inventory")?;
    validate_identifier(&inventory.authority_id, "authority_id")?;
    let pools = inventory
        .pools
        .into_iter()
        .map(|(name, definition)| {
            validate_identifier(&name, "pool_id")?;
            eyre::ensure!(
                definition.ranges.iter().all(|range| range.auto_assign),
                "provider inventory {name:?} cannot set assignment modes; configure those in core eligibility"
            );
            Ok((name, ResourcePoolEligibility::try_from(definition)?))
        })
        .collect::<eyre::Result<Vec<_>>>()?;

    // Validate the complete file before applying any schema or inventory writes.
    let connection =
        tokio::time::timeout(PREPARATION_TIMEOUT, PgConnection::connect_with(&options))
            .await
            .wrap_err("connecting to PostgreSQL resource-pool database timed out")?
            .map_err(database_diagnostic)
            .wrap_err("could not connect to PostgreSQL resource-pool database")?;
    tokio::time::timeout(
        MIGRATION_TIMEOUT,
        carbide_resource_pool_postgres::migrate(connection),
    )
    .await
    .wrap_err("PostgreSQL resource-pool migration timed out")?
    .map_err(provider_diagnostic)?;

    if pools.is_empty() {
        return Ok(());
    }

    let store = PostgresResourcePool::connect(options)
        .await
        .map_err(provider_diagnostic)
        .wrap_err("could not connect to PostgreSQL resource-pool database")?;
    let initialized = async {
        for (pool_id, definition) in pools {
            let entries = definition
                .entries
                .into_iter()
                .filter_map(|entry| entry.entries)
                .collect::<Vec<_>>();
            store
                .create_pool(
                    &inventory.authority_id,
                    &pool_id,
                    wire_domain(definition.domain),
                    &entries,
                )
                .await
                .map_err(provider_diagnostic)
                .wrap_err_with(|| format!("initializing PostgreSQL resource pool {pool_id:?}"))?;
        }
        Ok::<_, eyre::Report>(())
    }
    .await;
    let closed = store.close().await.map_err(provider_diagnostic);
    initialized?;
    closed
}

/// `read_limited` reads at most `limit` UTF-8 bytes from an opened regular file.
/// Symlinks are followed. Nonblocking open lets the regular-file check reject
/// FIFOs without leaving a blocking task waiting for a writer after the deadline.
async fn read_limited(path: &Path, limit: usize, purpose: &str) -> eyre::Result<String> {
    let bytes = tokio::time::timeout(PREPARATION_TIMEOUT, async {
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK);
        let file = options.open(path).await?;
        if !file.metadata().await?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "provider source must be a regular file",
            ));
        }
        let mut bytes = Vec::new();
        file.take(limit as u64 + 1).read_to_end(&mut bytes).await?;
        Ok::<_, std::io::Error>(bytes)
    })
    .await
    .wrap_err_with(|| format!("reading PostgreSQL resource-pool {purpose} timed out"))?
    .wrap_err_with(|| format!("could not read PostgreSQL resource-pool {purpose}"))?;
    eyre::ensure!(
        bytes.len() <= limit,
        "PostgreSQL resource-pool {purpose} exceeds {limit} bytes"
    );
    String::from_utf8(bytes)
        .map_err(|_| eyre::eyre!("PostgreSQL resource-pool {purpose} must be UTF-8"))
}

// Keep typed failure categories and SQLSTATE without formatting SQLx's source,
// which can include URL credentials or server-supplied diagnostic text.
fn database_diagnostic(error: sqlx::Error) -> eyre::Report {
    match error {
        sqlx::Error::Database(error) => {
            let code = error.code().filter(|code| {
                code.len() == 5
                    && code
                        .bytes()
                        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            });
            eyre::eyre!(
                "provider database rejected operation (SQLSTATE {})",
                code.as_deref().unwrap_or("unknown")
            )
        }
        sqlx::Error::Io(error) => eyre::eyre!("provider database I/O failed ({:?})", error.kind()),
        sqlx::Error::Tls(_) => eyre::eyre!("provider database TLS negotiation failed"),
        sqlx::Error::Configuration(_) | sqlx::Error::InvalidArgument(_) => {
            eyre::eyre!("provider database connection configuration is invalid")
        }
        sqlx::Error::PoolTimedOut => {
            eyre::eyre!("provider database connection acquisition timed out")
        }
        sqlx::Error::PoolClosed => eyre::eyre!("provider database connection pool is closed"),
        sqlx::Error::Protocol(_) => eyre::eyre!("provider database protocol error"),
        _ => eyre::eyre!("provider database operation failed"),
    }
}

fn provider_diagnostic(error: PostgresResourcePoolError) -> eyre::Report {
    match error {
        PostgresResourcePoolError::Database(error) => database_diagnostic(error),
        PostgresResourcePoolError::InvalidRecord(reason) => eyre::eyre!(reason),
        PostgresResourcePoolError::DeadlineExceeded => {
            eyre::eyre!("provider database operation exceeded its deadline")
        }
        PostgresResourcePoolError::Request(status) => {
            eyre::eyre!("provider request rejected ({})", status.code())
        }
        PostgresResourcePoolError::Decode(_) => eyre::eyre!("provider record could not be decoded"),
        PostgresResourcePoolError::Migration(error) => match error {
            sqlx::migrate::MigrateError::Execute(error) => database_diagnostic(error),
            sqlx::migrate::MigrateError::ExecuteMigration(error, version) => {
                database_diagnostic(error)
                    .wrap_err(format!("applying provider migration {version}"))
            }
            sqlx::migrate::MigrateError::VersionMissing(version)
            | sqlx::migrate::MigrateError::VersionNotPresent(version) => {
                eyre::eyre!("provider migration {version} is missing")
            }
            sqlx::migrate::MigrateError::VersionMismatch(version) => {
                eyre::eyre!("provider migration {version} checksum differs")
            }
            sqlx::migrate::MigrateError::Dirty(version) => {
                eyre::eyre!("provider migration {version} is partially applied")
            }
            _ => eyre::eyre!("provider database migration failed"),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use carbide_test_support::value_scenarios;
    use sqlx::PgPool;

    use super::*;

    /// Enforce the byte limit and UTF-8 independently, with distinct diagnostics.
    #[tokio::test]
    async fn provider_files_are_bounded_utf8() {
        let cases: &[(&str, &[u8], Result<&str, &str>)] = &[
            ("exact byte limit", b"abcd", Ok("abcd")),
            ("over byte limit", b"abcde", Err("exceeds 4 bytes")),
            ("invalid UTF-8", &[0xff], Err("must be UTF-8")),
        ];
        for (label, contents, expected) in cases {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(contents).unwrap();
            let text = read_limited(file.path(), 4, "test input").await;
            match expected {
                Ok(expected) => assert_eq!(text.unwrap(), *expected, "{label}"),
                Err(expected) => {
                    assert!(text.unwrap_err().to_string().contains(expected), "{label}")
                }
            }
        }
    }

    /// Follow credential-volume symlinks while rejecting a FIFO without a writer.
    #[cfg(unix)]
    #[tokio::test]
    async fn provider_files_follow_symlinks_and_reject_fifos() -> eyre::Result<()> {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir()?;
        let regular = directory.path().join("regular");
        std::fs::write(&regular, "abcd")?;
        let linked = directory.path().join("linked");
        symlink(&regular, &linked)?;
        assert_eq!(read_limited(&linked, 4, "credentials").await?, "abcd");
        let fifo = directory.path().join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()?
                .success()
        );
        let error =
            tokio::time::timeout(Duration::from_secs(1), read_limited(&fifo, 4, "inventory"))
                .await
                .expect("FIFO open must return without a writer")
                .unwrap_err();
        assert!(format!("{error:#}").contains("must be a regular file"));
        Ok(())
    }

    #[test]
    fn provider_connection_diagnostics_keep_safe_categories() {
        value_scenarios!(run = |error| format!("{:#}", provider_diagnostic(error));
            "safe connection categories" {
                PostgresResourcePoolError::Database(sqlx::Error::Tls("credential-canary".into())) =>
                    "provider database TLS negotiation failed".to_owned(),
                PostgresResourcePoolError::InvalidRecord("provider database requires UTF8 server encoding") =>
                    "provider database requires UTF8 server encoding".to_owned(),
            }
        );
    }

    #[crate::sqlx_test]
    async fn provider_diagnostics_omit_server_messages(database: PgPool) {
        let error = sqlx::query("SELECT 'credential-canary'::integer")
            .execute(&database)
            .await
            .expect_err("invalid integer");
        assert_eq!(
            format!("{:#}", database_diagnostic(error)),
            "provider database rejected operation (SQLSTATE 22P02)"
        );
    }

    #[crate::sqlx_test]
    async fn provider_inventory_is_validated_before_database_writes(
        database: PgPool,
    ) -> eyre::Result<()> {
        sqlx::query("CREATE SCHEMA inventory_preflight")
            .execute(&database)
            .await?;
        let options = database
            .connect_options()
            .as_ref()
            .clone()
            .options([("search_path", "inventory_preflight")]);
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(
            b"authority_id = 'inventory-preflight'\n\
              [pools.first]\ntype = 'integer'\n\
              ranges = [{ start = '1', end = '2' }]\n\
              [pools.last]\ntype = 'integer'\n\
              ranges = [{ start = '3', end = '4', auto_assign = false }]\n",
        )?;
        let error = initialize_postgres(options, file.path())
            .await
            .expect_err("reject later invalid pool before applying migrations");
        assert!(error.to_string().contains("cannot set assignment modes"));
        let no_writes: bool = sqlx::query_scalar(
            "SELECT to_regclass('inventory_preflight.provider_pool') IS NULL
                AND to_regclass('inventory_preflight._sqlx_migrations') IS NULL",
        )
        .fetch_one(&database)
        .await?;
        assert!(no_writes, "invalid inventory created provider schema state");
        Ok(())
    }
}
