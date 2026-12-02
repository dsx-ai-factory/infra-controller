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
use ::rpc::forge::{self as rpc};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bmc_backend::BackendBmc;
use carbide_machine_controller::handler::attestation::{
    select_machine_attesters, trigger_attestation,
};
use carbide_uuid::machine::{MachineId, MachineType};
use db::ObjectFilter;
use itertools::Itertools;
use model::attestation::spdm as model_spdm;
use model::attestation_message::WhatChanged;
use model::attestation_scheduling::SchedulingOutcome;
use model::bmc_info::BmcInfo;
use model::machine::machine_search_config::MachineSearchConfig;
use regex::Regex;
use sqlx::PgPool;
use state_controller::state_handler::StateHandlerError;
use tokio::time as tt;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::CarbideError;
use crate::api::{Api, log_machine_id, log_request_data};
use crate::auth::AuthContext;
use crate::handlers::attestation_profile::updated_by;

pub(crate) async fn trigger_machine_attestation(
    api: &Api,
    request: Request<rpc::SpdmMachineAttestationTriggerRequest>,
) -> Result<Response<rpc::SpdmMachineAttestationTriggerResponse>, Status> {
    log_request_data(&request);

    // `spdm.enabled` decides whether the SPDM state controller is spawned at
    // all, so with it off there is nothing to process the rows this would
    // insert. Scheduling anyway strands the machine as permanently
    // "under attestation".
    if !api.runtime_config.spdm.enabled {
        return Err(CarbideError::UnavailableError(
            "SPDM attestation is disabled for this site, so no attestation \
             controller is running to carry the request out"
                .to_string(),
        )
        .into());
    }

    let request_payload = request.get_ref();
    let machine_id = request_payload.machine_id.ok_or_else(|| {
        Status::from(CarbideError::Internal {
            message: "No machine id supplied".to_string(),
        })
    })?;
    // Validate before any BMC access; callers other than the CLI can supply this field too.
    // The request carries at most one pattern; the override itself takes a list.
    let attester_id_regexes: Vec<Regex> = request_payload
        .attester_id_regex
        .as_deref()
        .map(|pattern| {
            if pattern.is_empty() {
                return Err(CarbideError::InvalidArgument(
                    "attester ID regex must not be empty".to_string(),
                ));
            }
            Regex::new(pattern).map_err(|error| {
                CarbideError::InvalidArgument(format!("invalid attester ID regex: {error}"))
            })
        })
        .transpose()?
        .into_iter()
        .collect();
    let redfish_timeout_duration =
        std::time::Duration::from_secs(request_payload.redfish_timeout_secs as u64);

    log_machine_id(&machine_id);

    let mut db_reader = api.db_reader();

    let machines = db::machine::find(
        &mut db_reader,
        ObjectFilter::List(&[machine_id]),
        MachineSearchConfig::default(),
    )
    .await?;
    let bmc_info = match machines.len() {
        0 => {
            return Err(Status::from(CarbideError::NotFoundError {
                kind: "machine",
                id: format!("{}", machine_id),
            }));
        }
        1 => &machines[0].status.bmc_info,
        _ => {
            return Err(Status::from(CarbideError::Internal {
                message: format!("Found more than one machine for machine id {}", machine_id),
            }));
        }
    };
    let bmc_ip_addr = bmc_info.ip_addr().map_err(|e| CarbideError::Internal {
        message: format!("{}", e),
    })?;

    let bmc_access_info =
        db::machine_interface::lookup_bmc_access_info(&mut db_reader, bmc_ip_addr, bmc_info.port)
            .await?;
    drop(db_reader);

    // Called only if selection needs BMC inventory: creating a client authenticates
    // against it, which profile-only outcomes report without.
    let connect = async || {
        let bmc_future = api.connect_bmc(&bmc_access_info);
        match tt::timeout(redfish_timeout_duration, bmc_future).await {
            Ok(bmc_result) => bmc_result.map_err(StateHandlerError::from),
            Err(_) => Err(StateHandlerError::GenericError(eyre::eyre!(
                "redfish creation could not finish in {} seconds",
                redfish_timeout_duration.as_secs()
            ))),
        }
    };

    let result = trigger_attestation(
        api.pg_pool(),
        &api.instrumentation,
        connect,
        bmc_info,
        &machine_id,
        redfish_timeout_duration,
        &attester_id_regexes,
    )
    .await
    .map_err(|error| match error {
        // Reaching the BMC is the only external service this path calls, so
        // an operator gets the reachability mitigation that carries rather
        // than a generic attestation failure.
        StateHandlerError::ExternalServiceError(redfish) => {
            CarbideError::BmcConnection(redfish.to_string())
        }
        other => CarbideError::AttestationError(format!("trigger error: {other}")),
    })?;

    Ok(Response::new(rpc::SpdmMachineAttestationTriggerResponse {
        machine_id: Some(machine_id),
        devices_under_attestation: result.devices_scheduled as i32,
        resolved_hardware_class: result.decision.hardware_class.unwrap_or_default(),
        outcome: reported_outcome(result.decision.outcome).into(),
        used_any_fallback: result.decision.used_any_fallback,
        profile_version: result.decision.profile_version,
        started_at: result.started_at.map(Into::into),
        job_id: result.job_id.map(|job_id| ::rpc::common::Uuid {
            value: job_id.to_string(),
        }),
        attester_ids: result.attester_ids,
        attester_id_regex: request_payload.attester_id_regex.clone(),
    }))
}

/// Spelled out rather than derived, so adding an outcome fails to compile
/// until it has been given a wire value. Neither type is local to this crate,
/// so this cannot be a `From`.
fn reported_outcome(outcome: SchedulingOutcome) -> rpc::SpdmSchedulingOutcome {
    match outcome {
        SchedulingOutcome::Scheduled => rpc::SpdmSchedulingOutcome::Scheduled,
        SchedulingOutcome::PartiallySatisfied => rpc::SpdmSchedulingOutcome::PartiallySatisfied,
        SchedulingOutcome::AttestationDisabled => rpc::SpdmSchedulingOutcome::AttestationDisabled,
        SchedulingOutcome::NoAttestersFound => rpc::SpdmSchedulingOutcome::NoAttestersFound,
        SchedulingOutcome::PolicyMatchedNothing => rpc::SpdmSchedulingOutcome::PolicyMatchedNothing,
        SchedulingOutcome::ClassNotRecorded => rpc::SpdmSchedulingOutcome::ClassNotRecorded,
        SchedulingOutcome::NoProfile => rpc::SpdmSchedulingOutcome::NoProfile,
        SchedulingOutcome::AttesterOverrideMatchedNothing => {
            rpc::SpdmSchedulingOutcome::AttesterOverrideMatchedNothing
        }
        SchedulingOutcome::AttesterOverrideScheduled => {
            rpc::SpdmSchedulingOutcome::AttesterOverrideScheduled
        }
    }
}

pub(crate) async fn waive_attestation(
    api: &Api,
    request: Request<::rpc::Uuid>,
) -> Result<Response<()>, Status> {
    log_request_data(&request);
    require_spdm_enabled(api)?;

    let job_id: Uuid = Uuid::try_from(request.into_inner())
        .map_err(|e| CarbideError::InvalidArgument(e.to_string()))?;

    let mut txn = api.txn_begin().await?;
    // Record waiver intent while the SPDM controller cleans up evidence collection.
    let machine_ids = db::attestation::spdm::request_attestation_cancellation(
        &mut txn,
        &job_id,
        model_spdm::SpdmCancellationTarget::Waive,
    )
    .await?;
    for machine_id in machine_ids {
        let what_changed =
            db::attestation::message::job_end(&mut txn, &machine_id, &job_id).await?;
        republish_attestation_alerts(&mut txn, &[machine_id], what_changed).await?;
    }
    txn.commit().await?;

    Ok(Response::new(()))
}

/// Rebuilds each machine's attestation alerts from its stored results.
///
/// An override on a device that already finished leaves the SPDM controller
/// nothing to transition, so it never republishes. Without this the alerts
/// would keep reporting the result the operator just overrode until some
/// later attestation of that machine rebuilt them. A DPU is attested only
/// when an operator asks, so for one there may be no later attestation.
///
/// With `what_changed`, also records each machine's attestation message.
async fn republish_attestation_alerts(
    txn: &mut db::Transaction<'_>,
    machine_ids: &[MachineId],
    what_changed: Option<WhatChanged>,
) -> Result<(), db::DatabaseError> {
    for machine_id in machine_ids {
        let report = db::attestation::health::build_health_report(txn, machine_id).await?;
        db::machine::update_attestation_health_report(txn, machine_id, &report).await?;
        if let Some(what_changed) = &what_changed {
            db::attestation::message::record(txn, machine_id, what_changed.clone(), report.alerts)
                .await?;
        }
    }
    Ok(())
}

pub(crate) async fn fail_attestation(
    api: &Api,
    request: Request<::rpc::Uuid>,
) -> Result<Response<()>, Status> {
    log_request_data(&request);
    require_spdm_enabled(api)?;
    let job_id: Uuid = Uuid::try_from(request.into_inner())
        .map_err(|error| CarbideError::InvalidArgument(error.to_string()))?;

    // Terminal status reads apply this target directly; unfinished devices still need cleanup.
    let mut txn = api.txn_begin().await?;
    let machine_ids = db::attestation::spdm::request_attestation_cancellation(
        &mut txn,
        &job_id,
        model_spdm::SpdmCancellationTarget::Fail,
    )
    .await?;
    for machine_id in machine_ids {
        let what_changed =
            db::attestation::message::job_end(&mut txn, &machine_id, &job_id).await?;
        republish_attestation_alerts(&mut txn, &[machine_id], what_changed).await?;
    }
    txn.commit().await?;
    Ok(Response::new(()))
}

fn require_spdm_enabled(api: &Api) -> Result<(), CarbideError> {
    if api.runtime_config.spdm.enabled {
        Ok(())
    } else {
        Err(CarbideError::UnavailableError(
            "SPDM attestation is disabled for this site".to_string(),
        ))
    }
}

pub(crate) async fn set_attestation_standing_waiver(
    api: &Api,
    request: Request<rpc::SetAttestationStandingWaiverRequest>,
) -> Result<Response<rpc::AttestationStandingWaiver>, Status> {
    log_request_data(&request);
    require_spdm_enabled(api)?;

    let set_by = updated_by(request.extensions().get::<AuthContext>());
    let request = request.into_inner();
    let machine_id = request
        .machine_id
        .ok_or_else(|| CarbideError::InvalidArgument("machine_id is required".to_string()))?;
    if request.reason.trim().is_empty() {
        return Err(CarbideError::InvalidArgument("reason must not be empty".to_string()).into());
    }
    log_machine_id(&machine_id);

    let mut txn = api.txn_begin().await?;
    let waiver = db::machine::set_attestation_standing_waiver(
        &mut txn,
        &machine_id,
        &set_by,
        &request.reason,
    )
    .await?;
    republish_attestation_alerts(
        &mut txn,
        &[machine_id],
        Some(WhatChanged::StandingWaiverSet),
    )
    .await?;
    txn.commit().await?;

    Ok(Response::new(waiver.into()))
}

pub(crate) async fn clear_attestation_standing_waiver(
    api: &Api,
    request: Request<MachineId>,
) -> Result<Response<()>, Status> {
    log_request_data(&request);
    require_spdm_enabled(api)?;

    let machine_id = request.into_inner();
    log_machine_id(&machine_id);

    let mut txn = api.txn_begin().await?;
    db::machine::clear_attestation_standing_waiver(&mut txn, &machine_id).await?;
    republish_attestation_alerts(
        &mut txn,
        &[machine_id],
        Some(WhatChanged::StandingWaiverCleared),
    )
    .await?;
    txn.commit().await?;

    Ok(Response::new(()))
}

// Bind the cursor to the status search, matching machine-status pagination below.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AttestationJobPageToken {
    version: u8,
    after_job_id: Uuid,
    selector: i32,
}

pub(crate) async fn list_attestation(
    api: &Api,
    request: tonic::Request<rpc::SpdmListAttestationRequest>,
) -> Result<Response<rpc::SpdmListAttestationResponse>, Status> {
    log_request_data(&request);

    let request = request.into_inner();
    let request_selector = rpc::SpdmListAttestationRequestSelector::try_from(request.selector)
        .map_err(|_| CarbideError::InvalidArgument("invalid attestation selector".into()))?;

    let list_selector = match request_selector {
        rpc::SpdmListAttestationRequestSelector::SpdmListInProgress => {
            model_spdm::SpdmAttestationStatus::InProgress
        }
        rpc::SpdmListAttestationRequestSelector::SpdmListWaived => {
            model_spdm::SpdmAttestationStatus::Waived
        }
        rpc::SpdmListAttestationRequestSelector::SpdmListFailed => {
            model_spdm::SpdmAttestationStatus::Failed
        }
        rpc::SpdmListAttestationRequestSelector::SpdmListPassed => {
            model_spdm::SpdmAttestationStatus::Passed
        }
    };

    let cap = api.runtime_config.max_find_by_ids;
    if cap == 0 {
        return Err(CarbideError::Internal {
            message: "attestation job page limit must be positive".into(),
        }
        .into());
    }
    let page_size = if request.page_size == 0 {
        cap
    } else {
        request.page_size.min(cap)
    };
    // Validate continuations before opening a transaction. Page size is not part
    // of the cursor, so callers can change it without skipping matching jobs.
    let after_job_id = if request.page_token.is_empty() {
        None
    } else {
        let bytes = URL_SAFE_NO_PAD.decode(&request.page_token).map_err(|_| {
            CarbideError::InvalidArgument("invalid attestation job page token".into())
        })?;
        let token: AttestationJobPageToken = serde_json::from_slice(&bytes).map_err(|_| {
            CarbideError::InvalidArgument("invalid attestation job page token".into())
        })?;
        if token.version != 1 || token.selector != request.selector {
            return Err(CarbideError::InvalidArgument(
                "attestation job page token is incompatible with this search".into(),
            )
            .into());
        }
        Some(token.after_job_id)
    };

    // Read one extra matching job in the same query to determine continuation.
    let mut statuses = db::attestation::spdm::list_all_attestation_statuses(
        api.pg_pool(),
        list_selector,
        after_job_id,
        page_size,
    )
    .await?;

    let has_more = statuses.len() > page_size as usize;
    statuses.truncate(page_size as usize);
    let next_page_token = if let Some(last) = statuses.last().filter(|_| has_more) {
        let token = AttestationJobPageToken {
            version: 1,
            after_job_id: last.0,
            selector: request.selector,
        };
        let bytes = serde_json::to_vec(&token).map_err(|error| CarbideError::Internal {
            message: format!("failed to encode attestation job page token: {error}"),
        })?;
        URL_SAFE_NO_PAD.encode(bytes)
    } else {
        String::new()
    };
    Ok(Response::new(rpc::SpdmListAttestationResponse {
        statuses: statuses
            .into_iter()
            .map(
                |(job_id, status, machine_ids)| rpc::SpdmAttestationJobStatus {
                    job_id: Some(::rpc::common::Uuid {
                        value: job_id.to_string(),
                    }),
                    attestation_status: rpc::SpdmAttestationStatus::from(status).into(),
                    machine_ids,
                },
            )
            .collect(),
        next_page_token,
    }))
}

// The token carries only the cursor and filters, so page sizes can change without
// keeping server-side state. Versioning lets us reject incompatible encodings.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineAttestationPageToken {
    version: u8,
    after_machine_id: MachineId,
    attestation_status: Option<i32>,
    // Tokens without a machine type retain their original all-machine membership.
    #[serde(skip_serializing_if = "Option::is_none")]
    machine_type: Option<i32>,
}

pub(crate) async fn list_machine_attestation_statuses(
    api: &Api,
    request: Request<rpc::ListMachineAttestationStatusesRequest>,
) -> Result<Response<rpc::ListMachineAttestationStatusesResponse>, Status> {
    log_request_data(&request);
    let request = request.into_inner();
    match request
        .target
        .ok_or_else(|| Status::invalid_argument("provide a fleet or machine target"))?
    {
        rpc::list_machine_attestation_statuses_request::Target::Fleet(request) => {
            list_machine_predictions(api, request).await
        }
        rpc::list_machine_attestation_statuses_request::Target::Machine(request) => {
            assess_single_machine(api, request).await
        }
    }
}

/// The result of selecting current attesters, without scheduling attestation work.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AttesterSelectionStatus {
    /// All selection requirements were satisfied and at least one attester was selected.
    Selected,
    /// Some allowlist requirements matched nothing; status covers the selected subset.
    PartiallySatisfied,
    /// Site-wide SPDM or the resolved profile disables attestation.
    Disabled,
    /// The BMC offered no eligible attesters under the resolved policy.
    NoAttestersFound,
    /// The policy's requirements matched no eligible attesters.
    PolicyMatchedNothing,
    /// No hardware class was recorded and no `any` profile applied.
    ClassNotRecorded,
    /// Neither the recorded hardware class nor `any` supplied a profile.
    NoProfile,
}

/// A read-only assessment of the current selection and its latest stored results.
struct MachineAttestationAssessment {
    /// Aggregate for selected devices; absent when selection is empty or disabled.
    attestation_status: Option<model_spdm::SpdmAttestationStatus>,
    /// Whether selection was complete, partial, disabled, or unable to select attesters.
    attester_selection_status: AttesterSelectionStatus,
}

/// Selects current attesters and reads their latest results across all job origins.
/// Uses the same policy and inventory selection as scheduling and recovery, without
/// writing work rows or emitting scheduling events. Site-wide disablement returns
/// an empty selection without contacting the BMC. Selection finishes before opening
/// the status transaction; selected devices without results make it `InProgress`.
async fn assess_machine_attestation(
    db_pool: &PgPool,
    connect: impl AsyncFnOnce() -> Result<BackendBmc, StateHandlerError>,
    bmc_info: &BmcInfo,
    machine_id: &MachineId,
    redfish_timeout_duration: std::time::Duration,
    spdm_enabled: bool,
) -> Result<MachineAttestationAssessment, StateHandlerError> {
    // Disabled sites have no current attestation requirement to assess.
    if !spdm_enabled {
        return Ok(MachineAttestationAssessment {
            attestation_status: None,
            attester_selection_status: AttesterSelectionStatus::Disabled,
        });
    }
    let selection = select_machine_attesters(
        db_pool,
        connect,
        bmc_info,
        machine_id,
        redfish_timeout_duration,
    )
    .await?;
    let mut device_ids = selection
        .attesters
        .into_iter()
        .map(|attester| attester.id.clone())
        .collect_vec();
    device_ids.sort();
    device_ids.dedup();
    // An empty selection has a reason, but cannot supply a passed verdict.
    let attestation_status = if device_ids.is_empty() {
        None
    } else {
        let status = db::attestation::spdm::list_single_machine_attestation_status(
            db_pool,
            machine_id,
            Some(&device_ids),
        )
        .await?;
        Some(status)
    };
    // Selection success reports what was selected, without implying a job was scheduled.
    let attester_selection_status = match selection.decision.outcome {
        // Assessment uses profile selection; keep its statuses independent of trigger origin.
        SchedulingOutcome::Scheduled | SchedulingOutcome::AttesterOverrideScheduled => {
            AttesterSelectionStatus::Selected
        }
        SchedulingOutcome::PartiallySatisfied => AttesterSelectionStatus::PartiallySatisfied,
        SchedulingOutcome::AttestationDisabled => AttesterSelectionStatus::Disabled,
        SchedulingOutcome::NoAttestersFound => AttesterSelectionStatus::NoAttestersFound,
        SchedulingOutcome::PolicyMatchedNothing
        | SchedulingOutcome::AttesterOverrideMatchedNothing => {
            AttesterSelectionStatus::PolicyMatchedNothing
        }
        SchedulingOutcome::ClassNotRecorded => AttesterSelectionStatus::ClassNotRecorded,
        SchedulingOutcome::NoProfile => AttesterSelectionStatus::NoProfile,
    };
    Ok(MachineAttestationAssessment {
        attestation_status,
        attester_selection_status,
    })
}

async fn assess_single_machine(
    api: &Api,
    request: rpc::SpdmMachineAttestationMachineRequest,
) -> Result<Response<rpc::ListMachineAttestationStatusesResponse>, Status> {
    let machine_id = request
        .machine_id
        .ok_or_else(|| Status::invalid_argument("machine ID is required"))?;
    let timeout_secs = request.redfish_timeout_secs.unwrap_or(30);
    if timeout_secs == 0 {
        return Err(Status::invalid_argument("redfish timeout must be positive"));
    }
    let duration = std::time::Duration::from_secs(u64::from(timeout_secs));
    // Bound the complete assessment, including client creation and database reads.
    let assessment = tt::timeout(duration, async {
        let mut reader = api.db_reader();
        let machines = db::machine::find(
            &mut reader,
            ObjectFilter::List(&[machine_id]),
            MachineSearchConfig::default(),
        )
        .await?;
        let machine = machines
            .into_iter()
            .next()
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "machine",
                id: machine_id.to_string(),
            })?;
        drop(reader);
        let bmc_info = &machine.status.bmc_info;
        // Resolve credentials and authenticate only when selection requires the BMC.
        let connect = async || {
            let address = bmc_info
                .ip_addr()
                .map_err(StateHandlerError::GenericError)?;
            let mut reader = api.db_reader();
            let access =
                db::machine_interface::lookup_bmc_access_info(&mut reader, address, bmc_info.port)
                    .await?;
            drop(reader);
            api.connect_bmc(&access)
                .await
                .map_err(StateHandlerError::from)
        };
        assess_machine_attestation(
            api.pg_pool(),
            connect,
            bmc_info,
            &machine_id,
            duration,
            api.runtime_config.spdm.enabled,
        )
        .await
        .map_err(|error| match error {
            StateHandlerError::ExternalServiceError(redfish) => {
                CarbideError::BmcConnection(redfish.to_string())
            }
            StateHandlerError::DBError(error) => CarbideError::from(*error),
            StateHandlerError::TransactionError(error) => CarbideError::DBError(
                db::AnnotatedSqlxError::new("assess machine attestation", *error),
            ),
            other => CarbideError::AttestationError(format!("assessment error: {other}")),
        })
    })
    .await
    .map_err(|_| Status::deadline_exceeded("machine attestation assessment timed out"))??;
    let attester_selection_status = match assessment.attester_selection_status {
        AttesterSelectionStatus::Selected => rpc::SpdmAttesterSelectionStatus::Selected,
        AttesterSelectionStatus::PartiallySatisfied => {
            rpc::SpdmAttesterSelectionStatus::PartiallySatisfied
        }
        AttesterSelectionStatus::Disabled => rpc::SpdmAttesterSelectionStatus::Disabled,
        AttesterSelectionStatus::NoAttestersFound => {
            rpc::SpdmAttesterSelectionStatus::NoAttestersFound
        }
        AttesterSelectionStatus::PolicyMatchedNothing => {
            rpc::SpdmAttesterSelectionStatus::PolicyMatchedNothing
        }
        AttesterSelectionStatus::ClassNotRecorded => {
            rpc::SpdmAttesterSelectionStatus::ClassNotRecorded
        }
        AttesterSelectionStatus::NoProfile => rpc::SpdmAttesterSelectionStatus::NoProfile,
    };
    Ok(Response::new(rpc::ListMachineAttestationStatusesResponse {
        statuses: vec![rpc::SpdmMachineAttestationStatus {
            machine_id: Some(machine_id),
            attestation_status: assessment
                .attestation_status
                .map(|status| rpc::SpdmAttestationStatus::from(status).into()),
            attester_selection_status: Some(attester_selection_status.into()),
        }],
        next_page_token: String::new(),
    }))
}

async fn list_machine_predictions(
    api: &Api,
    request: rpc::SpdmMachineAttestationFleetRequest,
) -> Result<Response<rpc::ListMachineAttestationStatusesResponse>, Status> {
    // Presence matters: enum zero means in-progress, not an omitted filter.
    let status = request
        .attestation_status
        .map(|value| match rpc::SpdmAttestationStatus::try_from(value) {
            Ok(rpc::SpdmAttestationStatus::SpdmAttInProgress) => {
                Ok(model_spdm::SpdmAttestationStatus::InProgress)
            }
            Ok(rpc::SpdmAttestationStatus::SpdmAttWaived) => {
                Ok(model_spdm::SpdmAttestationStatus::Waived)
            }
            Ok(rpc::SpdmAttestationStatus::SpdmAttPassed) => {
                Ok(model_spdm::SpdmAttestationStatus::Passed)
            }
            Ok(rpc::SpdmAttestationStatus::SpdmAttFailed) => {
                Ok(model_spdm::SpdmAttestationStatus::Failed)
            }
            // Only attestation messages compute these.
            Ok(
                rpc::SpdmAttestationStatus::SpdmAttNotAttested
                | rpc::SpdmAttestationStatus::SpdmAttSpdmDisabled,
            )
            | Err(_) => Err(Status::invalid_argument("invalid attestation status")),
        })
        .transpose()?;
    // Machine inventory supports hosts and DPUs; other RPC machine types have no rows here.
    let machine_type = request
        .machine_type
        .map(|value| match rpc::MachineType::try_from(value) {
            Ok(rpc::MachineType::Host) => Ok(MachineType::Host),
            Ok(rpc::MachineType::Dpu) => Ok(MachineType::Dpu),
            _ => Err(CarbideError::InvalidArgument(
                "machine_type must be HOST or DPU".to_string(),
            )),
        })
        .transpose()?;
    let cap = api.runtime_config.max_find_by_ids;
    if cap == 0 {
        return Err(Status::internal(
            "machine attestation page limit must be positive",
        ));
    }
    let page_size = if request.page_size == 0 {
        cap
    } else {
        request.page_size.min(cap)
    };
    // A continuation resumes the same search; changing its filter could skip matches.
    let after_machine_id = if request.page_token.is_empty() {
        None
    } else {
        let bytes = URL_SAFE_NO_PAD
            .decode(&request.page_token)
            .map_err(|_| Status::invalid_argument("invalid machine attestation page token"))?;
        let token: MachineAttestationPageToken = serde_json::from_slice(&bytes)
            .map_err(|_| Status::invalid_argument("invalid machine attestation page token"))?;
        if token.version != 1
            || token.attestation_status != request.attestation_status
            || token.machine_type != request.machine_type
        {
            return Err(Status::invalid_argument(
                "machine attestation page token is incompatible with this search",
            ));
        }
        Some(token.after_machine_id)
    };
    // One statement computes matching statuses and reads one extra row for lookahead.
    let mut summaries = db::attestation::spdm::find_machine_attestation_statuses(
        api.pg_pool(),
        after_machine_id,
        status,
        machine_type,
        page_size,
    )
    .await?;
    let has_more = summaries.len() > page_size as usize;
    summaries.truncate(page_size as usize);
    let next_page_token = if let Some(last) = summaries.last().filter(|_| has_more) {
        let token = MachineAttestationPageToken {
            version: 1,
            after_machine_id: last.machine_id,
            attestation_status: request.attestation_status,
            machine_type: request.machine_type,
        };
        let bytes = serde_json::to_vec(&token).map_err(|error| {
            tracing::error!(%error, "failed to encode machine attestation page token");
            Status::internal("failed to encode machine attestation page token")
        })?;
        URL_SAFE_NO_PAD.encode(bytes)
    } else {
        String::new()
    };
    Ok(Response::new(rpc::ListMachineAttestationStatusesResponse {
        statuses: summaries
            .into_iter()
            .map(|summary| rpc::SpdmMachineAttestationStatus {
                machine_id: Some(summary.machine_id),
                attester_selection_status: None,
                attestation_status: summary
                    .attestation_status
                    .map(|status| rpc::SpdmAttestationStatus::from(status).into()),
            })
            .collect(),
        next_page_token,
    }))
}

pub(crate) async fn get_attestation(
    api: &Api,
    request: tonic::Request<::rpc::Uuid>,
) -> Result<Response<rpc::SpdmGetAttestationResponse>, Status> {
    log_request_data(&request);

    let job_id: Uuid = Uuid::try_from(request.into_inner())
        .map_err(|e| CarbideError::InvalidArgument(e.to_string()))?;

    let attestations_details =
        db::attestation::spdm::get_attestations_for_job_id(api.pg_pool(), &job_id).await?;

    Ok(Response::new(rpc::SpdmGetAttestationResponse {
        attestations_details: attestations_details
            .iter()
            .map(|elem| {
                std::convert::Into::<::rpc::forge::SpdmAttestationDetails>::into((*elem).clone())
            })
            .collect(),
    }))
}

#[cfg(feature = "linux-build")]
pub(crate) async fn attest_quote(
    api: &Api,
    request: Request<rpc::AttestQuoteRequest>,
) -> std::result::Result<Response<rpc::AttestQuoteResponse>, Status> {
    log_request_data(&request);

    let mut request = request.into_inner();

    // TODO: consider if this code can be turned into a templated function and reused
    // in bind_attest_key
    let machine_id: MachineId =
        crate::handlers::utils::convert_and_log_machine_id(request.machine_id.as_ref())?;

    let mut txn = api.txn_begin().await?;

    let ak_pub_bytes =
        match db::attestation::secret_ak_pub::get_by_secret(&mut txn, &request.credential).await? {
            Some(entry) => entry.ak_pub,
            None => {
                return Err(CarbideError::AttestQuoteError(
                    "no attestation key found for the provided credential".into(),
                )
                .into());
            }
        };

    // Make sure sure the signature can at least be verified
    // as valid or invalid. If it can't be verified in any
    // way at all, return an error.
    let signature_valid = crate::attestation::verify_signature(
        &ak_pub_bytes,
        &request.attestation,
        &request.signature,
    )
    .inspect_err(|e| {
        api.instrumentation
            .emit(crate::attestation::MeasuredBootVerificationFailed {
                cause: crate::attestation::MeasuredBootVerificationFailureCause::VerificationError,
                event_log: crate::attestation::event_log_to_string(&request.event_log),
                error: format!("PCR signature verification failed: {e}"),
            });
    })?;

    // Make sure we can verify the the PCR hash one way
    // or another. If it can't be, return an error.
    let pcr_hash_matches =
        crate::attestation::verify_pcr_hash(&request.attestation, &request.pcr_values)
            .inspect_err(|e| {
                api.instrumentation
                    .emit(crate::attestation::MeasuredBootVerificationFailed {
                    cause:
                        crate::attestation::MeasuredBootVerificationFailureCause::VerificationError,
                    event_log: crate::attestation::event_log_to_string(&request.event_log),
                    error: format!("PCR hash verification failed: {e}"),
                });
            })?;

    // And now pass on through the computed signature
    // validity and PCR hash match to see if execution can
    // continue (the event log goes with, since it will be
    // logged in the event of an invalid signature or PCR
    // hash mismatch).
    crate::attestation::verify_quote_state(
        &api.instrumentation,
        signature_valid,
        pcr_hash_matches,
        &request.event_log,
    )?;

    // If we've reached this point, we can now clean up
    // now ephemeral secret data from the database, and send
    // off the PCR values as a MeasurementReport.
    db::attestation::secret_ak_pub::delete(&mut txn, &request.credential).await?;

    let pcr_values: ::measured_boot::pcr::PcrRegisterValueVec = request
        .pcr_values
        .drain(..)
        .map(hex::encode)
        .collect::<Vec<String>>()
        .into();

    let report = db::measured_boot::report::new(&mut txn, machine_id, &pcr_values.0)
        .await
        .map_err(|error| attest_report_status(machine_id, error))?;

    // if the attestation was successful and enabled, we can now vend the certs
    // - get attestation result
    // - if enabled and not successful, send response without certs
    // - else send response with certs
    let attestation_failed = if api.runtime_config.attestation_enabled {
        !crate::attestation::has_passed_attestation(&mut txn, &machine_id, &report.report_id)
            .await?
    } else {
        false
    };

    txn.commit().await?;

    if attestation_failed {
        tracing::info!(
            machine_id = %machine_id,
            "Attestation failed; not vending any certificates",
        );
        return Ok(Response::new(rpc::AttestQuoteResponse {
            success: false,
            machine_certificate: None,
        }));
    }

    let id_str = machine_id.to_string();
    let certificate = if std::env::var("UNSUPPORTED_CERTIFICATE_PROVIDER").is_ok() {
        carbide_secrets::certificates::Certificate::default()
    } else {
        api.certificate_provider
            .get_certificate(id_str.as_str(), None, None)
            .await
            .map_err(|err| CarbideError::ClientCertificateError(err.to_string()))?
    };

    tracing::info!(
        machine_id = %machine_id,
        attestation_enabled = api.runtime_config.attestation_enabled,
        "Attestation succeeded; sending a certificate",
    );
    Ok(Response::new(rpc::AttestQuoteResponse {
        success: true,
        machine_certificate: Some(certificate.into()),
    }))
}

#[cfg(feature = "linux-build")]
fn attest_report_status(machine_id: MachineId, error: db::DatabaseError) -> Status {
    match error {
        db::DatabaseError::UnconfirmedMeasurementProfile { .. } => {
            CarbideError::AttestQuoteAborted(error.to_string()).into()
        }
        db::DatabaseError::Sqlx(error) => CarbideError::DBError(*error).into(),
        error => CarbideError::Internal {
            message: format!(
                "failed storing measurement report: (machine_id: {machine_id}, err: {error})"
            ),
        }
        .into(),
    }
}

#[cfg(not(feature = "linux-build"))]
#[allow(clippy::unused_async)]
pub(crate) async fn attest_quote(
    _api: &Api,
    _request: Request<rpc::AttestQuoteRequest>,
) -> std::result::Result<Response<rpc::AttestQuoteResponse>, Status> {
    unimplemented!()
}

#[cfg(test)]
mod tests {
    use super::{SchedulingOutcome, reported_outcome, rpc};

    #[cfg(feature = "linux-build")]
    #[test]
    fn attest_report_status_aborts_only_a_changed_profile() {
        use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
        use carbide_uuid::measured_boot::MeasurementSystemProfileId;

        let machine_id = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [0x79; 32],
            MachineType::Host,
        );
        let drift = db::DatabaseError::UnconfirmedMeasurementProfile {
            machine_id,
            expected: MeasurementSystemProfileId::new(),
            current: None,
        };
        let other = db::DatabaseError::FailedPrecondition("unrelated precondition".into());
        assert_eq!(
            super::attest_report_status(machine_id, drift).code(),
            tonic::Code::Aborted
        );
        assert_eq!(
            super::attest_report_status(machine_id, other).code(),
            tonic::Code::Internal
        );
        let database_error = db::DatabaseError::new("test query context", sqlx::Error::RowNotFound);
        let status = super::attest_report_status(machine_id, database_error);
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(status.message(), "internal database error");
    }

    /// One outcome is spelled twice: `LabelValue` snake-cases the variant for
    /// the metric, and protobuf screaming-cases it for the wire. Two derives,
    /// no common source, so renaming either side moves one spelling and
    /// leaves the other, and an operator reading a metric no longer finds the
    /// same word on the API.
    #[test]
    fn the_metric_label_and_the_wire_name_stay_one_vocabulary() {
        const PREFIX: &str = "SPDM_SCHEDULING_OUTCOME_";

        let covered = [
            SchedulingOutcome::Scheduled,
            SchedulingOutcome::PartiallySatisfied,
            SchedulingOutcome::AttestationDisabled,
            SchedulingOutcome::NoAttestersFound,
            SchedulingOutcome::PolicyMatchedNothing,
            SchedulingOutcome::ClassNotRecorded,
            SchedulingOutcome::NoProfile,
            SchedulingOutcome::AttesterOverrideMatchedNothing,
            SchedulingOutcome::AttesterOverrideScheduled,
        ]
        .map(|outcome| {
            let wire = reported_outcome(outcome);
            assert_eq!(
                carbide_instrument::LabelValue::label_value(&outcome).as_str(),
                wire.as_str_name()
                    .strip_prefix(PREFIX)
                    .expect("every value carries the enum prefix")
                    .to_lowercase(),
                "{outcome:?}"
            );
            wire
        });

        // An outcome added to the schema but never listed above would
        // otherwise go unchecked, since nothing here iterates the enum.
        // Reserved values leave gaps, so scan a fixed range instead of
        // stopping at the first value that does not decode.
        for value in 1..64 {
            if let Ok(wire) = rpc::SpdmSchedulingOutcome::try_from(value) {
                assert!(covered.contains(&wire), "{wire:?} is not covered above");
            }
        }
    }
}
