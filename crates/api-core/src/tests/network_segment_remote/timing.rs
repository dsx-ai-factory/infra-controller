// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Shared segment preparation time covers both provider work and registry reads.

use model::network_segment::{NewNetworkSegment, VLAN_ALLOCATION_SLOT, VNI_ALLOCATION_SLOT};
use model::resource_pool::{ResourcePool, ValueType};

use super::*;
use crate::CarbideError;
use crate::handlers::network_segment::{SEGMENT_COMPLETION_TIMEOUT, SegmentAllocations};
use crate::test_support::builder::TestApiBuilder;
use crate::tests::wait_for_blocked_query;

/// Make the same Admin request for each allocation preparation deadline.
fn segment() -> eyre::Result<NewNetworkSegment> {
    Ok(NewNetworkSegment::try_from(creation_request(
        NetworkSegmentId::new(),
        "segment-preparation-deadline",
    ))?)
}

/// Check the allocation phase and the status its caller receives.
fn assert_preparation_deadline(error: CarbideError) {
    assert!(
        matches!(
            error,
            CarbideError::ResourcePoolDeadlineExceeded {
                operation: "network segment allocation preparation",
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        tonic::Status::from(error).code(),
        tonic::Code::DeadlineExceeded
    );
}

/// Shutdown can interrupt the last routing-lock wait after this startup has saved its segment.
#[crate::sqlx_test]
async fn configured_segment_shutdown_interrupts_final_reconciliation(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |database| async move {
        let fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
        let api = &fixture.env.api;
        let mut networks = configured_networks()?;
        networks.remove("z-retry");
        // Only the final reconciliation uses this pool. Hold its connection until the
        // segment commits so the routing lock cannot block an earlier phase instead.
        let final_pool = PgPoolOptions::new().max_connections(1)
            .connect_with(fixture.env.pool.connect_options().as_ref().clone()).await?;
        let held = final_pool.acquire().await?;
        let mut startup = Box::pin(crate::db_init::create_initial_networks(api, &final_pool, &networks));
        let committed = async {
            while !db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await? {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<(), eyre::Report>(())
        };
        tokio::select! {
            result = &mut startup => panic!("startup bypassed the held connection: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(10), committed) => result??,
        }
        let mut blocker = fixture.env.pool.txn_begin().await?;
        db::tenant_prefix_overlap::lock_checks(&mut blocker).await?;
        let pid = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *blocker).await?;
        drop(held);
        tokio::select! {
            result = &mut startup => panic!("startup bypassed the held routing lock: {result:?}"),
            _ = wait_for_blocked_query(&fixture.env.pool, pid, "tenant_prefix_overlap:checks") => {},
        }
        api.cancel_token.cancel();
        let error = tokio::time::timeout(Duration::from_secs(2), startup).await?.unwrap_err();
        assert_eq!(tonic::Status::from(error).code(), Code::Cancelled);
        blocker.rollback().await?;
        let saved = db::network_segment::find_by_name(&fixture.env.pool, "a-completed").await?;
        assert_eq!(receipt(&fixture, saved.id, VLAN_ALLOCATION_SLOT).await?.state, AllocationState::Attached);
        final_pool.close().await;
        fixture.stop().await
    }).await
}

/// A second Admin create can pass admission while the winner holds a reservation.
/// Its duplicate-ID status depends on whether the winner has committed the segment.
#[crate::sqlx_test]
async fn remote_segment_owner_slot_only_reports_a_committed_duplicate(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |db| {
        check_duplicate_during_preparation(db, DuplicateConflict::Id)
    })
    .await
}

/// After a same-prefix winner commits, the provider-slot conflict must surface
/// the same overlap as admission without changing the winner's assignments.
#[crate::sqlx_test]
async fn remote_segment_owner_slot_reports_overlap_for_a_committed_prefix(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |db| {
        check_duplicate_during_preparation(db, DuplicateConflict::SegmentPrefix)
    })
    .await
}

/// A VPC prefix committed while the provider was busy takes precedence over
/// the duplicate ID for an attached create, just as it does at admission.
#[crate::sqlx_test]
async fn remote_segment_owner_slot_rechecks_vpc_prefix_admission(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |db| {
        check_duplicate_during_preparation(db, DuplicateConflict::VpcPrefix)
    })
    .await
}

#[derive(Clone, Copy, PartialEq)]
enum DuplicateConflict {
    Id,
    SegmentPrefix,
    VpcPrefix,
}

/// Park the competing RPC at its binding lookup so the winning RPC can commit
/// after both pass admission and before the competitor reads the owner slot.
async fn check_duplicate_during_preparation(
    database: PgPool,
    conflict: DuplicateConflict,
) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS).await?;
    let api = fixture.env.api.clone();
    let vpc_id = if conflict == DuplicateConflict::VpcPrefix {
        create_fixture_tenant(&fixture.env, FIXTURE_TENANT_ORG_ID).await?;
        create_admin_target(&fixture, "conflict-vpc").await?.id
    } else {
        None
    };
    let id = NetworkSegmentId::new();
    let pause = &fixture.provider.allocate_pause;
    pause.pause_next.store(true, Ordering::SeqCst);
    let winner = api.create_network_segment(Request::new(creation_request(id, "winning-admin")));
    tokio::pin!(winner);
    tokio::select! {
        result = &mut winner => panic!("winner finished before its VLAN reservation: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
    }

    // The first competing call sees a pending VLAN. The stored prefix only
    // participates in admission after the winner commits.
    let mut request = creation_request(id, "competing-admin");
    match conflict {
        DuplicateConflict::Id => {
            request.prefixes[0].prefix = "203.0.113.0/24".into();
            request.prefixes[0].gateway = Some("203.0.113.1".into());
        }
        DuplicateConflict::SegmentPrefix => {}
        DuplicateConflict::VpcPrefix => {
            request.vpc_id = vpc_id;
            request.prefixes[0].prefix = "192.0.4.0/26".into();
            request.prefixes[0].gateway = Some("192.0.4.1".into());
        }
    }
    let pending = api
        .create_network_segment(Request::new(request.clone()))
        .await
        .unwrap_err();
    assert_eq!(pending.code(), Code::FailedPrecondition, "{pending}");
    assert!(pending.message().contains(&id.to_string()));
    assert!(pending.message().contains(VLAN_ALLOCATION_SLOT));
    assert_eq!(segment_rows(&fixture, id).await?, 0);

    let mut gate = fixture.env.pool.txn_begin().await?;
    sqlx::query("LOCK TABLE resource_pool_binding IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await?;
    let pid = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    let competitor = api.create_network_segment(Request::new(request));
    tokio::pin!(competitor);
    tokio::select! {
        result = &mut competitor => panic!("competitor bypassed the binding lookup: {result:?}"),
        _ = wait_for_blocked_queries(&fixture.env.pool, pid, "resource_pool_binding", 1) => {}
    }
    gate.commit().await?;
    // Poll only the winner until its segment and both assignments are visible.
    pause.resume.notify_one();
    assert_eq!(winner.await?.into_inner().id, Some(id));
    if conflict == DuplicateConflict::VpcPrefix {
        // The competitor passed admission with no parent. Its VPC now owns the
        // containing prefix, which the attached-segment RPC must reject.
        api.create_vpc_prefix(Request::new(forge::VpcPrefixCreationRequest {
            vpc_id,
            config: Some(forge::VpcPrefixConfig {
                prefix: "192.0.4.0/24".into(),
            }),
            metadata: Some(forge::Metadata {
                name: "new-parent".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await?;
    }
    let duplicate = competitor.await.unwrap_err();
    match conflict {
        DuplicateConflict::Id => {
            assert_eq!(duplicate.code(), Code::AlreadyExists, "{duplicate}");
            assert!(duplicate.message().contains(&id.to_string()));
        }
        DuplicateConflict::SegmentPrefix => {
            assert_eq!(duplicate.code(), Code::InvalidArgument);
            assert_eq!(duplicate.message(), "prefix overlaps with an existing one");
        }
        DuplicateConflict::VpcPrefix => {
            assert_eq!(duplicate.code(), Code::InvalidArgument, "{duplicate}");
            assert!(duplicate.message().contains("overlap"), "{duplicate}");
        }
    }
    assert_eq!(
        db::network_segment::find_by_name(&fixture.env.pool, "winning-admin")
            .await?
            .id,
        id
    );
    for slot in [VLAN_ALLOCATION_SLOT, VNI_ALLOCATION_SLOT] {
        assert_eq!(
            receipt(&fixture, id, slot).await?.state,
            AllocationState::Attached
        );
    }
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
    fixture.stop().await
}

/// Both provider grants are known before the final transaction waits. Its local
/// deadline must return and preserve cleanup while PostgreSQL is still blocked.
#[crate::sqlx_test]
async fn segment_final_attachment_deadline_cancels_both_grants(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |db| {
        check_interrupted_attachment(db, Interruption::LocalDeadline)
    })
    .await
}

/// Shutdown can also interrupt the final save. The caller must receive the
/// generated lookup ID and both unattached grants must be marked for cleanup.
#[crate::sqlx_test]
async fn segment_cancelled_attachment_returns_its_generated_id(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |db| {
        check_interrupted_attachment(db, Interruption::Shutdown)
    })
    .await
}

/// PostgreSQL can cancel a statement before Core's timer. The delivered status still carries the generated ID.
#[crate::sqlx_test]
async fn segment_statement_timeout_returns_its_generated_id(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(
        pool_options,
        options.options([("statement_timeout", "1s")]),
        |db| check_interrupted_attachment(db, Interruption::StatementTimeout),
    )
    .await
}

#[derive(Clone, Copy)]
enum Interruption {
    Shutdown,
    LocalDeadline,
    StatementTimeout,
}

/// Stall final attachment with both grants prepared. Each interruption has the same cleanup obligations.
async fn check_interrupted_attachment(
    database: PgPool,
    interruption: Interruption,
) -> eyre::Result<()> {
    let mut fixture = segment_fixture(database.clone(), &SEGMENT_POOLS).await?;
    if matches!(interruption, Interruption::StatementTimeout) {
        // Only the API queries use the short PostgreSQL timeout. TestEnv opens its own pool.
        Arc::get_mut(&mut fixture.env.api)
            .unwrap()
            .database_connection = database;
    }
    let api = fixture.env.api.clone();
    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    let mut request = creation_request(NetworkSegmentId::new(), "final-attachment-deadline");
    request.id = None;
    let creation = api.create_network_segment(Request::new(request));
    tokio::pin!(creation);
    tokio::select! {
        result = &mut creation => panic!("creation passed its paused VLAN: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
    }
    pause.pause_next.store(true, Ordering::SeqCst);
    pause.resume.notify_one();
    tokio::select! {
        result = &mut creation => panic!("creation passed its paused VNI: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
    }
    let mut blocker = fixture.env.pool.txn_begin().await?;
    db::tenant_prefix_overlap::lock_checks(&mut blocker).await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    assert_eq!(fixture.provider.local.provisioned_count(), 2);
    let final_save_started = std::time::Instant::now();
    pause.resume.notify_one();
    if !matches!(interruption, Interruption::StatementTimeout) {
        tokio::select! {
            result = &mut creation => panic!("final attachment bypassed its SQL blocker: {result:?}"),
            _ = wait_for_blocked_queries(&fixture.env.pool, blocker_pid, "tenant_prefix_overlap:checks", 1) => {},
        }
    }
    // Keep the SQL lock held so the observed error comes from shutdown or the
    // completion deadline. No segment write has begun at this wait.
    let expected = match interruption {
        Interruption::Shutdown => {
            api.cancel_token.cancel();
            Code::Cancelled
        }
        Interruption::LocalDeadline => {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(6)).await;
            tokio::time::resume();
            Code::DeadlineExceeded
        }
        Interruption::StatementTimeout => Code::DeadlineExceeded,
    };
    // This real-time bound is shorter than the API's own five-second deadline.
    let error = tokio::time::timeout(Duration::from_secs(4), creation)
        .await?
        .expect_err("interrupted completion must return while the SQL lock is held");
    if matches!(interruption, Interruption::LocalDeadline) {
        // Measure from before SQL could start. PostgreSQL needs five real seconds
        // to cancel this statement, even when the Tokio clock jumps ahead.
        assert!(final_save_started.elapsed() < Duration::from_secs(5));
    }
    assert_eq!(error.code(), expected);
    assert!(
        error
            .message()
            .contains("network segment creation completion"),
        "{error}"
    );
    // An unkeyed caller can look up the ID used for both reservations even
    // when the create response contains only the completion error.
    let id = generated_id_from_status(&error)?;
    assert_eq!(segment_rows(&fixture, id).await?, 0);
    for slot in [VLAN_ALLOCATION_SLOT, VNI_ALLOCATION_SLOT] {
        let cancelled = receipt(&fixture, id, slot).await?;
        assert_eq!(cancelled.state, AllocationState::CancelRequested);
        assert!(matches!(
            cancelled.source,
            AllocationSource::Remote {
                result: Some(AllocationResult::Allocated(_)),
                ..
            }
        ));
    }
    blocker.rollback().await?;
    for (pool, slot) in [(VLANID, VLAN_ALLOCATION_SLOT), (VNI, VNI_ALLOCATION_SLOT)] {
        let cancelled = receipt(&fixture, id, slot).await?;
        fixture
            .remote(pool)
            .reconcile(cancelled.allocation_id, &fixture.cancel)
            .await?;
    }
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    fixture.stop().await
}

/// Read the lookup ID as a caller receiving a completion error would.
fn generated_id_from_status(error: &tonic::Status) -> eyre::Result<NetworkSegmentId> {
    let mitigation = error
        .metadata()
        .get("nico-error-mitigation")
        .expect("lookup guidance")
        .to_str()?;
    assert!(mitigation.contains("Use this same segment ID if you retry."));
    Ok(mitigation
        .strip_prefix("Check whether network segment ")
        .and_then(|rest| rest.split_once(" was created before retrying."))
        .expect("interrupted completion includes the lookup ID")
        .0
        .parse()?)
}

/// A COMMIT already sent to PostgreSQL can succeed after shutdown interrupts the caller.
#[crate::sqlx_test]
async fn segment_interrupted_commit_preserves_the_generated_id_and_both_grants(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |pool| {
        check_interrupted_commit(pool, false)
    })
    .await
}

/// A connection failure at COMMIT keeps the database error and tells an omitted-ID caller what to look up.
#[crate::sqlx_test]
async fn segment_commit_connection_loss_returns_the_generated_id(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |pool| {
        check_interrupted_commit(pool, true)
    })
    .await
}

/// Stop at a deferred foreign key check to exercise both outcomes of an unconfirmed COMMIT.
async fn check_interrupted_commit(database: PgPool, disconnect: bool) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS).await?;
    let pool = &fixture.env.pool;
    // Only this isolated database has the extra constraint. It blocks COMMIT after both grants are attached.
    sqlx::raw_sql("CREATE TABLE test_segment_names (name text PRIMARY KEY);
        INSERT INTO test_segment_names SELECT DISTINCT name FROM network_segments;
        INSERT INTO test_segment_names VALUES ('interrupted-commit');
        ALTER TABLE network_segments ADD FOREIGN KEY (name) REFERENCES test_segment_names(name) DEFERRABLE INITIALLY DEFERRED;")
        .execute(pool).await?;
    let mut gate = pool.txn_begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid() FROM test_segment_names WHERE name = 'interrupted-commit' FOR UPDATE")
        .fetch_one(&mut *gate).await?;

    let api = fixture.env.api.clone();
    let mut request = creation_request(NetworkSegmentId::new(), "interrupted-commit");
    request.id = None;
    let creation = api.create_network_segment(Request::new(request));
    tokio::pin!(creation);
    let commit_pid = tokio::select! {
        result = &mut creation => panic!("segment create passed the blocked COMMIT: {result:?}"),
        pid = wait_for_blocked_query(pool, gate_pid, "COMMIT") => pid,
    };
    let saved: Vec<(uuid::Uuid, String)> = sqlx::query_as("SELECT allocation_id, owner_id FROM resource_pool_allocations WHERE binding_id IS NOT NULL AND state = 'pending' ORDER BY allocation_id")
        .fetch_all(pool).await?;
    assert_eq!(saved.len(), 2);

    if disconnect {
        // Losing this connection rolls back the blocked COMMIT. Core still cannot tell
        // an operator that it is safe to retry without looking up the generated ID.
        let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 5000)")
            .bind(commit_pid)
            .fetch_one(pool)
            .await?;
        assert!(terminated);
    } else {
        // Seeing cleanup wait behind COMMIT proves the caller stopped awaiting its result.
        api.cancel_token.cancel();
        tokio::select! {
            result = &mut creation => panic!("cleanup completed before releasing COMMIT: {result:?}"),
            _ = wait_for_blocked_query(pool, commit_pid, "UPDATE resource_pool_allocations") => {},
        }
    }
    gate.rollback().await?;
    let status = creation
        .await
        .expect_err("the caller did not receive commit confirmation");
    assert_eq!(
        status.code(),
        if disconnect {
            Code::Internal
        } else {
            Code::Cancelled
        },
        "{status}"
    );
    let id = generated_id_from_status(&status)?;
    let found = api
        .find_network_segments_by_ids(Request::new(forge::NetworkSegmentsByIdsRequest {
            network_segments_ids: vec![id],
            ..Default::default()
        }))
        .await?
        .into_inner()
        .network_segments;
    if disconnect {
        assert!(found.is_empty());
    } else {
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, Some(id));
    }
    let expected = if disconnect {
        AllocationState::CancelRequested
    } else {
        AllocationState::Attached
    };
    let mut original_ids = Vec::new();
    for slot in [VLAN_ALLOCATION_SLOT, VNI_ALLOCATION_SLOT] {
        let record = receipt(&fixture, id, slot).await?;
        assert_eq!(record.state, expected);
        original_ids.push((record.allocation_id, id.to_string()));
    }
    original_ids.sort();
    assert_eq!(original_ids, saved);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.provider.local.provisioned_count(), 2);
    fixture.stop().await
}

/// Cleanup inspection is secondary to the shortage. A stalled probe must stop
/// within its SQL phase budget, preserve that shortage, and release the name.
#[crate::sqlx_test]
async fn configured_cleanup_probe_deadline_preserves_the_shortage(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |database| {
        check_configured_sql_failure(database, SqlFailurePhase::CleanupProbe)
    })
    .await
}

/// If SQL stalls while checking the competing writer, startup still reports the original pool shortage.
#[crate::sqlx_test]
async fn configured_winner_recheck_deadline_preserves_the_shortage(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |database| {
        check_configured_sql_failure(database, SqlFailurePhase::WinnerRecheck)
    })
    .await
}

#[derive(PartialEq, Eq)]
enum SqlFailurePhase {
    WinnerRecheck,
    CleanupProbe,
}

/// Hold the selected startup query until its deadline while keeping the provider shortage observable.
async fn check_configured_sql_failure(
    database: PgPool,
    phase: SqlFailurePhase,
) -> eyre::Result<()> {
    let mut fixture =
        RemotePoolFixture::start_with_values(database, &SEGMENT_POOLS[..1], &[101], None).await?;
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    let mut networks = configured_networks()?;
    networks.remove("z-retry");
    let abandoned_id = abandon_configured_vlan(&fixture, &networks).await?;
    let api = fixture.env.api.clone();
    // The ordinary reply pause follows a successful grant. Gate before the
    // provider checks capacity so the exhausted Allocate can be held as well.
    let allocate_barrier = Arc::new(tokio::sync::Barrier::new(2));
    *fixture
        .provider
        .allocate_barrier
        .lock()
        .expect("Allocate barrier") = Some(allocate_barrier.clone());
    let mut startup = Box::pin(capture_logs_async(crate::db_init::create_initial_networks(
        &api,
        &api.database_connection,
        &networks,
    )));
    let allocation_entered = async {
        while fixture.provider.allocations.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        result = &mut startup => panic!("startup ended before the exhaustion reply: {result:?}"),
        result = tokio::time::timeout(Duration::from_secs(5), allocation_entered) => result?,
    }
    // Gate the winner recheck first. This lets the provider failure and its
    // cancellation commit before locking the table that the cleanup probe reads.
    let mut recheck_blocker = fixture.env.pool.txn_begin().await?;
    sqlx::query("LOCK TABLE network_segments IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *recheck_blocker)
        .await?;
    let recheck_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *recheck_blocker)
        .await?;
    let mut sql_started = std::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(5), allocate_barrier.wait()).await?;
    *fixture
        .provider
        .allocate_barrier
        .lock()
        .expect("Allocate barrier") = None;
    tokio::select! {
        result = &mut startup => panic!("startup bypassed the winner recheck: {result:?}"),
        _ = wait_for_blocked_queries(&fixture.env.pool, recheck_pid, "FROM network_segments WHERE name = $1", 1) => {},
    }
    let blocker = if phase == SqlFailurePhase::WinnerRecheck {
        recheck_blocker
    } else {
        let mut probe_blocker = fixture.env.pool.txn_begin().await?;
        sqlx::query("LOCK TABLE resource_pool_allocations IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *probe_blocker)
            .await?;
        let probe_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *probe_blocker)
            .await?;
        sql_started = std::time::Instant::now();
        recheck_blocker.rollback().await?;
        tokio::select! {
            result = &mut startup => panic!("startup bypassed the blocked cleanup probe: {result:?}"),
            _ = wait_for_blocked_queries(&fixture.env.pool, probe_pid, "IS DISTINCT FROM 'failed'", 1) => {},
        }
        probe_blocker
    };
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    // Keep PostgreSQL blocked. The diagnostic must identify the local deadline;
    // a server statement timeout would also preserve the original shortage.
    let (result, logs) = tokio::time::timeout(Duration::from_secs(2), startup).await?;
    assert!(
        sql_started.elapsed() < Duration::from_secs(5),
        "PostgreSQL had time to cancel the blocked statement"
    );
    let error = result.expect_err("blocked SQL must preserve the original shortage");
    assert!(error.is_pool_exhausted(), "{error:?}");
    assert_eq!(tonic::Status::from(error).code(), Code::ResourceExhausted);
    let (message, error_field) = match phase {
        SqlFailurePhase::WinnerRecheck => (
            "Could not recheck configured segment after allocation failed",
            "recheck_error",
        ),
        SqlFailurePhase::CleanupProbe => (
            "Could not check allocation cleanup after exhaustion",
            "probe_error",
        ),
    };
    let expected_deadline = CarbideError::ResourcePoolDeadlineExceeded {
        operation: "configured network creation transaction",
    }
    .to_string();
    assert!(
        logs.iter().any(|log| {
            log.message == message && log.field(error_field) == Some(expected_deadline.as_str())
        }),
        "missing local deadline diagnostic: {logs:?}"
    );
    if phase == SqlFailurePhase::CleanupProbe {
        let name_lock = api
            .work_lock_manager_handle
            .try_acquire_lock("initial-network-segment:a-completed".to_owned())
            .await?;
        name_lock.release().await?;
    }
    blocker.rollback().await?;
    let original = remote::load(&fixture.env.pool, abandoned_id)
        .await?
        .expect("abandoned grant survives");
    assert_eq!(original.state, AllocationState::Pending);
    let cancellations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM resource_pool_allocations WHERE pool_name = $1 AND state = 'cancel_requested'",
    ).bind(VLANID).fetch_one(&fixture.env.pool).await?;
    assert_eq!(cancellations, 1);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.provider.local.provisioned_count(), 1);
    assert!(!db::network_segment::segment_exists(&fixture.env.pool, "a-completed").await?);
    fixture.stop().await
}

/// The provider has issued both grants, but Core has not received the VNI reply.
/// Expiration must let the framework save that ambiguous request's cancellation.
#[crate::sqlx_test]
async fn segment_pair_deadline_cancels_an_ambiguous_vni(database: PgPool) -> eyre::Result<()> {
    check_pair_cleanup(database, false).await
}

/// If cancellation SQL stalls, return after one cleanup window and let recovery use the original requests.
#[crate::sqlx_test]
async fn segment_pair_cleanup_shares_one_window_when_sql_stalls(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |pool| check_pair_cleanup(pool, true)).await
}

/// Expire preparation after both grants exist, with cancellation SQL either available or held by a row lock.
async fn check_pair_cleanup(database: PgPool, stall_cleanup: bool) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS).await?;
    let ns = segment()?;
    let pause = fixture.provider.allocate_pause.clone();
    pause.pause_next.store(true, Ordering::SeqCst);
    let api = fixture.env.api.clone();
    let started = tokio::time::Instant::now();
    let preparation =
        SegmentAllocations::prepare_with_test_timeout(&api, &ns, Duration::from_secs(12));
    tokio::pin!(preparation);
    tokio::select! {
        result = &mut preparation => panic!("preparation passed the paused VLAN: {:?}", result.err()),
        result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    pause.pause_next.store(true, Ordering::SeqCst);
    pause.resume.notify_one();
    tokio::select! {
        result = &mut preparation => panic!("preparation passed the paused VNI: {:?}", result.err()),
        result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
    }
    assert_eq!(fixture.provider.local.provisioned_count(), 2);
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 2);
    let issued_vni = receipt(&fixture, ns.id, VNI_ALLOCATION_SLOT).await?;
    assert!(matches!(
        &issued_vni.source,
        AllocationSource::Remote { result: None, .. }
    ));
    let issued_vlan = receipt(&fixture, ns.id, VLAN_ALLOCATION_SLOT).await?;
    let mut gate = None;
    if stall_cleanup {
        let mut txn = fixture.env.pool.txn_begin().await?;
        let rows: Vec<_> = sqlx::query_scalar::<_, uuid::Uuid>(
            "SELECT allocation_id FROM resource_pool_allocations WHERE owner_id = $1 FOR UPDATE",
        )
        .bind(ns.id.to_string())
        .fetch_all(&mut *txn)
        .await?;
        assert!(
            rows.contains(&issued_vlan.allocation_id) && rows.contains(&issued_vni.allocation_id)
        );
        let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *txn)
            .await?;
        gate = Some((txn, gate_pid));
    }
    tokio::time::pause();
    // Neither individual provider call reaches its ten-second transport limit.
    // Only the shared preparation budget has now expired.
    tokio::time::advance(Duration::from_secs(8)).await;
    tokio::time::resume();
    let (result, stalled_cleanup) = if let Some((gate, gate_pid)) = gate {
        let cleanup_pid = tokio::select! {
            result = &mut preparation => panic!("preparation ended before attempting cleanup: {:?}", result.err()),
            cleanup_pid = wait_for_blocked_query(&fixture.env.pool, gate_pid, "SET state = 'cancel_requested'") => cleanup_pid,
        };
        tokio::time::pause();
        // The pair deadline is at 12s and its cleanup window ends at 17s.
        // SQL cancellation only started at 14s. Its own timeout cannot finish
        // the request by 17.5s while we continue holding the row locks.
        let cutoff = started + Duration::from_secs(12) + SEGMENT_COMPLETION_TIMEOUT;
        tokio::time::advance(
            (cutoff + Duration::from_millis(100))
                .saturating_duration_since(tokio::time::Instant::now()),
        )
        .await;
        let result =
            tokio::time::timeout_at(cutoff + Duration::from_millis(500), &mut preparation).await?;
        tokio::time::resume();
        (result, Some((gate, cleanup_pid)))
    } else {
        (
            tokio::time::timeout(Duration::from_secs(2), &mut preparation).await?,
            None,
        )
    };
    let error = result
        .err()
        .expect("the pair must share its remaining time");
    assert_preparation_deadline(error.error);
    pause.resume.notify_one();

    if let Some((mut gate, cleanup_pid)) = stalled_cleanup {
        // Dropping the cancellation future queues a rollback. Keep both rows
        // locked until its backend exits so the write cannot run as recovery starts.
        tokio::time::timeout(Duration::from_secs(10), async {
            let exited = match sqlx::query_scalar::<_, bool>(
                "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity
                 WHERE pid = $1 AND datname = current_database()",
            )
            .bind(cleanup_pid)
            .fetch_optional(&mut *gate)
            .await?
            {
                None | Some(true) => true,
                // The target can exit between the activity scan and the signal.
                // Use a different connection for a fresh activity snapshot.
                Some(false) => sqlx::query_scalar(
                    "SELECT NOT EXISTS (
                        SELECT 1 FROM pg_stat_activity WHERE pid = $1 AND datname = current_database()
                    )",
                )
                .bind(cleanup_pid)
                .fetch_one(&fixture.env.pool)
                .await?,
            };
            assert!(exited, "cleanup backend {cleanup_pid} did not exit");

            // Recovery cancels pending foreground requests after their attachment deadlines.
            sqlx::query(
                "UPDATE resource_pool_allocations SET remote_request = jsonb_set(remote_request,
                 '{completion_authority,attach_before}', to_jsonb(clock_timestamp() - interval '1 second'))
                 WHERE allocation_id = ANY($1)",
            )
            .bind(&[issued_vlan.allocation_id, issued_vni.allocation_id][..])
            .execute(&mut *gate)
            .await?;
            gate.commit().await?;
            Ok::<_, eyre::Report>(())
        })
        .await??;
    }

    assert_eq!(fixture.provider.local.provisioned_count(), 2);
    for (pool, slot, issued) in [
        (VLANID, VLAN_ALLOCATION_SLOT, issued_vlan),
        (VNI, VNI_ALLOCATION_SLOT, issued_vni),
    ] {
        let saved = receipt(&fixture, ns.id, slot).await?;
        assert_eq!(saved.allocation_id, issued.allocation_id, "{slot}");
        if stall_cleanup {
            assert_eq!(saved.state, AllocationState::Pending);
        } else {
            assert_eq!(saved.state, AllocationState::CancelRequested);
        }
        if slot == VNI_ALLOCATION_SLOT {
            if !stall_cleanup {
                assert_eq!(saved.source, issued.source);
            }
        } else {
            assert!(matches!(
                &saved.source,
                AllocationSource::Remote {
                    result: Some(AllocationResult::Allocated(_)),
                    ..
                }
            ));
        }
        fixture
            .remote(pool)
            .reconcile(saved.allocation_id, &fixture.cancel)
            .await?;
        let recovered = remote::load(&fixture.env.pool, issued.allocation_id)
            .await?
            .expect("original allocation receipt survives recovery");
        assert_eq!(recovered.state, AllocationState::Cancelled, "{slot}");
    }
    assert_eq!(fixture.provider.local.provisioned_count(), 0);
    fixture.stop().await
}

/// Startup must receive the exhausted pool even if SQL stays locked through the entire cleanup window.
#[crate::sqlx_test]
async fn segment_preparation_deadline_preserves_an_observed_vni_shortage(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, |database| async move {
        let mut fixture = RemotePoolFixture::start_with_values(database, &SEGMENT_POOLS, &[101], None).await?;
        fixture.initialize(PoolDefinitionSource::SeedConfiguration).await?;
        let ns = segment()?;
        let pause = fixture.provider.allocate_pause.clone();
        pause.pause_next.store(true, Ordering::SeqCst);
        let api = fixture.env.api.clone();
        let preparation = SegmentAllocations::prepare_with_test_timeout(&api, &ns, Duration::from_secs(12));
        tokio::pin!(preparation);
        tokio::select! {
            result = &mut preparation => panic!("VLAN did not reach the provider: {:?}", result.err()),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
        // Let the VLAN reply through and stop VNI just before its empty pool returns ResourceExhausted.
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        *fixture.provider.allocate_barrier.lock().unwrap() = Some(barrier.clone());
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::time::resume();
        pause.resume.notify_one();
        let mut gate = fixture.env.pool.txn_begin().await?;
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()").fetch_one(&mut *gate).await?;
        tokio::select! {
            result = &mut preparation => panic!("VNI finished before the barrier: {:?}", result.err()),
            result = tokio::time::timeout(Duration::from_secs(3), async {
                while fixture.provider.allocations.load(Ordering::SeqCst) < 2 { tokio::task::yield_now().await; }
            }) => result?,
        }
        let vlan: uuid::Uuid = sqlx::query_scalar("SELECT allocation_id FROM resource_pool_allocations WHERE owner_id = $1 AND pool_name = $2 FOR UPDATE")
            .bind(ns.id.to_string()).bind(VLANID).fetch_one(&mut *gate).await?;
        // Neither provider call reaches the ten-second transport timeout.
        // The pair now has four seconds to reach its preparation deadline.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::time::resume();
        barrier.wait().await;
        tokio::select! {
            result = &mut preparation => panic!("VNI shortage bypassed VLAN cancellation: {:?}", result.err()),
            _ = wait_for_blocked_query(&fixture.env.pool, pid, "UPDATE resource_pool_allocations") => {},
        }
        let rejected = receipt(&fixture, ns.id, VNI_ALLOCATION_SLOT).await?;
        assert_eq!(rejected.state, AllocationState::CancelRequested);
        // Leave VLAN SQL blocked past both the pair deadline and its five-second
        // grace period. The caller must still know which pool to probe for capacity.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::time::resume();
        let failure = tokio::time::timeout(Duration::from_secs(2), preparation).await?
            .err().expect("the VNI pool is empty");
        assert!(failure.error.is_pool_exhausted(), "{failure:?}");
        assert_eq!(failure.exhausted_pool, Some(VNI));
        gate.rollback().await?;
        // A timed-out write may still commit. Expiry lets recovery finish either case.
        sqlx::query("UPDATE resource_pool_allocations SET remote_request = jsonb_set(remote_request,
            '{completion_authority,attach_before}', to_jsonb(clock_timestamp() - interval '1 second'))
            WHERE allocation_id = $1").bind(vlan).execute(&fixture.env.pool).await?;
        fixture.remote(VLANID).reconcile(vlan, &fixture.cancel).await?;
        assert_eq!(remote::load(&fixture.env.pool, vlan).await?.unwrap().state, AllocationState::Cancelled);
        fixture.stop().await
    }).await
}

/// An uncached Native sibling needs a registry query after the VLAN is ready.
/// The production budget accepts a forty-second pair and cancels a blocked read
/// when the preparation budget expires.
#[crate::sqlx_test]
async fn segment_pair_budget_includes_registry_lookup(
    pool_options: PgPoolOptions,
    options: PgConnectOptions,
) -> eyre::Result<()> {
    with_sql_stall_pool(pool_options, options, check_registry_lookup_deadline).await
}

/// Block the uncached lookup after the first provider grant is ready.
async fn check_registry_lookup_deadline(database: PgPool) -> eyre::Result<()> {
    let fixture = segment_fixture(database, &SEGMENT_POOLS[..1]).await?;
    let late_pool = ResourcePool::<i32>::new("late-segment-vni".into(), ValueType::Integer);
    let mut txn = fixture.env.pool.txn_begin().await?;
    db::resource_pool::populate(&late_pool, &mut txn, vec![20_001], true).await?;
    txn.commit().await?;
    assert!(
        fixture
            .env
            .api
            .resource_pool_registry
            .get(late_pool.name())
            .is_none()
    );
    let mut common = db::resource_pool::create_common_pools(
        &mut fixture.env.api.db_reader(),
        Default::default(),
    )
    .await?;
    Arc::get_mut(&mut common)
        .expect("new pool handles are unshared")
        .ethernet
        .pool_vni = Arc::new(late_pool);
    let api = TestApiBuilder::new(
        fixture.env.pool.clone(),
        common,
        fixture.env.api.work_lock_manager_handle.clone(),
    )
    .with_resource_pool_registry(fixture.env.api.resource_pool_registry.clone())
    .with_runtime_config(fixture.env.config.clone())
    .build();

    for (scenario, elapsed, expired) in [
        (
            "healthy preparation may exceed one provider budget",
            Duration::from_secs(40),
            false,
        ),
        (
            "registry wait consumes the pair budget",
            Duration::from_secs(56),
            true,
        ),
    ] {
        let ns = segment()?;
        let pause = fixture.provider.allocate_pause.clone();
        pause.pause_next.store(true, Ordering::SeqCst);
        let preparation = async {
            SegmentAllocations::prepare_external(&api, &ns)
                .await
                .map_err(CarbideError::from)
        };
        tokio::pin!(preparation);
        tokio::select! {
            result = &mut preparation => panic!("{scenario}: preparation passed paused VLAN: {:?}", result.err()),
            result = tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()) => result?,
        }
        let mut blocker = fixture.env.pool.txn_begin().await?;
        sqlx::query("LOCK TABLE resource_pool_binding IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *blocker)
            .await?;
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *blocker)
            .await?;
        pause.resume.notify_one();
        tokio::select! {
            result = &mut preparation => panic!("{scenario}: lookup passed its real database blocker: {:?}", result.err()),
            _ = wait_for_blocked_queries(&fixture.env.pool, blocker_pid, "resource_pool_binding", 1) => {},
        }
        tokio::time::pause();
        tokio::time::advance(elapsed).await;
        tokio::time::resume();
        if expired {
            // Keep PostgreSQL blocked: cancellation must not await the lookup's completion.
            let error = tokio::time::timeout(Duration::from_secs(2), &mut preparation)
                .await?
                .err()
                .expect("registry lookup must observe preparation cancellation");
            assert_preparation_deadline(error);
            blocker.rollback().await?;
        } else {
            blocker.rollback().await?;
            let allocations =
                tokio::time::timeout(Duration::from_secs(5), &mut preparation).await??;
            allocations.cancel(&api).await;
        }
        let cancelled = receipt(&fixture, ns.id, VLAN_ALLOCATION_SLOT).await?;
        assert_eq!(
            cancelled.state,
            AllocationState::CancelRequested,
            "{scenario}"
        );
        fixture
            .remote(VLANID)
            .reconcile(cancelled.allocation_id, &fixture.cancel)
            .await?;
        assert_eq!(fixture.provider.local.provisioned_count(), 0, "{scenario}");
    }
    fixture.stop().await
}
