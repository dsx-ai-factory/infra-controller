// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Pooled session ownership for transactions that can be abandoned.

use std::time::Duration;

use crate::{DatabaseError, Transaction};

/// `DbSessionGuard` owns a pooled connection until work that ended its
/// transaction explicitly returns it through `return_to_pool`. Dropping the
/// guard before that discards the connection and immediately releases the
/// local pool slot.
///
/// SQLx's normal cleanup can wait for a blocked query before rollback, so the
/// guard also covers setup and network stalls that the statement cap cannot.
/// PostgreSQL can keep an abandoned server session alive after local capacity
/// is released. Replacements can therefore exceed the local pool's connection count.
pub struct DbSessionGuard {
    connection: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    retention_read_open: bool,
}

impl DbSessionGuard {
    /// Wraps the pooled connection before `BEGIN`, so failed or cancelled
    /// transaction startup still releases its pool slot. The caller must include
    /// acquisition in its deadline; this guard installs no separate client timer.
    pub async fn acquire(pool: &sqlx::PgPool) -> Result<Self, DatabaseError> {
        Ok(Self {
            connection: Some(pool.acquire().await.map_err(DatabaseError::acquire)?),
            retention_read_open: false,
        })
    }

    /// Starts a read-write transaction with a transaction-local statement cap,
    /// preserving any shorter nonzero operator limit. The cap is truncated to
    /// milliseconds and must be in `1..=i32::MAX`. It bounds each statement,
    /// not the complete transaction; callers must enclose acquisition and work
    /// in their deadline and drop this guard if that work is cancelled.
    pub async fn begin_with_statement_timeout(
        &mut self,
        statement_timeout: Duration,
    ) -> Result<Transaction<'_>, DatabaseError> {
        let timeout_ms = statement_timeout_millis(statement_timeout)?;
        let mut txn = Transaction::begin_inner(self.as_pgconn()).await?;
        cap_statement_timeout(txn.as_pgconn(), timeout_ms).await?;
        Ok(txn)
    }

    /// Start a read-committed, read-only transaction for retention membership.
    /// `statement_timeout` is truncated to whole milliseconds and must be in
    /// `1..=2147483647` milliseconds. After setup, each statement uses this cap
    /// or a shorter nonzero operator limit; it does not bound transaction lifetime.
    /// Transaction-local idle and transaction expiry are disabled while physical
    /// work owns exclusion. COMMIT restores the session settings. Administrative
    /// termination, connection loss and failover can still release server locks.
    ///
    /// This method borrows the guard: cancelling its future does not discard a
    /// guard the caller retains. Bound acquisition, setup and total work separately,
    /// and drop an abandoned guard so `Drop` discards its connection.
    pub async fn begin_retention_read(
        &mut self,
        statement_timeout: Duration,
    ) -> Result<(), DatabaseError> {
        let timeout_ms = statement_timeout_millis(statement_timeout)?;
        // A cancelled BEGIN can have reached the server. Bare pool return must
        // discard this session until a consuming COMMIT establishes completion.
        self.retention_read_open = true;
        let query = "BEGIN ISOLATION LEVEL READ COMMITTED READ ONLY";
        sqlx::query(query)
            .execute(self.as_pgconn())
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
        cap_statement_timeout(self.as_pgconn(), timeout_ms).await?;
        // PostgreSQL 15 has the idle timer; newer servers may also expose a
        // transaction timer. Neither may expire while physical work continues.
        let query = "SELECT set_config(name, '0', true) FROM pg_settings WHERE name IN ('idle_in_transaction_session_timeout', 'transaction_timeout')";
        sqlx::query(query)
            .execute(self.as_pgconn())
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
        Ok(())
    }

    /// Borrow the connection while this guard owns its transaction lifecycle.
    pub fn as_pgconn(&mut self) -> &mut sqlx::PgConnection {
        self.connection
            .as_deref_mut()
            .expect("owned database session")
    }

    /// Consume this guard, commit its retention read and return the healthy
    /// connection to the pool. A failed commit or cancellation of this owned
    /// future drops the guard and discards the connection.
    pub async fn commit_retention_read(mut self) -> Result<(), DatabaseError> {
        let query = "COMMIT";
        sqlx::query(query)
            .execute(self.as_pgconn())
            .await
            .map_err(|error| DatabaseError::query(query, error))?;
        self.retention_read_open = false;
        self.return_to_pool();
        Ok(())
    }

    /// Starts a repeatable-read, read-only transaction and caps each subsequent
    /// statement at `statement_timeout`, preserving a shorter operator limit.
    /// The cap is transaction-local and resets at transaction end.
    ///
    /// Durations are truncated to whole milliseconds and must be in
    /// `1..=i32::MAX` milliseconds; other values return `InvalidArgument`.
    /// Callers must separately bound acquisition, setup and total query time
    /// with their own cancellation/deadline scope.
    pub async fn begin_read_only_snapshot(
        &mut self,
        statement_timeout: Duration,
    ) -> Result<Transaction<'_>, DatabaseError> {
        let timeout_ms = statement_timeout_millis(statement_timeout)?;
        let connection = self
            .connection
            .as_deref_mut()
            .expect("the guard retains its connection until return_to_pool consumes it");
        let mut txn = Transaction::begin_inner(connection).await?;
        crate::set_read_only_snapshot(&mut txn).await?;

        cap_statement_timeout(txn.as_pgconn(), timeout_ms).await?;
        Ok(txn)
    }

    /// Returns the connection through SQLx once its transaction has ended, by a
    /// commit or by a rollback the server answered. A `Transaction` dropped by
    /// work that ran to completion also qualifies; SQLx sends its rollback
    /// before reusing the connection. Only a dropped guard discards its
    /// connection, without waiting for SQLx rollback cleanup.
    /// An unfinished raw retention transaction is always discarded; SQLx has no
    /// `Transaction` owner to roll it back on normal pool return.
    pub fn return_to_pool(mut self) {
        if !self.retention_read_open {
            drop(self.connection.take());
        }
    }
}

fn statement_timeout_millis(timeout: Duration) -> Result<u128, DatabaseError> {
    let millis = timeout.as_millis();
    if !(1..=i32::MAX as u128).contains(&millis) {
        return Err(DatabaseError::InvalidArgument(
            "statement timeout must be between 1 and 2147483647 milliseconds".into(),
        ));
    }
    Ok(millis)
}

async fn cap_statement_timeout(
    connection: &mut sqlx::PgConnection,
    timeout_ms: u128,
) -> Result<(), DatabaseError> {
    // Settings include units such as `5s`; NULLIF replaces a disabled limit,
    // LEAST preserves a shorter one, and `true` makes this transaction-local.
    let query = "SELECT set_config('statement_timeout', \
        LEAST(NULLIF((EXTRACT(EPOCH FROM pg_catalog.current_setting('statement_timeout')::interval) \
            * 1000)::bigint, 0), $1::text::bigint)::text, true)";
    sqlx::query(query)
        .bind(timeout_ms.to_string())
        .execute(connection)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

impl Drop for DbSessionGuard {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            // Detaching frees the local pool slot immediately. Closing the
            // socket does not guarantee that PostgreSQL stops immediately;
            // after capped transaction setup, its statement timeout bounds
            // each subsequent SQL statement. Discarded server sessions may
            // briefly remain alongside replacements and exceed the pool limit.
            drop(connection.detach());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[crate::sqlx_test]
    async fn capped_write_transaction_installs_and_restores_the_limit(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut session = DbSessionGuard::acquire(&pool).await?;
        // Disabled, longer, and shorter operator limits exercise installation,
        // clipping, and preservation through this read-write entry point.
        for (configured_ms, expected_ms) in [(0, 5000), (60000, 5000), (1500, 1500)] {
            sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                .bind(configured_ms.to_string())
                .execute(session.as_pgconn())
                .await?;
            let mut txn = session
                .begin_with_statement_timeout(Duration::from_secs(5))
                .await?;
            let cap: i32 = sqlx::query_scalar(
                "SELECT setting::integer FROM pg_settings WHERE name = 'statement_timeout'",
            )
            .fetch_one(txn.as_pgconn())
            .await?;
            assert_eq!(cap, expected_ms);
            // This path must permit writes, unlike the retained snapshot reader.
            sqlx::query("CREATE TEMP TABLE capped_write_proof (value integer)")
                .execute(txn.as_pgconn())
                .await?;
            txn.rollback().await?;
            let cap: i32 = sqlx::query_scalar(
                "SELECT setting::integer FROM pg_settings WHERE name = 'statement_timeout'",
            )
            .fetch_one(session.as_pgconn())
            .await?;
            assert_eq!(cap, configured_ms);
        }
        session.return_to_pool();
        Ok(())
    }

    /// Snapshot setup must configure read-only, repeatable-read queries and the
    /// server cap without extending a tighter operator limit or changing the
    /// setting used by later pool borrowers.
    #[crate::sqlx_test]
    async fn snapshot_statement_timeout_is_capped_and_transaction_local(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut connection = DbSessionGuard::acquire(&pool).await?;

        for (configured_ms, cap, expected_ms) in [
            // A disabled server timeout still needs the snapshot's limit.
            (0, Duration::from_millis(5000), 5000_i64),
            // A broader site limit must not extend snapshot SQL work.
            (60000, Duration::from_millis(5000), 5000),
            // Include minutes and seconds, not just the interval's seconds field.
            (61000, Duration::from_millis(5000), 5000),
            // Preserve an operator's stricter limit without rounding seconds.
            (1500, Duration::from_millis(5000), 1500),
            // A custom fractional cap must be truncated, not hard-coded or rounded up.
            (0, Duration::from_micros(2_500_999), 2500),
        ] {
            sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                .bind(configured_ms.to_string())
                .execute(
                    connection
                        .connection
                        .as_deref_mut()
                        .expect("snapshot lease"),
                )
                .await?;

            let mut txn = connection.begin_read_only_snapshot(cap).await?;
            let effective_ms: i64 = sqlx::query_scalar(
                "SELECT setting::bigint FROM pg_settings WHERE name = 'statement_timeout'",
            )
            .fetch_one(txn.as_pgconn())
            .await?;
            assert_eq!(
                effective_ms, expected_ms,
                "configured {configured_ms}ms, cap {cap:?}"
            );
            let (read_only, isolation): (String, String) = sqlx::query_as(
                "SELECT current_setting('transaction_read_only'), \
                        current_setting('transaction_isolation')",
            )
            .fetch_one(txn.as_pgconn())
            .await?;
            assert_eq!(read_only, "on");
            assert_eq!(isolation, "repeatable read");
            txn.commit().await?;

            let restored_ms: i64 = sqlx::query_scalar(
                "SELECT setting::bigint FROM pg_settings WHERE name = 'statement_timeout'",
            )
            .fetch_one(
                connection
                    .connection
                    .as_deref_mut()
                    .expect("snapshot lease"),
            )
            .await?;
            assert_eq!(
                restored_ms, configured_ms,
                "configured {configured_ms}ms, cap {cap:?}"
            );
        }
        connection.return_to_pool();

        Ok(())
    }

    /// Retention reads use fresh statements, cap SQL without extending a tighter
    /// site limit, and disable expiry only until their consuming COMMIT. Bare
    /// pool return must never lend an unfinished raw transaction to a borrower.
    #[crate::sqlx_test]
    async fn retention_settings_reset_and_unfinished_sessions_are_discarded(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_with((*pool.connect_options()).clone())
            .await?;
        for (configured_ms, cap, expected_ms) in [
            // A disabled limit uses the requested cap, truncated to whole ms.
            (0, Duration::from_micros(2_500_999), 2500_i64),
            // The largest operator value must parse and still yield our cap.
            (i32::MAX as i64, Duration::from_secs(5), 5000),
            // Include minutes and seconds, not just the interval's seconds field.
            (61000, Duration::from_secs(5), 5000),
            // A tighter operator limit remains authoritative for SQL statements.
            (1500, Duration::from_secs(5), 1500),
        ] {
            let mut session = DbSessionGuard::acquire(&pool).await?;
            sqlx::query("SELECT set_config('statement_timeout', $1, false)")
                .bind(configured_ms.to_string())
                .execute(session.as_pgconn())
                .await?;
            sqlx::query("SELECT set_config(name, '250', false) FROM pg_settings WHERE name IN ('idle_in_transaction_session_timeout', 'transaction_timeout')")
                .execute(session.as_pgconn()).await?;
            let backend: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(session.as_pgconn())
                .await?;
            session.begin_retention_read(cap).await?;
            let (read_only, isolation): (bool, String) = sqlx::query_as(
                "SELECT current_setting('transaction_read_only')::bool, current_setting('transaction_isolation')",
            ).fetch_one(session.as_pgconn()).await?;
            assert!(read_only);
            assert_eq!(isolation, "read committed");
            let effective_ms: i64 = sqlx::query_scalar(
                "SELECT setting::bigint FROM pg_settings WHERE name = 'statement_timeout'",
            )
            .fetch_one(session.as_pgconn())
            .await?;
            assert_eq!(effective_ms, expected_ms);
            let expiry: Vec<(String, i64)> = sqlx::query_as(
                "SELECT name, setting::bigint FROM pg_settings WHERE name IN ('idle_in_transaction_session_timeout', 'transaction_timeout')",
            ).fetch_all(session.as_pgconn()).await?;
            assert!(!expiry.is_empty());
            assert!(expiry.iter().all(|(_, limit)| *limit == 0), "{expiry:?}");
            session.commit_retention_read().await?;

            // Check the same backend, not a replacement with fresh defaults.
            let (after, timeout, idle, read_only): (i32, i64, i64, bool) = sqlx::query_as(
                "SELECT pg_backend_pid(), (SELECT setting::bigint FROM pg_settings WHERE name = 'statement_timeout'), (SELECT setting::bigint FROM pg_settings WHERE name = 'idle_in_transaction_session_timeout'), current_setting('transaction_read_only')::bool",
            ).fetch_one(&pool).await?;
            assert_eq!(after, backend);
            assert_eq!(timeout, configured_ms);
            assert_eq!(idle, 250);
            assert!(!read_only);
        }
        // SQLx cannot roll back a raw BEGIN on ordinary pool return. This guard
        // must detach it even when a caller chooses the wrong completion method.
        let mut unfinished = DbSessionGuard::acquire(&pool).await?;
        let before: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(unfinished.as_pgconn())
            .await?;
        unfinished
            .begin_retention_read(Duration::from_secs(5))
            .await?;
        crate::nic_firmware_artifact::lock_retention(unfinished.as_pgconn()).await?;
        unfinished.return_to_pool();
        assert_eq!(pool.size(), 0);
        let (after, read_only): (i32, bool) = sqlx::query_as(
            "SELECT pg_backend_pid(), current_setting('transaction_read_only')::bool",
        )
        .fetch_one(&pool)
        .await?;
        assert_ne!(after, before);
        assert!(!read_only);
        pool.close().await;
        Ok(())
    }

    /// Invalid durations must report argument errors rather than silently
    /// disabling the timeout, and leave the guard usable for a valid cap.
    #[crate::sqlx_test]
    async fn invalid_statement_caps_leave_the_guard_usable(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut connection = DbSessionGuard::acquire(&pool).await?;
        for cap in [
            // Zero would disable PostgreSQL's timeout protection.
            Duration::ZERO,
            // A nonzero submillisecond value also becomes disabled after truncation.
            Duration::from_micros(999),
            // PostgreSQL stores the millisecond setting in a signed integer.
            Duration::from_millis(i32::MAX as u64 + 1),
        ] {
            assert!(matches!(
                connection.begin_retention_read(cap).await,
                Err(DatabaseError::InvalidArgument(_))
            ));
            assert!(matches!(
                connection.begin_with_statement_timeout(cap).await,
                Err(DatabaseError::InvalidArgument(_))
            ));
            let result = connection.begin_read_only_snapshot(cap).await;
            assert!(matches!(result, Err(DatabaseError::InvalidArgument(_))));
        }

        // The same guard remains usable after each argument validation failure.
        connection
            .begin_read_only_snapshot(Duration::from_secs(5))
            .await?
            .commit()
            .await?;
        connection.return_to_pool();
        Ok(())
    }
}
