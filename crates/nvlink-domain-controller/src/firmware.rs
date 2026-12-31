/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Firmware upgrade of Domain members.
//!
//! The firmware backend accepts one rack per request, so the Domain submits one
//! job per member rack and keeps those jobs on the Domain row. Power shelves are
//! not Domain members; every power shelf in a member rack is upgraded with it.
//! A rack shared by several Domains is not supported yet: each of them would
//! request the same power shelves.

use std::collections::{BTreeMap, HashMap, HashSet};

use carbide_rack::firmware_object::rack_maintenance_access_token_key;
use carbide_rack::firmware_update::{
    load_compute_firmware_inventory, load_switch_firmware_device_info,
};
use carbide_secrets::credentials::Credentials;
use carbide_uuid::machine::HostMachineId;
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::rack::RackId;
use carbide_uuid::switch::SwitchId;
use component_manager::RackFirmwareUpdateRequest;
use db::nvlink_domain::members::{self, NvLinkDomainTray};
use db::{
    TransactionVending as _, host_machine_update as db_host_machine_update, machine as db_machine,
    machine_topology as db_machine_topology, power_options as db_power_options,
    power_shelf as db_power_shelf, rack as db_rack, switch as db_switch,
};
use model::machine::{HostMachine, HostReprovisionState, ManagedHostState};
use model::nvlink_domain::{
    NvLinkDomain, NvLinkDomainSnapshot, NvLinkDomainState, nvlink_domain_maintenance_initiator,
};
use model::power_manager::PowerState;
use model::rack::{
    FirmwareProgressState, FirmwareUpgradeDeviceStatus, FirmwareUpgradeJob, FirmwareUpgradeState,
    MaintenanceActivity, MaintenanceScope, RackFirmwareUpgradeState, RackFirmwareUpgradeStatus,
    RackMaintenanceState,
};
use sqlx::PgConnection;
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::maintenance::{domain_scope, next_state_after_firmware};
use crate::{NvLinkDomainStateHandlerContext, NvLinkDomainStateHandlerServices};

pub(crate) type Outcome = Result<StateHandlerOutcome<NvLinkDomainState>, StateHandlerError>;

/// Runs a firmware sub-state. Backend calls happen before the Domain row is
/// locked; persistence happens in a transaction that holds the lock.
pub(crate) async fn handle_firmware_upgrade(
    state: &mut NvLinkDomainSnapshot,
    firmware_state: &FirmwareUpgradeState,
    ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Outcome {
    let scope = domain_scope(state);
    if !scope.should_run(&firmware_activity()) {
        return Ok(transition(next_state_after_firmware(&scope)));
    }
    match firmware_state {
        FirmwareUpgradeState::Start => start(state, &scope, ctx).await,
        FirmwareUpgradeState::WaitForComplete => wait_for_complete(state, &scope, ctx).await,
    }
}

fn firmware_activity() -> MaintenanceActivity {
    MaintenanceActivity::FirmwareUpgrade {
        firmware_version: None,
        components: vec![],
        force_update: false,
    }
}

pub(crate) fn transition(
    maintenance_state: RackMaintenanceState,
) -> StateHandlerOutcome<NvLinkDomainState> {
    StateHandlerOutcome::transition(NvLinkDomainState::Maintenance { maintenance_state })
}

pub(crate) fn error(cause: impl Into<String>) -> StateHandlerOutcome<NvLinkDomainState> {
    let cause = cause.into();
    tracing::warn!(%cause, "Domain maintenance failed, transitioning to Error");
    StateHandlerOutcome::transition(NvLinkDomainState::Error { cause })
}

pub(crate) fn generic(error: impl std::fmt::Display) -> StateHandlerError {
    StateHandlerError::GenericError(eyre::eyre!("{error}"))
}

/// Discovered member devices of one rack selected by the maintenance scope.
#[derive(Debug, Default)]
pub(crate) struct RackTargets {
    pub(crate) machine_ids: Vec<HostMachineId>,
    pub(crate) switch_ids: Vec<SwitchId>,
}

/// Groups discovered members by rack. Returns None while any declared position
/// has no discovered tray.
pub(crate) async fn member_targets(
    state: &NvLinkDomainSnapshot,
    scope: &MaintenanceScope,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<Option<BTreeMap<RackId, RackTargets>>, StateHandlerError> {
    let mut conn = services
        .db_pool
        .acquire()
        .await
        .map_err(|e| generic(format!("failed to acquire database connection: {e}")))?;
    let members = members::resolve_domain_members(&mut *conn, &state.domain).await?;
    if members.iter().any(|member| member.tray.is_none()) {
        return Ok(None);
    }
    let mut targets = BTreeMap::<RackId, RackTargets>::new();
    for member in members {
        let rack = targets.entry(member.rack_id).or_default();
        match member.tray {
            Some(NvLinkDomainTray::Compute { machine_id, .. })
                if scope.is_full_rack() || scope.machine_ids.contains(&machine_id) =>
            {
                rack.machine_ids.push(machine_id)
            }
            Some(NvLinkDomainTray::Switch { switch_id, .. })
                if scope.is_full_rack() || scope.switch_ids.contains(&switch_id) =>
            {
                rack.switch_ids.push(switch_id)
            }
            _ => {}
        }
    }
    Ok(Some(targets))
}

/// Power shelves in a member rack that the scope selects.
pub(crate) async fn rack_power_shelf_ids(
    txn: &mut PgConnection,
    rack_id: &RackId,
    scope: &MaintenanceScope,
) -> Result<Vec<PowerShelfId>, StateHandlerError> {
    let mut ids = db_power_shelf::find_ids(
        &mut *txn,
        model::power_shelf::PowerShelfSearchFilter {
            rack_id: Some(rack_id.clone()),
            deleted: model::DeletedFilter::Exclude,
            ..Default::default()
        },
    )
    .await?;
    if !scope.is_full_rack() {
        ids.retain(|id| scope.power_shelf_ids.contains(id));
    }
    Ok(ids)
}

async fn desired_off_machine_ids(
    reader: impl db::db_read::DbReader<'_>,
    machine_ids: &[HostMachineId],
) -> Result<Vec<HostMachineId>, StateHandlerError> {
    if machine_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = db_power_options::get_by_ids(machine_ids, reader)
        .await?
        .into_iter()
        .filter(|options| options.desired_power_state == PowerState::Off)
        .map(|options| options.host_id)
        .collect::<Vec<_>>();
    ids.sort();
    Ok(ids)
}

pub(crate) fn join_ids<T: std::fmt::Display>(ids: &[T]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The rack's configured profile, if it names a known one.
async fn rack_profile(
    rack_id: &RackId,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<Option<model::rack_type::RackProfile>, StateHandlerError> {
    let rack = db_rack::find_by(
        &services.db_pool,
        db::ObjectColumnFilter::One(db_rack::IdColumn, rack_id),
    )
    .await?
    .pop();
    Ok(rack
        .and_then(|rack| rack.rack_profile_id)
        .and_then(|profile_id| services.rack_profiles.get(profile_id.as_str()).cloned()))
}

/// The profile every member rack of the Domain is maintained with: the
/// profile of its member rack at the lowest rack group index.
// TODO(#7302): take the firmware source and topology from a Domain profile
// instead of the Domain's first member rack.
pub(crate) async fn domain_profile(
    domain: &NvLinkDomain,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<Option<model::rack_type::RackProfile>, StateHandlerError> {
    let mut conn = services
        .db_pool
        .acquire()
        .await
        .map_err(|e| generic(format!("failed to acquire database connection: {e}")))?;
    let Some(rack_id) = members::first_declared_rack_id(&mut *conn, domain).await? else {
        return Ok(None);
    };
    drop(conn);
    rack_profile(&rack_id, services).await
}

/// The operator access token stored with a maintenance request that names its
/// own SOT JSON. The request API stores it under every member rack's key.
pub(crate) async fn requested_access_token(
    rack_id: &RackId,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<String, String> {
    match services
        .credential_manager
        .get_credentials(&rack_maintenance_access_token_key(rack_id))
        .await
    {
        Ok(Some(Credentials::UsernamePassword { password, .. })) => Ok(password),
        Ok(None) => Err(format!(
            "rack {rack_id} maintenance access token is not available"
        )),
        Err(e) => Err(format!(
            "failed to load rack {rack_id} maintenance access token: {e}"
        )),
    }
}

/// The Domain's firmware source: the operator's requested SOT JSON with the
/// Domain profile, or that profile's configured firmware object.
/// Returns Err with a Domain error cause when a requested source cannot be used.
pub(crate) async fn domain_source(
    domain: &NvLinkDomain,
    requested: Option<&str>,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<Result<Option<(model::rack_type::RackProfile, String)>, String>, StateHandlerError> {
    let profile = domain_profile(domain, services).await?;
    let Some(config_json) = requested else {
        return Ok(Ok(profile_firmware_object(domain, profile, services).await?));
    };
    Ok(match profile {
        Some(profile) => Ok(Some((profile, config_json.to_string()))),
        None => Err(format!(
            "domain {} rack profile is missing or unknown; cannot build RMS node descriptors",
            domain.id
        )),
    })
}

/// Loads the Domain profile's default firmware object. Without a known
/// profile or a firmware object there is no source and the step is skipped,
/// as Rack maintenance does. Fetch and JSON failures are returned so the step
/// retries.
async fn profile_firmware_object(
    domain: &NvLinkDomain,
    profile: Option<model::rack_type::RackProfile>,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<Option<(model::rack_type::RackProfile, String)>, StateHandlerError> {
    let domain_id = &domain.id;
    let Some(profile) = profile else {
        tracing::info!(%domain_id, "Domain rack profile is missing or unknown; no firmware source");
        return Ok(None);
    };
    let Some(firmware_object) = profile.firmware_object.as_ref() else {
        tracing::info!(%domain_id, "Domain rack profile has no firmware object; no firmware source");
        return Ok(None);
    };
    let config_json = services
        .firmware_object_fetcher
        .fetch(firmware_object.url.as_str(), firmware_object.fetch_timeout)
        .await
        .map_err(generic)?;
    serde_json::from_str::<std::collections::HashMap<String, serde::de::IgnoredAny>>(&config_json)
        .map_err(|e| {
            generic(format!(
                "configured SOT firmware object is not a JSON object: {e}"
            ))
        })?;
    Ok(Some((profile, config_json)))
}

async fn start(
    state: &mut NvLinkDomainSnapshot,
    scope: &MaintenanceScope,
    ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Outcome {
    let (requested, components, force_update) = scope
        .activities
        .iter()
        .find_map(|activity| match activity {
            MaintenanceActivity::FirmwareUpgrade {
                firmware_version,
                components,
                force_update,
            } => Some((
                firmware_version
                    .clone()
                    .filter(|json| !json.trim().is_empty()),
                components.clone(),
                *force_update,
            )),
            _ => None,
        })
        .unwrap_or_default();

    let Some(targets) = member_targets(state, scope, ctx.services).await? else {
        return Ok(StateHandlerOutcome::wait(
            "waiting for declared domain members before firmware upgrade".into(),
        ));
    };

    let mut sources = Vec::new();
    if targets
        .values()
        .any(|rack| !rack.machine_ids.is_empty() || !rack.switch_ids.is_empty())
    {
        match domain_source(&state.domain, requested.as_deref(), ctx.services).await? {
            Ok(Some((profile, config_json))) => {
                for (rack_id, rack) in &targets {
                    if !rack.machine_ids.is_empty() || !rack.switch_ids.is_empty() {
                        sources.push((rack_id, rack, profile.clone(), config_json.clone()));
                    }
                }
            }
            Ok(None) => {}
            Err(cause) => return Ok(error(cause)),
        }
    }
    if sources.is_empty() {
        tracing::info!(
            domain_id = %state.domain.id,
            "No member rack has a firmware source; skipping domain firmware upgrade"
        );
        return Ok(transition(next_state_after_firmware(scope)));
    }

    let machine_ids = sources
        .iter()
        .flat_map(|(_, rack, _, _)| rack.machine_ids.iter().copied())
        .collect::<Vec<_>>();
    let desired_off = desired_off_machine_ids(&ctx.services.db_pool, &machine_ids).await?;
    if !desired_off.is_empty() {
        return Ok(error(format!(
            "domain firmware upgrade cannot target machines whose desired power state is Off: {}",
            join_ids(&desired_off)
        )));
    }

    let Some(manager) = ctx.services.rack_firmware_update_manager.clone() else {
        return Ok(error("rack firmware update manager not configured"));
    };

    // Load every token before submitting, so a missing one fails the Domain
    // before any rack job runs.
    let mut access_tokens = BTreeMap::new();
    if requested.is_some() {
        for (rack_id, _, _, _) in &sources {
            match requested_access_token(rack_id, ctx.services).await {
                Ok(token) => access_tokens.insert((*rack_id).clone(), token),
                Err(cause) => return Ok(error(cause)),
            };
        }
    }

    // Load every rack's inventory before submitting, so a read failure cannot
    // strand a job the backend already accepted for an earlier rack.
    let mut prepared = Vec::with_capacity(sources.len());
    for (rack_id, rack, profile, config_json) in sources {
        let machines = load_compute_firmware_inventory(
            &ctx.services.db_pool,
            ctx.services.credential_manager.as_ref(),
            &rack.machine_ids,
        )
        .await
        .map_err(generic)?;
        let mut switches = Vec::with_capacity(rack.switch_ids.len());
        for switch_id in &rack.switch_ids {
            switches.push(
                load_switch_firmware_device_info(
                    &ctx.services.db_pool,
                    ctx.services.credential_manager.as_ref(),
                    switch_id,
                )
                .await
                .map_err(generic)?,
            );
        }
        prepared.push((rack_id, profile, config_json, machines, switches));
    }

    let mut jobs = BTreeMap::new();
    let mut submitted = Vec::new();
    for (rack_id, profile, config_json, machines, switches) in prepared {
        tracing::info!(
            domain_id = %state.domain.id,
            %rack_id,
            machine_count = machines.len(),
            switch_count = switches.len(),
            force_update,
            "Submitting domain firmware update for member rack"
        );
        let mut job = match manager
            .start_firmware_update(RackFirmwareUpdateRequest {
                rack_id,
                profile: &profile,
                config_json: &config_json,
                access_token: access_tokens.get(rack_id).map(String::as_str),
                force_update,
                components: &components,
                machines,
                switches,
            })
            .await
        {
            Ok(job) => job,
            Err(e) => {
                // Racks already submitted keep running in the backend, so their
                // devices must still be coordinated; stop submitting and fail
                // the Domain once they finish.
                tracing::warn!(
                    domain_id = %state.domain.id,
                    %rack_id,
                    error = %e,
                    "Domain firmware update submission failed for member rack"
                );
                let now = chrono::Utc::now();
                jobs.insert(
                    rack_id.clone(),
                    FirmwareUpgradeJob {
                        firmware_id: Some(format!("submission failed: {e}")),
                        status: Some(FirmwareProgressState::Failed),
                        started_at: Some(now),
                        completed_at: Some(now),
                        ..Default::default()
                    },
                );
                break;
            }
        };
        job.started_at = Some(chrono::Utc::now());
        jobs.insert(rack_id.clone(), job);
        submitted.push(rack_id);
    }

    if submitted.is_empty() {
        let mut txn = ctx.services.db_pool.txn_begin().await?;
        db::nvlink_domain::lifecycle::lock_controller_state(&mut txn, state)
            .await?
            .check_applied()?;
        db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
            &mut txn,
            &state.domain.id,
            &jobs,
        )
        .await?;
        let cause = submission_failure(&jobs);
        state.firmware_upgrade_jobs = jobs;
        return Ok(error(cause).with_txn(txn));
    }

    let initiator = nvlink_domain_maintenance_initiator(&state.domain.id);
    let mut txn = ctx.services.db_pool.txn_begin().await?;
    db::nvlink_domain::lifecycle::lock_controller_state(&mut txn, state)
        .await?
        .check_applied()?;
    for rack_id in submitted {
        let rack = &targets[rack_id];
        let power_shelf_ids = rack_power_shelf_ids(&mut txn, rack_id, scope).await?;
        for machine_id in &rack.machine_ids {
            db_host_machine_update::trigger_host_reprovisioning_request(
                &mut txn, &initiator, machine_id,
            )
            .await?;
            db_machine::update_rack_fw_details(&mut txn, machine_id, None).await?;
        }
        for switch_id in &rack.switch_ids {
            db_switch::set_switch_reprovisioning_requested(
                &mut txn,
                *switch_id,
                &initiator,
                scope.activities.clone(),
            )
            .await?;
            db_switch::update_firmware_upgrade_status(&mut txn, *switch_id, None).await?;
        }
        for power_shelf_id in power_shelf_ids {
            db_power_shelf::set_power_shelf_reprovisioning_requested(
                &mut txn,
                power_shelf_id,
                &initiator,
                scope.activities.clone(),
            )
            .await?;
            db_power_shelf::update_firmware_upgrade_status(&mut txn, power_shelf_id, None).await?;
        }
    }
    db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(&mut txn, &state.domain.id, &jobs)
        .await?;
    state.firmware_upgrade_jobs = jobs;

    Ok(transition(RackMaintenanceState::FirmwareUpgrade {
        rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
    })
    .with_txn(txn))
}

fn device_status(
    job: &FirmwareUpgradeJob,
    device: &FirmwareUpgradeDeviceStatus,
) -> RackFirmwareUpgradeStatus {
    let status = match &device.status {
        FirmwareProgressState::Completed => RackFirmwareUpgradeState::Completed,
        FirmwareProgressState::Failed => RackFirmwareUpgradeState::Failed {
            cause: device
                .error_message
                .clone()
                .filter(|message| !message.trim().is_empty())
                .unwrap_or_else(|| format!("RMS reported failure for {}", device.mac)),
        },
        FirmwareProgressState::InProgress => RackFirmwareUpgradeState::InProgress,
        FirmwareProgressState::Pending | FirmwareProgressState::Unknown(_) => {
            RackFirmwareUpgradeState::Started
        }
    };
    RackFirmwareUpgradeStatus {
        task_id: device
            .job_id
            .clone()
            .or_else(|| device.parent_job_id.clone())
            .or_else(|| job.job_id.clone())
            .unwrap_or_else(|| "unknown".to_string()),
        status,
        started_at: job.started_at,
        ended_at: device
            .status
            .is_terminal()
            .then(|| job.completed_at.unwrap_or_else(chrono::Utc::now)),
    }
}

/// Resolves a backend device by managed ID, falling back to its BMC MAC.
async fn resolve_machine(
    txn: &mut PgConnection,
    device: &FirmwareUpgradeDeviceStatus,
) -> Result<Option<HostMachineId>, StateHandlerError> {
    if !device.node_id.is_empty() {
        return Ok(device.node_id.parse().ok());
    }
    let Ok(mac) = device.mac.parse::<mac_address::MacAddress>() else {
        return Ok(None);
    };
    Ok(db_machine_topology::find_machine_id_by_bmc_mac::<HostMachineId>(txn, mac).await?)
}

async fn resolve_switch(
    txn: &mut PgConnection,
    rack_id: &RackId,
    device: &FirmwareUpgradeDeviceStatus,
) -> Result<Option<SwitchId>, StateHandlerError> {
    if !device.node_id.is_empty() {
        return Ok(device.node_id.parse().ok());
    }
    let Ok(mac) = device.mac.parse::<mac_address::MacAddress>() else {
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

async fn resolve_power_shelf(
    txn: &mut PgConnection,
    rack_id: &RackId,
    device: &FirmwareUpgradeDeviceStatus,
) -> Result<Option<PowerShelfId>, StateHandlerError> {
    if !device.node_id.is_empty() {
        return Ok(device.node_id.parse().ok());
    }
    let Ok(mac) = device.mac.parse::<mac_address::MacAddress>() else {
        return Ok(None);
    };
    Ok(db_power_shelf::find_ids(
        txn,
        model::power_shelf::PowerShelfSearchFilter {
            bmc_mac: Some(mac),
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        },
    )
    .await?
    .first()
    .copied())
}

/// Copies one rack job's per-device results onto the devices, where their
/// controllers read them to leave `WaitingForRackFirmwareUpgrade`.
async fn record_device_statuses(
    txn: &mut PgConnection,
    rack_id: &RackId,
    job: &FirmwareUpgradeJob,
    power_shelf_ids: &[PowerShelfId],
) -> Result<(), StateHandlerError> {
    for device in &job.machines {
        if let Some(machine_id) = resolve_machine(txn, device).await? {
            let mut status = device_status(job, device);
            if let Some(previous) = db_machine::find_one(
                &mut *txn,
                &machine_id,
                model::machine::machine_search_config::MachineSearchConfig::default(),
            )
            .await?
            .and_then(|machine| machine.rack_fw_details)
            .filter(|previous| previous.task_id == status.task_id)
            {
                status.started_at = previous.started_at;
            }
            db_machine::update_rack_fw_details(txn, &machine_id, Some(&status)).await?;
        }
    }
    for device in &job.switches {
        if let Some(switch_id) = resolve_switch(txn, rack_id, device).await? {
            let status = device_status(job, device);
            db_switch::update_firmware_upgrade_status(txn, switch_id, Some(&status)).await?;
        }
    }
    for device in &job.power_shelves {
        if let Some(power_shelf_id) = resolve_power_shelf(txn, rack_id, device).await? {
            let status = device_status(job, device);
            db_power_shelf::update_firmware_upgrade_status(txn, power_shelf_id, Some(&status))
                .await?;
        }
    }
    // When the backend does not report power shelves, mark the requested ones
    // complete so their controllers can leave WaitingForRackFirmwareUpgrade.
    if job.power_shelves.is_empty() && !power_shelf_ids.is_empty() {
        let status = RackFirmwareUpgradeStatus {
            task_id: job.job_id.clone().unwrap_or_else(|| "unknown".to_string()),
            status: RackFirmwareUpgradeState::Completed,
            started_at: job.started_at,
            ended_at: Some(chrono::Utc::now()),
        };
        for power_shelf_id in power_shelf_ids {
            db_power_shelf::update_firmware_upgrade_status(txn, *power_shelf_id, Some(&status))
                .await?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeviceOutcome {
    Waiting,
    Completed,
    Failed,
}

fn machine_outcome(machine: &HostMachine) -> DeviceOutcome {
    match &machine.state.value {
        ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::WaitingForRackFirmwareUpgrade,
            ..
        } => DeviceOutcome::Waiting,
        ManagedHostState::HostReprovision {
            reprovision_state: HostReprovisionState::FailedFirmwareUpgrade { .. },
            ..
        }
        | ManagedHostState::Failed { .. } => DeviceOutcome::Failed,
        // A later HostReprovision sub-state is the success path.
        ManagedHostState::HostReprovision { .. } => DeviceOutcome::Completed,
        // The request is posted but the controller has not picked it up yet.
        _ if machine.host_reprovision_requested.is_some() => DeviceOutcome::Waiting,
        _ => DeviceOutcome::Completed,
    }
}

fn switch_outcome(switch: &model::switch::Switch) -> DeviceOutcome {
    use model::switch::{ReProvisioningState, SwitchControllerState};
    match &switch.controller_state.value {
        SwitchControllerState::ReProvisioning {
            reprovisioning_state: ReProvisioningState::WaitingForRackFirmwareUpgrade,
        } => DeviceOutcome::Waiting,
        SwitchControllerState::ReProvisioning {
            reprovisioning_state:
                ReProvisioningState::WaitingForNVOSUpgrade
                | ReProvisioningState::WaitingForNMXCConfigure,
        } => DeviceOutcome::Completed,
        SwitchControllerState::Error { .. } => DeviceOutcome::Failed,
        SwitchControllerState::Ready if switch.switch_reprovisioning_requested.is_some() => {
            DeviceOutcome::Waiting
        }
        _ => DeviceOutcome::Completed,
    }
}

fn power_shelf_outcome(power_shelf: &model::power_shelf::PowerShelf) -> DeviceOutcome {
    use model::power_shelf::{PowerShelfControllerState, ReProvisioningState};
    match &power_shelf.controller_state.value {
        PowerShelfControllerState::ReProvisioning {
            reprovisioning_state: ReProvisioningState::WaitingForRackFirmwareUpgrade,
        } => DeviceOutcome::Waiting,
        PowerShelfControllerState::Error { .. } => DeviceOutcome::Failed,
        PowerShelfControllerState::Ready
            if power_shelf.power_shelf_reprovisioning_requested.is_some() =>
        {
            DeviceOutcome::Waiting
        }
        _ => DeviceOutcome::Completed,
    }
}

async fn wait_for_complete(
    state: &mut NvLinkDomainSnapshot,
    scope: &MaintenanceScope,
    ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Outcome {
    if state.firmware_upgrade_jobs.is_empty() {
        return Ok(StateHandlerOutcome::wait(
            "firmware upgrade: no job recorded yet".into(),
        ));
    }
    let Some(targets) = member_targets(state, scope, ctx.services).await? else {
        return Ok(StateHandlerOutcome::wait(
            "waiting for declared domain members during firmware upgrade".into(),
        ));
    };
    let Some(manager) = ctx.services.rack_firmware_update_manager.clone() else {
        return Ok(error("rack firmware update manager not configured"));
    };
    let mut jobs = BTreeMap::new();
    for (rack_id, job) in &state.firmware_upgrade_jobs {
        if is_submission_failure(job) {
            jobs.insert(rack_id.clone(), job.clone());
            continue;
        }
        let mut polled = manager
            .get_firmware_update_status(job)
            .await
            .map_err(generic)?;
        polled.started_at = job.started_at;
        jobs.insert(rack_id.clone(), polled);
    }

    let initiator = nvlink_domain_maintenance_initiator(&state.domain.id);
    let mut txn = ctx.services.db_pool.txn_begin().await?;
    db::nvlink_domain::lifecycle::lock_controller_state(&mut txn, state)
        .await?
        .check_applied()?;

    let mut machine_ids = Vec::new();
    let mut switch_ids = Vec::new();
    let mut power_shelf_ids = Vec::new();
    let mut device_racks = HashMap::new();
    for (rack_id, job) in jobs.iter().filter(|(_, job)| !is_submission_failure(job)) {
        let rack = targets.get(rack_id);
        let machines = rack
            .iter()
            .flat_map(|rack| rack.machine_ids.iter().copied());
        let switches = rack.iter().flat_map(|rack| rack.switch_ids.iter().copied());
        let shelves = rack_power_shelf_ids(&mut txn, rack_id, scope).await?;
        device_racks.extend(
            machines
                .clone()
                .map(|id| id.to_string())
                .chain(switches.clone().map(|id| id.to_string()))
                .chain(shelves.iter().map(ToString::to_string))
                .map(|id| (id, rack_id.clone())),
        );
        machine_ids.extend(machines);
        switch_ids.extend(switches);
        record_device_statuses(&mut txn, rack_id, job, &shelves).await?;
        power_shelf_ids.extend(shelves);
    }

    let machines = if machine_ids.is_empty() {
        Vec::new()
    } else {
        db_machine::find(
            &mut *txn,
            db::ObjectFilter::List(&machine_ids),
            model::machine::machine_search_config::MachineSearchConfig::default(),
        )
        .await?
    };

    // A Ready host whose desired power state is Off cannot run firmware work.
    let ready_requested = machines
        .iter()
        .filter(|machine| matches!(machine.state.value, ManagedHostState::Ready))
        .filter(|machine| {
            machine
                .host_reprovision_requested
                .as_ref()
                .is_some_and(|request| request.initiator == initiator)
        })
        .map(|machine| machine.id)
        .collect::<Vec<_>>();
    let power_blocked = desired_off_machine_ids(&mut *txn, &ready_requested).await?;
    // A blocked host fails in its own rack's job, which keeps the result across
    // iterations; accepted work elsewhere is still followed to completion.
    for machine_id in &power_blocked {
        db_host_machine_update::clear_ready_host_reprovisioning_request(
            &mut txn, machine_id, &initiator,
        )
        .await?;
        if let Some(job) = device_racks
            .get(&machine_id.to_string())
            .and_then(|rack_id| jobs.get_mut(rack_id))
        {
            let device = fail_machine(
                job,
                machine_id,
                "machine is Ready with desired power state Off".into(),
            );
            let status = device_status(job, &device);
            db_machine::update_rack_fw_details(&mut txn, machine_id, Some(&status)).await?;
        }
    }

    let switches = if switch_ids.is_empty() {
        Vec::new()
    } else {
        db_switch::find_by(
            &mut *txn,
            db::ObjectColumnFilter::List(db_switch::IdColumn, &switch_ids),
        )
        .await?
    };
    let power_shelves = if power_shelf_ids.is_empty() {
        Vec::new()
    } else {
        db_power_shelf::find_by(
            &mut *txn,
            db::ObjectColumnFilter::List(db_power_shelf::IdColumn, &power_shelf_ids),
        )
        .await?
    };

    // A device its rack job records as failed has finished, whatever its own
    // controller shows.
    let failed_in_job = jobs
        .values()
        .flat_map(FirmwareUpgradeJob::all_devices)
        .filter(|device| device.status == FirmwareProgressState::Failed)
        .map(|device| device.node_id.as_str())
        .filter(|id| !id.is_empty())
        .collect::<HashSet<_>>();
    // Hosts blocked in this iteration were loaded before their requests were
    // cleared.
    let blocked = power_blocked
        .iter()
        .map(ToString::to_string)
        .collect::<HashSet<_>>();
    let settle = |id: String, outcome: DeviceOutcome| {
        let outcome = match outcome {
            _ if blocked.contains(&id) => DeviceOutcome::Failed,
            DeviceOutcome::Completed if failed_in_job.contains(id.as_str()) => {
                DeviceOutcome::Failed
            }
            outcome => outcome,
        };
        (id, outcome)
    };
    let mut outcomes = Vec::new();
    outcomes.extend(
        machines
            .iter()
            .map(|m| settle(m.id.to_string(), machine_outcome(m))),
    );
    outcomes.extend(
        switches
            .iter()
            .map(|s| settle(s.id.to_string(), switch_outcome(s))),
    );
    outcomes.extend(
        power_shelves
            .iter()
            .map(|p| settle(p.id.to_string(), power_shelf_outcome(p))),
    );
    let ids_with = |wanted: DeviceOutcome| {
        let mut ids = outcomes
            .iter()
            .filter(|(_, outcome)| *outcome == wanted)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    let pending = ids_with(DeviceOutcome::Waiting);
    let failed = ids_with(DeviceOutcome::Failed);
    let total = outcomes.len();

    if !pending.is_empty() {
        db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
            &mut txn,
            &state.domain.id,
            &jobs,
        )
        .await?;
        state.firmware_upgrade_jobs = jobs;
        return Ok(StateHandlerOutcome::wait(format!(
            "firmware upgrade: waiting for device controllers (completed={}, failed={}, pending={}/{total}; pending devices: [{}])",
            total - pending.len() - failed.len(),
            failed.len(),
            pending.len(),
            pending.join(", "),
        ))
        .with_txn(txn));
    }

    let failed_racks = failed
        .iter()
        .filter_map(|id| device_racks.get(id))
        .cloned()
        .collect::<HashSet<_>>();
    finish_jobs(&mut jobs, &failed_racks);

    if !failed.is_empty() {
        db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
            &mut txn,
            &state.domain.id,
            &jobs,
        )
        .await?;
        state.firmware_upgrade_jobs = jobs;
        return Ok(error(format!(
            "firmware upgrade failed: {}/{total} devices failed; failed devices: [{}]",
            failed.len(),
            failed.join(", ")
        ))
        .with_txn(txn));
    }

    if jobs.values().any(is_submission_failure) {
        let cause = submission_failure(&jobs);
        db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
            &mut txn,
            &state.domain.id,
            &jobs,
        )
        .await?;
        state.firmware_upgrade_jobs = jobs;
        return Ok(error(cause).with_txn(txn));
    }

    db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(&mut txn, &state.domain.id, &jobs)
        .await?;
    state.firmware_upgrade_jobs = jobs;
    let next = next_state_after_firmware(scope);
    tracing::info!(
        domain_id = %state.domain.id,
        completed_device_count = total,
        next_state = %next,
        "Domain firmware upgrade complete"
    );
    Ok(transition(next).with_txn(txn))
}

/// A rack whose submission was rejected has no backend handle to poll.
fn is_submission_failure(job: &FirmwareUpgradeJob) -> bool {
    job.job_id.is_none()
        && job.batch_job_ids.is_empty()
        && job.status == Some(FirmwareProgressState::Failed)
}

fn submission_failure(jobs: &BTreeMap<RackId, FirmwareUpgradeJob>) -> String {
    let failures = jobs
        .iter()
        .filter(|(_, job)| is_submission_failure(job))
        .map(|(rack_id, job)| {
            format!(
                "{rack_id} ({})",
                job.firmware_id.as_deref().unwrap_or("submission failed")
            )
        })
        .collect::<Vec<_>>();
    format!(
        "firmware update submission failed for racks: [{}]",
        failures.join(", ")
    )
}

/// Settles each submitted rack from its own devices once none is pending: a
/// rack fails only when one of its devices failed, so a failure elsewhere in
/// the Domain does not overwrite a rack that finished.
fn finish_jobs(jobs: &mut BTreeMap<RackId, FirmwareUpgradeJob>, failed_racks: &HashSet<RackId>) {
    let now = chrono::Utc::now();
    for (rack_id, job) in jobs.iter_mut() {
        if is_submission_failure(job) {
            continue;
        }
        let failed = failed_racks.contains(rack_id)
            || job
                .all_devices()
                .any(|device| device.status == FirmwareProgressState::Failed);
        job.status = Some(if failed {
            FirmwareProgressState::Failed
        } else {
            FirmwareProgressState::Completed
        });
        job.completed_at.get_or_insert(now);
    }
}

/// Keep failed compute requests visible after clearing the maintenance scope.
pub(crate) async fn retain_compute_failure(
    txn: &mut PgConnection,
    state: &mut NvLinkDomainSnapshot,
) -> Result<(), StateHandlerError> {
    let Some(scope) = state.config.maintenance_requested.as_ref() else {
        return Ok(());
    };
    if !scope.should_run(&firmware_activity()) {
        return Ok(());
    }

    let targets = if scope.is_full_rack() {
        members::compute_ids_by_rack(txn, &state.domain).await?
    } else if let Some(rack_id) = &scope.requested_rack_id
        && !scope.machine_ids.is_empty()
    {
        BTreeMap::from([(rack_id.clone(), scope.machine_ids.clone())])
    } else {
        return Ok(());
    };

    let now = chrono::Utc::now();
    let mut changed = false;
    for (rack_id, machine_ids) in targets {
        let job = state.firmware_upgrade_jobs.entry(rack_id).or_default();
        if job.status == Some(FirmwareProgressState::Completed) {
            continue;
        }
        // A dispatched job owns its device list even if inventory has changed.
        if job.machines.is_empty() && job.job_id.is_none() && job.batch_job_ids.is_empty() {
            for id in machine_ids {
                fail_machine(
                    job,
                    &id,
                    "Domain firmware upgrade failed before device status was recorded".into(),
                );
            }
        } else if job.status == Some(FirmwareProgressState::Failed) {
            continue;
        }
        job.status = Some(FirmwareProgressState::Failed);
        job.started_at.get_or_insert(now);
        job.completed_at.get_or_insert(now);
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
        txn,
        &state.domain.id,
        &state.firmware_upgrade_jobs,
    )
    .await?;
    Ok(())
}

/// Records `machine_id` as failed in its rack job, adding it when the backend
/// did not report it, and returns the recorded device.
fn fail_machine(
    job: &mut FirmwareUpgradeJob,
    machine_id: &HostMachineId,
    cause: String,
) -> FirmwareUpgradeDeviceStatus {
    let node_id = machine_id.to_string();
    let index = match job
        .machines
        .iter()
        .position(|device| device.node_id == node_id)
    {
        Some(index) => index,
        None => {
            job.machines.push(FirmwareUpgradeDeviceStatus {
                node_id,
                mac: String::new(),
                bmc_ip: String::new(),
                status: FirmwareProgressState::Failed,
                job_id: None,
                parent_job_id: None,
                error_message: None,
            });
            job.machines.len() - 1
        }
    };
    let device = &mut job.machines[index];
    device.status = FirmwareProgressState::Failed;
    device.error_message = Some(cause);
    device.clone()
}
