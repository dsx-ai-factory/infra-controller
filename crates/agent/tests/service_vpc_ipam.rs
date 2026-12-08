// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rpc::agent_local::agent_local_server::{AgentLocal, AgentLocalServer};
use rpc::agent_local::{
    GetNodeTokenRequest, GetNodeTokenResponse, GetServiceVpcReservationRequest,
    GetServiceVpcReservationResponse,
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status};

/// Counts reservation RPCs and rejects unknown MACs so process tests detect retries and error loss.
struct Reservations {
    calls: Arc<AtomicUsize>,
}

#[tonic::async_trait]
impl AgentLocal for Reservations {
    /// Rejects token requests so the executable must use the reservation RPC.
    ///
    /// # Arguments
    /// * `self` - Call counter is unused because this fake rejects token requests.
    /// * `_request` - Unused token request because this fake serves only reservations.
    async fn get_node_token(
        &self,
        _request: Request<GetNodeTokenRequest>,
    ) -> Result<Response<GetNodeTokenResponse>, Status> {
        Err(Status::unimplemented("reservation-only test service"))
    }

    /// Returns the registered reservation and counts calls to protect the single-lookup contract.
    ///
    /// # Arguments
    /// * `self` - Call counter updated for every reservation lookup.
    /// * `request` - MAC supplied through the executable's CNI_ARGS environment variable.
    async fn get_service_vpc_reservation(
        &self,
        request: Request<GetServiceVpcReservationRequest>,
    ) -> Result<Response<GetServiceVpcReservationResponse>, Status> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // Distinguish an unknown registration from transport failure in the executable's error JSON.
        if request.into_inner().mac_address != "02:00:00:00:00:01" {
            return Err(Status::not_found("reservation not yet available"));
        }
        Ok(Response::new(GetServiceVpcReservationResponse {
            address: "2001:db8:42::11/127".to_string(),
            gateway: "2001:db8:42::10".to_string(),
        }))
    }
}

/// Binds the socket before returning so process failures cannot be caused by server startup races.
///
/// # Arguments
/// * `socket` - Temporary Unix socket selected by the CNI configuration.
/// * `calls` - Counter observed after the child exits to detect duplicate reservation RPCs.
fn serve_reservations(socket: &Path, calls: Arc<AtomicUsize>) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::UnixListener::bind(socket).expect("bind reservation socket");
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(AgentLocalServer::new(Reservations { calls }))
            .serve_with_incoming(UnixListenerStream::new(listener))
            .await
            .expect("reservation server");
    })
}

/// Invokes the CNI process interface and bounds completion so child failures stay diagnosable.
///
/// # Arguments
/// * `command` - CNI operation selected through CNI_COMMAND.
/// * `arguments` - Registered or unknown interface identity selected through CNI_ARGS.
/// * `input` - Network configuration written to stdin before EOF permits ADD to run.
async fn invoke(command: &str, arguments: &str, input: &[u8]) -> Output {
    // Supply the same environment and standard streams used by a delegated CNI invocation.
    let mut child = Command::new(env!("CARGO_BIN_EXE_nico-service-vpc-ipam"))
        .env("CNI_COMMAND", command)
        .env("CNI_ARGS", arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("start IPAM executable");

    // Close stdin after publishing the configuration because ADD reads until EOF.
    let mut stdin = child.stdin.take().expect("child stdin");
    stdin
        .write_all(input)
        .await
        .expect("write CNI configuration");
    drop(stdin);

    tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("IPAM process completion")
        .expect("IPAM process output")
}

/// Returns only CNI result JSON and queries once when ADD receives its MAC and configuration
/// through the process interface, protecting delegated CNI invocation from stream or environment regressions.
#[tokio::test]
async fn add_process_reads_runtime_input_and_emits_one_reservation() {
    // Bind the test service before launching the child with its socket in stdin configuration.
    let directory = tempfile::tempdir().expect("socket directory");
    let socket = directory.path().join("agent.sock");
    let calls = Arc::new(AtomicUsize::new(0));
    let server = serve_reservations(&socket, calls.clone());
    let input = serde_json::to_vec(&json!({
        "cniVersion": "0.4.0",
        "ipam": { "agentSocket": socket },
    }))
    .expect("CNI configuration");

    // Exercise environment selection, stdin decoding, stdout serialization, and the success exit together.
    let output = invoke("ADD", "IgnoreUnknown=1;MAC=02:00:00:00:00:01", &input).await;
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).expect("only CNI JSON on stdout");
    assert_eq!(
        result,
        json!({
            "cniVersion": "0.4.0",
            "ips": [{ "version": "6", "address": "2001:db8:42::11/127", "gateway": "2001:db8:42::10" }],
            "routes": [{ "dst": "::/0", "gw": "2001:db8:42::10" }],
        })
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}

/// Succeeds without output when CHECK reads a matching prevResult from stdin, protecting the
/// executable's CHECK configuration handling from regressions that direct run calls cannot detect.
#[tokio::test]
async fn check_process_reads_previous_result_and_emits_no_output() {
    // Bind the reservation service before supplying its socket to the executable.
    let directory = tempfile::tempdir().expect("socket directory");
    let socket = directory.path().join("agent.sock");
    let calls = Arc::new(AtomicUsize::new(0));
    let server = serve_reservations(&socket, calls.clone());

    // Match the current reservation in prevResult; the other fields provide a valid CNI request.
    let input = serde_json::to_vec(&json!({
        "cniVersion": "0.4.0",
        "ipam": { "agentSocket": socket },
        "prevResult": {
            "cniVersion": "0.4.0",
            "ips": [{ "version": "6", "address": "2001:db8:42::11/127", "gateway": "2001:db8:42::10" }],
        },
    }))
    .expect("CHECK configuration");

    // Exercise CHECK through main so configuration must arrive through the child's stdin.
    let output = invoke("CHECK", "MAC=02:00:00:00:00:01", &input).await;

    // Require one lookup and no result JSON because successful CHECK only validates the prior address.
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}

/// Returns code 1 for incompatible ADD and CHECK versions so runtimes can distinguish version
/// negotiation from plugin-specific failures while retaining the supported-version diagnostic.
#[tokio::test]
async fn incompatible_versions_report_the_cni_version_error_code() {
    // Select an unsupported version; a private missing socket isolates any accidental lookup.
    let directory = tempfile::tempdir().expect("socket directory");
    let input = serde_json::to_vec(&json!({
        "cniVersion": "1.0.0", // Exercise rejection against the executable's advertised 0.4.0.
        "ipam": { "agentSocket": directory.path().join("missing.sock") },
    }))
    .expect("CNI configuration");

    for command in [
        // ADD must report version rejection before requiring its registered MAC.
        "ADD",
        // CHECK must retain version rejection before its MAC and prevResult requirements.
        "CHECK",
    ] {
        // Exercise the actual error output with MAC and prevResult deliberately absent.
        let output = invoke(command, "", &input).await;

        // Preserve the failed exit and diagnostic while selecting the standard numeric error code.
        assert!(!output.status.success(), "{command}: {output:?}");
        let error: Value =
            serde_json::from_slice(&output.stdout).expect("only CNI error JSON on stdout");
        assert_eq!(
            error,
            json!({
                "cniVersion": "0.4.0",
                "code": 1,
                "msg": "service-VPC IPAM failed",
                "details": "supported CNI version is 0.4.0",
            }),
            "{command}"
        );
    }
}

/// Reports reservation, connection, and unsupported-command failures as CNI error JSON with a failed
/// exit so the runtime can retry ADD or diagnose a rejected invocation without treating it as success.
#[tokio::test]
async fn process_failures_emit_cni_error_json() {
    // Keep one transport available so missing reservations remain distinct from an absent agent socket.
    let directory = tempfile::tempdir().expect("socket directory");
    let socket = directory.path().join("agent.sock");
    let missing_socket = directory.path().join("missing.sock");
    let calls = Arc::new(AtomicUsize::new(0));
    let server = serve_reservations(&socket, calls.clone());

    for (scenario, command, arguments, agent_socket, expected_detail) in [
        // A reachable agent must preserve its NotFound detail when the registered reservation is absent.
        (
            "missing reservation",
            "ADD",
            "MAC=02:00:00:00:00:02",
            &socket,
            "reservation not yet available",
        ),
        // Agent downtime must report connection failure rather than an empty successful ADD result.
        (
            "missing agent socket",
            "ADD",
            "MAC=02:00:00:00:00:01",
            &missing_socket,
            "transport error",
        ),
        // Early command rejection must use the same error JSON contract before requiring configuration or MAC.
        (
            "unsupported command",
            "UNSUPPORTED",
            "",
            &missing_socket,
            "unsupported CNI command \"UNSUPPORTED\"",
        ),
    ] {
        // Supply configuration only to ADD because unsupported commands reject before reading stdin.
        let input = if command == "ADD" {
            serde_json::to_vec(&json!({
                "cniVersion": "0.4.0",
                "ipam": { "agentSocket": agent_socket },
            }))
            .expect("CNI configuration")
        } else {
            Vec::new()
        };
        let output = invoke(command, arguments, &input).await;

        // Require failed exit and the originating error in CNI JSON, not an arbitrary run() failure.
        assert!(!output.status.success(), "{scenario}: {output:?}");
        let error: Value =
            serde_json::from_slice(&output.stdout).expect("only CNI error JSON on stdout");
        assert_eq!(error["cniVersion"], "0.4.0", "{scenario}");
        assert_eq!(error["code"], 100, "{scenario}");
        assert_eq!(error["msg"], "service-VPC IPAM failed", "{scenario}");
        let details = error["details"].as_str().expect("error details");
        assert!(details.contains(expected_detail), "{scenario}: {error}");
        // Require socket context for ADD because unsupported commands reject before lookup.
        if command == "ADD" {
            assert!(
                details.starts_with(&format!(
                    "looking up service-VPC reservation through AgentLocal socket {}",
                    agent_socket.display()
                )),
                "{scenario}: {error}"
            );
        }
    }

    // Only the missing-reservation case may reach the available agent, and it must query once.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}

/// Emits VERSION JSON or an empty DEL result without an agent so non-allocating commands retain
/// their process output contract during agent downtime even when the caller keeps stdin open.
#[tokio::test]
async fn non_allocating_process_commands_work_without_agent() {
    for (command, expected) in [
        // Discovery must report its supported version without reading network configuration.
        (
            "VERSION",
            Some(json!({
                "cniVersion": "0.4.0",
                "supportedVersions": ["0.4.0"],
            })),
        ),
        // Teardown must exit successfully without printing an ADD result or contacting AgentLocal.
        ("DEL", None),
    ] {
        // Keep stdin open until exit so a read-to-EOF regression cannot satisfy this test.
        let mut child = Command::new(env!("CARGO_BIN_EXE_nico-service-vpc-ipam"))
            .env("CNI_COMMAND", command)
            .env("CNI_ARGS", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start IPAM executable");
        let stdin = child.stdin.take().expect("child stdin");

        // Observe completion before closing the pipe because DEL and VERSION must ignore stdin.
        let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
            .await
            .expect("IPAM completion with stdin open")
            .expect("IPAM process output");
        drop(stdin);

        // Preserve each command's success and stdout contract independently of configuration input.
        assert!(output.status.success(), "{command}: {output:?}");
        match expected {
            Some(expected) => assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).expect("CNI VERSION JSON"),
                expected,
                "{command}"
            ),
            None => assert!(output.stdout.is_empty(), "{command}: {output:?}"),
        }
    }
}
