/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use nv_redfish::{Bmc, Error as RedfishError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ClassifyBmcError;

/// A typed authentication or authorization failure.
#[derive(Clone, Debug, Eq, Error, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthError {
    #[error("BMC credentials are unavailable")]
    CredentialsUnavailable,
    #[error("BMC rejected the credentials")]
    InvalidCredentials,
    /// The account must change its password before any other request;
    /// `account_uri` is the account the BMC names for that change.
    #[error("BMC requires a password change")]
    PasswordChangeRequired { account_uri: Option<String> },
    #[error("BMC account lacks the required privilege")]
    InsufficientPrivilege,
}

/// A normalized failure returned by capability and transport implementations.
#[derive(Clone, Debug, Eq, Error, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "details", rename_all = "snake_case")]
pub enum PlatformError {
    #[error("operation is unsupported")]
    Unsupported,
    /// Preparation failed before any mutation in this operation was dispatched.
    /// A composed operation must not return this after an earlier mutation began.
    #[error("BMC operation was not sent: {source}")]
    NotSent { source: Box<PlatformError> },
    /// `message` is the transport's own account of the failure.
    #[error("BMC is unreachable: {cause}: {message}")]
    Unreachable {
        cause: UnreachableCause,
        message: String,
    },
    #[error("BMC operation is blocked by lockdown")]
    LockedDown,
    #[error("BMC user not found: {identifier}")]
    UserNotFound { identifier: String },
    #[error("BMC has no free user slots")]
    TooManyUsers,
    #[error("boot option not found: {description}")]
    MissingBootOption { description: String },
    #[error("DPU is not present")]
    NoDpu,
    #[error("BMC returned no content")]
    NoContent,
    #[error("BMC authentication failed: {0}")]
    Auth(AuthError),
    #[error(
        "BMC request failed with HTTP status {status}{}: {message}",
        message_id_suffix(.message_id)
    )]
    Bmc {
        status: u16,
        message_id: Option<String>,
        message: String,
    },
    #[error("BMC returned an invalid response: {message}")]
    InvalidResponse { message: String },
    /// The operation waits for an operator; `code` names the manual step.
    #[error("operation requires manual intervention: {code}")]
    ManualInterventionRequired { code: String },
    /// The hardware did not reach the state the operation waited for.
    #[error("BMC did not reach the expected state in time: {message}")]
    Timeout { message: String },
    /// The BMC cannot yet answer for something its platform supports, such
    /// as BIOS settings the host has not reported since the BMC restarted;
    /// asking again later can succeed.
    #[error("BMC is not ready: {message}")]
    NotReady { message: String },
}

/// How a request failed to reach the BMC.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnreachableCause {
    /// No connection could be made: refused, unresolvable, or failing TLS.
    #[error("no connection could be made")]
    ConnectFailed,
    /// The connection or the response timed out.
    #[error("the request timed out")]
    TimedOut,
    /// The transport failed after connecting.
    #[error("the transport failed")]
    Other,
}

impl UnreachableCause {
    /// The cause an HTTP client reports for a failed request; a connection
    /// that could not be made counts as that even when it also timed out.
    /// Takes the client's own predicates because libredfish and nv-redfish
    /// build on different `reqwest` versions.
    pub const fn from_transport(is_connect: bool, is_timeout: bool) -> Self {
        if is_connect {
            Self::ConnectFailed
        } else if is_timeout {
            Self::TimedOut
        } else {
            Self::Other
        }
    }
}

/// ` (<MessageId>)` when the BMC named one.
fn message_id_suffix(message_id: &Option<String>) -> String {
    message_id
        .as_deref()
        .map(|id| format!(" ({id})"))
        .unwrap_or_default()
}

impl PlatformError {
    /// Maps an `nv-redfish` wrapper failure into the platform vocabulary.
    pub fn from_redfish<B>(error: RedfishError<B>) -> Self
    where
        B: Bmc,
        B::Error: ClassifyBmcError,
    {
        Self::from_redfish_with(error, ClassifyBmcError::classify)
    }

    /// [`Self::from_redfish`] with an explicit transport classifier, for
    /// contexts that captured the classifier instead of carrying the bound.
    pub fn from_redfish_with<B: Bmc>(
        error: RedfishError<B>,
        classify: fn(B::Error) -> Self,
    ) -> Self {
        match error {
            RedfishError::Bmc(error) => classify(error),
            RedfishError::AccountSlotNotAvailable => Self::TooManyUsers,
            RedfishError::ActionNotAvailable => Self::Unsupported,
            other => Self::InvalidResponse {
                message: other.to_string(),
            },
        }
    }
    /// Transforms every text-bearing field in this error with `f` (recursing
    /// into [`Self::NotSent`]), so callers can apply secret redaction without
    /// duplicating the exhaustive match over error variants.
    pub fn map_messages(self, f: &mut impl FnMut(&str) -> String) -> Self {
        match self {
            Self::Bmc {
                status,
                message_id,
                message,
            } => Self::Bmc {
                status,
                message_id: message_id.map(|id| f(&id)),
                message: f(&message),
            },
            Self::InvalidResponse { message } => Self::InvalidResponse {
                message: f(&message),
            },
            Self::UserNotFound { identifier } => Self::UserNotFound {
                identifier: f(&identifier),
            },
            Self::MissingBootOption { description } => Self::MissingBootOption {
                description: f(&description),
            },
            Self::ManualInterventionRequired { code } => {
                Self::ManualInterventionRequired { code: f(&code) }
            }
            Self::Timeout { message } => Self::Timeout {
                message: f(&message),
            },
            Self::NotReady { message } => Self::NotReady {
                message: f(&message),
            },
            Self::NotSent { source } => Self::NotSent {
                source: Box::new(source.map_messages(f)),
            },
            Self::Unreachable { cause, message } => Self::Unreachable {
                cause,
                message: f(&message),
            },
            Self::Unsupported
            | Self::LockedDown
            | Self::TooManyUsers
            | Self::NoDpu
            | Self::NoContent
            | Self::Auth(_) => self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_errors_round_trip_without_losing_typed_data() {
        let errors = [
            PlatformError::Unsupported,
            PlatformError::Unreachable {
                cause: UnreachableCause::TimedOut,
                message: "operation timed out".to_string(),
            },
            PlatformError::NotSent {
                source: Box::new(PlatformError::Unreachable {
                    cause: UnreachableCause::ConnectFailed,
                    message: "connection refused".to_string(),
                }),
            },
            PlatformError::LockedDown,
            PlatformError::UserNotFound {
                identifier: "operator".to_string(),
            },
            PlatformError::TooManyUsers,
            PlatformError::MissingBootOption {
                description: "PXE IPv4".to_string(),
            },
            PlatformError::NoDpu,
            PlatformError::NoContent,
            PlatformError::Auth(AuthError::PasswordChangeRequired {
                account_uri: Some("/redfish/v1/AccountService/Accounts/2".to_string()),
            }),
            PlatformError::Bmc {
                status: 409,
                message_id: Some("Base.1.0.ResourceInUse".to_string()),
                message: "resource is busy".to_string(),
            },
            PlatformError::InvalidResponse {
                message: "missing task location".to_string(),
            },
            PlatformError::ManualInterventionRequired {
                code: "dpu-host-privilege-restricted".to_string(),
            },
            PlatformError::Timeout {
                message: "host did not power off".to_string(),
            },
            PlatformError::NotReady {
                message: "the BIOS has not reported its attributes".to_string(),
            },
        ];

        for error in errors {
            let encoded = serde_json::to_value(&error).expect("error serializes");
            assert!(
                encoded
                    .get("type")
                    .and_then(|value| value.as_str())
                    .is_some()
            );
            assert_eq!(
                serde_json::from_value::<PlatformError>(encoded).expect("error deserializes"),
                error
            );
        }
    }

    /// The MessageId names which Redfish rule the BMC applied, so it is part
    /// of the message whenever the BMC sends one.
    #[test]
    fn bmc_errors_name_the_message_id_when_given() {
        let cases = [
            (
                Some("Base.1.0.ResourceInUse"),
                "BMC request failed with HTTP status 409 (Base.1.0.ResourceInUse): busy",
            ),
            (None, "BMC request failed with HTTP status 409: busy"),
        ];
        for (message_id, expected) in cases {
            let error = PlatformError::Bmc {
                status: 409,
                message_id: message_id.map(ToString::to_string),
                message: "busy".to_string(),
            };
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn map_messages_transforms_every_message_bearing_variant() {
        let cases = [
            (
                PlatformError::Bmc {
                    status: 400,
                    message_id: Some("Base.1.0.alpha".to_string()),
                    message: "alpha".to_string(),
                },
                PlatformError::Bmc {
                    status: 400,
                    message_id: Some("Base.1.0.REDACTED".to_string()),
                    message: "REDACTED".to_string(),
                },
            ),
            (
                PlatformError::InvalidResponse {
                    message: "alpha".to_string(),
                },
                PlatformError::InvalidResponse {
                    message: "REDACTED".to_string(),
                },
            ),
            (
                PlatformError::Timeout {
                    message: "alpha".to_string(),
                },
                PlatformError::Timeout {
                    message: "REDACTED".to_string(),
                },
            ),
            (
                PlatformError::NotSent {
                    source: Box::new(PlatformError::NotReady {
                        message: "alpha".to_string(),
                    }),
                },
                PlatformError::NotSent {
                    source: Box::new(PlatformError::NotReady {
                        message: "REDACTED".to_string(),
                    }),
                },
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                input.map_messages(&mut |text| text.replace("alpha", "REDACTED")),
                expected
            );
        }
    }

    #[test]
    fn a_failed_connection_is_the_cause_even_when_it_also_timed_out() {
        let cases = [
            (
                "could not connect",
                (true, false),
                UnreachableCause::ConnectFailed,
            ),
            (
                "connect timed out",
                (true, true),
                UnreachableCause::ConnectFailed,
            ),
            (
                "timed out after connecting",
                (false, true),
                UnreachableCause::TimedOut,
            ),
            (
                "failed after connecting",
                (false, false),
                UnreachableCause::Other,
            ),
        ];
        for (scenario, (is_connect, is_timeout), expected) in cases {
            assert_eq!(
                UnreachableCause::from_transport(is_connect, is_timeout),
                expected,
                "{scenario}"
            );
        }
    }
}
