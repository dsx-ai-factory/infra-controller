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

use std::collections::HashSet;
use std::sync::Arc;

use bmc_backend::BackendBmc;
use bmc_platform::PlatformError;
use carbide_redfish::state_handler::state_handler_platform_error as platform_error;
use carbide_uuid::machine::MachineId;
use chrono::{DateTime, SubsecRound, Utc};
use config_version::ConfigVersion;
use db::TransactionVending as _;
use db::db_read::PgPoolReader;
use itertools::Itertools;
use model::attestation::profile::{
    AttesterSelectionMode, ProfileResolution, SelectionOutcome, UnsatisfiedRequirement,
};
use model::attestation::spdm::{
    SpdmAttestationState, SpdmAttestationStatus, SpdmDeviceAttestation,
    SpdmDeviceAttestationDetails,
};
use model::attestation_message::WhatChanged;
use model::attestation_scheduling::{AttestationScheduling, SchedulingDecision, SchedulingOutcome};
use model::bmc_info::BmcInfo;
use model::machine::{
    CleanupContext, CleanupState, FailureCause, FailureDetails, FailureSource, MachineState,
    ManagedHostState, ManagedHostStateSnapshot, StateMachineArea,
};
use nv_redfish::component_integrity::ComponentIntegrityType;
use nv_redfish::schema::component_integrity::ComponentIntegrity;
use regex::Regex;
use sqlx::PgPool;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::context::MachineStateHandlerContextObjects;
use crate::handler::{MachineStateHandlerServices, waiting_for_cleanup_state};

/// Which lookup supplied the profile.
///
/// A label rather than context because the outcome is the same either way: a
/// class re-keyed by changed BMC reporting (§5.2) drops onto the fallback and
/// keeps reporting `Scheduled`, so without this dimension nothing distinguishes
/// a machine attesting what its operator asked for from one attesting whatever
/// `any` allows.
#[derive(Clone, Copy, Debug, Eq, PartialEq, carbide_instrument::LabelValue)]
enum ProfileSource {
    /// The machine's own hardware class had a profile.
    Class,
    /// Its class had none, so the reserved `any` profile applied.
    AnyFallback,
    /// No profile was selected, including when an attester override supplied the selection.
    Unprofiled,
}

impl ProfileSource {
    /// `used_any_fallback` is false both when the class supplied the profile
    /// and when nothing did, so it cannot separate the three on its own.
    /// `profile_version` can: every path that applies a profile records the
    /// revision that decided.
    fn of(decision: &SchedulingDecision) -> Self {
        match (&decision.profile_version, decision.used_any_fallback) {
            (None, _) => Self::Unprofiled,
            (Some(_), true) => Self::AnyFallback,
            (Some(_), false) => Self::Class,
        }
    }
}

/// One scheduling attempt, in the terms the trigger response reports.
#[derive(Debug)]
pub struct SchedulingResult {
    /// The selection's decision. `used_any_fallback` and `profile_version` let
    /// an operator reading a surprising outcome tell whether a policy was
    /// written for this hardware or inherited, and which revision decided.
    pub decision: SchedulingDecision,
    /// The `started_at` written on every device row this call scheduled,
    /// absent when it scheduled none. Every device in the job shares it.
    pub started_at: Option<DateTime<Utc>>,
    /// The persisted job, absent when this attempt scheduled no devices.
    pub job_id: Option<uuid::Uuid>,
    pub devices_scheduled: u64,
    /// IDs scheduled in this job, in ascending order; empty when no job was created.
    pub attester_ids: Vec<String>,
}

impl SchedulingResult {
    fn emit_scheduling_event(
        &self,
        instrumentation: &carbide_instrument::Instrumentation,
        machine_id: MachineId,
    ) {
        // Count scheduling attempts for both API and managed-host triggers.
        instrumentation.emit(AttestationScheduled {
            outcome: self.decision.outcome,
            machine_id,
            profile_source: ProfileSource::of(&self.decision),
            hardware_class: self.decision.hardware_class.clone().unwrap_or_default(),
            profile_version: self.decision.profile_version.clone(),
            devices_scheduled: self.devices_scheduled,
        });
    }

    /// The decision as the machine stores it, for the health report to build
    /// coverage alerts from.
    fn recorded_decision(
        &self,
        unsatisfied: Option<UnsatisfiedRequirement>,
        overridden: bool,
    ) -> AttestationScheduling {
        AttestationScheduling {
            decision: self.decision.clone(),
            unsatisfied,
            // The attesters the override selected are the ones this attempt
            // put in scope, which is what the report needs back.
            attester_override: overridden.then(|| self.attester_ids.clone()),
            job_id: self.job_id,
        }
    }
}

/// Selected BMC components and the policy decision, before any work is scheduled.
pub struct MachineAttesterSelection {
    /// The policy decision, before any attestation work is scheduled.
    pub decision: SchedulingDecision,
    /// Which operator-authored requirement the eligible attesters left
    /// unsatisfied, for the two outcomes that report one.
    unsatisfied: Option<UnsatisfiedRequirement>,
    /// Whether an operator's attester override replaced the profile. False
    /// for every lifecycle attempt.
    is_override: bool,
    /// Eligible components selected by the resolved profile or attester override.
    pub attesters: Vec<Arc<ComponentIntegrity>>,
}

impl MachineAttesterSelection {
    /// A settled answer reached before any profile applied.
    fn unprofiled(outcome: SchedulingOutcome, hardware_class: Option<String>) -> Self {
        Self {
            decision: SchedulingDecision {
                outcome,
                hardware_class,
                used_any_fallback: false,
                profile_version: None,
            },
            unsatisfied: None,
            is_override: false,
            attesters: Vec::new(),
        }
    }
}

/// Counted by outcome so a site accumulating unprofiled hardware, or a profile
/// nothing satisfies, shows up on a graph rather than only in logs, and by
/// which lookup supplied the profile so a fleet sliding onto the `any` fallback
/// does too.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "attestation_scheduled",
    metric_name = "carbide_attestation_scheduling_total",
    component = "machine-controller",
    log = info,
    metric = counter,
    message = "SPDM attestation scheduling finished",
    describe = "Number of SPDM attestation scheduling attempts, by outcome and which lookup supplied the profile"
)]
struct AttestationScheduled {
    #[label]
    outcome: SchedulingOutcome,
    #[label]
    profile_source: ProfileSource,
    #[context]
    machine_id: MachineId,
    #[context]
    hardware_class: String,
    /// The profile revision used to select the job's devices. Work rows retain
    /// their results, but do not store the profile revision.
    #[context]
    profile_version: Option<String>,
    #[context]
    devices_scheduled: u64,
}

/// Schedules SPDM attestation for a machine, writing one work row per selected attester.
///
/// Every device row in the job records an external trigger origin.
/// Scheduling attempts are recorded through the supplied instrumentation.
///
/// `attester_id_regexes`, when not empty, is an attester override: it replaces
/// profile selection for this request, including when no profile exists or its
/// mode is `NONE`. An attester matches if any of them matches. Only eligible
/// devices are matched, and no match creates no job. The stored profile is
/// unchanged.
///
/// `connect` is called only when selection requires the BMC. Building a client
/// authenticates against it, so taking a built one would contact every BMC whose
/// profile answers without it.
pub async fn trigger_attestation(
    db_pool: &PgPool,
    instrumentation: &carbide_instrument::Instrumentation,
    connect: impl AsyncFnOnce() -> Result<BackendBmc, StateHandlerError>,
    bmc_info: &BmcInfo,
    machine_id: &MachineId,
    redfish_timeout_duration: std::time::Duration,
    attester_id_regexes: &[Regex],
) -> Result<SchedulingResult, StateHandlerError> {
    // Choose the override before profile lookup can skip inventory discovery.
    // Both paths retain the caller's client-creation and per-read timeout policy.
    let selection = if attester_id_regexes.is_empty() {
        select_machine_attesters(
            db_pool,
            connect,
            bmc_info,
            machine_id,
            redfish_timeout_duration,
        )
        .await?
    } else {
        select_attesters_by_override(
            db_pool,
            connect,
            bmc_info,
            redfish_timeout_duration,
            attester_id_regexes,
        )
        .await?
    };
    // Record API-triggered work separately from managed-host lifecycle jobs.
    let (result, txn) = schedule(db_pool, selection, bmc_info, machine_id, false).await?;

    // API triggers have no machine transition to persist with the new job.
    txn.commit()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    result.emit_scheduling_event(instrumentation, *machine_id);

    Ok(result)
}

async fn schedule(
    db_pool: &PgPool,
    selection: MachineAttesterSelection,
    bmc_info: &BmcInfo,
    machine_id: &MachineId,
    triggered_by_mh_controller: bool,
) -> Result<(SchedulingResult, db::Transaction<'static>), StateHandlerError> {
    // Selection, including BMC discovery, has finished before this function
    // opens a write transaction, so slow Redfish reads do not hold one open.
    let mut attester_ids = selection
        .attesters
        .iter()
        .map(|attester| attester.id.clone())
        .collect_vec();
    attester_ids.sort();
    let settled = SchedulingResult {
        decision: selection.decision,
        started_at: None,
        job_id: None,
        devices_scheduled: 0,
        attester_ids,
    };

    // Every outcome is recorded, including the policy-only and empty-inventory
    // ones that create no job, so the transaction is not conditional on one.
    let mut txn = db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;

    // An override is one operator's request, not the machine's policy, so one
    // that selected nothing decided nothing and leaves the stored decision and
    // the alerts built from it untouched. The caller reports the outcome to the
    // operator who asked for it. This covers an empty BMC inventory as well as
    // patterns that matched none of it, so the only override this records is
    // one that selected attesters.
    if selection.is_override && selection.attesters.is_empty() {
        return Ok((settled, txn));
    }

    let result = if selection.attesters.is_empty() {
        settled
    } else {
        // Each scheduling attempt creates a separate job. Existing jobs retain
        // their evidence collection claims and results until completion and cleanup.
        // Truncated to what `timestamptz` stores, so the value reported back is
        // the one a caller finds on the rows rather than a sub-microsecond miss.
        let time_now = Utc::now().trunc_subsecs(6);
        let job_id = uuid::Uuid::new_v4();
        let device_attestations = selection
            .attesters
            .into_iter()
            .map(|x| from_component_integrity(x, machine_id, &time_now, bmc_info, &job_id))
            .collect_vec();

        // Origin belongs to the whole job, so all its device rows receive the same value.
        let records_inserted = db::attestation::spdm::insert_device_attestations(
            &mut txn,
            machine_id,
            device_attestations,
            &job_id,
            triggered_by_mh_controller,
        )
        .await?;

        SchedulingResult {
            started_at: Some(time_now),
            job_id: Some(job_id),
            devices_scheduled: records_inserted,
            ..settled
        }
    };

    // The managed-host trigger commits this transaction with its own state
    // transition, which takes this advisory through the history trigger before
    // locking the machine row. The writes below lock that row, so taking it
    // here keeps both orders the same. Manual triggers never persist machine
    // state or history, so their Machine writes serialize on the row alone.
    if triggered_by_mh_controller {
        db::machine::lock_machine_state_history(&mut txn, machine_id).await?;
    }

    // Latest decision only, written with the job it names so the two cannot
    // disagree.
    db::machine::set_attestation_scheduling(
        &mut txn,
        machine_id,
        &result.recorded_decision(selection.unsatisfied, selection.is_override),
    )
    .await?;

    // Built from the decision just written, because the outcomes that most
    // need reporting finish here with no job and so no later result to report
    // from. The devices this call scheduled have not finished, so they change
    // nothing the report says yet.
    let health_report = db::attestation::health::build_health_report(&mut txn, machine_id).await?;
    db::machine::update_attestation_health_report(&mut txn, machine_id, &health_report).await?;
    db::attestation::message::record(
        &mut txn,
        machine_id,
        WhatChanged::DecisionRecorded {
            job_id: result.job_id,
        },
        health_report.alerts,
    )
    .await?;

    // The caller commits the job with the state that records its ID when applicable.
    Ok((result, txn))
}

/// The lowest SPDM version this build attests, below which the responder is
/// not required to carry the measurement blocks scheduling asks for.
const MINIMUM_SPDM_VERSION: [u32; 3] = [1, 1, 0];

/// Reads a dotted numeric version, treating absent components as zero so
/// `1.1` compares equal to `1.1.0`.
///
/// `None` for anything else, which is not an error: BMCs report `unknown` and
/// `N/A` here, and a version nobody can read is no evidence that the responder
/// is too old.
fn parse_spdm_version(version: &str) -> Option<[u32; 3]> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.len() > 3 {
        return None;
    }
    let mut parsed = [0_u32; 3];
    for (slot, part) in parsed.iter_mut().zip(parts) {
        *slot = part.parse().ok()?;
    }
    Some(parsed)
}

/// The attesters a profile's patterns may select: those the BMC reports as
/// enabled, as speaking SPDM, and as speaking a version this build attests.
///
/// The version is compared rather than matched exactly, so a BMC reporting a
/// newer version than this build knew about still attests while one reporting
/// an older version does not. A version that does not parse is admitted, since
/// real BMCs report `unknown` here and dropping those would stop attesting
/// hardware that works. The version is not persisted.
fn eligible_attesters(components: &[Arc<ComponentIntegrity>]) -> Vec<&Arc<ComponentIntegrity>> {
    components
        .iter()
        .filter(|component| {
            component.component_integrity_enabled == Some(true)
                && component.component_integrity_type == ComponentIntegrityType::Spdm
        })
        .filter(|component| {
            let version = &component.component_integrity_type_version;
            match parse_spdm_version(version) {
                Some(reported) if reported < MINIMUM_SPDM_VERSION => {
                    tracing::warn!(
                        attester = %component.id,
                        %version,
                        "attester reports an SPDM version below the minimum; not attesting it"
                    );
                    false
                }
                Some(_) => true,
                None => {
                    tracing::warn!(
                        attester = %component.id,
                        %version,
                        "attester reports an unreadable SPDM version; attesting it anyway"
                    );
                    true
                }
            }
        })
        .collect()
}

fn from_component_integrity(
    integrity: Arc<ComponentIntegrity>,
    machine_id: &MachineId,
    time_now: &DateTime<Utc>,
    bmc_info: &BmcInfo,
    job_id: &uuid::Uuid,
) -> SpdmDeviceAttestation {
    let ca_certificate_link = integrity
        .spdm
        .as_ref()
        .and_then(|spdm| {
            spdm.identity_authentication
                .as_ref()
                .and_then(Option::as_ref)
        })
        .and_then(|identity| {
            identity
                .responder_authentication
                .as_ref()
                .and_then(Option::as_ref)
        })
        .and_then(|responder| responder.component_certificate.as_ref())
        .map(|certificate| certificate.id().to_string());

    let evidence_target = integrity
        .actions
        .as_ref()
        .and_then(|actions| actions.spdm_get_signed_measurements.as_ref())
        .map(|action| action.target.as_str().to_string());

    SpdmDeviceAttestation {
        machine_id: *machine_id,
        device_id: integrity.id.clone(),
        nonce: uuid::Uuid::new_v4(),
        bmc_info: bmc_info.clone(),
        state: SpdmAttestationState::FetchMetadata,
        state_version: ConfigVersion::initial(),
        state_outcome: None,
        metadata: None,
        ca_certificate_link,
        ca_certificate: None,
        evidence_target,
        evidence: None,
        evidence_collection_locked: false,
        job_id: *job_id,
        started_at: *time_now,
        cancellation_requested_at: None,
        cancellation_target: None,
        cancellation_cleanup_started_at: None,
        completed_at: None,
    }
}

/// A standing waiver lets the host's lifecycle continue past an attestation failure.
fn has_standing_waiver(mh_snapshot: &ManagedHostStateSnapshot) -> bool {
    mh_snapshot
        .host_snapshot
        .config
        .attestation_standing_waiver
        .is_some()
}

/// Continue past SPDM when selected attesters have passed or been cancelled, or
/// failed under a standing waiver, or attestation is disabled or selects no
/// work. The destination follows [`FailureDetails::source`] without scheduling
/// another attestation.
/// While waiting, fill an empty machine failure record from the lifecycle failure.
/// Accepted recovery clears the stored SPDM failure and preserves other failures.
pub(crate) async fn handle_spdm_attestation_failed_recovery(
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    host_machine_id: &MachineId,
    mh_snapshot: &ManagedHostStateSnapshot,
    details: &FailureDetails,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    // Select before opening a transaction because selection may contact the BMC.
    let selected_device_ids = if !ctx.services.site_config.spdm_enabled {
        Vec::new()
    } else {
        let selection =
            select_managed_host_attesters(ctx.services, mh_snapshot, host_machine_id).await?;
        selection
            .attesters
            .into_iter()
            .map(|attester| attester.id.clone())
            .collect_vec()
    };

    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    // Keep a terminal override stable until the recovery transition commits.
    db::attestation::spdm::lock_machine_attestations(
        &mut txn,
        host_machine_id,
        &selected_device_ids,
    )
    .await?;

    // Recovery and backfilling must use the current lifecycle and failure record.
    // Lock history first to match lifecycle persistence; Scout may have reported
    // a different failure while attester selection contacted the BMC.
    db::machine::lock_machine_state_history(&mut txn, host_machine_id).await?;
    db::machine::lock_by_id_for_update(&mut txn, host_machine_id).await?;
    let machine = db::machine::find_one(&mut txn, host_machine_id, Default::default())
        .await?
        .filter(|machine| machine.state.version == mh_snapshot.host_snapshot.state.version)
        .ok_or(StateHandlerError::IterationInvalidated {
            source_ref: std::panic::Location::caller(),
        })?;

    // Cancellation waives attestation; a pass satisfies it. Neither needs a new job.
    // Disabled attestation and an empty selection follow scheduling's skip path.
    let should_advance = selected_device_ids.is_empty()
        || match db::attestation::spdm::list_single_machine_attestation_status(
            &mut txn,
            host_machine_id,
            Some(&selected_device_ids),
        )
        .await?
        {
            SpdmAttestationStatus::Passed | SpdmAttestationStatus::Waived => true,
            SpdmAttestationStatus::Failed => has_standing_waiver(mh_snapshot),
            // Job results never produce the last two.
            SpdmAttestationStatus::InProgress
            | SpdmAttestationStatus::NotAttested
            | SpdmAttestationStatus::SpdmDisabled => false,
        };
    if !should_advance {
        // Keep already-failed hosts visible through the same machine API field.
        if machine.status.failure_details.cause == FailureCause::NoError {
            db::machine::update_failure_details(&machine, &mut txn, details.clone()).await?;
        }
        return Ok(StateHandlerOutcome::do_nothing().with_txn(txn));
    }

    // Use the same destinations as successful polling in the original lifecycle stage.
    let next_state = match &details.source {
        FailureSource::StateMachineArea(StateMachineArea::HostInit) => ManagedHostState::HostInit {
            machine_state: MachineState::WaitingForDiscovery,
        },
        FailureSource::StateMachineArea(StateMachineArea::AssignedInstance) => {
            waiting_for_cleanup_state(CleanupState::Init, CleanupContext::Deprovision)
        }
        FailureSource::StateMachineArea(StateMachineArea::MainFlow) => {
            ManagedHostState::StartAssignmentCycle
        }
        _ => return Ok(StateHandlerOutcome::do_nothing()),
    };
    // Otherwise the generic failure check would park the recovered host again.
    // Preserve any different failure reported since this SPDM failure was recorded.
    if matches!(
        machine.status.failure_details.cause,
        FailureCause::SpdmAttestationFailed { .. }
    ) {
        db::machine::clear_failure_details(host_machine_id, &mut txn).await?;
    }
    Ok(StateHandlerOutcome::transition(next_state).with_txn(txn))
}

pub(crate) async fn handle_spdm_trigger_state(
    services: &MachineStateHandlerServices,
    mh_snapshot: &mut ManagedHostStateSnapshot,
    host_machine_id: &MachineId,
    next_poll_state: impl FnOnce(uuid::Uuid) -> ManagedHostState,
    next_skip_state: ManagedHostState,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    // Create the BMC client only when the resolved profile requires collection.
    let selection = select_managed_host_attesters(services, mh_snapshot, host_machine_id).await?;
    let (result, txn) = schedule(
        &services.db_pool,
        selection,
        &mh_snapshot.host_snapshot.status.bmc_info,
        host_machine_id,
        true, // This job is part of the managed-host lifecycle.
    )
    .await?;
    result.emit_scheduling_event(&services.instrumentation, *host_machine_id);

    // Persist the job, the recorded decision and the polling state together; a
    // rejected transition rolls back all three. An empty selection records its
    // decision and advances without polling.
    let next_state = match result.job_id {
        Some(job_id) => next_poll_state(job_id),
        None => next_skip_state,
    };
    Ok(StateHandlerOutcome::transition(next_state).with_txn(txn))
}

pub(crate) async fn handle_spdm_poll_state(
    services: &MachineStateHandlerServices,
    mh_snapshot: &ManagedHostStateSnapshot,
    host_machine_id: &MachineId,
    job_id: &uuid::Uuid,
    failure_source: FailureSource,
    next_skip_state: ManagedHostState,
    restart_state: ManagedHostState,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let job_status =
        match db::attestation::spdm::get_attestation_job_status(&services.db_pool, job_id).await {
            Ok(status) => status,
            Err(db::DatabaseError::NotFoundError { .. }) => {
                tracing::info!(
                    machine_id = %host_machine_id,
                    %job_id,
                    "SPDM attestation job not found; restarting attestation"
                );
                return Ok(StateHandlerOutcome::transition(restart_state));
            }
            Err(error) => return Err(error.into()),
        };
    if job_status == SpdmAttestationStatus::InProgress {
        return Ok(StateHandlerOutcome::do_nothing());
    }

    // Recheck current membership before accepting a terminal job's results.
    let selection = select_managed_host_attesters(services, mh_snapshot, host_machine_id).await?;
    let mut txn = services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;

    // Retention can remove a job during Redfish discovery; restart in the caller's lifecycle stage.
    let job_attestations =
        match db::attestation::spdm::get_attestations_for_job_id(&mut txn, job_id).await {
            Ok(attestations) => attestations,
            Err(db::DatabaseError::NotFoundError { .. }) => {
                tracing::info!(
                    machine_id = %host_machine_id,
                    %job_id,
                    "SPDM attestation job not found; restarting attestation"
                );
                return Ok(StateHandlerOutcome::transition(restart_state).with_txn(txn));
            }
            Err(error) => return Err(error.into()),
        };
    let job_device_ids = job_attestations
        .into_iter()
        .map(|attester| attester.device_id)
        .collect_vec();
    let job_devices = job_device_ids.iter().collect::<HashSet<_>>();
    let selected_devices = selection
        .attesters
        .iter()
        .map(|attester| &attester.id)
        .collect::<HashSet<_>>();

    // Additions, removals, and an empty selection all invalidate the job's membership.
    // Restart for the new membership without changing the old job or its operator intent.
    if selected_devices != job_devices {
        tracing::info!(
            machine_id = %host_machine_id,
            %job_id,
            "SPDM attester selection changed; retiring job and restarting attestation"
        );
        return Ok(StateHandlerOutcome::transition(restart_state).with_txn(txn));
    }
    // Serialise cancellation updates with accepting these results into the lifecycle.
    db::attestation::spdm::lock_machine_attestations(&mut txn, host_machine_id, &job_device_ids)
        .await?;
    // A finished job alone does not settle newer attestations for its devices.
    let attestation_status = db::attestation::spdm::list_single_machine_attestation_status(
        &mut txn,
        host_machine_id,
        Some(&job_device_ids),
    )
    .await?;

    match attestation_status {
        SpdmAttestationStatus::Passed | SpdmAttestationStatus::Waived => {
            Ok(StateHandlerOutcome::transition(next_skip_state).with_txn(txn))
        }
        SpdmAttestationStatus::Failed if has_standing_waiver(mh_snapshot) => {
            Ok(StateHandlerOutcome::transition(next_skip_state).with_txn(txn))
        }
        SpdmAttestationStatus::Failed => {
            // Use the same job devices and latest revisions as the machine status.
            let attestation_states = db::attestation::spdm::get_latest_attestations_for_machine_id(
                &mut txn,
                host_machine_id,
                &job_device_ids,
            )
            .await?;
            let details = FailureDetails {
                cause: FailureCause::SpdmAttestationFailed {
                    err: attestation_states
                        .iter()
                        .filter_map(SpdmDeviceAttestationDetails::get_failure_cause)
                        .fold(String::new(), |mut accum, cause| {
                            accum.push_str(&cause);
                            accum.push_str(". ");
                            accum
                        }),
                },
                failed_at: Utc::now(),
                source: failure_source,
            };
            // A Scout report during BMC selection does not change the lifecycle version.
            // Preserve that failure for the next snapshot, keeping the history-first lock order.
            db::machine::lock_machine_state_history(&mut txn, host_machine_id).await?;
            db::machine::lock_by_id_for_update(&mut txn, host_machine_id).await?;
            let machine = db::machine::find_one(&mut txn, host_machine_id, Default::default())
                .await?
                .filter(|machine| machine.status.failure_details.cause == FailureCause::NoError)
                .ok_or(StateHandlerError::IterationInvalidated {
                    source_ref: std::panic::Location::caller(),
                })?;
            db::machine::update_failure_details(&machine, &mut txn, details.clone()).await?;
            Ok(StateHandlerOutcome::transition(ManagedHostState::Failed {
                details,
                retry_count: 0,
                machine_id: *host_machine_id,
            })
            .with_txn(txn))
        }
        // Job results never produce the last two.
        SpdmAttestationStatus::InProgress
        | SpdmAttestationStatus::NotAttested
        | SpdmAttestationStatus::SpdmDisabled => Ok(StateHandlerOutcome::do_nothing()),
    }
}

/// Applies the managed-host budget to profile lookup, authentication and inventory together.
async fn select_managed_host_attesters(
    services: &MachineStateHandlerServices,
    mh_snapshot: &ManagedHostStateSnapshot,
    host_machine_id: &MachineId,
) -> Result<MachineAttesterSelection, StateHandlerError> {
    let timeout = services
        .site_config
        .machine_state_controller
        .spdm_attester_selection_timeout;
    // One timer covers every prerequisite and read, without restarting between phases.
    // Expiry leaves the lifecycle and job unchanged so a later iteration can retry.
    tokio::time::timeout(
        timeout,
        select_machine_attesters(
            &services.db_pool,
            async || services.connect_bmc(&mh_snapshot.host_snapshot).await,
            &mh_snapshot.host_snapshot.status.bmc_info,
            host_machine_id,
            timeout,
        ),
    )
    .await
    .map_err(|_| {
        StateHandlerError::GenericError(eyre::eyre!(
            "SPDM attester selection timed out after {timeout:?}"
        ))
    })?
}

/// Resolves the machine's profile and selects eligible BMC components without scheduling work.
/// Calls `connect` only when the profile requires BMC inventory, bounds each Redfish
/// read by `redfish_timeout_duration`, and propagates database or BMC errors.
pub async fn select_machine_attesters(
    db_pool: &PgPool,
    connect: impl AsyncFnOnce() -> Result<BackendBmc, StateHandlerError>,
    bmc_info: &BmcInfo,
    machine_id: &MachineId,
    redfish_timeout_duration: std::time::Duration,
) -> Result<MachineAttesterSelection, StateHandlerError> {
    let bmc_address = bmc_info
        .ip_addr()
        .map_err(StateHandlerError::GenericError)?;

    let recorded_class = db::explored_endpoints::lookup_hardware_class_by_ip(bmc_address, db_pool)
        .await?
        .flatten();

    let resolution = db::attestation_profile::resolve(
        &mut PgPoolReader::from(db_pool.clone()),
        recorded_class.as_deref(),
    )
    .await?;
    let (profile, used_any_fallback) = match resolution {
        ProfileResolution::Resolved {
            profile,
            used_any_fallback,
        } => (profile, used_any_fallback),
        ProfileResolution::ClassNotRecorded => {
            return Ok(MachineAttesterSelection::unprofiled(
                SchedulingOutcome::ClassNotRecorded,
                recorded_class,
            ));
        }
        ProfileResolution::NoProfile => {
            return Ok(MachineAttesterSelection::unprofiled(
                SchedulingOutcome::NoProfile,
                recorded_class,
            ));
        }
    };

    let hardware_class = recorded_class.as_deref().unwrap_or_default();
    let profile_version = profile.version.to_string();
    let settled = |outcome| MachineAttesterSelection {
        decision: SchedulingDecision {
            outcome,
            hardware_class: recorded_class.clone(),
            used_any_fallback,
            profile_version: Some(profile_version.clone()),
        },
        unsatisfied: None,
        is_override: false,
        attesters: Vec::new(),
    };
    let selection = &profile.policy_document.selection;

    // NONE is answered from the profile alone, so the BMC is never contacted.
    if selection.mode == AttesterSelectionMode::None {
        return Ok(settled(SchedulingOutcome::AttestationDisabled));
    }

    // Profile-only outcomes return above without authenticating against the BMC.
    let Some(component_integrities) =
        discover_component_integrities(connect, redfish_timeout_duration).await?
    else {
        return Ok(settled(SchedulingOutcome::NoAttestersFound));
    };

    let eligible = eligible_attesters(&component_integrities);
    let eligible_ids = eligible.iter().map(|c| c.id.as_str()).collect_vec();

    let (selected, outcome, unsatisfied_requirement) = match selection.evaluate(&eligible_ids) {
        SelectionOutcome::Scheduled(selected) => (selected, SchedulingOutcome::Scheduled, None),
        SelectionOutcome::PartiallySatisfied {
            selected,
            unsatisfied,
        } => {
            tracing::warn!(
                %machine_id,
                %hardware_class,
                ?unsatisfied,
                reported = ?eligible_ids,
                "allowlist patterns matched no eligible attester; attesting what matched"
            );
            (
                selected,
                SchedulingOutcome::PartiallySatisfied,
                Some(UnsatisfiedRequirement::AllowlistPatterns(unsatisfied)),
            )
        }
        SelectionOutcome::AttestationDisabled => {
            return Ok(settled(SchedulingOutcome::AttestationDisabled));
        }
        SelectionOutcome::NoAttestersFound => {
            return Ok(settled(SchedulingOutcome::NoAttestersFound));
        }
        SelectionOutcome::PolicyMatchedNothing(requirement) => {
            tracing::warn!(
                %machine_id,
                %hardware_class,
                ?requirement,
                reported = ?eligible_ids,
                "attestation profile matched no eligible attester"
            );
            return Ok(MachineAttesterSelection {
                unsatisfied: Some(requirement),
                ..settled(SchedulingOutcome::PolicyMatchedNothing)
            });
        }
    };

    // Return owned components so callers can use the selection after the BMC response is dropped.
    let attesters = eligible
        .into_iter()
        .filter(|component| selected.contains(&component.id))
        .cloned()
        .collect_vec();

    Ok(MachineAttesterSelection {
        unsatisfied: unsatisfied_requirement,
        attesters,
        ..settled(outcome)
    })
}

async fn select_attesters_by_override(
    db_pool: &PgPool,
    connect: impl AsyncFnOnce() -> Result<BackendBmc, StateHandlerError>,
    bmc_info: &BmcInfo,
    redfish_timeout_duration: std::time::Duration,
    regexes: &[Regex],
) -> Result<MachineAttesterSelection, StateHandlerError> {
    // Keep the recorded class for reporting, without resolving or requiring a profile.
    let bmc_address = bmc_info
        .ip_addr()
        .map_err(StateHandlerError::GenericError)?;
    let recorded_class = db::explored_endpoints::lookup_hardware_class_by_ip(bmc_address, db_pool)
        .await?
        .flatten();

    let mut selection =
        MachineAttesterSelection::unprofiled(SchedulingOutcome::NoAttestersFound, recorded_class);
    // Set before the early returns: every outcome this function reaches was
    // decided by the override, including one that selected nothing.
    selection.is_override = true;
    let Some(component_integrities) =
        discover_component_integrities(connect, redfish_timeout_duration).await?
    else {
        return Ok(selection);
    };

    // The override replaces profile rules only; device eligibility remains shared.
    let eligible = eligible_attesters(&component_integrities);
    if eligible.is_empty() {
        return Ok(selection);
    }
    selection.attesters = eligible
        .into_iter()
        .filter(|attester| regexes.iter().any(|regex| regex.is_match(&attester.id)))
        .cloned()
        .collect();
    selection.decision.outcome = if selection.attesters.is_empty() {
        SchedulingOutcome::AttesterOverrideMatchedNothing
    } else {
        SchedulingOutcome::AttesterOverrideScheduled
    };
    Ok(selection)
}

async fn discover_component_integrities(
    connect: impl AsyncFnOnce() -> Result<BackendBmc, StateHandlerError>,
    redfish_timeout_duration: std::time::Duration,
) -> Result<Option<Vec<Arc<ComponentIntegrity>>>, StateHandlerError> {
    // Share inventory discovery so attester overrides retain the same Redfish deadlines.
    let bmc = connect().await?;
    let attestation = match bmc.attestation().map_err(PlatformError::from) {
        Ok(attestation) => attestation,
        Err(PlatformError::Unsupported) => return Ok(None),
        Err(error) => return Err(platform_error("get component integrities", error)),
    };
    match tokio::time::timeout(redfish_timeout_duration, attestation.components()).await {
        Ok(Ok(components)) => Ok(Some(components)),
        Ok(Err(PlatformError::Unsupported)) => Ok(None),
        Ok(Err(error)) => Err(platform_error("get component integrities", error)),
        Err(_) => Err(StateHandlerError::GenericError(eyre::eyre!(
            "redfish get_component_integrities could not finish in {} seconds",
            redfish_timeout_duration.as_secs()
        ))),
    }
}

#[cfg(test)]
mod test {
    use carbide_test_support::value_scenarios;

    use super::*;

    fn attester(id: &str, version: &str) -> Arc<ComponentIntegrity> {
        Arc::new(
            serde_json::from_value(serde_json::json!({
                "@odata.id": format!("/redfish/v1/ComponentIntegrity/{id}"),
                "Id": id,
                "Name": id,
                "ComponentIntegrityEnabled": true,
                "ComponentIntegrityType": "SPDM",
                "ComponentIntegrityTypeVersion": version,
                "TargetComponentURI": "",
            }))
            .expect("valid ComponentIntegrity"),
        )
    }

    /// The version gate decides whether a root of trust is attested at all, so
    /// it has to reject responders this build cannot measure without rejecting
    /// the ones whose BMC simply does not report a number. Real BMCs answer
    /// `unknown` and `N/A` here, and dropping those would stop attesting
    /// working hardware.
    #[test]
    fn the_version_gate_rejects_older_spdm_but_admits_an_unreadable_version() {
        value_scenarios!(
            run = |version: &str| {
                let components = vec![attester("HGX_ERoT_GPU_0", version)];
                !eligible_attesters(&components).is_empty()
            };

            "the minimum this build attests is admitted" {
                "1.1.0" => true,
            }

            "a version above the minimum is admitted, so a newer BMC still attests" {
                "1.2.0" => true,
            }

            // The pre-existing exact match on "1.1.0" admitted neither of
            // these, and removing it outright admitted both.
            "a shorter form of the minimum is admitted, since the absent patch reads as zero" {
                "1.1" => true,
            }

            "an older version is rejected, whether or not it carries a patch component" {
                "1.0.0" => false,
                "1.0" => false,
            }

            "a version no one can read is admitted rather than silently dropped" {
                "unknown" => true,
                "N/A" => true,
                "" => true,
            }
        );
    }

    /// `used_any_fallback` is false both when the class supplied the profile
    /// and when nothing did, so reading it alone labelled `ClassNotRecorded`
    /// and `NoProfile` as a class profile an operator never wrote. Only the
    /// recorded version separates the three.
    #[test]
    fn an_outcome_that_selected_no_policy_is_not_labelled_as_a_class_profile() {
        value_scenarios!(
            run = |(profile_version, used_any_fallback): (Option<&str>, bool)| {
                // `of` reads only these two fields; the rest carry no meaning
                // here.
                ProfileSource::of(&SchedulingDecision {
                    outcome: SchedulingOutcome::Scheduled,
                    hardware_class: None,
                    used_any_fallback,
                    profile_version: profile_version.map(str::to_string),
                })
            };

            "a profile keyed to the machine's own class" {
                (Some("3"), false) => ProfileSource::Class,
            }

            "the reserved any profile" {
                (Some("3"), true) => ProfileSource::AnyFallback,
            }

            // ClassNotRecorded and NoProfile both return through
            // MachineAttesterSelection::unprofiled, which records no version.
            "neither lookup yielded a profile" {
                (None, false) => ProfileSource::Unprofiled,
            }
        );
    }

    /// The override is stored nowhere else, so the record is the only place the
    /// report can learn which attesters that attempt put in scope.
    #[test]
    fn a_recorded_decision_carries_the_override_that_replaced_the_profile() {
        let result = SchedulingResult {
            decision: SchedulingDecision {
                outcome: SchedulingOutcome::AttesterOverrideScheduled,
                hardware_class: Some("nvidia_dgx-h100".to_string()),
                used_any_fallback: false,
                profile_version: None,
            },
            started_at: None,
            job_id: None,
            devices_scheduled: 2,
            attester_ids: vec!["HGX_ERoT_GPU_0".to_string(), "HGX_ERoT_GPU_2".to_string()],
        };

        assert_eq!(
            result.recorded_decision(None, true).attester_override,
            Some(result.attester_ids.clone())
        );
        // A profile-selected attempt leaves the record free of one, so the
        // report resolves the profile for it as before.
        assert_eq!(
            result.recorded_decision(None, false).attester_override,
            None
        );
    }
}
