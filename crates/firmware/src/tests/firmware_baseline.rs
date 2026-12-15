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

use std::collections::BTreeMap;

use carbide_test_support::Outcome::*;
use carbide_test_support::{scenarios, value_scenarios};
use model::rack_type::RackCapabilityType;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::firmware_baseline::{
    BoardSku, Channel, Component, FirmwareBaseline, ManifestError, ManifestWarning,
    ManifestWarningKind, Nvos, Section, SubComponent,
};

fn sot(boards: Value) -> String {
    sot_for("GB200NVL_72x1", boards)
}

fn sot_for(product: &str, boards: Value) -> String {
    json!({
        "ProductName": product,
        "Milestones": [{ "Name": "2.0.00-build50", "Tests": [], "BoardSKUs": boards }]
    })
    .to_string()
}

fn tray(firmware: Value) -> Value {
    json!([{ "Name": "Tray", "Type": "Compute Node", "Components": { "Firmware": firmware } }])
}

fn board(name: &str, board_type: &str, firmware: Value) -> Value {
    json!({ "Name": name, "Type": board_type, "Components": { "Firmware": firmware } })
}

fn entry(component: &str, version: &str, channel: &str) -> Value {
    json!({ "Component": component, "Version": version, "Type": channel })
}

fn switch_board() -> Value {
    json!({
        "SKUID": "Juliet-SKUID,920-9K36W-00MV-GS0, 920-9K36F-00MV-QS1",
        "Name": "P4978-Juliet_Switch",
        "Type": "Switch Tray",
        "Components": {
            "Firmware": [{
                "Component": "BMC+FPGA+EROT",
                "Version": "GB200-P4978_0004_260616.1.0",
                "Type": "Prod",
                "Locations": [{ "Location": "https://example.com/bmc.fwpkg", "Type": "Firmware" }],
                "SubComponents": [
                    { "Component": "BMC", "Version": "88.0002.1984", "SKUID": "0x7c05001b" },
                    { "Component": "EROT", "Version": "01.04.0055.0000_n04" }
                ]
            }],
            "Software": [{
                "Component": "NVOS",
                "Version": "25.02.4463",
                "Type": "Dev",
                "SubComponents": [{ "Component": "QM3", "Version": "35_2014_5118" }]
            }],
            "Documentation": [{ "Type": "UserGuide" }]
        }
    })
}

#[test]
fn parses_boards_components_and_channels() {
    let document = FirmwareBaseline::parse(&sot(json!([switch_board()]))).expect("valid SOT");

    assert_eq!(document.product, "GB200NVL_72x1");
    assert_eq!(document.milestone, "2.0.00-build50");
    assert_eq!(document.warnings, []);
    let [board] = document.boards.as_slice() else {
        panic!("expected one board, got {:?}", document.boards);
    };
    assert_eq!(board.device_type, RackCapabilityType::Switch);
    assert_eq!(board.name.as_deref(), Some("P4978-Juliet_Switch"));
    assert_eq!(
        board.part_numbers,
        ["Juliet-SKUID", "920-9K36W-00MV-GS0", "920-9K36F-00MV-QS1"]
    );

    let [firmware] = board.components.as_slice() else {
        panic!(
            "expected NVOS outside the board, got {:?}",
            board.components
        );
    };
    assert_eq!(firmware.section, Section::Firmware);
    assert_eq!(firmware.name, "BMC+FPGA+EROT");
    assert_eq!(firmware.channel, Channel::Prod);
    assert_eq!(firmware.subcomponents[0].name, "BMC");
    assert_eq!(
        firmware.subcomponents[0].version.as_deref(),
        Some("88.0002.1984")
    );
    assert_eq!(
        firmware.subcomponents[0].sku_id.as_deref(),
        Some("0x7c05001b")
    );
    assert_eq!(
        document.nvos,
        BTreeMap::from([nvos(Channel::Dev, Some("25.02.4463"), "35_2014_5118")])
    );
}

/// Parses, dropping the line and column from parser messages, which depend on
/// how `json!` orders keys under the build's `serde_json` features.
fn parse(json: String) -> Result<(), ManifestError> {
    FirmwareBaseline::parse(&json)
        .map(drop)
        .map_err(|error| match error {
            ManifestError::Invalid(message) => {
                let message = message
                    .split_once(" at line ")
                    .map_or(message.as_str(), |(head, _)| head);
                ManifestError::Invalid(message.to_owned())
            }
            error => error,
        })
}

fn invalid(message: &str) -> ManifestError {
    ManifestError::Invalid(message.to_owned())
}

fn not_an_object(path: &str) -> ManifestError {
    invalid(&format!(
        "{path}invalid type: sequence, expected a JSON object"
    ))
}

fn untyped_firmware(component: &str) -> ManifestError {
    ManifestError::MissingChannel {
        location: "Milestones[0].BoardSKUs[0].Components.Firmware[0]".to_owned(),
        component: component.to_owned(),
    }
}

fn nvos_twice(first: usize, second: usize) -> ManifestError {
    let location = |board| format!("Milestones[0].BoardSKUs[{board}].Components.Software[0]");
    ManifestError::DuplicateNvos {
        channel: Channel::Prod,
        first: location(first),
        second: location(second),
    }
}

#[test]
fn rejects_unusable_documents() {
    scenarios!(parse:
        "not JSON, or more after it" {
            "not json".to_owned() => FailsWith(invalid("expected ident")),
            format!("{HASH_BASE} x") => FailsWith(invalid("trailing characters")),
        }

        "a field RMS reads with the wrong JSON type, named by path" {
            sot(tray(json!([{ "Component": "BMC", "Version": true, "Type": "Prod" }])))
                => FailsWith(invalid("Milestones[0].BoardSKUs[0].Components.Firmware[0].Version: invalid type: boolean `true`, expected a string")),
            sot(tray(json!([{ "Component": "BMC", "Version": "1", "Type": "Prod", "Locations": [{ "Location": true }] }])))
                => FailsWith(invalid("Milestones[0].BoardSKUs[0].Components.Firmware[0].Locations[0].Location: invalid type: boolean `true`, expected a string")),
            sot(json!([{ "Type": "Compute Node", "Components": { "Software": null } }]))
                => FailsWith(invalid("Milestones[0].BoardSKUs[0].Components.Software: invalid type: null, expected a sequence")),
        }

        "a record written as an array, which RMS would read by field position" {
            r#"["P", []]"#.to_owned() => FailsWith(not_an_object("")),
            json!({ "ProductName": "P", "Milestones": [["1", null, []]] }).to_string()
                => FailsWith(not_an_object("Milestones[0]: ")),
            sot(json!([["Tray", "Switch Tray", {}]])) => FailsWith(not_an_object("Milestones[0].BoardSKUs[0]: ")),
            sot(json!([{ "Name": "Tray", "Type": "Switch Tray", "Components": [[entry("NVOS", "1", "Prod")], []] }]))
                => FailsWith(not_an_object("Milestones[0].BoardSKUs[0].Components: ")),
            sot(tray(json!([[null, "BMC", "1", "Prod", null, null, [], [], []]])))
                => FailsWith(not_an_object("Milestones[0].BoardSKUs[0].Components.Firmware[0]: ")),
            sot(json!([switch("Tray", json!([[null, "NVOS", "1", "Prod"]]))]))
                => FailsWith(not_an_object("Milestones[0].BoardSKUs[0].Components.Software[0]: ")),
            sot(tray(json!([{ "Component": "BMC", "Version": "1", "Type": "Prod", "Locations": [["https://example.com/bmc.fwpkg"]] }])))
                => FailsWith(not_an_object("Milestones[0].BoardSKUs[0].Components.Firmware[0].Locations[0]: ")),
            sot(tray(json!([{ "Component": "HMC", "Type": "Prod", "SubComponents": [["GPU", "1"]] }])))
                => FailsWith(not_an_object("Milestones[0].BoardSKUs[0].Components.Firmware[0].SubComponents[0]: ")),
        }

        "a missing or blank field RMS requires" {
            json!({ "Milestones": [] }).to_string()
                => FailsWith(invalid("missing field `ProductName`")),
            json!({ "ProductName": " ", "Milestones": [] }).to_string()
                => FailsWith(invalid("ProductName: expected a nonempty string")),
            sot(json!([{ "Name": "Tray", "Components": {} }]))
                => FailsWith(invalid("Milestones[0].BoardSKUs[0]: missing field `Type`")),
            sot(json!([{ "Name": "Tray", "Type": "Switch Tray" }]))
                => FailsWith(invalid("Milestones[0].BoardSKUs[0]: missing field `Components`")),
            sot(tray(json!([entry(" ", "1", "Prod")])))
                => FailsWith(invalid("Milestones[0].BoardSKUs[0].Components.Firmware[0].Component: expected a nonempty string")),
            sot(tray(json!([{ "Component": "HMC", "Type": "Prod", "SubComponents": [{ "Component": "GPU" }] }])))
                => FailsWith(invalid("Milestones[0].BoardSKUs[0].Components.Firmware[0].SubComponents[0]: missing field `Version`")),
        }

        "a repeated field or a malformed Sha256" {
            r#"{"ProductName":"P","ProductName":"Q","Milestones":[]}"#.to_owned()
                => FailsWith(invalid("duplicate field `ProductName`")),
            sot(tray(json!([{ "Component": "BMC", "Version": "1", "Type": "Prod", "Locations": [{ "Sha256": "abc" }] }])))
                => FailsWith(invalid("Milestones[0].BoardSKUs[0].Components.Firmware[0].Locations[0].Sha256: invalid Sha256: expected 64 hex characters")),
        }

        "not exactly one milestone" {
            json!({ "ProductName": "P", "Milestones": [] }).to_string()
                => FailsWith(ManifestError::MilestoneCount(0)),
            json!({ "ProductName": "P", "Milestones": [
                { "Name": "1", "BoardSKUs": [] },
                { "Name": "2", "BoardSKUs": [] }
            ] }).to_string() => FailsWith(ManifestError::MilestoneCount(2)),
        }

        "a name RMS cannot use in its firmware object ID" {
            sot_for("GB200/NVL", json!([])) => FailsWith(ManifestError::UnsafeName("ProductName")),
            json!({ "ProductName": "P", "Milestones": [{ "Name": "1\\2", "BoardSKUs": [] }] }).to_string()
                => FailsWith(ManifestError::UnsafeName("milestone Name")),
        }

        "Firmware RMS cannot select" {
            sot(tray(json!([{ "Component": "BMC", "Version": "1" }])))
                => FailsWith(untyped_firmware("BMC")),
            sot_for("VR-NVL72", tray(json!([{ "Component": "hmc", "Version": "1" }])))
                => FailsWith(untyped_firmware("hmc")),
        }

        "NVOS RMS cannot choose between" {
            sot(json!([
                switch("A", json!([nvos_entry("Prod", "1", "35.1")])),
                switch("B", json!([nvos_entry(" prod ", "1", "35.1")]))
            ])) => FailsWith(nvos_twice(0, 1)),
            sot(json!([
                switch("A", json!([nvos_entry("Prod", "1", "35.1")])),
                { "Name": "B", "Type": "switch tray", "Components": { "Software": [entry("nvos", "2", "Prod")] } }
            ])) => FailsWith(nvos_twice(0, 1)),
        }

        "BoardSKUs too deep to hash" {
            sot(json!([{
                "Type": "Switch Tray",
                "Extra": (0..200).fold(json!([]), |nested, _| json!([nested])),
                "Components": { "Firmware": [entry("BMC", "1", "Prod")] }
            }])) => FailsWith(ManifestError::BoardSkusTooDeep),
        }

        "nothing to grade" {
            sot(json!([])) => FailsWith(ManifestError::NoKnownBoards),
            sot(json!([{ "Type": "NIC Card", "Components": {} }])) => FailsWith(ManifestError::NoKnownBoards),
            sot(json!([{ "Type": "Power Shelf", "Components": {} }])) => FailsWith(ManifestError::NoVersionedComponents),
            sot(tray(json!([entry("BMC", " ", "Prod")]))) => FailsWith(ManifestError::NoVersionedComponents),
        }
    );
}

#[test]
fn reads_null_optional_fields_as_missing() {
    let json = sot(json!([{
        "Name": "Tray",
        "SKUID": null,
        "Type": "Switch Tray",
        "Components": {
            "Firmware": [{
                "Component": "BMC",
                "Version": null,
                "Type": "Prod",
                "SKUID": null,
                "Bundle": null,
                "LinkxRollout": null,
                "Locations": [{ "Location": null, "Sha256": null, "Required": null }],
                "SubComponents": [{ "Component": "BMC", "Version": "1", "SKUID": null, "Type": null }]
            }]
        }
    }]));

    let document = FirmwareBaseline::parse(&json).expect("valid SOT");

    assert_eq!(
        document.boards,
        [BoardSku {
            device_type: RackCapabilityType::Switch,
            name: Some("Tray".to_owned()),
            part_numbers: vec![],
            components: vec![Component {
                section: Section::Firmware,
                name: "BMC".to_owned(),
                version: None,
                channel: Channel::Prod,
                sku_id: None,
                subcomponents: vec![SubComponent {
                    name: "BMC".to_owned(),
                    version: Some("1".to_owned()),
                    sku_id: None,
                }],
            }],
        }]
    );
    assert_eq!(document.warnings, []);
}

fn board_type(board_type: &str) -> Option<RackCapabilityType> {
    let boards = json!([{
        "Type": board_type,
        "Components": { "Firmware": [entry("BMC", "1", "Prod")] }
    }]);
    FirmwareBaseline::parse(&sot(boards))
        .ok()
        .map(|document| document.boards[0].device_type.clone())
}

#[test]
fn maps_board_types() {
    value_scenarios!(board_type:
        "compute" {
            "Compute Node" => Some(RackCapabilityType::Compute),
            "compute tray" => Some(RackCapabilityType::Compute),
        }

        "switch" {
            "Switch Tray" => Some(RackCapabilityType::Switch),
        }

        "power shelf, with or without a space" {
            "PowerShelf" => Some(RackCapabilityType::PowerShelf),
            "Power Shelf" => Some(RackCapabilityType::PowerShelf),
        }

        "not a spelling RMS accepts" {
            "NIC Card" => None,
            "SwitchTray" => None,
        }
    );
}

fn first_channel(json: String) -> Channel {
    let document = FirmwareBaseline::parse(&json).expect("valid SOT");
    document.boards[0].components[0].channel.clone()
}

fn typed(component_type: &str) -> String {
    sot(tray(json!([entry("BMC", "1", component_type)])))
}

fn one_entry(product: &str, board_type: &str, section: &str, entry: Value) -> String {
    sot_for(
        product,
        json!([{ "Name": "Tray", "Type": board_type, "Components": { section: [entry] } }]),
    )
}

fn untyped(component: &str) -> Value {
    json!({
        "Component": component,
        "Version": "1",
        "Locations": [{ "Location": "https://example.com/fw.fwpkg", "Type": "Firmware" }]
    })
}

#[test]
fn maps_channels() {
    value_scenarios!(first_channel:
        "Prod or Dev, in any letter case and ignoring surrounding spaces" {
            typed("Prod") => Channel::Prod,
            typed("dev") => Channel::Dev,
            typed(" Prod ") => Channel::Prod,
        }

        "any other Type, trimmed, with ASCII letters lowercased" {
            typed(" Beta ") => Channel::Other("beta".to_owned()),
            typed("RÉLEASE") => Channel::Other("rÉlease".to_owned()),
        }

        "no Type on a VR-NVL72 package, which RMS infers as Prod on any board" {
            one_entry("VR-NVL72", "Compute Node", "Firmware", untyped("HMC")) => Channel::Prod,
            one_entry("VR-NVL72", "Power Shelf", "Firmware", untyped("BMC")) => Channel::Prod,
            one_entry("VR-NVL72", "Compute Node", "Software", untyped("HMC")) => Channel::Prod,
        }

        "no Type on other Software" {
            one_entry("GB200NVL_72x1", "Compute Node", "Software", untyped("HMC")) => Channel::Unspecified,
            one_entry("VR-NVL72", "Compute Node", "Software", untyped("hmc")) => Channel::Unspecified,
        }
    );
}

fn warnings(boards: Value) -> Vec<ManifestWarning> {
    FirmwareBaseline::parse(&sot(boards))
        .expect("valid SOT")
        .warnings
}

fn on(board: &str, kind: ManifestWarningKind) -> ManifestWarning {
    ManifestWarning {
        board: board.to_owned(),
        kind,
    }
}

fn conflict_on(
    board: &str,
    section: Section,
    component: &str,
    subcomponent: Option<&str>,
    versions: [&str; 2],
) -> ManifestWarning {
    on(
        board,
        ManifestWarningKind::ConflictingVersions {
            section,
            channel: Channel::Prod,
            component: component.to_owned(),
            component_sku_id: None,
            subcomponent: subcomponent.map(str::to_owned),
            subcomponent_sku_id: None,
            versions: versions.map(str::to_owned).to_vec(),
        },
    )
}

fn conflict(
    section: Section,
    component: &str,
    subcomponent: Option<&str>,
    versions: [&str; 2],
) -> ManifestWarning {
    conflict_on("Tray", section, component, subcomponent, versions)
}

fn no_type(component: &str) -> ManifestWarning {
    let component = component.to_owned();
    let channel = Channel::Unspecified;
    on(
        "Tray",
        ManifestWarningKind::MissingChannel { component, channel },
    )
}

fn unknown_type(component: &str, channel: &str) -> ManifestWarning {
    let (component, channel) = (component.to_owned(), channel.to_owned());
    on(
        "Tray",
        ManifestWarningKind::UnknownChannel { component, channel },
    )
}

fn unknown_board(board: &str, board_type: &str) -> ManifestWarning {
    let board_type = board_type.to_owned();
    on(board, ManifestWarningKind::UnknownBoardType { board_type })
}

fn ignored_nvos(location: &str) -> ManifestWarning {
    let location = location.to_owned();
    on("Tray", ManifestWarningKind::IgnoredNvos { location })
}

fn shared(board: &str, component: &str, other_board: &str) -> ManifestWarning {
    let kind = ManifestWarningKind::SharedComponent {
        component: component.to_owned(),
        channel: Channel::Prod,
        other_board: other_board.to_owned(),
    };
    on(board, kind)
}

#[test]
fn reports_warnings() {
    value_scenarios!(warnings:
        "no warnings for distinct entries" {
            tray(json!([entry("SBIOS+EROT", "A", "Prod"), entry("SBIOS+EROT", "B", "Dev")])) => vec![],
            tray(json!([{ "Component": "HMC", "Type": "Prod", "SubComponents": [
                { "Component": "GPU", "Version": "97.00.F8.00.1B", "SKUID": "0x5d060000" },
                { "Component": "GPU", "Version": "97.00.F8.00.19", "SKUID": "0xf1050000" }
            ] }])) => vec![],
            tray(json!([entry("HMC", "1", "Prod"), entry("HMC ", "2", "Prod")])) => vec![],
        }

        "conflicting versions" {
            tray(json!([entry("CX7", "28.49.1118", "Prod"), entry("CX7", "28.47.2682", "Prod")]))
                => vec![conflict(Section::Firmware, "CX7", None, ["28.47.2682", "28.49.1118"])],
            json!([switch("Tray", json!([{ "Component": "NVOS", "Version": "25.02", "Type": "Prod", "SubComponents": [
                { "Component": "QM3", "Version": "35_2014_5118" },
                { "Component": "QM3", "Version": "35_2014_5138" }
            ] }]))]) => vec![conflict(Section::Software, "NVOS", Some("QM3"), ["35_2014_5118", "35_2014_5138"])],
            tray(json!([
                { "Component": "HMC", "Type": "Prod", "SubComponents": [{ "Component": "GPU", "Version": "1" }] },
                { "Component": "HMC", "Type": "Prod", "SubComponents": [{ "Component": "GPU", "Version": "2" }] }
            ])) => vec![conflict(Section::Firmware, "HMC", Some("GPU"), ["1", "2"])],
        }

        "channel" {
            json!([{ "Name": "Tray", "Type": "Compute Node", "Components": { "Software": [
                { "Component": "DOCA", "Version": "1" }
            ] } }]) => vec![no_type("DOCA")],
            tray(json!([entry("CX7", "1", "Beta")])) => vec![unknown_type("CX7", "Beta")],
        }

        "NVOS RMS does not install" {
            json!([{ "Name": "Tray", "Type": "Compute Node", "Components": {
                "Firmware": [entry("BMC", "1", "Prod")],
                "Software": [entry("NVOS", "1", "Prod")]
            } }]) => vec![ignored_nvos("Software[0] (NVOS)")],
            json!([switch("Tray", json!([
                { "Component": "NVOS", "Version": "1" },
                nvos_entry("Prod", "2", "35.2")
            ]))]) => vec![no_type("NVOS")],
        }

        "a component an earlier board lists for the same device type" {
            json!([
                board("A", "Compute Node", json!([entry("BMC", "1", "Prod")])),
                board("B", "Compute Tray", json!([entry("BMC", "2", "Prod")]))
            ]) => vec![shared("B", "BMC", "A")],
            json!([
                board("A", "Compute Node", json!([entry("PMC", "1", "Prod")])),
                board("B", "Power Shelf", json!([entry("PMC", "1", "Prod")]))
            ]) => vec![shared("B", "PMC", "A")],
            json!([
                board("A", "Switch Tray", json!([entry("BMC-CPLD", "1", "Prod")])),
                board("B", "Switch Tray", json!([entry("BMC CPLD", "1", "Prod")]))
            ]) => vec![shared("B", "BMC CPLD", "A")],
            json!([
                board("A", "Compute Node", json!([entry("BMC", "1", "Prod")])),
                board("B", "Switch Tray", json!([entry("BMC", "1", "Prod")])),
                board("C", "Compute Node", json!([entry("BMC", "1", "Dev")]))
            ]) => vec![],
        }

        "board order, each board's entries, then its conflicts, then shared components" {
            json!([
                { "Name": "Tray", "Type": "Compute Node", "Components": {
                    "Firmware": [
                        entry("HMC", "1", "Prod"),
                        entry("CX7", "1", "Prod"),
                        entry("SBIOS", "1", "Beta"),
                        entry("HMC", "2", "Prod"),
                        entry("CX7", "2", "Prod")
                    ],
                    "Software": [{ "Component": "DOCA", "Version": "1" }]
                } },
                { "Name": "NIC", "Type": "NIC Card", "Components": { "Firmware": [{ "Component": "CX7", "Version": "1" }] } },
                board("Tray 2", "Compute Node", json!([entry("HMC", "3", "Prod"), entry("HMC", "4", "Prod")]))
            ]) => vec![
                unknown_type("SBIOS", "Beta"),
                no_type("DOCA"),
                conflict(Section::Firmware, "CX7", None, ["1", "2"]),
                conflict(Section::Firmware, "HMC", None, ["1", "2"]),
                unknown_board("NIC", "NIC Card"),
                conflict_on("Tray 2", Section::Firmware, "HMC", None, ["3", "4"]),
                shared("Tray 2", "HMC", "Tray"),
            ],
        }
    );
}

#[test]
fn drops_stub_boards_but_keeps_nvos_only_switches() {
    let document = FirmwareBaseline::parse(&sot(json!([
        board("Compute", "Compute Node", json!([entry("BMC", "1", "Prod")])),
        { "Name": "Power Shelf", "Type": "Power Shelf", "Components": {} },
        board("Blank", "Power Shelf", json!([entry("PMC", " ", "Prod")])),
        switch("Empty Switch", json!([{ "Component": "NVOS", "Version": " ", "Type": "Dev" }])),
        switch("NVOS Switch", json!([nvos_entry("Prod", "25.02", "35.1")])),
    ])))
    .expect("valid SOT");

    let board_names: Vec<_> = document
        .boards
        .iter()
        .map(|board| board.name.as_deref())
        .collect();
    assert_eq!(board_names, [Some("Compute"), Some("NVOS Switch")]);
    assert!(
        !document.nvos.contains_key(&Channel::Dev),
        "a dropped switch's unversioned NVOS is not left in the baseline"
    );
    let warnings: Vec<_> = document.warnings.iter().map(ToString::to_string).collect();
    assert_eq!(
        warnings,
        [
            "Power Shelf: skipped the board: no component has a version",
            "Blank: skipped the board: no component has a version",
            "Empty Switch: skipped the board: no component has a version",
        ]
    );
}

#[test]
fn conflict_warnings_identify_package_and_chip_variants() {
    let packages = ["1", "2"].map(|version| {
        json!({
            "Component": "HMC", "SKUID": "package-A", "Type": "Dev", "Version": version,
            "SubComponents": [
                { "Component": "GPU", "SKUID": "0x01", "Version": version },
                { "Component": "GPU", "SKUID": "0x02", "Version": version }
            ]
        })
    });
    let warnings = warnings(tray(json!(packages)));
    let messages: Vec<_> = warnings.iter().map(ToString::to_string).collect();
    assert_eq!(
        messages,
        [
            r#"Tray: Firmware "HMC" (Dev, component SKUID package-A) is listed with different versions: 1, 2"#,
            r#"Tray: Firmware "HMC"/"GPU" (Dev, component SKUID package-A, subcomponent SKUID 0x01) is listed with different versions: 1, 2"#,
            r#"Tray: Firmware "HMC"/"GPU" (Dev, component SKUID package-A, subcomponent SKUID 0x02) is listed with different versions: 1, 2"#,
        ]
    );
}

fn conflict_message(component_type: Value) -> Option<String> {
    let doca = |version| json!({ "Component": "DOCA", "Version": version, "Type": component_type });
    let boards = json!([{ "Name": "Tray", "Type": "Compute Node", "Components": {
        "Software": [doca("1"), doca("2")]
    } }]);
    warnings(boards).last().map(ToString::to_string)
}

#[test]
fn conflict_warnings_name_channels_in_words() {
    value_scenarios!(conflict_message:
        "a channel neither rack selects" {
            Value::Null => Some(r#"Tray: Software "DOCA" (no Type) is listed with different versions: 1, 2"#.to_owned()),
            json!(" Beta ") => Some(r#"Tray: Software "DOCA" (Type "beta") is listed with different versions: 1, 2"#.to_owned()),
        }
    );
}

fn switch(name: &str, software: Value) -> Value {
    json!({ "Name": name, "Type": "Switch Tray", "Components": { "Software": software } })
}

fn nvos_entry(channel: &str, version: &str, qm3: &str) -> Value {
    json!({
        "Component": "NVOS",
        "Version": version,
        "Type": channel,
        "Locations": [{
            "Location": format!("https://example.com/{channel}/nvos-amd64-{version}.bin"),
            "LocationType": "HTTPS"
        }],
        "SubComponents": [{ "Component": "QM3", "Version": qm3 }]
    })
}

fn nvos(channel: Channel, version: Option<&str>, qm3: &str) -> (Channel, Nvos) {
    let nvos = Nvos {
        version: version.map(str::to_owned),
        sku_id: None,
        subcomponents: vec![SubComponent {
            name: "QM3".to_owned(),
            version: Some(qm3.to_owned()),
            sku_id: None,
        }],
    };
    (channel, nvos)
}

fn selected_nvos(boards: Value) -> BTreeMap<Channel, Nvos> {
    FirmwareBaseline::parse(&sot(boards))
        .expect("valid SOT")
        .nvos
}

#[test]
fn selects_one_nvos_per_channel() {
    value_scenarios!(selected_nvos:
        "each channel's entry, chips included, from any switch tray" {
            json!([
                switch("A", json!([nvos_entry("Prod", "1", "35.1")])),
                switch("B", json!([nvos_entry("Dev", "2", "35.2")]))
            ]) => BTreeMap::from([
                nvos(Channel::Prod, Some("1"), "35.1"),
                nvos(Channel::Dev, Some("2"), "35.2"),
            ]),
        }

        "board Type and NVOS name in any letter case" {
            json!([{ "Name": "A", "Type": "switch tray", "Components": { "Software": [{
                "Component": "nvos", "Version": "1", "Type": "Prod",
                "SubComponents": [{ "Component": "QM3", "Version": "35.1" }]
            }] } }]) => BTreeMap::from([nvos(Channel::Prod, Some("1"), "35.1")]),
        }

        "a version on the chips alone" {
            json!([switch("A", json!([{
                "Component": "NVOS", "Type": "Prod",
                "SubComponents": [{ "Component": "QM3", "Version": "35.1" }]
            }]))]) => BTreeMap::from([nvos(Channel::Prod, None, "35.1")]),
        }
    );
}

const HASH_BASE: &str = r#"{"ProductName":"P","Milestones":[{"Name":"1","BoardSKUs":[{"Type":"Switch Tray","Components":{"Firmware":[{"Component":"BMC","Version":"1","Type":"Prod"}]}}]}]}"#;

fn same_hash_as_base(json: &str) -> bool {
    let hash = |json: &str| {
        FirmwareBaseline::parse(json)
            .expect("valid SOT")
            .content_sha256
    };
    hash(json) == hash(HASH_BASE)
}

#[test]
fn hashes_firmware_content_only() {
    value_scenarios!(same_hash_as_base:
        "same firmware" {
            r#"{ "Milestones": [ { "BoardSKUs": [ { "Components": { "Firmware": [
                { "Type": "Prod", "Version": "1", "Component": "BMC" } ] }, "Type": "Switch Tray" } ],
                "Name": "1" } ], "ProductName": "P" }"# => true,
            r#"{"ProductName":"P","Milestones":[{"Name":"1","Tests":[{"Id":"L0","Status":"PASS"}],"Tags":[],"BoardSKUs":[{"Type":"Switch Tray","Components":{"Firmware":[{"Component":"BMC","Version":"1","Type":"Prod"}]}}]}]}"# => true,
        }

        "different firmware" {
            r#"{"ProductName":"Q","Milestones":[{"Name":"1","BoardSKUs":[{"Type":"Switch Tray","Components":{"Firmware":[{"Component":"BMC","Version":"1","Type":"Prod"}]}}]}]}"# => false,
            r#"{"ProductName":"P","Milestones":[{"Name":"2","BoardSKUs":[{"Type":"Switch Tray","Components":{"Firmware":[{"Component":"BMC","Version":"1","Type":"Prod"}]}}]}]}"# => false,
            r#"{"ProductName":"P","Milestones":[{"Name":"1","BoardSKUs":[{"Type":"Switch Tray","Components":{"Firmware":[{"Component":"BMC","Version":"2","Type":"Prod"}]}}]}]}"# => false,
        }

        "fields NICo does not parse still count" {
            r#"{"ProductName":"P","Milestones":[{"Name":"1","BoardSKUs":[{"Type":"Switch Tray","Components":{"Firmware":[{"Component":"BMC","Version":"1","Type":"Prod","Locations":[{"Location":"https://example.com/bmc.fwpkg"}]}]}}]}]}"# => false,
        }
    );
}

#[test]
fn identifies_invalid_unicode_in_hashed_metadata() {
    let json = HASH_BASE.replace(
        r#""Type":"Prod""#,
        r#""Type":"Prod","Notes":[{"Text":"first"},{"Text":"\uDC00"}]"#,
    );
    let Err(ManifestError::Invalid(message)) = FirmwareBaseline::parse(&json) else {
        panic!("expected an invalid Unicode escape");
    };
    assert!(
        message.starts_with("Milestones[0].BoardSKUs[0].Components.Firmware[0].Notes[1].Text:"),
        "{message}"
    );
}

#[test]
fn hashes_a_fixed_canonical_form() {
    let json = r#"{ "ProductName": "P", "Milestones": [{ "Name": "1", "BoardSKUs": [{
        "Type": "Switch Tray", "Revision": 1.50, "Name": "\u0054ray",
        "Components": { "Firmware": [{ "Version": "1", "Component": "BMC", "Type": "Prod" }] }
    }] }] }"#;
    let canonical = r#"["P","1",[{"Components":{"Firmware":[{"Component":"BMC","Type":"Prod","Version":"1"}]},"Name":"Tray","Revision":1.50,"Type":"Switch Tray"}]]"#;

    assert_eq!(
        FirmwareBaseline::parse(json)
            .expect("valid SOT")
            .content_sha256,
        hex::encode(Sha256::digest(canonical))
    );
}

#[test]
fn accepts_numbers_of_any_size() {
    let json = r#"{"ProductName":"P","Milestones":[{"Name":"1","Tests":[{"Score":1e400}],"BoardSKUs":[{"Type":"Switch Tray","Revision":-1e400,"Components":{"Firmware":[{"Component":"BMC","Version":"1","Type":"Prod"}]}}]}]}"#;

    FirmwareBaseline::parse(json).expect("numbers outside LinkxRollout are never decoded");
}

fn linkx_rollout(nesting: usize) -> String {
    let value = "[".repeat(nesting) + &"]".repeat(nesting);
    HASH_BASE.replace(
        r#""Type":"Prod""#,
        &format!(r#""Type":"Prod","LinkxRollout":{value}"#),
    )
}

fn accepted(json: String) -> bool {
    FirmwareBaseline::parse(&json).is_ok()
}

#[test]
fn limits_linkx_rollout_nesting_as_rms_does() {
    value_scenarios!(accepted:
        "within RMS's document-wide nesting limit" {
            linkx_rollout(1) => true,
        }

        "beyond it" {
            linkx_rollout(122) => false,
        }
    );
}
