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

use std::sync::Arc;

use bmc_drivers::CatalogError;
use bmc_platform::{Attestation, EvidenceProgress, OperationReference, PlatformError};
use bmc_runtime::BoundDriver;
use carbide_redfish::nv_redfish::RedfishBmc;
use libredfish::Redfish;
use libredfish::model::Message as LibredfishTaskMessage;
use libredfish::model::component_integrity::{
    CaCertificate as LibredfishCaCertificate, ComponentIntegrity as LibredfishComponentIntegrity,
    Evidence as LibredfishEvidence,
};
use libredfish::model::software_inventory::SoftwareInventory as LibredfishSoftwareInventory;
use libredfish::model::task::{Task as LibredfishTask, TaskState as LibredfishTaskState};
use nv_redfish::component_integrity::SpdmGetSignedMeasurementsResponse;
use nv_redfish::schema::certificate::Certificate;
use nv_redfish::schema::component_integrity::ComponentIntegrity;
use nv_redfish::schema::message::Message;
use nv_redfish::schema::software_inventory::SoftwareInventory;
use nv_redfish::schema::task::TaskState;
use serde_json::{Value, json};

use crate::BackendBmc;
use crate::convert::platform_error;
use crate::status::redfish_task;

impl BackendBmc {
    /// See [`bmc_runtime::ConnectedBmc::attestation`].
    pub fn attestation(&self) -> Result<BackendAttestation<'_>, CatalogError> {
        match self {
            Self::Libredfish(client) => Ok(BackendAttestation::Libredfish(client.as_ref())),
            Self::Drivers(bmc) => bmc.attestation().map(BackendAttestation::Drivers),
        }
    }
}

/// Task details observed by libredfish when polling a pending evidence Task.
/// Removed with `bmc-backend`.
#[derive(Debug, Default)]
pub struct BackendPendingTask {
    pub state: Option<TaskState>,
    pub percent_complete: Option<i64>,
    pub messages: Vec<Message>,
}

/// [`EvidenceProgress`] enriched with libredfish's Task details while
/// `bmc-backend` exists.
#[derive(Debug)]
pub enum BackendEvidenceProgress {
    Ready(SpdmGetSignedMeasurementsResponse),
    Pending {
        reference: OperationReference,
        task: Option<BackendPendingTask>,
    },
    Failed {
        state: TaskState,
        messages: Vec<Message>,
    },
}

impl From<EvidenceProgress> for BackendEvidenceProgress {
    fn from(progress: EvidenceProgress) -> Self {
        match progress {
            EvidenceProgress::Ready(measurements) => Self::Ready(measurements),
            EvidenceProgress::Pending(reference) => Self::Pending {
                reference,
                task: None,
            },
            EvidenceProgress::Failed { state, messages } => Self::Failed { state, messages },
        }
    }
}

/// The hardware attestation operations of a [`BackendBmc`].
pub enum BackendAttestation<'a> {
    Libredfish(&'a dyn Redfish),
    Drivers(BoundDriver<'a, dyn Attestation<RedfishBmc>, RedfishBmc>),
}

impl BackendAttestation<'_> {
    /// See [`Attestation::components`].
    ///
    /// Returns [`PlatformError::Unsupported`] when the BMC advertises no
    /// `ComponentIntegrity` collection.
    pub async fn components(&self) -> Result<Vec<Arc<ComponentIntegrity>>, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let service_root = client.get_service_root().await.map_err(platform_error)?;
                if service_root.component_integrity.is_none() {
                    return Err(PlatformError::Unsupported);
                }
                let integrities = client
                    .get_component_integrities()
                    .await
                    .map_err(platform_error)?;
                integrities
                    .members
                    .into_iter()
                    .map(component_integrity_from_libredfish)
                    .collect()
            }
            Self::Drivers(attestation) => attestation.components().await,
        }
    }

    /// See [`Attestation::firmware_for_component`].
    pub async fn firmware_for_component(
        &self,
        component_id: &str,
    ) -> Result<Arc<SoftwareInventory>, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let inventory = client
                    .get_firmware_for_component(component_id)
                    .await
                    .map_err(platform_error)?;
                software_inventory_from_libredfish(inventory)
            }
            Self::Drivers(attestation) => attestation.firmware_for_component(component_id).await,
        }
    }

    /// See [`Attestation::ca_certificate`].
    ///
    /// libredfish reads the certificate from `link`, which exploration or
    /// discovery recorded; drivers resolve it from `component_id` and ignore
    /// `link`.
    pub async fn ca_certificate(
        &self,
        component_id: &str,
        link: Option<&str>,
    ) -> Result<Arc<Certificate>, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let Some(link) = link else {
                    return Err(PlatformError::Unsupported);
                };
                let certificate = client
                    .get_component_ca_certificate(link)
                    .await
                    .map_err(platform_error)?;
                certificate_from_libredfish(link, certificate)
            }
            Self::Drivers(attestation) => attestation.ca_certificate(component_id).await,
        }
    }

    /// See [`Attestation::request_evidence`].
    ///
    /// libredfish posts to `evidence_target`, which discovery recorded;
    /// drivers resolve the action from `component_id` and ignore
    /// `evidence_target`.
    pub async fn request_evidence(
        &self,
        component_id: &str,
        nonce: &[u8],
        evidence_target: Option<&str>,
    ) -> Result<BackendEvidenceProgress, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let Some(url) = evidence_target else {
                    return Err(PlatformError::Unsupported);
                };
                let nonce_hex = hex::encode(nonce);
                let task = client
                    .trigger_evidence_collection(url, &nonce_hex)
                    .await
                    .map_err(platform_error)?;
                Ok(BackendEvidenceProgress::Pending {
                    reference: redfish_task(&task.id),
                    task: None,
                })
            }
            Self::Drivers(attestation) => attestation
                .request_evidence(component_id, nonce)
                .await
                .map(BackendEvidenceProgress::from),
        }
    }

    /// See [`Attestation::poll_evidence`].
    ///
    /// libredfish reads the Task and, once completed, fetches the signed
    /// measurements from `evidence_target`; drivers follow the task's
    /// recorded result location and ignore `evidence_target`.
    pub async fn poll_evidence(
        &self,
        pending: &OperationReference,
        evidence_target: Option<&str>,
    ) -> Result<BackendEvidenceProgress, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let task_id = pending
                    .redfish_task_id()
                    .ok_or(PlatformError::Unsupported)?;
                let task = client.get_task(&task_id).await.map_err(platform_error)?;
                if matches!(task.task_state, Some(LibredfishTaskState::Completed)) {
                    let Some(url) = evidence_target else {
                        return Err(PlatformError::Unsupported);
                    };
                    let evidence = client.get_evidence(url).await.map_err(platform_error)?;
                    return Ok(BackendEvidenceProgress::Ready(evidence_from_libredfish(
                        evidence,
                    )));
                }
                Ok(libredfish_task_progress(pending, task))
            }
            Self::Drivers(attestation) => attestation
                .poll_evidence(pending)
                .await
                .map(BackendEvidenceProgress::from),
        }
    }
}

fn evidence_from_libredfish(evidence: LibredfishEvidence) -> SpdmGetSignedMeasurementsResponse {
    SpdmGetSignedMeasurementsResponse {
        certificate: None,
        hashing_algorithm: evidence.hashing_algorithm,
        oem: None,
        public_key: None,
        signed_measurements: evidence.signed_measurements,
        signing_algorithm: evidence.signing_algorithm,
        version: evidence.version,
    }
}

fn task_state_from_libredfish(state: LibredfishTaskState) -> TaskState {
    match state {
        LibredfishTaskState::New => TaskState::New,
        LibredfishTaskState::Starting => TaskState::Starting,
        LibredfishTaskState::Running => TaskState::Running,
        LibredfishTaskState::Suspended => TaskState::Suspended,
        LibredfishTaskState::Interrupted => TaskState::Interrupted,
        LibredfishTaskState::Pending => TaskState::Pending,
        LibredfishTaskState::Stopping => TaskState::Stopping,
        LibredfishTaskState::Completed => TaskState::Completed,
        LibredfishTaskState::Killed => TaskState::Killed,
        LibredfishTaskState::Exception => TaskState::Exception,
        LibredfishTaskState::Service => TaskState::Service,
        LibredfishTaskState::Cancelling => TaskState::Cancelling,
        LibredfishTaskState::Cancelled => TaskState::Cancelled,
    }
}

fn task_messages_from_libredfish(messages: Vec<LibredfishTaskMessage>) -> Vec<Message> {
    messages
        .into_iter()
        .filter_map(|message| {
            serde_json::from_value::<Message>(json!({
                "MessageId": message.message_id,
                "Message": message.message,
                "MessageArgs": message.message_args,
            }))
            .ok()
        })
        .collect()
}

fn libredfish_task_progress(
    pending: &OperationReference,
    task: LibredfishTask,
) -> BackendEvidenceProgress {
    let state = task.task_state.map(task_state_from_libredfish);
    let messages = task_messages_from_libredfish(task.messages);
    match state {
        Some(state @ (TaskState::Killed | TaskState::Exception | TaskState::Cancelled)) => {
            BackendEvidenceProgress::Failed { state, messages }
        }
        other => BackendEvidenceProgress::Pending {
            reference: pending.clone(),
            task: Some(BackendPendingTask {
                state: other,
                percent_complete: task.percent_complete.map(i64::from),
                messages,
            }),
        },
    }
}

fn component_integrity_from_libredfish(
    component: LibredfishComponentIntegrity,
) -> Result<Arc<ComponentIntegrity>, PlatformError> {
    let id = component.id.clone();
    let mut value =
        serde_json::to_value(component).map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to serialize libredfish ComponentIntegrity {id}: {error}"),
        })?;
    if let Value::Object(map) = &mut value {
        map.insert(
            "@odata.id".to_string(),
            Value::String(format!("/redfish/v1/ComponentIntegrity/{id}")),
        );
        if map.get("TargetComponentURI").is_none_or(Value::is_null) {
            map.insert(
                "TargetComponentURI".to_string(),
                Value::String(String::new()),
            );
        }
    }
    serde_json::from_value::<ComponentIntegrity>(value)
        .map(Arc::new)
        .map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to convert libredfish ComponentIntegrity {id}: {error}"),
        })
}

fn software_inventory_from_libredfish(
    inventory: LibredfishSoftwareInventory,
) -> Result<Arc<SoftwareInventory>, PlatformError> {
    let odata_id = if inventory.odata.odata_id.is_empty() {
        format!(
            "/redfish/v1/UpdateService/FirmwareInventory/{}",
            inventory.id
        )
    } else {
        inventory.odata.odata_id
    };
    let value = json!({
        "@odata.id": odata_id,
        "Id": inventory.id,
        "Name": inventory.id,
        "Version": inventory.version,
    });
    serde_json::from_value::<SoftwareInventory>(value)
        .map(Arc::new)
        .map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to convert libredfish SoftwareInventory: {error}"),
        })
}

fn certificate_from_libredfish(
    link: &str,
    certificate: LibredfishCaCertificate,
) -> Result<Arc<Certificate>, PlatformError> {
    let mut value =
        serde_json::to_value(certificate).map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to serialize libredfish CaCertificate {link}: {error}"),
        })?;
    if let Value::Object(map) = &mut value {
        map.insert("@odata.id".to_string(), Value::String(link.to_string()));
    }
    serde_json::from_value::<Certificate>(value)
        .map(Arc::new)
        .map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to convert libredfish CaCertificate {link}: {error}"),
        })
}

#[cfg(test)]
mod tests {
    use libredfish::model::ODataId;
    use libredfish::model::component_integrity::{
        IdentityAuthentication, ResponderAuthentication, SPDMActions, SPDMData,
        SPDMGetSignedMeasurements, SlotInfo,
    };
    use nv_redfish::component_integrity::ComponentIntegrityType;

    use super::*;

    #[test]
    fn converts_libredfish_component_integrity_with_spdm_links_and_actions() {
        let component = LibredfishComponentIntegrity {
            component_integrity_enabled: true,
            component_integrity_type: "SPDM".to_string(),
            component_integrity_type_version: "1.1.0".to_string(),
            id: "HGX_ERoT_GPU_0".to_string(),
            name: "HGX_ERoT_GPU_0".to_string(),
            target_component_uri: None,
            spdm: Some(SPDMData {
                identity_authentication: IdentityAuthentication {
                    responder_authentication: ResponderAuthentication {
                        component_certificate: Some(ODataId {
                            odata_id: "/redfish/v1/Chassis/HGX_ERoT_GPU_0/Certificates/CertChain"
                                .to_string(),
                        }),
                    },
                },
                requester: ODataId {
                    odata_id: "/redfish/v1/Managers/HGX_BMC_0".to_string(),
                },
            }),
            actions: Some(SPDMActions {
                get_signed_measurements: Some(SPDMGetSignedMeasurements {
                    action_info: None,
                    target: "/redfish/v1/ComponentIntegrity/HGX_ERoT_GPU_0/Actions/ComponentIntegrity.SPDMGetSignedMeasurements".to_string(),
                }),
            }),
            links: None,
        };

        let converted = component_integrity_from_libredfish(component).expect("converted");
        assert_eq!(converted.id, "HGX_ERoT_GPU_0");
        assert_eq!(converted.component_integrity_enabled, Some(true));
        assert_eq!(
            converted.component_integrity_type,
            ComponentIntegrityType::Spdm
        );
        assert_eq!(converted.component_integrity_type_version, "1.1.0");
        let cert_id = converted
            .spdm
            .as_ref()
            .and_then(|spdm| {
                spdm.identity_authentication
                    .as_ref()
                    .and_then(Option::as_ref)
            })
            .and_then(|id| {
                id.responder_authentication
                    .as_ref()
                    .and_then(Option::as_ref)
            })
            .and_then(|resp| resp.component_certificate.as_ref())
            .map(|cert| cert.id().to_string());
        assert_eq!(
            cert_id.as_deref(),
            Some("/redfish/v1/Chassis/HGX_ERoT_GPU_0/Certificates/CertChain")
        );
        let target = converted
            .actions
            .as_ref()
            .and_then(|actions| actions.spdm_get_signed_measurements.as_ref())
            .map(|action| action.target.as_str());
        assert_eq!(
            target,
            Some(
                "/redfish/v1/ComponentIntegrity/HGX_ERoT_GPU_0/Actions/ComponentIntegrity.SPDMGetSignedMeasurements"
            )
        );
    }

    #[test]
    fn converts_libredfish_ca_certificate() {
        let cert = LibredfishCaCertificate {
            certificate_string: "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"
                .to_string(),
            certificate_type: "PEMchain".to_string(),
            certificate_usage_types: vec!["Device".to_string()],
            id: "CertChain".to_string(),
            name: "HGX_ERoT_GPU_0 Certificate Chain".to_string(),
            spdm: SlotInfo { slot_id: 0 },
        };

        let converted = certificate_from_libredfish(
            "/redfish/v1/Chassis/HGX_ERoT_GPU_0/Certificates/CertChain",
            cert,
        )
        .expect("converted");
        assert_eq!(converted.id, "CertChain");
        assert_eq!(
            converted
                .certificate_string
                .as_ref()
                .and_then(Option::as_deref),
            Some("-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n")
        );
        assert_eq!(
            converted
                .spdm
                .as_ref()
                .and_then(|spdm| spdm.slot_id.flatten()),
            Some(0)
        );
    }

    #[test]
    fn converts_libredfish_software_inventory() {
        let inventory: LibredfishSoftwareInventory = serde_json::from_value(json!({
            "@odata.id": "/redfish/v1/UpdateService/FirmwareInventory/HGX_FW_GPU_0",
            "@odata.type": "#SoftwareInventory.v1_4_0.SoftwareInventory",
            "Id": "HGX_FW_GPU_0",
            "Version": "96.00.89.00.01",
        }))
        .expect("libredfish SoftwareInventory");

        let converted = software_inventory_from_libredfish(inventory).expect("converted");
        assert_eq!(converted.id, "HGX_FW_GPU_0");
        assert_eq!(
            converted.version.as_ref().and_then(Option::as_deref),
            Some("96.00.89.00.01")
        );
    }

    #[test]
    fn converts_libredfish_evidence_and_task_progress() {
        let evidence = LibredfishEvidence {
            hashing_algorithm: "TPM_ALG_SHA_384".to_string(),
            signed_measurements: "bWVhc3VyZW1lbnRz".to_string(),
            signing_algorithm: "TPM_ALG_ECDSA_ECC_NIST_P384".to_string(),
            version: "1.1".to_string(),
        };
        let converted = evidence_from_libredfish(evidence);
        assert_eq!(converted.hashing_algorithm, "TPM_ALG_SHA_384");
        assert_eq!(converted.signed_measurements, "bWVhc3VyZW1lbnRz");
        assert_eq!(converted.signing_algorithm, "TPM_ALG_ECDSA_ECC_NIST_P384");
        assert_eq!(converted.version, "1.1");

        let reference = redfish_task("95");
        let task = |state: Option<&str>, percent_complete: Option<u32>| {
            let mut body = json!({
                "@odata.id": "/redfish/v1/TaskService/Tasks/95",
                "@odata.type": "#Task.v1_7_0.Task",
                "Id": "95",
                "Name": "Task 95",
                "Messages": [{
                    "MessageId": "Base.1.0.GeneralError",
                    "Message": "collection detail",
                    "MessageArgs": [],
                }],
            });
            if let Some(state) = state {
                body["TaskState"] = json!(state);
            }
            if let Some(percent) = percent_complete {
                body["PercentComplete"] = json!(percent);
            }
            serde_json::from_value::<LibredfishTask>(body).expect("libredfish Task")
        };

        match libredfish_task_progress(&reference, task(Some("Running"), Some(42))) {
            BackendEvidenceProgress::Pending {
                reference: got_ref,
                task: Some(detail),
            } => {
                assert_eq!(got_ref, reference);
                assert_eq!(detail.state, Some(TaskState::Running));
                assert_eq!(detail.percent_complete, Some(42));
                assert_eq!(detail.messages.len(), 1);
            }
            other => panic!("expected Pending with task detail, got {other:?}"),
        }

        match libredfish_task_progress(&reference, task(None, None)) {
            BackendEvidenceProgress::Pending {
                task: Some(detail), ..
            } => assert_eq!(detail.state, None),
            other => panic!("expected Pending with missing state, got {other:?}"),
        }

        match libredfish_task_progress(&reference, task(Some("Exception"), None)) {
            BackendEvidenceProgress::Failed { state, messages } => {
                assert_eq!(state, TaskState::Exception);
                assert_eq!(messages.len(), 1);
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }
}
