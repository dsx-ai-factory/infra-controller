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
    use crate::machine::nic_firmware::baseline::{NicFirmwareBaseline, NicFirmwareVerification};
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
    // Scout guards this request by MAC. Even a report naming the replacement
    // cannot exclude a later swap back to the original hardware.
    baseline.record_submission(
        "update",
        &selector,
        &replacement.firmware,
        &[device(Some(mac), Some("replacement"))],
    );
    assert!(
        !baseline
            .writes
            .iter()
            .any(|write| write.identity == incompatible.identity)
    );
    baseline.restoring = Some(NicFirmwareVerification {
        operation_id: "update".into(),
        cards: vec![replacement.clone()],
        ambiguous_macs: Vec::new(),
    });
    assert!(baseline.finish("update", 1, &[device(Some(mac), Some("replacement"))]));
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

    let card = verified_card("card", "ConnectX-7");
    let mut baseline = NicFirmwareBaseline {
        cards: vec![card.clone()],
        ..Default::default()
    };
    baseline.record_submission("first", &card.identity, &card.firmware, &[]);
    baseline.confirm_no_write("first", &card.identity);
    assert!(baseline.writes.is_empty());

    baseline.record_submission("second", &card.identity, &card.firmware, &[]);
    baseline.restoring = Some(NicFirmwareVerification {
        operation_id: "second".into(),
        cards: vec![card.clone()],
        ambiguous_macs: Vec::new(),
    });
    baseline.record_cx7_write();
    baseline.confirm_no_write("second", &card.identity);
    assert!(!baseline.finish("second", 1, &[]));
    assert_eq!(baseline.writes.len(), 1);
    assert_eq!(baseline.writes[0].identity, card.identity);
    assert_eq!(baseline.cards, [card]);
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
        baseline.record_submission("guid", &target.identity, &target.firmware, &devices);
        assert_eq!(baseline.writes.len(), 1);
        assert_eq!(baseline.writes[0].identity, target.identity);
        baseline.confirm_no_write("guid", &target.identity);
    }

    baseline.cards[1].observed_at -= chrono::Duration::seconds(1);
    baseline.cards[1].received_at -= chrono::Duration::seconds(1);
    for (selector, devices) in [
        // The current occupant of the MAC cannot identify its historical owner.
        (&target.identity, vec![device(Some(mac), Some("sibling"))]),
        // A MAC handout can reach the GUID whose MAC has never been reported.
        (&sibling.identity, vec![]),
    ] {
        baseline.record_submission("update", selector, &target.firmware, &devices);
        for card in [&sibling, &target] {
            assert!(baseline.writes.iter().any(|w| w.identity == card.identity));
        }
        baseline.confirm_no_write("update", selector);
    }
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
        baseline.restoring = Some(NicFirmwareVerification {
            operation_id: "verified".into(),
            cards: vec![observed.clone()],
            ambiguous_macs: Vec::new(),
        });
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
        restoring: Some(NicFirmwareVerification {
            operation_id: "verify".into(),
            cards: vec![card.clone()],
            ambiguous_macs: Vec::new(),
        }),
        ..Default::default()
    };

    // The positive GUID identifies the same card despite its new MAC.
    let moved = firmware_device(new_mac, Some("original"), &card.firmware);
    assert!(baseline.finish("verify", 1, &[moved]));
    assert_eq!(baseline.cards[0].base_mac, Some(new_mac));

    // The next inventory omits its GUID. The MAC handout still puts the saved
    // GUID approval back in the set that needs verification.
    let mac_selector = NicFirmwareCardSelector::Mac(new_mac);
    let mac_only = firmware_device(new_mac, None, &card.firmware);
    baseline.record_submission("update", &mac_selector, &card.firmware, &[mac_only]);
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
    let verification = NicFirmwareVerification {
        operation_id: "verified".into(),
        cards: vec![mac_only.clone(), moved.clone()],
        ambiguous_macs: Vec::new(),
    };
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
    assert!(baseline.restoring.is_none());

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
        let before_flash = [firmware_device(mac, guid, &before.firmware)];
        let actual = [firmware_device(mac, guid, &after.firmware)];
        let mut baseline = NicFirmwareBaseline {
            cards: vec![before.clone(), other.clone()],
            restoring: Some(NicFirmwareVerification {
                operation_id: "previous".into(),
                cards: vec![before.clone(), other.clone()],
                ambiguous_macs: Vec::new(),
            }),
            ..Default::default()
        };
        baseline.record_submission("update", &after.selector, &after.firmware, &before_flash);
        assert_eq!(baseline.restoring.as_ref().unwrap().cards, [other.clone()]);
        // A separate write to another part at the same MAC must survive completion.
        baseline.record_submission("other-write", &other.identity, &other.firmware, &[]);
        baseline.restoring = Some(NicFirmwareVerification {
            operation_id: "update".into(),
            cards: vec![after.clone()],
            ambiguous_macs: Vec::new(),
        });
        assert!(baseline.finish("update", 1, &actual));
        assert_eq!(baseline.cards, [other.clone(), after.clone()]);
        assert_eq!(baseline.writes.len(), 1);
        baseline.confirm_no_write("other-write", &other.identity);
        assert!(baseline.writes.is_empty());

        // A family handout can affect the old MAC, but cannot prove that this
        // particular version change happened on that earlier card.
        let mut broad = NicFirmwareBaseline {
            cards: vec![before.clone()],
            ..Default::default()
        };
        broad.record_svpc_write(&before.firmware);
        broad.record_submission("update", &after.selector, &after.firmware, &actual);
        broad.restoring = Some(NicFirmwareVerification {
            operation_id: "update".into(),
            cards: vec![after],
            ambiguous_macs: Vec::new(),
        });
        assert!(broad.finish("update", 1, &actual));
        assert_eq!(broad.cards[0], before);
        assert_eq!(broad.cards.len(), 2);
        assert_eq!(broad.writes.len(), 1);
        assert_eq!(broad.writes[0].identity, before.identity);
    }

    // Matching final firmware cannot transfer history between two explicitly
    // different GUIDs, even if both were observed at this one MAC.
    let mut baseline = NicFirmwareBaseline {
        cards: vec![before.clone()],
        ..Default::default()
    };
    let mut replacement = before.clone();
    replacement.identity = NicFirmwareCardSelector::Guid("replacement".into());
    baseline.record_submission(
        "swap",
        &before.selector,
        &before.firmware,
        &[firmware_device(mac, Some("original"), &before.firmware)],
    );
    baseline.restoring = Some(NicFirmwareVerification {
        operation_id: "swap".into(),
        cards: vec![replacement.clone()],
        ambiguous_macs: Vec::new(),
    });
    assert!(baseline.finish(
        "swap",
        1,
        &[firmware_device(mac, Some("replacement"), &before.firmware)]
    ));
    assert_eq!(baseline.cards, [before.clone(), replacement]);
    assert!(
        baseline
            .writes
            .iter()
            .any(|write| write.identity == before.identity)
    );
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
