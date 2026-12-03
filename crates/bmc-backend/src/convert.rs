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

use bmc_platform::{AuthError, PlatformError, ServiceRootIdentity, UnreachableCause};
use libredfish::RedfishError;
use libredfish::model::service_root::{RedfishVendor, ServiceRoot};

/// Classifies a libredfish failure as the drivers classify theirs, keeping
/// libredfish's message wherever the platform error can carry one. Callers
/// still making a libredfish call beside driver calls use it to handle one
/// error type.
pub fn platform_error(error: RedfishError) -> PlatformError {
    match error {
        RedfishError::NotSupported(_) => PlatformError::Unsupported,
        RedfishError::Lockdown => PlatformError::LockedDown,
        RedfishError::NoDpu => PlatformError::NoDpu,
        RedfishError::NoContent => PlatformError::NoContent,
        RedfishError::TooManyUsers => PlatformError::TooManyUsers,
        RedfishError::UserNotFound(identifier) => PlatformError::UserNotFound { identifier },
        RedfishError::MissingBootOption(description) => {
            PlatformError::MissingBootOption { description }
        }
        // A moving order or missing revision prevented the setter from
        // sending a PATCH. Both can be retried after another firmware read.
        RedfishError::BootOrderChanged | RedfishError::BootOrderRevisionUnavailable => {
            PlatformError::NotSent {
                source: Box::new(PlatformError::NotReady {
                    message: error.to_string(),
                }),
            }
        }
        RedfishError::BootOrderWriteDuringPost => PlatformError::NotReady {
            message: error.to_string(),
        },
        RedfishError::PasswordChangeRequired { account_uri } => {
            PlatformError::Auth(AuthError::PasswordChangeRequired { account_uri })
        }
        // Classified as the drivers classify responses, so callers branching
        // on `Auth` behave the same on either backend.
        RedfishError::HTTPErrorCode {
            status_code,
            response_body,
            ..
        } => PlatformError::from_http_response(status_code.as_u16(), &response_body),
        // libredfish reports a 409 response this way.
        RedfishError::UnnecessaryOperation => PlatformError::Bmc {
            status: 409,
            message_id: None,
            message: error.to_string(),
        },
        RedfishError::NetworkError { ref source, .. } | RedfishError::ReqwestError(ref source) => {
            PlatformError::Unreachable {
                cause: UnreachableCause::from_transport(source.is_connect(), source.is_timeout()),
                message: error.to_string(),
            }
        }
        RedfishError::JsonDeserializeError { .. }
        | RedfishError::JsonSerializeError { .. }
        | RedfishError::InvalidValue { .. }
        | RedfishError::GenericError { .. }
        | RedfishError::NoHeader
        | RedfishError::MissingVendor
        | RedfishError::FileError(_)
        | RedfishError::MissingKey { .. }
        | RedfishError::InvalidKeyType { .. }
        | RedfishError::TypeMismatch { .. } => PlatformError::InvalidResponse {
            message: error.to_string(),
        },
    }
}

/// The vendor libredfish resolves from a service root's `Vendor`, `Product`,
/// and `Oem` keys. Some BMCs, such as the Supermicro SYS-121H-TNR, leave
/// `Vendor` null and name themselves only in `Oem` (NVBug 6338388). `Err`
/// carries the vendor text libredfish observed when it recognizes none.
pub fn redfish_vendor(root: &ServiceRootIdentity) -> Result<RedfishVendor, Option<String>> {
    let root = ServiceRoot {
        vendor: root.vendor.clone(),
        product: root.product.clone(),
        // libredfish reads only the `Oem` keys.
        oem: (!root.oem_keys.is_empty()).then(|| {
            root.oem_keys
                .iter()
                .map(|key| (key.clone(), serde_json::Value::Null))
                .collect()
        }),
        ..Default::default()
    };
    match root.vendor() {
        Some(vendor) if vendor != RedfishVendor::Unknown => Ok(vendor),
        _ => Err(root.vendor_string()),
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    #[test]
    fn a_service_root_names_its_vendor_in_vendor_or_oem() {
        let root = |vendor: Option<&str>, oem_keys: &[&str]| ServiceRootIdentity {
            vendor: vendor.map(str::to_string),
            product: None,
            oem_keys: oem_keys.iter().map(ToString::to_string).collect(),
        };
        value_scenarios!(run = |root: ServiceRootIdentity| redfish_vendor(&root);
            "named in Vendor" {
                root(Some("Dell"), &[]) => Ok(RedfishVendor::Dell),
            }
            "named only in Oem" {
                root(None, &["Supermicro"]) => Ok(RedfishVendor::Supermicro),
            }
            "not recognized" {
                root(Some("Acme"), &[]) => Err(Some("Acme".to_string())),
                root(None, &[]) => Err(None),
            }
        );
    }

    #[test]
    fn libredfish_errors_keep_the_cases_callers_branch_on() {
        value_scenarios!(platform_error:
            "typed" {
                RedfishError::NotSupported("AC power cycle".to_string()) => PlatformError::Unsupported,
                RedfishError::Lockdown => PlatformError::LockedDown,
                RedfishError::NoDpu => PlatformError::NoDpu,
            }
            "classified like driver responses" {
                RedfishError::HTTPErrorCode {
                    url: "https://192.0.2.10/redfish/v1/Systems/1".to_string(),
                    status_code: http::StatusCode::UNAUTHORIZED,
                    response_body: String::new(),
                } => PlatformError::Auth(AuthError::InvalidCredentials),
                RedfishError::HTTPErrorCode {
                    url: "https://192.0.2.10/redfish/v1/Systems/1".to_string(),
                    status_code: http::StatusCode::FORBIDDEN,
                    response_body: String::new(),
                } => PlatformError::Auth(AuthError::InsufficientPrivilege),
                RedfishError::UnnecessaryOperation => PlatformError::Bmc {
                    status: 409,
                    message_id: None,
                    message: RedfishError::UnnecessaryOperation.to_string(),
                },
            }
            "message preserved" {
                RedfishError::GenericError { error: "BMC busy".to_string() } => PlatformError::InvalidResponse {
                    message: RedfishError::GenericError { error: "BMC busy".to_string() }.to_string(),
                },
            }
            "IPv6 writes not sent" {
                // Discovery churn requires another read, never a successful job outcome.
                RedfishError::BootOrderChanged => PlatformError::NotSent {
                    source: Box::new(PlatformError::NotReady { message: RedfishError::BootOrderChanged.to_string() }),
                },
                // Missing revision cannot authorize a conditional replacement.
                RedfishError::BootOrderRevisionUnavailable => PlatformError::NotSent {
                    source: Box::new(PlatformError::NotReady { message: RedfishError::BootOrderRevisionUnavailable.to_string() }),
                },
            }
            "IPv6 write refused" {
                // Unlike an unsent write, POST refusal reached firmware but did not complete.
                RedfishError::BootOrderWriteDuringPost => PlatformError::NotReady {
                    message: RedfishError::BootOrderWriteDuringPost.to_string(),
                },
            }
        );
    }
}
