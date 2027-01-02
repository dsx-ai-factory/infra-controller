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

use super::*;

#[path = "fmds_routing.rs"]
mod fmds_routing;

/// Astra failures must retract readiness without replacing an earlier
/// HBN/DHCP diagnostic in the shared network status.
#[test]
fn astra_status_reporting_maps_results_and_preserves_network_errors() {
    use carbide_test_support::value_scenarios;

    #[derive(Debug)]
    struct Row {
        configured: bool,
        result: Result<rpc::AstraConfigStatus, astra_weave::AstraReconcileError>,
        previous_error: Option<&'static str>,
    }

    let config = rpc::AstraConfig::default();
    let ready_status = rpc::AstraConfigStatus {
        astra_attachments_status: vec![rpc::AstraAttachmentStatus {
            mac_address: "02:00:00:00:00:01".to_string(),
            vni: 42,
            revision: "V2-T100".to_string(),
            status: Some(rpc::AstraStatus {
                phase: rpc::AstraPhase::PhaseReady.into(),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut error_status = ready_status.clone();
    error_status.astra_attachments_status[0].status = Some(rpc::AstraStatus {
        phase: rpc::AstraPhase::PhaseError.into(),
        reason: "injected attachment diagnostic".to_string(),
        message: "preserve this diagnostic in the report to Core".to_string(),
    });

    value_scenarios!(run = |row: Row| {
        // HBN/DHCP can record an error before Astra reconciliation runs.
        let mut status_out = rpc::DpuNetworkStatus {
            network_config_error: row.previous_error.map(str::to_string),
            ..Default::default()
        };

        let convergence = set_astra_config_status(
            row.configured.then_some(&config),
            row.result,
            &mut status_out,
        );
        (status_out.astra_config_status, status_out.network_config_error,
            convergence.map(|result| result.map_err(|error| error.to_string())))
    };
        "absent configuration leaves Astra status absent" {
            Row {
                configured: false,
                result: Ok(rpc::AstraConfigStatus::default()),
                previous_error: None,
            } => (None, None, None),
        }
        "successful reconciliation preserves its observations" {
            Row {
                configured: true,
                result: Ok(ready_status.clone()),
                previous_error: None,
            } => (Some(ready_status.clone()), None, Some(Ok(()))),
        }
        "successful reconciliation keeps an earlier network error" {
            Row {
                configured: true,
                result: Ok(ready_status.clone()),
                previous_error: Some("HBN update failed"),
            } => (Some(ready_status), Some("HBN update failed".to_string()), Some(Ok(()))),
        }
        "attachment errors preserve their status and an earlier network error" {
            Row {
                configured: true,
                result: Err(astra_weave::AstraReconcileError::NotConverged {
                    status: error_status.clone(),
                    cause: eyre::eyre!("attachment is not ready"),
                }),
                previous_error: Some("HBN update failed"),
            } => (
                Some(error_status.clone()),
                Some("HBN update failed".to_string()),
                Some(Err("attachment is not ready".to_string())),
            ),
        }
        // Core retracts old readiness for an explicit empty report; an omitted
        // report would leave those observations unchanged after failure.
        "failed reconciliation reports no ready attachments" {
            Row {
                configured: true,
                result: Err(eyre::eyre!("astra list failed").into()),
                previous_error: None,
            } => (
                Some(rpc::AstraConfigStatus {
                    is_attachment_status_present: Some(true),
                    is_maintenance_status_present: Some(false),
                    ..Default::default()
                }),
                Some("astra list failed".to_string()),
                Some(Err("astra list failed".to_string())),
            ),
        }
        "an earlier network error keeps its diagnostic" {
            Row {
                configured: true,
                result: Err(eyre::eyre!("astra list failed").into()),
                previous_error: Some("HBN update failed"),
            } => (
                Some(rpc::AstraConfigStatus {
                    is_attachment_status_present: Some(true),
                    is_maintenance_status_present: Some(false),
                    ..Default::default()
                }),
                Some("HBN update failed".to_string()),
                Some(Err("astra list failed".to_string())),
            ),
        }
    );
}

/// IPv6 tenant prefixes must produce replies from FMDS's configured endpoint,
/// not its link-local address, without changing IPv4 or enabling IPv6 by default.
#[test]
fn fmds_reply_routes_preserve_ipv4_and_use_the_ipv6_metadata_source() {
    use carbide_dpu_agent_utils::FMDS_IPV6_GATEWAY;

    let mut config = comparison_network_config();
    config.tenant_interfaces = vec![comparison_interface("metadata-host", 274, 1001)];
    // A routing-only loopback has no tenant subnet and must not create a reply route.
    config.tenant_interfaces[0]
        .addresses
        .push(rpc::InterfaceAddressConfig {
            address_family: rpc::AddressFamily::V6.into(),
            tenant_vrf_loopback_ip: Some("2001:db8:ffff::1".to_string()),
            ..Default::default()
        });
    let prefixes = fmds_tenant_routes(&config).expect("tenant prefixes");
    assert_eq!(
        prefixes,
        vec![
            "10.0.0.0/24".parse::<IpNetwork>().expect("IPv4 prefix"),
            "2001:db8::/127".parse::<IpNetwork>().expect("IPv6 prefix"),
        ]
    );

    // The link-local address comes first, as it can on a real interface. IPv4
    // deliberately differs from the default to protect its existing override.
    let mut interfaces: Vec<IpInterface> = serde_json::from_value(serde_json::json!([{
        "ifindex": 7, "ifname": "fmds0", "flags": ["UP"], "mtu": 1500,
        "qdisc": "noqueue", "operstate": "UP", "group": "default",
        "address": "02:00:00:00:00:07", "broadcast": "ff:ff:ff:ff:ff:ff",
        "addr_info": [
            {"family": "inet6", "local": "fe80::7", "prefixlen": 64,
             "scope": "link", "valid_life_time": 4294967295_u32,
             "preferred_life_time": 4294967295_u32},
            {"family": "inet", "local": "169.254.169.250", "prefixlen": 29,
             "scope": "global", "valid_life_time": 4294967295_u32,
             "preferred_life_time": 4294967295_u32},
            {"family": "inet6", "local": "fd00:76b9::254", "prefixlen": 127,
             "scope": "global", "valid_life_time": 4294967295_u32,
             "preferred_life_time": 4294967295_u32}
        ]
    }]))
    .expect("observed interface");
    let gateway = Ipv6Network::new(FMDS_IPV6_GATEWAY, 127).expect("metadata peer");
    let routes = fmds_reply_routes("fmds0", &interfaces, &prefixes, Some(gateway))
        .expect("dual-stack reply routes");
    assert_eq!(routes.len(), 2);
    assert_eq!(
        routes[0].prefsrc,
        Some("169.254.169.250".parse().expect("IPv4 source"))
    );
    assert_eq!(
        routes[0].gateway,
        Some("169.254.169.253".parse().expect("IPv4 peer"))
    );
    assert_eq!(routes[1].dst, prefixes[1]);
    assert_eq!(routes[1].prefsrc, Some(IpAddr::V6(FMDS_IPV6_ADDRESS)));
    assert_eq!(routes[1].gateway, Some(IpAddr::V6(FMDS_IPV6_GATEWAY)));
    assert!(
        routes
            .iter()
            .all(|route| route.dev.as_deref() == Some("fmds0"))
    );

    // An IPv6 tenant does not itself enable metadata transport on older deployments.
    assert_eq!(
        fmds_reply_routes("fmds0", &interfaces, &prefixes, None).expect("IPv4-only opt-out"),
        vec![routes[0].clone()],
    );

    // Omitting IPv4 on the metadata link must retain the old skip behavior,
    // independently of whether the tenant configuration still lists IPv4.
    interfaces[0]
        .addr_info
        .retain(|address| address.local.is_ipv6());
    assert_eq!(
        fmds_reply_routes("fmds0", &interfaces, &prefixes, Some(gateway))
            .expect("IPv6-only metadata link"),
        vec![routes[1].clone()],
    );

    // An explicitly enabled endpoint must be installed before acknowledging the
    // routes; falling back to the remaining link-local address would hide failure.
    interfaces[0]
        .addr_info
        .retain(|address| address.local != IpAddr::V6(FMDS_IPV6_ADDRESS));
    let error = fmds_reply_routes("fmds0", &interfaces, &prefixes, Some(gateway))
        .expect_err("missing enabled metadata source");
    assert!(
        error
            .to_string()
            .contains("fmds0 has no metadata source address for 2001:db8::/127")
    );
}

fn one_lldp_neighbor() -> carbide_host_support::lldp_collector::LldpNeighbor {
    carbide_host_support::lldp_collector::LldpNeighbor {
        local_mac: "02:00:00:00:00:01".to_string(),
        switch: ::rpc::machine_discovery::LldpSwitchData {
            local_port: "fabric0".to_string(),
            remote_port_type: "ifname".to_string(),
            remote_port_value: "swp1".to_string(),
            ..Default::default()
        },
    }
}

#[derive(Default)]
struct NetworkStatusRpcState {
    statuses: Vec<rpc::DpuNetworkStatus>,
}

async fn handle_original_network_status(
    axum::extract::State(state): axum::extract::State<
        std::sync::Arc<tokio::sync::Mutex<NetworkStatusRpcState>>,
    >,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let payload = body.get(5..).expect("gRPC request has a frame header");
    let status = <rpc::DpuNetworkStatus as prost::Message>::decode(payload).unwrap();
    state.lock().await.statuses.push(status);
    crate::tests::common::respond(()).into_response()
}

fn network_status_mock(
    state: std::sync::Arc<tokio::sync::Mutex<NetworkStatusRpcState>>,
) -> axum::Router {
    use axum::routing::{get, post};

    axum::Router::new()
        .route("/up", get(|| async {}))
        .route(
            ::rpc::service_path!("RecordDpuNetworkStatus"),
            post(handle_original_network_status),
        )
        .with_state(state)
}

async fn record_network_status_before_deadline(
    address: std::net::SocketAddr,
    status: rpc::DpuNetworkStatus,
) -> Result<(), eyre::Report> {
    let client_config = carbide_tls_client::CarbideClientConfig {
        root_ca_path: concat!(env!("CARGO_MANIFEST_DIR"), "/test-certs/tls.crt").into(),
        ..Default::default()
    };
    tokio::time::timeout(
        Duration::from_secs(5),
        record_network_status(
            status,
            &format!("https://{address}"),
            &client_config,
            &carbide_instrument::Instrumentation::noop(),
        ),
    )
    .await
    .map_err(|_| eyre::eyre!("network status report exceeded its test deadline"))?
}

#[tokio::test]
async fn legacy_core_success_keeps_lldp_snapshot_pending() -> eyre::Result<()> {
    use carbide_host_support::lldp_snapshot_cache::result_of;

    let state = std::sync::Arc::new(tokio::sync::Mutex::new(NetworkStatusRpcState::default()));
    let (address, server) =
        crate::tests::common::run_grpc_server(network_status_mock(state.clone())).await?;
    let classified = classify_against_accepted_snapshot(Ok(vec![one_lldp_neighbor()]), None);
    let sent_report = classified.report.clone();

    record_network_status_before_deadline(
        address,
        rpc::DpuNetworkStatus {
            lldp: Some(sent_report.clone()),
            lldp_snapshot_fingerprint: classified.snapshot_fingerprint,
            ..Default::default()
        },
    )
    .await?;
    server.abort();

    let state = state.lock().await;
    assert_eq!(state.statuses.len(), 1);
    assert_eq!(state.statuses[0].lldp.as_ref(), Some(&sent_report));
    let retry = classify_against_accepted_snapshot(Ok(vec![one_lldp_neighbor()]), None);
    assert_eq!(result_of(&retry.report), rpc::LldpReportResult::Updated);
    Ok(())
}

#[test]
fn ipv6_only_network_requires_dhcp_acceptance() {
    for (scenario, loopback, dhcp_changed, expected_error) in [
        (
            "missing primary loopback",
            "",
            None,
            Some("missing loopback IP"),
        ),
        ("IPv6-only accepted", "2001:db8::1", Some(true), None),
        (
            "IPv6-only already applied",
            "2001:db8::1",
            Some(false),
            None,
        ),
        (
            "IPv6 primary rejection",
            "2001:db8::1",
            None,
            Some("IPv6-only network update is waiting for DHCP"),
        ),
        ("legacy independent update", "192.0.2.10", None, None),
        (
            "malformed primary",
            "not-an-address",
            Some(true),
            Some("invalid primary loopback IP: not-an-address"),
        ),
    ] {
        let mut config = comparison_network_config();
        config.managed_host_config.as_mut().unwrap().loopback_ip = loopback.to_string();
        let dhcp_result = dhcp_changed.ok_or_else(|| eyre::eyre!("injected DHCP rejection"));
        let result = require_dhcp_before_ipv6_only_network_update(&config, &dhcp_result);
        match expected_error {
            Some(expected) => assert!(
                format!("{:#}", result.expect_err(scenario)).contains(expected),
                "{scenario}"
            ),
            None => assert!(result.is_ok(), "{scenario}: {result:?}"),
        }
    }
}

/// Without fixed service listeners, a failed secondary-admin DHCP stop must not prevent NVUE
/// isolation, while IPv6-primary roles that submit a replacement must wait for acceptance.
#[test]
fn dhcp_stop_failure_does_not_block_secondary_admin_isolation() {
    use carbide_test_support::Outcome::{Fails, Yields};
    use carbide_test_support::scenarios;

    scenarios!(run = |(is_primary_dpu, use_admin_network, inventory)| {
        // Compare host-DHCP role exemptions with omitted or explicitly empty service inventory.
        let mut config = comparison_network_config();
        // Use an IPv6 primary loopback so a failed replacement reaches the DHCP acceptance check.
        config.managed_host_config.as_mut().unwrap().loopback_ip = "2001:db8::1".to_string();
        config.is_primary_dpu = is_primary_dpu;
        config.use_admin_network = use_admin_network;
        config.service_vpc_slot_inventory = inventory;
        let dhcp_result = Err(eyre::eyre!("injected DHCP operation failure"));

        require_dhcp_before_ipv6_only_network_update(&config, &dhcp_result).map_err(drop)
    };
        // With no service inventory, only this role stops DHCP instead of applying a replacement.
        "secondary admin" { (false, true, None) => Yields(()) }
        // Explicit zero slots must preserve the same stop exemption as omitted inventory.
        "secondary admin with empty inventory" {
            (
                false,
                true,
                Some(rpc::ServiceVpcSlotInventory { slots: vec![] }),
            ) => Yields(())
        }
        // Neither being secondary nor using the admin network alone bypasses it.
        "secondary tenant" { (false, false, None) => Fails }
        // A primary admin DPU still submits host DHCP, so admin-network selection cannot bypass
        // acceptance.
        "primary admin" { (true, true, None) => Fails }
    );
}

/// An IPv6-primary secondary admin DPU with a fixed service listener must wait for DHCP acceptance
/// because the failed operation is a service replacement rather than the legacy host-only stop.
#[test]
fn secondary_admin_service_listener_requires_dhcp_acceptance() {
    // Use an IPv6 primary loopback so DHCP acceptance controls the IPv6-only NVUE gate.
    let mut config = comparison_network_config();
    config.managed_host_config.as_mut().unwrap().loopback_ip = "2001:db8::1".to_string();
    // Select secondary-admin mode, which would stop DHCP in the legacy host-only topology.
    config.is_primary_dpu = false;
    config.use_admin_network = true;
    // Add one fixed listener so this role submits a service replacement instead of stopping.
    config.service_vpc_slot_inventory = Some(rpc::ServiceVpcSlotInventory {
        slots: vec![rpc::ServiceVpcSlot {
            slot_index: 0,
            hbn_interface_name: "iface_svc_0".to_string(),
        }],
    });

    // A failed service replacement must gate the IPv6-only network update.
    let dhcp_result = Err(eyre::eyre!("injected DHCP operation failure"));
    let error = require_dhcp_before_ipv6_only_network_update(&config, &dhcp_result)
        .expect_err("service-bearing secondary admin update must wait for DHCP");

    // The gate must report the same retryable wait used by other DHCP-bearing roles.
    assert!(
        error
            .to_string()
            .contains("IPv6-only network update is waiting for DHCP")
    );
}

/// Builds a routing profile with multiple entries in each set-like
/// collection used by the fingerprint tests.
fn comparison_routing_profile() -> rpc::RoutingProfile {
    rpc::RoutingProfile {
        route_targets_on_exports_by_prefix: vec![],
        route_target_imports: vec![
            ::rpc::common::RouteTarget {
                asn: 65_001,
                vni: Some(101),
                vni_self: false,
            },
            ::rpc::common::RouteTarget {
                asn: 65_002,
                vni: Some(102),
                vni_self: false,
            },
        ],
        route_targets_on_exports: vec![
            ::rpc::common::RouteTarget {
                asn: 65_003,
                vni: Some(103),
                vni_self: false,
            },
            ::rpc::common::RouteTarget {
                asn: 65_004,
                vni: Some(104),
                vni_self: false,
            },
        ],
        leak_default_route_from_underlay: false,
        leak_tenant_host_routes_to_underlay: false,
        tenant_leak_communities_accepted: false,
        accepted_leaks_from_underlay: vec![
            rpc::PrefixFilterPolicyEntry {
                prefix: "10.0.0.0/8".to_string(),
            },
            rpc::PrefixFilterPolicyEntry {
                prefix: "172.16.0.0/12".to_string(),
            },
        ],
        allowed_anycast_prefixes: vec![
            rpc::PrefixFilterPolicyEntry {
                prefix: "192.0.2.0/24".to_string(),
            },
            rpc::PrefixFilterPolicyEntry {
                prefix: "198.51.100.0/24".to_string(),
            },
        ],
    }
}

/// Builds a resolved rule with nested prefix sets and caller-selected ID,
/// priority, and action.
fn comparison_security_group_rule(
    id: &str,
    priority: u32,
    action: rpc::NetworkSecurityGroupRuleAction,
) -> rpc::ResolvedNetworkSecurityGroupRule {
    rpc::ResolvedNetworkSecurityGroupRule {
        rule: Some(rpc::NetworkSecurityGroupRuleAttributes {
            id: Some(id.to_string()),
            direction: rpc::NetworkSecurityGroupRuleDirection::NsgRuleDirectionIngress.into(),
            protocol: rpc::NetworkSecurityGroupRuleProtocol::NsgRuleProtoAny.into(),
            action: action.into(),
            priority,
            source_net: Some(
                rpc::network_security_group_rule_attributes::SourceNet::SrcPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
            destination_net: Some(
                rpc::network_security_group_rule_attributes::DestinationNet::DstPrefix(
                    "0.0.0.0/0".to_string(),
                ),
            ),
            ..Default::default()
        }),
        src_prefixes: vec!["10.0.0.0/8".to_string(), "172.16.0.0/12".to_string()],
        dst_prefixes: vec!["192.0.2.0/24".to_string(), "198.51.100.0/24".to_string()],
    }
}

/// Builds an interface that exercises every nested collection normalized
/// by the fingerprint.
///
/// The deprecated scalar fields remain populated because Core dual-writes them for older agents.
#[allow(deprecated)]
fn comparison_interface(id: &str, vlan_id: u32, vni: u32) -> rpc::FlatInterfaceConfig {
    rpc::FlatInterfaceConfig {
        function_type: rpc::InterfaceFunctionType::Physical.into(),
        vlan_id,
        vni,
        gateway: Some("10.0.0.1/24".to_string()),
        ip: Some("10.0.0.2".to_string()),
        interface_prefix: Some("10.0.0.0/31".to_string()),
        virtual_function_id: None,
        vpc_prefixes: vec!["10.0.0.0/8".to_string(), "172.16.0.0/12".to_string()],
        prefix: Some("10.0.0.0/24".to_string()),
        fqdn: format!("{id}.example.test"),
        booturl: Some("http://boot.example.test/ipxe".to_string()),
        tenant_dhcp_options: None,
        vpc_vni: vni + 1_000,
        svi_ip: Some("10.0.0.1".to_string()),
        tenant_vrf_loopback_ip: Some("10.0.0.3".to_string()),
        is_l2_segment: false,
        vpc_peer_prefixes: vec!["192.0.2.0/24".to_string(), "198.51.100.0/24".to_string()],
        vpc_peer_vnis: vec![2_001, 2_002],
        mtu: Some(9_000),
        ipv6_interface_config: Some(rpc::FlatInterfaceIpv6Config {
            ip: "2001:db8::1".to_string(),
            interface_prefix: "2001:db8::1/128".to_string(),
            svi_ip: Some("2001:db8::".to_string()),
        }),
        vpc_routing_profile: Some(comparison_routing_profile()),
        interface_routing_profile: Some(rpc::FlatInterfaceRoutingProfile {
            allowed_anycast_prefixes: vec![
                rpc::PrefixFilterPolicyEntry {
                    prefix: "203.0.113.0/25".to_string(),
                },
                rpc::PrefixFilterPolicyEntry {
                    prefix: "203.0.113.128/25".to_string(),
                },
            ],
        }),
        addresses: vec![rpc::InterfaceAddressConfig {
            address_family: rpc::AddressFamily::V6.into(),
            ip: "2001:db8::1".to_string(),
            interface_prefix: "2001:db8::1/128".to_string(),
            prefix: "2001:db8::/127".to_string(),
            gateway: None,
            svi_ip: Some("2001:db8::".to_string()),
            tenant_vrf_loopback_ip: None,
        }],
        network_security_group: Some(rpc::FlatInterfaceNetworkSecurityGroupConfig {
            id: format!("nsg-{id}"),
            version: "nsg-v1".to_string(),
            source: rpc::NetworkSecurityGroupSource::NsgSourceVpc.into(),
            rules: vec![
                comparison_security_group_rule(
                    "first-rule",
                    100,
                    rpc::NetworkSecurityGroupRuleAction::NsgRuleActionPermit,
                ),
                comparison_security_group_rule(
                    "second-rule",
                    200,
                    rpc::NetworkSecurityGroupRuleAction::NsgRuleActionDeny,
                ),
            ],
            stateful_egress: false,
        }),
        internal_uuid: Some(::rpc::common::Uuid {
            value: id.to_string(),
        }),
        vpc_nat_anchor: None,
        vpc_gw_addresses: vec![],
    }
}

/// Builds one populated response shared by the rendered, non-HBN, and
/// ordering comparison cases.
fn comparison_network_config() -> ManagedHostNetworkConfigResponse {
    ManagedHostNetworkConfigResponse {
        service_interfaces: vec![],
        service_vpc_slot_inventory: None,
        asn: 65_000,
        dhcp_servers: vec!["10.10.0.1".to_string(), "10.10.0.2".to_string()],
        vni_device: "vxlan48".to_string(),
        managed_host_config: Some(rpc::ManagedHostNetworkConfig {
            loopback_ip: "10.20.0.1".to_string(),
            quarantine_state: None,
            loopback_ip_v6: Some("2001:db8:ffff::1".to_string()),
        }),
        managed_host_config_version: "managed-v1".to_string(),
        use_admin_network: false,
        admin_interface: Some(comparison_interface("admin", 10, 100)),
        tenant_interfaces: vec![
            comparison_interface("first-interface", 20, 200),
            comparison_interface("second-interface", 30, 300),
        ],
        instance_network_config_version: "instance-v1".to_string(),
        network_virtualization_type: Some(rpc::VpcVirtualizationType::Fnn.into()),
        vpc_vni: Some(1_000),
        route_servers: vec!["10.30.0.1".to_string(), "10.30.0.2".to_string()],
        remote_id: "dpu-remote-id".to_string(),
        deprecated_deny_prefixes: vec!["10.0.0.0/8".to_string(), "172.16.0.0/12".to_string()],
        deny_prefixes: vec!["100.64.0.0/10".to_string(), "169.254.0.0/16".to_string()],
        site_fabric_prefixes: vec!["10.0.0.0/8".to_string(), "172.16.0.0/12".to_string()],
        site_fabric_null_routes: Some(::rpc::common::StringList {
            items: vec!["10.0.0.0/8".to_string(), "10.2.0.0/24".to_string()],
        }),
        vpc_peer_vnis_authoritative: true,
        vpc_isolation_behavior: rpc::VpcIsolationBehaviorType::VpcIsolationMutual.into(),
        stateful_acls_enabled: true,
        ntp_servers: vec!["10.40.0.1".to_string(), "10.40.0.2".to_string()],
        enable_dhcp: true,
        host_interface_id: Some("60cef902-9779-4666-8362-c9bb4b37185f".to_string()),
        is_primary_dpu: true,
        internet_l3_vni: Some(4_000),
        datacenter_asn: 65_100,
        common_internal_route_target: Some(::rpc::common::RouteTarget {
            asn: 65_200,
            vni: Some(5_000),
            vni_self: false,
        }),
        additional_route_target_imports: vec![
            ::rpc::common::RouteTarget {
                asn: 65_201,
                vni: Some(5_001),
                vni_self: false,
            },
            ::rpc::common::RouteTarget {
                asn: 65_202,
                vni: Some(5_002),
                vni_self: false,
            },
        ],
        network_security_policy_overrides: vec![
            comparison_security_group_rule(
                "first-override",
                10,
                rpc::NetworkSecurityGroupRuleAction::NsgRuleActionPermit,
            ),
            comparison_security_group_rule(
                "second-override",
                20,
                rpc::NetworkSecurityGroupRuleAction::NsgRuleActionDeny,
            ),
        ],
        routing_profile: Some(comparison_routing_profile()),
        anycast_site_prefixes: vec!["192.0.2.0/24".to_string(), "198.51.100.0/24".to_string()],
        tenant_host_asn: Some(65_300),
        site_global_vpc_vni: Some(6_000),
        bgp_leaf_session_password: Some("leaf-password".to_string()),
        ..Default::default()
    }
}

/// Adds two service endpoints sharing one fixed slot so fingerprint tests exercise complete
/// `service_interfaces` and `service_vpc_slot_inventory` values.
fn comparison_service_network_config() -> ManagedHostNetworkConfigResponse {
    // Extend the retained full response fixture with one complete fixed service slot.
    let mut config = comparison_network_config();
    // Service slots require per-VPC VNIs, so disable the base fixture's site-global VNI.
    config.site_global_vpc_vni = None;
    config.service_vpc_slot_inventory = Some(rpc::ServiceVpcSlotInventory {
        slots: vec![rpc::ServiceVpcSlot {
            slot_index: 0, // Both endpoints intentionally share the fixed service port.
            hbn_interface_name: "iface_svc_0".to_string(),
        }],
    });

    // Add two independently identified endpoints that intentionally share every port policy field.
    config.service_interfaces = [
        (1, "192.0.2.10/31", "02:00:00:00:00:01"),
        (2, "192.0.2.12/31", "02:00:00:00:00:02"),
    ]
    .into_iter()
    .map(
        |(identity, link_prefix, mac_address)| rpc::ManagedHostServiceInterfaceConfig {
            service_id: format!("10000000-0000-0000-0000-{identity:012}"),
            attachment_id: Some(::rpc::common::Uuid {
                value: format!("20000000-0000-0000-0000-{identity:012}"),
            }),
            interface_ordinal: 0,
            slot_index: 0, // Both endpoints bind to the fixed inventory slot above.
            vpc_id: Some("30000000-0000-0000-0000-000000000001".parse().unwrap()),
            vpc_vni: 1_400, // Keep service policy separate from the inherited host VPCs.
            vpc_prefixes: vec!["198.51.100.0/24".to_string(), "192.0.2.0/24".to_string()],
            vpc_peer_prefixes: vec!["203.0.113.0/25".to_string(), "203.0.113.128/25".to_string()],
            vpc_peer_vnis: vec![2_002, 2_001],
            vpc_routing_profile: Some(comparison_routing_profile()),
            interface_routing_profile: Some(rpc::FlatInterfaceRoutingProfile {
                allowed_anycast_prefixes: vec![
                    rpc::PrefixFilterPolicyEntry {
                        prefix: "203.0.113.0/25".to_string(),
                    },
                    rpc::PrefixFilterPolicyEntry {
                        prefix: "203.0.113.128/25".to_string(),
                    },
                ],
            }),
            network_security_group: Some(rpc::FlatInterfaceNetworkSecurityGroupConfig {
                id: "service-vpc-nsg".to_string(),
                version: "nsg-v1".to_string(),
                source: rpc::NetworkSecurityGroupSource::NsgSourceVpc.into(),
                rules: vec![comparison_security_group_rule(
                    "service-rule",
                    100,
                    rpc::NetworkSecurityGroupRuleAction::NsgRuleActionPermit,
                )],
                stateful_egress: false,
            }),
            mtu: Some(9_000), // Gives the MTU mutation case its valid service baseline.
            link_prefix: link_prefix.to_string(),
            mac_address: mac_address.to_string(),
            internal_uuid: Some(::rpc::common::Uuid {
                value: format!("40000000-0000-0000-0000-{identity:012}"),
            }),
            tenant_vrf_loopback_ip: Some("10.0.0.3".to_string()),
        },
    )
    .collect();
    config
}

/// Selects the unchanged baseline or one response mutation used to verify the
/// HBN skip decision.
#[derive(Clone, Copy, Debug)]
enum RenderedInputChange {
    Unchanged,
    ManagedVersion,
    InstanceVersion,
    ManagedHostLoopback,
    DenyPrefix,
    SiteFabricPrefix,
    SiteFabricNullRoute,
    AdminInterfaceVni,
    AdminL2Segment,
    AdminIpv6Prefix,
    AdminIpv6Loopback,
    TenantInterfaceVni,
    TenantInterfaceIp,
    TenantIpv6Prefix,
    TenantIpv6Loopback,
    TenantIpv6Mode,
    TenantIpv6Removal,
    TenantVpcPrefix,
    TenantPeerPrefix,
    TenantPeerVni,
    VpcRoutingProfile,
    InterfaceRoutingProfile,
    NetworkSecurityGroup,
    NetworkSecurityPolicyOverride,
    NetworkVirtualizationType,
    PrimaryDpu,
}

impl RenderedInputChange {
    /// Applies the selected case to the shared response.
    #[allow(deprecated)]
    fn apply(self, config: &mut ManagedHostNetworkConfigResponse) {
        match self {
            Self::Unchanged => {}
            Self::ManagedVersion => config.managed_host_config_version.push_str("-changed"),
            Self::InstanceVersion => config.instance_network_config_version.push_str("-changed"),
            Self::ManagedHostLoopback => {
                config
                    .managed_host_config
                    .as_mut()
                    .expect("comparison fixture has managed-host config")
                    .loopback_ip = "10.20.0.2".to_string();
            }
            Self::DenyPrefix => config.deny_prefixes.push("192.0.2.0/24".to_string()),
            Self::SiteFabricPrefix => {
                config
                    .site_fabric_prefixes
                    .push("192.168.0.0/16".to_string());
            }
            Self::SiteFabricNullRoute => config
                .site_fabric_null_routes
                .as_mut()
                .expect("comparison fixture has FNN null routes")
                .items
                .push("192.168.0.0/16".to_string()),
            Self::AdminInterfaceVni => {
                config
                    .admin_interface
                    .as_mut()
                    .expect("comparison fixture has an admin interface")
                    .vni += 1;
            }
            Self::AdminL2Segment => {
                let interface = config
                    .admin_interface
                    .as_mut()
                    .expect("comparison fixture has an admin interface");
                interface.is_l2_segment = !interface.is_l2_segment;
            }
            Self::AdminIpv6Prefix => {
                config
                    .admin_interface
                    .as_mut()
                    .expect("comparison fixture has an admin interface")
                    .addresses[0]
                    .prefix = "2001:db8:1::/64".to_string();
            }
            Self::AdminIpv6Loopback => {
                config
                    .admin_interface
                    .as_mut()
                    .expect("comparison fixture has an admin interface")
                    .addresses[0]
                    .tenant_vrf_loopback_ip = Some("2001:db8::4".to_string());
            }
            Self::TenantInterfaceVni => config.tenant_interfaces[1].vni += 1,
            Self::TenantInterfaceIp => {
                config.tenant_interfaces[1].ip = Some("10.0.0.99".to_string());
            }
            Self::TenantIpv6Prefix => {
                let address = &mut config.tenant_interfaces[1].addresses[0];
                address.ip = "2001:db8:1::1".to_string();
                address.interface_prefix = "2001:db8:1::1/128".to_string();
                address.prefix = "2001:db8:1::/127".to_string();
            }
            Self::TenantIpv6Loopback => {
                config.tenant_interfaces[1].addresses[0].tenant_vrf_loopback_ip =
                    Some("2001:db8::4".to_string());
            }
            Self::TenantIpv6Mode => {
                let address = &mut config.tenant_interfaces[1].addresses[0];
                address.ip.clear();
                address.interface_prefix = "2001:db8::/64".to_string();
                address.prefix = "2001:db8::/64".to_string();
            }
            Self::TenantIpv6Removal => config.tenant_interfaces[1].addresses.clear(),
            Self::TenantVpcPrefix => {
                config.tenant_interfaces[1]
                    .vpc_prefixes
                    .push("192.168.0.0/16".to_string());
            }
            Self::TenantPeerPrefix => {
                config.tenant_interfaces[1]
                    .vpc_peer_prefixes
                    .push("203.0.113.0/24".to_string());
            }
            Self::TenantPeerVni => config.tenant_interfaces[1].vpc_peer_vnis.push(2_003),
            Self::VpcRoutingProfile => {
                config.tenant_interfaces[1]
                    .vpc_routing_profile
                    .as_mut()
                    .expect("comparison fixture has a VPC routing profile")
                    .leak_default_route_from_underlay = true;
            }
            Self::InterfaceRoutingProfile => {
                config.tenant_interfaces[1]
                    .interface_routing_profile
                    .as_mut()
                    .expect("comparison fixture has an interface routing profile")
                    .allowed_anycast_prefixes
                    .push(rpc::PrefixFilterPolicyEntry {
                        prefix: "100.64.0.0/10".to_string(),
                    });
            }
            Self::NetworkSecurityGroup => {
                config.tenant_interfaces[1]
                    .network_security_group
                    .as_mut()
                    .expect("comparison fixture has a network security group")
                    .stateful_egress = true;
            }
            Self::NetworkSecurityPolicyOverride => {
                config.network_security_policy_overrides[1]
                    .src_prefixes
                    .push("100.64.0.0/10".to_string());
            }
            Self::NetworkVirtualizationType => {
                config.network_virtualization_type =
                    Some(rpc::VpcVirtualizationType::EthernetVirtualizer.into());
            }
            Self::PrimaryDpu => config.is_primary_dpu = false,
        }
    }
}

/// A new agent process must render once before it can use the HBN skip
/// cache; no response may match an uninitialized fingerprint.
#[test]
fn current_network_version_never_matches_before_first_update() {
    let config = comparison_network_config();

    assert!(!CurrentNetworkVersion::default().matches_versions_from(&config, None));
}

#[test]
fn accepted_lldp_fingerprint_is_not_a_rendered_network_input() {
    let mut config = comparison_network_config();
    let mut current = CurrentNetworkVersion::default();

    current.update_from(&config, None);

    config.accepted_lldp_snapshot_fingerprint = Some(vec![1; 32]);

    assert!(current.matches_versions_from(&config, None));
}

/// The supplemental config file's path never changes between iterations, so
/// only its content hash can invalidate the cache: an in-place edit or a
/// removal must force a re-render even when the response is unchanged.
#[test]
fn current_network_version_tracks_supplemental_config_hash() {
    const PATCH: Option<&str> = Some(r#"{"vrf": {"storage": {}}}"#);
    const EDITED_PATCH: Option<&str> = Some(r#"{"vrf": null}"#);

    let config = comparison_network_config();
    // (scenario, content at last reconciliation, content now, still matches?)
    for (scenario, recorded, current, expected) in [
        ("unchanged content matches", PATCH, PATCH, true),
        ("edited content invalidates", PATCH, EDITED_PATCH, false),
        ("removed config invalidates", PATCH, None, false),
        ("still-absent config matches", None, None, true),
        ("newly added config invalidates", None, PATCH, false),
    ] {
        let mut current_version = CurrentNetworkVersion::default();
        current_version.update_from(&config, recorded);
        assert_eq!(
            current_version.matches_versions_from(&config, current),
            expected,
            "{scenario}"
        );
    }
}

/// Every input consumed by HBN must invalidate the cache, and either
/// explicit version must do the same. Canonical IPv6 VRF loopback replacement must also invalidate
/// the fingerprint when the deprecated IPv4 loopback field remains absent.
/// Switching admin between L2 and routed attachments must invalidate unchanged versions.
#[test]
#[allow(deprecated)]
fn current_network_version_detects_rendered_input_changes() {
    use carbide_test_support::value_scenarios;

    value_scenarios!(run = |change| {
        let mut config = comparison_network_config();
        // Enable Admin rendering so attachment and canonical IPv6 changes exercise active inputs.
        if matches!(
            change,
            RenderedInputChange::AdminL2Segment
                | RenderedInputChange::AdminIpv6Prefix
                | RenderedInputChange::AdminIpv6Loopback
        ) {
            config.use_admin_network = true;
            config
                .admin_interface
                .as_mut()
                .expect("comparison fixture has an admin interface")
                .is_l2_segment = true;
        }
        // Seed only the canonical loopback so a legacy-field change cannot satisfy these cases.
        if matches!(
            change,
            RenderedInputChange::AdminIpv6Loopback | RenderedInputChange::TenantIpv6Loopback
        ) {
            let interface = if matches!(change, RenderedInputChange::AdminIpv6Loopback) {
                config.admin_interface.as_mut().expect("Admin interface")
            } else {
                &mut config.tenant_interfaces[1]
            };
            interface.tenant_vrf_loopback_ip = None;
            interface.addresses[0].tenant_vrf_loopback_ip = Some("2001:db8::3".to_string());
        }
        let mut current = CurrentNetworkVersion::default();
        current.update_from(&config, None);
        change.apply(&mut config);
        current.matches_versions_from(&config, None)
    };
        "unchanged configuration" {
            RenderedInputChange::Unchanged => true,
        }
        "version changes" {
            RenderedInputChange::ManagedVersion => false,
            RenderedInputChange::InstanceVersion => false,
        }
        "top-level rendering inputs" {
            RenderedInputChange::ManagedHostLoopback => false,
            RenderedInputChange::DenyPrefix => false,
            RenderedInputChange::SiteFabricPrefix => false,
            RenderedInputChange::SiteFabricNullRoute => false,
            RenderedInputChange::NetworkVirtualizationType => false,
            RenderedInputChange::PrimaryDpu => false,
        }
        "interface rendering inputs" {
            RenderedInputChange::AdminInterfaceVni => false,
            // Changing admin attachment must reconcile even when both explicit versions are unchanged.
            RenderedInputChange::AdminL2Segment => false,
            // Admin prefix replacement changes the SVI VRR/RA desired state.
            RenderedInputChange::AdminIpv6Prefix => false,
            // An Admin VRF loopback replacement changes the rendered IPv6 /128.
            RenderedInputChange::AdminIpv6Loopback => false,
            RenderedInputChange::TenantInterfaceVni => false,
            RenderedInputChange::TenantInterfaceIp => false,
            // Prefix replacement must replace the advertised desired state.
            RenderedInputChange::TenantIpv6Prefix => false,
            // A tenant VRF loopback must remain visible without an IPv4 compatibility value.
            RenderedInputChange::TenantIpv6Loopback => false,
            // Stateful-to-SLAAC replacement changes the rendered M/A flags.
            RenderedInputChange::TenantIpv6Mode => false,
            // IPv6 removal must withdraw the complete RA/RDNSS stanza.
            RenderedInputChange::TenantIpv6Removal => false,
            RenderedInputChange::TenantVpcPrefix => false,
            RenderedInputChange::TenantPeerPrefix => false,
            RenderedInputChange::TenantPeerVni => false,
            RenderedInputChange::VpcRoutingProfile => false,
            RenderedInputChange::InterfaceRoutingProfile => false,
            RenderedInputChange::NetworkSecurityGroup => false,
            RenderedInputChange::NetworkSecurityPolicyOverride => false,
        }
    );
}

/// Selects one service endpoint or fixed-slot inventory mutation so `CurrentNetworkVersion`
/// distinguishes the changed response from the previously recorded response.
#[derive(Clone, Copy, Debug)]
enum ServiceInputChange {
    MacAddress,
    LinkRemoval,
    SelectedVpcPolicy,
    SelectedVpcPolicyVersion,
    Mtu,
    InventoryName,
}

impl ServiceInputChange {
    /// Mutates one service or inventory field while retaining unrelated fingerprint inputs
    /// so each case isolates one reason to reconcile.
    fn apply(self, config: &mut ManagedHostNetworkConfigResponse) {
        match self {
            Self::MacAddress => {
                config.service_interfaces[0].mac_address = "02:00:00:00:00:0a".to_string();
            }
            Self::LinkRemoval => {
                config.service_interfaces.remove(0);
            }
            Self::SelectedVpcPolicy => {
                config.service_interfaces[0]
                    .network_security_group
                    .as_mut()
                    .expect("service fixture has a VPC security group")
                    .rules[0]
                    .src_prefixes
                    .push("100.64.0.0/10".to_string());
            }
            Self::SelectedVpcPolicyVersion => {
                // Change both grouped NSG versions to preserve `same_group_policy`.
                for interface in &mut config.service_interfaces {
                    interface
                        .network_security_group
                        .as_mut()
                        .expect("service fixture has a VPC security group")
                        .version = "V2-T2".to_string();
                }
            }
            Self::Mtu => config.service_interfaces[0].mtu = Some(8_999),
            Self::InventoryName => {
                config
                    .service_vpc_slot_inventory
                    .as_mut()
                    .expect("service fixture has fixed inventory")
                    .slots[0]
                    .hbn_interface_name = "iface_svc_replacement".to_string();
            }
        }
    }
}

/// Service MAC, NSG policy or version, endpoint removal, MTU, and `service_vpc_slot_inventory`
/// changes must invalidate `CurrentNetworkVersion` even when `managed_host_config_version` and
/// `instance_network_config_version` are unchanged, so version-only NSG updates cannot leave
/// applied-version reports stale.
#[test]
fn current_network_version_tracks_service_inputs_and_inventory() {
    let cases = [
        // A MAC-only change invalidates the fingerprint even though it leaves the HBN address unchanged.
        ServiceInputChange::MacAddress,
        // Removing one endpoint must invalidate the fingerprint so HBN can withdraw
        // only that endpoint's HBN address.
        ServiceInputChange::LinkRemoval,
        // An NSG rule change must invalidate the fingerprint without an instance network version change.
        ServiceInputChange::SelectedVpcPolicy,
        // A version-only NSG change must invalidate the fingerprint to refresh applied-version reports.
        ServiceInputChange::SelectedVpcPolicyVersion,
        // MTU remains in the fetched contract shared by HBN and the service NAD.
        ServiceInputChange::Mtu,
        // Changing `service_vpc_slot_inventory` must invalidate the fingerprint before reconciliation.
        ServiceInputChange::InventoryName,
    ];

    for change in cases {
        // Record one successfully reconciled response before changing exactly one service input.
        let mut config = comparison_service_network_config();
        let mut current = CurrentNetworkVersion::default();
        current.update_from(&config, None);
        change.apply(&mut config);

        // No service mutation may match the previously recorded `CurrentNetworkVersion`.
        assert!(
            !current.matches_versions_from(&config, None),
            "{change:?} still matched CurrentNetworkVersion"
        );
    }

    // Change `service_vpc_slot_inventory` with no endpoints to prove its HBN interface name
    // still participates in the fingerprint.
    let mut inventory_only = comparison_service_network_config();
    inventory_only.service_interfaces.clear();
    let mut current = CurrentNetworkVersion::default();
    current.update_from(&inventory_only, None);
    inventory_only
        .service_vpc_slot_inventory
        .as_mut()
        .expect("service fixture has fixed inventory")
        .slots[0]
        .hbn_interface_name = "iface_svc_replacement".to_string();

    // Inventory changes remain pending even when no endpoint currently renders an HBN address.
    assert!(!current.matches_versions_from(&inventory_only, None));
}

/// Verifies service set reordering leaves `matches_versions_from` and
/// `describes_same_desired_network` returning true, avoiding unnecessary HBN applies and rejection
/// of equivalent applied responses as obsolete.
#[test]
fn current_network_version_ignores_service_set_order() {
    // Record one applied grouped response before reordering only set-like service inputs.
    let mut reordered = comparison_service_network_config();
    let mut current = CurrentNetworkVersion::default();
    current.update_from(&reordered, None);

    // Reverse only collections whose member order has no service networking meaning.
    reordered.service_interfaces.reverse();
    for interface in &mut reordered.service_interfaces {
        interface.vpc_prefixes.reverse();
        interface.vpc_peer_prefixes.reverse();
        interface.vpc_peer_vnis.reverse();
        let profile = interface
            .vpc_routing_profile
            .as_mut()
            .expect("service fixture has a routing profile");
        profile.route_target_imports.reverse();
        profile.route_targets_on_exports.reverse();
        profile.accepted_leaks_from_underlay.reverse();
        profile.allowed_anycast_prefixes.reverse();
        interface
            .interface_routing_profile
            .as_mut()
            .expect("service fixture has an interface profile")
            .allowed_anycast_prefixes
            .reverse();
        let rule = &mut interface
            .network_security_group
            .as_mut()
            .expect("service fixture has a VPC security group")
            .rules[0];
        rule.src_prefixes.reverse();
        rule.dst_prefixes.reverse();
    }

    // Equivalent service sets match both `CurrentNetworkVersion` and the original desired response.
    assert!(current.matches_versions_from(&reordered, None));
    assert!(CurrentNetworkVersion::describes_same_desired_network(
        &comparison_service_network_config(),
        &reordered
    ));
}

/// Verifies reconciliation bookkeeping retains the applied NSG winner across service reordering
/// and refreshes it after an HBN attempt reports success without a semantic change, keeping
/// acknowledgements tied to the applied policy rather than the latest DTO order.
#[test]
fn service_vpc_nsg_winner_survives_skipped_reordering_until_reconciled() {
    // Retain the fixture's shared NSG ID so separate VPC reads compete for one rendered policy.
    let mut applied = comparison_service_network_config();

    // Give the second VPC its own slot because grouped endpoints must agree on NSG policy.
    applied
        .service_vpc_slot_inventory
        .as_mut()
        .expect("service fixture has fixed inventory")
        .slots
        .push(rpc::ServiceVpcSlot {
            slot_index: 1, // Keep the second VPC independent from the first service port.
            hbn_interface_name: "iface_svc_1".to_string(),
        });
    // Bind the second endpoint to another VPC so group-policy equality cannot reject version skew.
    let second_vpc = &mut applied.service_interfaces[1];
    second_vpc.slot_index = 1; // Give each policy version its own accepted service-port group.
    second_vpc.vpc_id = Some(
        "30000000-0000-0000-0000-000000000002"
            .parse()
            .expect("valid second service VPC ID"),
    );
    second_vpc.vpc_vni = 1_401; // Distinct VPCs must not share one VNI.

    // Supply valid NSG versions before simulating a newer rule read for the second VPC.
    for interface in &mut applied.service_interfaces {
        interface
            .network_security_group
            .as_mut()
            .expect("service fixture has a VPC security group")
            .version = "V1-T1".to_string();
    }

    // Model the second VPC read after an NSG update; the changed action distinguishes rendered policy.
    let newer_policy = applied.service_interfaces[1]
        .network_security_group
        .as_mut()
        .expect("service fixture has a VPC security group");
    newer_policy.version = "V2-T2".to_string();
    newer_policy.rules[0]
        .rule
        .as_mut()
        .expect("service fixture has rule attributes")
        .action = rpc::NetworkSecurityGroupRuleAction::NsgRuleActionDeny.into();

    // Omit the unrelated instance version so acknowledgement isolates service evidence.
    applied.instance_network_config_version.clear();

    // Validate both independent port groups before supplying successful HBN and DHCP results.
    assert_eq!(
        crate::service_network::validate_and_build_ports(&applied)
            .expect("distinct VPCs accept different versions of the shared NSG ID")
            .len(),
        2
    );
    let mut current = CurrentNetworkVersion::default();
    assert!(current.record_reconciled_version(
        &applied,
        Some(&applied),
        None,
        true,
        &Ok(true),
        &Ok(false),
    ));

    // Both stable service identities report the first version while retaining VPC provenance.
    let applied_observation = current
        .service_vpc_network_observation
        .clone()
        .expect("applied service report");
    assert_eq!(
        applied_observation.interfaces.len(),
        applied.service_interfaces.len()
    );
    for (observed, configured) in applied_observation
        .interfaces
        .iter()
        .zip(&applied.service_interfaces)
    {
        assert_eq!(observed.internal_uuid, configured.internal_uuid);
        let reported_nsg = observed
            .network_security_group
            .as_ref()
            .expect("attached service NSG");
        assert_eq!(
            reported_nsg.source,
            i32::from(rpc::NetworkSecurityGroupSource::NsgSourceVpc)
        );
        assert_eq!(reported_nsg.version, "V1-T1");
    }

    // Reverse raw response order without changing the normalized fingerprint used to skip HBN.
    let mut reordered = applied.clone();
    reordered.service_interfaces.reverse();
    assert!(current.matches_versions_from(&reordered, None));
    assert!(CurrentNetworkVersion::describes_same_desired_network(
        &applied, &reordered
    ));
    assert!(current.record_reconciled_version(
        &reordered,
        Some(&reordered),
        None,
        false,
        &Ok(false),
        &Ok(false),
    ));

    // Build acknowledgement from the retained winner instead of the reordered raw first policy.
    let mut status = rpc::DpuNetworkStatus::default();
    ack_network_config_update(
        &reordered,
        None,
        current.service_vpc_network_observation.as_ref(),
        &mut status,
    );
    assert_eq!(
        status.network_config_version,
        Some(reordered.managed_host_config_version.clone())
    );
    assert_eq!(
        status.service_vpc_network_observation,
        Some(applied_observation)
    );

    // Restore the applied rule body in a new version so reconciliation can succeed without an NVUE diff.
    let mut settled_policy = applied.service_interfaces[0]
        .network_security_group
        .clone()
        .expect("first service NSG");
    settled_policy.version = "V3-T3".to_string();
    for interface in &mut reordered.service_interfaces {
        interface.network_security_group = Some(settled_policy.clone());
    }
    assert!(!current.matches_versions_from(&reordered, None));
    assert!(current.record_reconciled_version(
        &reordered,
        Some(&reordered),
        None,
        true,
        &Ok(false),
        &Ok(false),
    ));

    // Successful attempted-reconciliation results replace the winner even without an NVUE change.
    let mut settled_status = rpc::DpuNetworkStatus::default();
    ack_network_config_update(
        &reordered,
        None,
        current.service_vpc_network_observation.as_ref(),
        &mut settled_status,
    );
    let settled_observation = settled_status
        .service_vpc_network_observation
        .expect("reconciled service report");
    assert_eq!(
        settled_observation.interfaces.len(),
        reordered.service_interfaces.len()
    );
    for (observed, configured) in settled_observation
        .interfaces
        .iter()
        .zip(&reordered.service_interfaces)
    {
        assert_eq!(observed.internal_uuid, configured.internal_uuid);
        assert_eq!(
            observed
                .network_security_group
                .as_ref()
                .expect("attached service NSG")
                .version,
            "V3-T3"
        );
    }
}

/// Verifies reversing equal-priority service NSG rules invalidates `CurrentNetworkVersion` because
/// their stable ACL order controls first-match policy.
#[test]
fn current_network_version_preserves_equal_priority_service_nsg_order() {
    // Give every grouped endpoint the same two equal-priority rules so the response remains valid.
    let mut applied = comparison_service_network_config();
    for interface in &mut applied.service_interfaces {
        interface
            .network_security_group
            .as_mut()
            .expect("service fixture has a VPC security group")
            .rules
            .push(comparison_security_group_rule(
                "second-service-rule",
                100,
                rpc::NetworkSecurityGroupRuleAction::NsgRuleActionDeny,
            ));
    }
    let mut current = CurrentNetworkVersion::default();
    current.update_from(&applied, None);

    // Reverse only the equal-priority rules whose relative order is rendered into each ACL.
    let mut reordered = applied.clone();
    for interface in &mut reordered.service_interfaces {
        interface
            .network_security_group
            .as_mut()
            .expect("service fixture has a VPC security group")
            .rules
            .swap(0, 1);
    }

    // The changed first-match order must force another HBN reconciliation.
    assert!(!current.matches_versions_from(&reordered, None));
}

/// Reports each service interface's selected-VPC NSG on Admin responses without an instance
/// version, including policy-only changes, so shared slots never substitute host-visible entries.
#[test]
fn service_vpc_nsg_acknowledgement_does_not_require_an_instance_version() {
    use carbide_test_support::value_scenarios;

    // Keep two stable interfaces on one fixed slot; Admin and the empty instance version drive
    // reporting while the remaining fixture supplies complete service networking.
    let mut config = comparison_service_network_config();
    config.use_admin_network = true;
    config.is_primary_dpu = false;
    config.instance_network_config_version.clear();
    let expected_nsg = |version: &str| {
        Some(rpc::NetworkSecurityGroupStatus {
            source: rpc::NetworkSecurityGroupSource::NsgSourceVpc.into(),
            id: "service-vpc-nsg".to_string(),
            version: version.to_string(),
        })
    };

    value_scenarios!(run = |policy_version: Option<&str>| {
        // Change only the selected-VPC NSG while retaining both explicit network versions.
        let mut config = config.clone();
        for interface in &mut config.service_interfaces {
            interface.network_security_group = policy_version.map(|version| rpc::FlatInterfaceNetworkSecurityGroupConfig {
                source: rpc::NetworkSecurityGroupSource::NsgSourceVpc.into(), // Attribute reports to the selected VPC.
                id: "service-vpc-nsg".to_string(), // Keep the attached NSG identity across policy versions.
                version: version.to_string(), // Vary policy without changing either network version.
                ..Default::default()
            });
        }

        // Retain the applied service report with the version record used by the main loop.
        let mut current = CurrentNetworkVersion::default();
        current.update_from(&config, None);

        // Report the supplied successful configuration with the main loop's acknowledgement builder.
        let mut status = rpc::DpuNetworkStatus::default();
        ack_network_config_update(
            &config,
            None,
            current.service_vpc_network_observation.as_ref(),
            &mut status,
        );

        // Preserve each service identity without manufacturing instance versions or host interfaces.
        assert!(status.instance_network_config_version.is_none());
        assert!(status.interfaces.is_empty());
        let report = status.service_vpc_network_observation.expect("successful service report");
        assert_eq!(report.interfaces.len(), 2);
        for (observed, configured) in report.interfaces.iter().zip(&config.service_interfaces) {
            assert_eq!(observed.internal_uuid, configured.internal_uuid);
        }
        report.interfaces.into_iter().map(|interface| interface.network_security_group).collect::<Vec<_>>()
    };
        // An attached empty policy still has an applied NSG identity.
        "attached empty NSG" { Some("V1-T1") => vec![expected_nsg("V1-T1"); 2], }
        // A changed NSG version is independent of the unchanged, absent instance network version.
        "policy-only update" { Some("V2-T2") => vec![expected_nsg("V2-T2"); 2], }
        // Removing the NSG differs from retaining an attached policy with no rules.
        "absent NSG" { None => vec![None; 2], }
    );

    // A successful response with no services must explicitly acknowledge their absence.
    config.service_interfaces.clear();
    let mut current = CurrentNetworkVersion::default();
    current.update_from(&config, None);
    let mut status = rpc::DpuNetworkStatus::default();
    ack_network_config_update(
        &config,
        None,
        current.service_vpc_network_observation.as_ref(),
        &mut status,
    );
    assert_eq!(
        status.service_vpc_network_observation,
        Some(rpc::ServiceVpcNetworkStatusObservation {
            network_config_version: None,
            interfaces: vec![]
        })
    );
}

/// A failed HBN result leaves `CurrentNetworkVersion` unmatched until HBN and DHCP results both
/// succeed for the same current response, preventing failed updates from advancing network
/// acknowledgement. Previously retained service evidence is discarded as well.
#[test]
fn failed_service_apply_keeps_version_pending_until_success() {
    // Prepare one desired response with a failed HBN result and successful DHCP result.
    let config = comparison_service_network_config();
    let mut current = CurrentNetworkVersion::default();
    // Seed another deny-prefix set so the desired response requires a new HBN attempt.
    let mut previously_applied = config.clone();
    previously_applied
        .deny_prefixes
        .push("198.18.0.0/15".to_string());
    current.update_from(&previously_applied, None);
    assert!(!current.matches_versions_from(&config, None));
    let hbn_failure = Err(eyre::eyre!("injected HBN apply failure"));
    let dhcp_success = Ok(false);

    // Pass the HBN failure to `record_reconciled_version`, the main loop's HBN/DHCP result check.
    assert!(!current.record_reconciled_version(
        &config,
        Some(&config),
        None,
        true,
        &hbn_failure,
        &dhcp_success,
    ));
    assert!(!current.matches_versions_from(&config, None));
    // Failed HBN attempts discard retained service evidence with the version fingerprint.
    assert!(current.service_vpc_network_observation.is_none());

    // Successful HBN and DHCP results for the retry record the still-current response's
    // versions, fingerprint, and service observation.
    assert!(current.record_reconciled_version(
        &config,
        Some(&config),
        None,
        true,
        &Ok(true),
        &dhcp_success,
    ));
    assert!(current.matches_versions_from(&config, None));
    assert!(current.service_vpc_network_observation.is_some());
}

/// Verifies a DHCP failure after a successful HBN attempt clears `CurrentNetworkVersion` because
/// HBN may already contain configuration that Core cannot yet acknowledge.
#[test]
fn hbn_success_with_dhcp_failure_invalidates_recorded_version() {
    // Seed `CurrentNetworkVersion` from the service response before supplying another HBN result.
    let config = comparison_service_network_config();
    let mut current = CurrentNetworkVersion::default();
    current.update_from(&config, None);
    assert!(current.matches_versions_from(&config, None));
    let dhcp_failure = Err(eyre::eyre!("injected DHCP submission failure"));

    // Supply a successful HBN result together with a DHCP error for the same response.
    assert!(!current.record_reconciled_version(
        &config,
        Some(&config),
        None,
        true,
        &Ok(true),
        &dhcp_failure,
    ));

    // The unmatched `CurrentNetworkVersion` prevents a later iteration from skipping HBN.
    assert!(!current.matches_versions_from(&config, None));
    // Discard service evidence together with versions after an unacknowledgeable HBN attempt.
    assert!(current.service_vpc_network_observation.is_none());
}

/// An obsolete HBN attempt clears `CurrentNetworkVersion` so a desired response that returns to the
/// prior value cannot be skipped or acknowledged until HBN accepts it again.
#[test]
fn obsolete_hbn_attempt_invalidates_reverted_version_until_reapplied() {
    // Record complete A, then change only an HBN-rendered deny prefix to produce B.
    let config_a = comparison_network_config();
    let mut config_b = config_a.clone();
    config_b.deny_prefixes.push("198.51.100.0/24".to_string());
    let mut current = CurrentNetworkVersion::default();
    current.update_from(&config_a, None);
    assert!(current.matches_versions_from(&config_a, None));
    let dhcp_success = Ok(false);

    // A failure before HBN is attempted must retain `CurrentNetworkVersion` for response A.
    let hbn_not_attempted = Err(eyre::eyre!("injected pre-HBN failure"));
    assert!(!current.record_reconciled_version(
        &config_b,
        Some(&config_b),
        None,
        false,
        &hbn_not_attempted,
        &dhcp_success,
    ));
    assert!(current.matches_versions_from(&config_a, None));
    // Pre-HBN failures retain the last successfully reconciled service report.
    assert!(current.service_vpc_network_observation.is_some());

    // Complete attempted B only after the fetched desired response has returned to A.
    assert!(!current.record_reconciled_version(
        &config_b,
        Some(&config_a),
        None,
        true,
        &Ok(true),
        &dhcp_success,
    ));

    // The cleared `CurrentNetworkVersion` forces returned A through HBN instead of skipping it.
    assert!(!current.matches_versions_from(&config_a, None));
    // Obsolete attempted configuration cannot supply service applied evidence.
    assert!(current.service_vpc_network_observation.is_none());

    // A failed attempted reapply must leave A unacknowledged and `CurrentNetworkVersion` cleared.
    let hbn_reapply_failure = Err(eyre::eyre!("injected HBN reapply failure"));
    assert!(!current.record_reconciled_version(
        &config_a,
        Some(&config_a),
        None,
        true,
        &hbn_reapply_failure,
        &dhcp_success,
    ));
    assert!(!current.matches_versions_from(&config_a, None));
    // A failed reapply must not restore the service report cleared by the obsolete attempt.
    assert!(current.service_vpc_network_observation.is_none());

    // Record A only after HBN and DHCP accept its still-current reapply.
    assert!(current.record_reconciled_version(
        &config_a,
        Some(&config_a),
        None,
        true,
        &Ok(true),
        &dhcp_success,
    ));
    assert!(current.matches_versions_from(&config_a, None));
}

/// A successful completion for an older service response cannot acknowledge a newer response
/// supplied as `latest`, including a MAC-only change that HBN itself does not render.
#[test]
fn stale_service_network_completion_cannot_become_current() {
    // Change `latest.service_interfaces[0].mac_address` before supplying the older apply's results.
    let applied = comparison_service_network_config();
    let mut latest = applied.clone();
    latest.service_interfaces[0].mac_address = "02:00:00:00:00:0a".to_string();
    let mut current = CurrentNetworkVersion::default();

    // Supply successful HBN and DHCP results for the older response after desired inputs change.
    assert!(!current.record_reconciled_version(
        &applied,
        Some(&latest),
        None,
        true,
        &Ok(true),
        &Ok(true),
    ));

    // `CurrentNetworkVersion` matches neither the older applied response nor the supplied `latest` response.
    assert!(!current.matches_versions_from(&applied, None));
    assert!(!current.matches_versions_from(&latest, None));
}

/// Verifies successful reconciliation results replace same-slot service UUID membership after an
/// obsolete skip is rejected, preventing retired interfaces from surviving in acknowledgements.
#[test]
fn service_vpc_observation_replaces_same_slot_membership_after_obsolete_skip() {
    // Secondary Admin delivery omits tenant interfaces and the instance version while the fixture
    // supplies two endpoints sharing one slot; omit NSGs to isolate interface membership.
    let mut applied = comparison_service_network_config();
    applied.use_admin_network = true;
    applied.is_primary_dpu = false;
    applied.instance_network_config_version.clear();
    applied.tenant_interfaces.clear();
    for interface in &mut applied.service_interfaces {
        interface.network_security_group = None;
    }

    // Seed populated applied evidence before an iteration can skip this unchanged response.
    let mut current = CurrentNetworkVersion::default();
    current.update_from(&applied, None);
    let applied_observation = current
        .service_vpc_network_observation
        .clone()
        .expect("applied service report");
    assert_eq!(applied_observation.interfaces.len(), 2);
    assert!(current.matches_versions_from(&applied, None));

    // Model reattachment after cleanup with fresh attachment and service-interface UUIDs;
    // preserve the slot, remaining endpoint, and both explicit versions on secondary Admin.
    let mut latest = applied.clone();
    latest.service_interfaces[0].attachment_id = Some(::rpc::common::Uuid {
        value: "20000000-0000-0000-0000-000000000003".to_string(), // Fresh after cleanup.
    });
    latest.service_interfaces[0].internal_uuid = Some(::rpc::common::Uuid {
        value: "40000000-0000-0000-0000-000000000003".to_string(), // Correlate the replacement.
    });
    assert_eq!(
        crate::service_network::validate_and_build_ports(&latest)
            .expect("replacement endpoints share one valid service slot")
            .len(),
        1
    );

    // Model the cache changing after HBN was skipped; the obsolete iteration cannot acknowledge
    // the newer response, and no HBN attempt occurred that could invalidate applied evidence.
    assert!(!current.record_reconciled_version(
        &applied,
        Some(&latest),
        None,
        false,
        &Ok(false),
        &Ok(false),
    ));
    assert_eq!(
        current.service_vpc_network_observation,
        Some(applied_observation)
    );
    assert!(current.matches_versions_from(&applied, None));
    assert!(!current.matches_versions_from(&latest, None));

    // Reconcile the replacement while the prior populated report is still cached, ensuring
    // replacement cannot pass merely because an obsolete HBN attempt cleared the report first.
    assert!(current.record_reconciled_version(
        &latest,
        Some(&latest),
        None,
        true,
        &Ok(false),
        &Ok(true),
    ));
    assert!(current.matches_versions_from(&latest, None));

    // The acknowledged UUID set must contain the retained and replacement endpoints exactly,
    // excluding the retired UUID and duplicate entries without depending on report ordering.
    let mut status = rpc::DpuNetworkStatus::default();
    ack_network_config_update(
        &latest,
        None,
        current.service_vpc_network_observation.as_ref(),
        &mut status,
    );
    let mut reported_uuids = status
        .service_vpc_network_observation
        .expect("replacement service report")
        .interfaces
        .into_iter()
        .map(|interface| {
            interface
                .internal_uuid
                .expect("service interface UUID")
                .value
        })
        .collect::<Vec<_>>();
    reported_uuids.sort_unstable();
    assert_eq!(
        reported_uuids,
        [
            "40000000-0000-0000-0000-000000000002",
            "40000000-0000-0000-0000-000000000003",
        ]
    );
}

/// `FmdsInstanceConfigVersion` acknowledges an instance config only after FMDS accepted its push.
/// A failed push keeps the version FMDS last accepted, or `ConfigVersion::invalid()` when FMDS
/// has accepted nothing. With an instance present it is never `None`, which Core reports as
/// synced.
#[test]
fn fmds_instance_config_version_acknowledges_only_accepted_pushes() {
    let first: config_version::ConfigVersion = "V1-T1748645613333260".parse().unwrap();
    let updated: config_version::ConfigVersion = "V2-T1748645613333270".parse().unwrap();
    let next: config_version::ConfigVersion = "V1-T1748645613333280".parse().unwrap();
    let unaccepted = Some(config_version::ConfigVersion::invalid());
    let failed = || Err(eyre::eyre!("injected FMDS push failure"));
    let mut version = FmdsInstanceConfigVersion::default();

    // Without an instance there is nothing for Core to compare, so a failed push before FMDS
    // accepted anything acknowledges nothing.
    assert_eq!(version.record_push(None, &failed()), None);

    // An instance whose first push fails is acknowledged as the version that matches no
    // instance config. The retry FMDS accepts acknowledges the real version.
    assert_eq!(version.record_push(Some(first), &failed()), unaccepted);
    assert_eq!(version.record_push(Some(first), &Ok(())), Some(first));

    // A failed push of an updated instance config keeps acknowledging the first version until
    // FMDS accepts the retry.
    assert_eq!(version.record_push(Some(updated), &failed()), Some(first));
    assert_eq!(version.record_push(Some(updated), &Ok(())), Some(updated));

    // Once the instance is gone, a failed push keeps the last accepted version and an accepted
    // push clears it.
    assert_eq!(version.record_push(None, &failed()), Some(updated));
    assert_eq!(version.record_push(None, &Ok(())), None);

    // The next instance starts from nothing accepted, so its failed push must not look synced.
    assert_eq!(version.record_push(Some(next), &failed()), unaccepted);
    assert_eq!(version.record_push(Some(next), &Ok(())), Some(next));
}

/// FNN L2 rendering derives the SVI's IPv6 VRR address from the authoritative
/// V6 prefix, so a Core-side dual-write must invalidate an otherwise-current
/// agent fingerprint during a rolling upgrade.
#[test]
fn current_network_version_tracks_l2_ipv6_gateway_prefix() {
    let mut config = comparison_network_config();
    config.tenant_interfaces[1].is_l2_segment = true;

    let mut current = CurrentNetworkVersion::default();
    current.update_from(&config, None);

    config.tenant_interfaces[1].addresses[0].prefix = "2001:db8:1::/127".to_string();

    assert!(!current.matches_versions_from(&config, None));
}

/// `SetLikeInputReordering` lists the response collections this test
/// reverses to prove member order does not trigger another HBN apply.
#[derive(Clone, Copy, Debug)]
enum SetLikeInputReordering {
    DhcpServers,
    RouteServers,
    SiteFabricPrefixes,
    SiteFabricNullRoutes,
    AdminInterfaceVpcPrefixes,
    TenantVpcPrefixes,
    TenantPeerPrefixes,
    TenantPeerVnis,
    AdditionalRouteTargets,
    TopLevelRoutingProfileRouteTargets,
    VpcRouteTargets,
    InterfaceAnycastPrefixes,
    NetworkSecurityGroupRules,
    NetworkSecurityGroupRulePrefixes,
    NetworkSecurityPolicyOverrides,
}

impl SetLikeInputReordering {
    /// Reverses the selected collection without changing its members.
    fn apply(self, config: &mut ManagedHostNetworkConfigResponse) {
        match self {
            Self::DhcpServers => config.dhcp_servers.reverse(),
            Self::RouteServers => config.route_servers.reverse(),
            Self::SiteFabricPrefixes => config.site_fabric_prefixes.reverse(),
            Self::SiteFabricNullRoutes => config
                .site_fabric_null_routes
                .as_mut()
                .expect("comparison fixture has FNN null routes")
                .items
                .reverse(),
            Self::AdminInterfaceVpcPrefixes => config
                .admin_interface
                .as_mut()
                .expect("comparison fixture has an admin interface")
                .vpc_prefixes
                .reverse(),
            Self::TenantVpcPrefixes => config.tenant_interfaces[0].vpc_prefixes.reverse(),
            Self::TenantPeerPrefixes => {
                config.tenant_interfaces[0].vpc_peer_prefixes.reverse();
            }
            Self::TenantPeerVnis => config.tenant_interfaces[0].vpc_peer_vnis.reverse(),
            Self::AdditionalRouteTargets => {
                config.additional_route_target_imports.reverse();
            }
            Self::TopLevelRoutingProfileRouteTargets => config
                .routing_profile
                .as_mut()
                .expect("comparison fixture has a top-level routing profile")
                .route_target_imports
                .reverse(),
            Self::VpcRouteTargets => {
                config.tenant_interfaces[0]
                    .vpc_routing_profile
                    .as_mut()
                    .expect("comparison fixture has a VPC routing profile")
                    .route_target_imports
                    .reverse();
            }
            Self::InterfaceAnycastPrefixes => {
                config.tenant_interfaces[0]
                    .interface_routing_profile
                    .as_mut()
                    .expect("comparison fixture has an interface routing profile")
                    .allowed_anycast_prefixes
                    .reverse();
            }
            Self::NetworkSecurityGroupRules => {
                config.tenant_interfaces[0]
                    .network_security_group
                    .as_mut()
                    .expect("comparison fixture has a network security group")
                    .rules
                    .reverse();
            }
            Self::NetworkSecurityGroupRulePrefixes => {
                config.tenant_interfaces[0]
                    .network_security_group
                    .as_mut()
                    .expect("comparison fixture has a network security group")
                    .rules[0]
                    .src_prefixes
                    .reverse();
            }
            Self::NetworkSecurityPolicyOverrides => {
                config.network_security_policy_overrides.reverse();
            }
        }
    }
}

/// Reordering set-like inputs must not cause an unnecessary HBN update.
#[test]
fn current_network_version_ignores_set_like_input_order() {
    use carbide_test_support::value_scenarios;

    value_scenarios!(run = |reordering| {
        let mut config = comparison_network_config();
        let mut current = CurrentNetworkVersion::default();
        current.update_from(&config, None);
        reordering.apply(&mut config);
        current.matches_versions_from(&config, None)
    };
        "top-level sets" {
            SetLikeInputReordering::DhcpServers => true,
            SetLikeInputReordering::RouteServers => true,
            SetLikeInputReordering::SiteFabricPrefixes => true,
            SetLikeInputReordering::SiteFabricNullRoutes => true,
            SetLikeInputReordering::AdditionalRouteTargets => true,
            SetLikeInputReordering::TopLevelRoutingProfileRouteTargets => true,
            SetLikeInputReordering::NetworkSecurityPolicyOverrides => true,
        }
        "interface sets" {
            SetLikeInputReordering::AdminInterfaceVpcPrefixes => true,
            SetLikeInputReordering::TenantVpcPrefixes => true,
            SetLikeInputReordering::TenantPeerPrefixes => true,
            SetLikeInputReordering::TenantPeerVnis => true,
            SetLikeInputReordering::VpcRouteTargets => true,
            SetLikeInputReordering::InterfaceAnycastPrefixes => true,
            SetLikeInputReordering::NetworkSecurityGroupRules => true,
            SetLikeInputReordering::NetworkSecurityGroupRulePrefixes => true,
        }
    );
}

/// Selects one collection whose relative order changes HBN behavior.
#[derive(Clone, Copy, Debug)]
enum OrderSensitiveInputReordering {
    TenantInterfaces,
    EqualPriorityNetworkSecurityGroupRules,
    EqualPriorityNetworkSecurityPolicyOverrides,
}

impl OrderSensitiveInputReordering {
    /// Makes the security-rule cases depend on stable equal-priority
    /// ordering before their entries are reversed.
    fn prepare(self, config: &mut ManagedHostNetworkConfigResponse) {
        match self {
            Self::TenantInterfaces => {}
            Self::EqualPriorityNetworkSecurityGroupRules => {
                let rules = &mut config.tenant_interfaces[0]
                    .network_security_group
                    .as_mut()
                    .expect("comparison fixture has a network security group")
                    .rules;
                let priority = rules[0]
                    .rule
                    .as_ref()
                    .expect("comparison fixture has rule attributes")
                    .priority;
                rules[1]
                    .rule
                    .as_mut()
                    .expect("comparison fixture has rule attributes")
                    .priority = priority;
            }
            Self::EqualPriorityNetworkSecurityPolicyOverrides => {
                let priority = config.network_security_policy_overrides[0]
                    .rule
                    .as_ref()
                    .expect("comparison fixture has rule attributes")
                    .priority;
                config.network_security_policy_overrides[1]
                    .rule
                    .as_mut()
                    .expect("comparison fixture has rule attributes")
                    .priority = priority;
            }
        }
    }

    /// Reverses the selected order-sensitive collection.
    fn apply(self, config: &mut ManagedHostNetworkConfigResponse) {
        match self {
            Self::TenantInterfaces => config.tenant_interfaces.reverse(),
            Self::EqualPriorityNetworkSecurityGroupRules => config.tenant_interfaces[0]
                .network_security_group
                .as_mut()
                .expect("comparison fixture has a network security group")
                .rules
                .reverse(),
            Self::EqualPriorityNetworkSecurityPolicyOverrides => {
                config.network_security_policy_overrides.reverse();
            }
        }
    }
}

/// Verifies cumulative export rules ignore ordering while changed targets and removal trigger reconciliation.
#[test]
fn current_network_version_tracks_conditional_export_changes() {
    // Use distinct prefixes and targets to make both collection orders observable.
    let mut config = comparison_service_network_config();
    let rules = vec![
        // Exact default-route tags have different matching semantics from the following rule.
        rpc::PrefixRouteTarget {
            prefix: "0.0.0.0/0".into(),
            match_type: rpc::ExportPrefixMatchType::Exact as i32,
            route_targets: vec![
                ::rpc::common::RouteTarget {
                    asn: 64512,
                    vni: Some(100),
                    vni_self: false,
                },
                ::rpc::common::RouteTarget {
                    asn: 64512,
                    vni: Some(200),
                    vni_self: false,
                },
            ],
            ..Default::default()
        },
        // The broader rule distinguishes entry ordering from target ordering.
        rpc::PrefixRouteTarget {
            prefix: "10.0.0.0/8".into(),
            route_targets: vec![::rpc::common::RouteTarget {
                asn: 64512,
                vni: Some(300),
                vni_self: false,
            }],
            ..Default::default()
        },
    ];
    config
        .routing_profile
        .as_mut()
        .expect("response profile")
        .route_targets_on_exports_by_prefix = rules.clone();
    for interface in &mut config.service_interfaces {
        interface
            .vpc_routing_profile
            .as_mut()
            .expect("service profile")
            .route_targets_on_exports_by_prefix = rules.clone();
    }
    let mut current = CurrentNetworkVersion::default();
    current.update_from(&config, None);

    // Reorder every cumulative collection without changing any configured match or target.
    let profile = config.routing_profile.as_mut().expect("response profile");
    profile.route_targets_on_exports_by_prefix.reverse();
    for entry in &mut profile.route_targets_on_exports_by_prefix {
        entry.route_targets.reverse();
    }
    for interface in &mut config.service_interfaces {
        let profile = interface
            .vpc_routing_profile
            .as_mut()
            .expect("service profile");
        profile.route_targets_on_exports_by_prefix.reverse();
        for entry in &mut profile.route_targets_on_exports_by_prefix {
            entry.route_targets.reverse();
        }
    }
    assert!(current.matches_versions_from(&config, None));

    // A changed target must invalidate the recorded configuration even with unchanged versions.
    for interface in &mut config.service_interfaces {
        interface
            .vpc_routing_profile
            .as_mut()
            .expect("service profile")
            .route_targets_on_exports_by_prefix[0]
            .route_targets[0]
            .vni = Some(301);
    }
    assert!(!current.matches_versions_from(&config, None));
    current.update_from(&config, None);

    // Removing the collection must trigger replacement so stale export maps can disappear.
    config
        .routing_profile
        .as_mut()
        .expect("response profile")
        .route_targets_on_exports_by_prefix
        .clear();
    for interface in &mut config.service_interfaces {
        interface
            .vpc_routing_profile
            .as_mut()
            .expect("service profile")
            .route_targets_on_exports_by_prefix
            .clear();
    }
    assert!(!current.matches_versions_from(&config, None));
}

/// Interface order and equal-priority rule order must remain part of the
/// fingerprint because the renderer preserves both.
#[test]
fn current_network_version_preserves_semantically_significant_order() {
    use carbide_test_support::value_scenarios;

    value_scenarios!(run = |reordering| {
        let mut config = comparison_network_config();
        reordering.prepare(&mut config);
        let mut current = CurrentNetworkVersion::default();
        current.update_from(&config, None);
        reordering.apply(&mut config);
        current.matches_versions_from(&config, None)
    };
        "first-match interface order" {
            OrderSensitiveInputReordering::TenantInterfaces => false,
        }
        "equal-priority security rule order" {
            OrderSensitiveInputReordering::EqualPriorityNetworkSecurityGroupRules => false,
            OrderSensitiveInputReordering::EqualPriorityNetworkSecurityPolicyOverrides => false,
        }
    );
}

/// `NonHbnInputChange` lists the response fields this test changes to
/// prove they stay out of the HBN fingerprint.
#[derive(Clone, Copy, Debug)]
enum NonHbnInputChange {
    NetworkPingerType,
    MinimumFunctioningLinks,
    InstanceId,
    InstancePayload,
    DeprecatedDhcpFlag,
    DeprecatedDenyPrefixes,
    NtpServers,
    Dhcpv6ServerPreference,
    NicoPxeServiceUrl,
    HostInterfaceId,
    ExtensionServices,
    AstraConfig,
    AdminNetworkTransition,
}

impl NonHbnInputChange {
    /// Applies the selected non-HBN change to the shared response.
    fn apply(self, config: &mut ManagedHostNetworkConfigResponse) {
        match self {
            Self::NetworkPingerType => {
                config.dpu_network_pinger_type = Some("icmp".to_string());
            }
            Self::MinimumFunctioningLinks => config.min_dpu_functioning_links = Some(1),
            Self::InstanceId => config.instance_id = Some(Default::default()),
            Self::InstancePayload => config.instance = Some(Default::default()),
            Self::DeprecatedDhcpFlag => config.enable_dhcp = false,
            Self::DeprecatedDenyPrefixes => config
                .deprecated_deny_prefixes
                .push("192.0.2.0/24".to_string()),
            Self::NtpServers => config.ntp_servers.push("10.40.0.3".to_string()),
            Self::Dhcpv6ServerPreference => config.dhcpv6_server_preference = Some(0),
            Self::NicoPxeServiceUrl => {
                config.nico_pxe_service_url = Some("http://pxe.example:8080".to_string());
            }
            Self::HostInterfaceId => {
                config.host_interface_id = Some("7340b4f5-1721-4dd3-8fc3-9f91a4c29f61".to_string());
            }
            Self::ExtensionServices => {
                config
                    .dpu_extension_services
                    .push(rpc::ManagedHostDpuExtensionServiceConfig {
                        service_id: "extension-service".to_string(),
                        ..Default::default()
                    });
            }
            Self::AstraConfig => {
                config.astra_config = Some(rpc::AstraConfig {
                    multiplane_interfaces: vec![rpc::AstraMultiplaneInterface {
                        logical_ifname: "eth_r2_p6".to_string(),
                        cfg_maintenance_mode: Some(false),
                        revision: "V2-T1791792000000000".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
            }
            Self::AdminNetworkTransition => config.use_admin_network_changed = Some(true),
        }
    }
}

/// Inputs used outside HBN, read only at startup, or deprecated must not
/// retrigger HBN.
#[test]
fn current_network_version_ignores_non_hbn_inputs() {
    use carbide_test_support::value_scenarios;

    value_scenarios!(run = |change| {
        let mut config = comparison_network_config();
        let mut current = CurrentNetworkVersion::default();
        current.update_from(&config, None);
        change.apply(&mut config);
        current.matches_versions_from(&config, None)
    };
        "inputs applied outside HBN rendering" {
            NonHbnInputChange::MinimumFunctioningLinks => true,
            NonHbnInputChange::ExtensionServices => true,
            NonHbnInputChange::AstraConfig => true,
            NonHbnInputChange::AdminNetworkTransition => true,
        }
        "startup, status, DHCP-only, and deprecated inputs" {
            NonHbnInputChange::NetworkPingerType => true,
            NonHbnInputChange::InstanceId => true,
            NonHbnInputChange::InstancePayload => true,
            NonHbnInputChange::HostInterfaceId => true,
            NonHbnInputChange::NtpServers => true,
            // DHCP is reconciled independently before the HBN skip decision.
            NonHbnInputChange::Dhcpv6ServerPreference => true,
            NonHbnInputChange::NicoPxeServiceUrl => true,
            NonHbnInputChange::DeprecatedDenyPrefixes => true,
            NonHbnInputChange::DeprecatedDhcpFlag => true,
        }
    );
}

enum ManagedHostConfigInput {
    Missing,
    WithoutIpv6Loopback,
    WithIpv6Loopback(&'static str),
}

struct Ipv6UnicastHealthRow {
    virtualization_type: VpcVirtualizationType,
    managed_host_config: ManagedHostConfigInput,
}

#[test]
fn ipv6_unicast_health_requires_fnn_with_an_ipv6_loopback() {
    use carbide_test_support::value_scenarios;

    value_scenarios!(run = |row: Ipv6UnicastHealthRow| {
        let managed_host_config = match row.managed_host_config {
            ManagedHostConfigInput::Missing => None,
            ManagedHostConfigInput::WithoutIpv6Loopback => {
                Some(rpc::ManagedHostNetworkConfig {
                    loopback_ip: "10.0.0.1".to_string(),
                    loopback_ip_v6: None,
                    quarantine_state: None,
                })
            }
            ManagedHostConfigInput::WithIpv6Loopback(loopback_ip_v6) => {
                Some(rpc::ManagedHostNetworkConfig {
                    loopback_ip: "10.0.0.1".to_string(),
                    loopback_ip_v6: Some(loopback_ip_v6.to_string()),
                    quarantine_state: None,
                })
            }
        };
        let conf = ManagedHostNetworkConfigResponse {
            managed_host_config,
            ..Default::default()
        };
        ipv6_unicast_health_enabled(&conf, row.virtualization_type)
    };
        "FNN with a reserved IPv6 loopback" {
            Ipv6UnicastHealthRow {
                virtualization_type: VpcVirtualizationType::Fnn,
                managed_host_config: ManagedHostConfigInput::WithIpv6Loopback("2001:db8::1"),
            } => true,
        }

        "inactive IPv6 underlay" {
            Ipv6UnicastHealthRow {
                virtualization_type: VpcVirtualizationType::Fnn,
                managed_host_config: ManagedHostConfigInput::Missing,
            } => false,
            Ipv6UnicastHealthRow {
                virtualization_type: VpcVirtualizationType::Fnn,
                managed_host_config: ManagedHostConfigInput::WithoutIpv6Loopback,
            } => false,
            Ipv6UnicastHealthRow {
                virtualization_type: VpcVirtualizationType::EthernetVirtualizer,
                managed_host_config: ManagedHostConfigInput::WithIpv6Loopback("2001:db8::1"),
            } => false,
            Ipv6UnicastHealthRow {
                virtualization_type: VpcVirtualizationType::EthernetVirtualizerWithNvue,
                managed_host_config: ManagedHostConfigInput::WithIpv6Loopback("2001:db8::1"),
            } => false,
            Ipv6UnicastHealthRow {
                virtualization_type: VpcVirtualizationType::Flat,
                managed_host_config: ManagedHostConfigInput::WithIpv6Loopback("2001:db8::1"),
            } => false,
        }
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_get_fabric_interfaces_data() {
    let fabric_interfaces_data = get_fabric_interfaces_data().await.unwrap();
    dbg!(fabric_interfaces_data.as_slice());
    // Under virtualization we probably can't make any assertions about
    // whether this list contains any interfaces, but uncommenting this
    // should pass on any Linux host with real hardware or a virtualized PCI
    // network interface.
    // assert!(fabric_interfaces_data.len() > 0);
}

#[test]
fn multiplane_delivery_preserves_optional_mode_without_attachments() {
    use prost::Message;
    for mode in [None, Some(true), Some(false)] {
        let response = ManagedHostNetworkConfigResponse {
            astra_config: Some(rpc::AstraConfig {
                astra_attachments: Vec::new(),
                is_attachment_config_present: Some(false),
                is_maintenance_config_present: Some(true),
                multiplane_interfaces: vec![rpc::AstraMultiplaneInterface {
                    logical_ifname: "eth_r2_p6".to_string(),
                    cfg_maintenance_mode: mode,
                    reference: Some("https://tickets.example.com/SPX-42".to_string()),
                    revision: "V2-T1791792000000000".to_string(),
                }],
            }),
            ..Default::default()
        };
        let received =
            ManagedHostNetworkConfigResponse::decode(response.encode_to_vec().as_slice()).unwrap();
        let configuration = received.astra_config.unwrap();
        assert!(configuration.astra_attachments.is_empty());
        assert_eq!(configuration.is_attachment_config_present, Some(false));
        assert_eq!(configuration.is_maintenance_config_present, Some(true));
        assert_eq!(
            configuration.multiplane_interfaces[0].cfg_maintenance_mode,
            mode
        );
        assert_eq!(
            configuration.multiplane_interfaces[0].logical_ifname,
            "eth_r2_p6"
        );
        assert_eq!(
            configuration.multiplane_interfaces[0].revision,
            "V2-T1791792000000000"
        );
        assert_eq!(
            configuration.multiplane_interfaces[0].reference.as_deref(),
            Some("https://tickets.example.com/SPX-42")
        );
    }
}

/// Reuses unchanged Admin HBN inputs across embedded Instance generation changes while withholding
/// obsolete or failed DHCP completions so later removal cannot reuse an old empty receipt.
/// Successful skips advance only the generation and retain applied UUID and NSG metadata.
#[test]
fn service_only_admin_acknowledgement_tracks_fetched_instance_network_generation() {
    let cases = [
        // Active services retain their applied UUIDs and NSGs when only the generation changes.
        ("active service interfaces", false),
        // Empty applied sets still need the current generation to distinguish later removal.
        ("empty service removal", true),
    ];
    for (scenario, remove_interfaces) in cases {
        // Vary the service set on secondary Admin; the fixture supplies fixed inventory and policy.
        let mut applied = comparison_service_network_config();
        applied.use_admin_network = true;
        applied.is_primary_dpu = false;
        applied.tenant_interfaces.clear();
        applied.instance_network_config_version.clear();
        applied.instance = Some(rpc::Instance {
            network_config_version: "V1-T1".to_string(), // Supply the service generation hidden by Admin mode.
            ..Default::default()
        });
        if remove_interfaces {
            applied.service_interfaces.clear();
        }
        let mut current = CurrentNetworkVersion::default();

        // Advance only the embedded generation and reorder the set without changing HBN inputs.
        let mut latest = applied.clone();
        latest
            .instance
            .as_mut()
            .expect("fixture has an Instance")
            .network_config_version = "V2-T2".to_string();
        latest.service_interfaces.reverse();

        // Finish the initial HBN apply after the newer response arrives, withholding its old receipt.
        assert!(
            !current.record_reconciled_version(
                &applied,
                Some(&latest),
                None,
                true,
                &Ok(true),
                &Ok(true),
            ),
            "{scenario}"
        );

        // The completed HBN inputs can be reused, but their cached receipt keeps the older generation.
        assert!(current.matches_versions_from(&latest, None), "{scenario}");
        let applied_report = current
            .service_vpc_network_observation
            .clone()
            .expect("applied service report");
        assert_eq!(
            applied_report.network_config_version.as_deref(),
            Some("V1-T1"),
            "{scenario}"
        );
        assert_eq!(
            applied_report.interfaces.len(),
            applied.service_interfaces.len(),
            "{scenario}"
        );

        // Fail DHCP after skipping unchanged HBN so the newer receipt remains unacknowledged.
        assert!(
            !current.record_reconciled_version(
                &latest,
                Some(&latest),
                None,
                false,
                &Ok(false),
                &Err(eyre::eyre!(
                    "injected DHCP submission failure after HBN skip"
                )),
            ),
            "{scenario}"
        );
        assert_eq!(
            current.service_vpc_network_observation.as_ref(),
            Some(&applied_report),
            "{scenario}"
        );

        // Accept successful current DHCP work without repeating HBN or rebuilding its service report.
        assert!(
            current.record_reconciled_version(
                &latest,
                Some(&latest),
                None,
                false,
                &Ok(false),
                &Ok(true),
            ),
            "{scenario}"
        );
        let mut status = rpc::DpuNetworkStatus::default();
        ack_network_config_update(
            &latest,
            None,
            current.service_vpc_network_observation.as_ref(),
            &mut status,
        );

        // Advance only the nested generation, retaining every applied UUID and NSG despite reordering.
        let mut expected_report = applied_report;
        expected_report.network_config_version = Some("V2-T2".to_string());
        assert!(
            status.instance_network_config_version.is_none(),
            "{scenario}"
        );
        assert_eq!(
            status.service_vpc_network_observation,
            Some(expected_report),
            "{scenario}"
        );
    }
}

/// Uses the explicit Tenant generation for service acknowledgement when embedded Instance metadata
/// differs, preventing newer metadata from standing in for the rendered network generation.
#[test]
fn service_network_acknowledgement_prefers_explicit_tenant_generation() {
    // Give the rendered Tenant response and embedded Instance independent network generations.
    let mut applied = comparison_service_network_config();
    applied.instance_network_config_version = "V2-T2".to_string();
    applied.instance = Some(rpc::Instance {
        network_config_version: "V3-T3".to_string(), // Metadata is newer than the rendered response.
        ..Default::default()
    });
    let mut current = CurrentNetworkVersion::default();
    current.update_from(&applied, None);

    // Build the successful acknowledgement through the main loop's network status builder.
    let mut status = rpc::DpuNetworkStatus::default();
    ack_network_config_update(
        &applied,
        None,
        current.service_vpc_network_observation.as_ref(),
        &mut status,
    );

    // Both network receipts must describe the explicit rendered generation rather than newer metadata.
    assert_eq!(
        status.instance_network_config_version.as_deref(),
        Some("V2-T2")
    );
    assert_eq!(
        status
            .service_vpc_network_observation
            .expect("successful service report")
            .network_config_version
            .as_deref(),
        Some("V2-T2")
    );
}
