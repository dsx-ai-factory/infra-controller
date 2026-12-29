// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! PostgreSQL storage for an independently committing resource-pool provider.
//!
//! [`PostgresResourcePool`] reserves values in its own database transactions.
//! The caller supplies a dedicated PostgreSQL database with UTF8 server encoding;
//! this crate neither connects to Core nor applies Core migrations. Migration and
//! runtime connections must use the same schema and `search_path`. Run [`migrate`]
//! with a dedicated connection owned by the schema owner. The runtime role needs
//! `CONNECT` on the database, `USAGE` on that schema, `SELECT` on all provider
//! tables, `INSERT` on `provider_definition`, `provider_operation`, and
//! `provider_reservation`, `UPDATE` on `provider_operation`, and `DELETE` on
//! `provider_reservation`. It needs no permission to write inventory or use
//! sequences, DDL, or migration tables.
//!
//! Durability across a database crash requires PostgreSQL `fsync = on` and
//! `synchronous_commit = on`. The store does not override these deployment
//! settings. Reconnect tests prove session independence, not crash recovery;
//! deployment qualification remains tracked in
//! <https://github.com/dsx-ai-factory/infra-controller/issues/8572>.
//!
//! Provider inventory and client eligibility are separate. [`PostgresResourcePool::create_pool`]
//! installs compact inventory entries. The provider protocol's `Define` operation grants a
//! binding access to some of that inventory without creating values. Allocation
//! commits its complete request, result, and exclusive reservation together.
//! Repeating an active request returns that result after the provider reconnects.
//! Cancellation and release remain terminal; allocation replay cannot reserve again.
//! Such replays return `FailedPrecondition`; `Recover` reads the terminal state.
//!
//! [`PostgresProvider`] exposes the existing provider service in process. Cleanup
//! completes inside the provider transaction; no external provisioning is needed.

#![cfg_attr(test, allow(txn_held_across_await, txn_without_commit))]

mod lifecycle;
#[cfg(test)]
mod lifecycle_tests;
mod provider;
mod selection;
#[cfg(test)]
mod tests;

use std::future::Future;
use std::time::Duration;

use carbide_resource_pool_api::v1::eligibility::Entries;
use carbide_resource_pool_api::v1::operation_status::State;
use carbide_resource_pool_api::v1::{
    AllocateExactRequest, AllocateRequest, Allocation, AllocationOperation, AssignmentMode,
    DefineRequest, Eligibility, Failure, FailureCode, OperationStatus, PoolBinding, Value,
    ValueDomain,
};
use carbide_resource_pool_api::validate_identifier;
use prost::Message;
pub use provider::PostgresProvider;
use sha2::{Digest, Sha256};
use sqlx::pool::PoolConnection;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{Connection as _, PgConnection, PgPool, Postgres};
use tokio::time::Instant;
use tonic::{Code, Status};
use uuid::Uuid;

/// Database attempts include pool acquisition, lock waits, statements, and commit.
/// Unacknowledged attempts discard their sessions, so an interrupted rollback
/// cannot occupy a pool permit indefinitely. A commit whose reply is lost must
/// be retried with the same immutable request identity.
const DATABASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound migration lock waits and idle sessions without limiting active schema DDL.
const MIGRATION_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// `migrate` applies only the provider's versioned SQLx schema.
///
/// The connection must target a dedicated provider database, using a role that
/// owns its schema, with the same schema and `search_path` as runtime connections.
/// UTF8 server encoding is required and checked before any schema writes.
/// SQLx verifies migration checksums and serializes migration runners. This
/// function owns and closes the session on every exit, including cancellation,
/// so a failed migration cannot leave its session lock in a reusable pool.
/// Migration lock waits and sessions idle inside transactions are capped at five
/// seconds, preserving shorter operator settings. PostgreSQL 14 and newer also
/// cap sessions idle outside transactions; older servers retain their existing
/// behavior for that state. The caller supplies an administrative deadline for
/// the full migration; these caps do not limit active schema changes.
pub async fn migrate(mut connection: PgConnection) -> Result<(), PostgresResourcePoolError> {
    prepare_migration_connection(&mut connection).await?;
    sqlx::migrate!("./migrations").run(&mut connection).await?;
    Ok(())
}

/// `prepare_migration_connection` sets the dedicated session's limits before
/// SQLx can acquire its advisory lock. Only supported servers get the idle cap
/// for sessions outside transactions.
async fn prepare_migration_connection(
    connection: &mut PgConnection,
) -> Result<(), PostgresResourcePoolError> {
    validate_encoding(connection).await?;
    cap_timeout(connection, "lock_timeout", MIGRATION_WAIT_TIMEOUT).await?;
    cap_timeout(
        connection,
        "idle_in_transaction_session_timeout",
        MIGRATION_WAIT_TIMEOUT,
    )
    .await?;
    let supports_idle_timeout: bool =
        sqlx::query_scalar("SELECT current_setting('idle_session_timeout', true) IS NOT NULL")
            .fetch_one(&mut *connection)
            .await?;
    if supports_idle_timeout {
        cap_timeout(connection, "idle_session_timeout", MIGRATION_WAIT_TIMEOUT).await?;
    }
    Ok(())
}

/// `PostgresResourcePool` owns independent connections to provider storage.
///
/// Each database attempt has a five-second deadline for connection acquisition,
/// lock waits, selection, SQL, and commit. Synchronous collection work checks it
/// between entries and before writes. Individual SQLx row and Prost message decodes
/// cannot be preempted and may delay observing expiry for large records.
/// Initial identity checks, caller-supplied inventory validation, and request
/// encoding precede that deadline. The store does not retry internally.
/// Callers must retry ambiguous failures with the same
/// request identity and complete inputs.
/// Its schema and migration credentials remain separate from Core's database.
#[derive(Clone)]
pub struct PostgresResourcePool {
    database: PgPool,
}

/// `PostgresResourcePoolError` distinguishes definite request rejections from
/// database or deadline failures whose commit status can be unknown.
#[derive(Debug, thiserror::Error)]
pub enum PostgresResourcePoolError {
    /// PostgreSQL could not complete or acknowledge the operation.
    #[error("provider database operation failed: {0}")]
    Database(#[from] sqlx::Error),
    /// The provider schema could not be migrated.
    #[error("provider database migration failed: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    /// The request violates the existing provider contract or cannot allocate.
    #[error("provider request rejected: {0}")]
    Request(#[from] Status),
    /// A stored protobuf message cannot be decoded.
    #[error("provider record could not be decoded: {0}")]
    Decode(#[from] prost::DecodeError),
    /// A stored record contains an unsupported state or value.
    #[error("invalid provider record: {0}")]
    InvalidRecord(&'static str),
    /// The database attempt or pool shutdown exceeded its five-second budget.
    #[error("provider database operation exceeded its deadline")]
    DeadlineExceeded,
}

/// `AllocationRequest` retains method identity even when two request bodies
/// encode the same selected value.
enum AllocationRequest<'a> {
    Allocate(&'a AllocateRequest),
    Exact(&'a AllocateExactRequest),
}

/// `StoredPool` retains compact inventory separately from client eligibility.
/// Its pool identity lock excludes competing reservations and definition changes.
#[derive(sqlx::FromRow)]
struct StoredPool {
    authority_id: String,
    pool_id: String,
    value_domain: i32,
    inventory: Vec<Vec<u8>>,
}

/// `DatabaseAttempt` discards interrupted sessions instead of returning them
/// through SQLx's ordinary rollback/ping path, which can stall on broken I/O.
struct DatabaseAttempt {
    connection: PoolConnection<Postgres>,
    acknowledged: bool,
}

impl DatabaseAttempt {
    /// `acquire` makes connection cleanup cover BEGIN as well as the transaction.
    async fn acquire(database: &PgPool) -> Result<Self, sqlx::Error> {
        Ok(Self {
            connection: database.acquire().await?,
            acknowledged: false,
        })
    }
}

impl Drop for DatabaseAttempt {
    fn drop(&mut self) {
        if self.acknowledged {
            // SQLx's ordinary return task can wait indefinitely for its ping.
            // The runtime owns this bounded task after the attempt is dropped;
            // cancelling its future releases both the permit and socket.
            let returning = self.connection.return_to_pool();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    if tokio::time::timeout(DATABASE_TIMEOUT, returning)
                        .await
                        .is_err()
                    {
                        tracing::warn!(
                            timeout_seconds = DATABASE_TIMEOUT.as_secs(),
                            "PostgreSQL resource-pool connection return timed out"
                        );
                    }
                });
            }
        } else {
            // SQLx bounds this close attempt and then releases the pool permit.
            self.connection.close_on_drop();
        }
    }
}

/// `validate_encoding` preserves opaque Unicode identifiers without lossy storage.
async fn validate_encoding(connection: &mut PgConnection) -> Result<(), PostgresResourcePoolError> {
    let encoding: String = sqlx::query_scalar("SHOW server_encoding")
        .fetch_one(connection)
        .await?;
    if encoding != "UTF8" {
        return Err(PostgresResourcePoolError::InvalidRecord(
            "provider database requires UTF8 server encoding",
        ));
    }
    Ok(())
}

/// `StoredDefinition` keeps indexed identity alongside the saved wire request.
#[derive(sqlx::FromRow)]
struct StoredDefinition {
    pool_key: Vec<u8>,
    revision_key: Vec<u8>,
    request: Vec<u8>,
}

impl PostgresResourcePool {
    /// `connect` creates a provider pool capped at ten concurrent connections.
    /// This bounds the store's database footprint while allowing independent pools
    /// to progress. Connections require UTF8 server encoding and cap statements
    /// at the database-attempt budget, preserving a shorter operator setting.
    /// Idle transactions have the same cap, so a lost client cannot leave its
    /// locks held until PostgreSQL detects the broken connection.
    /// The caller configures the same schema and `search_path` used by migration.
    /// This method does not migrate the database or change durability settings.
    pub async fn connect(options: PgConnectOptions) -> Result<Self, PostgresResourcePoolError> {
        let database = database_operation(|_| async {
            // SQLx retries after_connect errors. Check the initial connection
            // directly so a configuration error reaches the caller unchanged.
            let mut initial = PgConnection::connect_with(&options).await?;
            validate_encoding(&mut initial).await?;
            initial.close().await?;
            Ok(PgPoolOptions::new()
                .max_connections(10)
                .acquire_timeout(DATABASE_TIMEOUT)
                .after_connect(|connection, _| {
                    Box::pin(async move {
                        validate_encoding(connection)
                            .await
                            .map_err(|error| match error {
                                PostgresResourcePoolError::Database(error) => error,
                                error => sqlx::Error::Configuration(error.into()),
                            })?;
                        cap_timeout(connection, "statement_timeout", DATABASE_TIMEOUT).await?;
                        cap_timeout(
                            connection,
                            "idle_in_transaction_session_timeout",
                            DATABASE_TIMEOUT,
                        )
                        .await?;
                        Ok(())
                    })
                })
                .connect_with(options)
                .await?)
        })
        .await?;
        Ok(Self { database })
    }

    /// `close` stops new work on every clone and waits for checked-out connections
    /// to return. Administrative callers use it before retiring a test or provider
    /// database; runtime ownership follows the provider's clones.
    /// Callers cancel outstanding operations before awaiting this shutdown. A
    /// five-second timeout leaves acquisition closed; retry shutdown or drop all
    /// clones to release any remaining idle connections.
    pub async fn close(&self) -> Result<(), PostgresResourcePoolError> {
        database_operation(|_| async {
            self.database.close().await;
            Ok(())
        })
        .await
    }

    /// `create_pool` installs one immutable provider inventory.
    ///
    /// Entries use the existing value, range, address-prefix, and delegated-prefix
    /// formats. They stay compact in storage and can overlap. Empty inventory is
    /// valid. Repeating identical input succeeds; changing an existing pool returns
    /// `AlreadyExists`. Client definitions do not add or alter this inventory.
    pub async fn create_pool(
        &self,
        authority_id: &str,
        pool_id: &str,
        domain: ValueDomain,
        inventory: &[Entries],
    ) -> Result<(), PostgresResourcePoolError> {
        validate_identifier(authority_id, "authority_id")?;
        validate_identifier(pool_id, "pool_id")?;
        if domain == ValueDomain::Unspecified {
            return Err(Status::invalid_argument("value domain is required").into());
        }
        let inventory = inventory
            .iter()
            .map(|entry| {
                // Inventory has no assignment partition. The wire wrapper gives
                // these stored entries the shared validation and encoding.
                let entry = Eligibility {
                    assignment_mode: AssignmentMode::Automatic as i32,
                    entries: Some(entry.clone()),
                };
                entry.validate(domain)?;
                Ok(entry.encode_to_vec())
            })
            .collect::<Result<Vec<_>, Status>>()?;
        database_operation(|deadline| async move {
            let key = identity_key(&["pool", authority_id, pool_id]);
            let mut attempt = DatabaseAttempt::acquire(&self.database).await?;
            let mut txn = attempt
                .connection
                .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
                .await?;
            lock_identity(&mut txn, &key).await?;
            let saved = sqlx::query_as::<_, StoredPool>(
                "SELECT authority_id, pool_id, value_domain, inventory
                 FROM provider_pool WHERE pool_key = $1 FOR UPDATE",
            )
            .bind(&key)
            .fetch_optional(&mut *txn)
            .await?;
            if let Some(saved) = saved {
                saved.validated_inventory(deadline)?;
                if saved.authority_id != authority_id
                    || saved.pool_id != pool_id
                    || saved.value_domain != domain as i32
                    || saved.inventory != inventory
                {
                    return Err(Status::already_exists("provider pool has different inputs").into());
                }
            } else {
                check_deadline(deadline)?;
                sqlx::query(
                    "INSERT INTO provider_pool
                     (pool_key, authority_id, pool_id, value_domain, inventory)
                     VALUES ($1, $2, $3, $4, $5)",
                )
                .bind(key)
                .bind(authority_id)
                .bind(pool_id)
                .bind(domain as i32)
                .bind(inventory)
                .execute(&mut *txn)
                .await?;
            }
            check_deadline(deadline)?;
            txn.commit().await?;
            attempt.acknowledged = true;
            Ok(())
        })
        .await
    }

    /// `define` acknowledges an immutable eligibility revision for a binding.
    /// It preserves exact replay and ordered additive growth from the provider
    /// protocol. The definition grants access to inventory without promising
    /// that any eligible value is available.
    async fn define(&self, request: &DefineRequest) -> Result<(), PostgresResourcePoolError> {
        let pool = request
            .pool
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("pool is required"))?;
        pool.validate()?;
        validate_identifier(&request.eligibility_revision, "eligibility_revision")?;
        if let Some(previous) = &request.previous_revision {
            validate_identifier(previous, "previous_revision")?;
        }
        let encoded_request = request.encode_to_vec();
        database_operation(|deadline| async move {
            let binding_key = identity_key(&["binding", &pool.authority_id, &pool.binding_id]);
            let revision_key = identity_key(&[&request.eligibility_revision]);
            let mut attempt = DatabaseAttempt::acquire(&self.database).await?;
            let mut txn = attempt
                .connection
                .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
                .await?;
            lock_identity(&mut txn, &binding_key).await?;
            if let Some(saved) =
                load_definition(&mut txn, &binding_key, &revision_key, deadline).await?
            {
                if saved != *request {
                    return Err(Status::already_exists(
                        "eligibility revision has different inputs",
                    )
                    .into());
                }
                check_deadline(deadline)?;
                txn.commit().await?;
                attempt.acknowledged = true;
                return Ok(());
            }
            let (pool_key, stored_pool) = load_pool(&mut txn, pool).await?;
            let domain = stored_pool.domain()?;
            stored_pool.validated_inventory(deadline)?;
            if request.value_domain != domain as i32 {
                return Err(Status::invalid_argument(
                    "definition value domain does not match the pool",
                )
                .into());
            }
            if request.eligibility.is_empty() {
                return Err(Status::invalid_argument(
                    "definition requires at least one eligibility entry",
                )
                .into());
            }
            for entry in &request.eligibility {
                check_deadline(deadline)?;
                entry.validate(domain)?;
            }
            let previous = sqlx::query_as::<_, StoredDefinition>(
                "SELECT pool_key, revision_key, request FROM provider_definition
                 WHERE binding_key = $1 ORDER BY sequence DESC LIMIT 1",
            )
            .bind(&binding_key)
            .fetch_optional(&mut *txn)
            .await?
            .map(|row| row.decode(&binding_key, deadline))
            .transpose()?;
            if request.previous_revision.as_deref()
                != previous
                    .as_ref()
                    .map(|prior| prior.eligibility_revision.as_str())
            {
                return Err(Status::failed_precondition(
                    "previous revision does not match the latest definition",
                )
                .into());
            }
            if let Some(previous) = previous {
                if previous.pool == request.pool && previous.value_domain != domain as i32 {
                    return Err(PostgresResourcePoolError::InvalidRecord(
                        "previous definition value domain differs from its pool",
                    ));
                }
                if previous.pool != request.pool {
                    return Err(Status::failed_precondition(
                        "growth must preserve the pool binding",
                    )
                    .into());
                }
                if !request.eligibility.starts_with(&previous.eligibility) {
                    return Err(Status::failed_precondition(
                        "growth must preserve earlier eligibility entries",
                    )
                    .into());
                }
            }
            check_deadline(deadline)?;
            sqlx::query(
                "INSERT INTO provider_definition (binding_key, revision_key, pool_key, request)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(binding_key)
            .bind(revision_key)
            .bind(pool_key)
            .bind(&encoded_request)
            .execute(&mut *txn)
            .await?;
            check_deadline(deadline)?;
            txn.commit().await?;
            attempt.acknowledged = true;
            Ok(())
        })
        .await
    }

    /// `allocate` commits an automatic or requested-manual assignment.
    /// It preserves partition-exhaustion precedence and saves definite failures
    /// after valid operation identity names a served pool. Invalid identity and
    /// unserved pools do not create request history. Stored failures retain their
    /// original code and message even after inventory or definitions change.
    /// Reusing the identity with different inputs returns `AlreadyExists`.
    /// Database errors or deadlines can hide a successful commit; retry identical
    /// inputs under the same request ID to recover its outcome.
    async fn allocate(
        &self,
        request: &AllocateRequest,
    ) -> Result<Allocation, PostgresResourcePoolError> {
        self.allocate_request(AllocationRequest::Allocate(request))
            .await
    }

    /// `allocate_exact` reserves the requested value from either assignment mode.
    /// Unavailable or ineligible values return `FailedPrecondition`; successful
    /// replay returns the complete original assignment without reserving again.
    /// Admission, saved failures, and ambiguous retry follow [`Self::allocate`].
    async fn allocate_exact(
        &self,
        request: &AllocateExactRequest,
    ) -> Result<Allocation, PostgresResourcePoolError> {
        self.allocate_request(AllocationRequest::Exact(request))
            .await
    }

    /// `allocate_request` locks the operation before its pool so duplicate callers
    /// observe the committed result, including requests that name different pools.
    /// The reservation and saved response share one commit; a database error never
    /// becomes a persisted semantic rejection.
    async fn allocate_request(
        &self,
        request: AllocationRequest<'_>,
    ) -> Result<Allocation, PostgresResourcePoolError> {
        let operation = request.operation()?;
        let pool = operation
            .pool
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("operation pool is required"))?;
        pool.validate()?;
        validate_identifier(&operation.request_id, "request_id")?;
        let encoded_request = request.encode();
        let request = &request;
        database_operation(|deadline| async move {
            let request_key = identity_key(&["operation", &pool.authority_id, &operation.request_id]);
            let mut attempt = DatabaseAttempt::acquire(&self.database).await?;
            let mut txn = attempt.connection
                .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
                .await?;
            lock_identity(&mut txn, &request_key).await?;
            if let Some(result) = lifecycle::replay_allocation(
                &mut txn, &request_key, request, &encoded_request, deadline,
            ).await? {
                check_deadline(deadline)?;
                txn.commit().await?;
                attempt.acknowledged = true;
                return result.map_err(Into::into);
            }

            let (pool_key, stored_pool) = load_pool(&mut txn, pool).await?;
            let result = Self::select_allocation(&mut txn, request, &pool_key, &stored_pool, deadline).await?;
            let state = match &result {
                Ok(allocation) => State::Allocated(allocation.clone()),
                Err(status) => State::Failed(Failure {
                    code: match status.code() {
                        Code::InvalidArgument => FailureCode::InvalidArgument as i32,
                        Code::ResourceExhausted => FailureCode::ResourceExhausted as i32,
                        Code::FailedPrecondition => FailureCode::FailedPrecondition as i32,
                        _ => return Err(PostgresResourcePoolError::InvalidRecord("unexpected allocation failure code")),
                    },
                    message: status.message().to_string(),
                }),
            };
            let encoded_result = OperationStatus { state: Some(state) }.encode_to_vec();
            check_deadline(deadline)?;
            sqlx::query(
                "INSERT INTO provider_operation (request_key, method, request, result, allocation_id)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(&request_key)
            .bind(request.method())
            .bind(&encoded_request)
            .bind(encoded_result)
            .bind(result.as_ref().ok().map(|allocation| &allocation.allocation_id))
            .execute(&mut *txn)
            .await?;
            if let Ok(allocation) = &result {
                let value = allocation.value.as_ref().ok_or(PostgresResourcePoolError::InvalidRecord("new allocation has no value"))?;
                check_deadline(deadline)?;
                sqlx::query(
                    "INSERT INTO provider_reservation (pool_key, value, request_key)
                     VALUES ($1, $2, $3)",
                )
                    .bind(pool_key)
                    .bind(value.encode_to_vec())
                    .bind(request_key)
                    .execute(&mut *txn)
                    .await?;
            }
            check_deadline(deadline)?;
            txn.commit().await?;
            attempt.acknowledged = true;
            result.map_err(Into::into)
        })
        .await
    }

    /// `select_allocation` keeps SQL failures outside the definite protocol result.
    /// Only the latter can be committed as a replayable failed operation.
    async fn select_allocation(
        txn: &mut PgConnection,
        request: &AllocationRequest<'_>,
        pool_key: &[u8],
        pool: &StoredPool,
        deadline: Instant,
    ) -> Result<Result<Allocation, Status>, PostgresResourcePoolError> {
        // Corrupt storage must not become a durable rejection of a new request,
        // even when its eligibility revision has not been defined yet.
        let inventory = pool.validated_inventory(deadline)?;
        let operation = request.operation()?;
        let Some(owner) = &operation.owner else {
            return Ok(Err(Status::invalid_argument("owner is required")));
        };
        if let Err(error) = owner.validate() {
            return Ok(Err(error));
        }
        if let Err(error) =
            validate_identifier(&operation.eligibility_revision, "eligibility_revision")
        {
            return Ok(Err(error));
        }
        // The identity was validated before taking a lock; this borrow only
        // obtains the fields needed to look up its immutable definition.
        let binding = operation
            .pool
            .as_ref()
            .ok_or(PostgresResourcePoolError::InvalidRecord(
                "validated operation has no pool",
            ))?;
        let binding_key = identity_key(&["binding", &binding.authority_id, &binding.binding_id]);
        let revision_key = identity_key(&[&operation.eligibility_revision]);
        let definition = load_definition(txn, &binding_key, &revision_key, deadline).await?;
        let Some(definition) = definition.filter(|definition| {
            definition.pool == operation.pool
                && definition.eligibility_revision == operation.eligibility_revision
        }) else {
            return Ok(Err(Status::failed_precondition(
                "eligibility revision is not defined",
            )));
        };
        let domain = pool.domain()?;
        if definition.value_domain != domain as i32 {
            return Err(PostgresResourcePoolError::InvalidRecord(
                "definition value domain differs from its pool",
            ));
        }
        let selection = match request.selection() {
            Ok(selection) => selection,
            Err(status) => return Ok(Err(status)),
        };
        if let selection::Selection::Requested(value) | selection::Selection::Exact(value) =
            selection
            && let Err(error) = value.validate(domain)
        {
            return Ok(Err(error));
        }
        let allocation = |value, assignment_mode: AssignmentMode| Allocation {
            operation: Some(operation.clone()),
            allocation_id: Uuid::new_v4().to_string(),
            value: Some(value),
            assignment_mode: assignment_mode as i32,
            route_target_policy: None,
        };
        if let selection::Selection::Requested(value) = selection {
            match selection::select(
                domain,
                &inventory,
                &definition.eligibility,
                &[],
                selection::Selection::Exact(value),
                deadline,
            ) {
                Ok((value, AssignmentMode::Manual)) => {
                    let reserved: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM provider_reservation
                         WHERE pool_key = $1 AND value = $2)",
                    )
                    .bind(pool_key)
                    .bind(value.encode_to_vec())
                    .fetch_one(&mut *txn)
                    .await?;
                    // A free eligible target proves its partition has capacity.
                    // Rejected targets still need the full exhaustion check.
                    if !reserved {
                        return Ok(Ok(allocation(value, AssignmentMode::Manual)));
                    }
                }
                Err(selection::SelectionError::DeadlineExceeded) => {
                    return Err(PostgresResourcePoolError::DeadlineExceeded);
                }
                Ok(_) | Err(selection::SelectionError::Request(_)) => {}
            }
        }
        let reserved: Vec<Vec<u8>> = if let selection::Selection::Exact(value) = selection {
            // Exact selection only needs occupancy of its one target. The pool
            // lock protects that decision until the reservation is committed.
            sqlx::query_scalar(
                "SELECT value FROM provider_reservation WHERE pool_key = $1 AND value = $2",
            )
            .bind(pool_key)
            .bind(value.encode_to_vec())
            .fetch_optional(&mut *txn)
            .await?
            .into_iter()
            .collect()
        } else {
            sqlx::query_scalar("SELECT value FROM provider_reservation WHERE pool_key = $1")
                .bind(pool_key)
                .fetch_all(&mut *txn)
                .await?
        };
        let reserved = reserved
            .iter()
            .map(|bytes| {
                check_deadline(deadline)?;
                let value = Value::decode(bytes.as_slice())?;
                value.validate(domain).map_err(|_| {
                    PostgresResourcePoolError::InvalidRecord("invalid reserved value")
                })?;
                Ok(value)
            })
            .collect::<Result<Vec<_>, PostgresResourcePoolError>>()?;
        let selected = match selection::select(
            domain,
            &inventory,
            &definition.eligibility,
            &reserved,
            selection,
            deadline,
        ) {
            Ok(selected) => Ok(selected),
            Err(selection::SelectionError::Request(status)) => Err(status),
            Err(selection::SelectionError::DeadlineExceeded) => {
                return Err(PostgresResourcePoolError::DeadlineExceeded);
            }
        };
        Ok(selected.map(|(value, assignment_mode)| allocation(value, assignment_mode)))
    }
}

impl StoredPool {
    /// `domain` rejects stored values outside the supported wire enum.
    fn domain(&self) -> Result<ValueDomain, PostgresResourcePoolError> {
        stored_domain(self.value_domain)
    }

    /// `validated_inventory` keeps storage corruption outside caller rejections.
    fn validated_inventory(
        &self,
        deadline: Instant,
    ) -> Result<Vec<Eligibility>, PostgresResourcePoolError> {
        check_deadline(deadline)?;
        validate_identifier(&self.authority_id, "authority_id")
            .map_err(|_| PostgresResourcePoolError::InvalidRecord("invalid stored authority"))?;
        validate_identifier(&self.pool_id, "pool_id").map_err(|_| {
            PostgresResourcePoolError::InvalidRecord("invalid stored pool identity")
        })?;
        let domain = self.domain()?;
        self.inventory
            .iter()
            .map(|bytes| {
                check_deadline(deadline)?;
                let entry = Eligibility::decode(bytes.as_slice())?;
                entry.validate(domain).map_err(|_| {
                    PostgresResourcePoolError::InvalidRecord("invalid provider inventory")
                })?;
                Ok(entry)
            })
            .collect()
    }
}

impl StoredDefinition {
    /// `decode` verifies the complete stored definition and its indexed identity
    /// before its eligibility can affect a new request's permanent result.
    fn decode(
        self,
        binding_key: &[u8],
        deadline: Instant,
    ) -> Result<DefineRequest, PostgresResourcePoolError> {
        check_deadline(deadline)?;
        let request = DefineRequest::decode(self.request.as_slice())?;
        let pool = request
            .pool
            .as_ref()
            .ok_or(PostgresResourcePoolError::InvalidRecord(
                "definition has no pool",
            ))?;
        pool.validate()
            .map_err(|_| PostgresResourcePoolError::InvalidRecord("invalid definition pool"))?;
        validate_identifier(&request.eligibility_revision, "eligibility_revision")
            .map_err(|_| PostgresResourcePoolError::InvalidRecord("invalid definition revision"))?;
        if let Some(previous) = &request.previous_revision {
            validate_identifier(previous, "previous_revision").map_err(|_| {
                PostgresResourcePoolError::InvalidRecord("invalid previous revision")
            })?;
        }
        if identity_key(&["binding", &pool.authority_id, &pool.binding_id]) != binding_key
            || identity_key(&[&request.eligibility_revision]) != self.revision_key
            || identity_key(&["pool", &pool.authority_id, &pool.pool_id]) != self.pool_key
        {
            return Err(PostgresResourcePoolError::InvalidRecord(
                "definition identity differs from its storage key",
            ));
        }
        let domain = stored_domain(request.value_domain)?;
        if request.eligibility.is_empty() {
            return Err(PostgresResourcePoolError::InvalidRecord(
                "definition has no eligibility",
            ));
        }
        for entry in &request.eligibility {
            check_deadline(deadline)?;
            entry.validate(domain).map_err(|_| {
                PostgresResourcePoolError::InvalidRecord("invalid definition eligibility")
            })?;
        }
        check_deadline(deadline)?;
        Ok(request)
    }
}

/// `stored_domain` rejects unknown domains rather than producing a client error.
fn stored_domain(value: i32) -> Result<ValueDomain, PostgresResourcePoolError> {
    match ValueDomain::try_from(value) {
        Ok(domain @ (ValueDomain::Integer | ValueDomain::IpAddress | ValueDomain::Ipv6Prefix)) => {
            Ok(domain)
        }
        _ => Err(PostgresResourcePoolError::InvalidRecord(
            "unknown stored value domain",
        )),
    }
}

impl AllocationRequest<'_> {
    /// `operation` extracts the common identity without validating the request body.
    fn operation(&self) -> Result<&AllocationOperation, Status> {
        match self {
            Self::Allocate(request) => request.operation.as_ref(),
            Self::Exact(request) => request.operation.as_ref(),
        }
        .ok_or_else(|| Status::invalid_argument("operation is required"))
    }

    /// `selection` retains the method's value requirement before storage work.
    fn selection(&self) -> Result<selection::Selection<'_>, Status> {
        match self {
            Self::Allocate(request) => Ok(match request.requested_value.as_ref() {
                Some(value) => selection::Selection::Requested(value),
                None => selection::Selection::Automatic,
            }),
            Self::Exact(request) => request
                .value
                .as_ref()
                .map(selection::Selection::Exact)
                .ok_or_else(|| Status::invalid_argument("exact allocation value is required")),
        }
    }

    /// `method` separates equal-looking request bodies from different RPCs.
    fn method(&self) -> &'static str {
        match self {
            Self::Allocate(_) => "allocate",
            Self::Exact(_) => "exact",
        }
    }

    /// `encode` preserves every known request field for exact replay checks.
    fn encode(&self) -> Vec<u8> {
        match self {
            Self::Allocate(request) => request.encode_to_vec(),
            Self::Exact(request) => request.encode_to_vec(),
        }
    }
}

/// `identity_key` hashes length-delimited strings into bounded database keys.
/// Stored identities are checked in full before a hash match can be reused.
fn identity_key(parts: &[&str]) -> Vec<u8> {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().to_vec()
}

/// `lock_identity` takes a transaction-scoped lock before an identity has a row.
/// The database-wide advisory keyspace can serialize unrelated colliding keys;
/// complete stored inputs still prevent one request from replaying another's result.
async fn lock_identity(connection: &mut PgConnection, key: &[u8]) -> Result<(), sqlx::Error> {
    let lock_key: [u8; 8] = key
        .get(..8)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| sqlx::Error::InvalidArgument("provider identity key is too short".into()))?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(i64::from_be_bytes(lock_key))
        .execute(connection)
        .await?;
    Ok(())
}

/// `load_pool` holds the pool identity lock through reservation commit. A second
/// operation cannot select the same free value from a stale reservation snapshot.
/// The caller must keep `connection` in a transaction until the operation commits.
async fn load_pool(
    connection: &mut PgConnection,
    pool: &PoolBinding,
) -> Result<(Vec<u8>, StoredPool), PostgresResourcePoolError> {
    let key = identity_key(&["pool", &pool.authority_id, &pool.pool_id]);
    lock_identity(connection, &key).await?;
    let saved = sqlx::query_as::<_, StoredPool>(
        "SELECT authority_id, pool_id, value_domain, inventory
         FROM provider_pool WHERE pool_key = $1",
    )
    .bind(&key)
    .fetch_optional(connection)
    .await?;
    match saved {
        Some(saved) if saved.authority_id == pool.authority_id && saved.pool_id == pool.pool_id => {
            saved.domain()?;
            Ok((key, saved))
        }
        Some(_) => Err(PostgresResourcePoolError::InvalidRecord(
            "pool identity differs from its storage key",
        )),
        None => Err(Status::not_found("authority or provider pool does not match").into()),
    }
}

/// `load_definition` decodes a revision without changing its saved eligibility.
async fn load_definition(
    connection: &mut PgConnection,
    binding_key: &[u8],
    revision_key: &[u8],
    deadline: Instant,
) -> Result<Option<DefineRequest>, PostgresResourcePoolError> {
    sqlx::query_as::<_, StoredDefinition>(
        "SELECT pool_key, revision_key, request FROM provider_definition
         WHERE binding_key = $1 AND revision_key = $2",
    )
    .bind(binding_key)
    .bind(revision_key)
    .fetch_optional(connection)
    .await?
    .map(|row| row.decode(binding_key, deadline))
    .transpose()
}

/// `decode_result` restores the original semantic response after reconnecting.
fn decode_result(
    bytes: &[u8],
    request: &AllocationRequest<'_>,
) -> Result<Result<Allocation, Status>, PostgresResourcePoolError> {
    match OperationStatus::decode(bytes)?.state {
        Some(State::Allocated(allocation)) => {
            validate_saved_allocation(&allocation, request)?;
            Ok(Ok(allocation))
        }
        Some(State::Failed(failure)) => {
            let code = match FailureCode::try_from(failure.code) {
                Ok(FailureCode::InvalidArgument) => Code::InvalidArgument,
                Ok(FailureCode::ResourceExhausted) => Code::ResourceExhausted,
                Ok(FailureCode::FailedPrecondition) => Code::FailedPrecondition,
                _ => {
                    return Err(PostgresResourcePoolError::InvalidRecord(
                        "unknown failure code",
                    ));
                }
            };
            Ok(Err(Status::new(code, failure.message)))
        }
        Some(State::Cancelled(_) | State::Released(_)) => Ok(Err(Status::failed_precondition(
            "allocation operation is terminal",
        ))),
        _ => Err(PostgresResourcePoolError::InvalidRecord(
            "unsupported allocation state",
        )),
    }
}

/// `validate_saved_allocation` rejects malformed successes without checking fresh
/// availability: a replay must retain the original assignment and selection mode.
fn validate_saved_allocation(
    allocation: &Allocation,
    request: &AllocationRequest<'_>,
) -> Result<(), PostgresResourcePoolError> {
    let operation = request
        .operation()
        .map_err(|_| PostgresResourcePoolError::InvalidRecord("saved request has no operation"))?;
    if allocation.operation.as_ref() != Some(operation) {
        return Err(PostgresResourcePoolError::InvalidRecord(
            "saved assignment has a different operation",
        ));
    }
    let owner = operation
        .owner
        .as_ref()
        .ok_or(PostgresResourcePoolError::InvalidRecord(
            "saved assignment has no owner",
        ))?;
    owner.validate().map_err(|_| {
        PostgresResourcePoolError::InvalidRecord("saved assignment has an invalid owner")
    })?;
    validate_identifier(&operation.eligibility_revision, "eligibility_revision").map_err(|_| {
        PostgresResourcePoolError::InvalidRecord("saved assignment has an invalid revision")
    })?;
    validate_identifier(&allocation.allocation_id, "allocation_id").map_err(|_| {
        PostgresResourcePoolError::InvalidRecord("saved assignment has an invalid handle")
    })?;
    let value = allocation
        .value
        .as_ref()
        .ok_or(PostgresResourcePoolError::InvalidRecord(
            "saved assignment has no value",
        ))?;
    let domain = match value.kind.as_ref() {
        Some(carbide_resource_pool_api::v1::value::Kind::Integer(_)) => ValueDomain::Integer,
        Some(
            carbide_resource_pool_api::v1::value::Kind::Ipv4(_)
            | carbide_resource_pool_api::v1::value::Kind::Ipv6(_),
        ) => ValueDomain::IpAddress,
        Some(carbide_resource_pool_api::v1::value::Kind::Ipv6Prefix(_)) => ValueDomain::Ipv6Prefix,
        None => {
            return Err(PostgresResourcePoolError::InvalidRecord(
                "saved assignment has no value kind",
            ));
        }
    };
    value.validate(domain).map_err(|_| {
        PostgresResourcePoolError::InvalidRecord("saved assignment has an invalid value")
    })?;
    let mode = AssignmentMode::try_from(allocation.assignment_mode).map_err(|_| {
        PostgresResourcePoolError::InvalidRecord("saved assignment has an invalid mode")
    })?;
    let selection = request.selection().map_err(|_| {
        PostgresResourcePoolError::InvalidRecord("saved exact request has no value")
    })?;
    let compatible = match selection {
        selection::Selection::Automatic => mode == AssignmentMode::Automatic,
        selection::Selection::Requested(requested) => {
            mode == AssignmentMode::Manual && requested == value
        }
        selection::Selection::Exact(requested) => {
            matches!(mode, AssignmentMode::Automatic | AssignmentMode::Manual) && requested == value
        }
    };
    if !compatible || allocation.route_target_policy.is_some() {
        return Err(PostgresResourcePoolError::InvalidRecord(
            "saved assignment does not match its selection contract",
        ));
    }
    Ok(())
}

/// `cap_timeout` applies a session wait limit without replacing a shorter operator limit.
async fn cap_timeout(
    connection: &mut PgConnection,
    setting: &str,
    limit: Duration,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT set_config($1,
         LEAST(NULLIF((EXTRACT(EPOCH FROM current_setting($1)::interval)
         * 1000)::bigint, 0), $2)::text, false)",
    )
    .bind(setting)
    .bind(limit.as_millis() as i64)
    .execute(connection)
    .await?;
    Ok(())
}

/// `check_deadline` stops synchronous work before it can issue another write or commit.
fn check_deadline(deadline: Instant) -> Result<(), PostgresResourcePoolError> {
    if Instant::now() >= deadline {
        Err(PostgresResourcePoolError::DeadlineExceeded)
    } else {
        Ok(())
    }
}

/// `database_operation` shares a cooperative deadline across SQL and synchronous work.
async fn database_operation<T, F>(
    operation: impl FnOnce(Instant) -> F,
) -> Result<T, PostgresResourcePoolError>
where
    F: Future<Output = Result<T, PostgresResourcePoolError>>,
{
    let deadline = Instant::now() + DATABASE_TIMEOUT;
    let result = tokio::time::timeout_at(deadline, operation(deadline))
        .await
        .map_err(|_| PostgresResourcePoolError::DeadlineExceeded)?;
    check_deadline(deadline)?;
    result
}
