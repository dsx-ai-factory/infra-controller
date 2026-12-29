// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Check the allocation's frozen firmware requirement before switching networks.

use carbide_uuid::instance::InstanceId;
use db::TransactionVending as _;
use db::nic_firmware::initial::{Check, assess_allocation};
use model::instance::snapshot::InstanceSnapshot;
use model::machine::nic_firmware::NicFirmwarePurpose;
use model::machine::nic_firmware::initial::NicFirmwarePreparation;
use model::machine::{
    FactoryResetBmcState, HostMachine, HostPlatformConfigurationState, InstanceState,
    ManagedHostState, ManagedHostStateSnapshot,
};
use sqlx::PgPool;
use state_controller::CheckApplied;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::context::MachineStateHandlerContextObjects;

/// Resume the site's ordinary assignment sequence once firmware preparation is complete.
///
/// # Arguments
/// * `ewethers_enabled` - Whether assignment configures the site's DPA interfaces.
pub(in crate::handler) fn continuation(ewethers_enabled: bool) -> ManagedHostState {
    ManagedHostState::Assigned {
        instance_state: if ewethers_enabled {
            InstanceState::DpaProvisioning
        } else {
            InstanceState::WaitingForDpaToBeReady
        },
    }
}

/// Commit fresh-inventory requirements with the terminal verification write. A
/// previous pass may have sent the reset and lost its state-version race, so a
/// retryable record that later verifies or loses BMC access needs the same cutoff.
pub(in crate::handler) async fn after_restart_verification(
    snapshot: &ManagedHostStateSnapshot,
    pool: &PgPool,
    retry_possible: bool,
) -> Result<Option<StateHandlerOutcome<ManagedHostState>>, StateHandlerError> {
    let ManagedHostState::Assigned {
        instance_state:
            InstanceState::CheckingNicFirmware {
                instance_id,
                preparation,
            },
    } = &snapshot.managed_state
    else {
        return Ok(None);
    };
    if !retry_possible {
        return Ok(None);
    }
    let host = &snapshot.host_snapshot;
    let mut txn = pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    db::machine::lock_controller_state(&mut txn, &host.id, host.state.version)
        .await?
        .check_applied()?;
    // Queued verification updates lock DPU rows before the controller mirrors
    // the transition. Take each affected DPU's history lock before its row.
    for dpu in &snapshot.dpu_snapshots {
        if dpu
            .status
            .last_reboot_requested
            .is_some_and(|request| request.restart_verified == Some(false))
            && (!db::machine::try_lock_machine_state_history(&mut txn, &dpu.id.into()).await?
                || !db::machine::try_lock_by_id_for_update(&mut txn, &dpu.id.into()).await?)
        {
            return Err(StateHandlerError::IterationInvalidated {
                source_ref: std::panic::Location::caller(),
            });
        }
    }
    let cutoff = db::machine::database_now(txn.as_mut()).await?;
    Ok(Some(
        StateHandlerOutcome::transition(ManagedHostState::Assigned {
            instance_state: InstanceState::CheckingNicFirmware {
                instance_id: *instance_id,
                preparation: NicFirmwarePreparation {
                    retry_inventory_after: preparation.retry_inventory_after.max(Some(cutoff)),
                    ..NicFirmwarePreparation::awaiting_inventory(preparation.requested_at)
                },
            },
        })
        .with_txn(txn),
    ))
}

/// Start normal teardown for a released owner before provisioning or after an
/// operation's hardware changes and lockdown restoration have settled.
///
/// # Arguments
/// * `host` - Host whose observed state revision must still be current.
/// * `instance_id` - Owner saved on the preparation or operation.
/// * `txn` - Transaction retained by the controller through the release transition.
pub(in crate::handler) async fn release(
    host: &HostMachine,
    instance_id: InstanceId,
    mut txn: db::Transaction<'static>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    db::machine::prepare_nic_firmware_owner_release(
        &mut txn,
        &host.id,
        host.state.version,
        &instance_id,
    )
    .await?
    .check_applied()?;
    // Ordinary deletion owns the BMC reset, platform setup, Scout boot and
    // return to Admin networking. Enter it before another provisioning reboot.
    Ok(StateHandlerOutcome::transition(ManagedHostState::Assigned {
        instance_state: InstanceState::HostPlatformConfiguration {
            platform_config_state: HostPlatformConfigurationState::FactoryResetBmc {
                reset_state: FactoryResetBmcState::CheckPreconditions,
            },
        },
    })
    .with_txn(txn))
}

/// Evaluate one stored preparation with the owner and hardware dependencies held through
/// the state transition. Only the update manager reserves work that requires a flash.
///
/// # Arguments
/// * `host`, `owner` - Host and attached instance from the current controller snapshot.
/// * `instance_id`, `preparation` - Owner and read-only evidence saved in the host state.
/// * `ctx` - Controller services supplying the database and execution policy.
pub(in crate::handler) async fn check(
    host: &HostMachine,
    owner: &InstanceSnapshot,
    instance_id: InstanceId,
    preparation: &NicFirmwarePreparation,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    if owner.id != instance_id {
        return Err(StateHandlerError::ManualInterventionRequired(format!(
            "tenant NIC firmware preparation belongs to instance {instance_id}, but the host is assigned to {}",
            owner.id
        )));
    }
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    if owner.deleted.is_some() {
        return release(host, instance_id, txn).await;
    }
    db::machine::prepare_nic_firmware_completion(
        &mut txn,
        &host.id,
        host.state.version,
        &NicFirmwarePurpose::Allocation {
            instance_id,
            current_cards: None,
        },
    )
    .await?
    .check_applied()?;
    if !db::sku::try_lock_for_machine_snapshot(&mut txn).await? {
        return super::initial::wait_for_sku_replacement(txn).await;
    }
    // The frozen allocation input cannot change while this owner remains attached
    // and live. Inventory, power and delivery evidence can change at the same host revision.
    let host = db::machine::find_one(&mut *txn, &host.id, Default::default())
        .await?
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: host.id.to_string(),
            missing: "host during tenant NIC firmware preparation",
        })?;
    let site = &ctx.services.site_config;
    let firmware = &site.firmware_global;
    let mut pending = preparation.clone();
    let decision = assess_allocation(
        &mut txn,
        &host,
        &mut pending,
        owner,
        firmware.nic_firmware_delivery_mode,
        site.machine_state_controller.scout_reporting_timeout,
        |cards, changes| {
            firmware.initial_nic_firmware_options(
                &host,
                cards.iter().map(|card| &card.resolution.entry.firmware),
                changes,
                &site.legacy_supernic_firmware_pairs,
            )
        },
    )
    .await?;
    let outcome = match decision {
        Check::Current(_) => StateHandlerOutcome::transition(continuation(site.ewethers_enabled)),
        Check::Waiting | Check::PolicyBlocked | Check::Update { .. } => {
            if pending != *preparation {
                StateHandlerOutcome::transition(ManagedHostState::Assigned {
                    instance_state: InstanceState::CheckingNicFirmware {
                        instance_id,
                        preparation: pending,
                    },
                })
            } else {
                StateHandlerOutcome::wait(pending.diagnostic.unwrap_or_else(|| {
                    if firmware.nic_firmware_updates_enabled {
                        "waiting for tenant NIC firmware admission".into()
                    } else {
                        "tenant NIC firmware updates are disabled".into()
                    }
                }))
            }
        }
    };
    Ok(outcome.with_txn(txn))
}
