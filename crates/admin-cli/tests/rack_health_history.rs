/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

#[path = "support/nic_firmware.rs"]
mod support;

use std::process::Output;

use prost::Message;
use rpc::forge::{
    HealthHistories, HealthHistoryRecord, HealthHistoryRecords, RackHealthHistoriesRequest,
};
use rpc::health::{HealthProbeAlert, HealthReport};
use support::{CommandOptions, Exchange, assert_success, run_command, run_command_with_options};

const RACK: &str = "D09";

fn exchange(
    page_size: u32,
    token: &str,
    next: Option<&str>,
    sources: &[&str],
    padding: usize,
) -> Exchange {
    let records = sources
        .iter()
        .map(|source| HealthHistoryRecord {
            health: Some(HealthReport {
                source: (*source).to_owned(),
                alerts: if padding == 0 {
                    vec![]
                } else {
                    vec![HealthProbeAlert {
                        id: "probe".to_string(),
                        message: "a".repeat(padding),
                        ..Default::default()
                    }]
                },
                ..Default::default()
            }),
            time: Some(rpc::Timestamp::default()),
        })
        .collect();
    Exchange {
        method: rpc::service_path!("FindRackHealthHistories"),
        request: RackHealthHistoriesRequest {
            rack_ids: vec![RACK.parse().unwrap()],
            page_size,
            page_token: token.to_owned(),
            ..Default::default()
        }
        .encode_to_vec(),
        response: Ok(HealthHistories {
            histories: if sources.is_empty() {
                Default::default()
            } else {
                [(RACK.to_owned(), HealthHistoryRecords { records })].into()
            },
            next_page_token: next.map(str::to_owned),
        }
        .encode_to_vec()),
    }
}

async fn run(page_size: Option<&str>, exchanges: Vec<Exchange>) -> Output {
    let mut args = Vec::new();
    if let Some(size) = page_size {
        args.extend(["--internal-page-size", size]);
    }
    args.extend(["--format", "json", "rack", "health-history", RACK]);
    run_command(&args, None, exchanges).await
}

fn assert_sources(output: &Output, expected: &[&str]) {
    assert_success(output);
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let sources: Vec<_> = rows
        .iter()
        .map(|row| row["source"].as_str().unwrap())
        .collect();
    assert_eq!(sources, expected);
}

#[tokio::test]
async fn rack_health_history_halves_an_oversized_page_and_keeps_the_smaller_size() {
    let names: Vec<_> = (1..=38).rev().map(|id| format!("source-{id}")).collect();
    let sources: Vec<_> = names.iter().map(String::as_str).collect();
    // Thirteen padded records exceed the default 4 MiB limit. Twelve fit.
    let padding = 330 * 1024;
    let cursor = "opaque-cursor";
    let exchanges = vec![
        exchange(25, "", Some(cursor), &sources[..25], 0),
        exchange(25, cursor, Some(""), &sources[25..], padding),
        exchange(12, cursor, Some("last-page"), &sources[25..37], padding),
        exchange(12, "last-page", Some(""), &sources[37..], padding),
    ];
    let output = run(None, exchanges).await;
    assert_sources(&output, &sources);
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        rows[0],
        serde_json::json!({
            "time": "1970-01-01T00:00:00Z", "source": "source-38", "status": "Healthy", "alerts": []
        })
    );
    assert_eq!(
        rows[37],
        serde_json::json!({
            "time": "1970-01-01T00:00:00Z", "source": "source-1", "status": "Alerting", "alerts": ["probe"]
        })
    );
}

#[tokio::test]
async fn rack_health_history_accepts_a_legacy_full_reply_on_the_first_request() {
    let full = ["newer", "middle", "older"];
    let exchanges = vec![exchange(2, "", None, &full, 0)];
    assert_sources(&run(Some("2"), exchanges).await, &full);
}

#[tokio::test]
async fn rack_health_history_replaces_a_stale_prefix_with_a_legacy_full_reply() {
    let full = ["newer", "middle", "older"];
    let exchanges = vec![
        exchange(2, "", Some("opaque-cursor"), &["stale", "also-stale"], 0),
        exchange(2, "opaque-cursor", None, &full, 0),
    ];
    assert_sources(&run(Some("2"), exchanges).await, &full);
}

#[tokio::test]
async fn rack_health_history_keeps_the_prefix_when_the_terminal_page_is_empty() {
    let prefix = ["newer", "middle"];
    let exchanges = vec![
        exchange(2, "", Some("opaque-cursor"), &prefix, 0),
        exchange(2, "opaque-cursor", Some(""), &[], 0),
    ];
    assert_sources(&run(Some("2"), exchanges).await, &prefix);
}

#[tokio::test]
async fn rack_health_history_reports_terminal_errors_without_partial_output() {
    let range_error = "requested history is outside the retention window";
    for (size, exchanges, diagnostic) in [
        (
            "1",
            vec![
                exchange(1, "", Some("opaque-cursor"), &["newer"], 0),
                Exchange {
                    response: Err(tonic::Status::out_of_range(
                        "Error, decoded message length too large: found 5000000 bytes, the limit is: 4194304 bytes",
                    )),
                    ..exchange(1, "opaque-cursor", Some(""), &[], 0)
                },
            ],
            "TONIC_MAX_DECODING_MESSAGE_SIZE",
        ),
        (
            "2",
            vec![Exchange {
                response: Err(tonic::Status::out_of_range(range_error)),
                ..exchange(2, "", None, &[], 0)
            }],
            range_error,
        ),
    ] {
        let output = run(Some(size), exchanges).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{diagnostic}");
        assert!(output.stdout.is_empty(), "{diagnostic}");
        assert!(stderr.contains(diagnostic), "{stderr}");
    }
}

#[tokio::test]
async fn rack_health_history_times_out_a_stalled_continuation_without_partial_output() {
    let output = run_command_with_options(
        &["--format", "json", "rack", "health-history", RACK],
        None,
        vec![
            exchange(25, "", Some("next"), &["first"], 0),
            exchange(25, "next", Some(""), &["last"], 0),
        ],
        CommandOptions {
            request_timeout_secs: Some(1),
            pending_final_body_method: Some(rpc::service_path!("FindRackHealthHistories")),
            ..Default::default()
        },
    )
    .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(
        diagnostic.contains("read a health history page for rack D09 within 1s"),
        "{diagnostic}"
    );
}
