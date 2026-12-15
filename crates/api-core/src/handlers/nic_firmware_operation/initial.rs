// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Read-only NIC firmware preflight and target checks before Scout receives
//! commands for an accepted initial update.

use carbide_uuid::machine::HostMachineId;
use chrono::{DateTime, Utc};
use db::ConditionalWrite;
use model::machine::nic_firmware::baseline::NicFirmwareBaseline;
use model::machine::nic_firmware::initial::{InitialNicFirmwareStage, NicFirmwarePreparation};
use model::machine::nic_firmware::{
    NicFirmwareBaselineContinuation, NicFirmwareLockdownResult, NicFirmwareLockdownStep,
    NicFirmwareOperation, NicFirmwarePhase, NicFirmwarePurpose, NicFirmwareTarget,
};
use model::machine::{HostMachine, MachineState, ManagedHostState};
use rpc::forge_agent_control_response as fac;

use super::{FirmwareLockdown, device_action, observe_request, observed_card_matches};
use crate::api::Api;
use crate::{CarbideError, CarbideResult};

/// Ask Scout first for whole-host inventory, then for the next selected card's
/// lockdown status. Neither request changes the NIC or takes an update slot.
pub(in crate::handlers) fn action(
    host: &HostMachine,
    preparation: &NicFirmwarePreparation,
) -> fac::Action {
    let dispatch = host.status.hardware_dispatch.as_ref();
    if dispatch.is_some_and(|d| d.is_pending()) {
        return fac::Action::noop();
    }
    let Some(inventory) = preparation.current_inventory(&host.status) else {
        return fac::Action::MlxDeviceInfoReport(fac::MlxDeviceInfoReport {});
    };
    if inventory.received_at != preparation.preflight_inventory_received_at
        || preparation.observed_dispatch != dispatch.map(|d| d.token)
    {
        return fac::Action::noop();
    }
    let Some(target) = preparation.targets.iter().find(|t| t.lockdown.is_none()) else {
        return fac::Action::noop();
    };
    device_action(
        &target.pci_name,
        fac::mlx_device_action::Command::Lockdown(fac::MlxDeviceLockdown {
            controller_state_version: host.current_version().to_string(),
            expected_device: Some(target.selector.clone().into()),
            request: Some(fac::mlx_device_lockdown::Request::Status(
                fac::MlxDeviceLockStatus {},
            )),
        }),
    )
}

/// Match the one status read that this state revision requested. Report
/// publication and hardware dispatch can replace its inputs without advancing
/// the state version, so read them again under the same lock as the status write.
pub(super) async fn persist_status(
    api: &Api,
    snapshot: &HostMachine,
    preparation: &NicFirmwarePreparation,
    results: &[FirmwareLockdown],
) -> CarbideResult<bool> {
    let Some(index) = preparation
        .targets
        .iter()
        .position(|t| t.lockdown.is_none())
    else {
        return Ok(false);
    };
    let target = &preparation.targets[index];
    let version = snapshot.current_version();
    let version_text = version.to_string();
    let mut matching = results.iter().filter(|r| {
        r.version == version_text
            && r.pci_name == target.pci_name
            && r.expected_device == target.selector
    });
    let Some(result) = matching.next() else {
        return Ok(false);
    };
    if matching.next().is_some() {
        return Err(CarbideError::InvalidArgument(
            "NIC firmware preparation expects one read-only lockdown result for the requested card"
                .into(),
        ));
    }

    let mut txn = api.txn_begin().await?;
    if matches!(
        db::machine::lock_controller_state(&mut txn, &snapshot.id, version).await?,
        ConditionalWrite::NotApplied(_)
    ) {
        return Ok(false);
    }
    let host = db::machine::find_one(&mut txn, &snapshot.id, Default::default())
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "machine",
            id: snapshot.id.to_string(),
        })?;
    let dispatch = host.status.hardware_dispatch.as_ref();
    if dispatch.is_some_and(|d| d.is_pending())
        || preparation.observed_dispatch != dispatch.map(|d| d.token)
    {
        return Ok(false);
    }
    let Some(inventory) = preparation
        .current_inventory(&host.status)
        .filter(|i| i.received_at == preparation.preflight_inventory_received_at)
    else {
        return Ok(false);
    };
    let firmware = &target.resolution.entry.firmware;
    let same_card = result.device_info.as_ref().is_some_and(|device| {
        observed_card_matches(device, &target.pci_name, &target.selector)
            && target
                .selector
                .device_index(&inventory.devices)
                .is_ok_and(|i| inventory.devices[i].base_mac == device.base_mac)
            && device
                .part_number
                .as_ref()
                .is_none_or(|pn| pn == &firmware.part_number)
            && device
                .psid
                .as_ref()
                .is_none_or(|psid| psid == &firmware.psid)
    });
    let mut preparation = preparation.clone();
    let diagnostic = match &result.result {
        NicFirmwareLockdownResult::Status(status) if same_card => {
            if result
                .device_info
                .as_ref()
                .is_some_and(|device| device.part_number.is_some() && device.psid.is_some())
            {
                preparation.targets[index].lockdown = Some(*status);
                None
            } else {
                Some("NIC lockdown status is missing the card's part number or PSID".into())
            }
        }
        NicFirmwareLockdownResult::Status(_) => {
            Some("NIC identity changed during the lockdown check".into())
        }
        NicFirmwareLockdownResult::Error { diagnostic } => Some(diagnostic.clone()),
        NicFirmwareLockdownResult::Changed => {
            return Err(CarbideError::InvalidArgument(
                "NIC lockdown change cannot answer a preparation status read".into(),
            ));
        }
    };
    if !same_card {
        // Scout may omit device_info after refusing a changed card. Require a
        // new collection before the manager can select another status target.
        preparation.retry_inventory_after = Some(inventory.observed_at);
        preparation.preflight_inventory_received_at = None;
        preparation.targets.clear();
    } else if diagnostic.is_some() && preparation.diagnostic == diagnostic {
        return Ok(false);
    }
    preparation.diagnostic = diagnostic;
    let next = ManagedHostState::HostInit {
        machine_state: MachineState::CheckingNicFirmware { preparation },
    };
    match db::machine::try_update_controller_state(
        &mut txn,
        &host.id,
        version,
        version.increment(),
        &next,
    )
    .await?
    {
        ConditionalWrite::Applied(()) => {
            txn.commit().await?;
            Ok(true)
        }
        ConditionalWrite::NotApplied(_) => Ok(false),
    }
}

/// A read in place of a new mutation can refresh the original physical target.
/// Receipt monitoring and unrelated generic operations keep their existing actions.
pub(super) fn may_request_target_inventory(operation: &NicFirmwareOperation) -> bool {
    matches!(
        operation.purpose,
        NicFirmwarePurpose::Baseline {
            continuation: NicFirmwareBaselineContinuation::InitialPreparation { .. }
        }
    ) && match operation.phase {
        NicFirmwarePhase::UpdatingFirmware { .. } => operation.current_target().is_some_and(|t| {
            t.receipt.is_none()
                && !t
                    .delivery_error_code
                    .is_some_and(|code| code.requires_intervention())
        }),
        NicFirmwarePhase::Unlocking { .. } | NicFirmwarePhase::RestoringLockdown { .. } => {
            operation.lockdown.step == NicFirmwareLockdownStep::Change
                && operation.lockdown.result.is_none()
        }
        _ => false,
    }
}

/// The caller holds the host row. Accept an empty replacement only if this
/// enrolled operation could be polling for its missing physical target.
pub(in crate::handlers) async fn refresh_requested_after(
    txn: &mut db::Transaction<'_>,
    host_id: HostMachineId,
    operation: &NicFirmwareOperation,
) -> CarbideResult<Option<DateTime<Utc>>> {
    let Some(target) = operation
        .current_target()
        .filter(|_| may_request_target_inventory(operation))
    else {
        return Ok(None);
    };
    let baseline = db::nic_firmware::baseline::find(&mut *txn, host_id)
        .await?
        .unwrap_or_default();
    if !includes_target(&baseline, target) || awaiting_receipt(&baseline, operation, target) {
        return Ok(None);
    }
    let host = db::machine::find_one(&mut *txn, &host_id, Default::default()).await?;
    Ok(host.and_then(|host| {
        let dispatch = host.status.hardware_dispatch.as_ref();
        if dispatch.is_some_and(|d| d.is_pending())
            || db::nic_firmware::initial::target_still_owned(&host, target)
        {
            return None;
        }
        // A Scout poll must have occurred, but later heartbeats cannot move the
        // cutoff: a slightly slower host clock would otherwise never catch up.
        host.status.last_scout_contact_time?;
        let request_time = host.current_version().timestamp();
        Some(
            host.status
                .last_reboot_time
                .into_iter()
                .chain(dispatch.and_then(|d| d.settled_at))
                .fold(request_time, std::cmp::max),
        )
    }))
}

/// Read the lifecycle marker while the caller holds the host row.
pub(in crate::handlers) async fn enrolled_stage(
    txn: &mut db::Transaction<'_>,
    host_id: HostMachineId,
) -> CarbideResult<Option<InitialNicFirmwareStage>> {
    Ok(db::nic_firmware::baseline::find(&mut *txn, host_id)
        .await?
        .and_then(|b| b.initial_preparation))
}

fn includes_target(baseline: &NicFirmwareBaseline, target: &NicFirmwareTarget) -> bool {
    matches!(&baseline.initial_preparation, Some(InitialNicFirmwareStage::Requalifying { cards, .. }) if cards.contains(&target.selector))
}

fn awaiting_receipt(
    baseline: &NicFirmwareBaseline,
    operation: &NicFirmwareOperation,
    target: &NicFirmwareTarget,
) -> bool {
    matches!(operation.phase, NicFirmwarePhase::UpdatingFirmware { .. })
        && matches!(
            &baseline.initial_preparation,
            Some(InitialNicFirmwareStage::Requalifying { submitted, .. })
                if submitted.contains(&target.selector)
        )
}

/// Recheck the saved card under the caller's history and machine locks just
/// before publishing a mutation. A prepared update still owns its rollout
/// choices after a config change. Its physical NIC can disappear or move.
pub(super) async fn defer_mutation(
    txn: &mut db::Transaction<'_>,
    host_id: HostMachineId,
    operation: &NicFirmwareOperation,
    target: &NicFirmwareTarget,
    previous_contact: Option<DateTime<Utc>>,
) -> CarbideResult<Option<fac::Action>> {
    let baseline = db::nic_firmware::baseline::find(&mut *txn, host_id)
        .await?
        .unwrap_or_default();
    if baseline.initial_preparation.is_none() {
        // Operations without an initial-preparation stage keep their existing mutation path.
        return Ok(None);
    }
    let receipt_or_noop = || {
        if matches!(operation.phase, NicFirmwarePhase::UpdatingFirmware { .. }) {
            device_action(
                &target.pci_name,
                fac::mlx_device_action::Command::ObserveFirmwareUpdate(observe_request(
                    operation, target,
                )),
            )
        } else {
            fac::Action::noop()
        }
    };
    if !includes_target(&baseline, target) {
        return Ok(Some(receipt_or_noop()));
    }
    let host = db::machine::find_one(&mut *txn, &host_id, Default::default())
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "machine",
            id: host_id.to_string(),
        })?;
    if db::nic_firmware::initial::target_still_owned(&host, target) {
        return Ok(None);
    }
    // Scout cannot collect inventory while the supervisor owns hardware. A
    // lost submission reply must remain observable even when its claim sticks.
    if awaiting_receipt(&baseline, operation, target) {
        return Ok(Some(receipt_or_noop()));
    }
    // If the previous poll already supplied a fresh collection, observe any
    // possibly delivered operation. A subsequent poll can recollect a card
    // which was temporarily absent without giving up the supervisor receipt.
    let just_collected = db::nic_firmware::initial::current_inventory(&host)
        .is_some_and(|(_, received)| previous_contact.is_some_and(|poll| received >= poll));
    Ok(Some(if just_collected {
        receipt_or_noop()
    } else {
        fac::Action::MlxDeviceInfoReport(fac::MlxDeviceInfoReport {})
    }))
}
