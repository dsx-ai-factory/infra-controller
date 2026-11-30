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

//! BIOS configuration: applying the platform settings, waiting for the BMC
//! work they start, and PollingBiosSetup escalation.

use std::collections::HashMap;
use std::str::FromStr;

use bmc_backend::{BackendBmc, idrac_job};
use bmc_platform::{OperationStatus, PlatformError, PowerState, ResetType, VendorJobId};
use carbide_redfish::boot_interface::BootInterfaceTarget;
use carbide_redfish::libredfish::error::state_handler_redfish_error as redfish_error;
use carbide_redfish::state_handler::state_handler_platform_error as platform_error;
use carbide_uuid::machine::AsMachineId;
use chrono::{DateTime, Utc};
use eyre::eyre;
use futures_util::FutureExt;
use health_report::{HealthProbeAlert, HealthProbeId, HealthReport, HealthReportApplyMode};
use libredfish::model::service_root::RedfishVendor;
use libredfish::{BiosProfileVendor, Redfish, RedfishError};
use model::machine::bios_settings::{
    BiosAttributes, BiosReadout, BiosSettingStatus, BiosSettingsGeneration, bios_setting_statuses,
    nico_owned_bios_settings,
};
use model::machine::{
    BiosConfigInfo, BiosConfigState, HostMachine, ManagedHostState, ManagedHostStateSnapshot,
    PowerState as ExpectedPowerState,
};
use state_controller::db_write_batch::WriteOpFn;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use super::{
    ReachabilityParams, RebootStatus, handler_host_power_control, trigger_reboot_if_needed,
};
use crate::config::{MachineStateControllerConfig, MachineStateHandlerSiteConfig};
use crate::context::{MachineStateHandlerContextObjects, MachineStateHandlerServices};
use crate::platform_config::{self, BIOS_PROFILE_LABEL, BiosProfileSelection};
use crate::redfish::{power_state_name, reset_bmc};
use crate::write_ops::MachineWriteOp;

const BIOS_PROFILE_HEALTH_SOURCE: &str = "bios-profile";

async fn libredfish_bios_profile(
    redfish_client: &dyn Redfish,
    name: Option<&str>,
    site_config: &MachineStateHandlerSiteConfig,
) -> Result<(BiosProfileSelection, Option<BiosProfileVendor>), RedfishError> {
    let Some(name) = name else {
        return Ok((BiosProfileSelection::SiteDefault, None));
    };
    let Some(profile) = site_config.named_bios_profiles.get(name) else {
        return Ok((BiosProfileSelection::undefined(name), None));
    };
    let service_root = redfish_client.get_service_root().await?;
    if let Some(fallback) = BiosProfileSelection::vendor_mismatch(
        name,
        profile,
        service_root.vendor_string().as_deref(),
    ) {
        return Ok((fallback, None));
    }
    let vendor = match service_root.vendor() {
        Some(vendor @ (RedfishVendor::Dell | RedfishVendor::Lenovo)) => vendor,
        vendor => {
            return Ok((
                BiosProfileSelection::Fallback(format!(
                    "bios-profile {name} is not applied because libredfish does not apply BIOS profiles to the host's {} BMC",
                    vendor.unwrap_or(RedfishVendor::Unknown)
                )),
                None,
            ));
        }
    };
    let model = redfish_client.get_system().await?.model;
    let selection = BiosProfileSelection::matching_model(name, profile, model.as_deref());
    if !matches!(selection, BiosProfileSelection::Named(_)) {
        return Ok((selection, None));
    }
    Ok((
        selection,
        Some(HashMap::from([(
            vendor,
            HashMap::from([(
                libredfish::model_coerce(&profile.model),
                HashMap::from([(site_config.selected_profile, profile.attributes.clone())]),
            )]),
        )])),
    ))
}

fn live_instance(mh_snapshot: &ManagedHostStateSnapshot) -> bool {
    mh_snapshot
        .instance
        .as_ref()
        .is_some_and(|instance| instance.deleted.is_none())
}

pub(super) fn host_bios_settings(mh_snapshot: &ManagedHostStateSnapshot) -> &BiosAttributes {
    mh_snapshot
        .host_snapshot
        .host_profile
        .bios_settings
        .attributes_to_apply(live_instance(mh_snapshot))
}

pub(super) fn bios_settings_to_configure(
    mh_snapshot: &ManagedHostStateSnapshot,
) -> Option<&BiosSettingsGeneration> {
    mh_snapshot
        .host_snapshot
        .host_profile
        .bios_settings
        .generation_to_configure(live_instance(mh_snapshot))
}

pub(super) fn record_bios_settings_configured(
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    mh_snapshot: &ManagedHostStateSnapshot,
) {
    let Some(version) =
        bios_settings_to_configure(mh_snapshot).map(|generation| generation.version)
    else {
        return;
    };
    let machine_id = mh_snapshot.host_snapshot.id.to_machine_id();
    let write: WriteOpFn = Box::new(move |txn| {
        async move {
            db::machine_bios_settings::record_configured(txn, &machine_id, version).await?;
            Ok(())
        }
        .boxed()
    });
    ctx.pending_db_writes.push(write);
}

async fn libredfish_bios_profiles_with_settings(
    redfish_client: &dyn Redfish,
    mut profiles: BiosProfileVendor,
    site_config: &MachineStateHandlerSiteConfig,
    bios_settings: &BiosAttributes,
) -> Result<BiosProfileVendor, RedfishError> {
    if bios_settings.is_empty() {
        return Ok(profiles);
    }
    let vendor = redfish_client.get_service_root().await?.vendor();
    let Some(vendor) = vendor.filter(|vendor| platform_config::libredfish_applies_bios(*vendor))
    else {
        return Ok(profiles);
    };
    let model =
        libredfish::model_coerce(&redfish_client.get_system().await?.model.unwrap_or_default());
    profiles
        .entry(vendor)
        .or_default()
        .entry(model)
        .or_default()
        .entry(site_config.selected_profile)
        .or_default()
        .extend(bios_settings.clone());
    Ok(profiles)
}

async fn libredfish_bios_readout(
    redfish_client: &dyn Redfish,
    site_config: &MachineStateHandlerSiteConfig,
    host: &HostMachine,
) -> Result<(BiosAttributes, BiosReadout), RedfishError> {
    let name = host
        .metadata
        .labels
        .get(BIOS_PROFILE_LABEL)
        .map(String::as_str);
    let (selection, _) = libredfish_bios_profile(redfish_client, name, site_config).await?;
    let vendor = redfish_client.get_service_root().await?.vendor();
    let model =
        libredfish::model_coerce(&redfish_client.get_system().await?.model.unwrap_or_default());
    let mut effective = match selection {
        BiosProfileSelection::Named(settings) => settings.attributes,
        BiosProfileSelection::SiteDefault | BiosProfileSelection::Fallback(_) => vendor
            .and_then(|vendor| site_config.bios_profiles.get(&vendor))
            .and_then(|models| models.get(&model))
            .and_then(|profiles| profiles.get(&site_config.selected_profile))
            .map(|attributes| attributes.clone().into_iter().collect())
            .unwrap_or_default(),
    };
    effective.extend(host.host_profile.bios_settings.desired_attributes().clone());
    if !vendor.is_some_and(platform_config::libredfish_applies_bios) {
        return Ok((
            effective,
            BiosReadout::Unsupported(format!(
                "libredfish does not apply BIOS settings to the host's {} BMC",
                vendor.unwrap_or(RedfishVendor::Unknown)
            )),
        ));
    }
    let bios = redfish_client.bios().await?;
    let current = libredfish::jsonmap::get_object(&bios, "Attributes", "Bios")?
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let pending = match redfish_client.pending().await {
        Ok(pending) => pending.into_iter().collect(),
        Err(error) => {
            tracing::debug!(
                machine_id = %host.id,
                %error,
                "reading the pending BIOS attributes failed; reporting current values only"
            );
            BiosAttributes::new()
        }
    };
    Ok((effective, BiosReadout::Reported { current, pending }))
}

pub async fn bios_settings_report(
    bmc: &BackendBmc,
    site_config: &MachineStateHandlerSiteConfig,
    host: &HostMachine,
) -> Vec<BiosSettingStatus> {
    let settings = &host.host_profile.bios_settings;
    let (effective, readout) = match bmc {
        BackendBmc::Libredfish(client) => {
            match libredfish_bios_readout(client.as_ref(), site_config, host).await {
                Ok(readout) => readout,
                Err(error) => (
                    settings.desired_attributes().clone(),
                    BiosReadout::Unread(error.to_string()),
                ),
            }
        }
        BackendBmc::Drivers(bmc) => {
            platform_config::drivers_bios_readout(
                bmc,
                site_config,
                &host.metadata.labels,
                settings.desired_attributes(),
            )
            .await
        }
    };
    bios_setting_statuses(
        &effective,
        settings,
        &readout,
        nico_owned_bios_settings(host.bmc_vendor()),
    )
}

fn bios_profile_health(
    bios_profile: &BiosProfileSelection,
    host: &HostMachine,
    now: DateTime<Utc>,
) -> BiosProfileHealth {
    if let BiosProfileSelection::Fallback(reason) = bios_profile {
        return BiosProfileHealth::Alert(HealthReport {
            source: BIOS_PROFILE_HEALTH_SOURCE.to_string(),
            triggered_by: None,
            observed_at: Some(now),
            alerts: vec![HealthProbeAlert {
                id: HealthProbeId::from_str("BiosProfileNotApplied").expect("valid probe id"),
                target: host.metadata.labels.get(BIOS_PROFILE_LABEL).cloned(),
                in_alert_since: Some(now),
                message: reason.clone(),
                tenant_message: None,
                classifications: vec![],
            }],
            successes: vec![],
        });
    }
    if host
        .health_reports
        .merges
        .contains_key(BIOS_PROFILE_HEALTH_SOURCE)
    {
        BiosProfileHealth::Clear
    } else {
        BiosProfileHealth::Unchanged
    }
}

fn record_bios_profile(
    bios_profile: &BiosProfileSelection,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    mh_snapshot: &ManagedHostStateSnapshot,
) {
    let host = &mh_snapshot.host_snapshot;
    let name = host.metadata.labels.get(BIOS_PROFILE_LABEL);
    match bios_profile {
        BiosProfileSelection::Fallback(reason) => tracing::warn!(
            machine_id = %host.id,
            bios_profile = ?name,
            %reason,
            "named BIOS profile not applied, using site bios_profiles"
        ),
        BiosProfileSelection::Named(_) => tracing::info!(
            machine_id = %host.id,
            bios_profile = ?name,
            "applying named BIOS profile"
        ),
        BiosProfileSelection::SiteDefault => {}
    }
    match bios_profile_health(bios_profile, host, Utc::now()) {
        BiosProfileHealth::Alert(health_report) => {
            ctx.pending_db_writes
                .push(MachineWriteOp::InsertMachineHealthReport {
                    machine_id: host.id.to_machine_id(),
                    mode: HealthReportApplyMode::Merge,
                    health_report,
                });
        }
        BiosProfileHealth::Clear | BiosProfileHealth::Unchanged => {}
    }
}

fn clear_bios_profile_alert(
    bios_profile: &BiosProfileSelection,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    mh_snapshot: &ManagedHostStateSnapshot,
) {
    let host = &mh_snapshot.host_snapshot;
    if bios_profile_health(bios_profile, host, Utc::now()) != BiosProfileHealth::Clear {
        return;
    }
    let machine_id = host.id.to_machine_id();
    let write: WriteOpFn = Box::new(move |txn| {
        async move {
            db::machine::remove_health_report(
                txn,
                &machine_id,
                HealthReportApplyMode::Merge,
                BIOS_PROFILE_HEALTH_SOURCE,
            )
            .await?;
            Ok(())
        }
        .boxed()
    });
    ctx.pending_db_writes.push(write);
}

#[derive(Debug, PartialEq)]
enum BiosProfileHealth {
    Alert(HealthReport),
    Clear,
    Unchanged,
}

/// Outcome of configure_host_bios function.
pub(super) enum BiosConfigOutcome {
    WaitingForBmc(String),
    WaitingForReboot(String),
    Applied(BiosConfigInfo),
}

/// Outcome of advancing the BIOS config job state machine (Dell: wait for BIOS PATCH job before boot order).
pub(super) enum BiosConfigJobAdvanceOutcome {
    Continue(BiosConfigInfo),
    /// Dell BIOS job completed; proceed to verify settings via PollingBiosSetup.
    Done,
    Failed {
        failure: String,
    },
    /// Same state, but wait (e.g. waiting for power down or BMC to come back).
    Wait(String),
    /// After successful power/BMC recovery from a failed BIOS job: re-run machine_setup (not PollingBiosSetup).
    RetryPlatformConfiguration {
        retry_count: u32,
    },
}

#[derive(Debug)]
pub(super) enum PollingBiosSetupOutcome {
    Verified,
    Wait(String),
    EnterRecovery(BiosConfigInfo),
    Failed { failure: String },
}

/// Outcome of entering HandleBiosJobFailure recovery, or failing once the budget is exhausted.
enum BiosRecoveryAttemptOutcome {
    Continue(BiosConfigInfo),
    Failed { failure: String },
}

impl From<BiosRecoveryAttemptOutcome> for BiosConfigJobAdvanceOutcome {
    fn from(outcome: BiosRecoveryAttemptOutcome) -> Self {
        match outcome {
            BiosRecoveryAttemptOutcome::Continue(info) => Self::Continue(info),
            BiosRecoveryAttemptOutcome::Failed { failure } => Self::Failed { failure },
        }
    }
}

const SERVICE_UNAVAILABLE: u16 = 503;

fn bmc_unavailable(error: &PlatformError) -> bool {
    matches!(
        error,
        PlatformError::Unreachable
            | PlatformError::Bmc {
                status: SERVICE_UNAVAILABLE,
                ..
            }
    )
}

fn libredfish_bmc_unavailable(error: &RedfishError) -> bool {
    match error {
        RedfishError::NetworkError { .. } | RedfishError::ReqwestError(_) => true,
        RedfishError::HTTPErrorCode { status_code, .. } => {
            status_code.as_u16() == SERVICE_UNAVAILABLE
        }
        _ => false,
    }
}

pub(super) async fn configure_host_bios(
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    reachability_params: &ReachabilityParams,
    bmc: &BackendBmc,
    mh_snapshot: &ManagedHostStateSnapshot,
    boot_interface: Option<&BootInterfaceTarget>,
    retry_count: u32,
) -> Result<BiosConfigOutcome, StateHandlerError> {
    let site_config = ctx.services.site_config.clone();
    let (bios_profile, libredfish_bios_profiles) = match bmc {
        BackendBmc::Libredfish(client) => {
            let name = mh_snapshot
                .host_snapshot
                .metadata
                .labels
                .get(BIOS_PROFILE_LABEL)
                .map(String::as_str);
            let selected = async {
                let (selection, profiles) =
                    libredfish_bios_profile(client.as_ref(), name, &site_config).await?;
                let profiles = libredfish_bios_profiles_with_settings(
                    client.as_ref(),
                    profiles.unwrap_or_else(|| site_config.bios_profiles.clone()),
                    &site_config,
                    host_bios_settings(mh_snapshot),
                )
                .await?;
                Ok::<_, RedfishError>((selection, Some(profiles)))
            };
            match selected.await {
                Ok(selected) => selected,
                Err(e) if libredfish_bmc_unavailable(&e) => {
                    tracing::warn!(
                        machine_id = %mh_snapshot.host_snapshot.id,
                        error = %e,
                        "reading the host identity for its bios-profile failed because the BMC did not answer. retrying without restarting the host"
                    );
                    return Ok(BiosConfigOutcome::WaitingForBmc(format!(
                        "reading the host identity for its bios-profile failed: {e}; waiting for the BMC to answer"
                    )));
                }
                Err(e) => return Err(redfish_error("select_bios_profile", e)),
            }
        }
        BackendBmc::Drivers(bmc) => (
            platform_config::drivers_bios_profile(
                &site_config,
                &mh_snapshot.host_snapshot.metadata.labels,
                bmc.endpoint().identity(),
            ),
            None,
        ),
    };
    record_bios_profile(&bios_profile, ctx, mh_snapshot);
    let applied = platform_config::apply(
        bmc,
        &site_config,
        &bios_profile,
        libredfish_bios_profiles
            .as_ref()
            .unwrap_or(&site_config.bios_profiles),
        host_bios_settings(mh_snapshot),
        boot_interface,
        mh_snapshot.host_snapshot.associated_dpu_machine_ids().len(),
    )
    .await;
    let outcome = match applied {
        Err(e) if bmc_unavailable(&e) => {
            tracing::warn!(
                machine_id = %mh_snapshot.host_snapshot.id,
                error = %e,
                "applying the platform settings failed because the BMC did not answer. retrying without restarting the host"
            );
            return Ok(BiosConfigOutcome::WaitingForBmc(format!(
                "applying the platform settings failed: {e}; waiting for the BMC to answer"
            )));
        }
        Err(e) => {
            tracing::warn!(
                machine_id = %mh_snapshot.host_snapshot.id,
                error = %e,
                "applying the platform settings failed, potentially due to known race condition between UEFI POST and BMC. triggering force-restart if needed"
            );

            // if machine_setup failed, reboot to potentially work around
            // a known race between the DPU UEFI and the BMC, where if
            // the BMC is not up when DPU UEFI runs, then Attributes might
            // not come through. The fix is to force-restart the DPU to
            // re-POST.
            //
            // As of July 2024, Josh Price said there's an NBU FR to fix
            // this, but it wasn't target to a release yet.
            let reboot_status = if mh_snapshot
                .host_snapshot
                .status
                .last_reboot_requested
                .is_none()
            {
                handler_host_power_control(mh_snapshot, ctx, ResetType::ForceRestart).await?;

                RebootStatus {
                    increase_retry_count: true,
                    status: "Restarted host".to_string(),
                }
            } else {
                trigger_reboot_if_needed(
                    &mh_snapshot.host_snapshot,
                    mh_snapshot,
                    None,
                    reachability_params,
                    ctx,
                )
                .await?
            };
            return Ok(BiosConfigOutcome::WaitingForReboot(format!(
                "applying the platform settings failed: {e}; triggered host reboot: {reboot_status:#?}"
            )));
        }
        Ok(outcome) => outcome,
    };
    clear_bios_profile_alert(&bios_profile, ctx, mh_snapshot);
    record_bios_settings_configured(ctx, mh_snapshot);

    let bios_job_id = platform_config::vendor_job_id(&outcome).map(|job_id| job_id.to_string());
    let bios_config_state = if bios_job_id.is_some() {
        BiosConfigState::WaitForBiosJobScheduled
    } else {
        BiosConfigState::RebootHost
    };
    Ok(BiosConfigOutcome::Applied(BiosConfigInfo {
        bios_job_id,
        bios_config_state,
        retry_count,
    }))
}

/// Whether the platform settings are in effect on `mh_snapshot`'s host.
pub(super) async fn platform_settings_in_effect(
    services: &MachineStateHandlerServices,
    bmc: &BackendBmc,
    mh_snapshot: &ManagedHostStateSnapshot,
    boot_interface: Option<&BootInterfaceTarget>,
) -> Result<bool, StateHandlerError> {
    platform_config::in_effect(
        bmc,
        &services.site_config,
        &mh_snapshot.host_snapshot.metadata.labels,
        host_bios_settings(mh_snapshot),
        boot_interface,
    )
    .await
    .map_err(|e| platform_error("is_bios_setup", e))
}

/// Advance one step of the BIOS config job wait state machine.
pub(super) async fn advance_bios_config_job(
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    bmc: &BackendBmc,
    mh_snapshot: &ManagedHostStateSnapshot,
    info: BiosConfigInfo,
) -> Result<BiosConfigJobAdvanceOutcome, StateHandlerError> {
    let machine_controller_config = &ctx.services.site_config.machine_state_controller;
    match info.bios_config_state {
        BiosConfigState::WaitForBiosJobScheduled => {
            let (job_id, job_status) = read_bios_job(bmc, mh_snapshot, &info).await?;
            let job_status = job_status.map_err(|e| platform_error("get_job_state", e))?;
            match job_status {
                OperationStatus::Failed { .. } | OperationStatus::NeedsIntervention { .. } => {
                    let failure = format!("BIOS job {job_id} failed with state {job_status:?}");
                    tracing::warn!(
                        reason = %failure,
                        "transitioning to HandleBiosJobFailure (power cycle + BMC reset)"
                    );
                    Ok(try_bios_recovery_attempt(
                        machine_controller_config,
                        info.retry_count,
                        info.bios_job_id,
                        failure,
                    )?
                    .into())
                }
                OperationStatus::Completed => {
                    tracing::info!(
                        %job_id,
                        machine_id = %mh_snapshot.host_snapshot.id,
                        "BIOS job completed before scheduling was observed; skipping reboot",
                    );
                    Ok(BiosConfigJobAdvanceOutcome::Done)
                }
                OperationStatus::AwaitingReset => {
                    Ok(BiosConfigJobAdvanceOutcome::Continue(BiosConfigInfo {
                        bios_job_id: info.bios_job_id,
                        bios_config_state: BiosConfigState::RebootHost,
                        retry_count: info.retry_count,
                    }))
                }
                OperationStatus::Running => Err(StateHandlerError::GenericError(eyre!(
                    "waiting for BIOS job {job_id} to be scheduled; current state: {job_status:?}"
                ))),
            }
        }
        BiosConfigState::RebootHost => {
            handler_host_power_control(mh_snapshot, ctx, ResetType::ForceRestart).await?;
            if info.bios_job_id.is_none() {
                return Ok(BiosConfigJobAdvanceOutcome::Done);
            }
            Ok(BiosConfigJobAdvanceOutcome::Continue(BiosConfigInfo {
                bios_job_id: info.bios_job_id,
                bios_config_state: BiosConfigState::WaitForBiosJobCompletion,
                retry_count: info.retry_count,
            }))
        }
        BiosConfigState::WaitForBiosJobCompletion => {
            const JOB_QUERY_WAIT_MINUTES: i64 = 5;
            let (job_id, job_status) = read_bios_job(bmc, mh_snapshot, &info).await?;
            let job_status = match job_status {
                Ok(status) => status,
                Err(e) => {
                    let minutes_since_state_change = mh_snapshot
                        .host_snapshot
                        .state
                        .version
                        .since_state_change()
                        .num_minutes();
                    if minutes_since_state_change < JOB_QUERY_WAIT_MINUTES {
                        return Err(platform_error("get_job_state", e));
                    }
                    let failure = format!(
                        "BIOS config job {job_id} lookup failed after {minutes_since_state_change} min: {e}"
                    );
                    tracing::warn!(
                        reason = %failure,
                        "transitioning to HandleBiosJobFailure (power cycle + BMC reset)"
                    );
                    return Ok(try_bios_recovery_attempt(
                        machine_controller_config,
                        info.retry_count,
                        info.bios_job_id,
                        failure,
                    )?
                    .into());
                }
            };
            match job_status {
                OperationStatus::Completed => Ok(BiosConfigJobAdvanceOutcome::Done),
                OperationStatus::Failed { .. } | OperationStatus::NeedsIntervention { .. } => {
                    let failure =
                        format!("BIOS config job {job_id} failed with state {job_status:?}");
                    tracing::warn!(
                        reason = %failure,
                        "transitioning to HandleBiosJobFailure (power cycle + BMC reset)"
                    );
                    Ok(try_bios_recovery_attempt(
                        machine_controller_config,
                        info.retry_count,
                        info.bios_job_id,
                        failure,
                    )?
                    .into())
                }
                OperationStatus::Running | OperationStatus::AwaitingReset => {
                    Err(StateHandlerError::GenericError(eyre!(
                        "waiting for BIOS job {job_id} to complete; current state: {job_status:?}"
                    )))
                }
            }
        }
        BiosConfigState::HandleBiosJobFailure {
            failure,
            power_state,
        } => {
            let bmc = ctx.services.connect_bmc(&mh_snapshot.host_snapshot).await?;
            let current_power_state = crate::redfish::power_state(&bmc)
                .await
                .map_err(|e| platform_error("get_power_state", e))?;

            match power_state {
                ExpectedPowerState::Off => {
                    if current_power_state != Some(PowerState::Off) {
                        handler_host_power_control(mh_snapshot, ctx, ResetType::ForceOff).await?;
                        return Ok(BiosConfigJobAdvanceOutcome::Wait(format!(
                            "HandleBiosJobFailure: waiting for power down; current power state: {current_power_state}; failure: {failure}",
                            current_power_state = power_state_name(current_power_state)
                        )));
                    }
                    tracing::info!(
                        reason = %failure,
                        "HandleBiosJobFailure: resetting BMC after BIOS job failure"
                    );
                    reset_bmc(&bmc)
                        .await
                        .map_err(|e| platform_error("bmc_reset", e))?;
                    Ok(BiosConfigJobAdvanceOutcome::Continue(BiosConfigInfo {
                        bios_job_id: info.bios_job_id,
                        bios_config_state: BiosConfigState::HandleBiosJobFailure {
                            failure,
                            power_state: ExpectedPowerState::On,
                        },
                        retry_count: info.retry_count,
                    }))
                }
                ExpectedPowerState::On => {
                    if current_power_state != Some(PowerState::On) {
                        let basetime = mh_snapshot
                            .host_snapshot
                            .status
                            .last_reboot_requested
                            .as_ref()
                            .map(|x| x.time)
                            .unwrap_or(mh_snapshot.host_snapshot.state.version.timestamp());
                        let power_down_wait = ctx
                            .services
                            .site_config
                            .machine_state_controller
                            .power_down_wait;
                        if Utc::now().signed_duration_since(basetime) < power_down_wait {
                            return Ok(BiosConfigJobAdvanceOutcome::Wait(format!(
                                "HandleBiosJobFailure: waiting for BMC to come back online; failure: {failure}"
                            )));
                        }
                        handler_host_power_control(mh_snapshot, ctx, ResetType::On).await?;
                        return Ok(BiosConfigJobAdvanceOutcome::Wait(format!(
                            "HandleBiosJobFailure: powering on after BMC reset; failure: {failure}"
                        )));
                    }
                    tracing::info!(
                        retry_count = info.retry_count,
                        "HandleBiosJobFailure: BMC reset complete; re-running platform configuration (machine_setup) — power cycle does not apply BIOS attributes",
                    );
                    Ok(BiosConfigJobAdvanceOutcome::RetryPlatformConfiguration {
                        retry_count: info.retry_count,
                    })
                }
                _ => Err(StateHandlerError::GenericError(eyre!(
                    "HandleBiosJobFailure: unexpected power state {power_state:#?} for {}",
                    mh_snapshot.host_snapshot.id
                ))),
            }
        }
    }
}

/// Enter HandleBiosJobFailure recovery, or move to Failed when budget is exhausted.
fn try_bios_recovery_attempt(
    machine_controller_config: &MachineStateControllerConfig,
    retry_count: u32,
    bios_job_id: Option<String>,
    failure: String,
) -> Result<BiosRecoveryAttemptOutcome, StateHandlerError> {
    if retry_count >= machine_controller_config.max_bios_config_retries {
        tracing::warn!(
            retry_count,
            max_retries = machine_controller_config.max_bios_config_retries,
            reason = %failure,
            "BIOS recovery budget exhausted; moving host to Failed for manual remediation"
        );
        return Ok(BiosRecoveryAttemptOutcome::Failed {
            failure: format!(
                "{failure} (automated BIOS recovery exhausted after {} retries)",
                machine_controller_config.max_bios_config_retries
            ),
        });
    }
    Ok(BiosRecoveryAttemptOutcome::Continue(BiosConfigInfo {
        bios_job_id,
        bios_config_state: BiosConfigState::HandleBiosJobFailure {
            failure,
            power_state: ExpectedPowerState::Off,
        },
        retry_count: retry_count + 1,
    }))
}

/// The job a job-polling substate waits for, and where it stands.
async fn read_bios_job(
    bmc: &BackendBmc,
    mh_snapshot: &ManagedHostStateSnapshot,
    info: &BiosConfigInfo,
) -> Result<(VendorJobId, Result<OperationStatus, PlatformError>), StateHandlerError> {
    let job_id = info
        .bios_job_id
        .clone()
        .and_then(|job_id| VendorJobId::new(job_id).ok())
        .ok_or_else(|| {
            StateHandlerError::GenericError(eyre!(
                "{:?} requires bios_job_id for host {}",
                info.bios_config_state,
                mh_snapshot.host_snapshot.id
            ))
        })?;
    let status = vendor_job_status(bmc, &job_id).await;
    Ok((job_id, status))
}

/// What the host's BMC reports of the vendor job `job_id`.
pub(super) async fn vendor_job_status(
    bmc: &BackendBmc,
    job_id: &VendorJobId,
) -> Result<OperationStatus, PlatformError> {
    bmc.operation_status(&idrac_job(job_id.clone())).await
}

pub(super) async fn advance_polling_bios_setup(
    services: &MachineStateHandlerServices,
    bmc: &BackendBmc,
    mh_snapshot: &ManagedHostStateSnapshot,
    retry_count: u32,
    boot_interface: Option<&BootInterfaceTarget>,
) -> Result<PollingBiosSetupOutcome, StateHandlerError> {
    let machine_controller_config = &services.site_config.machine_state_controller;
    let stuck_for = mh_snapshot.host_snapshot.state.version.since_state_change();

    match platform_config::in_effect(
        bmc,
        &services.site_config,
        &mh_snapshot.host_snapshot.metadata.labels,
        host_bios_settings(mh_snapshot),
        boot_interface,
    )
    .await
    {
        Ok(true) => {
            tracing::info!("BIOS setup verified successfully");
            Ok(PollingBiosSetupOutcome::Verified)
        }
        Ok(false) => {
            if let Some(outcome) = escalate_stuck_polling_bios_setup(
                machine_controller_config,
                retry_count,
                stuck_for,
            )? {
                return Ok(outcome);
            }
            Ok(PollingBiosSetupOutcome::Wait(format!(
                "Polling BIOS setup status, waiting for settings to be applied (retry_count={retry_count})"
            )))
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "Failed to check BIOS setup status, will retry"
            );
            Ok(PollingBiosSetupOutcome::Wait(format!(
                "Failed to check BIOS setup status: {e}. Will retry."
            )))
        }
    }
}

fn escalate_stuck_polling_bios_setup(
    machine_controller_config: &MachineStateControllerConfig,
    retry_count: u32,
    stuck_for: chrono::Duration,
) -> Result<Option<PollingBiosSetupOutcome>, StateHandlerError> {
    if stuck_for <= machine_controller_config.polling_bios_setup_stuck_threshold {
        return Ok(None);
    }

    tracing::warn!(
        ?stuck_for,
        retry_count,
        "PollingBiosSetup stuck; attempting HandleBiosJobFailure recovery (power-off + BMC reset + power-on + re-run machine_setup)"
    );

    let failure = format!(
        "PollingBiosSetup stuck for {} minutes (is_bios_setup returned false)",
        stuck_for.num_minutes()
    );

    Ok(Some(
        match try_bios_recovery_attempt(machine_controller_config, retry_count, None, failure)? {
            BiosRecoveryAttemptOutcome::Continue(info) => {
                PollingBiosSetupOutcome::EnterRecovery(info)
            }
            BiosRecoveryAttemptOutcome::Failed { failure } => {
                PollingBiosSetupOutcome::Failed { failure }
            }
        },
    ))
}

pub(super) async fn handle_bios_setup_failed_recovery(
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    mh_snapshot: &ManagedHostStateSnapshot,
    explicit_target: Option<&BootInterfaceTarget>,
    recovered_state: ManagedHostState,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let boot_interface =
        super::resolve_boot_interface_for_step(ctx, mh_snapshot, explicit_target).await?;
    let boot_interface = boot_interface.into_target();
    let bmc = ctx.services.connect_bmc(&mh_snapshot.host_snapshot).await?;
    match platform_config::in_effect(
        &bmc,
        &ctx.services.site_config,
        &mh_snapshot.host_snapshot.metadata.labels,
        host_bios_settings(mh_snapshot),
        boot_interface.as_ref(),
    )
    .await
    {
        Ok(true) => {
            tracing::info!("BIOS setup verified after manual remediation; resuming state machine");
            Ok(StateHandlerOutcome::transition(recovered_state))
        }
        Ok(false) => Ok(StateHandlerOutcome::do_nothing()),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "Failed to check BIOS setup status, will retry"
            );
            Ok(StateHandlerOutcome::do_nothing())
        }
    }
}

#[cfg(test)]
mod tests {
    use bmc_platform::BiosSettings;
    use carbide_redfish::libredfish::test_support::RedfishSim;
    use carbide_redfish::libredfish::{RedfishAuth, RedfishClientPool};
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Case, check_cases, check_cases_async};
    use model::test_support::machine_snapshot::managed_host_state_snapshot;
    use serde_json::json;

    use super::*;
    use crate::config::NamedBiosProfile;

    #[tokio::test]
    async fn libredfish_applies_named_bios_profiles_only_on_dell_and_lenovo() {
        let attributes =
            HashMap::from([("LogicalProc".to_string(), serde_json::json!("Disabled"))]);
        let recipe = |vendor: &str, model: &str| NamedBiosProfile {
            vendor: vendor.to_string(),
            model: model.to_string(),
            attributes: attributes.clone(),
        };
        let mut site_config = MachineStateHandlerSiteConfig::test_default();
        site_config.named_bios_profiles = HashMap::from([
            ("gpu-perf".to_string(), recipe("Dell", "PowerEdge_XE9680")),
            (
                "lenovo-perf".to_string(),
                recipe("lenovo", "ThinkSystem SR675 V3"),
            ),
            ("hpe-perf".to_string(), recipe("HPE", "ProLiant_XD685")),
        ]);
        let settings = BiosSettings {
            attributes: attributes.clone().into_iter().collect(),
        };
        let named = |vendor: RedfishVendor, model: &str| {
            Yields((
                BiosProfileSelection::Named(settings.clone()),
                Some(HashMap::from([(
                    vendor,
                    HashMap::from([(
                        model.to_string(),
                        HashMap::from([(site_config.selected_profile, attributes.clone())]),
                    )]),
                )])),
            ))
        };
        let fallback =
            |reason: &str| Yields((BiosProfileSelection::Fallback(reason.to_string()), None));
        let site_config = &site_config;

        check_cases_async(
            [
                Case {
                    scenario: "no label keeps the site profiles",
                    input: (None, Some("Dell"), None, None),
                    expect: Yields((BiosProfileSelection::SiteDefault, None)),
                },
                Case {
                    scenario: "label naming a recipe for this host selects it",
                    input: (Some("gpu-perf"), Some("Dell"), None, Some("PowerEdge XE9680")),
                    expect: named(RedfishVendor::Dell, "PowerEdge_XE9680"),
                },
                Case {
                    scenario: "the vendor matches without regard to case",
                    input: (Some("gpu-perf"), Some("DELL"), None, Some("PowerEdge XE9680")),
                    expect: named(RedfishVendor::Dell, "PowerEdge_XE9680"),
                },
                Case {
                    scenario: "a Lenovo recipe applies to a Lenovo XCC",
                    input: (
                        Some("lenovo-perf"),
                        Some("Lenovo"),
                        Some("Lenovo"),
                        Some("ThinkSystem SR675 V3"),
                    ),
                    expect: named(RedfishVendor::Lenovo, "ThinkSystem_SR675_V3"),
                },
                Case {
                    scenario: "a Lenovo XCC without a Vendor is known by its Oem key",
                    input: (
                        Some("lenovo-perf"),
                        None,
                        Some("Lenovo"),
                        Some("ThinkSystem SR675 V3"),
                    ),
                    expect: named(RedfishVendor::Lenovo, "ThinkSystem_SR675_V3"),
                },
                Case {
                    scenario: "unknown recipe falls back",
                    input: (Some("missing"), Some("Dell"), None, None),
                    expect: fallback("bios-profile missing is not defined in named_bios_profiles"),
                },
                Case {
                    scenario: "vendor mismatch falls back without reading the system",
                    input: (Some("gpu-perf"), Some("Lenovo"), None, None),
                    expect: fallback(
                        "bios-profile gpu-perf is for vendor Dell but the host BMC is Lenovo",
                    ),
                },
                Case {
                    scenario: "model mismatch falls back",
                    input: (Some("gpu-perf"), Some("Dell"), None, Some("PowerEdge R760")),
                    expect: fallback(
                        "bios-profile gpu-perf is for model PowerEdge_XE9680 but the host is PowerEdge_R760",
                    ),
                },
                Case {
                    scenario: "a Lenovo host with an AMI BMC falls back without reading the system",
                    input: (Some("lenovo-perf"), Some("Lenovo"), Some("Ami"), None),
                    expect: fallback(
                        "bios-profile lenovo-perf is not applied because libredfish does not apply BIOS profiles to the host's LenovoAMI BMC",
                    ),
                },
                Case {
                    scenario: "an HPE recipe on an HPE host falls back without reading the system",
                    input: (Some("hpe-perf"), Some("HPE"), None, None),
                    expect: fallback(
                        "bios-profile hpe-perf is not applied because libredfish does not apply BIOS profiles to the host's Hpe BMC",
                    ),
                },
            ],
            move |(label, vendor, oem_key, model): (
                Option<&str>,
                Option<&str>,
                Option<&str>,
                Option<&str>,
            )| async move {
                let sim = RedfishSim::default();
                match vendor {
                    Some(vendor) => sim.set_service_root_vendor(Some(vendor.to_string())),
                    None => sim.omit_service_root_vendor(),
                }
                sim.set_service_root_oem_keys(oem_key.as_slice());
                match model {
                    Some(model) => sim.set_system_model(model),
                    None => sim.fail_next_system_read(RedfishError::GenericError {
                        error: "the system was read".to_string(),
                    }),
                }
                let client = sim
                    .create_client("bios-profile-host", None, RedfishAuth::Anonymous, None)
                    .await
                    .unwrap();
                libredfish_bios_profile(client.as_ref(), label, site_config)
                    .await
                    .map_err(|e| e.to_string())
            },
        )
        .await;
    }

    #[tokio::test]
    async fn bios_settings_layer_over_the_libredfish_profile_of_the_host() {
        let site_config = MachineStateHandlerSiteConfig::test_default();
        let profile = |vendor: RedfishVendor, model: &str, attributes: serde_json::Value| {
            HashMap::from([(
                vendor,
                HashMap::from([(
                    model.to_string(),
                    HashMap::from([(
                        site_config.selected_profile,
                        serde_json::from_value::<HashMap<String, serde_json::Value>>(attributes)
                            .expect("an object"),
                    )]),
                )]),
            )])
        };
        let dell = profile(
            RedfishVendor::Dell,
            "PowerEdge_R760",
            json!({"A": "Profile", "B": "Profile"}),
        );
        let bios_settings: BiosAttributes =
            serde_json::from_value(json!({"B": "Api", "C": "Api"})).unwrap();
        let mut lenovo = dell.clone();
        lenovo.extend(profile(
            RedfishVendor::Lenovo,
            "ThinkSystem_SR680a_V3",
            json!({"B": "Api", "C": "Api"}),
        ));
        let (dell, bios_settings, site_config) = (&dell, &bios_settings, &site_config);

        check_cases_async(
            [
                Case {
                    scenario: "no settings keep the profiles without reading the host",
                    input: (None, None, None, false),
                    expect: Yields(dell.clone()),
                },
                Case {
                    scenario: "settings replace and extend the model's profile",
                    input: (Some("Dell"), None, Some("PowerEdge R760"), true),
                    expect: Yields(profile(
                        RedfishVendor::Dell,
                        "PowerEdge_R760",
                        json!({"A": "Profile", "B": "Api", "C": "Api"}),
                    )),
                },
                Case {
                    scenario: "a model without a profile gets one from the settings",
                    input: (Some("Lenovo"), None, Some("ThinkSystem SR680a V3"), true),
                    expect: Yields(lenovo),
                },
                Case {
                    scenario: "an HPE host keeps the profiles",
                    input: (Some("HPE"), None, None, true),
                    expect: Yields(dell.clone()),
                },
                Case {
                    scenario: "a Lenovo host with an AMI BMC keeps the profiles",
                    input: (Some("Lenovo"), Some("Ami"), None, true),
                    expect: Yields(dell.clone()),
                },
            ],
            move |(vendor, oem_key, model, with_settings): (
                Option<&str>,
                Option<&str>,
                Option<&str>,
                bool,
            )| async move {
                let sim = RedfishSim::default();
                match vendor {
                    Some(vendor) => sim.set_service_root_vendor(Some(vendor.to_string())),
                    None => sim.omit_service_root_vendor(),
                }
                sim.set_service_root_oem_keys(oem_key.as_slice());
                match model {
                    Some(model) => sim.set_system_model(model),
                    None => sim.fail_next_system_read(RedfishError::GenericError {
                        error: "the system was read".to_string(),
                    }),
                }
                let client = sim
                    .create_client("bios-settings-host", None, RedfishAuth::Anonymous, None)
                    .await
                    .unwrap();
                let no_settings = BiosAttributes::new();
                libredfish_bios_profiles_with_settings(
                    client.as_ref(),
                    dell.clone(),
                    site_config,
                    if with_settings {
                        bios_settings
                    } else {
                        &no_settings
                    },
                )
                .await
                .map_err(|e| e.to_string())
            },
        )
        .await;
    }

    fn nico_owned_names(vendor: bmc_vendor::BMCVendor) -> std::collections::BTreeSet<String> {
        model::machine::bios_settings::nico_owned_bios_settings(vendor)
            .iter()
            .map(|(name, _)| name.to_string())
            .collect()
    }

    #[test]
    fn nico_owns_the_bios_attributes_libredfish_sets_up_on_dell() {
        use libredfish::EnabledDisabled;
        use libredfish::model::OnOff;
        use libredfish::model::oem::dell;

        let machine_setup = dell::MachineBiosAttrs {
            boot_seq_retry: Some(EnabledDisabled::Enabled),
            in_band_manageability_interface: EnabledDisabled::Disabled,
            uefi_variable_access: dell::UefiVariableAccessSettings::Standard,
            serial_comm: dell::SerialCommSettings::OnConRedir,
            serial_port_address: dell::SerialPortSettings::Com1,
            fail_safe_baud: "115200".to_string(),
            con_term_type: dell::SerialPortTermSettings::Vt100Vt220,
            redir_after_boot: Some(EnabledDisabled::Enabled),
            sriov_global_enable: EnabledDisabled::Enabled,
            tpm_security: OnOff::On,
            tpm2_hierarchy: dell::Tpm2HierarchySettings::Clear,
            tpm2_algorithm: dell::Tpm2Algorithm::SHA256,
            boot_mode: Some("Uefi".to_string()),
            http_device_1_enabled_disabled: EnabledDisabled::Enabled,
            pxe_device_1_enabled_disabled: EnabledDisabled::Disabled,
            http_device_1_interface: "NIC.Slot.5-1".to_string(),
            set_boot_order_en: "NIC.Slot.5-1".to_string(),
            http_device_1_tls_mode: dell::TlsMode::None,
            set_boot_order_dis: String::new(),
        };
        let written: std::collections::BTreeSet<String> = serde_json::to_value(&machine_setup)
            .expect("the attributes serialize")
            .as_object()
            .expect("an object")
            .keys()
            .cloned()
            .collect();

        assert_eq!(nico_owned_names(bmc_vendor::BMCVendor::Dell), written);
    }

    async fn libredfish_lenovo_machine_setup_writes(
        bios_attributes: serde_json::Value,
    ) -> std::collections::BTreeSet<String> {
        use std::sync::{Arc, Mutex};

        use axum::routing::patch;
        use axum::{Json, Router};
        use bmc_mock::injection::{
            Action, InjectionStore, Rule, RuleId, Selector, injection_router,
        };
        use bmc_mock::test_support::{lenovo_thinksystem_sr670_router, serve_https};

        let injection = Arc::new(InjectionStore::new());
        injection.upsert(Rule {
            id: RuleId::from("bios"),
            selector: Selector::Path {
                method: Some("GET".to_string()),
                glob: "/redfish/v1/Systems/1/Bios".to_string(),
            },
            action: Action::Replace(json!({
                "@odata.id": "/redfish/v1/Systems/1/Bios",
                "Id": "Bios",
                "Attributes": bios_attributes,
            })),
            remaining: None,
        });
        let written = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let recorded = written.clone();
        let router = Router::new()
            .route(
                "/redfish/v1/Systems/1/Bios/Pending",
                patch(move |Json(body): Json<serde_json::Value>| {
                    let recorded = recorded.clone();
                    async move {
                        if let Some(attributes) = body["Attributes"].as_object() {
                            recorded.lock().unwrap().extend(attributes.keys().cloned());
                        }
                        Json(json!({}))
                    }
                }),
            )
            .route(
                "/redfish/v1/Systems/1/Pending",
                patch(|| async { Json(json!({})) }),
            )
            .fallback_service(lenovo_thinksystem_sr670_router().layer(
                axum::middleware::map_response(|mut response: axum::response::Response| async {
                    response.headers_mut().insert(
                        axum::http::header::CONTENT_TYPE,
                        axum::http::HeaderValue::from_static("application/json"),
                    );
                    response
                }),
            ));
        let (_server, url) = serve_https(
            "libredfish-lenovo-machine-setup",
            injection_router(router, injection),
        );
        let client = libredfish::RedfishClientPool::builder()
            .danger_accept_invalid_certs()
            .build()
            .expect("a libredfish pool")
            .create_client(libredfish::Endpoint {
                host: url.host_str().expect("a host").to_string(),
                port: url.port(),
                user: Some("root".to_string()),
                password: Some("password".to_string()),
            })
            .await
            .expect("libredfish connects to the mock XCC");
        client
            .machine_setup(
                None,
                &HashMap::new(),
                libredfish::BiosProfileType::Performance,
                &HashMap::new(),
            )
            .await
            .expect("libredfish sets up the mock XCC");
        written.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn nico_owns_the_bios_attributes_libredfish_sets_up_on_lenovo_xcc() {
        let mut written = libredfish_lenovo_machine_setup_writes(json!({
            "Processors_IntelVirtualizationTechnology": "Disabled",
            "LegacyBIOS_NonOnboardPXE": "Enabled",
            "LegacyBIOS_LegacyBIOS": "Enabled",
            "DevicesandIOPorts_SPRedirection": "Disabled",
            "DevicesandIOPorts_COMPortActiveAfterBoot": "Disabled",
        }))
        .await;
        written.extend(
            libredfish_lenovo_machine_setup_writes(json!({"Processors_SVMMode": "Disabled"})).await,
        );

        assert_eq!(nico_owned_names(bmc_vendor::BMCVendor::Lenovo), written);
    }

    #[test]
    fn bios_profile_alert_is_raised_on_fallback_and_cleared_once_resolved() {
        let now = Utc::now();
        let alert = |reason: &str| {
            BiosProfileHealth::Alert(HealthReport {
                source: BIOS_PROFILE_HEALTH_SOURCE.to_string(),
                triggered_by: None,
                observed_at: Some(now),
                alerts: vec![HealthProbeAlert {
                    id: HealthProbeId::from_str("BiosProfileNotApplied").unwrap(),
                    target: Some("gpu-perf".to_string()),
                    in_alert_since: Some(now),
                    message: reason.to_string(),
                    tenant_message: None,
                    classifications: vec![],
                }],
                successes: vec![],
            })
        };
        let fallback = || BiosProfileSelection::Fallback("vendor mismatch".to_string());
        let named = || BiosProfileSelection::Named(BiosSettings::default());

        check_cases(
            [
                Case {
                    scenario: "fallback raises the alert",
                    input: (fallback(), Some("gpu-perf"), false),
                    expect: Yields(alert("vendor mismatch")),
                },
                Case {
                    scenario: "fallback keeps an earlier alert raised",
                    input: (fallback(), Some("gpu-perf"), true),
                    expect: Yields(alert("vendor mismatch")),
                },
                Case {
                    scenario: "applying the named profile clears the alert",
                    input: (named(), Some("gpu-perf"), true),
                    expect: Yields(BiosProfileHealth::Clear),
                },
                Case {
                    scenario: "removing the label clears the alert",
                    input: (BiosProfileSelection::SiteDefault, None, true),
                    expect: Yields(BiosProfileHealth::Clear),
                },
                Case {
                    scenario: "applying the named profile without an alert changes nothing",
                    input: (named(), Some("gpu-perf"), false),
                    expect: Yields(BiosProfileHealth::Unchanged),
                },
                Case {
                    scenario: "no label and no alert changes nothing",
                    input: (BiosProfileSelection::SiteDefault, None, false),
                    expect: Yields(BiosProfileHealth::Unchanged),
                },
            ],
            |(selection, label, alerted): (BiosProfileSelection, Option<&str>, bool)| {
                let mut host = managed_host_state_snapshot().host_snapshot;
                if let Some(label) = label {
                    host.metadata
                        .labels
                        .insert(BIOS_PROFILE_LABEL.to_string(), label.to_string());
                }
                if alerted {
                    host.health_reports.merges.insert(
                        BIOS_PROFILE_HEALTH_SOURCE.to_string(),
                        HealthReport::empty(BIOS_PROFILE_HEALTH_SOURCE.to_string()),
                    );
                }
                Ok::<_, ()>(bios_profile_health(&selection, &host, now))
            },
        );
    }

    #[test]
    fn escalate_stuck_polling_bios_setup_not_triggered_before_threshold() {
        let machine_controller_config = MachineStateControllerConfig::default();
        let result = escalate_stuck_polling_bios_setup(
            &machine_controller_config,
            0,
            chrono::Duration::minutes(10),
        )
        .unwrap();

        assert!(result.is_none());
    }

    #[test]
    fn escalate_stuck_polling_bios_setup_enters_handle_bios_job_failure_when_stuck() {
        let machine_controller_config = MachineStateControllerConfig::default();
        let info = escalate_stuck_polling_bios_setup(
            &machine_controller_config,
            0,
            chrono::Duration::minutes(16),
        )
        .unwrap()
        .expect("recovery should be triggered");
        let PollingBiosSetupOutcome::EnterRecovery(info) = info else {
            panic!("expected EnterRecovery");
        };
        assert_eq!(info.bios_job_id, None);
        assert_eq!(info.retry_count, 1);
        assert!(matches!(
            info.bios_config_state,
            BiosConfigState::HandleBiosJobFailure {
                power_state: ExpectedPowerState::Off,
                ..
            }
        ));
    }

    #[test]
    fn escalate_stuck_polling_bios_setup_respects_shared_retry_budget() {
        let machine_controller_config = MachineStateControllerConfig::default();
        let result = escalate_stuck_polling_bios_setup(
            &machine_controller_config,
            machine_controller_config.max_bios_config_retries,
            chrono::Duration::minutes(20),
        )
        .unwrap()
        .expect("expected Failed outcome");

        assert!(matches!(result, PollingBiosSetupOutcome::Failed { .. }));
    }

    #[test]
    fn try_bios_recovery_attempt_fails_when_budget_exhausted() {
        let machine_controller_config = MachineStateControllerConfig::default();
        let result = try_bios_recovery_attempt(
            &machine_controller_config,
            machine_controller_config.max_bios_config_retries,
            Some("job-1".to_string()),
            "job failed".to_string(),
        )
        .unwrap();

        assert!(matches!(result, BiosRecoveryAttemptOutcome::Failed { .. }));
    }

    #[test]
    fn escalate_stuck_polling_bios_setup_allows_last_budgeted_attempt() {
        let machine_controller_config = MachineStateControllerConfig::default();
        let outcome = escalate_stuck_polling_bios_setup(
            &machine_controller_config,
            machine_controller_config.max_bios_config_retries - 1,
            chrono::Duration::minutes(20),
        )
        .unwrap()
        .expect("last budgeted recovery should be allowed");

        let PollingBiosSetupOutcome::EnterRecovery(info) = outcome else {
            panic!("expected EnterRecovery");
        };
        assert_eq!(
            info.retry_count,
            machine_controller_config.max_bios_config_retries
        );
    }
}
