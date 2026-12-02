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
use ::rpc::forge::ForgeAgentControlResponse;
use ::rpc::model::machine::get_action_for_dpu_state;
use ::rpc::{forge as rpc, forge_agent_control_response as fac, scout_firmware_upgrade as sfu};
use carbide_machine_controller::handler::FIRMWARE_UPGRADE_SCOUT_DELIVERY_TIMEOUT;
use carbide_uuid::machine::{DpuMachineId, HostOrDpuId, MachineId, MachineIdSubtype};
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::{
    BomValidating, CleanupContext, CleanupState, DecommissioningState, DeconfiguringHostState,
    FailureCause, FailureDetails, FailureSource, HostMachine, HostReprovisionState, InstanceState,
    MachineState, MachineValidatingState, MachineValidationContext, ManagedHostState,
    MeasuringState, StateMachineArea, ValidationState,
};
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::metrics::ApiMetricsEmitter;
use crate::api::{Api, log_machine_id, log_request_data};
use crate::compat::BuildAndFillLegacyFields;
use crate::handlers::utils::{StateHandlerWakeupFailed, WakeupTrigger, convert_and_log_machine_id};

// Records Scout cleanup success/failure and wakes the host state controller.
// The state controller decides whether cleanup returns to discovery or deprovision flow.
pub(crate) async fn cleanup_machine_completed(
    api: &Api,
    request: Request<rpc::MachineCleanupInfo>,
) -> Result<Response<rpc::MachineCleanupResult>, Status> {
    log_request_data(&request);

    let cleanup_info = request.into_inner();
    tracing::info!(?cleanup_info, "cleanup_machine_completed");

    let machine_id: MachineId = convert_and_log_machine_id(cleanup_info.machine_id.as_ref())?;

    // Load machine from DB
    let (machine, mut txn) = api
        .load_machine(&machine_id, MachineSearchConfig::default())
        .await?;

    let cleanup_error = [
        ("NVMe", cleanup_info.nvme.as_ref()),
        ("HDD/SAS", cleanup_info.hdd.as_ref()),
    ]
    .into_iter()
    .find_map(|(label, result)| {
        result.and_then(|result| {
            (rpc::machine_cleanup_info::CleanupResult::Error as i32 == result.result)
                .then(|| format!("{label} cleanup failed: {}", result.message))
        })
    });

    // Check if cleanup failed
    if let Some(err) = cleanup_error {
        // Storage cleanup failed. Move machine to failed state.
        tracing::warn!(
            machine_id = %machine_id,
            error = %err,
            "Storage cleanup failed"
        );
        let failure_source = match machine.current_state() {
            ManagedHostState::WaitingForCleanup {
                cleanup_context: CleanupContext::InitialDiscovery,
                ..
            } => FailureSource::StateMachineArea(StateMachineArea::HostInit),
            // Preserve the original HostInit context across cleanup retries so recovery returns to
            // HostInit/WaitingForDiscovery instead of the deprovision cleanup flow.
            ManagedHostState::Failed {
                details:
                    FailureDetails {
                        cause: FailureCause::NVMECleanFailed { .. },
                        source: FailureSource::StateMachineArea(StateMachineArea::HostInit),
                        ..
                    },
                ..
            } => FailureSource::StateMachineArea(StateMachineArea::HostInit),
            _ => FailureSource::Scout,
        };
        db::machine::update_failure_details(
            &machine,
            &mut txn,
            FailureDetails {
                cause: FailureCause::NVMECleanFailed { err },
                failed_at: chrono::Utc::now(),
                source: failure_source,
            },
        )
        .await?;
    } else {
        // Cleanup succeeded or was skipped (field not present means scout skipped it)
        if cleanup_info.nvme.is_none() {
            tracing::info!(
                machine_id = %machine_id,
                "NVMe cleanup skipped by scout (likely due to safety check)"
            );
        }
        if cleanup_info.hdd.is_none() {
            tracing::info!(
                machine_id = %machine_id,
                "HDD/SAS cleanup skipped by scout (likely due to safety check)"
            );
        }
        // Update cleanup time on success
        db::machine::update_cleanup_time(&machine, &mut txn).await?;
    }

    txn.commit().await?;

    // State handler should mark Machine as Adopted and reboot host for bios/bmc lockdown.
    // Wake it up
    if let MachineIdSubtype::StableHost(host_machine_id) = machine_id.machine_id_subtype()
        && let Err(err) = api
            .machine_state_handler_enqueuer
            .enqueue_object(&host_machine_id.into())
            .await
    {
        api.instrumentation.emit(StateHandlerWakeupFailed {
            trigger: WakeupTrigger::CleanupCompleted,
            machine_id,
            err: err.to_string(),
        });
    }

    Ok(Response::new(rpc::MachineCleanupResult {}))
}

// Invoked by forge-scout whenever a certain Machine can not be properly acted on
pub(crate) fn report_forge_scout_error(
    _api: &Api,
    request: Request<rpc::ForgeScoutErrorReport>,
) -> Result<Response<rpc::ForgeScoutErrorReportResult>, Status> {
    log_request_data(&request);

    // The machine ID is optional here, deliberately, and must stay that way.
    // This RPC exists to report failures that happen *before* discovery
    // completes -- a DPU whose kickstart died, a host whose cloud-init did not
    // apply -- when the caller can identify itself only by machine interface.
    // forge-scout has always sent `machine_id: None` on this path for exactly
    // that reason, so demanding one rejected every such report with
    // InvalidArgument("machine ID") while the value was only ever used to tag
    // the log line. Log it when it is there; accept the report when it is not.
    if let Some(machine_id) = request.into_inner().machine_id.as_ref() {
        log_machine_id(machine_id);
    }

    // `log_request_data` will already provide us the error message
    // Therefore we don't have to do anything else
    Ok(Response::new(rpc::ForgeScoutErrorReportResult {}))
}

// Called on x86 boot by 'forge-scout auto-detect --uuid=<uuid>'.
// Tells it whether to discover or cleanup based on current machine state.
pub(crate) async fn forge_agent_control(
    api: &Api,
    request: Request<rpc::ForgeAgentControlRequest>,
) -> Result<Response<rpc::ForgeAgentControlResponse>, Status> {
    log_request_data(&request);

    use rpc::forge_agent_control_response::Action;

    let authenticated_machine_id = crate::auth::authenticated_machine_id(&request);
    let request = request.into_inner();
    let machine_id: MachineId = convert_and_log_machine_id(request.machine_id.as_ref())?;

    let (action, maybe_pending_txn) = if let Ok(dpu_machine_id) = DpuMachineId::try_from(machine_id)
    {
        let mut txn = api.txn_begin().await.map_err(CarbideError::from)?;
        let dpu_machine_id = match db::machine::find_dpu_id(&mut txn, &dpu_machine_id).await {
            Err(error) => {
                tracing::warn!(%machine_id, error = %error, "failed loading machine");
                return Err(CarbideError::from(error).into());
            }
            Ok(None) => {
                tracing::info!(%machine_id, "machine not found");
                return Err(CarbideError::NotFoundError {
                    kind: "machine",
                    id: machine_id.to_string(),
                }
                .into());
            }
            Ok(Some(id)) => id,
        };
        let state = db::machine::lookup_host_state_by_dpu_machine_id(&mut txn, &dpu_machine_id)
            .await
            .map_err(CarbideError::from)?
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "machine",
                id: machine_id.to_string(),
            })?;
        (
            get_action_for_dpu_state(&state, &dpu_machine_id).map_err(CarbideError::from)?,
            Some(txn),
        )
    } else {
        let (machine, mut txn) = api
            .load_machine(&machine_id, MachineSearchConfig::default())
            .await?;
        crate::api::log_machine_snapshot(&machine);
        let host_machine = HostMachine::try_from(machine.clone())
            .map_err(|error| CarbideError::internal(format!("invalid host machine: {error}")))?;
        let state = host_machine.current_state();
        let pending_firmware = matches!(
            state,
            ManagedHostState::HostReprovision {
                reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
                    result: None,
                    ..
                },
                ..
            } | ManagedHostState::Assigned {
                instance_state: InstanceState::HostReprovision {
                    reprovision_state: HostReprovisionState::WaitingForScoutUpgrade {
                        result: None,
                        ..
                    },
                },
            }
        );
        // Firmware delivery writes history before the machine row, matching the
        // controller's lock order. Other polls only update the contact column.
        let contact_version = if pending_firmware {
            None
        } else {
            Some(
                db::machine::update_scout_contact_time(&machine_id, &mut txn)
                    .await
                    .map_err(CarbideError::from)?,
            )
        };

        match state {
            ManagedHostState::CheckingNicFirmware { .. } => {
                if authenticated_machine_id? != Some(machine_id) {
                    return Err(CarbideError::PermissionDeniedError(
                        "NIC preflight requires the authenticated host".into(),
                    )
                    .into());
                }
                // The contact update waited for the host row. A hardware command or a
                // controller iteration may have committed since our first read.
                let host = db::machine::find_one(&mut txn, &host_machine.id, Default::default())
                    .await?
                    .ok_or_else(|| CarbideError::NotFoundError {
                        kind: "machine",
                        id: machine_id.to_string(),
                    })?;
                let action = preparation_action(&host);
                txn.commit().await.map_err(CarbideError::from)?;
                (action, None)
            }
            ManagedHostState::NicFirmwareUpdating { operation } => {
                if authenticated_machine_id? != Some(machine_id) {
                    return Err(CarbideError::PermissionDeniedError(
                        "NIC firmware actions require the authenticated host identity".into(),
                    )
                    .into());
                }
                // The committed phase authorizes this request. Delivery may
                // record a dependency failure, but cannot create an admission.
                let owner = db::instance::find_by_machine_id(&mut txn, &machine_id)
                    .await
                    .map_err(CarbideError::from)?;
                let owner_is_current = operation.purpose.matches_owner(
                    owner
                        .as_ref()
                        .map(|owner| (owner.id, owner.deleted.is_some())),
                );
                // The contact write holds the host row. Read current failure
                // details now rather than trusting the earlier host snapshot.
                let submission_permitted = owner_is_current
                    && db::nic_firmware::preparation::target_ownership_error(
                        &host_machine,
                        operation,
                    )
                    .is_none()
                    && !db::machine::has_recorded_managed_host_failure(&mut txn, &host_machine.id)
                        .await
                        .map_err(CarbideError::from)?;
                // Even saved NIC work cannot overlap an earlier MLX command
                // whose result is still unknown. The contact write owns this row.
                let command_pending = db::hardware_dispatch::has_pending(&mut txn, host_machine.id)
                    .await
                    .map_err(CarbideError::from)?;
                // Finish the contact write before credential lookup. The saved
                // phase authorizes delivery; no row lock spans external I/O.
                txn.commit().await.map_err(CarbideError::from)?;
                // Lost ownership or recorded failure stops new submissions,
                // while observation and lockdown restoration remain available when no
                // earlier hardware command is pending.
                (
                    if command_pending {
                        Action::noop()
                    } else {
                        super::nic_firmware_operation::control_action(
                            api,
                            host_machine.id,
                            machine.current_version(),
                            operation,
                            submission_permitted,
                            request.nic_firmware_site_cache_supported,
                        )
                        .await?
                    },
                    None,
                )
            }
            ManagedHostState::HostInit {
                machine_state: MachineState::Init,
            } => (Action::retry(), Some(txn)),
            ManagedHostState::Validation {
                validation_state:
                    ValidationState::MachineValidation {
                        machine_validation:
                            MachineValidatingState::MachineValidating {
                                context,
                                id,
                                completed,
                                total,
                                is_enabled,
                            },
                    },
            } => {
                tracing::info!(
                    context = %context,
                    machine_validation_id = %id,
                    is_enabled = *is_enabled,
                    completed_validation_count = *completed,
                    total_validation_count = *total,
                    "Machine validation progress reported by scout",
                );
                if *is_enabled {
                    if let Some(machine_validation) =
                        db::machine_validation::mark_in_progress_if_active(&mut txn, id).await?
                    {
                        (
                            Action::MachineValidation(fac::MachineValidation {
                                is_enabled: true,
                                context: context.clone(),
                                validation_id: Some(*id),
                                filter: Some(machine_validation.filter.unwrap_or_default().into()),
                            }),
                            Some(txn),
                        )
                    } else {
                        tracing::info!(
                            machine_validation_id = %id,
                            "Skipping machine validation dispatch because the run is no longer active"
                        );
                        (Action::noop(), Some(txn))
                    }
                } else {
                    // This avoids sending Machine validation command scout
                    tracing::info!("Skipped machine validation");
                    (Action::noop(), Some(txn))
                }
            }
            ManagedHostState::HostInit {
                machine_state: MachineState::WaitingForDiscovery,
            } => {
                // A predicted host isn't the real machine yet, so don't make it wait on
                // cleanup: send it to discovery, which promotes it; the promoted host then
                // waits for its storage cleanup. Mirrors the state handler's
                // WaitingForDiscovery guard.
                if host_machine.status.last_cleanup_time.is_some()
                    || !host_machine.id.machine_type().is_host()
                {
                    (
                        host_discovery_action(&host_machine, contact_version)?,
                        Some(txn),
                    )
                } else {
                    tracing::info!("Waiting for initial storage cleanup before host discovery");
                    (Action::retry(), Some(txn))
                }
            }
            ManagedHostState::Failed {
                details:
                    FailureDetails {
                        cause: FailureCause::Discovery { .. },
                        ..
                    },
                ..
            } => (
                host_discovery_action(&host_machine, contact_version)?,
                Some(txn),
            ),
            // If the API is configured with attestation_enabled, and
            // the machine has been Discovered (and progressed on to the
            // point where it is WaitingForMeasurements), then let Scout (or
            // whoever the caller is) know that it's time for measurements
            // to be sent.
            ManagedHostState::Measuring {
                measuring_state: MeasuringState::WaitingForMeasurements,
            } => (Action::measure(), Some(txn)),
            ManagedHostState::WaitingForCleanup {
                cleanup_state: CleanupState::HostCleanup { .. },
                ..
            }
            | ManagedHostState::Failed {
                details:
                    FailureDetails {
                        cause: FailureCause::NVMECleanFailed { .. },
                        ..
                    },
                ..
            } => {
                // The contact update holds the machine row. Re-read any changes to the
                // cleanup or its NIC approvals before authorizing a register reset.
                let current = db::machine::find_one(&mut txn, &host_machine.id, Default::default())
                    .await?
                    .ok_or_else(|| Status::aborted("host disappeared before cleanup"))?;
                if current.state.version != host_machine.state.version {
                    return Err(Status::aborted("host cleanup changed; retry poll"));
                }
                let last_cleanup_time = current.status.last_cleanup_time;
                let state_version = current.state.version;
                tracing::info!(
                    last_cleanup_time = ?last_cleanup_time,
                    machine_state_version = ?state_version,
                    "Checking whether machine cleanup is current",
                );
                // Check scout has already cleaned up the machine
                if last_cleanup_time.unwrap_or_default() > state_version.timestamp() {
                    tracing::info!("Cleanup is already done");
                    (Action::noop(), Some(txn))
                } else {
                    // Scout may reset link settings on multiple IB devices before a
                    // cleanup failure. A later storage result cannot identify those cards.
                    if let Some(mut baseline) = current.status.nic_firmware_baseline {
                        let configured: Vec<_> = baseline
                            .cards
                            .iter()
                            .filter(|card| card.resolution.entry.device_config.is_some())
                            .map(|card| card.selector.clone())
                            .collect();
                        if !configured.is_empty() && authenticated_machine_id? != Some(machine_id) {
                            return Err(Status::permission_denied(
                                "NIC register cleanup requires the authenticated host",
                            ));
                        }
                        let mut changed = false;
                        for selector in configured {
                            changed |= baseline.invalidate(selector);
                        }
                        if changed {
                            db::nic_firmware::preparation::store_baseline(
                                &mut txn, current.id, &baseline,
                            )
                            .await?;
                        }
                    }
                    (Action::reset(), Some(txn))
                }
            }
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::UpdatingInventory(_),
            } => {
                tracing::info!(
                    last_discovery_time = %machine.status.last_discovery_time.unwrap_or_default(),
                    current_version_time = %machine.current_version().timestamp(),
                    "Checking whether machine discovery is stale",
                );
                if machine.status.last_discovery_time.unwrap_or_default()
                    < machine.current_version().timestamp()
                {
                    (
                        host_discovery_action(&host_machine, contact_version)?,
                        Some(txn),
                    )
                } else {
                    (Action::noop(), Some(txn))
                }
            }
            ManagedHostState::Assigned {
                instance_state: InstanceState::WaitingForDpaToBeReady,
            } => {
                // Commit the transaction now, to avoid holding across an unrelated await point
                txn.commit().await?;
                match crate::handlers::svpc::process_scout_req(
                    api,
                    machine_id.try_into().map_err(CarbideError::from)?,
                )
                .await
                {
                    Ok(action) => (action, None),
                    Err(e) => {
                        tracing::error!(
                            machine_id = %machine_id,
                            error = %e,
                            "Failed to process Scout request",
                        );
                        (Action::noop(), None)
                    }
                }
            }

            // The host is rekeying its SuperNIC lockdown keys (idle-only). Pump
            // the DPA state machine so scout runs the tenant-free
            // RotateKeyUnlocking -> RotateKeyLocking cycle for each card.
            ManagedHostState::RotatingNicLockdown => {
                txn.commit().await?;
                match crate::handlers::svpc::process_scout_req(
                    api,
                    machine_id.try_into().map_err(CarbideError::from)?,
                )
                .await
                {
                    Ok(action) => (action, None),
                    Err(error) => {
                        tracing::error!(
                            machine_id = %machine_id,
                            error = %error,
                            "Failed to build SuperNIC rekey action during lockdown rotation",
                        );
                        (Action::noop(), None)
                    }
                }
            }

            ManagedHostState::Decommissioning {
                decommissioning_state:
                    DecommissioningState::DeconfiguringHost {
                        deconfiguring_state: DeconfiguringHostState::WaitForSuperNicLockdown,
                    },
            } => {
                txn.commit().await?;
                match crate::handlers::svpc::process_scout_req(
                    api,
                    machine_id.try_into().map_err(CarbideError::from)?,
                )
                .await
                {
                    Ok(action) => (action, None),
                    Err(error) => {
                        tracing::error!(
                            machine_id = %machine_id,
                            error = %error,
                            "Failed to build SuperNIC unlock action during host decommissioning",
                        );
                        (Action::noop(), None)
                    }
                }
            }

            ManagedHostState::HostReprovision {
                reprovision_state:
                    HostReprovisionState::WaitingForScoutUpgrade {
                        firmware_type,
                        task_json,
                        deadline,
                        delivered_at,
                        started_at,
                        result: None,
                        ..
                    },
                ..
            }
            | ManagedHostState::Assigned {
                instance_state:
                    InstanceState::HostReprovision {
                        reprovision_state:
                            HostReprovisionState::WaitingForScoutUpgrade {
                                firmware_type,
                                task_json,
                                deadline,
                                delivered_at,
                                started_at,
                                result: None,
                                ..
                            },
                    },
            } => {
                let poll_time: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT NOW()")
                    .fetch_one(txn.as_pgconn())
                    .await
                    .map_err(|error| {
                        CarbideError::from(db::DatabaseError::query("scout poll timestamp", error))
                    })?;
                let now = chrono::Utc::now();
                let delivery_deadline = *started_at + FIRMWARE_UPGRADE_SCOUT_DELIVERY_TIMEOUT;
                // The controller may not have observed the preceding poll yet.
                let contact = machine
                    .status
                    .last_scout_contact_time
                    .filter(|contact| *contact > *started_at && *contact <= delivery_deadline)
                    .or_else(|| {
                        (poll_time > *started_at && poll_time <= delivery_deadline)
                            .then_some(poll_time)
                    });
                let (active_deadline, deadline_type) = if delivered_at.is_some() {
                    (*deadline, "completion")
                } else if let Some(contact) = contact {
                    (
                        *deadline + contact.signed_duration_since(*started_at),
                        "completion",
                    )
                } else {
                    (delivery_deadline, "delivery")
                };
                let action = match (
                    serde_json::from_str::<sfu::ScoutFirmwareUpgradeTask>(task_json),
                    active_deadline,
                ) {
                    (Ok(task), deadline) if now > deadline => {
                        tracing::info!(
                            machine_id = %machine.id,
                            upgrade_task_id = %task.upgrade_task_id,
                            deadline_type,
                            %deadline,
                            "Scout firmware upgrade deadline expired, sending no-op action to scout",
                        );
                        Action::noop()
                    }
                    (Ok(task), _) => {
                        tracing::info!(
                            machine_id = %machine.id,
                            upgrade_task_id = %task.upgrade_task_id,
                            "Preparing firmware upgrade task for scout",
                        );
                        Action::FirmwareUpgrade(fac::FirmwareUpgrade { task: Some(task) })
                    }
                    (Err(e), _) => {
                        tracing::warn!(
                            error = %e,
                            "Could not deserialize firmware upgrade task, sending no-op action to scout",
                        );
                        Action::noop()
                    }
                };
                let mut delivery_version = machine.state.version;
                if delivered_at.is_none()
                    && let Some(contact) = contact
                {
                    // Save delivery before a later retry overwrites the contact column.
                    let mut next_state = state.clone();
                    if let ManagedHostState::HostReprovision {
                        reprovision_state, ..
                    }
                    | ManagedHostState::Assigned {
                        instance_state: InstanceState::HostReprovision { reprovision_state },
                    } = &mut next_state
                        && let HostReprovisionState::WaitingForScoutUpgrade {
                            delivered_at,
                            deadline,
                            ..
                        } = reprovision_state
                    {
                        *delivered_at = Some(contact);
                        *deadline = active_deadline;
                    }
                    delivery_version = machine.state.version.increment();
                    if matches!(
                        db::machine::try_update_controller_state(
                            &mut txn,
                            &host_machine.id,
                            machine.state.version,
                            delivery_version,
                            &next_state,
                        )
                        .await?,
                        db::ConditionalWrite::NotApplied(_)
                    ) {
                        return Err(Status::aborted(
                            "scout firmware task state changed; retry poll",
                        ));
                    }
                }
                db::machine::update_scout_contact_time(&machine_id, &mut txn)
                    .await
                    .map_err(CarbideError::from)?;
                let ready_to_deliver =
                    if *firmware_type == model::firmware::FirmwareComponentType::Cx7 {
                        let task = match &action {
                            Action::FirmwareUpgrade(upgrade) => upgrade.task.as_ref(),
                            _ => None,
                        };
                        try_record_cx7_delivery(
                            &mut txn,
                            host_machine.id,
                            delivery_version,
                            active_deadline,
                            authenticated_machine_id?,
                            task,
                        )
                        .await?
                    } else {
                        true
                    };
                if ready_to_deliver {
                    (action, Some(txn))
                } else {
                    // A request for inventory is not a firmware handoff. Undo the
                    // contact and delivery checkpoint until Scout can run the task.
                    txn.rollback().await?;
                    (
                        Action::MlxDeviceInfoReport(fac::MlxDeviceInfoReport {}),
                        None,
                    )
                }
            }

            _ => {
                // Later this might go to site admin dashboard for manual intervention
                tracing::info!(
                    machine_id = %machine.id,
                    machine_type = "Host",
                    agent_control_state = %state,
                    "forge agent control",
                );
                (Action::noop(), Some(txn))
            }
        }
    };

    tracing::info!(
        %machine_id,
        action = action.as_str_name(),
        "forge agent control",
    );

    if let Some(txn) = maybe_pending_txn {
        txn.commit().await?;
    }

    Ok(Response::new(
        ForgeAgentControlResponse::build_and_fill_legacy_fields(action)?,
    ))
}

/// The initial flash sends this host through platform discovery a second time.
fn host_discovery_action(
    host: &HostMachine,
    contact_version: Option<config_version::ConfigVersion>,
) -> Result<fac::Action, Status> {
    // The marker is set when the flash advances to platform setup. A poll
    // that lost the race to a state transition must read the host again.
    if contact_version != Some(host.state.version) {
        return Err(Status::aborted("host discovery changed; retry poll"));
    }

    let qualifying_host = match host.current_state() {
        ManagedHostState::BomValidating {
            bom_validating_state: BomValidating::UpdatingInventory(ctx),
        } => ctx.machine_validation_context == Some(MachineValidationContext::Discovery),
        _ => true,
    };
    // Any inventory discovery can run after a configured approval. Only the explicit
    // tenant cleanup action records restoration debt before resetting those parameters.
    if host.status.nic_firmware_baseline.as_ref().is_some_and(|b| {
        (qualifying_host && b.rediscover_after_flash)
            || b.cards
                .iter()
                .any(|card| card.resolution.entry.device_config.is_some())
    }) {
        Ok(fac::Action::Rediscovery(fac::Discovery {}))
    } else {
        Ok(fac::Action::discovery())
    }
}

/// The packaged upgrade chooses its eligible ConnectX-7 devices at runtime.
/// A successful handoff can change any of those cards, including after a lost
/// reply. Commit their restoration obligations together with Scout delivery.
/// Returns false when Scout must refresh the inventory before accepting the task.
async fn try_record_cx7_delivery(
    txn: &mut db::Transaction<'_>,
    host_id: carbide_uuid::machine::HostMachineId,
    delivery_version: config_version::ConfigVersion,
    deadline: chrono::DateTime<chrono::Utc>,
    authenticated_host: Option<MachineId>,
    task: Option<&sfu::ScoutFirmwareUpgradeTask>,
) -> Result<bool, Status> {
    // The first delivery acquired history then the host. Every poll, including
    // a replay, already holds the host row after updating Scout's contact time.
    let host = db::machine::find_one(&mut *txn, &host_id, Default::default())
        .await?
        .ok_or_else(|| Status::aborted("host disappeared before CX7 firmware task delivery"))?;
    let baseline = host
        .status
        .nic_firmware_baseline
        .filter(|b| !b.cards.is_empty());
    // Legacy reprovision also serves shared Scout clients. Once Core has approved
    // a card, only its own Scout may advance delivery or request fresh inventory.
    let allowed = match authenticated_host {
        Some(id) => id == *host_id.as_machine_id(),
        None => baseline.is_none(),
    };
    if !allowed {
        return Err(Status::permission_denied(
            "CX7 firmware delivery requires the authenticated host",
        ));
    }
    let Some(task) = task else {
        return Ok(true);
    };
    if !task
        .component_type
        .eq_ignore_ascii_case(&model::firmware::FirmwareComponentType::Cx7.to_string())
    {
        return Err(Status::failed_precondition(
            "saved CX7 firmware task has a different component type",
        ));
    }
    if host.state.version != delivery_version || chrono::Utc::now() > deadline {
        return Err(Status::aborted(
            "CX7 firmware task changed or expired; retry poll",
        ));
    }
    let Some(mut baseline) = baseline else {
        return Ok(true);
    };
    // An unresolved command can still change this host even if every card
    // already needs restoration and a repeated delivery would add no new debt.
    let dispatch = host.status.hardware_dispatch.as_ref();
    if dispatch.is_some_and(|command| command.is_pending()) {
        return Err(Status::failed_precondition(
            "CX7 firmware task is waiting for the outstanding hardware command",
        ));
    }
    let inventory_barrier = host
        .status
        .last_reboot_time
        .max(dispatch.and_then(|command| command.settled_at));
    let mut touched = Vec::new();
    for card in &baseline.cards {
        let identity = card.physical_identity();
        // A replay has no additional obligation for an already dirty card,
        // unless a still-outstanding supervisor result could clear that debt.
        let already_dirty = baseline
            .restoration_targets
            .iter()
            .any(|s| baseline.restoration_identity(s) == identity);
        if already_dirty
            && !baseline
                .pending_firmware_write
                .as_ref()
                .is_some_and(|write| baseline.restoration_identity(&write.selector) == identity)
        {
            continue;
        }
        let Some(report) = &host.status.mlx_device_observation else {
            return Ok(false);
        };
        if report.observed_at < card.observed_at
            || report.received_at.is_none_or(|t| t < card.received_at)
            || inventory_barrier.is_some_and(|time| {
                report.observed_at <= time
                    || report.received_at.is_none_or(|received| received <= time)
            })
        {
            return Ok(false);
        }
        // A report without the saved GUID can justify asking Scout for another
        // inventory. Only the exact, unique identity below can authorize delivery.
        let firmware = &card.resolution.entry.firmware;
        use model::nic_firmware::NicFirmwareCardSelector::{Guid, Mac};
        if !report.devices.iter().any(|device| identity.matches(device))
            && report.devices.iter().any(|device| {
                let missing_identity = match &identity {
                    Mac(_) => device.base_mac.is_none(),
                    Guid(_) => {
                        device.base_guid.is_none()
                            && (matches!(card.selector, Guid(_)) || card.selector.matches(device))
                    }
                };
                missing_identity
                    && device
                        .part_number
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .is_none_or(|pn| pn == firmware.part_number)
                    && device
                        .psid
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .is_none_or(|psid| psid == firmware.psid)
            })
        {
            return Ok(false);
        }
        let (index, _) = model::machine::nic_firmware::unique_card_slot(&identity, &report.devices)
            .map_err(|error| {
                Status::failed_precondition(format!(
                    "cannot identify approved NIC for CX7 firmware task: {error}"
                ))
            })?;
        let device = &report.devices[index];
        let part_number = device
            .part_number
            .as_deref()
            .filter(|value| !value.is_empty());
        let psid = device.psid.as_deref().filter(|value| !value.is_empty());
        if part_number.is_some_and(|value| value != firmware.part_number)
            || psid.is_some_and(|value| value != firmware.psid)
        {
            return Err(Status::failed_precondition(
                "CX7 firmware task requires matching NIC model and hardware identifiers",
            ));
        }
        if device.device_type.is_empty() {
            return Ok(false);
        }
        // Match the two MFT spellings used by the packaged script. Its image
        // compatibility check runs on the host and cannot be inferred from a version.
        if device.device_type.starts_with("ConnectX-7")
            || device.device_type.starts_with("ConnectX7")
        {
            if part_number.is_none() || psid.is_none() {
                return Ok(false);
            }
            touched.push(card.selector.clone());
        }
    }
    let mut changed = false;
    for selector in touched {
        changed |= baseline.invalidate(selector);
    }
    if changed {
        db::nic_firmware::preparation::store_baseline(txn, host_id, &baseline).await?;
    }
    Ok(true)
}

/// Records reboot duration metric for a machine if applicable
fn record_reboot_duration_metric(
    metric_emitter: &ApiMetricsEmitter,
    machine: &model::machine::AnyMachine,
) {
    let Some(last_reboot_requested) = &machine.status.last_reboot_requested else {
        return;
    };

    // Skip recording metrics for PowerOff requests
    if matches!(
        last_reboot_requested.mode,
        model::machine::MachineLastRebootRequestedMode::PowerOff
    ) {
        return;
    }

    let reboot_duration_secs = (chrono::Utc::now() - last_reboot_requested.time).num_seconds();

    // Only record positive durations (in case of clock skew)
    if reboot_duration_secs <= 0 {
        return;
    }

    // Extract product name and vendor from hardware info
    let product_name = machine
        .status
        .hardware_info
        .as_ref()
        .and_then(|hi| hi.dmi_data.as_ref())
        .map(|dmi| dmi.product_name.clone())
        .unwrap_or_else(|| "unknown".to_string());

    let vendor = machine
        .status
        .hardware_info
        .as_ref()
        .and_then(|hi| hi.dmi_data.as_ref())
        .map(|dmi| dmi.sys_vendor.clone())
        .unwrap_or_else(|| "unknown".to_string());

    metric_emitter.record_machine_reboot_duration(
        reboot_duration_secs as u64,
        product_name,
        vendor,
        last_reboot_requested.mode.to_string(),
    );
}

// Host has rebooted
pub(crate) async fn reboot_completed(
    api: &Api,
    request: Request<rpc::MachineRebootCompletedRequest>,
) -> Result<Response<rpc::MachineRebootCompletedResponse>, Status> {
    log_request_data(&request);

    let authenticated_machine_id = crate::auth::authenticated_machine_id(&request);
    let req = request.into_inner();
    let machine_id: MachineId = convert_and_log_machine_id(req.machine_id.as_ref())?;
    // Keep the state check and timestamp write under the same row lock. A report
    // that read an earlier state must not bypass firmware activation's identity check.
    let (machine, mut txn) = api
        .load_machine(
            &machine_id,
            MachineSearchConfig {
                for_update: true,
                ..Default::default()
            },
        )
        .await?;

    crate::api::log_machine_snapshot(&machine);

    // Firmware activation uses this timestamp to leave Rebooting. Requests
    // without a machine identity retain their behavior outside that workflow,
    // but cannot confirm a firmware activation for another host.
    if matches!(
        machine.current_state(),
        ManagedHostState::NicFirmwareUpdating { .. }
    ) && authenticated_machine_id? != Some(machine_id)
    {
        return Err(CarbideError::PermissionDeniedError(
            "NIC firmware activation reports require the authenticated host identity".into(),
        )
        .into());
    }

    record_reboot_duration_metric(&api.metric_emitter, &machine);

    db::machine::update_reboot_time(&machine, &mut txn).await?;

    txn.commit().await?;

    // Wake up the state handler for the machine
    // Don't do it for DPUs - state handlers only run on hosts
    if let HostOrDpuId::Host(host_machine_id) = machine_id.host_or_dpu_id()
        && let Err(err) = api
            .machine_state_handler_enqueuer
            .enqueue_object(&host_machine_id)
            .await
    {
        api.instrumentation.emit(StateHandlerWakeupFailed {
            trigger: WakeupTrigger::RebootCompleted,
            machine_id,
            err: err.to_string(),
        });
    }

    Ok(Response::new(rpc::MachineRebootCompletedResponse {}))
}

/// Choose the next read-only preflight request from the host locked by this poll.
fn preparation_action(host_machine: &HostMachine) -> fac::Action {
    use fac::Action;
    let ManagedHostState::CheckingNicFirmware {
        preparation: pending,
    } = host_machine.current_state()
    else {
        return Action::noop();
    };
    let dispatch = host_machine.status.hardware_dispatch.as_ref();
    if dispatch.is_some_and(|command| command.is_pending()) {
        return Action::noop();
    }
    let inventory_not_before =
        pending.inventory_not_before(dispatch, host_machine.status.last_reboot_time);
    let Some(inventory) =
        host_machine
            .status
            .mlx_device_observation
            .as_ref()
            .filter(|observation| {
                observation.observed_at > inventory_not_before
                    && observation
                        .received_at
                        .is_some_and(|received| received > inventory_not_before)
            })
    else {
        return Action::MlxDeviceInfoReport(fac::MlxDeviceInfoReport {});
    };
    if pending.preflight_inventory_received_at != inventory.received_at {
        return Action::noop();
    }
    if let Some(target) = pending
        .targets
        .iter()
        .find(|target| target.lockdown.is_none())
    {
        use rpc::forge_agent_control_response::{
            MlxDeviceAction, MlxDeviceLockStatus, MlxDeviceLockdown, mlx_device_action,
            mlx_device_lockdown,
        };
        Action::MlxAction(rpc::forge_agent_control_response::MlxAction {
            device_actions: vec![MlxDeviceAction {
                pci_name: target.pci_name.clone(),
                command: Some(mlx_device_action::Command::Lockdown(MlxDeviceLockdown {
                    controller_state_version: host_machine.current_version().to_string(),
                    expected_device: Some(target.selector.clone().into()),
                    request: Some(mlx_device_lockdown::Request::Status(MlxDeviceLockStatus {})),
                })),
            }],
        })
    } else {
        Action::noop()
    }
}
