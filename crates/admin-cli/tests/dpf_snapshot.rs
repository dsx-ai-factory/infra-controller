// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#[path = "support/nic_firmware.rs"]
mod support;

use prost::Message as _;
use rpc::forge::{DpfHostSnapshotResponse, GetDpfHostSnapshotRequest};
use serde_json::json;
use support::{Exchange, assert_success, run_command};

const HOST: &str = "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30";

#[tokio::test]
async fn snapshot_command_renders_tables_for_new_and_older_servers_and_retains_json() {
    let payload = json!({"namespace": "incident-test", "dpu_node": {}, "dpus": [], "overview": [{
        "dpu": {"metadata": {"name": "selected-dpu"}, "status": {"phase": "Ready", "conditions": [],
            "dpuReconfig": {"inProgress": false, "round": 2, "completedRound": 2},
            "agentStatus": {"rebootSequenceCount": 0, "conditions": [{"type": "RebootHandled", "status": "True", "reason": "Ignored",
                "message": "pending NVCONFIG did not take effect; another reset was ignored"}]}}},
        "services": ["agent-service"], "bfb": null
    }]});
    let legacy = json!({"dpu_node": {"name": "node-old", "dpu_device_refs": ["device-old"]},
        "dpu_devices": [{"name": "device-old", "bmc_ip": "192.0.2.10", "labels": {"carbide.nvidia.com/dpu-machine-id": "legacy-machine-id"}}],
        "dpus": [{"name": "legacy-dpu", "status_phase": "Error", "spec_dpu_device_name": "device-old", "spec_dpu_node_name": "node-old",
        "status_agent_status": {"rebootSequenceCount": 0, "conditions": [{"type": "RebootHandled", "status": "True", "reason": "Ignored", "message": "another reset was ignored"}]}}]});
    for (format, body) in [
        ("ascii-table", &payload),
        ("json", &payload),
        ("ascii-table", &legacy),
        ("json", &legacy),
    ] {
        let json_payload = serde_json::to_string_pretty(body).unwrap();
        let output = run_command(
            &["--format", format, "dpf", "snapshot", HOST],
            None,
            vec![Exchange {
                method: rpc::service_path!("GetDPFHostSnapshot"),
                request: GetDpfHostSnapshotRequest {
                    host_machine_id: Some(HOST.parse().unwrap()),
                }
                .encode_to_vec(),
                response: Ok(DpfHostSnapshotResponse {
                    json_payload: json_payload.clone(),
                }
                .encode_to_vec()),
            }],
        )
        .await;
        assert_success(&output);
        let rendered = String::from_utf8(output.stdout).unwrap();
        assert!(
            !rendered.contains('\u{1b}'),
            "captured output must not contain terminal escapes"
        );
        if format == "json" {
            assert_eq!(rendered, format!("{json_payload}\n"));
        } else if body == &legacy {
            assert!(rendered.contains("legacy snapshot"));
            assert!(rendered.contains("legacy-dpu"));
            assert!(rendered.contains("legacy-machine-id"));
            assert!(rendered.contains("192.0.2.10"));
            assert!(rendered.contains("Phase: Error"));
            assert!(rendered.contains("BFB: not reported by this server"));
            assert!(!rendered.trim_start().starts_with('{'));
            assert!(rendered.contains("another reset was ignored"));
        } else {
            for expected in [
                "DPU CR name",
                "DPU reconfiguration (status.dpuReconfig)",
                "completedRound",
                "selected-dpu",
                "Outdated status: not reported",
                "Lifecycle conditions: none",
                "rebootSequenceCount",
                "Agent conditions",
                "True",
                "pending NVCONFIG did not take effect; another reset was ignored",
                "BFB: Not found",
                "DPUServices (1)",
            ] {
                assert!(
                    rendered.contains(expected),
                    "missing {expected}: {rendered}"
                );
            }
        }
        if format == "ascii-table" {
            let phase = if body == &legacy { "Error" } else { "Ready" };
            assert!(
                rendered
                    .lines()
                    .skip_while(|line| !line.starts_with('|'))
                    .take_while(|line| line.starts_with('|') || line.starts_with('+'))
                    .filter_map(|line| line.strip_prefix('|')?.strip_suffix('|'))
                    .any(|line| line.split('|').map(str::trim).collect::<Vec<_>>()
                        == ["Phase", phase])
            );
        }
    }
}
