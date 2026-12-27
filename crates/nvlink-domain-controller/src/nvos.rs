/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! NVOS update of Domain member switches, submitted per member rack.
//!
//! Switches enter `WaitingForNVOSUpgrade` from the request posted by the
//! firmware step; this step drives the image update and desired-password
//! recovery, then publishes each switch's NVOS status for its controller.

use std::collections::BTreeMap;

use carbide_rack::firmware_object::rms_access_token_or_noauth;
use carbide_rack::firmware_update::load_switch_firmware_device_info;
use carbide_rack::rms_node_type::switch_node_identity_for_profile;
use carbide_secrets::credentials::CredentialKey;
use carbide_uuid::nvlink::NvLinkDomainId;
use carbide_uuid::rack::RackId;
use carbide_uuid::switch::SwitchId;
use component_manager::error::ComponentManagerError;
use component_manager::nv_switch_manager::SwitchPasswordRotationState;
use component_manager::{NvosUpdateManager, NvosUpdateRequest};
use db::{TransactionVending as _, switch as db_switch};
use model::nvlink_domain::{
    NvLinkDomain, NvLinkDomainSnapshot, nvlink_domain_maintenance_initiator,
};
use model::rack::{
    MaintenanceActivity, MaintenanceScope, NvosPasswordUpdateState, NvosUpdateJob, NvosUpdateState,
    NvosUpdateSwitchStatus, RackMaintenanceState, RackNvosUpdateRequest, RackPowerState,
    SwitchNvosUpdateState, SwitchNvosUpdateStatus,
};
use sqlx::PgConnection;
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::firmware::{
    Outcome, domain_profile, domain_source, error, generic, member_targets, requested_access_token,
    transition,
};
use crate::maintenance::{domain_scope, next_state_after_nvos};
use crate::{NvLinkDomainStateHandlerContext, NvLinkDomainStateHandlerServices};

pub(crate) async fn handle_nvos_update(
    state: &mut NvLinkDomainSnapshot,
    nvos_state: &NvosUpdateState,
    ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Outcome {
    let scope = domain_scope(state);
    if !scope.should_run(&MaintenanceActivity::NvosUpdate {
        config_json: String::new(),
    }) {
        return Ok(transition(next_state_after_nvos(&scope)));
    }
    match nvos_state {
        NvosUpdateState::Start => start(state, &scope, ctx).await,
        NvosUpdateState::WaitForComplete => wait_for_complete(state, &scope, ctx).await,
    }
}

/// After a successful update, bringup restarts compute hosts before fabric
/// configuration, as Rack ingestion does. Requested maintenance follows its
/// selected activities.
fn next_state_after_successful_nvos(
    state: &NvLinkDomainSnapshot,
    scope: &MaintenanceScope,
) -> RackMaintenanceState {
    if state.config.maintenance_requested.is_none() {
        RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PowerReset,
            restart_machine_ids: None,
        }
    } else {
        next_state_after_nvos(scope)
    }
}

/// A rack whose submission was rejected has no backend handle to poll.
fn is_submission_failure(job: &NvosUpdateJob) -> bool {
    job.job_id.is_none() && job.switches.is_empty() && job.status.as_deref() == Some("failed")
}

fn submission_failure(jobs: &BTreeMap<RackId, NvosUpdateJob>) -> String {
    let failures = jobs
        .iter()
        .filter(|(_, job)| is_submission_failure(job))
        .map(|(rack_id, job)| format!("{rack_id} ({})", job.firmware_id))
        .collect::<Vec<_>>();
    format!(
        "NVOS update submission failed for racks: [{}]",
        failures.join(", ")
    )
}

/// Whether a member switch of this Domain already waits for an NVOS image.
async fn switch_waiting_for_nvos(
    services: &NvLinkDomainStateHandlerServices,
    domain_id: &NvLinkDomainId,
    switch_ids: &[SwitchId],
) -> Result<bool, StateHandlerError> {
    if switch_ids.is_empty() {
        return Ok(false);
    }
    let initiator = nvlink_domain_maintenance_initiator(domain_id);
    let switches = db_switch::find_by(
        &services.db_pool,
        db::ObjectColumnFilter::List(db_switch::IdColumn, switch_ids),
    )
    .await?;
    Ok(switches.iter().any(|switch| {
        matches!(
            switch.controller_state.value,
            model::switch::SwitchControllerState::ReProvisioning {
                reprovisioning_state: model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
            }
        ) && switch
            .switch_reprovisioning_requested
            .as_ref()
            .is_some_and(|request| request.initiator == initiator)
    }))
}

async fn start(
    state: &mut NvLinkDomainSnapshot,
    scope: &MaintenanceScope,
    ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Outcome {
    let requested = scope.activities.iter().find_map(|activity| match activity {
        MaintenanceActivity::NvosUpdate { config_json } if !config_json.trim().is_empty() => {
            Some(config_json.clone())
        }
        _ => None,
    });
    if !scope.is_full_rack() && scope.switch_ids.is_empty() {
        return Ok(transition(next_state_after_nvos(scope)));
    }
    let Some(targets) = member_targets(state, scope, ctx.services).await? else {
        return Ok(StateHandlerOutcome::wait(
            "waiting for declared domain members before NVOS update".into(),
        ));
    };

    let mut sources = Vec::new();
    if targets.values().any(|rack| !rack.switch_ids.is_empty()) {
        match domain_source(&state.domain, requested.as_deref(), ctx.services).await? {
            Err(cause) => return Ok(error(cause)),
            Ok(Some((profile, config_json))) => {
                for (rack_id, rack) in &targets {
                    if !rack.switch_ids.is_empty() {
                        sources.push((rack_id, rack, profile.clone(), config_json.clone()));
                    }
                }
            }
            Ok(None) => {
                for (rack_id, rack) in &targets {
                    if switch_waiting_for_nvos(ctx.services, &state.domain.id, &rack.switch_ids)
                        .await?
                    {
                        return Ok(error(format!(
                            "domain rack profile firmware object is unavailable while a member switch in rack {rack_id} is waiting for NVOS update"
                        )));
                    }
                }
            }
        }
    }
    if sources.is_empty() {
        tracing::info!(
            domain_id = %state.domain.id,
            "No member rack has an NVOS source; skipping domain NVOS update"
        );
        return Ok(transition(next_state_after_nvos(scope)));
    }

    let Some(manager) = ctx.services.nvos_update_manager.clone() else {
        return Ok(error("RMS client not configured"));
    };
    // Load every token before submitting, so a missing one fails the Domain
    // before any rack job runs.
    let mut access_tokens = BTreeMap::new();
    for (rack_id, _, _, _) in &sources {
        let token = if requested.is_some() {
            match requested_access_token(rack_id, ctx.services).await {
                Ok(token) => token,
                Err(cause) => return Ok(error(cause)),
            }
        } else {
            rms_access_token_or_noauth(None)
        };
        access_tokens.insert((*rack_id).clone(), token);
    }

    // Check every rack before submitting, so a profile or inventory failure
    // cannot strand a job the backend already accepted for an earlier rack.
    let mut prepared = Vec::with_capacity(sources.len());
    for (rack_id, rack, profile, config_json) in sources {
        if let Err(e) = switch_node_identity_for_profile(&profile) {
            return Ok(error(e.to_string()));
        }
        let mut switches = Vec::with_capacity(rack.switch_ids.len());
        for switch_id in &rack.switch_ids {
            let switch = load_switch_firmware_device_info(
                &ctx.services.db_pool,
                ctx.services.credential_manager.as_ref(),
                switch_id,
            )
            .await
            .map_err(generic)?;
            if switch.os_ip.is_none()
                || switch.os_username.is_none()
                || switch.os_password.is_none()
            {
                return Err(generic(format!(
                    "switch {switch_id} has no NVOS endpoint or credentials for NVOS update"
                )));
            }
            switches.push(switch);
        }
        prepared.push((rack_id, rack, profile, config_json, switches));
    }

    let mut jobs = BTreeMap::new();
    let mut submitted_switch_ids = Vec::new();
    for (rack_id, rack, profile, config_json, switches) in prepared {
        tracing::info!(
            domain_id = %state.domain.id,
            %rack_id,
            switch_count = switches.len(),
            "Submitting domain NVOS update for member rack"
        );
        let result = manager
            .start_nvos_update(NvosUpdateRequest {
                rack_id,
                profile: &profile,
                config_json: &config_json,
                access_token: &access_tokens[rack_id],
                switches,
            })
            .await;
        match result {
            Ok(mut job) => {
                job.started_at.get_or_insert_with(chrono::Utc::now);
                job.request = nvos_request(state, rack_id, scope, &job, rack.switch_ids.clone());
                jobs.insert(rack_id.clone(), job);
                submitted_switch_ids.extend(rack.switch_ids.iter().copied());
            }
            // Nothing is running yet, so a transient failure can be retried.
            Err(
                ComponentManagerError::Internal(_)
                | ComponentManagerError::RejectedBeforeDispatch(_),
            ) if jobs.is_empty() => {
                return Err(generic(format!(
                    "NVOS update submission for rack {rack_id} failed; retrying"
                )));
            }
            Err(e) => {
                // Submitted racks keep running; coordinate them, then fail.
                tracing::warn!(
                    domain_id = %state.domain.id,
                    %rack_id,
                    error = %e,
                    "Domain NVOS update submission failed for member rack"
                );
                let now = chrono::Utc::now();
                let mut job = NvosUpdateJob {
                    firmware_id: format!("submission failed: {e}"),
                    status: Some("failed".into()),
                    started_at: Some(now),
                    completed_at: Some(now),
                    ..Default::default()
                };
                job.request = nvos_request(
                    state,
                    rack_id,
                    scope,
                    &NvosUpdateJob::default(),
                    rack.switch_ids.clone(),
                )
                .map(|request| RackNvosUpdateRequest {
                    failure: Some(format!("NVOS update submission failed: {e}")),
                    ..request
                });
                jobs.insert(rack_id.clone(), job);
                break;
            }
        }
    }

    let mut txn = ctx.services.db_pool.txn_begin().await?;
    db::nvlink_domain::lifecycle::lock_controller_state(&mut txn, state)
        .await?
        .check_applied()?;
    for switch_id in &submitted_switch_ids {
        db_switch::update_nvos_update_status(&mut txn, *switch_id, None).await?;
    }
    db::nvlink_domain::lifecycle::update_nvos_update_jobs(&mut txn, &state.domain.id, &jobs)
        .await?;
    let all_failed = submitted_switch_ids.is_empty();
    let cause = submission_failure(&jobs);
    state.nvos_update_jobs = jobs;
    if all_failed {
        return Ok(error(cause).with_txn(txn));
    }
    Ok(transition(RackMaintenanceState::NVOSUpdate {
        nvos_update: NvosUpdateState::WaitForComplete,
    })
    .with_txn(txn))
}

/// Records the request this rack job serves, so its result stays readable after
/// the Domain clears the request.
fn nvos_request(
    state: &NvLinkDomainSnapshot,
    rack_id: &RackId,
    scope: &MaintenanceScope,
    job: &NvosUpdateJob,
    switch_ids: Vec<SwitchId>,
) -> Option<RackNvosUpdateRequest> {
    let requested_at = scope.requested_at?;
    let firmware_job = state
        .firmware_upgrade_jobs
        .get(rack_id)
        .filter(|firmware_job| {
            scope.should_run(&MaintenanceActivity::FirmwareUpgrade {
                firmware_version: None,
                components: vec![],
                force_update: false,
            }) && firmware_job.started_at.is_some_and(|at| at >= requested_at)
        });
    Some(RackNvosUpdateRequest {
        target_version: firmware_job
            .and_then(|firmware_job| firmware_job.firmware_id.clone())
            .or_else(|| (!job.firmware_id.is_empty()).then(|| job.firmware_id.clone())),
        requested_at,
        switch_ids,
        firmware: firmware_job.is_some(),
        skipped: false,
        failure: None,
    })
}

async fn job_switch_id(
    txn: &mut PgConnection,
    rack_id: &RackId,
    switch: &NvosUpdateSwitchStatus,
) -> Result<Option<SwitchId>, StateHandlerError> {
    if !switch.node_id.is_empty() {
        return Ok(switch.node_id.parse().ok());
    }
    let Ok(mac) = switch.mac.parse::<mac_address::MacAddress>() else {
        return Ok(None);
    };
    Ok(db_switch::find_ids(
        txn,
        model::switch::SwitchSearchFilter {
            bmc_mac: Some(mac),
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        },
    )
    .await?
    .first()
    .copied())
}

fn switch_status(job: &NvosUpdateJob, switch: &NvosUpdateSwitchStatus) -> SwitchNvosUpdateStatus {
    let image_terminal = matches!(switch.status.as_str(), "completed" | "failed");
    let status = match (&switch.password_update, switch.status.as_str()) {
        (NvosPasswordUpdateState::Failed { cause, .. }, _) if image_terminal => {
            SwitchNvosUpdateState::Failed {
                cause: format!("NVOS password recovery failed: {cause}"),
            }
        }
        (NvosPasswordUpdateState::Completed, "completed") => SwitchNvosUpdateState::Completed,
        (NvosPasswordUpdateState::Completed, "failed") => SwitchNvosUpdateState::Failed {
            cause: switch
                .error_message
                .clone()
                .unwrap_or_else(|| format!("RMS reported NVOS failure for {}", switch.mac)),
        },
        _ => SwitchNvosUpdateState::InProgress,
    };
    SwitchNvosUpdateStatus {
        task_id: switch
            .job_id
            .clone()
            .or_else(|| job.job_id.clone())
            .unwrap_or_else(|| "unknown".to_string()),
        firmware_id: job.firmware_id.clone(),
        image_filename: job.image_filename.clone(),
        status,
        started_at: job.started_at,
        ended_at: (image_terminal && switch.password_update.is_terminal()).then(chrono::Utc::now),
    }
}

/// Polls one rack job and advances desired-password recovery once every image
/// is terminal. Returns the job with every switch's progress so far, and the
/// transient errors that stopped some of it; those switches are retried on the
/// next iteration. A recovery that cannot succeed is recorded on its switch.
async fn poll_rack(
    domain: &NvLinkDomain,
    rack_id: &RackId,
    job: &NvosUpdateJob,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<(NvosUpdateJob, Vec<String>), StateHandlerError> {
    let manager = services
        .nvos_update_manager
        .as_deref()
        .ok_or_else(|| generic("RMS client not configured"))?;
    let mut job = match manager.get_nvos_update_status(job).await {
        Ok(job) => job,
        Err(e) => {
            return Ok((
                job.clone(),
                vec![format!("rack {rack_id}: NVOS status poll failed: {e}")],
            ));
        }
    };
    let images_terminal = job
        .all_switches()
        .all(|switch| matches!(switch.status.as_str(), "completed" | "failed"));
    if !images_terminal {
        return Ok((job, Vec::new()));
    }
    let profile = match domain_profile(domain, services).await {
        Ok(profile) => profile,
        Err(e) => {
            return Ok((
                job,
                vec![format!(
                    "rack {rack_id}: domain rack profile lookup failed: {e}"
                )],
            ));
        }
    };
    let mut errors = Vec::new();
    for switch in job.all_switches_mut() {
        let Some(profile) = profile.as_ref() else {
            if !switch.password_update.is_terminal() {
                switch.password_update = NvosPasswordUpdateState::Failed {
                    job_id: None,
                    cause: format!(
                        "domain rack profile is missing or unknown; cannot recover NVOS credentials on rack {rack_id}"
                    ),
                };
            }
            continue;
        };
        match switch.password_update.clone() {
            NvosPasswordUpdateState::Completed | NvosPasswordUpdateState::Failed { .. } => {}
            NvosPasswordUpdateState::InProgress { job_id } => {
                match manager.get_nvos_password_update_status(&job_id).await {
                    Ok(SwitchPasswordRotationState::Completed) => {
                        switch.password_update = NvosPasswordUpdateState::Completed;
                    }
                    Ok(SwitchPasswordRotationState::Pending) => {}
                    Ok(SwitchPasswordRotationState::Failed) => {
                        switch.password_update = NvosPasswordUpdateState::Failed {
                            cause: format!(
                                "NVOS password recovery job {job_id} failed for switch {}",
                                switch.node_id
                            ),
                            job_id: Some(job_id),
                        };
                    }
                    Ok(
                        SwitchPasswordRotationState::NotFound
                        | SwitchPasswordRotationState::Unknown,
                    ) => switch.password_update = NvosPasswordUpdateState::NotStarted,
                    Err(e) => errors.push(format!(
                        "switch {}: NVOS password recovery poll failed: {e}",
                        switch.node_id
                    )),
                }
            }
            NvosPasswordUpdateState::NotStarted => {
                match start_password_recovery(rack_id, profile, switch, manager, services).await {
                    Ok(Ok(job_id)) => {
                        switch.password_update = NvosPasswordUpdateState::InProgress { job_id };
                    }
                    Ok(Err(cause)) => {
                        switch.password_update = NvosPasswordUpdateState::Failed {
                            job_id: None,
                            cause,
                        };
                    }
                    Err(e) => errors.push(format!("switch {}: {e}", switch.node_id)),
                }
            }
        }
    }
    if job
        .all_switches()
        .any(|switch| switch.password_update != NvosPasswordUpdateState::Completed)
    {
        job.status = Some("in_progress".into());
        job.completed_at = None;
    }
    Ok((job, errors))
}

/// Submits desired-password recovery for one switch. The outer error is
/// transient; the inner one means recovery cannot be submitted for this switch.
async fn start_password_recovery(
    rack_id: &RackId,
    profile: &model::rack_type::RackProfile,
    switch: &NvosUpdateSwitchStatus,
    manager: &dyn NvosUpdateManager,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<Result<String, String>, String> {
    let switch_id: SwitchId = match switch.node_id.parse() {
        Ok(id) => id,
        Err(e) => return Ok(Err(format!("invalid switch ID in NVOS job: {e}"))),
    };
    let bmc_mac = match switch.mac.parse() {
        Ok(mac) => mac,
        Err(e) => return Ok(Err(format!("invalid switch MAC in NVOS job: {e}"))),
    };
    let nvos_ip = match switch.nvos_ip.parse() {
        Ok(ip) => ip,
        Err(e) => return Ok(Err(format!("invalid NVOS IP in NVOS job: {e}"))),
    };
    let credentials = services
        .credential_manager
        .get_credentials(&CredentialKey::SwitchNvosAdmin {
            bmc_mac_address: bmc_mac,
        })
        .await
        .map_err(|e| format!("desired NVOS credential lookup failed: {e}"))?
        .ok_or_else(|| format!("switch {switch_id} has no desired NVOS credentials"))?;
    manager
        .start_nvos_password_update(rack_id, profile, &switch_id, nvos_ip, &credentials)
        .await
        .map(Ok)
        .map_err(|e| format!("NVOS password recovery submission failed: {e}"))
}

async fn wait_for_complete(
    state: &mut NvLinkDomainSnapshot,
    scope: &MaintenanceScope,
    ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Outcome {
    if state.nvos_update_jobs.is_empty() {
        return Ok(StateHandlerOutcome::wait(
            "nvos update: no job recorded yet".into(),
        ));
    }
    if ctx.services.nvos_update_manager.is_none() {
        return Ok(error("RMS client not configured"));
    }

    // Every rack's progress is kept, so an error polling one rack does not
    // discard handles another rack's backend already accepted.
    let mut jobs = BTreeMap::new();
    let mut poll_errors = Vec::new();
    for (rack_id, job) in &state.nvos_update_jobs {
        if is_submission_failure(job) {
            jobs.insert(rack_id.clone(), job.clone());
            continue;
        }
        let (job, errors) = poll_rack(&state.domain, rack_id, job, ctx.services).await?;
        jobs.insert(rack_id.clone(), job);
        poll_errors.extend(errors);
    }

    let mut txn = ctx.services.db_pool.txn_begin().await?;
    db::nvlink_domain::lifecycle::lock_controller_state(&mut txn, state)
        .await?
        .check_applied()?;
    for (rack_id, job) in jobs.iter().filter(|(_, job)| !is_submission_failure(job)) {
        for switch in &job.switches {
            match job_switch_id(&mut txn, rack_id, switch).await? {
                Some(switch_id) => {
                    let status = switch_status(job, switch);
                    db_switch::update_nvos_update_status(&mut txn, switch_id, Some(&status))
                        .await?;
                }
                None => tracing::error!(
                    mac_address = %switch.mac,
                    "switch not found in database for NVOS update",
                ),
            }
        }
    }
    db::nvlink_domain::lifecycle::update_nvos_update_jobs(&mut txn, &state.domain.id, &jobs)
        .await?;

    if !poll_errors.is_empty() {
        state.nvos_update_jobs = jobs;
        return Ok(StateHandlerOutcome::wait(format!(
            "nvos update: retrying after errors: {}",
            poll_errors.join("; ")
        ))
        .with_txn(txn));
    }

    let switches = jobs
        .values()
        .filter(|job| !is_submission_failure(job))
        .flat_map(|job| job.all_switches())
        .collect::<Vec<_>>();
    let total = switches.len();
    let completed = switches.iter().filter(|s| s.status == "completed").count();
    let terminal = switches
        .iter()
        .filter(|s| matches!(s.status.as_str(), "completed" | "failed"))
        .count();
    let recovery_settled = switches
        .iter()
        .filter(|s| s.password_update.is_terminal())
        .count();
    let mut recovery_failures = switches
        .iter()
        .filter_map(|s| match &s.password_update {
            NvosPasswordUpdateState::Failed { cause, .. } => Some(cause.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    recovery_failures.sort();
    let mut failed = switches
        .iter()
        .filter(|s| s.status == "failed")
        .map(|s| {
            if s.node_id.is_empty() {
                format!("MAC {}", s.mac)
            } else {
                s.node_id.clone()
            }
        })
        .collect::<Vec<_>>();
    failed.sort();

    let outcome = if terminal < total {
        StateHandlerOutcome::wait(format!(
            "nvos update: {completed}/{total} switches completed"
        ))
    } else if recovery_settled < total {
        StateHandlerOutcome::wait(format!(
            "nvos password recovery: {recovery_settled}/{total} switches settled"
        ))
    } else if !recovery_failures.is_empty() {
        error(format!(
            "NVOS password recovery failed: {}",
            recovery_failures.join("; ")
        ))
    } else if !failed.is_empty() {
        error(format!(
            "NVOS update failed: {}/{total} switches failed; failed switches: [{}]",
            failed.len(),
            failed.join(", ")
        ))
    } else if jobs.values().any(is_submission_failure) {
        error(submission_failure(&jobs))
    } else {
        let next = if total > 0 {
            next_state_after_successful_nvos(state, scope)
        } else {
            next_state_after_nvos(scope)
        };
        tracing::info!(
            domain_id = %state.domain.id,
            completed_switch_count = completed,
            next_state = %next,
            "Domain NVOS update complete"
        );
        transition(next)
    };
    state.nvos_update_jobs = jobs;
    Ok(outcome.with_txn(txn))
}
