/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

#[path = "support/nic_firmware.rs"]
mod support;

use prost::Message as _;
use rpc::forge::{self, ExpectedMachine};
use support::{Exchange, assert_success, run_command};

/// The public command must accept both the compatibility flag and nested JSON,
/// send the actual enum values, and preserve those policies in JSON readback.
#[tokio::test]
async fn preserved_add_and_show_round_trip_the_policy() {
    let expected = ExpectedMachine {
        bmc_mac_address: "00:11:22:33:44:55".into(),
        bmc_username: "admin".into(),
        bmc_password: "mypassword".into(),
        chassis_serial_number: "sample_serial-1".into(),
        metadata: Some(forge::Metadata::default()),
        bmc_ip_allocation: Some(forge::BmcIpAllocationType::Preserved as i32),
        host_nics: vec![forge::ExpectedInterface {
            mac_address: Some("02:00:00:00:20:01".into()),
            role: Some(forge::ExpectedInterfaceRole::DpuOs as i32),
            ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Preserved as i32),
            ..Default::default()
        }],
        #[allow(deprecated)]
        dpf_enabled: true,
        ..Default::default()
    };
    let output = run_command(
        &[
            "expected-machine",
            "add",
            "--bmc-mac-address",
            "00:11:22:33:44:55",
            "--bmc-username",
            "admin",
            "--bmc-password",
            "mypassword",
            "--chassis-serial-number",
            "sample_serial-1",
            "--bmc-ip-allocation",
            "preserved",
            "--interfaces",
            r#"[{"mac_address":"02:00:00:00:20:01","role":"dpu_os","ip_allocation":"preserved"}]"#,
        ],
        None,
        vec![Exchange {
            method: rpc::service_path!("AddExpectedMachine"),
            request: expected.encode_to_vec(),
            response: Ok(vec![]),
        }],
    )
    .await;
    assert_success(&output);

    // Exercise the exported JSON, not only the RPC enum's serializer.
    let output = run_command(
        &["--format", "json", "expected-machine", "show"],
        None,
        vec![Exchange {
            method: rpc::service_path!("GetAllExpectedMachines"),
            request: vec![],
            response: Ok(forge::ExpectedMachineList {
                expected_machines: vec![expected],
                allow_delete_with_actual_inventory: false,
            }
            .encode_to_vec()),
        }],
    )
    .await;
    assert_success(&output);
    let output: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let expected = &output["expected_machines"][0];
    // The compatibility scalar retains its existing numeric JSON encoding;
    // nested interface policies use the named serializer.
    assert_eq!(expected["bmc_ip_allocation"], 5);
    assert_eq!(expected["interfaces"][0]["ip_allocation"], "preserved");
    assert!(expected["interfaces"][0]["fixed_ip"].is_null());
}

/// The real CLI must forward the HBN designation together with both DPU
/// management declarations and the Host BMC policy.
#[tokio::test]
async fn hbn_arguments_declare_both_dpu_management_interfaces() {
    let expected = ExpectedMachine {
        bmc_mac_address: "00:11:22:33:44:55".into(),
        bmc_username: "admin".into(),
        bmc_password: "mypassword".into(),
        chassis_serial_number: "sample_serial-1".into(),
        metadata: Some(forge::Metadata::default()),
        bmc_ip_allocation: Some(forge::BmcIpAllocationType::Retained as i32),
        host_lifecycle_profile: Some(forge::HostLifecycleProfile {
            retain_hbn_config_on_boot: Some(true),
            ..Default::default()
        }),
        host_nics: [
            ("02:00:00:00:20:01", forge::ExpectedInterfaceRole::DpuOs),
            ("02:00:00:00:20:02", forge::ExpectedInterfaceRole::DpuBmc),
        ]
        .into_iter()
        .map(|(mac, role)| forge::ExpectedInterface {
            mac_address: Some(mac.into()),
            role: Some(role as i32),
            ip_allocation: Some(forge::ExpectedInterfaceIpAllocation::Retained as i32),
            ..Default::default()
        })
        .collect(),
        #[allow(deprecated)]
        dpf_enabled: true,
        ..Default::default()
    };
    let output = run_command(
        &[
            "expected-machine", "add", "--bmc-mac-address", "00:11:22:33:44:55",
            "--bmc-username", "admin", "--bmc-password", "mypassword",
            "--chassis-serial-number", "sample_serial-1",
            "--retain-hbn-config-on-boot", "true", "--bmc-ip-allocation", "retained",
            "--interfaces",
            r#"[{"mac_address":"02:00:00:00:20:01","role":"dpu_os","ip_allocation":"retained"},{"mac_address":"02:00:00:00:20:02","role":"dpu_bmc","ip_allocation":"retained"}]"#,
        ],
        None,
        vec![Exchange {
            method: rpc::service_path!("AddExpectedMachine"),
            request: expected.encode_to_vec(),
            response: Ok(vec![]),
        }],
    ).await;
    assert_success(&output);
}

/// The documented Fixed-to-Preserved command must select only the new policy,
/// without echoing the stored fixed address back as a conflicting override.
#[tokio::test]
async fn preserved_patch_example_omits_the_stored_fixed_address() {
    let mac = "00:11:22:33:44:55";
    let id = rpc::common::Uuid {
        value: "12345678-1234-5678-90ab-cdef01234567".into(),
    };
    let mut patch = forge::PatchExpectedMachineRequest {
        expected_machine: Some(ExpectedMachine {
            id: Some(id.clone()),
            bmc_ip_allocation: Some(forge::BmcIpAllocationType::Preserved as i32),
            ..Default::default()
        }),
        ..Default::default()
    };
    patch.update_mask.get_or_insert_default().paths = vec!["bmc_ip_allocation".into()];

    // Resolve the example's MAC to an existing Fixed BMC, then verify the
    // exact public PATCH request. Core owns clearing the prior declaration.
    let output = run_command(
        &[
            "expected-machine",
            "patch",
            "--bmc-mac-address",
            mac,
            "--bmc-ip-allocation",
            "preserved",
        ],
        None,
        vec![
            Exchange {
                method: rpc::service_path!("GetExpectedMachine"),
                request: forge::ExpectedMachineRequest {
                    bmc_mac_address: mac.into(),
                    id: None,
                    allow_delete_with_actual_inventory: false,
                }
                .encode_to_vec(),
                response: Ok(ExpectedMachine {
                    id: Some(id),
                    bmc_mac_address: mac.into(),
                    bmc_ip_address: Some("192.0.2.20".into()),
                    bmc_ip_allocation: Some(forge::BmcIpAllocationType::Fixed as i32),
                    ..Default::default()
                }
                .encode_to_vec()),
            },
            Exchange {
                method: rpc::service_path!("PatchExpectedMachine"),
                request: patch.encode_to_vec(),
                response: Ok(vec![]),
            },
        ],
    )
    .await;
    assert_success(&output);
}

/// File-update help distinguishes the top-level enum's spelling from nested
/// policies. Exercise both documented top-level forms through the real command,
/// including the field mask and omission of a conflicting fixed address.
#[tokio::test]
async fn preserved_file_update_accepts_named_and_numeric_bmc_policy() {
    let mac = "00:11:22:33:44:55";
    let id = rpc::common::Uuid {
        value: "12345678-1234-5678-90ab-cdef01234567".into(),
    };
    let mut patch = forge::PatchExpectedMachineRequest {
        expected_machine: Some(ExpectedMachine {
            id: Some(id.clone()),
            bmc_username: "admin".into(),
            bmc_password: "mypassword".into(),
            chassis_serial_number: "sample_serial-1".into(),
            metadata: Some(forge::Metadata::default()),
            bmc_ip_allocation: Some(forge::BmcIpAllocationType::Preserved as i32),
            ..Default::default()
        }),
        ..Default::default()
    };
    patch.update_mask.get_or_insert_default().paths = [
        "bmc_username",
        "bmc_password",
        "chassis_serial_number",
        "metadata.name",
        "metadata.description",
        "metadata.labels",
        "bmc_ip_allocation",
    ]
    .map(str::to_owned)
    .to_vec();

    // The named input is case-sensitive; the numeric form also accepts CLI exports.
    for policy in [serde_json::json!("Preserved"), serde_json::json!(5)] {
        let input = serde_json::to_vec(&serde_json::json!({
            "bmc_mac_address": mac,
            "bmc_username": "admin",
            "bmc_password": "mypassword",
            "chassis_serial_number": "sample_serial-1",
            "bmc_ip_allocation": policy,
        }))
        .unwrap();
        let output = run_command(
            &["expected-machine", "update", "--filename", "/dev/stdin"],
            Some(&input),
            vec![
                Exchange {
                    method: rpc::service_path!("GetExpectedMachine"),
                    request: forge::ExpectedMachineRequest {
                        bmc_mac_address: mac.into(),
                        id: None,
                        allow_delete_with_actual_inventory: false,
                    }
                    .encode_to_vec(),
                    response: Ok(ExpectedMachine {
                        id: Some(id.clone()),
                        ..Default::default()
                    }
                    .encode_to_vec()),
                },
                Exchange {
                    method: rpc::service_path!("PatchExpectedMachine"),
                    request: patch.encode_to_vec(),
                    response: Ok(vec![]),
                },
            ],
        )
        .await;
        assert_success(&output);
    }
}
