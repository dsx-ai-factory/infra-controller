// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Provider calls and response validation shared by gRPC and in-process services.

mod error;
mod response;
#[cfg(test)]
mod tests;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use carbide_resource_pool_api::v1;
use carbide_resource_pool_api::v1::resource_pool_server::ResourcePool;
pub use error::{CredentialFile, PreparationError, ResourcePoolProviderError, RpcError};
use model::resource_pool::ResourcePoolBackendKind;
use prost::Message;
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};
use tonic::{Request, Response, Status};
use url::Url;

use crate::grpc::{ResourcePoolTlsConfig, Transport};

// Leave time inside the REST activity's 40-second budget for Core to save the result.
// Expiry stops waiting; it does not expire the provider reservation.
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(10);
// Clones share admission; excess calls fail immediately instead of queuing.
pub(crate) const MAX_IN_FLIGHT: usize = 32;
// Share the gRPC codec's cap with direct service calls and saved definitions.
pub(crate) const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// `ResourcePoolProvider` executes one provider call per method invocation.
/// Clones share transport state and call admission.
///
/// Requests must use the caller's saved identities and immutable inputs. This
/// client neither generates identities nor retries requests. Dropping a call
/// stops local waiting; it cannot undo work already received by the provider.
/// The caller must reconcile uncertain requests using its saved operation
/// identity. For an unattached attempt, a malformed recovery response requires
/// `Cancel` with that original identity and a valid terminal reply before cleanup
/// is confirmed. If release has already been requested, preserve that intent and
/// retry recovery; an invalid reply cannot confirm release.
///
/// Successful responses are checked for required fields, valid wire values,
/// and agreement with the request. Before accepting an `Allocate` or
/// `AllocateExact` assignment, the client checks that a later recovery reply can
/// return it within the 4 MiB limit. `Lookup` keeps existing assignments
/// inspectable when its own reply fits and matches the requested identity.
/// The caller must check the saved value domain, eligibility revision's
/// declarations, consumer type, and routing admission policy. Those inputs are
/// absent from the wire allocation request.
/// No provider assignments or eligibility definitions are cached here.
#[derive(Clone)]
pub struct ResourcePoolProvider {
    transport: ProviderTransport,
}

#[derive(Clone)]
enum ProviderTransport {
    Grpc(Transport),
    InProcess {
        kind: ResourcePoolBackendKind,
        service: Arc<dyn ResourcePool>,
        in_flight: Arc<Semaphore>,
    },
}

// Both transports expose the generated service methods. Keep only dispatch
// here so each public operation validates its response once, after either call.
macro_rules! dispatch {
    ($provider:expr, $method:ident, $request:expr) => {
        match &$provider.transport {
            ProviderTransport::Grpc(transport) => {
                transport
                    .call(
                        stringify!($method),
                        $request,
                        |mut client, request| async move { client.$method(request).await },
                    )
                    .await
            }
            ProviderTransport::InProcess {
                service, in_flight, ..
            } => {
                in_process_call(stringify!($method), in_flight, $request, |request| {
                    service.$method(request)
                })
                .await
            }
        }
    };
}

impl ResourcePoolProvider {
    /// `new` checks local endpoint and TLS settings without connecting or reading
    /// credentials. Calls read configured credential files before channel reuse.
    /// Each call has a ten-second total deadline, including waiting for the
    /// credential refresh lock, reading credentials, connecting, and receiving
    /// the response body and trailers. Each connection attempt also has a
    /// five-second deadline covering DNS, TCP, and TLS. At most 32 calls run
    /// concurrently per shared client; additional calls return
    /// [`ResourcePoolProviderError::Busy`] without queuing.
    ///
    /// At most one credential/TLS preparation job is outstanding per shared client.
    /// Already-started filesystem calls can outlive cancellation or the deadline;
    /// the job retains the refresh lock until it finishes, so later calls wait
    /// within their own budgets without starting more preparation jobs. Runtime
    /// shutdown can still wait for a blocked filesystem call.
    /// With request/response streams open, HTTP/2 keepalive uses a ten-second
    /// interval and a five-second acknowledgement timeout. Idle connections do
    /// not send keepalive pings.
    ///
    /// Encoded requests and decoded responses are limited to 4 MiB each. HTTPS
    /// verifies TLS; HTTP is allowed without TLS settings.
    pub fn new(
        endpoint: Url,
        tls: Option<ResourcePoolTlsConfig>,
    ) -> Result<Self, ResourcePoolProviderError> {
        Ok(Self {
            transport: ProviderTransport::Grpc(Transport::new(endpoint, tls)?),
        })
    }

    /// `in_process` calls a trusted application service directly, with response
    /// validation shared with gRPC. `kind` identifies the backend for saved
    /// binding checks, independently of the service implementation. Kinds that
    /// do not use a provider, including [`ResourcePoolBackendKind::Integrated`],
    /// return [`ResourcePoolProviderError::InvalidBackendKind`].
    ///
    /// Clones share 32 admission slots. Excess calls return
    /// [`ResourcePoolProviderError::Busy`] without queuing. Each call has one
    /// ten-second deadline for local waiting and supplies its remaining budget
    /// as `grpc-timeout` request metadata. Cancellation or expiry drops the
    /// service future and releases its slot. Neither proves rollback; callers
    /// must recover the original operation. Services must yield cooperatively
    /// and avoid blocking the caller's task; blocking code can overrun the deadline.
    ///
    /// Protobuf encoded lengths are limited to 4 MiB. Oversized requests fail
    /// before dispatch with [`ResourcePoolProviderError::Rpc`] carrying
    /// [`tonic::Code::OutOfRange`]. Oversized replies return
    /// [`ResourcePoolProviderError::InvalidResponse`] and may require cleanup
    /// of an operation the service already committed.
    ///
    /// Direct invocation bypasses serialization, network/TLS, generated gRPC
    /// server dispatch, and server middleware or interceptors. It supplies no
    /// peer identity or server-injected request extensions. The service runs as
    /// trusted application code, and its panics propagate through the caller's task.
    pub fn in_process(
        kind: ResourcePoolBackendKind,
        service: impl ResourcePool + 'static,
    ) -> Result<Self, ResourcePoolProviderError> {
        if !kind.uses_provider() {
            return Err(ResourcePoolProviderError::InvalidBackendKind(kind));
        }
        Ok(Self {
            transport: ProviderTransport::InProcess {
                kind,
                service: Arc::new(service),
                in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            },
        })
    }

    /// `kind` returns the logical backend identity used to check saved bindings.
    /// gRPC connections identify as [`ResourcePoolBackendKind::Grpc`]; direct
    /// services retain the identity supplied to [`Self::in_process`].
    pub fn kind(&self) -> ResourcePoolBackendKind {
        match &self.transport {
            ProviderTransport::Grpc(_) => ResourcePoolBackendKind::Grpc,
            ProviderTransport::InProcess { kind, .. } => *kind,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_timeouts(self, connect: Duration, call: Duration) -> Self {
        let ProviderTransport::Grpc(transport) = self.transport else {
            panic!("gRPC timeout override requires a gRPC transport");
        };
        Self {
            transport: ProviderTransport::Grpc(transport.with_timeouts(connect, call)),
        }
    }

    /// `describe` resolves an alias to nonempty provider and pool identities and a
    /// recognized value domain. Callers compare these with any saved binding.
    pub async fn describe(
        &self,
        request: v1::DescribeRequest,
    ) -> Result<v1::DescribeResponse, ResourcePoolProviderError> {
        let response = dispatch!(self, describe, request)?;
        response::describe(&response)?;
        Ok(response)
    }

    /// `define` acknowledges an immutable eligibility revision. It does not
    /// create inventory or establish that eligible values are available.
    pub async fn define(
        &self,
        request: v1::DefineRequest,
    ) -> Result<v1::DefineResponse, ResourcePoolProviderError> {
        dispatch!(self, define, request)
    }

    /// `allocate` returns a ready assignment matching the complete operation.
    /// Omitted `requested_value` selects automatic mode; a present value requires
    /// that exact value in manual mode. Requests are sent unchanged so the
    /// provider can check saved inputs before validating a replayed body.
    pub async fn allocate(
        &self,
        request: v1::AllocateRequest,
    ) -> Result<v1::AllocateResponse, ResourcePoolProviderError> {
        let expected = request.clone();
        let response = dispatch!(self, allocate, request)?;
        response::allocate(&expected, &response)?;
        Ok(response)
    }

    /// `allocate_exact` requires the returned value and operation to match the
    /// request. Either valid assignment mode is accepted; callers check the mode
    /// against the saved eligibility definition.
    pub async fn allocate_exact(
        &self,
        request: v1::AllocateExactRequest,
    ) -> Result<v1::AllocateExactResponse, ResourcePoolProviderError> {
        let expected = request.clone();
        let response = dispatch!(self, allocate_exact, request)?;
        response::allocate_exact(&expected, &response)?;
        Ok(response)
    }

    /// `recover` returns the state of the original operation without allocating.
    /// `Unknown` permits a delayed allocation to arrive. Only `Cancelled` and
    /// `Released` establish terminal cleanup; an allocated response is also checked
    /// against the queried pool and request identity.
    pub async fn recover(
        &self,
        request: v1::RecoverRequest,
    ) -> Result<v1::RecoverResponse, ResourcePoolProviderError> {
        let expected = request.clone();
        let response = dispatch!(self, recover, request)?;
        response::recover(&expected, &response)?;
        Ok(response)
    }

    /// `cancel` stops the original operation, including one not yet observed by
    /// the provider. A successful response must be `Pending`, `Cancelled`, or
    /// `Released`. `Pending` requires polling `recover` with the same identity.
    pub async fn cancel(
        &self,
        request: v1::CancelRequest,
    ) -> Result<v1::CancelResponse, ResourcePoolProviderError> {
        let expected = request.clone();
        let response = dispatch!(self, cancel, request)?;
        response::cancel(&expected, &response)?;
        Ok(response)
    }

    /// `lookup` returns a valid active assignment for the requested pool and
    /// allocation handle. Callers compare its other fields with saved assignment
    /// data before attaching it to an entity.
    pub async fn lookup(
        &self,
        request: v1::LookupRequest,
    ) -> Result<v1::LookupResponse, ResourcePoolProviderError> {
        let expected = request.clone();
        let response = dispatch!(self, lookup, request)?;
        response::lookup(&expected, &response)?;
        Ok(response)
    }

    /// `release` frees the identified allocation when its complete owner matches.
    /// `applied = false` is preserved and does not establish cleanup; use `recover`
    /// on the original operation when terminal confirmation is required.
    pub async fn release(
        &self,
        request: v1::ReleaseRequest,
    ) -> Result<v1::ReleaseResponse, ResourcePoolProviderError> {
        dispatch!(self, release, request)
    }

    /// `stats` returns a present observation with checked automatic/manual totals.
    /// Unsupported or unavailable statistics remain RPC errors, never zeros.
    pub async fn stats(
        &self,
        request: v1::StatsRequest,
    ) -> Result<v1::StatsResponse, ResourcePoolProviderError> {
        let response = dispatch!(self, stats, request)?;
        response::stats(&response)?;
        Ok(response)
    }
}

#[tracing::instrument(skip_all, fields(resource_pool_operation = operation))]
async fn in_process_call<T, R, F>(
    operation: &'static str,
    in_flight: &Semaphore,
    request: T,
    call: impl FnOnce(Request<T>) -> F,
) -> Result<R, ResourcePoolProviderError>
where
    T: Message,
    R: Message,
    F: Future<Output = Result<Response<R>, Status>>,
{
    let deadline = Instant::now() + CALL_TIMEOUT;
    let _permit = in_flight
        .try_acquire()
        .map_err(|_| ResourcePoolProviderError::Busy)?;
    timeout_at(deadline, async {
        if request.encoded_len() > MAX_MESSAGE_BYTES {
            return Err(ResourcePoolProviderError::Rpc(
                Status::out_of_range("encoded request exceeds 4 MiB").into(),
            ));
        }
        let mut request = Request::new(request);
        request.set_timeout(deadline.saturating_duration_since(Instant::now()));
        let response = call(request)
            .await
            .map_err(|status| ResourcePoolProviderError::Rpc(status.into()))?
            .into_inner();
        if response.encoded_len() > MAX_MESSAGE_BYTES {
            return Err(ResourcePoolProviderError::InvalidResponse(
                "encoded response exceeds 4 MiB",
            ));
        }
        Ok(response)
    })
    .await
    .map_err(|_| ResourcePoolProviderError::DeadlineExceeded)?
}
