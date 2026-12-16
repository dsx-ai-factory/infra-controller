/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Ending Domain maintenance: operator termination, and cleanup of the
//! request, termination latch and stored access tokens once maintenance stops.

use std::collections::BTreeSet;

use carbide_rack::firmware_object::rack_maintenance_access_token_key;
use carbide_uuid::rack::RackId;
use db::nvlink_domain::members::{self, NvLinkDomainTray};
use db::{
    TransactionVending as _, host_machine_update as db_host_machine_update, machine as db_machine,
    power_shelf as db_power_shelf, switch as db_switch,
};
use model::nvlink_domain::{
    NvLinkDomainSnapshot, NvLinkDomainState, nvlink_domain_maintenance_initiator,
};
use model::rack::{
    FirmwareProgressState, FirmwareUpgradeState, MaintenanceActivity, NvosUpdateState,
    RackMaintenanceState, RackPowerState,
};
use sqlx::PgConnection;
use state_controller::CheckApplied;
use state_controller::state_handler::{StateHandlerError, StateHandlerOutcome};

use crate::NvLinkDomainStateHandlerServices;
use crate::firmware::{Outcome, error, rack_power_shelf_ids};

/// Terminates the current maintenance at the operator's request.
///
/// Device requests that have not left Ready are withdrawn here. Devices that
/// already started keep their request and unwind once they observe the
/// Domain's Error.
pub(crate) async fn terminate(
    txn: &mut PgConnection,
    state: &mut NvLinkDomainSnapshot,
    maintenance_state: &RackMaintenanceState,
) -> Outcome {
    let scope = state
        .config
        .maintenance_requested
        .clone()
        .unwrap_or_default();
    let initiator = nvlink_domain_maintenance_initiator(&state.domain.id);
    let mut machine_ids = Vec::new();
    let mut switch_ids = Vec::new();
    let mut racks = BTreeSet::new();
    for member in members::resolve_domain_members(&mut *txn, &state.domain).await? {
        racks.insert(member.rack_id);
        match member.tray {
            Some(NvLinkDomainTray::Compute { machine_id, .. })
                if scope.is_full_rack() || scope.machine_ids.contains(&machine_id) =>
            {
                machine_ids.push(machine_id)
            }
            Some(NvLinkDomainTray::Switch { switch_id, .. })
                if scope.is_full_rack() || scope.switch_ids.contains(&switch_id) =>
            {
                switch_ids.push(switch_id)
            }
            _ => {}
        }
    }
    let mut power_shelf_ids = Vec::new();
    for rack_id in &racks {
        power_shelf_ids.extend(rack_power_shelf_ids(txn, rack_id, &scope).await?);
    }

    for machine_id in &machine_ids {
        db_host_machine_update::clear_ready_host_reprovisioning_request(
            txn, machine_id, &initiator,
        )
        .await?;
    }
    for switch_id in &switch_ids {
        db_switch::clear_ready_switch_reprovisioning_requested(txn, *switch_id, &initiator).await?;
    }
    for power_shelf_id in &power_shelf_ids {
        db_power_shelf::clear_ready_power_shelf_reprovisioning_requested(
            txn,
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
            for machine_id in &machine_ids {
                db_machine::update_rack_fw_details(txn, machine_id, None).await?;
            }
            for switch_id in &switch_ids {
                db_switch::update_firmware_upgrade_status(txn, *switch_id, None).await?;
            }
            for power_shelf_id in &power_shelf_ids {
                db_power_shelf::update_firmware_upgrade_status(txn, *power_shelf_id, None).await?;
            }
            if matches!(rack_firmware_upgrade, FirmwareUpgradeState::WaitForComplete) {
                // Racks that already finished keep their result.
                for job in state
                    .firmware_upgrade_jobs
                    .values_mut()
                    .filter(|job| !job.status.as_ref().is_some_and(|s| s.is_terminal()))
                {
                    job.status = Some(FirmwareProgressState::Failed);
                    job.completed_at.get_or_insert(now);
                }
                db::nvlink_domain::lifecycle::update_firmware_upgrade_jobs(
                    txn,
                    &state.domain.id,
                    &state.firmware_upgrade_jobs,
                )
                .await?;
            }
        }
        RackMaintenanceState::NVOSUpdate { nvos_update } => {
            for switch_id in &switch_ids {
                db_switch::update_nvos_update_status(txn, *switch_id, None).await?;
            }
            if matches!(nvos_update, NvosUpdateState::WaitForComplete) {
                for job in state
                    .nvos_update_jobs
                    .values_mut()
                    .filter(|job| !matches!(job.status.as_deref(), Some("completed" | "failed")))
                {
                    job.status = Some("failed".into());
                    job.completed_at.get_or_insert(now);
                }
                db::nvlink_domain::lifecycle::update_nvos_update_jobs(
                    txn,
                    &state.domain.id,
                    &state.nvos_update_jobs,
                )
                .await?;
            }
        }
        RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PowerReset,
            restart_machine_ids: Some(restart_machine_ids),
        } => {
            // Restarts cover the saved batch, not the possibly narrower scope.
            for machine_id in restart_machine_ids {
                db_machine::clear_unclaimed_machine_restart_request(txn, machine_id, &initiator)
                    .await?;
            }
        }
        RackMaintenanceState::ConfigureNmxCluster { .. }
        | RackMaintenanceState::PowerSequence { .. }
        | RackMaintenanceState::Completed => {}
    }
    Ok(error(format!(
        "domain maintenance terminated by operator while in {maintenance_state}"
    )))
}

/// Whether the request named its own SOT JSON, so the request API stored an
/// access token for each member rack.
fn uses_stored_tokens(state: &NvLinkDomainSnapshot) -> bool {
    state
        .config
        .maintenance_requested
        .iter()
        .flat_map(|scope| &scope.activities)
        .any(|activity| match activity {
            MaintenanceActivity::FirmwareUpgrade {
                firmware_version, ..
            } => firmware_version
                .as_deref()
                .is_some_and(|json| !json.trim().is_empty()),
            MaintenanceActivity::NvosUpdate { config_json } => !config_json.trim().is_empty(),
            _ => false,
        })
}

async fn member_rack_ids(
    state: &NvLinkDomainSnapshot,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<BTreeSet<RackId>, StateHandlerError> {
    let mut conn = services
        .db_pool
        .acquire()
        .await
        .map_err(|e| crate::firmware::generic(format!("failed to acquire connection: {e}")))?;
    Ok(members::resolve_domain_members(&mut *conn, &state.domain)
        .await?
        .into_iter()
        .map(|member| member.rack_id)
        .collect())
}

/// Ends the request once maintenance stops or fails: deletes the stored access
/// tokens and clears the request and termination latch in the outcome's
/// transaction, so a later request starts maintenance again.
pub(crate) async fn finish_request(
    state: &mut NvLinkDomainSnapshot,
    controller_state: &NvLinkDomainState,
    mut outcome: StateHandlerOutcome<NvLinkDomainState>,
    services: &NvLinkDomainStateHandlerServices,
) -> Outcome {
    let StateHandlerOutcome::Transition { next_state, .. } = &outcome else {
        return Ok(outcome);
    };
    let failed = matches!(next_state, NvLinkDomainState::Error { .. });
    let leaving = matches!(controller_state, NvLinkDomainState::Maintenance { .. })
        && !matches!(next_state, NvLinkDomainState::Maintenance { .. });
    if leaving && uses_stored_tokens(state) {
        for rack_id in member_rack_ids(state, services).await? {
            if let Err(e) = services
                .credential_manager
                .delete_credentials(&rack_maintenance_access_token_key(&rack_id))
                .await
            {
                tracing::warn!(
                    domain_id = %state.domain.id,
                    %rack_id,
                    error = %e,
                    "Failed to delete rack maintenance access token"
                );
            }
        }
    }
    if !(failed || leaving)
        || (state.config.maintenance_requested.is_none()
            && !state.config.maintenance_termination_requested)
    {
        return Ok(outcome);
    }
    let txn = match outcome.take_transaction() {
        Some(txn) => txn,
        None => {
            let mut txn = services.db_pool.txn_begin().await?;
            db::nvlink_domain::lifecycle::lock_snapshot(&mut txn, state)
                .await?
                .check_applied()?;
            txn
        }
    };
    let mut txn = txn;
    state.config.maintenance_requested = None;
    state.config.maintenance_termination_requested = false;
    state.config.maintenance_credentials_pending = false;
    db::nvlink_domain::lifecycle::update_config(&mut txn, &state.domain.id, &state.config).await?;
    Ok(outcome.with_txn(txn))
}
