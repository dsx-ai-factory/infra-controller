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

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bmc_backend::{
    BackendAttestation, BackendBmc, BackendEvidenceProgress, BackendPendingTask, BmcConnectError,
};
use bmc_platform::{Cancellation, OperationReference, PlatformError};
use carbide_instrument::{Event, LabelValue, Outcome};
use carbide_redfish::state_handler::state_handler_platform_error as platform_error;
use db::TransactionVending as _;
use itertools::Itertools;
use model::attestation::spdm::{
    CaCertificate, DeviceType, Evidence, SlotInfo, SpdmAttestationState, SpdmCancellationTarget,
    SpdmDeviceAttestation, SpdmFailure, SpdmFailureReason, SpdmHandlerError,
    SpdmMachineDeviceMetadata, SpdmObjectId, Verifier,
};
use model::bmc_info::BmcInfo;
use nras::{
    DeviceAttestationInfo, EarStatus, InvalidResultKind, NrasError, VerifierClient,
    VerifierResponseJwt,
};
use nv_redfish::component_integrity::SpdmGetSignedMeasurementsResponse;
use nv_redfish::schema::certificate::Certificate;
use nv_redfish::schema::message::Message;
use nv_redfish::schema::task::TaskState;
use state_controller::state_handler::{
    StateHandler, StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::context::SpdmStateHandlerContextObjects;

// Nonterminal tasks get two minutes from entering PollEvidenceCollection.
// Cancellation cleanup then has its own configurable grace period.
const EVIDENCE_COLLECTION_POLL_TIMEOUT: chrono::Duration = chrono::Duration::minutes(2);

#[derive(Debug, Clone)]
pub struct SpdmAttestationStateHandler {
    verifier: Arc<dyn Verifier>,
    nras_config: nras::Config,
    cancellation_timeout: chrono::Duration,
}

impl SpdmAttestationStateHandler {
    /// Creates a handler with a cleanup timeout measured from persisted cancellation times.
    pub fn new(
        verifier: Arc<dyn Verifier>,
        nras_config: nras::Config,
        cancellation_timeout: chrono::Duration,
    ) -> Self {
        Self {
            verifier,
            nras_config,
            cancellation_timeout,
        }
    }

    async fn handle_fail_waive(
        &self,
        object_id: &SpdmObjectId,
        snapshot: &SpdmDeviceAttestation,
        state: &SpdmAttestationState,
        ctx: &mut StateHandlerContext<'_, SpdmStateHandlerContextObjects>,
    ) -> Result<StateHandlerOutcome<SpdmAttestationState>, StateHandlerError> {
        // A claim survives until BMC cleanup finishes or its original deadline expires.
        if snapshot.evidence_collection_locked
            && let Some(requested_at) = snapshot
                .cancellation_cleanup_started_at
                .or(snapshot.cancellation_requested_at)
        {
            if chrono::Utc::now() - requested_at < self.cancellation_timeout {
                let SpdmAttestationState::PollEvidenceCollection {
                    task_id,
                    retry_count,
                } = state
                else {
                    // An ambiguous collection POST can leave a claim without a task ID.
                    return Ok(StateHandlerOutcome::wait(
                        "Cancellation is not in poll state; waiting for the cancellation timeout to release the evidence collection lock"
                            .to_string(),
                    ));
                };
                // The waiting state records that cancellation was already requested;
                // a transient request failure remains here for the next iteration.
                let bmc = connect_bmc(&snapshot.bmc_info, ctx).await?;
                let reference = OperationReference::decode_task_id(task_id)
                    .map_err(|error| platform_error("get_task_state", error))?;
                if is_task_stopped(&bmc, &reference).await? {
                    return self.complete_fail_waive(object_id, ctx).await;
                }
                // Finish immediately when the BMC confirms cancellation; otherwise poll.
                match bmc.cancel_operation(&reference).await {
                    Ok(Cancellation::Stopped) => {
                        return self.complete_fail_waive(object_id, ctx).await;
                    }
                    Ok(Cancellation::Requested) => {}
                    Err(PlatformError::Unsupported) => {
                        tracing::warn!(%object_id, %task_id, "BMC task cancellation is unsupported; waiting for collection to stop");
                    }
                    Err(error) => return Err(platform_error("cancel_task", error)),
                }
                // Count time spent waiting for the controller to handle the first request.
                return Ok(StateHandlerOutcome::transition(
                    SpdmAttestationState::WaitForTaskCancellation {
                        task_id: task_id.clone(),
                        retry_count: *retry_count,
                        cleanup_started_at: requested_at,
                    },
                ));
            } else {
                // This is an explicit best-effort cutoff, not proof that the task stopped.
                tracing::warn!(%object_id, "SPDM cancellation timed out; releasing the evidence collection lock without BMC confirmation");
            }
        }

        self.complete_fail_waive(object_id, ctx).await
    }

    async fn complete_fail_waive(
        &self,
        object_id: &SpdmObjectId,
        ctx: &mut StateHandlerContext<'_, SpdmStateHandlerContextObjects>,
    ) -> Result<StateHandlerOutcome<SpdmAttestationState>, StateHandlerError> {
        // Completion and lock release must be committed together, including the timeout path.
        let mut txn = ctx
            .services
            .db_pool
            .txn_begin()
            .await
            .map_err(StateHandlerError::from_transaction)?;
        let target = db::attestation::spdm::lock_cancellation_target(&mut txn, object_id).await?;
        db::attestation::spdm::release_evidence_collection_lock(&mut txn, object_id).await?;
        db::attestation::spdm::set_completed_at(&mut txn, &object_id.0, &object_id.1, &object_id.2)
            .await?;
        // Read under the finalisation lock so a stale snapshot cannot choose the outcome.
        let next_state = match target {
            SpdmCancellationTarget::Fail => SpdmAttestationState::Failed(SpdmFailure::new(
                SpdmFailureReason::FailedByOperator,
                "Failed by operator",
            )),
            SpdmCancellationTarget::Waive => SpdmAttestationState::Waived,
        };
        Ok(StateHandlerOutcome::transition(next_state).with_txn(txn))
    }
}

/// Connects to the BMC in `bmc_info` through the configured `bmc_backend`,
/// loading its explored endpoint only for the drivers.
async fn connect_bmc(
    bmc_info: &BmcInfo,
    ctx: &mut StateHandlerContext<'_, SpdmStateHandlerContextObjects>,
) -> Result<BackendBmc, StateHandlerError> {
    let ip_addr = bmc_info
        .ip_addr()
        .map_err(StateHandlerError::GenericError)?;
    let bmc_access_info = db::machine_interface::lookup_bmc_access_info(
        &ctx.services.db_pool,
        ip_addr,
        bmc_info.port,
    )
    .await?;
    let db_pool = &ctx.services.db_pool;
    let report = || async {
        db::explored_endpoints::find_by_ips(db_pool, vec![ip_addr])
            .await?
            .into_iter()
            .next()
            .map(|endpoint| endpoint.report)
            .ok_or_else(|| StateHandlerError::MissingData {
                object_id: ip_addr.to_string(),
                missing: "explored endpoint of the BMC",
            })
    };
    // Boxed so the state handler's future stays within the query depth limit.
    Box::pin(ctx.services.bmc_connector.connect(&bmc_access_info, report))
        .await
        .map_err(|error| match error {
            BmcConnectError::Report(error) => error,
            BmcConnectError::Libredfish(error) => error.into(),
            BmcConnectError::Drivers(error) => StateHandlerError::GenericError(error.into()),
        })
}

/// The model of a component's certificate, which requires every field
/// libredfish required of one.
fn ca_certificate_model(certificate: &Certificate) -> Result<CaCertificate, PlatformError> {
    let missing = |field: &str| PlatformError::InvalidResponse {
        message: format!("certificate {} reports no {field}", certificate.odata_id),
    };
    let certificate_type = certificate
        .certificate_type
        .flatten()
        .and_then(|certificate_type| serde_json::to_value(certificate_type).ok())
        .and_then(|name| serde_json::from_value(name).ok())
        .ok_or_else(|| missing("CertificateType"))?;
    let certificate_usage_types = certificate
        .certificate_usage_types
        .clone()
        .flatten()
        .and_then(|usage_types| serde_json::to_value(usage_types).ok())
        .and_then(|names| serde_json::from_value(names).ok())
        .ok_or_else(|| missing("CertificateUsageTypes"))?;
    let slot_id = certificate
        .spdm
        .as_ref()
        .and_then(|spdm| spdm.slot_id.flatten())
        .and_then(|slot_id| u16::try_from(slot_id).ok())
        .ok_or_else(|| missing("SPDM SlotId"))?;
    Ok(CaCertificate {
        certificate_string: certificate
            .certificate_string
            .clone()
            .flatten()
            .ok_or_else(|| missing("CertificateString"))?,
        certificate_type,
        certificate_usage_types,
        id: certificate.id.clone(),
        name: certificate.name.clone(),
        spdm: SlotInfo { slot_id },
    })
}

fn select_attestation(bmc: &BackendBmc) -> Result<BackendAttestation<'_>, StateHandlerError> {
    bmc.attestation()
        .map_err(|error| platform_error("select attestation driver", error.into()))
}

async fn is_task_stopped(
    bmc: &BackendBmc,
    reference: &OperationReference,
) -> Result<bool, StateHandlerError> {
    match bmc.operation_status(reference).await {
        Ok(status) => Ok(status.is_terminal()),
        Err(PlatformError::Bmc {
            status: 404 | 410, ..
        }) => Ok(true),
        Err(error) => Err(platform_error("get_task_state", error)),
    }
}

fn evidence_model(measurements: SpdmGetSignedMeasurementsResponse) -> Evidence {
    Evidence {
        hashing_algorithm: measurements.hashing_algorithm,
        signed_measurements: measurements.signed_measurements,
        signing_algorithm: measurements.signing_algorithm,
        version: measurements.version,
    }
}

fn joined_message_text(messages: &[Message]) -> String {
    messages
        .iter()
        .filter_map(|message| message.message.as_deref())
        .join("\n")
}

fn schedule_redfish_retry(
    retry_count: i32,
    redfish_retry_count: i32,
) -> StateHandlerOutcome<SpdmAttestationState> {
    StateHandlerOutcome::transition(SpdmAttestationState::TriggerEvidenceCollection {
        retry_count,
        redfish_retry_count: redfish_retry_count + 1,
        last_redfish_failure_tstamp: Some(chrono::Utc::now()),
    })
}

async fn release_lock_and_transition(
    object_id: &SpdmObjectId,
    next_state: SpdmAttestationState,
    ctx: &mut StateHandlerContext<'_, SpdmStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<SpdmAttestationState>, StateHandlerError> {
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    db::attestation::spdm::release_evidence_collection_lock(&mut txn, object_id).await?;
    Ok(StateHandlerOutcome::transition(next_state).with_txn(txn))
}

async fn finish_evidence_collection(
    object_id: &SpdmObjectId,
    measurements: SpdmGetSignedMeasurementsResponse,
    ctx: &mut StateHandlerContext<'_, SpdmStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<SpdmAttestationState>, StateHandlerError> {
    let SpdmObjectId(machine_id, device_id, job_id) = object_id;
    let evidence = evidence_model(measurements);
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    db::attestation::spdm::update_evidence(&mut txn, machine_id, device_id, job_id, &evidence)
        .await?;
    db::attestation::spdm::release_evidence_collection_lock(&mut txn, object_id).await?;
    Ok(StateHandlerOutcome::transition(SpdmAttestationState::NrasVerification).with_txn(txn))
}

#[async_trait::async_trait]
impl StateHandler for SpdmAttestationStateHandler {
    type ObjectId = SpdmObjectId;
    type State = SpdmDeviceAttestation;
    type ControllerState = SpdmAttestationState;
    type ContextObjects = SpdmStateHandlerContextObjects;

    async fn handle_object_state(
        &self,
        object_id: &Self::ObjectId,
        snapshot: &mut SpdmDeviceAttestation,
        original_controller_state: &SpdmAttestationState,
        ctx: &mut StateHandlerContext<Self::ContextObjects>,
    ) -> Result<StateHandlerOutcome<SpdmAttestationState>, StateHandlerError> {
        // Resolve unfinished work here. Late requests override status reads directly,
        // preserving terminal controller states even before their timestamp is finalised.
        if snapshot.cancellation_requested_at.is_some()
            && !matches!(
                original_controller_state,
                SpdmAttestationState::WaitForTaskCancellation { .. }
                    | SpdmAttestationState::Passed
                    | SpdmAttestationState::Failed(_)
                    | SpdmAttestationState::Waived
            )
        {
            return self
                .handle_fail_waive(object_id, snapshot, original_controller_state, ctx)
                .await;
        }

        let SpdmObjectId(machine_id, device_id, job_id) = object_id;

        match original_controller_state {
            SpdmAttestationState::FetchMetadata => {
                let bmc = connect_bmc(&snapshot.bmc_info, ctx).await?;
                // Distinguish a missing Attestation driver from an unmapped component:
                // only an unmapped component fails with FirmwareVersionUnavailable.
                let attestation = bmc
                    .attestation()
                    .map_err(|error| platform_error("select attestation driver", error.into()))?;

                let firmware_version = match attestation.firmware_for_component(device_id).await {
                    Ok(inventory) => inventory.version.clone().flatten(),
                    Err(PlatformError::Unsupported) => {
                        return Ok(StateHandlerOutcome::transition(
                            SpdmAttestationState::Failed(SpdmFailure::new(
                                SpdmFailureReason::FirmwareVersionUnavailable,
                                "BMC does not provide a firmware version for this component",
                            )),
                        ));
                    }
                    Err(error) => {
                        return Err(platform_error("fetch firmware version", error));
                    }
                };

                let metadata = SpdmMachineDeviceMetadata { firmware_version };
                let mut txn = ctx
                    .services
                    .db_pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;
                db::attestation::spdm::update_metadata(
                    &mut txn, machine_id, device_id, job_id, &metadata,
                )
                .await?;
                Ok(
                    StateHandlerOutcome::transition(SpdmAttestationState::FetchCertificate)
                        .with_txn(txn),
                )
            }
            SpdmAttestationState::FetchCertificate => {
                let bmc = connect_bmc(&snapshot.bmc_info, ctx).await?;
                let attestation = bmc
                    .attestation()
                    .map_err(|error| platform_error("select attestation driver", error.into()))?;
                let ca_certificate = match attestation
                    .ca_certificate(device_id, snapshot.ca_certificate_link.as_deref())
                    .await
                    .and_then(|certificate| ca_certificate_model(&certificate))
                {
                    Ok(certificate) => certificate,
                    Err(PlatformError::Unsupported) => {
                        return Ok(StateHandlerOutcome::transition(
                            SpdmAttestationState::Failed(SpdmFailure::new(
                                SpdmFailureReason::CertificateLinkMissing,
                                "BMC does not provide a CA certificate for this component",
                            )),
                        ));
                    }
                    Err(error) => return Err(platform_error("fetch certificate", error)),
                };

                let mut txn = ctx
                    .services
                    .db_pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;
                db::attestation::spdm::update_certificate(
                    &mut txn,
                    &object_id.0,
                    device_id,
                    job_id,
                    &ca_certificate,
                )
                .await?;
                Ok(StateHandlerOutcome::transition(
                    SpdmAttestationState::TriggerEvidenceCollection {
                        retry_count: 0,
                        redfish_retry_count: 0,
                        last_redfish_failure_tstamp: None,
                    },
                )
                .with_txn(txn))
            }
            SpdmAttestationState::TriggerEvidenceCollection {
                retry_count,
                redfish_retry_count,
                last_redfish_failure_tstamp,
            } => {
                // if last_redfish_failure_tstamp is set - we are retrying due to redfish error
                // - if retry limit exceeded - wait for cleanup before moving to failed
                // - if we haven't waited a full minute yet, return waiting
                // - otherwise let's do the retry, but DON'T acquire the lock as it
                //   is already acquired

                if let Some(last_failure_time) = last_redfish_failure_tstamp {
                    if *redfish_retry_count > 5 {
                        // An unsuccessful POST may have started collection without returning a task ID.
                        if chrono::Utc::now() - *last_failure_time < self.cancellation_timeout {
                            return Ok(StateHandlerOutcome::wait(
                                "Redfish retries exhausted; waiting for the cancellation timeout before releasing the evidence collection lock"
                                    .to_string(),
                            ));
                        }
                        // This is a best-effort cutoff, not confirmation that collection stopped.
                        tracing::warn!(%object_id, "SPDM evidence collection retries exhausted; releasing the evidence collection lock without BMC confirmation after the cancellation timeout");
                        return release_lock_and_transition(
                            object_id,
                            SpdmAttestationState::Failed(SpdmFailure::new(
                                SpdmFailureReason::RedfishRetriesExhausted,
                                "Exceeded redfish retry limit while attempting to collect evidence",
                            )),
                            ctx,
                        )
                        .await;
                    }
                    if chrono::Utc::now() < *last_failure_time + chrono::Duration::minutes(1) {
                        return Ok(StateHandlerOutcome::wait(
                        "Collection evidence via redfish has failed, waiting up to one minute to try again"
                            .to_string(),
                    ));
                    }
                }

                // firmware version and certificate are collected. Let's trigger the
                // measurement collection now.
                let bmc = connect_bmc(&snapshot.bmc_info, ctx).await?;
                let attestation = select_attestation(&bmc)?;
                // only try and obtain the lock if we don't already hold it
                if !snapshot.evidence_collection_locked {
                    let mut txn = ctx
                        .services
                        .db_pool
                        .txn_begin()
                        .await
                        .map_err(StateHandlerError::from_transaction)?;
                    if !db::attestation::spdm::try_acquire_evidence_collection_lock(
                        &mut txn,
                        object_id,
                        snapshot.state_version,
                    )
                    .await?
                    {
                        return Ok(StateHandlerOutcome::wait(
                            "Evidence collection claim is unavailable or attestation state changed"
                                .to_string(),
                        ));
                    }
                    txn.commit()
                        .await
                        .map_err(StateHandlerError::from_transaction)?;
                }
                // Ownership must survive both this transaction and a process
                // restart, including an ambiguous failure of the following POST.

                let nonce = snapshot.nonce_bytes();
                match attestation
                    .request_evidence(device_id, &nonce, snapshot.evidence_target.as_deref())
                    .await
                {
                    Ok(BackendEvidenceProgress::Ready(measurements)) => {
                        finish_evidence_collection(object_id, measurements, ctx).await
                    }
                    Ok(BackendEvidenceProgress::Pending { reference, .. }) => {
                        Ok(StateHandlerOutcome::transition(
                            SpdmAttestationState::PollEvidenceCollection {
                                task_id: reference.encode_task_id(),
                                retry_count: *retry_count,
                            },
                        ))
                    }
                    Ok(BackendEvidenceProgress::Failed { state, messages }) => {
                        tracing::warn!(
                            %machine_id,
                            %device_id,
                            %job_id,
                            ?state,
                            error = %joined_message_text(&messages),
                            retry_count = *retry_count,
                            "SPDM evidence collection failed synchronously; releasing lock"
                        );
                        let next_state = if *retry_count > 4 {
                            SpdmAttestationState::Failed(SpdmFailure::new(
                                SpdmFailureReason::EvidenceCollectionFailed,
                                "Too many retries triggering evidence collection",
                            ))
                        } else {
                            SpdmAttestationState::TriggerEvidenceCollection {
                                retry_count: retry_count + 1,
                                redfish_retry_count: 0,
                                last_redfish_failure_tstamp: None,
                            }
                        };
                        release_lock_and_transition(object_id, next_state, ctx).await
                    }
                    Err(PlatformError::Unsupported) => {
                        release_lock_and_transition(
                            object_id,
                            SpdmAttestationState::Failed(SpdmFailure::new(
                                SpdmFailureReason::EvidenceLinkMissing,
                                "BMC does not support SPDM evidence collection for this component",
                            )),
                            ctx,
                        )
                        .await
                    }
                    Err(error) => {
                        let error = platform_error("trigger measurement collection", error);
                        tracing::warn!(
                            %machine_id,
                            %device_id,
                            %job_id,
                            error = %error,
                            retry_count = *retry_count,
                            redfish_retry_count = *redfish_retry_count + 1,
                            "Failed to trigger SPDM evidence collection; scheduling retry"
                        );
                        Ok(schedule_redfish_retry(*retry_count, *redfish_retry_count))
                    }
                }
            }
            SpdmAttestationState::PollEvidenceCollection {
                task_id,
                retry_count,
            } => {
                if !snapshot.evidence_collection_locked {
                    return Err(StateHandlerError::InvalidState(
                        "Cannot collect evidence without owning the device's evidence collection claim"
                            .to_string(),
                    ));
                }
                let bmc = connect_bmc(&snapshot.bmc_info, ctx).await?;
                let attestation = select_attestation(&bmc)?;
                let reference = OperationReference::decode_task_id(task_id)
                    .map_err(|error| platform_error("get_task_state", error))?;
                let progress = match attestation
                    .poll_evidence(&reference, snapshot.evidence_target.as_deref())
                    .await
                {
                    Ok(progress) => progress,
                    Err(PlatformError::Bmc {
                        status: status_code @ (404 | 410),
                        ..
                    }) => {
                        // Cancellation may finish before its state transition is persisted.
                        // Reconcile the missing task through the bounded cleanup state.
                        tracing::warn!(%object_id, %task_id, status_code, "BMC evidence collection task disappeared; entering cancellation cleanup");
                        return Ok(StateHandlerOutcome::transition(
                            SpdmAttestationState::WaitForTaskCancellation {
                                task_id: task_id.clone(),
                                retry_count: *retry_count,
                                cleanup_started_at: chrono::Utc::now(),
                            },
                        ));
                    }
                    Err(PlatformError::Unsupported) => {
                        return release_lock_and_transition(
                            object_id,
                            SpdmAttestationState::Failed(SpdmFailure::new(
                                SpdmFailureReason::EvidenceLinkMissing,
                                "BMC does not support SPDM evidence collection for this component",
                            )),
                            ctx,
                        )
                        .await;
                    }
                    Err(error) => return Err(platform_error("get_task_state", error)),
                };
                let time_in_state = snapshot.state_version.since_state_change();

                let (task_state, percent_complete, messages) = match progress {
                    BackendEvidenceProgress::Ready(measurements) => {
                        return finish_evidence_collection(object_id, measurements, ctx).await;
                    }
                    BackendEvidenceProgress::Pending {
                        task:
                            Some(BackendPendingTask {
                                state,
                                percent_complete,
                                messages,
                            }),
                        ..
                    } => (state, percent_complete, messages),
                    BackendEvidenceProgress::Pending { task: None, .. } => {
                        (Some(TaskState::Running), None, Vec::new())
                    }
                    BackendEvidenceProgress::Failed { state, messages } => {
                        (Some(state), None, messages)
                    }
                };

                match classify_evidence_collection_task_state(task_state.as_ref()) {
                    EvidenceCollectionTaskStateClass::InProgress
                        if time_in_state < EVIDENCE_COLLECTION_POLL_TIMEOUT =>
                    {
                        Ok(StateHandlerOutcome::wait(format!(
                            "Measurement collection is pending {}%",
                            percent_complete.unwrap_or_default(),
                        )))
                    }
                    task_state_class @ (EvidenceCollectionTaskStateClass::InProgress
                    | EvidenceCollectionTaskStateClass::Unexpected(_)) => {
                        // Only confirmed termination permits another collection. Request
                        // cancellation for expired tasks before entering the cleanup state.
                        let next_action = EvidenceCollectionNextAction::for_retry(
                            task_state.as_ref(),
                            *retry_count,
                            time_in_state,
                        );

                        if let EvidenceCollectionTaskStateClass::Unexpected(task_state) =
                            task_state_class
                        {
                            ctx.services.instrumentation.emit(
                                SpdmEvidenceCollectionTaskStateUnexpected {
                                    task_state,
                                    next_action,
                                    machine_id: machine_id.to_string(),
                                    device_id: device_id.clone(),
                                    task_id: task_id.clone(),
                                    retry_count: *retry_count,
                                    error: joined_message_text(&messages),
                                },
                            );
                        }

                        if next_action == EvidenceCollectionNextAction::Wait {
                            return Ok(StateHandlerOutcome::wait(
                                "Waiting for BMC evidence collection to stop before retrying"
                                    .to_string(),
                            ));
                        }
                        if next_action == EvidenceCollectionNextAction::Cancel {
                            // Ask the BMC to stop before allowing another collection.
                            let is_stopped = match bmc.cancel_operation(&reference).await {
                                Ok(Cancellation::Stopped) => true,
                                Ok(Cancellation::Requested) => false,
                                Err(PlatformError::Unsupported) => {
                                    tracing::warn!(%object_id, %task_id, "BMC task cancellation is unsupported; waiting for collection to stop");
                                    false
                                }
                                Err(error) => {
                                    // The task may still be running despite this error. Preserve the
                                    // cleanup grace and claim instead of failing and releasing it early.
                                    tracing::warn!(%object_id, %task_id, error = %error, "BMC task cancellation failed; waiting for collection to stop");
                                    false
                                }
                            };
                            // Asynchronous or unconfirmed cancellation needs bounded polling.
                            if !is_stopped {
                                return Ok(StateHandlerOutcome::transition(
                                    SpdmAttestationState::WaitForTaskCancellation {
                                        task_id: task_id.clone(),
                                        retry_count: *retry_count,
                                        cleanup_started_at: chrono::Utc::now(),
                                    },
                                ));
                            }
                        }

                        // A confirmed stop permits releasing the claim before retrying or failing.
                        // A synchronous cancellation also needs to honour the retry budget.
                        let next_state = if *retry_count > 4 {
                            SpdmAttestationState::Failed(SpdmFailure::new(
                                SpdmFailureReason::EvidenceCollectionFailed,
                                "Too many retries triggering evidence collection",
                            ))
                        } else {
                            SpdmAttestationState::TriggerEvidenceCollection {
                                retry_count: retry_count + 1,
                                redfish_retry_count: 0,
                                last_redfish_failure_tstamp: None,
                            }
                        };
                        release_lock_and_transition(object_id, next_state, ctx).await
                    }
                }
            }
            SpdmAttestationState::WaitForTaskCancellation {
                task_id,
                retry_count,
                cleanup_started_at,
            } => {
                if !snapshot.evidence_collection_locked {
                    return Err(StateHandlerError::InvalidState(
                        "Cannot poll task cancellation without owning the device's evidence collection claim"
                            .to_string(),
                    ));
                }
                // A request may arrive while another iteration enters automatic cleanup.
                // Preserve whichever deadline started first, including across restarts.
                let started_at = snapshot
                    .cancellation_cleanup_started_at
                    .or(snapshot.cancellation_requested_at)
                    .map_or(*cleanup_started_at, |time| (*cleanup_started_at).min(time));
                let timed_out = chrono::Utc::now() - started_at >= self.cancellation_timeout;
                // Check the deadline before Redfish so transport failures cannot keep
                // either a cancelled or a failed job's claim locked indefinitely.
                if timed_out {
                    tracing::warn!(%object_id, %task_id, "SPDM task cancellation timed out; releasing the evidence collection lock without BMC confirmation");
                } else {
                    let bmc = connect_bmc(&snapshot.bmc_info, ctx).await?;
                    let reference = OperationReference::decode_task_id(task_id)
                        .map_err(|error| platform_error("get_task_state", error))?;
                    if !is_task_stopped(&bmc, &reference).await? {
                        return Ok(StateHandlerOutcome::wait(
                            "Waiting for BMC evidence collection to stop after cancellation"
                                .to_string(),
                        ));
                    }
                }

                // Operator requests finish with their requested failure or waiver.
                if snapshot.cancellation_requested_at.is_some() {
                    return self.complete_fail_waive(object_id, ctx).await;
                }
                // Automatic recovery must fail rather than waive attestation if cleanup
                // expires. Only a confirmed stop and remaining retries permit a new task.
                let next_state = if timed_out {
                    SpdmAttestationState::Failed(SpdmFailure::new(
                        SpdmFailureReason::EvidenceCollectionFailed,
                        "Timed out waiting for BMC evidence collection to stop",
                    ))
                } else if *retry_count > 4 {
                    SpdmAttestationState::Failed(SpdmFailure::new(
                        SpdmFailureReason::EvidenceCollectionFailed,
                        "Too many retries triggering evidence collection",
                    ))
                } else {
                    SpdmAttestationState::TriggerEvidenceCollection {
                        retry_count: retry_count + 1,
                        redfish_retry_count: 0,
                        last_redfish_failure_tstamp: None,
                    }
                };
                release_lock_and_transition(object_id, next_state, ctx).await
            }
            SpdmAttestationState::NrasVerification => {
                let client = self.verifier.client(self.nras_config.clone());
                let raw_attest_outcome = match perform_attestation(
                    client.as_ref(),
                    snapshot,
                    &ctx.services.instrumentation,
                )
                .await
                {
                    Err(SpdmHandlerError::NrasError(NrasError::InvalidResult { kind, detail })) => {
                        return Ok(StateHandlerOutcome::transition(untrusted_result(
                            kind, &detail,
                        )));
                    }
                    outcome => outcome?,
                };

                let processed_response = match self
                    .verifier
                    .parse_attestation_outcome(&self.nras_config, &raw_attest_outcome)
                    .await
                {
                    Ok(processed_response) => processed_response,
                    Err(NrasError::InvalidResult { kind, detail }) => {
                        return Ok(StateHandlerOutcome::transition(untrusted_result(
                            kind, &detail,
                        )));
                    }
                    Err(error) => return Err(SpdmHandlerError::from(error).into()),
                };

                // The service preserves each submitted label. Require this device's
                // appraisal as well as an affirming overall verdict before proceeding.
                let Some(device_result) = processed_response.submods.get(device_id) else {
                    // A validated response without this appraisal cannot satisfy the job.
                    return Ok(StateHandlerOutcome::transition(
                        SpdmAttestationState::Failed(SpdmFailure::new(
                            SpdmFailureReason::ResultMalformed,
                            format!("NRAS response is missing the requested device {device_id}"),
                        )),
                    ));
                };
                if processed_response.ear_status == EarStatus::Affirming
                    && device_result.ear_status == EarStatus::Affirming
                {
                    // Bind an affirming appraisal to this request before accepting it.
                    // EAR device nonces encode the original bytes as unpadded Base64url.
                    let expected_nonce = URL_SAFE_NO_PAD.encode(snapshot.nonce_bytes());
                    if device_result
                        .eat_nonce
                        .as_ref()
                        .and_then(serde_json::Value::as_str)
                        != Some(expected_nonce.as_str())
                    {
                        // A result for another request cannot satisfy this job's attestation.
                        return Ok(StateHandlerOutcome::transition(
                            SpdmAttestationState::Failed(SpdmFailure::new(
                                SpdmFailureReason::NonceMismatch,
                                "NRAS response nonce does not match the attestation request",
                            )),
                        ));
                    }
                    Ok(StateHandlerOutcome::transition(
                        SpdmAttestationState::ApplyAppraisalPolicy,
                    ))
                } else {
                    // Keep the appraisal explanation and result ID available for investigation.
                    let details = match &device_result.ear_nvidia_error_details {
                        Some(details) => details.to_string(),
                        None => "no appraisal details were provided".to_string(),
                    };
                    Ok(StateHandlerOutcome::transition(
                        SpdmAttestationState::Failed(SpdmFailure::new(
                            SpdmFailureReason::VerifierRejectedEvidence,
                            format!(
                                "NRAS verification failed for {device_id}: overall={:?}, device={:?}; details={details}; result={}",
                                processed_response.ear_status,
                                device_result.ear_status,
                                processed_response.jti,
                            ),
                        )),
                    ))
                }
            }
            SpdmAttestationState::ApplyAppraisalPolicy => {
                // nothing defined here yet, so just move to completed
                Ok(StateHandlerOutcome::transition(
                    SpdmAttestationState::Passed,
                ))
            }
            SpdmAttestationState::Passed
            | SpdmAttestationState::Failed(_)
            | SpdmAttestationState::Waived => {
                // Finalise the timestamp without applying later resolution requests.
                let mut txn = ctx
                    .services
                    .db_pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;
                db::attestation::spdm::set_completed_at(&mut txn, machine_id, device_id, job_id)
                    .await?;
                Ok(StateHandlerOutcome::do_nothing().with_txn(txn))
            }
        }
    }
}

// Only these states establish that the task is no longer collecting evidence.
// In particular, a missing state or a request to stop does not prove completion.
fn evidence_collection_task_stopped(task_state: Option<&TaskState>) -> bool {
    matches!(
        task_state,
        Some(
            TaskState::Completed | TaskState::Killed | TaskState::Exception | TaskState::Cancelled
        )
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvidenceCollectionTaskStateClass {
    InProgress,
    Unexpected(UnexpectedEvidenceCollectionTaskState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
enum UnexpectedEvidenceCollectionTaskState {
    Suspended,
    Interrupted,
    Pending,
    Stopping,
    Killed,
    Exception,
    Service,
    Cancelling,
    Cancelled,
    Missing,
}

fn classify_evidence_collection_task_state(
    task_state: Option<&TaskState>,
) -> EvidenceCollectionTaskStateClass {
    match task_state {
        Some(TaskState::New) | Some(TaskState::Starting) | Some(TaskState::Running) => {
            EvidenceCollectionTaskStateClass::InProgress
        }
        Some(TaskState::Suspended) => EvidenceCollectionTaskStateClass::Unexpected(
            UnexpectedEvidenceCollectionTaskState::Suspended,
        ),
        Some(TaskState::Interrupted) => EvidenceCollectionTaskStateClass::Unexpected(
            UnexpectedEvidenceCollectionTaskState::Interrupted,
        ),
        Some(TaskState::Pending) => EvidenceCollectionTaskStateClass::Unexpected(
            UnexpectedEvidenceCollectionTaskState::Pending,
        ),
        Some(TaskState::Stopping) => EvidenceCollectionTaskStateClass::Unexpected(
            UnexpectedEvidenceCollectionTaskState::Stopping,
        ),
        Some(TaskState::Killed) => EvidenceCollectionTaskStateClass::Unexpected(
            UnexpectedEvidenceCollectionTaskState::Killed,
        ),
        Some(TaskState::Exception) => EvidenceCollectionTaskStateClass::Unexpected(
            UnexpectedEvidenceCollectionTaskState::Exception,
        ),
        Some(TaskState::Service) => EvidenceCollectionTaskStateClass::Unexpected(
            UnexpectedEvidenceCollectionTaskState::Service,
        ),
        Some(TaskState::Cancelling) => EvidenceCollectionTaskStateClass::Unexpected(
            UnexpectedEvidenceCollectionTaskState::Cancelling,
        ),
        Some(TaskState::Cancelled) => EvidenceCollectionTaskStateClass::Unexpected(
            UnexpectedEvidenceCollectionTaskState::Cancelled,
        ),
        None | Some(TaskState::Completed | TaskState::UnsupportedValue) => {
            EvidenceCollectionTaskStateClass::Unexpected(
                UnexpectedEvidenceCollectionTaskState::Missing,
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
enum EvidenceCollectionNextAction {
    Wait,
    Cancel,
    Retry,
    Fail,
}

impl EvidenceCollectionNextAction {
    fn for_retry(
        task_state: Option<&TaskState>,
        retry_count: i32,
        time_in_state: chrono::Duration,
    ) -> Self {
        // Called after a task has not completed successfully. A confirmed stop takes
        // precedence over the deadline; otherwise cancellation must precede a retry.
        let task_stopped = evidence_collection_task_stopped(task_state);
        if task_stopped && retry_count > 4 {
            Self::Fail
        } else if task_stopped {
            Self::Retry
        } else if time_in_state >= EVIDENCE_COLLECTION_POLL_TIMEOUT {
            Self::Cancel
        } else {
            Self::Wait
        }
    }
}

#[derive(Event)]
#[event(
    event_name = "spdm_evidence_collection_task_state_unexpected",
    metric_name = "carbide_spdm_evidence_collection_unexpected_task_states_total",
    component = "carbide-spdm-controller",
    log = error,
    metric = counter,
    message = "measurement collection task entered an unexpected state",
    describe = "Number of unexpected SPDM evidence collection task states, by task state and next action."
)]
struct SpdmEvidenceCollectionTaskStateUnexpected {
    #[label]
    task_state: UnexpectedEvidenceCollectionTaskState,
    #[label]
    next_action: EvidenceCollectionNextAction,
    #[context]
    machine_id: String,
    #[context]
    device_id: String,
    #[context]
    task_id: String,
    #[context]
    retry_count: i32,
    #[context]
    error: String,
}

/// The device kind an attestation covered, as a bounded metric label. Only the
/// kinds an attestation is actually dispatched for appear here; an unknown
/// device type returns before any attestation runs, so it never reaches a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, LabelValue)]
enum AttestedDeviceType {
    Gpu,
    Cx7,
}

/// One device attestation. Every attempt is audited; each variant keeps the
/// level that result already had.
#[derive(Event)]
#[event(
    event_name = "attestation_performed",
    metric_name = "carbide_attestation_total",
    component = "carbide-spdm-controller",
    metric = counter,
    describe = "Number of device attestations performed, by device type and outcome.",
    labels(outcome: Outcome, device_type: AttestedDeviceType),
)]
enum AttestationPerformed {
    #[event(
        labels(outcome = Outcome::Ok),
        log = info,
        message = "Device attestation performed"
    )]
    Ok {
        #[label]
        device_type: AttestedDeviceType,
        #[context]
        machine_id: String,
        #[context]
        device_id: String,
    },

    #[event(
        labels(outcome = Outcome::Error),
        log = warn,
        message = "Device attestation performed"
    )]
    Error {
        #[label]
        device_type: AttestedDeviceType,
        #[context]
        machine_id: String,
        #[context]
        device_id: String,
    },
}
/// A result NICo cannot trust fails the attester at once rather than retrying.
fn untrusted_result(kind: InvalidResultKind, detail: &str) -> SpdmAttestationState {
    let reason = match kind {
        InvalidResultKind::SignatureInvalid => SpdmFailureReason::ResultSignatureInvalid,
        InvalidResultKind::Expired => SpdmFailureReason::ResultExpired,
        InvalidResultKind::IssuerMismatch => SpdmFailureReason::ResultIssuerMismatch,
        InvalidResultKind::Malformed => SpdmFailureReason::ResultMalformed,
    };
    SpdmAttestationState::Failed(SpdmFailure::new(
        reason,
        format!("NRAS result is not trusted: {detail}"),
    ))
}

async fn perform_attestation(
    client: &dyn VerifierClient,
    device: &SpdmDeviceAttestation,
    instrumentation: &carbide_instrument::Instrumentation,
) -> Result<VerifierResponseJwt, SpdmHandlerError> {
    let Some(ca_certificate) = &device.ca_certificate else {
        return Err(SpdmHandlerError::MissingData {
            field: "ca certificate".to_string(),
            machine_id: device.machine_id,
            device_id: device.device_id.clone(),
        });
    };

    let Some(evidence) = &device.evidence else {
        return Err(SpdmHandlerError::MissingData {
            field: "evidence".to_string(),
            machine_id: device.machine_id,
            device_id: device.device_id.clone(),
        });
    };

    let device_attestation_info = DeviceAttestationInfo {
        device_id: device.device_id.clone(),
        evidence: evidence.signed_measurements.clone(),
        certificate: nras::certificate_to_base64(&ca_certificate.certificate_string),
        nonce: device.nonce_hex(),
    };

    let device_type: DeviceType = device.device_id.parse()?;
    let (attested_device_type, response) = match device_type {
        DeviceType::Gpu => (
            AttestedDeviceType::Gpu,
            client
                .attest(vec![device_attestation_info])
                .await
                .map_err(SpdmHandlerError::NrasError),
        ),
        // A shared HTTP method does not add Cx7 support. Preserve the explicit
        // unsupported result and its audit event without submitting evidence.
        DeviceType::Cx7 => (
            AttestedDeviceType::Cx7,
            Err(SpdmHandlerError::VerifierNotImplemented {
                module: "verifier".to_string(),
                machine_id: device.machine_id,
                device_id: device.device_id.clone(),
            }),
        ),
        DeviceType::Unknown => {
            return Err(SpdmHandlerError::VerifierNotImplemented {
                module: "state_handler".to_string(),
                machine_id: device.machine_id,
                device_id: device.device_id.clone(),
            });
        }
    };

    // Security audit trail. `nras`'s RED wrapper times the verifier call and warns
    // on transport failures but counts successes silently; attestation needs a
    // real audit record, so emit one for every call -- the one place a successful
    // attestation is logged (INFO), and a failed call is re-surfaced (WARN) with
    // its device type and outcome. device_type and outcome are the only labels;
    // the machine and device ids are log-only context. Attestation evidence, JWTs,
    // certificates, and the nonce never reach a label or the log line.
    let (machine_id, device_id) = (device.machine_id.to_string(), device.device_id.clone());
    instrumentation.emit(match Outcome::from(&response) {
        Outcome::Ok => AttestationPerformed::Ok {
            device_type: attested_device_type,
            machine_id,
            device_id,
        },
        Outcome::Error => AttestationPerformed::Error {
            device_type: attested_device_type,
            machine_id,
            device_id,
        },
    });

    response
}

#[cfg(test)]
mod tests {

    use carbide_instrument::testing::{MetricsCapture, capture_logs};
    use carbide_redfish::libredfish::conv::IntoModel;
    use carbide_test_support::value_scenarios;

    use super::EvidenceCollectionNextAction::{Cancel, Fail, Retry, Wait};
    use super::*;

    const METRIC_NAME: &str = "carbide_spdm_evidence_collection_unexpected_task_states_total";

    fn certificate_response() -> serde_json::Value {
        serde_json::json!({
            "@odata.id": "/redfish/v1/Chassis/HGX_ERoT_GPU_0/Certificates/CertChain",
            "Id": "CertChain",
            "Name": "HGX_ERoT_GPU_0 Certificate Chain",
            "CertificateString": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
            "CertificateType": "PEMchain",
            "CertificateUsageTypes": ["Device"],
            "SPDM": {"SlotId": 0},
        })
    }

    #[test]
    fn a_driver_certificate_is_stored_as_libredfish_stored_it() {
        let libredfish: libredfish::model::component_integrity::CaCertificate =
            serde_json::from_value(certificate_response()).expect("libredfish certificate");
        let drivers: Certificate =
            serde_json::from_value(certificate_response()).expect("nv-redfish certificate");
        assert_eq!(
            serde_json::to_value(ca_certificate_model(&drivers).expect("complete certificate"))
                .expect("serializable"),
            serde_json::to_value(libredfish.into_model()).expect("serializable"),
        );
    }

    #[test]
    fn a_certificate_missing_a_field_libredfish_required_is_invalid() {
        for field in [
            "CertificateString",
            "CertificateType",
            "CertificateUsageTypes",
            "SPDM",
        ] {
            let mut response = certificate_response();
            response.as_object_mut().expect("object").remove(field);
            let certificate: Certificate =
                serde_json::from_value(response).expect("nv-redfish certificate");
            assert!(
                matches!(
                    ca_certificate_model(&certificate),
                    Err(PlatformError::InvalidResponse { .. })
                ),
                "{field}"
            );
        }
    }

    #[derive(Debug)]
    struct TaskStateCase {
        task_state: Option<TaskState>,
        retry_count: i32,
        time_in_state: chrono::Duration,
    }

    #[derive(Debug, PartialEq)]
    struct TaskStateObservation {
        log_count: usize,
        level: Option<tracing::Level>,
        event_name: Option<String>,
        metric_name: Option<String>,
        task_state: Option<String>,
        next_action: Option<String>,
        machine_id: Option<String>,
        device_id: Option<String>,
        task_id: Option<String>,
        retry_count: Option<String>,
        error: Option<String>,
        counter_delta: f64,
    }

    fn observe_task_state(
        input: TaskStateCase,
    ) -> (EvidenceCollectionNextAction, TaskStateObservation) {
        const MACHINE_ID: &str = "00000000-0000-0000-0000-000000000001";
        const DEVICE_ID: &str = "GPU-1";
        const TASK_ID: &str = "task-1";
        const ERROR: &str = "task failed";

        let task_state = match classify_evidence_collection_task_state(input.task_state.as_ref()) {
            EvidenceCollectionTaskStateClass::Unexpected(task_state) => Some(task_state),
            EvidenceCollectionTaskStateClass::InProgress => None,
        };
        // Exercise the production decision before checking its log and metric labels.
        let next_action = EvidenceCollectionNextAction::for_retry(
            input.task_state.as_ref(),
            input.retry_count,
            input.time_in_state,
        );
        let metrics = MetricsCapture::owned();
        let logs = capture_logs(|| {
            if let Some(task_state) = task_state {
                metrics
                    .instrumentation()
                    .emit(SpdmEvidenceCollectionTaskStateUnexpected {
                        task_state,
                        next_action,
                        machine_id: MACHINE_ID.to_string(),
                        device_id: DEVICE_ID.to_string(),
                        task_id: TASK_ID.to_string(),
                        retry_count: input.retry_count,
                        error: ERROR.to_string(),
                    });
            }
        });
        let counter_delta = match task_state {
            Some(task_state) => {
                let task_state = task_state.label_value();
                let next_action = next_action.label_value();
                metrics.counter_delta(
                    METRIC_NAME,
                    &[
                        ("task_state", task_state.as_str()),
                        ("next_action", next_action.as_str()),
                    ],
                )
            }
            None => 0.0,
        };
        let log = logs.first();

        let observation = TaskStateObservation {
            log_count: logs.len(),
            level: log.map(|log| log.level),
            event_name: log
                .and_then(|log| log.field("event_name"))
                .map(str::to_string),
            metric_name: log
                .and_then(|log| log.field("metric_name"))
                .map(str::to_string),
            task_state: log
                .and_then(|log| log.field("task_state"))
                .map(str::to_string),
            next_action: log
                .and_then(|log| log.field("next_action"))
                .map(str::to_string),
            machine_id: log
                .and_then(|log| log.field("machine_id"))
                .map(str::to_string),
            device_id: log
                .and_then(|log| log.field("device_id"))
                .map(str::to_string),
            task_id: log.and_then(|log| log.field("task_id")).map(str::to_string),
            retry_count: log
                .and_then(|log| log.field("retry_count"))
                .map(str::to_string),
            error: log.and_then(|log| log.field("error")).map(str::to_string),
            counter_delta,
        };
        (next_action, observation)
    }

    fn no_event() -> TaskStateObservation {
        TaskStateObservation {
            log_count: 0,
            level: None,
            event_name: None,
            metric_name: None,
            task_state: None,
            next_action: None,
            machine_id: None,
            device_id: None,
            task_id: None,
            retry_count: None,
            error: None,
            counter_delta: 0.0,
        }
    }

    fn emitted(task_state: &str, next_action: &str, retry_count: i32) -> TaskStateObservation {
        TaskStateObservation {
            log_count: 1,
            level: Some(tracing::Level::ERROR),
            event_name: Some("spdm_evidence_collection_task_state_unexpected".to_string()),
            metric_name: Some(METRIC_NAME.to_string()),
            task_state: Some(task_state.to_string()),
            next_action: Some(next_action.to_string()),
            machine_id: Some("00000000-0000-0000-0000-000000000001".to_string()),
            device_id: Some("GPU-1".to_string()),
            task_id: Some("task-1".to_string()),
            retry_count: Some(retry_count.to_string()),
            error: Some("task failed".to_string()),
            counter_delta: 1.0,
        }
    }

    #[test]
    fn evidence_collection_task_states_log_and_count_when_unexpected() {
        // Exercise the exact deadline and its nearest earlier instant without sleeping.
        let at_timeout = EVIDENCE_COLLECTION_POLL_TIMEOUT;
        let before_timeout = at_timeout - chrono::Duration::nanoseconds(1);

        value_scenarios!(
            run = observe_task_state;
            "normal states do not emit" {
                TaskStateCase { task_state: Some(TaskState::New), retry_count: 0, time_in_state: before_timeout } => (Wait, no_event()),
                TaskStateCase { task_state: Some(TaskState::Starting), retry_count: 0, time_in_state: before_timeout } => (Wait, no_event()),
                TaskStateCase { task_state: Some(TaskState::Running), retry_count: 0, time_in_state: before_timeout } => (Wait, no_event()),
            }
            "a running task reaches cancellation at the deadline, even with no retries left" {
                TaskStateCase { task_state: Some(TaskState::Running), retry_count: 5, time_in_state: at_timeout } => (Cancel, no_event()),
            }
            "unexpected states retry only after stopping" {
                TaskStateCase { task_state: Some(TaskState::Suspended), retry_count: 4, time_in_state: before_timeout } => (Wait, emitted("suspended", "wait", 4)),
                TaskStateCase { task_state: Some(TaskState::Interrupted), retry_count: 4, time_in_state: before_timeout } => (Wait, emitted("interrupted", "wait", 4)),
                TaskStateCase { task_state: Some(TaskState::Pending), retry_count: 4, time_in_state: before_timeout } => (Wait, emitted("pending", "wait", 4)),
                TaskStateCase { task_state: Some(TaskState::Stopping), retry_count: 4, time_in_state: before_timeout } => (Wait, emitted("stopping", "wait", 4)),
                TaskStateCase { task_state: Some(TaskState::Killed), retry_count: 4, time_in_state: before_timeout } => (Retry, emitted("killed", "retry", 4)),
                TaskStateCase { task_state: Some(TaskState::Exception), retry_count: 4, time_in_state: at_timeout } => (Retry, emitted("exception", "retry", 4)),
                TaskStateCase { task_state: Some(TaskState::Service), retry_count: 4, time_in_state: before_timeout } => (Wait, emitted("service", "wait", 4)),
                TaskStateCase { task_state: Some(TaskState::Cancelling), retry_count: 4, time_in_state: before_timeout } => (Wait, emitted("cancelling", "wait", 4)),
                TaskStateCase { task_state: Some(TaskState::Cancelled), retry_count: 4, time_in_state: before_timeout } => (Retry, emitted("cancelled", "retry", 4)),
                TaskStateCase { task_state: None, retry_count: 4, time_in_state: before_timeout } => (Wait, emitted("missing", "wait", 4)),
            }
            "an exhausted retry budget still waits for a nonterminal task before the deadline" {
                TaskStateCase { task_state: Some(TaskState::Suspended), retry_count: 5, time_in_state: before_timeout } => (Wait, emitted("suspended", "wait", 5)),
            }
            "failure is observable" {
                TaskStateCase { task_state: Some(TaskState::Exception), retry_count: 5, time_in_state: at_timeout } => (Fail, emitted("exception", "fail", 5)),
            }
            "cancellation is observable" {
                TaskStateCase { task_state: Some(TaskState::Cancelling), retry_count: 0, time_in_state: at_timeout } => (Cancel, emitted("cancelling", "cancel", 0)),
            }
        );
    }
}
