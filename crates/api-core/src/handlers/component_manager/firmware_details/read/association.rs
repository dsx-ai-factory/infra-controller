// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Connects entries only when the installed and expected readers identify the
//! same firmware on the same device. Their lists keep their original order.

use std::collections::HashMap;
use std::hash::Hash;

use component_manager::FirmwareComparisonInventory;
use model::firmware::{Firmware, FirmwareComponentType};

use super::{
    AssociationSource, ExpectedResult, InstalledResult, Instant, MemberResult, PendingEntry,
    Source, rpc,
};

/// Applies verified links after both reads finish and before their shared
/// deadline. A completed link survives other work exhausting that budget.
pub(super) fn link_inventory(entry: &mut PendingEntry<'_>, deadline: Instant) {
    if Instant::now() >= deadline {
        return;
    }
    let Some(installed) = &mut entry.details.actual else {
        return;
    };
    let Some(InstalledResult::Inventory(inventory)) = &mut installed.result else {
        return;
    };
    // A comparison can finish first. Keep its evidence until inventory arrives.
    let Some(source) = entry.association.take() else {
        return;
    };
    let desired = entry
        .details
        .desired
        .as_ref()
        .and_then(|expected| expected.result.as_ref());
    let pairs = match (source, installed.source, desired) {
        (AssociationSource::Host(firmware), Some(backend), Some(ExpectedResult::Host(host)))
            if backend == Source::Redfish as i32 =>
        {
            host_pairs(&inventory.entries, firmware, host, deadline)
        }
        (AssociationSource::Rms(rows), Some(backend), Some(ExpectedResult::Comparisons(_)))
            if backend == Source::Rms as i32
                && entry.rms_inventory_target.as_ref().is_some_and(|target| {
                    entry.comparison_rack == Some(&target.rack_id)
                        && target.node_id == entry.details.component_id
                }) =>
        {
            rms_pairs(&inventory.entries, &rows)
        }
        _ => return,
    };
    if Instant::now() < deadline {
        for (installed_index, expected_index) in pairs {
            inventory.entries[installed_index].expected_entry_index =
                u32::try_from(expected_index).ok();
        }
    }
}

/// The standalone updater tests its configured selectors against the Redfish
/// member's reported Id. The collection lookup ID and display name can differ.
fn host_pairs(
    inventory: &[rpc::ComponentFirmwareInventoryEntry],
    firmware: &Firmware,
    expected: &rpc::ComponentHostFirmwareExpectations,
    deadline: Instant,
) -> Vec<(usize, usize)> {
    // An unreadable member could match any configured selector. When its ID is
    // available but its version is missing, it only competes for matching types.
    let mut by_type = HashMap::new();
    let mut lookup_slots = HashMap::new();
    let mut pairable = Vec::with_capacity(inventory.len());
    for (index, entry) in inventory.iter().enumerate() {
        let Some(member) = component(entry) else {
            return Vec::new();
        };
        // The collection may list one resource repeatedly. Its two GETs can
        // return different Ids that would otherwise match different defaults.
        let previous = entry
            .inventory_id
            .as_deref()
            .and_then(|lookup| lookup_slots.insert(lookup, index));
        if let Some(previous) = previous {
            pairable[previous] = false;
        }
        let Some(id) = member.id.as_deref().filter(|id| !id.trim().is_empty()) else {
            return Vec::new();
        };
        let mut matching_types = 0;
        for &kind in firmware.components.keys() {
            if Instant::now() >= deadline {
                return Vec::new();
            }
            if firmware.matching_version_id(id, kind) {
                record_unique(&mut by_type, kind, index);
                matching_types += 1;
            }
        }
        pairable.push(
            previous.is_none()
                && matching_types == 1
                && member
                    .version
                    .as_deref()
                    .is_some_and(|v| !v.trim().is_empty()),
        );
    }

    // Defaults were sorted by configuration name, including the drive model.
    // Component types without a default can invalidate an overlapping selector
    // above, but have no expected entry of their own.
    by_type
        .into_iter()
        .filter_map(|(kind, installed)| {
            let installed = installed?;
            if kind == FirmwareComponentType::Unknown || !pairable[installed] {
                return None;
            }
            let name = kind.config_name();
            let index = expected
                .entries
                .binary_search_by(|row| row.component.as_str().cmp(&name))
                .ok()?;
            (!expected.entries[index].version.trim().is_empty()).then_some((installed, index))
        })
        .collect()
}

/// RMS can use a logical manifest name such as BMC for an installed name such
/// as MGX_FW_BMC_0. Its comparison must identify that installed name and the
/// exact version seen by the separate inventory call.
fn rms_pairs(
    inventory: &[rpc::ComponentFirmwareInventoryEntry],
    comparisons: &[(usize, FirmwareComparisonInventory)],
) -> Vec<(usize, usize)> {
    if comparisons.is_empty() {
        return Vec::new();
    }
    let mut observed = HashMap::new();
    for (index, member) in inventory.iter().enumerate() {
        let Some(member) = component(member) else {
            return Vec::new();
        };
        let Some(name) = member
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        else {
            return Vec::new();
        };
        // Padding can make a duplicate look unique. Keep the original spelling
        // as well because only byte-for-byte agreement can establish a link.
        record_unique(
            &mut observed,
            name.trim(),
            (index, name, member.version.as_deref()),
        );
    }
    // The RMS adapter counted name claims across every comparison, including
    // rows that supplied no usable version. It retained only unique claims.
    comparisons
        .iter()
        .filter_map(|(expected, row)| {
            let (installed, installed_name, actual_version) =
                observed.get(row.name.trim()).copied().flatten()?;
            (installed_name == row.name && actual_version == Some(row.version.as_str()))
                .then_some((installed, *expected))
        })
        .collect()
}

/// A second observation makes the key ambiguous even when a third repeats the
/// first value. Both firmware versions and row positions can be repeated.
fn record_unique<K: Eq + Hash, V>(map: &mut HashMap<K, Option<V>>, key: K, value: V) {
    map.entry(key)
        .and_modify(|entry| *entry = None)
        .or_insert(Some(value));
}

/// A member read error has no trusted component identity.
fn component(
    member: &rpc::ComponentFirmwareInventoryEntry,
) -> Option<&rpc::ComponentFirmwareInstalledComponent> {
    match member.result.as_ref()? {
        MemberResult::Component(component) => Some(component),
        MemberResult::Error(_) => None,
    }
}

#[cfg(test)]
mod tests;
