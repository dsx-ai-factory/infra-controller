// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_test_support::value_scenarios;
use model::instance::nic_firmware::InstanceNicFirmwareSnapshot;
use model::machine::MachineInterfaceSnapshot;
use model::nic_firmware::{NicFirmwareCardSelection, NicFirmwareSelectionScope};
use model::tenant::{TenantNicFirmwareConfig, TenantOrganizationId};
use model::test_support::machine_snapshot;

use super::tests::{card, site_catalog};
use super::*;

/// A host with a frozen tenant profile and no SPX attachment or managed DPU.
fn allocation() -> (HostMachine, InstanceNicFirmwareSnapshot) {
    let mut host: HostMachine = machine_snapshot::host_machine().into();
    host.status.interfaces.clear();
    let profile = site_catalog().profiles.remove(0);
    let org: TenantOrganizationId = "tenant".parse().unwrap();
    let snapshot = InstanceNicFirmwareSnapshot {
        tenant_organization_id: org.clone(),
        tenant: Some(TenantNicFirmwareConfig {
            organization_id: org,
            profile_id: Some(profile.id.clone()),
            version: ConfigVersion::initial(),
        }),
        machine_config_version: ConfigVersion::initial(),
        machine_profile_id: None,
        card_selections: vec![],
        profiles: vec![profile],
        targets: vec![],
        check_before_handoff: true,
    };
    (host, snapshot)
}

/// A complete collection, including any peers outside the allocation's firmware policy.
fn report(devices: Vec<MlxDeviceInfo>) -> MlxDeviceObservation {
    let now = Utc::now();
    MlxDeviceObservation {
        observed_at: now,
        received_at: Some(now),
        devices,
    }
}

#[test]
fn allocation_selects_all_matching_host_cards() {
    let (mut host, snapshot) = allocation();
    let mut other_psid = card(2);
    // Its reported PSID rules out every tenant entry even without a part number.
    other_psid.part_number = None;
    other_psid.psid = Some("other-psid".into());
    // A managed DPU reporting the exact same model remains owned by its DPU updater.
    let dpu = card(4);
    let mut link = MachineInterfaceSnapshot::mock_with_mac(dpu.base_mac.unwrap());
    link.attached_dpu_machine_id = Some(machine_snapshot::dpu_machine_id(0));
    host.status.interfaces.push(link);
    let inventory = report(vec![card(1), other_psid, card(3), dpu]);

    let Plan::Selected(cards) = allocation_plan(&host, Some(&inventory), &snapshot) else {
        panic!("expected the two matching host NICs");
    };
    assert_eq!(
        cards
            .iter()
            .map(|card| card.device_index)
            .collect::<Vec<_>>(),
        [0, 2]
    );
    let profile = &snapshot.profiles[0];
    for target in cards {
        assert_eq!(
            target.resolution.scope,
            NicFirmwareSelectionScope::Allocation
        );
        assert_eq!(target.resolution.profile_id, profile.id);
        assert_eq!(target.resolution.profile_version, profile.version);
        assert_eq!(target.resolution.entry, profile.config.entries[0]);
        assert!(target.versions_match);
    }
}

#[test]
fn allocation_distinguishes_incomplete_inventory_from_a_complete_nonmatch() {
    let (host, snapshot) = allocation();
    let mut partial = card(1);
    partial.psid = None;
    // An invalid identifier cannot establish that this is an unrelated card.
    let mut malformed = partial.clone();
    malformed.part_number = Some("x".repeat(257));
    let mut installed_only = card(1);
    installed_only.fw_version_running = None;
    let mut other_model = card(1);
    other_model.part_number = Some("other-part".into());
    let mut partial_other_model = other_model.clone();
    partial_other_model.psid = None;
    value_scenarios!(
        run = |inventory: Option<MlxDeviceObservation>| {
            match allocation_plan(&host, inventory.as_ref(), &snapshot) {
                Plan::NeedInventory(_) => None,
                Plan::Selected(cards) => Some(cards.len()),
                Plan::InvalidSelection(error) => panic!("valid frozen selection: {error}"),
            }
        };
        "missing hardware or running firmware requires another collection" {
            None => None,
            Some(report(vec![partial])) => None,
            Some(report(vec![malformed])) => None,
            Some(report(vec![installed_only])) => None,
        }
        "a different part number rules out the tenant selection" {
            Some(report(vec![other_model])) => Some(0),
            Some(report(vec![partial_other_model])) => Some(0),
        }
    );
}

#[test]
fn allocation_rejects_missing_conflicting_or_unsupported_frozen_selections() {
    let (host, mut conflicting) = allocation();
    let inventory = report(vec![card(1)]);
    let mut missing = conflicting.clone();
    missing.profiles.clear();
    // Release can restore firmware, but it cannot restore tenant device registers.
    let mut configured = conflicting.clone();
    let entry = &mut configured.profiles[0].config.entries[0];
    entry.device_config = Some(entry.image.clone());
    // The operator pin agrees on the displayed version but selects different bytes.
    let mut pin = conflicting.profiles[0].clone();
    pin.id = "operator-pin".parse().unwrap();
    pin.config.entries[0].image.sha256 = "ee".repeat(32);
    conflicting.card_selections.push(NicFirmwareCardSelection {
        selector: NicFirmwareCardSelector::Mac(inventory.devices[0].base_mac.unwrap()),
        profile_id: pin.id.clone(),
    });
    conflicting.profiles.push(pin);

    // Unlike an unpinned peer of another model, this MAC must resolve its explicit pin.
    let mut incomplete = inventory.clone();
    incomplete.devices[0].part_number = Some("other-part".into());
    incomplete.devices[0].psid = None;
    assert!(matches!(
        allocation_plan(&host, Some(&incomplete), &conflicting),
        Plan::NeedInventory(_)
    ));

    for (snapshot, reason) in [
        (missing, "missing"),
        (configured, "mlxconfig"),
        (conflicting, "conflict"),
    ] {
        let Plan::InvalidSelection(error) = allocation_plan(&host, Some(&inventory), &snapshot)
        else {
            panic!("expected a {reason} selection error");
        };
        assert!(error.contains(reason), "{error}");
    }
}
