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

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use carbide_host_support::agent_config::AgentConfig;
use carbide_host_support::run_control::RunControl;
use carbide_instrument::testing::{capture_logs, capture_logs_async};
use rpc::carbide_tls_client::CarbideClientConfig;
use rpc::forge;
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::common;
use crate::periodic_config_fetcher::{
    LinuxConfigSource, PeriodicConfigFetcher, PeriodicConfigFetcherConfig,
};

const FETCH_INTERVAL: Duration = Duration::from_millis(100);
const SLOW_RESPONSE: Duration = Duration::from_millis(300);
const HOST_INTERFACE_ID: &str = "f377ed72-d912-4879-958a-8d1f82a50d62";
const HOST_ID: &str = "fm100ht6n80e7do39u8gmt7cvhm89pb32st9ngevgdolu542l1nfa4an0rg";

/// Selects one fetched reservation response so socket tests can distinguish retention from withdrawal.
#[derive(Clone, Copy)]
enum ReservationResponse {
    /// Supplies a link while retaining the complete service-network fixture.
    Link(&'static str),
    /// Corrupts a host address while retaining a valid replacement service link.
    MalformedHostAddress(&'static str),
    /// Fails the RPC without returning another network configuration.
    Error(tonic::Code),
    /// Removes the endpoint while retaining the fixed-slot inventory.
    Withdrawn,
}

struct FetchState {
    requests: mpsc::Sender<Instant>,
    request_count: AtomicUsize,
    failed_requests: Vec<usize>,
    invalid_metadata_requests: Vec<usize>,
    invalid_service_requests: Vec<usize>,
    include_service_networking: bool,
    third_response_gate: Option<Arc<Notify>>,
    // Wait for each scripted reply so the next request proves the previous fetch was processed.
    reservation_responses: Option<Mutex<mpsc::Receiver<ReservationResponse>>>,
}

#[test]
fn config_fetch_waits_after_success_failure_and_slow_response() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut failure_gap = None;
    // The thread-scoped capture includes background tasks polled by this
    // runtime, without changing the process-wide tracing subscriber.
    let logs = capture_logs(|| {
        failure_gap = Some(runtime.block_on(async {
            let (requests, mut request_times) = mpsc::channel(4);
            let third_response_gate = Arc::new(Notify::new());
            let state = Arc::new(FetchState {
                requests,
                request_count: AtomicUsize::new(0),
                failed_requests: vec![2],
                invalid_metadata_requests: vec![],
                invalid_service_requests: vec![],
                include_service_networking: false,
                third_response_gate: Some(third_response_gate.clone()),
                reservation_responses: None,
            });
            let (address, server) = run_server(state).await;
            let mut fetch_tasks = JoinSet::new();
            let fetcher = PeriodicConfigFetcher::new(
                fetcher_config(address, FETCH_INTERVAL),
                carbide_instrument::Instrumentation::noop(),
                &RunControl::default(),
                &mut fetch_tasks,
            )
            .await;
            let reader = fetcher.reader();
            assert_eq!(
                reader.net_conf_read().unwrap().managed_host_config_version,
                "initial"
            );
            let first = request_times
                .try_recv()
                .expect("initial fetch completed before new returned");

            // The next RPC fails. It still waits after startup and leaves the last
            // successful configuration available until a later fetch recovers.
            let second = next_request(&mut request_times).await;
            assert!(second - first >= FETCH_INTERVAL);
            let third = next_request(&mut request_times).await;
            assert!(third - second >= FETCH_INTERVAL);
            // Request three cannot begin until the failure was processed. Hold its
            // response so it cannot replace either cached value before this check.
            assert_eq!(
                reader.net_conf_read().unwrap().managed_host_config_version,
                "initial"
            );
            assert_eq!(
                reader
                    .meta_data_conf_reader()
                    .unwrap()
                    .instance_name
                    .as_deref(),
                Some("initial")
            );
            third_response_gate.notify_one();

            // This response takes longer than the interval. Wait again after it
            // completes instead of issuing a request to catch up with missed ticks.
            let fourth = next_request(&mut request_times).await;
            assert!(fourth - third >= SLOW_RESPONSE + FETCH_INTERVAL);
            assert_eq!(
                reader.net_conf_read().unwrap().managed_host_config_version,
                "recovered"
            );
            assert_eq!(
                reader
                    .meta_data_conf_reader()
                    .unwrap()
                    .instance_name
                    .as_deref(),
                Some("recovered")
            );

            drop(fetcher);
            assert!(
                tokio::time::timeout(FETCH_INTERVAL * 3, request_times.recv())
                    .await
                    .is_err(),
                "dropping the fetcher must stop recurring requests"
            );
            server.abort();
            server.await.expect_err("mock server was aborted");
            third - second
        }));
    });
    let failed = logs
        .iter()
        .find(|log| log.field("event_name") == Some("dpu_agent_config_fetch_failed"))
        .expect("the injected fetch failure was recorded");
    let delay: f64 = failed
        .field("retry_interval_seconds")
        .unwrap()
        .parse()
        .unwrap();
    assert!((0.1..=0.11).contains(&delay), "sampled retry wait: {delay}");
    assert!(failure_gap.unwrap().as_secs_f64() >= delay);
}

/// Verifies an invalid service `link_prefix` preserves the accepted cached response until a valid
/// retry arrives, protecting DHCP and HBN consumers from an invalid point-to-point link.
#[tokio::test]
async fn malformed_service_response_preserves_last_accepted_configuration() {
    // Serve a valid response, one malformed retry, then a gated recovery response.
    let (requests, mut request_times) = mpsc::channel(4);
    let third_response_gate = Arc::new(Notify::new());
    let state = Arc::new(FetchState {
        requests,
        request_count: AtomicUsize::new(0),
        failed_requests: vec![],
        invalid_metadata_requests: vec![],
        invalid_service_requests: vec![2], // Corrupt only the second response's service link.
        include_service_networking: true,
        third_response_gate: Some(third_response_gate.clone()),
        reservation_responses: None,
    });
    let (address, server) = run_server(state).await;

    // Accept the first valid service response before the second malformed response.
    let mut fetch_tasks = JoinSet::new();
    let fetcher = PeriodicConfigFetcher::new(
        fetcher_config(address, FETCH_INTERVAL),
        carbide_instrument::Instrumentation::noop(),
        &RunControl::default(),
        &mut fetch_tasks,
    )
    .await;
    let reader = fetcher.reader();
    request_times
        .try_recv()
        .expect("initial service response completed");
    assert_eq!(
        reader.net_conf_read().unwrap().service_interfaces[0].link_prefix,
        "192.0.2.10/31"
    );

    // Request three starts only after request two is rejected, then waits so it cannot repair the cache yet.
    next_request(&mut request_times).await;
    next_request(&mut request_times).await;

    // The accepted configuration version and service link survive the malformed response.
    let retained = reader.net_conf_read().unwrap();
    assert_eq!(retained.managed_host_config_version, "initial");
    assert_eq!(retained.service_interfaces[0].link_prefix, "192.0.2.10/31");

    // Release the valid retry and wait for the next interval to prove cache replacement recovered.
    third_response_gate.notify_one();
    next_request(&mut request_times).await;
    let recovered = reader.net_conf_read().unwrap();
    assert_eq!(recovered.managed_host_config_version, "recovered");
    assert_eq!(recovered.service_interfaces[0].link_prefix, "192.0.2.10/31");

    drop(fetcher);
    server.abort();
    server.await.expect_err("mock server was aborted");
}

/// Keeps AgentLocal reservations aligned with accepted fetches so CNI sees retention, withdrawal,
/// and reservation replacement through the production Unix-socket service.
/// Checks `InstanceMetadata` separately because RPC and network-validation failures preserve both caches.
/// Metadata-conversion failures publish the new network configuration while retaining accepted metadata
/// until a later successful conversion.
#[tokio::test]
async fn reservation_socket_follows_accepted_fetches() {
    use rpc::agent_local::GetServiceVpcReservationRequest;
    use rpc::agent_local::agent_local_client::AgentLocalClient;
    use rpc::node_jwt::NodeJwtMinter;
    use rpc::node_token_socket::connect_uds;

    // Reuse the service fixture and script replies independently of the fetch interval.
    let (requests, mut request_times) = mpsc::channel(4);
    let (responses, response_queue) = mpsc::channel(1);
    let state = Arc::new(FetchState {
        requests,
        request_count: AtomicUsize::new(0),
        failed_requests: vec![],
        // Corrupt metadata on the response after the malformed service link.
        invalid_metadata_requests: vec![3],
        invalid_service_requests: vec![],
        include_service_networking: true,
        third_response_gate: None,
        reservation_responses: Some(Mutex::new(response_queue)),
    });
    let (address, server) = run_server(state).await;
    let config = fetcher_config(address, FETCH_INTERVAL);
    let directory = tempfile::tempdir().expect("agent socket directory");
    let socket = directory.path().join("run").join("agent.sock");
    let socket_path = socket.to_string_lossy().into_owned();
    let local_api = tokio::spawn({
        let network_config = config.network_config.clone();
        let socket_path = socket_path.clone();
        async move {
            crate::local_api::serve(
                NodeJwtMinter::new(
                    concat!(env!("CARGO_MANIFEST_DIR"), "/test-certs/tls.crt").to_string(),
                    concat!(env!("CARGO_MANIFEST_DIR"), "/test-certs/tls.key").to_string(),
                ),
                &socket_path,
                network_config,
            )
            .await
        }
    });

    // Connect to the real server before fetching so startup absence is observed over gRPC.
    let mut client = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(channel) = connect_uds(&socket_path).await {
                break AgentLocalClient::new(channel);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("agent local API startup");
    let lookup = GetServiceVpcReservationRequest {
        mac_address: "02:00:00:00:00:01".to_string(),
    };
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(5),
            client.get_service_vpc_reservation(lookup.clone()),
        )
        .await
        .expect("startup reservation lookup must finish before fetching configuration")
        .expect_err("configuration not fetched")
        .code(),
        tonic::Code::Unavailable
    );

    // Accept the first IPv6 response through the fetcher instead of publishing a snapshot by hand.
    responses
        .send(ReservationResponse::Link("2001:db8:42::10/127"))
        .await
        .expect("initial reservation response");
    let mut fetch_tasks = JoinSet::new();
    let fetcher = PeriodicConfigFetcher::new(
        config,
        carbide_instrument::Instrumentation::noop(),
        &RunControl::default(),
        &mut fetch_tasks,
    )
    .await;
    let reader = fetcher.reader();
    request_times
        .try_recv()
        .expect("initial reservation fetch completed");
    let expected = rpc::agent_local::GetServiceVpcReservationResponse {
        address: "2001:db8:42::11/127".to_string(),
        gateway: "2001:db8:42::10".to_string(),
    };
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(5),
            client.get_service_vpc_reservation(lookup.clone()),
        )
        .await
        .expect("accepted reservation lookup must finish")
        .expect("accepted reservation")
        .into_inner(),
        expected
    );
    assert_eq!(
        reader
            .meta_data_conf_reader()
            .expect("initial metadata accepted")
            .instance_name
            .as_deref(),
        Some("initial")
    );

    // Compare the changed link's service address and HBN peer separately from metadata retention.
    let replacement = rpc::agent_local::GetServiceVpcReservationResponse {
        address: "2001:db8:42::13/127".to_string(),
        gateway: "2001:db8:42::12".to_string(),
    };

    // Hold each following request until its reply is chosen; the next request proves processing finished.
    next_request(&mut request_times).await;
    for (scenario, response, reservation, instance_name) in [
        // Reject an invalid /127 replacement without erasing the previously usable reservation.
        (
            "invalid service link",
            ReservationResponse::Link("2001:db8:42::10/126"),
            Ok(expected.clone()),
            "initial",
        ),
        // Keep the new reservation usable when only metadata conversion fails, retaining the older metadata.
        (
            "metadata conversion failure",
            ReservationResponse::Link("2001:db8:42::12/127"),
            Ok(replacement.clone()),
            "initial",
        ),
        // Reject malformed host addresses before publishing a valid changed /127 or newer metadata.
        (
            "host address normalization failure",
            ReservationResponse::MalformedHostAddress("2001:db8:42::14/127"),
            Ok(replacement.clone()),
            "initial",
        ),
        // Preserve the accepted endpoint when Core temporarily cannot serve network configuration.
        (
            "transient fetch failure",
            ReservationResponse::Error(tonic::Code::Unavailable),
            Ok(replacement.clone()),
            "initial",
        ),
        // Remove the MAC and replace the older metadata when a valid withdrawal response converts successfully.
        (
            "accepted endpoint withdrawal",
            ReservationResponse::Withdrawn,
            Err(tonic::Code::NotFound),
            "recovered",
        ),
        // Accept a replacement reservation so the following fetch failure must retain it.
        (
            "accepted replacement reservation",
            ReservationResponse::Link("2001:db8:42::12/127"),
            Ok(replacement.clone()),
            "recovered",
        ),
        // Preserve accepted configuration because NotFound can describe a missing Core dependency.
        (
            "Core configuration lookup not found",
            ReservationResponse::Error(tonic::Code::NotFound),
            Ok(replacement),
            "recovered",
        ),
    ] {
        responses.send(response).await.expect(scenario);
        next_request(&mut request_times).await;
        let actual = tokio::time::timeout(
            Duration::from_secs(5),
            client.get_service_vpc_reservation(lookup.clone()),
        )
        .await
        .expect(scenario)
        .map(tonic::Response::into_inner)
        .map_err(|status| status.code());
        assert_eq!(actual, reservation, "{scenario}");

        // Check metadata separately because AgentLocal reads only the network-configuration cache.
        assert_eq!(
            reader
                .meta_data_conf_reader()
                .expect(scenario)
                .instance_name
                .as_deref(),
            Some(instance_name),
            "{scenario}"
        );
    }

    // Cancel future fetches and release the blocked fetch with an error so cleanup cannot publish
    // another accepted response.
    drop(fetcher);
    responses
        .send(ReservationResponse::Error(tonic::Code::Unavailable))
        .await
        .expect("release canceled fetch");
    local_api.abort();
    server.abort();
    local_api.await.expect_err("local API server aborted");
    server.await.expect_err("Core test server aborted");
}

#[tokio::test]
async fn dropping_config_fetcher_releases_state_before_next_interval() {
    let (requests, _request_times) = mpsc::channel(4);
    let state = Arc::new(FetchState {
        requests,
        request_count: AtomicUsize::new(0),
        failed_requests: vec![],
        invalid_metadata_requests: vec![],
        invalid_service_requests: vec![],
        include_service_networking: false,
        third_response_gate: None,
        reservation_responses: None,
    });
    let (address, server) = run_server(state).await;
    let config = fetcher_config(address, Duration::from_secs(30));
    let source = Arc::downgrade(&config.source);
    let mut fetch_tasks = JoinSet::new();
    let fetcher = PeriodicConfigFetcher::new(
        config,
        carbide_instrument::Instrumentation::noop(),
        &RunControl::default(),
        &mut fetch_tasks,
    )
    .await;
    // Allow the background task to enter its first wait. Keep no reader, which
    // would independently retain the shared state after the owner is dropped.
    tokio::task::yield_now().await;
    drop(fetcher);

    tokio::time::timeout(Duration::from_secs(5), async {
        while source.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropping the fetcher must release its state without waiting for the interval");
    server.abort();
    server.await.expect_err("mock server was aborted");
}

#[tokio::test]
async fn failed_initial_fetch_retries_before_host_id_lookup_expires() {
    let (requests, _request_times) = mpsc::channel(4);
    let state = Arc::new(FetchState {
        requests,
        request_count: AtomicUsize::new(0),
        failed_requests: vec![1],
        invalid_metadata_requests: vec![],
        invalid_service_requests: vec![],
        include_service_networking: false,
        third_response_gate: None,
        reservation_responses: None,
    });
    let (address, server) = run_server(state.clone()).await;
    let config = fetcher_config(address, Duration::from_secs(30));
    let LinuxConfigSource {
        forge_api,
        carbide_client_config: client_config,
    } = fetcher_source(address);
    let agent_config = AgentConfig::default();
    assert!(agent_config.machine.interface_id.is_none());
    let mut fetch_tasks = JoinSet::new();
    let (fetcher, logs) = tokio::time::timeout(
        Duration::from_secs(5),
        capture_logs_async(PeriodicConfigFetcher::new(
            config,
            carbide_instrument::Instrumentation::noop(),
            &RunControl::default(),
            &mut fetch_tasks,
        )),
    )
    .await
    .expect("startup must not wait for the 30-second polling interval");
    let host_id = tokio::time::timeout(
        Duration::from_secs(5),
        crate::host_machine_id::get_host_machine_id_retry(
            &agent_config,
            &fetcher,
            client_config,
            &forge_api,
        ),
    )
    .await
    .expect("host lookup must not wait for the polling interval")
    .expect("the immediate background retry supplies the host interface");
    assert_eq!(host_id.to_string(), HOST_ID);
    assert_eq!(state.request_count.load(Ordering::Relaxed), 2);
    let failed = logs
        .iter()
        .find(|log| log.field("event_name") == Some("dpu_agent_config_fetch_failed"))
        .expect("initial failure was recorded");
    assert_eq!(failed.field("retry_interval_seconds"), Some("0"));
    drop(fetcher);
    server.abort();
    server.await.expect_err("mock server was aborted");
}

#[tokio::test]
async fn failed_startup_retry_returns_to_periodic_waits() {
    let (requests, mut request_times) = mpsc::channel(4);
    let state = Arc::new(FetchState {
        requests,
        request_count: AtomicUsize::new(0),
        failed_requests: vec![1, 2],
        invalid_metadata_requests: vec![],
        invalid_service_requests: vec![],
        include_service_networking: false,
        third_response_gate: None,
        reservation_responses: None,
    });
    let (address, server) = run_server(state).await;
    let mut fetch_tasks = JoinSet::new();
    let fetcher = PeriodicConfigFetcher::new(
        fetcher_config(address, FETCH_INTERVAL),
        carbide_instrument::Instrumentation::noop(),
        &RunControl::default(),
        &mut fetch_tasks,
    )
    .await;
    request_times.try_recv().expect("initial request completed");
    let retry = next_request(&mut request_times).await;
    let recurring = next_request(&mut request_times).await;
    assert!(
        recurring - retry >= FETCH_INTERVAL,
        "only the initial failure gets an immediate retry"
    );
    drop(fetcher);
    server.abort();
    server.await.expect_err("mock server was aborted");
}

#[test]
fn failed_initial_metadata_conversion_retries_once_before_periodic_waits() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut failure_gap = None;
    let logs = capture_logs(|| {
        failure_gap = Some(runtime.block_on(async {
            let (requests, mut request_times) = mpsc::channel(4);
            let third_response_gate = Arc::new(Notify::new());
            let state = Arc::new(FetchState {
                requests,
                request_count: AtomicUsize::new(0),
                failed_requests: vec![],
                invalid_metadata_requests: vec![1, 2],
                invalid_service_requests: vec![],
                include_service_networking: false,
                third_response_gate: Some(third_response_gate.clone()),
                reservation_responses: None,
            });
            let (address, server) = run_server(state).await;
            let mut fetch_tasks = JoinSet::new();
            let fetcher = PeriodicConfigFetcher::new(
                fetcher_config(address, FETCH_INTERVAL),
                carbide_instrument::Instrumentation::noop(),
                &RunControl::default(),
                &mut fetch_tasks,
            )
            .await;
            let reader = fetcher.reader();
            request_times.try_recv().expect("initial request completed");
            let retry = next_request(&mut request_times).await;
            let recurring = next_request(&mut request_times).await;
            assert!(recurring - retry >= FETCH_INTERVAL);

            // Hold recovery until the second conversion failure has been observed.
            // Network configuration remains available even when metadata is invalid.
            assert_eq!(
                reader.net_conf_read().unwrap().managed_host_config_version,
                "recovered"
            );
            assert!(reader.meta_data_conf_reader().is_none());
            third_response_gate.notify_one();
            next_request(&mut request_times).await;
            assert_eq!(
                reader
                    .meta_data_conf_reader()
                    .unwrap()
                    .instance_name
                    .as_deref(),
                Some("recovered")
            );

            drop(fetcher);
            server.abort();
            server.await.expect_err("mock server was aborted");
            recurring - retry
        }));
    });
    let failures = logs
        .iter()
        .filter(|log| log.field("event_name") == Some("dpu_agent_config_fetch_failed"))
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 2);
    assert!(failures.iter().all(|log| {
        log.field("error")
            .unwrap()
            .contains("failed to parse instance config_version")
    }));
    assert_eq!(failures[0].field("retry_interval_seconds"), Some("0"));
    let delay: f64 = failures[1]
        .field("retry_interval_seconds")
        .unwrap()
        .parse()
        .unwrap();
    assert!((0.1..=0.11).contains(&delay), "sampled retry wait: {delay}");
    assert!(failure_gap.unwrap().as_secs_f64() >= delay);
}

async fn next_request(requests: &mut mpsc::Receiver<Instant>) -> Instant {
    tokio::time::timeout(Duration::from_secs(10), requests.recv())
        .await
        .expect("config fetch did not resume")
        .expect("request observer closed")
}

async fn run_server(state: Arc<FetchState>) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let app = axum::Router::new()
        .route("/up", get(|| async { "OK" }))
        .route(
            rpc::service_path!("Version"),
            post(|| async { common::respond(forge::BuildInfo::default()) }),
        )
        .route(
            rpc::service_path!("GetManagedHostNetworkConfig"),
            post(fetch_config),
        )
        .route(
            rpc::service_path!("FindInterfaces"),
            post(|| async {
                common::respond(forge::InterfaceList {
                    interfaces: vec![forge::MachineInterface {
                        id: Some(HOST_INTERFACE_ID.parse().unwrap()),
                        machine_id: Some(HOST_ID.parse().unwrap()),
                        ..Default::default()
                    }],
                })
            }),
        )
        .with_state(state);
    common::run_grpc_server(app).await.unwrap()
}

fn fetcher_config(address: SocketAddr, interval: Duration) -> PeriodicConfigFetcherConfig {
    PeriodicConfigFetcherConfig {
        network_config: Arc::default(),
        config_fetch_interval: interval,
        machine_id: "fm100dsasb5dsh6e6ogogslpovne4rj82rp9jlf00qd7mcvmaadv85phk3g"
            .parse()
            .unwrap(),
        source: Arc::new(fetcher_source(address)),
    }
}

fn fetcher_source(address: SocketAddr) -> LinuxConfigSource {
    LinuxConfigSource {
        forge_api: format!("https://{address}"),
        carbide_client_config: Arc::new(CarbideClientConfig {
            root_ca_path: concat!(env!("CARGO_MANIFEST_DIR"), "/test-certs/tls.crt").into(),
            ..Default::default()
        }),
    }
}

#[allow(deprecated)]
async fn fetch_config(State(state): State<Arc<FetchState>>) -> axum::response::Response {
    let count = state.request_count.fetch_add(1, Ordering::Relaxed) + 1;
    state.requests.send(Instant::now()).await.unwrap();
    let reservation_response = if let Some(responses) = &state.reservation_responses {
        Some(
            responses
                .lock()
                .await
                .recv()
                .await
                .expect("scripted reservation response"),
        )
    } else {
        None
    };
    if let Some(ReservationResponse::Error(code)) = reservation_response {
        let status = (code as i32).to_string();
        return (
            [
                ("content-type", "application/grpc"),
                ("grpc-status", status.as_str()),
                ("grpc-message", "injected%20reservation%20fetch%20failure"),
            ],
            "",
        )
            .into_response();
    }
    if state.failed_requests.contains(&count) {
        return (
            [
                ("content-type", "application/grpc"),
                ("grpc-status", "14"),
                ("grpc-message", "injected%20configuration%20failure"),
            ],
            "",
        )
            .into_response();
    }
    if count == 3
        && let Some(gate) = &state.third_response_gate
    {
        gate.notified().await;
        tokio::time::sleep(SLOW_RESPONSE).await;
    }
    let name = if count == 1 { "initial" } else { "recovered" };
    let mut response = forge::ManagedHostNetworkConfigResponse {
        managed_host_config_version: name.into(),
        host_interface_id: Some(HOST_INTERFACE_ID.into()),
        instance: Some(rpc::Instance {
            id: Some("9afaedd3-b36e-4603-a029-8b94a82b89a0".parse().unwrap()),
            metadata: Some(rpc::Metadata {
                name: name.into(),
                ..Default::default()
            }),
            config_version: if state.invalid_metadata_requests.contains(&count) {
                "invalid"
            } else {
                "V1-T1748645613333257"
            }
            .into(),
            network_config_version: "V1-T1748645613333257".into(),
            dpu_extension_service_version: "V1-T1748645613333257".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    // Match the host and service VPC fields to isolate the selected request's service-link change.
    if state.include_service_networking {
        let invalid_service = state.invalid_service_requests.contains(&count);
        response.network_virtualization_type = Some(forge::VpcVirtualizationType::Fnn.into());
        response.vpc_peer_vnis_authoritative = true;
        response.tenant_interfaces = vec![forge::FlatInterfaceConfig {
            function_type: forge::InterfaceFunctionType::Physical.into(),
            vpc_vni: 10_001,
            vpc_prefixes: vec!["192.0.2.0/24".to_string()],
            tenant_vrf_loopback_ip: Some("198.51.100.10".to_string()),
            vpc_routing_profile: Some(forge::RoutingProfile::default()),
            ..Default::default()
        }];
        response.service_vpc_slot_inventory = Some(forge::ServiceVpcSlotInventory {
            slots: vec![forge::ServiceVpcSlot {
                slot_index: 0,
                hbn_interface_name: "iface_svc_0".to_string(),
            }],
        });
        response.service_interfaces = vec![forge::ManagedHostServiceInterfaceConfig {
            service_id: "10000000-0000-0000-0000-000000000001".to_string(),
            attachment_id: Some(rpc::common::Uuid {
                value: "20000000-0000-0000-0000-000000000001".to_string(),
            }),
            interface_ordinal: 0,
            slot_index: 0,
            vpc_id: Some("30000000-0000-0000-0000-000000000001".parse().unwrap()),
            vpc_vni: 10_001,
            vpc_prefixes: vec!["192.0.2.0/24".to_string()],
            vpc_peer_prefixes: vec![],
            vpc_peer_vnis: vec![],
            vpc_routing_profile: Some(forge::RoutingProfile::default()),
            interface_routing_profile: None,
            network_security_group: None,
            mtu: Some(9_000),
            link_prefix: if invalid_service {
                "192.0.2.8/30".to_string() // Isolate the required /31 contract with an invalid link.
            } else {
                "192.0.2.10/31".to_string()
            },
            mac_address: "02:00:00:00:00:01".to_string(),
            internal_uuid: Some(rpc::common::Uuid {
                value: "40000000-0000-0000-0000-000000000001".to_string(),
            }),
            tenant_vrf_loopback_ip: Some("198.51.100.10".to_string()),
        }];
    }
    match reservation_response {
        // Keep host and service VPC prefixes equal while varying only the fetched service link.
        Some(
            ReservationResponse::Link(link_prefix)
            | ReservationResponse::MalformedHostAddress(link_prefix),
        ) => {
            let endpoint = &mut response.service_interfaces[0];
            endpoint.vpc_prefixes.push("2001:db8:42::/64".to_string());
            response.tenant_interfaces[0]
                .vpc_prefixes
                .clone_from(&endpoint.vpc_prefixes);
            endpoint.link_prefix = link_prefix.to_string();
        }
        // Accepted withdrawal retains inventory so it cannot be rejected as legacy omission.
        Some(ReservationResponse::Withdrawn) => response.service_interfaces.clear(),
        _ => {}
    }
    // Corrupt only the host IP so service-link validation cannot explain this response's rejection.
    if matches!(
        reservation_response,
        Some(ReservationResponse::MalformedHostAddress(_))
    ) {
        response.tenant_interfaces[0].addresses = vec![forge::InterfaceAddressConfig {
            address_family: forge::AddressFamily::V6.into(),
            ip: "not-an-ip".to_string(), // Reject this value during address normalization.
            interface_prefix: "2001:db8:42::1/128".to_string(),
            prefix: "2001:db8:42::/64".to_string(),
            ..Default::default()
        }];
    }
    common::respond(response).into_response()
}
