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

/// Conversions for the operator-authored attestation profiles.
pub mod profile {
    use config_version::ConfigVersion;
    use model::attestation::profile::{
        AttestationPolicyDocument, AttestationProfile, AttesterSelection, AttesterSelectionMode,
        ComponentIdMatch, DeleteAttestationProfile, NewAttestationProfile,
        UpdateAttestationProfile, validate_hardware_class,
    };

    use crate as rpc;
    use crate::errors::RpcDataConversionError;

    fn parse_if_version_match(
        value: Option<String>,
    ) -> Result<Option<ConfigVersion>, RpcDataConversionError> {
        value
            .map(|version| {
                version
                    .parse()
                    .map_err(|_| RpcDataConversionError::InvalidConfigVersion(version))
            })
            .transpose()
    }

    fn parse_hardware_class(value: String) -> Result<String, RpcDataConversionError> {
        validate_hardware_class(&value)
            .map_err(|error| RpcDataConversionError::InvalidArgument(error.to_string()))?;
        Ok(value)
    }

    /// Builds the stored policy from a request's selection, refusing anything
    /// the selection rules do not allow.
    fn parse_policy_document(
        selection: Option<rpc::forge::AttesterSelection>,
    ) -> Result<AttestationPolicyDocument, RpcDataConversionError> {
        let selection: AttesterSelection = selection
            .ok_or(RpcDataConversionError::MissingArgument("selection"))?
            .try_into()?;
        let policy_document = AttestationPolicyDocument::new(selection);
        policy_document.validate().map_err(|error| {
            RpcDataConversionError::InvalidArgument(format!(
                "attestation profile selection is not valid: {error}"
            ))
        })?;
        Ok(policy_document)
    }

    impl TryFrom<rpc::forge::ComponentIdMatch> for ComponentIdMatch {
        type Error = RpcDataConversionError;

        fn try_from(value: rpc::forge::ComponentIdMatch) -> Result<Self, Self::Error> {
            match value.pattern {
                Some(rpc::forge::component_id_match::Pattern::Exact(id)) => Ok(Self::Exact(id)),
                Some(rpc::forge::component_id_match::Pattern::Prefix(prefix)) => {
                    Ok(Self::Prefix(prefix))
                }
                None => Err(RpcDataConversionError::MissingArgument("pattern")),
            }
        }
    }

    impl From<ComponentIdMatch> for rpc::forge::ComponentIdMatch {
        fn from(value: ComponentIdMatch) -> Self {
            let pattern = match value {
                ComponentIdMatch::Exact(id) => rpc::forge::component_id_match::Pattern::Exact(id),
                ComponentIdMatch::Prefix(prefix) => {
                    rpc::forge::component_id_match::Pattern::Prefix(prefix)
                }
            };
            Self {
                pattern: Some(pattern),
            }
        }
    }

    impl From<AttesterSelectionMode> for rpc::forge::AttesterSelectionMode {
        fn from(value: AttesterSelectionMode) -> Self {
            match value {
                AttesterSelectionMode::None => Self::None,
                AttesterSelectionMode::All => Self::All,
                AttesterSelectionMode::Allowlist => Self::Allowlist,
                AttesterSelectionMode::Denylist => Self::Denylist,
            }
        }
    }

    impl TryFrom<rpc::forge::AttesterSelectionMode> for AttesterSelectionMode {
        type Error = RpcDataConversionError;

        fn try_from(value: rpc::forge::AttesterSelectionMode) -> Result<Self, Self::Error> {
            Ok(match value {
                rpc::forge::AttesterSelectionMode::None => Self::None,
                rpc::forge::AttesterSelectionMode::All => Self::All,
                rpc::forge::AttesterSelectionMode::Allowlist => Self::Allowlist,
                rpc::forge::AttesterSelectionMode::Denylist => Self::Denylist,
                // The sentinel an omitted mode decodes to.
                rpc::forge::AttesterSelectionMode::Unspecified => {
                    return Err(RpcDataConversionError::MissingArgument("mode"));
                }
            })
        }
    }

    impl TryFrom<rpc::forge::AttesterSelection> for AttesterSelection {
        type Error = RpcDataConversionError;

        fn try_from(value: rpc::forge::AttesterSelection) -> Result<Self, Self::Error> {
            let mode = value.mode;
            let mode = rpc::forge::AttesterSelectionMode::try_from(mode)
                .map_err(|_| RpcDataConversionError::InvalidArgument(format!("mode {mode}")))?;

            Ok(Self {
                mode: mode.try_into()?,
                component_ids: value
                    .component_ids
                    .into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            })
        }
    }

    impl From<AttesterSelection> for rpc::forge::AttesterSelection {
        fn from(value: AttesterSelection) -> Self {
            Self {
                mode: rpc::forge::AttesterSelectionMode::from(value.mode).into(),
                component_ids: value.component_ids.into_iter().map(Into::into).collect(),
            }
        }
    }

    impl From<AttestationProfile> for rpc::forge::AttestationProfile {
        fn from(value: AttestationProfile) -> Self {
            Self {
                hardware_class: value.hardware_class,
                version: value.version.to_string(),
                selection: Some(value.policy_document.selection.into()),
                updated_at: Some(value.updated_at.into()),
                updated_by: value.updated_by,
            }
        }
    }

    impl TryFrom<rpc::forge::CreateAttestationProfileRequest> for NewAttestationProfile {
        type Error = RpcDataConversionError;

        fn try_from(
            value: rpc::forge::CreateAttestationProfileRequest,
        ) -> Result<Self, Self::Error> {
            Ok(Self {
                hardware_class: parse_hardware_class(value.hardware_class)?,
                policy_document: parse_policy_document(value.selection)?,
            })
        }
    }

    impl TryFrom<rpc::forge::UpdateAttestationProfileRequest> for UpdateAttestationProfile {
        type Error = RpcDataConversionError;

        fn try_from(
            value: rpc::forge::UpdateAttestationProfileRequest,
        ) -> Result<Self, Self::Error> {
            Ok(Self {
                hardware_class: parse_hardware_class(value.hardware_class)?,
                policy_document: parse_policy_document(value.selection)?,
                if_version_match: parse_if_version_match(value.if_version_match)?,
            })
        }
    }

    impl TryFrom<rpc::forge::DeleteAttestationProfileRequest> for DeleteAttestationProfile {
        type Error = RpcDataConversionError;

        fn try_from(
            value: rpc::forge::DeleteAttestationProfileRequest,
        ) -> Result<Self, Self::Error> {
            Ok(Self {
                hardware_class: parse_hardware_class(value.hardware_class)?,
                if_version_match: parse_if_version_match(value.if_version_match)?,
            })
        }
    }
}

/// Model for SPDM attestation via Redfish
pub mod spdm {

    use model::attestation::spdm::{
        AttestationStandingWaiver, SpdmAttestationStatus, SpdmCancellationTarget,
        SpdmDeviceAttestationDetails, SpdmFailureCategory, SpdmFailureReason,
    };

    use crate as rpc;

    impl From<AttestationStandingWaiver> for rpc::forge::AttestationStandingWaiver {
        fn from(value: AttestationStandingWaiver) -> Self {
            Self {
                set_by: value.set_by,
                set_at: Some(value.set_at.into()),
                reason: value.reason,
            }
        }
    }

    impl From<SpdmFailureCategory> for rpc::forge::SpdmFailureCategory {
        fn from(value: SpdmFailureCategory) -> Self {
            match value {
                SpdmFailureCategory::Attester => Self::Attester,
                SpdmFailureCategory::Verifier => Self::Verifier,
                SpdmFailureCategory::Evidence => Self::Evidence,
                SpdmFailureCategory::AttestationResult => Self::AttestationResult,
                SpdmFailureCategory::Operator => Self::Operator,
                SpdmFailureCategory::Unknown => Self::Unknown,
            }
        }
    }

    impl From<SpdmFailureReason> for rpc::forge::SpdmFailureReason {
        fn from(value: SpdmFailureReason) -> Self {
            match value {
                SpdmFailureReason::CertificateLinkMissing => Self::CertificateLinkMissing,
                SpdmFailureReason::EvidenceTargetMissing => Self::EvidenceTargetMissing,
                SpdmFailureReason::FirmwareVersionUnavailable => Self::FirmwareVersionUnavailable,
                SpdmFailureReason::EvidenceCollectionFailed => Self::EvidenceCollectionFailed,
                SpdmFailureReason::RedfishRetriesExhausted => Self::RedfishRetriesExhausted,
                SpdmFailureReason::VerifierRetriesExhausted => Self::VerifierRetriesExhausted,
                SpdmFailureReason::VerifierRequestRejected => Self::VerifierRequestRejected,
                SpdmFailureReason::VerifierRejectedEvidence => Self::VerifierRejectedEvidence,
                SpdmFailureReason::NonceMismatch => Self::NonceMismatch,
                SpdmFailureReason::ResultSignatureInvalid => Self::ResultSignatureInvalid,
                SpdmFailureReason::ResultExpired => Self::ResultExpired,
                SpdmFailureReason::ResultIssuerMismatch => Self::ResultIssuerMismatch,
                SpdmFailureReason::ResultMalformed => Self::ResultMalformed,
                SpdmFailureReason::FailedByOperator => Self::FailedByOperator,
            }
        }
    }

    impl From<SpdmDeviceAttestationDetails> for rpc::forge::SpdmAttestationDetails {
        fn from(value: SpdmDeviceAttestationDetails) -> Self {
            let failure = value.failure();
            let failure_category = failure
                .as_ref()
                .map(|failure| rpc::forge::SpdmFailureCategory::from(failure.category()) as i32);
            let failure_reason = failure
                .and_then(|failure| failure.reason)
                .map(|reason| rpc::forge::SpdmFailureReason::from(reason) as i32);
            rpc::forge::SpdmAttestationDetails {
                failure_category,
                failure_reason,
                machine_id: Some(value.machine_id),
                completed_at: value.completed_at.map(|x| x.into()),
                started_at: Some(value.started_at.into()),
                // The legacy wire timestamp now describes the latest request for either target.
                cancelled_at: value.cancellation_requested_at.map(|x| x.into()),
                cancellation_target: value.cancellation_target.map(|target| match target {
                    SpdmCancellationTarget::Waive => {
                        rpc::forge::SpdmCancellationTarget::Waive as i32
                    }
                    SpdmCancellationTarget::Fail => rpc::forge::SpdmCancellationTarget::Fail as i32,
                }),
                state: format!("{:?}", value.state),
                device_id: value.device_id,
            }
        }
    }

    impl From<SpdmAttestationStatus> for rpc::forge::SpdmAttestationStatus {
        fn from(value: SpdmAttestationStatus) -> Self {
            match value {
                SpdmAttestationStatus::InProgress => Self::SpdmAttInProgress,
                SpdmAttestationStatus::Waived => Self::SpdmAttWaived,
                SpdmAttestationStatus::Passed => Self::SpdmAttPassed,
                SpdmAttestationStatus::Failed => Self::SpdmAttFailed,
                SpdmAttestationStatus::NotAttested => Self::SpdmAttNotAttested,
                SpdmAttestationStatus::SpdmDisabled => Self::SpdmAttSpdmDisabled,
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use carbide_test_support::value_scenarios;
        use model::attestation::spdm::{SpdmAttestationState, SpdmFailure};
        use serde_json::{Value, json};

        use super::*;

        fn details(
            state: SpdmAttestationState,
            cancellation_target: Option<SpdmCancellationTarget>,
        ) -> SpdmDeviceAttestationDetails {
            SpdmDeviceAttestationDetails {
                machine_id: "fm100htv4fu8fpktl0e0qrg4dl58g2bc2g7naq0l6c15ruc22po1i5rfsq0"
                    .parse()
                    .unwrap(),
                device_id: "GPU_0".to_string(),
                job_id: uuid::Uuid::nil(),
                state,
                started_at: chrono::Utc::now(),
                cancellation_requested_at: None,
                cancellation_target,
                completed_at: None,
            }
        }

        // `attestation spdm job get` prints this JSON.
        #[test]
        fn rendered_failure_fields() {
            value_scenarios!(
                run = |details| {
                    let rendered = serde_json::to_value(rpc::forge::SpdmAttestationDetails::from(details)).unwrap();
                    ["state", "failure_category", "failure_reason"].map(|field| rendered[field].clone())
                };
                "typed failure" {
                    details(SpdmAttestationState::Failed(SpdmFailure::new(SpdmFailureReason::NonceMismatch, "nonce mismatch")), None)
                        => [json!("Failed(\"nonce mismatch\")"), json!("Evidence"), json!("NonceMismatch")],
                }
                "text-only failure" {
                    details(SpdmAttestationState::Failed(SpdmFailure::unknown("bad GPU_0")), None)
                        => [json!("Failed(\"bad GPU_0\")"), json!("Unknown"), Value::Null],
                }
                "operator failure of a pass" {
                    details(SpdmAttestationState::Passed, Some(SpdmCancellationTarget::Fail))
                        => [json!("Passed"), json!("Operator"), json!("FailedByOperator")],
                }
                "waived failure" {
                    details(SpdmAttestationState::Failed(SpdmFailure::unknown("bad GPU_0")), Some(SpdmCancellationTarget::Waive))
                        => [json!("Failed(\"bad GPU_0\")"), Value::Null, Value::Null],
                }
                "pass" {
                    details(SpdmAttestationState::Passed, None) => [json!("Passed"), Value::Null, Value::Null],
                }
            );
        }
    }
}
