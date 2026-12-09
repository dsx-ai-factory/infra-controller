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

use std::convert::Infallible;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use futures::{FutureExt, stream};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Empty, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper::{Request, Response, header};
use hyper_util::rt::{TokioExecutor, TokioIo};
use prost::Message;
use rpc::carbide_api_client::{CarbideApiClient, EXPECTED_SWITCH_UPDATE_MASK_HEADER};
use rpc::carbide_tls_client::{ApiConfig, CarbideClientConfig};
use rpc::forge;
use tokio::net::TcpListener;
use tonic::Code;

use crate::cfg::cli_options::{CliCommand, CliOptions, SortField};
use crate::cfg::dispatch::Dispatch;
use crate::cfg::runtime::{RuntimeConfig, RuntimeContext};
use crate::errors::{CarbideCliError, CarbideCliResult};
use crate::rpc::ApiClient;

const ID: &str = "12345678-1234-5678-90ab-cdef01234567";
const MAC: &str = "00:11:22:33:44:55";
const CORE_ERROR: &str = "request rejected by Core";

#[tokio::test]
async fn confirmed_erases_call_their_delete_rpc_once() {
    use carbide_test_support::Outcome::Yields;
    use carbide_test_support::{Case, check_cases_async};

    check_cases_async(
        [
            Case {
                scenario: "confirmed machine erase",
                input: "expected-machine",
                expect: Yields(vec!["DeleteAllExpectedMachines".to_string()]),
            },
            Case {
                scenario: "confirmed switch erase",
                input: "expected-switch",
                expect: Yields(vec!["DeleteAllExpectedSwitches".to_string()]),
            },
            Case {
                scenario: "confirmed rack erase",
                input: "expected-rack",
                expect: Yields(vec!["DeleteAllExpectedRacks".to_string()]),
            },
        ],
        |command| async move {
            let (result, requests) = dispatch(&[command, "erase", "--confirm"], Code::Ok).await;
            if command == "expected-machine" {
                // Default machine erase must keep the legacy empty request.
                assert_eq!(requests.len(), 1);
                assert!(requests[0].payload.is_empty());
            }
            result
                .map(|()| requests.into_iter().map(|request| request.method).collect())
                .map_err(|error| error.to_string())
        },
    )
    .await;
}

/// Verifies that each new flag reaches Core on the intended RPC, including
/// signatures that must default to refusing deletion of live inventory.
#[tokio::test]
async fn expected_machine_actual_inventory_override_reaches_core() {
    const FLAG: &str = "--allow-delete-with-actual-inventory";
    let mut file = tempfile::NamedTempFile::new().unwrap();
    serde_json::to_writer(
        file.as_file_mut(),
        &serde_json::json!({"expected_machines": []}),
    )
    .unwrap();
    let filename = file.path().to_str().unwrap();
    for (command, args, method, expected) in [
        // A plain single delete must send false.
        ("delete", vec![MAC], "DeleteExpectedMachine", false),
        // An explicit single-delete flag must reach the request.
        ("delete", vec![MAC, FLAG], "DeleteExpectedMachine", true),
        // JSON replacement must default to refusing removal of live entries.
        (
            "replace-all",
            vec!["--filename", filename],
            "ReplaceAllExpectedMachines",
            false,
        ),
        // The flag comes from Clap rather than the JSON file.
        (
            "replace-all",
            vec!["--filename", filename, FLAG],
            "ReplaceAllExpectedMachines",
            true,
        ),
        // Only forceful erase uses the options RPC.
        (
            "erase",
            vec!["--confirm", FLAG],
            "DeleteAllExpectedMachinesWithOptions",
            true,
        ),
    ] {
        let mut cli = vec!["expected-machine", command];
        cli.extend(args);
        let (result, requests) = dispatch(&cli, Code::Ok).await;
        result.unwrap();
        assert_methods(&requests, &[method]);
        let request = &requests[0];
        let actual = match command {
            "delete" => {
                request
                    .decode::<forge::ExpectedMachineRequest>()
                    .allow_delete_with_actual_inventory
            }
            "replace-all" => {
                request
                    .decode::<forge::ExpectedMachineList>()
                    .allow_delete_with_actual_inventory
            }
            "erase" => {
                request
                    .decode::<forge::DeleteAllExpectedMachinesRequest>()
                    .allow_delete_with_actual_inventory
            }
            _ => unreachable!(),
        };
        assert_eq!(actual, expected, "{cli:?}");
    }
}

#[tokio::test]
async fn machine_flags_select_only_supplied_fields() {
    struct Case {
        scenario: &'static str,
        args: Vec<&'static str>,
        methods: &'static [&'static str],
        paths: &'static [&'static str],
        expected: forge::ExpectedMachine,
    }
    for case in [
        Case {
            scenario: "username flag selects only bmc_username",
            args: vec![
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--bmc-username",
                "new-bmc-user",
            ],
            methods: &["PatchExpectedMachine"],
            paths: &["bmc_username"],
            expected: forge::ExpectedMachine {
                id: Some(rpc_id()),
                bmc_username: "new-bmc-user".to_string(),
                ..Default::default()
            },
        },
        Case {
            scenario: "password flag selects only bmc_password",
            args: vec![
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--bmc-password",
                "new-bmc-password",
            ],
            methods: &["PatchExpectedMachine"],
            paths: &["bmc_password"],
            expected: forge::ExpectedMachine {
                id: Some(rpc_id()),
                bmc_password: "new-bmc-password".to_string(),
                ..Default::default()
            },
        },
        Case {
            scenario: "labels alone select only the supplied collection",
            args: vec![
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--label",
                "env:prod",
                "--label",
                "team:platform",
            ],
            methods: &["PatchExpectedMachine"],
            paths: &["metadata.labels"],
            expected: forge::ExpectedMachine {
                id: Some(rpc_id()),
                metadata: Some(forge::Metadata {
                    labels: vec![
                        forge::Label {
                            key: "env".to_string(),
                            value: Some("prod".to_string()),
                        },
                        forge::Label {
                            key: "team".to_string(),
                            value: Some("platform".to_string()),
                        },
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            },
        },
        Case {
            scenario: "ID selection sends false and empty resets without reading the record",
            args: vec![
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--dpf-enabled",
                "false",
                "--default_pause_ingestion_and_poweron",
                "false",
                "--bmc-retain-credentials",
                "false",
                "--disable-lockdown",
                "false",
                "--interfaces",
                "[]",
                "--dpu-policy",
                "unspecified",
                "--bmc-ip-allocation",
                "auto",
                "--meta-name",
                "",
                "--meta-description",
                "",
            ],
            methods: &["PatchExpectedMachine"],
            paths: &[
                "is_dpf_enabled",
                "default_pause_ingestion_and_poweron",
                "bmc_retain_credentials",
                "host_lifecycle_profile.disable_lockdown",
                "host_nics",
                "dpu_mode",
                "bmc_ip_allocation",
                "metadata.name",
                "metadata.description",
            ],
            expected: forge::ExpectedMachine {
                id: Some(rpc_id()),
                is_dpf_enabled: Some(false),
                default_pause_ingestion_and_poweron: Some(false),
                bmc_retain_credentials: Some(false),
                host_lifecycle_profile: Some(forge::HostLifecycleProfile {
                    disable_lockdown: Some(false),
                    retain_hbn_config_on_boot: None,
                }),
                dpu_mode: Some(forge::DpuMode::Unspecified as i32),
                bmc_ip_allocation: Some(forge::BmcIpAllocationType::Auto as i32),
                metadata: Some(forge::Metadata::default()),
                replace_dpu_loopbacks: true,
                ..Default::default()
            },
        },
        Case {
            scenario: "standalone lockdown false selects only the nested lifecycle field",
            args: vec![
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--disable-lockdown",
                "false",
            ],
            methods: &["PatchExpectedMachine"],
            paths: &["host_lifecycle_profile.disable_lockdown"],
            expected: forge::ExpectedMachine {
                id: Some(rpc_id()),
                host_lifecycle_profile: Some(forge::HostLifecycleProfile {
                    disable_lockdown: Some(false),
                    retain_hbn_config_on_boot: None,
                }),
                ..Default::default()
            },
        },
        Case {
            scenario: "standalone retain-hbn-config-on-boot flag selects only the nested lifecycle field",
            args: vec![
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--retain-hbn-config-on-boot",
                "true",
            ],
            methods: &["PatchExpectedMachine"],
            paths: &["host_lifecycle_profile.retain_hbn_config_on_boot"],
            expected: forge::ExpectedMachine {
                id: Some(rpc_id()),
                host_lifecycle_profile: Some(forge::HostLifecycleProfile {
                    disable_lockdown: None,
                    retain_hbn_config_on_boot: Some(true),
                }),
                ..Default::default()
            },
        },
        Case {
            scenario: "interface replacement sends omitted policies and explicit resets to Core",
            args: vec![
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--interfaces",
                r#"[{"mac_address":"00:11:22:33:44:66"},{"mac_address":"00:11:22:33:44:77","role":"unspecified","ip_allocation":"unspecified"}]"#,
            ],
            methods: &["PatchExpectedMachine"],
            paths: &["host_nics"],
            expected: forge::ExpectedMachine {
                id: Some(rpc_id()),
                replace_dpu_loopbacks: true,
                host_nics: vec![
                    forge::ExpectedInterface {
                        mac_address: Some("00:11:22:33:44:66".to_string()),
                        ..Default::default()
                    },
                    forge::ExpectedInterface {
                        mac_address: Some("00:11:22:33:44:77".to_string()),
                        role: Some(forge::ExpectedInterfaceRole::Unspecified as i32),
                        ip_allocation: Some(
                            forge::ExpectedInterfaceIpAllocation::Unspecified as i32,
                        ),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        },
        Case {
            scenario: "MAC lookup supplies only the ID, never stored credentials or metadata",
            args: vec![
                "expected-machine",
                "patch",
                "--bmc-mac-address",
                MAC,
                "--sku-id",
                "DGX-H100-640GB",
            ],
            methods: &["GetExpectedMachine", "PatchExpectedMachine"],
            paths: &["sku_id"],
            expected: forge::ExpectedMachine {
                id: Some(rpc_id()),
                sku_id: Some("DGX-H100-640GB".to_string()),
                ..Default::default()
            },
        },
    ] {
        let (result, requests) = dispatch(&case.args, Code::Ok).await;
        result.unwrap_or_else(|error| panic!("{}: {error}", case.scenario));
        assert_methods(&requests, case.methods);
        let request: forge::PatchExpectedMachineRequest = requests.last().unwrap().decode();
        assert_paths(request.update_mask.unwrap().paths, case.paths);
        assert_eq!(
            request.expected_machine,
            Some(case.expected),
            "{}",
            case.scenario
        );
    }
}

#[tokio::test]
async fn machine_files_preserve_their_metadata_and_interface_selection_contract() {
    struct Case {
        scenario: &'static str,
        filename: &'static str,
        paths: &'static [&'static str],
        replace_dpu_loopbacks: bool,
    }
    for case in [
        Case {
            scenario: "omitted metadata clears its leaves while omitted interfaces preserve",
            replace_dpu_loopbacks: false,
            filename: concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/expected-machine-patch-omitted.json"
            ),
            paths: &[
                "bmc_username",
                "bmc_password",
                "chassis_serial_number",
                "metadata.name",
                "metadata.description",
                "metadata.labels",
            ],
        },
        Case {
            scenario: "null metadata clears its leaves and an empty interface list replaces",
            replace_dpu_loopbacks: true,
            filename: concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/expected-machine-patch-empty.json"
            ),
            paths: &[
                "bmc_username",
                "bmc_password",
                "chassis_serial_number",
                "metadata.name",
                "metadata.description",
                "metadata.labels",
                "host_nics",
            ],
        },
    ] {
        let (result, requests) = dispatch(
            &["expected-machine", "update", "--filename", case.filename],
            Code::Ok,
        )
        .await;
        result.unwrap_or_else(|error| panic!("{}: {error}", case.scenario));
        assert_methods(&requests, &["GetExpectedMachine", "PatchExpectedMachine"]);
        let request: forge::PatchExpectedMachineRequest = requests[1].decode();
        assert_paths(request.update_mask.unwrap().paths, case.paths);
        assert_eq!(
            request.expected_machine,
            Some(forge::ExpectedMachine {
                id: Some(rpc_id()),
                bmc_username: "file-user".to_string(),
                bmc_password: "file-password".to_string(),
                chassis_serial_number: "FILE-001".to_string(),
                metadata: Some(forge::Metadata::default()),
                replace_dpu_loopbacks: case.replace_dpu_loopbacks,
                ..Default::default()
            }),
            "{}",
            case.scenario
        );
    }
}

#[tokio::test]
async fn shelf_updates_select_supplied_values_without_replaying_lookup_fields() {
    struct Case {
        scenario: &'static str,
        args: &'static [&'static str],
        methods: &'static [&'static str],
        paths: &'static [&'static str],
        expected: forge::ExpectedPowerShelf,
    }
    for case in [
        Case {
            scenario: "serial by ID omits credentials and metadata without reading the record",
            args: &[
                "expected-power-shelf",
                "update",
                "--id",
                ID,
                "--shelf-serial-number",
                "SHELF-002",
            ],
            methods: &["PatchExpectedPowerShelf"],
            paths: &["shelf_serial_number"],
            expected: forge::ExpectedPowerShelf {
                expected_power_shelf_id: Some(rpc_id()),
                shelf_serial_number: "SHELF-002".to_string(),
                metadata: Some(forge::Metadata::default()),
                ..Default::default()
            },
        },
        Case {
            scenario: "MAC selection submits explicit false and empty metadata without replay",
            args: &[
                "expected-power-shelf",
                "update",
                "--bmc-mac-address",
                MAC,
                "--bmc-retain-credentials",
                "false",
                "--meta-name",
                "",
            ],
            methods: &["GetExpectedPowerShelf", "PatchExpectedPowerShelf"],
            paths: &["bmc_retain_credentials", "metadata.name"],
            expected: forge::ExpectedPowerShelf {
                expected_power_shelf_id: Some(rpc_id()),
                bmc_mac_address: MAC.to_string(),
                bmc_retain_credentials: Some(false),
                metadata: Some(forge::Metadata::default()),
                ..Default::default()
            },
        },
    ] {
        let (result, requests) = dispatch(case.args, Code::Ok).await;
        result.unwrap_or_else(|error| panic!("{}: {error}", case.scenario));
        assert_methods(&requests, case.methods);
        let request: forge::PatchExpectedPowerShelfRequest = requests.last().unwrap().decode();
        assert_paths(request.update_mask.unwrap().paths, case.paths);
        assert_eq!(
            request.expected_power_shelf,
            Some(case.expected),
            "{}",
            case.scenario
        );
    }
}

#[tokio::test]
async fn confirmed_shelf_erase_deletes_all_expected_power_shelves_once() {
    let (result, requests) =
        dispatch(&["expected-power-shelf", "erase", "--confirm"], Code::Ok).await;
    result.expect("confirmed shelf erase succeeds");
    assert_methods(&requests, &["DeleteAllExpectedPowerShelves"]);
}

#[tokio::test]
async fn switch_nvos_update_does_not_replay_bmc_credentials_or_select_empty_metadata() {
    let (result, requests) = dispatch(
        &[
            "expected-switch",
            "update",
            "--bmc-mac-address",
            MAC,
            "--nvos-username",
            "new-nvos-user",
            "--nvos-password",
            "new-nvos-password",
            "--meta-name",
            "",
            "--meta-description",
            "",
        ],
        Code::Ok,
    )
    .await;
    result.unwrap();
    assert_methods(&requests, &["GetExpectedSwitch", "PatchExpectedSwitch"]);
    let request: forge::PatchExpectedSwitchRequest = requests[1].decode();
    assert_paths(
        request.update_mask.unwrap().paths,
        &["nvos_username", "nvos_password"],
    );
    assert_eq!(
        request.expected_switch,
        Some(forge::ExpectedSwitch {
            expected_switch_id: Some(rpc_id()),
            bmc_mac_address: MAC.to_string(),
            nvos_username: Some("new-nvos-user".to_string()),
            nvos_password: Some("new-nvos-password".to_string()),
            metadata: Some(forge::Metadata::default()),
            ..Default::default()
        })
    );
}

#[tokio::test]
async fn switch_nvos_mac_only_update_selects_only_the_supplied_addresses() {
    let (result, requests) = dispatch(
        &[
            "expected-switch",
            "update",
            "--bmc-mac-address",
            MAC,
            "--nvos-interface",
            "00:11:22:33:44:66",
            "--nvos-interface",
            "00:11:22:33:44:88",
        ],
        Code::Ok,
    )
    .await;
    result.expect("NVOS MAC addresses can be updated without credentials or a serial number");
    assert_methods(&requests, &["GetExpectedSwitch", "PatchExpectedSwitch"]);
    let request: forge::PatchExpectedSwitchRequest = requests[1].decode();
    assert_paths(request.update_mask.unwrap().paths, &["nvos_interfaces"]);
    assert_eq!(
        request.expected_switch,
        Some(forge::ExpectedSwitch {
            expected_switch_id: Some(rpc_id()),
            bmc_mac_address: MAC.to_string(),
            nvos_interfaces: vec![
                forge::ExpectedNvosInterface {
                    mac_address: "00:11:22:33:44:66".to_string(),
                    is_primary: true,
                },
                forge::ExpectedNvosInterface {
                    mac_address: "00:11:22:33:44:88".to_string(),
                    is_primary: false,
                },
            ],
            metadata: Some(forge::Metadata::default()),
            ..Default::default()
        })
    );
}

#[tokio::test]
async fn unsupported_machine_patches_use_the_original_read_merge_update() {
    struct Case {
        scenario: &'static str,
        args: &'static [&'static str],
        patch_reply: PatchReply,
        lookup_id: Option<&'static str>,
        methods: &'static [&'static str],
        selector: forge::ExpectedMachineRequest,
        expected: forge::ExpectedMachine,
    }
    for case in [
        Case {
            scenario: "flag patch by ID merges stored fields after Unimplemented",
            args: &[
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--sku-id",
                "DGX-H100-640GB",
                "--bmc-username",
                "new-bmc-user",
                "--meta-name",
                "",
                "--interfaces",
                "[]",
            ],
            patch_reply: PatchReply::Grpc(Code::Unimplemented),
            lookup_id: Some(ID),
            methods: &[
                "PatchExpectedMachine",
                "GetExpectedMachine",
                "UpdateExpectedMachine",
            ],
            selector: forge::ExpectedMachineRequest {
                id: Some(rpc_id()),
                ..Default::default()
            },
            expected: forge::ExpectedMachine {
                bmc_username: "new-bmc-user".to_string(),
                sku_id: Some("DGX-H100-640GB".to_string()),
                metadata: Some(forge::Metadata {
                    name: String::new(),
                    ..stored_metadata()
                }),
                host_nics: Vec::new(),
                replace_host_nics: true,
                replace_dpu_loopbacks: true,
                #[allow(deprecated)]
                dpf_enabled: true,
                is_dpf_enabled: None,
                ..stored_machine()
            },
        },
        Case {
            scenario: "legacy lockdown patch keeps the stored retain-hbn-config-on-boot designation",
            args: &[
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--disable-lockdown",
                "true",
            ],
            patch_reply: PatchReply::Grpc(Code::Unimplemented),
            lookup_id: Some(ID),
            methods: &[
                "PatchExpectedMachine",
                "GetExpectedMachine",
                "UpdateExpectedMachine",
            ],
            selector: forge::ExpectedMachineRequest {
                id: Some(rpc_id()),
                ..Default::default()
            },
            expected: forge::ExpectedMachine {
                host_lifecycle_profile: Some(forge::HostLifecycleProfile {
                    disable_lockdown: Some(true),
                    retain_hbn_config_on_boot: Some(true),
                }),
                #[allow(deprecated)]
                dpf_enabled: true,
                is_dpf_enabled: None,
                ..stored_machine()
            },
        },
        Case {
            scenario: "file update preserves omission rules after an old site's HTTP 403",
            args: &[
                "expected-machine",
                "update",
                "--filename",
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/testdata/expected-machine-patch-omitted.json"
                ),
            ],
            patch_reply: PatchReply::HttpForbidden,
            lookup_id: Some(ID),
            methods: &[
                "GetExpectedMachine",
                "PatchExpectedMachine",
                "GetExpectedMachine",
                "UpdateExpectedMachine",
            ],
            selector: forge::ExpectedMachineRequest {
                allow_delete_with_actual_inventory: false,
                bmc_mac_address: MAC.to_string(),
                id: None,
            },
            expected: forge::ExpectedMachine {
                bmc_username: "file-user".to_string(),
                bmc_password: "file-password".to_string(),
                chassis_serial_number: "FILE-001".to_string(),
                metadata: Some(forge::Metadata::default()),
                #[allow(deprecated)]
                dpf_enabled: true,
                is_dpf_enabled: None,
                ..stored_machine()
            },
        },
        Case {
            scenario: "MAC lookup without an ID uses the original merged update without PATCH",
            args: &[
                "expected-machine",
                "patch",
                "--bmc-mac-address",
                MAC,
                "--sku-id",
                "DGX-H100-640GB",
                "--bmc-password",
                "new-bmc-password",
            ],
            patch_reply: PatchReply::Grpc(Code::Ok),
            lookup_id: None,
            methods: &[
                "GetExpectedMachine",
                "GetExpectedMachine",
                "UpdateExpectedMachine",
            ],
            selector: forge::ExpectedMachineRequest {
                allow_delete_with_actual_inventory: false,
                bmc_mac_address: MAC.to_string(),
                id: None,
            },
            expected: forge::ExpectedMachine {
                id: None,
                bmc_password: "new-bmc-password".to_string(),
                sku_id: Some("DGX-H100-640GB".to_string()),
                #[allow(deprecated)]
                dpf_enabled: true,
                is_dpf_enabled: None,
                ..stored_machine()
            },
        },
    ] {
        let (result, requests) =
            dispatch_with_replies(case.args, case.patch_reply, Code::Ok, case.lookup_id).await;
        result.unwrap_or_else(|error| panic!("{}: {error}", case.scenario));
        assert_methods(&requests, case.methods);
        let lookup: forge::ExpectedMachineRequest = requests[requests.len() - 2].decode();
        assert_eq!(lookup, case.selector, "{}", case.scenario);
        let update: forge::ExpectedMachine = requests.last().unwrap().decode();
        assert_eq!(update, case.expected, "{}", case.scenario);
    }
}

#[tokio::test]
async fn unsupported_shelf_patch_preserves_the_legacy_request_and_result() {
    for legacy_code in [Code::Ok, Code::PermissionDenied] {
        let (result, requests) = dispatch_with_replies(
            &[
                "expected-power-shelf",
                "update",
                "--bmc-mac-address",
                MAC,
                "--bmc-username",
                "new-bmc-user",
                "--shelf-serial-number",
                "SHELF-002",
                "--bmc-retain-credentials",
                "false",
                "--meta-name",
                "replacement-name",
            ],
            PatchReply::Grpc(Code::Unimplemented),
            legacy_code,
            Some(ID),
        )
        .await;
        if legacy_code == Code::Ok {
            result.unwrap();
        } else {
            assert_core_error(result, legacy_code);
        }
        assert_methods(
            &requests,
            &[
                "GetExpectedPowerShelf",
                "PatchExpectedPowerShelf",
                "UpdateExpectedPowerShelf",
            ],
        );
        let update: forge::ExpectedPowerShelf = requests[2].decode();
        assert_eq!(
            update,
            forge::ExpectedPowerShelf {
                bmc_username: "new-bmc-user".to_string(),
                shelf_serial_number: "SHELF-002".to_string(),
                bmc_retain_credentials: Some(false),
                metadata: Some(forge::Metadata {
                    name: "replacement-name".to_string(),
                    ..stored_metadata()
                }),
                ..stored_shelf()
            }
        );
    }
}

#[tokio::test]
async fn unsupported_shelf_patch_by_id_merges_credentials_and_stored_mac() {
    let (result, requests) = dispatch_with_replies(
        &[
            "expected-power-shelf",
            "update",
            "--id",
            ID,
            "--bmc-password",
            "new-bmc-password",
        ],
        PatchReply::HttpForbidden,
        Code::Ok,
        Some(ID),
    )
    .await;
    result.unwrap();
    assert_methods(
        &requests,
        &[
            "PatchExpectedPowerShelf",
            "GetExpectedPowerShelf",
            "UpdateExpectedPowerShelf",
        ],
    );
    let lookup: forge::ExpectedPowerShelfRequest = requests[1].decode();
    assert_eq!(
        lookup,
        forge::ExpectedPowerShelfRequest {
            expected_power_shelf_id: Some(rpc_id()),
            ..Default::default()
        }
    );
    let update: forge::ExpectedPowerShelf = requests[2].decode();
    assert_eq!(
        update,
        forge::ExpectedPowerShelf {
            bmc_password: "new-bmc-password".to_string(),
            ..stored_shelf()
        }
    );
}

#[tokio::test]
async fn unsupported_switch_patch_keeps_the_legacy_typed_mask_header() {
    let (result, requests) = dispatch_with_replies(
        &[
            "expected-switch",
            "update",
            "--id",
            ID,
            "--nvos-username",
            "new-nvos-user",
            "--meta-name",
            "",
        ],
        PatchReply::Grpc(Code::PermissionDenied),
        Code::Ok,
        Some(ID),
    )
    .await;
    result.unwrap();
    assert_methods(&requests, &["PatchExpectedSwitch", "UpdateExpectedSwitch"]);
    let update: forge::ExpectedSwitch = requests[1].decode();
    assert_eq!(
        update,
        forge::ExpectedSwitch {
            expected_switch_id: Some(rpc_id()),
            nvos_username: Some("new-nvos-user".to_string()),
            metadata: Some(forge::Metadata::default()),
            ..Default::default()
        }
    );
    assert_eq!(
        requests[1].headers[EXPECTED_SWITCH_UPDATE_MASK_HEADER],
        "nvos_username"
    );
}

#[tokio::test]
async fn shelf_lookup_without_an_id_uses_the_original_mac_update() {
    let (result, requests) = dispatch_with_replies(
        &[
            "expected-power-shelf",
            "update",
            "--bmc-mac-address",
            MAC,
            "--shelf-serial-number",
            "SHELF-002",
            "--bmc-retain-credentials",
            "false",
        ],
        PatchReply::Grpc(Code::Ok),
        Code::Ok,
        None,
    )
    .await;
    result.unwrap();
    assert_methods(
        &requests,
        &["GetExpectedPowerShelf", "UpdateExpectedPowerShelf"],
    );
    let lookup: forge::ExpectedPowerShelfRequest = requests[0].decode();
    assert_eq!(
        lookup,
        forge::ExpectedPowerShelfRequest {
            bmc_mac_address: MAC.to_string(),
            expected_power_shelf_id: None,
        }
    );
    let update: forge::ExpectedPowerShelf = requests[1].decode();
    assert_eq!(
        update,
        forge::ExpectedPowerShelf {
            bmc_mac_address: MAC.to_string(),
            shelf_serial_number: "SHELF-002".to_string(),
            bmc_retain_credentials: Some(false),
            expected_power_shelf_id: None,
            ..stored_shelf()
        }
    );
}

#[tokio::test]
async fn switch_lookup_without_an_id_uses_the_original_mac_update_and_mask() {
    let (result, requests) = dispatch_with_replies(
        &[
            "expected-switch",
            "update",
            "--bmc-mac-address",
            MAC,
            "--bmc-password",
            "new-bmc-password",
            "--nvos-username",
            "new-nvos-user",
            "--nvos-password",
            "new-nvos-password",
        ],
        PatchReply::Grpc(Code::Ok),
        Code::Ok,
        None,
    )
    .await;
    result.unwrap();
    assert_methods(&requests, &["GetExpectedSwitch", "UpdateExpectedSwitch"]);
    let update: forge::ExpectedSwitch = requests[1].decode();
    assert_eq!(
        update,
        forge::ExpectedSwitch {
            bmc_mac_address: MAC.to_string(),
            bmc_password: "new-bmc-password".to_string(),
            nvos_username: Some("new-nvos-user".to_string()),
            nvos_password: Some("new-nvos-password".to_string()),
            metadata: Some(forge::Metadata::default()),
            ..Default::default()
        }
    );
    assert_eq!(
        requests[1].headers[EXPECTED_SWITCH_UPDATE_MASK_HEADER],
        "bmc_password,nvos_username,nvos_password"
    );
}

/// An older site has no `retain_hbn_config_on_boot` field. The legacy update would drop it
/// and still answer OK, so the CLI would report a designation the site never
/// stored and never validated. Fail before the legacy write instead.
#[tokio::test]
async fn legacy_fallback_rejects_a_retain_hbn_config_on_boot_designation() {
    let (result, requests) = dispatch_with_replies(
        &[
            "expected-machine",
            "patch",
            "--id",
            ID,
            "--retain-hbn-config-on-boot",
            "true",
        ],
        PatchReply::Grpc(Code::Unimplemented),
        Code::Ok,
        Some(ID),
    )
    .await;
    let error =
        result.expect_err("the legacy update cannot store a retain-hbn-config-on-boot designation");
    assert!(
        error
            .to_string()
            .contains("retain-hbn-config-on-boot designation"),
        "unexpected error: {error}"
    );
    // The legacy read/merge/update must not run at all.
    assert_methods(&requests, &["PatchExpectedMachine"]);
}

#[tokio::test]
async fn core_patch_errors_propagate_without_legacy_fallback() {
    struct Case {
        args: &'static [&'static str],
        method: &'static str,
        code: Code,
    }
    for case in [
        Case {
            args: &[
                "expected-machine",
                "patch",
                "--id",
                ID,
                "--sku-id",
                "DGX-H100-640GB",
            ],
            method: "PatchExpectedMachine",
            code: Code::Unavailable,
        },
        Case {
            args: &[
                "expected-power-shelf",
                "update",
                "--id",
                ID,
                "--bmc-username",
                "user",
                "--bmc-password",
                "",
            ],
            method: "PatchExpectedPowerShelf",
            code: Code::InvalidArgument,
        },
        Case {
            args: &[
                "expected-switch",
                "update",
                "--id",
                ID,
                "--switch-serial-number",
                "SWITCH-003",
            ],
            method: "PatchExpectedSwitch",
            code: Code::NotFound,
        },
    ] {
        let (result, requests) = dispatch(case.args, case.code).await;
        assert_core_error(result, case.code);
        assert_methods(&requests, &[case.method]);
    }
}

#[tokio::test]
async fn machine_and_switch_selectors_reach_their_delete_or_show_rpc() {
    struct Case {
        scenario: &'static str,
        args: &'static [&'static str],
        method: &'static str,
        check: fn(&RecordedRequest),
    }

    for case in [
        Case {
            scenario: "machine delete by positional MAC",
            args: &["expected-machine", "delete", MAC],
            method: "DeleteExpectedMachine",
            check: |request| {
                assert_eq!(
                    request.decode::<forge::ExpectedMachineRequest>(),
                    forge::ExpectedMachineRequest {
                        allow_delete_with_actual_inventory: false,
                        bmc_mac_address: MAC.to_string(),
                        id: None,
                    },
                );
            },
        },
        Case {
            scenario: "machine show by ID",
            args: &["expected-machine", "show", "--id", ID],
            method: "GetExpectedMachine",
            check: |request| {
                assert_eq!(
                    request.decode::<forge::ExpectedMachineRequest>(),
                    forge::ExpectedMachineRequest {
                        allow_delete_with_actual_inventory: false,
                        bmc_mac_address: String::new(),
                        id: Some(rpc_id()),
                    },
                );
            },
        },
        Case {
            scenario: "switch delete by ID",
            args: &["expected-switch", "delete", "--id", ID],
            method: "DeleteExpectedSwitch",
            check: |request| {
                assert_eq!(
                    request.decode::<forge::ExpectedSwitchRequest>(),
                    forge::ExpectedSwitchRequest {
                        bmc_mac_address: String::new(),
                        expected_switch_id: Some(rpc_id()),
                    },
                );
            },
        },
        Case {
            scenario: "switch show by positional MAC",
            args: &["expected-switch", "show", MAC],
            method: "GetExpectedSwitch",
            check: |request| {
                assert_eq!(
                    request.decode::<forge::ExpectedSwitchRequest>(),
                    forge::ExpectedSwitchRequest {
                        bmc_mac_address: MAC.to_string(),
                        expected_switch_id: None,
                    },
                );
            },
        },
    ] {
        let (result, requests) = dispatch(case.args, Code::Ok).await;
        result.unwrap_or_else(|error| panic!("{}: {error}", case.scenario));
        assert_methods(&requests, &[case.method]);
        (case.check)(&requests[0]);
    }
}

#[tokio::test]
async fn shelf_delete_and_show_select_by_mac_or_id() {
    use carbide_test_support::Outcome::Yields;
    use carbide_test_support::{Case, check_cases_async};

    check_cases_async(
        [
            Case {
                scenario: "delete by positional MAC",
                input: vec!["expected-power-shelf", "delete", MAC],
                expect: Yields(vec![(
                    "DeleteExpectedPowerShelf".to_string(),
                    forge::ExpectedPowerShelfRequest {
                        bmc_mac_address: MAC.to_string(),
                        expected_power_shelf_id: None,
                    },
                )]),
            },
            Case {
                scenario: "delete by ID",
                input: vec!["expected-power-shelf", "delete", "--id", ID],
                expect: Yields(vec![(
                    "DeleteExpectedPowerShelf".to_string(),
                    forge::ExpectedPowerShelfRequest {
                        bmc_mac_address: String::new(),
                        expected_power_shelf_id: Some(rpc_id()),
                    },
                )]),
            },
            Case {
                scenario: "show by positional MAC",
                input: vec!["expected-power-shelf", "show", MAC],
                expect: Yields(vec![(
                    "GetExpectedPowerShelf".to_string(),
                    forge::ExpectedPowerShelfRequest {
                        bmc_mac_address: MAC.to_string(),
                        expected_power_shelf_id: None,
                    },
                )]),
            },
            Case {
                scenario: "show by ID",
                input: vec!["expected-power-shelf", "show", "--id", ID],
                expect: Yields(vec![(
                    "GetExpectedPowerShelf".to_string(),
                    forge::ExpectedPowerShelfRequest {
                        bmc_mac_address: String::new(),
                        expected_power_shelf_id: Some(rpc_id()),
                    },
                )]),
            },
        ],
        |args| async move {
            let (result, requests) = dispatch(&args, Code::Ok).await;
            result.map_err(|error| error.to_string())?;
            Ok::<_, String>(
                requests
                    .into_iter()
                    .map(|request| {
                        let selector: forge::ExpectedPowerShelfRequest = request.decode();
                        (request.method, selector)
                    })
                    .collect::<Vec<_>>(),
            )
        },
    )
    .await;
}

#[tokio::test]
async fn show_without_a_selector_uses_the_list_rpc() {
    use carbide_test_support::Outcome::Yields;
    use carbide_test_support::{Case, check_cases_async};

    // JSON exercises listing without the ASCII table's inventory lookups.
    check_cases_async(
        [
            Case {
                scenario: "list machines",
                input: "expected-machine",
                expect: Yields(vec!["GetAllExpectedMachines".to_string()]),
            },
            Case {
                scenario: "list switches",
                input: "expected-switch",
                expect: Yields(vec!["GetAllExpectedSwitches".to_string()]),
            },
            Case {
                scenario: "list power shelves",
                input: "expected-power-shelf",
                expect: Yields(vec!["GetAllExpectedPowerShelves".to_string()]),
            },
        ],
        |command| async move {
            let (result, requests) =
                dispatch(&["--format", "json", command, "show"], Code::Ok).await;
            result
                .map(|()| requests.into_iter().map(|request| request.method).collect())
                .map_err(|error| error.to_string())
        },
    )
    .await;
}

fn assert_core_error(result: CarbideCliResult<()>, code: Code) {
    let error = result.expect_err("Core failure must fail the command");
    let CarbideCliError::EyreReport(report) = &error else {
        panic!("unexpected command error: {error}");
    };
    let status = report
        .downcast_ref::<tonic::Status>()
        .expect("Core status remains in the command's error chain");
    assert_eq!(status.code(), code);
    assert_eq!(status.message(), CORE_ERROR);
}

#[derive(Clone, Copy)]
enum PatchReply {
    Grpc(Code),
    HttpForbidden,
}

#[derive(Debug)]
struct RecordedRequest {
    method: String,
    headers: hyper::HeaderMap,
    payload: Bytes,
}

impl RecordedRequest {
    fn decode<T: Message + Default>(&self) -> T {
        T::decode(self.payload.clone()).expect("recorded request decodes")
    }
}

fn assert_methods(requests: &[RecordedRequest], expected: &[&str]) {
    assert_eq!(
        requests
            .iter()
            .map(|request| request.method.as_str())
            .collect::<Vec<_>>(),
        expected,
    );
}

fn assert_paths(mut actual: Vec<String>, expected: &[&str]) {
    let mut expected = expected.to_vec();
    actual.sort();
    expected.sort();
    assert_eq!(actual, expected);
}

fn rpc_id() -> rpc::common::Uuid {
    rpc::common::Uuid {
        value: ID.to_string(),
    }
}

async fn dispatch(args: &[&str], code: Code) -> (CarbideCliResult<()>, Vec<RecordedRequest>) {
    dispatch_with_replies(args, PatchReply::Grpc(code), Code::Ok, Some(ID)).await
}

async fn dispatch_with_replies(
    args: &[&str],
    patch_reply: PatchReply,
    legacy_code: Code,
    lookup_id: Option<&'static str>,
) -> (CarbideCliResult<()>, Vec<RecordedRequest>) {
    let options =
        CliOptions::try_parse_from(std::iter::once("nico-admin-cli").chain(args.iter().copied()))
            .expect("public expected-component command parses");
    let command = options.commands.expect("command is present");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let request_timeout = Duration::from_secs(5);
    let client_config = CarbideClientConfig {
        request_timeout: Some(request_timeout),
        ..Default::default()
    };
    let ctx = RuntimeContext {
        api_client: ApiClient(CarbideApiClient::new(
            &ApiConfig::new(&format!("http://{address}"), &client_config),
            carbide_instrument::Instrumentation::noop(),
        )),
        config: RuntimeConfig {
            format: options.format,
            request_timeout: client_config.request_timeout,
            page_size: 25,
            extended: false,
            cloud_unsafe_op: None,
            sort_by: SortField::PrimaryId,
        },
        output_file: Box::new(tokio::io::sink()),
    };
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        let (connection, _) = listener.accept().await.unwrap();
        http2::Builder::new(TokioExecutor::new())
            .serve_connection(
                TokioIo::new(connection),
                service_fn(move |request| {
                    mock_request(
                        request,
                        Arc::clone(&recorded),
                        patch_reply,
                        legacy_code,
                        lookup_id,
                    )
                }),
            )
            .await
            .expect("mock serves the expected-component connection");
    });
    let result = AssertUnwindSafe(tokio::time::timeout(request_timeout, async move {
        match command {
            CliCommand::ExpectedMachine(command) => command.dispatch(ctx).await,
            CliCommand::ExpectedPowerShelf(command) => command.dispatch(ctx).await,
            CliCommand::ExpectedSwitch(command) => command.dispatch(ctx).await,
            CliCommand::ExpectedRack(command) => command.dispatch(ctx).await,
            _ => panic!("expected an expected-component command"),
        }
    }))
    .catch_unwind()
    .await;
    // Join before asserting so even failed dispatch leaves no listener behind.
    server.abort();
    if let Err(error) = server.await {
        assert!(
            error.is_cancelled(),
            "mock expected-component server failed: {error}"
        );
    }
    let result = result
        .expect("command dispatch did not panic")
        .expect("command dispatch finishes within five seconds");
    let requests = std::mem::take(&mut *requests.lock().unwrap());
    (result, requests)
}

async fn mock_request(
    request: Request<Incoming>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    patch_reply: PatchReply,
    legacy_code: Code,
    lookup_id: Option<&'static str>,
) -> Result<Response<UnsyncBoxBody<Bytes, Infallible>>, Infallible> {
    let method = request
        .uri()
        .path()
        .strip_prefix("/forge.Forge/")
        .unwrap()
        .to_string();
    if method == "Version" {
        return Ok(grpc_reply(
            forge::BuildInfo::default().encode_to_vec(),
            Code::Ok,
        ));
    }
    let (parts, body) = request.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    assert_eq!(
        body.first(),
        Some(&0),
        "request uses an uncompressed gRPC frame"
    );
    let recorded = RecordedRequest {
        method,
        headers: parts.headers,
        payload: body.slice(5..),
    };
    // Lookup responses contain fields a read-modify-write client would replay.
    // PATCH must copy only the ID; legacy machine and shelf updates must merge them.
    let response = match recorded.method.as_str() {
        "GetExpectedMachine" => {
            let request: forge::ExpectedMachineRequest = recorded.decode();
            let expected = if request.id.is_some() {
                forge::ExpectedMachineRequest {
                    id: Some(rpc_id()),
                    ..Default::default()
                }
            } else {
                forge::ExpectedMachineRequest {
                    allow_delete_with_actual_inventory: false,
                    bmc_mac_address: MAC.to_string(),
                    id: None,
                }
            };
            assert_eq!(request, expected);
            grpc_reply(
                forge::ExpectedMachine {
                    id: lookup_id.map(|id| rpc::common::Uuid {
                        value: id.to_string(),
                    }),
                    ..stored_machine()
                }
                .encode_to_vec(),
                Code::Ok,
            )
        }
        "DeleteExpectedMachine" | "DeleteExpectedSwitch" | "DeleteExpectedPowerShelf" => {
            grpc_reply(Vec::new(), Code::Ok)
        }
        "GetAllExpectedMachines" => grpc_reply(
            forge::ExpectedMachineList::default().encode_to_vec(),
            Code::Ok,
        ),
        "GetAllExpectedSwitches" => grpc_reply(
            forge::ExpectedSwitchList::default().encode_to_vec(),
            Code::Ok,
        ),
        "GetAllExpectedPowerShelves" => grpc_reply(
            forge::ExpectedPowerShelfList::default().encode_to_vec(),
            Code::Ok,
        ),
        "GetExpectedPowerShelf" => {
            let request: forge::ExpectedPowerShelfRequest = recorded.decode();
            let expected = if request.expected_power_shelf_id.is_some() {
                forge::ExpectedPowerShelfRequest {
                    bmc_mac_address: String::new(),
                    expected_power_shelf_id: Some(rpc_id()),
                }
            } else {
                forge::ExpectedPowerShelfRequest {
                    bmc_mac_address: MAC.to_string(),
                    expected_power_shelf_id: None,
                }
            };
            assert_eq!(request, expected);
            grpc_reply(
                forge::ExpectedPowerShelf {
                    expected_power_shelf_id: lookup_id.map(|id| rpc::common::Uuid {
                        value: id.to_string(),
                    }),
                    ..stored_shelf()
                }
                .encode_to_vec(),
                Code::Ok,
            )
        }
        "GetExpectedSwitch" => {
            let request: forge::ExpectedSwitchRequest = recorded.decode();
            assert_eq!(
                request,
                forge::ExpectedSwitchRequest {
                    bmc_mac_address: MAC.to_string(),
                    expected_switch_id: None,
                }
            );
            grpc_reply(
                forge::ExpectedSwitch {
                    expected_switch_id: lookup_id.map(|id| rpc::common::Uuid {
                        value: id.to_string(),
                    }),
                    bmc_mac_address: MAC.to_string(),
                    bmc_username: "stored-bmc-user".to_string(),
                    bmc_password: "stored-bmc-password".to_string(),
                    nvos_username: Some("stored-nvos-user".to_string()),
                    nvos_password: Some("stored-nvos-password".to_string()),
                    switch_serial_number: "STORED-003".to_string(),
                    metadata: Some(stored_metadata()),
                    nvos_interfaces: vec![forge::ExpectedNvosInterface {
                        mac_address: "00:11:22:33:44:77".to_string(),
                        is_primary: true,
                    }],
                    ..Default::default()
                }
                .encode_to_vec(),
                Code::Ok,
            )
        }
        "PatchExpectedMachine" | "PatchExpectedPowerShelf" | "PatchExpectedSwitch" => {
            match patch_reply {
                PatchReply::Grpc(code) => grpc_reply(Vec::new(), code),
                PatchReply::HttpForbidden => Response::builder()
                    .status(hyper::StatusCode::FORBIDDEN)
                    .body(Empty::<Bytes>::new().boxed_unsync())
                    .unwrap(),
            }
        }
        "DeleteAllExpectedMachines" | "DeleteAllExpectedSwitches" | "DeleteAllExpectedRacks" => {
            grpc_reply(Vec::new(), Code::Ok)
        }
        "DeleteAllExpectedMachinesWithOptions" | "ReplaceAllExpectedMachines" => {
            grpc_reply(Vec::new(), Code::Ok)
        }
        "UpdateExpectedMachine" | "UpdateExpectedPowerShelf" | "UpdateExpectedSwitch" => {
            grpc_reply(Vec::new(), legacy_code)
        }
        "DeleteAllExpectedPowerShelves" => grpc_reply(Vec::new(), Code::Ok),
        method => panic!("unexpected mock Forge method: {method}"),
    };
    requests.lock().unwrap().push(recorded);
    Ok(response)
}

fn stored_machine() -> forge::ExpectedMachine {
    forge::ExpectedMachine {
        id: Some(rpc_id()),
        bmc_mac_address: MAC.to_string(),
        bmc_username: "stored-bmc-user".to_string(),
        bmc_password: "stored-bmc-password".to_string(),
        chassis_serial_number: "STORED-001".to_string(),
        sku_id: Some("stored-sku".to_string()),
        metadata: Some(stored_metadata()),
        dpu_mode: Some(forge::DpuMode::NoDpu as i32),
        is_dpf_enabled: Some(true),
        host_nics: vec![forge::ExpectedInterface {
            mac_address: Some("00:11:22:33:44:66".to_string()),
            ..Default::default()
        }],
        host_lifecycle_profile: Some(forge::HostLifecycleProfile {
            disable_lockdown: None,
            retain_hbn_config_on_boot: Some(true),
        }),
        ..Default::default()
    }
}

fn stored_shelf() -> forge::ExpectedPowerShelf {
    forge::ExpectedPowerShelf {
        expected_power_shelf_id: Some(rpc_id()),
        bmc_mac_address: MAC.to_string(),
        bmc_username: "stored-bmc-user".to_string(),
        bmc_password: "stored-bmc-password".to_string(),
        shelf_serial_number: "STORED-002".to_string(),
        metadata: Some(stored_metadata()),
        rack_id: Some(ID.parse().unwrap()),
        bmc_ip_address: "192.0.2.10".to_string(),
        bmc_retain_credentials: Some(true),
    }
}

fn stored_metadata() -> forge::Metadata {
    forge::Metadata {
        name: "stored-name".to_string(),
        description: "stored-description".to_string(),
        labels: vec![forge::Label {
            key: "stored-label".to_string(),
            value: Some("stored-value".to_string()),
        }],
    }
}

fn grpc_reply(payload: Vec<u8>, code: Code) -> Response<UnsyncBoxBody<Bytes, Infallible>> {
    let mut data = vec![0];
    data.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
    data.extend_from_slice(&payload);
    let mut trailers = hyper::HeaderMap::new();
    trailers.insert("grpc-status", header::HeaderValue::from(code as i32));
    if code != Code::Ok {
        trailers.insert("grpc-message", header::HeaderValue::from_static(CORE_ERROR));
    }
    let body = StreamBody::new(stream::iter([
        Ok::<_, Infallible>(Frame::data(Bytes::from(data))),
        Ok(Frame::trailers(trailers)),
    ]))
    .boxed_unsync();
    Response::builder()
        .header(header::CONTENT_TYPE, "application/grpc+tonic")
        .body(body)
        .unwrap()
}
