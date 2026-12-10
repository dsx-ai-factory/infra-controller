// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Delivers Core's static IPv6 service reservation to delegated OVS CNI IPAM.

#![cfg_attr(not(test), deny(dead_code_pub_in_binary))]

use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

use carbide_network::{StrictMacParseError, parse_strict_mac};
use eyre::WrapErr;
use ipnetwork::IpNetwork;
use mac_address::MacAddress;
use rpc::agent_local::GetServiceVpcReservationRequest;
use rpc::agent_local::agent_local_client::AgentLocalClient;
use rpc::node_token_socket::{DEFAULT_AGENT_LOCAL_SOCKET, connect_uds};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

const CNI_VERSION: &str = "0.4.0";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Distinguishes unsupported CNI versions so error output can use the standard version error code.
#[derive(Debug)]
struct UnsupportedCniVersion;

impl std::fmt::Display for UnsupportedCniVersion {
    /// Reports the supported version so callers can diagnose incompatible CNI configurations.
    ///
    /// # Arguments
    /// * `self` - Identifies the unsupported-version error without caller-supplied data.
    /// * `formatter` - Receives the supported-version diagnostic included in CNI error details.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "supported CNI version is {CNI_VERSION}")
    }
}

impl std::error::Error for UnsupportedCniVersion {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NetworkConfig {
    cni_version: String,
    ipam: IpamConfig,
    prev_result: Option<PreviousResult>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IpamConfig {
    agent_socket: Option<String>,
}

#[derive(Deserialize)]
struct PreviousResult {
    ips: Vec<PreviousAddress>,
}

#[derive(Deserialize)]
struct PreviousAddress {
    address: IpNetwork,
}

/// Returns the registered MAC without accepting ambiguous requests for different reservations.
///
/// # Arguments
/// * `arguments` - Semicolon-separated CNI_ARGS; MAC is required and other CNI arguments are ignored.
fn registered_mac(arguments: &str) -> eyre::Result<MacAddress> {
    let mut addresses = arguments
        .split(';')
        .filter_map(|argument| argument.strip_prefix("MAC="));
    let address = addresses
        .next()
        .ok_or_else(|| eyre::eyre!("CNI_ARGS must include MAC"))?;
    eyre::ensure!(
        addresses.next().is_none(),
        "CNI_ARGS must include MAC only once"
    );
    // Preserve CNI's distinct parse and spelling diagnostics while sharing strict MAC conversion.
    parse_strict_mac(address).map_err(|error| match error {
        StrictMacParseError::Parse(error) => error.into(),
        StrictMacParseError::InvalidSpelling => {
            eyre::eyre!("MAC must contain six hexadecimal octets")
        }
    })
}

/// Supplies the reserved /127 for ADD and requires its address and prefix in CHECK's prevResult.
/// CHECK rejects a missing prevResult after version and MAC validation, before contacting AgentLocal.
///
/// # Arguments
/// * `command` - CNI 0.4.0 operation; DEL never reads configuration or contacts the agent.
/// * `arguments` - CNI_ARGS containing the MAC persisted for this registered interface.
/// * `input` - CNI network JSON for ADD or CHECK; VERSION and DEL ignore it.
async fn run(command: &str, arguments: &str, input: &[u8]) -> eyre::Result<Option<Value>> {
    // Keep teardown independent of agent availability because Core reclaims the reservation.
    match command {
        "DEL" => return Ok(None),
        "VERSION" => {
            return Ok(Some(json!({
                "cniVersion": CNI_VERSION,
                "supportedVersions": [CNI_VERSION],
            })));
        }
        "ADD" | "CHECK" => {}
        _ => {
            eyre::bail!("unsupported CNI command {command:?}");
        }
    }

    let config: NetworkConfig = serde_json::from_slice(input)?;
    eyre::ensure!(config.cni_version == CNI_VERSION, UnsupportedCniVersion);
    let mac = registered_mac(arguments)?;
    // Reject missing CHECK input before agent access; ADD does not require a previous result.
    let previous = (command == "CHECK")
        .then(|| {
            config
                .prev_result
                .as_ref()
                .ok_or_else(|| eyre::eyre!("CHECK requires prevResult"))
        })
        .transpose()?;
    let socket = config
        .ipam
        .agent_socket
        .as_deref()
        .unwrap_or(DEFAULT_AGENT_LOCAL_SOCKET);

    // Bound connection and RPC together; CNI retries ADD after absent reservations or agent restarts.
    let reservation = tokio::time::timeout(LOOKUP_TIMEOUT, async {
        let channel = connect_uds(socket).await?;
        let response = AgentLocalClient::new(channel)
            .get_service_vpc_reservation(GetServiceVpcReservationRequest {
                mac_address: mac.to_string(),
            })
            .await?;
        Ok::<_, eyre::Report>(response.into_inner())
    })
    .await
    .map_err(|_| {
        eyre::eyre!("service-VPC reservation lookup timed out at AgentLocal socket {socket}")
    })?
    .wrap_err_with(|| {
        format!("looking up service-VPC reservation through AgentLocal socket {socket}")
    })?;

    if let Some(previous) = previous {
        // Compare the prior ADD address with Core's reservation; OVS checks the actual pod interface.
        // Later chained plugins may modify routes, so this IPAM does not require its original route.
        let address: IpNetwork = reservation.address.parse()?;
        eyre::ensure!(
            previous
                .ips
                .iter()
                .any(|previous| previous.address == address),
            "previous CNI address no longer matches the service-VPC reservation"
        );
        return Ok(None);
    }

    Ok(Some(json!({
        "cniVersion": CNI_VERSION,
        "ips": [{
            "version": "6",
            "address": reservation.address,
            "gateway": reservation.gateway,
        }],
        "routes": [{ "dst": "::/0", "gw": reservation.gateway }],
    })))
}

/// Emits only CNI result or error JSON on stdout so OVS can decode the delegated result.
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let command = std::env::var("CNI_COMMAND").unwrap_or_default();
    let arguments = std::env::var("CNI_ARGS").unwrap_or_default();
    let result = async {
        let mut input = Vec::new();
        // Await the complete configuration before starting any AgentLocal connection.
        if matches!(command.as_str(), "ADD" | "CHECK") {
            tokio::io::stdin().read_to_end(&mut input).await?;
        }
        run(&command, &arguments, &input).await
    }
    .await;

    match result {
        Ok(result) => {
            // Fail the invocation if stdout cannot deliver the CNI result to the runtime.
            if let Some(result) = result
                && writeln!(std::io::stdout().lock(), "{result}").is_err()
            {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            // Keep the failed exit when stdout cannot deliver the CNI error.
            writeln!(
                std::io::stdout().lock(),
                "{}",
                json!({
                    "cniVersion": CNI_VERSION,
                    // Reserve the standard version code for configuration-version rejection.
                    "code": if error.is::<UnsupportedCniVersion>() { 1 } else { 100 },
                    "msg": "service-VPC IPAM failed",
                    "details": format!("{error:#}"),
                })
            )
            .ok();
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arc_swap::ArcSwapOption;
    use carbide_test_support::Outcome::{Fails, FailsWith, Yields};
    use carbide_test_support::{Case, check_cases_async, scenarios};
    use rpc::agent_local::agent_local_server::{AgentLocal, AgentLocalServer};
    use rpc::agent_local::{
        GetNodeTokenRequest, GetNodeTokenResponse, GetServiceVpcReservationResponse,
    };
    use tokio_stream::wrappers::UnixListenerStream;
    use tonic::{Request, Response, Status};

    use super::*;

    /// Supplies mutable reservations and optional stalls so CNI tests can observe retries and withdrawal.
    struct Reservations {
        current: Arc<ArcSwapOption<GetServiceVpcReservationResponse>>,
        stall: bool,
    }

    #[tonic::async_trait]
    impl AgentLocal for Reservations {
        /// Rejects token requests so CNI tests cannot succeed through the wrong AgentLocal method.
        ///
        /// # Arguments
        /// * `self` - Reservation state is unused because this service rejects token requests.
        /// * `_request` - Unused token request because this service provides only reservations.
        async fn get_node_token(
            &self,
            _request: Request<GetNodeTokenRequest>,
        ) -> Result<Response<GetNodeTokenResponse>, Status> {
            Err(Status::unimplemented("reservation-only test service"))
        }

        /// Serves the selected test reservation or stalls it so lifecycle and deadline tests control the RPC.
        ///
        /// # Arguments
        /// * `self` - Current reservation and stall setting used to control lookup completion.
        /// * `request` - Reservation lookup whose MAC must match the registered test interface.
        async fn get_service_vpc_reservation(
            &self,
            request: Request<GetServiceVpcReservationRequest>,
        ) -> Result<Response<GetServiceVpcReservationResponse>, Status> {
            // Reject another identity before applying the selected reservation behavior.
            assert_eq!(request.into_inner().mac_address, "02:00:00:00:00:01");
            // Leave the RPC pending so the deadline test exercises the client timeout.
            if self.stall {
                std::future::pending::<()>().await;
            }
            self.current
                .load_full()
                .map(|reservation| Response::new((*reservation).clone()))
                .ok_or_else(|| Status::not_found("reservation not yet available"))
        }
    }

    /// Rejects missing, malformed, or duplicated MAC arguments so ADD cannot select another endpoint.
    /// Accepts each documented MAC spelling so runtime formatting preserves the registered identity.
    #[test]
    fn registered_mac_requires_one_valid_identity() {
        scenarios!(run = |arguments| registered_mac(arguments).map(|mac| mac.to_string()).map_err(drop);
            "registered identity" {
                // Ignore runtime metadata while preserving the registered interface MAC.
                "IgnoreUnknown=1;MAC=02:AB:00:00:00:01;K8S_POD_NAME=service" =>
                    Yields("02:AB:00:00:00:01".to_string()),
                // Preserve lowercase hyphen-separated runtime input as the same registered MAC.
                "MAC=02-ab-00-00-00-01" => Yields("02:AB:00:00:00:01".to_string()),
                // Preserve mixed-case compact runtime input without requiring separators.
                "MAC=02aB00000001" => Yields("02:AB:00:00:00:01".to_string()),
            }
            "invalid identity" {
                // Never allocate an implicit address when Multus omits the registered MAC.
                "IgnoreUnknown=1" => Fails,
                // Reject broken MAC input before contacting the reservation service.
                "MAC=invalid" => Fails,
                // Reject a seventh component instead of silently using the first six.
                "MAC=2:0:0:0:0:1:12345" => Fails,
                // Reject conflicting or repeated identities instead of choosing one by order.
                "MAC=02:00:00:00:00:01;MAC=02:00:00:00:00:02" => Fails,
            }
        );
    }

    /// Rejects unsupported CNI versions and missing CHECK prevResult to preserve the advertised
    /// version contract and prevent CHECK from approving an address without its prior ADD result.
    /// Reports these local input errors even when the agent is absent so invalid requests fail promptly.
    #[tokio::test]
    async fn cni_configuration_rejects_unsupported_version_and_missing_check_result() {
        // Select an absent agent socket while varying version and prevResult validation.
        let directory = tempfile::tempdir().expect("socket directory");
        let socket = directory.path().join("agent.sock");

        // Match each validation error so lookup failures cannot satisfy these cases.
        check_cases_async(
            [
                // A version outside VERSION's advertised set must fail before returning an ADD result.
                Case {
                    scenario: "unsupported CNI version",
                    input: ("ADD", "1.0.0"),
                    expect: FailsWith("supported CNI version is 0.4.0".to_string()),
                },
                // A missing previous ADD address must be diagnosed even while the agent is unavailable.
                Case {
                    scenario: "CHECK without prevResult",
                    input: ("CHECK", "0.4.0"),
                    expect: FailsWith("CHECK requires prevResult".to_string()),
                },
            ],
            |(command, version)| {
                let config = serde_json::to_vec(&json!({
                    "cniVersion": version, // Isolate version admission from lookup.
                    "ipam": { "agentSocket": &socket },
                }))
                .expect("CNI configuration");
                async move {
                    run(command, "MAC=02:00:00:00:00:01", &config)
                        .await
                        .map_err(|error| error.to_string())
                }
            },
        )
        .await;
    }

    /// Rejects CHECK when the host or prefix differs and accepts changed routes for the same reservation
    /// so address drift remains visible while later chained plugins can edit routes.
    #[tokio::test]
    async fn check_requires_the_reserved_prefix_and_permits_changed_routes() {
        // Bind the current reservation before varying the previous ADD result in each case.
        let directory = tempfile::tempdir().expect("socket directory");
        let socket = directory.path().join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind agent socket");
        // Keep the reserved /127 fixed; the gateway supplies the remaining valid reservation fields.
        let reservation = GetServiceVpcReservationResponse {
            address: "2001:db8:42::11/127".to_string(), // CHECK must compare the prefix as well as the host.
            gateway: "2001:db8:42::10".to_string(),
        };
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(AgentLocalServer::new(Reservations {
                    current: Arc::new(ArcSwapOption::from(Some(Arc::new(reservation)))),
                    stall: false,
                }))
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );

        // Isolate address and prefix equality from route changes that later chained plugins may make.
        check_cases_async(
            [
                // An unchanged host with a different prefix must not pass as the reserved /127.
                Case {
                    scenario: "same host with a changed prefix",
                    input: ("2001:db8:42::11/64", "::/0"),
                    expect: Fails,
                },
                // The HBN peer shares the /127 but must not pass as the service address.
                Case {
                    scenario: "HBN peer in the reserved prefix",
                    input: ("2001:db8:42::10/127", "::/0"),
                    expect: Fails,
                },
                // A route edit must not invalidate the unchanged address and prefix.
                Case {
                    scenario: "same reservation with a changed route",
                    input: ("2001:db8:42::11/127", "2001:db8:99::/64"),
                    expect: Yields(None),
                },
            ],
            |(previous_address, destination)| {
                let config = serde_json::to_vec(&json!({
                    "cniVersion": "0.4.0",
                    "ipam": { "agentSocket": &socket },
                    "prevResult": {
                        "cniVersion": "0.4.0",
                        "ips": [{ "version": "6", "address": previous_address, "gateway": "2001:db8:42::10" }],
                        "routes": [{ "dst": destination, "gw": "2001:db8:42::10" }],
                    },
                }))
                .expect("CHECK configuration");
                async move {
                    run("CHECK", "MAC=02:00:00:00:00:01", &config)
                        .await
                        .map_err(drop)
                }
            },
        )
        .await;
        server.abort();
    }

    /// Times out a stalled reservation RPC so ADD cannot block pod setup indefinitely.
    #[tokio::test]
    async fn reservation_lookup_has_a_finite_deadline() {
        // Bind a responsive gRPC transport whose reservation method never completes.
        let directory = tempfile::tempdir().expect("socket directory");
        let socket = directory.path().join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind agent socket");
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(AgentLocalServer::new(Reservations {
                    current: Arc::default(),
                    stall: true,
                }))
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );
        let config = serde_json::to_vec(&json!({
            "cniVersion": "0.4.0", "ipam": { "agentSocket": socket },
        }))
        .expect("CNI configuration");

        // Require our connection-plus-RPC deadline to fire before the test's outer bound.
        // Keep the six-second ceiling independent so changing LOOKUP_TIMEOUT cannot extend this test.
        let error = tokio::time::timeout(
            Duration::from_secs(6),
            run("ADD", "MAC=02:00:00:00:00:01", &config),
        )
        .await
        .expect("bounded CNI lookup")
        .expect_err("stalled reservation RPC");
        // Keep the selected socket in timeout diagnostics so the failed lookup is identifiable.
        assert!(error.to_string().contains("lookup timed out"));
        assert!(error.to_string().contains(&socket.display().to_string()));
        server.abort();
    }

    /// Retries ADD after reservation absence, uses a changed reservation after reattachment, and detects
    /// withdrawal without requiring agent access for DEL.
    #[tokio::test]
    async fn cni_operations_follow_reservation_lifecycle() {
        // Keep the socket bound before serving so the first failure is reservation absence.
        let directory = tempfile::tempdir().expect("socket directory");
        let socket = directory.path().join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind agent socket");
        let reservations = Arc::new(ArcSwapOption::default());
        let server = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(AgentLocalServer::new(Reservations {
                    current: reservations.clone(),
                    stall: false,
                }))
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );
        let mut config = json!({
            "cniVersion": "0.4.0",
            "ipam": { "type": "nico-service-vpc-ipam", "agentSocket": socket },
        });
        let arguments = "MAC=02:00:00:00:00:01";

        // Fail setup while Core's reservation is unavailable so the CNI runtime can retry.
        assert!(
            run(
                "ADD",
                arguments,
                &serde_json::to_vec(&config).expect("config")
            )
            .await
            .is_err()
        );
        // Publish the reservation before retrying the ADD that failed during configuration convergence.
        reservations.store(Some(Arc::new(GetServiceVpcReservationResponse {
            address: "2001:db8:42::11/127".to_string(),
            gateway: "2001:db8:42::10".to_string(),
        })));

        // Return the exact peer address and explicit default without adding IPAM interface indexes.
        let result = run(
            "ADD",
            arguments,
            &serde_json::to_vec(&config).expect("config"),
        )
        .await
        .expect("retry ADD")
        .expect("ADD result");
        assert_eq!(
            result,
            json!({
                "cniVersion": "0.4.0",
                "ips": [{ "version": "6", "address": "2001:db8:42::11/127", "gateway": "2001:db8:42::10" }],
                "routes": [{ "dst": "::/0", "gw": "2001:db8:42::10" }],
            })
        );
        config["prevResult"] = result;

        // CHECK validates the prior address without returning a new CNI result.
        assert_eq!(
            run(
                "CHECK",
                arguments,
                &serde_json::to_vec(&config).expect("config")
            )
            .await
            .expect("CHECK"),
            None
        );
        // Replace the /127 to reject the previous sandbox address after reattachment.
        reservations.store(Some(Arc::new(GetServiceVpcReservationResponse {
            address: "2001:db8:42::13/127".to_string(),
            gateway: "2001:db8:42::12".to_string(),
        })));
        assert!(
            run(
                "CHECK",
                arguments,
                &serde_json::to_vec(&config).expect("config")
            )
            .await
            .is_err()
        );

        // Model a new sandbox without prevResult so ADD must return the replacement address and HBN peer.
        config
            .as_object_mut()
            .expect("CNI configuration object")
            .remove("prevResult");
        assert_eq!(
            run(
                "ADD",
                arguments,
                &serde_json::to_vec(&config).expect("config")
            )
            .await
            .expect("ADD after reattachment")
            .expect("replacement ADD result"),
            json!({
                "cniVersion": "0.4.0",
                "ips": [{ "version": "6", "address": "2001:db8:42::13/127", "gateway": "2001:db8:42::12" }],
                "routes": [{ "dst": "::/0", "gw": "2001:db8:42::12" }],
            })
        );

        // Withdraw the endpoint and stop the agent; DEL and VERSION must still succeed.
        reservations.store(None);
        assert!(
            run(
                "ADD",
                arguments,
                &serde_json::to_vec(&config).expect("config")
            )
            .await
            .is_err()
        );
        server.abort();
        assert_eq!(run("DEL", "", b"invalid config").await.expect("DEL"), None);
        assert_eq!(
            run("VERSION", "", b"").await.expect("VERSION"),
            Some(json!({
                "cniVersion": "0.4.0", "supportedVersions": ["0.4.0"],
            }))
        );
    }
}
