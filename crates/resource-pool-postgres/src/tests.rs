// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use carbide_resource_pool_api::v1::eligibility::Entries;
use carbide_resource_pool_api::v1::operation_status::State;
use carbide_resource_pool_api::v1::value::Kind;
use carbide_resource_pool_api::v1::{
    AllocateExactRequest, AllocateRequest, Allocation, AllocationOperation, AssignmentMode,
    DefineRequest, Eligibility, FailureCode, Ipv6Prefix, OperationStatus, Owner, PoolBinding,
    Value, ValueDomain, ValueRange,
};
use prost::Message;
use sqlx::migrate::Migrate as _;
use sqlx::postgres::PgPoolOptions;
use sqlx::{Connection, PgConnection, PgPool};
use tokio::sync::Notify;
use tokio::time::Instant;
use tonic::{Code, Status};
use uuid::Uuid;

use super::{PostgresResourcePool, PostgresResourcePoolError, identity_key, migrate};

/// A case changes one request field while retaining the remaining fixture inputs.
type RequestMutation = fn(&mut AllocateRequest);

/// `binding` gives each scenario a separate provider pool while keeping authority
/// identity shared, as required for cross-binding request conflicts.
fn binding(name: &str) -> PoolBinding {
    PoolBinding {
        authority_id: "test-provider".to_string(),
        pool_id: name.to_string(),
        binding_id: format!("binding-{name}"),
        logical_pool: "vpc-vni".to_string(),
    }
}

/// `entry` keeps the allocation mode beside the value whose availability matters.
fn entry(value: impl Into<Value>, mode: AssignmentMode) -> Eligibility {
    Eligibility {
        assignment_mode: mode as i32,
        entries: Some(Entries::Value(value.into())),
    }
}

/// `definition` acknowledges the visible fixture entries without deriving inventory.
fn definition(
    pool: &PoolBinding,
    domain: ValueDomain,
    eligibility: Vec<Eligibility>,
) -> DefineRequest {
    DefineRequest {
        pool: Some(pool.clone()),
        eligibility_revision: "v1".to_string(),
        previous_revision: None,
        value_domain: domain as i32,
        eligibility,
    }
}

/// `request` creates an automatic attempt with an explicit ID that tests can replay.
fn request(pool: &PoolBinding, request_id: &str) -> AllocateRequest {
    AllocateRequest {
        operation: Some(AllocationOperation {
            pool: Some(pool.clone()),
            request_id: request_id.to_string(),
            owner: Some(Owner {
                owner_type: "vpc".to_string(),
                owner_id: "owner".to_string(),
                slot: "vni".to_string(),
                generation: 0,
            }),
            eligibility_revision: "v1".to_string(),
        }),
        requested_value: None,
    }
}

/// `seed` installs inventory independently before acknowledging client eligibility.
async fn seed(store: &PostgresResourcePool, definition: &DefineRequest, inventory: &[Entries]) {
    let pool = definition.pool.as_ref().expect("fixture pool");
    store
        .create_pool(
            &pool.authority_id,
            &pool.pool_id,
            definition.value_domain(),
            inventory,
        )
        .await
        .expect("create provider inventory");
    store
        .define(definition)
        .await
        .expect("acknowledge definition");
}

/// `seed_integer_value` installs one integer and makes it eligible for the chosen mode.
async fn seed_integer_value(
    store: &PostgresResourcePool,
    pool: &PoolBinding,
    value: i64,
    mode: AssignmentMode,
) {
    let definition = definition(pool, ValueDomain::Integer, vec![entry(value, mode)]);
    seed(store, &definition, &[Entries::Value(value.into())]).await;
}

/// `rejection` fails on infrastructure errors instead of confusing them with the
/// semantic status a scenario intends to exercise.
fn rejection(error: PostgresResourcePoolError) -> Status {
    let PostgresResourcePoolError::Request(status) = error else {
        panic!("expected semantic rejection, received {error}");
    };
    status
}

/// `saved_result` reads durable history, independently of the method's returned value.
async fn saved_result(database: &PgPool, request: &AllocateRequest) -> OperationStatus {
    let operation = request.operation.as_ref().expect("fixture operation");
    let pool = operation.pool.as_ref().expect("fixture pool");
    let bytes: Vec<u8> =
        sqlx::query_scalar("SELECT result FROM provider_operation WHERE request_key = $1")
            .bind(identity_key(&[
                "operation",
                &pool.authority_id,
                &operation.request_id,
            ]))
            .fetch_one(database)
            .await
            .expect("load persisted operation");
    OperationStatus::decode(bytes.as_slice()).expect("decode persisted result")
}

/// `assert_reservation` proves that the persisted exclusive value belongs to the
/// original request and agrees with its complete saved assignment.
async fn assert_reservation(database: &PgPool, request: &AllocateRequest, allocation: &Allocation) {
    assert_eq!(
        saved_result(database, request).await.state,
        Some(State::Allocated(allocation.clone()))
    );
    let operation = request.operation.as_ref().expect("fixture operation");
    let pool = operation.pool.as_ref().expect("fixture pool");
    let row: (Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT value, request_key FROM provider_reservation WHERE pool_key = $1 AND request_key = $2")
            .bind(identity_key(&["pool", &pool.authority_id, &pool.pool_id]))
            .bind(identity_key(&["operation", &pool.authority_id, &operation.request_id]))
            .fetch_one(database)
            .await
            .expect("load reservation");
    assert_eq!(
        Value::decode(row.0.as_slice()).expect("decode reserved value"),
        allocation.value.clone().expect("allocated value")
    );
    assert_eq!(
        row.1,
        identity_key(&["operation", &pool.authority_id, &operation.request_id])
    );
}

/// `wait_for_blocked_query` observes a specific PostgreSQL wait, so a race cannot
/// pass merely because the two application futures happened to run sequentially.
pub(super) async fn wait_for_blocked_query(database: &PgPool, blocker: i32, fragment: &str) -> i32 {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let pid: Option<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'
                   AND $1 = ANY(pg_blocking_pids(pid))
                   AND strpos(lower(query), lower($2)) > 0
                 ORDER BY pid LIMIT 1",
            )
            .bind(blocker)
            .bind(fragment)
            .fetch_optional(database)
            .await
            .expect("observe PostgreSQL lock wait");
            if let Some(pid) = pid {
                return pid;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("operation must reach the intended database lock")
}

/// The provider migrates an empty database without Core tables, then retains real
/// requests and reservations when its migrator and connection pool are restarted.
#[sqlx::test(migrations = false)]
async fn standalone_schema_and_reconnect_preserve_reservations(database: PgPool) {
    let connection = PgConnection::connect_with(database.connect_options().as_ref())
        .await
        .expect("migration connection");
    migrate(connection)
        .await
        .expect("initial provider migration");

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name FROM information_schema.tables
         WHERE table_schema = 'public' ORDER BY table_name",
    )
    .fetch_all(&database)
    .await
    .expect("inspect provider schema");
    assert_eq!(
        tables,
        [
            "_sqlx_migrations",
            "provider_definition",
            "provider_operation",
            "provider_pool",
            "provider_reservation"
        ]
    );

    let store = PostgresResourcePool::connect(database.connect_options().as_ref().clone())
        .await
        .expect("connect independent provider pool");
    let pool = binding("migration");
    seed_integer_value(&store, &pool, 42, AssignmentMode::Automatic).await;
    let request = request(&pool, "persisted-before-reopen");
    let allocation = store
        .allocate(&request)
        .await
        .expect("reserve before reconnect");
    store.close().await.expect("close provider store");

    // Re-running the actual migrator over populated storage must not reset state.
    let connection = PgConnection::connect_with(database.connect_options().as_ref())
        .await
        .expect("migration recheck connection");
    migrate(connection)
        .await
        .expect("verify applied provider migration");
    let reopened = PostgresResourcePool::connect(database.connect_options().as_ref().clone())
        .await
        .expect("reconnect provider");
    assert_eq!(
        reopened
            .allocate(&request)
            .await
            .expect("replay after reconnect"),
        allocation
    );
    assert_reservation(&database, &request, &allocation).await;
    let applied: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations")
        .fetch_one(&database)
        .await
        .expect("count applied migrations");
    assert_eq!(applied, 1);
    reopened
        .close()
        .await
        .expect("close reopened provider store");

    // Public connection setup caps disabled and longer statement/idle budgets while
    // preserving an operator's shorter bound on every newly opened session.
    for (configured, expected) in [
        // Zero disables PostgreSQL's timeout, so the provider supplies its cap.
        ("0", "5s"),
        // A longer operator budget cannot outlive the provider attempt.
        ("20s", "5s"),
        // A shorter operator budget must remain effective.
        ("1s", "1s"),
    ] {
        let options = database.connect_options().as_ref().clone().options([
            ("statement_timeout", configured),
            ("idle_in_transaction_session_timeout", configured),
        ]);
        let configured_store = PostgresResourcePool::connect(options)
            .await
            .expect("connect with operator timeouts");
        let actual: (String, String) = sqlx::query_as(
            "SELECT current_setting('statement_timeout'),
                    current_setting('idle_in_transaction_session_timeout')",
        )
        .fetch_one(&configured_store.database)
        .await
        .expect("read effective timeouts");
        configured_store
            .close()
            .await
            .expect("close provider store");
        assert_eq!(
            actual,
            (expected.to_string(), expected.to_string()),
            "configured {configured}"
        );
    }
}

/// An unsupported database encoding must fail before migration writes any tables
/// and before runtime connection retries can hide its configuration diagnostic.
#[sqlx::test(migrations = false)]
async fn non_utf8_database_returns_configuration_error(
    database: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Only a generated UUID enters the identifier; this separate database needs
    // template0 because PostgreSQL cannot change an existing database's encoding.
    let name = format!("provider_ascii_{}", Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE DATABASE {name} TEMPLATE template0 ENCODING 'SQL_ASCII' LC_COLLATE 'C' LC_CTYPE 'C'"
    )))
    .execute(&database)
    .await?;
    let options = database.connect_options().as_ref().clone().database(&name);
    let proof = async {
        let connection_error = match PostgresResourcePool::connect(options.clone()).await {
            Ok(store) => {
                store.close().await?;
                None
            }
            Err(error) => Some(error),
        };
        let migration = migrate(PgConnection::connect_with(&options).await?).await;
        let mut observer = PgConnection::connect_with(&options).await?;
        let tables = sqlx::query_scalar::<_, String>(
            "SELECT table_name FROM information_schema.tables
             WHERE table_schema = 'public' ORDER BY table_name",
        )
        .fetch_all(&mut observer)
        .await;
        let closed = observer.close().await;
        let tables = tables?;
        closed?;
        Ok::<_, Box<dyn std::error::Error>>((connection_error, migration, tables))
    }
    .await;
    // Remove the acknowledged fixture before checking the returned classification.
    let cleanup = sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {name}")))
        .execute(&database)
        .await;
    let (connection_error, migration, tables) = proof?;
    cleanup?;
    for (operation, error) in [
        ("runtime connection", connection_error),
        ("migration", migration.err()),
    ] {
        assert!(
            matches!(
                error,
                Some(PostgresResourcePoolError::InvalidRecord(
                    "provider database requires UTF8 server encoding"
                ))
            ),
            "{operation}: {error:?}"
        );
    }
    assert!(tables.is_empty(), "migration created tables: {tables:?}");
    Ok(())
}

/// Different requests for a singleton must produce one grant and one durable
/// exhaustion response, rather than a duplicate value or a unique-key SQL error.
#[sqlx::test(migrations = "./migrations")]
async fn concurrent_requests_issue_one_exclusive_value(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("exclusive");
    seed_integer_value(&store, &pool, 7, AssignmentMode::Automatic).await;
    // Both bindings consume the same provider inventory. Blocking the first
    // history INSERT keeps its pool lock held while the other binding arrives.
    let mut other_binding = pool.clone();
    other_binding.binding_id = "second-binding".to_string();
    store
        .define(&definition(
            &other_binding,
            ValueDomain::Integer,
            vec![entry(7, AssignmentMode::Automatic)],
        ))
        .await
        .expect("second binding");
    let requests = [
        request(&pool, "contender-a"),
        request(&other_binding, "contender-b"),
    ];
    let mut gate = database.begin().await.expect("hold history insertion");
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .expect("gate PID");
    sqlx::query("LOCK TABLE provider_operation IN SHARE MODE")
        .execute(&mut *gate)
        .await
        .expect("block history inserts");
    let first = {
        let store = store.clone();
        let request = requests[0].clone();
        tokio::spawn(async move { store.allocate(&request).await })
    };
    let first_pid =
        wait_for_blocked_query(&database, gate_pid, "INSERT INTO provider_operation").await;
    let second = {
        let store = store.clone();
        let request = requests[1].clone();
        tokio::spawn(async move { store.allocate(&request).await })
    };
    wait_for_blocked_query(&database, first_pid, "pg_advisory_xact_lock").await;
    gate.commit().await.expect("release history insertion");
    let first = first.await.expect("first allocation task");
    let second = second.await.expect("second allocation task");
    let mut assignments = 0;
    let mut failures = 0;
    for (request, result) in requests.iter().zip([first, second]) {
        match result {
            Ok(allocation) => {
                assignments += 1;
                assert_eq!(allocation.value, Some(7.into()));
                assert_reservation(&database, request, &allocation).await;
            }
            Err(error) => {
                failures += 1;
                assert_eq!(rejection(error).code(), Code::ResourceExhausted);
                let Some(State::Failed(failure)) = saved_result(&database, request).await.state
                else {
                    panic!("losing request must retain its definite failure");
                };
                assert_eq!(failure.code, FailureCode::ResourceExhausted as i32);
            }
        }
    }
    assert_eq!((assignments, failures), (1, 1));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM provider_reservation), (SELECT count(*) FROM provider_operation)",
    ).fetch_one(&database).await.expect("count grants and attempts");
    assert_eq!(counts, (1, 2));
}

/// Concurrent copies of one request must share one assignment and history row.
#[sqlx::test(migrations = "./migrations")]
async fn concurrent_replays_share_one_assignment(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("replay");
    seed_integer_value(&store, &pool, 9, AssignmentMode::Automatic).await;
    let request = request(&pool, "same-request");
    let mut gate = database.begin().await.expect("hold history insertion");
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .expect("gate PID");
    sqlx::query("LOCK TABLE provider_operation IN SHARE MODE")
        .execute(&mut *gate)
        .await
        .expect("block history inserts");
    let first = {
        let store = store.clone();
        let request = request.clone();
        tokio::spawn(async move { store.allocate(&request).await })
    };
    let first_pid =
        wait_for_blocked_query(&database, gate_pid, "INSERT INTO provider_operation").await;
    let second = {
        let store = store.clone();
        let request = request.clone();
        tokio::spawn(async move { store.allocate(&request).await })
    };
    // A duplicate must wait on its request identity before reading saved history.
    wait_for_blocked_query(&database, first_pid, "pg_advisory_xact_lock").await;
    gate.commit().await.expect("release history insertion");
    let first = first.await.expect("first task").expect("first request");
    assert_eq!(
        second
            .await
            .expect("replay task")
            .expect("concurrent replay"),
        first
    );
    assert_reservation(&database, &request, &first).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_operation")
        .fetch_one(&database)
        .await
        .expect("count request history");
    assert_eq!(count, 1);
}

/// Reusing a request ID rejects changed inputs or a different method with the same
/// encoded body, preserving the original reservation and its history row.
#[sqlx::test(migrations = "./migrations")]
async fn request_reuse_rejects_changed_inputs_and_method(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("conflict");
    seed_integer_value(&store, &pool, 11, AssignmentMode::Manual).await;
    let mut original = request(&pool, "immutable-request");
    original.requested_value = Some(11.into());
    let allocation = store
        .allocate(&original)
        .await
        .expect("original assignment");

    let cases: [(&str, RequestMutation); 2] = [
        // Even malformed replacement inputs conflict before owner validation.
        ("missing owner", |request| {
            request.operation.as_mut().expect("operation").owner = None
        }),
        // A different requested value cannot replace the original manual choice.
        ("requested value", |request| {
            request.requested_value = Some(12.into())
        }),
    ];
    for (name, change) in cases {
        let mut changed = original.clone();
        change(&mut changed);
        assert_eq!(
            rejection(store.allocate(&changed).await.expect_err(name)).code(),
            Code::AlreadyExists,
            "{name}"
        );
    }
    let exact = AllocateExactRequest {
        operation: original.operation.clone(),
        value: allocation.value.clone(),
    };
    assert_eq!(
        original.encode_to_vec(),
        exact.encode_to_vec(),
        "only the method differs"
    );
    assert_eq!(
        rejection(
            store
                .allocate_exact(&exact)
                .await
                .expect_err("changed method")
        )
        .code(),
        Code::AlreadyExists
    );
    assert_eq!(
        store.allocate(&original).await.expect("unchanged replay"),
        allocation
    );
    assert_reservation(&database, &original, &allocation).await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_operation")
        .fetch_one(&database)
        .await
        .expect("count immutable request");
    assert_eq!(count, 1);
}

/// A failure saved before a definition exists remains a failure after growth;
/// only a fresh operation can use the newly acknowledged eligibility.
#[sqlx::test(migrations = "./migrations")]
async fn saved_failure_survives_later_definition(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("failed-replay");
    let initial = definition(
        &pool,
        ValueDomain::Integer,
        vec![entry(1, AssignmentMode::Automatic)],
    );
    seed(
        &store,
        &initial,
        &[Entries::Value(1.into()), Entries::Value(2.into())],
    )
    .await;
    let mut original = request(&pool, "before-definition");
    original
        .operation
        .as_mut()
        .expect("operation")
        .eligibility_revision = "v2".to_string();
    let first = rejection(
        store
            .allocate(&original)
            .await
            .expect_err("unknown revision"),
    );
    assert_eq!(first.code(), Code::FailedPrecondition);

    let mut grown = initial;
    grown.previous_revision = Some("v1".to_string());
    grown.eligibility_revision = "v2".to_string();
    grown.eligibility.push(entry(2, AssignmentMode::Automatic));
    store
        .define(&grown)
        .await
        .expect("acknowledge next revision");
    let second = rejection(
        store
            .allocate(&original)
            .await
            .expect_err("saved failure replay"),
    );
    assert_eq!(
        (second.code(), second.message()),
        (first.code(), first.message())
    );
    let Some(State::Failed(failure)) = saved_result(&database, &original).await.state else {
        panic!("replay must retain the first failure");
    };
    assert_eq!(failure.code, FailureCode::FailedPrecondition as i32);
    assert_eq!(failure.message, first.message());

    let old = request(&pool, "old-revision-after-growth");
    let old_assignment = store
        .allocate(&old)
        .await
        .expect("old revision remains usable");
    assert_eq!(old_assignment.value, Some(1.into()));
    assert_reservation(&database, &old, &old_assignment).await;
    let old_exact = AllocateExactRequest {
        operation: request(&pool, "old-revision-cannot-use-growth").operation,
        value: Some(2.into()),
    };
    assert_eq!(
        rejection(
            store
                .allocate_exact(&old_exact)
                .await
                .expect_err("old eligibility")
        )
        .code(),
        Code::FailedPrecondition
    );

    let mut fresh = original;
    fresh.operation.as_mut().expect("operation").request_id = "after-definition".to_string();
    let allocation = store
        .allocate(&fresh)
        .await
        .expect("new request uses acknowledged revision");
    assert_eq!(allocation.value, Some(2.into()));
    assert_eq!(
        allocation
            .operation
            .as_ref()
            .expect("operation")
            .eligibility_revision,
        "v2"
    );
    assert_reservation(&database, &fresh, &allocation).await;
}

/// Definition replay, growth, and inventory ownership remain separate after
/// persistence. Rejected revisions must not alter the acknowledged history.
#[sqlx::test(migrations = "./migrations")]
async fn definitions_preserve_ordered_growth_without_creating_inventory(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("definitions");
    let initial = definition(
        &pool,
        ValueDomain::Integer,
        vec![
            entry(3, AssignmentMode::Manual),
            entry(8, AssignmentMode::Manual),
        ],
    );
    seed(&store, &initial, &[Entries::Value(3.into())]).await;
    store
        .define(&initial)
        .await
        .expect("identical definition replay");

    let mut conflicting = initial.clone();
    conflicting.eligibility[0].assignment_mode = AssignmentMode::Automatic as i32;
    assert_eq!(
        rejection(
            store
                .define(&conflicting)
                .await
                .expect_err("immutable revision")
        )
        .code(),
        Code::AlreadyExists
    );
    conflicting.eligibility_revision = "v2".to_string();
    conflicting.previous_revision = Some("v1".to_string());
    assert_eq!(
        rejection(
            store
                .define(&conflicting)
                .await
                .expect_err("growth changed prior mode")
        )
        .code(),
        Code::FailedPrecondition
    );

    let mut grown = initial.clone();
    grown.eligibility_revision = "v2".to_string();
    grown.previous_revision = Some("v1".to_string());
    grown.eligibility.push(entry(4, AssignmentMode::Automatic));
    store.define(&grown).await.expect("ordered additive growth");
    store
        .define(&initial)
        .await
        .expect("replay old revision after growth");
    let mut stale = grown.clone();
    stale.eligibility_revision = "v3".to_string();
    assert_eq!(
        rejection(store.define(&stale).await.expect_err("stale predecessor")).code(),
        Code::FailedPrecondition
    );
    stale.previous_revision = Some("v2".to_string());
    stale.eligibility.swap(0, 1);
    assert_eq!(
        rejection(
            store
                .define(&stale)
                .await
                .expect_err("reordered predecessor")
        )
        .code(),
        Code::FailedPrecondition
    );
    let definitions: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT request FROM provider_definition ORDER BY sequence")
            .fetch_all(&database)
            .await
            .expect("read acknowledged history");
    let definitions: Vec<DefineRequest> = definitions
        .iter()
        .map(|bytes| DefineRequest::decode(bytes.as_slice()).expect("decode definition"))
        .collect();
    assert_eq!(definitions, [initial, grown]);

    // Eligibility can mention a value the independent provider does not own.
    let mut absent = request(&pool, "eligible-without-inventory");
    absent
        .operation
        .as_mut()
        .expect("operation")
        .eligibility_revision = "v2".to_string();
    assert_eq!(
        rejection(
            store
                .allocate(&absent)
                .await
                .expect_err("Define does not create inventory")
        )
        .code(),
        Code::ResourceExhausted
    );
    let inventory: Vec<Vec<u8>> = sqlx::query_scalar("SELECT inventory FROM provider_pool")
        .fetch_one(&database)
        .await
        .expect("read unchanged inventory");
    assert_eq!(inventory.len(), 1);
    assert_eq!(
        Eligibility::decode(inventory[0].as_slice())
            .expect("inventory entry")
            .entries,
        Some(Entries::Value(3.into()))
    );
}

/// Public store methods preserve Manual and Exact selection through persisted
/// results, while requested-create exhaustion retains its existing precedence.
#[sqlx::test(migrations = "./migrations")]
async fn requested_and_exact_allocations_keep_assignment_modes(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("selection-wiring");
    let definition = definition(
        &pool,
        ValueDomain::Integer,
        vec![
            entry(10, AssignmentMode::Automatic),
            entry(11, AssignmentMode::Automatic),
            entry(20, AssignmentMode::Manual),
        ],
    );
    seed(
        &store,
        &definition,
        &[
            Entries::Value(10.into()),
            Entries::Value(11.into()),
            Entries::Value(20.into()),
        ],
    )
    .await;

    let mut unavailable = request(&pool, "unavailable-manual");
    unavailable.requested_value = Some(30.into());
    assert_eq!(
        rejection(
            store
                .allocate(&unavailable)
                .await
                .expect_err("manual capacity exists")
        )
        .code(),
        Code::FailedPrecondition
    );
    let mut manual = request(&pool, "manual");
    manual.requested_value = Some(20.into());
    let assigned = store
        .allocate(&manual)
        .await
        .expect("requested manual allocation");
    assert_eq!(
        (assigned.value, assigned.assignment_mode),
        (Some(20.into()), AssignmentMode::Manual as i32)
    );

    // An unavailable requested value becomes ResourceExhausted only after the
    // Manual partition is fully reserved, even though Automatic still has space.
    unavailable
        .operation
        .as_mut()
        .expect("operation")
        .request_id = "exhausted-manual".to_string();
    assert_eq!(
        rejection(
            store
                .allocate(&unavailable)
                .await
                .expect_err("manual partition exhausted")
        )
        .code(),
        Code::ResourceExhausted
    );
    let exact_request = request(&pool, "exact-automatic");
    let exact = AllocateExactRequest {
        operation: exact_request.operation.clone(),
        value: Some(10.into()),
    };
    let assigned = store
        .allocate_exact(&exact)
        .await
        .expect("exact value from Automatic");
    assert_eq!(assigned.value, Some(10.into()));
    assert_eq!(assigned.assignment_mode, AssignmentMode::Automatic as i32);
    assert_reservation(&database, &exact_request, &assigned).await;
    let occupied_request = request(&pool, "occupied-exact");
    let occupied = AllocateExactRequest {
        operation: occupied_request.operation.clone(),
        value: Some(10.into()),
    };
    let first = rejection(
        store
            .allocate_exact(&occupied)
            .await
            .expect_err("occupied exact target"),
    );
    assert_eq!(first.code(), Code::FailedPrecondition);
    let replay = rejection(
        store
            .allocate_exact(&occupied)
            .await
            .expect_err("occupied exact replay"),
    );
    assert_eq!(
        (replay.code(), replay.message()),
        (first.code(), first.message())
    );
    assert!(matches!(
        saved_result(&database, &occupied_request).await.state,
        Some(State::Failed(_))
    ));
    assert_eq!(
        saved_result(&database, &exact_request).await.state,
        Some(State::Allocated(assigned.clone()))
    );
    assert_eq!(
        store.allocate_exact(&exact).await.expect("exact replay"),
        assigned
    );
}

/// Every supported value representation survives SQL serialization and replay.
/// Range membership boundaries are tested separately by the pure selector.
#[sqlx::test(migrations = "./migrations")]
async fn address_and_prefix_assignments_survive_storage(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let cases = [
        // These ranges cross the persistence boundary before the pure selector sees them.
        (
            "ipv4",
            ValueDomain::IpAddress,
            Value::from(Ipv4Addr::new(192, 0, 2, 1)),
            Value::from(Ipv4Addr::new(192, 0, 2, 2)),
            Value::from(Ipv4Addr::new(192, 0, 2, 3)),
        ),
        (
            "ipv6",
            ValueDomain::IpAddress,
            Value::from(Ipv6Addr::from(1_u128)),
            Value::from(Ipv6Addr::from(2_u128)),
            Value::from(Ipv6Addr::from(3_u128)),
        ),
        // Equal address bytes remain whole prefixes with their own length.
        (
            "prefix",
            ValueDomain::Ipv6Prefix,
            Value {
                kind: Some(Kind::Ipv6Prefix(Ipv6Prefix {
                    network: Ipv6Addr::from(1_u128).octets().to_vec(),
                    prefix_len: 128,
                })),
            },
            Value {
                kind: Some(Kind::Ipv6Prefix(Ipv6Prefix {
                    network: Ipv6Addr::from(2_u128).octets().to_vec(),
                    prefix_len: 128,
                })),
            },
            Value {
                kind: Some(Kind::Ipv6Prefix(Ipv6Prefix {
                    network: Ipv6Addr::from(3_u128).octets().to_vec(),
                    prefix_len: 128,
                })),
            },
        ),
    ];
    for (name, domain, first, second, end) in cases {
        let pool = binding(name);
        let range = Entries::Range(ValueRange {
            start: Some(first.clone()),
            end: Some(end),
        });
        let eligibility = Eligibility {
            assignment_mode: AssignmentMode::Automatic as i32,
            entries: Some(range.clone()),
        };
        let definition = definition(&pool, domain, vec![eligibility.clone()]);
        seed(&store, &definition, &[range]).await;
        // Inventory and eligibility stay compact in SQL instead of expanding
        // one declaration into a row or encoded entry for every possible value.
        let stored: (Vec<Vec<u8>>, Vec<u8>) = sqlx::query_as(
            "SELECT pool.inventory, definition.request FROM provider_pool pool
             JOIN provider_definition definition USING (pool_key) WHERE pool.pool_key = $1",
        )
        .bind(identity_key(&["pool", &pool.authority_id, &pool.pool_id]))
        .fetch_one(&database)
        .await
        .expect("compact persisted declarations");
        assert_eq!(stored.0, [eligibility.encode_to_vec()]);
        assert_eq!(stored.1, definition.encode_to_vec());
        for (index, expected) in [first, second].into_iter().enumerate() {
            let request = request(&pool, &format!("{name}-{index}"));
            let allocation = store.allocate(&request).await.expect(name);
            assert_eq!(allocation.value, Some(expected), "{name}");
            assert_reservation(&database, &request, &allocation).await;
            assert_eq!(
                store.allocate(&request).await.expect("typed replay"),
                allocation,
                "{name}"
            );
        }
    }
}

/// Opaque identities exceed raw B-tree key limits, while generation retains the
/// full unsigned range through persisted protobuf messages.
#[sqlx::test(migrations = "./migrations")]
async fn long_identities_and_unsigned_generation_round_trip(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    // Random UUID text resists PostgreSQL compression, unlike repeated padding.
    let long: String = (0..384)
        .map(|_| Uuid::new_v4().simple().to_string())
        .collect();
    let pool = PoolBinding {
        authority_id: format!("東京-authority-{long}"),
        pool_id: format!("réserve-pool-{long}"),
        binding_id: format!("binding-{long}"),
        logical_pool: format!("logical-{long}"),
    };
    let mut definition = definition(
        &pool,
        ValueDomain::Integer,
        vec![entry(i64::MAX, AssignmentMode::Automatic)],
    );
    definition.eligibility_revision = format!("revision-{long}");
    seed(&store, &definition, &[Entries::Value(i64::MAX.into())]).await;
    let mut request = request(&pool, &format!("request-{long}"));
    let operation = request.operation.as_mut().expect("operation");
    operation
        .eligibility_revision
        .clone_from(&definition.eligibility_revision);
    operation.owner = Some(Owner {
        owner_type: format!("type-{long}"),
        owner_id: format!("owner-{long}"),
        slot: format!("slot-{long}"),
        generation: u64::MAX,
    });
    let allocation = store
        .allocate(&request)
        .await
        .expect("persist long identities");
    assert_eq!(allocation.operation, request.operation);
    assert_reservation(&database, &request, &allocation).await;
    let key_length: i32 =
        sqlx::query_scalar("SELECT octet_length(request_key) FROM provider_operation")
            .fetch_one(&database)
            .await
            .expect("read bounded index key");
    assert_eq!(key_length, 32);
    assert_eq!(
        store
            .allocate(&request)
            .await
            .expect("long identity replay"),
        allocation
    );
}

/// An unserved pool and a malformed operation identity must not create durable
/// history. A well-identified malformed body does retain its definite failure.
#[sqlx::test(migrations = "./migrations")]
async fn identity_validation_precedes_persistence(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("admission");
    seed_integer_value(&store, &pool, 4, AssignmentMode::Automatic).await;
    let cases: [(&str, RequestMutation, Code); 3] = [
        // No valid identity exists to retain after rejecting a NUL request ID.
        (
            "malformed identity",
            |request| {
                request.operation.as_mut().expect("operation").request_id =
                    "invalid\0request".to_string()
            },
            Code::InvalidArgument,
        ),
        // The binding is part of admission, before a history key can be accepted.
        (
            "malformed binding",
            |request| {
                request
                    .operation
                    .as_mut()
                    .expect("operation")
                    .pool
                    .as_mut()
                    .expect("pool")
                    .binding_id = String::new()
            },
            Code::InvalidArgument,
        ),
        // A valid request to an unserved pool cannot reserve provider inventory.
        (
            "unknown pool",
            |request| {
                request
                    .operation
                    .as_mut()
                    .expect("operation")
                    .pool
                    .as_mut()
                    .expect("pool")
                    .pool_id = "unknown".to_string()
            },
            Code::NotFound,
        ),
    ];
    for (name, change, expected) in cases {
        let mut request = request(&pool, name);
        change(&mut request);
        assert_eq!(
            rejection(store.allocate(&request).await.expect_err(name)).code(),
            expected,
            "{name}"
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_operation")
        .fetch_one(&database)
        .await
        .expect("history after identity rejection");
    assert_eq!(count, 0);

    // A fresh request can find the revision by binding ID while naming a
    // different logical pool. Complete binding equality must still reject it.
    let mut mismatched = request(&pool, "different-logical-pool");
    mismatched
        .operation
        .as_mut()
        .expect("operation")
        .pool
        .as_mut()
        .expect("pool")
        .logical_pool = "another-logical-pool".to_string();
    assert_eq!(
        rejection(
            store
                .allocate(&mismatched)
                .await
                .expect_err("binding mismatch")
        )
        .code(),
        Code::FailedPrecondition,
    );
    let Some(State::Failed(failure)) = saved_result(&database, &mismatched).await.state else {
        panic!("binding mismatch must retain its definite failure");
    };
    assert_eq!(failure.code, FailureCode::FailedPrecondition as i32);
    let reservations: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_reservation")
        .fetch_one(&database)
        .await
        .expect("no reservation for mismatched binding");
    assert_eq!(reservations, 0);

    let mut malformed = request(&pool, "malformed-body");
    malformed
        .operation
        .as_mut()
        .expect("operation")
        .owner
        .as_mut()
        .expect("owner")
        .slot = "invalid\0slot".to_string();
    let first = rejection(
        store
            .allocate(&malformed)
            .await
            .expect_err("malformed owner"),
    );
    assert_eq!(first.code(), Code::InvalidArgument);
    let Some(State::Failed(failure)) = saved_result(&database, &malformed).await.state else {
        panic!("valid identity must retain its malformed-body failure");
    };
    assert_eq!(failure.code, FailureCode::InvalidArgument as i32);
    assert_eq!(failure.message, first.message());
    let replay = rejection(
        store
            .allocate(&malformed)
            .await
            .expect_err("replay malformed body"),
    );
    assert_eq!(
        (replay.code(), replay.message()),
        (first.code(), first.message())
    );
}

/// A waiter with a Repeatable Read session default must still observe the
/// committed successor before it decides whether its predecessor is current.
#[sqlx::test(migrations = "./migrations")]
async fn concurrent_definitions_see_the_committed_predecessor(database: PgPool) {
    let store = PostgresResourcePool::connect(
        database
            .connect_options()
            .as_ref()
            .clone()
            .options([("default_transaction_isolation", "repeatable read")]),
    )
    .await
    .expect("provider with alternate isolation default");
    let default_isolation: String = sqlx::query_scalar("SHOW default_transaction_isolation")
        .fetch_one(&store.database)
        .await
        .expect("session isolation default");
    assert_eq!(default_isolation, "repeatable read");
    let pool = binding("definition-race");
    let initial = definition(
        &pool,
        ValueDomain::Integer,
        vec![entry(1, AssignmentMode::Automatic)],
    );
    seed(&store, &initial, &[Entries::Value(1.into())]).await;
    let mut first = initial.clone();
    first.previous_revision = Some("v1".to_string());
    first.eligibility_revision = "v2-a".to_string();
    first.eligibility.push(entry(2, AssignmentMode::Automatic));
    let mut second = first.clone();
    second.eligibility_revision = "v2-b".to_string();
    second.eligibility[1] = entry(3, AssignmentMode::Automatic);

    let mut gate = database.begin().await.expect("definition insertion gate");
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .expect("gate PID");
    sqlx::query("LOCK TABLE provider_definition IN SHARE MODE")
        .execute(&mut *gate)
        .await
        .expect("block definition INSERT");
    let first_task = {
        let store = store.clone();
        let first = first.clone();
        tokio::spawn(async move { store.define(&first).await })
    };
    let first_pid =
        wait_for_blocked_query(&database, gate_pid, "INSERT INTO provider_definition").await;
    let second_task = {
        let store = store.clone();
        tokio::spawn(async move { store.define(&second).await })
    };
    wait_for_blocked_query(&database, first_pid, "pg_advisory_xact_lock").await;
    gate.commit().await.expect("release first definition");
    first_task
        .await
        .expect("first task")
        .expect("first successor");
    assert_eq!(
        rejection(
            second_task
                .await
                .expect("second task")
                .expect_err("stale successor")
        )
        .code(),
        Code::FailedPrecondition
    );
    let history: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT request FROM provider_definition ORDER BY sequence")
            .fetch_all(&database)
            .await
            .expect("read committed revisions");
    assert_eq!(history, [initial.encode_to_vec(), first.encode_to_vec()]);
    store.close().await.expect("close provider store");
}

/// Failure of the second write must roll back the saved success as well as its
/// reservation. Retrying that same request remains possible after storage recovers.
#[sqlx::test(migrations = "./migrations")]
async fn reservation_write_failure_rolls_back_the_complete_attempt(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("rollback");
    seed_integer_value(&store, &pool, 7, AssignmentMode::Automatic).await;
    // The provider history INSERT succeeds before this constraint rejects the
    // reservation INSERT, exposing any accidental intermediate commit.
    sqlx::query(
        "ALTER TABLE provider_reservation ADD CONSTRAINT reject_fixture_insert CHECK (false)",
    )
    .execute(&database)
    .await
    .expect("inject reservation failure");
    let request = request(&pool, "retry-after-database-error");
    let error = store
        .allocate(&request)
        .await
        .expect_err("reservation constraint");
    let PostgresResourcePoolError::Database(sqlx::Error::Database(error)) = error else {
        panic!("expected reservation CHECK failure, received {error}");
    };
    assert_eq!(error.code().as_deref(), Some("23514"));
    assert_eq!(error.constraint(), Some("reject_fixture_insert"));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM provider_operation), (SELECT count(*) FROM provider_reservation)")
        .fetch_one(&database).await.expect("inspect rolled-back attempt");
    assert_eq!(counts, (0, 0));
    sqlx::query("ALTER TABLE provider_reservation DROP CONSTRAINT reject_fixture_insert")
        .execute(&database)
        .await
        .expect("restore storage");
    let allocation = store
        .allocate(&request)
        .await
        .expect("retry original request");
    assert_reservation(&database, &request, &allocation).await;
}

/// Request IDs belong to authorities, while value exclusivity belongs to the
/// physical pool. Identical request IDs on other authorities remain independent.
#[sqlx::test(migrations = "./migrations")]
async fn authority_and_pool_namespaces_remain_independent(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let cases = [
        // These identities would collide if hashed without length delimiters.
        ("a", "one", "bc"),
        ("ab", "one", "c"),
        // The same request ID and pool name remain independent across authorities.
        ("ax", "one", "bc"),
        // A second pool under the same authority may independently reserve value 7.
        ("a", "two", "other-request"),
    ];
    for (authority, name, request_id) in cases {
        let mut pool = binding(name);
        pool.authority_id = authority.to_string();
        seed_integer_value(&store, &pool, 7, AssignmentMode::Automatic).await;
        let request = request(&pool, request_id);
        let allocation = store
            .allocate(&request)
            .await
            .expect("independent namespace");
        assert_reservation(&database, &request, &allocation).await;
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_reservation")
        .fetch_one(&database)
        .await
        .expect("independent reservation count");
    assert_eq!(count, 4);
}

/// Inventory replay cannot replace installed values, and a valid definition over
/// empty inventory acknowledges eligibility without manufacturing capacity.
#[sqlx::test(migrations = "./migrations")]
async fn inventory_is_immutable_and_can_be_empty(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    for (name, inventory) in [
        // A nonempty pool exposes accidental replacement by replay.
        ("populated", vec![Entries::Value(7.into())]),
        // Empty inventory remains distinct from an unserved provider pool.
        ("empty", vec![]),
    ] {
        let pool = binding(name);
        store
            .create_pool(
                &pool.authority_id,
                &pool.pool_id,
                ValueDomain::Integer,
                &inventory,
            )
            .await
            .expect("install inventory");
        store
            .create_pool(
                &pool.authority_id,
                &pool.pool_id,
                ValueDomain::Integer,
                &inventory,
            )
            .await
            .expect("identical inventory replay");
        assert_eq!(
            rejection(
                store
                    .create_pool(
                        &pool.authority_id,
                        &pool.pool_id,
                        ValueDomain::Integer,
                        &[Entries::Value(8.into())]
                    )
                    .await
                    .expect_err("replacement inventory")
            )
            .code(),
            Code::AlreadyExists
        );
        let mut definition = definition(
            &pool,
            ValueDomain::Integer,
            vec![Eligibility {
                assignment_mode: AssignmentMode::Automatic as i32,
                entries: None,
            }],
        );
        assert_eq!(
            rejection(
                store
                    .define(&definition)
                    .await
                    .expect_err("invalid definition")
            )
            .code(),
            Code::InvalidArgument
        );
        definition.eligibility[0] = entry(7, AssignmentMode::Automatic);
        store
            .define(&definition)
            .await
            .expect("corrected definition keeps its revision");
        let result = store.allocate(&request(&pool, name)).await;
        if inventory.is_empty() {
            assert_eq!(
                rejection(result.expect_err("empty inventory")).code(),
                Code::ResourceExhausted
            );
        } else {
            assert_eq!(
                result.expect("original inventory retained").value,
                Some(7.into())
            );
        }
    }
}

/// Corrupt inventory must not save an undefined-revision rejection. Repairing
/// storage and defining that revision must leave the original request usable.
#[sqlx::test(migrations = "./migrations")]
async fn corrupt_inventory_precedes_undefined_revision(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("corrupt-inventory");
    store
        .create_pool(
            &pool.authority_id,
            &pool.pool_id,
            ValueDomain::Integer,
            &[Entries::Value(7.into())],
        )
        .await
        .expect("install inventory without a definition");
    let pool_key = identity_key(&["pool", &pool.authority_id, &pool.pool_id]);
    let inventory: Vec<Vec<u8>> =
        sqlx::query_scalar("SELECT inventory FROM provider_pool WHERE pool_key = $1")
            .bind(&pool_key)
            .fetch_one(&database)
            .await
            .expect("retain valid inventory");

    // Break the stored protobuf while the requested revision is still absent.
    sqlx::query("UPDATE provider_pool SET inventory = $1 WHERE pool_key = $2")
        .bind(vec![vec![0xffu8]])
        .bind(&pool_key)
        .execute(&database)
        .await
        .expect("corrupt inventory encoding");
    let request = request(&pool, "retry-after-repair");
    assert!(matches!(
        store.allocate(&request).await,
        Err(PostgresResourcePoolError::Decode(_))
    ));
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM provider_operation),
                (SELECT count(*) FROM provider_reservation)",
    )
    .fetch_one(&database)
    .await
    .expect("verify no durable caller failure");
    assert_eq!(counts, (0, 0));

    // The same immutable request can succeed after storage and eligibility are ready.
    sqlx::query("UPDATE provider_pool SET inventory = $1 WHERE pool_key = $2")
        .bind(inventory)
        .bind(&pool_key)
        .execute(&database)
        .await
        .expect("restore inventory");
    store
        .define(&definition(
            &pool,
            ValueDomain::Integer,
            vec![entry(7, AssignmentMode::Automatic)],
        ))
        .await
        .expect("define requested revision");
    let assignment = store
        .allocate(&request)
        .await
        .expect("retry original request");
    assert_eq!(assignment.value, Some(7.into()));
    assert_reservation(&database, &request, &assignment).await;
}

/// Malformed records encountered during selection or replay are infrastructure
/// errors, not the valid caller's permanent rejection.
#[sqlx::test(migrations = "./migrations")]
async fn malformed_records_do_not_poison_request_history(database: PgPool) {
    let store = PostgresResourcePool {
        database: database.clone(),
    };
    let pool = binding("malformed-storage");
    seed(
        &store,
        &definition(
            &pool,
            ValueDomain::Integer,
            vec![
                entry(1, AssignmentMode::Automatic),
                entry(2, AssignmentMode::Automatic),
            ],
        ),
        &[Entries::Value(1.into()), Entries::Value(2.into())],
    )
    .await;
    let original = request(&pool, "existing");
    let allocation = store
        .allocate(&original)
        .await
        .expect("existing reservation");
    let original_key = identity_key(&["operation", &pool.authority_id, "existing"]);
    let wrong_domain = Value::from(Ipv4Addr::LOCALHOST).encode_to_vec();
    sqlx::query("UPDATE provider_reservation SET value = $1 WHERE request_key = $2")
        .bind(wrong_domain)
        .bind(&original_key)
        .execute(&database)
        .await
        .expect("corrupt stored value");
    let fresh = request(&pool, "after-corruption");
    assert!(matches!(
        store.allocate(&fresh).await,
        Err(PostgresResourcePoolError::InvalidRecord(_))
    ));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_operation")
        .fetch_one(&database)
        .await
        .expect("check failure was not persisted");
    assert_eq!(count, 1);
    sqlx::query("UPDATE provider_reservation SET value = $1 WHERE request_key = $2")
        .bind(
            allocation
                .value
                .as_ref()
                .expect("original value")
                .encode_to_vec(),
        )
        .bind(&original_key)
        .execute(&database)
        .await
        .expect("repair stored value");
    let recovered = store
        .allocate(&fresh)
        .await
        .expect("same request after repair");
    assert_reservation(&database, &fresh, &recovered).await;

    let saved = OperationStatus {
        state: Some(State::Allocated(allocation.clone())),
    }
    .encode_to_vec();
    sqlx::query("UPDATE provider_operation SET result = $1 WHERE request_key = $2")
        .bind(
            OperationStatus {
                state: Some(State::Allocated(Allocation::default())),
            }
            .encode_to_vec(),
        )
        .bind(&original_key)
        .execute(&database)
        .await
        .expect("corrupt saved assignment");
    assert!(matches!(
        store.allocate(&original).await,
        Err(PostgresResourcePoolError::InvalidRecord(_))
    ));
    sqlx::query("UPDATE provider_operation SET result = $1 WHERE request_key = $2")
        .bind(saved)
        .bind(&original_key)
        .execute(&database)
        .await
        .expect("restore saved assignment");
    assert_eq!(
        store
            .allocate(&original)
            .await
            .expect("original replay after repair"),
        allocation
    );
}

/// Expiring a blocked attempt releases its SQL locks and pool permit without
/// saving a permanent failure, so the original request can retry successfully.
#[sqlx::test(migrations = "./migrations")]
async fn interrupted_database_attempt_releases_its_session(database: PgPool) {
    let store = PostgresResourcePool::connect(database.connect_options().as_ref().clone())
        .await
        .expect("connect provider");
    let pool = binding("interrupted");
    seed_integer_value(&store, &pool, 7, AssignmentMode::Automatic).await;
    let request = request(&pool, "retry-after-deadline");

    // Stall after taking the provider pool lock, before either durable write can
    // commit. Observing the INSERT proves the deadline interrupts actual SQL.
    let mut gate = database.begin().await.expect("history insertion gate");
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .expect("gate PID");
    sqlx::query("LOCK TABLE provider_operation IN SHARE MODE")
        .execute(&mut *gate)
        .await
        .expect("block operation INSERT");
    let task = {
        let store = store.clone();
        let request = request.clone();
        tokio::spawn(async move { store.allocate(&request).await })
    };
    let operation_pid =
        wait_for_blocked_query(&database, gate_pid, "INSERT INTO provider_operation").await;
    tokio::time::pause();
    tokio::time::advance(super::DATABASE_TIMEOUT).await;
    let interrupted = task.await;
    tokio::time::resume();
    assert!(matches!(
        interrupted.expect("allocation task"),
        Err(PostgresResourcePoolError::DeadlineExceeded)
    ));
    gate.commit().await.expect("release INSERT gate");

    // The expired session must disappear instead of returning an uncertain
    // transaction to the reusable pool. Retry also proves its pool lock is gone.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE pid = $1)")
                    .bind(operation_pid)
                    .fetch_one(&database)
                    .await
                    .expect("expired session");
            if !exists && store.database.size() as usize == store.database.num_idle() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("discard expired provider session");
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM provider_operation), (SELECT count(*) FROM provider_reservation)")
        .fetch_one(&database).await.expect("inspect interrupted attempt");
    assert_eq!(counts, (0, 0));
    let allocation = store.allocate(&request).await.expect("retry same request");
    assert_reservation(&database, &request, &allocation).await;
    store.close().await.expect("close provider store");
}

/// Failed and cancelled migrations must close their dedicated sessions, because
/// SQLx's migration lock otherwise survives an early exit on a reused connection.
#[sqlx::test(migrations = "./migrations")]
async fn interrupted_migrations_release_their_session_lock(database: PgPool) {
    // Read the exact cap independently of scheduling allowances in the lock
    // probe below. Disabled and longer settings cap at five seconds; active DDL
    // retains the operator's statement timeout.
    for (configured, expected) in [
        // A disabled operator timeout must acquire the migration limit.
        ("0", "5s"),
        // An existing longer timeout must not extend lock waits or idle sessions.
        ("20s", "5s"),
        // The operator's shorter timeout remains authoritative.
        ("1s", "1s"),
    ] {
        let options = database.connect_options().as_ref().clone().options([
            ("lock_timeout", configured),
            ("idle_session_timeout", configured),
            ("idle_in_transaction_session_timeout", configured),
            ("statement_timeout", "0"),
        ]);
        let mut connection = PgConnection::connect_with(&options)
            .await
            .expect("migration timeout session");
        super::prepare_migration_connection(&mut connection)
            .await
            .expect("prepare production migration session");
        let actual: (String, String, String, String) = sqlx::query_as(
            "SELECT current_setting('lock_timeout'), current_setting('idle_session_timeout'),
                    current_setting('idle_in_transaction_session_timeout'),
                    current_setting('statement_timeout')",
        )
        .fetch_one(&mut connection)
        .await
        .expect("effective migration session timeouts");
        connection.close().await.expect("close timeout session");
        assert_eq!(
            (
                actual.0.as_str(),
                actual.1.as_str(),
                actual.2.as_str(),
                actual.3.as_str()
            ),
            (expected, expected, expected, "0"),
            "configured {configured}"
        );
    }

    // A checksum mismatch returns after SQLx acquires its session advisory lock.
    let checksum: Vec<u8> = sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations")
        .fetch_one(&database)
        .await
        .expect("original migration checksum");
    sqlx::query("UPDATE _sqlx_migrations SET checksum = $1")
        .bind(vec![0_u8])
        .execute(&database)
        .await
        .expect("inject checksum mismatch");
    let connection = PgConnection::connect_with(database.connect_options().as_ref())
        .await
        .expect("failed migration connection");
    assert!(matches!(
        migrate(connection).await,
        Err(PostgresResourcePoolError::Migration(
            sqlx::migrate::MigrateError::VersionMismatch(_)
        ))
    ));
    sqlx::query("UPDATE _sqlx_migrations SET checksum = $1")
        .bind(checksum)
        .execute(&database)
        .await
        .expect("restore checksum");
    let connection = PgConnection::connect_with(database.connect_options().as_ref())
        .await
        .expect("retry migration connection");
    tokio::time::timeout(Duration::from_secs(5), migrate(connection))
        .await
        .expect("failed migration released session lock")
        .expect("retry after failure");

    // Block a history read after the advisory lock is held, then drop the whole
    // migration future. A different session must be able to migrate afterward.
    let mut gate = database.begin().await.expect("migration history gate");
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await
        .expect("gate PID");
    sqlx::query("LOCK TABLE _sqlx_migrations IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await
        .expect("block migration history");
    // Disable unrelated server deadlines and socket liveness checks. Only the
    // migrator's lock cap should let PostgreSQL finish this abandoned statement.
    let uncapped_options = database.connect_options().as_ref().clone().options([
        ("statement_timeout", "0"),
        ("lock_timeout", "0"),
        ("client_connection_check_interval", "0"),
    ]);
    let connection = PgConnection::connect_with(&uncapped_options)
        .await
        .expect("cancelled migration connection");
    {
        let migration = migrate(connection);
        tokio::pin!(migration);
        tokio::select! {
            result = &mut migration => panic!("migration completed before cancellation: {result:?}"),
            _ = wait_for_blocked_query(&database, gate_pid, "_sqlx_migrations") => {}
        }
        // Leaving this scope drops the still-pending migration and owned session.
    }
    // Keep the history gate held while probing only the migration advisory lock.
    // Releasing the gate first would hide an abandoned server-side lock wait.
    let mut observer = PgConnection::connect_with(&uncapped_options)
        .await
        .expect("independent migration lock observer");
    tokio::time::timeout(
        super::MIGRATION_WAIT_TIMEOUT + Duration::from_secs(5),
        observer.lock(),
    )
    .await
    .expect("cancelled migration releases its advisory lock")
    .expect("acquire released migration lock");
    observer
        .unlock()
        .await
        .expect("release observed advisory lock");
    observer
        .close()
        .await
        .expect("close advisory lock observer");

    // A shorter operator lock timeout must beat the migration's five-second cap,
    // even though the history table remains locked by the same transaction.
    let shorter_options = uncapped_options.options([("lock_timeout", "1s")]);
    let connection = PgConnection::connect_with(&shorter_options)
        .await
        .expect("shorter operator lock timeout connection");
    let error = tokio::time::timeout(Duration::from_secs(3), migrate(connection))
        .await
        .expect("preserve shorter operator lock timeout")
        .expect_err("history gate must block migration");
    let PostgresResourcePoolError::Migration(sqlx::migrate::MigrateError::Execute(
        sqlx::Error::Database(error),
    )) = error
    else {
        panic!("expected migration lock timeout, received {error}");
    };
    assert_eq!(error.code().as_deref(), Some("55P03"));
    gate.commit().await.expect("release history gate");
    let connection = PgConnection::connect_with(database.connect_options().as_ref())
        .await
        .expect("post-cancellation migration connection");
    tokio::time::timeout(Duration::from_secs(5), migrate(connection))
        .await
        .expect("cancelled migration released session lock")
        .expect("retry after cancellation");
}

/// Sessions idle between statements or before committing migration DDL must lose
/// their SQLx advisory lock through a server timeout while the client stays open.
#[sqlx::test(migrations = "./migrations")]
async fn idle_migration_session_releases_its_advisory_lock(database: PgPool) {
    let options = database.connect_options().as_ref().clone().options([
        ("statement_timeout", "0"),
        ("lock_timeout", "0"),
        ("idle_session_timeout", "0"),
        ("idle_in_transaction_session_timeout", "0"),
        ("client_connection_check_interval", "0"),
    ]);
    for (scenario, in_transaction, setting, expected_state) in [
        (
            "between migration statements",
            false,
            "idle_session_timeout",
            "idle",
        ),
        (
            "before migration commit",
            true,
            "idle_in_transaction_session_timeout",
            "idle in transaction",
        ),
    ] {
        let mut observer = PgConnection::connect_with(&options)
            .await
            .expect("idle migration lock observer");
        let mut connection = PgConnection::connect_with(&options)
            .await
            .expect("idle migration session");
        super::prepare_migration_connection(&mut connection)
            .await
            .expect("prepare production migration session");
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut connection)
            .await
            .expect("idle session PID");
        connection.lock().await.expect("hold SQLx migration lock");
        if in_transaction {
            sqlx::query("BEGIN")
                .execute(&mut connection)
                .await
                .expect("begin migration transaction");
            sqlx::query("CREATE TEMPORARY TABLE idle_migration_fixture (value integer)")
                .execute(&mut connection)
                .await
                .expect("apply DDL without committing");
        }

        {
            let lock = observer.lock();
            tokio::pin!(lock);
            tokio::select! {
                result = &mut lock => panic!("{scenario}: migration lock was not held: {result:?}"),
                _ = wait_for_blocked_query(&database, pid, "pg_advisory_lock") => {}
            }
            let state: String =
                sqlx::query_scalar("SELECT state FROM pg_stat_activity WHERE pid = $1")
                    .bind(pid)
                    .fetch_one(&database)
                    .await
                    .expect("observe idle migration state");
            assert_eq!(state, expected_state, "{scenario}");
            // Shorten only after observing contention and the intended idle state,
            // without dropping the holder, rolling back or committing its DDL.
            sqlx::query("SELECT set_config($1, '100ms', false)")
                .bind(setting)
                .execute(&mut connection)
                .await
                .expect("shorten observed idle wait");
            tokio::time::timeout(Duration::from_secs(3), &mut lock)
                .await
                .unwrap_or_else(|error| {
                    panic!("{scenario}: server did not release the lock: {error}")
                })
                .expect("acquire released migration lock");
        }
        observer.unlock().await.expect("release observed lock");
        observer
            .close()
            .await
            .expect("close migration lock observer");
        // The holder remains owned until the observer proves server-side release.
        drop(connection);
    }
}

/// A runtime role can reserve and replay in the configured schema using only
/// lifecycle grants, without permission to install or replace provider inventory.
#[sqlx::test(migrations = false)]
async fn runtime_role_needs_no_schema_ownership(
    database: PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query("CREATE SCHEMA provider")
        .execute(&database)
        .await?;
    let options = database
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", "provider")]);
    migrate(PgConnection::connect_with(&options).await?).await?;
    let pool = binding("restricted-role");
    let owner = PostgresResourcePool::connect(options.clone()).await?;
    let seeded = owner
        .create_pool(
            &pool.authority_id,
            &pool.pool_id,
            ValueDomain::Integer,
            &[Entries::Value(7.into())],
        )
        .await;
    let closed = owner.close().await;
    seeded?;
    closed?;
    // Identifiers cannot be bound. This local UUID uses only ASCII hex after a
    // fixed prefix, so the role statements below have no caller-controlled SQL.
    let runtime_role = format!("provider_test_{}", Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {runtime_role} NOLOGIN"
    )))
    .execute(&database)
    .await?;
    let proof = async {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT USAGE ON SCHEMA provider TO {runtime_role}"
        )))
        .execute(&database)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT SELECT ON provider.provider_pool,
            provider.provider_definition, provider.provider_operation,
            provider.provider_reservation TO {runtime_role}"
        )))
        .execute(&database)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT INSERT ON provider.provider_definition, provider.provider_operation,
            provider.provider_reservation TO {runtime_role}"
        )))
        .execute(&database)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT UPDATE ON provider.provider_operation TO {runtime_role}"
        )))
        .execute(&database)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT DELETE ON provider.provider_reservation TO {runtime_role}"
        )))
        .execute(&database)
        .await?;
        let store =
            PostgresResourcePool::connect(options.options([("role", runtime_role.as_str())]))
                .await?;
        let operations = async {
            let actual_role: String = sqlx::query_scalar("SELECT current_user")
                .fetch_one(&store.database)
                .await?;
            store
                .define(&definition(
                    &pool,
                    ValueDomain::Integer,
                    vec![entry(7, AssignmentMode::Automatic)],
                ))
                .await?;
            let request = request(&pool, "restricted-attempt");
            let allocation = store.allocate(&request).await?;
            let replayed = store.allocate(&request).await?;
            let operation = allocation
                .operation
                .as_ref()
                .ok_or("allocated operation is missing")?;
            let released = store
                .release(&carbide_resource_pool_api::v1::ReleaseRequest {
                    pool: operation.pool.clone(),
                    allocation_id: allocation.allocation_id.clone(),
                    owner: operation.owner.clone(),
                })
                .await?;
            let cancelled = store
                .cancel(&carbide_resource_pool_api::v1::OperationIdentity {
                    pool: Some(pool),
                    request_id: "restricted-cancellation".to_string(),
                })
                .await?;
            // Prove that successful allocation did not depend on owner-level
            // privileges accidentally inherited by the runtime connection.
            let ddl = sqlx::query("CREATE TABLE provider.forbidden (value INTEGER)")
                .execute(&store.database)
                .await;
            let definition_update = sqlx::query("UPDATE provider_definition SET request = request")
                .execute(&store.database)
                .await;
            let inventory_insert = sqlx::query(
                "INSERT INTO provider_pool (pool_key, authority_id, pool_id, value_domain, inventory)
                 VALUES ($1, 'test-provider', 'forbidden', 1, ARRAY[]::bytea[])",
            )
            .bind(identity_key(&["pool", "test-provider", "forbidden"]))
            .execute(&store.database)
            .await;
            let inventory_update = sqlx::query("UPDATE provider_pool SET inventory = inventory")
                .execute(&store.database)
                .await;
            Ok::<_, Box<dyn std::error::Error>>((
                actual_role,
                allocation,
                replayed,
                released,
                cancelled,
                [
                    ("schema creation", ddl),
                    ("definition replacement", definition_update),
                    ("inventory insertion", inventory_insert),
                    ("inventory replacement", inventory_update),
                ],
            ))
        }
        .await;
        let closed = store.close().await;
        let observations = operations?;
        closed?;
        Ok::<_, Box<dyn std::error::Error>>(observations)
    }
    .await;
    // Roles are cluster-wide, unlike the disposable test database. Remove all
    // grants and the role even when the proof returns an operational error.
    let grants_cleanup = sqlx::query(sqlx::AssertSqlSafe(format!("DROP OWNED BY {runtime_role}")))
        .execute(&database)
        .await;
    let role_cleanup = sqlx::query(sqlx::AssertSqlSafe(format!("DROP ROLE {runtime_role}")))
        .execute(&database)
        .await;
    let (actual_role, allocation, replayed, released, cancelled, denied_writes) = proof?;
    grants_cleanup?;
    role_cleanup?;
    assert_eq!(actual_role, runtime_role);
    assert_eq!(allocation.value, Some(7.into()));
    assert_eq!(replayed, allocation);
    assert!(released);
    assert!(matches!(cancelled.state, Some(State::Cancelled(_))));
    for (operation, result) in denied_writes {
        assert_eq!(
            result
                .expect_err(operation)
                .as_database_error()
                .and_then(|error| error.code())
                .as_deref(),
            Some("42501"),
            "{operation}"
        );
    }
    Ok(())
}

/// A committed allocation survives a stalled return callback, while the bounded
/// cleanup releases its only pool permit and healthy returns keep their session.
#[sqlx::test(migrations = "./migrations")]
async fn acknowledged_attempt_bounds_connection_return(database: PgPool) {
    let pool = binding("stalled-return");
    seed(
        &PostgresResourcePool {
            database: database.clone(),
        },
        &definition(
            &pool,
            ValueDomain::Integer,
            vec![
                entry(7, AssignmentMode::Automatic),
                entry(8, AssignmentMode::Automatic),
            ],
        ),
        &[Entries::Value(7.into()), Entries::Value(8.into())],
    )
    .await;
    let stall_next_return = Arc::new(AtomicBool::new(false));
    let return_entered = Arc::new(Notify::new());
    let store = PostgresResourcePool {
        database: PgPoolOptions::new()
            .max_connections(1)
            .after_release({
                let stall_next_return = stall_next_return.clone();
                let return_entered = return_entered.clone();
                move |_, _| {
                    let stall_next_return = stall_next_return.clone();
                    let return_entered = return_entered.clone();
                    Box::pin(async move {
                        if stall_next_return.swap(false, Ordering::SeqCst) {
                            return_entered.notify_one();
                            // Pause SQLx's return future at its callback
                            // boundary. This does not inject a network failure.
                            std::future::pending::<()>().await;
                        }
                        Ok(true)
                    })
                }
            })
            .connect_with(database.connect_options().as_ref().clone())
            .await
            .expect("single-connection provider pool"),
    };
    let mut initial = store
        .database
        .acquire()
        .await
        .expect("initial provider session");
    let original_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *initial)
        .await
        .expect("initial backend PID");
    initial.return_to_pool().await;

    // Successful work and a definite replay conflict both return the connection.
    let healthy_request = request(&pool, "healthy-return");
    let healthy = store
        .allocate(&healthy_request)
        .await
        .expect("healthy allocation");
    assert_reservation(&database, &healthy_request, &healthy).await;
    let mut conflicting = healthy_request.clone();
    conflicting.requested_value = Some(8.into());
    assert_eq!(
        rejection(
            store
                .allocate(&conflicting)
                .await
                .expect_err("reject changed replay inputs")
        )
        .code(),
        Code::AlreadyExists
    );
    let mut reused = store
        .database
        .acquire()
        .await
        .expect("healthy session returned");
    let reused_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *reused)
        .await
        .expect("reused backend PID");
    assert_eq!(reused_pid, original_pid);
    // Await this test-owned return before arming the hook for the next allocation.
    reused.return_to_pool().await;

    stall_next_return.store(true, Ordering::SeqCst);
    let stalled_request = request(&pool, "commit-before-return-stall");
    let allocation = store
        .allocate(&stalled_request)
        .await
        .expect("acknowledged allocation");
    tokio::time::timeout(Duration::from_secs(5), return_entered.notified())
        .await
        .expect("acknowledged attempt reaches the return hook");
    assert_reservation(&database, &stalled_request, &allocation).await;

    // Expiring cleanup must not rewrite an already acknowledged success. Its
    // abandoned callback must relinquish the sole permit for the next operation.
    tokio::time::pause();
    tokio::time::advance(super::DATABASE_TIMEOUT).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.database.size() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed-out return releases the pool permit");
    let mut replacement = store
        .database
        .acquire()
        .await
        .expect("replacement provider session");
    let replacement_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *replacement)
        .await
        .expect("replacement backend PID");
    assert_ne!(replacement_pid, original_pid);
    replacement.return_to_pool().await;
    assert_eq!(
        store
            .allocate(&stalled_request)
            .await
            .expect("replay acknowledged result"),
        allocation
    );
    assert_reservation(&database, &stalled_request, &allocation).await;
    store
        .close()
        .await
        .expect("close provider after return timeout");
}

/// Valid stored inventory and definition messages must honor the same attempt
/// deadline before their synchronous decoding and validation consume more work.
#[test]
fn stored_declaration_validation_observes_expired_deadline() {
    let pool = binding("decode-deadline");
    let eligibility = entry(7, AssignmentMode::Automatic);
    let definition = definition(&pool, ValueDomain::Integer, vec![eligibility.clone()]);
    let stored_pool = super::StoredPool {
        authority_id: pool.authority_id.clone(),
        pool_id: pool.pool_id.clone(),
        value_domain: ValueDomain::Integer as i32,
        inventory: vec![eligibility.encode_to_vec()],
    };
    let binding_key = identity_key(&["binding", &pool.authority_id, &pool.binding_id]);
    let stored_definition = || super::StoredDefinition {
        pool_key: identity_key(&["pool", &pool.authority_id, &pool.pool_id]),
        revision_key: identity_key(&[&definition.eligibility_revision]),
        request: definition.encode_to_vec(),
    };
    // Establish valid fixtures so a malformed-record error cannot stand in for
    // the expired-deadline behavior checked below.
    let future = Instant::now() + super::DATABASE_TIMEOUT;
    assert_eq!(
        stored_pool
            .validated_inventory(future)
            .expect("valid stored inventory"),
        [eligibility]
    );
    assert_eq!(
        stored_definition()
            .decode(&binding_key, future)
            .expect("valid stored definition"),
        definition
    );
    let expired = Instant::now() - Duration::from_millis(1);
    let cases = [
        // Inventory validation is a separate caller-side pass before selection.
        (
            "inventory",
            stored_pool.validated_inventory(expired).map(|_| ()),
        ),
        // Definition decoding also runs before the selector's own deadline checks.
        (
            "definition",
            stored_definition()
                .decode(&binding_key, expired)
                .map(|_| ()),
        ),
    ];
    for (name, result) in cases {
        assert!(
            matches!(result, Err(PostgresResourcePoolError::DeadlineExceeded)),
            "{name}: {result:?}"
        );
    }
}

/// Shutdown must return its deadline error while a permit is held, keep clones
/// closed to new work, and allow a later shutdown to finish after release.
#[sqlx::test(migrations = "./migrations")]
async fn shutdown_timeout_keeps_acquisition_closed(database: PgPool) {
    let store = PostgresResourcePool { database };
    let clone = store.clone();
    let mut held = store
        .database
        .acquire()
        .await
        .expect("hold shutdown permit");

    // Poll shutdown before advancing time so its timer and closed-pool state
    // are installed while this test still owns the permit it must await.
    tokio::time::pause();
    let shutdown = store.close();
    tokio::pin!(shutdown);
    std::future::poll_fn(|context| {
        assert!(std::future::Future::poll(shutdown.as_mut(), context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert!(clone.database.is_closed());
    tokio::time::advance(super::DATABASE_TIMEOUT).await;
    let result = shutdown.await;
    tokio::time::resume();
    assert!(matches!(
        result,
        Err(PostgresResourcePoolError::DeadlineExceeded)
    ));
    assert!(matches!(
        clone.database.acquire().await,
        Err(sqlx::Error::PoolClosed)
    ));

    // Returning the outstanding permit makes a repeated shutdown complete.
    held.return_to_pool().await;
    clone
        .close()
        .await
        .expect("retry shutdown after permit release");
}
