/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

#[path = "support/nic_firmware.rs"]
mod support;

use std::str::FromStr;

use carbide_uuid::device::DeviceId;
use carbide_uuid::firmware_baseline::FirmwareBaselineId;
use carbide_uuid::rack::{RackId, RackProfileId};
use prost::Message as _;
use rpc::forge::firmware_baseline_scope::Scope;
use rpc::forge::{
    FirmwareBaselineAssignment, FirmwareBaselineAssignmentChange, FirmwareBaselineAssignmentResult,
    FirmwareBaselineScope, FirmwareBaselineVendorModel, RackCapabilityType,
    SetFirmwareBaselineRequest, SetFirmwareBaselineResponse,
};
use serde_json::{Value, json};
use support::{Exchange, assert_success, run_command};
use tonic::Status;

const SET_METHOD: &str = "/forge.Forge/SetFirmwareBaseline";
const HOST_ID: &str = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg";
const SWITCH_ID: &str = "sw100nt038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg";
const RACK_PROFILE_ID: &str = "NVL72";
const RACK_ID: &str = "12345678-1234-5678-90ab-cdef01234567";
const MANIFEST_WITH_WHITESPACE: &str =
    "\n  {\r\n\t\"ProductName\" :  \"GB200\" ,\n   \"Milestones\": [  ]  }\n\n";

fn table_rows(text: &str) -> Vec<Vec<String>> {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix('|')?.strip_suffix('|'))
        .map(|line| line.split('|').map(|cell| cell.trim().to_owned()).collect())
        .collect()
}

fn csv_rows(bytes: &[u8]) -> Vec<Vec<String>> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(bytes)
        .records()
        .map(|row| row.expect("valid CSV").iter().map(str::to_owned).collect())
        .collect()
}

fn write_manifest(dir: &tempfile::TempDir, name: &str, contents: &str) -> String {
    let path = dir.path().join(name);
    std::fs::write(&path, contents).expect("write manifest fixture");
    path.to_string_lossy().into_owned()
}

fn minimal_response() -> SetFirmwareBaselineResponse {
    SetFirmwareBaselineResponse {
        baseline_id: Some(FirmwareBaselineId::new("GB200", "25.06")),
        assignments: vec![FirmwareBaselineAssignmentResult {
            device_type: RackCapabilityType::Compute as i32,
            change: FirmwareBaselineAssignmentChange::Set as i32,
            baseline_id: Some(FirmwareBaselineId::new("GB200", "25.06")),
            previous_baseline_id: None,
        }],
        overriding_assignments: Vec::new(),
        warnings: Vec::new(),
    }
}

fn full_response() -> SetFirmwareBaselineResponse {
    SetFirmwareBaselineResponse {
        baseline_id: Some(FirmwareBaselineId::new("GB200", "25.06")),
        assignments: vec![
            FirmwareBaselineAssignmentResult {
                device_type: RackCapabilityType::Compute as i32,
                change: FirmwareBaselineAssignmentChange::Replaced as i32,
                baseline_id: Some(FirmwareBaselineId::new("GB200", "25.06")),
                previous_baseline_id: Some(FirmwareBaselineId::new("GB200", "25.05")),
            },
            FirmwareBaselineAssignmentResult {
                device_type: RackCapabilityType::Switch as i32,
                change: FirmwareBaselineAssignmentChange::Unchanged as i32,
                baseline_id: Some(FirmwareBaselineId::new("GB200", "25.06")),
                previous_baseline_id: None,
            },
            FirmwareBaselineAssignmentResult {
                device_type: RackCapabilityType::PowerShelf as i32,
                change: FirmwareBaselineAssignmentChange::Kept as i32,
                baseline_id: Some(FirmwareBaselineId::new("GB200", "25.04")),
                previous_baseline_id: None,
            },
        ],
        overriding_assignments: vec![
            FirmwareBaselineAssignment {
                scope: Some(FirmwareBaselineScope {
                    scope: Some(Scope::RackId(RackId::new(RACK_ID))),
                }),
                device_type: RackCapabilityType::Compute as i32,
                baseline_id: Some(FirmwareBaselineId::new("GB200", "25.05")),
            },
            FirmwareBaselineAssignment {
                scope: Some(FirmwareBaselineScope {
                    scope: Some(Scope::VendorModel(FirmwareBaselineVendorModel {
                        vendor: "LenovoAMI".into(),
                        model: "ThinkSystem SR675 V3".into(),
                    })),
                }),
                device_type: RackCapabilityType::Compute as i32,
                baseline_id: Some(FirmwareBaselineId::new("SR675", "25.05")),
            },
            FirmwareBaselineAssignment {
                scope: Some(FirmwareBaselineScope {
                    scope: Some(Scope::DeviceId(
                        DeviceId::from_str(SWITCH_ID).expect("valid switch ID"),
                    )),
                }),
                device_type: RackCapabilityType::Switch as i32,
                baseline_id: Some(FirmwareBaselineId::new("GB200", "25.03")),
            },
        ],
        warnings: vec![
            "board PowerShelf has no version".into(),
            "board BMC skipped unknown field".into(),
        ],
    }
}

#[tokio::test]
async fn set_forwards_each_scope_and_manifest_byte_for_byte() {
    struct Case {
        scenario: &'static str,
        scope_args: &'static [&'static str],
        expected_scope: Scope,
    }

    let dir = tempfile::tempdir().expect("create tempdir");
    let manifest_path = write_manifest(&dir, "firmware-sot.json", MANIFEST_WITH_WHITESPACE);

    for case in [
        Case {
            scenario: "rack profile scope",
            scope_args: &["--rack-profile-id", RACK_PROFILE_ID],
            expected_scope: Scope::RackProfileId(RackProfileId::new(RACK_PROFILE_ID)),
        },
        Case {
            scenario: "rack scope",
            scope_args: &["--rack-id", RACK_ID],
            expected_scope: Scope::RackId(RackId::new(RACK_ID)),
        },
        Case {
            scenario: "device scope",
            scope_args: &["--device-id", HOST_ID],
            expected_scope: Scope::DeviceId(DeviceId::from_str(HOST_ID).expect("valid host ID")),
        },
        Case {
            scenario: "vendor and model scope",
            scope_args: &["--vendor", "Dell", "--model", "PowerEdge R760"],
            expected_scope: Scope::VendorModel(FirmwareBaselineVendorModel {
                vendor: "Dell".into(),
                model: "PowerEdge R760".into(),
            }),
        },
    ] {
        let mut args = vec![
            "--format",
            "json",
            "firmware",
            "baseline",
            "set",
            "--manifest-file",
            &manifest_path,
        ];
        args.extend_from_slice(case.scope_args);

        let output = run_command(
            &args,
            None,
            vec![Exchange {
                method: SET_METHOD,
                request: SetFirmwareBaselineRequest {
                    manifest: MANIFEST_WITH_WHITESPACE.into(),
                    scope: Some(FirmwareBaselineScope {
                        scope: Some(case.expected_scope),
                    }),
                }
                .encode_to_vec(),
                response: Ok(minimal_response().encode_to_vec()),
            }],
        )
        .await;
        assert_success(&output);
        let parsed: Value =
            serde_json::from_slice(&output.stdout).expect("valid JSON response for scope case");
        assert_eq!(parsed["baseline_id"], "GB200_25.06", "{}", case.scenario);
    }
}

#[tokio::test]
async fn set_renders_table_csv_json_and_yaml_with_and_without_overrides_and_warnings() {
    struct Case<'a> {
        scenario: &'static str,
        response: SetFirmwareBaselineResponse,
        expected_table_rows: Vec<Vec<&'a str>>,
        expect_overrides_heading: bool,
        expected_warnings: Vec<&'static str>,
        expected_csv_rows: Vec<Vec<&'a str>>,
        expected_json: Value,
    }

    let dir = tempfile::tempdir().expect("create tempdir");
    let manifest_path = write_manifest(&dir, "sot.json", "{}");
    let expected_request = SetFirmwareBaselineRequest {
        manifest: "{}".into(),
        scope: Some(FirmwareBaselineScope {
            scope: Some(Scope::RackProfileId(RackProfileId::new(RACK_PROFILE_ID))),
        }),
    }
    .encode_to_vec();

    let rack_scope_cell = format!("rack {RACK_ID}");
    let switch_scope_cell = format!("device {SWITCH_ID}");

    // A newer Core can return a device type and change this CLI does not know.
    let mut newer_core_response = minimal_response();
    newer_core_response
        .assignments
        .push(FirmwareBaselineAssignmentResult {
            device_type: 99,
            change: 98,
            baseline_id: Some(FirmwareBaselineId::new("GB200", "25.06")),
            previous_baseline_id: None,
        });

    let cases = [
        Case {
            scenario: "without overriding assignments or warnings",
            response: minimal_response(),
            expected_table_rows: vec![
                vec!["Device Type", "Change", "Baseline", "Previous Baseline"],
                vec!["Compute", "Set", "GB200_25.06", ""],
            ],
            expect_overrides_heading: false,
            expected_warnings: vec![],
            expected_csv_rows: vec![
                vec![
                    "Section",
                    "Scope",
                    "Device Type",
                    "Change",
                    "Baseline",
                    "Previous Baseline",
                    "Stored Baseline",
                    "Warnings",
                ],
                vec![
                    "Assignment",
                    "",
                    "Compute",
                    "Set",
                    "GB200_25.06",
                    "",
                    "GB200_25.06",
                    "",
                ],
            ],
            expected_json: json!({
                "baseline_id": "GB200_25.06",
                "assignments": [{
                    "device_type": "Compute",
                    "change": "Set",
                    "baseline_id": "GB200_25.06",
                    "previous_baseline_id": null
                }],
                "overriding_assignments": [],
                "warnings": []
            }),
        },
        Case {
            scenario: "with overriding assignments and warnings",
            response: full_response(),
            expected_table_rows: vec![
                vec!["Device Type", "Change", "Baseline", "Previous Baseline"],
                vec!["Compute", "Replaced", "GB200_25.06", "GB200_25.05"],
                vec!["Switch", "Unchanged", "GB200_25.06", ""],
                vec!["PowerShelf", "Kept", "GB200_25.04", ""],
                vec!["Scope", "Device Type", "Baseline"],
                vec![rack_scope_cell.as_str(), "Compute", "GB200_25.05"],
                vec![
                    "vendor-model LenovoAMI / ThinkSystem SR675 V3",
                    "Compute",
                    "SR675_25.05",
                ],
                vec![switch_scope_cell.as_str(), "Switch", "GB200_25.03"],
            ],
            expect_overrides_heading: true,
            expected_warnings: vec![
                "Warning: board PowerShelf has no version",
                "Warning: board BMC skipped unknown field",
            ],
            expected_csv_rows: vec![
                vec![
                    "Section",
                    "Scope",
                    "Device Type",
                    "Change",
                    "Baseline",
                    "Previous Baseline",
                    "Stored Baseline",
                    "Warnings",
                ],
                vec![
                    "Assignment",
                    "",
                    "Compute",
                    "Replaced",
                    "GB200_25.06",
                    "GB200_25.05",
                    "GB200_25.06",
                    "board PowerShelf has no version\nboard BMC skipped unknown field",
                ],
                vec![
                    "Assignment",
                    "",
                    "Switch",
                    "Unchanged",
                    "GB200_25.06",
                    "",
                    "GB200_25.06",
                    "board PowerShelf has no version\nboard BMC skipped unknown field",
                ],
                vec![
                    "Assignment",
                    "",
                    "PowerShelf",
                    "Kept",
                    "GB200_25.04",
                    "",
                    "GB200_25.06",
                    "board PowerShelf has no version\nboard BMC skipped unknown field",
                ],
                vec![
                    "Overriding Assignment",
                    rack_scope_cell.as_str(),
                    "Compute",
                    "",
                    "GB200_25.05",
                    "",
                    "GB200_25.06",
                    "board PowerShelf has no version\nboard BMC skipped unknown field",
                ],
                vec![
                    "Overriding Assignment",
                    "vendor-model LenovoAMI / ThinkSystem SR675 V3",
                    "Compute",
                    "",
                    "SR675_25.05",
                    "",
                    "GB200_25.06",
                    "board PowerShelf has no version\nboard BMC skipped unknown field",
                ],
                vec![
                    "Overriding Assignment",
                    switch_scope_cell.as_str(),
                    "Switch",
                    "",
                    "GB200_25.03",
                    "",
                    "GB200_25.06",
                    "board PowerShelf has no version\nboard BMC skipped unknown field",
                ],
            ],
            expected_json: json!({
                "baseline_id": "GB200_25.06",
                "assignments": [
                    {
                        "device_type": "Compute",
                        "change": "Replaced",
                        "baseline_id": "GB200_25.06",
                        "previous_baseline_id": "GB200_25.05"
                    },
                    {
                        "device_type": "Switch",
                        "change": "Unchanged",
                        "baseline_id": "GB200_25.06",
                        "previous_baseline_id": null
                    },
                    {
                        "device_type": "PowerShelf",
                        "change": "Kept",
                        "baseline_id": "GB200_25.04",
                        "previous_baseline_id": null
                    }
                ],
                "overriding_assignments": [
                    {
                        "scope": { "rack_id": RACK_ID },
                        "device_type": "Compute",
                        "baseline_id": "GB200_25.05"
                    },
                    {
                        "scope": {
                            "vendor_model": {
                                "vendor": "LenovoAMI",
                                "model": "ThinkSystem SR675 V3"
                            }
                        },
                        "device_type": "Compute",
                        "baseline_id": "SR675_25.05"
                    },
                    {
                        "scope": { "device_id": SWITCH_ID },
                        "device_type": "Switch",
                        "baseline_id": "GB200_25.03"
                    }
                ],
                "warnings": [
                    "board PowerShelf has no version",
                    "board BMC skipped unknown field"
                ]
            }),
        },
        Case {
            scenario: "with a device type and change this CLI does not know",
            response: newer_core_response,
            expected_table_rows: vec![
                vec!["Device Type", "Change", "Baseline", "Previous Baseline"],
                vec!["Compute", "Set", "GB200_25.06", ""],
                vec!["unknown (99)", "unknown (98)", "GB200_25.06", ""],
            ],
            expect_overrides_heading: false,
            expected_warnings: vec![],
            expected_csv_rows: vec![
                vec![
                    "Section",
                    "Scope",
                    "Device Type",
                    "Change",
                    "Baseline",
                    "Previous Baseline",
                    "Stored Baseline",
                    "Warnings",
                ],
                vec![
                    "Assignment",
                    "",
                    "Compute",
                    "Set",
                    "GB200_25.06",
                    "",
                    "GB200_25.06",
                    "",
                ],
                vec![
                    "Assignment",
                    "",
                    "unknown (99)",
                    "unknown (98)",
                    "GB200_25.06",
                    "",
                    "GB200_25.06",
                    "",
                ],
            ],
            expected_json: json!({
                "baseline_id": "GB200_25.06",
                "assignments": [
                    {
                        "device_type": "Compute",
                        "change": "Set",
                        "baseline_id": "GB200_25.06",
                        "previous_baseline_id": null
                    },
                    {
                        "device_type": "unknown (99)",
                        "change": "unknown (98)",
                        "baseline_id": "GB200_25.06",
                        "previous_baseline_id": null
                    }
                ],
                "overriding_assignments": [],
                "warnings": []
            }),
        },
    ];

    for case in cases {
        let encoded_response = case.response.encode_to_vec();

        // ASCII table (default format)
        let ascii_output = run_command(
            &[
                "firmware",
                "baseline",
                "set",
                "--manifest-file",
                &manifest_path,
                "--rack-profile-id",
                RACK_PROFILE_ID,
            ],
            None,
            vec![Exchange {
                method: SET_METHOD,
                request: expected_request.clone(),
                response: Ok(encoded_response.clone()),
            }],
        )
        .await;
        assert_success(&ascii_output);
        let ascii_text = String::from_utf8(ascii_output.stdout).expect("UTF-8 ASCII output");
        assert!(
            ascii_text.starts_with("Baseline: GB200_25.06\n"),
            "{}: {ascii_text}",
            case.scenario
        );
        assert_eq!(
            table_rows(&ascii_text),
            case.expected_table_rows,
            "{}: {ascii_text}",
            case.scenario
        );
        assert_eq!(
            ascii_text.contains("Overriding assignments:"),
            case.expect_overrides_heading,
            "{}: {ascii_text}",
            case.scenario
        );
        if case.expected_warnings.is_empty() {
            assert!(
                !ascii_text.contains("Warning:"),
                "{}: {ascii_text}",
                case.scenario
            );
        } else {
            for warning in &case.expected_warnings {
                assert!(
                    ascii_text.contains(warning),
                    "{}: missing {warning} in {ascii_text}",
                    case.scenario
                );
            }
        }

        // JSON
        let json_output = run_command(
            &[
                "--format",
                "json",
                "firmware",
                "baseline",
                "set",
                "--manifest-file",
                &manifest_path,
                "--rack-profile-id",
                RACK_PROFILE_ID,
            ],
            None,
            vec![Exchange {
                method: SET_METHOD,
                request: expected_request.clone(),
                response: Ok(encoded_response.clone()),
            }],
        )
        .await;
        assert_success(&json_output);
        assert_eq!(
            serde_json::from_slice::<Value>(&json_output.stdout).expect("valid JSON"),
            case.expected_json,
            "{}",
            case.scenario
        );

        // YAML
        let yaml_output = run_command(
            &[
                "--format",
                "yaml",
                "firmware",
                "baseline",
                "set",
                "--manifest-file",
                &manifest_path,
                "--rack-profile-id",
                RACK_PROFILE_ID,
            ],
            None,
            vec![Exchange {
                method: SET_METHOD,
                request: expected_request.clone(),
                response: Ok(encoded_response.clone()),
            }],
        )
        .await;
        assert_success(&yaml_output);
        assert_eq!(
            serde_yaml::from_slice::<Value>(&yaml_output.stdout).expect("valid YAML"),
            case.expected_json,
            "{}",
            case.scenario
        );

        // CSV
        let csv_output = run_command(
            &[
                "--format",
                "csv",
                "firmware",
                "baseline",
                "set",
                "--manifest-file",
                &manifest_path,
                "--rack-profile-id",
                RACK_PROFILE_ID,
            ],
            None,
            vec![Exchange {
                method: SET_METHOD,
                request: expected_request.clone(),
                response: Ok(encoded_response),
            }],
        )
        .await;
        assert_success(&csv_output);
        assert_eq!(
            csv_rows(&csv_output.stdout),
            case.expected_csv_rows,
            "{}",
            case.scenario
        );
    }
}

#[tokio::test]
async fn set_rejects_invalid_scope_invocations_with_clap_exit_2() {
    struct Case {
        scenario: &'static str,
        args: &'static [&'static str],
        diagnostic: &'static str,
    }

    for case in [
        Case {
            scenario: "missing scope",
            args: &["--manifest-file", "./sot.json"],
            diagnostic: "--rack-profile-id",
        },
        Case {
            scenario: "two scopes (rack profile and rack)",
            args: &[
                "--manifest-file",
                "./sot.json",
                "--rack-profile-id",
                RACK_PROFILE_ID,
                "--rack-id",
                RACK_ID,
            ],
            diagnostic: "--rack-id",
        },
        Case {
            scenario: "vendor without model",
            args: &["--manifest-file", "./sot.json", "--vendor", "Dell"],
            diagnostic: "--model",
        },
        Case {
            scenario: "model without vendor",
            args: &["--manifest-file", "./sot.json", "--model", "PowerEdge R760"],
            diagnostic: "--vendor",
        },
        Case {
            scenario: "model with another scope",
            args: &[
                "--manifest-file",
                "./sot.json",
                "--rack-id",
                RACK_ID,
                "--model",
                "PowerEdge R760",
            ],
            diagnostic: "--model",
        },
    ] {
        let mut args = vec!["firmware", "baseline", "set"];
        args.extend_from_slice(case.args);

        let output = run_command(&args, None, Vec::new()).await;
        assert_eq!(output.status.code(), Some(2), "{}", case.scenario);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // The usage line lists every flag, so only the text before it counts.
        let (diagnostic, _) = stderr
            .split_once("Usage:")
            .unwrap_or_else(|| panic!("{}: no usage in {stderr}", case.scenario));
        assert!(
            diagnostic.starts_with("error:"),
            "{}: {stderr}",
            case.scenario
        );
        assert!(
            diagnostic.contains(case.diagnostic),
            "{}: {stderr}",
            case.scenario
        );
    }
}

#[tokio::test]
async fn set_reports_readable_context_for_unreadable_manifest_and_server_errors() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let existing_manifest = write_manifest(&dir, "existing.json", "{}");
    let missing_manifest = dir
        .path()
        .join("missing.json")
        .to_string_lossy()
        .into_owned();
    let expected_request = SetFirmwareBaselineRequest {
        manifest: "{}".into(),
        scope: Some(FirmwareBaselineScope {
            scope: Some(Scope::RackProfileId(RackProfileId::new(RACK_PROFILE_ID))),
        }),
    }
    .encode_to_vec();

    struct Case {
        scenario: &'static str,
        manifest_path: String,
        exchanges: Vec<Exchange>,
        expected_substrings: Vec<String>,
    }

    for case in [
        Case {
            scenario: "unreadable manifest file",
            manifest_path: missing_manifest.clone(),
            exchanges: Vec::new(),
            expected_substrings: vec![
                "while attempting to read firmware baseline manifest from".into(),
                missing_manifest,
            ],
        },
        Case {
            scenario: "server error status",
            manifest_path: existing_manifest.clone(),
            exchanges: vec![Exchange {
                method: SET_METHOD,
                request: expected_request.clone(),
                response: Err(Status::invalid_argument("manifest has no milestones")),
            }],
            expected_substrings: vec![
                "while attempting to set firmware baseline from".into(),
                existing_manifest.clone(),
                format!("for rack-profile {RACK_PROFILE_ID}"),
                "manifest has no milestones".into(),
            ],
        },
        Case {
            scenario: "response without a baseline ID",
            manifest_path: existing_manifest,
            exchanges: vec![Exchange {
                method: SET_METHOD,
                request: expected_request,
                response: Ok(SetFirmwareBaselineResponse {
                    baseline_id: None,
                    ..minimal_response()
                }
                .encode_to_vec()),
            }],
            expected_substrings: vec![
                "while attempting to display the firmware baseline result from".into(),
                "core accepted the change".into(),
                "core returned no firmware baseline ID".into(),
            ],
        },
    ] {
        let output = run_command(
            &[
                "firmware",
                "baseline",
                "set",
                "--manifest-file",
                &case.manifest_path,
                "--rack-profile-id",
                RACK_PROFILE_ID,
            ],
            None,
            case.exchanges,
        )
        .await;
        assert_eq!(output.status.code(), Some(1), "{}", case.scenario);
        let stderr = String::from_utf8_lossy(&output.stderr);
        for expected in &case.expected_substrings {
            assert!(
                stderr.contains(expected),
                "{}: missing {expected:?} in {stderr}",
                case.scenario
            );
        }
    }
}
