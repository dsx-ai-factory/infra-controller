// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Read-only NIC firmware preflight and target checks before Scout receives
//! commands for a prepared host or allocation update.

use carbide_uuid::machine::HostMachineId;
use chrono::{DateTime, Utc};
use db::ConditionalWrite;
use db::db_read::DbReader;
use model::machine::nic_firmware::baseline::NicFirmwareBaseline;
use model::machine::nic_firmware::idle::{IdleFirmwareScout, NicFirmwareIdleUpdate};
use model::machine::nic_firmware::initial::{InitialNicFirmwareStage, NicFirmwarePreparation};
use model::machine::nic_firmware::{
    NicFirmwareBaselineContinuation, NicFirmwareLockdownResult, NicFirmwareLockdownStep,
    NicFirmwareOperation, NicFirmwarePhase, NicFirmwarePurpose, NicFirmwareTarget,
};
use model::machine::{
    HardwareInfoScope, HostMachine, InstanceState, LoadSnapshotOptions, MachineState,
    ManagedHostState,
};
use rpc::forge_agent_control_response as fac;

use super::{FirmwareLockdown, device_action, observe_request, observed_card_matches};
use crate::api::Api;
use crate::{CarbideError, CarbideResult};

/// Read the host's initial, assigned or pending idle preparation. An assigned
/// check belongs to the live instance that enrolled; release clears that enrollment.
/// The caller holds the host row when the result authorizes a Scout action or write.
///
/// # Arguments
/// * `db` - Reader in the caller's transaction when the host must remain stable.
/// * `id` - Physical host used to check the allocation owner or load pending idle work.
/// * `state` - Host controller state checked under that transaction's row lock.
pub(in crate::handlers) async fn preparation(
    db: impl DbReader<'_>,
    id: HostMachineId,
    state: &ManagedHostState,
) -> CarbideResult<Option<NicFirmwarePreparation>> {
    match state {
        ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } => Ok(Some(preparation.clone())),
        ManagedHostState::Assigned {
            instance_state:
                InstanceState::CheckingNicFirmware {
                    instance_id,
                    preparation,
                },
        } => {
            let owner = db::instance::find_by_id(db, *instance_id).await?;
            Ok(owner
                .filter(|owner| owner.machine_id == id && state.awaiting_tenant_nic_firmware(owner))
                .map(|_| preparation.clone()))
        }
        ManagedHostState::Ready => {
            let baseline = db::nic_firmware::baseline::find(db, id).await?;
            Ok(match baseline.and_then(|baseline| baseline.idle_update) {
                Some(NicFirmwareIdleUpdate::Pending { preparation, .. }) => Some(preparation),
                _ => None,
            })
        }
        _ => Ok(None),
    }
}

/// Record the current poll's transport support while the contact update holds
/// the host row. A returning physical Scout must recollect evidence gathered
/// before a heartbeat gap. Preserve its original place in the request queue.
pub(in crate::handlers) async fn record_idle_scout_contact(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    id: HostMachineId,
    preparation: &mut NicFirmwarePreparation,
    previous: Option<IdleFirmwareScout>,
    site_cache_supported: bool,
) -> CarbideResult<()> {
    let timeout = api
        .runtime_config
        .machine_state_controller
        .scout_reporting_timeout;
    if timeout.is_zero() {
        // The controller treats a zero reporting window as immediately expired.
        return Ok(());
    }
    let now = db::machine::database_now(&mut *txn).await?;
    // Keep a conservative liveness sample without rewriting this baseline on
    // every heartbeat. A capability change always takes effect on this poll.
    if previous.is_some_and(|scout| {
        scout.site_cache_supported == site_cache_supported && scout.is_recent(now, timeout / 2)
    }) {
        return Ok(());
    }
    let stale = match previous {
        Some(scout) => !scout.is_recent(now, timeout),
        // A saved preflight without a physical Scout sample needs one fresh check.
        None => {
            preparation.preflight_inventory_received_at.is_some() || !preparation.targets.is_empty()
        }
    };
    if stale {
        preparation.retry_inventory_after = Some(
            preparation
                .retry_inventory_after
                .map_or(now, |cutoff| cutoff.max(now)),
        );
        preparation.targets.clear();
        preparation.preflight_inventory_received_at = None;
        preparation.diagnostic = None;
    }
    db::nic_firmware::baseline::update(txn, id, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Pending {
            preparation: preparation.clone(),
            scout: Some(IdleFirmwareScout {
                last_seen: now,
                site_cache_supported,
            }),
        });
    })
    .await?;
    Ok(())
}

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

/// Try to hold host and DPU eligibility stable through a Scout handout or empty
/// inventory publication. A busy dependency defers idle preparation.
///
/// # Arguments
/// * `api` - Configuration governing host health, SKU validation and power management.
/// * `txn` - Caller's transaction holding the host row.
/// * `id` - Ready host whose preflight eligibility is being checked.
pub(in crate::handlers) async fn idle_preflight_host(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    id: HostMachineId,
) -> CarbideResult<Option<HostMachine>> {
    // Automatic DPU reprovision locks only the DPU. Freeze new and existing
    // interface attachments before selecting the rows that must exclude it.
    if !db::machine::try_lock_by_id_for_update(txn.as_mut(), &id.into()).await?
        || db::machine::try_lock_host_interfaces(txn.as_mut(), &id).await?
            != db::machine::InterfaceAdmission::Acquired
        || !db::machine::try_lock_group_for_update(txn.as_mut(), &id.into()).await?
    {
        return Ok(None);
    }
    eligible_idle_host(api, txn, id).await
}

/// Recheck ordinary maintenance under the caller's host, interface and DPU locks.
/// The power controller persists its observations on a separate row.
async fn eligible_idle_host(
    api: &Api,
    txn: &mut db::Transaction<'_>,
    id: HostMachineId,
) -> CarbideResult<Option<HostMachine>> {
    if api.runtime_config.power_manager_options.enabled
        && !db::power_options::try_lock_for_read(&id, txn).await?
    {
        return Ok(None);
    }
    let current = db::managed_host::load_snapshot_with_hardware_info_scope(
        txn,
        &id.into(),
        LoadSnapshotOptions::default().with_host_health(api.runtime_config.host_health),
        HardwareInfoScope::WithoutComponents,
    )
    .await?
    .ok_or_else(|| CarbideError::NotFoundError {
        kind: "machine",
        id: id.to_string(),
    })?;
    if current.is_usable_as_instance(false).is_err()
        || current.host_snapshot.reset_requested.is_some()
        || crate::nic_firmware::locked_idle_wait_reason(txn, &current, &api.runtime_config)
            .await?
            .is_some()
    {
        return Ok(None);
    }
    Ok(Some(current.host_snapshot))
}

/// Match the one status read that this state revision requested. Report
/// publication and hardware dispatch can replace its inputs without advancing
/// the state version, so read them again under the same lock as the status write.
/// A saved result advances the controller revision for initial, assigned and
/// idle preparation. Idle hosts stay Ready. A delayed reply cannot qualify the next read.
///
/// # Arguments
/// * `api` - Database and rollout configuration for this bounded report attempt.
/// * `snapshot` - Host revision observed before locking; a changed revision defers the report.
/// * `results` - Read-only lockdown results from the authenticated host report.
pub(super) async fn persist_status(
    api: &Api,
    snapshot: &HostMachine,
    results: &[FirmwareLockdown],
) -> CarbideResult<bool> {
    let idle = matches!(snapshot.current_state(), ManagedHostState::Ready);
    if idle
        && !api
            .runtime_config
            .firmware_global
            .nic_firmware_updates_enabled
    {
        return Ok(false);
    }
    let version = snapshot.current_version();
    let version_text = version.to_string();
    if !results.iter().any(|result| result.version == version_text) {
        return Ok(false);
    }
    let mut txn = api.txn_begin().await?;
    let (host, mut preparation) = if idle {
        // Do not hold history while waiting behind a lifecycle writer's host
        // lock, or hold the host while waiting behind a DPU writer.
        if !db::sku::try_lock_for_machine_snapshot(&mut txn).await?
            || !db::machine::try_lock_machine_state_history(txn.as_mut(), &snapshot.id.into())
                .await?
            || !db::machine::try_lock_by_id_for_update(txn.as_mut(), &snapshot.id.into()).await?
        {
            return Ok(false);
        }
        let purpose = NicFirmwarePurpose::Baseline {
            continuation: NicFirmwareBaselineContinuation::InitialPreparation {
                skip_reboot_wait: true,
            },
        };
        if matches!(
            db::machine::prepare_nic_firmware_completion(
                &mut txn,
                &snapshot.id,
                version,
                &purpose,
            )
            .await?,
            ConditionalWrite::NotApplied(_)
        ) {
            return Ok(false);
        }
        let Some(pending) = preparation(&mut txn, snapshot.id, snapshot.current_state()).await?
        else {
            // Allocation can withdraw an idle request while Scout is reading.
            return Ok(false);
        };
        let Some(host) = eligible_idle_host(api, &mut txn, snapshot.id).await? else {
            return Ok(false);
        };
        (host, pending)
    } else {
        // Release locks the instance before the host. A tenant status result
        // must keep that same owner live until its revision is committed.
        let applied = match snapshot.current_state() {
            ManagedHostState::Assigned {
                instance_state: InstanceState::CheckingNicFirmware { instance_id, .. },
            } => {
                db::limit_scout_lock_wait(&mut txn).await?;
                match db::machine::prepare_nic_firmware_completion(
                    &mut txn,
                    &snapshot.id,
                    version,
                    &NicFirmwarePurpose::Allocation {
                        instance_id: *instance_id,
                        current_cards: None,
                    },
                )
                .await
                {
                    Err(error) if error.is_lock_not_available() => return Ok(false),
                    result => result?,
                }
            }
            _ => db::machine::lock_controller_state(&mut txn, &snapshot.id, version).await?,
        };
        if matches!(applied, ConditionalWrite::NotApplied(_)) {
            return Ok(false);
        }
        // The host is locked. A SKU replacement may need it before the
        // enriched snapshot can read the catalog, so yield this status reply.
        if !db::sku::try_lock_for_machine_snapshot(&mut txn).await? {
            return Ok(false);
        }
        let host = db::machine::find_one(&mut txn, &snapshot.id, Default::default())
            .await?
            .ok_or_else(|| CarbideError::NotFoundError {
                kind: "machine",
                id: snapshot.id.to_string(),
            })?;
        let Some(pending) = preparation(&mut txn, host.id, host.current_state()).await? else {
            return Ok(false);
        };
        (host, pending)
    };
    let Some(index) = preparation
        .targets
        .iter()
        .position(|t| t.lockdown.is_none())
    else {
        return Ok(false);
    };
    let target = &preparation.targets[index];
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
    let next = if idle {
        db::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
            if let Some(NicFirmwareIdleUpdate::Pending {
                preparation: saved, ..
            }) = &mut baseline.idle_update
            {
                *saved = preparation;
            }
        })
        .await?;
        ManagedHostState::Ready
    } else if let ManagedHostState::Assigned {
        instance_state: InstanceState::CheckingNicFirmware { instance_id, .. },
    } = host.current_state()
    {
        ManagedHostState::Assigned {
            instance_state: InstanceState::CheckingNicFirmware {
                instance_id: *instance_id,
                preparation,
            },
        }
    } else {
        ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        }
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

/// Only an outstanding unlock mutation can be replaced by a tenant inventory
/// request. A potentially submitted update must still look up its receipt.
pub(super) fn unlock_change(operation: &NicFirmwareOperation) -> bool {
    matches!(operation.phase, NicFirmwarePhase::Unlocking { .. })
        && operation.lockdown.step == NicFirmwareLockdownStep::Change
        && operation.lockdown.result.is_none()
}

/// Acquire the catalog read lock for a potentially eligible empty inventory
/// report. A busy catalog leaves the publisher free to retry the same scan.
///
/// # Arguments
/// * `txn` - Report transaction holding the host row, rolled back on error.
pub(in crate::handlers) async fn lock_for_empty_inventory(
    txn: &mut db::Transaction<'_>,
) -> CarbideResult<()> {
    if db::sku::try_lock_for_machine_snapshot(txn).await? {
        return Ok(());
    }
    Err(CarbideError::UnavailableError(
        "SKU catalog is busy, retry the MLX inventory report".into(),
    ))
}

/// The caller holds the host row. Accept an empty replacement only if this
/// enrolled operation could be polling for its missing physical target.
pub(in crate::handlers) async fn refresh_requested_after(
    txn: &mut db::Transaction<'_>,
    host_id: HostMachineId,
    operation: &NicFirmwareOperation,
) -> CarbideResult<Option<DateTime<Utc>>> {
    let Some(target) = operation.current_target() else {
        return Ok(None);
    };
    if may_request_target_inventory(operation) {
        let baseline = db::nic_firmware::baseline::find(&mut *txn, host_id)
            .await?
            .unwrap_or_default();
        if !includes_target(&baseline, target) || awaiting_receipt(&baseline, operation, target) {
            return Ok(None);
        }
    } else if !operation.purpose.is_enrolled_allocation() || !unlock_change(operation) {
        return Ok(None);
    }
    lock_for_empty_inventory(txn).await?;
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
/// choices after a config change. If the target disappears during an enrolled
/// allocation update, Scout keeps observing the possible handout for a receipt.
pub(super) async fn defer_mutation(
    txn: &mut db::Transaction<'_>,
    host_id: HostMachineId,
    operation: &NicFirmwareOperation,
    target: &NicFirmwareTarget,
    previous_contact: Option<DateTime<Utc>>,
) -> CarbideResult<Option<fac::Action>> {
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
    let receipt_required = if operation.purpose.is_enrolled_allocation() {
        // Keep the supervisor journal observable while the physical target is absent.
        matches!(operation.phase, NicFirmwarePhase::UpdatingFirmware { .. })
    } else {
        let baseline = db::nic_firmware::baseline::find(&mut *txn, host_id)
            .await?
            .unwrap_or_default();
        if baseline.initial_preparation.is_none() {
            return Ok(None);
        }
        if !includes_target(&baseline, target) {
            return Ok(Some(receipt_or_noop()));
        }
        awaiting_receipt(&baseline, operation, target)
    };
    // A replacement can hold the catalog while waiting on the locked host.
    // Keep the possible submission observable until Scout can recheck the card.
    if !db::sku::try_lock_for_machine_snapshot(txn).await? {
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
    if receipt_required {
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
