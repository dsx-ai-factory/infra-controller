// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Persist provider cleanup with the reservation it removes.

use carbide_resource_pool_api::v1::operation_status::State;
use carbide_resource_pool_api::v1::{
    AllocateExactRequest, AllocateRequest, Allocation, Empty, LookupRequest, OperationIdentity,
    OperationStatus, PoolBinding, ReleaseRequest,
};
use carbide_resource_pool_api::validate_identifier;
use prost::Message;
use sqlx::{Connection as _, PgConnection};
use tokio::time::Instant;
use tonic::Status;

use super::{
    AllocationRequest, DatabaseAttempt, PostgresResourcePool, PostgresResourcePoolError,
    check_deadline, database_operation, decode_result, identity_key, load_pool, lock_identity,
};

#[derive(sqlx::FromRow)]
struct StoredOperation {
    method: Option<String>,
    request: Vec<u8>,
    result: Vec<u8>,
    allocation_id: Option<String>,
}

impl StoredOperation {
    fn decode(
        &self,
        key: &[u8],
    ) -> Result<(OperationIdentity, OperationStatus), PostgresResourcePoolError> {
        let identity = match self.method.as_deref() {
            Some("allocate") => {
                let request = AllocateRequest::decode(self.request.as_slice())?;
                self.allocation_identity(&AllocationRequest::Allocate(&request))?
            }
            Some("exact") => {
                let request = AllocateExactRequest::decode(self.request.as_slice())?;
                self.allocation_identity(&AllocationRequest::Exact(&request))?
            }
            None => OperationIdentity::decode(self.request.as_slice())?,
            Some(_) => {
                return Err(PostgresResourcePoolError::InvalidRecord(
                    "unknown stored allocation method",
                ));
            }
        };
        let (_, stored_key) = operation_key(&identity).map_err(|_| {
            PostgresResourcePoolError::InvalidRecord("invalid stored operation identity")
        })?;
        if stored_key != key {
            return Err(PostgresResourcePoolError::InvalidRecord(
                "operation identity differs from its storage key",
            ));
        }
        let status = OperationStatus::decode(self.result.as_slice())?;
        match &status.state {
            Some(State::Allocated(allocation))
                if self.method.is_some()
                    && self.allocation_id.as_ref() == Some(&allocation.allocation_id) => {}
            Some(State::Failed(_)) if self.method.is_some() && self.allocation_id.is_none() => {}
            Some(State::Released(_)) if self.method.is_some() && self.allocation_id.is_some() => {}
            Some(State::Cancelled(_)) if self.method.is_some() || self.allocation_id.is_none() => {}
            _ => {
                return Err(PostgresResourcePoolError::InvalidRecord(
                    "operation state differs from its saved allocation",
                ));
            }
        }
        Ok((identity, status))
    }

    fn allocation_identity(
        &self,
        request: &AllocationRequest<'_>,
    ) -> Result<OperationIdentity, PostgresResourcePoolError> {
        // Semantic failures are valid saved results. Decode still checks the
        // complete assignment or failure code before it can be recovered.
        decode_result(&self.result, request)?.ok();
        let operation = request.operation().map_err(|_| {
            PostgresResourcePoolError::InvalidRecord("saved request has no operation")
        })?;
        Ok(OperationIdentity {
            pool: operation.pool.clone(),
            request_id: operation.request_id.clone(),
        })
    }
}

fn operation_key(identity: &OperationIdentity) -> Result<(&PoolBinding, Vec<u8>), Status> {
    let pool = identity
        .pool
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("pool is required"))?;
    pool.validate()?;
    validate_identifier(&identity.request_id, "request_id")?;
    Ok((
        pool,
        identity_key(&["operation", &pool.authority_id, &identity.request_id]),
    ))
}

async fn load_operation(
    connection: &mut PgConnection,
    key: &[u8],
) -> Result<Option<StoredOperation>, sqlx::Error> {
    sqlx::query_as(
        "SELECT method, request, result, allocation_id
         FROM provider_operation WHERE request_key = $1",
    )
    .bind(key)
    .fetch_optional(connection)
    .await
}

fn check_binding(saved: &OperationIdentity, requested: &OperationIdentity) -> Result<(), Status> {
    if saved != requested {
        return Err(Status::already_exists(
            "request_id belongs to a different pool binding",
        ));
    }
    Ok(())
}

/// `replay_allocation` also saves the first inputs arriving after cancellation.
/// The operation lock is held by the caller, so later replays cannot replace them.
pub(super) async fn replay_allocation(
    connection: &mut PgConnection,
    key: &[u8],
    request: &AllocationRequest<'_>,
    encoded_request: &[u8],
    deadline: Instant,
) -> Result<Option<Result<Allocation, Status>>, PostgresResourcePoolError> {
    let Some(saved) = load_operation(connection, key).await? else {
        return Ok(None);
    };
    let (identity, _) = saved.decode(key)?;
    let operation = request.operation()?;
    if identity.pool != operation.pool
        || saved
            .method
            .as_ref()
            .is_some_and(|method| method != request.method() || saved.request != encoded_request)
    {
        return Ok(Some(Err(Status::already_exists(
            "request_id has different allocation inputs",
        ))));
    }
    if saved.method.is_none() {
        check_deadline(deadline)?;
        sqlx::query(
            "UPDATE provider_operation SET method = $2, request = $3 WHERE request_key = $1",
        )
        .bind(key)
        .bind(request.method())
        .bind(encoded_request)
        .execute(connection)
        .await?;
    }
    Ok(Some(decode_result(&saved.result, request)?))
}

async fn check_pool(
    connection: &mut PgConnection,
    pool: &PoolBinding,
) -> Result<(), PostgresResourcePoolError> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM provider_pool
         WHERE pool_key = $1 AND authority_id = $2 AND pool_id = $3)",
    )
    .bind(identity_key(&["pool", &pool.authority_id, &pool.pool_id]))
    .bind(&pool.authority_id)
    .bind(&pool.pool_id)
    .fetch_one(connection)
    .await?;
    if !exists {
        return Err(Status::not_found("authority or provider pool does not match").into());
    }
    Ok(())
}

impl PostgresResourcePool {
    /// `recover` reads the original operation without starting an allocation.
    /// Unknown requests remain able to arrive later; only cancellation prevents it.
    pub(super) async fn recover(
        &self,
        identity: &OperationIdentity,
    ) -> Result<OperationStatus, PostgresResourcePoolError> {
        let (pool, key) = operation_key(identity)?;
        database_operation(|deadline| async move {
            let mut attempt = DatabaseAttempt::acquire(&self.database).await?;
            let status = match load_operation(&mut attempt.connection, &key).await? {
                Some(saved) => {
                    let (saved_identity, status) = saved.decode(&key)?;
                    check_binding(&saved_identity, identity)?;
                    status
                }
                None => OperationStatus {
                    state: Some(State::Unknown(Empty {})),
                },
            };
            check_pool(&mut attempt.connection, pool).await?;
            check_deadline(deadline)?;
            attempt.acknowledged = true;
            Ok(status)
        })
        .await
    }

    /// `cancel` prevents late allocation and removes any existing reservation.
    /// The terminal result commits with cleanup. Repeated cancellation preserves
    /// `released`, and otherwise returns `cancelled`, including for failed attempts.
    pub(super) async fn cancel(
        &self,
        identity: &OperationIdentity,
    ) -> Result<OperationStatus, PostgresResourcePoolError> {
        let (pool, key) = operation_key(identity)?;
        database_operation(|deadline| async move {
            let mut attempt = DatabaseAttempt::acquire(&self.database).await?;
            let mut txn = attempt
                .connection
                .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
                .await?;
            lock_identity(&mut txn, &key).await?;
            let saved = load_operation(&mut txn, &key).await?;
            let previous = saved.as_ref().map(|saved| saved.decode(&key)).transpose()?;
            if let Some((saved_identity, _)) = &previous {
                check_binding(saved_identity, identity)?;
            }
            load_pool(&mut txn, pool).await?;
            let status = if let Some((_, status)) = previous
                && matches!(
                    &status.state,
                    Some(State::Released(_) | State::Cancelled(_))
                ) {
                status
            } else {
                let status = OperationStatus {
                    state: Some(State::Cancelled(Empty {})),
                };
                check_deadline(deadline)?;
                if saved.is_some() {
                    sqlx::query("DELETE FROM provider_reservation WHERE request_key = $1")
                        .bind(&key)
                        .execute(&mut *txn)
                        .await?;
                    sqlx::query("UPDATE provider_operation SET result = $2 WHERE request_key = $1")
                        .bind(&key)
                        .bind(status.encode_to_vec())
                        .execute(&mut *txn)
                        .await?;
                } else {
                    // With no allocation inputs yet, `request` contains only
                    // the identity. The first late allocation fills them in.
                    sqlx::query(
                        "INSERT INTO provider_operation (request_key, request, result)
                         VALUES ($1, $2, $3)",
                    )
                    .bind(&key)
                    .bind(identity.encode_to_vec())
                    .bind(status.encode_to_vec())
                    .execute(&mut *txn)
                    .await?;
                }
                status
            };
            check_deadline(deadline)?;
            txn.commit().await?;
            attempt.acknowledged = true;
            Ok(status)
        })
        .await
    }

    /// `lookup` returns the active assignment for a handle in its original binding.
    /// Missing, cancelled, and released handles return `NotFound`.
    pub(super) async fn lookup(
        &self,
        request: &LookupRequest,
    ) -> Result<Allocation, PostgresResourcePoolError> {
        let pool = request
            .pool
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("pool is required"))?;
        pool.validate()?;
        validate_identifier(&request.allocation_id, "allocation_id")?;
        database_operation(|deadline| async move {
            let mut attempt = DatabaseAttempt::acquire(&self.database).await?;
            check_pool(&mut attempt.connection, pool).await?;
            let row: Option<(Vec<u8>,)> = sqlx::query_as(
                "SELECT request_key FROM provider_operation WHERE allocation_id = $1",
            )
            .bind(&request.allocation_id)
            .fetch_optional(&mut *attempt.connection)
            .await?;
            let allocation = if let Some((key,)) = row {
                let saved = load_operation(&mut attempt.connection, &key).await?.ok_or(
                    PostgresResourcePoolError::InvalidRecord("allocation operation disappeared"),
                )?;
                let (identity, status) = saved.decode(&key)?;
                match status.state {
                    Some(State::Allocated(allocation)) if identity.pool == request.pool => {
                        Some(allocation)
                    }
                    _ => None,
                }
            } else {
                None
            };
            check_deadline(deadline)?;
            attempt.acknowledged = true;
            allocation.ok_or_else(|| Status::not_found("allocation handle is not active").into())
        })
        .await
    }

    /// `release` frees one allocation only when its handle, pool, and owner match.
    /// Cleanup and the terminal request state commit together. An old or mismatched
    /// handle returns false and cannot free a later assignment of the same value.
    pub(super) async fn release(
        &self,
        request: &ReleaseRequest,
    ) -> Result<bool, PostgresResourcePoolError> {
        let pool = request
            .pool
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("pool is required"))?;
        pool.validate()?;
        validate_identifier(&request.allocation_id, "allocation_id")?;
        request
            .owner
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("owner is required"))?
            .validate()?;
        database_operation(|deadline| async move {
            let mut attempt = DatabaseAttempt::acquire(&self.database).await?;
            let mut txn = attempt
                .connection
                .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
                .await?;
            check_pool(&mut txn, pool).await?;
            let key: Option<Vec<u8>> = sqlx::query_scalar(
                "SELECT request_key FROM provider_operation WHERE allocation_id = $1",
            )
            .bind(&request.allocation_id)
            .fetch_optional(&mut *txn)
            .await?;
            let mut applied = false;
            if let Some(key) = key {
                // Allocation, cancellation, and release take the operation lock
                // before the pool lock. The handle never changes while we wait.
                lock_identity(&mut txn, &key).await?;
                let saved = load_operation(&mut txn, &key).await?.ok_or(
                    PostgresResourcePoolError::InvalidRecord("allocation operation disappeared"),
                )?;
                let (_, status) = saved.decode(&key)?;
                if let Some(State::Allocated(allocation)) = status.state
                    && allocation.operation.as_ref().is_some_and(|operation| {
                        operation.pool == request.pool && operation.owner == request.owner
                    })
                {
                    load_pool(&mut txn, pool).await?;
                    check_deadline(deadline)?;
                    sqlx::query("DELETE FROM provider_reservation WHERE request_key = $1")
                        .bind(&key)
                        .execute(&mut *txn)
                        .await?;
                    let status = OperationStatus {
                        state: Some(State::Released(Empty {})),
                    };
                    sqlx::query("UPDATE provider_operation SET result = $2 WHERE request_key = $1")
                        .bind(&key)
                        .bind(status.encode_to_vec())
                        .execute(&mut *txn)
                        .await?;
                    applied = true;
                }
            }
            check_deadline(deadline)?;
            txn.commit().await?;
            attempt.acknowledged = true;
            Ok(applied)
        })
        .await
    }
}
