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
use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
use carbide_machine_controller::handler::FIRMWARE_UPGRADE_SCOUT_DELIVERY_TIMEOUT;
use carbide_uuid::machine::{DpuMachineId, HostOrDpuId, MachineId, MachineIdSubtype};
use model::machine::machine_search_config::MachineSearchConfig;
use model::machine::nic_firmware::idle::NicFirmwareIdleUpdate;
use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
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
    forge_agent_control_with_firmware_clock(api, request, chrono::Utc::now).await
}

pub(crate) async fn forge_agent_control_with_firmware_clock(
    api: &Api,
    request: Request<rpc::ForgeAgentControlRequest>,
    firmware_now: impl Fn() -> chrono::DateTime<chrono::Utc>,
) -> Result<Response<rpc::ForgeAgentControlResponse>, Status> {
    log_request_data(&request);

    use rpc::forge_agent_control_response::Action;

    let machine_id: MachineId = convert_and_log_machine_id(request.get_ref().machine_id.as_ref())?;
    // Endpoint RBAC also permits machine-a-tron, which has a service identity.
    // A machine principal can only receive firmware tasks and lockdown keys for its own host.
    let check_scout_handout_identity = || {
        let authorized = match crate::auth::authenticated_machine_id(&request)? {
            Some(id) => id == machine_id,
            None => {
                request
                    .extensions()
                    .get::<crate::auth::AuthContext>()
                    .and_then(|context| context.get_spiffe_service_id())
                    == Some("machine-a-tron")
            }
        };
        if authorized {
            Ok(())
        } else {
            Err(CarbideError::PermissionDeniedError(
                "hardware command requires the target host or machine-a-tron identity".into(),
            ))
        }
    };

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
        let (revision, awaiting_first_post_dpu_write) = match state {
            // Firmware delivery takes the history lock before recording contact.
            ManagedHostState::HostReprovision {
                reprovision_state: HostReprovisionState::WaitingForScoutUpgrade { result: None, .. },
                ..
            }
            | ManagedHostState::Assigned {
                instance_state:
                    InstanceState::HostReprovision {
                        reprovision_state:
                            HostReprovisionState::WaitingForScoutUpgrade { result: None, .. },
                    },
            } => (host_machine.current_version(), false),
            ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { .. },
            }
            | ManagedHostState::Assigned {
                instance_state: InstanceState::CheckingNicFirmware { .. },
            } => db::nic_firmware::initial::record_checking_scout_contact(
                &mut txn,
                host_machine.id,
                request.get_ref().nic_firmware_site_cache_supported,
            )
            .await
            .map_err(CarbideError::from)?,
            _ => (
                db::machine::update_scout_contact_time(&machine_id, &mut txn)
                    .await
                    .map_err(CarbideError::from)?,
                false,
            ),
        };
        let state_version_changed = revision != host_machine.current_version();

        match state {
            ManagedHostState::Ready
                if api
                    .runtime_config
                    .firmware_global
                    .nic_firmware_updates_enabled =>
            {
                // The contact write holds the same row used to reserve maintenance
                // or withdraw a pending request when allocation wins.
                let pending = db::nic_firmware::baseline::find(&mut txn, host_machine.id)
                    .await?
                    .and_then(|baseline| baseline.idle_update);
                let action = if let Some(NicFirmwareIdleUpdate::Pending {
                    mut preparation,
                    scout,
                }) = pending
                {
                    use super::nic_firmware_operation::initial;

                    check_scout_handout_identity()?;
                    // machine-a-tron can report contact but cannot advertise the
                    // physical Scout's transport or answer its lockdown handout.
                    if crate::auth::authenticated_machine_id(&request)?.is_some() {
                        let support = request.get_ref().nic_firmware_site_cache_supported;
                        initial::record_idle_scout_contact(
                            api,
                            &mut txn,
                            host_machine.id,
                            &mut preparation,
                            scout,
                            support,
                        )
                        .await?;
                        if !state_version_changed
                            && (support
                                || api
                                    .runtime_config
                                    .firmware_global
                                    .nic_firmware_delivery_mode
                                    == FirmwareDeliveryMode::Direct)
                            && let Some(host) =
                                initial::idle_preflight_host(api, &mut txn, host_machine.id).await?
                        {
                            firmware_inventory_action(api, initial::action(&host, &preparation))
                        } else {
                            Action::noop()
                        }
                    } else {
                        Action::noop()
                    }
                } else {
                    Action::noop()
                };
                (action, Some(txn))
            }
            ManagedHostState::HostInit {
                machine_state: MachineState::CheckingNicFirmware { .. },
            }
            | ManagedHostState::Assigned {
                instance_state: InstanceState::CheckingNicFirmware { .. },
            } => {
                use super::nic_firmware_operation::initial;

                if crate::auth::authenticated_machine_id(&request)? != Some(machine_id) {
                    return Err(CarbideError::PermissionDeniedError(
                        "NIC firmware preparation requires the authenticated host identity".into(),
                    )
                    .into());
                }
                if state_version_changed {
                    return Err(CarbideError::ConcurrentModificationError(
                        "machine",
                        host_machine.current_version().to_string(),
                    )
                    .into());
                }
                // Inventory and competing hardware commands can change without advancing
                // the state version. The contact update now holds their machine row.
                let host = db::machine::find_one(&mut txn, &host_machine.id, Default::default())
                    .await?
                    .ok_or_else(|| {
                        CarbideError::ConcurrentModificationError(
                            "machine",
                            host_machine.current_version().to_string(),
                        )
                    })?;
                let action = initial::preparation(&mut txn, host.id, host.current_state())
                    .await?
                    .map_or_else(Action::noop, |preparation| {
                        initial::action(&host, &preparation)
                    });
                let action = if awaiting_first_post_dpu_write
                    || matches!(state, ManagedHostState::Assigned { .. })
                {
                    firmware_inventory_action(api, action)
                } else {
                    action
                };
                (action, Some(txn))
            }
            ManagedHostState::NicFirmwareUpdating { operation } => {
                if crate::auth::authenticated_machine_id(&request)? != Some(machine_id) {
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
                        let action = super::nic_firmware_operation::control_action(
                            api,
                            host_machine.id,
                            machine.current_version(),
                            operation,
                            submission_permitted,
                            request.get_ref().nic_firmware_site_cache_supported,
                            host_machine.status.last_scout_contact_time,
                        )
                        .await?;
                        if operation.purpose.is_enrolled_allocation() {
                            firmware_inventory_action(api, action)
                        } else {
                            action
                        }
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
                        host_discovery_action(api, &mut txn, &host_machine, state_version_changed)
                            .await?,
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
                host_discovery_action(api, &mut txn, &host_machine, state_version_changed).await?,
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
                let last_cleanup_time = host_machine.status.last_cleanup_time;
                let state_version = host_machine.state.version;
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
                    let disable_host_nic_option_rom =
                        disable_host_nic_option_rom(api, &mut txn, &host_machine).await?;
                    (
                        Action::Reset(fac::Reset {
                            disable_host_nic_option_rom,
                        }),
                        Some(txn),
                    )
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
                        host_discovery_action(api, &mut txn, &host_machine, state_version_changed)
                            .await?,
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
                    host_machine.id,
                    host_machine.current_version(),
                    check_scout_handout_identity,
                )
                .await
                {
                    Ok(action) => (action, None),
                    Err(error @ CarbideError::PermissionDeniedError(_)) => return Err(error.into()),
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
                    host_machine.id,
                    host_machine.current_version(),
                    check_scout_handout_identity,
                )
                .await
                {
                    Ok(action) => (action, None),
                    Err(error @ CarbideError::PermissionDeniedError(_)) => return Err(error.into()),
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
                    host_machine.id,
                    host_machine.current_version(),
                    check_scout_handout_identity,
                )
                .await
                {
                    Ok(action) => (action, None),
                    Err(error @ CarbideError::PermissionDeniedError(_)) => return Err(error.into()),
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
                let delivery_deadline = *started_at + FIRMWARE_UPGRADE_SCOUT_DELIVERY_TIMEOUT;
                // The controller may not have observed the preceding poll yet.
                let previous_contact = machine
                    .status
                    .last_scout_contact_time
                    .filter(|contact| *contact > *started_at && *contact <= delivery_deadline);
                let contact = previous_contact.or_else(|| {
                    (poll_time > *started_at && poll_time <= delivery_deadline).then_some(poll_time)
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
                let task = serde_json::from_str::<sfu::ScoutFirmwareUpgradeTask>(task_json);
                let mut now = firmware_now();
                if task.is_ok()
                    && *firmware_type == model::firmware::FirmwareComponentType::Cx7
                    && now <= active_deadline
                {
                    check_scout_handout_identity()?;
                    // A pending Scout poll can outlive this state or its task deadline
                    // while it waits for the controller's lock.
                    if matches!(
                        db::machine::lock_controller_state(
                            &mut txn,
                            &host_machine.id,
                            machine.state.version,
                        )
                        .await?,
                        db::ConditionalWrite::NotApplied(_)
                    ) {
                        return Err(Status::aborted(
                            "scout firmware task changed before delivery",
                        ));
                    }
                    now = firmware_now();
                }
                let action = match task {
                    Ok(task) if now > active_deadline => {
                        tracing::info!(
                            machine_id = %machine.id,
                            upgrade_task_id = %task.upgrade_task_id,
                            deadline_type,
                            deadline = %active_deadline,
                            "Scout firmware upgrade deadline expired, sending no-op action to scout",
                        );
                        Action::noop()
                    }
                    Ok(task) => {
                        if *firmware_type == model::firmware::FirmwareComponentType::Cx7 {
                            db::nic_firmware::baseline::update(
                                &mut txn,
                                host_machine.id,
                                |baseline| {
                                    baseline.record_cx7_write();
                                },
                            )
                            .await?;
                        }
                        tracing::info!(
                            machine_id = %machine.id,
                            upgrade_task_id = %task.upgrade_task_id,
                            "Preparing firmware upgrade task for scout",
                        );
                        Action::FirmwareUpgrade(fac::FirmwareUpgrade { task: Some(task) })
                    }
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            "Could not deserialize firmware upgrade task, sending no-op action to scout",
                        );
                        Action::noop()
                    }
                };
                // The controller also infers first delivery from a timely heartbeat.
                // A CX7 poll that returned no task cannot supply that evidence.
                let withheld_first_delivery = *firmware_type
                    == model::firmware::FirmwareComponentType::Cx7
                    && matches!(action, Action::Noop(_))
                    && delivered_at.is_none()
                    && previous_contact.is_none()
                    && contact.is_some();
                if !withheld_first_delivery
                    && delivered_at.is_none()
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
                    let version = machine.state.version;
                    if matches!(
                        db::machine::try_update_controller_state(
                            &mut txn,
                            &host_machine.id,
                            version,
                            version.increment(),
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
                if !withheld_first_delivery {
                    db::machine::update_scout_contact_time(&machine_id, &mut txn)
                        .await
                        .map_err(CarbideError::from)?;
                }
                (action, Some(txn))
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

/// Omit the embedded machine ID from requested firmware inventory at S-VPC sites
/// so only ordinary reports can register SuperNIC interfaces.
/// Sites without registration keep the inventory action supported by older Scouts.
///
/// # Arguments
/// * `api` - Site settings that enable S-VPC registration on ordinary inventory.
/// * `action` - Scout handout selected for preparation or recovery.
fn firmware_inventory_action(api: &Api, action: fac::Action) -> fac::Action {
    match action {
        fac::Action::MlxDeviceInfoReport(inventory)
            if api.runtime_config.is_ewethers_enabled() && api.runtime_config.is_svpc_enabled() =>
        {
            fac::Action::IdleMlxDeviceInfoReport(inventory)
        }
        action => action,
    }
}

/// Discovery after a firmware update must preserve the host's InfiniBand configuration.
/// The caller's contact update holds the host row through the choice of Scout action.
async fn host_discovery_action(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    host: &HostMachine,
    state_version_changed: bool,
) -> Result<fac::Action, Status> {
    if state_version_changed {
        // Keep the contact update and ask for a fresh poll. `Noop` would withdraw
        // discovery and discard Scout's preparation while a fresh quote is pending.
        return Ok(fac::Action::retry());
    }
    // Release saves NIC obligations before cleanup. Its BOM inventory still
    // uses ordinary discovery; no firmware update has run in this lifecycle.
    // Post-flash discovery uses the Discovery validation context instead.
    let release_inventory = matches!(
        host.current_state(),
        ManagedHostState::BomValidating {
            bom_validating_state: BomValidating::UpdatingInventory(context),
        } if context.machine_validation_context == Some(MachineValidationContext::Cleanup)
    );
    if !release_inventory
        && matches!(
            super::nic_firmware_operation::initial::enrolled_stage(txn, host.id).await?,
            Some(InitialNicFirmwareStage::Requalifying { .. })
        )
    {
        return Ok(fac::Action::Rediscovery(fac::Discovery::default()));
    }
    // Ordinary discovery resets the IB cards, which re-enables their ROM.
    Ok(fac::Action::Discovery(fac::Discovery {
        disable_host_nic_option_rom: disable_host_nic_option_rom(api, txn, host).await?,
    }))
}

/// BMC driver rules for GB300 trays whose host NICs keep their expansion ROM.
const NIC_OPTION_ROM_EXEMPT_RULES: [&str; 2] = ["supermicro-gb300", "lenovo-gb300"];

/// Whether Scout should disable the UEFI expansion ROM on the host's non-DPU
/// InfiniBand cards after resetting them. The host's platform comes from its
/// BMC exploration report, which exists before the first discovery. A host
/// whose platform cannot be identified keeps the ROM, since it may be exempt.
async fn disable_host_nic_option_rom(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    host: &HostMachine,
) -> Result<bool, CarbideError> {
    if !api.runtime_config.disable_host_nic_option_rom {
        return Ok(false);
    }
    let Some(bmc_ip) = host.status.bmc_info.ip else {
        tracing::warn!(machine_id = %host.id, "Keeping host NIC option ROM: no BMC address");
        return Ok(false);
    };
    let endpoint = db::explored_endpoints::find_by_ips(&mut *txn, vec![bmc_ip])
        .await?
        .into_iter()
        .next();
    // The exempt rules match the service-root vendor, system manufacturer and
    // chassis model. A report missing any of them cannot rule out an exempt tray.
    let identity = endpoint
        .map(|endpoint| bmc_runtime::platform_identity(&endpoint.report))
        .filter(|identity| {
            identity.service_root.vendor.is_some()
                && identity
                    .system
                    .as_ref()
                    .is_some_and(|system| system.manufacturer.is_some())
                && identity
                    .chassis
                    .iter()
                    .any(|chassis| chassis.model.is_some())
        });
    let Some(identity) = identity else {
        tracing::warn!(
            machine_id = %host.id,
            %bmc_ip,
            "Keeping host NIC option ROM: platform not identified by site exploration",
        );
        return Ok(false);
    };
    // Only boot time depends on the ROM, so invalid rules must not block discovery.
    let rules = match api.runtime_config.driver_rules() {
        Ok(rules) => rules,
        Err(error) => {
            tracing::warn!(
                machine_id = %host.id,
                %error,
                "Keeping host NIC option ROM: BMC driver rules are invalid",
            );
            return Ok(false);
        }
    };
    // Test each exempt rule's own matchers rather than the driver selection, so
    // an override that wins every capability cannot hide a GB300 tray.
    let exempt = rules
        .rules()
        .iter()
        .filter(|rule| NIC_OPTION_ROM_EXEMPT_RULES.contains(&rule.id.as_str()))
        .find(|rule| {
            rule.matchers
                .iter()
                .all(|matcher| matcher.matches(&identity))
        });
    if let Some(rule) = exempt {
        tracing::info!(
            machine_id = %host.id,
            rule = %rule.id,
            "Keeping host NIC option ROM on exempt platform",
        );
        return Ok(false);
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

    // Core timestamps receipt. Firmware activation and the first NIC check after
    // DPU reprovisioning both require the affected host to supply that report.
    let identity_error = match (machine.current_state(), machine_id.host_or_dpu_id()) {
        (ManagedHostState::NicFirmwareUpdating { .. }, _) => {
            Some("NIC firmware activation reports require the authenticated host identity")
        }
        (
            ManagedHostState::HostInit {
                machine_state:
                    MachineState::Discovered {
                        skip_reboot_wait: false,
                    },
            },
            HostOrDpuId::Host(host),
        ) if db::nic_firmware::initial::is_unsubmitted_combined_check(
            &mut txn,
            host,
            machine.config.dpf.used_for_ingestion,
        )
        .await? =>
        {
            Some(
                "post-DPU reboot reports for NIC firmware preparation require the authenticated host identity",
            )
        }
        _ => None,
    };
    if let Some(message) = identity_error
        && authenticated_machine_id? != Some(machine_id)
    {
        return Err(CarbideError::PermissionDeniedError(message.into()).into());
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
