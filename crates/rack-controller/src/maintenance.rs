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

//! Handler for RackState::Maintenance.

use std::collections::HashSet;
use std::fmt::Write;

use carbide_instrument::Event;
use carbide_rack::firmware_object::{
    ANY_RACK_HARDWARE_TYPE, profile_hardware_type_wire_value, rack_maintenance_access_token_key,
    rms_access_token_or_noauth,
};
use carbide_rack::firmware_update::{
    RackFirmwareInventory, RackSwitchFirmwareInventory, firmware_type_for_profile,
    load_compute_firmware_inventory, load_rack_firmware_inventory,
    load_rack_switch_firmware_inventory, load_switch_firmware_device_info,
};
use carbide_rack::rms_node_type::switch_node_identity_for_profile;
use carbide_rack_controller::context::RackStateHandlerContextObjects;
use carbide_rack_controller::fabric_manager::{
    observed_primary_switch, persist_fabric_manager_statuses, persist_primary_switch,
    switch_endpoint_from_firmware_device, validate_switch_inventory_for_nmx_cluster,
};
use carbide_rack_controller::validating::strip_rv_labels;
use carbide_secrets::credentials::{CredentialKey, CredentialManager, Credentials};
use carbide_uuid::machine::HostMachineId;
use carbide_uuid::rack::{RackId, RackProfileId};
use carbide_uuid::switch::SwitchId;
use component_manager::component_manager::ComponentManager;
use component_manager::config::{
    SwitchMtlsService, effective_switch_mtls_services, switch_mtls_services_as_i32,
};
use component_manager::error::ComponentManagerError;
use component_manager::nv_switch_manager::{
    ScaleUpFabricManagerJobStatus, SwitchCertificateEndpoint, SwitchPasswordRotationState,
};
use component_manager::{NvosUpdateRequest, RackFirmwareUpdateRequest};
use db::db_read::{DbReader, PgPoolReader};
use db::{
    TransactionVending as _, host_machine_update as db_host_machine_update, machine as db_machine,
    machine_topology as db_machine_topology, power_options as db_power_options,
    power_shelf as db_power_shelf, rack as db_rack, switch as db_switch,
};
use model::component_manager::ConfigureSwitchCertificateState;
use model::machine::{HostMachine, MachineMaintenanceOperation, ManagedHostState};
use model::rack::{
    ConfigureNmxClusterState, FirmwareProgressState, FirmwareUpgradeDeviceStatus,
    FirmwareUpgradeJob, FirmwareUpgradeState, MaintenanceActivity, MaintenanceScope,
    NvosPasswordUpdateState, NvosUpdateState, NvosUpdateSwitchStatus, Rack,
    RackErrorRecoveryPolicy, RackFirmwareUpgradeState, RackFirmwareUpgradeStatus,
    RackMaintenanceState, RackPowerState, RackState, RackValidationState, SwitchNvosUpdateState,
    SwitchNvosUpdateStatus,
};
use model::rack_type::RackProfile;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate as carbide_rack_controller;

/// Strips all `rv.*` metadata labels from every machine in the rack.
///
/// Called on `Maintenance(Completed)` to ensure machines enter the next
/// validation cycle with a clean slate. RVS is expected to re-populate these
/// labels when it starts a new run.
async fn clear_rv_labels(
    rack: &Rack,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<(), StateHandlerError> {
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;

    let machines = super::get_machines_from_rack(rack, &mut txn).await?;

    for machine in machines.into_iter() {
        let mut metadata = machine.metadata;
        let id = machine.id;
        let ver = machine.version;

        if strip_rv_labels(&mut metadata) {
            db_machine::update_metadata(&mut txn, &id, ver, metadata).await?;
        }
    }

    txn.commit()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    Ok(())
}

async fn request_compute_host_restarts(
    rack: &mut Rack,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    let mut machines = super::get_machines_from_rack(rack, txn.as_mut()).await?;
    let automatic = is_automatic_ingestion(rack);
    if automatic {
        if let Some(job) = &rack.firmware_upgrade_job {
            let admitted = submitted_firmware_machine_ids(txn.as_mut(), job).await?;
            machines.retain(|machine| {
                admitted.contains(&machine.id.into())
                    && !matches!(machine.state.value, ManagedHostState::Assigned { .. })
            });
        } else {
            machines.retain(|machine| {
                matches!(machine.state.value, ManagedHostState::Ready)
                    && machine.host_reprovision_requested.is_none()
                    && machine.machine_maintenance_requested.is_none()
            });
        }
    }
    // Match allocation's lock order when claiming multiple hosts.
    machines.sort_by_key(|machine| machine.id);

    let machine_ids = machines
        .iter()
        .map(|machine| HostMachineId::from(machine.id))
        .collect::<Vec<_>>();
    let desired_off_ids = desired_off_machine_ids(txn.as_mut(), &machine_ids).await?;
    if automatic {
        machines.retain(|machine| !desired_off_ids.contains(&machine.id.into()));
    }
    if !automatic && !desired_off_ids.is_empty() {
        txn.rollback()
            .await
            .map_err(StateHandlerError::from_transaction)?;
        let rack_id = rack.id.clone();
        return transition_to_rack_error(
            &rack_id,
            rack,
            format!(
                "rack power sequence cannot target machines whose desired power state is Off: {}",
                format_machine_ids(&desired_off_ids)
            ),
            ctx,
        )
        .await;
    }

    let unavailable_machine_ids = machines
        .iter()
        .filter(|machine| {
            !machine.state.value.accepts_maintenance_request()
                || machine.machine_maintenance_requested.is_some()
        })
        .map(|machine| machine.id.to_string())
        .collect::<Vec<_>>();
    if !unavailable_machine_ids.is_empty() {
        txn.rollback()
            .await
            .map_err(StateHandlerError::from_transaction)?;
        return Ok(StateHandlerOutcome::wait(format!(
            "waiting to request compute host restarts; unavailable machines: {}",
            unavailable_machine_ids.join(", ")
        )));
    }

    let initiator = rack_maintenance_initiator(&rack.id);
    for machine in &machines {
        if !db_machine::try_set_machine_maintenance_requested(
            txn.as_mut(),
            machine.id,
            &initiator,
            MachineMaintenanceOperation::Reboot,
        )
        .await?
        {
            txn.rollback()
                .await
                .map_err(StateHandlerError::from_transaction)?;
            return Ok(StateHandlerOutcome::wait(format!(
                "machine {} is no longer eligible for the rack restart request",
                machine.id
            )));
        }
    }

    tracing::info!(
        rack_id = %rack.id,
        machine_count = machines.len(),
        "Requested compute host restarts for rack power sequence"
    );
    let machine_ids = machines.iter().map(|machine| machine.id.into()).collect();

    Ok(StateHandlerOutcome::transition(RackState::Maintenance {
        maintenance_state: RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PowerReset,
            restart_machine_ids: Some(machine_ids),
        },
    })
    .with_txn(txn))
}

async fn wait_for_compute_host_restarts(
    rack: &mut Rack,
    requested_machine_ids: &[HostMachineId],
    scope: &MaintenanceScope,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let mut machines =
        super::get_machines_from_rack(rack, &mut PgPoolReader::from(ctx.services.db_pool.clone()))
            .await?;
    let current_machine_ids = machines
        .iter()
        .map(|machine| HostMachineId::from(machine.id))
        .collect::<std::collections::HashSet<_>>();
    let requested_machine_ids = requested_machine_ids
        .iter()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    if is_automatic_ingestion(rack) {
        // Deleted or detached targets no longer block this batch. Keep the saved
        // IDs and state version unchanged so remaining targets retain the original
        // reboot-completion boundary and new arrivals cannot restart the batch.
        machines.retain(|machine| requested_machine_ids.contains(&machine.id.into()));
    } else if current_machine_ids != requested_machine_ids {
        tracing::info!(
            rack_id = %rack.id,
            "Compute host membership changed while restarts were in progress; restarting the current set"
        );
        return request_compute_host_restarts(rack, ctx).await;
    }

    let initiator = rack_maintenance_initiator(&rack.id);
    if let Some(machine) = machines.iter().find(|machine| {
        machine
            .machine_maintenance_requested
            .as_ref()
            .is_some_and(|request| {
                request.initiator != initiator
                    || !matches!(
                        request.operation,
                        MachineMaintenanceOperation::Reboot
                            | MachineMaintenanceOperation::Reset { .. }
                    )
            })
    }) {
        let rack_id = rack.id.clone();
        return transition_to_rack_error(
            &rack_id,
            rack,
            format!(
                "compute host {} rack restart request was replaced by another maintenance request",
                machine.id
            ),
            ctx,
        )
        .await;
    }

    let incomplete_machine_ids = machines
        .iter()
        .filter(|machine| {
            machine.machine_maintenance_requested.is_some()
                // Reuse the Scout RebootCompleted observation used by machine validation.
                // A cleared request only means the power-control call succeeded.
                || machine.status.last_reboot_time.is_none_or(|reported_at| {
                    reported_at <= rack.controller_state.version.timestamp()
                })
        })
        .map(|machine| machine.id.to_string())
        .collect::<Vec<_>>();

    if !incomplete_machine_ids.is_empty() {
        return Ok(StateHandlerOutcome::wait(format!(
            "waiting for compute host restarts to complete: {}",
            incomplete_machine_ids.join(", ")
        )));
    }

    let next = next_state_after_power(scope);
    tracing::info!(
        rack_id = %rack.id,
        machine_count = machines.len(),
        next_state = %next,
        "Compute host restarts completed, advancing rack maintenance"
    );
    Ok(StateHandlerOutcome::transition(RackState::Maintenance {
        maintenance_state: next,
    }))
}

fn rack_maintenance_initiator(rack_id: &RackId) -> String {
    format!("rack-{rack_id}")
}

async fn trigger_rack_firmware_reprovisioning_requests(
    txn: &mut sqlx::PgConnection,
    rack_id: &RackId,
    machine_ids: &[carbide_uuid::machine::HostMachineId],
    switch_ids: &[carbide_uuid::switch::SwitchId],
    power_shelf_ids: &[carbide_uuid::power_shelf::PowerShelfId],
    activities: &[MaintenanceActivity],
) -> Result<(), StateHandlerError> {
    let initiator = rack_maintenance_initiator(rack_id);
    for machine_id in machine_ids {
        db_host_machine_update::trigger_host_reprovisioning_request(txn, &initiator, machine_id)
            .await?;
    }
    for switch_id in switch_ids {
        db_switch::set_switch_reprovisioning_requested(
            txn,
            *switch_id,
            &initiator,
            activities.to_vec(),
        )
        .await?;
    }
    for power_shelf_id in power_shelf_ids {
        db_power_shelf::set_power_shelf_reprovisioning_requested(
            txn,
            *power_shelf_id,
            &initiator,
            activities.to_vec(),
        )
        .await?;
    }
    Ok(())
}

async fn clear_rack_firmware_device_statuses(
    txn: &mut sqlx::PgConnection,
    machine_ids: &[carbide_uuid::machine::HostMachineId],
    switch_ids: &[carbide_uuid::switch::SwitchId],
    power_shelf_ids: &[carbide_uuid::power_shelf::PowerShelfId],
) -> Result<(), StateHandlerError> {
    for machine_id in machine_ids {
        db_machine::update_rack_fw_details(txn, machine_id, None).await?;
    }
    for switch_id in switch_ids {
        db_switch::update_firmware_upgrade_status(txn, *switch_id, None).await?;
    }
    for power_shelf_id in power_shelf_ids {
        db_power_shelf::update_firmware_upgrade_status(txn, *power_shelf_id, None).await?;
    }
    Ok(())
}

async fn clear_nvos_update_statuses(
    txn: &mut sqlx::PgConnection,
    switch_ids: &[carbide_uuid::switch::SwitchId],
) -> Result<(), StateHandlerError> {
    for switch_id in switch_ids {
        db_switch::update_nvos_update_status(txn, *switch_id, None).await?;
    }
    Ok(())
}

#[derive(Debug)]
struct RackMaintenanceTargetIds {
    machine_ids: Vec<carbide_uuid::machine::HostMachineId>,
    switch_ids: Vec<carbide_uuid::switch::SwitchId>,
    power_shelf_ids: Vec<carbide_uuid::power_shelf::PowerShelfId>,
}

async fn load_rack_maintenance_target_ids(
    txn: &mut sqlx::PgConnection,
    rack_id: &RackId,
    scope: &MaintenanceScope,
) -> Result<RackMaintenanceTargetIds, StateHandlerError> {
    let machine_ids = load_scoped_machines(txn, rack_id, scope)
        .await?
        .into_iter()
        .map(|machine| machine.id)
        .collect();

    let mut switch_ids = db_switch::find_ids(
        &mut *txn,
        model::switch::SwitchSearchFilter {
            rack_id: Some(rack_id.clone()),
            deleted: model::DeletedFilter::Exclude,
            ..Default::default()
        },
    )
    .await?;
    if !scope.is_full_rack() {
        let requested: std::collections::HashSet<_> = scope.switch_ids.iter().collect();
        switch_ids.retain(|id| requested.contains(id));
    }

    let mut power_shelf_ids = db_power_shelf::find_ids(
        &mut *txn,
        model::power_shelf::PowerShelfSearchFilter {
            rack_id: Some(rack_id.clone()),
            deleted: model::DeletedFilter::Exclude,
            ..Default::default()
        },
    )
    .await?;
    power_shelf_ids = filter_power_shelf_ids_by_scope(power_shelf_ids, scope);

    Ok(RackMaintenanceTargetIds {
        machine_ids,
        switch_ids,
        power_shelf_ids,
    })
}

/// Unwinds active rack maintenance and transitions the rack to `Error`.
///
/// Requests that have not left the device `Ready` state are cleared here.
/// Device controllers that already started reprovisioning retain ownership of
/// their request and unwind after observing the rack's atomic transition to
/// `Error`.
async fn terminate_active_rack_maintenance(
    rack_id: &RackId,
    state: &mut Rack,
    maintenance_state: &RackMaintenanceState,
    cause: impl Into<String>,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let cause = cause.into();
    let scope = state
        .config
        .maintenance_requested
        .clone()
        .unwrap_or_default();
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    let targets = load_rack_maintenance_target_ids(txn.as_mut(), rack_id, &scope).await?;
    let initiator = rack_maintenance_initiator(rack_id);

    for machine_id in &targets.machine_ids {
        db_host_machine_update::clear_ready_host_reprovisioning_request(
            txn.as_mut(),
            machine_id,
            &initiator,
        )
        .await?;
    }
    for switch_id in &targets.switch_ids {
        db_switch::clear_ready_switch_reprovisioning_requested(
            txn.as_mut(),
            *switch_id,
            &initiator,
        )
        .await?;
    }
    for power_shelf_id in &targets.power_shelf_ids {
        db_power_shelf::clear_ready_power_shelf_reprovisioning_requested(
            txn.as_mut(),
            *power_shelf_id,
            &initiator,
        )
        .await?;
    }

    let now = chrono::Utc::now();
    match maintenance_state {
        RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade,
        } => {
            clear_rack_firmware_device_statuses(
                txn.as_mut(),
                &targets.machine_ids,
                &targets.switch_ids,
                &targets.power_shelf_ids,
            )
            .await?;
            if matches!(rack_firmware_upgrade, FirmwareUpgradeState::WaitForComplete)
                && let Some(mut job) = state.firmware_upgrade_job.clone()
            {
                job.status = Some(FirmwareProgressState::Failed);
                job.completed_at.get_or_insert(now);
                db_rack::update_firmware_upgrade_job(txn.as_mut(), rack_id, Some(&job)).await?;
                state.firmware_upgrade_job = Some(job);
            }
        }
        RackMaintenanceState::NVOSUpdate { nvos_update } => {
            clear_nvos_update_statuses(txn.as_mut(), &targets.switch_ids).await?;
            if matches!(nvos_update, NvosUpdateState::WaitForComplete)
                && let Some(mut job) = state.nvos_update_job.clone()
            {
                job.status = Some("failed".into());
                job.completed_at.get_or_insert(now);
                db_rack::update_nvos_update_job(txn.as_mut(), rack_id, Some(&job)).await?;
                state.nvos_update_job = Some(job);
            }
        }
        RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PowerReset,
            restart_machine_ids: Some(machine_ids),
        } => {
            // Restarts cover the saved batch, not the possibly narrower maintenance scope
            // or the rack's current membership.
            for machine_id in machine_ids {
                db_machine::clear_unclaimed_machine_restart_request(
                    txn.as_mut(),
                    machine_id,
                    &initiator,
                )
                .await?;
            }
        }
        RackMaintenanceState::ConfigureNmxCluster { .. }
        | RackMaintenanceState::PowerSequence { .. }
        | RackMaintenanceState::Completed => {}
    }

    let firmware_operation_id = state
        .config
        .maintenance_requested
        .as_ref()
        .and_then(|scope| scope.firmware_operation.as_ref())
        .map(|operation| operation.id);
    state.config.maintenance_requested = None;
    state.config.maintenance_termination_requested = false;
    if let Some(operation_id) = firmware_operation_id {
        db::compute_firmware_operation::fail(
            txn.as_mut(),
            operation_id,
            rack_id,
            "rack firmware operation ended before all selected device jobs completed",
        )
        .await?;
    }
    db_rack::consume_maintenance_termination_request(txn.as_mut(), rack_id).await?;

    tracing::warn!(
        rack_id = %rack_id,
        %cause,
        machine_count = targets.machine_ids.len(),
        switch_count = targets.switch_ids.len(),
        power_shelf_count = targets.power_shelf_ids.len(),
        "Terminating rack maintenance",
    );

    Ok(StateHandlerOutcome::transition(RackState::Error {
        certificate_failure: None,
        cause,
        recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
    })
    .with_txn(txn))
}

/// Aggregated firmware progress for machines, switches, and power shelves
/// participating in a rack firmware job. Advancement out of `WaitForComplete`
/// is based on device controller states, not RMS job strings or firmware status.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeviceFirmwareProgress {
    Waiting {
        pending: usize,
        total: usize,
        completed: usize,
        failed: usize,
    },
    Failed {
        failed_device_ids: Vec<String>,
        total: usize,
    },
    Completed {
        completed: usize,
        total: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceFirmwareOutcome {
    Waiting,
    Failed,
    Completed,
}

async fn desired_off_machine_ids(
    db: impl DbReader<'_>,
    machine_ids: &[HostMachineId],
) -> Result<Vec<HostMachineId>, StateHandlerError> {
    if machine_ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut machine_ids = db_power_options::get_by_ids(machine_ids, db)
        .await?
        .into_iter()
        .filter(|options| options.desired_power_state == model::power_manager::PowerState::Off)
        .map(|options| options.host_id)
        .collect::<Vec<_>>();
    machine_ids.sort_by_key(ToString::to_string);
    Ok(machine_ids)
}

fn format_machine_ids(machine_ids: &[HostMachineId]) -> String {
    let mut output = String::new();
    for (index, machine_id) in machine_ids.iter().enumerate() {
        if index != 0 {
            output.push_str(", ");
        }
        write!(output, "{machine_id}").expect("writing to a String cannot fail");
    }
    output
}

async fn load_scoped_machines<DB>(
    db: &mut DB,
    rack_id: &RackId,
    scope: &MaintenanceScope,
) -> Result<Vec<HostMachine>, StateHandlerError>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    let machine_ids = db_machine::find_machine_ids::<HostMachineId>(
        &mut *db,
        model::machine::machine_search_config::MachineSearchConfig {
            rack_id: Some(rack_id.clone()),
            ..Default::default()
        },
    )
    .await?;

    let machines = if machine_ids.is_empty() {
        Vec::new()
    } else {
        db_machine::find(
            &mut *db,
            db::ObjectFilter::List(&machine_ids),
            model::machine::machine_search_config::MachineSearchConfig::default(),
        )
        .await?
    };
    Ok(filter_machines_by_scope(machines, scope))
}

async fn power_blocked_rack_firmware_machine_ids(
    db_pool: &sqlx::PgPool,
    rack_id: &RackId,
    scope: &MaintenanceScope,
) -> Result<Vec<HostMachineId>, StateHandlerError> {
    let machines =
        load_scoped_machines(&mut PgPoolReader::from(db_pool.clone()), rack_id, scope).await?;
    let initiator = rack_maintenance_initiator(rack_id);
    let ready_rack_requested_ids = machines
        .iter()
        .filter(|machine| matches!(machine.state.value, model::machine::ManagedHostState::Ready))
        .filter(|machine| {
            machine
                .host_reprovision_requested
                .as_ref()
                .is_some_and(|request| request.initiator == initiator)
        })
        .map(|machine| machine.id)
        .collect::<Vec<_>>();
    desired_off_machine_ids(db_pool, &ready_rack_requested_ids).await
}

async fn resolve_machine_id_for_firmware_device(
    db: impl DbReader<'_>,
    device: &FirmwareUpgradeDeviceStatus,
) -> Result<Option<HostMachineId>, StateHandlerError> {
    if !device.node_id.is_empty() {
        return Ok(device.node_id.parse::<HostMachineId>().ok());
    }
    let mac: mac_address::MacAddress = match device.mac.parse() {
        Ok(mac) => mac,
        Err(_) => return Ok(None),
    };
    Ok(db_machine_topology::find_machine_id_by_bmc_mac::<HostMachineId>(db, mac).await?)
}

async fn resolve_switch_id_for_firmware_device(
    db: impl DbReader<'_>,
    rack_id: &RackId,
    device: &FirmwareUpgradeDeviceStatus,
) -> Result<Option<carbide_uuid::switch::SwitchId>, StateHandlerError> {
    if !device.node_id.is_empty() {
        return Ok(device
            .node_id
            .parse::<carbide_uuid::switch::SwitchId>()
            .ok());
    }
    let mac: mac_address::MacAddress = match device.mac.parse() {
        Ok(mac) => mac,
        Err(_) => return Ok(None),
    };
    Ok(db_switch::find_ids(
        db,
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

async fn resolve_power_shelf_id_for_firmware_device(
    db: impl DbReader<'_>,
    rack_id: &RackId,
    device: &FirmwareUpgradeDeviceStatus,
) -> Result<Option<carbide_uuid::power_shelf::PowerShelfId>, StateHandlerError> {
    if !device.node_id.is_empty() {
        return Ok(device
            .node_id
            .parse::<carbide_uuid::power_shelf::PowerShelfId>()
            .ok());
    }
    let mac: mac_address::MacAddress = match device.mac.parse() {
        Ok(mac) => mac,
        Err(_) => return Ok(None),
    };
    Ok(db_power_shelf::find_ids(
        db,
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

fn firmware_device_status(
    job: &FirmwareUpgradeJob,
    device: &FirmwareUpgradeDeviceStatus,
) -> RackFirmwareUpgradeStatus {
    let state = match &device.status {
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
        status: state,
        started_at: job.started_at,
        ended_at: if device.status.is_terminal() {
            job.completed_at.or(Some(chrono::Utc::now()))
        } else {
            None
        },
    }
}

fn is_automatic_ingestion(rack: &Rack) -> bool {
    rack.config.ingestion_in_progress && rack.config.maintenance_requested.is_none()
}

fn ready_for_ingestion_firmware(machine: &HostMachine) -> bool {
    matches!(machine.state.value, ManagedHostState::Ready)
        && machine.host_reprovision_requested.is_none()
        && machine.machine_maintenance_requested.is_none()
}

/// Loads only devices ready to join the first automatic ingestion batch.
async fn load_ingestion_firmware_inventory(
    rack: &Rack,
    services: &crate::context::RackStateHandlerServices,
) -> Result<RackFirmwareInventory, StateHandlerError> {
    let mut reader = PgPoolReader::from(services.db_pool.clone());
    let machine_ids = load_scoped_machines(&mut reader, &rack.id, &MaintenanceScope::default())
        .await?
        .iter()
        .filter(|machine| ready_for_ingestion_firmware(machine))
        .map(|machine| machine.id)
        .collect::<Vec<_>>();
    let off = desired_off_machine_ids(&services.db_pool, &machine_ids).await?;
    if !off.is_empty() {
        return Err(StateHandlerError::GenericError(eyre::eyre!(
            "ingestion firmware cannot target machines whose desired power state is off: {}",
            format_machine_ids(&off),
        )));
    }
    let switch_ids = load_scoped_switches(&mut reader, &rack.id, &MaintenanceScope::default())
        .await?
        .iter()
        .filter(|switch| {
            matches!(
                switch.controller_state.value,
                model::switch::SwitchControllerState::Ready
            ) && switch.switch_reprovisioning_requested.is_none()
        })
        .map(|switch| switch.id)
        .collect::<Vec<_>>();
    let machines = load_compute_firmware_inventory(
        &services.db_pool,
        services.credential_manager.as_ref(),
        &machine_ids,
    )
    .await
    .map_err(|error| StateHandlerError::GenericError(eyre::eyre!(error)))?;
    let mut switches = Vec::with_capacity(switch_ids.len());
    for switch_id in &switch_ids {
        switches.push(
            load_switch_firmware_device_info(
                &services.db_pool,
                services.credential_manager.as_ref(),
                switch_id,
            )
            .await
            .map_err(|error| StateHandlerError::GenericError(eyre::eyre!(error)))?,
        );
    }
    Ok(RackFirmwareInventory {
        machine_ids,
        machines,
        switch_ids,
        switches,
    })
}

async fn submitted_firmware_machine_ids<DB>(
    db: &mut DB,
    job: &FirmwareUpgradeJob,
) -> Result<HashSet<HostMachineId>, StateHandlerError>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    let mut ids = HashSet::new();
    for device in &job.machines {
        if let Some(id) = resolve_machine_id_for_firmware_device(&mut *db, device).await? {
            ids.insert(id);
        }
    }
    Ok(ids)
}

/// Adds ready compute hosts that arrived after the ingestion firmware snapshot.
/// Existing child handles remain in the job so subsequent iterations and restarts
/// poll them without resubmitting devices. Explicit maintenance keeps its scope.
async fn reconcile_ingestion_firmware_machines(
    state: &Rack,
    rack_profile_id: Option<&RackProfileId>,
    job: &mut FirmwareUpgradeJob,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<bool, StateHandlerError> {
    if !state.config.ingestion_in_progress || state.config.maintenance_requested.is_some() {
        return Ok(false);
    }
    let mut reader = PgPoolReader::from(ctx.services.db_pool.clone());
    let submitted = submitted_firmware_machine_ids(&mut reader, job).await?;
    let missing = load_scoped_machines(&mut reader, &state.id, &MaintenanceScope::default())
        .await?
        .into_iter()
        // Tenant-owned hosts are outside automatic supplemental maintenance.
        .filter(|machine| {
            !submitted.contains(&machine.id)
                && !matches!(machine.state.value, ManagedHostState::Assigned { .. })
        })
        .collect::<Vec<_>>();
    let ready_ids = missing
        .iter()
        .filter(|machine| ready_for_ingestion_firmware(machine))
        .map(|machine| machine.id)
        .collect::<Vec<_>>();
    if ready_ids.is_empty() {
        return Ok(!missing.is_empty());
    }
    let desired_off = desired_off_machine_ids(&ctx.services.db_pool, &ready_ids).await?;
    if !desired_off.is_empty() {
        return Err(StateHandlerError::GenericError(eyre::eyre!(
            "ingestion firmware cannot target newly discovered machines whose desired power state is off: {}",
            format_machine_ids(&desired_off),
        )));
    }

    let config_json = configured_profile_firmware_object_json(&state.id, rack_profile_id, ctx)
        .await
        .map_err(|error| StateHandlerError::GenericError(eyre::eyre!(error)))?
        .ok_or_else(|| {
            StateHandlerError::GenericError(eyre::eyre!(
                "rack profile firmware object is unavailable for newly discovered compute hosts"
            ))
        })?;
    let machines = load_compute_firmware_inventory(
        &ctx.services.db_pool,
        ctx.services.credential_manager.as_ref(),
        &ready_ids,
    )
    .await
    .map_err(|error| StateHandlerError::GenericError(eyre::eyre!(error)))?;
    let profile = super::resolve_profile(&state.id, rack_profile_id, ctx).ok_or_else(|| {
        StateHandlerError::GenericError(eyre::eyre!(
            "rack profile is missing or unknown for ingestion firmware reconciliation"
        ))
    })?;
    let manager = ctx
        .services
        .rack_firmware_update_manager
        .as_deref()
        .ok_or_else(|| {
            StateHandlerError::GenericError(eyre::eyre!(
                "rack firmware update manager not configured"
            ))
        })?;
    let additional = manager
        .start_firmware_update(RackFirmwareUpdateRequest {
            rack_id: &state.id,
            profile,
            config_json: &config_json,
            access_token: None,
            force_update: false,
            components: &[],
            machines,
            switches: Vec::new(),
        })
        .await
        .map_err(|error| StateHandlerError::GenericError(eyre::eyre!(error)))?;

    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    trigger_rack_firmware_reprovisioning_requests(
        txn.as_mut(),
        &state.id,
        &ready_ids,
        &[],
        &[],
        &[],
    )
    .await?;
    for device in &additional.machines {
        if let Some(machine_id) =
            resolve_machine_id_for_firmware_device(txn.as_mut(), device).await?
        {
            let mut status = firmware_device_status(&additional, device);
            // The request and status belong to the same newly admitted batch,
            // rather than the original rack job's earlier start timestamp.
            status.started_at = Some(chrono::Utc::now());
            db_machine::update_rack_fw_details(txn.as_mut(), &machine_id, Some(&status)).await?;
        }
    }
    if job.job_id.is_none() {
        job.job_id = additional.job_id.clone();
        job.firmware_id = additional.firmware_id.clone();
    }
    job.machines.extend(additional.machines);
    job.batch_job_ids.extend(additional.batch_job_ids);
    job.completed_at = None;
    job.status = Some(FirmwareProgressState::InProgress);
    db_rack::update_firmware_upgrade_job(txn.as_mut(), &state.id, Some(job)).await?;
    txn.commit()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    Ok(true)
}

fn machine_firmware_outcome(machine: &HostMachine) -> DeviceFirmwareOutcome {
    match &machine.state.value {
        model::machine::ManagedHostState::HostReprovision {
            reprovision_state: model::machine::HostReprovisionState::WaitingForRackFirmwareUpgrade,
            ..
        } => DeviceFirmwareOutcome::Waiting,
        model::machine::ManagedHostState::HostReprovision {
            reprovision_state: model::machine::HostReprovisionState::FailedFirmwareUpgrade { .. },
            ..
        }
        | model::machine::ManagedHostState::Failed { .. } => DeviceFirmwareOutcome::Failed,
        // Machine has left WaitingForRackFirmwareUpgrade for a later
        // HostReprovision sub-state (success path).
        model::machine::ManagedHostState::HostReprovision { .. } => {
            DeviceFirmwareOutcome::Completed
        }
        // Request posted but controller has not entered the wait state yet.
        _ if machine.host_reprovision_requested.is_some() => DeviceFirmwareOutcome::Waiting,
        _ => DeviceFirmwareOutcome::Completed,
    }
}

fn switch_firmware_outcome(switch: &model::switch::Switch) -> DeviceFirmwareOutcome {
    match &switch.controller_state.value {
        model::switch::SwitchControllerState::ReProvisioning {
            reprovisioning_state: model::switch::ReProvisioningState::WaitingForRackFirmwareUpgrade,
        } => DeviceFirmwareOutcome::Waiting,
        model::switch::SwitchControllerState::ReProvisioning {
            reprovisioning_state:
                model::switch::ReProvisioningState::WaitingForNVOSUpgrade
                | model::switch::ReProvisioningState::WaitingForNMXCConfigure,
        } => DeviceFirmwareOutcome::Completed,
        model::switch::SwitchControllerState::Error { .. } => DeviceFirmwareOutcome::Failed,
        // Request posted but controller has not entered the wait state yet.
        model::switch::SwitchControllerState::Ready
            if switch.switch_reprovisioning_requested.is_some() =>
        {
            DeviceFirmwareOutcome::Waiting
        }
        _ => DeviceFirmwareOutcome::Completed,
    }
}

fn power_shelf_firmware_outcome(
    power_shelf: &model::power_shelf::PowerShelf,
) -> DeviceFirmwareOutcome {
    match &power_shelf.controller_state.value {
        model::power_shelf::PowerShelfControllerState::ReProvisioning {
            reprovisioning_state:
                model::power_shelf::ReProvisioningState::WaitingForRackFirmwareUpgrade,
        } => DeviceFirmwareOutcome::Waiting,
        model::power_shelf::PowerShelfControllerState::Error { .. } => {
            DeviceFirmwareOutcome::Failed
        }
        // Request posted but controller has not entered the wait state yet
        // (or is about to clear it when rack_firmware_reprovisioning_enabled
        // is false).
        model::power_shelf::PowerShelfControllerState::Ready
            if power_shelf.power_shelf_reprovisioning_requested.is_some() =>
        {
            DeviceFirmwareOutcome::Waiting
        }
        _ => DeviceFirmwareOutcome::Completed,
    }
}

fn summarize_firmware_outcomes(
    outcomes: &[(String, DeviceFirmwareOutcome)],
) -> DeviceFirmwareProgress {
    let total = outcomes.len();
    let completed = outcomes
        .iter()
        .filter(|(_, outcome)| matches!(outcome, DeviceFirmwareOutcome::Completed))
        .count();
    let mut failed_device_ids = outcomes
        .iter()
        .filter(|(_, outcome)| matches!(outcome, DeviceFirmwareOutcome::Failed))
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    let failed = failed_device_ids.len();
    let pending = outcomes
        .iter()
        .filter(|(_, outcome)| matches!(outcome, DeviceFirmwareOutcome::Waiting))
        .count();
    if pending > 0 {
        return DeviceFirmwareProgress::Waiting {
            pending,
            total,
            completed,
            failed,
        };
    }
    if failed > 0 {
        failed_device_ids.sort();
        return DeviceFirmwareProgress::Failed {
            failed_device_ids,
            total,
        };
    }
    DeviceFirmwareProgress::Completed { completed, total }
}

/// Retains the MAC identity for older NVOS job entries without a managed ID.
fn failed_nvos_switch_ids(job: &model::rack::NvosUpdateJob) -> Vec<String> {
    let mut ids = job
        .all_switches()
        .filter(|switch| switch.status == "failed")
        .map(|switch| {
            if switch.node_id.is_empty() {
                format!("MAC {}", switch.mac)
            } else {
                switch.node_id.clone()
            }
        })
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

async fn load_scoped_switches<DB>(
    db: &mut DB,
    rack_id: &RackId,
    scope: &MaintenanceScope,
) -> Result<Vec<model::switch::Switch>, StateHandlerError>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    let switch_ids = db_switch::find_ids(
        &mut *db,
        model::switch::SwitchSearchFilter {
            rack_id: Some(rack_id.clone()),
            deleted: model::DeletedFilter::Exclude,
            ..Default::default()
        },
    )
    .await?;
    let switches = if switch_ids.is_empty() {
        Vec::new()
    } else {
        db_switch::find_by(
            db,
            db::ObjectColumnFilter::List(db_switch::IdColumn, &switch_ids),
        )
        .await?
    };

    Ok(filter_switches_by_scope(switches, scope))
}

async fn scoped_switch_waiting_for_nvos(
    db_pool: &sqlx::PgPool,
    rack_id: &RackId,
    scope: &MaintenanceScope,
) -> Result<bool, StateHandlerError> {
    let initiator = rack_maintenance_initiator(rack_id);
    Ok(
        load_scoped_switches(&mut PgPoolReader::from(db_pool.clone()), rack_id, scope)
            .await?
            .iter()
            .any(|switch| {
                matches!(
                    switch.controller_state.value,
                    model::switch::SwitchControllerState::ReProvisioning {
                        reprovisioning_state:
                            model::switch::ReProvisioningState::WaitingForNVOSUpgrade,
                    }
                ) && switch
                    .switch_reprovisioning_requested
                    .as_ref()
                    .is_some_and(|request| request.initiator == initiator)
            }),
    )
}

/// Reads device controller states for devices in `rack_id`,
/// filtered by `scope`, and decides whether firmware WaitForComplete can
/// advance. Membership comes from the DB + scope; during automatic ingestion,
/// job handles distinguish submitted hosts from those awaiting admission.
/// Unsubmitted assigned hosts are outside supplemental maintenance; other
/// unsubmitted hosts wait for eligibility, including recovery from host failure.
async fn evaluate_firmware_progress_from_devices(
    txn: &mut sqlx::PgConnection,
    rack_id: &RackId,
    scope: &MaintenanceScope,
    ingestion_job: Option<&FirmwareUpgradeJob>,
) -> Result<(DeviceFirmwareProgress, Vec<String>), StateHandlerError> {
    let machines = load_scoped_machines(txn, rack_id, scope).await?;

    let switches = load_scoped_switches(txn, rack_id, scope).await?;

    let power_shelf_ids = db_power_shelf::find_ids(
        &mut *txn,
        model::power_shelf::PowerShelfSearchFilter {
            rack_id: Some(rack_id.clone()),
            deleted: model::DeletedFilter::Exclude,
            ..Default::default()
        },
    )
    .await?;
    let power_shelves = if power_shelf_ids.is_empty() {
        Vec::new()
    } else {
        db_power_shelf::find_by(
            &mut *txn,
            db::ObjectColumnFilter::List(db_power_shelf::IdColumn, &power_shelf_ids),
        )
        .await?
    };
    let power_shelves = filter_power_shelves_by_scope(power_shelves, scope);

    let submitted = match ingestion_job {
        Some(job) => Some(submitted_firmware_machine_ids(txn, job).await?),
        None => None,
    };
    let mut outcomes = Vec::with_capacity(machines.len() + switches.len() + power_shelves.len());
    let mut pending_device_ids = Vec::new();
    for machine in &machines {
        let mut outcome = machine_firmware_outcome(machine);
        if submitted
            .as_ref()
            .is_some_and(|ids| !ids.contains(&machine.id))
        {
            if matches!(machine.state.value, ManagedHostState::Assigned { .. }) {
                continue;
            }
            // A host that has not joined this job cannot fail its firmware work.
            outcome = DeviceFirmwareOutcome::Waiting;
        }
        if outcome == DeviceFirmwareOutcome::Waiting {
            pending_device_ids.push(machine.id.to_string());
        }
        outcomes.push((machine.id.to_string(), outcome));
    }
    let mut submitted_switches = HashSet::new();
    let mut submitted_shelves = HashSet::new();
    if let Some(job) = ingestion_job {
        for device in &job.switches {
            if let Some(id) =
                resolve_switch_id_for_firmware_device(&mut *txn, rack_id, device).await?
            {
                submitted_switches.insert(id);
            }
        }
        submitted_shelves.extend(job.ingestion_power_shelf_ids.iter().flatten().copied());
        for device in &job.power_shelves {
            if let Some(id) =
                resolve_power_shelf_id_for_firmware_device(&mut *txn, rack_id, device).await?
            {
                submitted_shelves.insert(id);
            }
        }
    }
    for switch in &switches {
        if ingestion_job.is_some() && !submitted_switches.contains(&switch.id) {
            continue;
        }
        let outcome = switch_firmware_outcome(switch);
        if outcome == DeviceFirmwareOutcome::Waiting {
            pending_device_ids.push(switch.id.to_string());
        }
        outcomes.push((switch.id.to_string(), outcome));
    }
    for power_shelf in &power_shelves {
        if ingestion_job.is_some() && !submitted_shelves.contains(&power_shelf.id) {
            continue;
        }
        let outcome = power_shelf_firmware_outcome(power_shelf);
        if outcome == DeviceFirmwareOutcome::Waiting {
            pending_device_ids.push(power_shelf.id.to_string());
        }
        outcomes.push((power_shelf.id.to_string(), outcome));
    }
    pending_device_ids.sort();
    Ok((summarize_firmware_outcomes(&outcomes), pending_device_ids))
}

fn filter_machines_by_scope(
    mut machines: Vec<HostMachine>,
    scope: &MaintenanceScope,
) -> Vec<HostMachine> {
    if scope.is_full_rack() {
        return machines;
    }
    if scope.machine_ids.is_empty() {
        return Vec::new();
    }
    let allowed: std::collections::HashSet<_> = scope.machine_ids.iter().collect();
    machines.retain(|machine| allowed.contains(&machine.id));
    machines
}

fn filter_switches_by_scope(
    mut switches: Vec<model::switch::Switch>,
    scope: &MaintenanceScope,
) -> Vec<model::switch::Switch> {
    if scope.is_full_rack() {
        return switches;
    }
    if scope.switch_ids.is_empty() {
        return Vec::new();
    }
    let allowed: std::collections::HashSet<_> = scope.switch_ids.iter().collect();
    switches.retain(|switch| allowed.contains(&switch.id));
    switches
}

fn filter_power_shelves_by_scope(
    mut power_shelves: Vec<model::power_shelf::PowerShelf>,
    scope: &MaintenanceScope,
) -> Vec<model::power_shelf::PowerShelf> {
    if scope.is_full_rack() {
        return power_shelves;
    }
    if scope.power_shelf_ids.is_empty() {
        return Vec::new();
    }
    let allowed: std::collections::HashSet<_> = scope.power_shelf_ids.iter().collect();
    power_shelves.retain(|power_shelf| allowed.contains(&power_shelf.id));
    power_shelves
}

fn filter_power_shelf_ids_by_scope(
    mut power_shelf_ids: Vec<carbide_uuid::power_shelf::PowerShelfId>,
    scope: &MaintenanceScope,
) -> Vec<carbide_uuid::power_shelf::PowerShelfId> {
    if scope.is_full_rack() {
        return power_shelf_ids;
    }
    if scope.power_shelf_ids.is_empty() {
        return Vec::new();
    }
    let allowed: std::collections::HashSet<_> = scope.power_shelf_ids.iter().collect();
    power_shelf_ids.retain(|id| allowed.contains(id));
    power_shelf_ids
}

fn skip_firmware_upgrade_outcome(
    rack_id: &RackId,
    reason: impl AsRef<str>,
    scope: &MaintenanceScope,
) -> StateHandlerOutcome<RackState> {
    let next = next_state_after_firmware(scope);
    tracing::info!(
        rack_id = %rack_id,
        reason = %reason.as_ref(),
        next_state = %next,
        "Skipping rack firmware upgrade"
    );
    StateHandlerOutcome::transition(RackState::Maintenance {
        maintenance_state: next,
    })
}

fn skip_nvos_update_outcome(
    rack_id: &RackId,
    reason: impl AsRef<str>,
    scope: &MaintenanceScope,
) -> StateHandlerOutcome<RackState> {
    let next = next_state_after_nvos(scope);

    tracing::info!(
        rack_id = %rack_id,
        reason = %reason.as_ref(),
        next_state = %next,
        "Skipping rack NVOS update"
    );

    StateHandlerOutcome::transition(RackState::Maintenance {
        maintenance_state: next,
    })
}

/// Transition the rack to `Error` from a maintenance handler failure.
///
/// Clears `maintenance_requested` (and persists it) so the `Error` handler
/// does not immediately re-enter `Maintenance` and loop on the same failure.
/// The user must explicitly request maintenance again to retry.
async fn transition_to_rack_error(
    rack_id: &RackId,
    state: &mut Rack,
    cause: impl Into<String>,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let outcome = rack_maintenance_error_outcome(rack_id, cause.into());
    clear_maintenance_requested_on_error(rack_id, state, outcome, ctx).await
}

fn rack_maintenance_error_outcome(
    rack_id: &RackId,
    cause: String,
) -> StateHandlerOutcome<RackState> {
    tracing::warn!(rack_id = %rack_id, %cause, "Rack maintenance failed, transitioning to Error");
    StateHandlerOutcome::transition(RackState::Error {
        certificate_failure: None,
        cause,
        recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
    })
}

async fn transition_rack_to_switch_certificate_error(
    rack_id: &RackId,
    state: &mut Rack,
    cause: String,
    failure: Option<model::component_manager::SwitchCertificateFailure>,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    tracing::warn!(rack_id = %rack_id, %cause, "Rack certificate configuration failed");
    let outcome = StateHandlerOutcome::transition(RackState::Error {
        cause,
        certificate_failure: failure,
        recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
    });
    clear_maintenance_requested_on_error(rack_id, state, outcome, ctx).await
}

async fn transition_to_rack_error_with_firmware_job(
    rack_id: &RackId,
    state: &mut Rack,
    firmware_id: impl Into<String>,
    cause: impl Into<String>,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let cause = cause.into();
    tracing::warn!(rack_id = %rack_id, %cause, "Rack firmware upgrade failed before polling started");

    let now = chrono::Utc::now();
    let job = model::rack::FirmwareUpgradeJob {
        firmware_id: Some(firmware_id.into()),
        status: Some(FirmwareProgressState::Failed),
        started_at: Some(now),
        completed_at: Some(now),
        ..Default::default()
    };
    state.firmware_upgrade_job = Some(job.clone());
    let firmware_operation_id = state
        .config
        .maintenance_requested
        .as_ref()
        .and_then(|scope| scope.firmware_operation.as_ref())
        .map(|operation| operation.id);
    state.config.maintenance_requested = None;

    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    if let Some(operation_id) = firmware_operation_id {
        db::compute_firmware_operation::fail(
            txn.as_mut(),
            operation_id,
            rack_id,
            "rack firmware operation ended before all selected device jobs completed",
        )
        .await?;
    }
    db_rack::update_firmware_upgrade_job(txn.as_mut(), rack_id, Some(&job)).await?;
    db_rack::update(txn.as_mut(), rack_id, &state.config).await?;

    Ok(StateHandlerOutcome::transition(RackState::Error {
        certificate_failure: None,
        cause,
        recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
    })
    .with_txn(txn))
}

/// If `maintenance_requested` is set, clear it and persist the updated config
/// reusing the outcome's transaction, or starting one when absent. Used when transitioning
/// from `Maintenance` to `Error` to break the Error → Maintenance loop.
async fn clear_maintenance_requested_on_error(
    rack_id: &RackId,
    state: &mut Rack,
    mut outcome: StateHandlerOutcome<RackState>,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    if state.config.maintenance_requested.is_none()
        && !state.config.maintenance_termination_requested
    {
        return Ok(outcome);
    }
    let firmware_operation_id = state
        .config
        .maintenance_requested
        .as_ref()
        .and_then(|scope| scope.firmware_operation.as_ref())
        .map(|operation| operation.id);
    state.config.maintenance_requested = None;
    let mut txn = match outcome.take_transaction() {
        Some(txn) => txn,
        None => ctx
            .services
            .db_pool
            .txn_begin()
            .await
            .map_err(StateHandlerError::from_transaction)?,
    };
    if let Some(operation_id) = firmware_operation_id {
        db::compute_firmware_operation::fail(
            txn.as_mut(),
            operation_id,
            rack_id,
            "rack firmware operation ended before all selected device jobs completed",
        )
        .await?;
    }
    db_rack::update(txn.as_mut(), rack_id, &state.config).await?;
    Ok(outcome.with_txn(txn))
}

async fn nvos_job_switch_id(
    db: impl DbReader<'_>,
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
        db,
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

fn nvos_request_hardware_job<'a>(
    rack: &'a Rack,
    scope: &MaintenanceScope,
    requested_at: chrono::DateTime<chrono::Utc>,
) -> Option<&'a FirmwareUpgradeJob> {
    rack.firmware_upgrade_job.as_ref().filter(|job| {
        scope.should_run(&MaintenanceActivity::FirmwareUpgrade {
            firmware_version: None,
            components: vec![],
            force_update: false,
        }) && job.started_at.is_some_and(|at| at >= requested_at)
    })
}

fn nvos_update_selected(scope: &MaintenanceScope) -> bool {
    scope.should_run(&MaintenanceActivity::NvosUpdate {
        config_json: String::new(),
    })
}

fn explicit_nvos_config_json(scope: &MaintenanceScope) -> Option<String> {
    scope.activities.iter().find_map(|activity| match activity {
        MaintenanceActivity::NvosUpdate { config_json } => Some(config_json.clone()),
        _ => None,
    })
}

fn profile_hardware_type_or_any(profile: Option<&RackProfile>) -> String {
    profile
        .map(profile_hardware_type_wire_value)
        .filter(|hardware_type| !hardware_type.trim().is_empty())
        .unwrap_or_else(|| ANY_RACK_HARDWARE_TYPE.to_string())
}

fn requested_firmware_object_json_upgrade(
    scope: &MaintenanceScope,
) -> Option<(Option<String>, Vec<String>, bool)> {
    scope.activities.iter().find_map(|activity| match activity {
        MaintenanceActivity::FirmwareUpgrade {
            firmware_version,
            components,
            force_update,
        } => Some((firmware_version.clone(), components.clone(), *force_update)),
        _ => None,
    })
}

/// Loads and validates the default firmware object selected by a rack profile.
///
/// A missing or unknown profile, or a profile without a firmware-object
/// source, returns `Ok(None)`. Fetch and JSON validation failures are returned
/// so the state controller can retry the current maintenance phase.
async fn configured_profile_firmware_object_json(
    rack_id: &RackId,
    rack_profile_id: Option<&RackProfileId>,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<Option<String>, String> {
    let Some(profile) = super::resolve_profile(rack_id, rack_profile_id, ctx) else {
        return Ok(None);
    };

    let Some(firmware_object) = profile.firmware_object.clone() else {
        return Ok(None);
    };

    let config_json = ctx
        .services
        .firmware_object_fetcher
        .fetch(firmware_object.url.as_str(), firmware_object.fetch_timeout)
        .await?;

    serde_json::from_str::<std::collections::HashMap<String, serde::de::IgnoredAny>>(&config_json)
        .map_err(|error| format!("configured SOT firmware object is not a JSON object: {error}"))?;

    Ok(Some(config_json))
}

async fn load_rack_maintenance_access_token(
    credential_manager: &dyn CredentialManager,
    rack_id: &RackId,
) -> Result<String, StateHandlerError> {
    let key = rack_maintenance_access_token_key(rack_id);
    let credentials = credential_manager
        .get_credentials(&key)
        .await
        .map_err(|error| {
            StateHandlerError::GenericError(eyre::eyre!(
                "failed to load rack maintenance access token: {}",
                error
            ))
        })?
        .ok_or_else(|| {
            StateHandlerError::GenericError(eyre::eyre!(
                "rack maintenance access token is not available"
            ))
        })?;

    let Credentials::UsernamePassword { password, .. } = credentials;
    Ok(password)
}

#[derive(Event)]
#[event(
    event_name = "rack_maintenance_access_token_cleanup_failed",
    metric_name = "carbide_rack_maintenance_access_token_cleanup_failures_total",
    component = "rack-controller",
    log = warn,
    metric = counter,
    message = "failed to delete rack maintenance access token",
    describe = "Number of rack maintenance access token cleanup failures"
)]
struct RackMaintenanceAccessTokenCleanupFailed {
    #[context]
    rack_id: RackId,
    #[context]
    error: String,
}

async fn delete_rack_maintenance_access_token(
    credential_manager: &dyn CredentialManager,
    rack_id: &RackId,
    instrumentation: &carbide_instrument::Instrumentation,
) {
    if let Err(error) = credential_manager
        .delete_credentials(&rack_maintenance_access_token_key(rack_id))
        .await
    {
        instrumentation.emit(RackMaintenanceAccessTokenCleanupFailed {
            rack_id: rack_id.clone(),
            error: error.to_string(),
        });
    }
}

fn nvos_update_start_state(_scope: &MaintenanceScope) -> RackMaintenanceState {
    RackMaintenanceState::NVOSUpdate {
        nvos_update: NvosUpdateState::Start,
    }
}

/// Returns the next maintenance sub-state after firmware upgrade, skipping
/// activities not requested in the scope.
fn next_state_after_firmware(scope: &MaintenanceScope) -> RackMaintenanceState {
    if nvos_update_selected(scope) {
        nvos_update_start_state(scope)
    } else {
        next_state_after_nvos(scope)
    }
}

/// Returns the next maintenance sub-state after NVOS update, skipping
/// activities not requested in the scope.
fn next_state_after_nvos(scope: &MaintenanceScope) -> RackMaintenanceState {
    if scope.should_run(&MaintenanceActivity::PowerSequence) {
        return compute_reset_start();
    }
    next_state_after_power(scope)
}

fn compute_reset_start() -> RackMaintenanceState {
    RackMaintenanceState::PowerSequence {
        rack_power: RackPowerState::PowerReset,
        restart_machine_ids: None,
    }
}

fn next_state_after_successful_nvos(
    scope: &MaintenanceScope,
    ingestion: bool,
) -> RackMaintenanceState {
    if ingestion {
        compute_reset_start()
    } else {
        next_state_after_nvos(scope)
    }
}

fn next_state_after_power(scope: &MaintenanceScope) -> RackMaintenanceState {
    if scope.should_run(&MaintenanceActivity::ConfigureNmxCluster) {
        RackMaintenanceState::ConfigureNmxCluster {
            configure_nmx_cluster: ConfigureNmxClusterState::Start,
        }
    } else {
        RackMaintenanceState::Completed
    }
}

/// Returns the first maintenance sub-state to enter based on the requested
/// activities in the scope. Called from Ready/Error when entering Maintenance.
pub(crate) fn first_maintenance_state(scope: &MaintenanceScope) -> RackMaintenanceState {
    if scope.should_run(&MaintenanceActivity::FirmwareUpgrade {
        firmware_version: None,
        components: vec![],
        force_update: false,
    }) {
        RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::Start,
        }
    } else {
        next_state_after_firmware(scope)
    }
}

/// Returns the state to advance to when the current maintenance state's
/// activity is not requested. Submitted reset batches must finish regardless
/// of scope so already queued requests are not abandoned.
fn next_state_if_activity_not_requested(
    maintenance_state: &RackMaintenanceState,
    scope: &MaintenanceScope,
) -> Option<RackMaintenanceState> {
    match maintenance_state {
        RackMaintenanceState::FirmwareUpgrade { .. } => {
            (!scope.should_run(&MaintenanceActivity::FirmwareUpgrade {
                firmware_version: None,
                components: vec![],
                force_update: false,
            }))
            .then(|| next_state_after_firmware(scope))
        }
        RackMaintenanceState::NVOSUpdate { .. } => {
            (!nvos_update_selected(scope)).then(|| next_state_after_nvos(scope))
        }
        // Entering PowerReset persists the reset decision, including automatic
        // ingestion resets. Do not re-derive it from the activity list on resume.
        RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PowerReset,
            ..
        } => None,
        RackMaintenanceState::ConfigureNmxCluster { .. } => (!scope
            .should_run(&MaintenanceActivity::ConfigureNmxCluster))
        .then_some(RackMaintenanceState::Completed),
        RackMaintenanceState::PowerSequence { .. } => (!scope
            .should_run(&MaintenanceActivity::PowerSequence))
        .then_some(RackMaintenanceState::Completed),
        RackMaintenanceState::Completed => None,
    }
}

/// Filters a full-rack firmware inventory down to compute/switch devices listed
/// in the maintenance scope. Power-shelf firmware-object JSON apply is not
/// implemented yet.
fn filter_inventory_by_scope(
    mut inventory: RackFirmwareInventory,
    scope: &MaintenanceScope,
) -> RackFirmwareInventory {
    if scope.is_full_rack() {
        return inventory;
    }

    if scope.machine_ids.is_empty() {
        inventory.machine_ids.clear();
        inventory.machines.clear();
    } else {
        let allowed: std::collections::HashSet<_> = scope.machine_ids.iter().collect();
        inventory.machine_ids.retain(|id| allowed.contains(id));
        inventory.machines.retain(|d| {
            match d.node_id.parse::<carbide_uuid::machine::HostMachineId>() {
                Ok(ref id) => allowed.contains(id),
                Err(_) => false,
            }
        });
    }

    if scope.switch_ids.is_empty() {
        inventory.switch_ids.clear();
        inventory.switches.clear();
    } else {
        let allowed: std::collections::HashSet<_> = scope.switch_ids.iter().collect();
        inventory.switch_ids.retain(|id| allowed.contains(id));
        inventory.switches.retain(
            |d| match d.node_id.parse::<carbide_uuid::switch::SwitchId>() {
                Ok(ref id) => allowed.contains(id),
                Err(_) => false,
            },
        );
    }

    inventory
}

fn filter_switch_inventory_by_scope(
    mut inventory: RackSwitchFirmwareInventory,
    scope: &MaintenanceScope,
) -> RackSwitchFirmwareInventory {
    if scope.is_full_rack() {
        return inventory;
    }

    if scope.switch_ids.is_empty() {
        inventory.switch_ids.clear();
        inventory.switches.clear();
    } else {
        let allowed: std::collections::HashSet<_> = scope.switch_ids.iter().collect();
        inventory.switch_ids.retain(|id| allowed.contains(id));
        inventory.switches.retain(
            |d| match d.node_id.parse::<carbide_uuid::switch::SwitchId>() {
                Ok(ref id) => allowed.contains(id),
                Err(_) => false,
            },
        );
    }

    inventory
}

fn skip_configure_nmx_cluster_outcome(
    rack_id: &RackId,
    reason: impl AsRef<str>,
) -> StateHandlerOutcome<RackState> {
    let next = RackMaintenanceState::Completed;
    tracing::info!(
        rack_id = %rack_id,
        reason = %reason.as_ref(),
        next_state = %next,
        "Skipping ConfigureNmxCluster"
    );
    StateHandlerOutcome::transition(RackState::Maintenance {
        maintenance_state: next,
    })
}

fn validate_complete_nmx_fabric_inventory(
    switch_inventory: &RackSwitchFirmwareInventory,
) -> Result<(), String> {
    let resolved_switch_ids = switch_inventory
        .switches
        .iter()
        .map(|switch| switch.node_id.as_str())
        .collect::<std::collections::HashSet<_>>();

    let missing_switch_ids = switch_inventory
        .switch_ids
        .iter()
        .filter_map(|switch_id| {
            let switch_id = switch_id.to_string();
            (!resolved_switch_ids.contains(switch_id.as_str())).then_some(switch_id)
        })
        .collect::<Vec<_>>();

    if missing_switch_ids.is_empty() {
        return Ok(());
    }

    Err(format!(
        "missing endpoint info for switches: {}",
        missing_switch_ids.join(", ")
    ))
}

/// Loads the complete rack switch set required by the RMS V2 fabric contract.
///
/// Endpoint resolution must return every rack switch so V2 cannot reconcile a
/// partial fabric.
async fn load_nmx_fabric_inventory(
    rack_id: &RackId,
    operation: &str,
    db_pool: &sqlx::PgPool,
    credential_manager: &dyn CredentialManager,
) -> Result<RackSwitchFirmwareInventory, StateHandlerError> {
    let switch_inventory =
        load_rack_switch_firmware_inventory(db_pool, credential_manager, rack_id)
            .await
            .map_err(|error| {
                StateHandlerError::GenericError(eyre::eyre!(
                    "failed to load rack switch firmware inventory for {}: {}",
                    operation,
                    error
                ))
            })?;

    validate_complete_nmx_fabric_inventory(&switch_inventory).map_err(|error| {
        StateHandlerError::GenericError(eyre::eyre!(
            "failed to load complete rack switch inventory for {}: {}",
            operation,
            error
        ))
    })?;

    Ok(switch_inventory)
}

enum CertificateEndpointLoadError {
    Retry(StateHandlerError),
    Invalid(String),
}

/// Loads the NVOS-only endpoint data used to rotate rack switch certificates.
///
/// BMC MAC addresses identify persisted switches, but the certificate request
/// does not read or submit BMC endpoint credentials. RMS accepts one host
/// endpoint per switch. The database selects the same NVOS endpoint used by
/// ingestion and V2 fabric configuration; a switch without a usable endpoint is invalid.
/// An optional target limits validation and credential loading to one switch.
async fn load_nmx_certificate_endpoints(
    db_pool: &sqlx::PgPool,
    credential_manager: &dyn CredentialManager,
    rack_id: &RackId,
    target_switch_id: Option<SwitchId>,
) -> Result<Vec<SwitchCertificateEndpoint>, CertificateEndpointLoadError> {
    let rows = db_switch::find_switch_certificate_endpoint_candidates_by_rack_id(db_pool, rack_id)
        .await
        .map_err(|error| CertificateEndpointLoadError::Retry(StateHandlerError::from(error)))?;

    let mut endpoints = Vec::new();

    for switch_rows in rows.chunk_by(|left, right| left.switch_id == right.switch_id) {
        let Some(first_row) = switch_rows.first() else {
            continue;
        };

        if target_switch_id.is_some_and(|switch_id| first_row.switch_id != switch_id) {
            continue;
        }

        let Some(bmc_mac) = first_row.bmc_mac else {
            return Err(CertificateEndpointLoadError::Invalid(format!(
                "switch {} is missing its persisted BMC MAC identity for ConfigureSwitchCertificate",
                first_row.switch_id
            )));
        };

        let mut candidates = switch_rows
            .iter()
            .filter_map(|row| Some((row.nvos_mac?, row.nvos_ip?, row.nvos_hostname.clone())));

        let Some((nvos_mac, nvos_ip, nvos_host_name)) = candidates.next() else {
            return Err(CertificateEndpointLoadError::Invalid(format!(
                "switch {} has no usable NVOS endpoint for ConfigureSwitchCertificate",
                first_row.switch_id
            )));
        };

        let nvos_credentials = credential_manager
            .get_credentials(&CredentialKey::SwitchNvosAdmin {
                bmc_mac_address: bmc_mac,
            })
            .await
            .map_err(|error| {
                CertificateEndpointLoadError::Retry(StateHandlerError::GenericError(eyre::eyre!(
                    "failed to load NVOS credentials for switch {}: {}",
                    first_row.switch_id,
                    error
                )))
            })?
            .ok_or_else(|| {
                CertificateEndpointLoadError::Invalid(format!(
                    "switch {} is missing NVOS credentials for ConfigureSwitchCertificate",
                    first_row.switch_id
                ))
            })?;

        endpoints.push(SwitchCertificateEndpoint {
            bmc_mac,
            nvos_ip,
            nvos_mac,
            nvos_credentials,
            nvos_host_name,
        });
    }

    Ok(endpoints)
}

/// Validates NMX-C prerequisites and submits switch certificates when
/// ConfigureNmxCluster starts, after any selected compute reboot barrier.
/// Failures proven to occur before RMS dispatch retain the phase for retry. All
/// other submission errors transition the rack to `Error` because no durable
/// job ID proves whether RMS accepted all or part of the batch.
async fn start_configure_nmx_cluster(
    id: &RackId,
    state: &mut Rack,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    rack_profile_id: Option<&RackProfileId>,
    scope: &MaintenanceScope,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    if !scope.is_full_rack() && scope.switch_ids.is_empty() {
        return Ok(skip_configure_nmx_cluster_outcome(
            id,
            "maintenance scope contains no switches",
        ));
    }

    let Some(component_manager) = ctx.services.component_manager.clone() else {
        return transition_to_rack_error(id, state, "component manager not configured", ctx).await;
    };

    let endpoints = match load_nmx_certificate_endpoints(
        &ctx.services.db_pool,
        ctx.services.credential_manager.as_ref(),
        id,
        None,
    )
    .await
    {
        Ok(endpoints) => endpoints,
        Err(CertificateEndpointLoadError::Retry(error)) => return Err(error),
        Err(CertificateEndpointLoadError::Invalid(cause)) => {
            return transition_to_rack_error(id, state, cause, ctx).await;
        }
    };

    if endpoints.is_empty() {
        return Ok(skip_configure_nmx_cluster_outcome(
            id,
            "rack has no switches in inventory",
        ));
    }

    let rack_profile_label = rack_profile_id
        .map(|profile_id| profile_id.to_string())
        .unwrap_or_else(|| "<none>".to_string());

    let Some(profile) = super::resolve_profile(id, rack_profile_id, ctx) else {
        return transition_to_rack_error(
            id,
            state,
            "rack profile is missing or unknown; cannot configure switch certificates",
            ctx,
        )
        .await;
    };

    if profile.rack_hardware_topology.is_none() {
        return transition_to_rack_error(
            id,
            state,
            format!(
                "rack profile '{}' does not define rack_hardware_topology",
                rack_profile_label
            ),
            ctx,
        )
        .await;
    }

    let mut services = switch_mtls_services_as_i32(&[SwitchMtlsService::NvueApi]);

    if ctx
        .services
        .switch_mtls_services
        .contains(&SwitchMtlsService::ScaleUpFabricTelemetryInterface)
    {
        services.extend(switch_mtls_services_as_i32(&[
            SwitchMtlsService::ScaleUpFabricTelemetryInterface,
        ]));
    }

    let job_id = match component_manager
        .batch_configure_switch_certificate(&endpoints, None, Some(&services))
        .await
    {
        Ok(job_id) => job_id,
        Err(ComponentManagerError::RejectedBeforeDispatch(error)) => {
            return Err(StateHandlerError::GenericError(eyre::eyre!(
                "unable to prepare rack switch certificate configuration: {error}"
            )));
        }
        Err(ComponentManagerError::SwitchCertificateSubmission { summary, failure }) => {
            return transition_rack_to_switch_certificate_error(
                id,
                state,
                format!(
                    "switch certificate submission failed: {summary}; RMS job ID: {}",
                    failure.job_id.as_deref().unwrap_or("unavailable")
                ),
                Some(*failure),
                ctx,
            )
            .await;
        }
        Err(error) => {
            return transition_to_rack_error(
                id,
                state,
                format!("Unable to submit rack switch certificate configuration: {error}"),
                ctx,
            )
            .await;
        }
    };

    Ok(StateHandlerOutcome::transition(RackState::Maintenance {
        maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
            configure_nmx_cluster: ConfigureNmxClusterState::WaitForSwitchCertificateJob { job_id },
        },
    }))
}

#[derive(Clone, Copy)]
enum SwitchCertificateJobCompletion {
    SubmitScaleUpFabricManager,
    CompleteMaintenanceActivity,
}

/// Polls a rack certificate batch and advances to the requested next phase.
async fn wait_for_switch_certificate_job(
    id: &RackId,
    state: &mut Rack,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    rack_profile_id: Option<&RackProfileId>,
    scope: &MaintenanceScope,
    job_id: &str,
    completion: SwitchCertificateJobCompletion,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let Some(component_manager) = ctx.services.component_manager.as_deref() else {
        return Ok(StateHandlerOutcome::wait(format!(
            "Unable to poll switch certificate job {job_id}: component manager not configured"
        )));
    };

    let status = match component_manager
        .get_configure_switch_certificate_job_status(job_id)
        .await
    {
        Ok(status) => status,
        Err(error @ ComponentManagerError::NotFound(_)) => {
            return transition_to_rack_error(id, state, error.to_string(), ctx).await;
        }
        Err(error) => {
            tracing::warn!(
                rack_id = %id,
                job_id,
                error = %error,
                "Unable to poll rack switch certificate configuration; retrying"
            );

            return Ok(StateHandlerOutcome::wait(format!(
                "Unable to poll switch certificate job {job_id}: {error}"
            )));
        }
    };

    match status.state {
        ConfigureSwitchCertificateState::Started | ConfigureSwitchCertificateState::InProgress => {
            Ok(StateHandlerOutcome::wait(format!(
                "Switch certificate job {job_id} is {}",
                status.state
            )))
        }
        ConfigureSwitchCertificateState::Completed => match completion {
            SwitchCertificateJobCompletion::SubmitScaleUpFabricManager => {
                configure_scale_up_fabric_manager_v2(id, state, ctx, rack_profile_id, scope).await
            }
            SwitchCertificateJobCompletion::CompleteMaintenanceActivity => {
                Ok(StateHandlerOutcome::transition(RackState::Maintenance {
                    maintenance_state: RackMaintenanceState::Completed,
                }))
            }
        },
        ConfigureSwitchCertificateState::Failed => {
            let cause = status.error.map_or_else(
                || format!("Switch certificate job {job_id} failed"),
                |error| format!("Switch certificate job {job_id} failed: {error}"),
            );

            transition_rack_to_switch_certificate_error(id, state, cause, status.failure, ctx).await
        }
    }
}

/// Binds configured nmx-telemetry after the RMS-selected primary is persisted.
async fn start_primary_switch_certificate_configuration(
    id: &RackId,
    state: &mut Rack,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    component_manager: &ComponentManager,
    primary_switch_id: SwitchId,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let endpoints = match load_nmx_certificate_endpoints(
        &ctx.services.db_pool,
        ctx.services.credential_manager.as_ref(),
        id,
        Some(primary_switch_id),
    )
    .await
    {
        Ok(endpoints) => endpoints,
        Err(CertificateEndpointLoadError::Retry(error)) => return Err(error),
        Err(CertificateEndpointLoadError::Invalid(cause)) => {
            return transition_to_rack_error(id, state, cause, ctx).await;
        }
    };

    let Some(primary_endpoint) = endpoints.into_iter().next() else {
        return transition_to_rack_error(
            id,
            state,
            format!("RMS-selected primary switch {primary_switch_id} has no certificate endpoint"),
            ctx,
        )
        .await;
    };

    let services = switch_mtls_services_as_i32(&[SwitchMtlsService::ScaleUpFabricTelemetry]);

    let job_id = match component_manager
        .batch_configure_switch_certificate(&[primary_endpoint], None, Some(&services))
        .await
    {
        Ok(job_id) => job_id,
        Err(ComponentManagerError::RejectedBeforeDispatch(error)) => {
            return Err(StateHandlerError::GenericError(eyre::eyre!(
                "unable to prepare primary switch certificate configuration: {error}"
            )));
        }
        Err(ComponentManagerError::SwitchCertificateSubmission { summary, failure }) => {
            return transition_rack_to_switch_certificate_error(
                id,
                state,
                format!(
                    "switch certificate submission failed: {summary}; RMS job ID: {}",
                    failure.job_id.as_deref().unwrap_or("unavailable")
                ),
                Some(*failure),
                ctx,
            )
            .await;
        }
        Err(error) => {
            return transition_to_rack_error(
                id,
                state,
                format!("Unable to submit primary switch certificate configuration: {error}"),
                ctx,
            )
            .await;
        }
    };

    tracing::info!(
        rack_id = %id,
        %primary_switch_id,
        %job_id,
        "Submitted primary switch telemetry certificate binding"
    );

    Ok(StateHandlerOutcome::transition(RackState::Maintenance {
        maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
            configure_nmx_cluster: ConfigureNmxClusterState::WaitForPrimarySwitchCertificateJob {
                job_id,
            },
        },
    }))
}

/// Submits the complete rack fabric topology to the idempotent RMS V2 API.
async fn configure_scale_up_fabric_manager_v2(
    id: &RackId,
    state: &mut Rack,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    rack_profile_id: Option<&RackProfileId>,
    scope: &MaintenanceScope,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    if !scope.is_full_rack() && scope.switch_ids.is_empty() {
        return Ok(skip_configure_nmx_cluster_outcome(
            id,
            "maintenance scope contains no switches",
        ));
    }

    let Some(component_manager) = ctx.services.component_manager.clone() else {
        return transition_to_rack_error(id, state, "component manager not configured", ctx).await;
    };

    // RMS selects the primary across the fabric, so V2 always receives the full
    // rack inventory rather than a maintenance-scoped subset.
    let switch_inventory = load_nmx_fabric_inventory(
        id,
        "ConfigureScaleUpFabricManager",
        &ctx.services.db_pool,
        ctx.services.credential_manager.as_ref(),
    )
    .await?;

    if switch_inventory.switches.is_empty() {
        return Ok(skip_configure_nmx_cluster_outcome(
            id,
            "rack has no switches in inventory",
        ));
    }

    if let Err(cause) = validate_switch_inventory_for_nmx_cluster(&switch_inventory.switches) {
        return transition_to_rack_error(id, state, cause, ctx).await;
    }

    let rack_profile_label = rack_profile_id
        .map(|profile_id| profile_id.to_string())
        .unwrap_or_else(|| "<none>".to_string());

    let Some(profile) = super::resolve_profile(id, rack_profile_id, ctx) else {
        return transition_to_rack_error(
            id,
            state,
            format!(
                "rack profile '{}' is missing or unknown; cannot resolve rack_hardware_topology",
                rack_profile_label
            ),
            ctx,
        )
        .await;
    };

    let Some(rack_hardware_topology) = profile.rack_hardware_topology else {
        return transition_to_rack_error(
            id,
            state,
            format!(
                "rack profile '{}' does not define rack_hardware_topology",
                rack_profile_label
            ),
            ctx,
        )
        .await;
    };

    let endpoints = match switch_inventory
        .switches
        .iter()
        .map(switch_endpoint_from_firmware_device)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(endpoints) => endpoints,
        Err(cause) => return transition_to_rack_error(id, state, cause, ctx).await,
    };

    let topology_type = rack_hardware_topology.to_string();

    tracing::info!(
        rack_id = %id,
        topology_type = %topology_type,
        switch_count = switch_inventory.switches.len(),
        "Submitting RMS v2 NMX cluster configuration"
    );

    let job_id = match component_manager
        .configure_scale_up_fabric_manager(&endpoints, rack_hardware_topology)
        .await
    {
        Ok(job_id) => job_id,
        Err(error @ ComponentManagerError::Unsupported(_)) => {
            return transition_to_rack_error(id, state, error.to_string(), ctx).await;
        }
        Err(error) => {
            // The desired-state RPC is idempotent, so any submission error keeps
            // this state retryable, including a lost response after RMS accepted it.
            tracing::warn!(
                rack_id = %id,
                error = %error,
                "Unable to submit RMS v2 NMX cluster configuration; retrying"
            );

            return Ok(StateHandlerOutcome::wait(format!(
                "Unable to submit RMS v2 NMX cluster configuration: {error}"
            )));
        }
    };

    tracing::info!(
        rack_id = %id,
        topology_type = %topology_type,
        switch_count = switch_inventory.switches.len(),
        job_id,
        "V2 ConfigureScaleUpFabricManager submitted; waiting for RMS job"
    );

    // Persist the returned job ID in controller state before polling so restart
    // recovery resumes the accepted RMS operation instead of submitting a new one.
    Ok(StateHandlerOutcome::transition(RackState::Maintenance {
        maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
            configure_nmx_cluster: ConfigureNmxClusterState::WaitForScaleUpFabricManagerJob {
                job_id,
            },
        },
    }))
}

/// Polls one RMS V2 job and selects its next durable controller state.
///
/// Polling failures retain the job ID. A missing RMS job is resubmitted through
/// the idempotent desired-state call, while failed or invalid jobs stop the rack
/// workflow.
async fn wait_for_scale_up_fabric_manager_job(
    id: &RackId,
    state: &mut Rack,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    rack_profile_id: Option<&RackProfileId>,
    scope: &MaintenanceScope,
    job_id: &str,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let Some(component_manager) = ctx.services.component_manager.clone() else {
        return transition_to_rack_error(id, state, "component manager not configured", ctx).await;
    };

    let job = match component_manager
        .get_scale_up_fabric_manager_job_status(job_id)
        .await
    {
        Ok(job) => job,
        Err(error @ ComponentManagerError::Unsupported(_)) => {
            return transition_to_rack_error(id, state, error.to_string(), ctx).await;
        }

        Err(error) => {
            tracing::warn!(
                rack_id = %id,
                job_id,
                error = %error,
                "Unable to poll RMS configuration job; retrying"
            );

            return Ok(StateHandlerOutcome::wait(format!(
                "Unable to poll ConfigureScaleUpFabricManager job {job_id}: {error}"
            )));
        }
    };

    let Some(job) = job else {
        tracing::warn!(
            rack_id = %id,
            job_id,
            "RMS has no state for the configuration job; resubmitting desired state"
        );

        return configure_scale_up_fabric_manager_v2(id, state, ctx, rack_profile_id, scope).await;
    };

    // Job completion proves RMS reconciliation finished, but NICo still reads
    // observed state to discover and persist the RMS-selected primary.
    match job {
        ScaleUpFabricManagerJobStatus::Pending { description } => {
            Ok(StateHandlerOutcome::wait(format!(
                "ConfigureScaleUpFabricManager job {job_id} is {}",
                description
            )))
        }
        ScaleUpFabricManagerJobStatus::Completed => {
            tracing::info!(
                rack_id = %id,
                job_id,
                "ConfigureScaleUpFabricManager job completed; verifying observed primary switch"
            );

            verify_scale_up_fabric_manager_v2(
                id,
                state,
                ctx,
                component_manager.as_ref(),
                rack_profile_id,
            )
            .await
        }
        ScaleUpFabricManagerJobStatus::Failed { error } => {
            let cause = error.map_or_else(
                || format!("ConfigureScaleUpFabricManager job {job_id} failed"),
                |error| format!("ConfigureScaleUpFabricManager job {job_id} failed: {error}"),
            );

            transition_to_rack_error(id, state, cause, ctx).await
        }
        ScaleUpFabricManagerJobStatus::Unknown { execution_state } => transition_to_rack_error(
            id,
            state,
            format!(
                "ConfigureScaleUpFabricManager job {job_id} returned invalid execution state {}",
                execution_state
            ),
            ctx,
        )
        .await,
    }
}

/// Verifies and persists the primary switch and per-switch Fabric Manager
/// status from RMS V2.
///
/// Transient read failures retain the completed-job state for retry. A missing
/// rack profile is terminal because the backend cannot reconstruct the submitted
/// switch identities. Primary selection and Fabric Manager status are committed
/// together before maintenance advances.
async fn verify_scale_up_fabric_manager_v2(
    id: &RackId,
    state: &mut Rack,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
    component_manager: &ComponentManager,
    rack_profile_id: Option<&RackProfileId>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    // Re-resolve the complete fabric after the asynchronous job so status reads
    // use current switch endpoints without weakening the rack-wide contract.
    let switch_inventory = load_nmx_fabric_inventory(
        id,
        "GetScaleUpFabricStatusV2",
        &ctx.services.db_pool,
        ctx.services.credential_manager.as_ref(),
    )
    .await?;

    if switch_inventory.switches.is_empty() {
        return Ok(skip_configure_nmx_cluster_outcome(
            id,
            "rack has no switches in inventory",
        ));
    }

    if let Err(cause) = validate_switch_inventory_for_nmx_cluster(&switch_inventory.switches) {
        return transition_to_rack_error(id, state, cause, ctx).await;
    }

    if super::resolve_profile(id, rack_profile_id, ctx).is_none() {
        return transition_to_rack_error(
            id,
            state,
            "rack profile is missing or unknown; cannot verify RMS ScaleUp Fabric status",
            ctx,
        )
        .await;
    }

    let endpoints = match switch_inventory
        .switches
        .iter()
        .map(switch_endpoint_from_firmware_device)
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(endpoints) => endpoints,
        Err(cause) => return transition_to_rack_error(id, state, cause, ctx).await,
    };

    // RMS owns primary selection in V2. Read the observed switch state instead
    // of reproducing RMS tray-selection policy in NICo.
    let response = match component_manager
        .get_scale_up_fabric_status(&endpoints)
        .await
    {
        Ok(response) => response,
        Err(error @ ComponentManagerError::Unsupported(_)) => {
            return transition_to_rack_error(id, state, error.to_string(), ctx).await;
        }
        Err(error) => {
            tracing::warn!(
                rack_id = %id,
                error = %error,
                "Unable to verify RMS v2 primary switch; retrying"
            );

            return Ok(StateHandlerOutcome::wait(format!(
                "Unable to verify RMS v2 primary switch: {error}"
            )));
        }
    };

    let observed_primary = match observed_primary_switch(&switch_inventory.switches, &response) {
        Ok(primary_switch) => primary_switch,
        Err(cause) => {
            tracing::warn!(
                rack_id = %id,
                cause,
                "RMS v2 primary switch is not yet verifiable; retrying"
            );

            return Ok(StateHandlerOutcome::wait(cause));
        }
    };

    // GetScaleUpFabricStatus identifies the primary, while existing NICo
    // consumers require the richer per-switch Fabric Manager status payload.
    let fabric_manager_status_response = match component_manager
        .batch_get_scale_up_fabric_service_status(&endpoints)
        .await
    {
        Ok(response) => response,
        Err(error @ ComponentManagerError::Unsupported(_)) => {
            return transition_to_rack_error(id, state, error.to_string(), ctx).await;
        }
        Err(error) => {
            let cause = error.to_string();

            tracing::warn!(
                rack_id = %id,
                cause,
                "Unable to read RMS Fabric Manager status; retrying"
            );

            return Ok(StateHandlerOutcome::wait(cause));
        }
    };

    let observed_primary_node_id = observed_primary.to_string();
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;

    // Keep the primary and per-switch status atomic so readers cannot observe a
    // newly selected primary paired with stale Fabric Manager state.
    if let Err(cause) = persist_fabric_manager_statuses(
        txn.as_mut(),
        id,
        &switch_inventory.switches,
        &fabric_manager_status_response,
    )
    .await
    {
        drop(txn);
        return transition_to_rack_error(id, state, cause, ctx).await;
    }

    if let Err(cause) = persist_primary_switch(txn.as_mut(), id, &observed_primary_node_id).await {
        drop(txn);
        return transition_to_rack_error(id, state, cause, ctx).await;
    }

    if !effective_switch_mtls_services(&ctx.services.switch_mtls_services)
        .contains(&SwitchMtlsService::ScaleUpFabricTelemetry)
    {
        return Ok(StateHandlerOutcome::transition(RackState::Maintenance {
            maintenance_state: RackMaintenanceState::Completed,
        })
        .with_txn(txn));
    }

    txn.commit()
        .await
        .map_err(StateHandlerError::from_transaction)?;

    start_primary_switch_certificate_configuration(
        id,
        state,
        ctx,
        component_manager,
        observed_primary,
    )
    .await
}

/// Advances the rack's current maintenance substate.
///
/// At firmware or NVOS update start, an explicit maintenance activity takes
/// precedence over the optional rack-profile firmware object. When neither
/// source exists, the selected update step is skipped. An implicit NVOS phase
/// instead moves the rack to `Error` when a rack-owned selected switch is
/// already in `WaitingForNVOSUpgrade`.
///
/// # Errors
///
/// Returns an error when a required database, credential, firmware-source, or
/// backend operation fails.
pub async fn handle_maintenance(
    id: &RackId,
    state: &mut Rack,
    rack_profile_id: Option<&RackProfileId>,
    maintenance_state: &RackMaintenanceState,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let action_id = state
        .config
        .maintenance_requested
        .as_ref()
        .and_then(|scope| scope.action_id);
    let pool = ctx.services.db_pool.clone();
    let scope = state.config.maintenance_requested.clone();
    let mut outcome = db::cm_action::resume(
        &pool,
        action_id,
        handle_maintenance_inner(id, state, rack_profile_id, maintenance_state, ctx),
    )
    .await?;
    if let RackMaintenanceState::NVOSUpdate { nvos_update } = maintenance_state
        && let Some(scope) = scope
        && let Some(requested_at) = scope.requested_at
        && nvos_update_selected(&scope)
        && (scope.is_full_rack() || !scope.switch_ids.is_empty())
    {
        let failure = match &outcome {
            StateHandlerOutcome::Transition {
                next_state: RackState::Error { cause, .. },
                ..
            } => Some(cause.clone()),
            _ => None,
        };
        let finished = matches!(&outcome, StateHandlerOutcome::Transition {
            next_state: RackState::Maintenance { maintenance_state }, ..
        } if !matches!(maintenance_state, RackMaintenanceState::NVOSUpdate { .. }));
        let skipped = matches!(nvos_update, NvosUpdateState::Start) && finished;
        if skipped
            || (finished
                && state
                    .nvos_update_job
                    .as_ref()
                    .and_then(|job| job.request.as_ref())
                    .is_none_or(|request| request.requested_at != requested_at))
            || failure.is_some()
        {
            let mut txn = match outcome.take_transaction() {
                Some(txn) => txn,
                None => pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?,
            };
            let switch_ids = if let Some(request) = state
                .nvos_update_job
                .as_ref()
                .and_then(|job| job.request.as_ref())
                .filter(|request| request.requested_at == requested_at)
            {
                request.switch_ids.clone()
            } else if matches!(nvos_update, NvosUpdateState::WaitForComplete) {
                let mut switch_ids = Vec::new();
                if let Some(job) = &state.nvos_update_job {
                    for switch in &job.switches {
                        if let Some(switch_id) =
                            nvos_job_switch_id(txn.as_mut(), id, switch).await?
                        {
                            switch_ids.push(switch_id);
                        }
                    }
                }
                switch_ids
            } else {
                let mut switch_ids = db_switch::find_ids(
                    txn.as_mut(),
                    model::switch::SwitchSearchFilter {
                        rack_id: Some(id.clone()),
                        deleted: model::DeletedFilter::Exclude,
                        ..Default::default()
                    },
                )
                .await?;
                if !scope.is_full_rack() {
                    switch_ids.retain(|id| scope.switch_ids.contains(id));
                }
                switch_ids
            };
            // A Start error/skip belongs to a new attempt, never to the previous job.
            let mut job = if matches!(nvos_update, NvosUpdateState::WaitForComplete) {
                state.nvos_update_job.clone().unwrap_or_default()
            } else {
                model::rack::NvosUpdateJob::default()
            };
            let firmware_job = nvos_request_hardware_job(state, &scope, requested_at);
            let firmware = firmware_job.is_some();
            let target_version = match job
                .request
                .as_ref()
                .filter(|request| request.requested_at == requested_at)
            {
                Some(request) => request.target_version.clone(),
                None => firmware_job
                    .and_then(|job| job.firmware_id.clone())
                    .or_else(|| (!job.firmware_id.is_empty()).then(|| job.firmware_id.clone())),
            };
            if skipped || failure.is_some() {
                if matches!(nvos_update, NvosUpdateState::Start) {
                    job.status = Some(if skipped { "skipped" } else { "failed" }.into());
                    job.started_at = Some(requested_at);
                }
                job.completed_at.get_or_insert_with(chrono::Utc::now);
            }
            job.request = Some(model::rack::RackNvosUpdateRequest {
                target_version,
                requested_at,
                switch_ids,
                firmware,
                skipped,
                failure,
            });
            // Reuse the transition transaction so failure cleanup and its NVOS
            // result commit together, including before a backend job exists.
            db_rack::update_nvos_update_job(txn.as_mut(), id, Some(&job)).await?;
            state.nvos_update_job = Some(job);
            outcome = outcome.with_txn(txn);
        }
    }
    Ok(outcome)
}

async fn wait_for_firmware_dispatch_reconciliation(
    operation: &model::component_manager::FirmwareOperationRequest,
    rack_id: &RackId,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    db::compute_firmware_operation::uncertain(txn.as_mut(), operation.id, rack_id).await?;
    Ok(StateHandlerOutcome::wait("firmware dispatch outcome unknown; reconcile RMS and terminate maintenance before resubmitting".into()).with_txn(txn))
}

async fn handle_maintenance_inner(
    id: &RackId,
    state: &mut Rack,
    rack_profile_id: Option<&RackProfileId>,
    maintenance_state: &RackMaintenanceState,
    ctx: &mut StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<RackState>, StateHandlerError> {
    if state.config.maintenance_termination_requested {
        return terminate_active_rack_maintenance(
            id,
            state,
            maintenance_state,
            format!("rack maintenance terminated by operator while in {maintenance_state}"),
            ctx,
        )
        .await;
    }

    let scope = state
        .config
        .maintenance_requested
        .clone()
        .unwrap_or_default();
    let scope = &scope;

    if let Some(next) = next_state_if_activity_not_requested(maintenance_state, scope) {
        tracing::info!(
            rack_id = %id,
            current_state = %maintenance_state,
            next_state = %next,
            "Skipping rack maintenance state not requested by scope activities"
        );
        return Ok(StateHandlerOutcome::transition(RackState::Maintenance {
            maintenance_state: next,
        }));
    }

    match maintenance_state {
        RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade,
        } => match rack_firmware_upgrade {
            FirmwareUpgradeState::Start => {
                if let Some(operation) = scope.firmware_operation.as_ref()
                    && db::compute_firmware_operation::dispatch_started(
                        &ctx.services.db_pool,
                        operation.id,
                        id,
                    )
                    .await?
                {
                    return wait_for_firmware_dispatch_reconciliation(operation, id, ctx).await;
                }
                // A stored access token exists only for explicit maintenance requests
                // and must be cleaned up by the branches that consume those requests.
                let requested_source = requested_firmware_object_json_upgrade(scope);
                let uses_stored_token = requested_source.is_some();

                let (config_json, components, force_update) = match requested_source {
                    Some(requested_source) => requested_source,
                    None => {
                        let config_json =
                            configured_profile_firmware_object_json(id, rack_profile_id, ctx)
                                .await
                                .map_err(|error| {
                                    StateHandlerError::GenericError(eyre::eyre!(error))
                                })?;

                        (config_json, Vec::new(), false)
                    }
                };

                // Defensive: older persisted maintenance state may predate API-side JSON
                // validation.
                let Some(config_json) = config_json.filter(|json| !json.trim().is_empty()) else {
                    if uses_stored_token {
                        return transition_to_rack_error(
                            id,
                            state,
                            "firmware-upgrade rack maintenance requires SOT JSON and access token",
                            ctx,
                        )
                        .await;
                    }

                    let outcome = skip_firmware_upgrade_outcome(
                        id,
                        "firmware object JSON source is not configured for rack maintenance; skipping firmware update",
                        scope,
                    );
                    if let Some(operation) = scope.firmware_operation.as_ref() {
                        let mut txn = ctx
                            .services
                            .db_pool
                            .txn_begin()
                            .await
                            .map_err(StateHandlerError::from_transaction)?;
                        db::compute_firmware_operation::skip(txn.as_mut(), operation.id, id)
                            .await?;
                        return Ok(outcome.with_txn(txn));
                    }
                    return Ok(outcome);
                };

                let nvos_json_pending = explicit_nvos_config_json(scope).is_some();

                let desired_off_machine_ids = {
                    let machine_ids = load_scoped_machines(
                        &mut PgPoolReader::from(ctx.services.db_pool.clone()),
                        id,
                        scope,
                    )
                    .await?
                    .into_iter()
                    .map(|machine| machine.id)
                    .collect::<Vec<_>>();
                    desired_off_machine_ids(&ctx.services.db_pool, &machine_ids).await?
                };
                if !is_automatic_ingestion(state) && !desired_off_machine_ids.is_empty() {
                    if uses_stored_token {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }
                    return transition_to_rack_error(
                        id,
                        state,
                        format!(
                            "rack firmware upgrade cannot target machines whose desired power state is Off: {}",
                            format_machine_ids(&desired_off_machine_ids)
                        ),
                        ctx,
                    )
                    .await;
                }

                let Some(rack_firmware_update_manager) =
                    ctx.services.rack_firmware_update_manager.as_deref()
                else {
                    if uses_stored_token {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }

                    let cause = "rack firmware update manager not configured";
                    return transition_to_rack_error(id, state, cause, ctx).await;
                };

                // Profile-driven ingestion has no caller token. The backend
                // supplies its unauthenticated representation.
                let access_token = if uses_stored_token {
                    match load_rack_maintenance_access_token(
                        ctx.services.credential_manager.as_ref(),
                        id,
                    )
                    .await
                    {
                        Ok(access_token) => Some(access_token),
                        Err(error) => {
                            let message = error.to_string();
                            return transition_to_rack_error(id, state, &message, ctx).await;
                        }
                    }
                } else {
                    None
                };

                let profile = super::resolve_profile(id, rack_profile_id, ctx);

                let inventory = if is_automatic_ingestion(state) {
                    load_ingestion_firmware_inventory(state, ctx.services).await?
                } else {
                    load_rack_firmware_inventory(
                        &ctx.services.db_pool,
                        ctx.services.credential_manager.as_ref(),
                        id,
                    )
                    .await
                    .map_err(|error| {
                        StateHandlerError::GenericError(eyre::eyre!(
                            "failed to load rack firmware inventory: {}",
                            error
                        ))
                    })?
                };
                let inventory = filter_inventory_by_scope(inventory, scope);

                if !is_automatic_ingestion(state)
                    && inventory.machines.is_empty()
                    && inventory.switches.is_empty()
                {
                    if uses_stored_token && !nvos_json_pending {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }
                    return Ok(skip_firmware_upgrade_outcome(
                        id,
                        "no compute or switch devices require rack firmware updates",
                        scope,
                    ));
                }

                let Some(profile) = profile else {
                    // Keep this aligned with the NVOS missing-profile path.
                    // Startup validation deliberately does not scan rack rows,
                    // so this call-time error still owns token cleanup.
                    if uses_stored_token {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }

                    return transition_to_rack_error(
                        id,
                        state,
                        "rack profile is missing or unknown; cannot build RMS node descriptors",
                        ctx,
                    )
                    .await;
                };

                tracing::info!(
                    rack_id = %id,
                    firmware_source = if uses_stored_token {
                        "maintenance_request"
                    } else {
                        "rack_profile"
                    },
                    machine_count = inventory.machines.len(),
                    switch_count = inventory.switches.len(),
                    component_count = components.len(),
                    force_update,
                    "Submitting rack firmware update"
                );

                // Keep an empty current-cycle job when no device is ready yet,
                // so subsequent iterations can admit compute without an empty RPC.
                if (!inventory.machines.is_empty() || !inventory.switches.is_empty())
                    && let Some(operation) = scope.firmware_operation.as_ref()
                {
                    let mut txn = ctx
                        .services
                        .db_pool
                        .txn_begin()
                        .await
                        .map_err(StateHandlerError::from_transaction)?;
                    let claimed = db::compute_firmware_operation::begin_dispatch(
                        txn.as_mut(),
                        operation.id,
                        id,
                    )
                    .await?;
                    txn.commit()
                        .await
                        .map_err(StateHandlerError::from_transaction)?;
                    if !claimed {
                        return wait_for_firmware_dispatch_reconciliation(operation, id, ctx).await;
                    }
                }
                let submit_result =
                    if inventory.machines.is_empty() && inventory.switches.is_empty() {
                        Ok(FirmwareUpgradeJob::default())
                    } else {
                        rack_firmware_update_manager
                            .start_firmware_update(RackFirmwareUpdateRequest {
                                rack_id: id,
                                profile,
                                config_json: &config_json,
                                access_token: access_token.as_deref(),
                                force_update,
                                components: &components,
                                machines: inventory.machines.clone(),
                                switches: inventory.switches.clone(),
                            })
                            .await
                    };

                if uses_stored_token && (submit_result.is_err() || !nvos_json_pending) {
                    delete_rack_maintenance_access_token(
                        ctx.services.credential_manager.as_ref(),
                        id,
                        &ctx.services.instrumentation,
                    )
                    .await;
                }

                if submit_result.is_err()
                    && let Some(operation) = scope.firmware_operation.as_ref()
                {
                    return wait_for_firmware_dispatch_reconciliation(operation, id, ctx).await;
                }
                let mut job = match submit_result {
                    Ok(job) => job,
                    Err(ComponentManagerError::Internal(cause)) => {
                        let cause = StateHandlerError::GenericError(eyre::eyre!(cause)).to_string();

                        return transition_to_rack_error_with_firmware_job(
                            id,
                            state,
                            "firmware-object-json",
                            cause,
                            ctx,
                        )
                        .await;
                    }
                    Err(error) => {
                        return transition_to_rack_error_with_firmware_job(
                            id,
                            state,
                            "firmware-object-json",
                            error.to_string(),
                            ctx,
                        )
                        .await;
                    }
                };

                tracing::info!(
                    rack_id = %id,
                    backend_job_id = ?job.job_id,
                    machine_result_count = job.machines.len(),
                    switch_result_count = job.switches.len(),
                    power_shelf_result_count = job.power_shelves.len(),
                    "Rack firmware update was accepted"
                );

                let mut txn = ctx
                    .services
                    .db_pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;
                let power_shelf_ids = db_power_shelf::find_ids(
                    txn.as_mut(),
                    model::power_shelf::PowerShelfSearchFilter {
                        rack_id: Some(id.clone()),
                        deleted: model::DeletedFilter::Exclude,
                        ..Default::default()
                    },
                )
                .await?;
                let mut power_shelf_ids = filter_power_shelf_ids_by_scope(power_shelf_ids, scope);
                if is_automatic_ingestion(state) {
                    let shelves = if power_shelf_ids.is_empty() {
                        Vec::new()
                    } else {
                        db_power_shelf::find_by(
                            txn.as_mut(),
                            db::ObjectColumnFilter::List(
                                db_power_shelf::IdColumn,
                                &power_shelf_ids,
                            ),
                        )
                        .await?
                    };
                    power_shelf_ids = shelves
                        .iter()
                        .filter(|shelf| {
                            matches!(
                                shelf.controller_state.value,
                                model::power_shelf::PowerShelfControllerState::Ready
                            ) && shelf.power_shelf_reprovisioning_requested.is_none()
                        })
                        .map(|shelf| shelf.id)
                        .collect();
                    job.ingestion_power_shelf_ids = Some(power_shelf_ids.clone());
                }
                trigger_rack_firmware_reprovisioning_requests(
                    txn.as_mut(),
                    id,
                    &inventory.machine_ids,
                    &inventory.switch_ids,
                    &power_shelf_ids,
                    &scope.activities,
                )
                .await?;
                clear_rack_firmware_device_statuses(
                    txn.as_mut(),
                    &inventory.machine_ids,
                    &inventory.switch_ids,
                    &power_shelf_ids,
                )
                .await?;
                job.started_at = Some(chrono::Utc::now());
                db_rack::update_firmware_upgrade_job(txn.as_mut(), id, Some(&job)).await?;
                state.firmware_upgrade_job = Some(job);

                Ok(StateHandlerOutcome::transition(RackState::Maintenance {
                    maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                        rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
                    },
                })
                .with_txn(txn))
            }
            FirmwareUpgradeState::WaitForComplete => {
                if state.firmware_upgrade_job.is_none() {
                    return Ok(StateHandlerOutcome::wait(
                        "firmware upgrade: no job recorded yet".into(),
                    ));
                }

                let power_blocked_machine_ids =
                    power_blocked_rack_firmware_machine_ids(&ctx.services.db_pool, id, scope)
                        .await?;
                if !power_blocked_machine_ids.is_empty() {
                    let now = chrono::Utc::now();
                    let mut job = state.firmware_upgrade_job.clone().unwrap();
                    job.status = Some(FirmwareProgressState::Failed);
                    if job.completed_at.is_none() {
                        job.completed_at = Some(now);
                    }
                    let cause = format!(
                        "rack firmware upgrade cannot progress because target machines are Ready with desired power state Off: {}",
                        format_machine_ids(&power_blocked_machine_ids)
                    );

                    // Keep the persisted maintenance scope intact while deleting credentials so
                    // a concurrent termination can still unwind only the originally requested
                    // devices.
                    delete_rack_maintenance_access_token(
                        ctx.services.credential_manager.as_ref(),
                        id,
                        &ctx.services.instrumentation,
                    )
                    .await;

                    let mut recovery_txn = ctx
                        .services
                        .db_pool
                        .txn_begin()
                        .await
                        .map_err(StateHandlerError::from_transaction)?;
                    db_rack::update_firmware_upgrade_job(recovery_txn.as_mut(), id, Some(&job))
                        .await?;
                    state.firmware_upgrade_job = Some(job);

                    let initiator = rack_maintenance_initiator(id);
                    for machine_id in &power_blocked_machine_ids {
                        db_host_machine_update::clear_ready_host_reprovisioning_request(
                            recovery_txn.as_mut(),
                            machine_id,
                            &initiator,
                        )
                        .await?;
                    }

                    if let Some(operation) = scope.firmware_operation.as_ref() {
                        db::compute_firmware_operation::fail(recovery_txn.as_mut(), operation.id, id,
                            "rack firmware operation could not continue while selected machines were powered off").await?;
                    }
                    if state.config.maintenance_requested.is_some() {
                        state.config.maintenance_requested = None;
                        db_rack::update(recovery_txn.as_mut(), id, &state.config).await?;
                    }
                    tracing::warn!(rack_id = %id, %cause, "Rack maintenance failed, transitioning to Error");
                    return Ok(StateHandlerOutcome::transition(RackState::Error {
                        certificate_failure: None,
                        cause,
                        recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
                    })
                    .with_txn(recovery_txn));
                }

                let Some(rack_firmware_update_manager) =
                    ctx.services.rack_firmware_update_manager.as_deref()
                else {
                    if explicit_nvos_config_json(scope).is_some() {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }

                    let cause = "rack firmware update manager not configured";
                    return transition_to_rack_error(id, state, cause, ctx).await;
                };

                let current_job = state.firmware_upgrade_job.as_ref().unwrap();

                let mut job = rack_firmware_update_manager
                    .get_firmware_update_status(current_job)
                    .await
                    .map_err(|error| StateHandlerError::GenericError(eyre::eyre!(error)))?;

                let mut txn = ctx
                    .services
                    .db_pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;

                for device in job.machines.iter() {
                    if let Some(machine_id) =
                        resolve_machine_id_for_firmware_device(txn.as_mut(), device).await?
                    {
                        let mut fw_status = firmware_device_status(&job, device);
                        if let Some(previous) = db_machine::find_one(
                            txn.as_mut(),
                            &machine_id,
                            model::machine::machine_search_config::MachineSearchConfig::default(),
                        )
                        .await?
                        .and_then(|machine| machine.rack_fw_details)
                        .filter(|previous| previous.task_id == fw_status.task_id)
                        {
                            fw_status.started_at = previous.started_at;
                        }
                        db_machine::update_rack_fw_details(
                            txn.as_mut(),
                            &machine_id,
                            Some(&fw_status),
                        )
                        .await?;
                        if let Some(operation) = scope.firmware_operation.as_ref() {
                            use model::component_manager::FirmwareState;
                            let status = match &device.status {
                                FirmwareProgressState::Pending => FirmwareState::Queued,
                                FirmwareProgressState::InProgress => FirmwareState::InProgress,
                                FirmwareProgressState::Completed => FirmwareState::Completed,
                                FirmwareProgressState::Failed => FirmwareState::Failed,
                                FirmwareProgressState::Unknown(_) => FirmwareState::Unknown,
                            };
                            db::compute_firmware_operation::observe(
                                txn.as_mut(),
                                operation.id,
                                machine_id,
                                id,
                                status,
                                device.job_id.as_deref(),
                                device.error_message.as_deref(),
                            )
                            .await?;
                        }
                    }
                }

                for device in job.switches.iter() {
                    if let Some(switch_id) =
                        resolve_switch_id_for_firmware_device(txn.as_mut(), id, device).await?
                    {
                        let fw_status = firmware_device_status(&job, device);
                        db_switch::update_firmware_upgrade_status(
                            txn.as_mut(),
                            switch_id,
                            Some(&fw_status),
                        )
                        .await?;
                    }
                }

                for device in job.power_shelves.iter() {
                    if let Some(power_shelf_id) =
                        resolve_power_shelf_id_for_firmware_device(txn.as_mut(), id, device).await?
                    {
                        let fw_status = firmware_device_status(&job, device);
                        db_power_shelf::update_firmware_upgrade_status(
                            txn.as_mut(),
                            power_shelf_id,
                            Some(&fw_status),
                        )
                        .await?;
                    }
                }

                // When RMS does not yet report power-shelf devices, stamp
                // Completed for scoped shelves so enabled controllers can leave
                // WaitingForRackFirmwareUpgrade without hanging.
                if job.power_shelves.is_empty() {
                    let power_shelf_ids = db_power_shelf::find_ids(
                        txn.as_mut(),
                        model::power_shelf::PowerShelfSearchFilter {
                            rack_id: Some(id.clone()),
                            deleted: model::DeletedFilter::Exclude,
                            ..Default::default()
                        },
                    )
                    .await?;
                    let mut power_shelf_ids =
                        filter_power_shelf_ids_by_scope(power_shelf_ids, scope);
                    if is_automatic_ingestion(state) {
                        if let Some(admitted) = &job.ingestion_power_shelf_ids {
                            power_shelf_ids.retain(|id| admitted.contains(id));
                        } else {
                            // Predecessor jobs recorded shelf ownership in child requests.
                            let shelves = if power_shelf_ids.is_empty() {
                                Vec::new()
                            } else {
                                db_power_shelf::find_by(
                                    txn.as_mut(),
                                    db::ObjectColumnFilter::List(
                                        db_power_shelf::IdColumn,
                                        &power_shelf_ids,
                                    ),
                                )
                                .await?
                            };
                            let initiator = rack_maintenance_initiator(id);
                            power_shelf_ids = shelves
                                .iter()
                                .filter(|shelf| {
                                    shelf
                                        .power_shelf_reprovisioning_requested
                                        .as_ref()
                                        .is_some_and(|request| request.initiator == initiator)
                                })
                                .map(|shelf| shelf.id)
                                .collect();
                            job.ingestion_power_shelf_ids = Some(power_shelf_ids.clone());
                        }
                    }
                    if !power_shelf_ids.is_empty() {
                        let fw_status = RackFirmwareUpgradeStatus {
                            task_id: job.job_id.clone().unwrap_or_else(|| "unknown".to_string()),
                            status: RackFirmwareUpgradeState::Completed,
                            started_at: job.started_at,
                            ended_at: Some(chrono::Utc::now()),
                        };
                        for power_shelf_id in power_shelf_ids {
                            db_power_shelf::update_firmware_upgrade_status(
                                txn.as_mut(),
                                power_shelf_id,
                                Some(&fw_status),
                            )
                            .await?;
                        }
                    }
                }

                if state.config.ingestion_in_progress
                    && state.config.maintenance_requested.is_none()
                {
                    // Existing device controllers consume these results independently
                    // of supplemental admission. Commit before any fallible dispatch
                    // so a late host cannot roll back their firmware completion.
                    db_rack::update_firmware_upgrade_job(txn.as_mut(), id, Some(&job)).await?;
                    txn.commit()
                        .await
                        .map_err(StateHandlerError::from_transaction)?;
                    state.firmware_upgrade_job = Some(job.clone());
                    reconcile_ingestion_firmware_machines(state, rack_profile_id, &mut job, ctx)
                        .await?;
                    txn = ctx
                        .services
                        .db_pool
                        .txn_begin()
                        .await
                        .map_err(StateHandlerError::from_transaction)?;
                }

                // Advancement is driven by machine/switch/power-shelf controller
                // states for devices in this rack that are selected by the
                // maintenance scope.
                let (progress, pending_device_ids) = evaluate_firmware_progress_from_devices(
                    txn.as_mut(),
                    id,
                    scope,
                    (state.config.ingestion_in_progress
                        && state.config.maintenance_requested.is_none())
                    .then_some(&job),
                )
                .await?;

                match progress {
                    DeviceFirmwareProgress::Waiting {
                        pending,
                        total,
                        completed,
                        failed,
                    } => {
                        db_rack::update_firmware_upgrade_job(txn.as_mut(), id, Some(&job)).await?;
                        state.firmware_upgrade_job = Some(job);
                        Ok(StateHandlerOutcome::wait(format!(
                            "firmware upgrade: waiting for machine/switch/power-shelf controllers (completed={}, failed={}, pending={}/{}; pending devices: [{}])",
                            completed,
                            failed,
                            pending,
                            total,
                            pending_device_ids.join(", ")
                        ))
                        .with_txn(txn))
                    }
                    DeviceFirmwareProgress::Failed {
                        failed_device_ids,
                        total,
                    } => {
                        if let Some(operation) = scope.firmware_operation.as_ref() {
                            db::compute_firmware_operation::fail(txn.as_mut(), operation.id, id,
                                "rack firmware update failed before this device reported completion").await?;
                        }
                        let should_cleanup_token = explicit_nvos_config_json(scope).is_some();
                        let now = chrono::Utc::now();
                        job.status = Some(FirmwareProgressState::Failed);
                        if job.completed_at.is_none() {
                            job.completed_at = Some(now);
                        }
                        let cause = format!(
                            "firmware upgrade failed: {}/{} devices failed; failed devices: [{}]",
                            failed_device_ids.len(),
                            total,
                            failed_device_ids.join(", ")
                        );

                        // Persist the device status updates already accumulated in this
                        // transaction, but leave the maintenance scope intact while deleting
                        // credentials so a concurrent termination retains the original scope.
                        txn.commit()
                            .await
                            .map_err(StateHandlerError::from_transaction)?;
                        if should_cleanup_token {
                            delete_rack_maintenance_access_token(
                                ctx.services.credential_manager.as_ref(),
                                id,
                                &ctx.services.instrumentation,
                            )
                            .await;
                        }

                        let mut recovery_txn = ctx
                            .services
                            .db_pool
                            .txn_begin()
                            .await
                            .map_err(StateHandlerError::from_transaction)?;
                        db_rack::update_firmware_upgrade_job(recovery_txn.as_mut(), id, Some(&job))
                            .await?;
                        state.firmware_upgrade_job = Some(job);
                        if state.config.maintenance_requested.is_some() {
                            state.config.maintenance_requested = None;
                            db_rack::update(recovery_txn.as_mut(), id, &state.config).await?;
                        }
                        tracing::warn!(rack_id = %id, %cause, "Rack maintenance failed, transitioning to Error");
                        Ok(StateHandlerOutcome::transition(RackState::Error {
                            certificate_failure: None,
                            cause,
                            recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
                        })
                        .with_txn(recovery_txn))
                    }
                    DeviceFirmwareProgress::Completed { completed, total } => {
                        let now = chrono::Utc::now();
                        job.status = Some(FirmwareProgressState::Completed);
                        if job.completed_at.is_none() {
                            job.completed_at = Some(now);
                        }
                        db_rack::update_firmware_upgrade_job(txn.as_mut(), id, Some(&job)).await?;
                        let next_maintenance_state = if job.return_to_completed {
                            RackMaintenanceState::Completed
                        } else {
                            next_state_after_firmware(scope)
                        };
                        state.firmware_upgrade_job = Some(job);

                        tracing::info!(
                            rack_id = %id,
                            completed_device_count = completed,
                            total_device_count = total,
                            next_state = %next_maintenance_state,
                            "Rack firmware upgrade complete on machine/switch controllers; advancing to next selected activity"
                        );

                        Ok(StateHandlerOutcome::transition(RackState::Maintenance {
                            maintenance_state: next_maintenance_state,
                        })
                        .with_txn(txn))
                    }
                }
            }
        },
        RackMaintenanceState::NVOSUpdate { nvos_update } => match nvos_update {
            NvosUpdateState::Start => {
                let explicit_config_json = explicit_nvos_config_json(scope);
                let uses_stored_token = explicit_config_json.is_some();

                if explicit_config_json
                    .as_ref()
                    .is_some_and(|config_json| config_json.trim().is_empty())
                {
                    delete_rack_maintenance_access_token(
                        ctx.services.credential_manager.as_ref(),
                        id,
                        &ctx.services.instrumentation,
                    )
                    .await;

                    return transition_to_rack_error(
                        id,
                        state,
                        "nvos-update rack maintenance requires SOT JSON and access token",
                        ctx,
                    )
                    .await;
                }

                if !scope.is_full_rack() && scope.switch_ids.is_empty() {
                    if uses_stored_token {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }

                    return Ok(skip_nvos_update_outcome(
                        id,
                        "no switches selected by the maintenance scope",
                        scope,
                    ));
                }

                let config_json = match explicit_config_json {
                    Some(config_json) => config_json,
                    None => {
                        let config_json =
                            configured_profile_firmware_object_json(id, rack_profile_id, ctx)
                                .await
                                .map_err(|error| {
                                    StateHandlerError::GenericError(eyre::eyre!(error))
                                })?;

                        let Some(config_json) = config_json else {
                            let switch_waiting_for_nvos =
                                scoped_switch_waiting_for_nvos(&ctx.services.db_pool, id, scope)
                                    .await?;

                            if switch_waiting_for_nvos {
                                return transition_to_rack_error(
                                    id,
                                    state,
                                    "rack profile firmware object is unavailable while a selected switch is waiting for NVOS update",
                                    ctx,
                                )
                                .await;
                            }

                            return Ok(skip_nvos_update_outcome(
                                id,
                                "firmware object JSON source is not configured for rack maintenance",
                                scope,
                            ));
                        };

                        config_json
                    }
                };

                let Some(nvos_update_manager) = ctx.services.nvos_update_manager.as_deref() else {
                    if uses_stored_token {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }

                    return transition_to_rack_error(id, state, "RMS client not configured", ctx)
                        .await;
                };

                let access_token = if uses_stored_token {
                    match load_rack_maintenance_access_token(
                        ctx.services.credential_manager.as_ref(),
                        id,
                    )
                    .await
                    {
                        Ok(access_token) => access_token,
                        Err(error) => {
                            let message = error.to_string();
                            return transition_to_rack_error(id, state, &message, ctx).await;
                        }
                    }
                } else {
                    rms_access_token_or_noauth(None)
                };

                let profile = super::resolve_profile(id, rack_profile_id, ctx);

                let switch_inventory = load_rack_switch_firmware_inventory(
                    &ctx.services.db_pool,
                    ctx.services.credential_manager.as_ref(),
                    id,
                )
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to load rack switch firmware inventory for NVOS update: {}",
                        error
                    ))
                })?;
                let switch_inventory = filter_switch_inventory_by_scope(switch_inventory, scope);

                if switch_inventory.switches.is_empty() {
                    if uses_stored_token {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }

                    return Ok(skip_nvos_update_outcome(
                        id,
                        "no switches require an NVOS update",
                        scope,
                    ));
                }

                let Some(profile) = profile else {
                    if uses_stored_token {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }

                    return transition_to_rack_error(
                        id,
                        state,
                        "rack profile is missing or unknown; cannot build RMS switch node descriptor",
                        ctx,
                    )
                    .await;
                };

                // Profile errors are terminal for this maintenance request and
                // take precedence over retryable switch credential errors.
                if let Err(error) = switch_node_identity_for_profile(profile) {
                    if uses_stored_token {
                        delete_rack_maintenance_access_token(
                            ctx.services.credential_manager.as_ref(),
                            id,
                            &ctx.services.instrumentation,
                        )
                        .await;
                    }

                    return transition_to_rack_error(id, state, error.to_string(), ctx).await;
                }

                let rack_hardware_type = profile_hardware_type_or_any(Some(profile));
                let software_type = firmware_type_for_profile(profile);

                tracing::info!(
                    rack_id = %id,
                    software_type,
                    hardware_type = %rack_hardware_type,
                    switch_count = switch_inventory.switches.len(),
                    "Rack switch system image FromJSON update starting",
                );

                for switch in &switch_inventory.switches {
                    switch.os_ip.as_ref().ok_or_else(|| {
                        StateHandlerError::GenericError(eyre::eyre!(
                            "switch {} has no NVOS IP for rack NVOS update",
                            switch.mac
                        ))
                    })?;
                    switch.os_username.as_ref().ok_or_else(|| {
                        StateHandlerError::GenericError(eyre::eyre!(
                            "switch {} has no NVOS username for rack NVOS update",
                            switch.mac
                        ))
                    })?;
                    switch.os_password.as_ref().ok_or_else(|| {
                        StateHandlerError::GenericError(eyre::eyre!(
                            "switch {} has no NVOS password for rack NVOS update",
                            switch.mac
                        ))
                    })?;
                }

                let submitted_switch_ids: Vec<_> = switch_inventory
                    .switch_ids
                    .iter()
                    .copied()
                    .filter(|id| {
                        switch_inventory
                            .switches
                            .iter()
                            .any(|switch| switch.node_id == id.to_string())
                    })
                    .collect();
                let submit_result = nvos_update_manager
                    .start_nvos_update(NvosUpdateRequest {
                        rack_id: id,
                        profile,
                        config_json: &config_json,
                        access_token: &access_token,
                        switches: switch_inventory.switches,
                    })
                    .await;

                // Invalid requests cannot succeed on retry. Backend submission
                // failures remain handler errors, with the token retained so
                // the Start state can resubmit the request.
                let mut job = match submit_result {
                    Ok(job) => job,
                    Err(ComponentManagerError::InvalidArgument(cause)) => {
                        if uses_stored_token {
                            delete_rack_maintenance_access_token(
                                ctx.services.credential_manager.as_ref(),
                                id,
                                &ctx.services.instrumentation,
                            )
                            .await;
                        }

                        return transition_to_rack_error(id, state, &cause, ctx).await;
                    }
                    Err(ComponentManagerError::Internal(cause))
                    | Err(ComponentManagerError::RejectedBeforeDispatch(cause)) => {
                        return Err(StateHandlerError::GenericError(eyre::eyre!(cause)));
                    }
                    Err(error) => return Err(StateHandlerError::GenericError(eyre::eyre!(error))),
                };

                if uses_stored_token {
                    delete_rack_maintenance_access_token(
                        ctx.services.credential_manager.as_ref(),
                        id,
                        &ctx.services.instrumentation,
                    )
                    .await;
                }

                let mut txn = ctx
                    .services
                    .db_pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;
                clear_nvos_update_statuses(txn.as_mut(), &switch_inventory.switch_ids).await?;
                job.request = scope.requested_at.map(|requested_at| {
                    let firmware_job = nvos_request_hardware_job(state, scope, requested_at);
                    model::rack::RackNvosUpdateRequest {
                        target_version: firmware_job
                            .and_then(|job| job.firmware_id.clone())
                            .or_else(|| {
                                (!job.firmware_id.is_empty()).then(|| job.firmware_id.clone())
                            }),
                        requested_at,
                        switch_ids: submitted_switch_ids,
                        firmware: firmware_job.is_some(),
                        skipped: false,
                        failure: None,
                    }
                });
                db_rack::update_nvos_update_job(txn.as_mut(), id, Some(&job)).await?;
                state.nvos_update_job = Some(job);

                Ok(StateHandlerOutcome::transition(RackState::Maintenance {
                    maintenance_state: RackMaintenanceState::NVOSUpdate {
                        nvos_update: NvosUpdateState::WaitForComplete,
                    },
                })
                .with_txn(txn))
            }
            NvosUpdateState::WaitForComplete => {
                let current_job = match &state.nvos_update_job {
                    Some(job) => job,
                    None => {
                        return Ok(StateHandlerOutcome::wait(
                            "nvos update: no job recorded yet".into(),
                        ));
                    }
                };

                let Some(nvos_update_manager) = ctx.services.nvos_update_manager.as_deref() else {
                    return transition_to_rack_error(id, state, "RMS client not configured", ctx)
                        .await;
                };

                let mut job = nvos_update_manager
                    .get_nvos_update_status(current_job)
                    .await
                    .map_err(|error| StateHandlerError::GenericError(eyre::eyre!(error)))?;

                let images_terminal = job
                    .all_switches()
                    .all(|switch| matches!(switch.status.as_str(), "completed" | "failed"));

                let mut password_failure = None;
                if images_terminal {
                    let Some(profile) = super::resolve_profile(id, rack_profile_id, ctx) else {
                        let cause =
                            "rack profile is missing or unknown; cannot recover NVOS credentials";

                        tracing::warn!(rack_id = %id, %cause, "Rack maintenance failed, transitioning to Error");

                        state.nvos_update_job = Some(job.clone());
                        state.config.maintenance_requested = None;

                        let mut txn = ctx
                            .services
                            .db_pool
                            .txn_begin()
                            .await
                            .map_err(StateHandlerError::from_transaction)?;
                        db_rack::update_nvos_update_job(txn.as_mut(), id, Some(&job)).await?;
                        db_rack::update(txn.as_mut(), id, &state.config).await?;

                        return Ok(StateHandlerOutcome::transition(RackState::Error {
                            certificate_failure: None,
                            cause: cause.to_string(),
                            recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
                        })
                        .with_txn(txn));
                    };

                    for switch in job.all_switches_mut() {
                        match switch.password_update.clone() {
                            NvosPasswordUpdateState::Completed => continue,
                            NvosPasswordUpdateState::InProgress { job_id } => {
                                switch.password_update = match nvos_update_manager
                                    .get_nvos_password_update_status(&job_id)
                                    .await
                                    .map_err(|error| {
                                        StateHandlerError::GenericError(eyre::eyre!(error))
                                    })? {
                                    SwitchPasswordRotationState::Completed => {
                                        NvosPasswordUpdateState::Completed
                                    }
                                    SwitchPasswordRotationState::Pending => {
                                        NvosPasswordUpdateState::InProgress { job_id }
                                    }

                                    SwitchPasswordRotationState::Failed => {
                                        password_failure = Some(format!(
                                            "NVOS password recovery job {job_id} failed for switch {}",
                                            switch.node_id
                                        ));
                                        break;
                                    }

                                    SwitchPasswordRotationState::NotFound
                                    | SwitchPasswordRotationState::Unknown => {
                                        NvosPasswordUpdateState::NotStarted
                                    }
                                };

                                continue;
                            }
                            NvosPasswordUpdateState::NotStarted => {}
                        }

                        let switch_id = switch.node_id.parse().map_err(|error| {
                            StateHandlerError::GenericError(eyre::eyre!(
                                "invalid switch ID in NVOS job: {error}"
                            ))
                        })?;

                        let bmc_mac = switch.mac.parse().map_err(|error| {
                            StateHandlerError::GenericError(eyre::eyre!(
                                "invalid switch MAC in NVOS job: {error}"
                            ))
                        })?;

                        let nvos_ip = switch.nvos_ip.parse().map_err(|error| {
                            StateHandlerError::GenericError(eyre::eyre!(
                                "invalid NVOS IP in NVOS job: {error}"
                            ))
                        })?;

                        let credentials = ctx
                            .services
                            .credential_manager
                            .get_credentials(&CredentialKey::SwitchNvosAdmin {
                                bmc_mac_address: bmc_mac,
                            })
                            .await
                            .map_err(|error| StateHandlerError::GenericError(eyre::eyre!(error)))?
                            .ok_or_else(|| {
                                StateHandlerError::GenericError(eyre::eyre!(
                                    "switch {switch_id} has no desired NVOS credentials"
                                ))
                            })?;

                        let job_id = nvos_update_manager
                            .start_nvos_password_update(
                                id,
                                profile,
                                &switch_id,
                                nvos_ip,
                                &credentials,
                            )
                            .await
                            .map_err(|error| StateHandlerError::GenericError(eyre::eyre!(error)))?;

                        switch.password_update = NvosPasswordUpdateState::InProgress { job_id };
                    }

                    if job
                        .all_switches()
                        .any(|switch| switch.password_update != NvosPasswordUpdateState::Completed)
                    {
                        job.status = Some("in_progress".into());
                        job.completed_at = None;
                    }
                }

                let mut txn = ctx
                    .services
                    .db_pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;

                let build_status = |switch: &NvosUpdateSwitchStatus| -> SwitchNvosUpdateStatus {
                    let status = match (&switch.password_update, switch.status.as_str()) {
                        (NvosPasswordUpdateState::Completed, "completed") => {
                            SwitchNvosUpdateState::Completed
                        }
                        (NvosPasswordUpdateState::Completed, "failed") => {
                            SwitchNvosUpdateState::Failed {
                                cause: switch.error_message.clone().unwrap_or_else(|| {
                                    format!("RMS reported NVOS failure for {}", switch.mac)
                                }),
                            }
                        }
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
                        ended_at: if switch.password_update == NvosPasswordUpdateState::Completed
                            && (switch.status == "completed" || switch.status == "failed")
                        {
                            Some(chrono::Utc::now())
                        } else {
                            None
                        },
                    }
                };

                for switch in job.switches.iter() {
                    let switch_id = nvos_job_switch_id(txn.as_mut(), id, switch).await?;
                    if let Some(switch_id) = switch_id {
                        let nvos_status = build_status(switch);
                        db_switch::update_nvos_update_status(
                            txn.as_mut(),
                            switch_id,
                            Some(&nvos_status),
                        )
                        .await?;
                    } else {
                        tracing::error!(
                            mac_address = %switch.mac,
                            "switch not found in database for NVOS update",
                        );
                    }
                }

                let total = job.all_switches().count();
                let completed = job
                    .all_switches()
                    .filter(|switch| switch.status == "completed")
                    .count();
                let failed_switch_ids = failed_nvos_switch_ids(&job);
                let failed = failed_switch_ids.len();

                let password_updates_completed = job
                    .all_switches()
                    .filter(|switch| switch.password_update == NvosPasswordUpdateState::Completed)
                    .count();

                if let Some(cause) = password_failure {
                    // Commit earlier peers' recovery observations before the
                    // failure transition, using the same transaction as cleanup.
                    db_rack::update_nvos_update_job(txn.as_mut(), id, Some(&job)).await?;
                    state.nvos_update_job = Some(job);
                    let outcome = rack_maintenance_error_outcome(id, cause).with_txn(txn);
                    return clear_maintenance_requested_on_error(id, state, outcome, ctx).await;
                }

                if images_terminal && password_updates_completed < total {
                    db_rack::update_nvos_update_job(txn.as_mut(), id, Some(&job)).await?;

                    state.nvos_update_job = Some(job);

                    return Ok(StateHandlerOutcome::wait(format!(
                        "nvos password recovery: {}/{} switches completed",
                        password_updates_completed, total
                    ))
                    .with_txn(txn));
                }

                if images_terminal && failed > 0 {
                    db_rack::update_nvos_update_job(txn.as_mut(), id, Some(&job)).await?;
                    state.nvos_update_job = Some(job);
                    let cause = format!(
                        "NVOS update failed: {}/{} switches failed; failed switches: [{}]",
                        failed,
                        total,
                        failed_switch_ids.join(", ")
                    );
                    let outcome = rack_maintenance_error_outcome(id, cause).with_txn(txn);
                    return clear_maintenance_requested_on_error(id, state, outcome, ctx).await;
                }

                if completed < total {
                    db_rack::update_nvos_update_job(txn.as_mut(), id, Some(&job)).await?;
                    state.nvos_update_job = Some(job);
                    return Ok(StateHandlerOutcome::wait(format!(
                        "nvos update: {}/{} switches completed",
                        completed, total
                    ))
                    .with_txn(txn));
                }

                let next = if total > 0 {
                    next_state_after_successful_nvos(
                        scope,
                        state.config.ingestion_in_progress
                            && state.config.maintenance_requested.is_none(),
                    )
                } else {
                    next_state_after_nvos(scope)
                };
                tracing::info!(
                    rack_id = %id,
                    completed_switch_count = completed,
                    total_switch_count = total,
                    next_state = %next,
                    "Rack NVOS update complete, advancing"
                );
                db_rack::update_nvos_update_job(txn.as_mut(), id, Some(&job)).await?;
                state.nvos_update_job = Some(job);
                Ok(StateHandlerOutcome::transition(RackState::Maintenance {
                    maintenance_state: next,
                })
                .with_txn(txn))
            }
        },
        RackMaintenanceState::ConfigureNmxCluster {
            configure_nmx_cluster,
        } => match configure_nmx_cluster {
            ConfigureNmxClusterState::Start => {
                start_configure_nmx_cluster(id, state, ctx, rack_profile_id, scope).await
            }
            ConfigureNmxClusterState::WaitForSwitchCertificateJob { job_id } => {
                wait_for_switch_certificate_job(
                    id,
                    state,
                    ctx,
                    rack_profile_id,
                    scope,
                    job_id,
                    SwitchCertificateJobCompletion::SubmitScaleUpFabricManager,
                )
                .await
            }
            ConfigureNmxClusterState::WaitForScaleUpFabricManagerJob { job_id } => {
                wait_for_scale_up_fabric_manager_job(id, state, ctx, rack_profile_id, scope, job_id)
                    .await
            }
            ConfigureNmxClusterState::WaitForPrimarySwitchCertificateJob { job_id } => {
                wait_for_switch_certificate_job(
                    id,
                    state,
                    ctx,
                    rack_profile_id,
                    scope,
                    job_id,
                    SwitchCertificateJobCompletion::CompleteMaintenanceActivity,
                )
                .await
            }
            retired @ (ConfigureNmxClusterState::ConfigureCertificates {}
            | ConfigureNmxClusterState::DisableScaleUpFabricState
            | ConfigureNmxClusterState::ConfigureScaleUpFabricManager
            | ConfigureNmxClusterState::WaitForFabricStatus) => {
                transition_to_rack_error(
                    id,
                    state,
                    format!(
                        "rack is persisted in ConfigureNmxCluster({retired}), a sub-state this \
                         version does not run; maintenance cannot resume and the rack requires \
                         manual intervention"
                    ),
                    ctx,
                )
                .await
            }
        },
        RackMaintenanceState::PowerSequence {
            rack_power,
            restart_machine_ids,
        } => match rack_power {
            RackPowerState::PoweringOn => {
                tracing::info!(
                    rack_id = %id,
                    "Rack power sequence (on) - stubbed",
                );

                Ok(StateHandlerOutcome::transition(RackState::Maintenance {
                    maintenance_state: RackMaintenanceState::Completed,
                }))
            }
            RackPowerState::PoweringOff => {
                tracing::info!(
                    rack_id = %id,
                    "Rack power sequence (off) - stubbed",
                );
                Ok(StateHandlerOutcome::wait(
                    "power sequence (off) in progress".into(),
                ))
            }
            RackPowerState::PowerReset => match restart_machine_ids {
                Some(machine_ids) => {
                    wait_for_compute_host_restarts(state, machine_ids, scope, ctx).await
                }
                None => request_compute_host_restarts(state, ctx).await,
            },
        },
        RackMaintenanceState::Completed => {
            if state.config.ingestion_in_progress
                && state.config.maintenance_requested.is_none()
                && let Some(mut job) = state.firmware_upgrade_job.clone()
            {
                // Set before reconciliation: an accepted batch is persisted there,
                // and must retain its continuation if the controller stops before
                // committing the transition below.
                job.return_to_completed = true;
                let needs_firmware_wait =
                    reconcile_ingestion_firmware_machines(state, rack_profile_id, &mut job, ctx)
                        .await?;
                let pending = job
                    .status
                    .as_ref()
                    .is_some_and(|status| !status.is_terminal());
                if needs_firmware_wait || pending {
                    // Also persist the marker when late hosts are not ready and
                    // reconciliation has not submitted a batch yet.
                    let mut txn = ctx
                        .services
                        .db_pool
                        .txn_begin()
                        .await
                        .map_err(StateHandlerError::from_transaction)?;
                    db_rack::update_firmware_upgrade_job(txn.as_mut(), id, Some(&job)).await?;
                    state.firmware_upgrade_job = Some(job);
                    return Ok(StateHandlerOutcome::transition(RackState::Maintenance {
                        maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                            rack_firmware_upgrade: FirmwareUpgradeState::WaitForComplete,
                        },
                    })
                    .with_txn(txn));
                }
            }
            tracing::info!(
                rack_id = %id,
                "Maintenance completed, clearing rv.* labels and entering Validating(Pending)"
            );
            clear_rv_labels(state, ctx).await?;

            let mut outcome = StateHandlerOutcome::transition(RackState::Validating {
                validating_state: RackValidationState::Pending,
            });

            if state.config.maintenance_requested.is_some() || state.config.ingestion_in_progress {
                state.config.maintenance_requested = None;
                state.config.ingestion_in_progress = false;
                let mut txn = ctx
                    .services
                    .db_pool
                    .txn_begin()
                    .await
                    .map_err(StateHandlerError::from_transaction)?;
                db_rack::update(txn.as_mut(), id, &state.config).await?;
                outcome = outcome.with_txn(txn);
            }

            Ok(outcome)
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_instrument::testing::{MetricsCapture, capture_logs};
    use carbide_rack::firmware_update::{RackFirmwareInventory, RackSwitchFirmwareInventory};
    use carbide_secrets::test_support::credentials::TestCredentialManager;
    use carbide_test_support::{Check, check_values};
    use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSource, MachineType};
    use carbide_uuid::rack::RackId;
    use carbide_uuid::switch::{SwitchId, SwitchIdSource, SwitchType};
    use model::rack::{
        ConfigureNmxClusterState, FirmwareUpgradeDeviceInfo, FirmwareUpgradeState,
        MaintenanceActivity, MaintenanceScope, NvosUpdateState, RackMaintenanceState,
        RackPowerState,
    };
    use model::rack_type::{RackHardwareType, RackProfile};

    use super::{
        DeviceFirmwareOutcome, DeviceFirmwareProgress, compute_reset_start,
        delete_rack_maintenance_access_token, explicit_nvos_config_json, failed_nvos_switch_ids,
        filter_inventory_by_scope, first_maintenance_state, next_state_after_firmware,
        next_state_after_nvos, next_state_if_activity_not_requested, profile_hardware_type_or_any,
        summarize_firmware_outcomes, validate_complete_nmx_fabric_inventory,
    };

    fn test_machine_id(seed: u8) -> HostMachineId {
        let mut hash = [0u8; 32];
        hash[0] = seed;
        MachineId::new(MachineIdSource::Tpm, hash, MachineType::Host)
            .try_into()
            .unwrap()
    }

    fn test_switch_id(seed: u8) -> SwitchId {
        let mut hash = [0u8; 32];
        hash[0] = seed;
        SwitchId::new(SwitchIdSource::Tpm, hash, SwitchType::NvLink)
    }

    fn test_device_info(node_id: impl ToString) -> FirmwareUpgradeDeviceInfo {
        FirmwareUpgradeDeviceInfo {
            node_id: node_id.to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            bmc_ip: "192.0.2.10".to_string(),
            bmc_username: "admin".to_string(),
            bmc_password: "password".to_string(),
            os_mac: None,
            os_ip: None,
            os_username: None,
            os_password: None,
            os_hostname: None,
        }
    }

    fn sample_inventory() -> RackFirmwareInventory {
        let machine_a = test_machine_id(1);
        let machine_b = test_machine_id(2);
        let switch_a = test_switch_id(3);
        let switch_b = test_switch_id(4);

        RackFirmwareInventory {
            machine_ids: vec![machine_a, machine_b],
            machines: vec![test_device_info(machine_a), test_device_info(machine_b)],
            switch_ids: vec![switch_a, switch_b],
            switches: vec![test_device_info(switch_a), test_device_info(switch_b)],
        }
    }

    #[test]
    fn nmx_fabric_inventory_requires_endpoint_info_for_every_rack_switch() {
        let switch_a = test_switch_id(1);
        let switch_b = test_switch_id(2);

        check_values(
            [
                Check {
                    scenario: "empty rack",
                    input: RackSwitchFirmwareInventory {
                        switch_ids: Vec::new(),
                        switches: Vec::new(),
                    },
                    expect: Ok(()),
                },
                Check {
                    scenario: "complete endpoint inventory",
                    input: RackSwitchFirmwareInventory {
                        switch_ids: vec![switch_a, switch_b],
                        switches: vec![test_device_info(switch_a), test_device_info(switch_b)],
                    },
                    expect: Ok(()),
                },
                Check {
                    scenario: "one endpoint missing",
                    input: RackSwitchFirmwareInventory {
                        switch_ids: vec![switch_a, switch_b],
                        switches: vec![test_device_info(switch_a)],
                    },
                    expect: Err(format!("missing endpoint info for switches: {switch_b}")),
                },
                Check {
                    scenario: "all endpoints missing",
                    input: RackSwitchFirmwareInventory {
                        switch_ids: vec![switch_a, switch_b],
                        switches: Vec::new(),
                    },
                    expect: Err(format!(
                        "missing endpoint info for switches: {switch_a}, {switch_b}"
                    )),
                },
            ],
            |inventory| validate_complete_nmx_fabric_inventory(&inventory),
        );
    }

    #[derive(Debug, PartialEq)]
    struct AccessTokenCleanupObservation {
        counter_delta: f64,
        log_count: usize,
        level: Option<tracing::Level>,
        metadata_name: Option<String>,
        message: Option<String>,
        event_name: Option<String>,
        metric_name: Option<String>,
        rack_id: Option<String>,
        error: Option<String>,
    }

    #[test]
    fn rack_maintenance_access_token_cleanup_emits_only_on_failure() {
        const METRIC_NAME: &str = "carbide_rack_maintenance_access_token_cleanup_failures_total";

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("test runtime");
        let rack_id = RackId::from("rack-1");

        carbide_test_support::value_scenarios!(
            run = |delete_fails: bool| {
                let credential_manager = TestCredentialManager::default();
                credential_manager.set_delete_credentials_failure(delete_fails);
                let metrics = MetricsCapture::owned();
                let logs = capture_logs(|| {
                    runtime.block_on(delete_rack_maintenance_access_token(
                        &credential_manager,
                        &rack_id,
                        metrics.instrumentation(),
                    ));
                })
                .into_iter()
                .filter(|log| {
                    log.field("event_name")
                        == Some("rack_maintenance_access_token_cleanup_failed")
                })
                .collect::<Vec<_>>();
                let log = logs.first();

                AccessTokenCleanupObservation {
                    counter_delta: metrics.counter_delta(METRIC_NAME, &[]),
                    log_count: logs.len(),
                    level: log.map(|log| log.level),
                    metadata_name: log.map(|log| log.metadata_name.clone()),
                    message: log.map(|log| log.message.clone()),
                    event_name: log
                        .and_then(|log| log.field("event_name"))
                        .map(str::to_string),
                    metric_name: log
                        .and_then(|log| log.field("metric_name"))
                        .map(str::to_string),
                    rack_id: log
                        .and_then(|log| log.field("rack_id"))
                        .map(str::to_string),
                    error: log.and_then(|log| log.field("error")).map(str::to_string),
                }
            };
            "credential cleanup outcome" {
                false => AccessTokenCleanupObservation {
                    counter_delta: 0.0,
                    log_count: 0,
                    level: None,
                    metadata_name: None,
                    message: None,
                    event_name: None,
                    metric_name: None,
                    rack_id: None,
                    error: None,
                },
                true => AccessTokenCleanupObservation {
                    counter_delta: 1.0,
                    log_count: 1,
                    level: Some(tracing::Level::WARN),
                    metadata_name: Some(
                        "rack_maintenance_access_token_cleanup_failed".to_string(),
                    ),
                    message: Some(
                        "failed to delete rack maintenance access token".to_string(),
                    ),
                    event_name: Some(
                        "rack_maintenance_access_token_cleanup_failed".to_string(),
                    ),
                    metric_name: Some(METRIC_NAME.to_string()),
                    rack_id: Some("rack-1".to_string()),
                    error: Some(
                        "Secrets operation failed: test credential delete failure".to_string(),
                    ),
                },
            }
        );
    }

    #[test]
    fn profile_hardware_type_or_any_defaults_missing_values_to_any() {
        assert_eq!(profile_hardware_type_or_any(None), "any");
        assert_eq!(
            profile_hardware_type_or_any(Some(&RackProfile::default())),
            "any"
        );

        let profile = RackProfile {
            rack_hardware_type: Some(RackHardwareType::from("gb200")),
            ..Default::default()
        };

        assert_eq!(profile_hardware_type_or_any(Some(&profile)), "gb200");
    }

    #[test]
    fn filter_inventory_by_scope_full_rack_keeps_all_devices() {
        let inventory = sample_inventory();
        let filtered = filter_inventory_by_scope(inventory, &MaintenanceScope::default());

        assert_eq!(filtered.machine_ids.len(), 2);
        assert_eq!(filtered.machines.len(), 2);
        assert_eq!(filtered.switch_ids.len(), 2);
        assert_eq!(filtered.switches.len(), 2);
    }

    #[test]
    fn filter_inventory_by_scope_machines_only() {
        let machine_id = test_machine_id(1);
        let scope = MaintenanceScope {
            machine_ids: vec![machine_id],
            ..Default::default()
        };
        let filtered = filter_inventory_by_scope(sample_inventory(), &scope);

        assert_eq!(filtered.machine_ids, vec![machine_id]);
        assert_eq!(filtered.machines.len(), 1);
        assert_eq!(filtered.machines[0].node_id, machine_id.to_string());
        assert!(filtered.switch_ids.is_empty());
        assert!(filtered.switches.is_empty());
    }

    #[test]
    fn filter_inventory_by_scope_switches_only() {
        let switch_id = test_switch_id(3);
        let scope = MaintenanceScope {
            switch_ids: vec![switch_id],
            ..Default::default()
        };
        let filtered = filter_inventory_by_scope(sample_inventory(), &scope);

        assert!(filtered.machine_ids.is_empty());
        assert!(filtered.machines.is_empty());
        assert_eq!(filtered.switch_ids, vec![switch_id]);
        assert_eq!(filtered.switches.len(), 1);
        assert_eq!(filtered.switches[0].node_id, switch_id.to_string());
    }

    #[test]
    fn filter_inventory_by_scope_machines_and_switches() {
        let machine_id = test_machine_id(2);
        let switch_id = test_switch_id(4);
        let scope = MaintenanceScope {
            machine_ids: vec![machine_id],
            switch_ids: vec![switch_id],
            ..Default::default()
        };
        let filtered = filter_inventory_by_scope(sample_inventory(), &scope);

        assert_eq!(filtered.machine_ids, vec![machine_id]);
        assert_eq!(filtered.machines.len(), 1);
        assert_eq!(filtered.machines[0].node_id, machine_id.to_string());
        assert_eq!(filtered.switch_ids, vec![switch_id]);
        assert_eq!(filtered.switches.len(), 1);
        assert_eq!(filtered.switches[0].node_id, switch_id.to_string());
    }

    #[test]
    fn filter_inventory_by_scope_excludes_unknown_device_ids() {
        let machine_id = test_machine_id(1);
        let switch_id = test_switch_id(3);
        let scope = MaintenanceScope {
            machine_ids: vec![machine_id],
            switch_ids: vec![switch_id],
            ..Default::default()
        };
        let mut inventory = sample_inventory();
        inventory
            .machines
            .push(test_device_info("not-a-machine-id"));
        inventory.switches.push(test_device_info("not-a-switch-id"));

        let filtered = filter_inventory_by_scope(inventory, &scope);

        assert_eq!(filtered.machine_ids, vec![machine_id]);
        assert_eq!(filtered.machines.len(), 1);
        assert_eq!(filtered.machines[0].node_id, machine_id.to_string());
        assert_eq!(filtered.switch_ids, vec![switch_id]);
        assert_eq!(filtered.switches.len(), 1);
        assert_eq!(filtered.switches[0].node_id, switch_id.to_string());
    }

    #[test]
    fn nvos_failure_identities_preserve_legacy_mac_and_exclude_successful_peers() {
        let job = model::rack::NvosUpdateJob {
            switches: vec![
                model::rack::NvosUpdateSwitchStatus {
                    node_id: "switch-b".into(),
                    status: "failed".into(),
                    ..Default::default()
                },
                model::rack::NvosUpdateSwitchStatus {
                    mac: "00:11:22:33:44:55".into(),
                    status: "failed".into(),
                    ..Default::default()
                },
                model::rack::NvosUpdateSwitchStatus {
                    node_id: "switch-a".into(),
                    status: "completed".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            failed_nvos_switch_ids(&job),
            vec!["MAC 00:11:22:33:44:55", "switch-b"]
        );
    }

    #[test]
    fn test_summarize_firmware_outcomes_from_controller_states() {
        check_values(
            [
                Check {
                    scenario: "any waiting keeps rack waiting",
                    input: vec![
                        ("machine-a".into(), DeviceFirmwareOutcome::Completed),
                        ("switch-a".into(), DeviceFirmwareOutcome::Waiting),
                        ("shelf-a".into(), DeviceFirmwareOutcome::Failed),
                    ],
                    expect: DeviceFirmwareProgress::Waiting {
                        pending: 1,
                        total: 3,
                        completed: 1,
                        failed: 1,
                    },
                },
                Check {
                    scenario: "all completed advances",
                    input: vec![
                        ("machine-a".into(), DeviceFirmwareOutcome::Completed),
                        ("switch-a".into(), DeviceFirmwareOutcome::Completed),
                    ],
                    expect: DeviceFirmwareProgress::Completed {
                        completed: 2,
                        total: 2,
                    },
                },
                Check {
                    scenario: "terminal failures retain sorted identities without completed peers",
                    input: vec![
                        ("machine-a".into(), DeviceFirmwareOutcome::Completed),
                        ("switch-b".into(), DeviceFirmwareOutcome::Failed),
                        ("shelf-a".into(), DeviceFirmwareOutcome::Failed),
                    ],
                    expect: DeviceFirmwareProgress::Failed {
                        failed_device_ids: vec!["shelf-a".into(), "switch-b".into()],
                        total: 3,
                    },
                },
            ],
            |outcomes| summarize_firmware_outcomes(&outcomes),
        );
    }

    /// A firmware-upgrade activity with no version/components/force, the form
    /// used by the maintenance-state transition tables.
    fn firmware_upgrade() -> MaintenanceActivity {
        MaintenanceActivity::FirmwareUpgrade {
            firmware_version: None,
            components: vec![],
            force_update: false,
        }
    }

    fn nvos_update() -> MaintenanceActivity {
        MaintenanceActivity::NvosUpdate {
            config_json: r#"{"Id":"fw-nvos"}"#.into(),
        }
    }

    fn scope_of(activities: Vec<MaintenanceActivity>) -> MaintenanceScope {
        MaintenanceScope {
            activities,
            ..Default::default()
        }
    }

    fn firmware_start() -> RackMaintenanceState {
        RackMaintenanceState::FirmwareUpgrade {
            rack_firmware_upgrade: FirmwareUpgradeState::Start,
        }
    }

    fn configure_start() -> RackMaintenanceState {
        RackMaintenanceState::ConfigureNmxCluster {
            configure_nmx_cluster: ConfigureNmxClusterState::Start,
        }
    }

    fn nvos_start() -> RackMaintenanceState {
        RackMaintenanceState::NVOSUpdate {
            nvos_update: NvosUpdateState::Start,
        }
    }

    fn powering_on() -> RackMaintenanceState {
        RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PoweringOn,
            restart_machine_ids: None,
        }
    }

    fn restarting_compute_hosts() -> RackMaintenanceState {
        RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PowerReset,
            restart_machine_ids: Some(vec![]),
        }
    }

    // ── current-state scope enforcement ─────────────────────────────────

    #[test]
    fn test_next_state_if_activity_not_requested() {
        check_values(
            [
                Check {
                    scenario: "requested firmware continues",
                    input: (firmware_start(), scope_of(vec![firmware_upgrade()])),
                    expect: None,
                },
                Check {
                    scenario: "unrequested firmware skips to configure",
                    input: (
                        firmware_start(),
                        scope_of(vec![MaintenanceActivity::ConfigureNmxCluster]),
                    ),
                    expect: Some(configure_start()),
                },
                Check {
                    scenario: "requested nvos continues",
                    input: (nvos_start(), scope_of(vec![nvos_update()])),
                    expect: None,
                },
                Check {
                    scenario: "all activities continue nvos",
                    input: (nvos_start(), MaintenanceScope::default()),
                    expect: None,
                },
                Check {
                    scenario: "unrequested nvos skips to configure",
                    input: (
                        nvos_start(),
                        scope_of(vec![MaintenanceActivity::ConfigureNmxCluster]),
                    ),
                    expect: Some(configure_start()),
                },
                Check {
                    scenario: "requested configure continues",
                    input: (
                        configure_start(),
                        scope_of(vec![MaintenanceActivity::ConfigureNmxCluster]),
                    ),
                    expect: None,
                },
                Check {
                    scenario: "unrequested configure completes without repeating power",
                    input: (
                        configure_start(),
                        scope_of(vec![MaintenanceActivity::PowerSequence]),
                    ),
                    expect: Some(RackMaintenanceState::Completed),
                },
                Check {
                    scenario: "requested power continues",
                    input: (
                        powering_on(),
                        scope_of(vec![MaintenanceActivity::PowerSequence]),
                    ),
                    expect: None,
                },
                Check {
                    scenario: "compute restart always continues",
                    input: (
                        restarting_compute_hosts(),
                        scope_of(vec![firmware_upgrade()]),
                    ),
                    expect: None,
                },
                Check {
                    scenario: "persisted automatic reset decision survives scope filtering",
                    input: (compute_reset_start(), MaintenanceScope::default()),
                    expect: None,
                },
                Check {
                    scenario: "unrequested configuration skips after reboot barrier",
                    input: (
                        RackMaintenanceState::ConfigureNmxCluster {
                            configure_nmx_cluster: ConfigureNmxClusterState::Start,
                        },
                        scope_of(vec![firmware_upgrade()]),
                    ),
                    expect: Some(RackMaintenanceState::Completed),
                },
                Check {
                    scenario: "unrequested power skips to completed",
                    input: (powering_on(), scope_of(vec![firmware_upgrade()])),
                    expect: Some(RackMaintenanceState::Completed),
                },
                Check {
                    scenario: "completed always continues",
                    input: (
                        RackMaintenanceState::Completed,
                        scope_of(vec![firmware_upgrade()]),
                    ),
                    expect: None,
                },
            ],
            |(maintenance_state, scope)| {
                next_state_if_activity_not_requested(&maintenance_state, &scope)
            },
        );
    }

    // ── first_maintenance_state ─────────────────────────────────────────

    #[test]
    fn test_first_maintenance_state() {
        check_values(
            [
                Check {
                    scenario: "all activities -> firmware first",
                    input: MaintenanceScope::default(),
                    expect: firmware_start(),
                },
                Check {
                    scenario: "only firmware -> firmware",
                    input: scope_of(vec![firmware_upgrade()]),
                    expect: firmware_start(),
                },
                Check {
                    scenario: "only configure -> configure",
                    input: scope_of(vec![MaintenanceActivity::ConfigureNmxCluster]),
                    expect: configure_start(),
                },
                Check {
                    scenario: "only nvos -> nvos",
                    input: scope_of(vec![nvos_update()]),
                    expect: nvos_start(),
                },
                Check {
                    scenario: "only power sequence -> power",
                    input: scope_of(vec![MaintenanceActivity::PowerSequence]),
                    expect: compute_reset_start(),
                },
                Check {
                    scenario: "configure and power -> reset first",
                    input: scope_of(vec![
                        MaintenanceActivity::ConfigureNmxCluster,
                        MaintenanceActivity::PowerSequence,
                    ]),
                    expect: compute_reset_start(),
                },
            ],
            |scope| first_maintenance_state(&scope),
        );
    }

    // ── next_state_after_firmware ───────────────────────────────────────

    #[test]
    fn test_next_state_after_firmware() {
        check_values(
            [
                Check {
                    scenario: "all activities -> nvos",
                    input: MaintenanceScope::default(),
                    expect: nvos_start(),
                },
                Check {
                    scenario: "firmware and power, no configure -> power",
                    input: scope_of(vec![firmware_upgrade(), MaintenanceActivity::PowerSequence]),
                    expect: compute_reset_start(),
                },
                Check {
                    scenario: "only firmware -> completed",
                    input: scope_of(vec![firmware_upgrade()]),
                    expect: RackMaintenanceState::Completed,
                },
                Check {
                    scenario: "explicit nvos preserves requested firmware -> nvos",
                    input: scope_of(vec![firmware_upgrade(), nvos_update()]),
                    expect: nvos_start(),
                },
            ],
            |scope| next_state_after_firmware(&scope),
        );
    }

    #[test]
    fn explicit_nvos_config_json_preserves_explicit_payload_identity() {
        check_values(
            [
                Check {
                    scenario: "explicit JSON",
                    input: scope_of(vec![nvos_update()]),
                    expect: Some(r#"{"Id":"fw-nvos"}"#.to_string()),
                },
                Check {
                    scenario: "explicit whitespace",
                    input: scope_of(vec![MaintenanceActivity::NvosUpdate {
                        config_json: "  ".to_string(),
                    }]),
                    expect: Some("  ".to_string()),
                },
                Check {
                    scenario: "implicit NVOS selection",
                    input: MaintenanceScope::default(),
                    expect: None,
                },
            ],
            |scope| explicit_nvos_config_json(&scope),
        );
    }

    // ── next_state_after_nvos ──────────────────────────────────────────

    #[test]
    fn test_next_state_after_nvos() {
        check_values(
            [
                Check {
                    scenario: "all activities -> configure",
                    input: MaintenanceScope::default(),
                    expect: configure_start(),
                },
                Check {
                    scenario: "nvos and power, no configure -> power",
                    input: scope_of(vec![nvos_update(), MaintenanceActivity::PowerSequence]),
                    expect: compute_reset_start(),
                },
            ],
            |scope| next_state_after_nvos(&scope),
        );
    }
}
