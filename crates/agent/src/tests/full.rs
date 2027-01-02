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

use std::fs;
use std::io::Write;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::State as AxumState;
use axum::http::{StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use carbide_network::virtualization::{VpcVirtualizationType, get_svi_ip};
use carbide_uuid::domain::DomainId;
use carbide_uuid::machine::{DpuMachineId, MachineId, MachineInterfaceId};
use carbide_uuid::network::NetworkSegmentId;
use chrono::{DateTime, TimeZone, Utc};
use eyre::WrapErr;
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioExecutor;
use ipnetwork::IpNetwork;
use prost::Message;
use rpc::forge::{
    DpuInfo, FlatInterfaceNetworkSecurityGroupConfig, InterfaceAssociationType, InterfaceType,
};
use rpc::{Timestamp, common as rpc_common};
use tokio::sync::{Mutex, Notify};

use crate::tests::common;
use crate::util::compare_lines;

#[derive(Default, Debug)]
struct State {
    has_discovered: bool,
    has_checked_for_upgrade: bool,
    num_netconf_fetches: AtomicUsize,
    num_health_reports: AtomicUsize,
    num_get_dpu_ips: AtomicUsize,
    virtualization_type: VpcVirtualizationType,
    loopback_ip_override: Option<&'static str>,
    last_network_status: Option<rpc::forge::DpuNetworkStatus>,
    network_status_gate: Option<Arc<Notify>>,
    network_status_gate_armed: bool,
    deny_prefix_override: Option<&'static str>,
    reject_next_network_status: bool,
    network_status_reports: Vec<(Instant, bool)>,
    accepted_lldp_snapshot_fingerprint: Option<Vec<u8>>,
    reject_dhcp_update: bool,
    dhcp_updates: Vec<(bool, Bytes)>,
    // Enables the fixed listener and reservation in the DHCP and HBN retry scenarios.
    include_service_vpc: bool,
    // Removes service interfaces while retaining the fixed-slot inventory for removal retries.
    remove_service_interfaces: bool,
    // Changes one reservation field without changing any explicit network version.
    service_mac_address: &'static str,
    // Adds a second interface and selected-VPC NSG only for service-policy reporting.
    service_nsg_version: Option<&'static str>,
    include_ipv6_tenant: bool,
    quarantine_host: bool,
    post_config_wait_seen: bool,
    astra_config: Option<rpc::forge::AstraConfig>,
}

const DHCP_GATE_CONFIG_VERSION: &str = "V1-T1748645613333257";
const INSTANCE_CONFIG_VERSION: &str = "V1-T1748645613333260";

/// SIGHUP must renew the credentials the agent actually reads, including custom paths.
#[tokio::test(flavor = "multi_thread")]
async fn certificate_renewal_uses_configured_paths() -> eyre::Result<()> {
    let repo_root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    if std::env::var_os("CERT_RENEWAL_TEST_CHILD").is_none() {
        // Isolate SIGHUP and environment overrides from other tests.
        let inherited_path = std::env::var_os("PATH").ok_or_else(|| eyre::eyre!("missing PATH"))?;
        let path = std::env::join_paths(
            std::iter::once(repo_root.join("dev/bin"))
                .chain(std::env::split_paths(&inherited_path)),
        )?;
        let output = tokio::time::timeout(
            Duration::from_secs(150),
            tokio::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "tests::full::certificate_renewal_uses_configured_paths",
                    "--nocapture",
                ])
                .env("CERT_RENEWAL_TEST_CHILD", "true")
                .env("DISABLE_TLS_ENFORCEMENT", "true")
                .env("IGNORE_MGMT_VRF", "true")
                .env("NO_DPU_CONTAINERS", "true")
                .env("PATH", path)
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        eyre::ensure!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "certificate renewal test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }

    let state = Arc::new(Mutex::new(State::default()));
    let app = mock_core(state.clone()).route(
        ::rpc::service_path!("RenewMachineCertificate"),
        post(|| async {
            common::respond(rpc::forge::MachineCertificateResult {
                machine_certificate: Some(rpc::forge::MachineCertificate {
                    public_key: b"renewed-certificate".to_vec(),
                    issuing_ca: b"renewed-issuing-ca".to_vec(),
                    private_key: b"renewed-key".to_vec(),
                }),
            })
        }),
    );
    let (addr, server) = common::run_grpc_server(app).await?;
    let result = async {
        let directory = tempfile::tempdir()?;
        let config_file = tempfile::NamedTempFile::new()?;
        let mut options =
            common::setup_agent_run_options(&addr, &directory, &config_file, false, &repo_root)?;
        let Some(crate::AgentCommand::Run(run)) = options.cmd.as_mut() else {
            eyre::bail!("test fixture did not configure an agent run");
        };
        run.override_machine_id =
            Some("fm100dsasb5dsh6e6ogogslpovne4rj82rp9jlf00qd7mcvmaadv85phk3g".parse()?);
        let cert_path = directory.path().join("custom-cert.pem");
        let key_path = directory.path().join("custom-key.pem");
        // Generate fresh credentials so the initial client never depends on an expiring fixture.
        let credentials = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
        fs::write(&cert_path, credentials.cert.pem())?;
        fs::write(&key_path, credentials.signing_key.serialize_pem())?;
        fs::write(directory.path().join("root-ca.pem"), credentials.cert.pem())?;
        let config = fs::read_to_string(config_file.path())?
            .replace("root-ca = ", "# root-ca = ")
            .replace(
                "[forge-system]",
                &format!(
                    concat!(
                        "[forge-system]\n",
                        "client-cert = {:?}\nclient-key = {:?}\n",
                        "local-api-socket = {:?}\nroot-ca = {:?}",
                    ),
                    cert_path,
                    key_path,
                    directory.path().join("agent.sock"),
                    directory.path().join("root-ca.pem"),
                ),
            );
        fs::write(config_file.path(), config)?;
        let defaults = [
            carbide_tls::default::CLIENT_CERT,
            carbide_tls::default::CLIENT_KEY,
        ];
        let before = defaults.map(fs::read);
        for contents in &before {
            if let Err(error) = contents {
                eyre::ensure!(
                    error.kind() == std::io::ErrorKind::NotFound,
                    "cannot inspect default credential: {error}"
                );
            }
        }
        let agent = tokio::spawn(async move {
            crate::start(options).await.expect("agent run failed");
        });
        let result = async {
            // A second report proves the first iteration finished and signal handlers are live.
            tokio::time::timeout(Duration::from_secs(60), async {
                while state.lock().await.num_health_reports.load(Ordering::SeqCst) < 2 {
                    eyre::ensure!(!agent.is_finished(), "agent exited before renewal");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok::<_, eyre::Report>(())
            })
            .await??;
            // SAFETY: This child is isolated and the agent's SIGHUP handler is installed.
            let status = unsafe { libc::raise(libc::SIGHUP) };
            eyre::ensure!(status == 0, "failed to send SIGHUP");
            tokio::time::timeout(Duration::from_secs(60), async {
                while fs::read(&cert_path)? != b"renewed-certificate\nrenewed-issuing-ca\n"
                    || fs::read(&key_path)? != b"renewed-key"
                {
                    eyre::ensure!(!agent.is_finished(), "agent exited during renewal");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Ok::<_, eyre::Report>(())
            })
            .await??;
            for (path, before) in defaults.into_iter().zip(before) {
                let after = fs::read(path);
                eyre::ensure!(
                    match (before, after) {
                        (Ok(before), Ok(after)) => before == after,
                        (Err(before), Err(after)) => before.kind() == after.kind(),
                        _ => false,
                    },
                    "renewal changed default credential path {path}"
                );
            }
            Ok::<_, eyre::Report>(())
        }
        .await;
        agent.abort();
        agent.await.ok();
        result
    }
    .await;
    server.abort();
    server.await.ok();
    result
}

#[derive(Default, Debug)]
struct TestOut {
    is_skip: bool,
    hbn_root_dir: Option<tempfile::TempDir>,
}

/// Configures a child test process with repository commands so full-agent fixtures cannot alter
/// another test's environment.
///
/// # Arguments
/// * `repo_root` - Checkout containing the fake commands prepended to the child's PATH.
/// * `test_name` - Complete test path selected in the child so unrelated tests cannot run.
/// * `child_marker` - Environment variable telling the selected test not to spawn another child.
fn isolated_agent_test_command(
    repo_root: &std::path::Path,
    test_name: &str,
    child_marker: &str,
) -> eyre::Result<tokio::process::Command> {
    // Install command overrides before the child's runtime starts instead of mutating shared environment.
    let inherited_path =
        std::env::var_os("PATH").ok_or_else(|| eyre::eyre!("missing test PATH"))?;
    let path = std::env::join_paths(
        std::iter::once(repo_root.join("dev/bin")).chain(std::env::split_paths(&inherited_path)),
    )?;
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .args(["--exact", test_name, "--nocapture"])
        .env(child_marker, "true")
        .env("DISABLE_TLS_ENFORCEMENT", "true")
        .env("IGNORE_MGMT_VRF", "true")
        .env("NO_DPU_CONTAINERS", "true")
        .env("PATH", path)
        .kill_on_drop(true);
    Ok(command)
}

// test_etv_nvue tests that config is being generated successfully
// for the OG networking config, but using nvue templating mechanism.
// NOTE: This is currently a _very_ light test because it takes the
// UseAdminNetwork paths in the template, which leaves out a lot
// of config.  Some of what's missing seems to be covered in
// ethernet_virtualization tests, though.
#[tokio::test(flavor = "multi_thread")]
async fn test_etv_nvue() -> eyre::Result<()> {
    let expected = include_str!("../../templates/tests/full_nvue_startup_etv.yaml.expected");
    test_nvue_generic(VpcVirtualizationType::EthernetVirtualizer, expected).await
}

// test_fnn_l3 tests that config is being generated successfully
// via nvue templating against the FNN L3 template.
#[tokio::test(flavor = "multi_thread")]
async fn test_fnn_l3() -> eyre::Result<()> {
    let expected = include_str!("../../templates/tests/full_nvue_startup_fnn_l3.yaml.expected");
    test_nvue_generic(VpcVirtualizationType::Fnn, expected).await
}

/// Serves Core's accepted IPv6 reservation through the socket started by `crate::start`, protecting
/// the shared network configuration passed to the fetcher and AgentLocal during `AgentCommand::Run` startup.
/// Holds host-ID lookup pending to observe the reservation before reconciling host networking.
#[tokio::test(flavor = "multi_thread")]
async fn startup_shares_accepted_network_configuration_with_local_api() -> eyre::Result<()> {
    use rpc::agent_local::GetServiceVpcReservationRequest;
    use rpc::agent_local::agent_local_client::AgentLocalClient;
    use rpc::node_token_socket::connect_uds;

    // Locate the command fixtures before launching the isolated full-agent test.
    let repo_root = std::env::var("REPO_ROOT")
        .or_else(|_| std::env::var("CONTAINER_REPO_ROOT"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    eyre::ensure!(
        repo_root.join("dev/bin/ip").is_file(),
        "reservation startup test requires repository fixtures; set REPO_ROOT to the checkout"
    );
    if std::env::var_os("RESERVATION_STARTUP_TEST_CHILD").is_none() {
        // Keep fake commands and TLS overrides in a child so the public startup path remains isolated.
        let mut command = isolated_agent_test_command(
            &repo_root,
            "tests::full::startup_shares_accepted_network_configuration_with_local_api",
            "RESERVATION_STARTUP_TEST_CHILD",
        )?;
        // Ignore a surrounding service's notification socket because this child is only a fixture.
        command.env_remove("NOTIFY_SOCKET");
        let output = tokio::time::timeout(Duration::from_secs(90), command.output()).await??;
        eyre::ensure!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "reservation startup test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }

    // Enable one registered IPv6 service endpoint; the remaining fixture fields provide normal startup.
    let state = Arc::new(Mutex::new(State {
        virtualization_type: VpcVirtualizationType::Fnn, // Service endpoints require FNN.
        loopback_ip_override: Some("2001:db8::1"), // Use the IPv6-primary full-agent response.
        include_service_vpc: true, // Return the existing 2001:db8::10/127 service link.
        service_mac_address: "02:00:00:00:00:01", // Select the endpoint through the local API.
        ..Default::default()
    }));
    // Keep setup pending after the accepted fetch so no host reconciliation can run.
    let app = mock_core(state).layer(axum::middleware::from_fn(
        |request: axum::extract::Request, next: axum::middleware::Next| async move {
            if request.uri().path() == ::rpc::service_path!("FindInterfaces") {
                return std::future::pending::<axum::response::Response>().await;
            }
            next.run(request).await
        },
    ));
    let (addr, server) = common::run_grpc_server(app).await?;
    let result = async {
        let directory = tempfile::tempdir()?;
        let config_file = tempfile::NamedTempFile::new()?;
        let mut options =
            common::setup_agent_run_options(&addr, &directory, &config_file, false, &repo_root)?;

        // Skip DPU OS startup commands while fake-DPU discovery avoids the fixed hardware cache.
        let Some(crate::AgentCommand::Run(run_options)) = options.cmd.as_mut() else {
            eyre::bail!("startup fixture must run the agent");
        };
        run_options.agent_platform_type = crate::AgentPlatformType::Containerized;

        // Isolate startup credentials and the socket, and disable the unrelated metrics listener.
        let socket = directory.path().join("run").join("agent.sock");
        let socket_path = socket.to_string_lossy().into_owned();
        let mut config = crate::AgentConfig::load_from(config_file.path())?;
        config.forge_system.local_api_socket = socket_path.clone();
        config.forge_system.root_ca = directory.path().join("root-ca.pem").display().to_string();
        config.forge_system.client_cert = directory
            .path()
            .join("client-cert.pem")
            .display()
            .to_string();
        config.forge_system.client_key = directory
            .path()
            .join("client-key.pem")
            .display()
            .to_string();
        config.telemetry.prometheus_enabled = false;
        fs::write(
            &config.forge_system.root_ca,
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../dev/forge_prodroot.pem"
            )),
        )?;
        fs::write(config_file.path(), toml::to_string(&config)?)?;

        // Let production startup construct both consumers of the accepted network configuration.
        let agent = tokio::spawn(crate::start(options));
        let reservation = tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                eyre::ensure!(
                    !agent.is_finished(),
                    "agent exited before serving its reservation"
                );
                if let Ok(channel) = connect_uds(&socket_path).await {
                    let mut client = AgentLocalClient::new(channel);
                    match client
                        .get_service_vpc_reservation(GetServiceVpcReservationRequest {
                            mac_address: "02:00:00:00:00:01".to_string(),
                        })
                        .await
                    {
                        Ok(response) => break Ok::<_, eyre::Report>(response.into_inner()),
                        // The socket can start before the first configuration fetch completes.
                        Err(status) if status.code() == tonic::Code::Unavailable => {}
                        Err(status) => return Err(status.into()),
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .wrap_err("agent did not publish its fetched service reservation");

        // Stop the full agent before reporting lookup failures or checking the returned allocation.
        agent.abort();
        match agent.await {
            Ok(Err(error)) => return Err(error).wrap_err("agent startup failed"),
            Err(error) if !error.is_cancelled() => return Err(error).wrap_err("agent task failed"),
            _ => {}
        }
        let reservation = reservation??;
        assert_eq!(reservation.address, "2001:db8::11/127");
        assert_eq!(reservation.gateway, "2001:db8::10");
        Ok::<_, eyre::Report>(())
    }
    .await;

    server.abort();
    if let Err(error) = server.await
        && !error.is_cancelled()
    {
        return Err(error).wrap_err("mock core task failed");
    }
    result
}

/// Verifies the agent leaves Tenant configuration pending and preserves the NVUE startup file
/// during a transient service-reservation submission failure when the DPU's primary loopback is
/// IPv6, then retries the complete replacement.
/// Failed submissions withhold service evidence; recovery reports the applied service generation.
/// Later unchanged and MAC-only responses must still reach the control transport so sidecar
/// restart repair and service MAC changes do not depend on version bumps.
#[tokio::test(flavor = "multi_thread")]
async fn service_dhcp_unavailability_retries_the_same_network_configuration() -> eyre::Result<()> {
    network_update_retries_the_same_configuration(false).await
}

/// Failed IPv6 readiness must not withhold quarantine or its OVS transition.
/// Readiness and route recovery must retry the same version before acknowledging it.
#[tokio::test(flavor = "multi_thread")]
async fn fmds_failure_applies_quarantine_and_retries_the_same_network_configuration()
-> eyre::Result<()> {
    network_update_retries_the_same_configuration(true).await
}

/// A failed live NVUE apply must leave the desired configuration pending, retry the same YAML,
/// and acknowledge its network versions only after that YAML is applied.
/// Changing `deny_prefixes` during the retry must withhold both acknowledgements until HBN
/// applies the new YAML, even when both network version strings are unchanged.
/// The obsolete apply must retain its post-config health wait so a changed HBN
/// network is not reported as stable.
/// Service NSGs must remain unreported after failed or obsolete applies, then report both stable
/// interface identities after recovery; failed removal must not manufacture an empty success.
/// Unchanged iterations must repeat the applied service report without another NVUE apply so
/// Core receives service evidence on every successful iteration.
#[tokio::test(flavor = "multi_thread")]
async fn hbn_apply_failure_retries_the_same_network_configuration_before_acknowledging()
-> eyre::Result<()> {
    let repo_root = std::env::var("REPO_ROOT")
        .or_else(|_| std::env::var("CONTAINER_REPO_ROOT"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    eyre::ensure!(
        repo_root.join("dev/bin/crictl").is_file(),
        "HBN recovery test requires repository fixtures; set REPO_ROOT to the checkout"
    );
    if std::env::var_os("HBN_APPLY_RECOVERY_TEST_CHILD").is_none() {
        // Keep the command override in a child process so its PATH and failure
        // marker cannot affect other tests in the parent process.
        let fake_hbn = hbn_apply_failure_commands()?;
        let inherited_path =
            std::env::var_os("PATH").ok_or_else(|| eyre::eyre!("missing test PATH"))?;
        let path = std::env::join_paths(
            std::iter::once(fake_hbn.path().to_path_buf())
                .chain(std::iter::once(repo_root.join("dev/bin")))
                .chain(std::env::split_paths(&inherited_path)),
        )?;
        let mut command = tokio::process::Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "tests::full::hbn_apply_failure_retries_the_same_network_configuration_before_acknowledging",
                "--nocapture",
            ])
            .env("HBN_APPLY_RECOVERY_TEST_CHILD", "true")
            .env("HBN_APPLY_TEST_COMMAND_DIR", fake_hbn.path())
            .env(
                "HBN_APPLY_TEST_FALLBACK_CRICTL",
                repo_root.join("dev/bin/crictl"),
            )
            .env("DISABLE_TLS_ENFORCEMENT", "true")
            .env("IGNORE_MGMT_VRF", "true")
            .env("NO_DPU_CONTAINERS", "true")
            .env("PATH", path)
            .kill_on_drop(true);
        // All six reports allow 60 seconds; also allow the apply and fetch
        // waits, startup, and cleanup without leaving a stuck child behind.
        let output = tokio::time::timeout(Duration::from_secs(480), command.output()).await??;
        eyre::ensure!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "HBN recovery test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }

    // Keep reports pending after the first network error so another iteration
    // cannot replace the startup and error files while they are inspected.
    let status_gate = Arc::new(Notify::new());
    // Serve one unchanged FNN response until the successful retry enters NVUE.
    let state = Arc::new(Mutex::new(State {
        virtualization_type: VpcVirtualizationType::Fnn,
        loopback_ip_override: Some("2001:db8::1"), // Keep both version strings fixed while `deny_prefixes` changes.
        network_status_gate: Some(status_gate.clone()), // Hold reports after HBN first fails.
        include_service_vpc: true, // Apply two hidden interfaces sharing one HBN slot.
        service_mac_address: "02:00:00:00:00:01",
        service_nsg_version: Some("V1-T1"), // Change policy without changing network versions.
        ..Default::default()
    }));
    let (addr, server) = common::run_grpc_server(mock_core(state.clone())).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dhcp_addr = listener.local_addr()?;
    let dhcp_app = Router::new()
        .route(
            "/dhcp_server_control.DhcpServerControl/UpdateAndReloadConfig",
            post(handle_dhcp_update),
        )
        .route(
            "/dhcp_server_control.DhcpServerControl/GetDhcpTimestamps",
            post(|| async { common::respond(()) }),
        )
        .with_state(state.clone());
    let dhcp_server = tokio::spawn(async move { axum::serve(listener, dhcp_app).await });

    // The nested block saves errors until the agent and mock servers have been
    // stopped and joined; an early `?` must not skip fixture cleanup.
    let result = async {
        let directory = tempfile::tempdir()?;
        let command_directory =
            std::path::PathBuf::from(std::env::var("HBN_APPLY_TEST_COMMAND_DIR")?);
        // Give the fake container command access to the agent's isolated HBN filesystem.
        fs::write(
            command_directory.join("hbn-root"),
            directory.path().display().to_string(),
        )?;
        let config_file = tempfile::NamedTempFile::new()?;
        let mut options =
            common::setup_agent_run_options(&addr, &directory, &config_file, false, &repo_root)?;
        let Some(crate::AgentCommand::Run(run)) = options.cmd.as_mut() else {
            eyre::bail!("test fixture did not configure an agent run");
        };
        // Route DHCP to the mock so the IPv6-only update can reach NVUE.
        run.dhcp_grpc_server = Some(format!("http://{dhcp_addr}"));
        // Enable live NVUE application because the normal full-agent fixture only saves YAML.
        let mut config = fs::read_to_string(config_file.path())?
            .replace("skip-reload = true", "skip-reload = false");
        // After the first failure, `network_status_gate`, `hold-apply`, and
        // `num_netconf_fetches` order each phase without the active/fetch delays.
        for key in ["main-loop-active-secs", "network-config-fetch-secs"] {
            let assignment = format!("{key} = 1");
            let original = format!("\n{assignment}\n");
            eyre::ensure!(
                config
                    .lines()
                    .filter(|line| *line == assignment.as_str())
                    .count()
                    == 1
                    && config.contains(original.as_str()),
                "expected exactly one {key} = 1 setting in the HBN test configuration"
            );
            config = config.replacen(original.as_str(), &format!("\n{key} = 0\n"), 1);
        }
        fs::write(config_file.path(), config)?;
        fs::create_dir_all(directory.path().join("var/support/forge-dhcp/conf"))?;
        let startup_path = directory.path().join(crate::nvue::PATH);
        const PREVIOUS_NETWORK: &str = "previous network configuration\n";
        // Seed both saved and live state so the failed attempt must preserve the prior network.
        fs::write(&startup_path, PREVIOUS_NETWORK)?;
        fs::write(command_directory.join("applied.yaml"), PREVIOUS_NETWORK)?;

        let agent = tokio::spawn(crate::start(options));
        let result = async {
            // The failed report proves the real main loop observed the NVUE
            // command error without advancing either acknowledged version.
            let rejected = wait_for_network_status(&state, |status| {
                status
                    .network_config_error
                    .as_deref()
                    .is_some_and(|error| error.contains("injected NVUE apply failure"))
            })
            .await?;
            eyre::ensure!(
                rejected.network_config_version.is_none()
                    && rejected.instance_network_config_version.is_none()
                    && rejected.service_vpc_network_observation.is_none(),
                "failed HBN configuration was acknowledged: {rejected:?}"
            );
            // Verify the failed apply preserved both the saved startup file and simulated live YAML.
            eyre::ensure!(
                fs::read_to_string(&startup_path)? == PREVIOUS_NETWORK,
                "failed HBN configuration replaced the prior startup file"
            );
            eyre::ensure!(
                fs::read_to_string(command_directory.join("applied.yaml"))? == PREVIOUS_NETWORK,
                "fake NVUE recorded a failed configuration as applied"
            );
            // Check that rejected YAML and the command trace preserve evidence of the attempted apply.
            let mut error_path = startup_path.clone();
            error_path.set_extension("error");
            let rejected_yaml = fs::read_to_string(error_path)?;
            serde_yaml::from_str::<Vec<serde_yaml::Value>>(&rejected_yaml)?;
            let attempts = fs::read_to_string(command_directory.join("attempts"))?;
            eyre::ensure!(
                attempts.lines().any(|attempt| attempt == "apply-failed"),
                "NVUE apply was not attempted: {attempts}"
            );
            eyre::ensure!(
                !agent.is_finished(),
                "agent exited on a transient HBN error"
            );

            // Retry the identical desired YAML, holding NVUE apply before it completes.
            fs::write(command_directory.join("hold-apply"), "")?;
            fs::remove_file(command_directory.join("reject"))?;
            status_gate.notify_one();
            tokio::time::timeout(Duration::from_secs(30), async {
                while !command_directory.join("apply-started").exists() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await?;
            // Verify the retry reached NVUE with the YAML rejected by the first attempt.
            assert_eq!(
                fs::read_to_string(command_directory.join("pending.yaml"))?,
                rejected_yaml,
                "retry reached NVUE with a different desired configuration"
            );

            // Change HBN inputs without changing either version while the retry is in flight.
            let fetches_before_change = {
                let mut state = state.lock().await;
                state.deny_prefix_override = Some("192.0.2.0/24");
                state.service_nsg_version = Some("V2-T2");
                state.num_netconf_fetches.load(Ordering::SeqCst)
            };
            // The fetcher caches valid responses before starting its next fetch, so two
            // later fetch starts put this fixture's changed response in its cache.
            tokio::time::timeout(Duration::from_secs(10), async {
                while state
                    .lock()
                    .await
                    .num_netconf_fetches
                    .load(Ordering::SeqCst)
                    < fetches_before_change + 2
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await?;

            // Complete the older apply and hold its report before another apply can run.
            fs::remove_file(command_directory.join("hold-apply"))?;
            let obsolete =
                wait_for_network_status(&state, |status| status.network_config_error.is_none())
                    .await?;
            eyre::ensure!(
                obsolete.network_config_version.is_none()
                    && obsolete.instance_network_config_version.is_none()
                    && obsolete.service_vpc_network_observation.is_none(),
                "obsolete HBN completion acknowledged the changed payload: {obsolete:?}"
            );
            // Retain the post-config health wait because NVUE changed while acknowledgement is withheld.
            assert!(
                obsolete.dpu_health.as_ref().is_some_and(|health| {
                    health
                        .alerts
                        .iter()
                        .any(|alert| alert.id == "PostConfigCheckWait")
                }),
                "obsolete HBN completion omitted the post-config health wait: {obsolete:?}"
            );
            // Verify the obsolete retry saved and applied the initially rejected YAML
            // before the changed response is applied.
            assert_eq!(
                fs::read_to_string(&startup_path)?,
                rejected_yaml,
                "retry changed the desired NVUE YAML before the newer payload was applied"
            );
            assert_eq!(
                fs::read_to_string(command_directory.join("applied.yaml"))?,
                rejected_yaml,
                "retry did not apply the same YAML rejected by the first attempt"
            );

            // Allow the latest cached response's YAML to apply before either unchanged
            // version is acknowledged.
            status_gate.notify_one();
            let applied = wait_for_network_status(&state, |status| {
                status.network_config_version.as_deref() == Some(DHCP_GATE_CONFIG_VERSION)
                    && status.instance_network_config_version.as_deref()
                        == Some(DHCP_GATE_CONFIG_VERSION)
            })
            .await?;
            eyre::ensure!(
                applied.network_config_error.is_none(),
                "acknowledged HBN configuration still reports an error: {applied:?}"
            );
            // Every interface on the shared service port reports its own stable identity and
            // the current selected-VPC policy, without adding host-visible status interfaces.
            let service_report = applied
                .service_vpc_network_observation
                .as_ref()
                .expect("applied service report");
            assert_eq!(service_report.interfaces.len(), 2);
            for (interface, expected_identity) in service_report.interfaces.iter().zip([
                "22222222-2222-2222-2222-222222222222",
                "33333333-3333-3333-3333-333333333333",
            ]) {
                assert_eq!(
                    interface
                        .internal_uuid
                        .as_ref()
                        .expect("service identity")
                        .value,
                    expected_identity
                );
                assert_eq!(
                    interface.network_security_group,
                    Some(rpc::forge::NetworkSecurityGroupStatus {
                        source: rpc::forge::NetworkSecurityGroupSource::NsgSourceVpc.into(),
                        id: "service-vpc-nsg".to_string(),
                        version: "V2-T2".to_string(),
                    })
                );
            }
            assert_eq!(applied.interfaces.len(), 1);
            let applied_yaml = fs::read_to_string(&startup_path)?;
            assert_ne!(
                applied_yaml, rejected_yaml,
                "the changed HBN input was ignored"
            );
            assert!(applied_yaml.contains("dest-ip: 192.0.2.0/24"));
            assert!(!applied_yaml.contains("dest-ip: 1.1.1.1/32"));
            assert_eq!(
                fs::read_to_string(command_directory.join("applied.yaml"))?,
                applied_yaml,
                "acknowledgement preceded the live NVUE apply"
            );
            // Count the obsolete retry and latest apply, including each required nl2doca restart.
            let attempts = fs::read_to_string(command_directory.join("attempts"))?;
            assert!(
                attempts
                    .lines()
                    .filter(|attempt| *attempt == "apply-failed")
                    .count()
                    >= 1
            );
            assert_eq!(
                attempts
                    .lines()
                    .filter(|attempt| *attempt == "apply-succeeded")
                    .count(),
                2,
                "unexpected successful apply sequence: {attempts}"
            );
            assert_eq!(
                attempts
                    .lines()
                    .filter(|attempt| *attempt == "restart-nl2doca")
                    .count(),
                2,
                "successful retry did not complete the NVUE post-apply action: {attempts}"
            );

            // Release the successful report and wait for a later iteration with the same response.
            let reports_before_unchanged = state.lock().await.network_status_reports.len();
            status_gate.notify_one();
            tokio::time::timeout(Duration::from_secs(60), async {
                while state.lock().await.network_status_reports.len() <= reports_before_unchanged {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await?;
            let unchanged = state
                .lock()
                .await
                .last_network_status
                .clone()
                .expect("later unchanged network status");

            // Repeated service evidence must not depend on another NVUE apply.
            assert!(unchanged.network_config_error.is_none());
            assert_eq!(
                unchanged.network_config_version,
                applied.network_config_version
            );
            assert_eq!(
                unchanged.instance_network_config_version,
                applied.instance_network_config_version
            );
            assert_eq!(
                unchanged.service_vpc_network_observation,
                applied.service_vpc_network_observation
            );
            assert_eq!(
                fs::read_to_string(command_directory.join("attempts"))?,
                attempts,
                "unchanged response repeated an HBN operation"
            );

            // Fetch a response without services before allowing the next iteration, and reject
            // its live NVUE apply so removal cannot be acknowledged from a fetched payload alone.
            fs::write(command_directory.join("reject"), "")?;
            let fetches_before_removal = {
                let mut state = state.lock().await;
                // Preserve the accepted fixed-slot inventory and Tenant network during removal.
                state.remove_service_interfaces = true;
                state.num_netconf_fetches.load(Ordering::SeqCst)
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                while state
                    .lock()
                    .await
                    .num_netconf_fetches
                    .load(Ordering::SeqCst)
                    < fetches_before_removal + 2
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await?;
            status_gate.notify_one();
            let rejected_removal = wait_for_network_status(&state, |status| {
                status
                    .network_config_error
                    .as_deref()
                    .is_some_and(|error| error.contains("injected NVUE apply failure"))
            })
            .await?;

            // A failed removal supplies no successful empty report, preserving the distinction
            // between missing applied evidence and an acknowledged configuration without services.
            assert!(rejected_removal.service_vpc_network_observation.is_none());
            assert!(rejected_removal.network_config_version.is_none());

            // Retry only after clearing the injected NVUE failure; the response and versions stay fixed.
            fs::remove_file(command_directory.join("reject"))?;
            status_gate.notify_one();
            let removed = wait_for_network_status(&state, |status| {
                status.network_config_version.as_deref() == Some(DHCP_GATE_CONFIG_VERSION)
                    && status
                        .service_vpc_network_observation
                        .as_ref()
                        .is_some_and(|report| report.interfaces.is_empty())
            })
            .await?;

            // Successful reconciliation must explicitly replace both prior service-interface entries.
            assert!(removed.network_config_error.is_none());
            assert_eq!(
                removed.service_vpc_network_observation,
                Some(rpc::forge::ServiceVpcNetworkStatusObservation {
                    network_config_version: Some(DHCP_GATE_CONFIG_VERSION.to_owned()),
                    interfaces: vec![]
                })
            );
            Ok::<_, eyre::Report>(())
        }
        .await;
        agent.abort();
        match agent.await {
            Ok(Err(error)) => {
                return Err(error).wrap_err("agent exited before HBN recovery completed");
            }
            Err(error) if !error.is_cancelled() => return Err(error).wrap_err("agent task failed"),
            _ => {}
        }
        result
    }
    .await;
    dhcp_server.abort();
    server.abort();
    match dhcp_server.await {
        Ok(result) => result.wrap_err("mock DHCP control server exited")?,
        Err(error) if !error.is_cancelled() => return Err(error).wrap_err("mock DHCP task failed"),
        _ => {}
    }
    if let Err(error) = server.await
        && !error.is_cancelled()
    {
        return Err(error).wrap_err("mock core task failed");
    }
    result
}

/// Runs the agent against mock Core, DHCP, and Weave services to verify Astra
/// health reporting and pod readiness without withholding successful HBN/DHCP
/// acknowledgements. Checks initial failure, recovery, and failure after success
/// with unchanged desired configuration: Core receives the corresponding health
/// alert or success, and the real `/ready` endpoint returns 503 or 200. Removing
/// or intentionally omitting attachment configuration restores readiness and
/// removes the Astra health probe even while Weave remains unavailable.
#[tokio::test(flavor = "multi_thread")]
async fn astra_failure_reports_without_blocking_network_configuration_and_recovers()
-> eyre::Result<()> {
    let repo_root = std::env::var("REPO_ROOT")
        .or_else(|_| std::env::var("CONTAINER_REPO_ROOT"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    eyre::ensure!(
        repo_root.join("dev/bin/ip").is_file(),
        "astra recovery test requires repository fixtures; set REPO_ROOT to the checkout"
    );
    if std::env::var_os("ASTRA_RECOVERY_TEST_CHILD").is_none() {
        // Keep fixture commands and environment overrides in a child process
        // so those overrides cannot affect other tests in the parent process.
        let mut command = isolated_agent_test_command(
            &repo_root,
            "tests::full::astra_failure_reports_without_blocking_network_configuration_and_recovers",
            "ASTRA_RECOVERY_TEST_CHILD",
        )?;
        // Allow each report phase to finish, including loss after success and omission.
        let output = tokio::time::timeout(Duration::from_secs(510), command.output()).await??;
        eyre::ensure!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "astra recovery test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }

    // Keep the desired attachment and revision fixed through both phases.
    // Recovery must come from retrying Weave, without a new configuration.
    let expected_attachment = rpc::forge::AstraAttachment {
        mac_address: "02:aa:bb:cc:dd:ee".to_string(),
        vni: 100,
        subnet_ipv4: "192.0.2.0".to_string(),
        subnet_mask: 24,
        attachment_type: Some(rpc::forge::SpxAttachmentType::Physical.into()),
        revision: "test-revision".to_string(),
        ..Default::default()
    };
    let state = Arc::new(Mutex::new(State {
        virtualization_type: VpcVirtualizationType::EthernetVirtualizer,
        loopback_ip_override: Some("2001:db8::1"),
        astra_config: Some(rpc::forge::AstraConfig {
            astra_attachments: vec![expected_attachment.clone()],
            ..Default::default()
        }),
        ..Default::default()
    }));
    let (addr, server) = common::run_grpc_server(mock_core(state.clone())).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dhcp_addr = listener.local_addr()?;
    let dhcp_app = Router::new()
        .route(
            "/dhcp_server_control.DhcpServerControl/UpdateAndReloadConfig",
            post(handle_dhcp_update),
        )
        .route(
            "/dhcp_server_control.DhcpServerControl/GetDhcpTimestamps",
            post(|| async { common::respond(()) }),
        )
        .with_state(state.clone());
    let dhcp_server = tokio::spawn(async move { axum::serve(listener, dhcp_app).await });
    let (socket, weave_state, weave_server) =
        crate::astra_weave::tests::start_recording_weave_ew_vpc_mock_server_for_agent();
    // Fail the Weave read while Core and DHCP remain available, isolating
    // Astra failure from the other network configuration work.
    weave_state.lock().await.reject_network_lists = true;

    // The nested blocks save errors until their agent and server tasks have
    // been stopped and joined; an early `?` must not skip fixture cleanup.
    let result = async {
        let directory = tempfile::tempdir()?;
        let config_file = tempfile::NamedTempFile::new()?;
        let mut options =
            common::setup_agent_run_options(&addr, &directory, &config_file, false, &repo_root)?;
        let Some(crate::AgentCommand::Run(run)) = options.cmd.as_mut() else {
            eyre::bail!("test fixture did not configure an agent run");
        };
        run.dhcp_grpc_server = Some(format!("http://{dhcp_addr}"));
        run.agent_platform_type = crate::AgentPlatformType::Containerized;
        let mut config = crate::AgentConfig::load_from(config_file.path())?;
        config.period.main_loop_idle_secs = 1;
        config.forge_system.local_api_socket = directory.path().join("agent.sock").display().to_string();
        config.forge_system.client_cert = directory.path().join("client-cert.pem").display().to_string();
        config.forge_system.client_key = directory.path().join("client-key.pem").display().to_string();
        let root_ca = directory.path().join("root-ca.pem");
        fs::copy(&config.forge_system.root_ca, &root_ca)?;
        config.forge_system.root_ca = root_ca.display().to_string();

        // Enable the real /ready endpoint on a private test port.
        let metrics_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let metrics_address = metrics_listener.local_addr()?;
        config.telemetry.prometheus_enabled = true;
        config.telemetry.metrics_address = metrics_address.to_string();
        fs::write(config_file.path(), toml::to_string(&config)?)?;
        drop(metrics_listener);
        let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build()?;
        let readiness_url = format!("http://{metrics_address}/ready");
        let check_readiness = async |expected: StatusCode| {
            let response = client.get(&readiness_url).send().await?;
            eyre::ensure!(response.status() == expected,
                "unexpected pod readiness: expected {expected}, received {}", response.status());
            Ok::<_, eyre::Report>(())
        };
        fs::create_dir_all(directory.path().join("var/support/forge-dhcp/conf"))?;
        let startup_path = directory.path().join(crate::nvue::PATH);
        // A changed startup file proves HBN applied the configuration during
        // the Weave failure; reported versions alone could miss a skipped write.
        const PREVIOUS_NETWORK: &str = "previous network configuration\n";
        fs::write(&startup_path, PREVIOUS_NETWORK)?;

        let socket = socket
            .to_str()
            .ok_or_else(|| eyre::eyre!("test weave socket path is not UTF-8"))?
            .to_string();
        let agent = tokio::spawn(async move {
            crate::astra_weave::TEST_WEAVE_EW_VPC_SOCKET_PATH
                .scope(socket, crate::start(options))
                .await
        });
        let result = async {
            // Check the health report received by Core. Recovery requires an explicit
            // success probe; a missing report or probe must not count as healthy.
            let astra_health_matches = |status: &rpc::forge::DpuNetworkStatus, expect_alert: bool| {
                status.dpu_health.as_ref().is_some_and(|health| {
                    let alert = health.alerts.iter().find(|alert| alert.id == "AstraWeaveConvergence");
                    if expect_alert {
                        alert.is_some_and(|alert| alert.message.contains("injected virtual network list failure"))
                    } else {
                        alert.is_none() && health.successes.iter().any(|probe| probe.id == "AstraWeaveConvergence")
                    }
                })
            };
            // First wait for the failed Astra attempt to reach the Core mock.
            // Its report must still acknowledge the successful HBN/DHCP work.
            let failed = wait_for_network_status(&state, |status| {
                astra_health_matches(status, true) && status.network_config_error.as_deref().is_some_and(|error| {
                    error.contains("injected virtual network list failure")
                })
            })
            .await?;
            check_readiness(StatusCode::SERVICE_UNAVAILABLE).await?;
            eyre::ensure!(
                failed.astra_config_status == Some(rpc::forge::AstraConfigStatus {
                    is_attachment_status_present: Some(true),
                    is_maintenance_status_present: Some(false),
                    ..Default::default()
                }),
                "failed astra attempt omitted its explicit unsuccessful report: {failed:?}"
            );
            eyre::ensure!(
                failed.network_config_version.as_deref() == Some(DHCP_GATE_CONFIG_VERSION)
                    && failed.instance_network_config_version.as_deref()
                        == Some(DHCP_GATE_CONFIG_VERSION),
                "astra failure withheld successful HBN/DHCP acknowledgements: {failed:?}"
            );
            eyre::ensure!(
                state.lock().await.dhcp_updates.iter().any(|(rejected, _)| !rejected),
                "DHCP did not accept the network configuration"
            );
            let startup = fs::read_to_string(&startup_path)?;
            eyre::ensure!(startup != PREVIOUS_NETWORK, "HBN configuration was not applied");
            serde_yaml::from_str::<Vec<serde_yaml::Value>>(&startup)?;

            // Only the service failure changes. The next ordinary iteration
            // must retry Astra while retaining the same network acknowledgements.
            weave_state.lock().await.reject_network_lists = false;
            let recovered = wait_for_network_status(&state, |status| {
                astra_health_matches(status, false) && status.astra_config_status.as_ref().is_some_and(|astra| {
                    astra.astra_attachments_status.iter().any(|attachment| {
                        attachment.status.as_ref().is_some_and(|status| {
                            status.phase == rpc::forge::AstraPhase::PhaseReady as i32
                        })
                    })
                })
            })
            .await?;
            check_readiness(StatusCode::OK).await?;
            eyre::ensure!(
                recovered.network_config_version == failed.network_config_version
                    && recovered.instance_network_config_version
                        == failed.instance_network_config_version
                    && recovered.network_config_error.is_none(),
                "astra recovery changed network acknowledgements or retained an error: {recovered:?}"
            );
            let astra = recovered.astra_config_status.as_ref().unwrap();
            let [attachment] = astra.astra_attachments_status.as_slice() else {
                eyre::bail!("unexpected recovered astra attachments: {astra:?}");
            };
            eyre::ensure!(
                attachment.mac_address == expected_attachment.mac_address
                    && attachment.vni == expected_attachment.vni as i32
                    && attachment.revision == expected_attachment.revision,
                "astra recovery did not acknowledge the unchanged attachment: {attachment:?}"
            );

            // A previous success must not mask a later service failure. Verify
            // the health alert reaches Core and clears after another successful retry.
            // Keep the desired configuration unchanged so polling must detect both.
            for reject in [true, false] {
                weave_state.lock().await.reject_network_lists = reject;
                let report = wait_for_network_status(&state, |status| astra_health_matches(status, reject)).await?;
                check_readiness(if reject { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::OK }).await?;
                eyre::ensure!(
                    report.network_config_version == recovered.network_config_version
                        && report.instance_network_config_version == recovered.instance_network_config_version,
                    "astra health changed independent HBN/DHCP acknowledgements: {report:?}"
                );
            }

            // Removing the requirement must restore readiness even while Weave
            // remains unavailable. Neither an alert nor a success probe applies.
            let required_config = state.lock().await.astra_config.clone().unwrap();
            let omitted_config = rpc::forge::AstraConfig {
                is_attachment_config_present: Some(false),
                ..required_config.clone()
            };
            for config in [Some(omitted_config), None] {
                state.lock().await.astra_config = Some(required_config.clone());
                weave_state.lock().await.reject_network_lists = true;
                wait_for_network_status(&state, |status| astra_health_matches(status, true)).await?;
                check_readiness(StatusCode::SERVICE_UNAVAILABLE).await?;

                state.lock().await.astra_config = config;
                wait_for_network_status(&state, |status| {
                    status.dpu_health.as_ref().is_some_and(|health| {
                        !health.alerts.iter().any(|probe| probe.id == "AstraWeaveConvergence")
                            && !health.successes.iter().any(|probe| probe.id == "AstraWeaveConvergence")
                    })
                }).await?;
                check_readiness(StatusCode::OK).await?;
            }
            eyre::ensure!(!agent.is_finished(), "agent exited during astra recovery");
            Ok::<_, eyre::Report>(())
        }
        .await;
        agent.abort();
        match agent.await {
            Ok(Err(error)) => return Err(error).wrap_err("agent exited during astra recovery"),
            Err(error) if !error.is_cancelled() => return Err(error).wrap_err("agent task failed"),
            _ => {}
        }
        result
    }
    .await;
    dhcp_server.abort();
    server.abort();
    let (dhcp_result, weave_result, core_result) =
        tokio::join!(dhcp_server, weave_server.shutdown(), server);
    match dhcp_result {
        Ok(result) => result.wrap_err("mock DHCP control server exited")?,
        Err(error) if !error.is_cancelled() => return Err(error).wrap_err("mock DHCP task failed"),
        _ => {}
    }
    weave_result?;
    if let Err(error) = core_result
        && !error.is_cancelled()
    {
        return Err(error).wrap_err("mock core task failed");
    }
    result
}

/// Exercises DHCP rejection or FMDS readiness and route failures through the real agent and Core
/// status RPCs with child-local environment overrides instead of global writes.
/// The DHCP case also verifies unchanged-request resubmission for sidecar restart repair and
/// same-version service MAC replacements received by the DHCP control mock.
async fn network_update_retries_the_same_configuration(fail_fmds_route: bool) -> eyre::Result<()> {
    let repo_root = std::env::var("REPO_ROOT")
        .or_else(|_| std::env::var("CONTAINER_REPO_ROOT"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."));
    eyre::ensure!(
        repo_root.join("dev/bin/ip").is_file(),
        "network recovery tests require repository fixtures; set REPO_ROOT to the checkout"
    );
    if std::env::var_os("NETWORK_RECOVERY_TEST_CHILD").is_none() {
        // Set the child's environment before its runtime starts. Calling the
        // shared environment fixture here would race unrelated test threads.
        let inherited_path =
            std::env::var_os("PATH").ok_or_else(|| eyre::eyre!("missing test PATH"))?;
        let fake_network = if fail_fmds_route {
            Some(fmds_route_failure_commands()?)
        } else {
            None
        };
        let path = std::env::join_paths(
            fake_network
                .iter()
                .map(|directory| directory.path().to_path_buf())
                .chain(std::iter::once(repo_root.join("dev/bin")))
                .chain(std::env::split_paths(&inherited_path)),
        )?;
        let mut command = tokio::process::Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                if fail_fmds_route {
                    "tests::full::fmds_failure_applies_quarantine_and_retries_the_same_network_configuration"
                } else {
                    "tests::full::service_dhcp_unavailability_retries_the_same_network_configuration"
                },
                "--nocapture",
            ])
            .env("NETWORK_RECOVERY_TEST_CHILD", "true")
            .env("DISABLE_TLS_ENFORCEMENT", "true")
            .env("IGNORE_MGMT_VRF", "true")
            .env("NO_DPU_CONTAINERS", "true")
            .env("PATH", path)
            .kill_on_drop(true);
        if let Some(directory) = &fake_network {
            command
                .env("FMDS_TEST_COMMAND_DIR", directory.path())
                .env("FMDS_TEST_FALLBACK_IP", repo_root.join("dev/bin/ip"))
                .env_remove("NO_DPU_ARMOS_NETWORK")
                .env_remove("NO_DPU_ARMOS_INTERFACE");
        }
        // Each failure/recovery phase allows 60 seconds; also allow startup
        // and cleanup without leaving a stuck child behind.
        let output = tokio::time::timeout(Duration::from_secs(210), command.output()).await??;
        eyre::ensure!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
            "network recovery test failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return Ok(());
    }

    let state = Arc::new(Mutex::new(State {
        // Fetched service interfaces require FNN in the DHCP retry scenario.
        virtualization_type: if fail_fmds_route {
            VpcVirtualizationType::EthernetVirtualizer
        } else {
            VpcVirtualizationType::Fnn
        },
        // Keep both scenarios IPv6-primary to exercise the DHCP-before-NVUE acceptance check.
        loopback_ip_override: Some("2001:db8::1"),
        reject_next_network_status: true,
        reject_dhcp_update: !fail_fmds_route,
        // Only the DHCP failure branch carries the service replacement under retry.
        include_service_vpc: !fail_fmds_route,
        service_mac_address: "02:00:00:00:00:01", // Seed the later MAC-only replacement.
        include_ipv6_tenant: true,
        quarantine_host: fail_fmds_route,
        ..Default::default()
    }));
    let (addr, server) = common::run_grpc_server(mock_core(state.clone())).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dhcp_addr = listener.local_addr()?;
    let dhcp_app = Router::new()
        .route(
            "/dhcp_server_control.DhcpServerControl/UpdateAndReloadConfig",
            post(handle_dhcp_update),
        )
        .route(
            "/dhcp_server_control.DhcpServerControl/GetDhcpTimestamps",
            post(|| async { common::respond(()) }),
        )
        .with_state(state.clone());
    let dhcp_server = tokio::spawn(async move { axum::serve(listener, dhcp_app).await });
    let result = async {
        let directory = tempfile::tempdir()?;
        let config_file = tempfile::NamedTempFile::new()?;
        let mut options =
            common::setup_agent_run_options(&addr, &directory, &config_file, false, &repo_root)?;
        let Some(crate::AgentCommand::Run(run)) = options.cmd.as_mut() else {
            eyre::bail!("test fixture did not configure an agent run");
        };
        run.dhcp_grpc_server = Some(format!("http://{dhcp_addr}"));
        if fail_fmds_route {
            // Failed FMDS updates can use the idle period when HBN remains
            // healthy. Keep both periods short without changing desired versions.
            let config = fs::read_to_string(config_file.path())?
                .replace("main-loop-idle-secs = 30", "main-loop-idle-secs = 1");
            fs::write(config_file.path(), config)?;
            let mut config_file = fs::OpenOptions::new().append(true).open(config_file.path())?;
            writeln!(config_file, "\n[fmds-armos-networking.config]")?;
            writeln!(config_file, "addresses = [\"169.254.169.254/30\", \"fd00:76b9::254/127\"]")?;
        }
        fs::create_dir_all(directory.path().join("var/support/forge-dhcp/conf"))?;
        let startup_path = directory.path().join(crate::nvue::PATH);
        // Seed an existing startup file to observe whether a failed update replaces it.
        const PREVIOUS_NETWORK: &str = "previous network configuration\n";
        fs::write(&startup_path, PREVIOUS_NETWORK)?;

        let agent = tokio::spawn(async move {
            if fail_fmds_route {
                // Use production command execution, but only the child-local
                // fake ip binary. No command can modify the host's networking.
                crate::dpu::REAL_KERNEL_NETWORKING
                    .scope((), crate::start(options))
                    .await
            } else {
                crate::start(options).await
            }
        });
        let result = async {
            // IPv6-primary DHCP rejection withholds NVUE and acknowledgment. FMDS readiness failure
            // leaves the version pending without withholding the quarantine update.
            let expected_error = if fail_fmds_route {
                "duplicate address detection failed for fd00:76b9::254"
            } else {
                "injected DHCP rejection"
            };
            let rejected = wait_for_network_status(&state, |status| {
                status.network_config_error.as_deref().is_some_and(|error| {
                    error.contains(expected_error)
                })
            })
            .await?;
            eyre::ensure!(
                rejected
                    .network_config_error
                    .as_deref()
                    .is_some_and(|error| { error.contains(expected_error) }),
                "unexpected network rejection: {rejected:?}"
            );
            // Failed DHCP or FMDS work cannot publish host or service acknowledgement.
            eyre::ensure!(
                rejected.network_config_version.is_none()
                    && rejected.instance_network_config_version.is_none()
                    && rejected.service_vpc_network_observation.is_none(),
                "rejected configuration was acknowledged: {rejected:?}"
            );
            if fail_fmds_route {
                let startup: Vec<serde_yaml::Value> =
                    serde_yaml::from_str(&fs::read_to_string(&startup_path)?)?;
                let config = &startup[1]["set"];
                assert!(config.is_mapping(), "missing NVUE set document: {startup:#?}");
                // Check the catch-all deny and its attachment, not merely that
                // NVUE saved some different configuration while FMDS was failing.
                let quarantine_acl = "p0004_security_policy_override_ipv6_host_ingress";
                let acl = &config["acl"][quarantine_acl];
                let rule = &acl["rule"]["2000"];
                assert!(rule["action"]["deny"].is_mapping(), "missing quarantine deny: {acl:#?}");
                assert_eq!(rule["match"]["ip"]["source-ip"].as_str(), Some("::/0"), "quarantine ACL: {acl:#?}");
                assert_eq!(rule["match"]["ip"]["dest-ip"].as_str(), Some("::/0"), "quarantine ACL: {acl:#?}");
                assert!(config["interface"]["pf0hpf_if"]["acl"][quarantine_acl]["outbound"].is_mapping(),
                    "quarantine ACL is not attached: {:#?}", config["interface"]);
                let directory = std::path::PathBuf::from(std::env::var("FMDS_TEST_COMMAND_DIR")?);
                // Verify that quarantine applies its required OVS restart while FMDS is failing.
                assert_eq!(fs::read_to_string(directory.join("ovs-restarts"))?, "restart ovs-vswitchd.service\n");
                // Verify that applying NVUE still starts the post-config health wait.
                assert!(state.lock().await.post_config_wait_seen,
                    "an applied NVUE update must retain the post-config health wait after FMDS failure");
                // Verify that failed DAD prevents route application.
                assert!(!directory.join("attempts").exists(), "DAD failure must precede route application");
            } else {
                // DHCP acceptance must precede replacing the existing IPv6-primary network.
                eyre::ensure!(
                    fs::read_to_string(&startup_path)? == PREVIOUS_NETWORK,
                    "DHCP rejection overwrote the existing network configuration"
                );
            }
            {
                let state = state.lock().await;
                let [(rejected_at, true), (retried_at, false), ..] =
                    state.network_status_reports.as_slice()
                else {
                    eyre::bail!(
                        "expected a successful status report after one rejected RPC: {:?}",
                        state.network_status_reports
                    );
                };
                // The shared fixture configures a one-second active period.
                // A failed status RPC must still wait before the next report.
                assert!(retried_at.duration_since(*rejected_at) >= Duration::from_secs(1));
            }

            let command_directory = if fail_fmds_route {
                let directory = std::path::PathBuf::from(std::env::var("FMDS_TEST_COMMAND_DIR")?);
                // Model the operator repairing the duplicate outside the agent.
                // The agent must not delete the address or bypass DAD itself.
                fs::remove_file(directory.join("reject-dad"))?;
                let route_rejected = wait_for_network_status(&state, |status| {
                    status.network_config_error.as_deref().is_some_and(|error| {
                        error.contains("injected FMDS route failure")
                    })
                }).await?;
                assert!(route_rejected.network_config_version.is_none()
                    && route_rejected.instance_network_config_version.is_none());
                // Wait for a second failed route attempt and its completed status
                // RPC, so clearing the failure cannot race the fake command itself.
                let failed_report_count = state.lock().await.network_status_reports.len();
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let attempts = fs::read_to_string(directory.join("attempts"))?;
                        if attempts.lines().count() >= 2
                            && state.lock().await.network_status_reports.len() > failed_report_count
                        {
                            return Ok::<_, eyre::Report>(());
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }).await??;
                let attempts = fs::read_to_string(directory.join("attempts"))?;
                eyre::ensure!(
                    attempts.lines().count() >= 2,
                    "FMDS route was not retried: {attempts}"
                );
                const EXPECTED_ROUTE: &str = "-6 route add 2001:db8:7176::/64 dev pf0dpu1 via fd00:76b9::255 src fd00:76b9::254";
                eyre::ensure!(
                    attempts.lines().all(|request| request == EXPECTED_ROUTE),
                    "unexpected FMDS route command: {attempts}"
                );
                eyre::ensure!(!agent.is_finished(), "agent exited on a transient FMDS error");
                Some(directory)
            } else {
                None
            };

            // Clear only the injected failure: no configuration or version changes.
            if let Some(directory) = &command_directory {
                fs::remove_file(directory.join("reject"))?;
            } else {
                state.lock().await.reject_dhcp_update = false;
            }
            // Wait for a later iteration to acknowledge the same desired versions after recovery.
            let applied = wait_for_network_status(&state, |status| {
                status.network_config_version.as_deref() == Some(DHCP_GATE_CONFIG_VERSION)
                    && status.instance_network_config_version.as_deref()
                        == Some(DHCP_GATE_CONFIG_VERSION)
            })
            .await?;
            // Verify that the recovered acknowledgment no longer reports a network error.
            eyre::ensure!(
                applied.network_config_error.is_none(),
                "acknowledged configuration still reports an error: {applied:?}"
            );
            // Only the DHCP scenario carries services, so verify its recovered generation and endpoint identity.
            if !fail_fmds_route {
                let report = applied
                    .service_vpc_network_observation
                    .as_ref()
                    .expect("DHCP recovery reports applied service networking");
                assert_eq!(
                    report.network_config_version.as_deref(),
                    Some(DHCP_GATE_CONFIG_VERSION)
                );
                assert_eq!(report.interfaces.len(), 1);
                assert_eq!(
                    report.interfaces[0]
                        .internal_uuid
                        .as_ref()
                        .expect("applied endpoint identity")
                        .value,
                    "22222222-2222-2222-2222-222222222222"
                );
            }
            // Verify that recovery replaced the startup file with parseable YAML instead of only
            // reporting versions.
            let startup = fs::read_to_string(&startup_path)?;
            eyre::ensure!(
                startup != PREVIOUS_NETWORK,
                "supported update did not replace the startup file"
            );
            serde_yaml::from_str::<Vec<serde_yaml::Value>>(&startup)?;
            if let Some(directory) = command_directory {
                let attempts = fs::read_to_string(directory.join("attempts"))?;
                let requests: Vec<_> = attempts.lines().collect();
                eyre::ensure!(
                    requests.len() >= 3 && requests.iter().all(|request| *request == requests[0]),
                    "FMDS recovery changed the retried route: {attempts}"
                );
                // Once acknowledged, the same version must stop issuing route
                // commands. Another status RPC proves a later tick ran.
                let report_count = state.lock().await.network_status_reports.len();
                tokio::time::timeout(Duration::from_secs(10), async {
                    while state.lock().await.network_status_reports.len() <= report_count {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await?;
                assert_eq!(fs::read_to_string(directory.join("attempts"))?, attempts);
                assert_eq!(fs::read_to_string(directory.join("ovs-restarts"))?, "restart ovs-vswitchd.service\n",
                    "retrying FMDS must not repeat an already-completed OVS transition");
            } else {
                // The recovery must resubmit the byte-identical complete service replacement,
                // including its fixed listener and reservation rather than only host state.
                let (accepted_request, accepted_update_count) = {
                    let state = state.lock().await;
                    let rejected_request = state
                        .dhcp_updates
                        .iter()
                        .find(|(rejected, _)| *rejected)
                        .expect("DHCP received a rejected update");
                    let accepted_request = state
                        .dhcp_updates
                        .iter()
                        .find(|(rejected, _)| !rejected)
                        .expect("DHCP received an accepted retry");
                    assert_eq!(rejected_request.1, accepted_request.1);
                    (accepted_request.1.clone(), state.dhcp_updates.len())
                };
                assert!(
                    accepted_request
                        .windows(b"iface_svc_0".len())
                        .any(|window| window == b"iface_svc_0"),
                    "retried DHCP request omitted the fixed service listener"
                );
                assert!(
                    accepted_request
                        .windows(b"02:00:00:00:00:01".len())
                        .any(|window| window == b"02:00:00:00:00:01"),
                    "retried DHCP request omitted the service reservation"
                );

                // An unchanged later tick must resubmit the same complete state for sidecar restart repair.
                let unchanged_request = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let state = state.lock().await;
                        if let Some((_, request)) =
                            state.dhcp_updates.get(accepted_update_count)
                        {
                            break request.clone();
                        }
                        drop(state);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await?;
                assert_eq!(unchanged_request, accepted_request);

                // Change only the service MAC while retaining every explicit response version.
                let changed_update_count = {
                    let mut state = state.lock().await;
                    state.service_mac_address = "02:00:00:00:00:03";
                    state.dhcp_updates.len()
                };
                // Wait for the MAC-only response to reach the DHCP control transport.
                let changed_request = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let state = state.lock().await;
                        if let Some((_, request)) = state.dhcp_updates[changed_update_count..]
                            .iter()
                            .find(|(_, request)| {
                                request
                                    .windows(b"02:00:00:00:00:03".len())
                                    .any(|window| window == b"02:00:00:00:00:03")
                            })
                        {
                            break request.clone();
                        }
                        drop(state);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await?;
                // Verify that the changed replacement removes the previous reservation MAC.
                assert_ne!(changed_request, accepted_request);
                assert!(
                    !changed_request
                        .windows(b"02:00:00:00:00:01".len())
                        .any(|window| window == b"02:00:00:00:00:01"),
                    "MAC-only replacement retained the previous reservation"
                );
            }
            Ok::<_, eyre::Report>(())
        }
        .await;
        agent.abort();
        match agent.await {
            Ok(Err(error)) => {
                return Err(error).wrap_err("agent exited before reconciliation completed");
            }
            Err(error) if !error.is_cancelled() => return Err(error).wrap_err("agent task failed"),
            _ => {}
        }
        result
    }
    .await;
    dhcp_server.abort();
    server.abort();
    match dhcp_server.await {
        Ok(result) => result.wrap_err("mock DHCP control server exited")?,
        Err(error) if !error.is_cancelled() => return Err(error).wrap_err("mock DHCP task failed"),
        _ => {}
    }
    if let Err(error) = server.await
        && !error.is_cancelled()
    {
        return Err(error).wrap_err("mock core task failed");
    }
    result
}

/// Builds a child-local `crictl` that keeps NVUE apply failing while a marker exists,
/// so the full-agent test can distinguish saved desired YAML from simulated applied YAML.
/// It can also hold a successful apply while a newer desired response is fetched.
fn hbn_apply_failure_commands() -> eyre::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir()?;
    let script = directory.path().join("crictl");
    // Simulate NVUE commands while keeping pending YAML separate from applied YAML.
    fs::write(
        &script,
        r#"#!/bin/sh
set -eu
command_dir="$HBN_APPLY_TEST_COMMAND_DIR"
if [ "$#" -ge 5 ] && [ "$1" = exec ] && [ "$3" = nv ] && [ "$4" = config ]; then
    case "$5" in
        replace)
            [ "$#" -eq 6 ] || exit 2
            root=$(cat "$command_dir/hbn-root")
            cp "$root$6" "$command_dir/pending.yaml"
            ;;
        diff)
            [ "$#" -eq 5 ] || exit 2
            if ! cmp -s "$command_dir/pending.yaml" "$command_dir/applied.yaml"; then
                printf '%s\n' 'configuration changed'
            fi
            ;;
        apply)
            [ "$#" -eq 6 ] && [ "$6" = -y ] || exit 2
            if [ -f "$command_dir/reject" ]; then
                printf '%s\n' apply-failed >> "$command_dir/attempts"
                printf '%s\n' 'injected NVUE apply failure' >&2
                exit 1
            fi
            if [ -f "$command_dir/hold-apply" ]; then
                : > "$command_dir/apply-started"
                while [ -f "$command_dir/hold-apply" ]; do sleep 0.05; done
            fi
            cp "$command_dir/pending.yaml" "$command_dir/applied.yaml"
            printf '%s\n' apply-succeeded >> "$command_dir/attempts"
            ;;
        detach)
            [ "$#" -eq 5 ] || exit 2
            rm -f "$command_dir/pending.yaml"
            ;;
        *) exit 2 ;;
    esac
    exit 0
fi
if [ "$#" -eq 5 ] && [ "$1" = exec ] && [ "$3" = supervisorctl ] \
    && [ "$4" = restart ] && [ "$5" = nl2doca ]; then
    printf '%s\n' restart-nl2doca >> "$command_dir/attempts"
    exit 0
fi
exec "$HBN_APPLY_TEST_FALLBACK_CRICTL" "$@"
"#,
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    // Reject the initial apply until the test removes this marker for the retry.
    fs::write(
        directory.path().join("reject"),
        "reject NVUE apply until the recovery phase\n",
    )?;
    Ok(directory)
}

/// Keep networking and service commands child-local while exposing DAD failure,
/// route failure, and the OVS restart independently to the reconciliation test.
fn fmds_route_failure_commands() -> eyre::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir()?;
    let script = directory.path().join("ip");
    fs::write(
        &script,
        r#"#!/bin/sh
set -eu
case "$*" in
    '-j link show'|'-j addr show dev pf0dpu1')
        if [ -f "$FMDS_TEST_COMMAND_DIR/reject-dad" ]; then
            cat "$FMDS_TEST_COMMAND_DIR/interface-dadfailed.json"
        else
            cat "$FMDS_TEST_COMMAND_DIR/interface.json"
        fi
        ;;
    '-j -4 route show dev pf0dpu1'|'-j -6 route show dev pf0dpu1')
        route_file="$FMDS_TEST_COMMAND_DIR/route$2"
        if [ -f "$route_file" ]; then cat "$route_file"; else printf '[]\n'; fi
        ;;
    '-4 route add '*|'-6 route add '*)
        [ "$5" = dev ] && [ "$6" = pf0dpu1 ] && [ "$7" = via ] && [ "$9" = src ] || exit 2
        if [ "$1" = -6 ]; then
            printf '%s\n' "$*" >> "$FMDS_TEST_COMMAND_DIR/attempts"
            if [ -f "$FMDS_TEST_COMMAND_DIR/reject" ]; then
                printf 'injected FMDS route failure\n' >&2
                exit 1
            fi
        fi
        printf '[{"dst":"%s","dev":"%s","gateway":"%s","prefsrc":"%s","protocol":"boot","flags":[]}]\n' "$4" "$6" "$8" "${10}" > "$FMDS_TEST_COMMAND_DIR/route$1"
        ;;
    *) exec "$FMDS_TEST_FALLBACK_IP" "$@" ;;
esac
"#,
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    // Never invoke the host's systemctl. The transition restart is observable
    // even though this fixture intentionally stops at NVUE startup-file output.
    let systemctl = directory.path().join("systemctl");
    fs::write(
        &systemctl,
        r#"#!/bin/sh
set -eu
[ "$*" = 'restart ovs-vswitchd.service' ] || exit 2
printf '%s\n' "$*" >> "$FMDS_TEST_COMMAND_DIR/ovs-restarts"
"#,
    )?;
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755))?;
    fs::write(
        directory.path().join("reject-dad"),
        "duplicate IPv6 address until operator repair\n",
    )?;
    fs::write(
        directory.path().join("reject"),
        "reject IPv6 route until recovery\n",
    )?;
    let mut interface = serde_json::json!([{
        "ifindex": 7, "ifname": "pf0dpu1", "flags": ["UP"], "mtu": 1500,
        "qdisc": "noqueue", "operstate": "UP", "group": "default",
        "address": "02:00:00:00:00:07", "broadcast": "ff:ff:ff:ff:ff:ff",
        "addr_info": [
            {"family": "inet", "local": "169.254.169.254", "prefixlen": 30,
             "scope": "global", "valid_life_time": 4294967295_u32,
             "preferred_life_time": 4294967295_u32},
            {"family": "inet6", "local": "fd00:76b9::254", "prefixlen": 127,
             "scope": "global", "valid_life_time": 4294967295_u32,
             "preferred_life_time": 4294967295_u32}
        ]
    }]);
    fs::write(
        directory.path().join("interface.json"),
        serde_json::to_vec(&interface)?,
    )?;
    // The address exists in both snapshots; only the kernel's DAD result changes
    // after external repair, so readiness cannot be confused with assignment.
    interface[0]["addr_info"][1]["dadfailed"] = true.into();
    fs::write(
        directory.path().join("interface-dadfailed.json"),
        serde_json::to_vec(&interface)?,
    )?;
    Ok(directory)
}

async fn handle_dhcp_update(
    AxumState(state): AxumState<Arc<Mutex<State>>>,
    body: Bytes,
) -> axum::response::Response {
    let mut state = state.lock().await;
    let rejected = state.reject_dhcp_update;
    // Compare the complete request bytes after recovery; only the mock's
    // availability changes, not the DHCP configuration the agent submits.
    state.dhcp_updates.push((rejected, body));
    if rejected {
        return (
            [
                ("content-type", "application/grpc"),
                ("grpc-status", "14"),
                ("grpc-message", "injected%20DHCP%20rejection"),
            ],
            "",
        )
            .into_response();
    }
    common::respond(()).into_response()
}

/// Waits for a matching report received by the Core mock. A timeout includes
/// the last report so a missing transition can be diagnosed from the failure.
async fn wait_for_network_status(
    state: &Arc<Mutex<State>>,
    matches: impl Fn(&rpc::forge::DpuNetworkStatus) -> bool,
) -> eyre::Result<rpc::forge::DpuNetworkStatus> {
    let result = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let status = state.lock().await.last_network_status.clone();
            if let Some(status) = status
                && matches(&status)
            {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    match result {
        Ok(status) => Ok(status),
        Err(error) => {
            let state = state.lock().await;
            Err(error).wrap_err_with(|| {
                format!(
                    "timed out waiting for expected DPU network status; last report: {:?}",
                    state.last_network_status
                )
            })
        }
    }
}

// All of the new tests are leveraging nvue for configs, regardless
// of template, so have a test_nvue_generic that just takes a virtualization
// type.
async fn test_nvue_generic(
    virtualization_type: VpcVirtualizationType,
    expected: &str,
) -> eyre::Result<()> {
    let out = run_common_parts(virtualization_type, false).await?;
    if out.is_skip {
        return Ok(());
    }

    // Make sure the nvue startup file was written where
    // it was supposed to be written (crate::nvue::PATH
    // within the test-specific temp dir).
    let td = out.hbn_root_dir.unwrap();
    let hbn_root = td.path();
    let startup_yaml = hbn_root.join(crate::nvue::PATH);
    assert!(
        startup_yaml.exists(),
        "could not find {} startup_yaml at path: {:?}",
        virtualization_type,
        startup_yaml.to_str()
    );

    // And now check that the output nvue config YAML
    // is actually valid YAML. If it's not, write out
    // whatever the error is to ERR_FILE, so we can go
    // check and see what's up.
    const ERR_FILE: &str = "/tmp/test_nvue_startup.yaml";
    let startup_yaml = fs::read_to_string(startup_yaml)?;
    let yaml_obj: Vec<serde_yaml::Value> = serde_yaml::from_str(&startup_yaml)
        .inspect_err(|_| {
            let mut f = fs::File::create(ERR_FILE).unwrap();
            f.write_all(startup_yaml.as_bytes()).unwrap();
        })
        .wrap_err_with(|| format!("YAML parser error. output written to {ERR_FILE}"))?;
    assert_eq!(yaml_obj.len(), 2); // 'header' and 'set'

    let r = compare_lines(startup_yaml.as_str(), expected, None);
    eprint!("Diff output:\n{}", r.report());
    assert!(
        r.is_identical(),
        "generated startup_yaml does not match expected startup_yaml for {virtualization_type}"
    );

    Ok(())
}

// Query the FMDS endpoint to retrieve tenant metadata
// and make sure it matches expected values. run_common_parts
// launches the forge_dpu_agent, and by passing in true to run_common_parts,
// we are asking it to launch the metadata service. run_common_parts also launches
// a gRPC server that returns data in response to GetManagedHostNetworkConfig call,
// and that data populates the data retrieved by the metadata endpoint server.
#[tokio::test(flavor = "multi_thread")]
// Test retrieving instance metadata using FMDS
async fn test_fmds_get_data() -> eyre::Result<()> {
    let out = run_common_parts(VpcVirtualizationType::EthernetVirtualizer, true).await?;
    if out.is_skip {
        return Ok(());
    }

    // Test get hostname
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build_http();
    let request: hyper::Request<Full<Bytes>> = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri("http://0.0.0.0:7777/latest/meta-data/hostname".to_string())
        .body("".into())
        .unwrap();

    let response = client.request(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_str = std::str::from_utf8(&body).unwrap();

    assert_eq!(body_str, "9afaedd3-b36e-4603-a029-8b94a82b89a0");

    // Test get instance name
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build_http();
    let request: hyper::Request<Full<Bytes>> = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri("http://0.0.0.0:7777/latest/meta-data/instance-name".to_string())
        .body("".into())
        .unwrap();

    let response = client.request(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_str = std::str::from_utf8(&body).unwrap();

    assert_eq!(body_str, "test-instance");

    // Core reports IPv6 first here, but FMDS still exposes each family through its own category.
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build_http();
    let request: hyper::Request<Full<Bytes>> = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri("http://0.0.0.0:7777/latest/meta-data/public-ipv4".to_string())
        .body("".into())
        .unwrap();

    let response = client.request(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_str = std::str::from_utf8(&body).unwrap();

    assert_eq!(body_str, "10.217.104.146");

    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build_http();
    let request: hyper::Request<Full<Bytes>> = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri("http://0.0.0.0:7777/latest/meta-data/public-ipv6".to_string())
        .body("".into())
        .unwrap();

    let response = client.request(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_str = std::str::from_utf8(&body).unwrap();

    assert_eq!(body_str, "2001:db8::146");

    // Test get machine_id
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build_http();
    let request: hyper::Request<Full<Bytes>> = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri("http://0.0.0.0:7777/latest/meta-data/machine-id".to_string())
        .body("".into())
        .unwrap();

    let response = client.request(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_str = std::str::from_utf8(&body).unwrap();

    assert_eq!(
        body_str,
        "fm100htjsaledfasinabqqer70e2ua5ksqj4kfjii0v0a90vulps48c1h7g"
    );

    // Test get instance-id
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build_http();
    let request: hyper::Request<Full<Bytes>> = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri("http://0.0.0.0:7777/latest/meta-data/instance-id".to_string())
        .body("".into())
        .unwrap();

    let response = client.request(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_str = std::str::from_utf8(&body).unwrap();

    assert_eq!(body_str, "9afaedd3-b36e-4603-a029-8b94a82b89a0");

    // Test get asn
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build_http();
    let request: hyper::Request<Full<Bytes>> = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri("http://0.0.0.0:7777/latest/meta-data/asn".to_string())
        .body("".into())
        .unwrap();

    let response = client.request(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_str = std::str::from_utf8(&body).unwrap();

    assert_eq!(body_str, "65535");

    // Test get sitename
    let client = hyper_util::client::legacy::Client::builder(TokioExecutor::new()).build_http();
    let request: hyper::Request<Full<Bytes>> = hyper::Request::builder()
        .method(hyper::Method::GET)
        .uri("http://0.0.0.0:7777/latest/meta-data/sitename".to_string())
        .body("".into())
        .unwrap();

    let response = client.request(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);

    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body_str = std::str::from_utf8(&body).unwrap();

    assert_eq!(body_str, "testsite");

    Ok(())
}

/// A failed FMDS push must not be acknowledged to Core as the applied instance config, while
/// the network acknowledgements an instance release waits for are still sent. Until FMDS has
/// accepted the instance, the report names the version that matches no instance config. The
/// retry that FMDS accepts must then be acknowledged without any change to the desired
/// configuration.
#[tokio::test(flavor = "multi_thread")]
async fn fmds_push_failure_withholds_the_instance_config_acknowledgement_until_a_retry_succeeds()
-> eyre::Result<()> {
    // The IPv6 loopback fixture pins the network configuration version and the DHCP control
    // server accepts every update, so the agent acknowledges the network configuration
    // throughout.
    let state = Arc::new(Mutex::new(State {
        loopback_ip_override: Some("2001:db8::1"),
        ..Default::default()
    }));
    let (addr, core) = common::run_grpc_server(mock_core(state.clone())).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dhcp_addr = listener.local_addr()?;
    let dhcp_app = Router::new()
        .route(
            "/dhcp_server_control.DhcpServerControl/UpdateAndReloadConfig",
            post(handle_dhcp_update),
        )
        .route(
            "/dhcp_server_control.DhcpServerControl/GetDhcpTimestamps",
            post(|| async { common::respond(()) }),
        )
        .with_state(state.clone());
    let dhcp_server = tokio::spawn(async move { axum::serve(listener, dhcp_app).await });

    let directory = tempfile::tempdir()?;
    let config_file = tempfile::NamedTempFile::new()?;
    let Some(mut options) = common::setup_agent_run_env(&addr, &directory, &config_file, false)?
    else {
        dhcp_server.abort();
        core.abort();
        return Ok(());
    };
    fs::create_dir_all(directory.path().join("var/support/forge-dhcp/conf"))?;
    // A bound socket that is not listening refuses connections, so every push to the
    // external FMDS fails until `listen` below.
    let fmds_socket = tokio::net::TcpSocket::new_v4()?;
    fmds_socket.bind("127.0.0.1:0".parse()?)?;
    let fmds_addr = fmds_socket.local_addr()?;
    let Some(crate::AgentCommand::Run(run)) = options.cmd.as_mut() else {
        eyre::bail!("test fixture did not configure an agent run");
    };
    run.fmds_grpc_server = Some(format!("http://{fmds_addr}"));
    run.dhcp_grpc_server = Some(format!("http://{dhcp_addr}"));

    let agent = tokio::spawn(crate::start(options));
    // Save the result until the agent and the mock servers have been stopped.
    let mut fmds = None;
    let result = async {
        // The extension service version comes from the instance metadata an iteration pushes,
        // so its presence shows the report follows a failed push of the instance rather than
        // an iteration that ran before the metadata was fetched.
        let unpushed = wait_for_network_status(&state, |status| {
            status.network_config_version.as_deref() == Some(DHCP_GATE_CONFIG_VERSION)
                && status.dpu_extension_service_version.is_some()
        })
        .await?;
        // Core reads a missing version as synced, so the report must carry the invalid one.
        let unaccepted = config_version::ConfigVersion::invalid().version_string();
        eyre::ensure!(
            unpushed.instance_config_version.as_deref() == Some(unaccepted.as_str()),
            "instance config not reported as unaccepted while FMDS was unreachable: {unpushed:?}"
        );
        eyre::ensure!(
            unpushed.instance_network_config_version.as_deref() == Some(DHCP_GATE_CONFIG_VERSION),
            "FMDS failure withheld the instance network acknowledgement: {unpushed:?}"
        );

        // Only FMDS availability changes. A later iteration must push the same instance and
        // acknowledge it while retaining the same network acknowledgements.
        let (_, server, mut pushed) =
            crate::fmds_client::test::serve_fmds(fmds_socket.listen(1024)?, false);
        fmds = Some(server);
        let acknowledged = wait_for_network_status(&state, |status| {
            status.instance_config_version.as_deref() == Some(INSTANCE_CONFIG_VERSION)
        })
        .await?;
        eyre::ensure!(
            acknowledged.network_config_version == unpushed.network_config_version
                && acknowledged.instance_network_config_version
                    == unpushed.instance_network_config_version,
            "FMDS recovery changed the network acknowledgements: {acknowledged:?}"
        );
        // The push precedes the report in an iteration, so FMDS already holds the instance.
        let update = pushed.try_recv()?;
        eyre::ensure!(
            update.instance_name.as_deref() == Some("test-instance"),
            "FMDS accepted an unexpected instance: {update:?}"
        );
        eyre::ensure!(!agent.is_finished(), "agent exited during FMDS recovery");
        Ok::<_, eyre::Report>(())
    }
    .await;
    agent.abort();
    dhcp_server.abort();
    core.abort();
    if let Some(fmds) = fmds {
        fmds.abort();
    }
    result
}

// run_common_parts exists, because most of the test is
// shared between the [legacy] ETV files mechanism and the
// new nvue templating mechanism.
async fn run_common_parts(
    virtualization_type: VpcVirtualizationType,
    test_metadata_service: bool,
) -> eyre::Result<TestOut> {
    let state: Arc<Mutex<State>> = Arc::new(Mutex::new(Default::default()));
    state.lock().await.virtualization_type = virtualization_type;

    let (addr, join_handle) = common::run_grpc_server(mock_core(state.clone())).await?;

    let td: tempfile::TempDir = tempfile::tempdir()?;
    let agent_config_file = tempfile::NamedTempFile::new()?;
    let opts =
        match common::setup_agent_run_env(&addr, &td, &agent_config_file, test_metadata_service) {
            Ok(Some(opts)) => opts,
            Ok(None) => {
                return Ok(TestOut {
                    is_skip: true,
                    ..Default::default()
                });
            }
            Err(e) => {
                return Err(e);
            }
        };

    // Start forge-dpu-agent
    tokio::spawn(async move {
        if let Err(e) = crate::start(opts).await {
            tracing::error!(error = ?e, "Failed to start DPU agent");
        }
    });

    // Wait until we report health at least 2 times
    // At that point in time the first configuration should have been applied
    // and the check for updates should have occured
    let start = std::time::Instant::now();
    loop {
        let statel = state.lock().await;
        if statel.num_health_reports.load(Ordering::SeqCst) > 1
            && statel.num_netconf_fetches.load(Ordering::SeqCst) > 1
        {
            break;
        }

        if start.elapsed() > std::time::Duration::from_secs(60) {
            return Err(eyre::eyre!(
                "health report was not sent 2 times in 30s. state: {:?}",
                statel
            ));
        }

        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    join_handle.abort();

    // The gRPC calls were made
    let statel = state.lock().await;
    assert!(statel.has_discovered);
    assert!(statel.has_checked_for_upgrade);
    assert!(statel.num_health_reports.load(Ordering::SeqCst) > 1);
    // Since Network config fetching runs in a separate task, it might not have
    // happened 2 times but just a single time
    assert!(statel.num_netconf_fetches.load(Ordering::SeqCst) > 0);
    assert!(statel.num_get_dpu_ips.load(Ordering::SeqCst) > 0);
    // The embedded FMDS accepts every update, so each report acknowledges the instance config
    // the same iteration pushed.
    assert_eq!(
        statel
            .last_network_status
            .as_ref()
            .and_then(|status| status.instance_config_version.as_deref()),
        Some(INSTANCE_CONFIG_VERSION)
    );
    Ok(TestOut {
        is_skip: false,
        hbn_root_dir: Some(td),
    })
}

fn mock_core(state: Arc<Mutex<State>>) -> Router {
    Router::new()
        .route("/up", get(handle_up))
        .route(
            ::rpc::service_path!("DiscoverMachine"),
            post(handle_discover),
        )
        .route(
            ::rpc::service_path!("GetManagedHostNetworkConfig"),
            post(handle_netconf),
        )
        .route(
            ::rpc::service_path!("RecordDpuNetworkStatus"),
            post(handle_record_netstat),
        )
        .route(
            ::rpc::service_path!("DpuAgentUpgradeCheck"),
            post(handle_dpu_agent_upgrade_check),
        )
        .route(
            ::rpc::service_path!("UpdateAgentReportedInventory"),
            post(handle_update_agent_reported_inventory),
        )
        .route(
            ::rpc::service_path!("GetDpuInfoList"),
            post(handle_get_dpu_info_list),
        )
        .route(
            ::rpc::service_path!("FindInterfaces"),
            post(handle_find_interfaces),
        )
        // CarbideApiClient needs a working Version route for connection retrying
        .route(::rpc::service_path!("Version"), post(handle_version))
        .fallback(handler)
        .with_state(state)
}

/// Health check. When this responds we know the mock server is ready.
async fn handle_up() -> &'static str {
    "OK"
}

async fn handle_discover(AxumState(state): AxumState<Arc<Mutex<State>>>) -> impl IntoResponse {
    state.lock().await.has_discovered = true;
    common::respond(rpc::forge::MachineDiscoveryResult {
        machine_id: Some(
            "fm100dsasb5dsh6e6ogogslpovne4rj82rp9jlf00qd7mcvmaadv85phk3g"
                .parse()
                .unwrap(),
        ),
        machine_certificate: None,
        attest_key_challenge: None,
        machine_interface_id: None,
    })
}

async fn handle_version() -> impl IntoResponse {
    common::respond(rpc::forge::BuildInfo {
        capabilities: vec![],
        runtime_config: Some(rpc::forge::RuntimeConfig {
            sitename: Some("testsite".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    })
}

// This mock omits `addresses` by default to exercise the rolling-upgrade fallback for older Core
// versions. IPv6 tenant fixtures populate `addresses`.
#[allow(deprecated)]
async fn handle_netconf(AxumState(state): AxumState<Arc<Mutex<State>>>) -> impl IntoResponse {
    {
        state
            .lock()
            .await
            .num_netconf_fetches
            .fetch_add(1, Ordering::SeqCst);
    }
    let (
        virtualization_type,
        loopback_ip_override,
        include_ipv6_tenant,
        quarantine_host,
        accepted_lldp_snapshot_fingerprint,
        astra_config,
        deny_prefix_override,
        include_service_vpc,
        remove_service_interfaces,
        service_mac_address,
        service_nsg_version,
    ) = {
        let state = state.lock().await;
        (
            state.virtualization_type,
            state.loopback_ip_override,
            state.include_ipv6_tenant,
            state.quarantine_host,
            state.accepted_lldp_snapshot_fingerprint.clone(),
            state.astra_config.clone(),
            state.deny_prefix_override,
            state.include_service_vpc,
            state.remove_service_interfaces,
            state.service_mac_address,
            state.service_nsg_version,
        )
    };
    let config_version = if loopback_ip_override.is_some() {
        DHCP_GATE_CONFIG_VERSION.to_string()
    } else {
        format!("V{}-T{}", 1, now().timestamp_micros())
    };

    let vpc_peer_prefixes = match virtualization_type {
        VpcVirtualizationType::EthernetVirtualizer => {
            vec!["10.217.6.176/29".to_string()]
        }
        VpcVirtualizationType::Fnn => {
            vec![]
        }
        _ => vec![],
    };

    let vpc_peer_vnis = match virtualization_type {
        VpcVirtualizationType::EthernetVirtualizer => {
            vec![]
        }
        VpcVirtualizationType::Fnn => {
            println!("Setting vpc_peer_vnis to fnn");
            vec![1025186, 1025197]
        }
        _ => vec![],
    };

    let admin_interface_prefix: IpNetwork = "192.168.0.12/32".parse().unwrap();
    let svi_ip = IpAddr::from_str("192.168.0.3").unwrap();

    let admin_interface = rpc::forge::FlatInterfaceConfig {
        function_type: rpc::forge::InterfaceFunctionType::Physical.into(),
        vlan_id: 10,
        vni: 10100,
        vpc_vni: 10101,
        gateway: Some("192.168.0.0/16".to_string()),
        ip: Some("192.168.0.12".to_string()),
        interface_prefix: Some(admin_interface_prefix.to_string()),
        virtual_function_id: None,
        vpc_prefixes: vec![],
        vpc_peer_prefixes: vec![],
        vpc_peer_vnis: vec![1025186, 1025197],
        prefix: Some("192.168.0.1/32".to_string()),
        fqdn: "host1".to_string(),
        booturl: loopback_ip_override.map(|_| "http://[2001:db8::80]/boot.efi".to_string()),
        tenant_dhcp_options: None,
        svi_ip: get_svi_ip(&Some(svi_ip), virtualization_type, false, 28)
            .unwrap()
            .map(|ip| ip.to_string()),
        tenant_vrf_loopback_ip: Some("10.1.1.1".to_string()),
        is_l2_segment: false,
        network_security_group: None,
        internal_uuid: None,
        mtu: None,
        ipv6_interface_config: None,
        vpc_routing_profile: None,
        interface_routing_profile: None,
        addresses: vec![],
        vpc_nat_anchor: None,
        vpc_gw_addresses: vec![],
    };
    assert_eq!(admin_interface.svi_ip, None);

    let tenant_interface_prefix: IpNetwork = "192.168.1.12/32".parse().unwrap();

    let mut tenant_interface = rpc::forge::FlatInterfaceConfig {
        function_type: rpc::forge::InterfaceFunctionType::Physical.into(),
        vlan_id: 10,
        vni: 10100,
        vpc_vni: 10101,
        gateway: Some("192.168.1.0/16".to_string()),
        ip: Some("192.168.1.12".to_string()),
        interface_prefix: Some(tenant_interface_prefix.to_string()),
        virtual_function_id: None,
        vpc_prefixes: vec![],
        vpc_peer_prefixes,
        vpc_peer_vnis,
        prefix: Some("192.168.1.1/32".to_string()),
        fqdn: "host1".to_string(),
        // IPv6-primary tenants need the same explicit IPv6 boot URL as the admin fixture;
        // their IPv4-only service discovery cannot generate one.
        booturl: loopback_ip_override.map(|_| "http://[2001:db8::80]/boot.efi".to_string()),
        tenant_dhcp_options: None,
        svi_ip: get_svi_ip(&Some(svi_ip), virtualization_type, false, 28)
            .unwrap()
            .map(|ip| ip.to_string()),
        tenant_vrf_loopback_ip: Some("10.1.1.1".to_string()),
        is_l2_segment: false,
        network_security_group: Some(FlatInterfaceNetworkSecurityGroupConfig {
            id: "5b931164-d9c6-11ef-8292-232e57575621".to_string(),
            version: "V1-1".to_string(),
            source: rpc::forge::NetworkSecurityGroupSource::NsgSourceVpc.into(),
            stateful_egress: true,
            rules: vec![rpc::forge::ResolvedNetworkSecurityGroupRule {
                src_prefixes: vec!["0.0.0.0/0".to_string()],
                dst_prefixes: vec!["0.0.0.0/0".to_string()],
                rule: Some(rpc::forge::NetworkSecurityGroupRuleAttributes {
                    id: Some("anything".to_string()),
                    direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                        .into(),
                    ipv6: false,
                    src_port_start: Some(80),
                    src_port_end: Some(81),
                    dst_port_start: Some(80),
                    dst_port_end: Some(81),
                    protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                    action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                    priority: 9001,
                    source_net: Some(
                        rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                            "0.0.0.0/0".to_string(),
                        ),
                    ),
                    destination_net: Some(
                        rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                            "0.0.0.0/0".to_string(),
                        ),
                    ),
                }),
            },
            rpc::forge::ResolvedNetworkSecurityGroupRule {
                src_prefixes: vec!["0.0.0.0/0".to_string()],
                dst_prefixes: vec!["1.0.0.0/0".to_string()],
                rule: Some(rpc::forge::NetworkSecurityGroupRuleAttributes {
                    id: Some("anything".to_string()),
                    direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionEgress
                        .into(),
                    ipv6: false,
                    src_port_start: Some(80),
                    src_port_end: Some(81),
                    dst_port_start: Some(80),
                    dst_port_end: Some(81),
                    protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                    action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                    priority: 9001,
                    source_net: Some(
                        rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                            "1.0.0.0/0".to_string(),
                        ),
                    ),
                    destination_net: Some(
                        rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                            "1.0.0.0/0".to_string(),
                        ),
                    ),
                }),
            },
            rpc::forge::ResolvedNetworkSecurityGroupRule {
                src_prefixes: vec!["0.0.0.0/0".to_string()],
                dst_prefixes: vec!["1.0.0.0/0".to_string()],
                rule: Some(rpc::forge::NetworkSecurityGroupRuleAttributes {
                    id: Some("anything".to_string()),
                    direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionEgress
                        .into(),
                    ipv6: false,
                    src_port_start: None,
                    src_port_end: None,
                    dst_port_start: Some(8080),
                    dst_port_end: Some(8080),
                    protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                    action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                    priority: 9001,
                    source_net: Some(
                        rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                            "1.0.0.0/0".to_string(),
                        ),
                    ),
                    destination_net: Some(
                        rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                            "1.0.0.0/0".to_string(),
                        ),
                    ),
                }),
            },
            rpc::forge::ResolvedNetworkSecurityGroupRule {
                src_prefixes: vec!["2001:db8:3333:4444:5555:6666:7777:8888/128".to_string()],
                dst_prefixes: vec!["2001:db8:3333:4444:5555:6666:7777:9999/128".to_string()],
                rule: Some(rpc::forge::NetworkSecurityGroupRuleAttributes {
                    id: Some("anything".to_string()),
                    direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                        .into(),
                    ipv6: true,
                    src_port_start: Some(80),
                    src_port_end: Some(81),
                    dst_port_start: Some(80),
                    dst_port_end: Some(81),
                    protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                    action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                    priority: 9001,
                    source_net: Some(
                        rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                            "2001:db8:3333:4444:5555:6666:7777:8888/128".to_string(),
                        ),
                    ),
                    destination_net: Some(
                        rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                            "2001:db8:3333:4444:5555:6666:7777:9999/128".to_string(),
                        ),
                    ),
                }),
            },
            rpc::forge::ResolvedNetworkSecurityGroupRule {
                src_prefixes: vec!["2001:db8:3333:4444:5555:6666:7777:8888/128".to_string()],
                dst_prefixes: vec!["2001:db8:3333:4444:5555:6666:7777:9999/128".to_string()],
                rule: Some(rpc::forge::NetworkSecurityGroupRuleAttributes {
                    id: Some("anything".to_string()),
                    direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionEgress
                        .into(),
                    ipv6: true,
                    src_port_start: Some(80),
                    src_port_end: Some(81),
                    dst_port_start: Some(80),
                    dst_port_end: Some(81),
                    protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                    action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                    priority: 9001,
                    source_net: Some(
                        rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                            "2001:db8:3333:4444:5555:6666:7777:8888/128".to_string(),
                        ),
                    ),
                    destination_net: Some(
                        rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                            "2001:db8:3333:4444:5555:6666:7777:9999/128".to_string(),
                        ),
                    ),
                }),
            }],
        }),
        internal_uuid: None,
        mtu: None,
        ipv6_interface_config: None,
        vpc_routing_profile: None,
        interface_routing_profile: None,
        addresses: vec![],
        vpc_nat_anchor: None,
        vpc_gw_addresses: vec![],
    };

    if include_ipv6_tenant {
        // Preserve the IPv4 fields when populating `tenant_interface.addresses` and add the
        // canonical IPv6 tenant prefix for FMDS to route in both retry scenarios.
        tenant_interface.addresses = vec![
            rpc::forge::InterfaceAddressConfig {
                address_family: rpc::forge::AddressFamily::V4.into(),
                ip: tenant_interface.ip.clone().expect("fixture IPv4 address"),
                interface_prefix: tenant_interface
                    .interface_prefix
                    .clone()
                    .expect("fixture IPv4 interface prefix"),
                prefix: tenant_interface
                    .prefix
                    .clone()
                    .expect("fixture IPv4 tenant prefix"),
                gateway: tenant_interface.gateway.clone(),
                svi_ip: tenant_interface.svi_ip.clone(),
                tenant_vrf_loopback_ip: tenant_interface.tenant_vrf_loopback_ip.clone(),
            },
            rpc::forge::InterfaceAddressConfig {
                address_family: rpc::forge::AddressFamily::V6.into(),
                ip: "2001:db8:7176::12".to_string(),
                interface_prefix: "2001:db8:7176::12/128".to_string(),
                prefix: "2001:db8:7176::/64".to_string(),
                svi_ip: Some("2001:db8:7176::1/64".to_string()),
                ..Default::default()
            },
        ];
    }

    let network_security_policy_overrides = vec![
        rpc::forge::ResolvedNetworkSecurityGroupRule {
            src_prefixes: vec!["0.0.0.0/0".to_string()],
            dst_prefixes: vec!["0.0.0.0/0".to_string()],
            rule: Some(rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                    .into(),
                ipv6: false,
                src_port_start: Some(80),
                src_port_end: Some(81),
                dst_port_start: Some(80),
                dst_port_end: Some(81),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                priority: 9001,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "0.0.0.0/0".to_string(),
                    ),
                ),
            }),
        },
        rpc::forge::ResolvedNetworkSecurityGroupRule {
            src_prefixes: vec!["0.0.0.0/0".to_string()],
            dst_prefixes: vec!["1.0.0.0/0".to_string()],
            rule: Some(rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionEgress
                    .into(),
                ipv6: false,
                src_port_start: Some(80),
                src_port_end: Some(81),
                dst_port_start: Some(80),
                dst_port_end: Some(81),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                priority: 9001,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "1.0.0.0/0".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "1.0.0.0/0".to_string(),
                    ),
                ),
            }),
        },
        rpc::forge::ResolvedNetworkSecurityGroupRule {
            src_prefixes: vec!["2001:db8:3333:4444:5555:6666:7777:8888/128".to_string()],
            dst_prefixes: vec!["2001:db8:3333:4444:5555:6666:7777:9999/128".to_string()],
            rule: Some(rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress
                    .into(),
                ipv6: true,
                src_port_start: Some(80),
                src_port_end: Some(81),
                dst_port_start: Some(80),
                dst_port_end: Some(81),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                priority: 9001,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "2001:db8:3333:4444:5555:6666:7777:8888/128".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "2001:db8:3333:4444:5555:6666:7777:9999/128".to_string(),
                    ),
                ),
            }),
        },
        rpc::forge::ResolvedNetworkSecurityGroupRule {
            src_prefixes: vec!["2001:db8:3333:4444:5555:6666:7777:8888/128".to_string()],
            dst_prefixes: vec!["2001:db8:3333:4444:5555:6666:7777:9999/128".to_string()],
            rule: Some(rpc::forge::NetworkSecurityGroupRuleAttributes {
                id: Some("anything".to_string()),
                direction: rpc::forge::NetworkSecurityGroupRuleDirection::NsgRuleDirectionEgress
                    .into(),
                ipv6: true,
                src_port_start: Some(80),
                src_port_end: Some(81),
                dst_port_start: Some(80),
                dst_port_end: Some(81),
                protocol: rpc::forge::NetworkSecurityGroupRuleProtocol::NsgRuleProtoTcp.into(),
                action: rpc::forge::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into(),
                priority: 9001,
                source_net: Some(
                    rpc::forge::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                        "2001:db8:3333:4444:5555:6666:7777:8888/128".to_string(),
                    ),
                ),
                destination_net: Some(
                    rpc::forge::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                        "2001:db8:3333:4444:5555:6666:7777:9999/128".to_string(),
                    ),
                ),
            }),
        },
    ];

    let instance = rpc::Instance {
        id: Some("9afaedd3-b36e-4603-a029-8b94a82b89a0".parse().unwrap()),
        machine_id: Some("fm100htjsaledfasinabqqer70e2ua5ksqj4kfjii0v0a90vulps48c1h7g".parse().unwrap()),
        metadata: Some(rpc::Metadata {
            name: "test-instance".to_string(),
            description: String::new(),
            labels: vec![],
        }),
        instance_type_id: None,
        config: Some(rpc::InstanceConfig {
            tenant: Some(rpc::TenantConfig {
                tenant_organization_id: "Forge-simulation-tenant".to_string(),
                hostname: None,
                tenant_keyset_ids: vec![],
            }),
            os: Some(rpc::forge::InstanceOperatingSystemConfig {
                phone_home_enabled: false,
                run_provisioning_instructions_on_every_boot: false,
                user_data: Some("".to_string()),
                variant: Some(rpc::forge::instance_operating_system_config::Variant::Ipxe(rpc::forge::InlineIpxe {
                    ipxe_script: " chain http://10.217.126.4/public/blobs/internal/x86_64/qcow-imager.efi loglevel=7 console=ttyS0,115200 console=tty0 pci=realloc=off image_url=https://pbss.s8k.io/v1/AUTH_team-forge/images.qcow2/carbide-dev-environment/carbide-dev-environment-latest.qcow2".to_string(),
                })),
            }),
            network: Some(rpc::InstanceNetworkConfig {
                interfaces: vec![rpc::InstanceInterfaceConfig {
                    function_type: rpc::InterfaceFunctionType::Physical.into(),
                    network_segment_id: Some("a7cdeab1-84ec-48a2-ab59-62863d311f26".parse().unwrap()),
                    network_details: Some(rpc::forge::instance_interface_config::NetworkDetails::SegmentId(
                        "a7cdeab1-84ec-48a2-ab59-62863d311f26".parse().unwrap(),
                    )),
                    device: None,
                    device_instance: 0,
                    virtual_function_id: None,
                    ip_address: None,
                    ipv6_interface_config: None,
                    routing_profile: None,
                }],
                #[allow(deprecated)]
                auto: false,
                auto_config: None,
            }),
            infiniband: None,
            network_security_group_id: None,
            dpu_extension_services: None,
            nvlink: None,
            spxconfig: None,
            power_profile: None,
        }),
        status: Some(rpc::InstanceStatus {
            tenant: Some(rpc::InstanceTenantStatus {
                state: rpc::TenantState::Ready.into(),
                state_details: "".to_string(),
            }),
            network: Some(rpc::InstanceNetworkStatus {
                interfaces: vec![rpc::InstanceInterfaceStatus {
                    virtual_function_id: None,
                    mac_address: Some("5C:25:73:9E:92:F2".to_string()),
                    addresses: vec![
                        "2001:db8::146".to_string(),
                        "10.217.104.146".to_string(),
                    ],
                    gateways: vec![
                        "2001:db8::145/64".to_string(),
                        "10.217.104.145/30".to_string(),
                    ],
                    prefixes: vec![
                        "2001:db8::146/128".to_string(),
                        "10.217.104.146/32".to_string(),
                    ],
                    device: None,
                    device_instance: 0u32,
                    vpc_id: None,
                    resolved_vpc_prefixes: None,
                }],
                configs_synced: rpc::SyncState::Synced.into(),
            }),
            infiniband: Some(rpc::InstanceInfinibandStatus {
                ib_interfaces: vec![],
                configs_synced: rpc::SyncState::Synced.into(),
            }),
            dpu_extension_services: Some(rpc::forge::InstanceDpuExtensionServicesStatus {
                dpu_extension_services: vec![],
                configs_synced: rpc::SyncState::Synced.into(),
            }),
            nvlink: Some(rpc::forge::InstanceNvLinkStatus {
                gpu_statuses: vec![],
                configs_synced: rpc::SyncState::Synced.into(),
            }),
            configs_synced: rpc::SyncState::Synced.into(),
            update: None,
            spx_status: None,
        }),
        network_config_version: "V1-T1748645613333257".to_string(),
        ib_config_version: "V1-T1748645613333260".to_string(),
        config_version: INSTANCE_CONFIG_VERSION.to_string(),
        dpu_extension_service_version: "V1-T1748645613333257".to_string(),
        tpm_ek_certificate: None,
        nvlink_config_version: "V1-T1748645613333260".to_string(),
        spx_config_version: "V1-T1748645613333260".to_string(),
    };

    // The HBN and DHCP retry scenarios add one endpoint and its fixed slot; the remaining fields
    // provide the complete network response shared with the FMDS failure scenario.
    let mut netconf = rpc::forge::ManagedHostNetworkConfigResponse {
        service_interfaces: (include_service_vpc && !remove_service_interfaces)
            .then(|| rpc::forge::ManagedHostServiceInterfaceConfig {
                service_id: "10000000-0000-0000-0000-000000000001".to_string(),
                // Keep attachment identity stable while the DHCP retry scenario changes only
                // the client MAC.
                attachment_id: Some(rpc_common::Uuid {
                    value: "11111111-1111-1111-1111-111111111111".to_string(),
                }),
                interface_ordinal: 0,
                // Bind the endpoint to the only fixed listener in this response.
                slot_index: 0,
                vpc_id: Some(
                    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
                        .parse()
                        .expect("service VPC ID"),
                ),
                // Supply a separate service VPC and its required routing fields for fetch validation.
                vpc_vni: 1_500_001,
                vpc_prefixes: vec!["2001:db8::/64".to_string()],
                vpc_routing_profile: Some(rpc::forge::RoutingProfile::default()),
                mtu: Some(9_000),
                // Use an IPv6 `/127` so this IPv6-primary DPU can submit the reservation without
                // a DHCPv4 server identity.
                link_prefix: "2001:db8::10/127".to_string(),
                mac_address: service_mac_address.to_string(), // Varies without a version change.
                // Retain the server-side correlation identity across the MAC-only replacement.
                internal_uuid: Some(rpc_common::Uuid {
                    value: "22222222-2222-2222-2222-222222222222".to_string(),
                }),
                ..Default::default()
            })
            .into_iter()
            .collect(),
        service_vpc_slot_inventory: include_service_vpc.then(|| {
            rpc::forge::ServiceVpcSlotInventory {
                slots: vec![rpc::forge::ServiceVpcSlot {
                    slot_index: 0,
                    hbn_interface_name: "iface_svc_0".to_string(),
                }],
            }
        }),
        accepted_lldp_snapshot_fingerprint,
        bgp_leaf_session_password: Some("this_is_not_a_real_password".to_string()),
        site_global_vpc_vni: None,
        asn: 65535,
        datacenter_asn: 11414,
        common_internal_route_target: Some(rpc_common::RouteTarget {
            asn: 11415,
            vni: Some(200),
            vni_self: false,
        }),
        additional_route_target_imports: vec![rpc_common::RouteTarget {
            asn: 11111,
            vni: Some(22222),
            vni_self: false,
        }],
        routing_profile: Some(rpc::forge::RoutingProfile {
            route_targets_on_exports_by_prefix: vec![],
            tenant_leak_communities_accepted: false,
            leak_default_route_from_underlay: false,
            leak_tenant_host_routes_to_underlay: false,
            accepted_leaks_from_underlay: vec![],
            allowed_anycast_prefixes: vec![],
            route_target_imports: vec![rpc_common::RouteTarget {
                asn: 44444,
                vni: Some(55555),
                vni_self: false,
            }],
            route_targets_on_exports: vec![rpc_common::RouteTarget {
                asn: 77415,
                vni: Some(800),
                vni_self: false,
            }],
        }),

        anycast_site_prefixes: vec!["5.255.255.0/24".to_string()],
        tenant_host_asn: Some(65100),
        dhcp_servers: vec!["127.0.0.1".to_string()],
        ntp_servers: vec![],
        dhcpv6_server_preference: Some(255),
        nico_pxe_service_url: None,
        vni_device: "".to_string(),

        managed_host_config: Some(rpc::forge::ManagedHostNetworkConfig {
            loopback_ip: loopback_ip_override.unwrap_or("127.0.0.1").to_string(),
            loopback_ip_v6: None,
            quarantine_state: quarantine_host.then(|| rpc::forge::ManagedHostQuarantineState {
                mode: rpc::forge::ManagedHostQuarantineMode::BlockAllTraffic.into(),
                reason: Some("quarantine must not wait for metadata readiness".to_string()),
            }),
        }),
        managed_host_config_version: config_version.clone(),
        // Primary service endpoints are supplied only after switching from Admin to Tenant.
        use_admin_network: !(quarantine_host || include_service_vpc),
        admin_interface: Some(admin_interface),
        tenant_interfaces: vec![tenant_interface],
        network_security_policy_overrides,
        instance_network_config_version: config_version,
        instance_id: None,
        network_virtualization_type: Some(
            rpc::forge::VpcVirtualizationType::from(virtualization_type).into(),
        ),
        vpc_vni: None,
        route_servers: vec![],
        remote_id: loopback_ip_override
            .map(|_| "test-dpu")
            .unwrap_or_default()
            .to_string(),
        deny_prefixes: vec![deny_prefix_override.unwrap_or("1.1.1.1/32").to_string()],
        site_fabric_prefixes: vec!["2.2.2.2/32".to_string()],
        site_fabric_null_routes: None,
        vpc_peer_vnis_authoritative: true,
        vpc_isolation_behavior: rpc::forge::VpcIsolationBehaviorType::VpcIsolationMutual.into(),
        deprecated_deny_prefixes: vec![],
        enable_dhcp: true,
        host_interface_id: loopback_ip_override
            .map(|_| "11111111-1111-1111-1111-111111111111".to_string()),
        min_dpu_functioning_links: None,
        is_primary_dpu: true,
        dpu_network_pinger_type: Some("HbnExec".to_string()),
        internet_l3_vni: Some(1337),
        stateful_acls_enabled: true,
        instance: Some(instance),
        dpu_extension_services: vec![],
        astra_config,
        // The FMDS scenario also exercises the required OVS side effect while
        // entering the quarantined tenant network; retries must not repeat it.
        use_admin_network_changed: quarantine_host.then_some(true),
        tray_internet_links: vec![],
        gw_vpcs: vec![],
        gw_config_version: None,
    };
    // Give the HBN reporting scenario two distinct interfaces with identical selected-VPC policy
    // on the same fixed port; DHCP-only scenarios retain their one-interface fixture.
    if let Some(version) = service_nsg_version
        && let Some(first) = netconf.service_interfaces.first_mut()
    {
        first.network_security_group = Some(FlatInterfaceNetworkSecurityGroupConfig {
            source: rpc::forge::NetworkSecurityGroupSource::NsgSourceVpc.into(), // Attribute reports to the selected VPC.
            id: "service-vpc-nsg".to_string(), // Keep the attached NSG identity across policy versions.
            version: version.to_string(), // Vary policy without changing either network version.
            ..Default::default()
        });
        let mut second = first.clone();
        second.service_id = "10000000-0000-0000-0000-000000000002".to_string();
        second.attachment_id = Some(rpc_common::Uuid {
            value: "44444444-4444-4444-4444-444444444444".to_string(),
        });
        // Keep each reported internal_uuid distinct despite sharing the same fixed HBN slot.
        second.internal_uuid = Some(rpc_common::Uuid {
            value: "33333333-3333-3333-3333-333333333333".to_string(),
        });
        second.mac_address = "02:00:00:00:00:02".to_string();
        second.link_prefix = "2001:db8::12/127".to_string();
        netconf.service_interfaces.push(second);
    }
    common::respond(netconf)
}

async fn handle_record_netstat(
    AxumState(state): AxumState<Arc<Mutex<State>>>,
    body: Bytes,
) -> Result<axum::response::Response, StatusCode> {
    let result = record_network_status_request(&state, body).await?;
    tracing::trace!(
        lldp_attached = result.lldp_attached,
        rejected = result.rejected,
        "mock recorded network status"
    );
    if result.rejected {
        return Ok(rejected_network_status_response());
    }
    Ok(common::respond(()).into_response())
}

struct RecordedNetworkStatusRequest {
    rejected: bool,
    lldp_attached: bool,
}

async fn record_network_status_request(
    state: &Arc<Mutex<State>>,
    body: Bytes,
) -> Result<RecordedNetworkStatusRequest, StatusCode> {
    let payload = body.get(5..).ok_or(StatusCode::BAD_REQUEST)?;
    let status =
        rpc::forge::DpuNetworkStatus::decode(payload).map_err(|_| StatusCode::BAD_REQUEST)?;
    let lldp_attached = status.lldp.is_some();
    let mut state = state.lock().await;
    state.num_health_reports.fetch_add(1, Ordering::SeqCst);
    state.post_config_wait_seen |= status.dpu_health.as_ref().is_some_and(|health| {
        health
            .alerts
            .iter()
            .any(|alert| alert.id == "PostConfigCheckWait")
    });
    let rejected = std::mem::take(&mut state.reject_next_network_status);
    state
        .network_status_reports
        .push((Instant::now(), rejected));
    if rejected {
        return Ok(RecordedNetworkStatusRequest {
            rejected: true,
            lldp_attached,
        });
    }
    if let Some(report) = status.lldp.as_ref()
        && report.result == rpc::forge::LldpReportResult::Updated as i32
    {
        let computed = ::rpc::lldp_snapshot::fingerprint(&report.interfaces);
        if status.lldp_snapshot_fingerprint.as_deref() != Some(computed.as_slice()) {
            return Err(StatusCode::BAD_REQUEST);
        }
        state.accepted_lldp_snapshot_fingerprint = Some(computed);
    }
    // Allow the startup health report through, then pause retries after the
    // first network error so file observations belong to the report being checked.
    state.network_status_gate_armed |= status.network_config_error.is_some();
    let status_gate = state
        .network_status_gate
        .clone()
        .filter(|_| state.network_status_gate_armed);
    state.last_network_status = Some(status);
    drop(state);
    if let Some(gate) = status_gate {
        gate.notified().await;
    }
    Ok(RecordedNetworkStatusRequest {
        rejected: false,
        lldp_attached,
    })
}

fn rejected_network_status_response() -> axum::response::Response {
    (
        [
            ("content-type", "application/grpc"),
            ("grpc-status", "14"),
            ("grpc-message", "injected%20status%20rejection"),
        ],
        "",
    )
        .into_response()
}

async fn handle_dpu_agent_upgrade_check(
    AxumState(state): AxumState<Arc<Mutex<State>>>,
) -> impl axum::response::IntoResponse {
    state.lock().await.has_checked_for_upgrade = true;
    common::respond(rpc::forge::DpuAgentUpgradeCheckResponse {
        should_upgrade: false,
        package_version: carbide_version::v!(build_version)[1..].to_string(),
        server_version: carbide_version::v!(build_version).to_string(),
    })
}

async fn handle_update_agent_reported_inventory() -> impl axum::response::IntoResponse {
    common::respond(())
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
    common::respond(rpc::forge::GetDpuInfoListResponse {
        dpu_list: vec![
            DpuInfo {
                id: "fm100dsvstfujf6mis0gpsoi81tadmllicv7rqo4s7gc16gi0t2478672vg".to_string(),
                loopback_ip: "172.20.0.119".to_string(),
                observed_status: None,
            },
            DpuInfo {
                id: "fm100dsjd1vuk6gklgvh0ao8t7r7tk1pt101ub5ck0g3j7lqcm8h3rf1p8g".to_string(),
                loopback_ip: "172.20.0.200".to_string(),
                observed_status: None,
            },
        ],
    })
}

fn timestamp_from_secs_nanos(secs: i64, nanos: i32) -> Timestamp {
    let duration = Duration::from_secs(secs as u64) + Duration::from_nanos(nanos as u64);
    let system_time = UNIX_EPOCH + duration;
    Timestamp::from(system_time)
}

#[allow(deprecated)]
async fn handle_find_interfaces() -> impl axum::response::IntoResponse {
    let interface = rpc::forge::MachineInterface {
        id: Some(
            MachineInterfaceId::from_str("c5ab152e-5ba6-4785-bce0-04e9711f6dc6")
                .expect("valid interface id"),
        ),
        attached_dpu_machine_id: Some(
            DpuMachineId::from_str("fm100ds7f2c7e5i3nlho0cfq4ke3ma8chtpn49qm6j12rv63l6fa527j8c0")
                .expect("valid machine id"),
        ),
        machine_id: Some(
            MachineId::from_str("fm100hthn93o41u6eq8b9ijnjtpce73m8uuh7hd462gtj9p0cvl08oo5r0g")
                .expect("valid machine id"),
        ),
        segment_id: Some(
            NetworkSegmentId::from_str("63ad6dcf-2a60-476b-a2c0-e3a85cd326d0")
                .expect("valid network segment id"),
        ),
        hostname: "10-217-100-219".to_string(),
        domain_id: Some(
            DomainId::from_str("fd37cb4a-cad9-4d50-be07-b54f818dcde3").expect("valid domain id"),
        ),
        primary_interface: false,
        mac_address: "9C:63:C0:E6:9F:50".to_string(),
        address: vec!["10.217.100.219".to_string()],
        vendor: None,
        created: Some(timestamp_from_secs_nanos(1773084037, 3824000)),
        last_dhcp: Some(timestamp_from_secs_nanos(1773097243, 70533000)),
        is_bmc: Some(false),
        interface_type: Some(InterfaceType::Data.into()),
        power_shelf_id: None,
        switch_id: None,
        association_type: Some(InterfaceAssociationType::Machine.into()),
    };

    common::respond(rpc::forge::InterfaceList {
        interfaces: vec![interface],
    })
}

async fn handler(uri: Uri) -> impl IntoResponse {
    tracing::debug!(?uri, "General request handler received request");
    StatusCode::NOT_FOUND
}

// copied from api/src/model/config_version.rs
fn now() -> DateTime<Utc> {
    let mut now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before Unix epoch");
    let round = now.as_nanos() % 1000;
    now -= Duration::from_nanos(round as _);

    let naive = DateTime::from_timestamp(now.as_secs() as i64, now.subsec_nanos())
        .expect("out-of-range number of seconds and/or invalid nanosecond");
    Utc.from_utc_datetime(&naive.naive_utc())
}
