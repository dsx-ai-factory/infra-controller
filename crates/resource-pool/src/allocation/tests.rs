// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::{Duration, Instant};

use carbide_resource_pool_api::testing::LocalProvider;
use carbide_resource_pool_api::v1;
use db::db_read::PgPoolReader;
use db::resource_pool::{
    ResourcePoolAllocationNotOwned, binding, registration as definitions, remote as storage,
};
use db::work_lock_manager::{self, KeepaliveConfig, WorkLockManagerHandle};
use db::{ConditionalWrite, DatabaseError, TransactionVending as _};
use model::resource_pool::allocation::{
    AllocationSource, AllocationState, AssignmentMode, ResourcePoolAllocation, ResourcePoolValue,
};
use model::resource_pool::registration::ResourcePoolRegistration;
use model::resource_pool::remote::{
    AllocationAssignment, AllocationResult, AllocationSelection, CompletionAuthority,
    RemoteAllocationParameters,
};
use model::resource_pool::{
    OwnerType, ResourcePool, ResourcePoolBackendKind, ResourcePoolSelection,
    ResourcePoolValueDomain, ValueType,
};
use prost::Message;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use sqlx::types::Json;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::grpc::GrpcResourcePoolBackend;
use crate::grpc::test_server::{Fault, FaultProvider, Gate, TestServer, bounded, pool, provider};
use crate::remote::{RemoteResourcePool, RemoteResourcePoolError};
use crate::value::{ResourcePoolEligibility, ValueConversionError};
use crate::{
    AllocationCleanupStatus, AllocationOwnerIds, AllocationStatus, IntegratedAllocationOwner,
    PoolDefinitionSource, ResourcePoolBackendError, ResourcePoolRegistry, ResourcePoolWithBackend,
    registration,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// `RemotePoolFixture` exercises shared operations with saved registrations and
/// a real provider connection, without inserting consumer entities.
struct RemotePoolFixture {
    database: PgPool,
    descriptor: ResourcePool<i32>,
    registry: ResourcePoolRegistry,
    remote: RemoteResourcePool,
    provider: FaultProvider,
    work_locks: WorkLockManagerHandle,
    tasks: JoinSet<()>,
    server: TestServer,
}

impl RemotePoolFixture {
    /// Create a registered remote pool with one automatic integer value.
    async fn automatic(database: PgPool, value: i64) -> TestResult<Self> {
        let local = LocalProvider::new(pool(), v1::ValueDomain::Integer, vec![value.into()], None)?;
        Self::new(
            database,
            local,
            &ResourcePoolEligibility {
                domain: ResourcePoolValueDomain::Integer,
                entries: vec![entry(value, v1::AssignmentMode::Automatic)],
            },
            Fault::None,
        )
        .await
    }

    /// Register the supplied values through the same registry and definition
    /// APIs that allocation preparation reads.
    async fn new(
        database: PgPool,
        local: LocalProvider,
        eligibility: &ResourcePoolEligibility,
        fault: Fault,
    ) -> TestResult<Self> {
        let provider = FaultProvider::new(local, fault);
        let server = TestServer::start(provider.clone()).await;
        let client = GrpcResourcePoolBackend::new(server.endpoint.clone(), None)?;
        let mut tasks = JoinSet::new();
        let work_locks = work_lock_manager::start(
            &mut tasks,
            database.clone(),
            KeepaliveConfig {
                // These short tests exercise allocation, not periodic renewal.
                interval: Duration::from_secs(3600),
                timeout: Duration::from_secs(60),
            },
            carbide_instrument::Instrumentation::noop(),
        )
        .await?;
        let remote = RemoteResourcePool::new(
            database.clone(),
            carbide_instrument::Instrumentation::noop(),
            work_locks.clone(),
            pool().authority_id,
            client,
        );
        let descriptor = ResourcePool::new(pool().logical_pool, ValueType::Integer);
        let selection = ResourcePoolSelection {
            pool_name: descriptor.name().to_owned(),
            value_domain: ResourcePoolValueDomain::Integer,
            backend_name: Some("test-provider".to_owned()),
            backend_kind: ResourcePoolBackendKind::Grpc,
            authority_id: remote.authority_id().to_owned(),
            remote_pool: pool().pool_id,
        };
        let mut txn = database.txn_begin().await?;
        let registry = ResourcePoolRegistry::resolve_with_remotes(
            PoolDefinitionSource::SeedConfiguration,
            &mut txn,
            &HashMap::from([(selection.pool_name.clone(), selection)]),
            &HashMap::from([(remote.authority_id().to_owned(), remote.clone())]),
        )
        .await?;
        // Registration opens its own transactions and contacts the provider,
        // so its binding must already be committed.
        txn.commit().await?;
        registration::define(
            &database,
            remote.provider(),
            &registry
                .get(descriptor.name())
                .expect("resolved pool")
                .binding,
            None,
            eligibility,
        )
        .await?;
        Ok(Self {
            database,
            descriptor,
            registry,
            remote,
            provider,
            work_locks,
            tasks,
            server,
        })
    }

    /// Register another logical pool with the same test provider and its own definition.
    async fn add_pool(
        &mut self,
        name: &str,
        eligibility: &ResourcePoolEligibility,
    ) -> TestResult<ResourcePool<i32>> {
        let descriptor = ResourcePool::new(name.to_owned(), ValueType::Integer);
        let selection = ResourcePoolSelection {
            pool_name: name.to_owned(),
            value_domain: ResourcePoolValueDomain::Integer,
            backend_name: Some("test-provider".to_owned()),
            backend_kind: ResourcePoolBackendKind::Grpc,
            authority_id: self.remote.authority_id().to_owned(),
            remote_pool: pool().pool_id,
        };
        let mut txn = self.database.txn_begin().await?;
        self.registry = ResourcePoolRegistry::resolve_with_remotes(
            PoolDefinitionSource::SeedConfiguration,
            &mut txn,
            &HashMap::from([(name.to_owned(), selection)]),
            &HashMap::from([(self.remote.authority_id().to_owned(), self.remote.clone())]),
        )
        .await?;
        txn.commit().await?;
        registration::define(
            &self.database,
            self.remote.provider(),
            &self.registry.get(name).expect("new pool binding").binding,
            None,
            eligibility,
        )
        .await?;
        Ok(descriptor)
    }

    /// Inspect committed state without keeping a test transaction across provider work.
    async fn inspected(
        &self,
        descriptor: &ResourcePool<i32>,
    ) -> TestResult<Vec<AllocationStatus<i32>>> {
        let mut txn = self.database.txn_begin().await?;
        let result = self
            .registry
            .inspect_allocations(
                descriptor,
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
            )
            .await?;
        txn.commit().await?;
        Ok(result)
    }

    /// Read cleanup across all pools without holding its row locks after the check.
    async fn cleanup_status(&self) -> TestResult<AllocationCleanupStatus> {
        let mut txn = self.database.txn_begin().await?;
        let status = self
            .registry
            .cleanup_status(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
            .await?;
        txn.commit().await?;
        Ok(status)
    }

    /// Rebuild the coordinator and registry using their saved bindings, keeping
    /// the provider's reservations and database records intact.
    async fn restart(&mut self) -> TestResult {
        self.remote = RemoteResourcePool::new(
            self.database.clone(),
            carbide_instrument::Instrumentation::noop(),
            self.work_locks.clone(),
            self.remote.authority_id().to_owned(),
            self.remote.provider().clone(),
        );
        let mut txn = self.database.txn_begin().await?;
        self.registry = ResourcePoolRegistry::resolve_with_remotes(
            PoolDefinitionSource::ListenOnly,
            &mut txn,
            &HashMap::new(),
            &HashMap::from([(self.remote.authority_id().to_owned(), self.remote.clone())]),
        )
        .await?;
        txn.commit().await?;
        Ok(())
    }

    /// Reload the record so lifecycle assertions observe committed state.
    async fn saved(&self) -> TestResult<ResourcePoolAllocation> {
        Ok(storage::latest_for_owner_slot(
            &self.database,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
        )
        .await?
        .expect("saved allocation request"))
    }

    /// Join all owned tasks before the database fixture is torn down.
    async fn stop(self) {
        drop(self.registry);
        drop(self.remote);
        drop(self.work_locks);
        bounded(self.tasks.join_all()).await;
        self.server.stop().await;
    }
}

/// Keep the test's allowed value and assignment mode visible at each call site.
fn entry(value: i64, mode: v1::AssignmentMode) -> v1::Eligibility {
    v1::Eligibility {
        assignment_mode: mode as i32,
        entries: Some(v1::eligibility::Entries::Value(value.into())),
    }
}

/// Read the saved provider inputs independently of the returned allocation.
fn saved_request(record: &ResourcePoolAllocation) -> &RemoteAllocationParameters {
    let AllocationSource::Remote { request, .. } = &record.source else {
        panic!("expected a remote allocation record: {record:?}");
    };
    request
}

/// Read the saved assignment so tests can compare attachment and cleanup identity.
fn assignment(record: &ResourcePoolAllocation) -> &AllocationAssignment {
    let AllocationSource::Remote {
        result: Some(AllocationResult::Allocated(assignment)),
        ..
    } = &record.source
    else {
        panic!("expected a saved provider assignment: {record:?}");
    };
    assignment
}

/// Shared cleanup treats free or missing Integrated values as successful cleanup.
#[carbide_macros::sqlx_test]
async fn shared_integrated_release_accepts_free_and_missing_values(database: PgPool) -> TestResult {
    let descriptor = ResourcePool::<i32>::new("cleanup-test".to_owned(), ValueType::Integer);
    let mut txn = database.txn_begin().await?;
    db::resource_pool::populate(&descriptor, &mut txn, vec![1], false).await?;
    let registry = ResourcePoolRegistry::default();
    for (scenario, value) in [("already free", 1), ("missing", 2)] {
        registry
            .release_value(
                &carbide_instrument::Instrumentation::noop(),
                &descriptor,
                &mut txn,
                value,
                AllocationOwnerIds {
                    owner_type: OwnerType::IBPartition,
                    entity_id: "removed-partition",
                    integrated_owner: IntegratedAllocationOwner::Recorded,
                },
                "pkey",
            )
            .await
            .unwrap_or_else(|error| panic!("{scenario} value needs no cleanup: {error}"));
    }
    txn.commit().await?;
    Ok(())
}

/// Shared allocation and release obey the entity transaction. Rolling it back
/// must leave the provider's reservation available for retry, not free it early.
#[carbide_macros::sqlx_test]
async fn shared_remote_allocation_attaches_and_releases_in_the_entity_transaction(
    database: PgPool,
) -> TestResult {
    // Both values are eligible for automatic allocation. The provider selects
    // the first one. Releasing 2 must fail the comparison with the receipt for 1.
    let local = LocalProvider::new(
        pool(),
        v1::ValueDomain::Integer,
        vec![1.into(), 2.into()],
        None,
    )?;
    let fixture = RemotePoolFixture::new(
        database,
        local,
        &ResourcePoolEligibility {
            domain: ResourcePoolValueDomain::Integer,
            entries: vec![
                entry(1, v1::AssignmentMode::Automatic),
                entry(2, v1::AssignmentMode::Automatic),
            ],
        },
        Fault::None,
    )
    .await?;
    let cancel = CancellationToken::new();
    let selected = fixture
        .registry
        .select(
            &mut PgPoolReader::from(fixture.database.clone()),
            &fixture.descriptor,
        )
        .await?
        .expect("selected remote pool");
    // A caller that skipped preparation cannot start provider work while it
    // holds the entity transaction. The usual prepare path can still proceed.
    let mut txn = fixture.database.txn_begin().await?;
    assert!(matches!(
        selected
            .allocate_in_transaction(&mut txn, OwnerType::Machine, "machine-1", None)
            .await,
        Err(ResourcePoolBackendError::Database(
            db::DatabaseError::FailedPrecondition(_)
        ))
    ));
    txn.commit().await?;
    assert!(fixture.inspected(&fixture.descriptor).await?.is_empty());
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 0);

    let allocation = selected
        .prepare_allocation(
            &fixture.database,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            &cancel,
        )
        .await?;
    let pending = fixture.saved().await?;
    assert_eq!(pending.state, AllocationState::Pending);
    // A saved grant is not ownership until its entity transaction commits.
    assert_eq!(
        fixture.inspected(&fixture.descriptor).await?,
        vec![AllocationStatus::Pending]
    );
    assert_eq!(
        saved_request(&pending).selection,
        AllocationSelection::Automatic
    );
    assert_eq!(allocation.value(), Some(&1));
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 1);

    // A failed entity transaction can retry the same assignment without another
    // provider allocation. Cancellation also leaves a committed attachment alone.
    let mut txn = fixture.database.txn_begin().await?;
    assert_eq!(allocation.allocate(&mut txn).await?, 1);
    txn.rollback().await?;
    assert_eq!(fixture.saved().await?, pending);
    let mut txn = fixture.database.txn_begin().await?;
    assert_eq!(allocation.allocate(&mut txn).await?, 1);
    txn.commit().await?;
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 1);
    allocation.cancel(&fixture.database).await?;
    let attached = fixture.saved().await?;
    assert_eq!(attached.state, AllocationState::Attached);
    assert_eq!(attached.source, pending.source);
    assert_eq!(
        fixture.inspected(&fixture.descriptor).await?,
        vec![AllocationStatus::Attached { value: 1 }]
    );
    let mut txn = fixture.database.txn_begin().await?;
    let Err(error) = fixture
        .registry
        .request_cancellation(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
        .await
    else {
        panic!("attached allocations require release");
    };
    assert!(error.is_not_current());
    assert!(matches!(
        error,
        ResourcePoolBackendError::Remote(RemoteResourcePoolError::NotCurrent)
    ));
    txn.commit().await?;
    assert_eq!(fixture.saved().await?, attached);
    assert_eq!(fixture.provider.cancel_calls.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.provider.release_calls.load(Ordering::SeqCst), 0);
    assert!(matches!(
        selected
            .prepare_allocation(
                &fixture.database,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                None,
                &cancel,
            )
            .await,
        Err(ResourcePoolBackendError::Remote(RemoteResourcePoolError::Storage(ref error)))
            if matches!(error.as_ref(), storage::RemoteAllocationError::SlotInUse(_))
    ));
    assert_eq!(fixture.saved().await?, attached);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 1);

    // Neither an old value nor a different entity can release the live assignment.
    let mut txn = fixture.database.txn_begin().await?;
    for (entity_id, value) in [
        ("machine-1", 2), // Right entity, stale value.
        ("machine-2", 1), // Right value, no receipt for this entity.
    ] {
        let error = fixture
            .registry
            .release_value(
                &carbide_instrument::Instrumentation::noop(),
                &fixture.descriptor,
                &mut txn,
                value,
                AllocationOwnerIds {
                    owner_type: OwnerType::Machine,
                    entity_id,
                    integrated_owner: IntegratedAllocationOwner::Recorded,
                },
                "test-allocation",
            )
            .await
            .expect_err("a missing or conflicting receipt must block deletion");
        assert!(matches!(
            error,
            ResourcePoolBackendError::Database(DatabaseError::FailedPrecondition(_))
        ));
    }
    txn.commit().await?;
    assert_eq!(fixture.saved().await?, attached);
    assert_eq!(fixture.provider.release_calls.load(Ordering::SeqCst), 0);

    // Release records intent in the caller's transaction. Only reconciliation
    // after commit may contact the provider and free the reservation.
    for commit in [
        // An abandoned entity change must also roll back release intent.
        false, // A completed entity change allows recovery to release the value.
        true,
    ] {
        let mut txn = fixture.database.txn_begin().await?;
        let owned = fixture
            .registry
            .find_owned(
                &fixture.descriptor,
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
            )
            .await?
            .expect("attached allocation");
        // Both handles were found under the same lock; the second release
        // must report that the first already ended ownership.
        let second = fixture
            .registry
            .find_owned(
                &fixture.descriptor,
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
            )
            .await?
            .expect("second handle to the attached allocation");
        assert_eq!(*owned.value(), 1);
        assert_eq!(
            owned
                .release(&carbide_instrument::Instrumentation::noop(), &mut txn)
                .await?,
            ConditionalWrite::Applied(())
        );
        assert_eq!(
            second
                .release(&carbide_instrument::Instrumentation::noop(), &mut txn)
                .await?,
            ConditionalWrite::NotApplied(ResourcePoolAllocationNotOwned)
        );
        if commit {
            txn.commit().await?;
            let releasing = fixture.saved().await?;
            assert_eq!(releasing.state, AllocationState::ReleaseRequested);
            assert_eq!(releasing.source, attached.source);
        } else {
            txn.rollback().await?;
            assert_eq!(fixture.saved().await?, attached);
        }
        assert_eq!(fixture.provider.release_calls.load(Ordering::SeqCst), 0);
        assert!(
            fixture
                .provider
                .provider
                .is_provisioned(&assignment(&attached).allocation_id)
        );
    }
    let releasing = fixture.saved().await?;
    // Inspection keeps the original value visible until release is confirmed.
    assert_eq!(
        fixture.inspected(&fixture.descriptor).await?,
        vec![AllocationStatus::ReleaseRequested { value: 1 }]
    );
    let mut txn = fixture.database.txn_begin().await?;
    assert!(matches!(
        selected
            .prepare_request(
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                None,
                CompletionAuthority::Controller {
                    desire_id: Uuid::new_v4()
                },
            )
            .await,
        Err(ResourcePoolBackendError::CleanupPending)
    ));
    txn.commit().await?;
    assert_eq!(fixture.saved().await?, releasing);
    let mut txn = fixture.database.txn_begin().await?;
    let cleanup = fixture
        .registry
        .request_cancellation(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
        .await?;
    assert!(!cleanup.is_complete(&mut txn).await?);
    txn.commit().await?;
    assert_eq!(fixture.provider.release_calls.load(Ordering::SeqCst), 0);
    cleanup
        .wait(&fixture.registry, &fixture.database, &cancel)
        .await?;
    let released = fixture.saved().await?;
    assert_eq!(released.state, AllocationState::Released);
    assert_eq!(released.source, attached.source);
    assert_eq!(fixture.inspected(&fixture.descriptor).await?, Vec::new());
    assert_eq!(fixture.provider.provider.provisioned_count(), 0);
    assert_eq!(fixture.provider.release_calls.load(Ordering::SeqCst), 1);
    fixture.stop().await;
    Ok(())
}

/// Foreground cancellation retains the original error even if its cleanup write
/// fails after the provider committed an allocation and withheld the reply.
#[carbide_macros::sqlx_test]
async fn interrupted_foreground_preparation_preserves_the_original_error(
    database: PgPool,
) -> TestResult {
    let eligibility = ResourcePoolEligibility {
        domain: ResourcePoolValueDomain::Integer,
        entries: vec![entry(1, v1::AssignmentMode::Automatic)],
    };
    let local = LocalProvider::new(pool(), v1::ValueDomain::Integer, vec![1_i64.into()], None)?;
    // The provider reserves the value before the gate withholds its reply.
    let gate = Arc::new(Gate::default());
    let fixture = RemotePoolFixture::new(
        database,
        local,
        &eligibility,
        Fault::WithholdAllocation(gate.clone()),
    )
    .await?;
    for cancellation_saved in [true, false] {
        let allocation_calls = fixture.provider.allocation_calls.load(Ordering::SeqCst);
        let cancel = CancellationToken::new();
        let selected = fixture
            .registry
            .select(
                &mut PgPoolReader::from(fixture.database.clone()),
                &fixture.descriptor,
            )
            .await?
            .expect("selected remote pool");
        let mut preparing = Box::pin(selected.prepare_allocation(
            &fixture.database,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            &cancel,
        ));
        tokio::select! {
            result = &mut preparing => panic!("preparation passed its reply gate: {:?}", result.err()),
            () = bounded(gate.entered.notified()) => {}
        }
        let pending = fixture.saved().await?;
        assert_eq!(pending.state, AllocationState::Pending);
        assert!(matches!(
            saved_request(&pending).completion_authority,
            CompletionAuthority::Foreground { .. }
        ));
        let committed = fixture
            .provider
            .committed
            .lock()
            .expect("committed allocation lock")
            .clone()
            .expect("provider committed before withholding its reply");
        assert_eq!(
            committed.operation.expect("provider operation").request_id,
            pending.allocation_id.to_string()
        );

        if !cancellation_saved {
            // Reject the real cleanup write after the provider has already reserved
            // its value. The foreground wrapper must preserve the original error.
            bounded(
                sqlx::query(
                    "ALTER TABLE resource_pool_allocations
                     ADD CONSTRAINT reject_test_cancellation CHECK (state <> 'cancel_requested')",
                )
                .execute(&fixture.database),
            )
            .await?;
        }
        cancel.cancel();
        assert!(matches!(
            bounded(preparing).await,
            Err(ResourcePoolBackendError::Remote(
                RemoteResourcePoolError::Cancelled
            ))
        ));
        // Inspection exposes cancellation progress without presenting an unused grant as ownership.
        assert_eq!(
            fixture.inspected(&fixture.descriptor).await?,
            vec![if cancellation_saved {
                AllocationStatus::CancelRequested
            } else {
                AllocationStatus::Pending
            }]
        );
        assert_eq!(
            fixture.cleanup_status().await?,
            AllocationCleanupStatus {
                cancellation_requested: cancellation_saved,
                release_requested: false,
            }
        );
        let cancelling = fixture.saved().await?;
        assert_eq!(
            cancelling.state,
            if cancellation_saved {
                AllocationState::CancelRequested
            } else {
                AllocationState::Pending
            }
        );
        assert_eq!(cancelling.allocation_id, pending.allocation_id);
        assert_eq!(cancelling.source, pending.source);
        assert!(
            fixture
                .provider
                .provider
                .is_provisioned(&committed.allocation_id)
        );
        if !cancellation_saved {
            bounded(
                sqlx::query(
                    "ALTER TABLE resource_pool_allocations
                     DROP CONSTRAINT reject_test_cancellation",
                )
                .execute(&fixture.database),
            )
            .await?;
        }
        let running = CancellationToken::new();
        let mut txn = fixture.database.txn_begin().await?;
        let cleanup = fixture
            .registry
            .request_cancellation(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
            .await?;
        txn.commit().await?;
        bounded(cleanup.wait(&fixture.registry, &fixture.database, &running)).await?;
        let cancelled = fixture.saved().await?;
        assert_eq!(cancelled.state, AllocationState::Cancelled);
        assert_eq!(cancelled.allocation_id, pending.allocation_id);
        assert_eq!(saved_request(&cancelled), saved_request(&pending));
        assert_eq!(fixture.provider.provider.provisioned_count(), 0);
        assert_eq!(
            fixture.provider.allocation_calls.load(Ordering::SeqCst),
            allocation_calls + 1
        );
        gate.release.notify_waiters();
        bounded(gate.dropped.notified()).await;
    }
    fixture.stop().await;
    Ok(())
}

/// A caller can inspect provider policy before saving its VPC. If that entity
/// transaction rolls back, cancellation prevents attachment while cleanup runs.
#[carbide_macros::sqlx_test]
async fn rolled_back_allocation_cancels_and_resumes_pending_cleanup(
    database: PgPool,
) -> TestResult {
    let eligibility = ResourcePoolEligibility {
        domain: ResourcePoolValueDomain::Integer,
        entries: vec![entry(1, v1::AssignmentMode::Automatic)],
    };
    let gate = Arc::new(Gate::default());
    let fixture = RemotePoolFixture::new(
        database,
        provider().with_pending_cancellation(),
        &eligibility,
        Fault::StallRecovery(gate.clone()),
    )
    .await?;
    let cancel = CancellationToken::new();
    let selected = fixture
        .registry
        .select(
            &mut PgPoolReader::from(fixture.database.clone()),
            &fixture.descriptor,
        )
        .await?
        .expect("selected remote pool");
    // Let preparation finish its initial `Recover`; cleanup waits at later calls.
    gate.release.notify_one();
    let allocation = selected
        .prepare_allocation(
            &fixture.database,
            OwnerType::Vpc,
            "vpc-1",
            "vni",
            None,
            &cancel,
        )
        .await?;
    bounded(gate.entered.notified()).await;
    bounded(gate.dropped.notified()).await;
    let pending = storage::latest_for_owner_slot(&fixture.database, OwnerType::Vpc, "vpc-1", "vni")
        .await?
        .expect("saved VPC allocation");
    let policy = allocation.route_target_policy().expect("provider policy");
    assert!(!policy.peer_identity.is_empty());
    assert_eq!(
        Some(policy),
        assignment(&pending).route_target_policy.as_ref()
    );
    let mut txn = fixture.database.txn_begin().await?;
    assert_eq!(allocation.allocate(&mut txn).await?, 1);
    txn.rollback().await?;
    assert_eq!(
        storage::load(&fixture.database, pending.allocation_id)
            .await?
            .as_ref(),
        Some(&pending)
    );

    // A late entity retry must not attach after cleanup intent was saved.
    allocation.cancel(&fixture.database).await?;
    let cancelling = storage::load(&fixture.database, pending.allocation_id)
        .await?
        .expect("saved cancellation");
    assert_eq!(cancelling.state, AllocationState::CancelRequested);
    assert_eq!(cancelling.allocation_id, pending.allocation_id);
    assert_eq!(cancelling.source, pending.source);
    let mut txn = fixture.database.txn_begin().await?;
    let error = allocation
        .allocate(&mut txn)
        .await
        .expect_err("cancelled allocation cannot attach");
    assert!(error.is_not_current());
    assert!(matches!(
        error,
        ResourcePoolBackendError::Remote(RemoteResourcePoolError::NotCurrent)
    ));
    txn.commit().await?;
    assert_eq!(
        storage::load(&fixture.database, pending.allocation_id)
            .await?
            .as_ref(),
        Some(&cancelling)
    );
    assert_eq!(fixture.provider.cancel_calls.load(Ordering::SeqCst), 0);

    // The provider keeps the reservation until its asynchronous cleanup ends.
    // Stopping our wait must preserve that saved cancellation for the next try.
    let mut txn = fixture.database.txn_begin().await?;
    let cleanup = fixture
        .registry
        .request_cancellation(&mut txn, OwnerType::Vpc, "vpc-1", "vni")
        .await?;
    txn.commit().await?;

    // Cancellation also bounds the initial wait for a database connection.
    let single_connection = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(fixture.database.connect_options().as_ref().clone())
        .await?;
    let held = single_connection.acquire().await?;
    let calls_before_wait = [
        fixture.provider.allocation_calls.load(Ordering::SeqCst),
        fixture.provider.recover_calls.load(Ordering::SeqCst),
        fixture.provider.cancel_calls.load(Ordering::SeqCst),
        fixture.provider.release_calls.load(Ordering::SeqCst),
    ];
    let interrupted = CancellationToken::new();
    let mut waiting = Box::pin(cleanup.wait(&fixture.registry, &single_connection, &interrupted));
    assert!(
        poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    interrupted.cancel();
    assert!(matches!(
        bounded(waiting).await,
        Err(ResourcePoolBackendError::Remote(
            RemoteResourcePoolError::Cancelled
        ))
    ));
    assert_eq!(
        storage::load(&fixture.database, pending.allocation_id)
            .await?
            .as_ref(),
        Some(&cancelling)
    );
    assert_eq!(
        [
            fixture.provider.allocation_calls.load(Ordering::SeqCst),
            fixture.provider.recover_calls.load(Ordering::SeqCst),
            fixture.provider.cancel_calls.load(Ordering::SeqCst),
            fixture.provider.release_calls.load(Ordering::SeqCst),
        ],
        calls_before_wait
    );
    assert!(
        fixture
            .provider
            .provider
            .is_provisioned(&assignment(&pending).allocation_id)
    );
    drop(held);

    let cleanup_interval = Duration::from_millis(25);
    let mut cleaning = Box::pin(cleanup.wait_with_test_timing(
        &fixture.registry,
        &fixture.database,
        &cancel,
        Duration::from_secs(30),
        cleanup_interval,
    ));
    tokio::select! {
        result = &mut cleaning => {
            panic!("cleanup finished before provider confirmation: {:?}", result.err());
        }
        result = tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()) => result?,
    }
    gate.release.notify_one();
    bounded(gate.dropped.notified()).await;
    tokio::select! {
        result = &mut cleaning => {
            panic!("cleanup finished before provider confirmation: {:?}", result.err());
        }
        // A second call proves the helper retried after the provider left
        // cleanup pending.
        result = tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()) => result?,
    }
    assert!(fixture.provider.cancel_calls.load(Ordering::SeqCst) >= 2);
    assert!(
        fixture
            .provider
            .provider
            .is_provisioned(&assignment(&pending).allocation_id)
    );
    cancel.cancel();
    assert!(matches!(
        bounded(cleaning).await,
        Err(ResourcePoolBackendError::Remote(
            RemoteResourcePoolError::Cancelled
        ))
    ));
    gate.release.notify_waiters();
    bounded(gate.dropped.notified()).await;
    assert_eq!(
        storage::load(&fixture.database, pending.allocation_id)
            .await?
            .as_ref(),
        Some(&cancelling)
    );

    // Expiry while waiting for the only connection must leave cleanup pending.
    // Holding it keeps the deadline out of an in-flight SQL transaction.
    let held = single_connection.acquire().await?;
    let running = CancellationToken::new();
    let cleanup_timeout = Duration::from_secs(1);
    let started = Instant::now();
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(10),
            cleanup.wait_with_test_timing(
                &fixture.registry,
                &single_connection,
                &running,
                cleanup_timeout,
                cleanup_interval,
            ),
        )
        .await?,
        Err(ResourcePoolBackendError::Remote(
            RemoteResourcePoolError::Incomplete
        ))
    ));
    assert!(started.elapsed() >= cleanup_timeout);
    assert_eq!(
        storage::load(&fixture.database, pending.allocation_id)
            .await?
            .as_ref(),
        Some(&cancelling)
    );
    assert!(
        fixture
            .provider
            .provider
            .is_provisioned(&assignment(&pending).allocation_id)
    );
    drop(held);
    single_connection.close().await;

    // The cleanup deadline also bounds provider work after database admission.
    // Hold `Recover` after `Cancel` so expiry interrupts a pending provider RPC.
    let cancel_calls = fixture.provider.cancel_calls.load(Ordering::SeqCst);
    let recover_calls = gate.calls.load(Ordering::SeqCst);
    let provider_cleanup_timeout = Duration::from_secs(2);
    let started = Instant::now();
    let mut cleaning = Box::pin(cleanup.wait_with_test_timing(
        &fixture.registry,
        &fixture.database,
        &running,
        provider_cleanup_timeout,
        cleanup_interval,
    ));
    tokio::select! {
        result = &mut cleaning => {
            panic!("cleanup expired before reaching the provider gate: {:?}", result.err());
        }
        result = tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()) => result?,
    }
    assert_eq!(
        fixture.provider.cancel_calls.load(Ordering::SeqCst),
        cancel_calls + 1
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), recover_calls + 1);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(10), cleaning).await?,
        Err(ResourcePoolBackendError::Remote(
            RemoteResourcePoolError::Incomplete
        ))
    ));
    assert!(started.elapsed() >= provider_cleanup_timeout);
    gate.release.notify_waiters();
    bounded(gate.dropped.notified()).await;
    assert_eq!(
        storage::load(&fixture.database, pending.allocation_id)
            .await?
            .as_ref(),
        Some(&cancelling)
    );
    assert!(
        fixture
            .provider
            .provider
            .is_provisioned(&assignment(&pending).allocation_id)
    );

    let cancel_calls = fixture.provider.cancel_calls.load(Ordering::SeqCst);
    let recover_calls = gate.calls.load(Ordering::SeqCst);
    let mut cleaning = Box::pin(cleanup.wait_with_test_timing(
        &fixture.registry,
        &fixture.database,
        &running,
        Duration::from_secs(30),
        cleanup_interval,
    ));
    tokio::select! {
        result = &mut cleaning => {
            panic!("retry finished before provider confirmation: {:?}", result.err());
        }
        result = tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()) => result?,
    }
    assert_eq!(
        fixture.provider.cancel_calls.load(Ordering::SeqCst),
        cancel_calls + 1
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), recover_calls + 1);
    let operation = fixture
        .provider
        .committed
        .lock()
        .expect("committed allocation lock")
        .as_ref()
        .and_then(|allocation| allocation.operation.clone())
        .expect("provider operation");
    // Simulate actual asynchronous deprovisioning before allowing completion.
    fixture
        .provider
        .provider
        .complete_cleanup(&v1::OperationIdentity {
            pool: operation.pool,
            request_id: operation.request_id,
        })?;
    gate.release.notify_one();
    bounded(gate.dropped.notified()).await;
    tokio::time::timeout(Duration::from_secs(10), cleaning).await??;
    let cancelled = storage::load(&fixture.database, pending.allocation_id)
        .await?
        .expect("confirmed cancellation");
    assert_eq!(cancelled.state, AllocationState::Cancelled);
    assert_eq!(cancelled.allocation_id, pending.allocation_id);
    assert_eq!(cancelled.source, pending.source);
    assert!(cleanup.is_complete(&fixture.database).await?);
    assert_eq!(fixture.provider.provider.provisioned_count(), 0);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 1);
    fixture.stop().await;
    Ok(())
}

/// A controller retry keeps its request after cancellation while waiting for a
/// work lease, and keeps its original definition after restart.
/// Confirmed cleanup permits a new generation and invalidates the old cleanup check.
#[carbide_macros::sqlx_test]
async fn controller_replay_keeps_its_request_and_definition_until_cleanup(
    database: PgPool,
) -> TestResult {
    // Manual value 2 remains replayable after automatic value 3 is introduced.
    let mut eligibility = ResourcePoolEligibility {
        domain: ResourcePoolValueDomain::Integer,
        entries: vec![entry(2, v1::AssignmentMode::Manual)],
    };
    let local = LocalProvider::new(
        pool(),
        v1::ValueDomain::Integer,
        vec![2_i64.into(), 3_i64.into()],
        None,
    )?;
    let mut fixture = RemotePoolFixture::new(database, local, &eligibility, Fault::None).await?;
    let cancel = CancellationToken::new();
    let authority = CompletionAuthority::Controller {
        desire_id: Uuid::new_v4(),
    };
    // No request means nothing needs cleanup, but that answer expires as soon
    // as another caller prepares work for this owner and slot.
    let mut txn = fixture.database.txn_begin().await?;
    let empty_cleanup = fixture
        .registry
        .request_cancellation(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
        .await?;
    txn.commit().await?;
    empty_cleanup
        .wait(&fixture.registry, &fixture.database, &cancel)
        .await?;
    let mut txn = fixture.database.txn_begin().await?;
    assert!(empty_cleanup.is_complete(&mut txn).await?);
    let selected = fixture
        .registry
        .select(&mut txn, &fixture.descriptor)
        .await?
        .expect("selected remote pool");
    let prepared = selected
        .prepare_request(
            &mut txn,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            Some(2),
            authority.clone(),
        )
        .await?;
    txn.commit().await?;
    let pending = fixture.saved().await?;
    assert!(!empty_cleanup.is_complete(&fixture.database).await?);
    let held = fixture
        .work_locks
        .try_acquire_lock(format!("resource-pool:{}", pending.allocation_id))
        .await?;
    let interrupted = CancellationToken::new();
    let mut resolving = Box::pin(prepared.resolve(&fixture.database, &interrupted));
    assert!(
        tokio::time::timeout(super::LEASE_RETRY_INTERVAL * 2, &mut resolving)
            .await
            .is_err(),
        "resolution must wait while another worker holds the lease",
    );
    interrupted.cancel();
    assert!(matches!(
        bounded(resolving).await,
        Err(ResourcePoolBackendError::Remote(
            RemoteResourcePoolError::Cancelled
        ))
    ));
    assert_eq!(pending.state, AllocationState::Pending);
    assert_eq!(fixture.saved().await?, pending);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 0);

    // Waiting for the held work lease must also obey the enclosing budget.
    // Expiry leaves the same request available for a later resolution attempt.
    let mut txn = fixture.database.txn_begin().await?;
    let prepared = selected
        .prepare_request(
            &mut txn,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            Some(2),
            authority.clone(),
        )
        .await?;
    txn.commit().await?;
    let allocation_timeout = Duration::from_secs(1);
    let started = Instant::now();
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(
                prepared.resolve_with_timeout(&fixture.database, &cancel, allocation_timeout,)
            )
        )
        .await?,
        Err(ResourcePoolBackendError::Remote(
            RemoteResourcePoolError::Incomplete
        ))
    ));
    assert!(started.elapsed() >= allocation_timeout);
    assert_eq!(fixture.saved().await?, pending);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 0);

    // Only the wait was cancelled. The same controller desire can replay its
    // committed request and finish once the other worker releases the lease.
    let mut txn = fixture.database.txn_begin().await?;
    let prepared = selected
        .prepare_request(
            &mut txn,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            Some(2),
            authority.clone(),
        )
        .await?;
    txn.commit().await?;
    let mut resolving = Box::pin(prepared.resolve(&fixture.database, &cancel));
    assert!(
        tokio::time::timeout(super::LEASE_RETRY_INTERVAL * 2, &mut resolving)
            .await
            .is_err(),
        "replayed resolution must also wait for the lease",
    );
    assert_eq!(fixture.saved().await?, pending);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 0);
    held.release().await?;
    let allocation = bounded(resolving).await?;
    assert_eq!(allocation.value(), Some(&2));
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 1);
    drop(allocation);
    let original = fixture.saved().await?;
    assert_eq!(original.state, AllocationState::Pending);
    assert_eq!(original.allocation_id, pending.allocation_id);
    assert_eq!(saved_request(&original), saved_request(&pending));
    assert_eq!(saved_request(&original).eligibility_revision, "1");

    // New allocations may use revision 2, but a retry must still recover the
    // request the provider accepted under revision 1.
    eligibility
        .entries
        .push(entry(3, v1::AssignmentMode::Automatic));
    let accepted = registration::define(
        &fixture.database,
        fixture.remote.provider(),
        &fixture
            .registry
            .get(fixture.descriptor.name())
            .expect("resolved pool")
            .binding,
        Some(1),
        &eligibility,
    )
    .await?;
    assert_eq!(accepted.eligibility_revision, "2");
    fixture.restart().await?;
    let mut txn = fixture.database.txn_begin().await?;
    let selected = fixture
        .registry
        .select(&mut txn, &fixture.descriptor)
        .await?
        .expect("selected remote pool after restart");
    let prepared = selected
        .prepare_request(
            &mut txn,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            Some(2),
            authority.clone(),
        )
        .await?;
    txn.commit().await?;
    let replayed = Box::pin(prepared.resolve(&fixture.database, &cancel)).await?;
    assert_eq!(replayed.value(), Some(&2));
    let replayed_record = fixture.saved().await?;
    assert_eq!(replayed_record.allocation_id, original.allocation_id);
    assert_eq!(replayed_record.source, original.source);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 1);

    // Changing the requested value must leave the original attempt available
    // for cleanup. Commit the rejected preparation to expose accidental writes.
    let mut txn = fixture.database.txn_begin().await?;
    assert!(matches!(
        selected
            .prepare_request(
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                Some(3),
                authority.clone(),
            )
            .await,
        Err(ResourcePoolBackendError::RequestChanged)
    ));
    txn.commit().await?;
    assert_eq!(fixture.saved().await?, replayed_record);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 1);

    // Capture has no provider effect and rolls back with the consumer's write.
    let cancels = fixture.provider.cancel_calls.load(Ordering::SeqCst);
    let calls_before_capture = [
        fixture.provider.allocation_calls.load(Ordering::SeqCst),
        fixture.provider.recover_calls.load(Ordering::SeqCst),
        fixture.provider.cancel_calls.load(Ordering::SeqCst),
        fixture.provider.release_calls.load(Ordering::SeqCst),
    ];
    let mut txn = fixture.database.txn_begin().await?;
    let rolled_back = fixture
        .registry
        .request_cancellation(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
        .await?;
    assert!(!rolled_back.is_complete(&mut txn).await?);
    assert_eq!(
        storage::load(&mut *txn, original.allocation_id)
            .await?
            .expect("staged cancellation")
            .state,
        AllocationState::CancelRequested
    );
    assert_eq!(fixture.saved().await?, replayed_record);
    assert_eq!(
        [
            fixture.provider.allocation_calls.load(Ordering::SeqCst),
            fixture.provider.recover_calls.load(Ordering::SeqCst),
            fixture.provider.cancel_calls.load(Ordering::SeqCst),
            fixture.provider.release_calls.load(Ordering::SeqCst),
        ],
        calls_before_capture
    );
    txn.rollback().await?;
    assert_eq!(fixture.saved().await?, replayed_record);
    assert!(matches!(
        rolled_back
            .wait(&fixture.registry, &fixture.database, &cancel)
            .await,
        Err(ResourcePoolBackendError::Remote(
            RemoteResourcePoolError::NotCurrent
        ))
    ));
    assert_eq!(fixture.saved().await?, replayed_record);
    assert_eq!(
        fixture.provider.cancel_calls.load(Ordering::SeqCst),
        cancels
    );

    let mut txn = fixture.database.txn_begin().await?;
    let cleanup = fixture
        .registry
        .request_cancellation(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
        .await?;
    txn.commit().await?;
    let cancelling = fixture.saved().await?;
    assert_eq!(cancelling.state, AllocationState::CancelRequested);
    assert!(matches!(
        cleanup.wait(&ResourcePoolRegistry::default(), &fixture.database, &cancel).await,
        Err(ResourcePoolBackendError::Database(db::DatabaseError::FailedPrecondition(message)))
            if message.contains("needs its original backend")
    ));
    assert_eq!(fixture.saved().await?, cancelling);
    assert_eq!(
        fixture.provider.cancel_calls.load(Ordering::SeqCst),
        cancels
    );
    assert!(
        fixture
            .provider
            .provider
            .is_provisioned(&assignment(&original).allocation_id)
    );
    cleanup
        .wait(&fixture.registry, &fixture.database, &cancel)
        .await?;
    let cancelled = fixture.saved().await?;
    assert_eq!(cancelled.state, AllocationState::Cancelled);
    assert_eq!(cancelled.source, original.source);
    assert_eq!(fixture.provider.provider.provisioned_count(), 0);
    let mut txn = fixture.database.txn_begin().await?;
    assert!(cleanup.is_complete(&mut txn).await?);

    // The previous cleanup result cannot authorize forgetting a replacement
    // attempt, even though it uses the same owner, slot, and controller desire.
    let replacement_prepared = selected
        .prepare_request(
            &mut txn,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            Some(2),
            authority,
        )
        .await?;
    assert!(!cleanup.is_complete(&mut txn).await?);
    txn.commit().await?;
    let replacement = fixture.saved().await?;
    assert_ne!(replacement.allocation_id, original.allocation_id);
    assert_eq!(replacement.state, AllocationState::Pending);
    assert_eq!(
        saved_request(&replacement).generation,
        saved_request(&original).generation + 1
    );
    assert_eq!(saved_request(&replacement).eligibility_revision, "2");
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 1);

    // A delayed caller waits for the captured attempt, even after a valid new
    // generation starts. Neither an old terminal token nor an absence token
    // may select and cancel that replacement.
    let cancels = fixture.provider.cancel_calls.load(Ordering::SeqCst);
    cleanup
        .wait(&fixture.registry, &fixture.database, &cancel)
        .await?;
    empty_cleanup
        .wait(&fixture.registry, &fixture.database, &cancel)
        .await?;
    assert_eq!(fixture.saved().await?, replacement);
    assert_eq!(
        fixture.provider.cancel_calls.load(Ordering::SeqCst),
        cancels
    );
    assert!(!cleanup.is_complete(&fixture.database).await?);
    assert!(!empty_cleanup.is_complete(&fixture.database).await?);

    // The untouched replacement can still resolve and attach. Roll back the
    // entity transaction so its cleanup token can exercise the terminal checks.
    let replacement_allocation =
        Box::pin(replacement_prepared.resolve(&fixture.database, &cancel)).await?;
    let resolved_replacement = fixture.saved().await?;
    assert_eq!(
        resolved_replacement.allocation_id,
        replacement.allocation_id
    );
    assert_eq!(resolved_replacement.state, AllocationState::Pending);
    let mut txn = fixture.database.txn_begin().await?;
    assert_eq!(replacement_allocation.allocate(&mut txn).await?, 2);
    assert_eq!(
        storage::load(&mut *txn, replacement.allocation_id)
            .await?
            .expect("replacement attached in the entity transaction")
            .state,
        AllocationState::Attached
    );
    txn.rollback().await?;
    assert_eq!(fixture.saved().await?, resolved_replacement);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 2);

    // A terminal replacement still needs its own cleanup check. Accepting any
    // terminal generation would let an old caller forget newer creation IDs.
    let mut txn = fixture.database.txn_begin().await?;
    let replacement_cleanup = fixture
        .registry
        .request_cancellation(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
        .await?;
    txn.commit().await?;
    replacement_cleanup
        .wait(&fixture.registry, &fixture.database, &cancel)
        .await?;
    let cancelled_replacement = fixture.saved().await?;
    assert_eq!(cancelled_replacement.state, AllocationState::Cancelled);
    assert_eq!(
        cancelled_replacement.allocation_id,
        replacement.allocation_id
    );
    assert_eq!(
        saved_request(&cancelled_replacement),
        saved_request(&replacement)
    );
    assert!(!cleanup.is_complete(&fixture.database).await?);
    assert!(replacement_cleanup.is_complete(&fixture.database).await?);
    // A later cleanup request can return the existing terminal result without
    // asking the provider to cancel it again.
    let cancels = fixture.provider.cancel_calls.load(Ordering::SeqCst);
    let mut txn = fixture.database.txn_begin().await?;
    let terminal_cleanup = fixture
        .registry
        .request_cancellation(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
        .await?;
    txn.commit().await?;
    terminal_cleanup
        .wait(&fixture.registry, &fixture.database, &cancel)
        .await?;
    assert!(terminal_cleanup.is_complete(&fixture.database).await?);
    assert_eq!(
        fixture.provider.cancel_calls.load(Ordering::SeqCst),
        cancels
    );
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 2);
    fixture.stop().await;
    Ok(())
}

/// A provider value can fit its declared domain but exceed the consumer's Rust
/// type. Resolution requests cleanup and preserves that error if persistence fails.
#[carbide_macros::sqlx_test]
async fn unrepresentable_remote_value_preserves_the_original_error(database: PgPool) -> TestResult {
    // Eligible i64 provider data exceeds the consumer's i32 representation.
    let value = 2_147_483_648_i64;
    let fixture = RemotePoolFixture::automatic(database, value).await?;
    for cancellation_saved in [true, false] {
        let allocation_calls = fixture.provider.allocation_calls.load(Ordering::SeqCst);
        let cancel = CancellationToken::new();
        let mut txn = fixture.database.txn_begin().await?;
        let selected = fixture
            .registry
            .select(&mut txn, &fixture.descriptor)
            .await?
            .expect("selected remote pool");
        let prepared = selected
            .prepare_request(
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                None,
                CompletionAuthority::Controller {
                    desire_id: Uuid::new_v4(),
                },
            )
            .await?;
        txn.commit().await?;
        let pending = fixture.saved().await?;
        if !cancellation_saved {
            bounded(
                sqlx::query(
                    "ALTER TABLE resource_pool_allocations
                     ADD CONSTRAINT reject_test_cancellation CHECK (state <> 'cancel_requested')",
                )
                .execute(&fixture.database),
            )
            .await?;
        }
        let Err(error) = prepared.resolve(&fixture.database, &cancel).await else {
            panic!("provider value must not fit i32");
        };
        assert!(matches!(
            error,
            ResourcePoolBackendError::Value(ValueConversionError::Consumer {
                rust_type: "i32",
                ..
            })
        ));
        let cancelling = fixture.saved().await?;
        assert_eq!(
            cancelling.state,
            if cancellation_saved {
                AllocationState::CancelRequested
            } else {
                AllocationState::Pending
            }
        );
        assert_eq!(cancelling.allocation_id, pending.allocation_id);
        assert_eq!(saved_request(&cancelling), saved_request(&pending));

        if cancellation_saved {
            // A retry must wait for cleanup, preserving the request that still owns
            // the provider reservation even when this transaction commits.
            let mut txn = fixture.database.txn_begin().await?;
            assert!(matches!(
                selected
                    .prepare_request(
                        &mut txn,
                        OwnerType::Machine,
                        "machine-1",
                        "test-allocation",
                        None,
                        saved_request(&pending).completion_authority.clone(),
                    )
                    .await,
                Err(ResourcePoolBackendError::CleanupPending)
            ));
            txn.commit().await?;
            assert_eq!(fixture.saved().await?, cancelling);
        }
        assert_eq!(
            fixture.provider.allocation_calls.load(Ordering::SeqCst),
            allocation_calls + 1
        );
        assert!(
            fixture
                .provider
                .provider
                .is_provisioned(&assignment(&cancelling).allocation_id)
        );

        // Controller work has no expiry: restore persistence and explicitly clean
        // the same unusable assignment rather than abandoning its saved identity.
        if !cancellation_saved {
            bounded(
                sqlx::query(
                    "ALTER TABLE resource_pool_allocations
                     DROP CONSTRAINT reject_test_cancellation",
                )
                .execute(&fixture.database),
            )
            .await?;
        }
        let mut txn = fixture.database.txn_begin().await?;
        let cleanup = fixture
            .registry
            .request_cancellation(&mut txn, OwnerType::Machine, "machine-1", "test-allocation")
            .await?;
        txn.commit().await?;
        cleanup
            .wait(&fixture.registry, &fixture.database, &cancel)
            .await?;
        let cancelled = fixture.saved().await?;
        assert_eq!(cancelled.state, AllocationState::Cancelled);
        assert_eq!(cancelled.source, cancelling.source);
        assert_eq!(fixture.provider.provider.provisioned_count(), 0);
        assert_eq!(
            fixture.provider.allocation_calls.load(Ordering::SeqCst),
            allocation_calls + 1
        );
    }
    fixture.stop().await;
    Ok(())
}

/// Preparation must reject unusable admission evidence before saving a request.
#[carbide_macros::sqlx_test]
async fn preparation_rejects_unaccepted_corrupt_and_incompatible_definitions(
    database: PgPool,
) -> TestResult {
    struct Case {
        label: &'static str,
        registration: ResourcePoolRegistration,
        value_type: ValueType,
        check_error: fn(&ResourcePoolBackendError) -> bool,
    }
    let fixture = RemotePoolFixture::automatic(database, 1).await?;
    let resolved = fixture
        .registry
        .get(fixture.descriptor.name())
        .expect("resolved pool");
    let original = definitions::latest(&fixture.database, resolved.binding.binding_id)
        .await?
        .expect("accepted definition");
    for case in [
        Case {
            label: "pending definition",
            registration: ResourcePoolRegistration {
                accepted: false,
                ..original.clone()
            },
            value_type: ValueType::Integer,
            check_error: |error| {
                matches!(
                    error,
                    ResourcePoolBackendError::Database(db::DatabaseError::FailedPrecondition(message))
                        if message.contains("has no accepted definition")
                )
            },
        },
        Case {
            label: "corrupt definition",
            registration: ResourcePoolRegistration {
                // A truncated length-delimited field must fail decoding, not look absent.
                request: vec![0x0a],
                ..original.clone()
            },
            value_type: ValueType::Integer,
            check_error: |error| {
                matches!(
                    error,
                    ResourcePoolBackendError::Registration(
                        registration::RegistrationError::Decode(_)
                    )
                )
            },
        },
        Case {
            label: "descriptor domain",
            registration: original,
            value_type: ValueType::Ipv4,
            check_error: |error| {
                matches!(
                    error,
                    ResourcePoolBackendError::Remote(RemoteResourcePoolError::InvalidRecord(
                        "selected backend or value domain differs from the saved binding"
                    ))
                )
            },
        },
    ] {
        let expected = &case.registration;
        sqlx::query(
            "UPDATE resource_pool_registration
             SET request = $1, accepted = $2 WHERE binding_id = $3",
        )
        .bind(&expected.request)
        .bind(expected.accepted)
        .bind(expected.binding_id)
        .execute(&fixture.database)
        .await?;
        let descriptor =
            ResourcePool::<String>::new(fixture.descriptor.name().to_owned(), case.value_type);
        let selected = ResourcePoolWithBackend {
            pool: &descriptor,
            backend: &resolved.backend,
        };
        let mut txn = fixture.database.txn_begin().await?;
        let error = selected
            .prepare_request(
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                None,
                CompletionAuthority::Controller {
                    desire_id: Uuid::new_v4(),
                },
            )
            .await
            .err()
            .expect(case.label);
        assert!((case.check_error)(&error), "{}: {error:?}", case.label);
        txn.commit().await?;
        assert_eq!(
            definitions::latest(&fixture.database, expected.binding_id).await?,
            Some(expected.clone()),
            "{}",
            case.label
        );
        assert_eq!(
            binding::load(&fixture.database, fixture.descriptor.name()).await?,
            Some(resolved.binding.clone()),
            "{}",
            case.label
        );
        assert_eq!(
            storage::latest_for_owner_slot(
                &fixture.database,
                OwnerType::Machine,
                "machine-1",
                "test-allocation"
            )
            .await?,
            None,
            "{}",
            case.label
        );
        assert_eq!(
            fixture.provider.allocation_calls.load(Ordering::SeqCst),
            0,
            "{}",
            case.label
        );
        assert_eq!(
            fixture.provider.recover_calls.load(Ordering::SeqCst),
            0,
            "{}",
            case.label
        );
    }
    fixture.stop().await;
    Ok(())
}

/// Replay preserves the original desire, pool selection, and accepted identity.
#[carbide_macros::sqlx_test]
async fn preparation_rejects_changed_or_invalid_replay_evidence(database: PgPool) -> TestResult {
    #[derive(Clone, Copy, Debug)]
    enum Case {
        OtherDesire,
        OtherPool,
        ProviderIdentity,
        Revision,
    }
    let fixture = RemotePoolFixture::automatic(database, 1).await?;
    let mut txn = fixture.database.txn_begin().await?;
    let selected = fixture
        .registry
        .select(&mut txn, &fixture.descriptor)
        .await?
        .expect("remote pool");
    let authority = CompletionAuthority::Controller {
        desire_id: Uuid::new_v4(),
    };
    selected
        .prepare_request(
            &mut txn,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            authority.clone(),
        )
        .await?;
    let other_descriptor = ResourcePool::<i32>::new("other-vni".to_owned(), ValueType::Integer);
    let other_binding = binding::bind_or_verify(
        &mut txn,
        &ResourcePoolSelection {
            pool_name: other_descriptor.name().to_owned(),
            value_domain: ResourcePoolValueDomain::Integer,
            backend_name: Some("test-provider".to_owned()),
            backend_kind: ResourcePoolBackendKind::Grpc,
            authority_id: fixture.remote.authority_id().to_owned(),
            remote_pool: pool().pool_id,
        },
    )
    .await?;
    txn.commit().await?;
    registration::define(
        &fixture.database,
        fixture.remote.provider(),
        &other_binding,
        None,
        &ResourcePoolEligibility {
            domain: ResourcePoolValueDomain::Integer,
            entries: vec![entry(1, v1::AssignmentMode::Automatic)],
        },
    )
    .await?;
    let original = fixture.saved().await?;
    let other = ResourcePoolWithBackend {
        pool: &other_descriptor,
        backend: selected.backend,
    };
    for case in [
        Case::OtherDesire,
        Case::OtherPool,
        Case::ProviderIdentity,
        Case::Revision,
    ] {
        let mut request = saved_request(&original).clone();
        match case {
            // The lower-level store accepts provider pool IDs and revisions without
            // checking them against the saved registration.
            Case::ProviderIdentity => request.pool_id = "restored-provider-pool".to_owned(),
            Case::Revision => request.eligibility_revision = "initial".to_owned(),
            Case::OtherDesire | Case::OtherPool => {}
        }
        sqlx::query(
            "UPDATE resource_pool_allocations SET remote_request = $1 WHERE allocation_id = $2",
        )
        .bind(Json(&request))
        .bind(original.allocation_id)
        .execute(&fixture.database)
        .await?;
        let before = fixture.saved().await?;
        let mut txn = fixture.database.txn_begin().await?;
        let target = if matches!(case, Case::OtherPool) {
            &other
        } else {
            &selected
        };
        let error = target
            .prepare_request(
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                None,
                if matches!(case, Case::OtherDesire) {
                    CompletionAuthority::Controller {
                        desire_id: Uuid::new_v4(),
                    }
                } else {
                    authority.clone()
                },
            )
            .await
            .err()
            .expect("replay evidence must agree");
        match case {
            Case::OtherDesire => assert!(matches!(
                error,
                ResourcePoolBackendError::Remote(RemoteResourcePoolError::Storage(ref error))
                    if matches!(error.as_ref(), storage::RemoteAllocationError::SlotInUse(
                        db::DatabaseError::FailedPrecondition(message)
                    ) if message == "machine `machine-1` already has an allocation or unfinished request for slot `test-allocation`")
            )),
            Case::OtherPool => assert!(matches!(error, ResourcePoolBackendError::RequestChanged)),
            Case::ProviderIdentity => assert!(matches!(
                error,
                ResourcePoolBackendError::Remote(RemoteResourcePoolError::InvalidRecord(
                    "saved request differs from its accepted pool identity"
                ))
            )),
            Case::Revision => assert!(matches!(
                error,
                ResourcePoolBackendError::Remote(RemoteResourcePoolError::InvalidRecord(
                    "saved request has an invalid eligibility revision"
                ))
            )),
        }
        txn.commit().await?;
        assert_eq!(fixture.saved().await?, before, "{case:?}");
        let requests: Vec<Uuid> = sqlx::query_scalar(
            "SELECT allocation_id FROM resource_pool_allocations
             WHERE owner_type = 'machine' AND owner_id = 'machine-1'",
        )
        .fetch_all(&fixture.database)
        .await?;
        assert_eq!(requests, vec![original.allocation_id], "{case:?}");
        assert_eq!(
            fixture.provider.allocation_calls.load(Ordering::SeqCst),
            0,
            "{case:?}"
        );
        assert_eq!(
            fixture.provider.recover_calls.load(Ordering::SeqCst),
            0,
            "{case:?}"
        );
    }
    fixture.stop().await;
    Ok(())
}

/// A failed typed ownership read is an error and cannot withdraw Attached ownership.
#[carbide_macros::sqlx_test]
async fn owned_lookup_preserves_attachment_when_identity_or_value_is_invalid(
    database: PgPool,
) -> TestResult {
    #[derive(Clone, Copy, Debug)]
    enum Case {
        Authority,
        Domain,
        Narrowing,
    }
    let fixture = RemotePoolFixture::automatic(database, 2_147_483_648).await?;
    let descriptor =
        ResourcePool::<i64>::new(fixture.descriptor.name().to_owned(), ValueType::Integer);
    let mut txn = fixture.database.txn_begin().await?;
    let selected = fixture
        .registry
        .select(&mut txn, &descriptor)
        .await?
        .expect("i64 consumer");
    txn.commit().await?;
    let allocation = selected
        .prepare_allocation(
            &fixture.database,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            &CancellationToken::new(),
        )
        .await?;
    let mut txn = fixture.database.txn_begin().await?;
    assert_eq!(allocation.allocate(&mut txn).await?, 2_147_483_648);
    txn.commit().await?;
    let attached = fixture.saved().await?;
    assert_eq!(attached.state, AllocationState::Attached);
    for case in [Case::Authority, Case::Domain, Case::Narrowing] {
        let mut request = saved_request(&attached).clone();
        if matches!(case, Case::Authority) {
            request.authority_id = "restored-authority".to_owned();
        }
        sqlx::query(
            "UPDATE resource_pool_allocations SET remote_request = $1 WHERE allocation_id = $2",
        )
        .bind(Json(&request))
        .bind(attached.allocation_id)
        .execute(&fixture.database)
        .await?;
        let before = fixture.saved().await?;
        let mut txn = fixture.database.txn_begin().await?;
        let error = if matches!(case, Case::Domain) {
            let descriptor = ResourcePool::<std::net::Ipv4Addr>::new(
                fixture.descriptor.name().to_owned(),
                ValueType::Ipv4,
            );
            fixture
                .registry
                .find_owned(
                    &descriptor,
                    &mut txn,
                    OwnerType::Machine,
                    "machine-1",
                    "test-allocation",
                )
                .await
                .err()
        } else {
            fixture
                .registry
                .find_owned(
                    &fixture.descriptor,
                    &mut txn,
                    OwnerType::Machine,
                    "machine-1",
                    "test-allocation",
                )
                .await
                .err()
        }
        .expect("incompatible ownership lookup must fail rather than return absence");
        match case {
            Case::Authority => assert!(matches!(
                error,
                ResourcePoolBackendError::Remote(RemoteResourcePoolError::InvalidRecord(
                    "attached allocation belongs to a different provider authority"
                ))
            )),
            Case::Domain => assert!(matches!(
                error,
                ResourcePoolBackendError::Value(ValueConversionError::Wire(_))
            )),
            Case::Narrowing => assert!(matches!(
                error,
                ResourcePoolBackendError::Value(ValueConversionError::Consumer {
                    rust_type: "i32",
                    ..
                })
            )),
        }
        let inspection_error = if matches!(case, Case::Domain) {
            let descriptor = ResourcePool::<std::net::Ipv4Addr>::new(
                fixture.descriptor.name().to_owned(),
                ValueType::Ipv4,
            );
            fixture
                .registry
                .inspect_allocations(
                    &descriptor,
                    &mut txn,
                    OwnerType::Machine,
                    "machine-1",
                    "test-allocation",
                )
                .await
                .err()
        } else {
            fixture
                .registry
                .inspect_allocations(
                    &fixture.descriptor,
                    &mut txn,
                    OwnerType::Machine,
                    "machine-1",
                    "test-allocation",
                )
                .await
                .err()
        }
        .expect("inspection must reject the same invalid ownership evidence");
        match case {
            Case::Authority => assert!(matches!(
                inspection_error,
                ResourcePoolBackendError::Remote(RemoteResourcePoolError::InvalidRecord(_))
            )),
            Case::Domain => assert!(matches!(
                inspection_error,
                ResourcePoolBackendError::Value(ValueConversionError::Wire(_))
            )),
            Case::Narrowing => assert!(matches!(
                inspection_error,
                ResourcePoolBackendError::Value(ValueConversionError::Consumer {
                    rust_type: "i32",
                    ..
                })
            )),
        }
        txn.commit().await?;
        assert_eq!(fixture.saved().await?, before, "{case:?}");
        assert!(
            fixture
                .provider
                .provider
                .is_provisioned(&assignment(&attached).allocation_id),
            "{case:?}"
        );
        assert_eq!(
            fixture.provider.cancel_calls.load(Ordering::SeqCst),
            0,
            "{case:?}"
        );
        assert_eq!(
            fixture.provider.release_calls.load(Ordering::SeqCst),
            0,
            "{case:?}"
        );
    }
    // Two attached records must fail inspection rather than choosing one and
    // leaving the other's ownership invisible. The provider grant stays held.
    sqlx::query(
        "INSERT INTO resource_pool_allocations
        (allocation_id, binding_id, pool_name, owner_type, owner_id, remote_request, state, result)
        SELECT $1, binding_id, pool_name, owner_type, owner_id,
            jsonb_set(remote_request, '{generation}', '1'), state, jsonb_set(result, '{result,allocation_id}', to_jsonb($3::text))
        FROM resource_pool_allocations WHERE allocation_id = $2",
    )
    .bind(Uuid::new_v4())
    .bind(attached.allocation_id)
    .bind(Uuid::new_v4().to_string())
    .execute(&fixture.database)
    .await?;
    let mut txn = fixture.database.txn_begin().await?;
    assert!(matches!(
        fixture
            .registry
            .inspect_allocations(
                &descriptor,
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
            )
            .await,
        Err(ResourcePoolBackendError::Remote(
            RemoteResourcePoolError::InvalidRecord(
                "pool has multiple attached allocations for one owner slot"
            )
        ))
    ));
    txn.commit().await?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM resource_pool_allocations WHERE owner_id = 'machine-1'",
    )
    .fetch_one(&fixture.database)
    .await?;
    assert_eq!(count, 2);
    assert!(
        fixture
            .provider
            .provider
            .is_provisioned(&assignment(&attached).allocation_id)
    );
    fixture.stop().await;
    Ok(())
}

/// Caller records and prepared requests share one transaction, including when
/// two callers independently select the same next owner-slot generation.
#[carbide_macros::sqlx_test]
async fn competing_preparations_preserve_the_callers_transaction(database: PgPool) -> TestResult {
    async fn create(
        selected: &ResourcePoolWithBackend<'_, i32>,
        database: &PgPool,
        creation_id: Uuid,
    ) -> TestResult<Option<Uuid>> {
        let mut txn = database.txn_begin().await?;
        sqlx::query("INSERT INTO shared_test_creation (id) VALUES ($1)")
            .bind(creation_id)
            .execute(&mut *txn)
            .await?;
        match selected
            .prepare_request(
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                None,
                CompletionAuthority::Controller {
                    desire_id: creation_id,
                },
            )
            .await
        {
            Ok(prepared) => {
                let super::PreparedState::Remote { request, .. } = prepared.state else {
                    panic!("expected a prepared remote request");
                };
                assert_eq!(request.owner.generation, 0);
                sqlx::query("UPDATE shared_test_creation SET request_id = $1 WHERE id = $2")
                    .bind(request.request_id)
                    .bind(creation_id)
                    .execute(&mut *txn)
                    .await?;
                // Commit before returning: the competing INSERT waits for
                // this transaction before it can report its constraint error.
                txn.commit().await?;
                Ok(Some(request.request_id))
            }
            Err(ResourcePoolBackendError::Remote(RemoteResourcePoolError::Storage(error)))
                if matches!(
                    error.as_ref(),
                    storage::RemoteAllocationError::GenerationExists(_)
                        | storage::RemoteAllocationError::SlotInUse(_)
                ) =>
            {
                // The rejected INSERT must roll back only its savepoint.
                // Updating the caller's earlier row proves it survived and
                // that the outer transaction remains writable.
                let updated =
                    sqlx::query("UPDATE shared_test_creation SET request_id = id WHERE id = $1")
                        .bind(creation_id)
                        .execute(&mut *txn)
                        .await?;
                assert_eq!(updated.rows_affected(), 1);
                txn.rollback().await?;
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    let fixture = RemotePoolFixture::automatic(database, 1).await?;
    sqlx::query("CREATE TABLE shared_test_creation (id UUID PRIMARY KEY, request_id UUID)")
        .execute(&fixture.database)
        .await?;
    let selected = fixture
        .registry
        .select(
            &mut PgPoolReader::from(fixture.database.clone()),
            &fixture.descriptor,
        )
        .await?
        .expect("selected remote pool");

    // A successful preparation also disappears with its caller's rollback.
    let discarded_creation_id = Uuid::new_v4();
    let mut txn = fixture.database.txn_begin().await?;
    sqlx::query("INSERT INTO shared_test_creation (id) VALUES ($1)")
        .bind(discarded_creation_id)
        .execute(&mut *txn)
        .await?;
    let prepared = selected
        .prepare_request(
            &mut txn,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            CompletionAuthority::Controller {
                desire_id: discarded_creation_id,
            },
        )
        .await?;
    let super::PreparedState::Remote { request, .. } = prepared.state else {
        panic!("expected a prepared remote request");
    };
    let discarded_request_id = request.request_id;
    sqlx::query("UPDATE shared_test_creation SET request_id = $1 WHERE id = $2")
        .bind(discarded_request_id)
        .bind(discarded_creation_id)
        .execute(&mut *txn)
        .await?;
    txn.rollback().await?;
    assert_eq!(
        storage::load(&fixture.database, discarded_request_id).await?,
        None
    );
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM shared_test_creation WHERE id = $1)",
        )
        .bind(discarded_creation_id)
        .fetch_one(&fixture.database)
        .await?
    );

    let mut blocker = fixture.database.txn_begin().await?;
    sqlx::query("LOCK TABLE resource_pool_allocations IN SHARE MODE")
        .execute(&mut *blocker)
        .await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let unblock = async {
        // Both preparations must finish their history reads and reach INSERT
        // before either can commit its independently generated request UUID.
        loop {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE datname = current_database()
                 AND wait_event_type = 'Lock' AND $1 = ANY(pg_blocking_pids(pid))
                 AND strpos(query, 'INSERT INTO resource_pool_allocations') > 0",
            )
            .bind(blocker_pid)
            .fetch_one(&fixture.database)
            .await?;
            if blocked == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        blocker
            .commit()
            .await
            .map_err(Box::<dyn std::error::Error>::from)
    };
    let first_creation_id = Uuid::new_v4();
    let second_creation_id = Uuid::new_v4();
    let (first, second, unblocked) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            create(&selected, &fixture.database, first_creation_id),
            create(&selected, &fixture.database, second_creation_id),
            unblock,
        )
    })
    .await?;
    unblocked?;
    let (creation_id, request_id) = match (first?, second?) {
        (Some(request_id), None) => (first_creation_id, request_id),
        (None, Some(request_id)) => (second_creation_id, request_id),
        other => panic!("one preparation must commit and one must conflict: {other:?}"),
    };

    let creations: Vec<(Uuid, Option<Uuid>)> =
        sqlx::query_as("SELECT id, request_id FROM shared_test_creation ORDER BY id")
            .fetch_all(&fixture.database)
            .await?;
    assert_eq!(creations, vec![(creation_id, Some(request_id))]);
    let requests: Vec<Uuid> = sqlx::query_scalar(
        "SELECT allocation_id FROM resource_pool_allocations
         WHERE owner_type = $1 AND owner_id = $2 AND remote_request->>'slot' = $3
         ORDER BY allocation_id",
    )
    .bind(OwnerType::Machine.to_string())
    .bind("machine-1")
    .bind("test-allocation")
    .fetch_all(&fixture.database)
    .await?;
    assert_eq!(requests, vec![request_id]);
    let saved = fixture.saved().await?;
    assert_eq!(saved.allocation_id, request_id);
    assert_eq!(saved.state, AllocationState::Pending);
    assert_eq!(saved_request(&saved).generation, 0);
    assert_eq!(
        saved_request(&saved).completion_authority,
        CompletionAuthority::Controller {
            desire_id: creation_id,
        }
    );
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 0);
    fixture.stop().await;
    Ok(())
}

/// Two pools can retain attached generations, but older release intent must
/// block preparation even when a newer generation is already serving.
#[carbide_macros::sqlx_test]
async fn retained_other_pool_cannot_hide_older_cleanup(database: PgPool) -> TestResult {
    let local = LocalProvider::new(
        pool(),
        v1::ValueDomain::Integer,
        vec![1_i64.into(), 2_i64.into()],
        None,
    )?;
    let eligibility = ResourcePoolEligibility {
        domain: ResourcePoolValueDomain::Integer,
        entries: vec![entry(1, v1::AssignmentMode::Automatic)],
    };
    let mut fixture = RemotePoolFixture::new(database, local, &eligibility, Fault::None).await?;
    let other = fixture
        .add_pool(
            "retained-other-pool",
            &ResourcePoolEligibility {
                domain: ResourcePoolValueDomain::Integer,
                entries: vec![entry(2, v1::AssignmentMode::Automatic)],
            },
        )
        .await?;
    let mut txn = fixture.database.txn_begin().await?;
    let source = fixture
        .registry
        .select(&mut txn, &fixture.descriptor)
        .await?
        .expect("source pool");
    let destination = fixture
        .registry
        .select(&mut txn, &other)
        .await?
        .expect("destination pool");
    txn.commit().await?;
    let cancel = CancellationToken::new();
    let first = source
        .prepare_allocation(
            &fixture.database,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            &cancel,
        )
        .await?;
    let mut txn = fixture.database.txn_begin().await?;
    first.allocate(&mut txn).await?;
    txn.commit().await?;
    let original = fixture.saved().await?;
    let second = destination
        .prepare_allocation(
            &fixture.database,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            &cancel,
        )
        .await?;
    let mut txn = fixture.database.txn_begin().await?;
    second.allocate(&mut txn).await?;
    txn.commit().await?;
    let newer = fixture.saved().await?;
    assert_ne!(original.allocation_id, newer.allocation_id);
    assert_eq!(newer.state, AllocationState::Attached);
    let mut reader = PgPoolReader::from(fixture.database.clone());
    assert!(
        fixture
            .registry
            .has_values(&mut reader, &fixture.descriptor)
            .await?
    );
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 2);
    // Each typed inspection sees its own retained assignment.
    assert_eq!(
        fixture.inspected(&fixture.descriptor).await?,
        vec![AllocationStatus::Attached { value: 1 }]
    );
    assert_eq!(
        fixture.inspected(&other).await?,
        vec![AllocationStatus::Attached { value: 2 }]
    );
    // An older attachment in this pool still prevents a second reservation,
    // even when the latest generation belongs to the other pool.
    assert!(matches!(
        source
            .prepare_allocation(
                &fixture.database,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                None,
                &cancel,
            )
            .await,
        Err(ResourcePoolBackendError::Remote(RemoteResourcePoolError::Storage(ref error)))
            if matches!(error.as_ref(), storage::RemoteAllocationError::SlotInUse(_))
    ));
    assert_eq!(fixture.saved().await?, newer);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 2);
    let mut txn = fixture.database.txn_begin().await?;
    let owned = fixture
        .registry
        .find_owned(
            &fixture.descriptor,
            &mut txn,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
        )
        .await?
        .expect("retained source");
    let cleanup = owned.cleanup();
    assert!(matches!(
        owned
            .release(&carbide_instrument::Instrumentation::noop(), &mut txn)
            .await?,
        ConditionalWrite::Applied(())
    ));
    txn.commit().await?;
    assert!(matches!(
        source
            .prepare_allocation(
                &fixture.database,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                None,
                &cancel
            )
            .await,
        Err(ResourcePoolBackendError::CleanupPending)
    ));
    // An older release also blocks replay of this controller's Pending
    // request. Roll back the fixture change to keep the retained attachment.
    let authority = CompletionAuthority::Controller {
        desire_id: Uuid::new_v4(),
    };
    let mut replay = saved_request(&newer).clone();
    replay.completion_authority = authority.clone();
    let mut txn = fixture.database.txn_begin().await?;
    sqlx::query("UPDATE resource_pool_allocations SET state = 'pending', remote_request = $1 WHERE allocation_id = $2")
        .bind(Json(replay)).bind(newer.allocation_id).execute(&mut *txn).await?;
    let before = storage::load(&mut *txn, newer.allocation_id).await?;
    assert!(matches!(
        destination
            .prepare_request(
                &mut txn,
                OwnerType::Machine,
                "machine-1",
                "test-allocation",
                None,
                authority,
            )
            .await,
        Err(ResourcePoolBackendError::CleanupPending)
    ));
    assert_eq!(storage::load(&mut *txn, newer.allocation_id).await?, before);
    txn.rollback().await?;
    assert_eq!(
        fixture.cleanup_status().await?,
        AllocationCleanupStatus {
            cancellation_requested: false,
            release_requested: true,
        }
    );
    // An older release remains visible beside the newer attached assignment.
    assert_eq!(
        fixture.inspected(&fixture.descriptor).await?,
        vec![AllocationStatus::ReleaseRequested { value: 1 }]
    );
    assert_eq!(
        fixture.inspected(&other).await?,
        vec![AllocationStatus::Attached { value: 2 }]
    );
    assert_eq!(
        fixture.saved().await?,
        newer,
        "latest generation alone does not reveal the older release"
    );
    cleanup
        .wait(&fixture.registry, &fixture.database, &cancel)
        .await?;
    assert_eq!(
        storage::load(&fixture.database, original.allocation_id)
            .await?
            .expect("original terminal request")
            .state,
        AllocationState::Released
    );
    assert_eq!(
        fixture.cleanup_status().await?,
        AllocationCleanupStatus::default()
    );
    let replacement = source
        .prepare_allocation(
            &fixture.database,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            &cancel,
        )
        .await?;
    replacement.cancel(&fixture.database).await?;
    fixture
        .remote
        .reconcile(fixture.saved().await?.allocation_id, &cancel)
        .await?;
    assert_eq!(fixture.saved().await?.state, AllocationState::Cancelled);
    assert_eq!(fixture.provider.provider.provisioned_count(), 1);
    fixture.stop().await;
    Ok(())
}

/// A preparation queued on retained ownership must not skip generations added
/// during its lock wait; otherwise it can reserve an already occupied pool.
#[carbide_macros::sqlx_test]
async fn queued_preparation_cannot_skip_unseen_attached_generations(
    database: PgPool,
) -> TestResult {
    let mut fixture = RemotePoolFixture::automatic(database, 1).await?;
    let other = fixture
        .add_pool(
            "queued-destination",
            &ResourcePoolEligibility {
                domain: ResourcePoolValueDomain::Integer,
                entries: vec![entry(2, v1::AssignmentMode::Automatic)],
            },
        )
        .await?;
    let third = fixture
        .add_pool(
            "newer-retained-pool",
            &ResourcePoolEligibility {
                domain: ResourcePoolValueDomain::Integer,
                entries: vec![entry(3, v1::AssignmentMode::Automatic)],
            },
        )
        .await?;
    let mut reader = PgPoolReader::from(fixture.database.clone());
    let source = fixture
        .registry
        .select(&mut reader, &fixture.descriptor)
        .await?
        .unwrap();
    let destination = fixture.registry.select(&mut reader, &other).await?.unwrap();
    let cancel = CancellationToken::new();
    let allocation = source
        .prepare_allocation(
            &fixture.database,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            &cancel,
        )
        .await?;
    let mut txn = fixture.database.txn_begin().await?;
    allocation.allocate(&mut txn).await?;
    txn.commit().await?;
    let original = fixture.saved().await?;

    // Hold the retained row while the destination's history scan takes its
    // statement snapshot. Polling the future stops once SQL reports this wait.
    let mut blocker = fixture.database.txn_begin().await?;
    sqlx::query(
        "SELECT allocation_id FROM resource_pool_allocations WHERE allocation_id = $1 FOR UPDATE",
    )
    .bind(original.allocation_id)
    .fetch_one(&mut *blocker)
    .await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    let mut waiting_txn = fixture.database.txn_begin().await?;
    let error = {
        let waiting = destination.prepare_request(
            &mut waiting_txn,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            None,
            CompletionAuthority::Controller {
                desire_id: Uuid::new_v4(),
            },
        );
        tokio::pin!(waiting);
        tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                result = &mut waiting => panic!("preparation must wait for retained ownership: {}", result.is_ok()),
                blocked = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database()
                     AND $1 = ANY(pg_blocking_pids(pid)) AND strpos(query, 'FOR UPDATE') > 0)"
                ).bind(blocker_pid).fetch_one(&fixture.database) => {
                    if blocked? { break; }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    }).await??;

        // Model two grants committed while that snapshot was waiting. These saved
        // rows isolate database admission from provider dispatch: the destination
        // is occupied, but the newest attachment belongs to the third pool.
        for (descriptor, generation, value) in [(&other, 1, 2), (&third, 2, 3)] {
            let binding = &fixture.registry.get(descriptor.name()).unwrap().binding;
            let mut request = saved_request(&original).clone();
            request.generation = generation;
            let mut granted = assignment(&original).clone();
            granted.value = ResourcePoolValue::Integer(value);
            granted.allocation_id = Uuid::new_v4().to_string();
            sqlx::query("INSERT INTO resource_pool_allocations
            (allocation_id, binding_id, pool_name, owner_type, owner_id, remote_request, state, result)
            VALUES ($1, $2, $3, $4, $5, $6, 'attached', $7)")
            .bind(Uuid::new_v4()).bind(binding.binding_id).bind(descriptor.name())
            .bind(OwnerType::Machine.to_string()).bind("machine-1")
            .bind(Json(request)).bind(Json(AllocationResult::Allocated(granted)))
            .execute(&mut *blocker).await?;
        }
        blocker.commit().await?;
        waiting
            .await
            .err()
            .expect("stale preparation must not skip to generation 3")
    };
    assert!(
        matches!(error, ResourcePoolBackendError::Remote(RemoteResourcePoolError::Storage(error))
        if matches!(error.as_ref(), storage::RemoteAllocationError::GenerationExists(_)))
    );
    // The conflict rolls back only the inner insertion, leaving the caller usable.
    waiting_txn.commit().await?;
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM resource_pool_allocations WHERE owner_id = 'machine-1'",
    )
    .fetch_one(&fixture.database)
    .await?;
    assert_eq!(count, 3);
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 1);
    fixture.stop().await;
    Ok(())
}

/// Shared Exact preparation must reach the Exact RPC for an automatic value;
/// treating it as a requested manual value would reject this assignment.
#[carbide_macros::sqlx_test]
async fn shared_exact_preparation_preserves_the_provider_assignment_mode(
    database: PgPool,
) -> TestResult {
    let fixture = RemotePoolFixture::automatic(database, 1).await?;
    let cancel = CancellationToken::new();
    let selected = fixture
        .registry
        .select(
            &mut PgPoolReader::from(fixture.database.clone()),
            &fixture.descriptor,
        )
        .await?
        .expect("remote pool");
    let allocation = selected
        .prepare_exact_allocation(
            &fixture.database,
            OwnerType::Machine,
            "machine-1",
            "test-allocation",
            1,
            &cancel,
        )
        .await?;
    let saved = fixture.saved().await?;
    assert_eq!(
        saved_request(&saved).selection,
        AllocationSelection::Exact(ResourcePoolValue::Integer(1))
    );
    assert_eq!(
        assignment(&saved).assignment_mode,
        AssignmentMode::Automatic
    );
    assert_eq!(allocation.value(), Some(&1));

    // The same shared cleanup path frees an unused Exact reservation.
    allocation.cancel(&fixture.database).await?;
    fixture
        .remote
        .reconcile(saved.allocation_id, &cancel)
        .await?;
    assert_eq!(fixture.inspected(&fixture.descriptor).await?, Vec::new());
    assert_eq!(fixture.provider.provider.provisioned_count(), 0);
    fixture.stop().await;
    Ok(())
}

/// Membership uses current inventory or acknowledged constraints, not free counts.
/// Integrated growth and provider growth must be visible without a new allocation RPC.
#[carbide_macros::sqlx_test]
async fn shared_membership_preserves_growth_and_mixed_backend_values(
    database: PgPool,
) -> TestResult {
    let mut fixture = RemotePoolFixture::automatic(database, 1).await?;
    let native = ResourcePool::<i32>::new("native-membership".to_owned(), ValueType::Integer);
    let peer =
        ResourcePool::<i32>::new("integrated-membership-peer".to_owned(), ValueType::Integer);
    let absent = ResourcePool::<i32>::new("absent-membership".to_owned(), ValueType::Integer);
    let mut txn = fixture.database.txn_begin().await?;
    assert!(!fixture.registry.has_values(&mut txn, &absent).await?);
    assert!(
        fixture
            .registry
            .has_values(&mut txn, &fixture.descriptor)
            .await?
    );
    db::resource_pool::populate(&native, &mut txn, vec![2], false).await?;
    assert!(fixture.registry.has_values(&mut txn, &native).await?);
    db::resource_pool::populate(&peer, &mut txn, vec![1], false).await?;
    assert_eq!(
        fixture
            .registry
            .find_integer_overlap(&mut txn, &native, &peer)
            .await?,
        None
    );
    assert_eq!(
        fixture
            .registry
            .find_integer_overlap(&mut txn, &fixture.descriptor, &native)
            .await?,
        None
    );

    // A grown manual value remains membership after it is allocated.
    db::resource_pool::populate(&native, &mut txn, vec![1], false).await?;
    db::resource_pool::allocate_exact(&native, &mut txn, OwnerType::Machine, "native-owner", 1)
        .await?;
    for (first, second) in [
        (&native, &fixture.descriptor),
        (&fixture.descriptor, &native),
    ] {
        assert_eq!(
            fixture
                .registry
                .find_integer_overlap(&mut txn, first, second)
                .await?,
            Some(1)
        );
    }

    // Integer inspection must also support Rust integer types wider than i32.
    let wide = ResourcePool::<u32>::new("wide-membership".to_owned(), ValueType::Integer);
    db::resource_pool::populate(&wide, &mut txn, vec![u32::MAX], true).await?;
    assert_eq!(
        fixture
            .registry
            .find_integer_overlap(&mut txn, &wide, &wide)
            .await?,
        Some(i64::from(u32::MAX))
    );
    txn.commit().await?;

    let other = fixture
        .add_pool(
            "remote-membership",
            &ResourcePoolEligibility {
                domain: ResourcePoolValueDomain::Integer,
                entries: vec![entry(2, v1::AssignmentMode::Automatic)],
            },
        )
        .await?;
    let mut reader = PgPoolReader::from(fixture.database.clone());
    // Rebuilding the registry also resolves Integrated inventory. Its membership
    // still includes the grown, allocated manual value in a distinct pool.
    assert!(fixture.registry.has_values(&mut reader, &native).await?);
    assert_eq!(
        fixture
            .registry
            .find_integer_overlap(&mut reader, &native, &peer)
            .await?,
        Some(1)
    );
    assert_eq!(
        fixture
            .registry
            .find_integer_overlap(&mut reader, &fixture.descriptor, &other)
            .await?,
        None
    );

    // Acknowledged growth adds the shared value to remote membership.
    let binding = &fixture
        .registry
        .get(other.name())
        .expect("other binding")
        .binding;
    let definition = registration::define(
        &fixture.database,
        fixture.remote.provider(),
        binding,
        Some(1),
        &ResourcePoolEligibility {
            domain: ResourcePoolValueDomain::Integer,
            entries: vec![
                entry(2, v1::AssignmentMode::Automatic),
                entry(1, v1::AssignmentMode::Manual),
            ],
        },
    )
    .await?;
    let mut txn = fixture.database.txn_begin().await?;
    assert_eq!(
        fixture
            .registry
            .find_integer_overlap(&mut txn, &fixture.descriptor, &other)
            .await?,
        Some(1)
    );
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 0);

    // Saved bytes can decode successfully yet contain invalid eligibility.
    // Check the whole list before presence can return after its first valid entry.
    for empty in [true, false] {
        let mut invalid = definition.clone();
        if empty {
            invalid.eligibility.clear();
        } else {
            invalid.eligibility.push(v1::Eligibility {
                assignment_mode: v1::AssignmentMode::Unspecified as i32,
                entries: Some(v1::eligibility::Entries::Value(3_i64.into())),
            });
        }
        sqlx::query(
            "UPDATE resource_pool_registration SET request = $1 WHERE binding_id = $2 AND accepted",
        )
        .bind(invalid.encode_to_vec())
        .bind(binding.binding_id)
        .execute(&mut *txn)
        .await?;
        assert!(
            matches!(
                fixture.registry.has_values(&mut txn, &other).await,
                Err(ResourcePoolBackendError::Value(_))
            ),
            "empty eligibility: {empty}"
        );
        assert!(
            matches!(
                fixture
                    .registry
                    .find_integer_overlap(&mut txn, &fixture.descriptor, &other)
                    .await,
                Err(ResourcePoolBackendError::Value(_))
            ),
            "empty eligibility: {empty}"
        );
    }

    // A binding alone is not an acknowledged definition. Neither presence nor
    // capacity may silently treat this missing acknowledgement as an empty pool.
    sqlx::query("DELETE FROM resource_pool_registration WHERE binding_id = $1")
        .bind(binding.binding_id)
        .execute(&mut *txn)
        .await?;
    assert!(matches!(
        fixture.registry.has_values(&mut txn, &other).await,
        Err(ResourcePoolBackendError::Database(
            db::DatabaseError::FailedPrecondition(_)
        ))
    ));
    assert!(matches!(
        fixture.registry.is_configured(&mut txn, &other).await,
        Err(ResourcePoolBackendError::Database(
            db::DatabaseError::FailedPrecondition(_)
        ))
    ));
    txn.rollback().await?;
    fixture.stop().await;
    Ok(())
}

/// Public deltas must replay a pending Define rather than append another
/// successor; repeated deltas keep the acknowledged revision unchanged.
#[carbide_macros::sqlx_test]
async fn growth_delta_replays_the_saved_definition_without_duplicate_revisions(
    database: PgPool,
) -> TestResult {
    let fixture = RemotePoolFixture::automatic(database, 1).await?;
    let binding = &fixture
        .registry
        .get(fixture.descriptor.name())
        .expect("remote binding")
        .binding;
    let original = registration::latest_accepted(&fixture.database, binding)
        .await?
        .expect("accepted seed");
    let delta = model::resource_pool::ResourcePoolDef {
        pool_type: model::resource_pool::ResourcePoolType::Integer,
        prefix: None,
        ranges: vec![model::resource_pool::Range {
            start: "2".to_owned(),
            end: "4".to_owned(),
            auto_assign: true,
        }],
        delegate_prefix_len: None,
    };
    let mut pending = original.clone();
    pending.previous_revision = Some("1".to_owned());
    pending.eligibility_revision = "2".to_owned();
    pending
        .eligibility
        .extend(ResourcePoolEligibility::try_from(delta.clone())?.entries);
    let saved = ResourcePoolRegistration {
        binding_id: binding.binding_id,
        revision: 2,
        request: pending.encode_to_vec(),
        accepted: false,
    };
    let mut txn = fixture.database.txn_begin().await?;
    definitions::insert(&mut txn, &saved).await?;
    txn.commit().await?;
    // This is the durable state after provider acceptance but before Core has
    // committed acknowledgement. Existing registration tests inject lost RPCs.
    fixture.remote.provider().define(pending.clone()).await?;
    let pools = HashMap::from([(fixture.descriptor.name().to_owned(), delta)]);
    fixture.registry.grow(&fixture.database, &pools).await?;
    let acknowledged = definitions::latest(&fixture.database, binding.binding_id)
        .await?
        .expect("grown revision");
    assert!(acknowledged.accepted);
    assert_eq!(acknowledged.request, saved.request);
    assert_eq!(acknowledged.revision, saved.revision);
    let calls = fixture
        .provider
        .define_requests
        .lock()
        .expect("Define requests")
        .clone();
    assert_eq!(calls, vec![original.clone(), pending.clone(), pending]);
    fixture.registry.grow(&fixture.database, &pools).await?;
    assert_eq!(
        definitions::latest(&fixture.database, binding.binding_id).await?,
        Some(acknowledged)
    );
    assert_eq!(
        fixture
            .provider
            .define_requests
            .lock()
            .expect("Define requests")
            .len(),
        calls.len()
    );
    assert_eq!(
        registration::accepted(&fixture.database, binding, 1).await?,
        Some(original)
    );
    fixture.stop().await;
    Ok(())
}

/// Neither a native/remote batch nor multiple remote pools has an atomic
/// commit protocol. Reject both without committing bindings or inventory and
/// without calling Define.
#[carbide_macros::sqlx_test]
async fn growth_rejects_unsupported_batches_before_effects(database: PgPool) -> TestResult {
    let mut fixture = RemotePoolFixture::automatic(database, 1).await?;
    let peer = fixture
        .add_pool(
            "growth-peer",
            &ResourcePoolEligibility {
                domain: ResourcePoolValueDomain::Integer,
                entries: vec![entry(1, v1::AssignmentMode::Automatic)],
            },
        )
        .await?;
    let registrations_before: Vec<(Uuid, i64, Vec<u8>, bool)> = sqlx::query_as(
        "SELECT binding_id, revision, request, accepted FROM resource_pool_registration ORDER BY binding_id, revision"
    )
    .fetch_all(&fixture.database)
    .await?;
    let bindings_before = binding::all(&fixture.database).await?;
    let definitions_before = db::resource_pool::all_stored_defs(&fixture.database).await?;
    let calls_before = fixture
        .provider
        .define_requests
        .lock()
        .expect("Define requests")
        .clone();
    let definition = model::resource_pool::ResourcePoolDef {
        pool_type: model::resource_pool::ResourcePoolType::Integer,
        prefix: None,
        ranges: vec![model::resource_pool::Range {
            start: "2".to_owned(),
            end: "4".to_owned(),
            auto_assign: true,
        }],
        delegate_prefix_len: None,
    };
    for (scenario, other) in [
        ("mixed", "new-native-growth"),
        ("multiple remote", peer.name()),
    ] {
        let error = fixture
            .registry
            .grow(
                &fixture.database,
                &HashMap::from([
                    (fixture.descriptor.name().to_owned(), definition.clone()),
                    (other.to_owned(), definition.clone()),
                ]),
            )
            .await
            .expect_err(scenario);
        assert!(
            matches!(
                error,
                crate::ResourcePoolGrowthError::Database(DatabaseError::FailedPrecondition(_))
            ),
            "{scenario}: {error}"
        );
        assert_eq!(
            binding::all(&fixture.database).await?,
            bindings_before,
            "{scenario}"
        );
        assert_eq!(
            db::resource_pool::all_stored_defs(&fixture.database).await?,
            definitions_before,
            "{scenario}"
        );
        assert_eq!(
            *fixture
                .provider
                .define_requests
                .lock()
                .expect("Define requests"),
            calls_before,
            "{scenario}"
        );
        let registrations: Vec<(Uuid, i64, Vec<u8>, bool)> = sqlx::query_as(
            "SELECT binding_id, revision, request, accepted FROM resource_pool_registration ORDER BY binding_id, revision"
        )
        .fetch_all(&fixture.database)
        .await?;
        assert_eq!(registrations, registrations_before, "{scenario}");
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM resource_pool WHERE name IN ($1, $2)")
                .bind(fixture.descriptor.name())
                .bind(other)
                .fetch_one(&fixture.database)
                .await?;
        assert_eq!(rows, 0, "{scenario}");
    }
    fixture.stop().await;
    Ok(())
}

/// A first binding committed during growth must never route provider inventory
/// through SQL. The resource-table lock pauses resolution after its binding
/// snapshot, before it checks the pool's stored inventory.
#[carbide_macros::sqlx_test]
async fn growth_rechecks_a_concurrently_created_remote_binding(database: PgPool) -> TestResult {
    let fixture = RemotePoolFixture::automatic(database, 1).await?;
    let name = "concurrent-growth";
    let mut gate = fixture.database.txn_begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query("LOCK TABLE resource_pool IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *gate)
        .await?;
    let pools = HashMap::from([(
        name.to_owned(),
        model::resource_pool::ResourcePoolDef {
            pool_type: model::resource_pool::ResourcePoolType::Integer,
            ranges: vec![model::resource_pool::Range {
                start: "2".to_owned(),
                end: "4".to_owned(),
                auto_assign: true,
            }],
            prefix: None,
            delegate_prefix_len: None,
        },
    )]);
    let mut growth = Box::pin(fixture.registry.grow(&fixture.database, &pools));
    let mut reader = PgPoolReader::from(fixture.database.clone());
    tokio::select! {
        result = &mut growth => panic!("growth passed the inventory gate: {result:?}"),
        _ = db::test_support::postgres::wait_for_blocked_query(&mut reader, gate_pid, "resource_pool") => {}
    }
    let original = &fixture
        .registry
        .get(fixture.descriptor.name())
        .expect("provider pool")
        .binding;
    let selection = ResourcePoolSelection {
        pool_name: name.to_owned(),
        value_domain: ResourcePoolValueDomain::Integer,
        backend_name: original.backend_name.clone(),
        backend_kind: ResourcePoolBackendKind::Grpc,
        authority_id: original.authority_id.clone(),
        remote_pool: name.to_owned(),
    };
    let mut binding_txn = fixture.database.txn_begin().await?;
    binding::bind_or_verify(&mut binding_txn, &selection).await?;
    binding_txn.commit().await?;
    gate.commit().await?;
    let error = tokio::time::timeout(Duration::from_secs(10), &mut growth)
        .await?
        .expect_err("a concurrently changed binding requires a fresh growth request");
    assert!(
        matches!(&error, crate::ResourcePoolGrowthError::Registry(
            crate::ResourcePoolRegistryError::Binding(binding::BindingError::Conflict {
                name: conflicting_pool, ..
            })
        ) if conflicting_pool == name),
        "{error}"
    );
    drop(growth);
    let mut connection = fixture.database.acquire().await?;
    assert!(!db::resource_pool::pool_has_rows(&mut *connection, name).await?);
    drop(connection);
    let saved = binding::load(&fixture.database, name)
        .await?
        .expect("remote binding");
    assert_eq!(saved.backend_kind, ResourcePoolBackendKind::Grpc);
    assert!(
        definitions::latest(&fixture.database, saved.binding_id)
            .await?
            .is_none()
    );
    fixture.stop().await;
    Ok(())
}

/// An acknowledged zero-value definition still configures a remote allocator.
/// Its lack of capacity must not silently disable an optional caller's pool.
#[carbide_macros::sqlx_test]
async fn acknowledged_empty_pool_is_configured_without_available_values(
    database: PgPool,
) -> TestResult {
    let mut fixture = RemotePoolFixture::automatic(database, 1).await?;
    let empty = fixture
        .add_pool(
            "empty-membership",
            &ResourcePoolEligibility {
                domain: ResourcePoolValueDomain::Integer,
                entries: vec![v1::Eligibility {
                    assignment_mode: v1::AssignmentMode::Automatic as i32,
                    entries: Some(v1::eligibility::Entries::Range(v1::ValueRange {
                        start: Some(1_i64.into()),
                        end: Some(1_i64.into()),
                    })),
                }],
            },
        )
        .await?;
    let mut txn = fixture.database.txn_begin().await?;
    assert!(fixture.registry.is_configured(&mut txn, &empty).await?);
    assert!(!fixture.registry.has_values(&mut txn, &empty).await?);
    let absent = ResourcePool::<i32>::new("absent-native".to_owned(), ValueType::Integer);
    assert!(!fixture.registry.is_configured(&mut txn, &absent).await?);
    txn.rollback().await?;
    assert_eq!(fixture.provider.allocation_calls.load(Ordering::SeqCst), 0);
    fixture.stop().await;
    Ok(())
}
