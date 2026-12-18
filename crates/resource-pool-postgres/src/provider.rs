// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Adapt independent PostgreSQL storage to the shared provider service.

use std::sync::Arc;

use carbide_resource_pool_api::v1::resource_pool_server::ResourcePool;
use carbide_resource_pool_api::v1::{
    AllocateExactRequest, AllocateExactResponse, AllocateRequest, AllocateResponse, CancelRequest,
    CancelResponse, DefineRequest, DefineResponse, DescribeRequest, DescribeResponse,
    LookupRequest, LookupResponse, PoolBinding, RecoverRequest, RecoverResponse, ReleaseRequest,
    ReleaseResponse, StatsRequest, StatsResponse,
};
use carbide_resource_pool_api::validate_identifier;
use tonic::{Code, Request, Response, Status};

use super::{
    DatabaseAttempt, PostgresResourcePool, PostgresResourcePoolError, check_deadline,
    database_operation, identity_key, stored_domain,
};

/// `PostgresProvider` serves one authority through the existing provider API.
/// `Describe` resolves pool IDs as aliases. Inventory is installed separately
/// through [`PostgresResourcePool::create_pool`]; definitions never create it.
/// Reservations are the complete provider resource, so cleanup completes in its
/// database transaction. Statistics and route-target policy are not supplied.
#[derive(Clone)]
pub struct PostgresProvider {
    store: PostgresResourcePool,
    authority_id: String,
}

impl PostgresProvider {
    /// `new` binds an initialized store to one nonempty, NUL-free authority ID.
    /// It does not connect, migrate, or create inventory. Every clone shares the
    /// store's connections, and closing the store stops work on every clone.
    pub fn new(store: PostgresResourcePool, authority_id: String) -> Result<Self, Status> {
        validate_identifier(&authority_id, "authority_id")?;
        Ok(Self {
            store,
            authority_id,
        })
    }

    fn check_pool(&self, pool: Option<&PoolBinding>) -> Result<(), Status> {
        let pool = pool.ok_or_else(|| Status::invalid_argument("pool is required"))?;
        pool.validate()?;
        if pool.authority_id != self.authority_id {
            return Err(Status::not_found(
                "authority or provider pool does not match",
            ));
        }
        Ok(())
    }
}

#[tonic::async_trait]
impl ResourcePool for PostgresProvider {
    async fn describe(
        &self,
        request: Request<DescribeRequest>,
    ) -> Result<Response<DescribeResponse>, Status> {
        let request = request.into_inner();
        validate_identifier(&request.pool_alias, "pool_alias")?;
        let description = database_operation(|deadline| async move {
            let mut attempt = DatabaseAttempt::acquire(&self.store.database).await?;
            let domain = sqlx::query_scalar(
                "SELECT value_domain FROM provider_pool
                 WHERE pool_key = $1 AND authority_id = $2 AND pool_id = $3",
            )
            .bind(identity_key(&[
                "pool",
                &self.authority_id,
                &request.pool_alias,
            ]))
            .bind(&self.authority_id)
            .bind(&request.pool_alias)
            .fetch_optional(&mut *attempt.connection)
            .await?
            .ok_or_else(|| Status::not_found("provider pool alias does not exist"))?;
            let value_domain = stored_domain(domain)? as i32;
            check_deadline(deadline)?;
            attempt.acknowledged = true;
            Ok(DescribeResponse {
                authority_id: self.authority_id.clone(),
                pool_id: request.pool_alias.clone(),
                value_domain,
                supports_stats: false,
            })
        })
        .await
        .map_err(provider_status)?;
        Ok(Response::new(description))
    }

    async fn define(
        &self,
        request: Request<DefineRequest>,
    ) -> Result<Response<DefineResponse>, Status> {
        let request = request.into_inner();
        self.check_pool(request.pool.as_ref())?;
        self.store.define(&request).await.map_err(provider_status)?;
        Ok(Response::new(DefineResponse {}))
    }

    async fn allocate(
        &self,
        request: Request<AllocateRequest>,
    ) -> Result<Response<AllocateResponse>, Status> {
        let request = request.into_inner();
        self.check_pool(
            request
                .operation
                .as_ref()
                .and_then(|operation| operation.pool.as_ref()),
        )?;
        let allocation = self
            .store
            .allocate(&request)
            .await
            .map_err(provider_status)?;
        Ok(Response::new(AllocateResponse {
            allocation: Some(allocation),
        }))
    }

    async fn allocate_exact(
        &self,
        request: Request<AllocateExactRequest>,
    ) -> Result<Response<AllocateExactResponse>, Status> {
        let request = request.into_inner();
        self.check_pool(
            request
                .operation
                .as_ref()
                .and_then(|operation| operation.pool.as_ref()),
        )?;
        let allocation = self
            .store
            .allocate_exact(&request)
            .await
            .map_err(provider_status)?;
        Ok(Response::new(AllocateExactResponse {
            allocation: Some(allocation),
        }))
    }

    async fn recover(
        &self,
        request: Request<RecoverRequest>,
    ) -> Result<Response<RecoverResponse>, Status> {
        let identity = request
            .into_inner()
            .operation_identity
            .ok_or_else(|| Status::invalid_argument("operation_identity is required"))?;
        self.check_pool(identity.pool.as_ref())?;
        let status = self
            .store
            .recover(&identity)
            .await
            .map_err(provider_status)?;
        Ok(Response::new(RecoverResponse {
            operation_identity: Some(identity),
            operation_status: Some(status),
        }))
    }

    async fn cancel(
        &self,
        request: Request<CancelRequest>,
    ) -> Result<Response<CancelResponse>, Status> {
        let identity = request
            .into_inner()
            .operation_identity
            .ok_or_else(|| Status::invalid_argument("operation_identity is required"))?;
        self.check_pool(identity.pool.as_ref())?;
        let status = self
            .store
            .cancel(&identity)
            .await
            .map_err(provider_status)?;
        Ok(Response::new(CancelResponse {
            operation_identity: Some(identity),
            operation_status: Some(status),
        }))
    }

    async fn lookup(
        &self,
        request: Request<LookupRequest>,
    ) -> Result<Response<LookupResponse>, Status> {
        let request = request.into_inner();
        self.check_pool(request.pool.as_ref())?;
        let allocation = self.store.lookup(&request).await.map_err(provider_status)?;
        Ok(Response::new(LookupResponse {
            allocation: Some(allocation),
        }))
    }

    async fn release(
        &self,
        request: Request<ReleaseRequest>,
    ) -> Result<Response<ReleaseResponse>, Status> {
        let request = request.into_inner();
        self.check_pool(request.pool.as_ref())?;
        let applied = self
            .store
            .release(&request)
            .await
            .map_err(provider_status)?;
        Ok(Response::new(ReleaseResponse { applied }))
    }

    async fn stats(
        &self,
        _request: Request<StatsRequest>,
    ) -> Result<Response<StatsResponse>, Status> {
        Err(Status::unimplemented(
            "provider statistics are not supported",
        ))
    }
}

fn provider_status(error: PostgresResourcePoolError) -> Status {
    if let PostgresResourcePoolError::Request(status) = error {
        return status;
    }
    let (code, message) = match &error {
        PostgresResourcePoolError::DeadlineExceeded => (
            Code::DeadlineExceeded,
            "provider database operation exceeded its deadline",
        ),
        PostgresResourcePoolError::Database(
            sqlx::Error::Io(_)
            | sqlx::Error::Tls(_)
            | sqlx::Error::Protocol(_)
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed,
        ) => (Code::Unavailable, "provider database is unavailable"),
        PostgresResourcePoolError::Database(sqlx::Error::Database(database)) => {
            match database.code().as_deref() {
                Some("57014" | "55P03") => (
                    Code::DeadlineExceeded,
                    "provider database operation exceeded its deadline",
                ),
                Some(code)
                    if code.starts_with("08")
                        || matches!(
                            code,
                            "40001" | "40P01" | "53300" | "57P01" | "57P02" | "57P03"
                        ) =>
                {
                    (Code::Unavailable, "provider database is unavailable")
                }
                _ => (Code::Internal, "provider database operation failed"),
            }
        }
        _ => (Code::Internal, "provider database operation failed"),
    };
    let mut status = Status::new(code, message);
    status.set_source(Arc::new(error));
    status
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::Yields;
    use carbide_test_support::{Case, check_cases_async};
    use sqlx::PgPool;

    use super::*;

    #[sqlx::test(migrations = false)]
    async fn database_sqlstates_preserve_retry_status(database: PgPool) {
        let database = &database;
        check_cases_async(
            [
                Case {
                    scenario: "PostgreSQL cancels the statement",
                    input: (
                        "DO $$ BEGIN RAISE EXCEPTION 'provider status fixture'
                         USING ERRCODE = '57014'; END $$",
                        "57014",
                    ),
                    expect: Yields(Code::DeadlineExceeded),
                },
                Case {
                    scenario: "PostgreSQL lock wait exceeds the configured timeout",
                    input: (
                        "DO $$ BEGIN RAISE EXCEPTION 'provider status fixture'
                         USING ERRCODE = '55P03'; END $$",
                        "55P03",
                    ),
                    expect: Yields(Code::DeadlineExceeded),
                },
                Case {
                    scenario: "PostgreSQL rejects concurrent serialization",
                    input: (
                        "DO $$ BEGIN RAISE EXCEPTION 'provider status fixture'
                         USING ERRCODE = '40001'; END $$",
                        "40001",
                    ),
                    expect: Yields(Code::Unavailable),
                },
            ],
            |(statement, sqlstate)| async move {
                let error = sqlx::query(statement)
                    .execute(database)
                    .await
                    .expect_err("PostgreSQL must raise the fixture error");
                assert_eq!(
                    error
                        .as_database_error()
                        .and_then(|error| error.code())
                        .as_deref(),
                    Some(sqlstate)
                );
                Ok::<_, ()>(provider_status(error.into()).code())
            },
        )
        .await;
    }
}
