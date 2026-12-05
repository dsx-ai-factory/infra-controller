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

use carbide_libmlx_model::device::info::MlxDeviceInfo;
use carbide_test_support::Outcome::{Fails, FailsWith, Yields};
use carbide_test_support::{Case, check_cases, value_scenarios};
use mac_address::MacAddress;

use super::*;

// Leave firmware facts absent so selector tests depend only on reported identity.
fn device(base_mac: Option<MacAddress>, base_guid: Option<&str>) -> MlxDeviceInfo {
    MlxDeviceInfo {
        pci_name: "0000:01:00.0".into(),
        device_type: "ConnectX-8".into(),
        psid: None,
        device_description: None,
        part_number: None,
        fw_version_running: None,
        fw_version_current: None,
        pxe_version_current: None,
        uefi_version_current: None,
        uefi_version_virtio_blk_current: None,
        uefi_version_virtio_net_current: None,
        base_mac,
        base_guid: base_guid.map(str::to_string),
        status: None,
    }
}

// GUIDs are opaque MFT values. Validation must preserve valid text while keeping
// absence placeholders and oversized values out of persisted selector keys.
#[test]
fn card_selectors_reject_unusable_identities_without_normalizing() {
    use NicFirmwareCardSelector::{Guid, Mac};

    value_scenarios!(
        run = |selector: NicFirmwareCardSelector| {
            let validated = selector.clone().validate();
            if let Ok(validated) = &validated {
                assert_eq!(validated, &selector);
            }
            validated.is_ok()
        };
        "nonzero unicast MAC" { Mac("02:ab:cd:01:02:03".parse().unwrap()) => true, }
        "zero MAC" { Mac(MacAddress::new([0; 6])) => false, }
        "multicast MAC" { Mac("01:ab:cd:01:02:03".parse().unwrap()) => false, }
        "opaque GUID" { Guid("opaque-Base_Guid".into()) => true, }
        "maximum GUID byte length" { Guid("é".repeat(128)) => true, }
        "oversized GUID" { Guid("é".repeat(129)) => false, }
        "absent GUID" { Guid(String::new()) => false, }
        "padded GUID" { Guid(" guid ".into()) => false, }
        "control in GUID" { Guid("gu\nid".into()) => false, }
        "MFT absence placeholders" {
            Guid("--".into()) => false,
            Guid("N/A".into()) => false,
        }
    );
}

// Later reports can repeat a saved identity. Ambiguity must stay an error so
// changing report order cannot silently change the selected device.
// Keep absence distinct from duplicates for callers inspecting the typed error.
#[test]
fn card_selectors_require_one_literal_observed_match() {
    use NicFirmwareCardSelector::{Guid, Mac};
    use carbide_libmlx_model::device::identity::MlxDeviceSelectorError::{Ambiguous, NotFound};

    let mac_address = "02:ab:cd:01:02:03".parse().unwrap();
    assert_eq!(Mac(mac_address).to_string(), "base MAC 02:AB:CD:01:02:03");
    let mac_device = device(Some(mac_address), None);
    let guid_device = device(None, Some("opaque-Base_Guid"));
    check_cases(
        [
            Case {
                scenario: "MAC selects the matching report index",
                input: (
                    Mac(mac_address),
                    vec![guid_device.clone(), mac_device.clone()],
                ),
                expect: Yields(1),
            },
            Case {
                scenario: "GUID selects a device without MAC",
                input: (Guid("opaque-Base_Guid".into()), vec![guid_device.clone()]),
                expect: Yields(0),
            },
            Case {
                scenario: "GUID case is literal",
                input: (Guid("opaque-base_guid".into()), vec![guid_device.clone()]),
                expect: FailsWith(NotFound(Guid("opaque-base_guid".into()))),
            },
            Case {
                scenario: "missing observed identity",
                input: (Mac(mac_address), vec![guid_device.clone()]),
                expect: FailsWith(NotFound(Mac(mac_address))),
            },
            Case {
                scenario: "duplicate observed MAC",
                input: (Mac(mac_address), vec![mac_device.clone(), mac_device]),
                expect: FailsWith(Ambiguous(Mac(mac_address))),
            },
            Case {
                scenario: "duplicate observed GUID",
                input: (
                    Guid("opaque-Base_Guid".into()),
                    vec![guid_device.clone(), guid_device],
                ),
                expect: FailsWith(Ambiguous(Guid("opaque-Base_Guid".into()))),
            },
        ],
        |(selector, devices)| selector.device_index(&devices),
    );
}

/// The database stores the enum tag as part of the selector key. A JSON roundtrip
/// must preserve both the identity kind and its value for subsequent matching.
#[test]
fn card_selection_json_preserves_the_selector_variant() {
    use NicFirmwareCardSelector::{Guid, Mac};

    value_scenarios!(
        run = |selector: NicFirmwareCardSelector| {
            let card_selection = NicFirmwareCardSelection {
                selector,
                profile_id: "operator-profile".parse().unwrap(),
            };
            let json = serde_json::to_value(&card_selection).unwrap();
            let restored: NicFirmwareCardSelection = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(restored, card_selection);
            json
        };
        "MAC selector" {
            Mac("02:ab:cd:01:02:03".parse().unwrap()) => serde_json::json!({
                "selector": { "BaseMac": "02:AB:CD:01:02:03" },
                "profile_id": "operator-profile",
            }),
        }
        "opaque GUID selector" {
            Guid("opaque-Base_Guid".into()) => serde_json::json!({
                "selector": { "BaseGuid": "opaque-Base_Guid" },
                "profile_id": "operator-profile",
            }),
        }
    );
}

fn artifact() -> NicFirmwareArtifact {
    NicFirmwareArtifact {
        url: "https://firmware.example/image.bin".parse().unwrap(),
        sha256: "AB".repeat(32),
    }
}

fn config() -> NicFirmwareProfileConfig {
    NicFirmwareProfileConfig {
        entries: vec![NicFirmwareProfileEntry {
            firmware: FirmwareSpec {
                part_number: "PN1".into(),
                psid: "PSID1".into(),
                version: "older-exact-target".into(),
            },
            image: artifact(),
            device_config: None,
            approach: NicFirmwareApproach::Scout,
        }],
    }
}

#[test]
fn hardware_selectors_validate_indexed_identifiers() {
    // Catalog entries allow longer identifiers than indexed selectors. Keep
    // catalog validation independent of the selector limit.
    let mut unselectable = config();
    unselectable.entries[0].firmware.part_number = "P".repeat(257);
    assert!(unselectable.validate_and_normalize().is_ok());
    value_scenarios!(
        run = |(part_number, psid): (String, String)| NicFirmwareHardware { part_number, psid }.validate().is_ok();
        "maximum UTF-8 byte length" { ("é".repeat(128), "P".repeat(256)) => true, }
        "oversized part number" { ("P".repeat(257), "PSID1".into()) => false, }
        "oversized PSID" { ("PN1".into(), "é".repeat(129)) => false, }
        "missing identifier" { ("PN1".into(), String::new()) => false, }
        "not silently trimmed" { (" PN1".into(), "PSID1".into()) => false, }
        "control character" { ("PN1".into(), "PSID\n1".into()) => false, }
    );
}

/// Selections follow scope precedence without weakening exact targets or allocation constraints.
#[test]
fn resolves_exact_targets_and_selection_precedence() {
    use NicFirmwareSelectionScope::*;
    let mut profiles: Vec<_> = [("site", 1), ("allocation", 2), ("machine", 3), ("card", 4)]
        .into_iter()
        .map(|(id, version)| NicFirmwareProfile {
            id: id.parse().unwrap(),
            config: config().validate_and_normalize().unwrap(),
            version: ConfigVersion::new(version),
        })
        .collect();
    profiles[1].config.entries[0].firmware.version = "allocation-target".into();
    profiles[2].config.entries[0].firmware.version = "machine-target".into();
    profiles[3].config.entries[0].firmware.version = "card-target".into();
    profiles[3].config.entries[0].device_config = Some(NicFirmwareArtifact {
        url: "https://firmware.example/config.bin".parse().unwrap(),
        sha256: "cd".repeat(32),
    });
    let mut mirror = profiles[3].clone();
    mirror.id = "mirror".parse().unwrap();
    mirror.version = ConfigVersion::new(5);
    mirror.config.entries[0].image.url = "https://mirror.example/image.bin".parse().unwrap();
    mirror.config.entries[0].device_config.as_mut().unwrap().url =
        "https://mirror.example/config.bin".parse().unwrap();
    profiles.push(mirror);
    let mut incompatible = profiles[0].clone();
    incompatible.id = "incompatible".parse().unwrap();
    incompatible.version = ConfigVersion::new(6);
    incompatible.config.entries[0].firmware.psid = "PSID2".into();
    profiles.push(incompatible);
    let hardware = NicFirmwareHardware {
        part_number: "PN1".into(),
        psid: "PSID1".into(),
    };
    let missing = "missing".parse().unwrap();
    let cases = [
        (
            "unmanaged",
            NicFirmwareSelections::default(),
            None,
            Ok(None),
        ),
        (
            "site exact target",
            NicFirmwareSelections {
                site: Some(&profiles[0].id),
                ..Default::default()
            },
            None,
            Ok(Some((Site, &profiles[0]))),
        ),
        (
            "allocation precedes site",
            NicFirmwareSelections {
                site: Some(&profiles[0].id),
                ..Default::default()
            },
            Some(&profiles[1].id),
            Ok(Some((Allocation, &profiles[1]))),
        ),
        (
            "machine precedes site",
            NicFirmwareSelections {
                machine: Some(&profiles[2].id),
                site: Some(&profiles[0].id),
                ..Default::default()
            },
            None,
            Ok(Some((Machine, &profiles[2]))),
        ),
        (
            "card precedes machine",
            NicFirmwareSelections {
                card: Some(&profiles[3].id),
                machine: Some(&profiles[2].id),
                ..Default::default()
            },
            None,
            Ok(Some((Card, &profiles[3]))),
        ),
        (
            "same firmware from different scopes",
            NicFirmwareSelections {
                card: Some(&profiles[3].id),
                ..Default::default()
            },
            Some(&profiles[4].id),
            Ok(Some((Card, &profiles[3]))),
        ),
        (
            "conflicting allocation and machine selection",
            NicFirmwareSelections {
                machine: Some(&profiles[2].id),
                ..Default::default()
            },
            Some(&profiles[1].id),
            Err("operator NIC firmware selection conflicts with the allocation requirement"),
        ),
        (
            "missing selection cannot fall back",
            NicFirmwareSelections {
                site: Some(&profiles[0].id),
                ..Default::default()
            },
            Some(&missing),
            Err("NIC firmware profile missing is missing"),
        ),
        (
            "incompatible allocation cannot fall back",
            NicFirmwareSelections {
                site: Some(&profiles[0].id),
                ..Default::default()
            },
            Some(&profiles[5].id),
            Err("NIC firmware profile incompatible does not support this part number/PSID"),
        ),
        // An incompatible card selection must fail instead of falling back to a
        // compatible machine profile, even without an allocation requirement.
        (
            "incompatible card cannot fall back to machine",
            NicFirmwareSelections {
                card: Some(&profiles[5].id),
                machine: Some(&profiles[2].id),
                ..Default::default()
            },
            None,
            Err("NIC firmware profile incompatible does not support this part number/PSID"),
        ),
        (
            "valid selection still requires the allocation profile",
            NicFirmwareSelections {
                card: Some(&profiles[3].id),
                ..Default::default()
            },
            Some(&missing),
            Err("NIC firmware profile missing is missing"),
        ),
    ];
    for (scenario, selections, allocation, expected) in cases {
        let actual = resolve_nic_firmware(&hardware, &profiles, selections, allocation);
        match expected {
            Ok(Some((scope, profile))) => {
                let resolved = actual.unwrap().unwrap();
                assert_eq!(resolved.scope, scope, "{scenario}");
                assert_eq!(resolved.profile_id, profile.id, "{scenario}");
                assert_eq!(resolved.profile_version, profile.version, "{scenario}");
                assert_eq!(&resolved.entry, &profile.config.entries[0], "{scenario}");
            }
            Ok(None) => assert!(actual.unwrap().is_none(), "{scenario}"),
            Err(message) => assert_eq!(
                actual.unwrap_err().to_string(),
                format!("invalid value: {message}"),
                "{scenario}"
            ),
        }
    }
    for (part_number, psid) in [("pn1", "PSID1"), ("PN1", "psid1")] {
        let incompatible = NicFirmwareHardware {
            part_number: part_number.into(),
            psid: psid.into(),
        };
        assert!(
            resolve_nic_firmware(
                &incompatible,
                &profiles,
                NicFirmwareSelections {
                    site: Some(&profiles[0].id),
                    ..Default::default()
                },
                None
            )
            .unwrap_err()
            .to_string()
            .contains("does not support")
        );
    }
    let device_config = profiles[4].config.entries[0]
        .device_config
        .as_ref()
        .unwrap();
    let different_device_config = NicFirmwareArtifact {
        sha256: "ef".repeat(32),
        ..device_config.clone()
    };
    for (scenario, image_digest, [selected_config, required_config]) in [
        (
            "different image",
            "cd",
            [Some(device_config), Some(device_config)],
        ),
        (
            "required device configuration",
            "ab",
            [None, Some(device_config)],
        ),
        (
            "different device configuration",
            "ab",
            [Some(device_config), Some(&different_device_config)],
        ),
    ] {
        let mut conflicting = profiles.clone();
        conflicting[3].config.entries[0].device_config = selected_config.cloned();
        conflicting[4].config.entries[0].image.sha256 = image_digest.repeat(32);
        conflicting[4].config.entries[0].device_config = required_config.cloned();
        assert!(
            resolve_nic_firmware(
                &hardware,
                &conflicting,
                NicFirmwareSelections {
                    card: Some(&conflicting[3].id),
                    ..Default::default()
                },
                Some(&conflicting[4].id)
            )
            .unwrap_err()
            .to_string()
            .contains("conflicts"),
            "{scenario}"
        );
    }
}

#[test]
fn entry_match_requires_both_literal_identifiers_in_one_entry() {
    let mut input = config();
    let mut second = input.entries[0].clone();
    input.entries[0].firmware.psid = "*".into();
    second.firmware.part_number = "*".into();
    input.entries.push(second);

    assert!(
        input
            .entry_for(&NicFirmwareHardware {
                part_number: "PN1".into(),
                psid: "PSID1".into(),
            })
            .is_none()
    );
}

#[test]
fn preserves_exact_targets_and_canonical_artifacts() {
    let mut input = config();
    input.entries[0].device_config = Some(NicFirmwareArtifact {
        url: "HTTPS://FIRMWARE.EXAMPLE/config.bin".parse().unwrap(),
        ..artifact()
    });
    let mut second = input.entries[0].clone();
    second.firmware.psid = "PSID2".into();
    let mut third = input.entries[0].clone();
    third.firmware.part_number = "PN2".into();
    input.entries.extend([second, third]);
    let validated = input.clone().validate_and_normalize().unwrap();
    let json = serde_json::to_string(&validated).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json).unwrap()["entries"][0],
        serde_json::json!({
            "firmware": {
                "part_number": "PN1",
                "psid": "PSID1",
                "version": "older-exact-target",
            },
            "image": {
                "url": "https://firmware.example/image.bin",
                "sha256": "ab".repeat(32),
            },
            "device_config": {
                "url": "https://firmware.example/config.bin",
                "sha256": "ab".repeat(32),
            },
            "approach": "Scout",
        })
    );
    let restored: NicFirmwareProfileConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, validated);
    for entry in &mut input.entries {
        entry.image.sha256 = "ab".repeat(32);
        let device_config = entry.device_config.as_mut().unwrap();
        device_config.sha256 = "ab".repeat(32);
    }
    assert_eq!(restored, input);
}

#[test]
fn rejects_invalid_profile_definitions() {
    check_cases(
        [
            Case {
                scenario: "empty catalog entry list",
                input: NicFirmwareProfileConfig { entries: vec![] },
                expect: Fails,
            },
            Case {
                scenario: "duplicate hardware pair",
                input: {
                    let mut input = config();
                    input.entries.push(input.entries[0].clone());
                    input
                },
                expect: Fails,
            },
            Case {
                scenario: "empty exact target",
                input: {
                    let mut input = config();
                    input.entries[0].firmware.version = String::new();
                    input
                },
                expect: Fails,
            },
            Case {
                scenario: "leading whitespace in part number",
                input: {
                    let mut input = config();
                    input.entries[0].firmware.part_number = " PN1".into();
                    input
                },
                expect: Fails,
            },
            Case {
                scenario: "trailing whitespace in PSID",
                input: {
                    let mut input = config();
                    input.entries[0].firmware.psid = "PSID1 ".into();
                    input
                },
                expect: Fails,
            },
            Case {
                scenario: "embedded control character in exact version",
                input: {
                    let mut input = config();
                    input.entries[0].firmware.version = "32.\n43".into();
                    input
                },
                expect: Fails,
            },
            Case {
                scenario: "invalid optional device config",
                input: {
                    let mut input = config();
                    input.entries[0].device_config = Some(NicFirmwareArtifact {
                        url: "file:///firmware/config.bin".parse().unwrap(),
                        ..artifact()
                    });
                    input
                },
                expect: Fails,
            },
        ],
        |input| input.validate_and_normalize().map_err(drop),
    );
}

#[test]
fn canonicalizes_sources_without_echoing_urls() {
    value_scenarios!(
        run = |url: &str| {
            let mut input = artifact();
            input.url = url.parse().unwrap();
            match input.validate_and_normalize("entries[0].image") {
                Ok(()) => { assert!(!format!("{input:?}").contains(input.url.as_str())); Some(input.url.to_string()) }
                Err(error) => { assert!(!error.to_string().contains(url)); None }
            }
        };
        "supported sources" {
            "https://firmware.example/image.bin" => Some("https://firmware.example/image.bin".to_string()),
            "http://192.0.2.1/image.bin" => Some("http://192.0.2.1/image.bin".to_string()),
        }
        "canonical sources" {
            "HTTPS://FIRMWARE.EXAMPLE/image.bin" => Some("https://firmware.example/image.bin".to_string()),
            " \thttps://firmware.example/image.bin\r\n" => Some("https://firmware.example/image.bin".to_string()),
            r"https:\\firmware.example\image.bin" => Some("https://firmware.example/image.bin".to_string()),
        }
        "unsupported source definitions" {
            "file:///firmware/image.bin" => None,
            "https://user:secret@firmware.example/image.bin" => None,
            "https://firmware.example/image.bin?token=secret" => None,
            "https://firmware.example/image.bin#fragment" => None,
        }
    );
}

#[test]
fn requires_valid_digests() {
    check_cases(
        [
            Case {
                scenario: "digest required",
                input: NicFirmwareArtifact {
                    sha256: String::new(),
                    ..artifact()
                },
                expect: Fails,
            },
            Case {
                scenario: "digest hexadecimal",
                input: NicFirmwareArtifact {
                    sha256: "xy".repeat(32),
                    ..artifact()
                },
                expect: Fails,
            },
        ],
        |mut input| {
            input
                .validate_and_normalize("entries[0].image")
                .map_err(drop)
        },
    );
}

#[test]
fn named_profile_ids_are_not_silently_normalized() {
    value_scenarios!(
        run = |id: &str| {
            let parsed = id.parse::<NicFirmwareProfileId>().ok();
            let decoded = serde_json::from_value::<NicFirmwareProfileId>(serde_json::json!(id)).ok();
            assert_eq!(decoded, parsed);
            let json = serde_json::to_string(id).unwrap();
            let decoded = serde_json::from_str::<NicFirmwareProfileId>(&json).ok();
            assert_eq!(decoded, parsed);
            parsed.map(|profile| {
                assert_eq!(serde_json::to_value(&profile).unwrap(), serde_json::json!(id));
                profile.to_string()
            })
        };
        "case-sensitive name" { "Baseline" => Some("Baseline".to_string()) }
        "invalid names" { "" => None, " baseline " => None, "base\nline" => None }
    );
}

#[test]
fn named_profile_id_owned_bytes_preserve_validation() {
    struct OwnedBytes(Vec<u8>);

    impl<'de> serde::Deserializer<'de> for OwnedBytes {
        type Error = serde::de::value::Error;

        fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
        where
            V: serde::de::Visitor<'de>,
        {
            visitor.visit_byte_buf(self.0)
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf
            option unit unit_struct newtype_struct seq tuple tuple_struct map struct
            enum identifier ignored_any
        }
    }

    check_cases(
        [
            Case {
                scenario: "owned bytes preserve case",
                input: b"Baseline".to_vec(),
                expect: Yields("Baseline".to_string()),
            },
            Case {
                scenario: "owned bytes use profile name validation",
                input: Vec::new(),
                expect: FailsWith(
                    "".parse::<NicFirmwareProfileId>()
                        .expect_err("empty profile ID is invalid")
                        .to_string(),
                ),
            },
            Case {
                scenario: "invalid UTF-8 bytes are rejected",
                input: vec![0xff],
                expect: FailsWith("invalid value: byte array, expected a string".to_string()),
            },
        ],
        |bytes| {
            NicFirmwareProfileId::deserialize(OwnedBytes(bytes))
                .map(|id| id.to_string())
                .map_err(|error| error.to_string())
        },
    );
}

/// A MAC can name another card after a move. Completing its selected update
/// must keep the previous card's image and outstanding restoration obligation.
#[test]
fn verification_preserves_cards_that_once_shared_a_mac() {
    use crate::machine::nic_firmware::baseline::NicFirmwareBaseline;
    use crate::test_support::nic_firmware::verified_card;

    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let selector = NicFirmwareCardSelector::Mac(mac);
    let mut old = verified_card("original", "ConnectX-7");
    old.base_mac = Some(mac);
    let mut replacement = verified_card("replacement", "ConnectX-7");
    replacement.base_mac = Some(mac);
    replacement.selector = selector.clone();
    replacement.firmware.version = "2.0".into();
    let mut incompatible = verified_card("other", "ConnectX-7");
    incompatible.base_mac = Some(mac);
    incompatible.firmware.psid = "incompatible".into();
    let mut baseline = NicFirmwareBaseline {
        cards: vec![old.clone(), incompatible.clone()],
        ..Default::default()
    };
    // Scout guards this request by MAC. Core last saw the original GUID, but
    // the replacement can take its MAC before Scout performs the update.
    baseline.record_submission(
        "update",
        &selector,
        "0000:01:00.0",
        &replacement.firmware,
        &[device(Some(mac), Some("original"))],
    );
    assert!(
        !baseline
            .writes
            .iter()
            .any(|write| write.identity == incompatible.identity)
    );
    let current = [firmware_device(
        mac,
        Some("replacement"),
        &replacement.firmware,
    )];
    assert!(baseline.accept_inventory("update", vec![replacement.clone()], &current));
    assert!(baseline.finish("update", 1, &current));
    assert_eq!(baseline.cards, [old.clone(), incompatible, replacement]);
    assert_eq!(baseline.writes.len(), 1);
    assert_eq!(baseline.writes[0].identity, old.identity);
}

/// A failed preflight can clear its own write. A second writer during
/// lockdown instead invalidates the collection and keeps the card dirty.
#[test]
fn independent_write_survives_a_known_non_write_and_invalidates_verification() {
    use crate::machine::nic_firmware::baseline::{NicFirmwareBaseline, NicFirmwareVerification};
    use crate::test_support::nic_firmware::verified_card;

    let mut card = verified_card("card", "ConnectX-7");
    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    card.base_mac = Some(mac);
    card.selector = NicFirmwareCardSelector::Mac(mac);
    let mut baseline = NicFirmwareBaseline {
        cards: vec![card.clone()],
        ..Default::default()
    };
    baseline.record_submission("first", &card.identity, "0000:01:00.0", &card.firmware, &[]);
    baseline.confirm_no_write("first", &card.identity);
    assert!(baseline.writes.is_empty());

    baseline.record_submission(
        "second",
        &card.identity,
        "0000:01:00.0",
        &card.firmware,
        &[],
    );
    baseline.restoring = Some(NicFirmwareVerification::from_inventory(
        "second".into(),
        vec![card.clone()],
        &[],
    ));
    baseline.record_cx7_write();
    baseline.confirm_no_write("second", &card.identity);
    // A second writer invalidates the firmware and the pending change. It
    // cannot transfer the operation to a replacement that inherits the MAC.
    assert_eq!(baseline.restoring.as_ref().unwrap().cards, [card.clone()]);
    let mut change = restoring_operation(
        "second",
        crate::machine::nic_firmware::NicFirmwareLockdownStep::Change,
    );
    change.targets[0].selector = card.selector.clone();
    assert!(baseline.lockdown_status_disputed(&change));
    assert!(baseline.needs_lockdown_inventory(&change, None));
    let original = [firmware_device(mac, Some("card"), &card.firmware)];
    assert!(!baseline.finish("second", 1, &original));
    // The controller may already have read this matching collection when the
    // other writer ran. Reobserving must also respect that write.
    assert!(!baseline.accept_inventory("second", vec![card.clone()], &original));
    let cutoff = chrono::Utc::now();
    baseline.observe_inventory(&original, cutoff, config_version::ConfigVersion::initial());
    let mut fresh = card.clone();
    fresh.observed_at = cutoff + chrono::Duration::seconds(1);
    fresh.received_at = fresh.observed_at;
    let mut replaced = fresh.clone();
    replaced.identity = NicFirmwareCardSelector::Guid("replacement".into());
    assert!(!baseline.accept_inventory(
        "second",
        vec![replaced],
        &[firmware_device(mac, Some("replacement"), &card.firmware)]
    ));
    assert_eq!(baseline.writes.len(), 1);
    assert_eq!(baseline.writes[0].identity, card.identity);
    assert_eq!(baseline.cards, [card]);
    assert!(baseline.accept_inventory("second", vec![fresh], &original));
}

/// A GUID-only handout cannot write a separately identified sibling. Conversely,
/// a MAC-only handout can write a compatible GUID whose MAC Core has never learned.
#[test]
fn possible_writes_respect_independent_card_observations() {
    use crate::machine::nic_firmware::baseline::NicFirmwareBaseline;
    use crate::test_support::nic_firmware::verified_card;

    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let target = verified_card("target", "ConnectX-7");
    let mut sibling = target.clone();
    sibling.identity = NicFirmwareCardSelector::Mac(mac);
    sibling.selector = sibling.identity.clone();
    sibling.base_mac = Some(mac);
    let mut baseline = NicFirmwareBaseline {
        cards: vec![target.clone(), sibling.clone()],
        ..Default::default()
    };
    // The shared collection established two cards. The sibling's approval is
    // still independent if today's inventory is missing or the target took its MAC.
    for devices in [vec![], vec![device(Some(mac), Some("target"))]] {
        baseline.record_submission(
            "guid",
            &target.identity,
            "0000:01:00.0",
            &target.firmware,
            &devices,
        );
        assert_eq!(baseline.writes.len(), 1);
        assert_eq!(baseline.writes[0].identity, target.identity);
        baseline.confirm_no_write("guid", &target.identity);
    }

    // Rolling the GUID card back after it takes the sibling's MAC cannot retire
    // the sibling's image, even though the resulting versions now match.
    let mut rollback = baseline.clone();
    let other_mac = MacAddress::new([2, 0, 0, 0, 0, 2]);
    rollback.cards[0].base_mac = Some(other_mac);
    rollback.cards[0].firmware.version = "2.0".into();
    // A subsequent verification refreshes just the GUID record. Its new
    // timestamps do not turn the independently saved sibling into an alias.
    let mut refreshed = rollback.cards[0].clone();
    refreshed.received_at += chrono::Duration::seconds(1);
    refreshed.observed_at += chrono::Duration::seconds(1);
    let at_old_mac = firmware_device(other_mac, Some("target"), &refreshed.firmware);
    rollback.restoring = Some(
        crate::machine::nic_firmware::baseline::NicFirmwareVerification::from_inventory(
            "refresh".into(),
            vec![refreshed],
            std::slice::from_ref(&at_old_mac),
        ),
    );
    assert!(rollback.finish("refresh", 1, &[at_old_mac]));
    rollback.record_cx7_write();
    let mut completed = target.clone();
    completed.base_mac = Some(mac);
    let row = firmware_device(mac, Some("target"), &completed.firmware);
    rollback.record_submission(
        "rollback",
        &target.identity,
        "0000:01:00.0",
        &completed.firmware,
        std::slice::from_ref(&row),
    );
    rollback.restoring = Some(
        crate::machine::nic_firmware::baseline::NicFirmwareVerification::from_inventory(
            "rollback".into(),
            vec![completed.clone()],
            &[],
        ),
    );
    assert!(rollback.finish("rollback", 1, &[row]));
    assert_eq!(rollback.cards, [sibling.clone(), completed]);
    assert_eq!(rollback.writes.len(), 1);
    assert_eq!(rollback.writes[0].identity, sibling.identity);

    baseline.cards[1].observed_at -= chrono::Duration::seconds(1);
    baseline.cards[1].received_at -= chrono::Duration::seconds(1);
    for (selector, devices) in [
        // The current occupant of the MAC cannot identify its historical owner.
        (&target.identity, vec![device(Some(mac), Some("sibling"))]),
        // A MAC handout can reach the GUID whose MAC has never been reported.
        (&sibling.identity, vec![]),
    ] {
        baseline.record_submission(
            "update",
            selector,
            "0000:01:00.0",
            &target.firmware,
            &devices,
        );
        for card in [&sibling, &target] {
            assert!(baseline.writes.iter().any(|w| w.identity == card.identity));
        }
        baseline.confirm_no_write("update", selector);
    }
}

/// A successful restoration checks the declared firmware as well as the locked card.
fn restoring_operation(
    id: &str,
    step: crate::machine::nic_firmware::NicFirmwareLockdownStep,
) -> crate::machine::nic_firmware::NicFirmwareOperation {
    let mut op = crate::test_support::nic_firmware::operation();
    op.operation_id = id.to_owned();
    op.phase = crate::machine::nic_firmware::NicFirmwarePhase::RestoringLockdown {
        target_index: 0,
        failure: None,
    };
    op.lockdown.step = step;
    op
}

/// A whole-host row with the firmware evidence used to confirm a MAC-only NIC.
fn firmware_device(mac: MacAddress, guid: Option<&str>, firmware: &FirmwareSpec) -> MlxDeviceInfo {
    MlxDeviceInfo {
        part_number: Some(firmware.part_number.clone()),
        psid: Some(firmware.psid.clone()),
        fw_version_current: Some(firmware.version.clone()),
        fw_version_running: Some(firmware.version.clone()),
        ..device(Some(mac), guid)
    }
}

/// A verification can omit a previously known GUID or MAC without discarding
/// it. A tuple shared by multiple known GUIDs cannot identify either one.
#[test]
fn verification_with_an_omitted_identity_preserves_known_aliases() {
    use crate::machine::nic_firmware::baseline::{NicFirmwareBaseline, NicFirmwareVerification};
    use crate::test_support::nic_firmware::verified_card;

    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let mut old = verified_card("original", "ConnectX-7");
    old.base_mac = Some(mac);
    let mut mac_only = old.clone();
    mac_only.identity = NicFirmwareCardSelector::Mac(mac);
    mac_only.selector = mac_only.identity.clone();
    let mut guid_only = old.clone();
    guid_only.base_mac = None;
    let mut sibling = old.clone();
    sibling.identity = NicFirmwareCardSelector::Guid("sibling".into());
    sibling.selector = sibling.identity.clone();

    let target_row = |guid| firmware_device(mac, guid, &old.firmware);
    let moved = MlxDeviceInfo {
        pci_name: "0000:02:00.0".into(),
        ..device(Some(MacAddress::new([2, 0, 0, 0, 0, 2])), Some("original"))
    };
    // The accepted collection located the old GUID on a non-target NIC.
    // The next report omits that NIC. Reopening the provisional record must
    // still preserve its independent image and write while verifying the MAC.
    let mut baseline = NicFirmwareBaseline {
        cards: vec![old.clone()],
        ..Default::default()
    };
    baseline.record_cx7_write();
    let accepted = NicFirmwareVerification::from_inventory(
        "verified".into(),
        vec![mac_only.clone()],
        &[target_row(None), moved.clone()],
    );
    baseline.restoring =
        Some(serde_json::from_value(serde_json::to_value(accepted).unwrap()).unwrap());
    // The peer may appear only between verification and completion. A later
    // sparse scan still cannot take the peer's historical GUID from that scan.
    for (saved, rows) in [
        // G appears on a peer.
        (vec![old.clone()], vec![target_row(None), moved.clone()]),
        // The selected row reports H, then omits it. G was never on a peer row.
        (vec![old.clone()], vec![target_row(Some("replacement"))]),
        // Ruling out G cannot independently verify H from the same MAC's history.
        (
            vec![old.clone(), sibling.clone()],
            vec![target_row(Some("sibling"))],
        ),
    ] {
        let mut intervening = NicFirmwareBaseline {
            cards: saved.clone(),
            ..Default::default()
        };
        intervening.record_cx7_write();
        let writes = intervening.writes.clone();
        intervening.restoring = Some(NicFirmwareVerification::from_inventory(
            "verified".into(),
            vec![mac_only.clone()],
            &[target_row(None)],
        ));
        intervening.observe_inventory(
            &rows,
            old.received_at,
            config_version::ConfigVersion::initial(),
        );
        assert!(intervening.finish("verified", 1, &[target_row(None)]));
        assert_eq!(intervening.cards, [saved, vec![mac_only.clone()]].concat());
        assert_eq!(intervening.writes, writes);
    }
    // A lock reply can omit its GUID while current inventory positively
    // identifies an excluded sibling at that MAC. Reject it before any policy change.
    let lock_step = crate::machine::nic_firmware::NicFirmwareLockdownStep::Observe;
    let occupant = target_row(Some("original"));
    assert_eq!(
        baseline.record_lockdown_identity(
            &restoring_operation("verified", lock_step),
            &mac_only.selector,
            &target_row(None),
            std::slice::from_ref(&occupant),
            chrono::Utc::now(),
            config_version::ConfigVersion::initial()
        ),
        Err(mac_only.identity.clone())
    );
    // A later duplicate cannot override the accepted inventory's positive
    // identification of this GUID on the sibling alone.
    let duplicates = [occupant.clone(), moved.clone()];
    // A third GUID in the reply still disagrees with the selected inventory
    // row, even though its repeated GUID cannot uniquely identify the card.
    for reply in [
        &occupant,
        &target_row(None),
        &target_row(Some("third-guid")),
    ] {
        assert!(
            baseline
                .record_lockdown_identity(
                    &restoring_operation("verified", lock_step),
                    &mac_only.selector,
                    reply,
                    &duplicates,
                    chrono::Utc::now(),
                    config_version::ConfigVersion::initial(),
                )
                .is_err()
        );
    }
    assert!(!baseline.clone().finish("verified", 1, &duplicates));
    // Even a previously unknown GUID cannot identify the MAC-selected target
    // when the current row already supplies another unique GUID.
    let different = target_row(Some("different"));
    assert!(
        baseline
            .record_lockdown_identity(
                &restoring_operation("verified", lock_step),
                &mac_only.selector,
                &different,
                std::slice::from_ref(&occupant),
                chrono::Utc::now(),
                config_version::ConfigVersion::initial(),
            )
            .is_err()
    );
    // The change reply itself can be the first read to identify the sibling.
    // A correlation token for the correct command cannot make it the target.
    assert_eq!(
        baseline.record_lockdown_identity(
            &restoring_operation(
                "verified",
                crate::machine::nic_firmware::NicFirmwareLockdownStep::Change
            ),
            &mac_only.selector,
            &occupant,
            std::slice::from_ref(&occupant),
            chrono::Utc::now(),
            config_version::ConfigVersion::initial()
        ),
        Err(mac_only.identity.clone())
    );
    assert_eq!(baseline.restoring.as_ref().unwrap().cards[0], mac_only);
    assert!(baseline.finish("verified", 1, &[target_row(None)]));
    assert_eq!(baseline.cards, [old.clone(), mac_only.clone()]);
    assert_eq!(baseline.writes.len(), 1);
    assert_eq!(baseline.writes[0].identity, old.identity);

    // Two peers share the GUID. One is a second update target. Their ambiguous
    // GUID still cannot identify the first target, which did not report it.
    let peer_mac = MacAddress::new([2, 0, 0, 0, 0, 3]);
    let mut peer_card = mac_only.clone();
    peer_card.base_mac = Some(peer_mac);
    peer_card.selector = NicFirmwareCardSelector::Mac(peer_mac);
    peer_card.identity = peer_card.selector.clone();
    let duplicate_peer = MlxDeviceInfo {
        pci_name: "0000:03:00.0".into(),
        ..firmware_device(peer_mac, Some("original"), &old.firmware)
    };
    baseline.restoring = Some(NicFirmwareVerification::from_inventory(
        "two-targets".into(),
        vec![mac_only.clone(), peer_card],
        &[target_row(None), moved.clone(), duplicate_peer.clone()],
    ));
    assert!(
        baseline
            .record_lockdown_identity(
                &restoring_operation("two-targets", lock_step),
                &mac_only.selector,
                &occupant,
                std::slice::from_ref(&occupant),
                chrono::Utc::now(),
                config_version::ConfigVersion::initial(),
            )
            .is_err()
    );
    assert!(!baseline.finish("two-targets", 2, &[occupant.clone(), duplicate_peer]));
    assert_eq!(baseline.writes[0].identity, old.identity);

    // A GUID that both rows reported was never exclusive to the sibling.
    // A later inventory may disambiguate it on the original target.
    baseline.restoring = Some(NicFirmwareVerification::from_inventory(
        "shared".into(),
        vec![mac_only.clone()],
        &[occupant.clone(), moved.clone()],
    ));
    // A single-device reply cannot resolve a GUID previously reported twice.
    // If both GUIDs disappear, finish by MAC and retain the old GUID's write.
    let mut sparse = NicFirmwareBaseline {
        cards: vec![old.clone()],
        ..Default::default()
    };
    sparse.record_submission("other", &old.identity, "0000:01:00.0", &old.firmware, &[]);
    sparse.restoring = baseline.restoring.clone();
    sparse
        .record_lockdown_identity(
            &restoring_operation("shared", lock_step),
            &mac_only.selector,
            &occupant,
            &[target_row(None)],
            chrono::Utc::now(),
            config_version::ConfigVersion::initial(),
        )
        .unwrap();
    assert!(sparse.finish("shared", 1, &[target_row(None)]));
    assert_eq!(sparse.cards, [old.clone(), mac_only.clone()]);
    assert!(
        sparse
            .writes
            .iter()
            .any(|write| write.identity == old.identity)
    );

    // Omitting G from the target on an intervening scan does not make it
    // exclusive to the peer. A later unique G at the target can still identify it.
    let one_guid = [target_row(None), moved.clone()];
    baseline.observe_inventory(
        &one_guid,
        mac_only.received_at,
        config_version::ConfigVersion::initial(),
    );
    assert!(baseline.accept_inventory("shared", vec![mac_only.clone()], &one_guid));
    baseline
        .record_lockdown_identity(
            &restoring_operation("shared", lock_step),
            &mac_only.selector,
            &occupant,
            std::slice::from_ref(&occupant),
            chrono::Utc::now(),
            config_version::ConfigVersion::initial(),
        )
        .unwrap();
    assert_eq!(
        baseline.restoring.as_ref().unwrap().cards[0].identity,
        old.identity
    );

    for (observed, previous, devices, expected) in [
        // A unique MAC/part/version tuple retains its previous GUID.
        (
            &mac_only,
            vec![old.clone()],
            vec![target_row(None)],
            old.identity.clone(),
        ),
        // The latest row identifies the historical card directly.
        (
            &mac_only,
            vec![old.clone()],
            vec![target_row(Some("original"))],
            old.identity.clone(),
        ),
        // A different positive GUID identifies the replacement at the same MAC.
        (
            &mac_only,
            vec![old.clone()],
            vec![target_row(Some("replacement"))],
            NicFirmwareCardSelector::Guid("replacement".into()),
        ),
        // The final row supplies the missing MAC for a first MAC-to-GUID upgrade.
        (
            &guid_only,
            vec![mac_only.clone()],
            vec![target_row(Some("original"))],
            old.identity.clone(),
        ),
        // With the same GUID, absent MAC information cannot erase a known alias.
        (
            &guid_only,
            vec![old.clone()],
            vec![device(None, Some("original"))],
            old.identity.clone(),
        ),
        // A MAC-only collection cannot transfer either positive GUID's ownership.
        (
            &mac_only,
            vec![old.clone(), sibling],
            vec![target_row(None)],
            mac_only.identity.clone(),
        ),
        // The historical GUID now belongs to a live NIC outside the operation.
        (
            &mac_only,
            vec![old.clone()],
            vec![target_row(None), moved],
            mac_only.identity.clone(),
        ),
    ] {
        let mut baseline = NicFirmwareBaseline {
            cards: previous.clone(),
            ..Default::default()
        };
        baseline.record_cx7_write();
        baseline.restoring = Some(NicFirmwareVerification::from_inventory(
            "verified".into(),
            vec![observed.clone()],
            &[],
        ));
        assert!(baseline.finish("verified", 1, &devices));
        let saved = baseline.cards.last().unwrap();
        assert_eq!(saved.identity, expected);
        assert_eq!(saved.base_mac, Some(mac));
        if expected == old.identity {
            assert_eq!(baseline.cards.len(), 1);
            assert!(baseline.writes.is_empty());
        } else {
            assert_eq!(&baseline.cards[..previous.len()], previous.as_slice());
            assert_eq!(baseline.writes.len(), previous.len());
        }
    }
}

/// A later MAC-only write can reach a verified GUID at the MAC it last reported.
#[test]
fn a_mac_write_marks_the_guid_at_its_latest_verified_mac() {
    use crate::machine::nic_firmware::baseline::{NicFirmwareBaseline, NicFirmwareVerification};
    use crate::test_support::nic_firmware::verified_card;

    let old_mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let new_mac = MacAddress::new([2, 0, 0, 0, 0, 2]);
    let mut card = verified_card("original", "ConnectX-7");
    card.base_mac = Some(old_mac);
    let mut baseline = NicFirmwareBaseline {
        restoring: Some(NicFirmwareVerification::from_inventory(
            "verify".into(),
            vec![card.clone()],
            &[],
        )),
        ..Default::default()
    };

    // Even before a collection confirms the move, the old MAC cannot rule out
    // the compatible GUID card as a possible recipient of a MAC-only handout.
    let mut uncertain = NicFirmwareBaseline {
        cards: vec![card.clone()],
        ..Default::default()
    };
    let at_new_mac = firmware_device(new_mac, None, &card.firmware);
    let selector = NicFirmwareCardSelector::Mac(new_mac);
    // A positive GUID at the same MAC on a different PCI function cannot
    // identify the recipient of a handout to the frozen function.
    let off_slot = MlxDeviceInfo {
        pci_name: "0000:02:00.0".into(),
        ..firmware_device(new_mac, Some("off-slot"), &card.firmware)
    };
    let mut fresh = NicFirmwareBaseline::default();
    fresh.record_submission(
        "first",
        &selector,
        "0000:01:00.0",
        &card.firmware,
        &[off_slot],
    );
    assert_eq!(fresh.writes.len(), 1);
    assert_eq!(fresh.writes[0].identity, selector);
    uncertain.record_submission(
        "update",
        &selector,
        "0000:01:00.0",
        &card.firmware,
        std::slice::from_ref(&at_new_mac),
    );
    assert!(
        uncertain
            .writes
            .iter()
            .any(|write| write.identity == card.identity)
    );
    uncertain.confirm_no_write("update", &selector);
    // A current report placing that GUID on a different NIC rules it out again.
    let elsewhere = MlxDeviceInfo {
        pci_name: "0000:02:00.0".into(),
        ..firmware_device(old_mac, Some("original"), &card.firmware)
    };
    uncertain.record_submission(
        "update",
        &selector,
        "0000:01:00.0",
        &card.firmware,
        &[at_new_mac, elsewhere],
    );
    assert_eq!(uncertain.writes.len(), 1);
    assert_eq!(uncertain.writes[0].identity, selector);

    // The positive GUID identifies the same card despite its new MAC.
    let moved = firmware_device(new_mac, Some("original"), &card.firmware);
    assert!(baseline.finish("verify", 1, &[moved]));
    assert_eq!(baseline.cards[0].base_mac, Some(new_mac));

    // The next inventory omits its GUID. The MAC handout still puts the saved
    // GUID approval back in the set that needs verification.
    let mac_selector = NicFirmwareCardSelector::Mac(new_mac);
    let mac_only = firmware_device(new_mac, None, &card.firmware);
    baseline.record_submission(
        "update",
        &mac_selector,
        "0000:01:00.0",
        &card.firmware,
        &[mac_only],
    );
    assert!(
        baseline
            .writes
            .iter()
            .any(|write| write.identity == card.identity)
    );
}

/// A GUID proven on one target cannot be borrowed by its MAC-only sibling
/// even when the final report omits the GUID or either selector finds the same row.
#[test]
fn completion_matches_each_card_in_the_collection_once() {
    use crate::machine::nic_firmware::baseline::{NicFirmwareBaseline, NicFirmwareVerification};
    use crate::test_support::nic_firmware::verified_card;

    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let moved_mac = MacAddress::new([2, 0, 0, 0, 0, 2]);
    let mut old = verified_card("original", "ConnectX-7");
    old.base_mac = Some(mac);
    let mut mac_only = old.clone();
    mac_only.identity = NicFirmwareCardSelector::Mac(mac);
    mac_only.selector = mac_only.identity.clone();
    let mut moved = old.clone();
    moved.base_mac = Some(moved_mac);
    let verification = NicFirmwareVerification::from_inventory(
        "verified".into(),
        vec![mac_only.clone(), moved.clone()],
        &[],
    );
    let mut baseline = NicFirmwareBaseline {
        cards: vec![old.clone(), mac_only.clone()],
        ..Default::default()
    };
    baseline.record_cx7_write();
    baseline.restoring = Some(verification.clone());
    let writes = baseline.writes.clone();
    assert_eq!(writes.len(), 2);

    // Both selectors match, but the host reports only one of the two cards.
    let shared = firmware_device(mac, Some("original"), &old.firmware);
    assert!(!baseline.finish("verified", 2, &[shared]));
    assert_eq!(baseline.cards, [old.clone(), mac_only.clone()]);
    assert_eq!(baseline.writes, writes);
    assert_eq!(baseline.restoring.as_ref(), Some(&verification));

    // Both cards report the right firmware without GUIDs. The accepted
    // collection still associates the historical GUID with the second card.
    baseline.restoring = Some(verification);
    let devices = [
        firmware_device(mac, None, &old.firmware),
        MlxDeviceInfo {
            pci_name: "0000:02:00.0".into(),
            ..firmware_device(moved_mac, None, &old.firmware)
        },
    ];
    assert!(baseline.finish("verified", 2, &devices));
    assert_eq!(baseline.cards, [mac_only, moved]);
    assert!(baseline.writes.is_empty());

    // Two distinct GUID-selected NICs share one MAC. They each finish, but
    // neither can take an older MAC-only approval or settle its possible write.
    let weak = baseline.cards[0].clone();
    let mut first = old;
    first.selector = first.identity.clone();
    let mut second = first.clone();
    second.identity = NicFirmwareCardSelector::Guid("second".into());
    second.selector = second.identity.clone();
    let rows = [
        firmware_device(mac, Some("original"), &weak.firmware),
        MlxDeviceInfo {
            pci_name: "0000:02:00.0".into(),
            ..firmware_device(mac, Some("second"), &weak.firmware)
        },
    ];
    let mut shared = NicFirmwareBaseline {
        cards: vec![weak.clone()],
        ..Default::default()
    };
    shared.record_cx7_write();
    // Only the target returns in the final scan. The accepted scan still
    // establishes that its unselected sibling could own the older MAC write.
    // The target may first report that MAC at completion. The peer already
    // reported it at verification in either case.
    for original_mac in [Some(mac), None] {
        let mut target = first.clone();
        target.base_mac = original_mac;
        let mut accepted = rows.clone();
        accepted[0].base_mac = original_mac;
        let mut one_target = shared.clone();
        one_target.restoring = Some(NicFirmwareVerification::from_inventory(
            "one".into(),
            vec![target],
            &accepted,
        ));
        assert!(one_target.finish("one", 1, &rows[..1]));
        assert_eq!(one_target.cards, [weak.clone(), first.clone()]);
        assert_eq!(one_target.writes, shared.writes);
    }

    // Only the intervening scan shows the peer at the target's MAC.
    let mut intervening = shared.clone();
    assert!(intervening.accept_inventory("peer", vec![first.clone()], &rows[..1]));
    intervening.observe_inventory(
        &rows,
        first.received_at,
        config_version::ConfigVersion::initial(),
    );
    assert!(intervening.finish("peer", 1, &rows[..1]));
    assert_eq!(intervening.cards, [weak.clone(), first.clone()]);
    assert_eq!(intervening.writes, shared.writes);

    // The target can acquire its peer's MAC in a new collection after a
    // separate burn. Omitting the peer then cannot transfer its old MAC image.
    let mut changed_mac = shared.clone();
    let mut before_move = first.clone();
    before_move.base_mac = Some(moved_mac);
    let mut first_scan = rows.clone();
    first_scan[0].base_mac = Some(moved_mac);
    assert!(changed_mac.accept_inventory("moved", vec![before_move], &first_scan));
    changed_mac.record_cx7_write();
    let cutoff = first.received_at + chrono::Duration::seconds(1);
    changed_mac.observe_inventory(&rows[..1], cutoff, config_version::ConfigVersion::initial());
    let mut now = first.clone();
    now.observed_at = cutoff + chrono::Duration::seconds(1);
    now.received_at = now.observed_at;
    assert!(changed_mac.accept_inventory("moved", vec![now.clone()], &rows[..1]));
    assert!(changed_mac.finish("moved", 1, &rows[..1]));
    assert_eq!(changed_mac.cards, [weak.clone(), now]);
    assert_eq!(changed_mac.writes, shared.writes);

    // The frozen MAC now finds a replacement while the verified GUID is visible
    // at a second slot. Even after the GUID returns, the MAC can belong to that peer.
    let mut swapped = shared.clone();
    let mut target = first.clone();
    target.selector = NicFirmwareCardSelector::Mac(mac);
    assert!(swapped.accept_inventory("swap", vec![target.clone()], &rows[..1]));
    let mut replacement = rows[1].clone();
    replacement.pci_name.clone_from(&rows[0].pci_name);
    let relocated = MlxDeviceInfo {
        base_mac: Some(moved_mac),
        pci_name: rows[1].pci_name.clone(),
        ..rows[0].clone()
    };
    swapped.observe_inventory(
        &[replacement, relocated],
        cutoff,
        config_version::ConfigVersion::initial(),
    );
    target.observed_at = cutoff + chrono::Duration::seconds(1);
    target.received_at = target.observed_at;
    assert!(swapped.accept_inventory("swap", vec![target.clone()], &rows[..1]));
    assert!(swapped.finish("swap", 1, &rows[..1]));
    assert_eq!(swapped.cards, [weak.clone(), target]);
    assert_eq!(swapped.writes, shared.writes);

    shared.restoring = Some(NicFirmwareVerification::from_inventory(
        "both".into(),
        vec![first.clone(), second.clone()],
        &rows,
    ));
    assert!(shared.finish("both", 2, &rows));
    assert_eq!(shared.cards, [weak.clone(), first, second]);
    assert_eq!(shared.writes.len(), 1);
    assert_eq!(shared.writes[0].identity, weak.identity);
}

/// A repeated GUID on a different hardware pair cannot retire the earlier
/// pair's image or its outstanding write. An update of the same pair can.
#[test]
fn nic_firmware_preserves_image_for_an_incompatible_card_reporting_the_same_guid() {
    use crate::machine::nic_firmware::baseline::{NicFirmwareBaseline, NicFirmwareVerification};
    use crate::test_support::nic_firmware::verified_card;

    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let mut original = verified_card("shared-guid", "ConnectX-7");
    original.base_mac = Some(mac);
    let mut updated = original.clone();
    updated.firmware.psid = "other-hardware".into();
    // Only the incompatible sibling reports the shared GUID. It cannot rule
    // out the old compatible card at the exact MAC receiving the new command.
    let sibling = MlxDeviceInfo {
        pci_name: "0000:02:00.0".into(),
        ..firmware_device(
            MacAddress::new([2, 0, 0, 0, 0, 2]),
            Some("shared-guid"),
            &updated.firmware,
        )
    };
    // The compatible card may still have the target MAC, or its historical
    // MAC may be stale. The incompatible row cannot locate it in either case.
    for last_mac in [mac, MacAddress::new([2, 0, 0, 0, 0, 3])] {
        let mut saved = original.clone();
        saved.base_mac = Some(last_mac);
        let mut possible = NicFirmwareBaseline {
            cards: vec![saved, updated.clone()],
            ..Default::default()
        };
        possible.record_submission(
            "burn",
            &NicFirmwareCardSelector::Mac(mac),
            "0000:01:00.0",
            &original.firmware,
            &[
                firmware_device(mac, None, &original.firmware),
                sibling.clone(),
            ],
        );
        assert_eq!(possible.writes.len(), 2);
        // Finishing the incompatible hardware does not consume either possible write.
        let possible_writes = possible.writes.clone();
        assert!(possible.accept_inventory(
            "other",
            vec![updated.clone()],
            std::slice::from_ref(&sibling)
        ));
        assert!(possible.finish("other", 1, std::slice::from_ref(&sibling)));
        assert_eq!(possible.writes, possible_writes);
    }

    let mut baseline = NicFirmwareBaseline {
        cards: vec![original.clone()],
        ..Default::default()
    };
    baseline.record_cx7_write();
    let writes = baseline.writes.clone();
    for version in ["v1", "v2"] {
        updated.firmware.version = version.into();
        let rows = [firmware_device(mac, Some("shared-guid"), &updated.firmware)];
        baseline.restoring = Some(NicFirmwareVerification::from_inventory(
            "verify".into(),
            vec![updated.clone()],
            &rows,
        ));
        assert!(baseline.finish("verify", 1, &rows));
        assert_eq!(baseline.cards, [original.clone(), updated.clone()]);
        assert_eq!(baseline.writes, writes);
    }
}

/// A matching GUID cannot erase a different PSID reported during restoration.
/// Only a new complete verification can approve this hardware again.
#[test]
fn nic_firmware_rechecks_a_conflicting_psid_before_approving_a_sparse_report() {
    use crate::machine::nic_firmware::baseline::NicFirmwareBaseline;
    use crate::test_support::nic_firmware::verified_card;

    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let mut card = verified_card("same-guid", "ConnectX-7");
    card.base_mac = Some(mac);
    let valid = firmware_device(mac, Some("same-guid"), &card.firmware);
    let mut baseline = NicFirmwareBaseline::default();
    baseline.record_submission(
        "verify",
        &card.selector,
        "0000:01:00.0",
        &card.firmware,
        std::slice::from_ref(&valid),
    );
    let writes = baseline.writes.clone();
    assert!(baseline.accept_inventory("verify", vec![card.clone()], std::slice::from_ref(&valid)));
    let mut row = valid.clone();
    row.psid = Some("other-psid".into());
    let cutoff = card.received_at + chrono::Duration::seconds(1);
    baseline.observe_inventory(
        std::slice::from_ref(&row),
        cutoff,
        config_version::ConfigVersion::initial(),
    );
    row.psid = None;
    row.fw_version_running = None;
    baseline.observe_inventory(
        std::slice::from_ref(&row),
        cutoff + chrono::Duration::seconds(1),
        config_version::ConfigVersion::initial(),
    );
    assert!(!baseline.finish("verify", 1, &[row]));
    assert!(baseline.cards.is_empty());
    assert_eq!(baseline.writes, writes);

    card.observed_at = cutoff + chrono::Duration::seconds(2);
    card.received_at = card.observed_at;
    // The rescan identifies G but omits its known MAC. A later MAC-only
    // confirmation still identifies G using the version and part number.
    let mut guid_only = card.clone();
    guid_only.base_mac = None;
    let mut fresh = valid.clone();
    fresh.base_mac = None;
    assert!(baseline.accept_inventory("verify", vec![guid_only], &[fresh]));
    let mut mac_only = valid;
    mac_only.base_guid = None;
    assert!(baseline.finish("verify", 1, &[mac_only]));
    assert_eq!(baseline.cards, [card]);
    assert!(baseline.writes.is_empty());
}

/// A different GUID alone at the verified PCI function can invalidate an
/// earlier read without authorizing that occupant to complete the operation.
#[test]
fn nic_firmware_preserves_a_conflicting_slot_guid_when_the_mac_is_missing() {
    use crate::machine::nic_firmware::baseline::NicFirmwareBaseline;
    use crate::test_support::nic_firmware::verified_card;
    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let mut card = verified_card("original", "ConnectX-7");
    card.selector = NicFirmwareCardSelector::Mac(mac);
    card.base_mac = Some(mac);
    let valid = firmware_device(mac, Some("original"), &card.firmware);
    let mut baseline = NicFirmwareBaseline::default();
    baseline.record_submission(
        "verify",
        &card.selector,
        &valid.pci_name,
        &card.firmware,
        std::slice::from_ref(&valid),
    );
    let writes = baseline.writes.clone();
    assert!(baseline.accept_inventory("verify", vec![card.clone()], std::slice::from_ref(&valid)));
    let replacement = device(None, Some("replacement"));
    baseline.observe_inventory(
        &[replacement],
        card.received_at,
        config_version::ConfigVersion::initial(),
    );
    let sparse = firmware_device(mac, None, &card.firmware);
    assert!(!baseline.finish("verify", 1, &[sparse]));
    assert_eq!(baseline.writes, writes);
    assert!(baseline.cards.is_empty());
}

/// A duplicated MAC cannot hide a running-version conflict at the frozen slot.
#[test]
fn nic_firmware_rechecks_a_conflict_at_a_shared_mac_before_completion() {
    use crate::machine::nic_firmware::baseline::NicFirmwareBaseline;
    use crate::test_support::nic_firmware::verified_card;

    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let mut card = verified_card("unused", "ConnectX-7");
    card.selector = NicFirmwareCardSelector::Mac(mac);
    card.identity = card.selector.clone();
    card.base_mac = Some(mac);
    let valid = firmware_device(mac, None, &card.firmware);
    // Only the frozen slot can invalidate the target when both selectors match.
    for conflict_at_target in [true, false] {
        let mut baseline = NicFirmwareBaseline::default();
        baseline.record_submission(
            "update",
            &card.selector,
            &valid.pci_name,
            &card.firmware,
            std::slice::from_ref(&valid),
        );
        let writes = baseline.writes.clone();
        assert!(baseline.accept_inventory(
            "update",
            vec![card.clone()],
            std::slice::from_ref(&valid)
        ));
        let mut rows = [valid.clone(), valid.clone()];
        rows[1].pci_name = "0000:02:00.0".into();
        rows[usize::from(!conflict_at_target)].fw_version_running = Some("other-version".into());
        let cutoff = card.received_at + chrono::Duration::seconds(1);
        baseline.observe_inventory(&rows, cutoff, config_version::ConfigVersion::initial());
        let mut sparse = valid.clone();
        sparse.fw_version_running = None;
        assert_eq!(baseline.finish("update", 1, &[sparse]), !conflict_at_target);
        if conflict_at_target {
            assert!(baseline.cards.is_empty());
            assert_eq!(baseline.writes, writes);
            let mut fresh = card.clone();
            fresh.observed_at = cutoff + chrono::Duration::seconds(1);
            fresh.received_at = fresh.observed_at;
            assert!(baseline.accept_inventory(
                "update",
                vec![fresh.clone()],
                std::slice::from_ref(&valid)
            ));
            assert!(baseline.finish("update", 1, std::slice::from_ref(&valid)));
            assert_eq!(baseline.cards, [fresh]);
        }
    }
}

/// A newly reported GUID ties a real handout and later verification to an earlier
/// MAC-only approval. Another part or GUID that reused the MAC remains independent.
#[test]
fn firmware_submission_supersedes_only_compatible_mac_approvals() {
    use crate::machine::nic_firmware::baseline::{NicFirmwareBaseline, NicFirmwareVerification};
    use crate::test_support::nic_firmware::verified_card;

    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let mut before = verified_card("unused", "ConnectX-7");
    before.identity = NicFirmwareCardSelector::Mac(mac);
    before.selector = before.identity.clone();
    before.base_mac = Some(mac);
    let mut other = before.clone();
    other.firmware.part_number = "another-part".into();
    // The first case gains a GUID. The second stays MAC-only during an actual
    // version change. Neither can erase the incompatible card at the same MAC.
    for guid in [Some("now-reported"), None] {
        let mut after = before.clone();
        if let Some(guid) = guid {
            after.identity = NicFirmwareCardSelector::Guid(guid.into());
            after.selector = after.identity.clone();
        }
        after.firmware.version = "2.0".into();
        let actual = [firmware_device(mac, guid, &after.firmware)];
        let mut baseline = NicFirmwareBaseline {
            cards: vec![before.clone(), other.clone()],
            restoring: Some(NicFirmwareVerification::from_inventory(
                "previous".into(),
                vec![before.clone(), other.clone()],
                &[],
            )),
            ..Default::default()
        };
        let pre_flash = [firmware_device(mac, guid, &before.firmware)];
        baseline.record_submission(
            "update",
            &after.selector,
            "0000:01:00.0",
            &after.firmware,
            &pre_flash,
        );
        assert_eq!(
            baseline.restoring.as_ref().unwrap().cards,
            [before.clone(), other.clone()]
        );
        // A separate write to another part at the same MAC must survive completion.
        baseline.record_submission(
            "other-write",
            &other.identity,
            "0000:01:00.0",
            &other.firmware,
            &[],
        );
        baseline.restoring = Some(NicFirmwareVerification::from_inventory(
            "update".into(),
            vec![after.clone()],
            &[],
        ));
        assert!(baseline.finish("update", 1, &actual));
        assert_eq!(baseline.cards, [other.clone(), after.clone()]);
        assert_eq!(baseline.writes.len(), 1);
        baseline.confirm_no_write("other-write", &other.identity);
        assert!(baseline.writes.is_empty());

        // Two images were saved at this MAC before v1 was observed at handout.
        // A newly identified GUID can replace v1 only. A MAC-only result still
        // coalesces the final v2 tuple because nothing distinguishes the cards.
        let mut previous_v2 = before.clone();
        previous_v2.firmware.version = after.firmware.version.clone();
        previous_v2.image.sha256 = "23".repeat(32);
        let mut reused = NicFirmwareBaseline {
            cards: vec![before.clone(), previous_v2.clone()],
            ..Default::default()
        };
        // The MAC-selected command may execute after a replacement has taken
        // the slot. Seeing G before the handout cannot transfer either old MAC
        // image to H, including an independently saved image at the final version.
        if guid.is_some() {
            // The handout saw H on v1. A later MAC-only v2 match cannot move
            // the unrelated historical GUID's image or outstanding write to H.
            let mut historical = previous_v2.clone();
            historical.identity = NicFirmwareCardSelector::Guid("historical".into());
            let mut mac_verified = after.clone();
            mac_verified.identity = before.identity.clone();
            mac_verified.selector = before.selector.clone();
            let rows = [firmware_device(mac, None, &after.firmware)];
            for (saved, independent_write) in [
                // Only this submission saw the old MAC image.
                (vec![before.clone(), historical.clone()], false),
                // A legacy writer independently marked that image.
                (vec![before.clone(), historical.clone()], true),
                // There was never a MAC image from which to infer the handout GUID.
                (vec![historical.clone()], false),
            ] {
                let mut sparse = NicFirmwareBaseline {
                    cards: saved.clone(),
                    ..Default::default()
                };
                if independent_write {
                    sparse.record_cx7_write();
                }
                sparse.record_submission(
                    "update",
                    &before.selector,
                    "0000:01:00.0",
                    &after.firmware,
                    &pre_flash,
                );
                assert!(
                    sparse
                        .writes
                        .iter()
                        .any(|w| w.identity == historical.identity)
                );
                assert!(sparse.accept_inventory("update", vec![mac_verified.clone()], &rows));
                assert!(sparse.finish("update", 1, &rows));
                assert_eq!(sparse.cards, [saved, vec![mac_verified.clone()]].concat());
                assert!(
                    sparse
                        .writes
                        .iter()
                        .any(|w| w.identity == historical.identity)
                );
                if independent_write {
                    assert!(sparse.writes.iter().any(|w| w.identity == before.identity));
                }
            }

            // H previously used B but is now at A. Handing out B's update can
            // mark H as a possible writer without erasing A's sighting of H.
            let mac_b = MacAddress::new([2, 0, 0, 0, 0, 2]);
            let mut old_h = after.clone();
            old_h.base_mac = Some(mac_b);
            let mut second = mac_verified.clone();
            second.selector = NicFirmwareCardSelector::Mac(mac_b);
            second.identity = second.selector.clone();
            second.base_mac = Some(mac_b);
            second.verified_pci_name = "0000:02:00.0".into();
            let mut b_row = firmware_device(mac_b, Some("second"), &after.firmware);
            b_row.pci_name = second.verified_pci_name.clone();
            let current = [pre_flash[0].clone(), b_row.clone()];
            let mut two = NicFirmwareBaseline {
                cards: vec![historical.clone(), old_h.clone()],
                ..Default::default()
            };
            for target in [&mac_verified, &second] {
                two.record_submission(
                    "batch",
                    &target.selector,
                    &target.verified_pci_name,
                    &target.firmware,
                    &current,
                );
            }
            b_row.base_guid = None;
            let sparse = [rows[0].clone(), b_row];
            assert!(two.accept_inventory(
                "batch",
                vec![mac_verified.clone(), second.clone()],
                &sparse
            ));
            assert!(two.finish("batch", 2, &sparse));
            assert_eq!(two.cards, [historical.clone(), old_h, mac_verified, second]);
            assert!(
                two.writes
                    .iter()
                    .any(|write| write.identity == historical.identity)
            );

            // G moved from A/v1 to B/v2. Its own first handout identifies A's
            // old image; it cannot settle the separate image and write at B.
            let mac_b = MacAddress::new([2, 0, 0, 0, 0, 2]);
            let mut at_b = previous_v2.clone();
            at_b.selector = NicFirmwareCardSelector::Mac(mac_b);
            at_b.identity = at_b.selector.clone();
            at_b.base_mac = Some(mac_b);
            let mut moved = NicFirmwareBaseline {
                cards: vec![before.clone(), at_b.clone()],
                ..Default::default()
            };
            moved.record_submission(
                "update",
                &after.selector,
                "0000:01:00.0",
                &after.firmware,
                &pre_flash,
            );
            let mut at_new_mac = after.clone();
            at_new_mac.base_mac = Some(mac_b);
            let rows = [firmware_device(mac_b, guid, &after.firmware)];
            assert!(moved.accept_inventory("update", vec![at_new_mac.clone()], &rows));
            assert!(moved.finish("update", 1, &rows));
            assert_eq!(moved.cards, [at_b.clone(), at_new_mac]);
            assert_eq!(moved.writes.len(), 1);
            assert_eq!(moved.writes[0].identity, at_b.identity);
            let mut swapped = reused.clone();
            let mut replacement = after.clone();
            replacement.identity = NicFirmwareCardSelector::Guid("replacement".into());
            replacement.selector = before.selector.clone();
            let rows = [firmware_device(mac, Some("replacement"), &after.firmware)];
            swapped.record_submission(
                "update",
                &before.selector,
                "0000:01:00.0",
                &after.firmware,
                &pre_flash,
            );
            assert!(swapped.accept_inventory("update", vec![replacement.clone()], &rows));
            assert!(swapped.finish("update", 1, &rows));
            assert_eq!(
                swapped.cards,
                [before.clone(), previous_v2.clone(), replacement]
            );
            assert!(swapped.writes.iter().any(|w| w.identity == before.identity));
        }
        reused.record_submission(
            "update",
            &after.selector,
            "0000:01:00.0",
            &after.firmware,
            &pre_flash,
        );
        reused.restoring = Some(NicFirmwareVerification::from_inventory(
            "update".into(),
            vec![after.clone()],
            &actual,
        ));
        assert!(reused.finish("update", 1, &actual));
        if guid.is_some() {
            assert_eq!(reused.cards, [previous_v2, after.clone()]);
            assert_eq!(reused.writes.len(), 1);
            assert_eq!(reused.writes[0].identity, before.identity);
        } else {
            assert_eq!(reused.cards, [after.clone()]);
            assert!(reused.writes.is_empty());
        }

        // A possibly affected MAC is not proof that this was the old image.
        // Even a later receipt correlated to the update cannot supply its preimage.
        let mut conflicting = pre_flash[0].clone();
        conflicting.fw_version_running = Some("another-version".into());
        let other_card = firmware_device(mac, Some("sibling"), &before.firmware);
        // An off-slot row has the right MAC, GUID and pre-flash firmware but
        // Scout submits only to the frozen PCI function.
        let off_slot = MlxDeviceInfo {
            pci_name: "0000:02:00.0".into(),
            ..pre_flash[0].clone()
        };
        for ambiguous in [
            std::slice::from_ref(&off_slot),
            actual.as_slice(),
            &[conflicting],
            &[pre_flash[0].clone(), other_card],
        ] {
            let mut unknown = NicFirmwareBaseline {
                cards: vec![before.clone()],
                ..Default::default()
            };
            unknown.record_submission(
                "update",
                &after.selector,
                "0000:01:00.0",
                &after.firmware,
                ambiguous,
            );
            unknown.record_receipt("update", &after.selector, "0000:01:00.0", &after.firmware);
            unknown.restoring = Some(NicFirmwareVerification::from_inventory(
                "update".into(),
                vec![after.clone()],
                &[],
            ));
            assert!(unknown.finish("update", 1, &actual));
            assert_eq!(unknown.cards, [before.clone(), after.clone()]);
            assert_eq!(unknown.writes.len(), 1);
            assert_eq!(unknown.writes[0].identity, before.identity);
        }

        // A family handout can affect the old MAC, but cannot prove that this
        // particular version change happened on that earlier card.
        let mut broad = NicFirmwareBaseline {
            cards: vec![before.clone()],
            ..Default::default()
        };
        broad.record_svpc_write(&before.firmware);
        broad.record_submission(
            "update",
            &after.selector,
            "0000:01:00.0",
            &after.firmware,
            &pre_flash,
        );
        broad.restoring = Some(NicFirmwareVerification::from_inventory(
            "update".into(),
            vec![after],
            &[],
        ));
        assert!(broad.finish("update", 1, &actual));
        assert_eq!(broad.cards[0], before);
        assert_eq!(broad.cards.len(), 2);
        assert_eq!(broad.writes.len(), 1);
        assert_eq!(broad.writes[0].identity, before.identity);
    }
}

/// MAC-only verification needs the same observed hardware and firmware; a known
/// different GUID cannot fall back to a coincidentally identical tuple.
#[test]
fn lockdown_readback_checks_the_mac_only_firmware_tuple() {
    use crate::test_support::nic_firmware::verified_card;

    let mac = MacAddress::new([2, 0, 0, 0, 0, 1]);
    let mut saved = verified_card("original", "ConnectX-7");
    saved.base_mac = Some(mac);
    saved.selector = NicFirmwareCardSelector::Mac(mac);
    let observed = MlxDeviceInfo {
        part_number: Some(saved.firmware.part_number.clone()),
        psid: Some(saved.firmware.psid.clone()),
        fw_version_current: Some(saved.firmware.version.clone()),
        fw_version_running: Some(saved.firmware.version.clone()),
        ..device(Some(mac), None)
    };
    assert!(saved.matches_readback(&observed));
    // The narrow reply is compatible on its own, but the same inventory can
    // identify the saved GUID on a different card from the one answering.
    let mut baseline = crate::machine::nic_firmware::baseline::NicFirmwareBaseline {
        restoring: Some(
            crate::machine::nic_firmware::baseline::NicFirmwareVerification::from_inventory(
                "lock".into(),
                vec![saved.clone()],
                &[],
            ),
        ),
        ..Default::default()
    };
    let elsewhere = MlxDeviceInfo {
        pci_name: "0000:02:00.0".into(),
        ..firmware_device(
            MacAddress::new([2, 0, 0, 0, 0, 2]),
            Some("original"),
            &saved.firmware,
        )
    };
    let step = crate::machine::nic_firmware::NicFirmwareLockdownStep::Observe;
    assert_eq!(
        baseline.record_lockdown_identity(
            &restoring_operation("lock", step),
            &saved.selector,
            &observed,
            &[observed.clone(), elsewhere],
            chrono::Utc::now(),
            config_version::ConfigVersion::initial()
        ),
        Err(saved.identity.clone())
    );
    assert_eq!(baseline.restoring.as_ref().unwrap().cards, [saved.clone()]);
    assert!(
        baseline
            .record_lockdown_identity(
                &restoring_operation("lock", step),
                &saved.selector,
                &observed,
                std::slice::from_ref(&observed),
                chrono::Utc::now(),
                config_version::ConfigVersion::initial()
            )
            .is_ok()
    );
    // An approval established without any GUID uses the same tuple.
    let mut mac_only = saved.clone();
    mac_only.identity = NicFirmwareCardSelector::Mac(mac);
    assert!(mac_only.matches_readback(&observed));
    // A single-device MFT query can omit both PSID and running firmware.
    assert!(mac_only.matches_readback(&MlxDeviceInfo {
        psid: None,
        fw_version_running: None,
        ..observed.clone()
    }));

    let guid_only = device(None, Some("original"));
    assert!(saved.matches_readback(&guid_only));
    for changed in [
        MlxDeviceInfo {
            part_number: Some("another-part".into()),
            ..observed.clone()
        },
        MlxDeviceInfo {
            psid: Some("another-psid".into()),
            ..observed.clone()
        },
        MlxDeviceInfo {
            fw_version_current: Some("different-flash".into()),
            ..observed.clone()
        },
        MlxDeviceInfo {
            fw_version_running: Some("different-running".into()),
            ..observed.clone()
        },
    ] {
        assert!(!saved.matches_readback(&changed), "{changed:?}");
    }
    // A matching GUID cannot override a positively different running version.
    assert!(!saved.matches_readback(&MlxDeviceInfo {
        fw_version_running: Some("different-running".into()),
        ..guid_only
    }));
    for changed in [
        MlxDeviceInfo {
            part_number: None,
            ..observed.clone()
        },
        MlxDeviceInfo {
            fw_version_current: None,
            ..observed.clone()
        },
        MlxDeviceInfo {
            base_mac: None,
            ..observed.clone()
        },
        MlxDeviceInfo {
            base_guid: Some("replacement".into()),
            ..observed
        },
    ] {
        assert!(!saved.matches_readback(&changed), "{changed:?}");
    }
}
