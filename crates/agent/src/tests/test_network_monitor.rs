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
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ::rpc::carbide_tls_client::CarbideClientConfig;
use ::rpc::forge::{self as rpc};
use axum::Router;
use axum::extract::State as AxumState;
use axum::http::{StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use carbide_host_support::agent_config::AgentConfig;
use carbide_tls::client_config::ClientCert;
use eyre::{Context, Result};
use opentelemetry::metrics::{Meter, MeterProvider};
use opentelemetry_sdk::metrics;
use prometheus::{Encoder, TextEncoder};
use tokio::sync::{Mutex, Notify};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tonic::async_trait;
use tracing::info;

use crate::instrumentation::NetworkMonitorMetricsState;
use crate::network_monitor::{DpuInfo, DpuPingResult, NetworkMonitor, NetworkMonitorError, Ping};
use crate::tests::common;

// DPU machine ids for testing purposes
const DPU_ID: &str = "fm100dsvstfujf6mis0gpsoi81tadmllicv7rqo4s7gc16gi0t2478672vg";
const DEST_DPU_ID: &str = "fm100dsjd1vuk6gklgvh0ao8t7r7tk1pt101ub5ck0g3j7lqcm8h3rf1p8g";
const LOSS_SUM_METRIC: &str = "forge_dpu_agent_network_loss_percentage_sum";
const METRICS_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default, Debug)]
struct State {
    num_get_dpu_ips: AtomicUsize,
}

/// One successful ping out of five records one latency sample and `0.8` loss.
#[tokio::test]
async fn test_network_monitor() -> eyre::Result<()> {
    let state: Arc<Mutex<State>> = Arc::new(Mutex::new(Default::default()));

    // Start carbide API
    let app = Router::new()
        .route("/up", get(handle_up))
        .route(
            ::rpc::service_path!("GetDpuInfoList"),
            post(handle_get_dpu_info_list),
        )
        // CarbideApiClient needs a working Version route for connection retrying
        .route(::rpc::service_path!("Version"), post(handle_version))
        .fallback(handler)
        .with_state(state.clone());
    let (addr, join_handle) = common::run_grpc_server(app).await?;

    let metrics_result = collect_network_monitor_metrics(&addr).await;
    join_handle.abort();
    if let Err(error) = join_handle.await
        && !error.is_cancelled()
    {
        if let Err(metrics_error) = &metrics_result {
            eprintln!("network monitor failed before mock API cleanup: {metrics_error:?}");
        }
        return Err(error).wrap_err("mock API task failed");
    }

    if let Some(test_meter) = metrics_result? {
        verify_metrics(&test_meter);
    }
    Ok(())
}

#[tokio::test]
async fn cancellation_stops_a_stalled_peer_fetch() -> Result<()> {
    let fetching = Arc::new(Notify::new());
    let app = Router::new()
        .route("/up", get(handle_up))
        .route(::rpc::service_path!("Version"), post(handle_version))
        .route(
            ::rpc::service_path!("GetDpuInfoList"),
            post({
                let fetching = fetching.clone();
                move || async move {
                    common::respond_then_stall_before_trailers(
                        rpc::GetDpuInfoListResponse::default(),
                        fetching,
                    )
                }
            }),
        );
    let (addr, server) = common::run_grpc_server(app).await?;
    let result = async {
        let api = format!("https://{addr}");
        let config = Arc::new(CarbideClientConfig::new(
            concat!(env!("CARGO_MANIFEST_DIR"), "/test-certs/tls.crt").into(),
            None,
        ));
        let cancellation = CancellationToken::new();
        let mut monitor = NetworkMonitor::new(DPU_ID.parse()?, None, Arc::new(MockPinger));
        let run = monitor.run(&api, config, &cancellation);
        tokio::pin!(run);
        tokio::select! {
            () = &mut run => { eyre::bail!("monitor exited before cancellation"); }
            pending = timeout(SHUTDOWN_TIMEOUT, fetching.notified()) => {
                pending.wrap_err("Core never started the incomplete GetDpuInfoList response")?;
            }
        }
        cancellation.cancel();
        timeout(Duration::from_secs(2), run)
            .await
            .wrap_err("monitor did not exit while core held the response open")
    }
    .await;
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    result
}

/// Collects metrics and joins the monitor while its fixture is alive. The caller
/// joins the mock API before returning setup, collection, or shutdown errors.
/// Returns `None` when the shared fixture skips for a missing repository root.
async fn collect_network_monitor_metrics(addr: &SocketAddr) -> Result<Option<TestMeter>> {
    let td = tempfile::tempdir()?;
    let agent_config_file = tempfile::NamedTempFile::new()?;
    let Some(opts) = common::setup_agent_run_env(addr, &td, &agent_config_file, false)? else {
        return Ok(None);
    };

    let (agent, _path) = match opts.config_path {
        // normal production case
        None => (AgentConfig::default(), "default".to_string()),
        // development overrides
        Some(config_path) => (
            AgentConfig::load_from(&config_path).wrap_err_with(|| {
                format!(
                    "error loading agent configuration from {}",
                    config_path.display()
                )
            })?,
            config_path.display().to_string(),
        ),
    };

    let carbide_client_config = Arc::new(
        CarbideClientConfig::new(
            agent.forge_system.root_ca.clone(),
            Some(ClientCert {
                cert_path: agent.forge_system.client_cert.clone(),
                key_path: agent.forge_system.client_key.clone(),
            }),
        )
        .use_mgmt_vrf()?,
    );

    let forge_api = agent.forge_system.api_server;

    let machine_id = DPU_ID.parse()?;

    // Initialize the test metric meter
    info!("Initializing test meter");
    let test_meter = TestMeter::default();
    let metrics_states = NetworkMonitorMetricsState::initialize(test_meter.meter(), machine_id);

    // Initialize network monitor
    let forge_api_clone = forge_api.clone();
    let carbide_client_config_clone = Arc::clone(&carbide_client_config);
    let cancellation = CancellationToken::new();
    let monitor_cancellation = cancellation.clone();

    info!("Initializing network monitor");
    let mut network_monitor = NetworkMonitor::new(
        machine_id,
        Some(metrics_states.clone()),
        Arc::new(MockPinger),
    );

    info!("Starting network monitor");
    let mut monitor_handle = tokio::spawn(async move {
        network_monitor
            .run(
                &forge_api_clone,
                carbide_client_config_clone,
                &monitor_cancellation,
            )
            .await
    });

    // For this one-peer cycle, loss is recorded after the latency sample, so
    // seeing it means both values checked by `verify_metrics` are present.
    let metrics_ready = timeout(METRICS_TIMEOUT, async {
        while test_meter.formatted_metrics(LOSS_SUM_METRIC).is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .or_else(|error| {
        // The last polling sleep can span the deadline after metrics arrive.
        if test_meter.formatted_metrics(LOSS_SUM_METRIC).is_empty() {
            Err(error)
        } else {
            Ok(())
        }
    })
    .wrap_err_with(|| {
        format!(
            "timed out waiting for network monitor metrics: {}",
            test_meter.export_metrics()
        )
    })
    .inspect_err(|error| eprintln!("{error:?}"));

    // Finish the monitor before its API server, even when metrics never arrive.
    info!("Sending close signal");
    cancellation.cancel();
    let monitor_result = timeout(SHUTDOWN_TIMEOUT, &mut monitor_handle).await;
    if monitor_result.is_err() {
        monitor_handle.abort();
        if let Err(error) = monitor_handle.await
            && !error.is_cancelled()
        {
            return Err(error).wrap_err("network monitor task failed");
        }
    }
    monitor_result
        .wrap_err("timed out stopping the network monitor")?
        .wrap_err("network monitor task failed")?;
    metrics_ready?;

    Ok(Some(test_meter))
}

#[test]
fn test_network_monitor_loop_interval() -> Result<()> {
    let monitor = NetworkMonitor::new(DPU_ID.parse()?, None, Arc::new(MockPinger));
    carbide_test_support::value_scenarios!(run = |seconds| {
        monitor.set_loop_interval(&Duration::from_secs(seconds))
    };
        "minimum interval" { 0 => Duration::from_secs(30), }
        "exact boundary" { 30 => Duration::from_secs(30), }
        "round up" { 31 => Duration::from_secs(60), }
    );
    Ok(())
}

async fn handle_up() -> &'static str {
    "OK"
}

async fn handle_get_dpu_info_list(
    AxumState(state): AxumState<Arc<Mutex<State>>>,
) -> impl axum::response::IntoResponse {
    {
        state
            .lock()
            .await
            .num_get_dpu_ips
            .fetch_add(1, Ordering::SeqCst);
    }
    common::respond(rpc::GetDpuInfoListResponse {
        dpu_list: vec![
            rpc::DpuInfo {
                id: DPU_ID.to_string(),
                loopback_ip: "172.20.0.119".to_string(),
                observed_status: None,
            },
            rpc::DpuInfo {
                id: DEST_DPU_ID.to_string(),
                loopback_ip: "172.20.0.200".to_string(),
                observed_status: None,
            },
        ],
    })
}

async fn handle_version() -> impl IntoResponse {
    common::respond(rpc::BuildInfo::default())
}

async fn handler(uri: Uri) -> impl IntoResponse {
    tracing::debug!(?uri, "General request handler received request");
    StatusCode::NOT_FOUND
}

fn verify_metrics(test_meter: &TestMeter) {
    let attribute = format!("{{dest_dpu_id=\"{DEST_DPU_ID}\",source_dpu_id=\"{DPU_ID}\"}}");

    let expected_network_latency_count = format!("{attribute} 1");
    let expected_network_loss_percentage_sum = format!("{attribute} 0.8");

    // Verify network_latency_count
    match test_meter.formatted_metric("forge_dpu_agent_network_latency_milliseconds_count") {
        Some(network_latency_count) => {
            assert_eq!(
                network_latency_count, expected_network_latency_count,
                "forge_dpu_agent_network_latency_milliseconds_count does not match"
            );
        }
        None => panic!("forge_dpu_agent_network_latency_milliseconds_count metric not found"),
    }

    // Verify network_loss_percentage_sum
    match test_meter.formatted_metric(LOSS_SUM_METRIC) {
        Some(network_loss_percentage_sum) => {
            assert_eq!(
                network_loss_percentage_sum, expected_network_loss_percentage_sum,
                "{LOSS_SUM_METRIC} does not match"
            );
        }
        None => panic!("{LOSS_SUM_METRIC} metric not found"),
    }
}

struct TestMeter {
    meter: Meter,
    _meter_provider: metrics::SdkMeterProvider,
    registry: prometheus::Registry,
}

impl TestMeter {
    /// Returns the latest accumulated metrics in prometheus format
    fn export_metrics(&self) -> String {
        let mut buffer = vec![];
        let encoder = TextEncoder::new();
        let metric_families = self.registry.gather();
        encoder.encode(&metric_families, &mut buffer).unwrap();
        String::from_utf8(buffer).unwrap()
    }

    fn meter(&self) -> Meter {
        self.meter.clone()
    }

    /// Returns the value of a single metric with a given name
    fn formatted_metric(&self, metric_name: &str) -> Option<String> {
        let mut metrics = self.formatted_metrics(metric_name);
        match metrics.len() {
            0 => None,
            1 => metrics.pop(),
            n => panic!(
                "Expected to find a single metric with name \"{metric_name}\", but found {n}. Full metrics:\n{metrics:?}"
            ),
        }
    }

    /// Returns the value of multiple metrics with the given name
    /// This can be used if the metric is duplicated due to attributes
    fn formatted_metrics(&self, metric_name: &str) -> Vec<String> {
        let formatted = self.export_metrics();
        let mut result = Vec::new();
        for line in formatted.lines() {
            // Metrics look like "metric_name $value" if without attributes
            // and "metric_name{$attrs} value" if with attributes
            if !line.starts_with(metric_name) {
                continue;
            }
            let line = line.trim_start_matches(metric_name);
            if line.starts_with('{') {
                result.push(line.to_string());
            } else {
                result.push(line.strip_prefix(' ').unwrap_or(line).to_string());
            }
        }
        result.sort();
        result
    }
}

impl Default for TestMeter {
    /// Builds an OpenTelemetry `Meter` for unit-testing purposes
    fn default() -> Self {
        // Note: This configures metrics bucket between 5.0 and 10000.0, which are best suited
        // for tracking milliseconds
        // See https://github.com/open-telemetry/opentelemetry-rust/blob/495330f63576cfaec2d48946928f3dc3332ba058/opentelemetry-sdk/src/metrics/reader.rs#L155-L158
        let prometheus_registry = prometheus::Registry::new();
        let metrics_exporter = opentelemetry_prometheus::exporter()
            .with_registry(prometheus_registry.clone())
            .without_scope_info()
            .without_target_info()
            .build()
            .unwrap();
        let view = carbide_metrics_utils::new_view(
            "*_network_*", // Match all instruments with "network" in their name
            None,
            metrics::Aggregation::ExplicitBucketHistogram {
                boundaries: vec![0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0],
                record_min_max: true,
            },
        )
        .ok();
        let meter_provider = match view {
            Some(metric_view) => metrics::SdkMeterProvider::builder()
                .with_reader(metrics_exporter)
                .with_view(metric_view)
                .build(),
            None => metrics::SdkMeterProvider::builder()
                .with_reader(metrics_exporter)
                .build(),
        };

        let meter = meter_provider.meter("dpu-agent");

        TestMeter {
            // For some reason, letting the SdkMeterProvider go out of scope
            // shuts down the reader associated with the Meter that we created
            // from it. Make sure it stays around for the lifetime of the Meter.
            _meter_provider: meter_provider,
            meter,
            registry: prometheus_registry,
        }
    }
}

struct MockPinger;
#[async_trait]
impl Ping for MockPinger {
    async fn ping_dpu(
        &self,
        dpu_info: DpuInfo,
        _interface: IpAddr,
    ) -> Result<DpuPingResult, (NetworkMonitorError, eyre::Report)> {
        info!(%dpu_info, "Received ping request");
        let ping_result = DpuPingResult {
            dpu_info,
            success_count: 1,
            average_latency: Some(Duration::from_millis(1)),
        };

        Ok(ping_result)
    }
}
