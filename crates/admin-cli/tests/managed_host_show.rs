// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#[path = "support/nic_firmware.rs"]
mod support;

use prost::Message as _;
use rpc::common::MachineIdList;
use rpc::forge::{MachineSearchConfig, MachineType, MachinesByIdsRequest};
use rpc::{Machine, MachineList};
use support::{Exchange, assert_success, run_command};

#[tokio::test]
async fn bare_managed_host_show_wraps_the_full_state_in_the_table() {
    let id = "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30"
        .parse()
        .unwrap();
    let empty_id = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
        .parse()
        .unwrap();
    let exchanges = vec![
        Exchange {
            method: rpc::service_path!("FindMachineIds"),
            request: MachineSearchConfig {
                include_dpus: true,
                include_predicted_host: true,
                ..Default::default()
            }
            .encode_to_vec(),
            response: Ok(MachineIdList {
                machine_ids: vec![id, empty_id],
            }
            .encode_to_vec()),
        },
        Exchange {
            method: rpc::service_path!("FindMachinesByIds"),
            request: MachinesByIdsRequest {
                machine_ids: vec![id],
                ..Default::default()
            }
            .encode_to_vec(),
            response: Ok(MachineList {
                machines: vec![Machine {
                    id: Some(id),
                    machine_type: MachineType::Host as i32,
                    state: concat!(
                        "Failed/DpfProvisioning DPU fm100dsmg1320gge1rru75pop03ggkuhp844b9ipp8ka85gd1jbnr45b90g ",
                        "entered error phase during DPF provisioning: ",
                        r#"{"status":{"phase":"Error","conditions":[{"reason":"FailToInstall"}]}}"#,
                    )
                    .to_string(),
                    ..Default::default()
                }],
            }
            .encode_to_vec()),
        },
        Exchange {
            method: rpc::service_path!("FindMachinesByIds"),
            request: MachinesByIdsRequest {
                machine_ids: vec![empty_id],
                ..Default::default()
            }
            .encode_to_vec(),
            response: Ok(MachineList {
                machines: vec![Machine {
                    id: Some(empty_id),
                    machine_type: MachineType::Host as i32,
                    ..Default::default()
                }],
            }
            .encode_to_vec()),
        },
        Exchange {
            method: rpc::service_path!("FindConnectedDevicesByDpuMachineIds"),
            request: vec![],
            response: Ok(vec![]),
        },
        Exchange {
            method: rpc::service_path!("FindNetworkDevicesByDeviceIds"),
            request: vec![],
            response: Ok(vec![]),
        },
    ];
    let output = run_command(&["mh", "show"], None, exchanges).await;
    assert_success(&output);
    let table = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<_> = table
        .lines()
        .filter(|line| line.starts_with('|'))
        .map(|line| line.split('|').map(str::trim).collect::<Vec<_>>())
        .collect();
    assert_eq!(rows[0][3], "State");
    assert_eq!(rows[1][3], "");
    assert_eq!(rows[2][3], "Failed/DpfProvisioning");
    assert_eq!(
        rows[3..].iter().map(|row| row[3]).collect::<Vec<_>>(),
        [
            "DPU fm100dsmg1320gge1rru75pop03ggkuhp844b9ipp8ka",
            "85gd1jbnr45b90g entered error phase during DPF p",
            "rovisioning: {\"status\":{\"phase\":\"Error\",\"conditi",
            "ons\":[{\"reason\":\"FailToInstall\"}]}}",
        ],
    );
}
