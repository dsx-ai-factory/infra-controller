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
use std::time::Duration;

use clap::Parser;
use futures::FutureExt;
use http_body_util::BodyExt;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http2;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use prost::Message;
use rpc::admin_cli::OutputFormat;
use rpc::carbide_api_client::CarbideApiClient;
use rpc::carbide_tls_client::{ApiConfig, CarbideClientConfig};
use rpc::forge::BuildInfo;
use rpc::site_explorer::{
    ExploredDpu, ExploredEndpoint, ExploredEndpointList, ExploredEndpointsByIdsRequest,
    ExploredManagedHost, ExploredManagedHostIdList, ExploredManagedHostList,
    ExploredManagedHostSearchFilter, ExploredManagedHostsByIdsRequest,
};
use tokio::net::TcpListener;

use crate::async_write::CapturedOutput;
use crate::cfg::cli_options::{CliCommand, CliOptions, SortField};
use crate::cfg::dispatch::Dispatch;
use crate::cfg::runtime::{RuntimeConfig, RuntimeContext};
use crate::rpc::ApiClient;
use crate::site_explorer::Cmd;
use crate::test_support::grpc_response;

fn parse(command: &str, address: &str) -> Result<Cmd, clap::Error> {
    let options = CliOptions::try_parse_from([
        "nico-admin-cli",
        "site-explorer",
        "get-report",
        command,
        address,
    ])?;
    let Some(CliCommand::SiteExplorer(command)) = options.commands else {
        panic!("expected the public site-explorer command");
    };
    Ok(command)
}

#[test]
fn report_selectors_reject_invalid_ip_addresses() {
    for command in ["endpoint", "managed-host"] {
        let error = parse(command, "not-an-ip").expect_err("invalid IP is rejected");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::ValueValidation,
            "{command}"
        );
    }
}

#[tokio::test]
async fn report_selectors_match_ip_addresses() {
    let hosts = vec![
        ExploredManagedHost {
            host_bmc_ip: "2001:db8::10".to_string(),
            dpus: vec![ExploredDpu {
                bmc_ip: "2001:db8::20".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ExploredManagedHost {
            host_bmc_ip: "192.0.2.10".to_string(),
            ..Default::default()
        },
    ];
    struct Case {
        command: &'static str,
        selector: &'static str,
        expected: serde_json::Value,
    }
    for case in [
        Case {
            command: "endpoint",
            selector: "2001:0DB8:0:0:0:0:0:10",
            expected: serde_json::to_value(ExploredEndpoint {
                address: "2001:db8::10".to_string(),
                ..Default::default()
            })
            .unwrap(),
        },
        Case {
            command: "managed-host",
            selector: "2001:0DB8:0:0:0:0:0:10",
            expected: serde_json::to_value(&hosts[0]).unwrap(),
        },
        Case {
            command: "managed-host",
            selector: "2001:0DB8:0:0:0:0:0:20",
            expected: serde_json::to_value(&hosts[0]).unwrap(),
        },
        Case {
            command: "endpoint",
            selector: "192.0.2.10",
            expected: serde_json::to_value(ExploredEndpoint {
                address: "192.0.2.10".to_string(),
                ..Default::default()
            })
            .unwrap(),
        },
    ] {
        let output =
            dispatch_report(parse(case.command, case.selector).unwrap(), hosts.clone()).await;
        assert_eq!(output, case.expected, "{} {}", case.command, case.selector);
    }
}

#[tokio::test]
async fn oversized_managed_host_report_falls_back_to_paging() {
    let hosts = (1..=120)
        .map(|i| ExploredManagedHost {
            host_bmc_ip: format!("192.0.2.{i}"),
            dpus: vec![ExploredDpu {
                bmc_ip: format!("198.51.100.{i}"),
                ..Default::default()
            }],
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let options = CliOptions::try_parse_from([
        "nico-admin-cli",
        "site-explorer",
        "get-report",
        "managed-host",
    ])
    .unwrap();
    let Some(CliCommand::SiteExplorer(command)) = options.commands else {
        panic!("site explorer command");
    };
    let output = dispatch_report_output(
        command,
        hosts.clone(),
        OutputFormat::Json,
        false,
        Some(4096),
    )
    .await;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
        serde_json::to_value(hosts).unwrap()
    );
}

async fn dispatch_report(command: Cmd, hosts: Vec<ExploredManagedHost>) -> serde_json::Value {
    let output = dispatch_report_output(command, hosts, OutputFormat::Json, false, None).await;
    serde_json::from_slice(&output).expect("command writes JSON")
}

async fn dispatch_report_output(
    command: Cmd,
    hosts: Vec<ExploredManagedHost>,
    format: OutputFormat,
    paused: bool,
    max_decoding_message_size: Option<usize>,
) -> Vec<u8> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let request_timeout = Duration::from_secs(5);
    let client_config = CarbideClientConfig {
        request_timeout: Some(request_timeout),
        max_decoding_message_size,
        ..Default::default()
    };
    let mut captured = CapturedOutput::new();
    let ctx = RuntimeContext {
        color_output: false,
        api_client: ApiClient(CarbideApiClient::new(
            &ApiConfig::new(&format!("http://{address}"), &client_config),
            carbide_instrument::Instrumentation::noop(),
        )),
        config: RuntimeConfig {
            format,
            request_timeout: client_config.request_timeout,
            page_size: 25,
            extended: false,
            cloud_unsafe_op: None,
            sort_by: SortField::PrimaryId,
        },
        output_file: std::mem::replace(captured.writer(), Box::new(tokio::io::sink())),
    };
    let server = tokio::spawn(async move {
        let (connection, _) = listener.accept().await.unwrap();
        http2::Builder::new(TokioExecutor::new())
            .serve_connection(
                TokioIo::new(connection),
                service_fn(move |request| mock_report_request(request, hosts.clone(), paused)),
            )
            .await
            .expect("mock serves the report connection");
    });
    let result = AssertUnwindSafe(tokio::time::timeout(request_timeout, command.dispatch(ctx)))
        .catch_unwind()
        .await;
    // Join even if dispatch fails so no listener survives a failed test.
    server.abort();
    if let Err(error) = server.await {
        assert!(error.is_cancelled(), "mock report server failed: {error}");
    }
    result
        .expect("report dispatch did not panic")
        .expect("report dispatch finishes within five seconds")
        .expect("report dispatch succeeds");
    captured.into_bytes().await
}

async fn mock_report_request(
    request: Request<Incoming>,
    hosts: Vec<ExploredManagedHost>,
    paused: bool,
) -> Result<Response<UnsyncBoxBody<Bytes, Infallible>>, Infallible> {
    Ok(match request.uri().path() {
        "/forge.Forge/Version" => grpc_response(BuildInfo::default()),
        "/forge.Forge/GetSiteExplorerLastRun" => {
            grpc_response(rpc::site_explorer::SiteExplorerLastRunResponse::default())
        }
        "/forge.Forge/FindExploredEndpointIds" => {
            grpc_response(rpc::site_explorer::ExploredEndpointIdList {
                endpoint_ids: hosts
                    .into_iter()
                    .flat_map(|host| {
                        std::iter::once(host.host_bmc_ip)
                            .chain(host.dpus.into_iter().map(|dpu| dpu.bmc_ip))
                    })
                    .collect(),
            })
        }
        "/forge.Forge/FindExploredManagedHostIds" => {
            let request: ExploredManagedHostSearchFilter = decode_request(request).await;
            grpc_response(ExploredManagedHostIdList {
                host_ids: hosts.iter().map(|host| host.host_bmc_ip.clone()).collect(),
                managed_host_list: request.include_managed_hosts.then_some(
                    ExploredManagedHostList {
                        managed_hosts: hosts,
                    },
                ),
            })
        }
        "/forge.Forge/FindExploredManagedHostsByIds" => {
            let request: ExploredManagedHostsByIdsRequest = decode_request(request).await;
            grpc_response(ExploredManagedHostList {
                managed_hosts: hosts
                    .into_iter()
                    .filter(|host| request.host_ids.contains(&host.host_bmc_ip))
                    .collect(),
            })
        }
        "/forge.Forge/FindExploredEndpointsByIds" => {
            let request: ExploredEndpointsByIdsRequest = decode_request(request).await;
            let endpoints = hosts.into_iter().flat_map(|host| {
                std::iter::once(host.host_bmc_ip).chain(host.dpus.into_iter().map(|dpu| dpu.bmc_ip))
            });
            grpc_response(ExploredEndpointList {
                endpoints: endpoints
                    .filter(|address| request.endpoint_ids.contains(address))
                    .map(|address| ExploredEndpoint {
                        exploration_paused_for_dpf: paused && address == "192.0.2.10",
                        report: paused.then(Default::default),
                        address,
                        ..Default::default()
                    })
                    .collect(),
            })
        }
        path => panic!("unexpected mock Forge method: {path}"),
    })
}

async fn decode_request<T: Message + Default>(request: Request<Incoming>) -> T {
    let body = request.into_body().collect().await.unwrap().to_bytes();
    // The default client sends one uncompressed gRPC frame per unary request.
    assert_eq!(body.first(), Some(&0));
    T::decode(body.get(5..).expect("request has a gRPC frame")).expect("request decodes")
}

#[tokio::test]
async fn endpoint_table_displays_provisioning_pause() {
    let hosts = vec![
        ExploredManagedHost {
            host_bmc_ip: "192.0.2.10".to_string(),
            ..Default::default()
        },
        ExploredManagedHost {
            host_bmc_ip: "192.0.2.11".to_string(),
            ..Default::default()
        },
    ];
    let options =
        CliOptions::try_parse_from(["nico-admin-cli", "site-explorer", "get-report", "endpoint"])
            .unwrap();
    let Some(CliCommand::SiteExplorer(command)) = options.commands else {
        panic!("site explorer command");
    };
    let output = String::from_utf8(
        dispatch_report_output(command, hosts.clone(), OutputFormat::AsciiTable, true, None).await,
    )
    .unwrap();
    assert!(output.contains("Exploration Pause"));
    let paused = output
        .lines()
        .find(|line| line.contains("192.0.2.10"))
        .unwrap();
    let active = output
        .lines()
        .find(|line| line.contains("192.0.2.11"))
        .unwrap();
    assert!(paused.contains("DPU provisioning; resumes after all suppressions clear"));
    assert_eq!(active.split('|').nth_back(1).unwrap().trim(), "");

    for (address, expected) in [
        (
            "192.0.2.10",
            "DPU provisioning; resumes automatically when all Site Explorer suppressions are cleared",
        ),
        ("192.0.2.11", ""),
    ] {
        let output = String::from_utf8(
            dispatch_report_output(
                parse("endpoint", address).unwrap(),
                hosts.clone(),
                OutputFormat::AsciiTable,
                true,
                None,
            )
            .await,
        )
        .unwrap();
        let row = output
            .lines()
            .find(|line| line.contains("Exploration Pause"))
            .unwrap();
        assert_eq!(
            row.split('|').nth_back(1).unwrap().trim(),
            expected,
            "{address}"
        );
    }
}
