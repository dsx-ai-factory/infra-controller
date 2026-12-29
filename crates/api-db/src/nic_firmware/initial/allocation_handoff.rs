// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Confirm the frozen allocation against the latest physical inventory before tenant handoff.

use carbide_libmlx_model::firmware::FirmwareSpec;
use model::instance::snapshot::InstanceSnapshot;
use model::machine::HostMachine;
use model::machine::nic_firmware::baseline::{NicFirmwareBaseline, VerifiedNicFirmware};
use model::machine::nic_firmware::{NicFirmwareOperation, NicFirmwarePurpose};

use super::{Plan, SelectedCard, allocation_plan, assessment, current_inventory};

/// What must happen before the controller may hand the host to the tenant.
pub enum HandoffBlocker {
    /// Scout can supply another complete collection.
    Inventory(String),
    /// An operator must reconcile site policy or the saved allocation.
    Policy(String),
    /// A card outside the admitted write set now requires a firmware change.
    UnadmittedWrite(String),
}

/// Check that every written or already-current NIC still satisfies this allocation.
/// Callers authorizing handoff must hold the instance, host, interface and attached DPU
/// locks while reading these inputs and committing the result.
///
/// # Arguments
/// * `baseline` - Saved card verification, tenant-free approvals and outstanding writes.
/// * `host` - Host reloaded under those locks with its latest whole-host observation.
/// * `instance` - Locked allocation whose frozen policy determines the applicable cards.
/// * `operation` - Saved firmware operation completing independent lockdown verification.
/// * `legacy_owns` - Whether the live legacy writer has claimed a selected hardware pair.
pub fn check_allocation_handoff(
    baseline: &NicFirmwareBaseline,
    host: &HostMachine,
    instance: &InstanceSnapshot,
    operation: &NicFirmwareOperation,
    legacy_owns: impl Fn(&FirmwareSpec) -> bool,
) -> Result<(), HandoffBlocker> {
    use HandoffBlocker::{Inventory, Policy, UnadmittedWrite};
    let NicFirmwarePurpose::Allocation {
        instance_id,
        current_cards: Some(current_cards),
    } = &operation.purpose
    else {
        return Err(Policy(
            "missing tenant NIC firmware admission evidence".into(),
        ));
    };
    if instance.machine_id != host.id
        || *instance_id != instance.id
        || instance.deleted.is_some()
        || operation.targets.is_empty()
    {
        return Err(Policy(
            "tenant NIC firmware admission no longer matches this allocation".into(),
        ));
    }
    let Some(snapshot) = instance
        .nic_firmware_snapshot
        .as_ref()
        .filter(|s| s.check_before_handoff)
    else {
        return Err(Policy(
            "missing frozen tenant NIC firmware selection".into(),
        ));
    };
    let Some((report, received_at)) = current_inventory(host) else {
        return Err(Inventory(
            "waiting for current tenant NIC firmware inventory".into(),
        ));
    };
    let mut cards = match allocation_plan(host, Some(report), snapshot) {
        Plan::Selected(cards) => cards,
        // The frozen selection already passed admission. A changed report or
        // DPU association can temporarily make those selectors conflict.
        Plan::NeedInventory(reason) | Plan::InvalidSelection(reason) => {
            return Err(Inventory(reason));
        }
    };
    for card in &cards {
        let firmware = &card.resolution.entry.firmware;
        if legacy_owns(firmware) {
            return Err(Policy(format!(
                "legacy SuperNIC firmware controls {} (PN {}, PSID {}); resolve the conflicting site profile before tenant handoff",
                card.pci_name, firmware.part_number, firmware.psid
            )));
        }
    }
    let Some(verification) = baseline.restoring.as_ref().filter(|proof| {
        proof.operation_id == operation.operation_id && proof.cards.len() == operation.targets.len()
    }) else {
        return Err(Inventory(
            "waiting for this operation's verified NIC inventory".into(),
        ));
    };
    let Some(confirmed) = verification.confirmed_cards(&report.devices, &baseline.cards) else {
        return Err(Inventory(
            "waiting for distinct matching readbacks of the flashed NICs".into(),
        ));
    };

    // Verified cards follow operation order. Consume each selected row once so a missing
    // target cannot be replaced by an unrelated peer with the same image.
    for ((verified, (row, _)), target) in verification
        .cards
        .iter()
        .zip(confirmed)
        .zip(&operation.targets)
    {
        let Some(card) = take_selected_row(&mut cards, row) else {
            return Err(Inventory(format!(
                "flashed NIC {} is no longer selected",
                target.selector
            )));
        };
        if report.observed_at < verified.observed_at
            || received_at < verified.received_at
            || verified.selector != target.selector
            || card.pci_name != target.pci_name
            || card.resolution != target.resolution
            || !matches_selection(verified, &card)
            || !card.versions_match
        {
            return Err(Inventory(format!(
                "waiting for {} at {} with its verified firmware selection",
                target.selector, target.pci_name
            )));
        }
    }

    // Both versions and the saved image must still match for every unflashed peer,
    // including any additional card the latest survey found.
    for peer in current_cards {
        // A peer qualified at admission has to reappear under its own frozen identity.
        // A different current card cannot replace it, even with the same image.
        let row = peer
            .identity
            .device_index(&report.devices)
            .map_err(|error| Inventory(format!("waiting for the unflashed tenant NIC: {error}")))?;
        let Some(card) = take_selected_row(&mut cards, row) else {
            return Err(Inventory(format!(
                "waiting for unflashed NIC {} to match its frozen selection",
                peer.identity
            )));
        };
        if !matches_selection(peer, &card)
            || !assessment::firmware_is_current(&card, &report.devices[row], baseline)
        {
            return Err(Inventory(format!(
                "waiting for unflashed NIC {} to report its verified firmware",
                peer.identity
            )));
        }
    }
    for card in cards {
        if !assessment::firmware_is_current(&card, &report.devices[card.device_index], baseline) {
            return Err(UnadmittedWrite(format!(
                "additional tenant NIC {} at {} requires a firmware write outside the admitted operation; release and retry the allocation",
                card.selector, card.pci_name
            )));
        }
    }
    Ok(())
}

/// Remove the selected card for a physical report row so each obligation uses a distinct card.
fn take_selected_row(cards: &mut Vec<SelectedCard>, row: usize) -> Option<SelectedCard> {
    let index = cards.iter().position(|card| card.device_index == row)?;
    Some(cards.swap_remove(index))
}

/// Compare the exact profile revision and image that supplied this card's verification.
fn matches_selection(verified: &VerifiedNicFirmware, card: &SelectedCard) -> bool {
    verified.firmware == card.resolution.entry.firmware
        && verified.image == card.resolution.entry.image
        && verified.profile_id == card.resolution.profile_id
        && verified.profile_version == card.resolution.profile_version
}
