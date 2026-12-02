// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Persist whole-host reservations for commands sent through Scout.

use carbide_uuid::machine::MachineId;
use model::hardware_dispatch::{HardwareDispatchOwner, MlxAdminCommand};
use rpc::forge::{
    ScoutStreamApiBoundMessage, ScoutStreamScoutBoundMessage,
    scout_stream_api_bound_message as output, scout_stream_scout_bound_message as input,
};
use rpc::protos::mlx_device as pb;
use sqlx::PgPool;
use tonic::Status;

use super::super::utils::{database_attempt, database_transaction};
use crate::api::Api;
use crate::scout_stream::ScoutRequestError;
use crate::{CarbideError, CarbideResult};

// Administrative callers may wait up to 30 minutes for a reserved command.
// This is a request-lifetime policy, not a tool deadline or a hardware timing
// guarantee. Earlier caller cancellation also retains the saved command.
const REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1800);

/// Commit ownership before the command can reach Scout. Only a recognized
/// successful reply, a confirmed skipped register writer, or local non-enqueue settles it.
pub(super) async fn send(
    api: &Api,
    machine_id: MachineId,
    mut request: ScoutStreamScoutBoundMessage,
) -> Result<ScoutStreamApiBoundMessage, Status> {
    let command = match request.payload.as_ref() {
        Some(input::Payload::MlxDeviceProfileSyncRequest(_)) => MlxAdminCommand::ProfileSync,
        Some(input::Payload::MlxDeviceConfigSetRequest(_)) => MlxAdminCommand::ConfigSet,
        Some(input::Payload::MlxDeviceConfigSyncRequest(_)) => MlxAdminCommand::ConfigSync,
        Some(input::Payload::MlxDeviceLockdownLockRequest(_)) => MlxAdminCommand::Lock,
        Some(input::Payload::MlxDeviceLockdownUnlockRequest(_)) => MlxAdminCommand::Unlock,
        _ => {
            return Err(CarbideError::Internal {
                message: "not a mutating MLX request".into(),
            }
            .into());
        }
    };
    let token = flow_token(request.flow_uuid.as_ref())?;
    let owner = HardwareDispatchOwner::MlxAdmin {
        machine_id,
        command,
    };
    let host = database_attempt(machine_id, "MLX command reservation", async {
        let mut txn = database_transaction(&api.database_connection).await?;
        let host = db::hardware_dispatch::begin(&mut txn, token, &owner).await?;
        if let Some(host) = host
            && owner.writes_host_mlxconfig(host)
        {
            use model::nic_firmware::NicFirmwareCardSelector;
            let approved =
                db::nic_firmware::preparation::register_approval_selectors(&mut txn, host).await?;
            if !approved.is_empty() {
                request.identify_register_device = Some(input::RegisterDeviceIdentity {
                    require_base_mac: approved
                        .iter()
                        .any(|id| matches!(id, NicFirmwareCardSelector::Mac(_))),
                    require_base_guid: approved
                        .iter()
                        .any(|id| matches!(id, NicFirmwareCardSelector::Guid(_))),
                });
            }
        }
        txn.commit().await?;
        Ok(host)
    })
    .await
    .map_err(|error| match error {
        // Even when no command was sent, PostgreSQL may have committed the reservation.
        CarbideError::MlxCommandDeadlineExceeded { .. } => CarbideError::MlxCommandTimeout {
            machine_id,
            token,
            operation: "reserving",
        },
        error => error,
    })?;
    let needs_register_identity = request.identify_register_device.is_some();
    let send = api.scout_stream_registry.send_request_with_delivery(
        machine_id,
        request,
        host.map(|_| REPLY_TIMEOUT),
    );
    let result = send.await;
    let (response, not_sent) = match result {
        Ok(response) => (Ok(response), false),
        Err(ScoutRequestError::NotEnqueued(error)) => (Err(error), true),
        Err(ScoutRequestError::Uncertain(error)) if error.code() == tonic::Code::DeadlineExceeded => return Err(CarbideError::MlxCommandTimeout { machine_id, token, operation: "waiting for a reply to" }.into()),
        Err(ScoutRequestError::Uncertain(error)) => return Err(CarbideError::Internal {
            message: format!("MLX {command:?} command {token} to {machine_id} has an uncertain result; any host reservation is retained: {error}"),
        }.into()),
    };
    if let Some(host) = host {
        // A lost waiter can still be settled by the authenticated stream. Both
        // paths apply the same exact-token transaction when Scout answered.
        let settlement = if not_sent {
            database_attempt(machine_id, "MLX command settlement", async {
                let mut txn = database_transaction(&api.database_connection).await?;
                let settled = db::hardware_dispatch::settle(&mut txn, host, token, &owner).await?;
                txn.commit().await?;
                Ok(settled)
            })
            .await
        } else if let Ok(reply) = &response {
            accept_reply(&api.database_connection, machine_id, reply).await
        } else {
            Ok(false)
        };
        match settlement {
            Ok(true)
                if api
                    .runtime_config
                    .firmware_global
                    .nic_firmware_updates_enabled =>
            {
                api.machine_update_wakeup.notify_one()
            }
            Err(error) => {
                tracing::warn!(%machine_id, %host, %token, %error, "Failed to settle MLX command; saved reservation may remain pending");
                if let Err(send_error) = &response {
                    return Err(Status::with_details_and_metadata(
                        send_error.code(),
                        format!(
                            "{}; command {token} was not sent to Scout, but its host reservation may still be pending",
                            send_error.message()
                        ),
                        send_error.details().to_vec().into(),
                        send_error.metadata().clone(),
                    ));
                }
                if needs_register_identity
                    && response
                        .as_ref()
                        .ok()
                        .and_then(|reply| completion(command, reply))
                        == Some(Completion::RegistersChanged)
                {
                    return Err(CarbideError::FailedPrecondition(format!(
                        "could not reconcile the completed register write for mlx command {token}; check the saved host command before retrying"
                    )).into());
                }
            }
            _ => {}
        }
    }
    response
}

/// Accept an authenticated reply even after its API caller stops waiting.
/// Return whether it settled a saved command. Scout does not replay replies after
/// reconnect; a lost reply stays unresolved.
pub(in crate::handlers) async fn accept_reply(
    pool: &PgPool,
    machine_id: MachineId,
    response: &ScoutStreamApiBoundMessage,
) -> CarbideResult<bool> {
    if !matches!(
        response.payload,
        Some(
            output::Payload::MlxDeviceProfileSyncResponse(_)
                | output::Payload::MlxDeviceConfigSetResponse(_)
                | output::Payload::MlxDeviceConfigSyncResponse(_)
                | output::Payload::MlxDeviceLockdownResponse(_)
        )
    ) {
        return Ok(false);
    }
    let Ok(token) = flow_token(response.flow_uuid.as_ref()) else {
        return Ok(false);
    };
    database_attempt(machine_id, "late MLX command settlement", async {
        let mut txn = database_transaction(pool).await?;
        if let Some((host, dispatch)) = db::hardware_dispatch::find(&mut txn, token).await?
            && dispatch.is_pending()
            && let HardwareDispatchOwner::MlxAdmin {
                machine_id: owner,
                command,
            } = dispatch.owner
            && owner == machine_id
            && let Some(result) = completion(command, response)
        {
            let settled =
                db::hardware_dispatch::settle(&mut txn, host, token, &dispatch.owner).await?;
            if settled && MachineId::from(host) == machine_id && result == Completion::RegistersChanged
                && !db::nic_firmware::preparation::register_approval_selectors(&mut txn, host).await?.is_empty()
            {
                let Some(output::RegisterEvidence::RegisterDevice(device)) = response.register_evidence.as_ref() else {
                    return Err(CarbideError::FailedPrecondition(
                        "register write completed without physical card identity; retaining host reservation".into(),
                    ));
                };
                if !device.base_mac.is_empty() {
                    carbide_libmlx_model::device::identity::MlxDeviceSelector::from_mac_str(&device.base_mac)
                        .map_err(|error| CarbideError::FailedPrecondition(error.to_string()))?;
                }
                let device = device.clone().try_into().map_err(|error| CarbideError::FailedPrecondition(format!("invalid register target identity: {error}")))?;
                db::nic_firmware::preparation::invalidate_reported_registers(&mut txn, host, &device).await?;
            }
            txn.commit().await?;
            return Ok(settled);
        }
        Ok(false)
    })
    .await
}

/// Decode the server-created flow UUID; invalid values are internal errors.
fn flow_token(token: Option<&rpc::common::Uuid>) -> CarbideResult<uuid::Uuid> {
    token
        .cloned()
        .ok_or_else(|| CarbideError::Internal {
            message: "missing MLX flow UUID".into(),
        })?
        .try_into()
        .map_err(|_| CarbideError::Internal {
            message: "invalid MLX flow UUID".into(),
        })
}

/// The matching reply establishes completion; only a register write can
/// invalidate the host's saved configuration approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Completion {
    NoRegisterWrite,
    RegistersChanged,
}

fn completion(
    command: MlxAdminCommand,
    response: &ScoutStreamApiBoundMessage,
) -> Option<Completion> {
    use output::Payload;
    use pb::{
        mlx_device_config_set_response as set, mlx_device_config_sync_response as sync,
        mlx_device_lockdown_response as lock, mlx_device_profile_sync_response as profile,
    };
    let skipped = matches!(
        response.register_evidence,
        Some(output::RegisterEvidence::RegisterWriteSkipped(()))
    );
    let sync_changed =
        |r: &pb::SyncResult| r.variables_changed != 0 || !r.changes_applied.is_empty();
    let changed = match (command, response.payload.as_ref()?) {
        (MlxAdminCommand::ConfigSet, Payload::MlxDeviceConfigSetResponse(r)) => {
            match r.reply.as_ref()? {
                set::Reply::TotalApplied(n) if !skipped => *n != 0,
                set::Reply::Error(_) if skipped => false,
                _ => return None,
            }
        }
        (MlxAdminCommand::ConfigSync, Payload::MlxDeviceConfigSyncResponse(r)) => {
            match r.reply.as_ref()? {
                sync::Reply::SyncResult(r) if !skipped => sync_changed(r),
                sync::Reply::Error(_) if skipped => false,
                _ => return None,
            }
        }
        (MlxAdminCommand::ProfileSync, Payload::MlxDeviceProfileSyncResponse(r)) => {
            match r.reply.as_ref()? {
                profile::Reply::SyncResult(r) if !skipped => sync_changed(r),
                profile::Reply::Error(_) if skipped => false,
                _ => return None,
            }
        }
        (
            MlxAdminCommand::Lock | MlxAdminCommand::Unlock,
            Payload::MlxDeviceLockdownResponse(r),
        ) => {
            let expected = if command == MlxAdminCommand::Lock {
                pb::LockStatus::Locked
            } else {
                pb::LockStatus::Unlocked
            };
            let lock::Reply::StatusReport(report) = r.reply.as_ref()? else {
                return None;
            };
            return (report.status == i32::from(expected)).then_some(Completion::NoRegisterWrite);
        }
        _ => return None,
    };
    Some(if changed {
        Completion::RegistersChanged
    } else {
        Completion::NoRegisterWrite
    })
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};

    use super::*;

    /// Successful payloads are distinct contracts. Conflicting lock state,
    /// another command's payload, missing evidence and vendor errors retain ownership.
    #[test]
    fn only_matching_success_settles_hardware_dispatch() {
        let lock = |status: pb::LockStatus| {
            output::Payload::MlxDeviceLockdownResponse(pb::MlxDeviceLockdownResponse {
                reply: Some(pb::mlx_device_lockdown_response::Reply::StatusReport(
                    pb::StatusReport {
                        status: status.into(),
                        ..Default::default()
                    },
                )),
            })
        };
        let set = |variables| {
            output::Payload::MlxDeviceConfigSetResponse(pb::MlxDeviceConfigSetResponse {
                reply: Some(pb::mlx_device_config_set_response::Reply::TotalApplied(
                    variables,
                )),
            })
        };
        let rows = [
            (
                "profile",
                MlxAdminCommand::ProfileSync,
                Some(output::Payload::MlxDeviceProfileSyncResponse(
                    pb::MlxDeviceProfileSyncResponse {
                        reply: Some(pb::mlx_device_profile_sync_response::Reply::SyncResult(
                            Default::default(),
                        )),
                    },
                )),
                Some(Completion::NoRegisterWrite),
            ),
            (
                "set",
                MlxAdminCommand::ConfigSet,
                Some(set(2)),
                Some(Completion::RegistersChanged),
            ),
            (
                "sync",
                MlxAdminCommand::ConfigSync,
                Some(output::Payload::MlxDeviceConfigSyncResponse(
                    pb::MlxDeviceConfigSyncResponse {
                        reply: Some(pb::mlx_device_config_sync_response::Reply::SyncResult(
                            Default::default(),
                        )),
                    },
                )),
                Some(Completion::NoRegisterWrite),
            ),
            (
                "lock",
                MlxAdminCommand::Lock,
                Some(lock(pb::LockStatus::Locked)),
                Some(Completion::NoRegisterWrite),
            ),
            (
                "unlock",
                MlxAdminCommand::Unlock,
                Some(lock(pb::LockStatus::Unlocked)),
                Some(Completion::NoRegisterWrite),
            ),
            (
                "wrong lockdown state",
                MlxAdminCommand::Lock,
                Some(lock(pb::LockStatus::Unlocked)),
                None,
            ),
            (
                "unknown lock state",
                MlxAdminCommand::Lock,
                Some(lock(pb::LockStatus::Unknown)),
                None,
            ),
            (
                "unlock still locked",
                MlxAdminCommand::Unlock,
                Some(lock(pb::LockStatus::Locked)),
                None,
            ),
            (
                "lockdown error",
                MlxAdminCommand::Lock,
                Some(output::Payload::MlxDeviceLockdownResponse(
                    pb::MlxDeviceLockdownResponse {
                        reply: Some(pb::mlx_device_lockdown_response::Reply::Error(
                            Default::default(),
                        )),
                    },
                )),
                None,
            ),
            (
                "different command",
                MlxAdminCommand::ProfileSync,
                Some(set(0)),
                None,
            ),
            ("missing payload", MlxAdminCommand::ConfigSet, None, None),
            (
                "missing result",
                MlxAdminCommand::ConfigSet,
                Some(output::Payload::MlxDeviceConfigSetResponse(
                    Default::default(),
                )),
                None,
            ),
            (
                "possibly partial error",
                MlxAdminCommand::ConfigSet,
                Some(output::Payload::MlxDeviceConfigSetResponse(
                    pb::MlxDeviceConfigSetResponse {
                        reply: Some(pb::mlx_device_config_set_response::Reply::Error(
                            Default::default(),
                        )),
                    },
                )),
                None,
            ),
        ];
        check_values(
            rows.into_iter()
                .map(|(scenario, command, payload, expect)| Check {
                    scenario,
                    input: (
                        command,
                        ScoutStreamApiBoundMessage {
                            register_evidence: None,
                            flow_uuid: None,
                            payload,
                        },
                    ),
                    expect,
                }),
            |(command, response)| completion(command, &response),
        );
    }
}
