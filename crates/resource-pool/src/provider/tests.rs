// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use carbide_resource_pool_api::v1;
use model::resource_pool::ResourcePoolBackendKind;
use prost::Message;
use tokio::task::JoinSet;

use super::{ResourcePoolProvider, ResourcePoolProviderError};
use crate::grpc::test_server::{
    Fault, FaultProvider, Gate, bounded, definition, operation, pool, provider,
};

const MESSAGE_LIMIT: usize = 4 * 1024 * 1024;

/// Integrated allocations cannot be represented by a provider service.
#[test]
fn in_process_rejects_integrated_backend_kind() {
    assert!(matches!(
        ResourcePoolProvider::in_process(ResourcePoolBackendKind::Integrated, provider()),
        Err(ResourcePoolProviderError::InvalidBackendKind(
            ResourcePoolBackendKind::Integrated
        ))
    ));
}

/// Direct dispatch preserves service diagnostics behind the redacted error type.
#[tokio::test]
async fn in_process_preserves_service_status() {
    let provider = ResourcePoolProvider::in_process(
        ResourcePoolBackendKind::Grpc,
        FaultProvider::new(provider(), Fault::RecoverStatus(tonic::Code::Unavailable)),
    )
    .expect("construct direct provider");
    let error = provider
        .recover(v1::RecoverRequest {
            operation_identity: Some(v1::OperationIdentity {
                pool: Some(pool()),
                request_id: "unobserved-request".into(),
            }),
        })
        .await
        .expect_err("preserve provider status");
    assert!(matches!(&error, ResourcePoolProviderError::Rpc(status)
        if status.code() == tonic::Code::Unavailable
            && status.status().message() == "injected recovery status"));
    assert!(!error.to_string().contains("injected recovery status"));
    assert!(!format!("{error:?}").contains("injected recovery status"));
}

/// A service may commit an allocation even when Core cannot accept its reply.
#[tokio::test]
async fn in_process_allocation_rejects_a_mismatched_reply() {
    let service = FaultProvider::new(provider(), Fault::MismatchedOperation);
    let provider = ResourcePoolProvider::in_process(ResourcePoolBackendKind::Grpc, service.clone())
        .expect("construct direct provider");
    provider.define(definition()).await.expect("define pool");
    let operation = operation("in-process-mismatched");
    assert!(matches!(
        provider
            .allocate(v1::AllocateRequest {
                operation: Some(operation.clone()),
                requested_value: None,
            })
            .await,
        Err(ResourcePoolProviderError::InvalidResponse(
            "allocation operation does not match request"
        ))
    ));

    // Rejecting the reply cannot undo the provider's assignment. Recover it
    // using the caller's saved operation rather than submitting another one.
    let committed = service
        .committed
        .lock()
        .expect("committed assignment")
        .clone()
        .expect("provider committed before replying");
    assert_eq!(committed.operation.as_ref(), Some(&operation));
    let recovered = provider
        .recover(v1::RecoverRequest {
            operation_identity: Some(v1::OperationIdentity {
                pool: operation.pool,
                request_id: operation.request_id,
            }),
        })
        .await
        .expect("recover original assignment");
    assert_eq!(
        recovered.operation_status.expect("operation status").state,
        Some(v1::operation_status::State::Allocated(committed))
    );
    assert_eq!(service.allocation_calls.load(Ordering::SeqCst), 1);
}

/// A request one byte above the limit must not reach the direct service.
#[tokio::test]
async fn in_process_rejects_oversized_requests_before_dispatch() {
    let mut request = v1::DescribeRequest {
        pool_alias: "p".repeat(MESSAGE_LIMIT),
    };
    let overhead = request.encoded_len() - MESSAGE_LIMIT;
    request.pool_alias.truncate(MESSAGE_LIMIT + 1 - overhead);
    assert_eq!(request.encoded_len(), MESSAGE_LIMIT + 1);
    let service = FaultProvider::new(provider(), Fault::None);
    let provider = ResourcePoolProvider::in_process(ResourcePoolBackendKind::Grpc, service.clone())
        .expect("construct direct provider");
    assert!(matches!(
        bounded(provider.describe(request)).await,
        Err(ResourcePoolProviderError::Rpc(status)) if status.code() == tonic::Code::OutOfRange
    ));
    assert_eq!(service.describe_calls.load(Ordering::SeqCst), 0);
}

/// Direct replies enforce the same inclusive encoded size limit as requests.
#[tokio::test]
async fn in_process_response_size_accepts_four_mib_and_rejects_one_more_byte() {
    for size in [MESSAGE_LIMIT, MESSAGE_LIMIT + 1] {
        let mut response = v1::DescribeResponse {
            authority_id: "a".repeat(size),
            pool_id: pool().pool_id,
            value_domain: v1::ValueDomain::Integer as i32,
            supports_stats: true,
        };
        let overhead = response.encoded_len() - size;
        response.authority_id.truncate(size - overhead);
        assert_eq!(response.encoded_len(), size);
        let service = FaultProvider::new(provider(), Fault::Description(response));
        let provider =
            ResourcePoolProvider::in_process(ResourcePoolBackendKind::Grpc, service.clone())
                .expect("construct direct provider");
        let result = bounded(provider.describe(v1::DescribeRequest {
            pool_alias: pool().pool_id,
        }))
        .await;
        if size == MESSAGE_LIMIT {
            assert_eq!(result.expect("accept exactly four MiB").encoded_len(), size);
        } else {
            assert!(matches!(
                result,
                Err(ResourcePoolProviderError::InvalidResponse(
                    "encoded response exceeds 4 MiB"
                ))
            ));
        }
        assert_eq!(service.describe_calls.load(Ordering::SeqCst), 1);
    }
}

/// A response size failure leaves the committed operation available for cleanup.
#[tokio::test]
async fn in_process_oversized_assignment_can_be_cancelled_with_its_original_identity() {
    let service = FaultProvider::new(provider(), Fault::None);
    let provider = ResourcePoolProvider::in_process(ResourcePoolBackendKind::Grpc, service.clone())
        .expect("construct direct provider");
    provider.define(definition()).await.expect("define pool");
    let mut operation = operation("in-process-large-assignment");
    operation.owner.as_mut().expect("allocation owner").owner_id = "o".repeat(MESSAGE_LIMIT);
    let mut request = v1::AllocateRequest {
        operation: Some(operation),
        requested_value: None,
    };
    let overhead = request.encoded_len() - MESSAGE_LIMIT;
    let operation = request.operation.as_mut().expect("allocation operation");
    operation
        .owner
        .as_mut()
        .expect("allocation owner")
        .owner_id
        .truncate(MESSAGE_LIMIT - overhead);
    let identity = v1::OperationIdentity {
        pool: operation.pool.clone(),
        request_id: operation.request_id.clone(),
    };
    assert_eq!(request.encoded_len(), MESSAGE_LIMIT);

    // The allocation adds its handle, value, and routing policy to the echoed
    // operation, so a valid boundary request can produce an oversized reply.
    assert!(matches!(
        bounded(provider.allocate(request.clone())).await,
        Err(ResourcePoolProviderError::InvalidResponse(
            "encoded response exceeds 4 MiB"
        ))
    ));
    let committed = service
        .committed
        .lock()
        .expect("committed assignment")
        .clone()
        .expect("provider committed before response size validation");
    assert!(
        committed.operation.as_ref() == request.operation.as_ref(),
        "provider must receive the complete submitted operation"
    );
    let response = v1::AllocateResponse {
        allocation: Some(committed),
    };
    assert!(response.encoded_len() > MESSAGE_LIMIT);
    assert!(matches!(
        bounded(provider.recover(v1::RecoverRequest {
            operation_identity: Some(identity.clone()),
        }))
        .await,
        Err(ResourcePoolProviderError::InvalidResponse(
            "encoded response exceeds 4 MiB"
        ))
    ));

    let cancelled = bounded(provider.cancel(v1::CancelRequest {
        operation_identity: Some(identity),
    }))
    .await
    .expect("cancel oversized assignment");
    assert_eq!(
        cancelled
            .operation_status
            .expect("cancellation status")
            .state,
        Some(v1::operation_status::State::Cancelled(v1::Empty {}))
    );
    let stats = bounded(provider.stats(v1::StatsRequest {
        pool: Some(pool()),
        eligibility_revision: definition().eligibility_revision,
    }))
    .await
    .expect("inspect capacity after cancellation")
    .stats
    .expect("pool statistics");
    assert_eq!(stats.used, 0);
    assert_eq!(service.allocation_calls.load(Ordering::SeqCst), 1);
}

/// Clones share admission. Timeout and caller cancellation drop stalled
/// handlers and free their slots.
#[tokio::test(start_paused = true)]
async fn in_process_clones_bound_calls_and_release_capacity_when_waiting_stops() {
    enum Stop {
        Deadline,
        Cancellation,
    }

    let gate = Arc::new(Gate::default());
    let service = FaultProvider::new(provider(), Fault::StallDescription(gate.clone()));
    let provider = ResourcePoolProvider::in_process(ResourcePoolBackendKind::Grpc, service.clone())
        .expect("construct direct provider");
    provider.define(definition()).await.expect("define pool");
    let stats_request = v1::StatsRequest {
        pool: Some(pool()),
        eligibility_revision: definition().eligibility_revision,
    };
    let mut expected_calls = 0;
    // Refill the whole client after each way of stopping the stalled calls.
    let stops = [Stop::Cancellation, Stop::Deadline, Stop::Cancellation];
    for (expected_stats, stop) in stops.into_iter().enumerate() {
        let started = tokio::time::Instant::now();
        let mut tasks = JoinSet::new();
        for _ in 0..32 {
            let clone = provider.clone();
            tasks.spawn(async move {
                clone
                    .describe(v1::DescribeRequest {
                        pool_alias: pool().pool_id,
                    })
                    .await
            });
            tokio::select! {
                () = bounded(gate.entered.notified()) => {},
                result = tasks.join_next() => {
                    panic!("provider call ended before entering the gate: {result:?}");
                }
            }
            expected_calls += 1;
        }

        assert!(matches!(
            provider.clone().stats(stats_request.clone()).await,
            Err(ResourcePoolProviderError::Busy)
        ));
        assert_eq!(gate.calls.load(Ordering::SeqCst), expected_calls);
        assert_eq!(service.stats_calls.load(Ordering::SeqCst), expected_stats);
        assert_eq!(service.describe_timeout(), Duration::from_secs(10));

        match stop {
            Stop::Deadline => {
                tokio::time::advance(Duration::from_millis(9_999)).await;
                tokio::task::yield_now().await;
                assert!(
                    tasks.try_join_next().is_none(),
                    "call expired before ten seconds"
                );
                tokio::time::advance(Duration::from_millis(1)).await;
            }
            Stop::Cancellation => tasks.abort_all(),
        }
        while let Some(result) = bounded(tasks.join_next()).await {
            match stop {
                Stop::Deadline => assert!(matches!(
                    result.expect("join timed-out call"),
                    Err(ResourcePoolProviderError::DeadlineExceeded)
                )),
                Stop::Cancellation => assert!(result.expect_err("cancelled call").is_cancelled()),
            }
        }
        if matches!(stop, Stop::Deadline) {
            assert_eq!(started.elapsed(), Duration::from_secs(10));
        }
        assert_eq!(gate.waits_dropped.load(Ordering::SeqCst), expected_calls);

        bounded(provider.stats(stats_request.clone()))
            .await
            .expect("another operation can use released admission");
        assert_eq!(
            service.stats_calls.load(Ordering::SeqCst),
            expected_stats + 1
        );
    }
}
