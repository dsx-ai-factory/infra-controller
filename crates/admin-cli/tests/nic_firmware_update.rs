// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#[path = "support/nic_firmware.rs"]
mod support;

use prost::Message as _;
use rpc::forge::nic_firmware_card_selector::Identity;
use rpc::forge::{
    GetNicFirmwareUpdateStatusRequest, NicFirmwareCardSelector, NicFirmwareUpdateState,
    NicFirmwareUpdateStatus, NicFirmwareUpdateTarget, RequestNicFirmwareUpdateRequest,
};
use rpc::protos::mlx_device::FirmwareSpec;
use support::{Exchange, assert_success, run_command};
use tonic::Status;

const HOST: &str = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg";

/// Compare real rendered cells, retaining empty values without depending on borders.
fn rows(output: &[u8]) -> Vec<Vec<String>> {
    std::str::from_utf8(output)
        .expect("UTF-8 table")
        .lines()
        .filter_map(|line| line.trim().strip_prefix('|')?.strip_suffix('|'))
        .map(|line| line.split('|').map(|cell| cell.trim().to_owned()).collect())
        .collect()
}

/// The public command sends only the request RPC and displays its saved status.
#[tokio::test]
async fn request_sends_one_host_and_reports_pending_work() {
    let output = run_command(
        &[
            "--format", "json", "firmware", "nic", "update", "request", HOST,
        ],
        None,
        vec![Exchange {
            method: "/forge.Forge/RequestNicFirmwareUpdate",
            request: RequestNicFirmwareUpdateRequest {
                machine_id: Some(HOST.parse().unwrap()),
            }
            .encode_to_vec(),
            response: Ok(NicFirmwareUpdateStatus {
                machine_id: Some(HOST.parse().unwrap()),
                state: NicFirmwareUpdateState::Pending.into(),
                host_state: "Ready".into(),
                initiator: Some("AdminCli".into()),
                diagnostic: Some("waiting for fresh NIC inventory".into()),
                ..Default::default()
            }
            .encode_to_vec()),
        }],
    )
    .await;
    assert_success(&output);
    let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["machine_id"], HOST);
    assert_eq!(document["state"], "Pending");
    assert_eq!(document["initiator"], "AdminCli");
    assert_eq!(document["diagnostic"], "waiting for fresh NIC inventory");
    assert!(document["operation_id"].is_null());
    assert_eq!(document["targets"], serde_json::json!([]));
}

/// The public status command keeps the host row without a request and exposes
/// per-card targets and blockers when preparation is pending.
#[tokio::test]
async fn status_preserves_empty_cells_and_pending_target_details() {
    for (scenario, state, targets, diagnostic) in [
        // No request remains a useful host-status response, not an empty table.
        (
            "no request",
            NicFirmwareUpdateState::NoRequest,
            Vec::new(),
            None,
        ),
        // Pending selection must not be confused with a completed firmware receipt.
        (
            "pending target",
            NicFirmwareUpdateState::Pending,
            vec![NicFirmwareUpdateTarget {
                selector: Some(NicFirmwareCardSelector {
                    identity: Some(Identity::BaseGuid("card-a".into())),
                }),
                pci_name: "0000:01:00.0".into(),
                profile_id: "connectx-production".into(),
                profile_version: "V1-T1789080000000000".into(),
                firmware: Some(FirmwareSpec {
                    part_number: "MCX75310AAS-NEAT".into(),
                    psid: "MT_0000000838".into(),
                    version: "28.43.1014".into(),
                }),
                ..Default::default()
            }],
            Some("waiting for an update slot".to_owned()),
        ),
    ] {
        let output = run_command(
            &["firmware", "nic", "update", "status", HOST],
            None,
            vec![Exchange {
                method: "/forge.Forge/GetNicFirmwareUpdateStatus",
                request: GetNicFirmwareUpdateStatusRequest {
                    machine_id: Some(HOST.parse().unwrap()),
                }
                .encode_to_vec(),
                response: Ok(NicFirmwareUpdateStatus {
                    machine_id: Some(HOST.parse().unwrap()),
                    state: state.into(),
                    host_state: "Ready".into(),
                    targets,
                    diagnostic: diagnostic.clone(),
                    ..Default::default()
                }
                .encode_to_vec()),
            }],
        )
        .await;
        assert_success(&output);
        let rows = rows(&output.stdout);
        assert_eq!(
            rows[0],
            [
                "Machine ID",
                "Request",
                "Kind",
                "Selector",
                "PCI",
                "Profile",
                "Firmware",
                "Status",
                "Details"
            ],
            "{scenario}"
        );
        assert_eq!(
            rows[1],
            [
                HOST,
                &format!("{state:?}"),
                "Host",
                "",
                "",
                "",
                "",
                "Ready",
                diagnostic.as_deref().unwrap_or("")
            ],
            "{scenario}"
        );
        if state == NicFirmwareUpdateState::Pending {
            assert_eq!(rows.len(), 3, "{scenario}");
            assert_eq!(
                &rows[2][2..],
                [
                    "Target",
                    "base GUID card-a",
                    "0000:01:00.0",
                    "connectx-production",
                    "28.43.1014",
                    "",
                    ""
                ],
                "{scenario}"
            );
        } else {
            assert_eq!(rows.len(), 2, "{scenario}");
        }
    }
}

/// An unavailable write response cannot establish whether Core queued the host.
/// The strict RPC script rejects an implicit second mutation.
#[tokio::test]
async fn uncertain_request_response_preserves_the_error_and_does_not_retry() {
    let output = run_command(
        &["firmware", "nic", "update", "request", HOST],
        None,
        vec![Exchange {
            method: "/forge.Forge/RequestNicFirmwareUpdate",
            request: RequestNicFirmwareUpdateRequest {
                machine_id: Some(HOST.parse().unwrap()),
            }
            .encode_to_vec(),
            response: Err(Status::unavailable("response lost after queueing")),
        }],
    )
    .await;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8(output.stderr).unwrap();
    for expected in [
        HOST,
        "response lost after queueing",
        "read firmware nic update status before retrying",
    ] {
        assert!(diagnostic.contains(expected), "{diagnostic}");
    }
}

/// A host-wide phase must not make an untouched card appear active. The public
/// table displays only each card's receipt and keeps prior verification separate.
#[tokio::test]
async fn status_keeps_host_phase_separate_from_card_progress() {
    use rpc::forge::NicFirmwareVerifiedCard;
    use rpc::protos::mlx_device::{FirmwareOperation, FirmwareOperationState};
    let target = |name: &str, pci: &str| NicFirmwareUpdateTarget {
        selector: Some(NicFirmwareCardSelector {
            identity: Some(Identity::BaseGuid(name.into())),
        }),
        pci_name: pci.into(),
        profile_id: "connectx-production".into(),
        firmware: Some(FirmwareSpec {
            part_number: "MCX75310AAS-NEAT".into(),
            psid: "MT_0000000838".into(),
            version: "28.43.1014".into(),
        }),
        ..Default::default()
    };
    let mut active = target("active", "0000:01:00.0");
    active.receipt = Some(FirmwareOperation {
        operation_id: "saved-operation".into(),
        state: FirmwareOperationState::Running.into(),
        diagnostic: Some("burning firmware".into()),
        ..Default::default()
    });
    let untouched = target("untouched", "0000:02:00.0");
    let output = run_command(
        &["firmware", "nic", "update", "status", HOST],
        None,
        vec![Exchange {
            method: "/forge.Forge/GetNicFirmwareUpdateStatus",
            request: GetNicFirmwareUpdateStatusRequest {
                machine_id: Some(HOST.parse().unwrap()),
            }
            .encode_to_vec(),
            response: Ok(NicFirmwareUpdateStatus {
                machine_id: Some(HOST.parse().unwrap()),
                state: NicFirmwareUpdateState::Started.into(),
                host_state: "NicFirmwareUpdating".into(),
                phase: Some("UpdatingFirmware".into()),
                operation_id: Some("saved-operation".into()),
                targets: vec![active, untouched],
                verified_cards: vec![NicFirmwareVerifiedCard {
                    selector: Some(NicFirmwareCardSelector {
                        identity: Some(Identity::BaseGuid("approved".into())),
                    }),
                    profile_id: "connectx-production".into(),
                    firmware: Some(FirmwareSpec {
                        version: "28.42.1000".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .encode_to_vec()),
        }],
    )
    .await;
    assert_success(&output);
    let rows = rows(&output.stdout);
    assert_eq!(rows.len(), 5);
    assert_eq!(
        &rows[1][2..],
        ["Host", "", "", "", "", "UpdatingFirmware", ""]
    );
    assert_eq!(
        &rows[2][2..],
        [
            "Target",
            "base GUID active",
            "0000:01:00.0",
            "connectx-production",
            "28.43.1014",
            "Running",
            "burning firmware"
        ]
    );
    assert_eq!(
        &rows[3][2..],
        [
            "Target",
            "base GUID untouched",
            "0000:02:00.0",
            "connectx-production",
            "28.43.1014",
            "",
            ""
        ]
    );
    assert_eq!(
        &rows[4][2..],
        [
            "Verified",
            "base GUID approved",
            "",
            "connectx-production",
            "28.42.1000",
            "Verified",
            ""
        ]
    );
}
