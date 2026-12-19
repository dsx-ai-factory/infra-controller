/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use carbide_uuid::machine::HostMachineId;
use db::db_read::DbReader;
use db::nvlink_domain::members::{self, NvLinkDomainTray};
use model::machine::MachineMaintenanceOperation;
use model::nvlink_domain::{
    NvLinkDomainMemberSource, NvLinkDomainMemberType, NvLinkDomainSnapshot, NvLinkDomainState,
    nvlink_domain_maintenance_initiator,
};
use model::power_manager::PowerState;
use model::rack::{
    ConfigureNmxClusterState, MaintenanceActivity, MaintenanceScope, NvosUpdateState,
    RackMaintenanceState, RackPowerState,
};
use sqlx::PgConnection;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::NvLinkDomainStateHandlerContext;

/// Starts operator-requested maintenance from Ready or Error. Activities the
/// scope does not select are skipped by each step.
pub(crate) fn start_requested_maintenance(
    state: &NvLinkDomainSnapshot,
) -> Option<StateHandlerOutcome<NvLinkDomainState>> {
    let scope = state.config.maintenance_requested.as_ref()?;
    if state.config.maintenance_credentials_pending {
        return Some(StateHandlerOutcome::wait(
            "waiting for maintenance access tokens to be stored".into(),
        ));
    }
    tracing::info!(
        domain_id = %state.domain.id,
        machine_count = scope.machine_ids.len(),
        switch_count = scope.switch_ids.len(),
        power_shelf_count = scope.power_shelf_ids.len(),
        activity_count = scope.activities.len(),
        "Domain maintenance requested, entering Maintenance"
    );
    Some(StateHandlerOutcome::transition(
        NvLinkDomainState::Maintenance {
            maintenance_state: RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade: model::rack::FirmwareUpgradeState::Start,
            },
        },
    ))
}

pub(crate) async fn handle_maintenance(
    txn: &mut PgConnection,
    state: &mut NvLinkDomainSnapshot,
    maintenance_state: &RackMaintenanceState,
    ctx: &mut StateHandlerContext<'_, NvLinkDomainStateHandlerContext>,
) -> Result<StateHandlerOutcome<NvLinkDomainState>, StateHandlerError> {
    match maintenance_state {
        RackMaintenanceState::PowerSequence {
            rack_power,
            restart_machine_ids,
        } => match rack_power {
            // Preserve the rack controller's placeholders for power on/off.
            RackPowerState::PoweringOn => {
                tracing::info!(
                    domain_id = %state.domain.id,
                    "Domain power sequence (on) - stubbed",
                );
                Ok(StateHandlerOutcome::transition(
                    NvLinkDomainState::Maintenance {
                        maintenance_state: RackMaintenanceState::Completed,
                    },
                ))
            }
            RackPowerState::PoweringOff => {
                tracing::info!(
                    domain_id = %state.domain.id,
                    "Domain power sequence (off) - stubbed",
                );
                Ok(StateHandlerOutcome::wait(
                    "power sequence (off) in progress".into(),
                ))
            }
            RackPowerState::PowerReset => match restart_machine_ids {
                None => request_compute_host_restarts(txn, state, ctx.services.member_source).await,
                Some(machine_ids) => wait_for_compute_host_restarts(txn, state, machine_ids).await,
            },
        },
        RackMaintenanceState::Completed => {
            // The handler clears the request when maintenance is left.
            tracing::info!(
                domain_id = %state.domain.id,
                "Domain maintenance completed, entering Ready"
            );
            Ok(StateHandlerOutcome::transition(NvLinkDomainState::Ready))
        }
        _ => Ok(StateHandlerOutcome::wait(
            "waiting for domain maintenance".into(),
        )),
    }
}

async fn request_compute_host_restarts(
    txn: &mut PgConnection,
    state: &NvLinkDomainSnapshot,
    member_source: NvLinkDomainMemberSource,
) -> Result<StateHandlerOutcome<NvLinkDomainState>, StateHandlerError> {
    let mut domain = state.domain.clone();
    domain
        .members
        .retain(|member| member.component_type == NvLinkDomainMemberType::Compute);
    let members = members::resolve_domain_members(txn, &domain, member_source).await?;
    if members.iter().any(|member| member.tray.is_none()) {
        return Ok(StateHandlerOutcome::wait(
            "waiting for declared domain compute members before restarting hosts".into(),
        ));
    }
    let mut machine_ids = members
        .into_iter()
        .filter_map(|member| match member.tray {
            Some(NvLinkDomainTray::Compute { machine_id, .. }) => Some(machine_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    // Match allocation's lock order when claiming multiple hosts.
    machine_ids.sort_unstable();

    if let Some(options) = db::power_options::get_by_ids(&machine_ids, &mut *txn)
        .await?
        .into_iter()
        .find(|options| options.desired_power_state == PowerState::Off)
    {
        return Ok(StateHandlerOutcome::transition(NvLinkDomainState::Error {
            cause: format!(
                "domain power sequence cannot target machine {} whose desired power state is Off",
                options.host_id
            ),
        }));
    }

    // A failed claim must roll back earlier claims while the outer transaction
    // still persists the wait outcome. Successful claims commit with the saved batch.
    let mut claims = db::Transaction::begin_inner(txn).await?;
    let initiator = nvlink_domain_maintenance_initiator(&domain.id);
    for machine_id in &machine_ids {
        if !db::machine::try_set_machine_maintenance_requested(
            claims.as_mut(),
            *machine_id,
            &initiator,
            MachineMaintenanceOperation::Reboot,
        )
        .await?
        {
            claims.rollback().await?;
            return Ok(StateHandlerOutcome::wait(format!(
                "machine {machine_id} is not eligible for the domain restart request"
            )));
        }
    }
    claims.commit().await?;

    Ok(StateHandlerOutcome::transition(
        NvLinkDomainState::Maintenance {
            maintenance_state: RackMaintenanceState::PowerSequence {
                rack_power: RackPowerState::PowerReset,
                restart_machine_ids: Some(machine_ids),
            },
        },
    ))
}

async fn wait_for_compute_host_restarts(
    db: impl DbReader<'_>,
    state: &NvLinkDomainSnapshot,
    machine_ids: &[HostMachineId],
) -> Result<StateHandlerOutcome<NvLinkDomainState>, StateHandlerError> {
    // Resume the persisted batch, including an empty batch. Replacement trays
    // must not be silently added to a reset that has already been submitted.
    let machines =
        db::machine::find(db, db::ObjectFilter::List(machine_ids), Default::default()).await?;
    if machines.len() != machine_ids.len() {
        return Ok(StateHandlerOutcome::wait(
            "waiting for saved domain restart targets to be present".into(),
        ));
    }

    let initiator = nvlink_domain_maintenance_initiator(&state.domain.id);
    for machine in &machines {
        if let Some(request) = &machine.machine_maintenance_requested
            && (request.initiator != initiator
                || !matches!(
                    request.operation,
                    MachineMaintenanceOperation::Reboot | MachineMaintenanceOperation::Reset { .. }
                ))
        {
            return Ok(StateHandlerOutcome::transition(NvLinkDomainState::Error {
                cause: format!(
                    "compute host {} domain restart request was replaced by another maintenance request",
                    machine.id
                ),
            }));
        }
    }

    if let Some(machine) = machines.iter().find(|machine| {
        machine.machine_maintenance_requested.is_some()
            // Clearing the request confirms the power call, not the reboot.
            || machine.status.last_reboot_time.is_none_or(|reported_at| {
                reported_at <= state.controller_state.version.timestamp()
            })
    }) {
        return Ok(StateHandlerOutcome::wait(format!(
            "waiting for compute host {} restart to complete",
            machine.id
        )));
    }

    let next = next_state_after_power(&domain_scope(state));
    Ok(StateHandlerOutcome::transition(
        NvLinkDomainState::Maintenance {
            maintenance_state: next,
        },
    ))
}

/// The requested maintenance scope; bringup without a request selects every
/// non-power activity.
pub(crate) fn domain_scope(state: &NvLinkDomainSnapshot) -> MaintenanceScope {
    state
        .config
        .maintenance_requested
        .clone()
        .unwrap_or_default()
}

/// Next selected activity after firmware upgrade.
pub(crate) fn next_state_after_firmware(scope: &MaintenanceScope) -> RackMaintenanceState {
    if scope.should_run(&MaintenanceActivity::NvosUpdate {
        config_json: String::new(),
    }) {
        RackMaintenanceState::NVOSUpdate {
            nvos_update: NvosUpdateState::Start,
        }
    } else {
        next_state_after_nvos(scope)
    }
}

/// Next selected activity after NVOS update.
pub(crate) fn next_state_after_nvos(scope: &MaintenanceScope) -> RackMaintenanceState {
    if scope.should_run(&MaintenanceActivity::PowerSequence) {
        RackMaintenanceState::PowerSequence {
            rack_power: RackPowerState::PowerReset,
            restart_machine_ids: None,
        }
    } else {
        next_state_after_power(scope)
    }
}

/// Next selected activity after the compute power reset.
pub(crate) fn next_state_after_power(scope: &MaintenanceScope) -> RackMaintenanceState {
    if scope.should_run(&MaintenanceActivity::ConfigureNmxCluster) {
        RackMaintenanceState::ConfigureNmxCluster {
            configure_nmx_cluster: ConfigureNmxClusterState::Start,
        }
    } else {
        RackMaintenanceState::Completed
    }
}
