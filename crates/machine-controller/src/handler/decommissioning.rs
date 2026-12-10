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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bmc_platform::{
    FirmwareComponent, ImageUpdate, LockdownDesiredState, LockdownScope, OperationReference,
    OperationStatus, PlatformError, PowerState, ResetType, Task, TaskState,
};
use carbide_redfish::state_handler::state_handler_platform_error as platform_error;
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialWriter, Credentials,
};
use carbide_uuid::machine::{DpuMachineId, MachineId, MachineIdSubtypeTrait};
use db::TransactionVending as _;
use itertools::Itertools;
use model::bmc_suppression::{BmcSuppressionSource, BmcSuppressionSubsystem, NewBmcSuppression};
use model::dpa_interface::{DpaInterfaceControllerState, DpaInterfaceType, DpaLockMode};
use model::machine::{
    BfbConsoleLogCursor, DecommissioningState, DeconfiguringDpuState, DeconfiguringHostState,
    Machine, ManagedHostState, ManagedHostStateSnapshot,
};
use model::machine_interface::InterfaceType;
use model::network_segment::NetworkSegmentType;
use sha2::{Digest, Sha256};
use state_controller::CheckApplied as _;
use state_controller::state_handler::{
    StateHandlerContext, StateHandlerError, StateHandlerOutcome,
};

use crate::context::MachineStateHandlerContextObjects;
use crate::dpf::{DpfOperations, dpf_dpudevices_and_dpunode_crs_noexist};
use crate::redfish::{
    did_dpu_finish_booting, host_power_control, poll_idrac_job, power_state, power_state_name,
    reset_bmc_to_factory_defaults,
};

const VANILLA_BFB_IMAGE_URI: &str =
    "carbide-pxe.forge//public/blobs/internal/aarch64/preingestion.bfb";
const DPU_OS_TARGET: &str = "redfish/v1/UpdateService/FirmwareInventory/DPU_OS";
const SIMPLE_UPDATE_ACTION: &str = "/redfish/v1/UpdateService/Actions/UpdateService.SimpleUpdate";

fn deconfiguring_dpus_after_host_reset(state: &ManagedHostStateSnapshot) -> ManagedHostState {
    ManagedHostState::Decommissioning {
        decommissioning_state: DecommissioningState::DeconfiguringDpus {
            dpu_states: state
                .dpu_snapshots
                .iter()
                .map(|dpu| {
                    (
                        dpu.id,
                        if state.host_snapshot.config.dpf.used_for_ingestion {
                            DeconfiguringDpuState::DeletingFromDpf
                        } else {
                            DeconfiguringDpuState::InstallingBfb
                        },
                    )
                })
                .collect(),
        },
    }
}

pub(super) async fn handle_suppressing_site_explorer(
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let machine_id = state.host_snapshot.id;
    let mut bmc_mac_addresses = Vec::with_capacity(state.dpu_snapshots.len() + 1);
    bmc_mac_addresses.push(bmc_mac_address(&state.host_snapshot)?);
    for dpu in &state.dpu_snapshots {
        bmc_mac_addresses.push(bmc_mac_address(dpu)?);
    }

    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    let mut pending_macs = Vec::new();
    for bmc_mac_address in bmc_mac_addresses {
        let suppression = db::bmc_suppression::upsert(
            &mut txn,
            &NewBmcSuppression {
                bmc_mac_address,
                subsystem: BmcSuppressionSubsystem::SiteExplorer,
                source: BmcSuppressionSource::Decommissioning,
                reason: format!("managed host {machine_id} is being decommissioned"),
            },
        )
        .await?;
        if suppression.acknowledged_at.is_none() {
            pending_macs.push(bmc_mac_address);
        }
    }

    let outcome = if pending_macs.is_empty() {
        StateHandlerOutcome::transition(ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::DeconfiguringHost {
                deconfiguring_state: DeconfiguringHostState::DisableLockdown,
            },
        })
    } else {
        StateHandlerOutcome::wait(format!(
            "waiting for Site Explorer suppression acknowledgement: {}",
            pending_macs.iter().join(", ")
        ))
    };

    Ok(outcome.with_txn(txn))
}

pub(super) async fn handle_deconfiguring_host(
    deconfiguring_state: &DeconfiguringHostState,
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let machine = &state.host_snapshot;
    match deconfiguring_state {
        DeconfiguringHostState::DisableLockdown => {
            let bmc = ctx.services.connect_bmc(&state.host_snapshot).await?;
            bmc.set_lockdown(LockdownScope::Bmc, LockdownDesiredState::Disabled)
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to disable host BMC lockdown: {error}"
                    ))
                })?;

            let next = if machine.bmc_vendor().is_supermicro() {
                DeconfiguringHostState::RebootAfterLockdown
            } else {
                DeconfiguringHostState::ClearSuperNicLockdown
            };
            Ok(StateHandlerOutcome::transition(
                ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::DeconfiguringHost {
                        deconfiguring_state: next,
                    },
                },
            ))
        }
        DeconfiguringHostState::RebootAfterLockdown => {
            let bmc = ctx.services.connect_bmc(machine).await?;
            host_power_control(&bmc, machine, ResetType::ForceRestart, ctx)
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to reboot host after disabling BMC lockdown: {error}"
                    ))
                })?;
            Ok(StateHandlerOutcome::transition(
                ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::DeconfiguringHost {
                        deconfiguring_state: DeconfiguringHostState::ClearSuperNicLockdown,
                    },
                },
            ))
        }
        DeconfiguringHostState::ClearUefiPassword => {
            if machine.bios_password_set_time.is_none() {
                return Ok(StateHandlerOutcome::transition(
                    deconfiguring_dpus_after_host_reset(state),
                ));
            }

            let bmc_mac =
                machine
                    .status
                    .bmc_info
                    .mac
                    .ok_or_else(|| StateHandlerError::MissingData {
                        object_id: machine.id.to_string(),
                        missing: "bmc_mac",
                    })?;
            let status = db::credential_rotation::device_rotation_status(
                &ctx.services.db_pool,
                db::credential_rotation::CredentialRotationType::HostUefi,
                bmc_mac,
            )
            .await?
            .ok_or_else(|| {
                StateHandlerError::GenericError(eyre::eyre!(
                    "host UEFI credential version is not recorded for {bmc_mac}"
                ))
            })?;
            let version = status.current_version.ok_or_else(|| {
                StateHandlerError::GenericError(eyre::eyre!(
                    "host UEFI credential version is not established for {bmc_mac}"
                ))
            })?;
            let version = u32::try_from(version).map_err(|error| {
                StateHandlerError::GenericError(eyre::eyre!(
                    "invalid host UEFI credential version {version}: {error}"
                ))
            })?;

            let key = CredentialKey::host_uefi_site_default(version);
            let Credentials::UsernamePassword {
                password: current_password,
                ..
            } = ctx
                .services
                .credential_manager
                .get_credentials(&key)
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to read host UEFI credential: {error}"
                    ))
                })?
                .ok_or_else(|| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "host UEFI credential {key:?} is not set"
                    ))
                })?;

            let bmc = ctx.services.connect_bmc(machine).await?;
            let outcome = bmc
                .bios()
                .map_err(|error| platform_error("bios", error.into()))?
                .clear_uefi_password(&current_password)
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to clear host UEFI password: {error}"
                    ))
                })?;
            let job_id = crate::platform_config::vendor_job_id(&outcome).map(|id| id.to_string());

            let next = match job_id {
                Some(job_id) => DeconfiguringHostState::WaitForUefiPasswordJobScheduled { job_id },
                None => {
                    return Ok(StateHandlerOutcome::transition(
                        deconfiguring_dpus_after_host_reset(state),
                    ));
                }
            };
            Ok(StateHandlerOutcome::transition(
                ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::DeconfiguringHost {
                        deconfiguring_state: next,
                    },
                },
            ))
        }
        DeconfiguringHostState::WaitForUefiPasswordJobScheduled { job_id } => {
            let status = poll_idrac_job(ctx.services, machine, job_id).await?;
            let next = match status {
                OperationStatus::AwaitingReset => DeconfiguringHostState::RebootAfterUefiPassword {
                    job_id: job_id.clone(),
                },
                // Some platforms skip Scheduled.
                OperationStatus::Completed => {
                    DeconfiguringHostState::WaitForUefiPasswordJobCompletion {
                        job_id: job_id.clone(),
                    }
                }
                _ => {
                    return Ok(StateHandlerOutcome::wait(format!(
                        "waiting for UEFI password job {job_id} to be scheduled or completed; current state: {status:?}"
                    )));
                }
            };
            Ok(StateHandlerOutcome::transition(
                ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::DeconfiguringHost {
                        deconfiguring_state: next,
                    },
                },
            ))
        }
        DeconfiguringHostState::RebootAfterUefiPassword { job_id } => {
            let bmc = ctx.services.connect_bmc(machine).await?;
            host_power_control(&bmc, machine, ResetType::ForceRestart, ctx)
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to reboot host for UEFI password job {job_id}: {error}"
                    ))
                })?;
            Ok(StateHandlerOutcome::transition(
                ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::DeconfiguringHost {
                        deconfiguring_state:
                            DeconfiguringHostState::WaitForUefiPasswordJobCompletion {
                                job_id: job_id.clone(),
                            },
                    },
                },
            ))
        }
        DeconfiguringHostState::WaitForUefiPasswordJobCompletion { job_id } => {
            let status = poll_idrac_job(ctx.services, machine, job_id).await?;
            if !matches!(status, OperationStatus::Completed) {
                return Ok(StateHandlerOutcome::wait(format!(
                    "waiting for UEFI password job {job_id} to complete; current state: {status:?}"
                )));
            }
            let mut txn = ctx
                .services
                .db_pool
                .txn_begin()
                .await
                .map_err(StateHandlerError::from_transaction)?;
            db::machine::clear_bios_password_set_time(&machine.id, &mut txn).await?;
            Ok(
                StateHandlerOutcome::transition(deconfiguring_dpus_after_host_reset(state))
                    .with_txn(txn),
            )
        }
        DeconfiguringHostState::ClearSuperNicLockdown => {
            let mut super_nics = state
                .dpa_interface_snapshots
                .iter()
                .filter(|interface| interface.interface_type == DpaInterfaceType::Svpc)
                .collect::<Vec<_>>();
            if super_nics.is_empty() {
                return Ok(StateHandlerOutcome::transition(
                    ManagedHostState::Decommissioning {
                        decommissioning_state: DecommissioningState::DeconfiguringHost {
                            deconfiguring_state: DeconfiguringHostState::ResetUefiSettings,
                        },
                    },
                ));
            }

            // Observation merging locks the same rows by ID; match that order
            // so concurrent reports cannot reverse this multi-card lock sequence.
            super_nics.sort_by_key(|interface| interface.id);
            let mut txn = ctx
                .services
                .db_pool
                .txn_begin()
                .await
                .map_err(StateHandlerError::from_transaction)?;
            for interface in super_nics {
                db::dpa_interface::try_update_controller_state(
                    &mut txn,
                    interface.id,
                    interface.controller_state.version,
                    interface.controller_state.version.increment(),
                    &DpaInterfaceControllerState::Unlocking,
                )
                .await?
                .check_applied()?;
            }
            Ok(
                StateHandlerOutcome::transition(ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::DeconfiguringHost {
                        deconfiguring_state: DeconfiguringHostState::WaitForSuperNicLockdown,
                    },
                })
                .with_txn(txn),
            )
        }
        DeconfiguringHostState::WaitForSuperNicLockdown => {
            let unlocked = state
                .dpa_interface_snapshots
                .iter()
                .filter(|interface| interface.interface_type == DpaInterfaceType::Svpc)
                .all(|interface| {
                    interface
                        .card_state
                        .as_ref()
                        .and_then(|card| card.lockmode.clone())
                        == Some(DpaLockMode::Unlocked)
                });
            if !unlocked {
                return Ok(StateHandlerOutcome::wait(
                    "waiting for all SuperNICs to report unlocked".to_string(),
                ));
            }
            // Every NIC is now unlocked. Record the unlock against each
            // card's NIC-MAC-keyed lockdown_ikm row.
            let mut txn = ctx
                .services
                .db_pool
                .txn_begin()
                .await
                .map_err(StateHandlerError::from_transaction)?;
            for interface in state
                .dpa_interface_snapshots
                .iter()
                .filter(|interface| interface.interface_type == DpaInterfaceType::Svpc)
            {
                db::credential_rotation::record_device_unlocked(
                    txn.as_mut(),
                    interface.mac_address,
                    db::credential_rotation::CredentialRotationType::LockdownIkm,
                )
                .await
                .map_err(|e| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "record decommission unlock for {}: {e}",
                        interface.mac_address
                    ))
                })?;
            }
            Ok(
                StateHandlerOutcome::transition(ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::DeconfiguringHost {
                        deconfiguring_state: DeconfiguringHostState::ResetUefiSettings,
                    },
                })
                .with_txn(txn),
            )
        }
        DeconfiguringHostState::ResetUefiSettings => {
            let bmc = ctx.services.connect_bmc(machine).await?;
            let reset = async { bmc.bios()?.reset().await };
            reset.await.map_err(|error: PlatformError| {
                StateHandlerError::GenericError(eyre::eyre!(
                    "failed to reset host UEFI settings: {error}"
                ))
            })?;
            Ok(StateHandlerOutcome::transition(
                ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::DeconfiguringHost {
                        deconfiguring_state: DeconfiguringHostState::ClearUefiPassword,
                    },
                },
            ))
        }
    }
}

pub(super) async fn handle_deconfiguring_dpus(
    dpu_states: &HashMap<DpuMachineId, DeconfiguringDpuState>,
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    dpf_sdk: Option<&dyn DpfOperations>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    if dpu_states.is_empty() {
        return Ok(StateHandlerOutcome::transition(
            ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::SuppressingOobDhcp,
            },
        ));
    }

    let Some((&dpu_id, dpu_state)) = dpu_states
        .iter()
        .find(|(_, dpu_state)| !matches!(dpu_state, DeconfiguringDpuState::Complete))
    else {
        return Ok(StateHandlerOutcome::transition(
            ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::SuppressingOobDhcp,
            },
        ));
    };
    let dpu = state
        .dpu_snapshots
        .iter()
        .find(|dpu| dpu.id == dpu_id)
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: state.host_snapshot.id.to_string(),
            missing: "dpu_snapshot",
        })?;
    let transition_dpu = |next_dpu_state| {
        let mut dpu_states = dpu_states.clone();
        dpu_states.insert(dpu_id, next_dpu_state);
        StateHandlerOutcome::transition(ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::DeconfiguringDpus { dpu_states },
        })
    };

    match dpu_state {
        DeconfiguringDpuState::DeletingFromDpf => {
            let dpf_sdk = dpf_sdk.ok_or_else(|| {
                StateHandlerError::GenericError(eyre::eyre!(
                    "managed host {} was provisioned by DPF, but DPF is not configured",
                    state.host_snapshot.id
                ))
            })?;
            let host_dpf_id =
                state
                    .host_snapshot
                    .dpf_id()
                    .ok_or_else(|| StateHandlerError::MissingData {
                        object_id: state.host_snapshot.id.to_string(),
                        missing: "dpf_id",
                    })?;
            let dpu_dpf_ids = state
                .dpu_snapshots
                .iter()
                .map(|dpu| {
                    dpu.dpf_id().ok_or_else(|| StateHandlerError::MissingData {
                        object_id: dpu.id.to_string(),
                        missing: "dpf_id",
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            dpf_sdk
                .force_delete_host(&host_dpf_id, &dpu_dpf_ids)
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to delete managed host {} from DPF: {error}",
                        state.host_snapshot.id
                    ))
                })?;
            if !dpf_dpudevices_and_dpunode_crs_noexist(state, dpf_sdk)
                .await
                .map_err(|error| StateHandlerError::GenericError(error.into()))?
            {
                return Ok(StateHandlerOutcome::wait(
                    "waiting for managed host DPF resources to be deleted".to_string(),
                ));
            }
            if !dpf_sdk
                .delete_host_bmc_credential_secrets(&host_dpf_id, &dpu_dpf_ids)
                .await
                .map_err(|error| StateHandlerError::GenericError(error.into()))?
            {
                return Ok(StateHandlerOutcome::wait(
                    "waiting for managed host BMC credential Secrets to be deleted".to_string(),
                ));
            }
            let next_states = dpu_states
                .keys()
                .map(|&id| (id, DeconfiguringDpuState::InstallingBfb))
                .collect();
            Ok(StateHandlerOutcome::transition(
                ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::DeconfiguringDpus {
                        dpu_states: next_states,
                    },
                },
            ))
        }
        DeconfiguringDpuState::InstallingBfb => {
            let console_log = read_dpu_console_log(dpu, ctx).await?;
            let console_log_cursor = new_console_log_cursor(&console_log);
            let bmc = ctx.services.connect_bmc(dpu).await?;
            let outcome = async {
                bmc.firmware()?
                    .simple_update(&ImageUpdate {
                        image_uri: VANILLA_BFB_IMAGE_URI.to_string(),
                        component: FirmwareComponent::DpuOs,
                    })
                    .await
            }
            .await
            .map_err(|error: PlatformError| {
                StateHandlerError::GenericError(eyre::eyre!(
                    "failed to install vanilla BFB on DPU {dpu_id}: {error}"
                ))
            })?;
            let task_id = outcome
                .references()
                .next()
                .map(OperationReference::encode_task_id)
                .ok_or_else(|| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to install vanilla BFB on DPU {dpu_id}: SimpleUpdate returned no task"
                    ))
                })?;
            Ok(transition_dpu(
                DeconfiguringDpuState::WaitForInstallComplete {
                    task_id,
                    console_log_cursor: Some(console_log_cursor),
                },
            ))
        }
        DeconfiguringDpuState::WaitForInstallComplete {
            task_id,
            console_log_cursor,
        } => {
            let console_log_cursor = console_log_cursor.clone();
            let bmc = ctx.services.connect_bmc(dpu).await?;
            let install = format!("vanilla BFB install task {task_id} on DPU {dpu_id}");
            let reference = OperationReference::decode_task_id(task_id).map_err(|error| {
                let details = format!("failed to decode {install}: {error}");
                StateHandlerError::GenericError(eyre::Report::new(error).wrap_err(details))
            })?;
            let expected_id = reference.redfish_task_id();
            let recovery_reason = match bmc.task(&reference).await {
                Ok(task) => {
                    let id_matches = expected_id
                        .as_deref()
                        .is_none_or(|expected| task.id == expected);
                    let is_install = id_matches
                        && is_vanilla_bfb_install(&task).map_err(|error| {
                            let details =
                                format!("failed to decode the request for {install}: {error}");
                            StateHandlerError::GenericError(
                                eyre::Report::new(error).wrap_err(details),
                            )
                        })?;
                    if !is_install {
                        format!(
                            "the task returned for {install} does not identify the expected SimpleUpdate"
                        )
                    } else {
                        match task.task_state {
                            Some(TaskState::Completed) => {
                                if console_log_cursor.is_none() {
                                    // The task may have completed before this upgrade. A fresh
                                    // install supplies a baseline before its success can be trusted.
                                    return Ok(transition_dpu(
                                        DeconfiguringDpuState::InstallingBfb,
                                    ));
                                }
                                return Ok(transition_dpu(
                                    DeconfiguringDpuState::WaitingForBootAfterBfbInstall {
                                        console_log_cursor,
                                    },
                                ));
                            }
                            Some(TaskState::New | TaskState::Starting | TaskState::Running) => {
                                // A legacy active task keeps its missing cursor. Its completion
                                // starts a controlled fresh install because its success marker may
                                // already have been emitted before this upgrade.
                                return Ok(StateHandlerOutcome::wait(format!(
                                    "waiting for {install} to complete: {}%",
                                    task.percent_complete.flatten().unwrap_or_default()
                                )));
                            }
                            Some(
                                task_state @ (TaskState::Exception
                                | TaskState::Cancelled
                                | TaskState::Killed),
                            ) => {
                                let messages = task
                                    .messages
                                    .iter()
                                    .flatten()
                                    .filter_map(|msg| msg.message.as_deref())
                                    .join("\n");
                                format!("{install} failed with state {task_state:?}\n{messages}")
                            }
                            task_state => {
                                return Err(StateHandlerError::GenericError(eyre::eyre!(
                                    "{install} failed with state {task_state:?}"
                                )));
                            }
                        }
                    }
                }
                Err(PlatformError::Bmc {
                    status: status @ (404 | 410),
                    ..
                }) => format!("{install} returned HTTP {status}"),
                Err(PlatformError::Unsupported) if expected_id.is_none() => {
                    format!("{install} does not name a Task resource")
                }
                Err(error) => {
                    let details = format!("failed to poll {install}: {error}");
                    return Err(StateHandlerError::GenericError(
                        eyre::Report::new(error).wrap_err(details),
                    ));
                }
            };

            let scan_error = |error: eyre::Report| {
                let details = format!(
                    "{recovery_reason}\nfailed to scan for a replacement vanilla BFB install: {error:#}"
                );
                StateHandlerError::GenericError(error.wrap_err(details))
            };
            let tasks = bmc
                .tasks()
                .await
                .map_err(|error| scan_error(eyre::Report::new(error)))?;
            let replacement = select_vanilla_bfb_install(&tasks).map_err(scan_error)?;
            let Some(replacement) = replacement else {
                let command = bfb_retry_command(dpu)?;
                return Err(StateHandlerError::ManualInterventionRequired(format!(
                    "{recovery_reason}\nNo eligible replacement vanilla BFB install was found. Retry on the DPU BMC with:\n{command}"
                )));
            };
            if expected_id.as_deref() == Some(replacement.id.as_str())
                || reference.redfish_task_uri().as_ref() == Some(&replacement.odata_id)
            {
                // The task may have appeared at the same ID between the poll and the scan.
                return Ok(StateHandlerOutcome::wait(format!(
                    "found {install} in the task collection; will poll it again"
                )));
            }
            let replacement_id = OperationReference::RedfishTask {
                uri: replacement.odata_id.clone(),
                retry_after_seconds: None,
                task: None,
            }
            .encode_task_id();
            Ok(transition_dpu(
                DeconfiguringDpuState::WaitForInstallComplete {
                    task_id: replacement_id,
                    console_log_cursor,
                },
            ))
        }
        DeconfiguringDpuState::WaitingForBootAfterBfbInstall { console_log_cursor } => {
            let Some(console_log_cursor) = console_log_cursor.as_ref() else {
                // The previous install and boot may already have completed before
                // this upgrade. Verify a controlled fresh install instead of
                // accepting historical markers or waiting forever for new ones.
                return Ok(transition_dpu(DeconfiguringDpuState::InstallingBfb));
            };
            let bmc = ctx.services.connect_bmc(dpu).await?;
            let (finished_booting, boot_progress) = did_dpu_finish_booting(&bmc)
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to check whether DPU {dpu_id} finished booting after vanilla BFB installation: {error}"
                    ))
                })?;
            if !finished_booting {
                return Ok(StateHandlerOutcome::wait(format!(
                    "waiting for DPU {dpu_id} to finish booting after vanilla BFB installation: {boot_progress:?}"
                )));
            }

            let console_log = read_dpu_console_log(dpu, ctx).await?;
            match verify_bfb_install_log(&console_log, console_log_cursor) {
                Ok(BfbInstallLogStatus::Complete) => {
                    Ok(transition_dpu(DeconfiguringDpuState::Complete))
                }
                Ok(BfbInstallLogStatus::Pending) => Ok(StateHandlerOutcome::wait(format!(
                    "DPU {dpu_id} is running, but its console has not confirmed a successful vanilla BFB installation and first boot after log offset {}",
                    console_log_cursor.offset
                ))),
                Ok(BfbInstallLogStatus::Failed(reason)) => {
                    let command = bfb_retry_command(dpu)?;
                    Err(StateHandlerError::ManualInterventionRequired(format!(
                        "vanilla BFB installation failed on DPU {dpu_id}: {reason}\nRetry on the DPU BMC with:\n{command}"
                    )))
                }
                Err(error) => {
                    // The cursor no longer describes this log generation. A fresh
                    // install is the only path with a trustworthy new baseline.
                    tracing::warn!(%dpu_id, %error, "OBMC console log cursor is invalid; restarting vanilla BFB install");
                    Ok(transition_dpu(DeconfiguringDpuState::InstallingBfb))
                }
            }
        }
        DeconfiguringDpuState::Complete => unreachable!("complete DPU states are skipped"),
    }
}

#[derive(Debug, Eq, PartialEq)]
enum BfbInstallLogStatus {
    Complete,
    Pending,
    Failed(String),
}

fn new_console_log_cursor(console_log: &str) -> BfbConsoleLogCursor {
    BfbConsoleLogCursor {
        offset: console_log.len() as u64,
        prefix_sha256: hex::encode(Sha256::digest(console_log.as_bytes())),
    }
}

/// Verify this attempt's successful installer marker and subsequent first boot.
/// Historical log entries before `console_log_cursor` must not count.
fn verify_bfb_install_log(
    console_log: &str,
    console_log_cursor: &BfbConsoleLogCursor,
) -> eyre::Result<BfbInstallLogStatus> {
    let offset = usize::try_from(console_log_cursor.offset).map_err(|error| {
        eyre::eyre!(
            "invalid OBMC console log offset {}: {error}",
            console_log_cursor.offset
        )
    })?;
    let prefix = console_log.get(..offset).ok_or_else(|| {
        eyre::eyre!(
            "OBMC console log was truncated or rotated before offset {} (current length {})",
            console_log_cursor.offset,
            console_log.len()
        )
    })?;
    let prefix_sha256 = hex::encode(Sha256::digest(prefix.as_bytes()));
    if prefix_sha256 != console_log_cursor.prefix_sha256 {
        return Err(eyre::eyre!(
            "OBMC console log generation changed after the vanilla BFB install started"
        ));
    }
    let attempt_log = &console_log[offset..];

    let mut install_finished = false;
    let mut first_boot_ready = false;
    let mut failure = None;
    for line in attempt_log.lines() {
        if line.contains("Ubuntu installation started") || line.contains("Installation started") {
            // A newer attempt supersedes all earlier outcomes. In particular,
            // an earlier success must not validate a later failed retry.
            install_finished = false;
            first_boot_ready = false;
            failure = None;
        }
        if line.contains("Failed to access target device") {
            failure = Some("the installer reported \"Failed to access target device\"".to_string());
        }
        if line.contains("Ubuntu installation finished") || line.contains("Installation finished") {
            install_finished = true;
        }
        if install_finished && line.contains("DPU is ready") {
            first_boot_ready = true;
        }
    }

    if install_finished && first_boot_ready {
        return Ok(BfbInstallLogStatus::Complete);
    }
    Ok(failure.map_or(BfbInstallLogStatus::Pending, BfbInstallLogStatus::Failed))
}

async fn read_dpu_console_log(
    machine: &Machine<impl MachineIdSubtypeTrait>,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<String, StateHandlerError> {
    let bmc_mac_address = bmc_mac_address(machine)?;
    let key = CredentialKey::BmcCredentials {
        credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
    };
    let credentials = ctx
        .services
        .credential_manager
        .get_credentials(&key)
        .await
        .map_err(|error| {
            StateHandlerError::GenericError(eyre::eyre!(
                "failed to read BMC credentials for DPU {}: {error}",
                machine.id
            ))
        })?;
    let Some(Credentials::UsernamePassword { username, password }) = credentials else {
        return Err(StateHandlerError::GenericError(eyre::eyre!(
            "no BMC username/password credentials found for DPU {} ({bmc_mac_address})",
            machine.id
        )));
    };
    let bmc_addr = machine
        .bmc_addr()
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: machine.id.to_string(),
            missing: "BMC Endpoint Information (bmc_info.ip)",
        })?;
    let ssh_addr = std::net::SocketAddr::new(bmc_addr.ip(), 22);
    carbide_ssh::ssh::read_obmc_console_log(ssh_addr, username, password)
        .await
        .map_err(|error| {
            StateHandlerError::GenericError(eyre::eyre!(
                "failed to read OBMC console log for DPU {}: {error}",
                machine.id
            ))
        })
}

fn bfb_retry_command(
    machine: &Machine<impl MachineIdSubtypeTrait>,
) -> Result<String, StateHandlerError> {
    let address = machine
        .bmc_addr()
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: machine.id.to_string(),
            missing: "BMC Endpoint Information (bmc_info.ip)",
        })?;
    Ok(format!(
        "nico-admin-cli redfish --address {address} --username \"$BMC_USERNAME\" --password \"$BMC_PASSWORD\" simple-update --image-uri {VANILLA_BFB_IMAGE_URI} --target {DPU_OS_TARGET}"
    ))
}

fn is_vanilla_bfb_install(task: &Task) -> Result<bool, serde_json::Error> {
    let Some(payload) = &task.payload else {
        return Ok(false);
    };
    if payload.http_operation.as_deref() != Some("POST")
        || payload.target_uri.as_deref() != Some(SIMPLE_UPDATE_ACTION)
    {
        return Ok(false);
    }
    let Some(body) = payload.json_body.as_deref() else {
        return Ok(false);
    };
    let body: serde_json::Value = serde_json::from_str(body)?;
    Ok(body["ImageURI"] == VANILLA_BFB_IMAGE_URI
        && body["Targets"] == serde_json::json!([DPU_OS_TARGET]))
}

fn select_vanilla_bfb_install(tasks: &[Arc<Task>]) -> eyre::Result<Option<&Task>> {
    let active = tasks.iter().filter(|task| {
        matches!(
            task.task_state,
            Some(TaskState::New | TaskState::Starting | TaskState::Running)
        )
    });
    let completed = tasks
        .iter()
        .filter(|task| matches!(task.task_state, Some(TaskState::Completed)));
    for task in active.chain(completed) {
        if is_vanilla_bfb_install(task).map_err(|error| {
            eyre::Report::new(error).wrap_err(format!(
                "invalid SimpleUpdate request body on task {}",
                task.id
            ))
        })? {
            return Ok(Some(task.as_ref()));
        }
    }
    Ok(None)
}

async fn pending_dhcp_acknowledgement_macs(
    mac_addresses: impl IntoIterator<Item = mac_address::MacAddress>,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<Vec<mac_address::MacAddress>, StateHandlerError> {
    let mut pending = Vec::new();
    for mac_address in mac_addresses {
        if db::bmc_suppression::is_dhcp_acknowledgement_pending(&ctx.services.db_pool, mac_address)
            .await?
        {
            pending.push(mac_address);
        }
    }
    Ok(pending)
}

fn bmc_mac_addresses(
    state: &ManagedHostStateSnapshot,
) -> Result<Vec<mac_address::MacAddress>, StateHandlerError> {
    let mut addresses = Vec::with_capacity(state.dpu_snapshots.len() + 1);
    addresses.push(bmc_mac_address(&state.host_snapshot)?);
    for dpu in &state.dpu_snapshots {
        addresses.push(bmc_mac_address(dpu)?);
    }
    Ok(addresses)
}

fn bmc_mac_address(
    machine: &Machine<impl MachineIdSubtypeTrait>,
) -> Result<mac_address::MacAddress, StateHandlerError> {
    machine
        .status
        .bmc_info
        .mac
        .ok_or_else(|| StateHandlerError::MissingData {
            object_id: machine.id.to_string(),
            missing: "bmc_mac",
        })
}

async fn oob_interface_mac_addresses(
    machine_id: MachineId,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<Vec<mac_address::MacAddress>, StateHandlerError> {
    let interfaces =
        db::machine_interface::find_by_machine_ids(&ctx.services.db_pool, &[machine_id]).await?;
    Ok(interfaces
        .into_values()
        .flatten()
        // Underlay can include BMC interface rows; keep those for the per-BMC
        // factory-reset attempt so DHCP stays available through the power cycle.
        .filter(|interface| {
            interface.network_segment_type == Some(NetworkSegmentType::Underlay)
                && interface.interface_type != InterfaceType::Bmc
        })
        .map(|interface| interface.mac_address)
        .collect())
}

async fn all_oob_interface_mac_addresses(
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<Vec<mac_address::MacAddress>, StateHandlerError> {
    let mut mac_addresses = Vec::new();
    mac_addresses.extend(oob_interface_mac_addresses(state.host_snapshot.id.into(), ctx).await?);
    for dpu in &state.dpu_snapshots {
        mac_addresses.extend(oob_interface_mac_addresses(dpu.id.into(), ctx).await?);
    }
    Ok(mac_addresses)
}

pub(super) async fn handle_suppressing_oob_dhcp(
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let oob_mac_addresses = all_oob_interface_mac_addresses(state, ctx).await?;
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    for mac_address in oob_mac_addresses {
        db::bmc_suppression::upsert(
            &mut txn,
            &NewBmcSuppression {
                bmc_mac_address: mac_address,
                subsystem: BmcSuppressionSubsystem::Dhcp,
                source: BmcSuppressionSource::Decommissioning,
                reason: format!(
                    "managed host {} is being decommissioned; suppressing OOB DHCP",
                    state.host_snapshot.id
                ),
            },
        )
        .await?;
    }
    // Not deleting interface rows: bumps machine_interfaces_deletion so the
    // DHCP server restarts, clears its cache, and honors the suppressions above.
    db::machine_interface::record_deletion(&mut txn).await?;
    Ok(
        StateHandlerOutcome::transition(ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::PowerCyclingHost,
        })
        .with_txn(txn),
    )
}

pub(super) async fn handle_power_cycling_host(
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let host = &state.host_snapshot;
    let bmc = ctx.services.connect_bmc(host).await?;
    host_power_control(&bmc, host, ResetType::FullPowerCycle, ctx)
        .await
        .map_err(|error| {
            StateHandlerError::GenericError(eyre::eyre!(
                "failed to power cycle host after suppressing OOB DHCP: {error}"
            ))
        })?;
    Ok(StateHandlerOutcome::transition(
        ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::PoweringOnHost,
        },
    ))
}

pub(super) async fn handle_powering_on_host(
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    power_down_wait: chrono::Duration,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let host = &state.host_snapshot;
    let basetime = host
        .status
        .last_reboot_requested
        .as_ref()
        .map(|reboot| reboot.time)
        .unwrap_or(host.state.version.timestamp());

    if super::wait(&basetime, power_down_wait) {
        return Ok(StateHandlerOutcome::wait(format!(
            "waiting for power-down grace period before powering on {host_id}; power_down_wait: {power_down_wait}",
            host_id = host.id,
        )));
    }

    let bmc = ctx.services.connect_bmc(host).await?;
    let power_state = power_state(&bmc)
        .await
        .map_err(|error| platform_error("get_power_state", error))?;
    match power_state {
        Some(PowerState::On) => Ok(StateHandlerOutcome::transition(
            ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::WaitingForOobDhcpAcknowledgement,
            },
        )),
        Some(PowerState::PoweringOff) => Ok(StateHandlerOutcome::wait(format!(
            "waiting for {host_id} to finish powering off before powering on; current power state: PoweringOff",
            host_id = host.id,
        ))),
        Some(PowerState::PoweringOn) => Ok(StateHandlerOutcome::wait(format!(
            "waiting for {host_id} to finish powering on; current power state: PoweringOn",
            host_id = host.id,
        ))),
        _ => {
            tracing::info!(
                machine_id = %host.id,
                power_state = power_state_name(power_state),
                "Host not On after decommissioning power cycle; powering on"
            );
            host_power_control(&bmc, host, ResetType::On, ctx)
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to power on host after decommissioning power cycle: {error}"
                    ))
                })?;
            Ok(StateHandlerOutcome::wait(format!(
                "waiting for {host_id} to power on after decommissioning power cycle; current power state: {power_state}",
                host_id = host.id,
                power_state = power_state_name(power_state),
            )))
        }
    }
}

pub(super) async fn handle_waiting_for_oob_dhcp_acknowledgement(
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let oob_mac_addresses = all_oob_interface_mac_addresses(state, ctx).await?;
    let pending_macs = pending_dhcp_acknowledgement_macs(oob_mac_addresses, ctx).await?;
    if !pending_macs.is_empty() {
        return Ok(StateHandlerOutcome::wait(format!(
            "waiting for OOB DHCP suppression acknowledgement: {}",
            pending_macs.iter().join(", ")
        )));
    }

    Ok(StateHandlerOutcome::transition(
        ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::FactoryResettingBmcs {
                completed: HashSet::new(),
            },
        },
    ))
}

pub(super) async fn handle_factory_resetting_bmcs(
    completed: &HashSet<MachineId>,
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    if !completed.contains(&state.host_snapshot.id) {
        factory_reset_bmc(&state.host_snapshot, completed, state, ctx).await
    } else if let Some(dpu) = state
        .dpu_snapshots
        .iter()
        .find(|dpu| !completed.contains(&dpu.id))
    {
        factory_reset_bmc(dpu, completed, state, ctx).await
    } else {
        Ok(StateHandlerOutcome::transition(
            ManagedHostState::Decommissioning {
                decommissioning_state: DecommissioningState::WaitingForBmcDhcpAcknowledgement,
            },
        ))
    }
}

async fn factory_reset_bmc(
    machine: &Machine<impl MachineIdSubtypeTrait>,
    completed: &HashSet<MachineId>,
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let mac = bmc_mac_address(machine)?;
    let host_id = state.host_snapshot.id;
    if db::bmc_suppression::find(
        &ctx.services.db_pool,
        mac,
        BmcSuppressionSubsystem::Dhcp,
        BmcSuppressionSource::Decommissioning,
    )
    .await?
    .is_some()
    {
        let mut txn = ctx
            .services
            .db_pool
            .txn_begin()
            .await
            .map_err(StateHandlerError::from_transaction)?;
        // If there is a suppression present for a BMC not marked complete, that means
        // we couldn't verify the factory reset request went through. Delete the
        // suppression so we can retry.
        db::bmc_suppression::delete(
            &mut txn,
            mac,
            BmcSuppressionSubsystem::Dhcp,
            BmcSuppressionSource::Decommissioning,
        )
        .await?;
        // Trigger a DHCP server restart to clear its cache and restore DHCP for this BMC.
        db::machine_interface::record_deletion(&mut txn).await?;
        return Ok(StateHandlerOutcome::wait_and_requeue(format!(
            "restoring DHCP after an unresolved factory reset for BMC {}",
            machine.id
        ))
        .with_txn(txn));
    }
    // Connect first to ensure BMC is reachable before suppressing DHCP.
    let bmc = ctx.services.connect_bmc(machine).await?;
    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    db::bmc_suppression::upsert(
        &mut txn,
        &NewBmcSuppression {
            bmc_mac_address: mac,
            subsystem: BmcSuppressionSubsystem::Dhcp,
            source: BmcSuppressionSource::Decommissioning,
            reason: format!("managed host {host_id} is being decommissioned; suppressing BMC DHCP"),
        },
    )
    .await?;
    // Trigger a DHCP server restart to clear its cache so it honors the new suppression.
    db::machine_interface::record_deletion(&mut txn).await?;
    txn.commit()
        .await
        .map_err(StateHandlerError::from_transaction)?;

    reset_bmc_to_factory_defaults(&bmc)
        .await
        .map_err(|error| super::platform_error("bmc_reset_to_defaults", error))?;

    let mut completed = completed.clone();
    completed.insert(machine.id.into());
    Ok(StateHandlerOutcome::transition(
        ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::FactoryResettingBmcs { completed },
        },
    ))
}

pub(super) async fn handle_waiting_for_bmc_dhcp_acknowledgement(
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let pending_macs = pending_dhcp_acknowledgement_macs(bmc_mac_addresses(state)?, ctx).await?;
    if !pending_macs.is_empty() {
        return Ok(StateHandlerOutcome::wait(format!(
            "waiting for BMC DHCP suppression acknowledgement after factory reset: {}",
            pending_macs.iter().join(", ")
        )));
    }

    Ok(StateHandlerOutcome::transition(
        ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::DeletingManagedCredentials,
        },
    ))
}

pub(super) async fn handle_deleting_managed_credentials(
    state: &ManagedHostStateSnapshot,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
) -> Result<StateHandlerOutcome<ManagedHostState>, StateHandlerError> {
    let mut rotation_cleanups = Vec::new();
    delete_managed_credentials(&state.host_snapshot, ctx, &mut rotation_cleanups).await?;
    for dpu in &state.dpu_snapshots {
        delete_managed_credentials(dpu, ctx, &mut rotation_cleanups).await?;
    }

    // NIC lockdown_ikm rows are keyed by the card's NIC MAC, not a BMC MAC,
    // so the per-machine loop above never reaches them.
    for interface in state
        .dpa_interface_snapshots
        .iter()
        .filter(|iface| iface.interface_type == DpaInterfaceType::Svpc)
    {
        rotation_cleanups.push((
            interface.mac_address,
            db::credential_rotation::CredentialRotationType::LockdownIkm,
        ));
    }

    let mut txn = ctx
        .services
        .db_pool
        .txn_begin()
        .await
        .map_err(StateHandlerError::from_transaction)?;
    for (bmc_mac_address, credential_type) in rotation_cleanups {
        db::credential_rotation::delete_device_converged(
            &mut txn,
            bmc_mac_address,
            credential_type,
        )
        .await?;
    }

    Ok(
        StateHandlerOutcome::transition(ManagedHostState::Decommissioning {
            decommissioning_state: DecommissioningState::Decommissioned,
        })
        .with_txn(txn),
    )
}

async fn delete_managed_credentials(
    machine: &Machine<impl MachineIdSubtypeTrait>,
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    rotation_cleanups: &mut Vec<(
        mac_address::MacAddress,
        db::credential_rotation::CredentialRotationType,
    )>,
) -> Result<(), StateHandlerError> {
    let bmc_mac_address = bmc_mac_address(machine)?;
    ctx.services
        .credential_manager
        .delete_credentials(&CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
        })
        .await
        .map_err(|error| {
            StateHandlerError::GenericError(eyre::eyre!(
                "failed to delete managed BMC credentials for {}: {error}",
                machine.id
            ))
        })?;
    rotation_cleanups.push((
        bmc_mac_address,
        db::credential_rotation::CredentialRotationType::Bmc,
    ));

    if machine.id.is_dpu() {
        for credential_key in [
            CredentialKey::DpuSsh {
                machine_id: machine.id.into(),
            },
            CredentialKey::DpuHbn {
                machine_id: machine.id.into(),
            },
        ] {
            ctx.services
                .credential_manager
                .delete_credentials(&credential_key)
                .await
                .map_err(|error| {
                    StateHandlerError::GenericError(eyre::eyre!(
                        "failed to delete managed credential for DPU {}: {error}",
                        machine.id
                    ))
                })?;
        }
        rotation_cleanups.push((
            bmc_mac_address,
            db::credential_rotation::CredentialRotationType::DpuUefi,
        ));
    } else {
        rotation_cleanups.push((
            bmc_mac_address,
            db::credential_rotation::CredentialRotationType::HostUefi,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use serde_json::{Value, json};

    use super::*;

    const TASKS_COLLECTION: &str = "/redfish/v1/TaskService/Tasks";

    fn task(id: &str, state: &str, method: &str, action: &str, body: Value) -> Arc<Task> {
        Arc::new(
            serde_json::from_value(json!({
                "@odata.id": format!("{TASKS_COLLECTION}/{id}"),
                "@odata.type": "#Task.v1_4_3.Task",
                "Id": id,
                "Name": id,
                "TaskState": state,
                "Payload": {
                    "HttpOperation": method,
                    "TargetUri": action,
                    "JsonBody": body.to_string(),
                },
            }))
            .unwrap(),
        )
    }

    fn install_body() -> Value {
        json!({"ImageURI": VANILLA_BFB_IMAGE_URI, "Targets": [DPU_OS_TARGET]})
    }

    #[test]
    fn vanilla_bfb_install_matches_the_captured_request() {
        let mut other_image = install_body();
        other_image["ImageURI"] =
            json!("carbide-pxe.other//public/blobs/internal/aarch64/preingestion.bfb");
        let mut other_target = install_body();
        other_target["Targets"] = json!(["redfish/v1/UpdateService/FirmwareInventory/BMC"]);
        let mut extra_target = install_body();
        extra_target["Targets"] = json!([
            DPU_OS_TARGET,
            "redfish/v1/UpdateService/FirmwareInventory/BMC"
        ]);
        value_scenarios!(run = |(method, action, body)| {
            is_vanilla_bfb_install(&task("install", "Running", method, action, body)).unwrap()
        };
            "exact request" { ("POST", SIMPLE_UPDATE_ACTION, install_body()) => true }
            "different method" { ("PATCH", SIMPLE_UPDATE_ACTION, install_body()) => false }
            "different action" {
                ("POST", "/redfish/v1/UpdateService/upload", install_body()) => false
            }
            "different image" { ("POST", SIMPLE_UPDATE_ACTION, other_image) => false }
            "different target" { ("POST", SIMPLE_UPDATE_ACTION, other_target) => false }
            "additional target" { ("POST", SIMPLE_UPDATE_ACTION, extra_target) => false }
        );
    }

    #[test]
    fn vanilla_bfb_selection_prefers_active_then_collection_order() {
        let install = |id, state| task(id, state, "POST", SIMPLE_UPDATE_ACTION, install_body());
        let history = [
            install("failed", "Exception"),
            install("completed-z", "Completed"),
            install("completed-a", "Completed"),
        ];
        let active = [
            task(
                "unrelated",
                "Running",
                "PATCH",
                SIMPLE_UPDATE_ACTION,
                install_body(),
            ),
            install("running-z", "Running"),
            install("running-a", "Running"),
        ];
        value_scenarios!(
            run = |tasks: Vec<Arc<Task>>| {
                select_vanilla_bfb_install(&tasks)
                    .unwrap()
                    .map(|task| task.id.clone())
            };
            "active beats earlier completed" {
                [&history[..], &active[..]].concat() => Some("running-z".to_owned())
            }
            "completed fallback" {
                history.to_vec() => Some("completed-z".to_owned())
            }
        );
    }

    #[test]
    fn bfb_install_log_verification_is_attempt_scoped() {
        let previous = "INFO[MISC]: Ubuntu installation finished\nINFO[MISC]: DPU is ready\n";
        let offset = previous.len() as u64;
        let cases = [
            (
                "current install and first boot",
                format!("{previous}INFO[MISC]: Ubuntu installation finished\nINFO[MISC]: Linux up\nINFO[MISC]: DPU is ready\n"),
                offset,
                BfbInstallLogStatus::Complete,
            ),
            (
                "legacy installer marker",
                "INFO[MISC]: Installation finished\nINFO[MISC]: DPU is ready\n".to_string(),
                0,
                BfbInstallLogStatus::Complete,
            ),
            (
                "previous OS reports ready after failed install",
                format!("{previous}Failed to access target device: /dev/vda\nINFO[MISC]: DPU is ready\n"),
                offset,
                BfbInstallLogStatus::Failed(
                    "the installer reported \"Failed to access target device\"".to_string(),
                ),
            ),
            (
                "only historical success",
                previous.to_string(),
                offset,
                BfbInstallLogStatus::Pending,
            ),
            (
                "no first boot yet",
                "INFO[MISC]: Ubuntu installation finished\n".to_string(),
                0,
                BfbInstallLogStatus::Pending,
            ),
            (
                "ready must follow install",
                "INFO[MISC]: DPU is ready\nINFO[MISC]: Ubuntu installation finished\n".to_string(),
                0,
                BfbInstallLogStatus::Pending,
            ),
            (
                "successful retry after failure",
                "Failed to access target device: /dev/vda\nINFO[MISC]: Ubuntu installation finished\nINFO[MISC]: DPU is ready\n".to_string(),
                0,
                BfbInstallLogStatus::Complete,
            ),
            (
                "failed retry after earlier success",
                "INFO[MISC]: Ubuntu installation finished\nINFO[MISC]: Ubuntu installation started\nFailed to access target device: /dev/vda\nINFO[MISC]: DPU is ready\n".to_string(),
                0,
                BfbInstallLogStatus::Failed(
                    "the installer reported \"Failed to access target device\"".to_string(),
                ),
            ),
            (
                "empty log",
                String::new(),
                0,
                BfbInstallLogStatus::Pending,
            ),
        ];
        for (name, log, offset, expected) in cases {
            let cursor = new_console_log_cursor(&log[..offset as usize]);
            assert_eq!(
                verify_bfb_install_log(&log, &cursor).unwrap(),
                expected,
                "{name}"
            );
        }

        let mut truncated = new_console_log_cursor("");
        truncated.offset = 6;
        assert!(verify_bfb_install_log("short", &truncated).is_err());

        let rotated = new_console_log_cursor(previous);
        assert!(
            verify_bfb_install_log(
                &format!("a different and much longer log generation{previous}"),
                &rotated
            )
            .is_err()
        );
    }

    #[test]
    fn legacy_bfb_states_have_no_verification_baseline() {
        let waiting_for_task: DeconfiguringDpuState = serde_json::from_value(json!({
            "state": "waitforinstallcomplete",
            "task_id": "0",
        }))
        .unwrap();
        assert_eq!(
            waiting_for_task,
            DeconfiguringDpuState::WaitForInstallComplete {
                task_id: "0".to_string(),
                console_log_cursor: None,
            }
        );
        assert!(serde_json::to_value(&waiting_for_task).unwrap()["console_log_cursor"].is_null());

        let waiting_for_boot: DeconfiguringDpuState = serde_json::from_value(json!({
            "state": "waitingforbootafterbfbinstall",
        }))
        .unwrap();
        assert_eq!(
            waiting_for_boot,
            DeconfiguringDpuState::WaitingForBootAfterBfbInstall {
                console_log_cursor: None,
            }
        );
    }
}
