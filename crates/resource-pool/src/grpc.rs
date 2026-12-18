// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! gRPC connections for the resource pool provider API.
//!
//! [`GrpcResourcePoolBackend`] is a compatibility name for
//! [`ResourcePoolProvider`](crate::provider::ResourcePoolProvider).
//! Its [`new`](GrpcResourcePoolBackend::new) constructor configures gRPC transport.

mod config;
mod transport;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tls_tests;

pub use config::{GrpcResourcePoolConfigError, ResourcePoolTlsConfig, validate_endpoint};
#[cfg(test)]
pub(crate) use tests::server as test_server;
pub(crate) use transport::Transport;

pub use crate::provider::{
    CredentialFile, PreparationError, ResourcePoolProvider as GrpcResourcePoolBackend,
    ResourcePoolProviderError as GrpcResourcePoolError, RpcError,
};
