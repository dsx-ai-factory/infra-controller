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

use std::cell::RefCell;

use clap::Parser;
use clap::error::ErrorKind;
use serde_json::json;

use super::*;
use crate::async_write::CapturedOutput;
use crate::cfg::cli_options::{CliCommand, CliOptions};
use crate::uefi_settings::Cmd as UefiSettingsCmd;

const VERSION: &str = "V7-T1789080000000000";
const HARDWARE_CLASS: &str = "lenovo_thinksystem-sr675-v3";

#[derive(Debug, PartialEq)]
enum Request {
    List,
    Get(GetUefiSettingsBaselineRequest),
    Fixed(GetUefiSettingsFixedSettingsRequest),
    Create {
        hardware_class: String,
        settings: BTreeMap<String, Value>,
    },
    Update {
        hardware_class: String,
        settings: BTreeMap<String, Value>,
        if_version_match: Option<String>,
    },
    Delete(DeleteUefiSettingsBaselineRequest),
}

#[derive(Default)]
struct FakeClient {
    baselines: Vec<UefiSettingsBaseline>,
    fixed: UefiSettingsFixedSettings,
    requests: RefCell<Vec<Request>>,
}

impl FakeClient {
    fn reported(&self) -> UefiSettingsBaseline {
        self.baselines.first().cloned().unwrap_or_default()
    }
}

impl BaselineClient for FakeClient {
    async fn list(&self) -> Result<Vec<UefiSettingsBaseline>, Status> {
        self.requests.borrow_mut().push(Request::List);
        Ok(self.baselines.clone())
    }

    async fn get(
        &self,
        request: GetUefiSettingsBaselineRequest,
    ) -> Result<UefiSettingsBaseline, Status> {
        self.requests.borrow_mut().push(Request::Get(request));
        Ok(self.reported())
    }

    async fn fixed(
        &self,
        request: GetUefiSettingsFixedSettingsRequest,
    ) -> Result<UefiSettingsFixedSettings, Status> {
        self.requests.borrow_mut().push(Request::Fixed(request));
        Ok(self.fixed.clone())
    }

    async fn create(
        &self,
        request: CreateUefiSettingsBaselineRequest,
    ) -> Result<UefiSettingsBaseline, Status> {
        self.requests.borrow_mut().push(Request::Create {
            hardware_class: request.hardware_class,
            settings: request
                .settings
                .into_iter()
                .map(|(name, value)| {
                    let value = json_value(&name, value).expect("a sendable value");
                    (name, value)
                })
                .collect(),
        });
        Ok(self.reported())
    }

    async fn update(
        &self,
        request: UpdateUefiSettingsBaselineRequest,
    ) -> Result<UefiSettingsBaseline, Status> {
        self.requests.borrow_mut().push(Request::Update {
            hardware_class: request.hardware_class,
            settings: request
                .settings
                .into_iter()
                .map(|(name, value)| {
                    let value = json_value(&name, value).expect("a sendable value");
                    (name, value)
                })
                .collect(),
            if_version_match: request.if_version_match,
        });
        Ok(self.reported())
    }

    async fn delete(&self, request: DeleteUefiSettingsBaselineRequest) -> Result<(), Status> {
        self.requests.borrow_mut().push(Request::Delete(request));
        Ok(())
    }
}

fn try_parse(args: &[&str]) -> Result<Cmd, clap::Error> {
    let argv: Vec<_> = ["nico-admin-cli", "uefi-settings", "baseline"]
        .into_iter()
        .chain(args.iter().copied())
        .collect();
    let options = CliOptions::try_parse_from(argv)?;
    let Some(CliCommand::UefiSettings(UefiSettingsCmd::Baseline(command))) = options.commands
    else {
        panic!("expected the public uefi-settings baseline command path");
    };
    Ok(command)
}

async fn execute(
    args: &[&str],
    client: &FakeClient,
    format: OutputFormat,
) -> (CarbideCliResult<()>, Vec<u8>) {
    let mut captured = CapturedOutput::new();
    let output = captured.writer();
    let result = match try_parse(args).expect("the baseline command parses") {
        Cmd::List(args) => args.execute(client, format, output).await,
        Cmd::Get(args) => args.execute(client, format, output).await,
        Cmd::Fixed(args) => args.execute(client, format, output).await,
        Cmd::Create(args) => args.execute(client, format, output).await,
        Cmd::Update(args) => args.execute(client, format, output).await,
        Cmd::Delete(args) => args.execute(client).await,
    };
    (result, captured.into_bytes().await)
}

fn rows(output: &[u8]) -> Vec<Vec<String>> {
    String::from_utf8(output.to_vec())
        .expect("the table is text")
        .lines()
        .filter(|line| line.starts_with('|'))
        .map(|line| {
            line.trim_matches('|')
                .split('|')
                .map(|cell| cell.trim().to_string())
                .collect()
        })
        .collect()
}

fn settings(object: Value) -> BTreeMap<String, Value> {
    serde_json::from_value(object).expect("an object")
}

fn baseline(hardware_class: &str, object: Value, updated_by: &str) -> UefiSettingsBaseline {
    UefiSettingsBaseline {
        hardware_class: hardware_class.to_string(),
        version: VERSION.to_string(),
        settings: settings(object)
            .iter()
            .map(|(name, value)| (name.clone(), proto_value(value)))
            .collect(),
        updated_at: Some(Default::default()),
        updated_by: updated_by.to_string(),
    }
}

fn settings_file(contents: &str) -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), contents).unwrap();
    file
}

#[tokio::test]
async fn set_reads_booleans_and_integers_and_sends_anything_else_as_a_string() {
    let client = FakeClient::default();
    let (result, _) = execute(
        &[
            "create",
            HARDWARE_CLASS,
            "--set",
            "Processors_SMT=false",
            "--set",
            "Turbo=true",
            "--set",
            "CStateLimit=2",
            "--set",
            "Offset=-3",
            "--set",
            "Memory_NUMANodesPerSocket=NPS4",
            "--set",
            "Ratio=1.5",
            "--set",
            "Mode=True",
            "--set",
            "Label=a=b",
            "--set",
            "Empty=",
        ],
        &client,
        OutputFormat::AsciiTable,
    )
    .await;
    result.unwrap();

    assert_eq!(
        *client.requests.borrow(),
        [Request::Create {
            hardware_class: HARDWARE_CLASS.to_string(),
            settings: settings(json!({
                "Processors_SMT": false,
                "Turbo": true,
                "CStateLimit": 2,
                "Offset": -3,
                "Memory_NUMANodesPerSocket": "NPS4",
                "Ratio": "1.5",
                "Mode": "True",
                "Label": "a=b",
                "Empty": "",
            })),
        }]
    );
}

#[tokio::test]
async fn a_file_sends_each_value_with_its_json_type() {
    let file = settings_file(r#"{"Processors_SMT": "false", "CStateLimit": 2, "Turbo": true}"#);
    let client = FakeClient::default();
    let (result, _) = execute(
        &[
            "update",
            HARDWARE_CLASS,
            "--file",
            file.path().to_str().unwrap(),
        ],
        &client,
        OutputFormat::AsciiTable,
    )
    .await;
    result.unwrap();

    assert_eq!(
        *client.requests.borrow(),
        [Request::Update {
            hardware_class: HARDWARE_CLASS.to_string(),
            settings: settings(json!({
                "Processors_SMT": "false",
                "CStateLimit": 2,
                "Turbo": true,
            })),
            if_version_match: None,
        }]
    );
}

#[test]
fn settings_come_from_exactly_one_of_set_and_file() {
    for command in ["create", "update"] {
        for (args, kind) in [
            (vec![], ErrorKind::MissingRequiredArgument),
            (
                vec!["--set", "Turbo=true", "--file", "baseline.json"],
                ErrorKind::ArgumentConflict,
            ),
            (vec!["--set", "Turbo"], ErrorKind::ValueValidation),
        ] {
            let argv: Vec<&str> = [command, HARDWARE_CLASS]
                .into_iter()
                .chain(args.iter().copied())
                .collect();
            let error = try_parse(&argv).expect_err("refused while parsing");
            assert_eq!(error.kind(), kind, "{argv:?}");
        }
        try_parse(&[command, HARDWARE_CLASS, "--set", "Turbo=true"]).unwrap();
        try_parse(&[command, HARDWARE_CLASS, "--file", "baseline.json"]).unwrap();
    }
}

#[tokio::test]
async fn settings_the_server_would_refuse_never_reach_it() {
    let fraction = settings_file(r#"{"Ratio": 1.5}"#);
    let list = settings_file(r#"{"Order": ["a", "b"]}"#);
    let null = settings_file(r#"{"Unset": null}"#);
    let array = settings_file(r#"[{"Turbo": true}]"#);
    let empty = settings_file("{}");
    let paths: Vec<&str> = [&fraction, &list, &null, &array, &empty]
        .into_iter()
        .map(|file| file.path().to_str().unwrap())
        .collect();

    let mut refused = vec![
        vec!["create", HARDWARE_CLASS, "--set", "A=1", "--set", "A=2"],
        vec!["create", HARDWARE_CLASS, "--set", "Has Space=1"],
        vec!["create", HARDWARE_CLASS, "--set", "=1"],
        vec!["create", "any", "--set", "Turbo=true"],
        vec!["create", "Not A Class", "--set", "Turbo=true"],
        vec![
            "create",
            HARDWARE_CLASS,
            "--file",
            "/nonexistent/baseline.json",
        ],
    ];
    for path in paths {
        refused.push(vec!["update", HARDWARE_CLASS, "--file", path]);
    }

    for args in refused {
        let client = FakeClient::default();
        let (result, _) = execute(&args, &client, OutputFormat::AsciiTable).await;
        assert!(result.is_err(), "{args:?}");
        assert!(client.requests.borrow().is_empty(), "{args:?}");
    }
}

#[tokio::test]
async fn update_and_delete_send_the_version_to_match() {
    for (args, request) in [
        (
            &[
                "update",
                HARDWARE_CLASS,
                "--set",
                "Turbo=true",
                "--if-version-match",
                VERSION,
            ][..],
            Request::Update {
                hardware_class: HARDWARE_CLASS.to_string(),
                settings: settings(json!({"Turbo": true})),
                if_version_match: Some(VERSION.to_string()),
            },
        ),
        (
            &["update", HARDWARE_CLASS, "--set", "Turbo=true"][..],
            Request::Update {
                hardware_class: HARDWARE_CLASS.to_string(),
                settings: settings(json!({"Turbo": true})),
                if_version_match: None,
            },
        ),
        (
            &["delete", HARDWARE_CLASS, "--if-version-match", VERSION][..],
            Request::Delete(DeleteUefiSettingsBaselineRequest {
                hardware_class: HARDWARE_CLASS.to_string(),
                if_version_match: Some(VERSION.to_string()),
            }),
        ),
        (
            &["delete", HARDWARE_CLASS][..],
            Request::Delete(DeleteUefiSettingsBaselineRequest {
                hardware_class: HARDWARE_CLASS.to_string(),
                if_version_match: None,
            }),
        ),
    ] {
        let client = FakeClient::default();
        let (result, _) = execute(args, &client, OutputFormat::AsciiTable).await;
        result.unwrap();
        assert_eq!(*client.requests.borrow(), [request], "{args:?}");
    }
}

#[tokio::test]
async fn the_baseline_table_shows_each_setting_with_the_version_to_match() {
    let client = FakeClient {
        baselines: vec![
            baseline(
                HARDWARE_CLASS,
                json!({"Memory_NUMANodesPerSocket": "NPS4", "Processors_SMT": false}),
                "operator@example.com",
            ),
            baseline("dell-inc_poweredge-r750", json!({"CStateLimit": 2}), ""),
        ],
        ..Default::default()
    };

    let (result, output) = execute(&["list"], &client, OutputFormat::AsciiTable).await;
    result.unwrap();
    assert_eq!(
        rows(&output),
        [
            vec!["HARDWARE CLASS", "SETTINGS", "VERSION", "UPDATED BY"],
            vec![
                HARDWARE_CLASS,
                r#"Memory_NUMANodesPerSocket="NPS4""#,
                VERSION,
                "operator@example.com"
            ],
            vec!["", "Processors_SMT=false", "", ""],
            vec!["dell-inc_poweredge-r750", "CStateLimit=2", VERSION, ""],
        ]
    );
    assert_eq!(*client.requests.borrow(), [Request::List]);

    let (result, output) = execute(&["get", HARDWARE_CLASS], &client, OutputFormat::Json).await;
    result.unwrap();
    let reported: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        reported,
        json!({
            "hardware_class": HARDWARE_CLASS,
            "settings": {"Memory_NUMANodesPerSocket": "NPS4", "Processors_SMT": false},
            "version": VERSION,
            "updated_at": "1970-01-01T00:00:00Z",
            "updated_by": "operator@example.com",
        })
    );

    let (result, _) = execute(&["list"], &client, OutputFormat::Csv).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn fixed_lists_each_setting_the_drivers_own_with_how_it_matches() {
    let pattern = |kind: UefiSettingPatternKind, value: &str| rpc::forge::UefiSettingPattern {
        kind: kind.into(),
        value: value.to_string(),
    };
    let client = FakeClient {
        fixed: UefiSettingsFixedSettings {
            hardware_class: HARDWARE_CLASS.to_string(),
            settings: vec![
                pattern(UefiSettingPatternKind::Exact, "BootModes_SystemBootMode"),
                pattern(UefiSettingPatternKind::Contains, "OptionRom"),
                pattern(UefiSettingPatternKind::Prefix, "PendingOperation"),
            ],
        },
        ..Default::default()
    };

    let (result, output) = execute(
        &["fixed", HARDWARE_CLASS],
        &client,
        OutputFormat::AsciiTable,
    )
    .await;
    result.unwrap();
    assert_eq!(
        rows(&output),
        [
            vec!["MATCH", "SETTING"],
            vec!["exact", "BootModes_SystemBootMode"],
            vec!["contains", "OptionRom"],
            vec!["prefix", "PendingOperation"],
        ]
    );
    assert_eq!(
        *client.requests.borrow(),
        [Request::Fixed(GetUefiSettingsFixedSettingsRequest {
            hardware_class: HARDWARE_CLASS.to_string(),
        })]
    );

    let (result, output) = execute(&["fixed", HARDWARE_CLASS], &client, OutputFormat::Json).await;
    result.unwrap();
    let reported: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        reported,
        json!({
            "hardware_class": HARDWARE_CLASS,
            "settings": [
                {"kind": "exact", "value": "BootModes_SystemBootMode"},
                {"kind": "contains", "value": "OptionRom"},
                {"kind": "prefix", "value": "PendingOperation"},
            ],
        })
    );
}
