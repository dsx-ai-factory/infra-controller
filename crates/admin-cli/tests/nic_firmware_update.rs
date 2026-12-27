// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#[path = "support/nic_firmware.rs"]
mod support;

use chrono::{DateTime, Utc};
use prost::Message as _;
use rpc::forge::{
    ControllerStateOutcome, ControllerStateReason, GetNicFirmwareUpdateStatusRequest,
    NicFirmwareUpdateState, NicFirmwareUpdateStatus, RequestNicFirmwareUpdateRequest,
    UpdateInitiator,
};
use support::{CommandOptions, Exchange, assert_success, run_command, run_command_with_options};
use tonic::Status;

const HOST: &str = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg";

fn request_exchange(response: Result<Vec<u8>, Status>) -> Exchange {
    Exchange {
        method: rpc::service_path!("RequestNicFirmwareUpdate"),
        request: RequestNicFirmwareUpdateRequest {
            machine_id: Some(HOST.parse().unwrap()),
        }
        .encode_to_vec(),
        response,
    }
}

fn status_exchange(response: &NicFirmwareUpdateStatus) -> Exchange {
    Exchange {
        method: rpc::service_path!("GetNicFirmwareUpdateStatus"),
        request: GetNicFirmwareUpdateStatusRequest {
            machine_id: Some(HOST.parse().unwrap()),
        }
        .encode_to_vec(),
        response: Ok(response.encode_to_vec()),
    }
}

/// The request RPC can return an existing automatic request with its original attribution.
#[tokio::test]
async fn request_prints_the_saved_request_without_polling() {
    let machine_id = Some(HOST.parse().unwrap());
    let requested_at: DateTime<Utc> = "2026-12-15T12:34:56Z".parse().unwrap();
    let output = run_command(
        &[
            "--format", "json", "firmware", "nic", "update", "request", HOST,
        ],
        None,
        vec![request_exchange(Ok(NicFirmwareUpdateStatus {
            machine_id,
            state: NicFirmwareUpdateState::Pending.into(),
            initiator: Some(UpdateInitiator::Automatic.into()),
            requested_at: Some(requested_at.into()),
            host_state: "Ready".into(),
            state_reason: Some(ControllerStateReason {
                outcome: ControllerStateOutcome::Wait.into(),
                outcome_msg: Some("waiting for inventory".into()),
                source_ref: None,
            }),
            diagnostic: Some("waiting for capacity".into()),
            ..Default::default()
        }
        .encode_to_vec()))],
    )
    .await;
    assert_success(&output);
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        status,
        serde_json::json!({
            "machine_id": HOST,
            "state": "Pending",
            "initiator": "Automatic",
            "requested_at": "2026-12-15T12:34:56Z",
            "started_at": null,
            "host_state": "Ready",
            "state_reason": { "outcome": "WAIT", "message": "waiting for inventory" },
            "diagnostic": "waiting for capacity",
            "operation_id": null,
            "phase": null,
        })
    );
}

/// Exercise the displayed table for an empty request and a retained operation with a blocker.
#[tokio::test]
async fn status_renders_request_and_operation_fields() {
    let machine_id = Some(HOST.parse().unwrap());
    let requested_at: DateTime<Utc> = "2026-12-15T12:34:56Z".parse().unwrap();
    let started_at: DateTime<Utc> = "2026-12-15T13:00:00Z".parse().unwrap();
    let operation_id = "12345678-1234-5678-90ab-cdef01234567";
    let no_request = NicFirmwareUpdateStatus {
        machine_id,
        state: NicFirmwareUpdateState::NoRequest.into(),
        host_state: "Ready".into(),
        ..Default::default()
    };
    let started = NicFirmwareUpdateStatus {
        machine_id,
        state: NicFirmwareUpdateState::Started.into(),
        initiator: Some(UpdateInitiator::AdminCli.into()),
        requested_at: Some(requested_at.into()),
        started_at: Some(started_at.into()),
        host_state: "NicFirmwareUpdating/Failed".into(),
        state_reason: Some(ControllerStateReason {
            outcome: ControllerStateOutcome::Wait.into(),
            outcome_msg: Some("waiting\rfor intervention".into()),
            source_ref: None,
        }),
        diagnostic: Some("firmware verification failed\u{1b}".into()),
        operation_id: Some(operation_id.into()),
        phase: Some("Failed".into()),
    };
    for (case, status, expected_values, show_absence_hint) in [
        // Absence has its own operator guidance, even when every optional cell is blank.
        (
            "no saved request",
            no_request,
            ["NoRequest", "", "", "", "Ready", "", "", "", ""],
            true,
        ),
        // Control characters in saved failure text must remain visible in the terminal.
        (
            "started request with a failure",
            started,
            [
                "Started",
                "AdminCli",
                "2026-12-15T12:34:56+00:00",
                "2026-12-15T13:00:00+00:00",
                "NicFirmwareUpdating/Failed",
                r"WAIT: waiting\rfor intervention",
                operation_id,
                "Failed",
                r"firmware verification failed\u{1b}",
            ],
            false,
        ),
    ] {
        let output = run_command(
            &["firmware", "nic", "update", "status", HOST],
            None,
            vec![status_exchange(&status)],
        )
        .await;
        assert_success(&output);
        let text = std::str::from_utf8(&output.stdout).unwrap();
        let rows: Vec<Vec<&str>> = text
            .lines()
            .filter_map(|line| line.strip_prefix('|')?.strip_suffix('|'))
            .map(|line| line.split('|').map(str::trim).collect())
            .collect();
        let labels = [
            "Field",
            "Machine ID",
            "Request",
            "Initiator",
            "Requested at",
            "Started at",
            "Host state",
            "State reason",
            "Operation ID",
            "Phase",
            "Diagnostic",
        ];
        let values = ["Value", HOST].into_iter().chain(expected_values);
        assert_eq!(
            rows,
            labels
                .into_iter()
                .zip(values)
                .map(|(label, value)| [label, value])
                .collect::<Vec<_>>(),
            "{case}"
        );
        assert_eq!(
            text.contains("No idle request is saved."),
            show_absence_hint,
            "{case}"
        );
        if show_absence_hint {
            assert!(
                text.contains("Installed firmware can still differ from the configured selection")
            );
            assert!(text.contains(&format!("nico-admin-cli firmware nic desired {HOST}")));
            assert!(text.contains(&format!("nico-admin-cli machine states {HOST}")));
        }
    }
}

/// Machine-readable output must stay parseable when a human would see the absence notice.
#[tokio::test]
async fn status_without_a_request_is_machine_readable() {
    let machine_id = Some(HOST.parse().unwrap());
    // Host state and its original diagnostic remain available to scripts without a request.
    let message = "waiting\tfor inventory";
    let response = NicFirmwareUpdateStatus {
        machine_id,
        state: NicFirmwareUpdateState::NoRequest.into(),
        host_state: "Ready".into(),
        state_reason: Some(ControllerStateReason {
            outcome: ControllerStateOutcome::Wait.into(),
            outcome_msg: Some(message.into()),
            source_ref: None,
        }),
        ..Default::default()
    };
    for format in ["csv", "json", "yaml"] {
        let output = run_command(
            &[
                "--format", format, "firmware", "nic", "update", "status", HOST,
            ],
            None,
            vec![status_exchange(&response)],
        )
        .await;
        assert_success(&output);
        match format {
            "csv" => {
                let mut csv = csv::Reader::from_reader(output.stdout.as_slice());
                assert!(csv.headers().unwrap().iter().eq(["Field", "Value"]));
                let fields: Vec<[String; 2]> = csv.deserialize().collect::<Result<_, _>>().unwrap();
                assert_eq!(
                    fields,
                    [
                        ["Machine ID", HOST],
                        ["Request", "NoRequest"],
                        ["Initiator", ""],
                        ["Requested at", ""],
                        ["Started at", ""],
                        ["Host state", "Ready"],
                        ["State reason", "WAIT: waiting\tfor inventory"],
                        ["Operation ID", ""],
                        ["Phase", ""],
                        ["Diagnostic", ""],
                    ]
                );
            }
            _ => {
                let status: serde_json::Value = if format == "json" {
                    serde_json::from_slice(&output.stdout).unwrap()
                } else {
                    serde_yaml::from_slice(&output.stdout).unwrap()
                };
                assert_eq!(status["state"], "NoRequest");
                assert_eq!(status.get("initiator"), Some(&serde_json::Value::Null));
                assert_eq!(status["state_reason"]["message"], message);
            }
        }
    }
}

/// CSV preserves each string from Core even when quotes and line endings need escaping.
#[tokio::test]
async fn csv_status_round_trips_multiline_field_values() {
    let response = NicFirmwareUpdateStatus {
        machine_id: Some(HOST.parse().unwrap()),
        state: NicFirmwareUpdateState::Started.into(),
        host_state: "Ready\r\n".into(),
        state_reason: Some(ControllerStateReason {
            outcome: ControllerStateOutcome::Wait.into(),
            outcome_msg: Some("waiting,\r\nagain\n".into()),
            source_ref: None,
        }),
        operation_id: Some("operation\n".into()),
        phase: Some("phase\r".into()),
        diagnostic: Some("device said \"retry\"\r\n\n".into()),
        ..Default::default()
    };
    let output = run_command(
        &[
            "--format", "csv", "firmware", "nic", "update", "status", HOST,
        ],
        None,
        vec![status_exchange(&response)],
    )
    .await;
    assert_success(&output);
    let fields: std::collections::BTreeMap<String, String> =
        csv::Reader::from_reader(output.stdout.as_slice())
            .deserialize::<(String, String)>()
            .collect::<Result<_, _>>()
            .unwrap();
    assert_eq!(fields["Host state"], response.host_state);
    assert_eq!(fields["State reason"], "WAIT: waiting,\r\nagain\n");
    assert_eq!(fields["Operation ID"], "operation\n");
    assert_eq!(fields["Phase"], "phase\r");
    assert_eq!(fields["Diagnostic"], "device said \"retry\"\r\n\n");
}

/// A complete acknowledgement still needs terminal gRPC status before the deadline.
#[tokio::test]
async fn stalled_update_responses_honor_the_configured_timeout() {
    let requested_at: DateTime<Utc> = "2026-12-15T12:34:56Z".parse().unwrap();
    let pending = NicFirmwareUpdateStatus {
        machine_id: Some(HOST.parse().unwrap()),
        state: NicFirmwareUpdateState::Pending.into(),
        initiator: Some(UpdateInitiator::AdminCli.into()),
        requested_at: Some(requested_at.into()),
        host_state: "Ready".into(),
        ..Default::default()
    };
    for (command, exchange) in [
        // A timed-out mutation may have committed. The exact RPC history catches a second write.
        ("request", request_exchange(Ok(pending.encode_to_vec()))),
        // The read used for recovery has its own response deadline.
        ("status", status_exchange(&pending)),
    ] {
        let method = exchange.method;
        let output = run_command_with_options(
            &["firmware", "nic", "update", command, HOST],
            None,
            vec![exchange],
            CommandOptions {
                request_timeout_secs: Some(1),
                pending_trailers_method: Some(method),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(output.status.code(), Some(1), "{command}");
        assert!(output.stdout.is_empty(), "{command}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains("NIC update RPC timed out after 1s"),
            "{command}: {error}"
        );
        if command == "request" {
            assert!(
                error.contains(&format!(
                    "firmware nic update status {HOST} on the same endpoint before retrying"
                )),
                "{error}"
            );
        }
    }
}

/// A bad acknowledgement directs the operator to status. A bad status response identifies the failed read.
#[tokio::test]
async fn invalid_update_responses_preserve_command_context_without_another_call() {
    let wrong_host = "fm100hseddco33hvlofuqvg543p6p9aj60g76q5cq491g9m9tgtf2dk0530";
    for (command, exchange, expected_error) in [
        // Preserve the remote failure when the outcome is unknown.
        (
            "request",
            request_exchange(Err(Status::unavailable("response lost after queueing"))),
            "response lost after queueing",
        ),
        // A successful transport can still return an unusable acknowledgment.
        (
            "request",
            request_exchange(Ok(NicFirmwareUpdateStatus {
                machine_id: Some(wrong_host.parse().unwrap()),
                state: NicFirmwareUpdateState::Pending.into(),
                ..Default::default()
            }
            .encode_to_vec())),
            "unexpected host",
        ),
        // A status poll may show NoRequest, but that cannot acknowledge a queued write.
        (
            "request",
            request_exchange(Ok(NicFirmwareUpdateStatus {
                machine_id: Some(HOST.parse().unwrap()),
                state: NicFirmwareUpdateState::NoRequest.into(),
                ..Default::default()
            }
            .encode_to_vec())),
            "expected a pending request",
        ),
        // A newer Core can acknowledge with a source this CLI cannot interpret.
        (
            "request",
            request_exchange(Ok(NicFirmwareUpdateStatus {
                machine_id: Some(HOST.parse().unwrap()),
                state: NicFirmwareUpdateState::Pending.into(),
                initiator: Some(99),
                ..Default::default()
            }
            .encode_to_vec())),
            "unknown NIC update initiator",
        ),
        // An incompatible status response reports the read failure after exactly one status RPC.
        (
            "status",
            status_exchange(&NicFirmwareUpdateStatus {
                machine_id: Some(HOST.parse().unwrap()),
                state: 99,
                ..Default::default()
            }),
            "unknown NIC update request state (check CLI and server versions)",
        ),
    ] {
        let output = run_command(
            &["firmware", "nic", "update", command, HOST],
            None,
            vec![exchange],
        )
        .await;
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(expected_error), "{error}");
        let context = if command == "request" {
            format!("firmware nic update status {HOST} on the same endpoint")
        } else {
            format!("while attempting to display NIC firmware update status for {HOST}")
        };
        assert!(error.contains(&context), "{error}");
    }
}
