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
use component_manager::NvosUpdateRequest;
use component_manager::error::ComponentManagerError;
use component_manager::nv_switch_manager::SwitchPasswordRotationState;
use db::{TransactionVending as _, switch as db_switch};
use model::nvlink_domain::{NvLinkDomainSnapshot, nvlink_domain_maintenance_initiator};
use model::rack::{
    MaintenanceActivity, MaintenanceScope, NvosPasswordUpdateState, NvosUpdateJob, NvosUpdateState,
    NvosUpdateSwitchStatus, RackMaintenanceState, RackPowerState, SwitchNvosUpdateState,
    SwitchNvosUpdateStatus,
};
use sqlx::PgConnection;
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::firmware::{
    Outcome, error, generic, member_targets, rack_profile, rack_source, requested_access_token,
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
    for (rack_id, rack) in &targets {
        if rack.switch_ids.is_empty() {
            continue;
        }
        match rack_source(rack_id, requested.as_deref(), ctx.services).await? {
            Err(cause) => return Ok(error(cause)),
            Ok(Some((profile, config_json))) => sources.push((rack_id, rack, profile, config_json)),
            Ok(None) => {
                if switch_waiting_for_nvos(ctx.services, &state.domain.id, &rack.switch_ids).await?
                {
                    return Ok(error(format!(
                        "rack {rack_id} profile firmware object is unavailable while a member switch is waiting for NVOS update"
                    )));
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
                jobs.insert(
                    rack_id.clone(),
                    NvosUpdateJob {
                        firmware_id: format!("submission failed: {e}"),
                        status: Some("failed".into()),
                        started_at: Some(now),
                        completed_at: Some(now),
                        ..Default::default()
                    },
                );
                break;
            }
        }
    }

    let mut txn = ctx.services.db_pool.txn_begin().await?;
    db::nvlink_domain::lifecycle::lock_snapshot(&mut txn, state)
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
    let recovered = switch.password_update == NvosPasswordUpdateState::Completed;
    let status = match (recovered, switch.status.as_str()) {
        (true, "completed") => SwitchNvosUpdateState::Completed,
        (true, "failed") => SwitchNvosUpdateState::Failed {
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
        ended_at: (recovered && matches!(switch.status.as_str(), "completed" | "failed"))
            .then(chrono::Utc::now),
    }
}

/// Polls one rack job and advances desired-password recovery once every image
/// is terminal. Returns a recovery failure, if the backend reported one.
async fn poll_rack(
    rack_id: &RackId,
    job: &NvosUpdateJob,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<Result<NvosUpdateJob, (NvosUpdateJob, String)>, StateHandlerError> {
    let manager = services
        .nvos_update_manager
        .as_deref()
        .ok_or_else(|| generic("RMS client not configured"))?;
    let mut job = manager.get_nvos_update_status(job).await.map_err(generic)?;
    let images_terminal = job
        .all_switches()
        .all(|switch| matches!(switch.status.as_str(), "completed" | "failed"));
    if !images_terminal {
        return Ok(Ok(job));
    }
    let Some(profile) = rack_profile(rack_id, services).await? else {
        return Ok(Err((
            job,
            format!(
                "rack {rack_id} profile is missing or unknown; cannot recover NVOS credentials"
            ),
        )));
    };
    let mut failure = None;
    for switch in job.all_switches_mut() {
        match switch.password_update.clone() {
            NvosPasswordUpdateState::Completed => continue,
            NvosPasswordUpdateState::InProgress { job_id } => {
                switch.password_update = match manager
                    .get_nvos_password_update_status(&job_id)
                    .await
                    .map_err(generic)?
                {
                    SwitchPasswordRotationState::Completed => NvosPasswordUpdateState::Completed,
                    SwitchPasswordRotationState::Pending => {
                        NvosPasswordUpdateState::InProgress { job_id }
                    }
                    SwitchPasswordRotationState::Failed => {
                        failure = Some(format!(
                            "NVOS password recovery job {job_id} failed for switch {}",
                            switch.node_id
                        ));
                        break;
                    }
                    SwitchPasswordRotationState::NotFound
                    | SwitchPasswordRotationState::Unknown => NvosPasswordUpdateState::NotStarted,
                };
                continue;
            }
            NvosPasswordUpdateState::NotStarted => {}
        }
        let switch_id: SwitchId = switch
            .node_id
            .parse()
            .map_err(|e| generic(format!("invalid switch ID in NVOS job: {e}")))?;
        let bmc_mac = switch
            .mac
            .parse()
            .map_err(|e| generic(format!("invalid switch MAC in NVOS job: {e}")))?;
        let nvos_ip = switch
            .nvos_ip
            .parse()
            .map_err(|e| generic(format!("invalid NVOS IP in NVOS job: {e}")))?;
        let credentials = services
            .credential_manager
            .get_credentials(&CredentialKey::SwitchNvosAdmin {
                bmc_mac_address: bmc_mac,
            })
            .await
            .map_err(generic)?
            .ok_or_else(|| {
                generic(format!(
                    "switch {switch_id} has no desired NVOS credentials"
                ))
            })?;
        let job_id = manager
            .start_nvos_password_update(rack_id, &profile, &switch_id, nvos_ip, &credentials)
            .await
            .map_err(generic)?;
        switch.password_update = NvosPasswordUpdateState::InProgress { job_id };
    }
    if let Some(cause) = failure {
        return Ok(Err((job, cause)));
    }
    if job
        .all_switches()
        .any(|switch| switch.password_update != NvosPasswordUpdateState::Completed)
    {
        job.status = Some("in_progress".into());
        job.completed_at = None;
    }
    Ok(Ok(job))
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

    let mut jobs = BTreeMap::new();
    let mut recovery_failure = None;
    for (rack_id, job) in &state.nvos_update_jobs {
        if is_submission_failure(job) {
            jobs.insert(rack_id.clone(), job.clone());
            continue;
        }
        match poll_rack(rack_id, job, ctx.services).await? {
            Ok(job) => {
                jobs.insert(rack_id.clone(), job);
            }
            Err((job, cause)) => {
                jobs.insert(rack_id.clone(), job);
                recovery_failure.get_or_insert(cause);
            }
        }
    }

    let mut txn = ctx.services.db_pool.txn_begin().await?;
    db::nvlink_domain::lifecycle::lock_snapshot(&mut txn, state)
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

    if let Some(cause) = recovery_failure {
        state.nvos_update_jobs = jobs;
        return Ok(error(cause).with_txn(txn));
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
    let recovered = switches
        .iter()
        .filter(|s| s.password_update == NvosPasswordUpdateState::Completed)
        .count();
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
    } else if recovered < total {
        StateHandlerOutcome::wait(format!(
            "nvos password recovery: {recovered}/{total} switches completed"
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
