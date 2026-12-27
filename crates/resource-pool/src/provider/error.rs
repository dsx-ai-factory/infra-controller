// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use model::resource_pool::ResourcePoolBackendKind;
use thiserror::Error;

use crate::grpc::GrpcResourcePoolConfigError;

/// `ResourcePoolProviderError` distinguishes failures before dispatch from responses
/// that leave the provider's work uncertain. `InvalidConfiguration`, `InvalidBackendKind`,
/// `Preparation`, `Credentials`, `Tls`, `Connect`, and `Busy` occur before this
/// invocation starts provider work. `Rpc`, `DeadlineExceeded`, and `InvalidResponse`
/// may follow dispatch; they do not prove that a mutating request failed.
///
/// Recovery decisions belong to the caller, using its saved operation identity
/// and the method's contract. An RPC status code alone, including `NotFound`,
/// does not establish whether an allocation committed or cleanup completed.
#[derive(Debug, Error)]
pub enum ResourcePoolProviderError {
    /// The endpoint or TLS settings violate a local configuration requirement.
    #[error("invalid resource pool provider configuration: {0}")]
    InvalidConfiguration(#[from] GrpcResourcePoolConfigError),
    /// This backend allocates in the entity transaction instead of using a provider.
    #[error("resource pool backend {0:?} does not use a provider")]
    InvalidBackendKind(ResourcePoolBackendKind),
    /// The credential and TLS preparation task failed before dispatch.
    #[error(transparent)]
    Preparation(PreparationError),
    /// A configured credential file could not be read or contains malformed credentials.
    #[error("failed to read or validate resource pool provider {file}")]
    Credentials {
        /// Credential role, excluding its path or contents.
        file: CredentialFile,
        /// The I/O or content-validation error for this credential.
        source: std::io::Error,
    },
    /// TLS configuration could not be applied to the provider endpoint.
    #[error("failed to configure resource pool provider TLS")]
    Tls(#[source] tonic::transport::Error),
    /// A connection to the provider could not be established.
    #[error("failed to connect to resource pool provider")]
    Connect(#[source] tonic::transport::Error),
    /// The connection or complete call exceeded its local deadline.
    #[error("resource pool provider call deadline exceeded")]
    DeadlineExceeded,
    /// This client already has the maximum number of admitted calls.
    #[error("resource pool provider client is busy")]
    Busy,
    /// The service or client returned a status with its code preserved.
    #[error(transparent)]
    Rpc(RpcError),
    /// A successful response exceeded the size limit, violated the protocol, or
    /// did not match the request.
    #[error("invalid resource pool provider response: {0}")]
    InvalidResponse(&'static str),
}

/// `CredentialFile` identifies a configured credential without its path or contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialFile {
    /// CA certificate bundle used to verify the provider's certificate.
    CaCertificate,
    /// Client certificate chain presented to the provider.
    ClientCertificate,
    /// Private key paired with the client certificate chain.
    ClientKey,
}

impl std::fmt::Display for CredentialFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::CaCertificate => "ca_cert_file",
            Self::ClientCertificate => "client_cert_file",
            Self::ClientKey => "client_key_file",
        })
    }
}

/// `PreparationError` retains a failed credential and TLS preparation task.
/// Formatting and error sources omit its panic payload, which may contain
/// credential paths or contents. Inspect [`Self::join_error`] explicitly when
/// those unredacted diagnostics are needed.
pub struct PreparationError {
    error: tokio::task::JoinError,
}

impl PreparationError {
    /// `join_error` returns the original task failure. Its panic payload is
    /// unredacted; callers must redact it before recording or exposing it.
    pub fn join_error(&self) -> &tokio::task::JoinError {
        &self.error
    }
}

impl From<tokio::task::JoinError> for PreparationError {
    fn from(error: tokio::task::JoinError) -> Self {
        Self { error }
    }
}

impl std::fmt::Display for PreparationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(if self.error.is_cancelled() {
            "resource pool provider preparation task was cancelled"
        } else {
            "resource pool provider preparation task panicked"
        })
    }
}

impl std::fmt::Debug for PreparationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PreparationError")
            .field("cancelled", &self.error.is_cancelled())
            .field("panicked", &self.error.is_panic())
            .finish()
    }
}

impl std::error::Error for PreparationError {}

/// `RpcError` retains a status from the service or client.
///
/// Codes are preserved without classifying whether an allocation committed.
/// Display, Debug, and error sources omit status messages, details, and metadata:
/// a service can put credentials or request contents into those fields.
pub struct RpcError {
    status: Box<tonic::Status>,
}

impl RpcError {
    /// `code` returns the unmodified gRPC status code. Interpret it using the
    /// called method's contract; local gRPC failures can use the same codes.
    pub fn code(&self) -> tonic::Code {
        self.status.code()
    }

    /// `status` permits explicit inspection of the original diagnostics.
    /// Messages, details, metadata, and source errors are untrusted and unredacted;
    /// callers must redact them before recording or exposing them.
    pub fn status(&self) -> &tonic::Status {
        &self.status
    }

    /// `into_status` returns the original status, including unredacted diagnostics.
    /// Callers must apply the same redaction required by [`Self::status`].
    pub fn into_status(self) -> tonic::Status {
        *self.status
    }
}

impl From<tonic::Status> for RpcError {
    fn from(status: tonic::Status) -> Self {
        Self {
            status: Box::new(status),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "resource pool RPC returned {:?}", self.code())
    }
}

impl std::fmt::Debug for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RpcError")
            .field("code", &self.code())
            .finish()
    }
}

impl std::error::Error for RpcError {}
