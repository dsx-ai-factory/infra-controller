// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_libmlx_model::device::info::MlxDeviceInfo;
use chrono::Utc;
use model::nic_firmware::{NicFirmwareCardSelection, NicFirmwareProfileConfig};
use model::test_support::{machine_snapshot, nic_firmware as fixtures};

use super::*;

/// One physical card with two stable identifiers. Only these fields enter the
/// selection decision; the reported firmware is deliberately newer than its target.
fn card(index: u8) -> MlxDeviceInfo {
    let entry = fixtures::target().resolution.entry;
    serde_json::from_value(serde_json::json!({
        "pci_name": format!("0000:{index:02x}:00.0"),
        "device_type": "ConnectX",
        "part_number": entry.firmware.part_number,
        "psid": entry.firmware.psid,
        "base_mac": format!("02:00:00:00:00:{index:02x}"),
        "base_guid": format!("card-{index}"),
        "fw_version_current": "9.0",
        "fw_version_running": "9.0",
    }))
    .unwrap()
}

/// Test only the evidence supplied to the preflight resolver. The manager tests
/// separately prove the database timestamps and the shared budget.
fn plan_for(
    host: &HostMachine,
    devices: Vec<MlxDeviceInfo>,
    profiles: &[NicFirmwareProfile],
) -> Result<Plan, PlanError> {
    let now = Utc::now();
    let inventory = MlxDeviceObservation {
        observed_at: now,
        received_at: Some(now),
        devices,
    };
    select_cards(host, &[], &inventory, &[], profiles)
}

fn profile() -> NicFirmwareProfile {
    let target = fixtures::target();
    NicFirmwareProfile {
        id: target.resolution.profile_id,
        version: target.resolution.profile_version,
        config: NicFirmwareProfileConfig {
            entries: vec![target.resolution.entry],
        },
    }
}

/// A card-specific choice can downgrade one of two identical NICs while another
/// already runs the host profile. The input inventory order does not choose the card.
#[test]
fn identical_cards_can_have_different_bundles() {
    let mut host: HostMachine = machine_snapshot::host_machine().into();
    host.status.interfaces.clear();
    let mut newer = profile();
    newer.config.entries[0].firmware.version = "9.0".into();
    let mut downgrade = profile();
    downgrade.id = "previous".parse().unwrap();
    let selected = NicFirmwareCardSelector::Mac(card(2).base_mac.unwrap());
    host.config.nic_firmware_profile_id = Some(newer.id.clone());
    host.config.nic_firmware_card_selections = vec![NicFirmwareCardSelection {
        selector: selected,
        profile_id: downgrade.id.clone(),
    }];
    // Scout and older stored reports can omit PCI domain zero. Keep the
    // public evidence intact and freeze the canonical slot for the supervisor.
    let mut short = card(2);
    short.pci_name = "02:00.0".into();
    let expected_guid = NicFirmwareCardSelector::Guid("card-2".into());
    // Explicit selection follows the physical card in either inventory order.
    for devices in [vec![short.clone(), card(1)], vec![card(1), short]] {
        let result = plan_for(&host, devices, &[newer.clone(), downgrade.clone()]).unwrap();
        assert_eq!(result.current.len(), 1);
        assert_eq!(result.current[0].resolution.profile_id, newer.id);
        assert_eq!(result.current[0].selector, fixtures::target().selector);
        assert_eq!(result.updates.len(), 1);
        assert_eq!(result.updates[0].selector, expected_guid);
        assert_eq!(result.updates[0].pci_name, "0000:02:00.0");
        assert_eq!(result.updates[0].resolution.profile_id, downgrade.id);
        assert_eq!(result.updates[0].lockdown, None);
    }
    // The same unlocked standalone card can use its GUID when its implicit
    // MAC is a device placeholder. An explicit MAC pin still requires that MAC.
    host.config.nic_firmware_card_selections.clear();
    host.config.nic_firmware_profile_id = Some(downgrade.id.clone());
    let mut placeholder = card(2);
    placeholder.base_mac = Some("00:00:00:00:00:00".parse().unwrap());
    let plan = plan_for(&host, vec![placeholder], &[downgrade]).unwrap();
    assert_eq!(plan.updates[0].selector, expected_guid);
}

/// An unchanged displayed version is not proof after a possibly delivered write
/// or after the operator selects different image bytes with that same version.
#[test]
fn matching_version_cannot_clear_restoration_or_approve_new_bytes() {
    let mut profile = profile();
    profile.config.entries[0].firmware.version = "9.0".into();
    let mut host: HostMachine = machine_snapshot::host_machine().into();
    host.status.interfaces.clear();
    host.config.nic_firmware_profile_id = Some(profile.id.clone());
    let confirmed = plan_for(&host, vec![card(1)], std::slice::from_ref(&profile))
        .unwrap()
        .current;
    assert_eq!(confirmed.len(), 1);
    let approved = NicFirmwareBaseline {
        cards: confirmed.clone(),
        ..Default::default()
    };
    // The dirty selector uses the card's other identity.
    host.status.nic_firmware_baseline = Some(NicFirmwareBaseline {
        restoration_targets: vec![NicFirmwareCardSelector::Guid("card-1".into())],
        ..approved.clone()
    });
    let dirty = plan_for(&host, vec![card(1)], std::slice::from_ref(&profile)).unwrap();
    assert!(dirty.current.is_empty());
    assert_eq!(dirty.updates[0].selector, confirmed[0].physical_identity());
    // A card that retains its GUID across a MAC change must still restore the
    // original bytes. A different card taking its slot cannot clear the debt.
    let mut renamed = card(1);
    renamed.base_mac = card(8).base_mac;
    let mut outstanding = approved.clone();
    outstanding.invalidate(confirmed[0].selector.clone());
    host.status.nic_firmware_baseline = Some(outstanding.clone());
    let planned = plan_for(&host, vec![renamed.clone()], std::slice::from_ref(&profile)).unwrap();
    assert!(planned.current.is_empty());
    assert_eq!(
        planned.updates[0].selector,
        confirmed[0].physical_identity()
    );
    let mut restored = confirmed[0].clone();
    restored.selector = NicFirmwareCardSelector::Guid("card-1".into());
    outstanding
        .approve(vec![restored.clone()], &[renamed])
        .unwrap();
    assert!(outstanding.restoration_targets.is_empty());
    assert_eq!(outstanding.cards, [restored]);
    // A new card can take the old MAC. Its exact current version can be
    // approved separately but cannot pay the original physical card's debt.
    let mut replacement = card(1);
    replacement.base_guid = Some("replacement".into());
    let replacement_approval = plan_for(
        &host,
        vec![replacement.clone()],
        std::slice::from_ref(&profile),
    )
    .unwrap()
    .current;
    let mut old = approved.clone();
    old.invalidate(confirmed[0].selector.clone());
    old.checked_cards.push(confirmed[0].selector.clone());
    old.approve(replacement_approval, std::slice::from_ref(&replacement))
        .unwrap();
    assert_eq!(old.checked_cards, [confirmed[0].physical_identity()]);
    // The MAC now resolves to the replacement; Ready still requires the original GUID.
    let now = Utc::now();
    host.status.mlx_device_observation = Some(MlxDeviceObservation {
        devices: vec![replacement],
        observed_at: now,
        received_at: Some(now),
    });
    assert!(!approved_cards_are_current(&host, &old));
    assert_eq!(old.restoration_targets, [confirmed[0].physical_identity()]);
    assert_eq!(old.cards.len(), 2);
    assert_eq!(old.cards[0].selector, confirmed[0].physical_identity());
    assert_eq!(
        old.cards[1].physical_identity(),
        NicFirmwareCardSelector::Guid("replacement".into())
    );
    // Clean hardware still cannot vouch for unobserved replacement bytes.
    host.status.nic_firmware_baseline = Some(approved);
    profile.config.entries[0].image.sha256 = "19".repeat(32);
    let edited = plan_for(&host, vec![card(1)], std::slice::from_ref(&profile)).unwrap();
    assert!(edited.current.is_empty());
    assert_eq!(
        edited.updates[0].resolution.entry,
        profile.config.entries[0]
    );
}

/// Changing the pin to MAC does not make a previously approved GUID a new card.
#[test]
fn mac_pin_requires_evidence_for_a_previous_guid_approval() {
    let mut host: HostMachine = machine_snapshot::host_machine().into();
    host.status.interfaces.clear();
    let mut desired = profile();
    desired.config.entries[0].firmware.version = "9.0".into();
    let guid = NicFirmwareCardSelector::Guid("card-1".into());
    host.config.nic_firmware_card_selections = vec![NicFirmwareCardSelection {
        selector: guid.clone(),
        profile_id: desired.id.clone(),
    }];
    let cards = plan_for(&host, vec![card(1)], std::slice::from_ref(&desired))
        .unwrap()
        .current;
    assert_eq!(cards[0].selector, guid);
    host.status.nic_firmware_baseline = Some(NicFirmwareBaseline {
        cards,
        ..Default::default()
    });
    desired.config.entries[0].image.sha256 = "19".repeat(32);
    host.config.nic_firmware_card_selections[0].selector =
        NicFirmwareCardSelector::Mac(card(1).base_mac.unwrap());
    let missing_guid = MlxDeviceInfo {
        base_guid: None,
        ..card(1)
    };
    assert!(matches!(
        plan_for(&host, vec![missing_guid.clone()], std::slice::from_ref(&desired)),
        Err(PlanError::Inventory(reason)) if reason.contains("previously observed hardware GUID")
    ));
    let recovered = plan_for(&host, vec![card(1)], std::slice::from_ref(&desired)).unwrap();
    assert!(recovered.current.is_empty());
    assert_eq!(recovered.updates[0].selector, guid);
    assert_eq!(
        recovered.updates[0].resolution.entry,
        desired.config.entries[0]
    );
    // The original GUID seen on another card rules out this ambiguity.
    let known_card = MlxDeviceInfo {
        base_guid: card(1).base_guid,
        ..card(2)
    };
    let new_card = plan_for(&host, vec![missing_guid, known_card], &[desired]).unwrap();
    assert_eq!(new_card.current.len(), 1);
    assert_eq!(
        new_card.current[0].selector,
        host.config.nic_firmware_card_selections[0].selector
    );
}

/// A completed discovery may consume its one-time skip only for the approved
/// physical card. A replacement that reports exactly the same version still needs a check.
#[crate::sqlx_test]
async fn discovery_rechecks_a_replacement_card_before_releasing_qualification(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::TransactionVending as _;
    let mut txn = pool.txn_begin().await?;
    let mut desired = profile();
    desired.config.entries[0].firmware.version = "9.0".into();
    let mut other_entry = desired.config.entries[0].clone();
    other_entry.firmware.psid = "other-psid".into();
    desired.config.entries.push(other_entry.clone());
    let mut configured = other_entry.clone();
    configured.firmware.psid = "configured-psid".into();
    configured.device_config = Some(configured.image.clone());
    desired.config.entries.push(configured);
    let selected = crate::nic_firmware::create(&mut txn, &desired.id, &desired.config).await?;
    let mut host: HostMachine = machine_snapshot::host_machine().into();
    host.status.interfaces.clear();
    let hardware = NicFirmwareHardware {
        part_number: card(1).part_number.unwrap(),
        psid: card(1).psid.unwrap(),
    };
    let site =
        crate::nic_firmware::set_site_selection(&mut txn, &hardware, &selected.id, None).await?;
    // Create the approval from the same site selection that owns the final check.
    let now = Utc::now();
    let observation = MlxDeviceObservation {
        devices: vec![card(1)],
        observed_at: now,
        received_at: Some(now),
    };
    let cards = plan(&mut *txn, &host, &[], &observation)
        .await?
        .unwrap_or_else(|_| panic!("current site card should resolve"))
        .current;
    host.status.nic_firmware_baseline = Some(NicFirmwareBaseline {
        checked_cards: cards.iter().map(|c| c.selector.clone()).collect(),
        cards,
        preparation_checked: true,
        ..Default::default()
    });
    for (devices, matches) in [
        // The confirmed card can finish the existing preparation.
        (vec![card(1)], true),
        // An identical model on another card cannot inherit that confirmation.
        (vec![card(2)], false),
        // An empty report must not vacuously confirm the previously selected site card.
        (vec![], false),
    ] {
        let observed_at = now + chrono::Duration::microseconds(1);
        host.status.mlx_device_observation = Some(MlxDeviceObservation {
            observed_at,
            received_at: Some(observed_at),
            devices,
        });
        assert_eq!(selection_is_current(&mut txn, &host).await?, matches);
    }
    // A later hardware command invalidates absence too. A genuinely newer
    // observation can still confirm the host has no card for the site default.
    host.status.nic_firmware_baseline = Some(NicFirmwareBaseline::default());
    let received = host
        .status
        .mlx_device_observation
        .as_ref()
        .unwrap()
        .received_at
        .unwrap();
    host.status.hardware_dispatch = Some(model::hardware_dispatch::HardwareDispatch {
        token: uuid::Uuid::new_v4(),
        owner: model::hardware_dispatch::HardwareDispatchOwner::MlxAdmin {
            machine_id: host.id.into(),
            command: model::hardware_dispatch::MlxAdminCommand::ConfigSet,
        },
        started_at: received - chrono::Duration::seconds(1),
        settled_at: Some(received),
    });
    assert!(!selection_is_current(&mut txn, &host).await?);
    let fresh = received + chrono::Duration::microseconds(1);
    let report = host.status.mlx_device_observation.as_mut().unwrap();
    report.observed_at = fresh;
    report.received_at = Some(fresh);
    assert!(selection_is_current(&mut txn, &host).await?);
    host.status.hardware_dispatch = None;
    host.status.nic_firmware_baseline = None;
    host.config.nic_firmware_profile_id = Some(selected.id.clone());
    let dmi = host
        .status
        .hardware_info
        .as_ref()
        .unwrap()
        .dmi_data
        .as_ref()
        .unwrap();
    let platform = NicFirmwarePlatform {
        sys_vendor: dmi.sys_vendor.clone(),
        product_name: dmi.product_name.clone(),
        part_number: hardware.part_number.clone(),
        psid: hardware.psid.clone(),
        options: fixtures::operation().options,
    };
    let mut wrong_host = platform.clone();
    wrong_host.product_name.push_str("-other");
    let mut other_platform = platform.clone();
    other_platform.psid = other_entry.firmware.psid.clone();
    other_platform.options.activation =
        model::machine::nic_firmware::NicFirmwareActivation::CardReset {
            reset_level: 3,
            post_reset_verify_retry_interval_seconds: None,
            post_reset_verify_timeout_seconds: None,
        };
    let outdated = |index| MlxDeviceInfo {
        fw_version_current: Some("8.0".into()),
        fw_version_running: Some("8.0".into()),
        ..card(index)
    };
    let other_card = MlxDeviceInfo {
        psid: Some(other_entry.firmware.psid),
        ..outdated(2)
    };
    let now = Utc::now();
    let fresh_preparation = || NicFirmwarePreparation {
        skip_reboot_wait: true,
        requested_at: now - chrono::Duration::seconds(1),
        targets: vec![],
        retry_inventory_after: None,
        preflight_inventory_received_at: None,
        observed_dispatch: None,
        diagnostic: None,
    };
    let purpose = NicFirmwarePurpose::Baseline {
        continuation: NicFirmwareBaselineContinuation::InitialPreparation {
            skip_reboot_wait: true,
        },
    };
    for (devices, legacy_pairs, platforms, rejection) in [
        // A version-only approval needs no activation policy.
        (vec![card(1)], vec![], vec![], None),
        // Active legacy control excludes exact-version approvals too.
        (
            vec![card(1)],
            vec![(hardware.part_number.clone(), hardware.psid.clone())],
            vec![],
            Some("selected card also has a legacy SuperNIC firmware profile"),
        ),
        // Even at the requested version, a bundle requiring mlxconfig parameters
        // cannot be approved or sent to Scout by initial firmware preparation.
        (
            vec![MlxDeviceInfo {
                psid: Some("configured-psid".into()),
                ..card(2)
            }],
            vec![],
            vec![],
            Some(
                "select a firmware-only entry for test-card/configured-psid during initial host preparation (profile baseline requires mlxconfig parameters)",
            ),
        ),
        // Correct card model on an unqualified host must never reach lockdown preflight.
        (
            vec![outdated(1)],
            vec![],
            vec![wrong_host],
            Some("selected NIC firmware is not qualified for this platform"),
        ),
        // Independently qualified cards must agree on the one host activation.
        (
            vec![outdated(1), other_card],
            vec![],
            vec![platform.clone(), other_platform],
            Some("selected cards require conflicting host activation options"),
        ),
    ] {
        host.status.mlx_device_observation = Some(MlxDeviceObservation {
            devices,
            observed_at: now,
            received_at: Some(now),
        });
        let mut preparation = fresh_preparation();
        let policy = PreparationPolicy {
            enabled: true,
            platforms: &platforms,
            legacy_pairs: &legacy_pairs,
            delivery: Default::default(),
        };
        let result = evaluate(
            &mut txn,
            &host,
            &mut preparation,
            true,
            &policy,
            purpose.clone(),
        )
        .await?;
        match (rejection, result) {
            (
                None,
                Decision::Ready {
                    baseline,
                    operation: None,
                },
            ) => assert_eq!(baseline.cards.len(), 1),
            (Some(rejection), Decision::Wait(reason)) => {
                assert_eq!(reason.to_string(), rejection);
                assert!(preparation.targets.is_empty());
            }
            _ => panic!("unexpected platform policy decision"),
        }
    }
    // The two platform entries express the same active post-reset timing.
    // Keep the first card’s omitted defaults in the frozen operation.
    let mut platform = platform;
    platform.options.verify_version = true;
    let activation =
        |interval, timeout| model::machine::nic_firmware::NicFirmwareActivation::CardReset {
            reset_level: 3,
            post_reset_verify_retry_interval_seconds: interval,
            post_reset_verify_timeout_seconds: timeout,
        };
    platform.options.activation = activation(None, None);
    let mut explicit = platform.clone();
    explicit.psid = "other-psid".into();
    explicit.options.activation = activation(Some(10), Some(1800));
    let platforms = [platform, explicit];
    let policy = PreparationPolicy {
        enabled: true,
        platforms: &platforms,
        legacy_pairs: &[],
        delivery: Default::default(),
    };
    // Lockdown status can identify a card by GUID, but unlocking it needs its MAC.
    // Core must ask Scout for a newer report instead of polling the key database.
    let mut guid_only = outdated(1);
    guid_only.base_mac = None;
    host.status.mlx_device_observation.as_mut().unwrap().devices = vec![guid_only];
    let mut missing_mac = fresh_preparation();
    assert!(matches!(
        evaluate(
            &mut txn,
            &host,
            &mut missing_mac,
            true,
            &policy,
            purpose.clone()
        )
        .await?,
        Decision::Wait(_)
    ));
    missing_mac.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Locked);
    let Decision::Wait(reason) = evaluate(
        &mut txn,
        &host,
        &mut missing_mac,
        true,
        &policy,
        purpose.clone(),
    )
    .await?
    else {
        panic!("locked NIC needs a new inventory report with its MAC");
    };
    assert_eq!(reason.to_string(), "waiting for the locked NIC's base MAC");
    assert_eq!(missing_mac.retry_inventory_after, Some(now));

    // A stopped two-card update must be able to repair its first card after the
    // operator deselects the untouched one. A current sibling keeps its approval.
    let mut untouched = outdated(3);
    untouched.psid = Some("other-psid".into());
    host.status.mlx_device_observation.as_mut().unwrap().devices =
        vec![outdated(1), card(2), untouched];

    let mut pending = fresh_preparation();
    assert!(matches!(
        evaluate(
            &mut txn,
            &host,
            &mut pending,
            true,
            &policy,
            purpose.clone()
        )
        .await?,
        Decision::Wait(_)
    ));
    assert_eq!(pending.targets.len(), 2);
    for target in &mut pending.targets {
        target.lockdown = Some(NicFirmwareLockdownStatus::Unlocked);
    }
    let Decision::Ready {
        mut baseline,
        operation: Some(operation),
    } = evaluate(
        &mut txn,
        &host,
        &mut pending,
        true,
        &policy,
        purpose.clone(),
    )
    .await?
    else {
        panic!("both selected cards should reserve the host slot");
    };
    assert_eq!(operation.options, platforms[0].options);
    // A different active readback interval really does require a separate operation.
    let mut conflicting = platforms.clone();
    conflicting[1].options.activation = activation(Some(11), Some(1800));
    assert_eq!(
        execution_options(
            &host,
            &pending.targets,
            &PreparationPolicy {
                platforms: &conflicting,
                ..policy
            }
        ),
        Err("selected cards require conflicting host activation options")
    );
    assert!(baseline.checked_cards.is_empty());
    assert_eq!(
        baseline.current_siblings,
        [NicFirmwareCardSelector::Guid("card-2".into())]
    );
    let first = &operation.targets[0];
    assert_eq!(first.pci_name, "0000:01:00.0");
    assert!(baseline.checkpoint_firmware_write(&operation.operation_id, &first.selector));
    host.status.nic_firmware_baseline = Some(baseline);
    // A visible dirty card with no policy needs an operator edit. When the site
    // restores its selection, an absent dirty card needs Scout to collect again.
    host.config.nic_firmware_profile_id = None;
    crate::nic_firmware::clear_site_selection(&mut txn, &hardware, site.version).await?;
    let mut repair = fresh_preparation();
    let Decision::Wait(reason) =
        evaluate(&mut txn, &host, &mut repair, true, &policy, purpose.clone()).await?
    else {
        panic!("a dirty card still needs a selected profile");
    };
    assert_eq!(
        reason.to_string(),
        "a NIC requiring baseline restoration has no current selected profile"
    );
    assert!(repair.retry_inventory_after.is_none());
    let site =
        crate::nic_firmware::set_site_selection(&mut txn, &hardware, &selected.id, None).await?;
    let report = host.status.mlx_device_observation.as_mut().unwrap();
    let missing = report.devices.remove(0);
    let incomplete = report.observed_at;
    let Decision::Wait(reason) =
        evaluate(&mut txn, &host, &mut repair, true, &policy, purpose.clone()).await?
    else {
        panic!("an absent possibly written card must wait for inventory");
    };
    assert_eq!(
        reason.to_string(),
        "waiting for current inventory of a NIC requiring baseline restoration"
    );
    assert_eq!(repair.retry_inventory_after, Some(incomplete));
    assert!(repair.targets.is_empty());
    let report = host.status.mlx_device_observation.as_mut().unwrap();
    report.devices.insert(0, missing);
    report.observed_at = incomplete + chrono::Duration::microseconds(1);
    report.received_at = Some(report.observed_at);
    let status = evaluate(&mut txn, &host, &mut repair, true, &policy, purpose.clone()).await?;
    assert!(matches!(status, Decision::Wait(_)));
    let [target] = repair.targets.as_mut_slice() else {
        panic!("only the possibly written card needs repair");
    };
    assert_eq!(target.selector, first.selector);
    target.lockdown = Some(NicFirmwareLockdownStatus::Unlocked);
    let Decision::Ready {
        mut baseline,
        operation: Some(repair),
    } = evaluate(&mut txn, &host, &mut repair, true, &policy, purpose.clone()).await?
    else {
        panic!("the deselected sibling cannot hold up the repair");
    };
    assert_eq!(repair.targets.len(), 1);
    assert_eq!(repair.targets[0].selector, first.selector);
    assert_eq!(baseline.cards.len(), 1);
    assert_eq!(
        baseline.cards[0].physical_identity(),
        NicFirmwareCardSelector::Guid("card-2".into())
    );
    // The repaired card now reports its target. A site-selected sibling was
    // already current when the repair started and needs fresh evidence too.
    let report = host.status.mlx_device_observation.as_mut().unwrap();
    report.devices = vec![card(1)];
    let fresh = Utc::now();
    report.observed_at = fresh;
    report.received_at = Some(fresh);
    // The completion receipt, unlike ordinary inventory, authorizes approval
    // of the repaired bytes. Build that expected approval from the clean report.
    host.status.nic_firmware_baseline = None;
    let confirmed = plan(
        &mut *txn,
        &host,
        &[],
        host.status.mlx_device_observation.as_ref().unwrap(),
    )
    .await?
    .unwrap_or_else(|_| panic!("updated card should resolve"))
    .current;
    // Model the repair completing before the following platform checks.
    baseline.approve(
        confirmed,
        &host.status.mlx_device_observation.as_ref().unwrap().devices,
    )?;
    baseline.finish_initial_update(&repair.targets);
    baseline.qualification_required = true;
    host.status.nic_firmware_baseline = Some(baseline);
    host.config.nic_firmware_profile_id = None;
    assert!(!selection_is_current(&mut txn, &host).await?);
    host.status
        .mlx_device_observation
        .as_mut()
        .unwrap()
        .devices
        .push(card(2));
    assert!(selection_is_current(&mut txn, &host).await?);
    // A newly discovered site-selected sibling is already at target while the
    // first card still needs qualification. Both must remain visible at Ready.
    let mut expanded = host.clone();
    let report = expanded.status.mlx_device_observation.as_mut().unwrap();
    report.devices.push(card(4));
    let Decision::Ready {
        baseline,
        operation: None,
    } = evaluate(
        &mut txn,
        &expanded,
        &mut fresh_preparation(),
        true,
        &policy,
        purpose,
    )
    .await?
    else {
        panic!("the new sibling already runs the selected firmware");
    };
    assert_eq!(baseline.checked_cards.len(), 3);
    assert!(baseline.checked_cards.contains(&first.selector));
    assert!(
        baseline
            .checked_cards
            .contains(&NicFirmwareCardSelector::Guid("card-4".into()))
    );
    expanded.status.nic_firmware_baseline = Some(baseline);
    assert!(selection_is_current(&mut txn, &expanded).await?);
    let report = expanded.status.mlx_device_observation.as_mut().unwrap();
    assert_eq!(report.devices.pop().unwrap().base_guid, card(4).base_guid);
    report.observed_at += chrono::Duration::microseconds(1);
    report.received_at = Some(report.observed_at);
    assert!(!selection_is_current(&mut txn, &expanded).await?);
    crate::nic_firmware::clear_site_selection(&mut txn, &hardware, site.version).await?;
    assert!(selection_is_current(&mut txn, &host).await?);
    // A later platform boot invalidates the earlier report. Updating only its
    // receipt time cannot make a collection from before that boot current.
    host.status.last_reboot_time = Some(fresh);
    let after_boot = fresh + chrono::Duration::seconds(1);
    host.status
        .mlx_device_observation
        .as_mut()
        .unwrap()
        .received_at = Some(after_boot);
    assert!(!selection_is_current(&mut txn, &host).await?);
    host.status
        .mlx_device_observation
        .as_mut()
        .unwrap()
        .observed_at = after_boot;
    assert!(selection_is_current(&mut txn, &host).await?);
    // Even after deselection, a duplicate PCI slot cannot verify the approved card.
    let mut sibling = card(5);
    sibling.pci_name = "0000:01:00.1".into();
    host.status
        .mlx_device_observation
        .as_mut()
        .unwrap()
        .devices
        .push(sibling);
    assert!(!selection_is_current(&mut txn, &host).await?);
    host.status
        .mlx_device_observation
        .as_mut()
        .unwrap()
        .devices
        .clear();
    assert!(!selection_is_current(&mut txn, &host).await?);
    Ok(())
}

/// A locked card may only use its own settled hardware key version. A sibling's
/// key and an in-progress rotation do not authorize the frozen unlock policy.
#[crate::sqlx_test]
async fn locked_card_needs_its_own_settled_key(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::TransactionVending as _;
    use crate::credential_rotation::CredentialRotationType::LockdownIkm;
    use crate::credential_rotation::{self};
    let mut txn = pool.txn_begin().await?;
    let now = Utc::now();
    let mut inventory = MlxDeviceObservation {
        observed_at: now,
        received_at: Some(now),
        devices: vec![card(1), card(2)],
    };
    let saved = fixtures::target();
    let target = NicFirmwarePreparationTarget {
        selector: NicFirmwareCardSelector::Guid("card-2".into()),
        pci_name: card(2).pci_name,
        resolution: saved.resolution,
        lockdown: Some(NicFirmwareLockdownStatus::Locked),
    };
    // A missing inventory MAC and an unsettled key require different retry sources.
    let mac = inventory.devices[1].base_mac.take().unwrap();
    assert_eq!(
        lockdown_policy(&mut txn, &target, &inventory).await?,
        Err(LockdownWait::MissingMac)
    );
    inventory.devices[1].base_mac = Some(mac);
    credential_rotation::record_device_enrolled(
        &mut txn,
        card(1).base_mac.unwrap(),
        LockdownIkm,
        Some(9),
    )
    .await?;
    assert_eq!(
        lockdown_policy(&mut txn, &target, &inventory).await?,
        Err(LockdownWait::KeyVersion)
    );
    credential_rotation::record_device_enrolled(&mut txn, mac, LockdownIkm, Some(1)).await?;
    credential_rotation::mark_device_rotating_to_version(&mut txn, mac, LockdownIkm, 2).await?;
    assert_eq!(
        lockdown_policy(&mut txn, &target, &inventory).await?,
        Err(LockdownWait::KeyVersion)
    );
    assert!(matches!(
        credential_rotation::promote_rotating_to_current(&mut txn, mac, LockdownIkm).await?,
        ConditionalWrite::Applied(())
    ));
    assert_eq!(
        lockdown_policy(&mut txn, &target, &inventory).await?,
        Ok(NicFirmwareLockdownPolicy::Locked {
            ikm_version: 2,
            mac_address: mac
        })
    );
    Ok(())
}

/// Another model's site default can use a catalog format that this Core cannot
/// decode. Consult it only to decide whether an incomplete card might be selected.
#[crate::sqlx_test]
async fn catalog_lookup_only_reads_profiles_for_selected_hardware(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::TransactionVending as _;
    let mut txn = pool.txn_begin().await?;
    let desired = profile();
    let selected = crate::nic_firmware::create(&mut txn, &desired.id, &desired.config).await?;
    let card = card(1);
    let part = card.part_number.clone().unwrap();
    let psid = card.psid.clone().unwrap();
    let hardware = NicFirmwareHardware {
        part_number: part.clone(),
        psid: psid.clone(),
    };
    crate::nic_firmware::set_site_selection(&mut txn, &hardware, &selected.id, None).await?;
    sqlx::query("INSERT INTO nic_firmware_profiles (id, config, version) VALUES ('other-model', 'null', $1)")
        .bind(selected.version).execute(&mut *txn).await?;
    sqlx::query("INSERT INTO nic_firmware_site_defaults (part_number, psid, profile_id, version) VALUES ($1, 'OTHER', 'other-model', $2)")
        .bind(&part).bind(selected.version).execute(&mut *txn).await?;
    let mut host: HostMachine = machine_snapshot::host_machine().into();
    host.status.interfaces.clear();
    let now = Utc::now();
    let mut inventory = MlxDeviceObservation {
        devices: vec![card],
        observed_at: now,
        received_at: Some(now),
    };
    // The observed pair matches one row even though two site defaults share its part number.
    let Ok(chosen) = plan(&mut txn, &host, &[], &inventory).await? else {
        panic!("expected an exact site selection");
    };
    assert_eq!(chosen.updates[0].resolution.profile_id, selected.id);
    // A partial card with a possible default needs a fresh inventory, without loading either profile.
    inventory.devices[0].psid = None;
    assert!(matches!(
        plan(&mut txn, &host, &[], &inventory).await?,
        Err(PlanError::Inventory(_))
    ));
    // A known nonmatching part number rules out both site defaults, even without the PSID.
    inventory.devices[0].part_number = Some("OTHER-PART".into());
    let Ok(unselected) = plan(&mut txn, &host, &[], &inventory).await? else {
        panic!("unselected hardware should pass");
    };
    assert!(unselected.updates.is_empty() && unselected.current.is_empty());
    Ok(())
}

/// An unselected card can skip, but an explicit pin with missing physical or
/// version evidence cannot quietly become an empty or already-current plan.
#[test]
fn ambiguous_or_incomplete_selection_blocks_preparation() {
    let profile = profile();
    type Setup = fn(&mut HostMachine, &mut Vec<MlxDeviceInfo>);
    let cases: &[(&str, Setup, PlanError)] = &[
        // A card can disappear after the operator selected it.
        (
            "missing pinned card",
            |_, devices| devices.clear(),
            PlanError::Inventory("does not match any observed device".into()),
        ),
        // DPU-only inventory is just as empty for a saved machine selection.
        (
            "machine profile with only managed DPUs",
            |host, devices| {
                host.config.nic_firmware_profile_id = Some(
                    host.config
                        .nic_firmware_card_selections
                        .remove(0)
                        .profile_id,
                );
                host.status
                    .interfaces
                    .iter_mut()
                    .find(|i| i.attached_dpu_machine_id.is_some())
                    .unwrap()
                    .mac_address = devices[0].base_mac.unwrap();
            },
            PlanError::Inventory("no observed eligible hardware".into()),
        ),
        // A short address must identify the same reset boundary as its full spelling.
        (
            "another function",
            |_, devices| {
                let mut other = card(2);
                other.pci_name = "01:00.1".into();
                devices.push(other);
            },
            PlanError::Inventory("multiple PCI functions".into()),
        ),
        // An installed image need not be running yet.
        (
            "unknown running version",
            |host, devices| {
                host.status.interfaces.clear();
                devices[0].fw_version_running = None;
            },
            PlanError::Inventory("installed and running".into()),
        ),
        // A plausible but unmatched base MAC does not identify an attached DPU on any card.
        (
            "missing attached DPU",
            |_, _| {},
            PlanError::Inventory("cannot exclude an attached managed DPU".into()),
        ),
        // A matching version on an impossible device address proves nothing.
        (
            "invalid BDF",
            |_, devices| devices[0].pci_name = "0000:01:20.0".into(),
            PlanError::Inventory("valid PCI BDF".into()),
        ),
        // An explicit selection of a DPU must never authorize the generic writer.
        (
            "attached DPU",
            |host, devices| {
                let interface = host
                    .status
                    .interfaces
                    .iter_mut()
                    .find(|i| i.attached_dpu_machine_id.is_some())
                    .unwrap();
                interface.mac_address = devices[0].base_mac.unwrap();
            },
            PlanError::Selection("managed DPU".into()),
        ),
    ];
    for (scenario, setup, expected) in cases {
        let mut host: HostMachine = machine_snapshot::host_machine().into();
        host.config.nic_firmware_card_selections = vec![NicFirmwareCardSelection {
            selector: NicFirmwareCardSelector::Guid("card-1".into()),
            profile_id: profile.id.clone(),
        }];
        let mut devices = vec![card(1)];
        setup(&mut host, &mut devices);
        let err = plan_for(&host, devices, std::slice::from_ref(&profile))
            .err()
            .expect(scenario);
        match (&err, expected) {
            (PlanError::Inventory(actual), PlanError::Inventory(fragment))
            | (PlanError::Selection(actual), PlanError::Selection(fragment)) => {
                assert!(actual.contains(fragment), "{scenario}: {actual}")
            }
            _ => panic!("{scenario}: expected {expected:?}, got {err:?}"),
        }
    }
}

/// An unrelated register change preserves both approvals. Changing registers on
/// the config-bearing card or sending firmware marks only that card for restoration,
/// across transactions, without erasing what the operator last approved.
#[crate::sqlx_test]
async fn affected_card_retains_restoration_obligation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::TransactionVending as _;

    let host: HostMachineId = machine_snapshot::host_machine_id().into();
    let mut txn = pool.txn_begin().await?;
    crate::machine::create(
        &mut txn,
        None,
        &host.into(),
        ManagedHostState::Ready,
        None,
        model::machine::CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    let now = Utc::now();
    let observation = MlxDeviceObservation {
        observed_at: now,
        received_at: None,
        devices: vec![card(1), card(2)],
    };
    assert!(matches!(
        crate::machine::update_mlx_device_observation(&mut txn, &host, &observation).await?,
        ConditionalWrite::Applied(())
    ));
    let mut approved = NicFirmwareBaseline {
        preparation_checked: true,
        ..Default::default()
    };
    for (index, device) in observation.devices.iter().enumerate() {
        let mut resolution = fixtures::target().resolution;
        // Only the first card's baseline promises any register settings.
        if index == 0 {
            resolution.entry.device_config = Some(resolution.entry.image.clone());
        }
        approved.cards.push(NicFirmwareBaselineCard {
            base_guid: device.base_guid.clone(),
            selector: NicFirmwareCardSelector::Guid(device.base_guid.clone().unwrap()),
            resolution,
            observed_at: now,
            received_at: now,
        });
    }
    // A modern register writer reports the actual card, even if a sibling is
    // absent. A legacy locator alone cannot distinguish a swap since collection.
    let mut absent = approved.cards[0].clone();
    absent.selector = NicFirmwareCardSelector::Guid("missing-sibling".into());
    absent.base_guid = Some("missing-sibling".into());
    approved.cards.push(absent);
    store_baseline(&mut txn, host, &approved).await?;
    txn.commit().await?;
    let mut withheld = pool.txn_begin().await?;
    let candidate = &observation.devices[0];
    assert!(
        !try_invalidate_svpc_target(
            &mut withheld,
            host,
            Some(&candidate.pci_name),
            candidate.base_mac,
            false
        )
        .await?
    );
    let unchanged = crate::machine::find_one(&mut *withheld, &host, Default::default())
        .await?
        .unwrap();
    assert_eq!(
        unchanged.status.nic_firmware_baseline.as_ref(),
        Some(&approved)
    );
    withheld.commit().await?;
    let mut expected = Vec::new();
    for (device_index, firmware_changed, expected_new) in [
        // Registers on a firmware-only card are outside its approval.
        (1, false, None),
        // This external register write invalidates the GUID-selected card.
        (0, false, Some(0)),
        // Software can lose a reply to the generic firmware write on the other slot.
        (1, true, Some(1)),
    ] {
        let device = &observation.devices[device_index];
        let mut txn = pool.txn_begin().await?;
        if firmware_changed {
            // create() reads its snapshot before recording the initial history
            // transition. Scout loads the committed version on its next poll.
            let current = crate::machine::find_one(&mut *txn, &host, Default::default())
                .await?
                .unwrap();
            invalidate_firmware(
                &mut txn,
                host,
                current.current_version(),
                "test-update",
                &approved.cards[device_index].selector,
            )
            .await?;
        } else {
            invalidate_reported_registers(&mut txn, host, device).await?;
        }
        txn.commit().await?;
        if let Some(index) = expected_new {
            expected.push(approved.cards[index].selector.clone());
        }
        let saved = crate::machine::find_one(&pool, &host, Default::default())
            .await?
            .unwrap()
            .status
            .nic_firmware_baseline
            .unwrap();
        assert_eq!(saved.cards, approved.cards);
        assert_eq!(saved.restoration_targets, expected);
        assert_eq!(saved.qualification_required, !expected.is_empty());
        assert_eq!(saved.preparation_checked, expected.is_empty());
    }
    // A known non-write only removes the newly checkpointed duty for its
    // own operation. The independently modified register card remains dirty.
    let mut proof = pool.txn_begin().await?;
    let version = crate::machine::find_one(&mut *proof, &host, Default::default())
        .await?
        .unwrap()
        .current_version();
    let second = &approved.cards[1].selector;
    confirm_firmware_not_written(&mut proof, host, version, "previous-update", second).await?;
    let after_stale = crate::machine::find_one(&mut *proof, &host, Default::default())
        .await?
        .unwrap()
        .status
        .nic_firmware_baseline
        .unwrap();
    assert_eq!(after_stale.restoration_targets, expected);
    confirm_firmware_not_written(&mut proof, host, version, "test-update", second).await?;
    let after_failure = crate::machine::find_one(&mut *proof, &host, Default::default())
        .await?
        .unwrap()
        .status
        .nic_firmware_baseline
        .unwrap();
    assert_eq!(
        after_failure.restoration_targets.as_slice(),
        std::slice::from_ref(&approved.cards[0].selector)
    );
    assert!(after_failure.qualification_required);
    // If another writer touches the very same card, even an exact negative
    // receipt must preserve its debt. Restore the outer fixture's lost-reply case.
    invalidate_firmware(&mut proof, host, version, "new-update", second).await?;
    let dev = &observation.devices[1];
    // The legacy grant can proceed once every other relevant card already has
    // an independent restoration obligation.
    let mut other_dirty = crate::machine::find_one(&mut *proof, &host, Default::default())
        .await?
        .unwrap()
        .status
        .nic_firmware_baseline
        .unwrap();
    other_dirty.invalidate(approved.cards[2].selector.clone());
    store_baseline(&mut proof, host, &other_dirty).await?;
    assert!(
        try_invalidate_svpc_target(&mut proof, host, Some(&dev.pci_name), dev.base_mac, true)
            .await?
    );
    confirm_firmware_not_written(&mut proof, host, version, "new-update", second).await?;
    let overlapping = crate::machine::find_one(&mut *proof, &host, Default::default())
        .await?
        .unwrap()
        .status
        .nic_firmware_baseline
        .unwrap();
    assert_eq!(
        overlapping.restoration_targets,
        other_dirty.restoration_targets
    );
    assert!(overlapping.pending_firmware_write.is_none());
    proof.rollback().await?;
    // A later ingestion while the rollout is off cannot discard uncertainty
    // about the two actual writes above, even when a host slot is available.
    let mut txn = pool.txn_begin().await?;
    let preparation = NicFirmwarePreparation {
        requested_at: Utc::now(),
        skip_reboot_wait: true,
        targets: vec![],
        diagnostic: None,
        retry_inventory_after: None,
        preflight_inventory_received_at: None,
        observed_dispatch: None,
    };
    crate::machine::update_state(
        &mut txn,
        &host,
        &ManagedHostState::CheckingNicFirmware {
            preparation: preparation.clone(),
        },
    )
    .await?;
    let stored = crate::machine::find_one(&mut *txn, &host, Default::default())
        .await?
        .unwrap();
    let disabled = PreparationPolicy {
        enabled: false,
        platforms: &[],
        legacy_pairs: &[],
        delivery: Default::default(),
    };
    let next = check(
        &mut txn,
        host,
        stored.state.version,
        preparation,
        UpdateSlot::Available {
            counted: &HashSet::new(),
            remaining: 1,
            uses_reprovision: false,
        },
        &disabled,
    )
    .await?;
    txn.commit().await?;
    let after = crate::machine::find_one(&pool, &host, Default::default())
        .await?
        .unwrap();
    let PreparationCheck::Changed(next) = next else {
        panic!("disabled restoration must record its waiting state");
    };
    assert_eq!(after.state.value, *next);
    let ManagedHostState::CheckingNicFirmware { preparation } = after.state.value else {
        panic!("disabled restoration must wait")
    };
    assert!(
        preparation
            .diagnostic
            .unwrap()
            .to_string()
            .contains("previous hardware change requires restoration")
    );
    assert_eq!(
        after.status.nic_firmware_baseline,
        stored.status.nic_firmware_baseline
    );
    Ok(())
}
