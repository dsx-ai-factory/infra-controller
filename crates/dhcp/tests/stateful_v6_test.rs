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
use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs;
use std::net::{Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use carbide_test_support::Outcome::Yields;
use carbide_test_support::scenarios;
use dhcp::mock_api_server::{self, ENDPOINT_DISCOVER_DHCP, ENDPOINT_EXPIRE_DHCP_LEASE};
use dhcproto::v6::{self, DhcpOption, OptionCode, Status};
use eyre::WrapErr;
use rpc::forge as rpc;

mod common;

use common::{
    DHCPv6Factory, Kea6, Kea6Config, Kea6ExpiredLeasesProcessing, labeled_counter_value,
    send_and_recv_v6, v6_drop_metric_value, wait_for_labeled_counter_at_least,
    wait_for_v6_drop_metric_at_least,
};

const READ_TIMEOUT: Duration = Duration::from_millis(500);
const MEMFILE_TIMEOUT: Duration = Duration::from_secs(2);
const EXPIRY_TIMEOUT: Duration = Duration::from_secs(15);
const METRIC_TIMEOUT: Duration = Duration::from_secs(5);
const KEA_LEASE_TYPE_NA: u32 = 0;
const KEA_LEASE_STATE_DEFAULT: u32 = 0;
const KEA_LEASE_STATE_DECLINED: u32 = 1;
const KEA_LEASE_STATE_EXPIRED_RECLAIMED: u32 = 2;
const KEA_LEASE_STATE_RELEASED: u32 = 3;

fn assert_assigned_leases(stats: &serde_json::Value, subnet_count: i64, pool_count: i64) {
    assert_eq!(stats["subnet[1].assigned-nas"][0][0], subnet_count);
    assert_pool_stat(stats, "assigned-nas", pool_count);
}

fn assert_pool_stat(stats: &serde_json::Value, suffix: &str, expected: i64) {
    let name = format!("subnet[1].pool[1].{suffix}");
    assert_eq!(
        stats[&name][0][0], expected,
        "missing or incorrect {name}: {stats}"
    );
}

// Represent the fields from one current Kea DHCPv6 memfile lease row that the
// integration scenarios inspect.
#[derive(Debug, PartialEq, Eq)]
struct Lease6Entry {
    address: Ipv6Addr,
    duid: String,
    iaid: u32,
    row: String,
    valid_lifetime: u32,
    lease_type: u32,
    hwaddr: String,
    state: u32,
}

impl Lease6Entry {
    // Report whether this row is an active non-temporary address lease for the
    // expected address and client DUID.
    fn is_active_na_for(&self, address: Ipv6Addr, duid: &str) -> bool {
        self.address == address
            && normalize_hex(&self.duid) == normalize_hex(duid)
            && self.valid_lifetime > 0
            && self.lease_type == KEA_LEASE_TYPE_NA
            && self.state == KEA_LEASE_STATE_DEFAULT
    }
}

// Normalize the separator and case variants Kea uses for hexadecimal client
// identifiers before comparing them.
fn normalize_hex(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

// Parse one typed memfile column while retaining the row and file context on
// malformed data.
fn parse_memfile_field<T>(
    value: &str,
    name: &str,
    line_number: usize,
    path: &Path,
    line: &str,
) -> Result<T, eyre::Report>
where
    T: FromStr,
    T::Err: Display,
{
    value.parse().map_err(|error| {
        eyre::eyre!(
            "invalid {name} on line {line_number} of kea memfile {}: {line} ({error})",
            path.display()
        )
    })
}

// Own one mock Core API, Kea process, DHCP socket, and isolated lease memfile
// for a real-hook integration scenario.
struct Harness {
    _rt: tokio::runtime::Runtime,
    api_server: mock_api_server::MockAPIServer,
    kea: Kea6,
    socket: UdpSocket,
    _lease_dir: tempfile::TempDir,
    lease_file_path: PathBuf,
}

impl Harness {
    // Start a harness with the standard stateful DHCPv6 configuration.
    fn new() -> Self {
        Self::new_with_config(Kea6Config::default())
    }

    // Start a harness with scenario-specific Kea timers and identity settings.
    fn new_with_config(config: Kea6Config) -> Self {
        Self::new_with_leases(config, "")
    }

    // Load existing lease state before Kea starts so reuse paths are exercised.
    fn new_with_leases(config: Kea6Config, leases: &str) -> Self {
        Self::new_with_seed(config, || leases.to_owned(), false)
    }

    // Generate short-lived fixtures only after acquiring the shared Kea gate.
    fn new_with_generated_leases(config: Kea6Config, make_leases: impl FnOnce() -> String) -> Self {
        Self::new_with_seed(config, make_leases, false)
    }

    fn new_with_seed(
        config: Kea6Config,
        make_leases: impl FnOnce() -> String,
        raw_schema: bool,
    ) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let api_server = rt.block_on(mock_api_server::MockAPIServer::start());
        let lease_dir = tempfile::tempdir().unwrap();
        let lease_file_path = lease_dir.path().join("kea-leases6.csv");
        let (mut kea, socket) =
            Kea6::start_with_config(api_server.local_http_addr(), Some(&lease_file_path), config)
                .unwrap();
        socket.set_read_timeout(Some(READ_TIMEOUT)).unwrap();
        let leases = make_leases();
        if !leases.is_empty() {
            // Let the native daemon provide its schema so Kea does not
            // rotate fixtures into an LFC conversion file at startup.
            let native = fs::read_to_string(&lease_file_path).unwrap();
            let native_header = if raw_schema {
                leases.lines().next().unwrap()
            } else {
                native.lines().next().unwrap()
            };
            let mut fixture = leases.lines();
            let fixture_header = fixture.next().unwrap();
            let suffix = if native_header == fixture_header {
                ""
            } else {
                assert_eq!(native_header, format!("{fixture_header},pool_id"));
                ",0"
            };
            let mut seeded = format!("{native_header}\n");
            for row in fixture {
                let suffix = if !suffix.is_empty() && row.split(',').nth(6) == Some("0") {
                    ",1"
                } else {
                    suffix
                };
                seeded.push_str(&format!("{row}{suffix}\n"));
            }
            fs::write(&lease_file_path, seeded).unwrap();
            kea.restart().unwrap();
        }

        Self {
            _rt: rt,
            api_server,
            kea,
            socket,
            _lease_dir: lease_dir,
            lease_file_path,
        }
    }

    // Read Kea's append-only memfile as its latest state for each address.
    fn read_leases(&self) -> Result<Vec<Lease6Entry>, eyre::Report> {
        let contents = fs::read_to_string(&self.lease_file_path).wrap_err_with(|| {
            format!(
                "failed to read kea memfile {}",
                self.lease_file_path.display()
            )
        })?;

        let mut current_by_address = BTreeMap::new();
        for (line_index, line) in contents.lines().enumerate() {
            if line_index == 0 && line.starts_with("address,") {
                continue;
            }
            let columns = line.split(',').collect::<Vec<_>>();
            eyre::ensure!(
                columns.len() >= 14,
                "kea memfile {} line {} has {} columns instead of at least 14: {line}",
                self.lease_file_path.display(),
                line_index + 1,
                columns.len()
            );
            let lease = Lease6Entry {
                address: parse_memfile_field(
                    columns[0],
                    "address",
                    line_index + 1,
                    &self.lease_file_path,
                    line,
                )?,
                duid: columns[1].to_string(),
                iaid: parse_memfile_field(
                    columns[7],
                    "IAID",
                    line_index + 1,
                    &self.lease_file_path,
                    line,
                )?,
                row: line.to_owned(),
                valid_lifetime: parse_memfile_field(
                    columns[2],
                    "valid lifetime",
                    line_index + 1,
                    &self.lease_file_path,
                    line,
                )?,
                lease_type: parse_memfile_field(
                    columns[6],
                    "lease type",
                    line_index + 1,
                    &self.lease_file_path,
                    line,
                )?,
                hwaddr: columns[12].to_string(),
                state: parse_memfile_field(
                    columns[13],
                    "lease state",
                    line_index + 1,
                    &self.lease_file_path,
                    line,
                )?,
            };
            current_by_address.insert(lease.address, lease);
        }
        Ok(current_by_address.into_values().collect())
    }

    // Find an active non-temporary lease for one address and DUID.
    fn active_lease(
        &self,
        address: Ipv6Addr,
        duid: &str,
    ) -> Result<Option<Lease6Entry>, eyre::Report> {
        Ok(self
            .read_leases()?
            .into_iter()
            .find(|lease| lease.is_active_na_for(address, duid)))
    }

    // Wait for Kea to persist an active lease, surfacing the last memfile error
    // or state when the bounded poll expires.
    fn wait_for_active_lease(
        &self,
        address: Ipv6Addr,
        duid: &str,
    ) -> Result<Lease6Entry, eyre::Report> {
        let deadline = Instant::now() + MEMFILE_TIMEOUT;
        loop {
            match self.active_lease(address, duid) {
                Ok(Some(lease)) => return Ok(lease),
                Ok(None) if Instant::now() < deadline => {}
                Ok(None) => {
                    eyre::bail!(
                        "kea did not persist active lease {address} for DUID {duid}: {:?}",
                        self.read_leases()?
                    );
                }
                Err(_) if Instant::now() < deadline => {}
                Err(error) => return Err(error),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // Wait for an established address and DUID pair to stop being an active
    // lease without mistaking memfile I/O failures for successful cleanup.
    fn wait_for_no_active_lease(&self, address: Ipv6Addr, duid: &str) -> Result<(), eyre::Report> {
        let deadline = Instant::now() + EXPIRY_TIMEOUT;
        loop {
            match self.active_lease(address, duid) {
                Ok(None) => return Ok(()),
                Ok(Some(_)) if Instant::now() < deadline => {}
                Ok(Some(_)) => {
                    eyre::bail!(
                        "kea retained lease {address} for DUID {duid}: {:?}",
                        self.read_leases()?
                    );
                }
                Err(_) if Instant::now() < deadline => {}
                Err(error) => return Err(error),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // Complete SOLICIT and REQUEST through Kea and return its server identifier
    // together with the API-selected address it persisted.
    fn establish_lease(&self, idx: u8) -> Result<(Vec<u8>, Ipv6Addr), eyre::Report> {
        let expected_addr = DHCPv6Factory::mock_addr(idx);
        let discover_calls = self.api_server.calls_for(ENDPOINT_DISCOVER_DHCP);
        let advertise = send_and_recv_v6(&self.socket, DHCPv6Factory::solicit(idx))?
            .expect("Kea did not respond to stateful SOLICIT");
        assert_eq!(advertise.msg_type(), v6::MessageType::Advertise);
        assert_eq!(DHCPv6Factory::ia_addr(&advertise), Some(expected_addr));
        assert_discovery_metadata(
            &self.api_server.discoveries()[discover_calls],
            idx,
            &DHCPv6Factory::duid_ll(idx),
        );
        let server_id = DHCPv6Factory::server_id(&advertise);

        // Prove that the hook, rather than Kea's pool choice, owns persistence.
        let requested_addr = format!("2001:db8::f0{idx:02x}").parse().unwrap();
        assert_ne!(requested_addr, expected_addr);
        let reply = send_and_recv_v6(
            &self.socket,
            DHCPv6Factory::request(idx, server_id.clone(), requested_addr),
        )?
        .expect("Kea did not respond to stateful REQUEST");
        assert_eq!(reply.msg_type(), v6::MessageType::Reply);
        assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(expected_addr));
        self.wait_for_active_lease(expected_addr, &DHCPv6Factory::duid_ll_hex(idx))?;
        assert_eq!(
            self.api_server.calls_for(ENDPOINT_DISCOVER_DHCP),
            discover_calls + 1,
            "SOLICIT and REQUEST should share one lease-cache entry"
        );

        Ok((server_id, expected_addr))
    }

    // Wait for exactly one Core expiry call scoped to the expected IPv6 address
    // and relay-selected MAC address.
    fn wait_for_scoped_expiry(&self, address: Ipv6Addr, mac_address: &str) {
        let deadline = Instant::now() + EXPIRY_TIMEOUT;
        loop {
            let expired = self.api_server.expired_leases();
            assert!(
                expired.iter().all(|request| {
                    request.ip_address == address.to_string()
                        && request
                            .mac_address
                            .as_deref()
                            .is_some_and(|actual| actual.eq_ignore_ascii_case(mac_address))
                }),
                "expiry must remain scoped to {address}/{mac_address}: {expired:?}"
            );
            if expired.len() == 1 {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "Kea did not expire {address}/{mac_address}: {expired:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

// Assert that real Kea relay metadata reaches the Core request boundary intact.
fn assert_discovery_metadata(discovery: &rpc::DhcpDiscovery, idx: u8, duid: &[u8]) {
    assert!(
        discovery
            .mac_address
            .eq_ignore_ascii_case(&DHCPv6Factory::mac_string(idx))
    );
    assert_eq!(discovery.relay_address, DHCPv6Factory::RELAY_LINK_ADDR);
    assert_eq!(
        discovery.link_address.as_deref(),
        Some(DHCPv6Factory::RELAY_LINK_ADDR)
    );
    assert_eq!(
        discovery.circuit_id.as_deref(),
        Some(DHCPv6Factory::RELAY_INTERFACE_ID_HEX)
    );
    assert_eq!(
        discovery.remote_id.as_deref(),
        Some(DHCPv6Factory::RELAY_REMOTE_ID_HEX)
    );
    assert_eq!(discovery.duid.as_deref(), Some(duid));
    assert_eq!(
        discovery.address_family,
        Some(rpc::AddressFamily::V6 as i32)
    );
    assert_eq!(
        discovery.message_kind,
        Some(rpc::MessageKind::V6Solicit as i32)
    );
}

// Build short lease timers so expiry and cache invalidation remain bounded in
// the real-Kea integration test.
fn short_expiry_config() -> Kea6Config {
    Kea6Config {
        preferred_lifetime: 3,
        valid_lifetime: 4,
        renew_timer: 1,
        rebind_timer: 2,
        rapid_commit_v6: false,
        kea_rapid_commit_v6: true,
        // Let Kea derive a conflicting MAC from the DUID so the hook must
        // replace it with the trusted relay-selected identity.
        mac_sources: Some(&["duid"]),
        expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
            reclaim_timer_wait_time: 1,
            flush_reclaimed_timer_wait_time: 1,
            hold_reclaimed_time: 0,
            max_reclaim_leases: 10,
            max_reclaim_time: 100,
            unwarned_reclaim_cycles: 1,
        }),
        ..Kea6Config::default()
    }
}

// Extract and compare the top-level DHCPv6 status option in a CONFIRM reply.
fn assert_status(response: &v6::Message, expected: Status) {
    match response.opts().get(OptionCode::StatusCode) {
        Some(DhcpOption::StatusCode(status)) => assert_eq!(status.status, expected),
        other => panic!("expected DHCPv6 status {expected:?}, got {other:?}"),
    }
}

// Return the sent-response counter for one DHCPv6 message-type label.
fn v6_reply_metric_value(endpoint: SocketAddr, message_type: &str) -> f64 {
    labeled_counter_value(
        endpoint,
        "carbide_dhcp_v6_replies_sent_total",
        "message_type",
        message_type,
    )
}

// Wait until the sent-response counter reaches the expected value.
fn wait_for_v6_reply_metric_at_least(
    endpoint: SocketAddr,
    message_type: &str,
    minimum: f64,
    timeout: Duration,
) -> bool {
    wait_for_labeled_counter_at_least(
        endpoint,
        "carbide_dhcp_v6_replies_sent_total",
        "message_type",
        message_type,
        minimum,
        timeout,
    )
}

// Exercise normal stateful renewal and both client-initiated lease-ending
// operations while Kea retains the API-selected address.
#[test]
fn stateful_lifecycle_keeps_kea_on_the_api_address() -> Result<(), eyre::Report> {
    let idx = 0x40;
    let h = Harness::new();
    let initial_replies = v6_reply_metric_value(h.kea.metrics_endpoint(), "reply");
    let (server_id, address) = h.establish_lease(idx)?;
    let duid = DHCPv6Factory::duid_ll_hex(idx);
    let discover_calls = h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP);

    for (exchange, packet) in [
        (
            "RENEW",
            DHCPv6Factory::renew(idx, server_id.clone(), address),
        ),
        ("REBIND", DHCPv6Factory::rebind(idx, address)),
    ] {
        let response = send_and_recv_v6(&h.socket, packet)?
            .unwrap_or_else(|| panic!("Kea did not respond to {exchange}"));
        assert_eq!(response.msg_type(), v6::MessageType::Reply, "{exchange}");
        assert_eq!(
            DHCPv6Factory::ia_addr(&response),
            Some(address),
            "{exchange}"
        );
        assert!(h.active_lease(address, &duid)?.is_some(), "{exchange}");
        assert_eq!(
            h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP),
            discover_calls,
            "{exchange} should reuse the cached API lease"
        );
    }

    let release = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::release_with_hop_count(idx, server_id, address, 0),
    )?
    .expect("Kea did not respond to RELEASE");
    assert_eq!(release.msg_type(), v6::MessageType::Reply);
    h.wait_for_no_active_lease(address, &duid)?;
    assert_eq!(
        h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP),
        discover_calls,
        "RELEASE is local lease state, not API deallocation"
    );
    assert_eq!(h.api_server.calls_for(ENDPOINT_EXPIRE_DHCP_LEASE), 0);
    assert!(h.api_server.expired_leases().is_empty());

    let decline_idx = idx + 1;
    let (decline_server_id, decline_address) = h.establish_lease(decline_idx)?;
    let decline_duid = DHCPv6Factory::duid_ll_hex(decline_idx);
    let discover_calls = h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP);
    let decline = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::decline_with_hop_count(decline_idx, decline_server_id, decline_address, 0),
    )?
    .expect("Kea did not respond to DECLINE");
    assert_eq!(decline.msg_type(), v6::MessageType::Reply);
    h.wait_for_no_active_lease(decline_address, &decline_duid)?;
    let declined_lease = h
        .read_leases()?
        .into_iter()
        .find(|lease| lease.address == decline_address)
        .expect("DECLINE should retain a quarantined Kea lease row");
    assert_eq!(declined_lease.state, KEA_LEASE_STATE_DECLINED);
    assert_eq!(
        h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP),
        discover_calls,
        "DECLINE is local lease state, not API deallocation"
    );
    assert_eq!(h.api_server.calls_for(ENDPOINT_EXPIRE_DHCP_LEASE), 0);
    assert!(wait_for_v6_reply_metric_at_least(
        h.kea.metrics_endpoint(),
        "reply",
        initial_replies + 6.0,
        METRIC_TIMEOUT,
    ));

    Ok(())
}

#[test]
fn mixed_address_and_prefix_requests_keep_address_lease() -> Result<(), eyre::Report> {
    // Verify prefix refusal with and without a configured prefix pool.
    for prefix_pool in [false, true] {
        let h = Harness::new_with_config(Kea6Config {
            prefix_pool,
            ..Kea6Config::default()
        });
        let idx = 42;
        let address = DHCPv6Factory::mock_addr(idx);
        let advertise = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::with_ia_pd(DHCPv6Factory::solicit(idx), idx),
        )?
        .expect("Kea must answer the address request despite unavailable prefix delegation");
        assert_eq!(advertise.msg_type(), v6::MessageType::Advertise);
        assert_address_with_no_prefix(&advertise, address, idx);
        let server_id = DHCPv6Factory::server_id(&advertise);

        for (exchange, packet) in [
            (
                "REQUEST",
                DHCPv6Factory::request(idx, server_id.clone(), address),
            ),
            ("RENEW", DHCPv6Factory::renew(idx, server_id, address)),
            ("REBIND", DHCPv6Factory::rebind(idx, address)),
        ] {
            let response = send_and_recv_v6(&h.socket, DHCPv6Factory::with_ia_pd(packet, idx))?
                .unwrap_or_else(|| panic!("Kea did not respond to mixed {exchange}"));
            assert_eq!(response.msg_type(), v6::MessageType::Reply, "{exchange}");
            assert_address_with_no_prefix(&response, address, idx);
            h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
        }
        let leases = h.read_leases()?;
        assert_eq!(leases.len(), 1, "No delegated prefix may be persisted");
        assert_eq!(leases[0].lease_type, KEA_LEASE_TYPE_NA);
        assert_eq!(h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP), 1);
    }
    Ok(())
}

/// Existing prefixes must neither be reused on allocation nor extended by renewal.
#[test]
fn mixed_requests_leave_existing_prefix_lease_unchanged() -> Result<(), eyre::Report> {
    const PREFIX: &str = "2001:db8:1::";
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source,pool_id";
    let idx = 43;
    let duid = DHCPv6Factory::duid_ll_hex(idx);
    let expires = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 600;
    let prefix_row = format!("{PREFIX},{duid},600,{expires},1,300,2,{idx},64,0,0,,,0,,0,0,0");
    let h = Harness::new_with_leases(
        Kea6Config {
            prefix_pool: true,
            ..Kea6Config::default()
        },
        &format!("{HEADER}\n{prefix_row}\n"),
    );
    let prefix_row = fs::read_to_string(&h.lease_file_path)?
        .lines()
        .find(|line| line.starts_with(PREFIX))
        .expect("seeded prefix must be present")
        .to_string();
    let address = DHCPv6Factory::mock_addr(idx);
    let advertise = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::with_ia_pd(DHCPv6Factory::solicit(idx), idx),
    )?
    .expect("Kea must advertise an address without reusing the existing prefix");
    assert_address_with_no_prefix(&advertise, address, idx);
    let server_id = DHCPv6Factory::server_id(&advertise);

    for (exchange, packet) in [
        (
            "REQUEST",
            DHCPv6Factory::request(idx, server_id.clone(), address),
        ),
        ("RENEW", DHCPv6Factory::renew(idx, server_id, address)),
        ("REBIND", DHCPv6Factory::rebind(idx, address)),
    ] {
        let response = send_and_recv_v6(&h.socket, DHCPv6Factory::with_ia_pd(packet, idx))?
            .unwrap_or_else(|| panic!("Kea did not respond to mixed {exchange}"));
        assert_eq!(response.msg_type(), v6::MessageType::Reply, "{exchange}");
        assert_address_with_no_prefix(&response, address, idx);
        h.wait_for_active_lease(address, &duid)?;
        // Compare the complete persisted row, including expiry, after each exchange.
        let contents = fs::read_to_string(&h.lease_file_path)?;
        let prefix_rows = contents
            .lines()
            .filter(|line| line.starts_with(PREFIX))
            .collect::<Vec<_>>();
        assert_eq!(prefix_rows, vec![prefix_row.as_str()], "{exchange}");
    }
    assert_eq!(h.read_leases()?.len(), 2);
    Ok(())
}

/// Kea 2.2 memfiles are converted before use without changing lease ownership.
#[test]
fn legacy_memfile_lease_survives_upgrade_and_restart() -> Result<(), eyre::Report> {
    const LEGACY_HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    let idx = 44;
    let address = DHCPv6Factory::mock_addr(idx);
    let duid = DHCPv6Factory::duid_ll_hex(idx);
    let mac = DHCPv6Factory::mac_string(idx);
    let expires = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 600;
    let row = format!("{address},{duid},600,{expires},1,300,0,{idx},128,0,0,,{mac},0,,1,8");
    let mut h = Harness::new_with_seed(
        Kea6Config::default(),
        || format!("{LEGACY_HEADER}\n{row}\n"),
        true,
    );

    // Conversion runs asynchronously via LFC and writes the retained leases to .2.
    let converted_path = h.lease_file_path.with_extension("csv.2");
    let deadline = Instant::now() + MEMFILE_TIMEOUT;
    loop {
        if let Ok(contents) = fs::read_to_string(&converted_path) {
            let columns = contents
                .lines()
                .find(|line| line.starts_with(&address.to_string()))
                .map(|line| line.split(',').collect::<Vec<_>>());
            if let Some(columns) = columns {
                let mut original = row.split(',').map(str::to_string).collect::<Vec<_>>();
                original[1] = normalize_hex(&original[1]);
                original.push("0".to_string());
                let mut converted = columns.into_iter().map(str::to_string).collect::<Vec<_>>();
                converted[1] = normalize_hex(&converted[1]);
                assert_eq!(converted, original);
                break;
            }
        }
        eyre::ensure!(Instant::now() < deadline, "legacy lease was not converted");
        std::thread::sleep(Duration::from_millis(50));
    }

    // REBIND works after upgrade and after a restart without warming the hook cache.
    for restart in [false, true] {
        if restart {
            h.kea.restart()?;
        }
        let reply = send_and_recv_v6(&h.socket, DHCPv6Factory::rebind(idx, address))?
            .expect("Kea must reply to the existing lease owner");
        assert_eq!(reply.msg_type(), v6::MessageType::Reply);
        assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
        let Some(DhcpOption::IANA(ia_na)) = reply.opts().get(OptionCode::IANA) else {
            panic!("recovered lease reply is missing IA_NA");
        };
        let Some(DhcpOption::IAAddr(ia_addr)) = ia_na.opts.get(OptionCode::IAAddr) else {
            panic!("recovered lease reply is missing IAADDR");
        };
        assert!(ia_addr.preferred_life > 0);
        assert!(ia_addr.valid_life >= ia_addr.preferred_life);
        let lease = h.wait_for_active_lease(address, &duid)?;
        assert!(lease.is_active_na_for(address, &duid));
    }
    Ok(())
}

/// Prefix refusal must also preserve the address committed during SOLICIT.
#[test]
fn mixed_rapid_commit_persists_only_address_lease() -> Result<(), eyre::Report> {
    let h = Harness::new_with_config(Kea6Config {
        prefix_pool: true,
        rapid_commit_v6: true,
        ..Kea6Config::default()
    });
    let idx = 44;
    let address = DHCPv6Factory::mock_addr(idx);
    let response = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::with_ia_pd(
            DHCPv6Factory::solicit_with_rapid_commit_options(idx, 1),
            idx,
        ),
    )?
    .expect("Kea must commit the address despite unavailable prefix delegation");
    assert_eq!(response.msg_type(), v6::MessageType::Reply);
    assert_address_with_no_prefix(&response, address, idx);
    assert_eq!(
        response
            .opts()
            .get_all(OptionCode::RapidCommit)
            .unwrap()
            .len(),
        1
    );
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
    let leases = h.read_leases()?;
    assert_eq!(leases.len(), 1);
    assert_eq!(leases[0].lease_type, KEA_LEASE_TYPE_NA);
    let discoveries = h.api_server.discoveries();
    assert_eq!(discoveries.len(), 1);
    assert_eq!(
        discoveries[0].message_kind,
        Some(rpc::MessageKind::V6Request as i32)
    );
    Ok(())
}

/// Verify prefix refusal is scoped to IA_PD while the address allocation succeeds.
fn assert_address_with_no_prefix(response: &v6::Message, address: Ipv6Addr, idx: u8) {
    if let Some(DhcpOption::StatusCode(status)) = response.opts().get(OptionCode::StatusCode) {
        assert_eq!(status.status, Status::Success);
    }
    let Some(DhcpOption::IANA(ia_na)) = response.opts().get(OptionCode::IANA) else {
        panic!("Missing IA_NA response: {response:?}");
    };
    assert_eq!(ia_na.id, u32::from(idx));
    if let Some(DhcpOption::StatusCode(status)) = ia_na.opts.get(OptionCode::StatusCode) {
        assert_eq!(status.status, Status::Success);
    }
    let Some(DhcpOption::IAAddr(ia_addr)) = ia_na.opts.get(OptionCode::IAAddr) else {
        panic!("Missing IAADDR response: {response:?}");
    };
    assert_eq!(ia_addr.addr, address);
    assert!(ia_addr.preferred_life > 0);
    assert!(ia_addr.valid_life >= ia_addr.preferred_life);
    let Some(DhcpOption::IAPD(prefix)) = response.opts().get(OptionCode::IAPD) else {
        panic!("Missing IA_PD response: {response:?}");
    };
    assert_eq!(prefix.id, u32::from(idx));
    assert!(prefix.opts.get(OptionCode::IAPrefix).is_none());
    match prefix.opts.get(OptionCode::StatusCode) {
        Some(DhcpOption::StatusCode(status)) => assert_eq!(status.status, Status::NoPrefixAvail),
        other => panic!("Expected IA_PD-scoped NoPrefixAvail, got {other:?}"),
    }
}

/// Verify valid non-MAC DUIDs fail at the trusted relay-identity boundary.
///
/// DUID-EN and DUID-UUID are valid identifiers, but neither may select a
/// cross-family machine row without relay-supplied option 79.
#[test]
fn non_mac_duids_without_option79_are_dropped() {
    let h = Harness::new();
    let initial_drops = v6_drop_metric_value(h.kea.metrics_endpoint(), "no_mac_no_option79");
    scenarios!(run = |(client_index, duid)| {
        // Keep the relay envelope but omit its trusted client-link-layer option.
        send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::solicit_with_duid(client_index, duid, false),
        )
        .map(|response| response.is_none())
        .map_err(|error| error.to_string())
    };
        "valid non-MAC DUID without trusted relay identity" {
            // Enterprise identifiers contain no standardized link-layer address.
            (0x45, DHCPv6Factory::duid_en(12)) => Yields(true),
            // UUID identifiers exercise the other supported non-MAC DUID format.
            (0x46, DHCPv6Factory::duid_uuid(0x46)) => Yields(true),
        }
    );

    assert_eq!(
        h.api_server
            .calls_for(::rpc::service_path!("AcquireDhcpv6DuidLease")),
        0
    );
    // Both valid DUID forms must share the stable identity failure and avoid API calls.
    assert_eq!(h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP), 0);
    assert!(wait_for_v6_drop_metric_at_least(
        h.kea.metrics_endpoint(),
        "no_mac_no_option79",
        initial_drops + 2.0,
        METRIC_TIMEOUT,
    ));
}

#[test]
fn duid_leases_require_native_lifetimes_within_the_core_hold() {
    for (enabled, valid, class_max) in [
        (true, 9000, None),
        (true, 7200, Some(9000)),
        (false, 9000, None),
    ] {
        let result = Kea6::start_with_config(
            "http://127.0.0.1:1",
            None,
            Kea6Config {
                duid_leases_v6: enabled,
                valid_lifetime: valid,
                class_max_valid_lifetime: class_max,
                ..Default::default()
            },
        );
        match result {
            Ok(_) => assert!(!enabled, "long DUID-only leases must fail configuration"),
            Err(error) => {
                assert!(enabled, "MAC-only configuration must still start: {error}");
                assert!(
                    error.to_string().contains("at most 7200 seconds"),
                    "{error}"
                );
            }
        }
    }
}

#[test]
fn opaque_duid_receives_core_address_without_option79() -> Result<(), eyre::Report> {
    let mut h = Harness::new_with_config(Kea6Config {
        duid_leases_v6: true,
        ..Default::default()
    });
    let idx = 0x46;
    let duid = DHCPv6Factory::duid_uuid(idx);
    let address: Ipv6Addr = "2001:db8::d01".parse()?;
    let solicit = DHCPv6Factory::solicit_with_duid(idx, duid.clone(), false);
    assert!(send_and_recv_v6(&h.socket, solicit.clone())?.is_none());
    assert!(wait_for_v6_drop_metric_at_least(
        h.kea.metrics_endpoint(),
        "duid_lease_refused",
        1.0,
        METRIC_TIMEOUT
    ));
    h.api_server.enable_duid_lease(address);
    let endpoint = ::rpc::service_path!("AcquireDhcpv6DuidLease");
    let attempts = h.api_server.calls_for(endpoint);
    let mut unspecified_link = solicit.clone();
    unspecified_link[2..18].fill(0);
    let metrics = h.kea.metrics_endpoint();
    for (packet, reason) in [
        (unspecified_link, "no_mac_no_option79"),
        (
            DHCPv6Factory::solicit_with_inner_option79(idx, duid.clone()),
            "no_mac_no_option79",
        ),
        (
            DHCPv6Factory::solicit_with_relay_option79(idx, duid.clone(), &[]),
            "invalid_packet",
        ),
        (
            DHCPv6Factory::solicit_with_relay_option79(
                idx,
                duid.clone(),
                &[0, 32, 1, 2, 3, 4, 5, 6],
            ),
            "no_mac_no_option79",
        ),
    ] {
        let before = v6_drop_metric_value(metrics, reason);
        assert!(send_and_recv_v6(&h.socket, packet)?.is_none());
        assert!(wait_for_v6_drop_metric_at_least(
            metrics,
            reason,
            before + 1.0,
            METRIC_TIMEOUT
        ));
        assert_eq!(h.api_server.calls_for(endpoint), attempts);
        assert_eq!(h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP), 0);
    }
    let offer = send_and_recv_v6(&h.socket, solicit)?
        .expect("configured segment should offer the Core address");
    assert_eq!(DHCPv6Factory::ia_addr(&offer), Some(address));
    let request = DHCPv6Factory::request_with_duid(
        idx,
        DHCPv6Factory::server_id(&offer),
        address,
        duid.clone(),
        false,
    );
    for _ in 0..2 {
        let reply = send_and_recv_v6(&h.socket, request.clone())?.expect("missing REPLY");
        assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
    }
    h.kea.restart()?;
    let mut renew = DHCPv6Factory::renew_with_duid(
        idx,
        DHCPv6Factory::server_id(&offer),
        address,
        duid.clone(),
        false,
    );
    // A second relay on the same Core segment forwards the renewal.
    renew[2..18].copy_from_slice(&"2001:db8::fe".parse::<Ipv6Addr>()?.octets());
    let reply = send_and_recv_v6(&h.socket, renew)?.expect("missing post-restart renewal");
    assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
    let lease = h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
    assert!(lease.hwaddr.is_empty());
    assert_eq!(
        lease.valid_lifetime,
        carbide_dhcpv6::DUID_LEASE_VALID_SECONDS
    );
    let lease_end = |kind, include_ia_pd| {
        DHCPv6Factory::duid_only_lease_end(
            idx,
            kind,
            DHCPv6Factory::server_id(&offer),
            address,
            duid.clone(),
            include_ia_pd,
        )
    };
    assert!(send_and_recv_v6(&h.socket, lease_end(v6::MessageType::Release, true))?.is_none());
    assert_eq!(
        h.active_lease(address, &DHCPv6Factory::duid_hex(&duid))?,
        Some(lease)
    );
    assert!(send_and_recv_v6(&h.socket, lease_end(v6::MessageType::Release, false))?.is_some());
    assert!(
        h.active_lease(address, &DHCPv6Factory::duid_hex(&duid))?
            .is_none()
    );
    assert_eq!(
        send_and_recv_v6(&h.socket, request)?
            .as_ref()
            .and_then(DHCPv6Factory::ia_addr),
        Some(address)
    );
    assert!(send_and_recv_v6(&h.socket, lease_end(v6::MessageType::Decline, false))?.is_some());
    let retry = DHCPv6Factory::solicit_with_duid(idx, duid, false);
    assert!(
        send_and_recv_v6(&h.socket, retry)?
            .as_ref()
            .and_then(DHCPv6Factory::ia_addr)
            .is_none()
    );
    assert_eq!(h.read_leases()?[0].state, KEA_LEASE_STATE_DECLINED);
    Ok(())
}

#[test]
fn reclaimed_duid_on_another_segment_requires_fresh_allocation() -> Result<(), eyre::Report> {
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    let idx = 0x47;
    let address = DHCPv6Factory::mock_addr(idx);
    let duid = DHCPv6Factory::duid_uuid(idx);
    let duid_hex = DHCPv6Factory::duid_hex(&duid);
    let old_segment = "d4420a5d-76d9-4299-8ca6-a57c0431ed5c";
    let expired = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() - 60;
    let state = KEA_LEASE_STATE_EXPIRED_RECLAIMED;
    let row = format!(
        r#"{address},{duid_hex},600,{expired},1,300,0,{idx},128,0,0,,,{state},{{"nico-duid-lease-segment":"{old_segment}"}},0,0"#
    );
    let h = Harness::new_with_leases(
        Kea6Config {
            duid_leases_v6: true,
            ..Default::default()
        },
        &format!("{HEADER}\n{row}\n"),
    );
    h.api_server.enable_duid_lease(address);
    let original = h.read_leases()?;
    let info = send_and_recv_v6(&h.socket, DHCPv6Factory::information_request(idx))?.unwrap();
    let renew = DHCPv6Factory::renew_with_duid(
        idx,
        DHCPv6Factory::server_id(&info),
        address,
        duid.clone(),
        false,
    );
    assert!(send_and_recv_v6(&h.socket, renew)?.is_none());
    assert_eq!(h.read_leases()?, original);
    assert!(wait_for_v6_drop_metric_at_least(
        h.kea.metrics_endpoint(),
        "stale_lease_identity",
        1.0,
        METRIC_TIMEOUT,
    ));

    let offer = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::solicit_with_duid(idx, duid.clone(), false),
    )?
    .unwrap();
    assert_eq!(DHCPv6Factory::ia_addr(&offer), Some(address));
    assert_eq!(h.read_leases()?, original);
    let request = DHCPv6Factory::request_with_duid(
        idx,
        DHCPv6Factory::server_id(&offer),
        address,
        duid,
        false,
    );
    let reply = send_and_recv_v6(&h.socket, request)?.unwrap();
    assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
    let owner = h.wait_for_active_lease(address, &duid_hex)?;
    assert!(owner.row.contains("nico-duid-lease-segment"));
    assert!(!owner.row.contains(old_segment));
    Ok(())
}

#[test]
fn mac_client_can_reuse_a_reclaimed_duid_only_address() -> Result<(), eyre::Report> {
    let idx = 0x47;
    let address = DHCPv6Factory::mock_addr(idx);
    let mut config = short_expiry_config();
    config.duid_leases_v6 = true;
    config
        .expired_leases_processing
        .as_mut()
        .unwrap()
        .hold_reclaimed_time = 3600;
    let h = Harness::new_with_config(config);
    h.api_server.enable_duid_lease(address);
    let duid = DHCPv6Factory::duid_uuid(idx);
    let offer = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::solicit_with_duid(idx, duid.clone(), false),
    )?
    .unwrap();
    let request = DHCPv6Factory::request_with_duid(
        idx,
        DHCPv6Factory::server_id(&offer),
        address,
        duid.clone(),
        false,
    );
    assert_eq!(
        send_and_recv_v6(&h.socket, request)?
            .as_ref()
            .and_then(DHCPv6Factory::ia_addr),
        Some(address)
    );
    h.wait_for_no_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
    let leases = h.read_leases()?;
    assert_eq!(leases[0].state, KEA_LEASE_STATE_EXPIRED_RECLAIMED);
    assert!(
        leases[0].row.contains("nico-duid-lease-segment"),
        "{leases:?}"
    );
    assert!(h.api_server.expired_leases().is_empty());
    let (_, managed) = h.establish_lease(idx)?;
    assert_eq!(managed, address);
    let row = h.wait_for_active_lease(managed, &DHCPv6Factory::duid_ll_hex(idx))?;
    assert!(!row.row.contains("nico-duid-lease-segment"));
    Ok(())
}

// Prove trusted relay identity scopes persistence and expiry, and that expiry
// invalidates the cached API allocation before the next solicitation.
#[test]
fn relay_identity_scopes_expiry_and_refreshes_the_cache() -> Result<(), eyre::Report> {
    let idx = 0x41;
    let duid_idx = 0x61;
    let h = Harness::new_with_config(short_expiry_config());
    let duid = DHCPv6Factory::duid_ll(duid_idx);
    let duid_hex = DHCPv6Factory::duid_hex(&duid);
    let expected_addr = DHCPv6Factory::mock_addr(idx);
    let expected_mac = DHCPv6Factory::mac_string(idx);
    let initial_drops = v6_drop_metric_value(h.kea.metrics_endpoint(), "no_mac_no_option79");

    assert!(
        send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::solicit_with_inner_option79(idx, DHCPv6Factory::duid_en(12)),
        )?
        .is_none(),
        "a client-supplied option 79 must not substitute for trusted relay identity"
    );
    assert_eq!(h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP), 0);
    assert!(wait_for_v6_drop_metric_at_least(
        h.kea.metrics_endpoint(),
        "no_mac_no_option79",
        initial_drops + 1.0,
        METRIC_TIMEOUT,
    ));

    let advertise = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::solicit_with_duid(idx, duid.clone(), true),
    )?
    .expect("Kea did not respond when relay option 79 supplied the identity");
    assert_eq!(DHCPv6Factory::ia_addr(&advertise), Some(expected_addr));
    assert_eq!(
        h.api_server.discoveries().last().unwrap().mac_address,
        expected_mac
    );
    assert!(
        h.kea
            .wait_for_log("option 79 MAC disagrees with DUID MAC", MEMFILE_TIMEOUT)
    );
    let server_id = DHCPv6Factory::server_id(&advertise);
    let reply = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::request_with_duid(idx, server_id, expected_addr, duid.clone(), true),
    )?
    .expect("Kea did not persist the relay-identified lease");
    assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(expected_addr));
    let lease = h.wait_for_active_lease(expected_addr, &duid_hex)?;
    assert!(
        lease.hwaddr.eq_ignore_ascii_case(&expected_mac),
        "{lease:?}"
    );

    h.wait_for_scoped_expiry(expected_addr, &expected_mac);
    let refreshed_addr = "2001:db8::ee41".parse::<Ipv6Addr>()?;
    h.api_server
        .set_address_override(&expected_mac, &refreshed_addr.to_string());
    let discover_calls = h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP);
    let retry = send_and_recv_v6(&h.socket, DHCPv6Factory::solicit_with_duid(idx, duid, true))?
        .expect("Kea did not respond after expiry invalidated the lease cache");
    assert_eq!(DHCPv6Factory::ia_addr(&retry), Some(refreshed_addr));
    assert_eq!(
        h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP),
        discover_calls + 1,
        "post-expiry retry must fetch the current API address"
    );

    Ok(())
}

// Firmware and the installed OS use different DUIDs on the same physical NIC.
#[test]
fn boot_stage_duid_change_reuses_the_mac_owned_address() -> Result<(), eyre::Report> {
    let idx = 0xab;
    let h = Harness::new();
    let address = DHCPv6Factory::mock_addr(idx);
    let firmware_duid = DHCPv6Factory::duid_uuid(idx);
    let os_duid = DHCPv6Factory::duid_en(12);
    for duid in [&firmware_duid, &os_duid] {
        let advertise = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::solicit_with_duid(idx, duid.clone(), true),
        )?
        .expect("boot-stage SOLICIT should receive an ADVERTISE");
        assert_eq!(DHCPv6Factory::ia_addr(&advertise), Some(address));
        if duid == &os_duid {
            assert!(
                h.active_lease(address, &DHCPv6Factory::duid_hex(&firmware_duid))?
                    .is_some(),
                "ordinary SOLICIT must preserve the firmware lease until REQUEST"
            );
        }
        let reply = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::request_with_duid(
                idx,
                DHCPv6Factory::server_id(&advertise),
                address,
                duid.clone(),
                true,
            ),
        )?
        .expect("boot-stage REQUEST must complete despite a previous DUID lease");
        assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(duid))?;
    }
    assert!(
        h.active_lease(address, &DHCPv6Factory::duid_hex(&firmware_duid))?
            .is_none()
    );
    assert!(
        h.api_server.expired_leases().is_empty(),
        "a boot-stage handoff must not expire the Core allocation"
    );
    let stats = h.kea.statistics()?;
    assert_assigned_leases(&stats, 1, 1);

    Ok(())
}

#[test]
fn handoff_with_chart_allocation_settings_survives_restart_and_expires() -> Result<(), eyre::Report>
{
    for (scenario, rapid_commit) in [("REQUEST", false), ("Rapid Commit", true)] {
        let idx = 0xc6;
        let address = DHCPv6Factory::mock_addr(idx);
        let firmware_duid = DHCPv6Factory::duid_uuid(idx);
        let mut h = Harness::new_with_config(Kea6Config {
            multi_threading: false,
            pool_id: None,
            address_pool: "::1-ffff:ffff:ffff:ffff:ffff:ffff:ffff:fffe",
            rapid_commit_v6: rapid_commit,
            ..Kea6Config::default()
        });
        let assert_counts = |stats: serde_json::Value, expected: i64| {
            assert_eq!(
                stats["subnet[1].assigned-nas"][0][0], expected,
                "{scenario}"
            );
            assert_eq!(
                stats["subnet[1].pool[0].assigned-nas"][0][0], expected,
                "{scenario}: implicit chart pool"
            );
        };
        let offer = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::solicit_with_duid(idx, firmware_duid.clone(), true),
        )?
        .expect("firmware offer");
        let server_id = DHCPv6Factory::server_id(&offer);
        let firmware_reply = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::request_with_duid(
                idx,
                server_id.clone(),
                address,
                firmware_duid.clone(),
                true,
            ),
        )?
        .expect("firmware reply");
        assert_eq!(DHCPv6Factory::ia_addr(&firmware_reply), Some(address));
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&firmware_duid))?;

        let reply = if rapid_commit {
            let reply = send_and_recv_v6(
                &h.socket,
                DHCPv6Factory::solicit_with_rapid_commit_options(idx, 1),
            )?
            .expect("OS rapid commit reply");
            assert!(reply.opts().get(OptionCode::RapidCommit).is_some());
            reply
        } else {
            let original = h.read_leases()?;
            let offer =
                send_and_recv_v6(&h.socket, DHCPv6Factory::solicit(idx))?.expect("OS offer");
            assert_eq!(DHCPv6Factory::ia_addr(&offer), Some(address));
            assert_eq!(h.read_leases()?, original, "offer preserves firmware owner");
            send_and_recv_v6(
                &h.socket,
                DHCPv6Factory::request(idx, server_id.clone(), address),
            )?
            .expect("OS request reply")
        };
        assert_eq!(reply.msg_type(), v6::MessageType::Reply, "{scenario}");
        assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address), "{scenario}");
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
        assert_eq!(h.read_leases()?.len(), 1, "{scenario}");
        assert_counts(h.kea.statistics()?, 1);
        assert!(h.api_server.expired_leases().is_empty(), "{scenario}");
        h.kea.restart()?;
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
        assert_counts(h.kea.statistics()?, 1);
        let renewed = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::renew(idx, server_id.clone(), address),
        )?
        .expect("OS renewal after restart");
        assert_eq!(DHCPv6Factory::ia_addr(&renewed), Some(address));
        assert!(h.api_server.expired_leases().is_empty(), "{scenario}");

        let released = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::release_with_hop_count(idx, server_id, address, 0),
        )?
        .expect("OS release");
        assert_eq!(released.msg_type(), v6::MessageType::Reply);
        h.wait_for_no_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
        // Default background reclamation must still notify Core when no
        // subsequent allocation selects the released target for handoff.
        h.wait_for_scoped_expiry(address, &DHCPv6Factory::mac_string(idx));
        assert_counts(h.kea.statistics()?, 0);
    }
    Ok(())
}

#[test]
fn retained_reclaimed_lease_can_be_assigned_before_flush() -> Result<(), eyre::Report> {
    let original = 0xac;
    let other = 0xad;
    for (client, duid, iaid, rapid_commit) in [
        (original, DHCPv6Factory::duid_en(23), original, false),
        (other, DHCPv6Factory::duid_ll(original), original, false),
        (other, DHCPv6Factory::duid_ll(other), other, true),
    ] {
        let iaid = u32::from(iaid);
        let mut config = short_expiry_config();
        config.rapid_commit_v6 = rapid_commit;
        config
            .expired_leases_processing
            .as_mut()
            .unwrap()
            .hold_reclaimed_time = 3600;
        let h = Harness::new_with_config(config);
        let (server_id, address) = h.establish_lease(original)?;
        let old_duid = DHCPv6Factory::duid_ll_hex(original);
        h.wait_for_scoped_expiry(address, &DHCPv6Factory::mac_string(original));
        h.wait_for_no_active_lease(address, &old_duid)?;
        let reclaimed = h.read_leases()?;
        assert_eq!(reclaimed.len(), 1);
        assert_eq!(reclaimed[0].state, KEA_LEASE_STATE_EXPIRED_RECLAIMED);
        assert_eq!(normalize_hex(&reclaimed[0].duid), normalize_hex(&old_duid));
        assert_assigned_leases(&h.kea.statistics()?, 0, 0);

        let mac = DHCPv6Factory::mac_string(client);
        if client != original {
            h.api_server
                .set_address_override(&mac, &address.to_string());
            if !rapid_commit {
                // Keep the OS identity from renewal through fresh discovery.
                let renew = DHCPv6Factory::renew_with_duid(
                    client,
                    server_id.clone(),
                    address,
                    duid.clone(),
                    true,
                );
                assert!(
                    send_and_recv_v6(&h.socket, DHCPv6Factory::with_iaid(&renew, iaid))?.is_none()
                );
                assert_eq!(h.read_leases()?, reclaimed);
                assert!(wait_for_v6_drop_metric_at_least(
                    h.kea.metrics_endpoint(),
                    "stale_lease_identity",
                    1.0,
                    METRIC_TIMEOUT
                ));
            }
        }
        let packet = if rapid_commit {
            DHCPv6Factory::solicit_with_rapid_commit_options(client, 1)
        } else {
            let solicit = DHCPv6Factory::solicit_with_duid(client, duid.clone(), true);
            let advertise = send_and_recv_v6(&h.socket, DHCPv6Factory::with_iaid(&solicit, iaid))?
                .expect("offer after reclamation");
            assert_eq!(DHCPv6Factory::ia_addr(&advertise), Some(address));
            assert_eq!(
                h.read_leases()?,
                reclaimed,
                "offer changed the reclaimed row"
            );
            assert_assigned_leases(&h.kea.statistics()?, 0, 0);
            if client == original {
                // Redirect a fresh candidate for the next boot stage.
                DHCPv6Factory::request_without_address_hint(client, server_id, duid.clone())
            } else {
                // Let Kea select the reclaimed address itself for the new NIC.
                DHCPv6Factory::request_with_duid(client, server_id, address, duid.clone(), true)
            }
        };
        let reply = send_and_recv_v6(&h.socket, DHCPv6Factory::with_iaid(&packet, iaid))?
            .expect("allocation after reclamation");
        assert_eq!(reply.msg_type(), v6::MessageType::Reply);
        assert_eq!(
            reply.opts().get(OptionCode::RapidCommit).is_some(),
            rapid_commit
        );
        assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
        let owner = h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
        assert_eq!(owner.iaid, iaid);
        assert!(owner.hwaddr.eq_ignore_ascii_case(&mac));
        assert_eq!(h.read_leases()?.len(), 1);
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        assert_eq!(h.api_server.expired_leases().len(), 1);
    }
    Ok(())
}

#[test]
fn hinted_targets_enforce_stored_ownership_before_native_reuse() -> Result<(), eyre::Report> {
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    for (case, mac, state) in [
        (
            "foreign expired",
            "02:00:00:00:00:01",
            KEA_LEASE_STATE_DEFAULT,
        ),
        (
            "foreign released",
            "02:00:00:00:00:01",
            KEA_LEASE_STATE_RELEASED,
        ),
        ("unknown reclaimed", "", KEA_LEASE_STATE_EXPIRED_RECLAIMED),
        ("unknown expired", "", KEA_LEASE_STATE_DEFAULT),
        ("declined", "", KEA_LEASE_STATE_DECLINED),
    ] {
        let idx = 0xc9;
        let address = DHCPv6Factory::mock_addr(idx);
        let h = Harness::new_with_generated_leases(
            Kea6Config {
                expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                    reclaim_timer_wait_time: 3600,
                    flush_reclaimed_timer_wait_time: 3600,
                    hold_reclaimed_time: 3600,
                    max_reclaim_leases: 10,
                    max_reclaim_time: 100,
                    unwarned_reclaim_cycles: 1,
                }),
                ..Kea6Config::default()
            },
            || {
                let expired = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    - 60;
                format!(
                    "{HEADER}\n{address},{},600,{expired},1,300,0,1,128,0,0,,{mac},{state},,1,8\n",
                    DHCPv6Factory::duid_hex(&DHCPv6Factory::duid_en(29))
                )
            },
        );
        let original = h.read_leases()?;
        let assigned = h.kea.statistics()?["subnet[1].assigned-nas"][0][0]
            .as_i64()
            .unwrap();
        let info =
            send_and_recv_v6(&h.socket, DHCPv6Factory::information_request(idx))?.expect(case);
        let reply = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::request(idx, DHCPv6Factory::server_id(&info), address),
        )?;
        assert!(
            reply.as_ref().and_then(DHCPv6Factory::ia_addr).is_none(),
            "{case}"
        );
        assert_eq!(h.read_leases()?, original, "{case}");
        assert_assigned_leases(&h.kea.statistics()?, assigned, assigned);
        assert!(h.api_server.expired_leases().is_empty(), "{case}");
    }
    Ok(())
}

#[test]
fn address_collision_does_not_replace_another_mac_lease() -> Result<(), eyre::Report> {
    let h = Harness::new_with_config(Kea6Config {
        duid_leases_v6: true,
        ..Default::default()
    });
    let owner = 0x48;
    let other = 0x49;
    let (server, address) = h.establish_lease(owner)?;
    h.api_server
        .set_address_override(&DHCPv6Factory::mac_string(other), &address.to_string());
    let response = send_and_recv_v6(&h.socket, DHCPv6Factory::solicit(other))?;
    assert!(response.as_ref().and_then(DHCPv6Factory::ia_addr).is_none());
    assert!(
        h.active_lease(address, &DHCPv6Factory::duid_ll_hex(owner))?
            .is_some()
    );
    h.api_server.enable_duid_lease(address);
    let duid_request = DHCPv6Factory::request_with_duid(
        other,
        server,
        address,
        DHCPv6Factory::duid_uuid(other),
        false,
    );
    let response = send_and_recv_v6(&h.socket, duid_request)?;
    assert!(response.as_ref().and_then(DHCPv6Factory::ia_addr).is_none());
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(owner))?;
    // A rejected collision must not strand Kea in pool-wide allocation retries.
    h.establish_lease(0x50)?;
    Ok(())
}

// A cached lease can be updated by an existing-DUID REQUEST without SELECT.
// Hold that transaction at Core discovery and require the new boot stage to retry.
#[test]
fn handoff_waits_for_existing_duid_transaction() -> Result<(), eyre::Report> {
    let idx = 0xad;
    let mut h = Harness::new();
    let (server_id, address) = h.establish_lease(idx)?;
    h.kea.restart()?;
    let (entered, resume) = h.api_server.pause_next_discovery();
    h.socket.send(&DHCPv6Factory::request_with_duid(
        idx,
        server_id.clone(),
        address,
        DHCPv6Factory::duid_ll(idx),
        false,
    ))?;
    h._rt
        .block_on(async { tokio::time::timeout(METRIC_TIMEOUT, entered).await })??;
    let new_duid = DHCPv6Factory::duid_en(19);
    let request =
        DHCPv6Factory::request_with_duid(idx, server_id.clone(), address, new_duid.clone(), true);
    h.socket.send(&request)?;
    assert!(
        wait_for_v6_drop_metric_at_least(
            h.kea.metrics_endpoint(),
            "lease_transaction_busy",
            1.0,
            METRIC_TIMEOUT
        ),
        "a competing boot-stage packet must retry before Kea reads or mutates leases"
    );
    assert!(
        h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?
            .is_some()
    );
    resume.send(()).unwrap();
    let mut packet = [0u8; 1500];
    h.socket.recv(&mut packet)?;
    let response = send_and_recv_v6(&h.socket, request)?.expect("handoff retry should complete");
    assert_eq!(DHCPv6Factory::ia_addr(&response), Some(address));
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&new_duid))?;
    let old_renew = send_and_recv_v6(&h.socket, DHCPv6Factory::renew(idx, server_id, address))?;
    assert!(
        old_renew
            .as_ref()
            .and_then(DHCPv6Factory::ia_addr)
            .is_none()
    );
    assert!(
        h.active_lease(address, &DHCPv6Factory::duid_hex(&new_duid))?
            .is_some()
    );
    assert!(h.api_server.expired_leases().is_empty());
    Ok(())
}

#[test]
fn native_packet_exception_releases_transaction_guard() -> Result<(), eyre::Report> {
    let idx = 0x53;
    let h = Harness::new();
    assert!(send_and_recv_v6(&h.socket, DHCPv6Factory::request_without_server_id(idx))?.is_none());
    let discovery = &h.api_server.discoveries()[0];
    assert_eq!(discovery.mac_address, DHCPv6Factory::mac_string(idx));
    assert_eq!(
        discovery.message_kind,
        Some(rpc::MessageKind::V6Request as i32)
    );
    assert!(
        h.kea
            .wait_for_log("DHCP6_REQUIRED_OPTIONS_CHECK_FAIL", MEMFILE_TIMEOUT)
    );
    assert!(h.read_leases()?.is_empty());
    let offer = send_and_recv_v6(&h.socket, DHCPv6Factory::solicit(idx))?
        .expect("the same client must proceed after native validation fails");
    let address = DHCPv6Factory::mock_addr(idx);
    let reply = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::request(idx, DHCPv6Factory::server_id(&offer), address),
    )?
    .expect("the released guard must allow persistence");
    assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
    Ok(())
}

#[test]
fn busy_reclamation_preserves_lease_and_counters_until_retry() -> Result<(), eyre::Report> {
    let idx = 0xae;
    let address = DHCPv6Factory::mock_addr(idx);
    let duid = DHCPv6Factory::duid_ll_hex(idx);
    // A legacy persisted row can lack hwaddr. Reclamation must recover the
    // DUID MAC and collide with the lowercase option-79 packet guard.
    let h = Harness::new_with_generated_leases(short_expiry_config(), || {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        format!(
            "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source\n{address},{duid},4,{},1,3,0,1,128,0,0,,,0,,1,0\n",
            now + 4
        )
    });
    assert!(h.active_lease(address, &duid)?.unwrap().hwaddr.is_empty());
    let (entered, resume) = h.api_server.pause_next_discovery();
    h.socket.send(&DHCPv6Factory::solicit(idx))?;
    h._rt
        .block_on(async { tokio::time::timeout(METRIC_TIMEOUT, entered).await })??;
    // The native refusal proves the sweep ran; its counters must never change.
    assert!(h.kea.wait_for_log(
        "DHCPv6 lease reclamation was refused by hook",
        EXPIRY_TIMEOUT
    ));
    let stats = h.kea.statistics()?;
    assert!(h.api_server.expired_leases().is_empty());
    assert!(
        h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?
            .is_some()
    );
    assert_assigned_leases(&stats, 1, 1);
    assert_eq!(stats["reclaimed-leases"][0][0], 0);
    resume.send(()).unwrap();
    let mut packet = [0u8; 1500];
    h.socket.recv(&mut packet)?;
    h.wait_for_scoped_expiry(address, &DHCPv6Factory::mac_string(idx));
    Ok(())
}

// Prove RENEW and REBIND independently refuse to migrate a persisted lease
// when a cache miss returns a different API-owned address.
#[test]
fn renew_and_rebind_fail_closed_on_address_migration() -> Result<(), eyre::Report> {
    let idx = 0x42;
    let mut h = Harness::new();
    let (server_id, original_addr) = h.establish_lease(idx)?;
    let duid = DHCPv6Factory::duid_ll_hex(idx);
    let migrated_addr = "2001:db8::ee42".parse::<Ipv6Addr>()?;
    h.api_server
        .set_address_override(&DHCPv6Factory::mac_string(idx), &migrated_addr.to_string());

    let discover_calls = h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP);

    for (exchange, packet, diagnostic) in [
        (
            "RENEW",
            DHCPv6Factory::renew(idx, server_id, original_addr),
            "existing DHCPv6 lease snapshot was refused by hook",
        ),
        (
            "REBIND",
            DHCPv6Factory::rebind(idx, original_addr),
            "existing DHCPv6 lease snapshot was refused by hook",
        ),
    ] {
        h.kea.restart()?;
        let original = h.wait_for_active_lease(original_addr, &duid)?;
        std::thread::sleep(Duration::from_secs(1));
        let calls_before_exchange = h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP);
        assert!(
            send_and_recv_v6(&h.socket, packet)?.is_none(),
            "{exchange} must not send a reply for a changed API address"
        );
        assert_eq!(
            h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP),
            calls_before_exchange + 1,
            "{exchange} should refresh the empty hook cache"
        );
        assert!(
            h.kea.wait_for_log(diagnostic, MEMFILE_TIMEOUT),
            "{exchange} should explain the fail-closed decision"
        );
        assert_eq!(
            h.active_lease(original_addr, &duid)?,
            Some(original),
            "{exchange} must preserve every lease field, including expiry/CLTT"
        );
        assert!(
            h.active_lease(migrated_addr, &duid)?.is_none(),
            "{exchange} must not persist the changed API address"
        );
    }
    assert_eq!(
        h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP),
        discover_calls + 2,
        "RENEW and REBIND should each refresh an empty hook cache"
    );
    Ok(())
}

// Prove CONFIRM consults the identity-wide cache without another Core request
// and reports whether each proposed address belongs to the cached prefix.
#[test]
fn confirm_is_cache_only_and_requires_the_cached_prefix() -> Result<(), eyre::Report> {
    let idx = 0x43;
    let h = Harness::new();
    // Seed a vendor-specific cache entry, then deliberately omit vendor class
    // from CONFIRM to exercise the identity-only fallback.
    let advertise = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::solicit_with_vendor_class(idx, b"HTTPClient"),
    )?
    .expect("Kea did not respond to vendor-class SOLICIT");
    let address = DHCPv6Factory::mock_addr(idx);
    assert_eq!(DHCPv6Factory::ia_addr(&advertise), Some(address));
    let discover_calls = h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP);

    let cases = [
        (
            "cached on-prefix address",
            idx,
            0x70,
            address,
            Status::Success,
        ),
        (
            "cached identity with off-prefix address",
            idx,
            0x71,
            "2001:db9::1".parse()?,
            Status::NotOnLink,
        ),
        (
            "uncached identity",
            idx + 1,
            0x72,
            DHCPv6Factory::mock_addr(idx + 1),
            Status::NotOnLink,
        ),
    ];
    for (case, client_idx, transaction_id, confirmed_addr, expected_status) in cases {
        let response = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::confirm(client_idx, transaction_id, confirmed_addr),
        )?
        .unwrap_or_else(|| panic!("Kea did not respond to CONFIRM case {case}"));
        assert_eq!(response.msg_type(), v6::MessageType::Reply, "{case}");
        assert_status(&response, expected_status);
    }
    assert_eq!(
        h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP),
        discover_calls,
        "CONFIRM must resolve exclusively from the lease cache"
    );

    Ok(())
}

#[test]
fn unrelated_cached_renew_stays_available_during_discovery() -> Result<(), eyre::Report> {
    let cached = 0x61;
    let uncached = 0x62;
    let h = Harness::new();
    let (server_id, address) = h.establish_lease(cached)?;
    let calls_before = h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP);
    let (entered, resume) = h.api_server.pause_next_discovery();
    h.socket.send(&DHCPv6Factory::solicit_with_address_hint(
        uncached,
        address,
        DHCPv6Factory::duid_ll(uncached),
    ))?;
    h._rt
        .block_on(async { tokio::time::timeout(METRIC_TIMEOUT, entered).await })??;

    let renewal = DHCPv6Factory::renew(cached, server_id, address);
    let response = send_and_recv_v6(&h.socket, renewal.clone());
    let busy_drops = v6_drop_metric_value(h.kea.metrics_endpoint(), "lease_transaction_busy");
    // Release the mock even when the availability check failed.
    drop(resume);
    let mut packet = [0u8; 1500];
    h.socket.recv(&mut packet)?;
    let retry = send_and_recv_v6(&h.socket, renewal)?;
    assert_eq!(
        retry.as_ref().and_then(DHCPv6Factory::ia_addr),
        Some(address)
    );
    assert_eq!(
        h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP),
        calls_before + 1
    );
    assert!(
        h.active_lease(address, &DHCPv6Factory::duid_ll_hex(cached))?
            .is_some()
    );
    assert_eq!(
        response?.as_ref().and_then(DHCPv6Factory::ia_addr),
        Some(address),
        "an unrelated slow discovery must not block a cached renewal; busy drops: {busy_drops}"
    );
    Ok(())
}

#[test]
fn stale_lease_end_messages_preserve_handoff_owner() -> Result<(), eyre::Report> {
    let idx = 0x63;
    let h = Harness::new();
    let (server_id, address) = h.establish_lease(idx)?;
    let new_duid = DHCPv6Factory::duid_en(20);
    let response = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::request_with_duid(idx, server_id.clone(), address, new_duid.clone(), true),
    )?;
    assert_eq!(
        response.as_ref().and_then(DHCPv6Factory::ia_addr),
        Some(address)
    );
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&new_duid))?;

    for (case, packet) in [
        (
            "old release",
            DHCPv6Factory::release_with_hop_count(idx, server_id.clone(), address, 0),
        ),
        (
            "old decline",
            DHCPv6Factory::decline_with_hop_count(idx, server_id, address, 0),
        ),
    ] {
        let response = send_and_recv_v6(&h.socket, packet)?;
        assert!(response.is_some(), "{case} must receive a protocol reply");
        assert!(
            h.active_lease(address, &DHCPv6Factory::duid_hex(&new_duid))?
                .is_some(),
            "{case}"
        );
        assert!(h.api_server.expired_leases().is_empty(), "{case}");
        assert_eq!(
            h.kea.statistics()?["subnet[1].assigned-nas"][0][0],
            1,
            "{case}"
        );
    }
    Ok(())
}

// The Rust receive boundary must reject unsupported shapes even on cache hits,
// before native per-IA allocation or the stale-owner guard can mutate a lease.
#[test]
fn unsupported_ia_shapes_do_not_reach_native_handoff() -> Result<(), eyre::Report> {
    let idx = 0xc6;
    let h = Harness::new_with_config(Kea6Config {
        rapid_commit_v6: true,
        kea_rapid_commit_v6: true,
        ..Kea6Config::default()
    });
    let (server_id, address) = h.establish_lease(idx)?;
    let original = h.read_leases()?;
    let before = h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP);
    for (attempt, (packet, duplicate_na)) in [
        (
            DHCPv6Factory::request(idx, server_id.clone(), address),
            true,
        ),
        (
            DHCPv6Factory::solicit_with_rapid_commit_options(idx, 1),
            true,
        ),
        (DHCPv6Factory::renew(idx, server_id, address), false),
        (DHCPv6Factory::rebind(idx, address), false),
    ]
    .into_iter()
    .enumerate()
    {
        let packet = DHCPv6Factory::with_unsupported_ia_shape(&packet, duplicate_na);
        assert!(send_and_recv_v6(&h.socket, packet)?.is_none());
        assert!(wait_for_v6_drop_metric_at_least(
            h.kea.metrics_endpoint(),
            "unsupported_message",
            (attempt + 1) as f64,
            METRIC_TIMEOUT,
        ));
        assert_eq!(
            v6_drop_metric_value(h.kea.metrics_endpoint(), "stale_lease_identity"),
            0.0
        );
        assert_eq!(h.read_leases()?, original);
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        assert_eq!(h.api_server.calls_for(ENDPOINT_DISCOVER_DHCP), before);
    }
    Ok(())
}

#[test]
fn expired_firmware_lease_hands_off_without_core_expiry() -> Result<(), eyre::Report> {
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    let idx = 0xc5;
    let address = DHCPv6Factory::mock_addr(idx);
    let mut h = Harness::new_with_generated_leases(
        Kea6Config {
            continue_after_store_failure: true,
            expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                reclaim_timer_wait_time: 3600,
                flush_reclaimed_timer_wait_time: 3600,
                hold_reclaimed_time: 3600,
                max_reclaim_leases: 10,
                max_reclaim_time: 100,
                unwarned_reclaim_cycles: 1,
            }),
            ..Kea6Config::default()
        },
        || {
            let expired = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                - 60;
            format!(
                "{HEADER}\n{address},{},600,{expired},1,300,0,{idx},128,0,0,,{},0,,1,8\n",
                DHCPv6Factory::duid_ll_hex(idx),
                DHCPv6Factory::mac_string(idx)
            )
        },
    );
    let original = h.read_leases()?;
    assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    let os_duid = DHCPv6Factory::duid_en(27);
    let offer = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::solicit_with_duid(idx, os_duid.clone(), true),
    )?
    .expect("OS offer after firmware expiry");
    assert_eq!(DHCPv6Factory::ia_addr(&offer), Some(address));
    assert_eq!(
        h.read_leases()?,
        original,
        "offer must preserve expired row"
    );
    assert!(h.api_server.expired_leases().is_empty());

    #[cfg(target_os = "linux")]
    {
        h.kea.lease_io.arm(address, &os_duid, false)?;
        let refused = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::request_with_duid(
                idx,
                DHCPv6Factory::server_id(&offer),
                address,
                os_duid.clone(),
                true,
            ),
        )?;
        h.kea.lease_io.wait_for_hit(1)?;
        assert!(refused.as_ref().and_then(DHCPv6Factory::ia_addr).is_none());
        assert_eq!(
            h.read_leases()?,
            original,
            "failed handoff must preserve the selected expired row"
        );
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        assert!(h.api_server.expired_leases().is_empty());
        h.kea.lease_io.release()?;
        // Retry below in the same process to verify the refused handoff leaves
        // neither a retired row nor transaction ownership that blocks recovery.
    }

    // A hint sends the expired row through native reclamation before SELECT.
    let reply = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::request_with_duid(
            idx,
            DHCPv6Factory::server_id(&offer),
            address,
            os_duid.clone(),
            true,
        ),
    )?
    .expect("OS reply after firmware expiry");
    assert!(
        h.api_server.expired_leases().is_empty(),
        "retiring the selected firmware row must preserve Core assignment"
    );
    assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&os_duid))?;
    assert_eq!(h.read_leases()?.len(), 1);
    assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    h.kea.restart()?;
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&os_duid))?;
    assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    Ok(())
}

#[test]
fn released_firmware_lease_hands_off_without_core_expiry() -> Result<(), eyre::Report> {
    for hint in [false, true] {
        let idx = 0xc5;
        let mut h = Harness::new_with_config(Kea6Config {
            address_pool: "::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                reclaim_timer_wait_time: 3600,
                flush_reclaimed_timer_wait_time: 3600,
                hold_reclaimed_time: 3600,
                max_reclaim_leases: 10,
                max_reclaim_time: 100,
                unwarned_reclaim_cycles: 1,
            }),
            ..Kea6Config::default()
        });
        let (server_id, address) = h.establish_lease(idx)?;
        let release = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::release_with_hop_count(idx, server_id.clone(), address, 0),
        )?
        .expect("firmware release reply");
        assert_eq!(release.msg_type(), v6::MessageType::Reply);
        h.wait_for_no_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
        // Native expiry compares whole seconds with a strict inequality.
        // Let the released zero-lifetime row become reusable before the OS boots.
        std::thread::sleep(Duration::from_secs(1));
        let released = h.read_leases()?;
        assert_eq!(released.len(), 1);
        assert_assigned_leases(&h.kea.statistics()?, 0, 0);
        let duid = DHCPv6Factory::duid_en(27);
        let offer = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::solicit_with_duid(idx, duid.clone(), true),
        )?
        .expect("OS offer after release");
        assert_eq!(DHCPv6Factory::ia_addr(&offer), Some(address));
        assert_eq!(
            h.read_leases()?,
            released,
            "offer must preserve released row"
        );
        let request = if hint {
            DHCPv6Factory::request_with_duid(idx, server_id, address, duid.clone(), true)
        } else {
            DHCPv6Factory::request_without_address_hint(idx, server_id, duid.clone())
        };
        let reply = send_and_recv_v6(&h.socket, request)?.expect("OS reply after release");
        assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        assert!(
            h.api_server.expired_leases().is_empty(),
            "handoff must preserve Core assignment"
        );
        h.kea.restart()?;
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    }
    Ok(())
}

#[test]
fn handoff_redirects_preserve_assigned_counts() -> Result<(), eyre::Report> {
    let idx = 0x64;
    for (case, reserved, selected, pool_count) in [
        (
            "in-pool candidate to out-of-pool target",
            false,
            "2001:db8:1::64",
            0,
        ),
        (
            "out-of-pool reservation to in-pool target",
            true,
            "2001:db8::64",
            1,
        ),
    ] {
        let mut h = Harness::new_with_config(Kea6Config {
            reserved_address: reserved.then_some(("00030001020000000064", "2001:db8:1::64", false)),
            ..Kea6Config::default()
        });
        let address = selected.parse::<Ipv6Addr>()?;
        h.api_server
            .set_address_override(&DHCPv6Factory::mac_string(idx), selected);
        let os_duid = if reserved {
            DHCPv6Factory::duid_ll(idx)
        } else {
            DHCPv6Factory::duid_en(21)
        };
        for duid in [DHCPv6Factory::duid_uuid(idx), os_duid] {
            let advertise = send_and_recv_v6(
                &h.socket,
                DHCPv6Factory::solicit_with_duid(idx, duid.clone(), true),
            )?
            .expect(case);
            assert_eq!(DHCPv6Factory::ia_addr(&advertise), Some(address), "{case}");
            let response = send_and_recv_v6(
                &h.socket,
                DHCPv6Factory::request_with_duid(
                    idx,
                    DHCPv6Factory::server_id(&advertise),
                    address,
                    duid.clone(),
                    true,
                ),
            )?;
            assert_eq!(
                response.as_ref().and_then(DHCPv6Factory::ia_addr),
                Some(address),
                "{case}"
            );
            h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
            assert_assigned_leases(&h.kea.statistics()?, 1, pool_count);
            assert!(h.api_server.expired_leases().is_empty());
            h.kea.restart()?;
            h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
            assert_assigned_leases(&h.kea.statistics()?, 1, pool_count);
        }
    }
    Ok(())
}

// Exercise both native reuse entry points, including the UPDATE performed by
// REQUEST after the hook redirects an expired allocator candidate.
#[test]
fn expired_candidate_redirects_to_authoritative_address() -> Result<(), eyre::Report> {
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    for (case, hint, target_exists, collision) in [
        ("iterative candidate, absent target", false, false, false),
        ("explicit hint, same owner target", true, true, false),
        ("explicit hint, foreign owner refusal", true, true, true),
        ("iterative candidate refusal", false, true, true),
    ] {
        let idx = 0x65;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let old_duid = DHCPv6Factory::duid_ll_hex(1);
        let old_mac = DHCPv6Factory::mac_string(1);
        let candidate = "2001:db8::1".parse::<Ipv6Addr>()?;
        let address = DHCPv6Factory::mock_addr(idx);
        let mut rows = format!(
            "{HEADER}\n{candidate},{old_duid},600,{},1,300,0,1,128,0,0,,{old_mac},0,,1,1\n",
            now - 60
        );
        let owner = if collision { idx + 1 } else { idx };
        let owner_duid = DHCPv6Factory::duid_ll_hex(owner);
        if target_exists {
            rows.push_str(&format!(
                "{address},{owner_duid},7200,{},1,3600,0,1,128,0,0,,{},0,,1,1\n",
                now + 7200,
                DHCPv6Factory::mac_string(owner)
            ));
        }
        let mut h = Harness::new_with_leases(
            Kea6Config {
                address_pool: if hint {
                    "::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"
                } else {
                    "2001:db8::1-2001:db8::ffff"
                },
                expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                    reclaim_timer_wait_time: 3600,
                    flush_reclaimed_timer_wait_time: 3600,
                    hold_reclaimed_time: 0,
                    max_reclaim_leases: 10,
                    max_reclaim_time: 100,
                    unwarned_reclaim_cycles: 1,
                }),
                ..Kea6Config::default()
            },
            &rows,
        );
        let new_duid = DHCPv6Factory::duid_en(22);
        let solicit = if hint {
            DHCPv6Factory::solicit_with_address_hint(idx, candidate, new_duid.clone())
        } else {
            DHCPv6Factory::solicit_with_duid(idx, new_duid.clone(), true)
        };
        let offer = send_and_recv_v6(&h.socket, solicit)?.expect(case);
        assert_eq!(
            DHCPv6Factory::ia_addr(&offer),
            (!collision).then_some(address),
            "{case}"
        );
        assert_eq!(
            h.read_leases()?.len(),
            1 + usize::from(target_exists),
            "ordinary SOLICIT must not persist: {case}"
        );
        if !hint && !collision {
            // Reset the iterative allocator cursor advanced by SOLICIT so
            // REQUEST must encounter the persisted expired candidate again.
            h.kea.restart()?;
        }
        let request = if hint || collision {
            DHCPv6Factory::request_with_duid(
                idx,
                DHCPv6Factory::server_id(&offer),
                candidate,
                new_duid.clone(),
                true,
            )
        } else {
            DHCPv6Factory::request_without_address_hint(
                idx,
                DHCPv6Factory::server_id(&offer),
                new_duid.clone(),
            )
        };
        let response = send_and_recv_v6(&h.socket, request)?.expect(case);
        assert_eq!(
            DHCPv6Factory::ia_addr(&response),
            (!collision).then_some(address),
            "{case}"
        );
        if collision {
            let retry = send_and_recv_v6(
                &h.socket,
                DHCPv6Factory::request_with_duid(
                    idx,
                    DHCPv6Factory::server_id(&offer),
                    candidate,
                    new_duid,
                    true,
                ),
            )?
            .expect(case);
            assert!(DHCPv6Factory::ia_addr(&retry).is_none(), "{case}");
            assert!(h.active_lease(address, &owner_duid)?.is_some(), "{case}");
            assert_assigned_leases(&h.kea.statistics()?, 1, 1);
            assert_eq!(
                h.api_server.expired_leases().len(),
                1,
                "repeated refusal must not reclaim twice: {case}"
            );
        } else {
            h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&new_duid))?;
            assert!(
                !h.read_leases()?
                    .iter()
                    .any(|lease| lease.address == candidate
                        && lease.valid_lifetime > 0
                        && lease.state == KEA_LEASE_STATE_DEFAULT),
                "expired candidate must be retired: {case}"
            );
            assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        }
        // An allocation refusal must leave the daemon serving other clients.
        h.establish_lease(idx + 2)?;
    }
    Ok(())
}

// A file-size limit makes the real memfile append fail, before either its disk
// row or its in-memory index changes. Exercise both native sweep modes and the
// allocation-time path whose caller otherwise leaves the expired row unchanged.
#[cfg(target_os = "linux")]
#[test]
fn reclamation_recovers_from_memfile_write_failure() -> Result<(), eyre::Report> {
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    for (case, sweep_remove) in [
        ("allocation followed by SELECT refusal", None),
        ("sweep retaining reclaimed row", Some(false)),
        ("sweep removing row", Some(true)),
    ] {
        let idx = 0x67;
        let candidate = "2001:db8::1".parse::<Ipv6Addr>()?;
        let address = DHCPv6Factory::mock_addr(idx);
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let context = serde_json::json!({"ISC": {"relay-info": [{"hop": 0, "link": "2001:db8::1", "peer": "fe80::1"}]}})
            .to_string()
            .replace(',', "&#x2c");
        let rows = format!(
            "{HEADER}\n{candidate},{},600,{},1,300,0,1,128,1,1,expired.example.test,{},0,{context},1,1\n{address},{},7200,{},1,3600,0,1,128,0,0,,{},0,,1,1\n",
            DHCPv6Factory::duid_ll_hex(1),
            now - 60,
            DHCPv6Factory::mac_string(1),
            DHCPv6Factory::duid_ll_hex(idx + 1),
            now + 7200,
            DHCPv6Factory::mac_string(idx + 1),
        );
        let mut h = Harness::new_with_leases(
            Kea6Config {
                continue_after_store_failure: true,
                // Include the hint even if Kea considers it outside the link prefix.
                address_pool: "::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                    reclaim_timer_wait_time: 3600,
                    flush_reclaimed_timer_wait_time: 3600,
                    hold_reclaimed_time: 3600,
                    max_reclaim_leases: 10,
                    max_reclaim_time: 100,
                    unwarned_reclaim_cycles: 1,
                }),
                ..Kea6Config::default()
            },
            &rows,
        );
        let duid = DHCPv6Factory::duid_en(24);
        let offer = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::solicit_with_address_hint(idx, candidate, duid.clone()),
        )?
        .expect(case);
        let server_id = DHCPv6Factory::server_id(&offer);
        let reclaim = |h: &Harness| -> Result<(), eyre::Report> {
            if let Some(remove) = sweep_remove {
                h.kea.reclaim_expired_leases(remove)?;
            } else {
                let response = send_and_recv_v6(
                    &h.socket,
                    DHCPv6Factory::request_with_duid(
                        idx,
                        server_id.clone(),
                        candidate,
                        duid.clone(),
                        true,
                    ),
                )?
                .expect(case);
                assert!(DHCPv6Factory::ia_addr(&response).is_none(), "{case}");
            }
            Ok(())
        };
        let original = fs::read(&h.lease_file_path)?;
        h.kea.set_file_size_limit(Some(original.len() as u64))?;
        for attempt in 1..=2 {
            reclaim(&h)?;
            assert_eq!(
                h.kea.wait_for_log_count(
                    "lease6_expire: could not retire 2001:db8::1: failed to write CSV row",
                    attempt,
                    MEMFILE_TIMEOUT,
                ),
                attempt,
                "each attempt must reach the failed storage write: {case}",
            );
            assert_eq!(fs::read(&h.lease_file_path)?, original, "{case}");
            assert!(
                h.api_server.expired_leases().is_empty(),
                "Core must not expire a lease until Kea can retire its row: {case}"
            );
            let stats = h.kea.statistics()?;
            assert_assigned_leases(&stats, 2, 2);
            assert_eq!(stats["reclaimed-leases"][0][0], 0, "{case}");
            assert_eq!(stats["subnet[1].reclaimed-leases"][0][0], 0, "{case}");
            assert_pool_stat(&stats, "reclaimed-leases", 0);
        }
        h.kea.set_file_size_limit(None)?;
        reclaim(&h)?;
        h.wait_for_no_active_lease(candidate, &DHCPv6Factory::duid_ll_hex(1))?;
        let leases = h.read_leases()?;
        let retired = leases
            .iter()
            .find(|lease| lease.address == candidate)
            .unwrap();
        if sweep_remove == Some(true) {
            assert_eq!(retired.valid_lifetime, 0, "{case}");
        } else {
            assert_eq!(retired.state, KEA_LEASE_STATE_EXPIRED_RECLAIMED, "{case}");
            let contents = fs::read_to_string(&h.lease_file_path)?;
            let row = contents
                .lines()
                .rev()
                .find(|line| line.starts_with(&format!("{candidate},")))
                .unwrap();
            let columns = row.split(',').collect::<Vec<_>>();
            assert_eq!(
                &columns[9..12],
                &["0", "0", ""],
                "reclamation clears DNS metadata: {case}"
            );
            assert_eq!(
                columns[14], "",
                "reclamation clears extended metadata: {case}"
            );
        }
        h.wait_for_scoped_expiry(candidate, &DHCPv6Factory::mac_string(1));
        let stats = h.kea.statistics()?;
        assert_assigned_leases(&stats, 1, 1);
        assert_eq!(stats["reclaimed-leases"][0][0], 1, "{case}");
        assert_eq!(stats["subnet[1].reclaimed-leases"][0][0], 1, "{case}");
        assert_pool_stat(&stats, "reclaimed-leases", 1);
        reclaim(&h)?;
        assert_eq!(h.api_server.expired_leases().len(), 1, "{case}");
        assert_eq!(h.kea.statistics()?["reclaimed-leases"][0][0], 1, "{case}");
        // Restart reloads the retired row; it must not expire Core again. The
        // same-MAC client must then be able to reuse its address normally.
        h.kea.restart()?;
        reclaim(&h)?;
        assert_eq!(h.api_server.expired_leases().len(), 1, "{case}");
        h.establish_lease(1)?;
        assert_assigned_leases(&h.kea.statistics()?, 2, 2);
        assert!(
            h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx + 1))?
                .is_some(),
            "{case}"
        );
    }
    Ok(())
}

// IAID is part of Kea ownership independently of DUID. The same OS DUID may
// change IAID across boots; delayed packets from the old IA must not renew it.
#[test]
fn changed_iaid_handoff_rejects_old_renew_and_rebind() -> Result<(), eyre::Report> {
    let idx = 0xaf;
    let mut h = Harness::new();
    let (server_id, address) = h.establish_lease(idx)?;
    let new_iaid = 0xfeed;
    let offer = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::with_iaid(&DHCPv6Factory::solicit(idx), new_iaid),
    )?
    .expect("IAID offer");
    assert_eq!(DHCPv6Factory::ia_addr(&offer), Some(address));
    assert_eq!(
        h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?
            .unwrap()
            .iaid,
        u32::from(idx)
    );
    let reply = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::with_iaid(
            &DHCPv6Factory::request(idx, server_id.clone(), address),
            new_iaid,
        ),
    )?
    .expect("IAID handoff");
    assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
    let owner = h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
    assert_eq!(owner.iaid, new_iaid);
    // A full row comparison after the clock advances catches hidden CLTT writes.
    std::thread::sleep(Duration::from_secs(1));
    for packet in [
        DHCPv6Factory::renew(idx, server_id, address),
        DHCPv6Factory::rebind(idx, address),
    ] {
        assert!(send_and_recv_v6(&h.socket, packet)?.is_none());
        assert_eq!(
            h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?
                .as_ref(),
            Some(&owner)
        );
    }
    assert!(wait_for_v6_drop_metric_at_least(
        h.kea.metrics_endpoint(),
        "stale_lease_identity",
        2.0,
        METRIC_TIMEOUT
    ));
    assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    assert!(h.api_server.expired_leases().is_empty());
    h.kea.restart()?;
    assert_eq!(
        h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?,
        Some(owner)
    );
    Ok(())
}

// Matching MACs do not grant ownership across Kea subnets, even when Core
// selects the same address. Keep the persisted row and both subnets' gauges.
#[test]
fn handoff_refuses_same_mac_in_another_subnet() -> Result<(), eyre::Report> {
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    for (expired, state) in [
        (false, KEA_LEASE_STATE_DEFAULT),
        (true, KEA_LEASE_STATE_DEFAULT),
        (true, KEA_LEASE_STATE_EXPIRED_RECLAIMED),
    ] {
        let idx = 0xb1;
        let address = DHCPv6Factory::mock_addr(idx);
        let h = Harness::new_with_generated_leases(
            Kea6Config {
                expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                    reclaim_timer_wait_time: 3600,
                    flush_reclaimed_timer_wait_time: 3600,
                    hold_reclaimed_time: 3600,
                    max_reclaim_leases: 10,
                    max_reclaim_time: 100,
                    unwarned_reclaim_cycles: 1,
                }),
                ..Kea6Config::default()
            },
            || {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                format!(
                    "{HEADER}\n{address},{},7200,{},2,3600,0,1,128,0,0,,{},{state},,1,1\n",
                    DHCPv6Factory::duid_ll_hex(idx),
                    if expired { now - 60 } else { now + 7200 },
                    DHCPv6Factory::mac_string(idx)
                )
            },
        );
        let before = h.read_leases()?;
        let stats = h.kea.statistics()?;
        let duid = DHCPv6Factory::duid_en(25);
        let offer = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::solicit_with_duid(idx, duid.clone(), true),
        )?
        .expect("refused offer");
        assert!(DHCPv6Factory::ia_addr(&offer).is_none());
        let reply = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::request_with_duid(
                idx,
                DHCPv6Factory::server_id(&offer),
                address,
                duid,
                true,
            ),
        )?;
        assert!(reply.as_ref().and_then(DHCPv6Factory::ia_addr).is_none());
        assert_eq!(h.read_leases()?, before);
        let after = h.kea.statistics()?;
        for (name, value) in stats.as_object().unwrap() {
            if name.ends_with(".assigned-nas") {
                assert_eq!(after[name][0][0], value[0][0], "{name}");
            }
        }
        assert!(h.api_server.expired_leases().is_empty());
    }
    Ok(())
}

// Fail the new owner's actual CSV append after earlier candidate retirement
// has succeeded. Both in-memory counters and restart-loaded ownership must
// survive, and retry must complete without repeating Core expiry.
#[cfg(target_os = "linux")]
#[test]
fn handoff_recovers_from_native_persistence_failure() -> Result<(), eyre::Report> {
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    for (case, expired_candidate, existing_target, outside_pool) in [
        ("fresh candidate replaces live owner", false, true, false),
        ("retired candidate replaces live owner", true, true, false),
        ("retired candidate inserts new owner", true, false, false),
        (
            "retired candidate redirects outside pool",
            true,
            false,
            true,
        ),
    ] {
        let idx = 0xb2;
        let candidate = DHCPv6Factory::mock_addr(1);
        let address = DHCPv6Factory::mock_addr(idx);
        let mut h = Harness::new_with_generated_leases(
            Kea6Config {
                continue_after_store_failure: true,
                address_pool: if outside_pool {
                    "2001:db8::1-2001:db8::1"
                } else {
                    "::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"
                },
                expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                    reclaim_timer_wait_time: 3600,
                    flush_reclaimed_timer_wait_time: 3600,
                    hold_reclaimed_time: 3600,
                    max_reclaim_leases: 10,
                    max_reclaim_time: 100,
                    unwarned_reclaim_cycles: 1,
                }),
                ..Kea6Config::default()
            },
            || {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                let mut rows = format!("{HEADER}\n");
                if expired_candidate {
                    rows.push_str(&format!(
                        "{candidate},{},600,{},1,300,0,1,128,0,0,,{},0,,1,1\n",
                        DHCPv6Factory::duid_ll_hex(1),
                        now - 60,
                        DHCPv6Factory::mac_string(1)
                    ));
                }
                if existing_target {
                    rows.push_str(&format!(
                        "{address},{},7200,{},1,3600,0,1,128,0,0,,{},0,,1,1\n",
                        DHCPv6Factory::duid_ll_hex(idx),
                        now + 7200,
                        DHCPv6Factory::mac_string(idx)
                    ));
                }
                rows
            },
        );
        let old_owner = h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
        let new_duid = DHCPv6Factory::duid_en(26);
        let offer = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::solicit_with_address_hint(idx, candidate, new_duid.clone()),
        )?
        .expect(case);
        assert_eq!(DHCPv6Factory::ia_addr(&offer), Some(address), "{case}");
        let request = DHCPv6Factory::request_with_duid(
            idx,
            DHCPv6Factory::server_id(&offer),
            candidate,
            new_duid.clone(),
            true,
        );
        h.kea.lease_io.arm(address, &new_duid, false)?;
        for attempt in 1..=2 {
            let reply = send_and_recv_v6(&h.socket, request.clone())?;
            assert!(
                reply.as_ref().and_then(DHCPv6Factory::ia_addr).is_none(),
                "{case}"
            );
            h.kea.lease_io.wait_for_hit(attempt)?;
            assert_eq!(
                h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?
                    .as_ref(),
                old_owner.as_ref(),
                "{case}: preserve old owner"
            );
            assert!(
                h.active_lease(address, &DHCPv6Factory::duid_hex(&new_duid))?
                    .is_none(),
                "{case}"
            );
            if expired_candidate {
                let rows = h.read_leases()?;
                let retired = rows
                    .iter()
                    .find(|lease| lease.address == candidate)
                    .unwrap();
                assert_eq!(
                    retired.state, KEA_LEASE_STATE_EXPIRED_RECLAIMED,
                    "earlier retirement must succeed: {case}"
                );
                h.wait_for_scoped_expiry(candidate, &DHCPv6Factory::mac_string(1));
            } else {
                assert!(h.api_server.expired_leases().is_empty());
            }
            assert_assigned_leases(
                &h.kea.statistics()?,
                i64::from(existing_target),
                i64::from(existing_target),
            );
        }
        // Recover storage before shutdown: a refused row must not be replayed
        // by the stream's close after its original append failed.
        h.kea.lease_io.release()?;
        h.kea.restart()?;
        assert_eq!(
            h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?
                .as_ref(),
            old_owner.as_ref(),
            "restart: {case}"
        );
        assert_assigned_leases(
            &h.kea.statistics()?,
            i64::from(existing_target),
            i64::from(existing_target),
        );
        let reply = send_and_recv_v6(&h.socket, request)?.expect(case);
        assert_eq!(
            DHCPv6Factory::ia_addr(&reply),
            Some(address),
            "retry: {case}"
        );
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&new_duid))?;
        assert_eq!(
            h.api_server.expired_leases().len(),
            usize::from(expired_candidate),
            "no repeated expiry: {case}"
        );
        assert_assigned_leases(&h.kea.statistics()?, 1, i64::from(!outside_pool));
        if outside_pool {
            let lease = h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&new_duid))?;
            assert_eq!(
                lease.row.rsplit(',').next(),
                Some("0"),
                "target must not retain the candidate pool ID"
            );
        }
        h.kea.restart()?;
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&new_duid))?;
        assert_assigned_leases(&h.kea.statistics()?, 1, i64::from(!outside_pool));
    }
    Ok(())
}

// A failed rollback must stop Kea even with serve-retry-continue, so retries
// and background file rotation cannot reopen uncertain persistent state.
#[cfg(target_os = "linux")]
#[test]
fn rollback_failure_requires_explicit_memfile_recovery() -> Result<(), eyre::Report> {
    let idx = 0xc7;
    let mut h = Harness::new_with_config(Kea6Config {
        continue_after_store_failure: true,
        ..Kea6Config::default()
    });
    let (server_id, address) = h.establish_lease(idx)?;
    let original = h.read_leases()?;
    let duid = DHCPv6Factory::duid_uuid(idx);
    let request = DHCPv6Factory::request_with_duid(idx, server_id, address, duid.clone(), true);
    h.kea.lease_io.arm_rollback_failure(address, &duid)?;
    let refused = send_and_recv_v6(&h.socket, request.clone())?;
    assert!(refused.as_ref().and_then(DHCPv6Factory::ia_addr).is_none());
    assert!(
        h.kea
            .wait_for_log("cannot roll back failed IPv6 lease append", MEMFILE_TIMEOUT)
    );
    h.kea.wait_for_failure()?;
    h.kea.lease_io.release()?;
    assert_eq!(h.read_leases()?, original);
    assert!(h.api_server.expired_leases().is_empty());
    // The injected failure wrote no bytes: the retained file is already valid.
    // A real rollback failure requires operator inspection/repair before restart.
    h.kea.restart()?;
    let recovered = send_and_recv_v6(&h.socket, request)?.expect("operator recovery retry");
    assert_eq!(DHCPv6Factory::ia_addr(&recovered), Some(address));
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
    assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn failed_memfile_reopen_preserves_file_and_fatal_policy() -> Result<(), eyre::Report> {
    for fail_existing_open in [false, true] {
        let idx = 0xc8;
        let mut h = Harness::new();
        let (server_id, address) = h.establish_lease(idx)?;
        let original = h.read_leases()?;
        let duid = DHCPv6Factory::duid_uuid(idx);
        let request = DHCPv6Factory::request_with_duid(idx, server_id, address, duid.clone(), true);
        h.kea
            .lease_io
            .arm_reopen_failure(address, &duid, fail_existing_open)?;
        let refused = send_and_recv_v6(&h.socket, request.clone())?;
        assert!(refused.as_ref().and_then(DHCPv6Factory::ia_addr).is_none());
        h.kea.lease_io.wait_for_hit(1)?;
        h.kea.wait_for_failure()?;
        assert_eq!(
            h.read_leases()?,
            original,
            "recovery must never recreate the lease file"
        );
        if fail_existing_open {
            assert!(h.kea.wait_for_log(
                "cannot reopen IPv6 lease file after rollback",
                MEMFILE_TIMEOUT
            ));
        }
        h.kea.lease_io.release()?;
        h.kea.restart()?;
        assert_eq!(h.read_leases()?, original);
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        let recovered = send_and_recv_v6(&h.socket, request)?.expect("storage recovery retry");
        assert_eq!(DHCPv6Factory::ia_addr(&recovered), Some(address));
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
        assert!(h.api_server.expired_leases().is_empty());
    }
    Ok(())
}

// Different MACs share no MAC guard. Pause after SELECT at native persistence
// and prove the selected-address guard alone rejects a competing packet.
#[cfg(target_os = "linux")]
#[test]
fn address_guard_covers_native_persistence_for_different_macs() -> Result<(), eyre::Report> {
    let idx = 0xb3;
    let other = 0xb4;
    let h = Harness::new();
    let address = DHCPv6Factory::mock_addr(idx);
    let offer = send_and_recv_v6(&h.socket, DHCPv6Factory::solicit(idx))?.expect("offer");
    let server_id = DHCPv6Factory::server_id(&offer);
    h.api_server
        .set_address_override(&DHCPv6Factory::mac_string(other), &address.to_string());
    h.kea
        .lease_io
        .arm(address, &DHCPv6Factory::duid_ll(idx), true)?;
    h.socket
        .send(&DHCPv6Factory::request(idx, server_id.clone(), address))?;
    h.kea.lease_io.wait_for_hit(1)?;
    h.socket
        .send(&DHCPv6Factory::request(other, server_id.clone(), address))?;
    assert!(
        wait_for_v6_drop_metric_at_least(
            h.kea.metrics_endpoint(),
            "lease_transaction_busy",
            1.0,
            METRIC_TIMEOUT
        ),
        "address ownership must span native persistence"
    );
    h.kea.lease_io.release()?;
    let mut bytes = [0; 1500];
    let n = h.socket.recv(&mut bytes)?;
    assert_eq!(
        DHCPv6Factory::ia_addr(&DHCPv6Factory::decode_reply(&bytes[..n])?),
        Some(address)
    );
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
    let refused = send_and_recv_v6(&h.socket, DHCPv6Factory::request(other, server_id, address))?;
    assert!(refused.as_ref().and_then(DHCPv6Factory::ia_addr).is_none());
    assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    assert!(h.api_server.expired_leases().is_empty());
    Ok(())
}

// Unknown/declined candidates cannot be retired by the scoped Core-expiry path.
// Refuse redirect before native reclamation changes counters, then let a real
// background sweep retire the candidate and prove allocation can recover.
#[test]
fn unsupported_redirected_candidates_wait_for_background_reclamation() -> Result<(), eyre::Report> {
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    for (case, state) in [
        ("unknown MAC", KEA_LEASE_STATE_DEFAULT),
        ("declined", KEA_LEASE_STATE_DECLINED),
    ] {
        let idx = 0xb5;
        let candidate = DHCPv6Factory::mock_addr(1);
        let address = DHCPv6Factory::mock_addr(idx);
        let h = Harness::new_with_generated_leases(
            Kea6Config {
                address_pool: "::-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                    reclaim_timer_wait_time: 3600,
                    flush_reclaimed_timer_wait_time: 3600,
                    hold_reclaimed_time: 3600,
                    max_reclaim_leases: 10,
                    max_reclaim_time: 100,
                    unwarned_reclaim_cycles: 1,
                }),
                ..Kea6Config::default()
            },
            || {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                format!(
                    "{HEADER}\n{candidate},{},600,{},1,300,0,1,128,0,0,,,{state},,1,0\n",
                    DHCPv6Factory::duid_hex(&DHCPv6Factory::duid_en(27)),
                    now - 60
                )
            },
        );
        let original = h.read_leases()?;
        let initial_count = h.kea.statistics()?["subnet[1].assigned-nas"][0][0]
            .as_i64()
            .unwrap();
        let duid = DHCPv6Factory::duid_en(28);
        let offer = send_and_recv_v6(
            &h.socket,
            DHCPv6Factory::solicit_with_address_hint(idx, candidate, duid.clone()),
        )?
        .expect(case);
        let request = DHCPv6Factory::request_with_duid(
            idx,
            DHCPv6Factory::server_id(&offer),
            candidate,
            duid.clone(),
            true,
        );
        for _ in 0..2 {
            let reply = send_and_recv_v6(&h.socket, request.clone())?;
            assert!(
                reply.as_ref().and_then(DHCPv6Factory::ia_addr).is_none(),
                "{case}"
            );
            assert_eq!(h.read_leases()?, original, "{case}");
            let stats = h.kea.statistics()?;
            assert_assigned_leases(&stats, initial_count, initial_count);
            assert_eq!(stats["reclaimed-leases"][0][0], 0, "{case}");
        }
        h.kea.reclaim_expired_leases(false)?;
        let reply = send_and_recv_v6(&h.socket, request)?.expect(case);
        assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address), "{case}");
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        assert!(
            h.api_server.expired_leases().is_empty(),
            "cannot expire an unscoped Core allocation: {case}"
        );
    }
    Ok(())
}

// A retained dynamic row must pass SELECT again when its former client returns.
// Reservations have a separate native path and must remain usable while the
// reclaimed row still exists in the backend.
#[test]
fn reclaimed_client_revalidates_dynamic_address_but_keeps_reservation() -> Result<(), eyre::Report>
{
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    for (case, reserved, global, renew_first) in [
        ("dynamic", false, false, false),
        ("dynamic renewal", false, false, true),
        ("subnet reservation", true, false, false),
        ("global reservation", true, true, false),
    ] {
        let idx = 1;
        let retired = DHCPv6Factory::mock_addr(idx);
        let selected = if reserved || renew_first {
            retired
        } else {
            DHCPv6Factory::mock_addr(0xb6)
        };
        let h = Harness::new_with_generated_leases(
            Kea6Config {
                reserved_address: reserved.then_some((
                    "00030001020000000001",
                    "2001:db8::1",
                    global,
                )),
                ..Kea6Config::default()
            },
            || {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                format!(
                    "{HEADER}\n{retired},{},600,{},1,300,0,1,128,0,0,,{},2,,1,1\n",
                    DHCPv6Factory::duid_ll_hex(idx),
                    now - 60,
                    DHCPv6Factory::mac_string(idx)
                )
            },
        );
        h.api_server
            .set_address_override(&DHCPv6Factory::mac_string(idx), &selected.to_string());
        // Obtain only Server-ID; the initial exchange independently checks
        // persistence even if the old fast path offers the wrong address.
        let info = send_and_recv_v6(&h.socket, DHCPv6Factory::information_request(idx))?
            .expect("server identity");
        let initial_request = if renew_first {
            DHCPv6Factory::renew(idx, DHCPv6Factory::server_id(&info), retired)
        } else {
            DHCPv6Factory::request(idx, DHCPv6Factory::server_id(&info), retired)
        };
        let reply = send_and_recv_v6(&h.socket, initial_request)?;
        if selected != retired {
            assert!(
                h.active_lease(retired, &DHCPv6Factory::duid_ll_hex(idx))?
                    .is_none(),
                "must not revive a retired non-authoritative address"
            );
        }
        assert_eq!(
            reply.as_ref().and_then(DHCPv6Factory::ia_addr),
            Some(selected),
            "{case}"
        );
        h.wait_for_active_lease(selected, &DHCPv6Factory::duid_ll_hex(idx))?;
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        assert!(h.api_server.expired_leases().is_empty());
        for renewal in [
            DHCPv6Factory::renew(idx, DHCPv6Factory::server_id(&info), selected),
            DHCPv6Factory::rebind(idx, selected),
        ] {
            let reply = send_and_recv_v6(&h.socket, renewal)?.expect(case);
            assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(selected), "{case}");
            let Some(DhcpOption::IANA(ia)) = reply.opts().get(OptionCode::IANA) else {
                panic!("missing renewed IA_NA: {case}");
            };
            let Some(DhcpOption::IAAddr(address)) = ia.opts.get(OptionCode::IAAddr) else {
                panic!("missing renewed address: {case}");
            };
            assert!(
                address.valid_life > 0,
                "renewal revoked the active lease: {case}"
            );
            h.wait_for_active_lease(selected, &DHCPv6Factory::duid_ll_hex(idx))?;
            assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        }
    }
    Ok(())
}

// Loading a v6 hook on stock or incompatible Kea must fail before packets or
// metrics can make the service appear healthy. The normal suite proves that
// the same loader accepts the real patched runtime.
#[cfg(target_os = "linux")]
#[test]
fn incompatible_native_runtime_is_rejected_at_startup() -> Result<(), eyre::Report> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let api = runtime.block_on(mock_api_server::MockAPIServer::start());
    let capabilities = ["nico_kea_lease6_handoff_contract"];
    for capability in capabilities {
        let result = Kea6::start_with_config(
            api.local_http_addr(),
            None,
            Kea6Config {
                reject_runtime_capability: Some(capability),
                ..Kea6Config::default()
            },
        );
        let error = match result {
            Ok(_) => panic!("Kea started without required capability {capability}"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains(&format!("missing runtime capability: {capability}")),
            "startup must identify the incompatible runtime: {error}"
        );
        assert_eq!(api.calls_for(ENDPOINT_DISCOVER_DHCP), 0);
    }
    Ok(())
}

// Final pool/subnet FQDN reprocessing must not change the policy after the
// handoff decides between a chained update and removal-only cleanup.
#[test]
fn native_ddns_rejects_differing_scoped_policy() -> Result<(), eyre::Report> {
    for (pool, subnet, d2_enabled, rejected) in [
        (Some(false), None, true, true),
        (None, Some(false), true, true),
        (Some(true), None, true, false),
        (Some(false), None, false, false),
    ] {
        let result = Kea6::start_with_config(
            "http://127.0.0.1:1",
            None,
            Kea6Config {
                ddns_port: d2_enabled.then_some(53001),
                pool_ddns_updates: pool,
                subnet_ddns_updates: subnet,
                ..Kea6Config::default()
            },
        );
        match result {
            Ok(_) => assert!(!rejected, "unsafe DDNS policy must fail configuration"),
            Err(error) => {
                assert!(rejected, "supported policy must start: {error}");
                assert!(
                    error
                        .to_string()
                        .contains("requires uniform global DDNS policy"),
                    "{error}"
                );
            }
        }
    }
    Ok(())
}

// Pause after the native existing-DUID lookup, before its guard/update. A
// different relay MAC supplies the firmware DUID/IAID without an address hint.
// Its stale snapshot must not overwrite a handoff completed during the pause.
#[cfg(target_os = "linux")]
#[test]
fn existing_duid_request_cannot_revert_completed_handoff() -> Result<(), eyre::Report> {
    let idx = 0xc1;
    let competitor = 0xc2;
    let mut h = Harness::new();
    let address = DHCPv6Factory::mock_addr(idx);
    let offer = send_and_recv_v6(&h.socket, DHCPv6Factory::solicit(idx))?.expect("offer");
    let server_id = DHCPv6Factory::server_id(&offer);
    send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::request(idx, server_id.clone(), address),
    )?
    .expect("firmware allocation");
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;

    h.kea.lease_read.arm_read(competitor)?;
    let competing_request = DHCPv6Factory::with_iaid(
        &DHCPv6Factory::request_without_address_hint(
            competitor,
            server_id.clone(),
            DHCPv6Factory::duid_ll(idx),
        ),
        u32::from(idx),
    );
    h.socket.send(&competing_request)?;
    h.kea.lease_read.wait_for_hit(1)?;

    let os_duid = DHCPv6Factory::duid_uuid(idx);
    let handoff = send_and_recv_v6(
        &h.socket,
        DHCPv6Factory::request_with_duid(idx, server_id, address, os_duid.clone(), true),
    )?
    .expect("handoff while stale reader is paused");
    assert_eq!(DHCPv6Factory::ia_addr(&handoff), Some(address));
    let owner = h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&os_duid))?;
    h.kea.lease_read.release()?;
    assert!(wait_for_v6_drop_metric_at_least(
        h.kea.metrics_endpoint(),
        "stale_lease_identity",
        1.0,
        METRIC_TIMEOUT,
    ));
    let mut response = [0; 1500];
    // Kea may return NoAddrsAvail after the hook refuses the existing lease.
    if let Ok(count) = h.socket.recv(&mut response) {
        let reply = DHCPv6Factory::decode_reply(&response[..count])?;
        assert!(DHCPv6Factory::ia_addr(&reply).is_none());
    }
    assert_eq!(
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&os_duid))?,
        owner
    );
    assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    assert!(h.api_server.expired_leases().is_empty());
    h.kea.restart()?;
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&os_duid))?;
    Ok(())
}

// Fail only reclaimed-state appends. If native renewal wrongly continues, its
// subsequent active-row append succeeds and assigned counters become two.
#[cfg(target_os = "linux")]
#[test]
fn failed_retirement_stops_expired_renewal_before_active_write() -> Result<(), eyre::Report> {
    const HEADER: &str = "address,duid,valid_lifetime,expire,subnet_id,pref_lifetime,lease_type,iaid,prefix_len,fqdn_fwd,fqdn_rev,hostname,hwaddr,state,user_context,hwtype,hwaddr_source";
    for rebind in [false, true] {
        let idx = 0xc3;
        let address = DHCPv6Factory::mock_addr(idx);
        let mut h = Harness::new_with_generated_leases(
            Kea6Config {
                continue_after_store_failure: true,
                expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                    reclaim_timer_wait_time: 3600,
                    flush_reclaimed_timer_wait_time: 3600,
                    hold_reclaimed_time: 3600,
                    max_reclaim_leases: 10,
                    max_reclaim_time: 100,
                    unwarned_reclaim_cycles: 1,
                }),
                ..Kea6Config::default()
            },
            || {
                let expired = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    - 60;
                format!(
                    "{HEADER}\n{address},{},600,{expired},1,300,0,{idx},128,0,0,,{},0,,1,8\n",
                    DHCPv6Factory::duid_ll_hex(idx),
                    DHCPv6Factory::mac_string(idx)
                )
            },
        );
        let original = h.read_leases()?;
        let info = send_and_recv_v6(&h.socket, DHCPv6Factory::information_request(idx))?
            .expect("server ID");
        let request = if rebind {
            DHCPv6Factory::rebind(idx, address)
        } else {
            DHCPv6Factory::renew(idx, DHCPv6Factory::server_id(&info), address)
        };
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        h.kea
            .lease_io
            .arm_retirement(address, &DHCPv6Factory::duid_ll(idx))?;
        let refused = send_and_recv_v6(&h.socket, request.clone())?;
        h.kea.lease_io.wait_for_hit(1)?;
        if let Some(reply) = refused
            && let Some(DhcpOption::IANA(ia)) = reply.opts().get(OptionCode::IANA)
        {
            for option in ia.opts.iter() {
                if let DhcpOption::IAAddr(address) = option {
                    assert_eq!(
                        address.valid_life, 0,
                        "failed renewal must not grant a lifetime"
                    );
                }
            }
        }
        assert_eq!(h.read_leases()?, original);
        let stats = h.kea.statistics()?;
        assert_assigned_leases(&stats, 1, 1);
        assert_eq!(stats["reclaimed-leases"][0][0], 0);
        assert!(h.api_server.expired_leases().is_empty());
        // Active-row writes were allowed throughout; restore retirement now.
        h.kea.lease_io.release()?;
        h.kea.restart()?;
        assert_eq!(
            h.read_leases()?,
            original,
            "refused retirement must not replay on close"
        );
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        assert!(h.api_server.expired_leases().is_empty());
        let renewed = send_and_recv_v6(&h.socket, request)?.expect("renewal retry");
        assert_eq!(DHCPv6Factory::ia_addr(&renewed), Some(address));
        let Some(DhcpOption::IANA(ia)) = renewed.opts().get(OptionCode::IANA) else {
            panic!("missing renewed IA_NA");
        };
        let Some(DhcpOption::IAAddr(renewed_address)) = ia.opts.get(OptionCode::IAAddr) else {
            panic!("missing renewed IAADDR");
        };
        assert!(renewed_address.valid_life > 0);
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
        h.kea.restart()?;
        let persisted = h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
        let expiry =
            |lease: &Lease6Entry| lease.row.split(',').nth(3).unwrap().parse::<u64>().unwrap();
        assert!(
            expiry(&persisted) > expiry(&original[0]),
            "retry must advance the persisted expiration"
        );
        assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    }
    Ok(())
}

// Native D2 must remove the old DUID's ownership before adding the OS identity,
// even when the hostname is unchanged. Failed persistence sends neither request.
#[cfg(target_os = "linux")]
#[test]
fn handoff_replaces_native_ddns_ownership_after_persistence() -> Result<(), eyre::Report> {
    fn receive_ncr(socket: &UdpSocket) -> Result<serde_json::Value, eyre::Report> {
        let mut bytes = [0; 4096];
        let count = socket.recv(&mut bytes)?;
        assert!(count >= 2);
        assert_eq!(
            usize::from(u16::from_be_bytes([bytes[0], bytes[1]])),
            count - 2
        );
        Ok(serde_json::from_slice(&bytes[2..count])?)
    }
    for (hostname, registered_name, fail_first, replace_name, expired) in [
        (
            Some("firmware.example.test."),
            Some("firmware.example.test."),
            false,
            false,
            false,
        ),
        (
            Some("os.example.test."),
            Some("os.example.test."),
            false,
            false,
            false,
        ),
        (
            Some("os.example.test."),
            Some("os.example.test."),
            true,
            false,
            false,
        ),
        (None, None, false, false, false),
        (Some("___"), None, false, false, false),
        (
            Some(""),
            Some("myhost-2001-db8--c4.example.test."),
            false,
            false,
            false,
        ),
        (
            Some("os.example.test."),
            Some("myhost-2001-db8--c4.example.test."),
            false,
            true,
            false,
        ),
        (
            Some("os.example.test."),
            Some("os.example.test."),
            true,
            false,
            true,
        ),
        (None, None, true, false, true),
    ] {
        let d2 = UdpSocket::bind("127.0.0.1:0")?;
        d2.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut h = Harness::new_with_config(Kea6Config {
            ddns_port: Some(d2.local_addr()?.port()),
            ddns_replace_name: replace_name,
            expired_leases_processing: Some(Kea6ExpiredLeasesProcessing {
                reclaim_timer_wait_time: 3600,
                flush_reclaimed_timer_wait_time: 3600,
                hold_reclaimed_time: 3600,
                max_reclaim_leases: 10,
                max_reclaim_time: 100,
                unwarned_reclaim_cycles: 1,
            }),
            ..Kea6Config::default()
        });
        let idx = 0xc4;
        let address = DHCPv6Factory::mock_addr(idx);
        let info = send_and_recv_v6(&h.socket, DHCPv6Factory::information_request(idx))?
            .expect("server ID");
        let server_id = DHCPv6Factory::server_id(&info);
        let firmware = DHCPv6Factory::with_fqdn(
            &DHCPv6Factory::request(idx, server_id.clone(), address),
            "firmware.example.test.",
        );
        send_and_recv_v6(&h.socket, firmware)?.expect("firmware allocation");
        let old = receive_ncr(&d2)?;
        assert_eq!(old["change-type"], 0);
        if expired {
            let contents = fs::read_to_string(&h.lease_file_path)?;
            let deadline = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() - 60;
            let mut rows = String::new();
            for row in contents.lines() {
                let mut columns = row.split(',').map(str::to_owned).collect::<Vec<_>>();
                if columns[0] == address.to_string() {
                    columns[3] = deadline.to_string();
                }
                rows.push_str(&columns.join(","));
                rows.push('\n');
            }
            fs::write(&h.lease_file_path, rows)?;
            h.kea.restart()?;
        }
        let before = h.read_leases()?;
        let os_duid = DHCPv6Factory::duid_uuid(idx);
        let os_request =
            DHCPv6Factory::request_with_duid(idx, server_id, address, os_duid.clone(), true);
        let os_request = match hostname {
            Some(hostname) => DHCPv6Factory::with_fqdn(&os_request, hostname),
            None => os_request,
        };
        if fail_first {
            h.kea.lease_io.arm(address, &os_duid, false)?;
            let reply = send_and_recv_v6(&h.socket, os_request.clone())?;
            assert!(reply.as_ref().and_then(DHCPv6Factory::ia_addr).is_none());
            h.kea.lease_io.wait_for_hit(1)?;
            let mut bytes = [0; 4096];
            assert!(
                matches!(d2.recv(&mut bytes), Err(error) if matches!(error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut))
            );
            assert_eq!(
                h.read_leases()?,
                before,
                "failed replacement must preserve DNS metadata and ownership"
            );
            assert!(h.api_server.expired_leases().is_empty());
            h.kea.wait_for_failure()?;
            h.kea.restart()?;
            h.kea.lease_io.release()?;
            assert_eq!(
                h.read_leases()?,
                before,
                "restart must preserve the refused handoff"
            );
        }
        if expired && hostname.is_none() {
            // If the OS never retries, the retained row must still be swept,
            // notifying Core and removing its old DNS ownership exactly once.
            h.kea.reclaim_expired_leases(false)?;
            h.wait_for_scoped_expiry(address, &DHCPv6Factory::mac_string(idx));
            let removal = receive_ncr(&d2)?;
            assert_eq!(removal["change-type"], 1);
            assert_eq!(removal["dhcid"], old["dhcid"]);
            assert_eq!(removal["fqdn"], old["fqdn"]);
            assert!(removal["next-ncr"].is_null());
            assert_assigned_leases(&h.kea.statistics()?, 0, 0);
            h.kea.reclaim_expired_leases(false)?;
            assert_eq!(h.api_server.expired_leases().len(), 1);
            continue;
        }
        send_and_recv_v6(&h.socket, os_request)?.expect("OS handoff");
        h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&os_duid))?;
        assert!(h.api_server.expired_leases().is_empty());
        let removal = receive_ncr(&d2)?;
        assert_eq!(removal["change-type"], 1);
        assert_eq!(removal["dhcid"], old["dhcid"]);
        assert_eq!(removal["fqdn"], old["fqdn"]);
        assert_eq!(removal["ip-address"], address.to_string());
        if let Some(hostname) = registered_name {
            // Kea 3 chains the ADD in the REMOVE datagram so UDP cannot
            // reorder the ownership changes or deliver only the ADD.
            let addition = &removal["next-ncr"];
            assert_eq!(addition["change-type"], 0);
            assert_eq!(addition["fqdn"], hostname);
            assert_ne!(addition["dhcid"], old["dhcid"]);
            assert_eq!(addition["ip-address"], address.to_string());
        } else {
            assert!(removal["next-ncr"].is_null());
        }
        let mut bytes = [0; 4096];
        assert!(
            matches!(d2.recv(&mut bytes), Err(error) if matches!(error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)),
            "replacement cleanup must not emit a separate or duplicate request"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn select_exception_preserves_owner_and_releases_guard() -> Result<(), eyre::Report> {
    let idx = 0xc5;
    let h = Harness::new();
    let (server_id, address) = h.establish_lease(idx)?;
    let previous = h.wait_for_active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?;
    let duid = DHCPv6Factory::duid_uuid(idx);
    let request = DHCPv6Factory::request_with_duid(idx, server_id, address, duid.clone(), true);
    h.kea.lease_read.arm_select_exception()?;
    let reply = send_and_recv_v6(&h.socket, request.clone())?;
    h.kea.lease_read.wait_for_hit(1)?;
    assert!(reply.as_ref().and_then(DHCPv6Factory::ia_addr).is_none());
    assert!(h.kea.wait_for_log(
        "lease6_select: refusing allocation after exception",
        MEMFILE_TIMEOUT
    ));
    assert_eq!(
        h.active_lease(address, &DHCPv6Factory::duid_ll_hex(idx))?,
        Some(previous)
    );
    assert_assigned_leases(&h.kea.statistics()?, 1, 1);
    h.kea.lease_read.release()?;
    let reply = send_and_recv_v6(&h.socket, request)?.expect("retry after SELECT exception");
    assert_eq!(DHCPv6Factory::ia_addr(&reply), Some(address));
    h.wait_for_active_lease(address, &DHCPv6Factory::duid_hex(&duid))?;
    assert!(h.api_server.expired_leases().is_empty());
    Ok(())
}
