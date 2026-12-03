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
use std::net::{IpAddr, Ipv6Addr};
use std::str::FromStr;
use std::time::Duration;

use db::TransactionVending as _;
use mac_address::MacAddress;
use model::allocation_type::AllocationType;
use rpc::forge::forge_server::Forge;

use crate::tests::common::api_fixtures::network_segment::create_network_segment;
use crate::tests::common::api_fixtures::{FIXTURE_DHCP_RELAY_ADDRESS, create_test_env};
use crate::tests::common::postgres::wait_for_blocked_query;
use crate::tests::common::rpc_builder::DhcpDiscovery;
use crate::tests::machine_dhcp::{
    RPC_MESSAGE_KIND_V6_INFO_REQUEST, RPC_MESSAGE_KIND_V6_SOLICIT, add_ipv6_prefix,
    dhcpv6_discovery, dhcpv6_discovery_with_desired_address, enable_slaac_eui64_inference,
    expected_slaac_address, interface_addresses_for_mac,
};

/// Verify one physical NIC retains one interface while gaining independent v4 and v6 leases.
///
/// Cross-family DHCP must merge identity without allowing either protocol to
/// return or overwrite the other family's address. A short BMC rotation lock
/// delays renewal and missing-family allocation without changing either result.
#[crate::sqlx_test]
async fn test_dhcp_v6_solicit_merges_with_ipv4_interface(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac = MacAddress::from_str("02:00:00:00:00:01").unwrap();

    // Make the segment dual-stack before first contact; legacy v4 must not
    // preallocate a v6 DHCP row.
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:2::/64", None).await?;

    // First create the legacy DHCPv4 interface and address.
    let v4_response = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
        .await?
        .into_inner();
    assert!(v4_response.address.parse::<IpAddr>()?.is_ipv4());
    assert_eq!(v4_response.prefix, "192.0.2.0/24");
    assert_eq!(
        v4_response.gateway.as_deref(),
        Some(FIXTURE_DHCP_RELAY_ADDRESS)
    );

    // Read persisted state after v4 first contact; only the v4 DHCP row should exist.
    let (interface_id, addresses) = interface_addresses_for_mac(&pool, mac).await?;
    assert_eq!(v4_response.machine_interface_id, Some(interface_id));
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].allocation_type, AllocationType::Dhcp);
    assert!(addresses[0].address.is_ipv4());

    let cases = [
        (
            "IPv4 renewal",
            DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request(),
            "UPDATE machine_interfaces SET last_dhcp",
        ),
        (
            "first IPv6 allocation",
            dhcpv6_discovery(mac, "2001:db8:2::1", RPC_MESSAGE_KIND_V6_SOLICIT),
            "SELECT segment_id FROM machine_interfaces",
        ),
    ];
    let mut responses = Vec::new();
    for (scenario, request, blocked_query) in cases {
        let mut rotation = pool.txn_begin().await?;
        let locked =
            db::machine_interface::find_by_mac_address_for_update(&mut rotation, mac).await?;
        assert_eq!(locked.len(), 1, "{scenario}");
        assert_eq!(locked[0].id, interface_id, "{scenario}");
        let rotation_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *rotation)
            .await?;

        let discovery = env.api.discover_dhcp(request);
        tokio::pin!(discovery);
        tokio::select! {
            result = &mut discovery => panic!("{scenario} bypassed the BMC interface lock: {result:?}"),
            _ = wait_for_blocked_query(&pool, rotation_pid, blocked_query) => {},
        }
        rotation.commit().await?;
        let response = tokio::time::timeout(Duration::from_secs(30), discovery)
            .await?
            .map_err(|error| format!("{scenario}: {error}"))?
            .into_inner();
        assert_eq!(
            response.machine_interface_id,
            Some(interface_id),
            "{scenario}"
        );
        responses.push(response);
    }
    let v4_renewal = &responses[0];
    assert_eq!(v4_renewal.address, v4_response.address);
    assert_eq!(v4_renewal.prefix, v4_response.prefix);
    assert_eq!(v4_renewal.fqdn, v4_response.fqdn);
    let v6_response = &responses[1];
    assert!(v6_response.address.parse::<IpAddr>()?.is_ipv6());
    assert_eq!(v6_response.prefix, "2001:db8:2::/64");
    assert!(v6_response.gateway.is_none());
    assert_eq!(
        v4_response.machine_interface_id,
        v6_response.machine_interface_id
    );

    // Verify persistence through a fresh DB read, not only the response values.
    let (_, addresses) = interface_addresses_for_mac(&pool, mac).await?;
    assert_eq!(addresses.len(), 2);
    assert!(addresses.iter().any(|address| {
        address.allocation_type == AllocationType::Dhcp
            && address.address.to_string() == v4_response.address
    }));
    assert!(addresses.iter().any(|address| {
        address.allocation_type == AllocationType::Dhcp
            && address.address.to_string() == v6_response.address
    }));

    Ok(())
}

/// Verify repeated information requests infer exactly one EUI-64 SLAAC address.
///
/// Options-only DHCPv6 observations may establish addressless identity, but
/// retrying them must not create duplicate address ownership. PXE must resolve
/// the same interface from its persisted SLAAC address without a DHCPv6 lease.
#[crate::sqlx_test]
async fn test_dhcp_v6_info_request_infers_one_slaac_eui64_address(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    // A universally administered MAC must set the U/L bit in its EUI-64 identifier.
    let mac = MacAddress::from_str("00:00:00:00:00:02").unwrap();
    let expected_address = IpAddr::V6(Ipv6Addr::from_str("2001:db8:3::200:ff:fe00:2").unwrap());

    // Seed exactly one IPv6 /64 on the admin segment and send an information-request.
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:3::/64", None).await?;
    enable_slaac_eui64_inference(&pool, env.admin_segment()).await?;
    let response = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:3::1",
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
        ))
        .await?
        .into_inner();
    assert_eq!(response.address, "");
    assert_eq!(response.prefix, "");
    assert!(response.gateway.is_none());
    assert_eq!(response.subdomain_id, Some(env.domain.into()));
    assert!(response.last_invalidation_time.is_some());

    // Read back the persisted address and confirm it is the EUI-64 SLAAC GUA.
    let interfaces = db::machine_interface::find_by_mac_address(&pool, mac).await?;
    assert_eq!(interfaces.len(), 1);
    assert_eq!(
        response.fqdn,
        format!("{}.dwrt1.com", interfaces[0].hostname)
    );
    let interface_id = interfaces[0].id;
    let addresses = db::machine_interface_address::find_for_interface(&pool, interface_id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].allocation_type, AllocationType::Slaac);
    assert_eq!(addresses[0].address, expected_address);

    // An existing SLAAC row must not turn a repeated observation into a lease.
    let repeated_response = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:3::1",
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
        ))
        .await?
        .into_inner();
    assert_eq!(repeated_response.address, "");
    assert_eq!(repeated_response.prefix, "");
    assert!(repeated_response.gateway.is_none());
    assert_eq!(repeated_response.machine_interface_id, Some(interface_id));

    // Reload after the repeat to prove the original address is unchanged.
    let mut txn = pool.txn_begin().await?;
    let addresses =
        db::machine_interface_address::find_for_interface(&mut txn, interface_id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].allocation_type, AllocationType::Slaac);
    assert_eq!(addresses[0].address, expected_address);

    // A per-interface marker distinguishes this interface from another known
    // interface's generic PXE script. An unknown source instead returns NotFound.
    let custom_pxe = format!("#!ipxe\necho SLAAC interface {interface_id}\n");
    db::machine_boot_override::create(&mut txn, interface_id, Some(custom_pxe.clone()), None)
        .await?;
    txn.commit().await?;

    // Supply the persisted address as `client_ip`, where HTTP supplies its TCP peer.
    let pxe = env
        .api
        .get_pxe_instructions(tonic::Request::new(rpc::forge::PxeInstructionRequest {
            arch: rpc::forge::MachineArchitecture::X86 as i32,
            client_ip: Some(addresses[0].address.to_string()),
            ..Default::default()
        }))
        .await?
        .into_inner();
    assert_eq!(pxe.pxe_script, custom_pxe);

    Ok(())
}

/// Verify a non-/64 IPv6 prefix remains options-only even when SLAAC inference is enabled.
///
/// The service supports the prefix for DHCPv6 routing, but must not synthesize
/// an invalid EUI-64 address or stateful lease from an information request.
#[crate::sqlx_test]
async fn test_dhcp_v6_info_request_with_non_64_prefix_returns_options_only(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac = MacAddress::from_str("02:00:00:00:00:0d").unwrap();

    let mut txn = pool.txn_begin().await?;
    db::retained_boot_interface::upsert(&mut txn, mac, "NIC.Integrated.1-1-1").await?;
    txn.commit().await?;

    // Seed a single IPv6 prefix that enables v6 but is not SLAAC-eligible.
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:f::/80", None).await?;
    enable_slaac_eui64_inference(&pool, env.admin_segment()).await?;
    let response = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:f::1",
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
        ))
        .await?
        .into_inner();
    assert_eq!(response.address, "");
    assert_eq!(response.prefix, "");
    assert!(response.gateway.is_none());
    assert_eq!(response.segment_id, Some(env.admin_segment()));
    assert_eq!(response.subdomain_id, Some(env.domain.into()));
    assert!(response.last_invalidation_time.is_some());

    // Verify the observation persisted the interface identity, but no address.
    let interfaces = db::machine_interface::find_by_mac_address(&pool, mac).await?;
    assert_eq!(interfaces.len(), 1);
    assert_eq!(response.machine_interface_id, Some(interfaces[0].id));
    assert_eq!(
        interfaces[0].boot_interface_id.as_deref(),
        Some("NIC.Integrated.1-1-1")
    );
    assert!(
        db::retained_boot_interface::find_by_mac(&pool, mac, None)
            .await?
            .is_none()
    );
    let addresses =
        db::machine_interface_address::find_for_interface(&pool, interfaces[0].id).await?;
    assert!(addresses.is_empty());

    Ok(())
}

/// Verify an information request cannot reuse a MAC already owned by another segment.
///
/// The cross-family identity guard must run before options delivery and leave
/// the existing IPv4 interface unchanged without creating partial v6 state.
#[crate::sqlx_test]
async fn test_dhcp_v6_info_request_on_non_reserved_segment_rejects_known_interface_on_other_segment(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac = MacAddress::from_str("02:00:00:00:00:17").unwrap();

    // Create an addressed v4 identity on another managed segment.
    let other_segment = create_network_segment(
        &env.api,
        "ADMIN_INFO_SRC",
        "192.0.41.0/24",
        "192.0.41.1",
        rpc::forge::NetworkSegmentType::Admin,
        None,
        true,
    )
    .await;
    let v4_response = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, "192.0.41.1").tonic_request())
        .await?
        .into_inner();
    let interface_id = v4_response
        .machine_interface_id
        .expect("DHCP response should include an interface id");
    let v4_address: IpAddr = v4_response.address.parse()?;

    // Request v6 options on the original admin segment; the wrong-segment MAC
    // must reject before options construction.
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:17::/64", None).await?;
    let status = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:17::1",
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
        ))
        .await
        .expect_err("wrong-segment known MAC should reject before options");
    assert_eq!(status.code(), tonic::Code::Internal);
    assert!(
        status
            .message()
            .contains("Network segment mismatch for existing MAC address")
    );

    // Verify the known interface stayed on its original segment with its v4 lease.
    let interface = db::machine_interface::find_one(&pool, interface_id).await?;
    assert_eq!(interface.segment_id, other_segment);
    let addresses = db::machine_interface_address::find_for_interface(&pool, interface_id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].address, v4_address);

    // Verify no second managed interface or SLAAC row was created.
    let interfaces = db::machine_interface::find_by_mac_address(&pool, mac).await?;
    assert_eq!(interfaces.len(), 1);

    Ok(())
}

/// Verify an existing stateful DHCPv6 lease suppresses later SLAAC inference.
///
/// One interface must not accumulate mixed DHCP and SLAAC allocation types for
/// the same address family when a client changes message style.
#[crate::sqlx_test]
async fn test_dhcp_v6_info_request_does_not_add_slaac_after_stateful(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac = MacAddress::from_str("02:00:00:00:00:05").unwrap();

    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:7::/64", None).await?;
    enable_slaac_eui64_inference(&pool, env.admin_segment()).await?;
    let response = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:7::1",
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await?
        .into_inner();
    let stateful_address: IpAddr = response.address.parse()?;

    let info_response = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:7::1",
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
        ))
        .await?
        .into_inner();

    // The second exchange must return options only, not the stateful record.
    assert_eq!(info_response.address, "");
    assert_eq!(info_response.prefix, "");
    assert!(info_response.gateway.is_none());
    assert_eq!(
        info_response.machine_interface_id,
        response.machine_interface_id
    );
    assert_eq!(info_response.segment_id, Some(env.admin_segment()));
    assert_eq!(info_response.subdomain_id, Some(env.domain.into()));
    assert_eq!(info_response.fqdn, response.fqdn);
    assert_eq!(info_response.mtu, response.mtu);
    assert_eq!(info_response.ntp_servers, response.ntp_servers);
    assert!(info_response.last_invalidation_time.is_some());

    // A fresh persistence read must still expose exactly the stateful lease.
    let (_, addresses) = interface_addresses_for_mac(&pool, mac).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].allocation_type, AllocationType::Dhcp);
    assert_eq!(addresses[0].address, stateful_address);

    Ok(())
}

/// Verify client-controlled IPv6 fields cannot redirect SLAAC ownership.
///
/// An information request must ignore an adversarial desired/relay address,
/// preserve the victim lease, and persist only the attacker's computed EUI-64.
#[crate::sqlx_test]
async fn test_dhcp_v6_info_request_ignores_adversarial_ipv6_address(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let victim_mac = MacAddress::from_str("02:00:00:00:00:06").unwrap();
    let attacker_mac = MacAddress::from_str("02:00:00:00:00:07").unwrap();

    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:8::/64", None).await?;
    enable_slaac_eui64_inference(&pool, env.admin_segment()).await?;
    let victim_response = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            victim_mac,
            "2001:db8:8::1",
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await?
        .into_inner();
    let victim_address: IpAddr = victim_response.address.parse()?;

    let response = env
        .api
        .discover_dhcp(dhcpv6_discovery_with_desired_address(
            attacker_mac,
            &victim_address.to_string(),
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
            victim_address,
        ))
        .await?
        .into_inner();
    assert_eq!(response.address, "");
    assert_eq!(response.prefix, "");

    // Verify the victim's stateful row was not disturbed.
    let (_, victim_addresses) = interface_addresses_for_mac(&pool, victim_mac).await?;
    assert_eq!(victim_addresses.len(), 1);
    assert_eq!(victim_addresses[0].allocation_type, AllocationType::Dhcp);
    assert_eq!(victim_addresses[0].address, victim_address);

    // Verify the attacker persisted only its server-computed SLAAC address.
    let (_, attacker_addresses) = interface_addresses_for_mac(&pool, attacker_mac).await?;
    assert_eq!(attacker_addresses.len(), 1);
    assert_eq!(attacker_addresses[0].allocation_type, AllocationType::Slaac);
    assert_eq!(
        attacker_addresses[0].address,
        expected_slaac_address("2001:db8:8::".parse()?, attacker_mac)
    );

    Ok(())
}

/// Exercise independent owners and retransmissions through the Core RPC and real allocator.
#[crate::sqlx_test]
async fn test_duid_lease_allocation(pool: sqlx::PgPool) -> Result<(), Box<dyn std::error::Error>> {
    use rpc::forge::dhcpv6_duid_lease_request::Operation;

    use crate::tests::common::api_fixtures::{
        TestEnvOverrides, create_test_env_with_overrides, get_config,
    };
    let mut config = get_config();
    assert!(config.dhcpv6_duid_lease_segments.is_empty());
    config.dhcpv6_duid_lease_segments.push("ADMIN".into());
    let env =
        create_test_env_with_overrides(pool.clone(), TestEnvOverrides::with_config(config)).await;
    let link = "2001:db8:ffff::1";
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:2::/120", Some(link)).await?;
    let client = |id, iaid| rpc::forge::Dhcpv6DuidLeaseRequest {
        duid: vec![0, 2, 0, 0, 0, 1, id],
        link_address: link.into(),
        iaid: Some(iaid),
        operation: Operation::Commit.into(),
    };

    let a = client(1, u32::MAX);
    let hold_expiry =
        || {
            sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(
        "SELECT duid_expires_at FROM machine_interface_addresses WHERE duid = $1 AND iaid = $2"
    ).bind(a.duid.clone()).bind(i64::from(u32::MAX)).fetch_one(&pool)
        };
    let with_operation = |operation: Operation| rpc::forge::Dhcpv6DuidLeaseRequest {
        operation: operation.into(),
        ..a.clone()
    };
    let before: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    let lookup = with_operation(Operation::Lookup);
    assert!(
        env.api
            .acquire_dhcpv6_duid_lease(tonic::Request::new(lookup.clone()))
            .await
            .is_err()
    );
    let offer = with_operation(Operation::Offer);
    env.api
        .acquire_dhcpv6_duid_lease(tonic::Request::new(offer.clone()))
        .await?;
    let offered = hold_expiry().await?;
    let after: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    let offer_hold = chrono::Duration::seconds(120);
    assert!((before + offer_hold..=after + offer_hold).contains(&offered));
    let (first, retry, second) = tokio::join!(
        env.api
            .acquire_dhcpv6_duid_lease(tonic::Request::new(a.clone())),
        env.api
            .acquire_dhcpv6_duid_lease(tonic::Request::new(a.clone())),
        env.api
            .acquire_dhcpv6_duid_lease(tonic::Request::new(client(2, u32::MAX)))
    );
    let first = first?.into_inner();
    let committed = hold_expiry().await?;
    let after: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    let commit_hold = chrono::Duration::seconds(7320);
    assert!((before + commit_hold..=after + commit_hold).contains(&committed));
    for request in [offer, lookup] {
        let existing = env
            .api
            .acquire_dhcpv6_duid_lease(tonic::Request::new(request))
            .await?
            .into_inner();
        assert_eq!(existing.address, first.address);
        assert_eq!(hold_expiry().await?, committed);
    }
    let second = second?.into_inner();
    assert_eq!(first.address, retry?.into_inner().address);
    assert_ne!(first.address, second.address);
    assert_eq!(first.prefix, "2001:db8:2::/120");
    assert!(first.machine_interface_id.is_none() && first.mac_address.is_empty());
    let other_ia = env
        .api
        .acquire_dhcpv6_duid_lease(tonic::Request::new(client(1, 0)))
        .await?
        .into_inner();
    assert_ne!(other_ia.address, first.address);

    assert!(db::instance_address::segment_has_allocations(&pool, &env.admin_segment()).await?);
    let disallowed = create_network_segment(
        &env.api,
        "OTHER",
        "192.0.40.0/24",
        "192.0.40.1",
        rpc::forge::NetworkSegmentType::Underlay,
        None,
        true,
    )
    .await;
    add_ipv6_prefix(&pool, disallowed, "2001:db8:40::/64", None).await?;
    let mut wrong_link = a.clone();
    wrong_link.link_address = "2001:db8:40::1".into();
    assert_eq!(
        env.api
            .acquire_dhcpv6_duid_lease(tonic::Request::new(wrong_link))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );

    let known = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            "02:00:00:00:00:50".parse()?,
            link,
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await?
        .into_inner();
    assert!(known.machine_interface_id.is_some());
    assert!(![&first.address, &second.address, &other_ia.address].contains(&&known.address));

    // The next allocation can reclaim an abandoned client's hold. The live
    // clients and the machine-interface allocation remain reserved.
    sqlx::query("UPDATE machine_interface_addresses SET duid_expires_at = now() WHERE duid = $1")
        .bind(&client(2, u32::MAX).duid)
        .execute(&pool)
        .await?;
    let next = env
        .api
        .acquire_dhcpv6_duid_lease(tonic::Request::new(client(3, 0)))
        .await?
        .into_inner();
    assert_eq!(next.address, second.address);
    // If the address becomes an SVI after the hold expires, the returning
    // client must pass allocation policy again, even with the same identity.
    sqlx::query("UPDATE machine_interface_addresses SET duid_expires_at = now() WHERE duid = $1")
        .bind(&client(3, 0).duid)
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE network_prefixes SET svi_ip = $1 WHERE segment_id = $2 AND family(prefix) = 6",
    )
    .bind(next.address.parse::<std::net::IpAddr>()?)
    .bind(env.admin_segment())
    .execute(&pool)
    .await?;
    let returning = env
        .api
        .acquire_dhcpv6_duid_lease(tonic::Request::new(client(3, 0)))
        .await?
        .into_inner();
    assert_ne!(returning.address, next.address);
    sqlx::query("UPDATE network_segments SET allocation_strategy = 'reserved' WHERE id = $1")
        .bind(env.admin_segment())
        .execute(&pool)
        .await?;
    let refused = env
        .api
        .acquire_dhcpv6_duid_lease(tonic::Request::new(a))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    sqlx::query("UPDATE network_segments SET allocation_strategy = 'dynamic', network_segment_type = 'host_inband' WHERE id = $1")
        .bind(env.admin_segment()).execute(&pool).await?;
    assert_eq!(
        env.api
            .acquire_dhcpv6_duid_lease(tonic::Request::new(client(4, 0)))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    Ok(())
}

#[crate::sqlx_test]
async fn test_duid_lease_preserves_the_relay_address(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::tests::common::api_fixtures::{
        TestEnvOverrides, create_test_env_with_overrides, get_config,
    };
    let mut config = get_config();
    config.dhcpv6_duid_lease_segments.push("ADMIN".into());
    let env =
        create_test_env_with_overrides(pool.clone(), TestEnvOverrides::with_config(config)).await;
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:2::/127", None).await?;
    let request = |relay: &str, iaid| {
        tonic::Request::new(rpc::forge::Dhcpv6DuidLeaseRequest {
            duid: vec![0, 2, 0, 0, 0, 1, 1],
            iaid: Some(iaid),
            link_address: relay.into(),
            operation: rpc::forge::dhcpv6_duid_lease_request::Operation::Commit.into(),
        })
    };
    let relay = "2001:db8:2::";
    let client = env
        .api
        .acquire_dhcpv6_duid_lease(request(relay, 0))
        .await?
        .into_inner()
        .address;
    assert_eq!(client, "2001:db8:2::1");
    assert_eq!(
        env.api
            .acquire_dhcpv6_duid_lease(request(relay, 1))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::ResourceExhausted
    );
    assert_eq!(
        env.api
            .acquire_dhcpv6_duid_lease(request(&client, 0))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    Ok(())
}
