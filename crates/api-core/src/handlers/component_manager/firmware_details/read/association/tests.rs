// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use model::firmware::{DriveModel, FirmwareComponent, FirmwareEntry};
use regex::Regex;

use super::*;
use crate::handlers::component_manager::firmware_details::host_defaults;

/// The two collectors use different identities. This fixture gives both an Id
/// and a name so each test can set the field that its source actually compares.
fn member(id: &str, name: &str, version: Option<&str>) -> rpc::ComponentFirmwareInventoryEntry {
    rpc::ComponentFirmwareInventoryEntry {
        result: Some(MemberResult::Component(
            rpc::ComponentFirmwareInstalledComponent {
                id: Some(id.into()),
                name: Some(name.into()),
                version: version.map(str::to_owned),
            },
        )),
        ..Default::default()
    }
}

/// RMS name and version must both agree with a unique live member before the
/// device's independently ordered lists can refer to each other.
#[test]
fn rms_pairs_preserve_only_uncontested_observations() {
    let mut inventory = vec![
        member("", "BMC", Some("v1")),
        // Per-instance RMS comparisons can repeat a logical ERoT selector
        // across physical names even when both report the same version.
        member("", "MGX_FW_ERoT_CPU_0", Some("erot-1")),
        member("", "MGX_FW_ERoT_BMC_0", Some("erot-1")),
        member("", "BIOS", Some("v2")),
        member("", "BIOS", Some("v2")),
        // Only the third BIOS has v1. The name is still shared by all three.
        member("", "BIOS", Some("v1")),
        member("", "NIC", Some("v2")),
        // Vendor padding cannot manufacture two unique names for the same GPU.
        member("", "GPU", Some("v1")),
        member("", " GPU ", Some("v1")),
        // A matching version alone and a difference only in name padding
        // each fall short of the exact corroboration required by RMS.
        member("", "unrelated", Some("v9")),
        member("", "padded", Some("v1")),
    ];
    let comparisons = [
        // The observed NIC version changed between the two reads.
        ("NIC", "v1"),
        // All three live BIOS entries compete for the same manifest row.
        ("BIOS", "v1"),
        // The healthy BMC's index differs in the two independently ordered lists.
        ("BMC", "v1"),
        ("MGX_FW_ERoT_BMC_0", "erot-1"),
        ("MGX_FW_ERoT_CPU_0", "erot-1"),
        ("GPU", "v1"),
        // Only the unrelated name has v9. A version-only fallback would link it.
        ("absent", "v9"),
        (" padded", "v1"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (name, version))| {
        (
            index,
            FirmwareComparisonInventory {
                name: name.into(),
                version: version.into(),
            },
        )
    })
    .collect::<Vec<_>>();

    let mut pairs = rms_pairs(&inventory, &comparisons);
    pairs.sort_unstable();
    assert_eq!(pairs, [(0, 2), (1, 4), (2, 3)]);

    // With no name for this member, even BMC uniqueness is uncertain.
    inventory.push(rpc::ComponentFirmwareInventoryEntry {
        result: Some(MemberResult::Error(Default::default())),
        ..Default::default()
    });
    assert!(rms_pairs(&inventory, &comparisons).is_empty());
}

/// A host default can use the updater's selector only when one configured type
/// identifies exactly one live member. Selectors without defaults still count.
#[test]
fn host_pairs_reject_overlapping_selectors_and_repeated_members() {
    let firmware = Firmware {
        components: [
            // BMC overlaps an enabled selector that has no default.
            (FirmwareComponentType::Bmc, "^controller$", true),
            (FirmwareComponentType::Uefi, "^controller$", false),
            // Both physical GPUs match the single GPU default.
            (FirmwareComponentType::Gpu, "^gpu-[0-9]+$", true),
            // A CEC member with a missing version still competes with its peer.
            (FirmwareComponentType::Cec, "^cec-[0-9]+$", true),
            (FirmwareComponentType::Cx7, "^adapter$", true),
            // The model in each drive reference selects a different expected
            // entry even though Redfish displays the same name for both disks.
            (
                FirmwareComponentType::Drive {
                    model: DriveModel::new("Model-A").unwrap(),
                },
                "^Drive_Model-A_",
                true,
            ),
            (
                FirmwareComponentType::Drive {
                    model: DriveModel::new("Model-B").unwrap(),
                },
                "^Drive_Model-B_",
                true,
            ),
            // The fallback component kind cannot identify physical firmware.
            (FirmwareComponentType::Unknown, "^unknown$", true),
        ]
        .into_iter()
        .map(|(kind, pattern, default)| {
            (
                kind,
                FirmwareComponent {
                    current_version_reported_as: Some(Regex::new(pattern).unwrap()),
                    known_firmware: vec![FirmwareEntry {
                        default,
                        version: "vendor-default".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )
        })
        .collect(),
        ..Default::default()
    };
    let mut inventory = ["controller", "gpu-0", "gpu-1", "unknown", "adapter"]
        .map(|id| member(id, "Software Inventory", Some("v1")))
        .to_vec();
    // Skipping the member without a version would give cec-0 the shared CEC
    // default. Both IDs are known, so neither can claim the adapter default.
    inventory.push(member("cec-0", "Software Inventory", Some("v1")));
    inventory.push(member("cec-1", "Software Inventory", None));
    // Initially each Redfish GET corresponds to a different listed resource.
    for (lookup, id) in [("slot-1", "Drive_Model-B_0"), ("slot-2", "Drive_Model-A_0")] {
        let mut drive = member(id, "Drive Firmware", Some("v1"));
        drive.inventory_id = Some(lookup.into());
        inventory.push(drive);
    }
    let expected = host_defaults(&firmware);
    let deadline = Instant::now() + super::super::READ_TIMEOUT;
    // Even a unique adapter cannot supply a version pair if Redfish omitted its version.
    let versionless = [member("adapter", "Software Inventory", None)];
    assert!(host_pairs(&versionless, &firmware, &expected, deadline).is_empty());

    let mut pairs = host_pairs(&inventory, &firmware, &expected, deadline);
    pairs.sort_unstable();
    assert_eq!(pairs, [(4, 2), (7, 4), (8, 3)]);

    // Two GETs for slot-1 disagree about the reported drive Id. Keep both
    // readings separate and allow the unrelated adapter to use its default.
    inventory[8].inventory_id = Some("slot-1".into());
    assert_eq!(
        host_pairs(&inventory, &firmware, &expected, deadline),
        [(4, 2)]
    );

    // An unreadable member could also be the adapter. Keep the default
    // independent until its physical membership can be established.
    inventory.push(rpc::ComponentFirmwareInventoryEntry {
        result: Some(MemberResult::Error(Default::default())),
        ..Default::default()
    });
    assert!(host_pairs(&inventory, &firmware, &expected, deadline).is_empty());
}

/// Either RMS read can finish first. A link needs both results from the same
/// source, rack and node within the shared budget. Both lists remain readable
/// when the optional link must be omitted.
#[test]
fn rms_links_require_both_reads_from_the_same_target_before_expiry() {
    use carbide_uuid::rack::RackId;
    use component_manager::firmware_inventory::RmsFirmwareInventoryTarget;

    use super::super::{ErrorCode, READ_TIMEOUT, expected_error, installed_error};

    let rack = RackId::new("rack-a");
    let target = Some(("rack-a", "managed-node"));
    let details = |source: Source, expected_index| {
        let mut installed = member("", "BMC", Some("installed"));
        installed.expected_entry_index = expected_index;
        rpc::ComponentFirmwareDetails {
            component_id: "managed-node".into(),
            actual: Some(rpc::ComponentFirmwareInstalled {
                source: Some(source as i32),
                result: Some(InstalledResult::Inventory(
                    rpc::ComponentFirmwareInventory {
                        entries: vec![installed],
                    },
                )),
                ..Default::default()
            }),
            desired: Some(rpc::ComponentFirmwareExpected {
                source: Some(Source::Rms as i32),
                result: Some(ExpectedResult::Comparisons(
                    rpc::ComponentFirmwareComparisons {
                        entries: vec![rpc::ComponentFirmwareComparison {
                            component: Some("BMC".into()),
                            proposed_version: Some("proposed".into()),
                            status: rpc::ComponentFirmwareComparisonStatus::Mismatched as i32,
                            ..Default::default()
                        }],
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        }
    };
    let complete = |source, reported: Option<(&str, &str)>| PendingEntry {
        details: details(source, None),
        endpoint: None,
        comparison_rack: Some(&rack),
        rms_inventory_target: reported.map(|(rack, node)| RmsFirmwareInventoryTarget {
            rack_id: RackId::new(rack),
            node_id: node.into(),
        }),
        association: Some(AssociationSource::Rms(vec![(
            0,
            FirmwareComparisonInventory {
                name: "BMC".into(),
                version: "installed".into(),
            },
        )])),
    };
    let deadline = Instant::now() + READ_TIMEOUT;

    for inventory_first in [true, false] {
        let mut entry = complete(Source::Rms, target);
        if inventory_first {
            // Core prepares an unavailable expected section until the comparison finishes.
            let desired = entry
                .details
                .desired
                .replace(expected_error(ErrorCode::DeadlineExceeded, Some(Source::Rms)).section);
            let comparison = entry.association.take();
            link_inventory(&mut entry, deadline);
            entry.details.desired = desired;
            entry.association = comparison;
        } else {
            // A completed comparison must survive the installed placeholder and
            // remain available when the RMS inventory and target arrive together.
            let actual = entry
                .details
                .actual
                .replace(installed_error(ErrorCode::EndpointUnavailable, None));
            let inventory_target = entry.rms_inventory_target.take();
            link_inventory(&mut entry, deadline);
            entry.details.actual = actual;
            entry.rms_inventory_target = inventory_target;
        }

        link_inventory(&mut entry, deadline);
        assert_eq!(
            entry.details,
            details(Source::Rms, Some(0)),
            "inventory first: {inventory_first}"
        );
    }

    for (case, source, reported, deadline) in [
        // A reassigned interface can retain its MAC when it moves to another node.
        (
            "reassigned node",
            Source::Rms,
            Some(("rack-a", "other-node")),
            deadline,
        ),
        // RMS scopes node IDs to racks.
        (
            "different rack",
            Source::Rms,
            Some(("rack-b", "managed-node")),
            deadline,
        ),
        // Legacy inventory with no resolved target remains independently readable.
        ("absent target", Source::Rms, None, deadline),
        // Even exact metadata on the correct device cannot link a different reader's data.
        (
            "foreign inventory source",
            Source::Redfish,
            target,
            deadline,
        ),
        // Ready results cannot grant the optional association a fresh budget.
        ("expired", Source::Rms, target, Instant::now()),
    ] {
        let mut entry = complete(source, reported);
        link_inventory(&mut entry, deadline);
        assert_eq!(entry.details, details(source, None), "{case}");
    }
}
