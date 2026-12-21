// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::error::Error as _;
use std::io;
use std::time::Duration;

use carbide_resource_pool_api::testing::verify_provider;
use carbide_resource_pool_api::v1::eligibility::Entries;
use carbide_resource_pool_api::v1::operation_status::State;
use carbide_resource_pool_api::v1::resource_pool_server::ResourcePool;
use carbide_resource_pool_api::v1::{
    AllocateRequest, Allocation, AllocationOperation, AssignmentMode, CancelRequest, DefineRequest,
    DescribeRequest, Eligibility, Empty, LookupRequest, OperationIdentity, OperationStatus, Owner,
    PoolBinding, RecoverRequest, ReleaseRequest, Value, ValueDomain, ValueRange,
};
use carbide_test_support::Outcome::Yields;
use carbide_test_support::{Case, check_cases_async};
use prost::Message;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};
use sqlx::{ConnectOptions as _, PgPool};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tonic::{Code, Request};

use super::tests::wait_for_blocked_query;
use super::{PostgresProvider, PostgresResourcePool, PostgresResourcePoolError, identity_key};

/// Give each lifecycle scenario a distinct pool under the shared fixture authority.
fn binding(name: &str) -> PoolBinding {
    PoolBinding {
        authority_id: "lifecycle-provider".to_string(),
        pool_id: name.to_string(),
        binding_id: format!("binding-{name}"),
        logical_pool: name.to_string(),
    }
}

/// Reuse one owner deliberately: exclusivity must follow the request and handle.
fn request(pool: &PoolBinding, request_id: &str) -> AllocateRequest {
    AllocateRequest {
        operation: Some(AllocationOperation {
            pool: Some(pool.clone()),
            request_id: request_id.to_string(),
            owner: Some(Owner {
                owner_type: "vpc".to_string(),
                owner_id: "same-owner".to_string(),
                slot: "vni".to_string(),
                generation: 0,
            }),
            eligibility_revision: "initial".to_string(),
        }),
        requested_value: None,
    }
}

/// Recover the original immutable identity without regenerating its request ID.
fn identity(request: &AllocateRequest) -> OperationIdentity {
    let operation = request.operation.as_ref().expect("fixture operation");
    OperationIdentity {
        pool: operation.pool.clone(),
        request_id: operation.request_id.clone(),
    }
}

/// Preserve the returned handle and owner when constructing a release attempt.
fn release(allocation: &Allocation) -> ReleaseRequest {
    let operation = allocation.operation.as_ref().expect("allocated operation");
    ReleaseRequest {
        pool: operation.pool.clone(),
        allocation_id: allocation.allocation_id.clone(),
        owner: operation.owner.clone(),
    }
}

fn rejection_code(error: PostgresResourcePoolError) -> Code {
    let PostgresResourcePoolError::Request(status) = error else {
        panic!("expected request rejection, received {error}");
    };
    status.code()
}

async fn connect(database: &PgPool) -> PostgresResourcePool {
    PostgresResourcePool::connect(database.connect_options().as_ref().clone())
        .await
        .expect("connect provider storage")
}

async fn seed_single_value(database: &PgPool, pool: &PoolBinding) -> PostgresResourcePool {
    let store = connect(database).await;
    let entry = Entries::Value(1_i64.into());
    store
        .create_pool(
            &pool.authority_id,
            &pool.pool_id,
            ValueDomain::Integer,
            std::slice::from_ref(&entry),
        )
        .await
        .expect("create one inventory value");
    store
        .define(&DefineRequest {
            pool: Some(pool.clone()),
            eligibility_revision: "initial".to_string(),
            previous_revision: None,
            value_domain: ValueDomain::Integer as i32,
            eligibility: vec![Eligibility {
                assignment_mode: AssignmentMode::Automatic as i32,
                entries: Some(entry),
            }],
        })
        .await
        .expect("define automatic eligibility");
    store
}

/// Read persisted status directly so a response alone cannot prove terminal cleanup.
async fn saved_status(database: &PgPool, operation: &OperationIdentity) -> OperationStatus {
    let pool = operation.pool.as_ref().expect("fixture pool");
    let result: Vec<u8> =
        sqlx::query_scalar("SELECT result FROM provider_operation WHERE request_key = $1")
            .bind(identity_key(&[
                "operation",
                &pool.authority_id,
                &operation.request_id,
            ]))
            .fetch_one(database)
            .await
            .expect("read persisted operation status");
    OperationStatus::decode(result.as_slice()).expect("decode persisted operation status")
}

#[sqlx::test(migrations = "./migrations")]
async fn postgres_provider_satisfies_shared_contract(database: PgPool) {
    let store = connect(&database).await;
    let pool = binding("conformance");
    store
        .create_pool(
            &pool.authority_id,
            &pool.pool_id,
            ValueDomain::Integer,
            &[Entries::Range(ValueRange {
                start: Some(1_i64.into()),
                end: Some(6_i64.into()),
            })],
        )
        .await
        .expect("create conformance inventory");
    let provider = PostgresProvider::new(store.clone(), pool.authority_id.clone())
        .expect("create provider service");
    let other_provider = PostgresProvider::new(store.clone(), "other-authority".to_string())
        .expect("create service for another authority");
    let operation = identity(&request(&pool, "wrong-authority-cancel"));
    assert_eq!(
        other_provider
            .cancel(Request::new(CancelRequest {
                operation_identity: Some(operation.clone()),
            }))
            .await
            .expect_err("another authority cannot cancel this pool's operation")
            .code(),
        Code::NotFound
    );
    assert_eq!(
        store
            .recover(&operation)
            .await
            .expect("rejected cancellation leaves no saved operation")
            .state,
        Some(State::Unknown(Empty {}))
    );
    assert_eq!(
        other_provider
            .describe(Request::new(DescribeRequest {
                pool_alias: pool.pool_id.clone(),
            }))
            .await
            .expect_err("pool aliases are scoped to the provider authority")
            .code(),
        Code::NotFound
    );

    verify_provider(&provider, pool, None).await;

    store.close().await.expect("close conformance provider");
}

#[sqlx::test(migrations = "./migrations")]
async fn cancellation_and_late_request_inputs_survive_reconnect(database: PgPool) {
    let pool = binding("cancelled");
    let store = seed_single_value(&database, &pool).await;
    let original = request(&pool, "cancel-before-allocation");
    let operation = identity(&original);
    assert_eq!(
        store
            .cancel(&operation)
            .await
            .expect("cancel unseen request")
            .state,
        Some(State::Cancelled(Empty {}))
    );
    store.close().await.expect("close after cancellation");

    let store = connect(&database).await;
    assert_eq!(
        store
            .recover(&operation)
            .await
            .expect("recover cancellation")
            .state,
        Some(State::Cancelled(Empty {}))
    );
    assert_eq!(
        rejection_code(
            store
                .allocate(&original)
                .await
                .expect_err("reject late allocation")
        ),
        Code::FailedPrecondition
    );
    store.close().await.expect("close after first late request");

    // The first late request cannot allocate, but its inputs still become
    // immutable. Reconnecting must not discard those conflict checks.
    let store = connect(&database).await;
    assert_eq!(
        rejection_code(
            store
                .allocate(&original)
                .await
                .expect_err("identical late replay remains cancelled")
        ),
        Code::FailedPrecondition
    );
    let mut changed = original;
    changed
        .operation
        .as_mut()
        .expect("fixture operation")
        .owner
        .as_mut()
        .expect("fixture owner")
        .owner_id = "different-owner".to_string();
    assert_eq!(
        rejection_code(
            store
                .allocate(&changed)
                .await
                .expect_err("retain late request inputs")
        ),
        Code::AlreadyExists
    );
    assert_eq!(
        saved_status(&database, &operation).await.state,
        Some(State::Cancelled(Empty {}))
    );
    let reservations: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_reservation")
        .fetch_one(&database)
        .await
        .expect("count reservations after cancellation");
    assert_eq!(reservations, 0);
    store.close().await.expect("close cancelled provider");
}

/// A blocked release serializes reuse; its old handle cannot release the new grant.
#[sqlx::test(migrations = "./migrations")]
async fn released_handle_cannot_free_reused_value_after_reconnect(database: PgPool) {
    let pool = binding("released");
    let store = seed_single_value(&database, &pool).await;
    let original = request(&pool, "original");
    let allocation = store
        .allocate(&original)
        .await
        .expect("allocate original value");
    let old_release = release(&allocation);
    store.close().await.expect("close original allocator");
    let store = connect(&database).await;
    // Release holds the pool lock before deleting its reservation. A distinct
    // request must wait for that lock, then reuse the value after release commits.
    let mut gate = database.begin().await.expect("hold reservation deletion");
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .expect("read gate session");
    sqlx::query("LOCK TABLE provider_reservation IN SHARE MODE")
        .execute(&mut *gate)
        .await
        .expect("block reservation deletion");
    let releasing = {
        let store = store.clone();
        let old_release = old_release.clone();
        tokio::spawn(async move { store.release(&old_release).await })
    };
    let release_pid =
        wait_for_blocked_query(&database, gate_pid, "DELETE FROM provider_reservation").await;
    let replacement_request = request(&pool, "replacement");
    let allocating = {
        let store = store.clone();
        let request = replacement_request.clone();
        tokio::spawn(async move { store.allocate(&request).await })
    };
    wait_for_blocked_query(&database, release_pid, "pg_advisory_xact_lock").await;
    gate.commit().await.expect("allow release to commit");
    assert!(
        releasing
            .await
            .expect("release task")
            .expect("release original allocation")
    );
    let replacement = allocating
        .await
        .expect("replacement task")
        .expect("reuse released value");
    assert_eq!(
        saved_status(&database, &identity(&replacement_request))
            .await
            .state,
        Some(State::Allocated(replacement.clone()))
    );
    assert_eq!(replacement.value, allocation.value);
    assert_ne!(replacement.allocation_id, allocation.allocation_id);
    assert!(
        !store
            .release(&old_release)
            .await
            .expect("retry old release")
    );
    assert_eq!(
        store
            .lookup(&LookupRequest {
                pool: Some(pool.clone()),
                allocation_id: replacement.allocation_id.clone(),
            })
            .await
            .expect("replacement remains active"),
        replacement
    );
    let reserved_by: Vec<u8> = sqlx::query_scalar(
        "SELECT request_key FROM provider_reservation WHERE pool_key = $1 AND value = $2",
    )
    .bind(identity_key(&["pool", &pool.authority_id, &pool.pool_id]))
    .bind(
        replacement
            .value
            .as_ref()
            .expect("replacement value")
            .encode_to_vec(),
    )
    .fetch_one(&database)
    .await
    .expect("replacement retains its exclusive reservation");
    assert_eq!(
        reserved_by,
        identity_key(&["operation", &pool.authority_id, "replacement"])
    );
    assert_eq!(
        store
            .recover(&identity(&original))
            .await
            .expect("recover release")
            .state,
        Some(State::Released(Empty {}))
    );
    assert_eq!(
        rejection_code(
            store
                .allocate(&original)
                .await
                .expect_err("released request stays terminal")
        ),
        Code::FailedPrecondition
    );
    store.close().await.expect("close released provider");
}

#[sqlx::test(migrations = "./migrations")]
async fn terminal_update_failure_rolls_back_reservation_cleanup(database: PgPool) {
    #[derive(Clone, Copy, Debug)]
    enum Cleanup {
        Cancel,
        Release,
    }

    sqlx::query(
        "CREATE FUNCTION reject_terminal_update() RETURNS trigger
         LANGUAGE plpgsql AS $$
         BEGIN
             RAISE EXCEPTION 'injected terminal update failure';
         END;
         $$",
    )
    .execute(&database)
    .await
    .expect("install terminal update fault");
    let database = &database;
    check_cases_async(
        [
            Case {
                scenario: "cancellation",
                input: ("cancel-update-failure", Cleanup::Cancel),
                expect: Yields(State::Cancelled(Empty {})),
            },
            Case {
                scenario: "release",
                input: ("release-update-failure", Cleanup::Release),
                expect: Yields(State::Released(Empty {})),
            },
        ],
        |(name, cleanup)| async move {
            let pool = binding(name);
            let store = seed_single_value(database, &pool).await;
            let request = request(&pool, name);
            let operation = identity(&request);
            let allocation = store
                .allocate(&request)
                .await
                .expect("allocate before cleanup");
            let request_key = identity_key(&["operation", &pool.authority_id, name]);

            // Cleanup deletes the reservation before updating its operation.
            // Reject that second write to prove the deletion rolls back too.
            sqlx::query(
                "CREATE TRIGGER reject_terminal_update
                 BEFORE UPDATE OF result ON provider_operation
                 FOR EACH ROW EXECUTE FUNCTION reject_terminal_update()",
            )
            .execute(database)
            .await
            .expect("reject terminal updates");
            let finish = || async {
                match cleanup {
                    Cleanup::Cancel => store.cancel(&operation).await.map(|_| ()),
                    Cleanup::Release => store.release(&release(&allocation)).await.map(|_| ()),
                }
            };
            let error = finish().await.expect_err("terminal update must fail");
            let PostgresResourcePoolError::Database(sqlx::Error::Database(error)) = error else {
                panic!("{name}: expected injected database failure, received {error}");
            };
            assert_eq!(error.code().as_deref(), Some("P0001"), "{name}");
            assert_eq!(
                error.message(),
                "injected terminal update failure",
                "{name}"
            );
            assert_eq!(
                saved_status(database, &operation).await.state,
                Some(State::Allocated(allocation.clone())),
                "{name}"
            );
            let reserved: Vec<u8> =
                sqlx::query_scalar("SELECT value FROM provider_reservation WHERE request_key = $1")
                    .bind(&request_key)
                    .fetch_one(database)
                    .await
                    .expect("failed cleanup retains its reservation");
            assert_eq!(
                Value::decode(reserved.as_slice()).expect("decode retained reservation"),
                *allocation.value.as_ref().expect("allocated value"),
                "{name}"
            );

            sqlx::query("DROP TRIGGER reject_terminal_update ON provider_operation")
                .execute(database)
                .await
                .expect("restore terminal updates");
            finish()
                .await
                .expect("retry cleanup after database recovery");
            let reservations: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM provider_reservation WHERE request_key = $1",
            )
            .bind(&request_key)
            .fetch_one(database)
            .await
            .expect("count reservations after successful cleanup");
            assert_eq!(reservations, 0, "{name}");
            let terminal = saved_status(database, &operation)
                .await
                .state
                .expect("cleanup saves a terminal status");
            store.close().await.expect("close provider after cleanup");
            Ok::<_, ()>(terminal)
        },
    )
    .await;
}

#[sqlx::test(migrations = "./migrations")]
async fn cancellation_serializes_with_an_allocation_already_in_flight(database: PgPool) {
    let pool = binding("racing");
    let store = seed_single_value(&database, &pool).await;
    let original = request(&pool, "racing-request");
    let operation = identity(&original);

    // Hold the allocation at its history insert while it owns the operation
    // lock. Cancel must wait for that same request before removing its grant.
    let mut gate = database.begin().await.expect("hold history insertion");
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .expect("read gate session");
    sqlx::query("LOCK TABLE provider_operation IN SHARE MODE")
        .execute(&mut *gate)
        .await
        .expect("block operation insertion");
    let allocating = {
        let store = store.clone();
        let original = original.clone();
        tokio::spawn(async move { store.allocate(&original).await })
    };
    let allocation_pid =
        wait_for_blocked_query(&database, gate_pid, "INSERT INTO provider_operation").await;
    let cancelling = {
        let store = store.clone();
        let operation = operation.clone();
        tokio::spawn(async move { store.cancel(&operation).await })
    };
    wait_for_blocked_query(&database, allocation_pid, "pg_advisory_xact_lock").await;
    gate.commit().await.expect("allow allocation to commit");

    allocating
        .await
        .expect("allocation task")
        .expect("allocation commits first");
    assert_eq!(
        cancelling
            .await
            .expect("cancellation task")
            .expect("cancel committed allocation")
            .state,
        Some(State::Cancelled(Empty {}))
    );
    assert_eq!(
        saved_status(&database, &operation).await.state,
        Some(State::Cancelled(Empty {}))
    );
    let reservations: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_reservation")
        .fetch_one(&database)
        .await
        .expect("read reservations after concurrent cancellation");
    assert_eq!(reservations, 0);
    assert_eq!(
        rejection_code(
            store
                .allocate(&original)
                .await
                .expect_err("replay cannot restore the grant")
        ),
        Code::FailedPrecondition
    );
    store.close().await.expect("close racing provider");
}

#[tokio::test]
async fn service_redacts_database_errors_and_preserves_their_source() {
    let pool = binding("closed");
    let store = PostgresResourcePool {
        database: PgPoolOptions::new().connect_lazy_with(PgConnectOptions::new()),
    };
    let provider = PostgresProvider::new(store.clone(), pool.authority_id.clone())
        .expect("create provider service");
    store.close().await.expect("close provider database");

    let error = provider
        .recover(Request::new(RecoverRequest {
            operation_identity: Some(identity(&request(&pool, "unavailable"))),
        }))
        .await
        .expect_err("closed provider cannot recover an operation");
    assert_eq!(error.code(), Code::Unavailable);
    assert_eq!(error.message(), "provider database is unavailable");
    assert!(
        error.source().is_some(),
        "the database error remains available for diagnostics"
    );
}

/// PostgreSQL has committed when it sends `CommandComplete(COMMIT)`. Withhold
/// that frame and close the connection before SQLx can acknowledge the commit.
async fn drop_commit_acknowledgement(
    upstream: impl AsyncRead + AsyncWrite + Unpin,
    downstream: TcpStream,
) -> io::Result<Vec<u8>> {
    let (mut upstream_read, mut upstream_write) = tokio::io::split(upstream);
    let (mut downstream_read, mut downstream_write) = downstream.into_split();
    tokio::select! {
        result = tokio::io::copy(&mut downstream_read, &mut upstream_write) => {
            result?;
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "client disconnected before COMMIT"))
        }
        result = async {
            loop {
                let tag = upstream_read.read_u8().await?;
                let length = upstream_read.read_u32().await?;
                if !(4..=1024 * 1024).contains(&length) {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid PostgreSQL test frame length"));
                }
                let mut payload = vec![0; (length - 4) as usize];
                upstream_read.read_exact(&mut payload).await?;
                if tag == b'C' && payload == b"COMMIT\0" {
                    return Ok(payload);
                }
                downstream_write.write_u8(tag).await?;
                downstream_write.write_u32(length).await?;
                downstream_write.write_all(&payload).await?;
            }
        } => result,
    }
}

/// The frame relay requires a local socket or plaintext-capable TCP database;
/// the private Core test harness supplies the socket transport. It does not test TLS.
#[sqlx::test(migrations = "./migrations")]
async fn recover_finds_the_commit_after_its_connection_acknowledgement_is_lost(
    database: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let pool = binding("lost-commit-acknowledgement");
    let seeded = seed_single_value(&database, &pool).await;
    seeded.close().await?;
    let request = request(&pool, "committed-without-acknowledgement");
    let identity = identity(&request);
    let upstream_options = database.connect_options().as_ref().clone();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut relay_url = upstream_options.clone().host("127.0.0.1").to_url_lossy();
    relay_url.set_host(Some("127.0.0.1"))?;
    relay_url
        .set_port(Some(listener.local_addr()?.port()))
        .expect("PostgreSQL URLs accept a port");
    if let Some(options) = upstream_options.get_options() {
        relay_url.query_pairs_mut().append_pair("options", options);
    }
    let relay_options = PgConnectOptions::from_url(&relay_url)?.ssl_mode(PgSslMode::Disable);
    let mut relay = JoinSet::new();
    relay.spawn(async move {
        tokio::time::timeout(Duration::from_secs(30), async move {
            let (downstream, _) = listener.accept().await?;
            downstream.set_nodelay(true)?;
            #[cfg(unix)]
            if let Some(directory) = upstream_options
                .get_socket()
                .map(|path| path.as_path())
                .or_else(|| {
                    let host = std::path::Path::new(upstream_options.get_host());
                    host.is_absolute().then_some(host)
                })
            {
                let socket = directory.join(format!(".s.PGSQL.{}", upstream_options.get_port()));
                let upstream = tokio::net::UnixStream::connect(socket).await?;
                return drop_commit_acknowledgement(upstream, downstream).await;
            }
            let host = upstream_options.get_host();
            let host = host
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .unwrap_or(host);
            let upstream = TcpStream::connect((host, upstream_options.get_port())).await?;
            upstream.set_nodelay(true)?;
            drop_commit_acknowledgement(upstream, downstream).await
        })
        .await
    });
    let proof = async {
        // Seed work bypassed the relay, so the allocation is its first COMMIT.
        let store = PostgresResourcePool {
            database: PgPoolOptions::new()
                .max_connections(1)
                .connect_with(relay_options)
                .await?,
        };
        let allocation = store.allocate(&request).await;
        store.close().await?;
        let (result, reserved): (Vec<u8>, Vec<u8>) = sqlx::query_as(
            "SELECT operation.result, reservation.value
             FROM provider_operation operation
             JOIN provider_reservation reservation USING (request_key)",
        )
        .fetch_one(&database)
        .await?;
        let persisted = OperationStatus::decode(result.as_slice())?;
        let reserved = Value::decode(reserved.as_slice())?;
        let reopened =
            PostgresResourcePool::connect(database.connect_options().as_ref().clone()).await?;
        let provider = PostgresProvider::new(reopened.clone(), pool.authority_id.clone())?;
        let recovered = provider
            .recover(Request::new(RecoverRequest {
                operation_identity: Some(identity.clone()),
            }))
            .await;
        let closed = reopened.close().await;
        let recovered = recovered?.into_inner();
        closed?;
        let (operations, reservations): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM provider_operation),
             (SELECT count(*) FROM provider_reservation)",
        )
        .fetch_one(&database)
        .await?;
        Ok::<_, Box<dyn std::error::Error>>((
            allocation,
            persisted,
            reserved,
            operations,
            reservations,
            recovered,
        ))
    }
    .await;
    if proof.is_err() {
        relay.abort_all();
    }
    let intercepted = relay.join_next().await.expect("one relay task");
    let (allocation, persisted, reserved, operations, reservations, recovered) = proof?;
    assert_eq!(intercepted???, b"COMMIT\0");
    assert!(matches!(
        allocation.expect_err("SQLx cannot acknowledge the interrupted commit"),
        PostgresResourcePoolError::Database(sqlx::Error::Io(_) | sqlx::Error::Protocol(_))
    ));
    assert_eq!(recovered.operation_identity, Some(identity));
    assert_eq!(recovered.operation_status, Some(persisted.clone()));
    let Some(State::Allocated(allocation)) = persisted.state else {
        panic!("the intercepted commit must have saved its complete allocation");
    };
    assert_eq!(allocation.operation, request.operation);
    assert_eq!(allocation.value, Some(reserved));
    assert_eq!((operations, reservations), (1, 1));
    Ok(())
}
