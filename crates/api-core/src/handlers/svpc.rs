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

use std::borrow::Cow;

use ::rpc::protos::mlx_device as mlx_device_pb;
use carbide_host_support::dpa_cmds::{DpaCommand, DpaDeviceCommand, OpCode};
use carbide_libmlx_model::firmware::operation::{FirmwareOperation, FirmwareOperationState};
use carbide_uuid::machine::HostMachineId;
use db::dpa_interface;
use eyre::eyre;
use libmlx::device::report::MlxDeviceReport;
use libmlx::profile::serialization::SerializableProfile;
use mac_address::MacAddress;
use model::dpa_interface::{
    DpaInterface, DpaInterfaceControllerState, DpaInterfaceType, DpaLockMode, DpaSearchConfig,
    NewDpaInterface,
};
use rpc::forge_agent_control_response as fac;
use rpc::forge_agent_control_response::MlxDeviceAction;
use rpc::protos::mlx_device::MlxDeviceInfo;
use tonic::{Request, Response, Status};

use super::mlx_device_report;
use crate::api::{Api, log_request_data};
use crate::machine_update_manager::metrics::{
    FirmwareUpdatePhase, FirmwareUpdateProgress, FirmwareUpdateTarget,
};
use crate::{CarbideError, CarbideResult};

#[cfg(test)]
tokio::task_local! {
    /// Let this poll's test change the prepared batch before Core checks it for delivery.
    pub(crate) static SVPC_HANDOUT_PREPARED: std::sync::Arc<tokio::sync::Barrier>;
}

/// Build the per-card Scout commands for tenant provisioning, idle lockdown
/// rotation, or decommissioning. The host can transition while Core derives keys.
pub(super) async fn process_scout_req(
    api: &Api,
    machine_id: HostMachineId,
    host_version: config_version::ConfigVersion,
    authorize_handout: impl Fn() -> CarbideResult<()>,
) -> CarbideResult<fac::Action> {
    if !api.runtime_config.is_ewethers_enabled() || !api.runtime_config.is_svpc_enabled() {
        tracing::info!(
            "DPA is not enabled or SVPC is not enabled, skipping SVPC process_scout_req"
        );
        return Ok(fac::Action::noop());
    }

    let dpa_search_config = DpaSearchConfig {
        only_svpc: true,
        only_astra: false,
    };

    let dpa_snapshots = db::dpa_interface::find_by_machine_id(
        &api.database_connection,
        machine_id,
        dpa_search_config,
    )
    .await?;

    if dpa_snapshots.is_empty() {
        tracing::error!(
            %machine_id,
            "No DPA snapshots found",
        );
        return Ok(fac::Action::noop());
    }

    // Lock and unlock commands carry a derived device key even when the batch
    // has no firmware update. Check the caller before looking up credentials.
    let includes_key = dpa_snapshots.iter().any(|card| {
        matches!(
            card.controller_state.value,
            DpaInterfaceControllerState::Locking
                | DpaInterfaceControllerState::Unlocking
                | DpaInterfaceControllerState::RotateKeyLocking
                | DpaInterfaceControllerState::RotateKeyUnlocking
        )
    });
    if includes_key {
        authorize_handout()?;
    }

    // Whether a tenant-allocation lock this pass should migrate the card to the
    // site-wide target. It is host-scoped (the same for every card) and needed
    // only if some card actually reaches `Locking`, so it is resolved lazily and
    // cached here -- at most one read per pass, and none when no card locks.
    let mut rotate_lockdown_key: Option<bool> = None;

    let mut device_actions = Vec::new();
    let mut prepared = Vec::new();
    let mut firmware_writes = Vec::new();
    let mut lock_versions = Vec::new();

    for sn in &dpa_snapshots {
        let cstate = &sn.controller_state.value;
        let pci_name = &sn.pci_name;

        if sn.interface_type != DpaInterfaceType::Svpc {
            tracing::error!(
                %machine_id, %pci_name,
                "interface type is not Svpc, skipping"
            );
            continue;
        }

        let mut lock_version = None;
        let dpa_cmd = match cstate {
            DpaInterfaceControllerState::Provisioning
            | DpaInterfaceControllerState::Ready
            | DpaInterfaceControllerState::Assigned => continue, // We are in the Assigned state, so we don't need to do anything

            DpaInterfaceControllerState::Unlocking => {
                build_unlock_command(api, sn, machine_id, pci_name).await?
            }
            DpaInterfaceControllerState::ApplyFirmware => {
                build_apply_firmware_command(api, sn, machine_id, pci_name)
            }
            DpaInterfaceControllerState::ApplyProfile => {
                build_apply_profile_command(api, sn, machine_id, pci_name)?
            }
            DpaInterfaceControllerState::RotateKeyUnlocking => {
                build_unlock_command(api, sn, machine_id, pci_name).await?
            }
            DpaInterfaceControllerState::Locking
            | DpaInterfaceControllerState::RotateKeyLocking => {
                // Tenant-free rotation already committed to migrating when it unlocked.
                // Tenant allocation migrates only when the host or site requested it.
                let migrate = if matches!(cstate, DpaInterfaceControllerState::RotateKeyLocking) {
                    true
                } else if let Some(rotate) = rotate_lockdown_key {
                    rotate
                } else {
                    let rotate = resolve_rotate_lockdown_key(api, machine_id).await?;
                    rotate_lockdown_key = Some(rotate);
                    rotate
                };
                let version = resolve_lock_ikm_version(api, sn.mac_address, migrate).await?;
                lock_version = Some(version);
                build_lock_command(api, sn, version).await?
            }
        };

        let firmware = match &dpa_cmd.op {
            OpCode::ApplyFirmware {
                profile: Some(profile),
                ..
            } => Some(profile.firmware_spec.clone()),
            _ => None,
        };
        match MlxDeviceAction::try_from(DpaDeviceCommand {
            pci_name: pci_name.clone(),
            command: dpa_cmd,
        }) {
            Ok(action) => {
                if let Some(firmware) = firmware {
                    firmware_writes.push((firmware, sn));
                }
                if let Some(version) = lock_version {
                    lock_versions.push((sn, version));
                }
                prepared.push(sn);
                device_actions.push(action);
            }
            Err(e) => {
                // Would only happen if the op is an ApplyProfile command with invalid YAML
                tracing::error!(
                    error = %e,
                    "Failed to encode DPA command",
                );
            }
        }
    }

    if !includes_key && !firmware_writes.is_empty() {
        authorize_handout()?;
    }
    if !firmware_writes.is_empty() || !lock_versions.is_empty() {
        // Preparing the batch can involve credential lookups. Recheck the
        // host state after those reads, immediately before handing it to Scout.
        #[cfg(test)]
        if let Ok(gate) = SVPC_HANDOUT_PREPARED.try_with(Clone::clone) {
            gate.wait().await;
            gate.wait().await;
        }
        let mut txn = api.txn_begin().await?;
        db::limit_scout_lock_wait(&mut txn).await?;
        match db::machine::lock_controller_state(&mut txn, &machine_id, host_version).await {
            Ok(db::ConditionalWrite::Applied(())) => {}
            Ok(db::ConditionalWrite::NotApplied(_)) => {
                txn.rollback().await?;
                return Ok(fac::Action::retry());
            }
            Err(error) if error.is_lock_not_available() => {
                txn.rollback().await?;
                return Ok(fac::Action::retry());
            }
            Err(error) => return Err(error.into()),
        }
        let cards_current = match db::dpa_interface::try_lock_svpc_handout(
            txn.as_pgconn(),
            machine_id,
            &mut prepared,
        )
        .await
        {
            Ok(current) => current,
            Err(error) if error.is_lock_not_available() => false,
            Err(error) => return Err(error.into()),
        };
        if !cards_current {
            tracing::debug!(%machine_id, "SVPC card changed or is busy; retrying on the next poll");
            txn.rollback().await?;
            return Ok(fac::Action::retry());
        }
        // An operator can clear the host force flag without advancing the
        // controller revision. A staged key still wins, but a fresh tenant
        // lock must use the policy in effect when this batch is handed out.
        let policy_changed = if let Some(prepared) = rotate_lockdown_key
            && !api.runtime_config.nic_lockdown_ikm_rotation_enabled
        {
            db::machine::get_lockdown_ikm_credential_rotation_requested(txn.as_pgconn(), machine_id)
                .await?
                != prepared
        } else {
            false
        };
        // Stage each IKM with its matching DPA revision. Sorting also gives
        // concurrent first-lock inserts for a shared MAC a consistent order.
        lock_versions.sort_unstable_by_key(|(card, _)| card.mac_address.bytes());
        for (card, version) in &lock_versions {
            match db::credential_rotation::try_stage_lockdown_ikm(
                txn.as_pgconn(),
                card.mac_address,
                *version,
                |confirmed_version| {
                    let idle_rotation = card.controller_state.value
                        == DpaInterfaceControllerState::RotateKeyLocking;
                    if !idle_rotation && policy_changed {
                        return false;
                    }
                    // Another host can confirm a newer key for this MAC during
                    // preparation. Migration may advance the key, never rewind it.
                    if idle_rotation || rotate_lockdown_key == Some(true) {
                        confirmed_version.is_none_or(|current| current <= *version)
                    } else {
                        confirmed_version
                            .unwrap_or(crate::dpa::lockdown::SEED_LOCKDOWN_IKM_VERSION as i32)
                            == *version
                    }
                },
            )
            .await
            {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) if error.is_lock_not_available() => {}
                Err(error) => return Err(error.into()),
            }
            tracing::debug!(%machine_id, pci_name = %card.pci_name, "SVPC lockdown key changed or is busy; retrying on the next poll");
            txn.rollback().await?;
            return Ok(fac::Action::retry());
        }
        if !firmware_writes.is_empty() {
            db::nic_firmware::baseline::update(&mut txn, machine_id, |baseline| {
                for (firmware, _) in &firmware_writes {
                    baseline.record_svpc_write(firmware);
                }
            })
            .await?;
        }
        txn.commit().await?;

        for (card, version) in lock_versions {
            tracing::info!(%machine_id, pci_name = %card.pci_name, ikm_version = version, "Locking DPA");
        }
        for (firmware, card) in firmware_writes {
            let observed = card
                .device_info
                .as_ref()
                .and_then(|device| device.fw_version_current.as_deref());
            api.instrumentation.emit(FirmwareUpdateProgress {
                target: FirmwareUpdateTarget::SuperNic,
                phase: FirmwareUpdatePhase::Started,
                machine_id,
                detail: format!(
                    "pci_name={} part_number={} psid={} observed_fw_version={observed:?} expected_fw_version={}",
                    card.pci_name, firmware.part_number, firmware.psid, firmware.version
                ),
            });
        }
    }

    Ok(fac::Action::MlxAction(fac::MlxAction { device_actions }))
}

/// Decide whether a tenant-allocation lock should migrate the host's cards to
/// the site-wide lockdown IKM target this pass.
///
/// The site-wide `nic_lockdown_ikm_rotation_enabled` gate is the lazy-migration
/// switch: when on, cards migrate to the new IKM as tenants cycle. The per-host
/// `lockdown_ikm_credential_rotation_requested` force flag overrides it so an
/// operator can converge a single host while the site-wide gate is still off.
///
/// The gate is checked first so the host-scoped DB read is skipped whenever the
/// gate is on (the answer is already `true`); the force flag is only consulted
/// when the gate is off.
async fn resolve_rotate_lockdown_key(api: &Api, machine_id: HostMachineId) -> CarbideResult<bool> {
    if api.runtime_config.nic_lockdown_ikm_rotation_enabled {
        return Ok(true);
    }
    Ok(db::machine::get_lockdown_ikm_credential_rotation_requested(
        &api.database_connection,
        machine_id,
    )
    .await?)
}

/// Resolve the lockdown IKM version to *lock* a card under.
///
/// An in-flight lock takes precedence over either branch below: if a lock is
/// already staged (`rotating_to_version` set), we re-derive that exact version.
/// A card's physical lock version is frozen once it locks -- it cannot change
/// without an unlock first -- and dpa-manager's `handle_locking` promotes
/// whatever `rotating_to_version` holds when the card reports Locked (it checks
/// lockmode, never the version). Re-reading the site-wide target or the card's
/// last-confirmed `current_version` on a later reconciliation could overwrite the
/// staged marker and record a convergence version the hardware was never on --
/// e.g. if the migration decision flips between staging the lock and observing
/// it. This mirrors the unlock path, which already prefers `rotating_to_version`.
///
/// When no lock is in flight, the version is chosen by `migrate_to_target`. The
/// caller owns that decision, so this resolver is shared by both lock paths:
///
/// - The tenant-allocation `Locking` passes `force || nic_lockdown_ikm_rotation_enabled`.
///   The site-wide flag is the lazy-migration gate (cards migrate to the new IKM
///   as tenants cycle); the per-host force flag overrides it so an operator can
///   converge one host even while the site-wide gate is off.
/// - The idle `RotateKeyLocking` passes `true` unconditionally: entering that
///   state is itself the commitment to migrate (the unlock phase already NULLed
///   `current_version`), so it must resolve to the target regardless of the flag
///   -- otherwise a mid-rekey kill-switch flip would fall through to the seed and
///   silently downgrade the card.
///
/// When `migrate_to_target` is false, the version is the card's own current
/// tracked version, so a staged `RotateCredential(lockdown_ikm)` target does not
/// migrate any card until the deliberate cutover flip, and an already-migrated
/// card re-locks at the version it is on rather than being reverted.
///
/// The two branches resolve their fallback differently on purpose. The site-wide
/// `lockdown_ikm` target row is seeded for every site by the backfill migration
/// (and by `set_initial_target_version` on the first `RotateCredential`), so a
/// missing target returns `MissingSitewideRotationTarget`. A per-card row is
/// created lazily on first lock and only backfilled for already-locked cards,
/// so a card with no row / no tracked version falls back to the seed version.
async fn resolve_lock_ikm_version(
    api: &Api,
    mac: MacAddress,
    migrate_to_target: bool,
) -> CarbideResult<i32> {
    // An in-flight lock wins over both branches: re-derive the staged version so
    // a later reconciliation cannot overwrite it (see the doc comment).
    let device_state = db::credential_rotation::device_rotation_operation_state(
        &api.database_connection,
        db::credential_rotation::CredentialRotationType::LockdownIkm,
        mac,
    )
    .await?;
    if let Some(in_flight) = device_state.as_ref().and_then(|s| s.rotating_to_version) {
        return Ok(in_flight);
    }

    // Versions stay DB-native `i32` throughout this handler (Postgres has no
    // unsigned int); the sole `u32` conversion happens once at the derivation
    // boundary (`ikm_version_u32` -> `build_supernic_lockdown_key`).
    let version = if migrate_to_target {
        db::credential_rotation::current_target_version(
            &api.database_connection,
            db::credential_rotation::CredentialRotationType::LockdownIkm,
        )
        .await?
        .ok_or(db::DatabaseError::MissingSitewideRotationTarget(
            db::credential_rotation::CredentialRotationType::LockdownIkm,
        ))?
    } else {
        device_state
            .and_then(|s| s.current_version)
            .unwrap_or(crate::dpa::lockdown::SEED_LOCKDOWN_IKM_VERSION as i32)
    };
    Ok(version)
}

/// Resolve the lockdown IKM version to *unlock* a card with: the version it is
/// actually locked under. That is the in-flight `rotating_to_version` if a lock
/// is mid-flight (a crash window where the card may already be physically locked
/// under it), otherwise the last-confirmed `current_version`, otherwise the seed
/// version for a card with no tracked lock yet.
///
/// This is always version-aware, independent of `nic_lockdown_ikm_rotation_enabled`: a
/// card that already migrated to a newer IKM must be unlocked with that IKM, or
/// it would be bricked. Because the assignment cycle always unlocks a card
/// before re-locking it, a locked card's version is always exactly this resolved
/// value, so a single key suffices.
async fn resolve_unlock_ikm_version(api: &Api, mac: MacAddress) -> CarbideResult<i32> {
    // DB-native `i32`; converted to `u32` once via `ikm_version_u32` at the
    // derivation call. No row / no tracked version falls back to the seed.
    let version = db::credential_rotation::device_rotation_operation_state(
        &api.database_connection,
        db::credential_rotation::CredentialRotationType::LockdownIkm,
        mac,
    )
    .await?
    .and_then(|s| s.rotating_to_version.or(s.current_version))
    .unwrap_or(crate::dpa::lockdown::SEED_LOCKDOWN_IKM_VERSION as i32);
    Ok(version)
}

/// Build and return a command to unlock the DPA.
async fn build_unlock_command(
    api: &Api,
    sn: &DpaInterface,
    machine_id: HostMachineId,
    pci_name: &str,
) -> CarbideResult<DpaCommand<'static>> {
    // DB-native `i32`; converted to the `u32` the derivation layer uses. The
    // rotation columns carry a non-negative CHECK, so a negative here is a
    // corrupted invariant, surfaced rather than silently wrapped.
    let version = resolve_unlock_ikm_version(api, sn.mac_address).await?;
    let ikm_version = u32::try_from(version).map_err(|e| CarbideError::Internal {
        message: format!(
            "lockdown IKM unlock version {version} is negative for DPA {pci_name}: {e}"
        ),
    })?;

    let key = crate::dpa::lockdown::build_supernic_lockdown_key(
        &api.database_connection,
        sn.id,
        &*api.credential_manager,
        ikm_version,
    )
    .await
    .map_err(|e| {
        CarbideError::GenericErrorFromReport(eyre!(
            "failed to build unlock key for DPA {pci_name}: {e}"
        ))
    })?;

    tracing::info!(%machine_id, %pci_name, ikm_version, "Unlocking DPA");

    // The unlock flow does not record convergence, so the derived IKM version is
    // not persisted here.
    Ok(DpaCommand {
        op: OpCode::Unlock { key },
    })
}

/// Build and return a command to apply firmware to the DPA.
fn build_apply_firmware_command<'a>(
    api: &'a Api,
    sn: &DpaInterface,
    machine_id: HostMachineId,
    pci_name: &str,
) -> DpaCommand<'a> {
    // Look up a FirmwareFlasherProfile for the device's PN:PSID
    // from the runtime config. If a profile exists and the device
    // is already at the target version, skip. Otherwise pass the
    // profile down to scout.
    let profile = (|| {
        let Some(device_info) = &sn.device_info else {
            tracing::warn!(
                %machine_id, %pci_name,
                "no device_info available, skipping firmware application"
            );
            return None;
        };

        let (Some(part_number), Some(psid)) = (&device_info.part_number, &device_info.psid) else {
            tracing::warn!(
                %machine_id, %pci_name,
                "device_info missing part_number and/or psid, skipping firmware"
            );
            return None;
        };

        let Some(fw_profile) = api
            .runtime_config
            .get_supernic_firmware_profile(part_number, psid)
        else {
            tracing::info!(
                %machine_id, %pci_name, %part_number, %psid,
                "no firmware profile found, skipping"
            );
            return None;
        };

        if device_info.fw_version_current.as_deref()
            == Some(fw_profile.firmware_spec.version.as_str())
        {
            tracing::info!(
                %machine_id, %pci_name, %part_number, %psid,
                observed_firmware_version = ?device_info.fw_version_current,
                expected_firmware_version = %fw_profile.firmware_spec.version,
                "firmware already at target version, skipping"
            );
            return None;
        }

        Some(Cow::Borrowed(fw_profile))
    })();

    tracing::info!(%machine_id, %pci_name, "ApplyFirmware");
    DpaCommand {
        op: OpCode::ApplyFirmware {
            profile: profile.map(Box::new),
            operation_id: sn.firmware_operation_id(),
        },
    }
}

// build_apply_profile_command takes a target DpaInterface
// and looks to see if an mlxconfig_profile name has been
// configured for it. If not, then we'll return None, which
// will make its way to scout, signaling that it just needs
// to do a simple reset of mlxconfig parameters. If a name
// HAS been set, then we will attempt to look it up in the
// runtime config, and then serialize the values to populate
// in the DpaCommand and send them down to the device.
//
// If a profile name is configured but cannot be resolved or
// serialized, this returns an error — we must not send a None
// to scout, as that would reset the card to factory defaults
// without applying the intended profile.
/// Build and return a command to apply a profile to the DPA.
fn build_apply_profile_command(
    api: &Api,
    interface: &DpaInterface,
    machine_id: HostMachineId,
    pci_name: &str,
) -> CarbideResult<DpaCommand<'static>> {
    let Some(profile_name) = &interface.mlxconfig_profile else {
        tracing::info!(
            %machine_id, %pci_name,
            "no mlxconfig_profile assigned, reset only"
        );
        return Ok(DpaCommand {
            op: OpCode::ApplyProfile {
                serialized_profile: None,
            },
        });
    };

    let mlxconfig_profile = api
        .runtime_config
        .get_mlxconfig_profile(profile_name)
        .ok_or_else(|| {
            tracing::error!(
                %machine_id, %pci_name, %profile_name,
                "mlxconfig_profile not found in config"
            );
            CarbideError::NotFoundError {
                kind: "mlxconfig_profile",
                id: profile_name.clone(),
            }
        })?;

    let serialized_profile = SerializableProfile::from_profile(mlxconfig_profile).map_err(|e| {
        tracing::error!(
            %machine_id, %pci_name, %profile_name,
            error = %e,
            "failed to serialize mlxconfig profile"
        );
        CarbideError::Internal {
            message: format!("failed to serialize mlxconfig_profile '{profile_name}': {e}"),
        }
    })?;

    tracing::info!(%machine_id, %pci_name, %profile_name, "ApplyProfile");

    Ok(DpaCommand {
        op: OpCode::ApplyProfile {
            serialized_profile: Some(serialized_profile),
        },
    })
}

/// Derive the key before opening the transaction that authorizes the Scout batch.
async fn build_lock_command(
    api: &Api,
    sn: &DpaInterface,
    target_version: i32,
) -> CarbideResult<DpaCommand<'static>> {
    let pci_name = &sn.pci_name;
    let ikm_version = u32::try_from(target_version).map_err(|e| CarbideError::Internal {
        message: format!(
            "lockdown IKM lock version {target_version} is negative for DPA {pci_name}: {e}"
        ),
    })?;

    let key = crate::dpa::lockdown::build_supernic_lockdown_key(
        &api.database_connection,
        sn.id,
        &*api.credential_manager,
        ikm_version,
    )
    .await
    .map_err(|e| {
        CarbideError::GenericErrorFromReport(eyre!(
            "failed to build lock key for DPA {pci_name}: {e}"
        ))
    })?;

    Ok(DpaCommand {
        op: OpCode::Lock { key },
    })
}

/// The scout is sending us an mlx observation report. The report will
/// consist of a vector of observations, one for each mlx device.
/// Based on what is being reported, we update the card_state of the
/// corresponding DB entry. This update is noticed by the DPA statecontroller
/// and will cause it to advance to the next state.
async fn process_mlx_observation(
    api: &Api,
    request: tonic::Request<mlx_device_pb::PublishMlxObservationReportRequest>,
) -> CarbideResult<()> {
    // Prepare our txn to grab the dpa interfaces from the DB
    let mut txn = api.txn_begin().await?;

    let req = request.into_inner();

    let Some(rep) = req.report else {
        tracing::error!("MLX observation request is missing its report");
        return Err(CarbideError::GenericErrorFromReport(eyre!(
            "process_mlx_observation without report req: {:#?}",
            req
        )));
    };

    let Some(machine_id) = rep.machine_id else {
        tracing::error!(
            observation_count = rep.observations.len(),
            "MLX device report is missing its machine ID",
        );
        return Err(CarbideError::GenericErrorFromReport(eyre!(
            "process_mlx_observation without machine_id report: {:#?}",
            rep
        )));
    };

    // The row locks cover both the read and every dependent write. Each later
    // observation also merges into this request's accumulated state, not the
    // snapshot from before its preceding observations were applied.
    let mut dpa_snapshots = db::dpa_interface::find_svpc_by_machine_id_for_update(
        &mut txn,
        machine_id.try_into().map_err(|error| {
            CarbideError::InvalidArgument(format!("invalid host machine ID: {error}"))
        })?,
    )
    .await?;

    if dpa_snapshots.is_empty() {
        tracing::error!(
            %machine_id,
            "No DPA snapshots found",
        );
        return Err(CarbideError::GenericErrorFromReport(eyre!(
            "process_mlx_observation no dpa snapshots for machine: {:#?}",
            machine_id
        )));
    }

    if rep.observations.is_empty() {
        tracing::error!(
            %machine_id,
            observation_count = rep.observations.len(),
            "MLX device report contains no observations",
        );
        return Err(CarbideError::GenericErrorFromReport(eyre!(
            "process_mlx_observation no observations in report: {:#?}",
            rep
        )));
    }

    let mut firmware_attention_changes = Vec::new();
    for obs in rep.observations {
        // The operation ID identifies a card without a device query during a
        // burn. A stale receipt may still accompany useful device observations.
        let operation_index = obs.firmware_operation.as_ref().and_then(|operation| {
            dpa_snapshots
                .iter()
                .position(|dpa| dpa.firmware_operation_id() == operation.operation_id)
        });
        let dpa = if let Some(index) = operation_index {
            let dpa = &mut dpa_snapshots[index];
            // An operation can identify the card without a device query, but
            // supplied device info must agree before we merge lock/profile data.
            if let Some(devinfo) = obs.device_info.as_ref()
                && devinfo.base_mac.parse::<MacAddress>().ok() != Some(dpa.mac_address)
            {
                tracing::warn!(
                    %machine_id,
                    dpa_interface_id = %dpa.id,
                    expected_mac_address = %dpa.mac_address,
                    reported_mac_address = %devinfo.base_mac,
                    "ignoring MLX observation with conflicting card identities",
                );
                continue;
            }
            dpa
        } else {
            let Some(devinfo) = obs.device_info else {
                tracing::warn!(
                    %machine_id,
                    operation_id = ?obs.firmware_operation.as_ref().map(|operation| &operation.operation_id),
                    "MLX device observation has neither device info nor a matching firmware attempt",
                );
                continue;
            };
            match get_dpa_by_mac(&devinfo, &mut dpa_snapshots) {
                Ok(dpa) => dpa,
                Err(e) => {
                    tracing::error!(
                        pci_name = %devinfo.pci_name,
                        mac_address = %devinfo.base_mac,
                        error = %e,
                        "DPA interface not found",
                    );
                    continue;
                }
            }
        };

        if dpa.interface_type != DpaInterfaceType::Svpc {
            tracing::error!(
                dpa_interface_id = %dpa.id,
                %machine_id,
                pci_name = %dpa.pci_name,
                interface_type = ?dpa.interface_type,
                "DPA interface is not an SVPC interface; skipping",
            );
            continue;
        }

        let lock_status = match obs.lock_status.map(DpaLockMode::try_from).transpose() {
            Ok(status) => status,
            Err(error) => {
                tracing::error!(%error, "Failed to convert DPA lock status");
                continue;
            }
        };

        let expected_operation_id = dpa.firmware_operation_id();
        let is_applying_firmware =
            dpa.controller_state.value == DpaInterfaceControllerState::ApplyFirmware;
        let cstate = dpa.card_state.get_or_insert_default();

        // A new ApplyFirmware entry cannot inherit an earlier attempt's success.
        // Later card states retain the completed report for diagnostics.
        if is_applying_firmware
            && cstate
                .firmware_operation
                .as_ref()
                .is_some_and(|operation| operation.operation_id != expected_operation_id)
        {
            cstate.firmware_operation = None;
            cstate.firmware_report = None;
        }

        if let Some(lock_status) = lock_status {
            cstate.lockmode = Some(lock_status);
        }

        if obs.profile_name.is_some() {
            cstate.profile = obs.profile_name;
        }

        if obs.profile_synced.is_some() {
            cstate.profile_synced = obs.profile_synced;
        }

        if let Some(operation) = obs.firmware_operation {
            match FirmwareOperation::try_from(operation) {
                Ok(operation)
                    if is_applying_firmware && operation.operation_id == expected_operation_id =>
                {
                    let needs_attention = matches!(
                        operation.state,
                        FirmwareOperationState::Failed
                            | FirmwareOperationState::Interrupted
                            | FirmwareOperationState::ManualIntervention
                            | FirmwareOperationState::Canceled
                    ) || (operation.state
                        == FirmwareOperationState::Complete
                        && !operation.is_complete());
                    let unchanged = cstate.firmware_operation.as_ref().is_some_and(|previous| {
                        previous.operation_id == operation.operation_id
                            && previous.state == operation.state
                            && previous.phase == operation.phase
                            && previous.is_complete() == operation.is_complete()
                    });
                    if needs_attention && !unchanged {
                        firmware_attention_changes.push((dpa.id, operation.clone()));
                    }
                    // Older Core readers advance on `flashed` and `reset` alone,
                    // so a burn cannot imply completion before verification.
                    // Legacy `flashed` also covers completed no-work requests;
                    // the nested receipt keeps the actual burn result.
                    let mut legacy_report = operation.report.clone();
                    legacy_report.flashed = operation.is_complete();
                    cstate.firmware_report = Some(legacy_report);
                    cstate.firmware_operation = Some(operation);
                }
                Ok(operation) => tracing::warn!(
                    dpa_interface_id = %dpa.id,
                    operation_id = %operation.operation_id,
                    %expected_operation_id,
                    "ignoring firmware result from another controller-state entry"
                ),
                Err(error) => tracing::warn!(
                    dpa_interface_id = %dpa.id,
                    %error,
                    "ignoring invalid firmware receipt while retaining other observations"
                ),
            }
        } else if cstate.firmware_operation.is_none() {
            // Legacy reports remain useful until a correlated receipt exists.
            // They cannot replace its phase evidence or complete ApplyFirmware.
            if let Some(firmware_report) = obs.firmware_report {
                cstate.firmware_report = Some(firmware_report.into());
            }
        }

        // A failed statement aborts this transaction; do not acknowledge a
        // batch whose receipts were not committed.
        dpa_interface::update_card_state(&mut txn, dpa.clone()).await?;
    }

    txn.commit().await?;

    // Report committed transitions, not every poll of the same stopped attempt
    // or a batch rolled back after a later observation failed to persist.
    for (dpa_interface_id, operation) in firmware_attention_changes {
        let operation_phase = operation.phase.map(|phase| format!("{phase:?}"));
        tracing::warn!(
            %machine_id,
            %dpa_interface_id,
            operation_id = %operation.operation_id,
            operation_state = ?operation.state,
            operation_phase = operation_phase.as_deref(),
            operation_diagnostic = operation.diagnostic.as_deref(),
            "NIC firmware operation requires operator attention",
        );
    }

    Ok(())
}

/// Scout is telling Carbide the mlx device configuration in its machine
pub(crate) async fn publish_mlx_device_report(
    api: &Api,
    request: Request<mlx_device_pb::PublishMlxDeviceReportRequest>,
) -> Result<Response<mlx_device_pb::PublishMlxDeviceReportResponse>, Status> {
    log_request_data(&request);
    let authenticated_machine_id = crate::auth::authenticated_machine_id(&request)?;
    if let Some(machine_id) = authenticated_machine_id {
        crate::api::log_machine_id(&machine_id);
    }
    let req = request.into_inner();

    // Generic observations do not depend on SVPC. Legacy admin/simulator
    // callers can still publish DPA data, but cannot replace host observations.
    // A failed snapshot statement must not skip independent DPA writes.
    // Return that error after processing the DPA report; reject invalid input now.
    let observation_result =
        if let (Some(machine_id), Some(report)) = (authenticated_machine_id, req.report.as_ref()) {
            match mlx_device_report::publish(
                &api.database_connection,
                machine_id,
                report,
                req.is_partial,
            )
            .await
            {
                Ok(()) => Ok(()),
                Err(error @ CarbideError::DBError(_)) => Err(error),
                Err(error) => return Err(error.into()),
            }
        } else {
            Ok(())
        };

    if !api.runtime_config.is_ewethers_enabled() || !api.runtime_config.is_svpc_enabled() {
        tracing::info!(
            "DPA is not enabled or SVPC is not enabled, skipping SVPC publish_mlx_device_report"
        );
        observation_result?;
        return Ok(Response::new(
            mlx_device_pb::PublishMlxDeviceReportResponse {},
        ));
    }

    if let Some(report_pb) = req.report {
        let report: MlxDeviceReport = report_pb
            .try_into()
            .map_err(|e: String| CarbideError::Internal { message: e })?;
        tracing::info!(
            hostname = %report.hostname,
            device_count = report.devices.len(),
            "received MlxDeviceReport",
        );

        // Without a machine_id, we can't create dpa interfaces
        if let Some(machine_id) = report.machine_id {
            let mut spx_nics: i32 = 0;

            // Go over each of the MlxDeviceInfo reports from the
            // MlxDeviceReport. Each MlxDeviceInfo corresponds to
            // an individual device reported by `mlxfwmanager`, with
            // the MlxDeviceReport being a report of all devices
            // reporting on a given machine.
            for device_info in report.devices {
                // XXX TODO XXX
                // Change this to base device detection using part numbers rather
                // than device description.
                // XXX TODO XXX
                let is_supernic = device_info
                    .device_description
                    .as_deref()
                    .is_some_and(|d| d.contains("SuperNIC"));
                if !is_supernic {
                    continue;
                }
                spx_nics += 1;

                let device_type = device_info.device_type.clone();
                let pci_name = device_info.pci_name.clone();
                let device_description = device_info.device_description.clone();

                let Some(new_interface) = NewDpaInterface::from_device_info(
                    machine_id.try_into().map_err(|error| {
                        CarbideError::InvalidArgument(format!("invalid host machine ID: {error}"))
                    })?,
                    device_info.base_mac,
                    device_type,
                    pci_name.clone(),
                    device_description,
                    DpaInterfaceType::Svpc,
                ) else {
                    tracing::warn!(
                        %machine_id,
                        pci_name = %pci_name,
                        "skipping interface: missing base_mac"
                    );
                    continue;
                };

                let ensured_interface =
                    match crate::handlers::dpa::ensure_interface(api, new_interface).await {
                        Ok(ensured) => {
                            tracing::info!(
                                dpa_interface_id = %ensured.id,
                                machine_id = %ensured.machine_id,
                                pci_name = %ensured.pci_name,
                                mac_address = %ensured.mac_address,
                                "ensured dpa interface exists"
                            );
                            ensured
                        }
                        Err(e) => {
                            tracing::warn!(
                                %machine_id,
                                %device_info.pci_name,
                                error = %e,
                                "failed to ensure dpa interface"
                            );
                            continue;
                        }
                    };

                // Update the MlxDeviceInfo for this device on every
                // publish_mlx_device_report call so the latest hardware
                // state is always available.
                let mut txn = match api.txn_begin().await {
                    Ok(txn) => txn,
                    Err(e) => {
                        tracing::warn!(
                            mac_address = %ensured_interface.mac_address,
                            pci_name = %ensured_interface.pci_name,
                            error = %e,
                            "failed to begin txn for device info update"
                        );
                        continue;
                    }
                };

                match dpa_interface::update_device_info(
                    txn.as_mut(),
                    ensured_interface.machine_id,
                    &ensured_interface.pci_name,
                    &device_info,
                )
                .await
                {
                    Ok(()) => {
                        if let Err(e) = txn.commit().await {
                            tracing::warn!(
                                mac_address = %ensured_interface.mac_address,
                                pci_name = %ensured_interface.pci_name,
                                error = %e,
                                "failed to commit device info update"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            mac_address = %ensured_interface.mac_address,
                            pci_name = %ensured_interface.pci_name,
                            error = %e,
                            "failed to update device info"
                        );
                    }
                }
            }

            tracing::info!(
                spx_nic_count = spx_nics,
                %machine_id,
                "counted SPX NICs",
            );
        } else {
            tracing::warn!(
                hostname = %report.hostname,
                device_count = report.devices.len(),
                "MLX device report is missing its machine ID",
            );
        }
    } else {
        tracing::warn!("no embedded MlxDeviceReport published");
    }

    observation_result?;
    Ok(Response::new(
        mlx_device_pb::PublishMlxDeviceReportResponse {},
    ))
}

/// `publish_mlx_observation_report` stores generic firmware and lockdown results
/// against the authenticated host's machine state. Remaining observations use
/// the legacy DPA/SVPC handler when enabled; generic reporting is independent
/// of those settings.
pub(crate) async fn publish_mlx_observation_report(
    api: &Api,
    mut request: Request<mlx_device_pb::PublishMlxObservationReportRequest>,
) -> Result<Response<mlx_device_pb::PublishMlxObservationReportResponse>, Status> {
    log_request_data(&request);

    let authenticated_machine_id = crate::auth::authenticated_machine_id(&request);
    if let Ok(Some(machine_id)) = &authenticated_machine_id {
        crate::api::log_machine_id(machine_id);
    }
    if let Some(report) = request.get_ref().report.as_ref() {
        let has_generic = report
            .observations
            .iter()
            .any(|obs| obs.firmware_update_result.is_some() || obs.lockdown_result.is_some());
        if has_generic {
            let authenticated = authenticated_machine_id?.ok_or_else(|| {
                CarbideError::PermissionDeniedError(
                    "firmware recovery reports require an authenticated host identity".into(),
                )
            })?;
            super::nic_firmware_operation::persist(api, authenticated, report).await?;
        }
    }
    if let Some(report) = request.get_mut().report.as_mut() {
        // Generic receipts have their own machine-state transaction. A retry
        // of a mixed batch is safe: duplicate receipts do not regress progress.
        report
            .observations
            .retain(|obs| obs.firmware_update_result.is_none() && obs.lockdown_result.is_none());
        if report.observations.is_empty() {
            return Ok(Response::new(
                mlx_device_pb::PublishMlxObservationReportResponse {},
            ));
        }
    }

    if !api.runtime_config.is_ewethers_enabled() || !api.runtime_config.is_svpc_enabled() {
        tracing::info!(
            "DPA is not enabled or SVPC is not enabled, skipping SVPC publish_mlx_observation_report"
        );
        return Ok(Response::new(
            mlx_device_pb::PublishMlxObservationReportResponse {},
        ));
    }

    process_mlx_observation(api, request).await?;

    Ok(Response::new(
        mlx_device_pb::PublishMlxObservationReportResponse {},
    ))
}

/// Find the DPA object in the given slice of DPA objects which matches the MAC
/// address in the device info. Linear search is fine because the slice is
/// expected to contain fewer than a dozen entries.
fn get_dpa_by_mac<'a>(
    devinfo: &MlxDeviceInfo,
    dpas: &'a mut [DpaInterface],
) -> CarbideResult<&'a mut DpaInterface> {
    let reported_mac = devinfo
        .base_mac
        .parse::<MacAddress>()
        .ok()
        .filter(|mac| mac.to_string() == devinfo.base_mac);
    dpas.iter_mut()
        .find(|dpa| Some(dpa.mac_address) == reported_mac)
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "mac_addr",
            id: devinfo.base_mac.to_string(),
        })
}
