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

use carbide_test_support::{Check, check_values};
use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
use carbide_uuid::network::NetworkSegmentId;
use model::allocation_type::AllocationType;
use model::expected_machine::{
    ExpectedInterface, ExpectedInterfaceIpAllocation, ExpectedInterfaceRole,
};
use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};
use model::machine_boot_interface::{InterfaceSelection, MachineBootInterfaceTarget};
use model::machine_interface::InterfaceType;
use model::network_prefix::NewNetworkPrefix;
use model::network_segment::{
    AllocationStrategy, NetworkSegmentControllerState, NetworkSegmentType, NewNetworkSegment,
};

use super::*;
use crate as db;
use crate::TransactionVending as _;
use crate::db_read::PgPoolReader;
use crate::test_support::postgres::wait_for_blocked_query;

#[test]
fn admin_lock_admission_permit_count_prefers_the_configuration() {
    check_values(
        [
            Check {
                scenario: "the configured value wins over the environment",
                input: (Some(32), Some("8")),
                expect: 32,
            },
            Check {
                scenario: "the environment applies when nothing is configured",
                input: (None, Some("8")),
                expect: 8,
            },
            Check {
                scenario: "an unparsable environment value falls back to the default",
                input: (None, Some("many")),
                expect: 16,
            },
            Check {
                scenario: "nothing set gives the default",
                input: (None, None),
                expect: 16,
            },
            Check {
                scenario: "zero from the environment would deadlock every gated flow and becomes one",
                input: (None, Some("0")),
                expect: 1,
            },
            Check {
                scenario: "a value above the ceiling from the environment is clamped",
                input: (None, Some("1000")),
                expect: 256,
            },
        ],
        |(configured, environment)| admin_lock_admission_permit_count(configured, environment),
    );
}

async fn create_static_assignments_segment(
    pool: &sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = pool.txn_begin().await?;
    db::network_segment::persist(
        NewNetworkSegment {
            id: uuid::Uuid::new_v4().into(),
            name: db::network_segment::STATIC_ASSIGNMENTS_SEGMENT_NAME.to_string(),
            subdomain_id: None,
            vpc_id: None,
            mtu: 1500,
            prefixes: vec![NewNetworkPrefix {
                prefix: "169.254.254.254/32".parse().unwrap(),
                gateway: None,
                dhcpv6_link_address: None,
                num_reserved: 1,
            }],
            vlan_id: None,
            vni: None,
            segment_type: NetworkSegmentType::Underlay,
            can_stretch: Some(false),
            allocation_strategy: AllocationStrategy::Reserved,
            infer_slaac_eui64_addresses: false,
        },
        txn.as_pgconn(),
        NetworkSegmentControllerState::Ready,
    )
    .await?;
    txn.commit().await?;

    Ok(())
}

async fn create_test_segment(
    pool: &sqlx::PgPool,
    name: &str,
) -> Result<NetworkSegmentId, Box<dyn std::error::Error>> {
    let segment_id = NetworkSegmentId::new();
    let mut txn = pool.txn_begin().await?;
    db::network_segment::persist(
        NewNetworkSegment {
            id: segment_id,
            name: name.to_string(),
            subdomain_id: None,
            vpc_id: None,
            mtu: 1500,
            prefixes: Vec::new(),
            vlan_id: None,
            vni: None,
            segment_type: NetworkSegmentType::HostInband,
            can_stretch: Some(false),
            allocation_strategy: AllocationStrategy::Reserved,
            infer_slaac_eui64_addresses: false,
        },
        txn.as_pgconn(),
        NetworkSegmentControllerState::Ready,
    )
    .await?;
    txn.commit().await?;

    Ok(segment_id)
}

async fn create_managed_segment(
    pool: &sqlx::PgPool,
    name: &str,
    prefix: &str,
    segment_type: NetworkSegmentType,
    allocation_strategy: AllocationStrategy,
) -> Result<NetworkSegmentId, Box<dyn std::error::Error>> {
    let definition = managed_segment(name, prefix, segment_type, allocation_strategy);
    let segment_id = definition.id;
    let mut txn = pool.txn_begin().await?;
    db::network_segment::persist(
        definition,
        txn.as_pgconn(),
        NetworkSegmentControllerState::Ready,
    )
    .await?;
    txn.commit().await?;

    Ok(segment_id)
}

/// Build an unpersisted segment so each case can customize its prefixes and allocation policy.
fn managed_segment(
    name: &str,
    prefix: &str,
    segment_type: NetworkSegmentType,
    allocation_strategy: AllocationStrategy,
) -> NewNetworkSegment {
    NewNetworkSegment {
        id: NetworkSegmentId::new(),
        name: name.to_string(),
        subdomain_id: None,
        vpc_id: None,
        mtu: 1500,
        prefixes: vec![NewNetworkPrefix {
            prefix: prefix.parse().unwrap(),
            gateway: None,
            dhcpv6_link_address: None,
            num_reserved: 0,
        }],
        vlan_id: None,
        vni: None,
        segment_type,
        can_stretch: Some(false),
        allocation_strategy,
        infer_slaac_eui64_addresses: false,
    }
}

/// Persist the DPU required for association and provide its host MAC through topology data.
async fn create_proactive_discovery_dpu(
    txn: &mut PgConnection,
    mac: MacAddress,
) -> Result<(MachineId, HardwareInfo), sqlx::Error> {
    let dpu_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x78; 32],
        MachineType::Dpu,
    );
    sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
        .bind(dpu_id)
        .execute(txn)
        .await?;
    let hardware_info = HardwareInfo {
        dpu_info: Some(model::hardware_info::DpuData {
            factory_mac_address: mac.to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    Ok((dpu_id, hardware_info))
}

/// Proactive discovery retains a Static reservation on any Reserved admin candidate,
/// not just the first.
/// A second row for that MAC is ambiguous and must not silently change DPU ownership.
#[crate::sqlx_test]
async fn proactive_admin_discovery_preserves_existing_mac_ownership(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    for (name, prefix) in [
        ("admin-a", "2001:db8:7178:a::/64"),
        ("admin-b", "2001:db8:7178:b::/64"),
    ] {
        create_managed_segment(
            &pool,
            name,
            prefix,
            NetworkSegmentType::Admin,
            AllocationStrategy::Reserved,
        )
        .await?;
    }
    let dpu_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x78; 32],
        MachineType::Dpu,
    );
    let host_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x79; 32],
        MachineType::Host,
    );
    let other_dpu_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x7a; 32],
        MachineType::Dpu,
    );
    let mac: MacAddress = "02:00:00:00:71:78".parse()?;
    let hardware_info = HardwareInfo {
        dpu_info: Some(model::hardware_info::DpuData {
            factory_mac_address: mac.to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut txn = pool.txn_begin().await?;
    for machine_id in [dpu_id, host_id, other_dpu_id] {
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(machine_id)
            .execute(&mut *txn)
            .await?;
    }
    let segments = db::network_segment::admin(&mut txn).await?;
    assert_eq!(segments.len(), 2);
    let reserved_address = segments[1].prefixes[0]
        .prefix
        .iter()
        .nth(10)
        .expect("the admin prefix has room for a static reservation");
    let original = create(
        &mut txn,
        &segments[1..],
        &mac,
        true,
        AddressSelectionStrategy::StaticAddress(reserved_address),
        None,
    )
    .await?;
    associate_interface_with_machine(
        &original.id,
        MachineInterfaceAssociation::Machine(host_id),
        &mut txn,
    )
    .await?;
    let discovered = create_host_machine_dpu_interface_proactively(
        &mut txn,
        Some(&hardware_info),
        &dpu_id,
        true,
        None,
        true,
    )
    .await?;
    txn.commit().await?;
    let mut txn = pool.txn_begin().await?;
    let persisted = find_one(&mut *txn, original.id).await?;
    assert_eq!(discovered.id, original.id);
    assert_eq!(persisted.segment_id, segments[1].id);
    assert_eq!(persisted.addresses, vec![reserved_address]);
    assert_eq!(persisted.machine_id, Some(host_id));
    assert_eq!(persisted.attached_dpu_machine_id, Some(dpu_id.try_into()?));
    let addresses =
        db::machine_interface_address::find_for_interface(&mut txn, original.id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].address, reserved_address);
    assert_eq!(addresses[0].allocation_type, AllocationType::Static);

    let duplicate = create_without_addresses(
        &mut txn,
        &segments[0],
        &mac,
        false,
        InterfaceType::Data,
        None,
    )
    .await?;
    let error = create_host_machine_dpu_interface_proactively(
        &mut txn,
        Some(&hardware_info),
        &other_dpu_id,
        true,
        None,
        true,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        DatabaseError::NetworkSegmentDuplicateMacAddress(address) if address == mac
    ));
    let original_after_rejection = find_one(&mut *txn, original.id).await?;
    assert_eq!(original_after_rejection.segment_id, persisted.segment_id);
    assert_eq!(original_after_rejection.addresses, persisted.addresses);
    assert_eq!(original_after_rejection.machine_id, persisted.machine_id);
    assert_eq!(
        original_after_rejection.attached_dpu_machine_id,
        persisted.attached_dpu_machine_id,
    );
    let duplicate = find_one(&mut *txn, duplicate.id).await?;
    assert!(duplicate.attached_dpu_machine_id.is_none());
    assert!(duplicate.addresses.is_empty());
    Ok(())
}

/// A known host MAC on another managed segment must not be adopted as a DPU admin link.
#[crate::sqlx_test]
async fn proactive_admin_discovery_rejects_foreign_managed_ownership(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_managed_segment(
        &pool,
        "admin",
        "2001:db8:7178:a::/64",
        NetworkSegmentType::Admin,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let foreign_segment_id = create_managed_segment(
        &pool,
        "foreign-underlay",
        "2001:db8:7178:b::/64",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let mac: MacAddress = "02:00:00:00:71:78".parse()?;
    let host_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x79; 32],
        MachineType::Host,
    );
    let original_dpu_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x7a; 32],
        MachineType::Dpu,
    );
    let mut txn = pool.txn_begin().await?;
    let (requesting_dpu_id, hardware_info) = create_proactive_discovery_dpu(&mut txn, mac).await?;
    for machine_id in [host_id, original_dpu_id] {
        sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
            .bind(machine_id)
            .execute(&mut *txn)
            .await?;
    }
    let foreign_segment = db::network_segment::find_by_name(&mut txn, "foreign-underlay").await?;
    let original = create(
        &mut txn,
        std::slice::from_ref(&foreign_segment),
        &mac,
        true,
        AddressSelectionStrategy::Automatic,
        None,
    )
    .await?;
    associate_interface_with_machine(
        &original.id,
        MachineInterfaceAssociation::Machine(host_id),
        &mut txn,
    )
    .await?;
    associate_interface_with_dpu_machine(&original.id, &original_dpu_id, &mut txn).await?;
    txn.commit().await?;

    let mut txn = pool.txn_begin().await?;
    let error = create_host_machine_dpu_interface_proactively(
        &mut txn,
        Some(&hardware_info),
        &requesting_dpu_id,
        true,
        None,
        true,
    )
    .await
    .expect_err("a known MAC on a foreign managed segment must reject discovery");
    assert!(matches!(error, DatabaseError::Internal { message, .. }
        if message.starts_with("Network segment mismatch for existing MAC address")));
    txn.commit().await?;

    let mut txn = pool.txn_begin().await?;
    let persisted = find_one(&mut *txn, original.id).await?;
    assert_eq!(persisted.segment_id, foreign_segment_id);
    assert_eq!(persisted.addresses, original.addresses);
    assert_eq!(persisted.machine_id, Some(host_id));
    assert_eq!(
        persisted.attached_dpu_machine_id,
        Some(original_dpu_id.try_into()?),
    );
    assert!(persisted.primary_interface);
    assert_eq!(find_by_mac_address(&mut *txn, mac).await?.len(), 1);
    txn.rollback().await?;
    Ok(())
}

/// Discovery filters unusable candidates before checking allocation policy, then retains
/// allocation fallback when the first eligible IPv6 segment has no free addresses.
#[crate::sqlx_test]
async fn proactive_admin_discovery_selects_eligible_segment(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    struct Case {
        name: &'static str,
        admin_fnn_enabled: bool,
        first_strategy: AllocationStrategy,
        first_num_reserved: i32,
        first_has_gatewayless_ipv4: bool,
        available_prefix: &'static str,
        available_gateway: Option<&'static str>,
    }
    let cases = [
        // Without FNN, an IPv6-only candidate cannot provide the host's admin configuration.
        Case {
            name: "non-FNN ignores an earlier Dynamic IPv6 segment",
            admin_fnn_enabled: false,
            first_strategy: AllocationStrategy::Dynamic,
            first_num_reserved: 0,
            first_has_gatewayless_ipv4: false,
            available_prefix: "192.0.2.0/24",
            available_gateway: Some("192.0.2.1"),
        },
        // An ineligible family must not veto the usable IPv4 pool through Reserved policy.
        Case {
            name: "non-FNN ignores an earlier Reserved IPv6 segment",
            admin_fnn_enabled: false,
            first_strategy: AllocationStrategy::Reserved,
            first_num_reserved: 0,
            first_has_gatewayless_ipv4: false,
            available_prefix: "192.0.2.0/24",
            available_gateway: Some("192.0.2.1"),
        },
        // Reserving every address forces the real allocator to try the next eligible pool.
        Case {
            name: "FNN falls back after IPv6 pool exhaustion",
            admin_fnn_enabled: true,
            first_strategy: AllocationStrategy::Dynamic,
            first_num_reserved: 2,
            first_has_gatewayless_ipv4: false,
            available_prefix: "2001:db8:7178:2::/126",
            available_gateway: None,
        },
        // A valid IPv6 prefix does not rescue its gatewayless IPv4 sibling; use the next pool.
        Case {
            name: "FNN skips a dual-stack segment without an IPv4 gateway",
            admin_fnn_enabled: true,
            first_strategy: AllocationStrategy::Dynamic,
            first_num_reserved: 0,
            first_has_gatewayless_ipv4: true,
            available_prefix: "2001:db8:7178:2::/126",
            available_gateway: None,
        },
    ];
    for case in cases {
        let mut txn = pool.txn_begin().await?;
        let mut first = managed_segment(
            "first-admin",
            "2001:db8:7178:1::/127",
            NetworkSegmentType::Admin,
            case.first_strategy,
        );
        // Admin candidates are ordered by UUID, so the unusable pool must be considered first.
        first.id = uuid::Uuid::from_u128(1).into();
        // The /127 contains two addresses; reserving both exercises actual pool exhaustion.
        first.prefixes[0].num_reserved = case.first_num_reserved;
        if case.first_has_gatewayless_ipv4 {
            first.prefixes.push(NewNetworkPrefix {
                prefix: "192.0.2.0/24".parse()?,
                gateway: None,
                dhcpv6_link_address: None,
                num_reserved: 0,
            });
        }
        let mut available = managed_segment(
            "available-admin",
            case.available_prefix,
            NetworkSegmentType::Admin,
            AllocationStrategy::Dynamic,
        );
        available.id = uuid::Uuid::from_u128(2).into();
        available.prefixes[0].gateway = case.available_gateway.map(str::parse).transpose()?;
        let available_id = available.id;
        for definition in [first, available] {
            db::network_segment::persist(
                definition,
                &mut txn,
                NetworkSegmentControllerState::Ready,
            )
            .await?;
        }
        let mac: MacAddress = "02:00:00:00:71:78".parse()?;
        let (dpu_id, hardware_info) = create_proactive_discovery_dpu(&mut txn, mac).await?;
        let discovered = create_host_machine_dpu_interface_proactively(
            &mut txn,
            Some(&hardware_info),
            &dpu_id,
            case.admin_fnn_enabled,
            None,
            true,
        )
        .await?;
        let persisted = find_one(&mut *txn, discovered.id).await?;
        assert_eq!(persisted.segment_id, available_id, "{}", case.name);
        assert_eq!(persisted.addresses.len(), 1, "{}", case.name);
        let available_prefix: ipnetwork::IpNetwork = case.available_prefix.parse()?;
        assert!(
            available_prefix.contains(persisted.addresses[0]),
            "{}",
            case.name
        );
        assert_eq!(
            persisted.attached_dpu_machine_id,
            Some(dpu_id.try_into()?),
            "{}",
            case.name,
        );
        txn.rollback().await?;
    }
    Ok(())
}

/// An IPv6 prefix must not make a dual-stack segment without an IPv4 gateway eligible.
#[crate::sqlx_test]
async fn proactive_admin_discovery_requires_gateway_for_ipv4_prefix(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = pool.txn_begin().await?;
    let mut definition = managed_segment(
        "gatewayless-dual-stack-admin",
        "2001:db8:7178::/64",
        NetworkSegmentType::Admin,
        AllocationStrategy::Dynamic,
    );
    definition.prefixes.push(NewNetworkPrefix {
        prefix: "192.0.2.0/24".parse()?,
        gateway: None,
        dhcpv6_link_address: None,
        num_reserved: 0,
    });
    db::network_segment::persist(definition, &mut txn, NetworkSegmentControllerState::Ready)
        .await?;
    let mac: MacAddress = "02:00:00:00:71:78".parse()?;
    let (dpu_id, hardware_info) = create_proactive_discovery_dpu(&mut txn, mac).await?;
    let error = create_host_machine_dpu_interface_proactively(
        &mut txn,
        Some(&hardware_info),
        &dpu_id,
        true,
        None,
        true,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, DatabaseError::AdminNetworkNotConfigured));
    assert!(find_by_mac_address(&mut *txn, mac).await?.is_empty());
    Ok(())
}

/// A topology MAC alone is not a reservation, even when another candidate has a Dynamic pool.
#[crate::sqlx_test]
async fn proactive_admin_discovery_rejects_unreserved_mac(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    for (name, include_dynamic) in [
        // A sole Reserved segment cannot allocate from its pool for an unknown MAC.
        ("only Reserved candidate", false),
        // Check every candidate before allocation, including Reserved entries after a free pool.
        ("Dynamic candidate precedes Reserved candidate", true),
    ] {
        let mut txn = pool.txn_begin().await?;
        let mut reserved = managed_segment(
            "reserved-admin",
            "2001:db8:7178::/64",
            NetworkSegmentType::Admin,
            AllocationStrategy::Reserved,
        );
        reserved.id = uuid::Uuid::from_u128(2).into();
        db::network_segment::persist(reserved, &mut txn, NetworkSegmentControllerState::Ready)
            .await?;
        if include_dynamic {
            let mut dynamic = managed_segment(
                "dynamic-admin",
                "2001:db8:7178:1::/64",
                NetworkSegmentType::Admin,
                AllocationStrategy::Dynamic,
            );
            // UUID ordering puts the usable Dynamic pool before the reservation requirement.
            dynamic.id = uuid::Uuid::from_u128(1).into();
            db::network_segment::persist(dynamic, &mut txn, NetworkSegmentControllerState::Ready)
                .await?;
        }
        let mac: MacAddress = "02:00:00:00:71:78".parse()?;
        let (dpu_id, hardware_info) = create_proactive_discovery_dpu(&mut txn, mac).await?;
        let error = create_host_machine_dpu_interface_proactively(
            &mut txn,
            Some(&hardware_info),
            &dpu_id,
            true,
            None,
            true,
        )
        .await
        .expect_err(name);
        let expected_message = format!(
            "segment reserved-admin configured for static DHCP leases only; no static reservation for MAC {mac}",
        );
        assert!(
            matches!(error, DatabaseError::Internal { message, .. } if message == expected_message),
            "{name}",
        );
        assert!(
            find_by_mac_address(&mut *txn, mac).await?.is_empty(),
            "{name}"
        );
        txn.rollback().await?;
    }
    Ok(())
}

#[crate::sqlx_test]
async fn reconcile_interface_segment_preserves_static_assignment_lookup_failure(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    create_test_segment(&pool, "reconciliation-candidate").await?;
    let mut setup = pool.txn_begin().await?;
    let static_segment = db::network_segment::static_assignments(&mut setup).await?;
    let candidate =
        db::network_segment::find_by_name(&mut setup, "reconciliation-candidate").await?;
    let original = create_without_addresses(
        &mut setup,
        &static_segment,
        &"02:00:00:00:79:68".parse()?,
        true,
        InterfaceType::Data,
        None,
    )
    .await?;
    setup.commit().await?;

    sqlx::query("UPDATE network_segments SET allocation_strategy = 'unsupported' WHERE id = $1")
        .bind(static_segment.id)
        .execute(&pool)
        .await?;

    let mut txn = pool.txn_begin().await?;
    let mut existing_interface = original.clone();
    let error =
        reconcile_interface_segment_candidates(&mut txn, &mut existing_interface, &[candidate])
            .await
            .expect_err("a failed anchor lookup must stop segment reconciliation");
    let DatabaseError::Sqlx(annotated) = &error else {
        panic!("expected Sqlx, got {error:?}");
    };
    let sqlx::Error::ColumnDecode { index, source } = &annotated.source else {
        panic!("expected ColumnDecode, got {error:?}");
    };
    assert_eq!(index, "\"allocation_strategy\"");
    assert!(source.to_string().contains("unsupported"), "{source:?}");

    // Read before committing to prove the decode failure did not abort the transaction.
    let pending = find_one(&mut *txn, original.id).await?;
    txn.commit().await?;
    let persisted = find_one(&pool, original.id).await?;
    for (source, interface) in [
        ("in-memory", existing_interface),
        ("pending", pending),
        ("persisted", persisted),
    ] {
        assert_eq!(interface.segment_id, original.segment_id, "{source}");
        assert_eq!(interface.domain_id, original.domain_id, "{source}");
        assert_eq!(interface.hostname, original.hostname, "{source}");
        assert_eq!(interface.addresses, original.addresses, "{source}");
    }
    Ok(())
}

// The DHCP handler normally rejects an unknown DHCPv6 relay before this
// helper runs, so exercise the helper's own guard directly.
#[crate::sqlx_test]
async fn observed_dhcp_unknown_relay_is_failed_precondition(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = pool.txn_begin().await?;
    let error = find_or_create_observed_machine_interface(
        txn.as_pgconn(),
        None,
        "02:00:00:00:71:04".parse()?,
        &["2001:db8:dead::1".parse()?],
        None,
        None,
        None,
    )
    .await
    .expect_err("an unknown relay should not create an observed interface");

    assert!(
        matches!(
            &error,
            DatabaseError::FailedPrecondition(message)
                if message.starts_with("No network segment defined for relay addresses")
        ),
        "{error:?}"
    );

    Ok(())
}

#[crate::sqlx_test]
async fn observed_dhcp_rechecks_static_assignment_before_moving_segment(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    let relay_segment_id = create_managed_segment(
        &pool,
        "observed-dhcp-static-race",
        "2001:db8:6311::/64",
        NetworkSegmentType::HostInband,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let relay: IpAddr = "2001:db8:6311::1".parse()?;
    let mut setup = pool.txn_begin().await?;
    let static_domain =
        db::dns::domain::persist(model::dns::NewDomain::new("static.example.com"), &mut setup)
            .await?;
    let relay_domain =
        db::dns::domain::persist(model::dns::NewDomain::new("relay.example.com"), &mut setup)
            .await?;
    let mut static_segment = db::network_segment::static_assignments(&mut setup).await?;
    for (segment_id, domain_id) in [
        (static_segment.id, static_domain.id),
        (relay_segment_id, relay_domain.id),
    ] {
        sqlx::query("UPDATE network_segments SET subdomain_id = $1 WHERE id = $2")
            .bind(domain_id)
            .bind(segment_id)
            .execute(&mut *setup)
            .await?;
    }
    static_segment.config.subdomain_id = Some(static_domain.id);
    setup.commit().await?;

    let mac_address = "02:00:00:00:63:11".parse()?;
    let assigned_address: IpAddr = "2001:db8:6312::42".parse()?;
    let mut setup = pool.txn_begin().await?;
    let interface = create_without_addresses(
        &mut setup,
        &static_segment,
        &mac_address,
        true,
        InterfaceType::Data,
        None,
    )
    .await?;
    assert!(interface.addresses.is_empty());
    setup.commit().await?;

    let mut assigning = pool.txn_begin().await?;
    lock_for_address_assignment(&mut assigning, interface.id).await?;
    let assigning_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *assigning)
        .await?;
    let mut observing = pool.txn_begin().await?;
    let observing_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *observing)
        .await?;

    // INFORMATION-REQUEST uses this entry point without allocating an
    // address. Its initial snapshot can precede an operator assignment.
    let observe = async {
        let observed = find_or_create_observed_machine_interface(
            &mut observing,
            None,
            mac_address,
            &[relay],
            None,
            None,
            None,
        )
        .await?;
        observing.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(observed)
    };
    let assign = async {
        // Both a locking read and a segment UPDATE wait for the interface row
        // lock. Keep it until DHCP is blocked, proving its initial snapshot
        // was read before we assign the address.
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT $1 = ANY(pg_blocking_pids($2))")
                .bind(assigning_pid)
                .bind(observing_pid)
                .fetch_one(&pool)
                .await?;
            if blocked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let result = db::machine_interface_address::assign_static(
            &mut assigning,
            interface.id,
            assigned_address,
        )
        .await?;
        assert_eq!(result, model::allocation_type::AssignStaticResult::Assigned);
        sync_hostname_after_address_assignment(
            &mut assigning,
            interface.id,
            Some(static_domain.id),
        )
        .await?;
        assigning.commit().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let (observed, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::try_join!(observe, assign)
    })
    .await??;

    let mut connection = pool.acquire().await?;
    let persisted = find_one(&mut *connection, interface.id).await?;
    for (label, snapshot) in [("persisted", &persisted), ("observed", &observed)] {
        assert_eq!(snapshot.segment_id, static_segment.id, "{label} segment");
        assert_eq!(snapshot.domain_id, Some(static_domain.id), "{label} domain");
        assert_eq!(
            snapshot.addresses,
            vec![assigned_address],
            "{label} addresses"
        );
    }
    let addresses =
        db::machine_interface_address::find_for_interface(&mut *connection, interface.id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].allocation_type, AllocationType::Static);
    Ok(())
}

#[crate::sqlx_test]
async fn discovery_lookup_rechecks_address_after_assignment(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_managed_segment(
        &pool,
        "discovery-static-race",
        "192.0.2.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let mac: MacAddress = "02:00:00:00:53:9a".parse()?;
    let original_address: IpAddr = "192.0.2.98".parse()?;
    let replacement_address: IpAddr = "192.0.2.99".parse()?;
    let mut setup = pool.txn_begin().await?;
    preallocate_machine_interface(&mut setup, mac, original_address, None).await?;
    let interface_id = find_by_mac_address(&mut *setup, mac).await?[0].id;
    setup.commit().await?;

    let mut holder = pool.txn_begin().await?;
    lock_for_address_assignment(&mut holder, interface_id).await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let mut waiter = pool.txn_begin().await?;
    let waiter_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *waiter)
        .await?;

    let lookup = async {
        let result = find_optional_for_update_by_ip(&mut waiter, original_address).await?;
        waiter.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(result)
    };
    let replace = async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT $1 = ANY(pg_blocking_pids($2))")
                .bind(holder_pid)
                .bind(waiter_pid)
                .fetch_one(&pool)
                .await?;
            if blocked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let result = db::machine_interface_address::assign_static(
            &mut holder,
            interface_id,
            replacement_address,
        )
        .await?;
        holder.commit().await?;
        Ok::<_, Box<dyn std::error::Error>>(result)
    };
    let (lookup, replacement) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(lookup, replace)
    })
    .await?;
    assert_eq!(
        replacement?,
        model::allocation_type::AssignStaticResult::ReplacedStatic
    );
    assert!(
        lookup?.is_none(),
        "discovery must not accept an address replaced while it waited"
    );

    let mut connection = pool.acquire().await?;
    let addresses =
        db::machine_interface_address::find_for_interface(&mut *connection, interface_id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].address, replacement_address);
    assert_eq!(addresses[0].allocation_type, AllocationType::Static);
    Ok(())
}

#[crate::sqlx_test]
async fn dhcp_creation_rejects_a_segment_selected_after_locking(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_id = create_managed_segment(
        &pool,
        "new-dhcp-candidate",
        "2001:db8:5398::/64",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let mac_address: MacAddress = "02:00:00:00:53:99".parse()?;
    let mut txn = pool.txn_begin().await?;

    // The caller's earlier routing lookup did not include this segment.
    // Reject before creation rather than add an allocator lock after writes.
    let error = find_or_create_machine_interface_for_family(
        &mut txn,
        None,
        mac_address,
        &["2001:db8:5398::1".parse()?],
        FindOrCreateMachineInterfaceOptions {
            expected_interface: None,
            is_primary: None,
            retained_window: None,
        },
        IpAddressFamily::Ipv6,
        &[],
    )
    .await
    .expect_err("an unlocked allocation candidate must be rejected");
    assert!(
        matches!(error, DatabaseError::FailedPrecondition(ref message)
        if message.contains(&segment_id.to_string())),
        "unexpected allocation error: {error:?}"
    );
    assert!(
        find_by_mac_address(&mut *txn, mac_address)
            .await?
            .is_empty()
    );
    txn.commit().await?;
    Ok(())
}

#[crate::sqlx_test]
async fn find_by_machine_id_for_update_locks_non_bmc_interfaces_in_id_order(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_id = create_test_segment(&pool, "host-interface-locks").await?;
    let machine_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x45; 32],
        MachineType::Host,
    );
    let first_interface_id = MachineInterfaceId::new();
    let second_interface_id = first_interface_id.offset(1);
    let bmc_interface_id = first_interface_id.offset(2);

    let mut setup_txn = pool.txn_begin().await?;
    sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
        .bind(machine_id)
        .execute(setup_txn.as_mut())
        .await?;
    let query = r#"
        INSERT INTO machine_interfaces (
            id,
            machine_id,
            segment_id,
            mac_address,
            primary_interface,
            hostname,
            association_type,
            interface_type
        )
        VALUES
            ($1, $3, $4, '7A:7B:7C:7D:7E:53', false, 'second', 'Machine', 'Data'),
            ($2, $3, $4, '7A:7B:7C:7D:7E:52', false, 'first', 'Machine', 'Data'),
            ($5, $3, $4, '7A:7B:7C:7D:7E:54', false, 'bmc', 'Machine', 'Bmc')
    "#;
    sqlx::query(query)
        .bind(second_interface_id)
        .bind(first_interface_id)
        .bind(machine_id)
        .bind(segment_id)
        .bind(bmc_interface_id)
        .execute(setup_txn.as_mut())
        .await?;
    setup_txn.commit().await?;

    let mut lock_txn = pool.txn_begin().await?;
    let interfaces = find_by_machine_id_for_update(lock_txn.as_mut(), &machine_id).await?;
    assert_eq!(
        interfaces
            .iter()
            .map(|interface| interface.id)
            .collect::<Vec<_>>(),
        vec![first_interface_id, second_interface_id],
    );

    let mut bmc_writer = pool.txn_begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '100ms'")
        .execute(bmc_writer.as_mut())
        .await?;
    sqlx::query("UPDATE machine_interfaces SET hostname = hostname WHERE id = $1")
        .bind(bmc_interface_id)
        .execute(bmc_writer.as_mut())
        .await?;
    bmc_writer.commit().await?;

    let mut host_writer = pool.txn_begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '100ms'")
        .execute(host_writer.as_mut())
        .await?;
    let error = sqlx::query("UPDATE machine_interfaces SET hostname = hostname WHERE id = $1")
        .bind(first_interface_id)
        .execute(host_writer.as_mut())
        .await
        .expect_err("a concurrent host-interface writer must wait for the row lock");
    assert_eq!(
        error
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .as_deref(),
        Some("55P03"),
    );
    host_writer.rollback().await?;
    lock_txn.rollback().await?;

    Ok(())
}

/// Site Explorer calls `set_boot_interface_id` for every host NIC on every
/// pass, inside one transaction, and the id is almost always the one the row
/// already holds. An unchanged id must not write or lock the row.
#[crate::sqlx_test]
async fn set_boot_interface_id_leaves_unchanged_row_unlocked(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    const BOOT_INTERFACE_ID: &str = "NIC.Slot.1-1";

    let segment_id = create_test_segment(&pool, "boot-id-lock-segment").await?;
    let mac: MacAddress = "7A:7B:7C:7D:7E:51".parse()?;
    let interface_id = MachineInterfaceId::new();

    let mut setup_txn = pool.txn_begin().await?;
    sqlx::query(
        "INSERT INTO machine_interfaces
            (id, segment_id, mac_address, primary_interface, hostname, boot_interface_id)
         VALUES ($1, $2, $3, false, 'boot-lock', $4)",
    )
    .bind(interface_id)
    .bind(segment_id)
    .bind(mac)
    .bind(BOOT_INTERFACE_ID)
    .execute(setup_txn.as_mut())
    .await?;
    setup_txn.commit().await?;

    let mut explorer_txn = pool.txn_begin().await?;
    // Same id as the stored row: the update must not lock it.
    set_boot_interface_id(mac, BOOT_INTERFACE_ID, explorer_txn.as_mut()).await?;

    let mut dhcp_txn = pool.txn_begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '100ms'")
        .execute(dhcp_txn.as_mut())
        .await?;
    // DHCP discovery on the same row must not wait.
    update_last_dhcp(dhcp_txn.as_mut(), interface_id, None).await?;
    dhcp_txn.commit().await?;

    let last_dhcp: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT last_dhcp FROM machine_interfaces WHERE id = $1")
            .bind(interface_id)
            .fetch_one(&pool)
            .await?;
    assert!(
        last_dhcp.is_some(),
        "the DHCP discovery stamp must be stored"
    );

    explorer_txn.rollback().await?;
    Ok(())
}

#[crate::sqlx_test]
async fn reported_last_dhcp_accepts_missing_interface(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let interface_id = MachineInterfaceId::new();
    let mut txn = pool.txn_begin().await?;
    update_reported_last_dhcp(txn.as_mut(), interface_id, Utc::now()).await?;
    txn.commit().await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM machine_interfaces WHERE id = $1")
        .bind(interface_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(count, 0, "a stale interface ID must remain absent");
    Ok(())
}

/// An equal report must leave the interface available to DHCP discovery while
/// the report transaction remains open.
#[crate::sqlx_test]
async fn reported_last_dhcp_leaves_unchanged_row_unlocked(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_id = create_test_segment(&pool, "reported-dhcp-lock-segment").await?;
    let interface_id = MachineInterfaceId::new();
    // PostgreSQL stores .123457; only a comparison of the rounded values
    // recognizes this repeated observation and skips the write.
    let timestamp: DateTime<Utc> = "2026-12-01T00:00:00.123456789Z".parse()?;
    let mut setup_txn = pool.txn_begin().await?;
    sqlx::query(
        "INSERT INTO machine_interfaces
            (id, segment_id, mac_address, primary_interface, hostname, last_dhcp)
         VALUES ($1, $2, '7a:7b:7c:7d:7e:52', false, 'reported-dhcp-lock', $3::TIMESTAMPTZ)",
    )
    .bind(interface_id)
    .bind(segment_id)
    .bind(timestamp.to_rfc3339())
    .execute(setup_txn.as_mut())
    .await?;
    setup_txn.commit().await?;

    let mut report_txn = pool.txn_begin().await?;
    update_reported_last_dhcp(report_txn.as_mut(), interface_id, timestamp).await?;

    let mut dhcp_txn = pool.txn_begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '100ms'")
        .execute(dhcp_txn.as_mut())
        .await?;
    let renewed_at = timestamp + chrono::Duration::seconds(1);
    update_last_dhcp(dhcp_txn.as_mut(), interface_id, Some(renewed_at))
        .await
        .expect("DHCP discovery must not wait for an equal report");
    dhcp_txn.commit().await?;
    report_txn.commit().await?;

    let stored: DateTime<Utc> =
        sqlx::query_scalar("SELECT last_dhcp FROM machine_interfaces WHERE id = $1")
            .bind(interface_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored,
        "2026-12-01T00:00:01.123457Z".parse::<DateTime<Utc>>()?
    );
    Ok(())
}

/// A MAC identifies one physical interface even when stale or transitional
/// rows represent it on more than one segment. Site Explorer learns one
/// vendor-native Redfish id for that interface, so `set_boot_interface_id`
/// updates every row for the MAC rather than whichever segment happened to
/// report first.
#[crate::sqlx_test]
async fn set_boot_interface_id_updates_every_segment_row_for_mac(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_a = create_test_segment(&pool, "boot-id-segment-a").await?;
    let segment_b = create_test_segment(&pool, "boot-id-segment-b").await?;
    let boot_mac: MacAddress = "7A:7B:7C:7D:7E:41".parse()?;
    let other_mac: MacAddress = "7A:7B:7C:7D:7E:42".parse()?;

    let mut txn = pool.txn_begin().await?;
    let query = "
INSERT INTO machine_interfaces
    (segment_id, mac_address, primary_interface, hostname)
VALUES
    ($1, $2, false, 'boot-a'),
    ($3, $2, false, 'boot-b'),
    ($1, $4, false, 'other')";
    sqlx::query(query)
        .bind(segment_a)
        .bind(boot_mac)
        .bind(segment_b)
        .bind(other_mac)
        .execute(txn.as_pgconn())
        .await?;

    set_boot_interface_id(boot_mac, "NIC.Slot.7-1-1", txn.as_pgconn()).await?;

    let boot_ids: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT boot_interface_id FROM machine_interfaces WHERE mac_address=$1 ORDER BY hostname",
    )
    .bind(boot_mac)
    .fetch_all(txn.as_pgconn())
    .await?;
    let other_id: Option<String> =
        sqlx::query_scalar("SELECT boot_interface_id FROM machine_interfaces WHERE mac_address=$1")
            .bind(other_mac)
            .fetch_one(txn.as_pgconn())
            .await?;

    assert_eq!(
        boot_ids,
        vec![
            Some("NIC.Slot.7-1-1".to_string()),
            Some("NIC.Slot.7-1-1".to_string())
        ]
    );
    assert_eq!(other_id, None, "a different MAC must remain unchanged");

    Ok(())
}

/// Verify `preallocate_machine_interface` is idempotent.
/// AddExpectedMachine, expected_machines.json, and the DHCP discover() flow can
/// all fire against the same (ip, mac) pair, including after state has already
/// converged, which is both on purpose and to help flexibly adjust where we
/// find these calls fit best.
///
/// A repeat call must be Ok without changing rows.
#[crate::sqlx_test]
async fn test_preallocate_machine_interface_is_idempotent(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    let mac: MacAddress = "7A:7B:7C:7D:7E:31".parse().unwrap();
    let ip: std::net::IpAddr = "192.0.2.241".parse().unwrap();

    let mut txn = pool.txn_begin().await?;
    preallocate_machine_interface(txn.as_pgconn(), mac, ip, None).await?;
    txn.commit().await?;

    let mut txn = pool.txn_begin().await?;
    preallocate_machine_interface(txn.as_pgconn(), mac, ip, None).await?;
    let interfaces = find_by_mac_address(&mut txn, mac).await?;
    txn.commit().await?;

    assert_eq!(
        interfaces.len(),
        1,
        "second preallocate should be a no-op, not create a duplicate row"
    );
    assert!(
        interfaces[0].addresses.contains(&ip),
        "interface should still carry the static IP"
    );

    Ok(())
}

/// Legacy installations can have an external static reservation on an
/// ordinary segment without the newer static-assignments anchor. Reapplying
/// that exact reservation remains an idempotent no-op.
#[crate::sqlx_test]
async fn test_preallocate_machine_interface_is_idempotent_without_static_assignments(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_id = create_test_segment(&pool, "legacy-external-static").await?;
    let mac: MacAddress = "7A:7B:7C:7D:7E:30".parse()?;
    let ip: IpAddr = "203.0.113.230".parse()?;

    let mut txn = pool.txn_begin().await?;
    let interface_id: MachineInterfaceId = sqlx::query_scalar(
        "INSERT INTO machine_interfaces
            (segment_id, mac_address, primary_interface, hostname)
         VALUES ($1, $2, true, 'legacy-external-static')
         RETURNING id",
    )
    .bind(segment_id)
    .bind(mac)
    .fetch_one(txn.as_pgconn())
    .await?;
    crate::machine_interface_address::insert(
        txn.as_pgconn(),
        interface_id,
        ip,
        AllocationType::Static,
    )
    .await?;

    preallocate_machine_interface(txn.as_pgconn(), mac, ip, None).await?;
    let legacy_expected_interface = ExpectedInterface {
        mac_address: Some(mac),
        fixed_ip: Some(ip),
        ..Default::default()
    };
    preallocate_expected_machine_interface(txn.as_pgconn(), &legacy_expected_interface, None, None)
        .await?;

    // An explicit policy requires a managed prefix even when the exact
    // external reservation already exists. Resolve it before the idempotent
    // `(MAC, IP)` path can return success.
    let explicit_expected_interface = ExpectedInterface {
        ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
        ..legacy_expected_interface
    };
    let error = preallocate_expected_machine_interface(
        txn.as_pgconn(),
        &explicit_expected_interface,
        Some(mac),
        None,
    )
    .await
    .expect_err("an explicit fixed policy should require a managed prefix");
    assert!(matches!(error, DatabaseError::InvalidArgument(_)));

    let interfaces = find_by_mac_address(txn.as_pgconn(), mac).await?;
    txn.commit().await?;

    assert_eq!(interfaces.len(), 1);
    assert_eq!(interfaces[0].segment_id, segment_id);
    assert_eq!(interfaces[0].addresses, vec![ip]);

    Ok(())
}

#[crate::sqlx_test]
async fn test_expected_declaration_does_not_reclassify_attached_dpu_interface(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_name = "attached-dpu-interface";
    create_managed_segment(
        &pool,
        segment_name,
        "192.0.2.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let dpu_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x43; 32],
        MachineType::Dpu,
    );
    let mac: MacAddress = "7A:7B:7C:7D:7E:2F".parse()?;
    let relay: IpAddr = "192.0.2.1".parse()?;

    let mut txn = pool.txn_begin().await?;
    sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
        .bind(dpu_id)
        .execute(txn.as_pgconn())
        .await?;
    let segment = db::network_segment::find_by_name(txn.as_pgconn(), segment_name).await?;
    let interface = create_without_addresses(
        txn.as_pgconn(),
        &segment,
        &mac,
        true,
        InterfaceType::Data,
        None,
    )
    .await?;
    associate_interface_with_dpu_machine(&interface.id, &dpu_id, txn.as_pgconn()).await?;

    let expected_interface = ExpectedInterface {
        mac_address: Some(mac),
        role: ExpectedInterfaceRole::DpuBmc,
        ..Default::default()
    };
    let reconciled = find_or_create_machine_interface(
        txn.as_pgconn(),
        None,
        mac,
        &[relay],
        Some(expected_interface),
        Some(false),
        None,
    )
    .await?;
    txn.commit().await?;

    assert_eq!(reconciled.attached_dpu_machine_id, Some(dpu_id.try_into()?));
    assert_eq!(reconciled.interface_type, InterfaceType::Data);
    assert!(reconciled.primary_interface);

    Ok(())
}

/// An association that commits after DHCP reads an interface must still win
/// over ExpectedMachine settings derived from that stale snapshot.
#[crate::sqlx_test]
async fn test_expected_interface_settings_do_not_overwrite_concurrent_dpu_association(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_name = "concurrently-attached-dpu-interface";
    create_managed_segment(
        &pool,
        segment_name,
        "198.51.100.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let dpu_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x44; 32],
        MachineType::Dpu,
    );
    let mac: MacAddress = "7A:7B:7C:7D:7E:2E".parse()?;

    let mut setup_txn = pool.txn_begin().await?;
    sqlx::query("INSERT INTO machines (id, dpf) VALUES ($1, '{}'::jsonb)")
        .bind(dpu_id)
        .execute(setup_txn.as_pgconn())
        .await?;
    let segment = db::network_segment::find_by_name(setup_txn.as_pgconn(), segment_name).await?;
    let interface = create_without_addresses(
        setup_txn.as_pgconn(),
        &segment,
        &mac,
        true,
        InterfaceType::Data,
        None,
    )
    .await?;
    setup_txn.commit().await?;

    let mut snapshot_txn = pool.txn_begin().await?;
    let mut stale_interface = find_one(snapshot_txn.as_pgconn(), interface.id).await?;
    let updated = update_unassociated_expected_interface_settings(
        snapshot_txn.as_pgconn(),
        interface.id,
        Some(InterfaceType::Data),
        Some(true),
    )
    .await?;
    assert!(
        !updated,
        "steady-state ExpectedInterface settings should not write a new row version",
    );
    snapshot_txn.commit().await?;

    let mut association_txn = pool.txn_begin().await?;
    associate_interface_with_dpu_machine(&interface.id, &dpu_id, association_txn.as_pgconn())
        .await?;
    association_txn.commit().await?;

    let mut expected_txn = pool.txn_begin().await?;
    reconcile_unassociated_expected_interface_settings(
        expected_txn.as_pgconn(),
        &mut stale_interface,
        Some(InterfaceType::Bmc),
        Some(false),
    )
    .await?;
    assert_eq!(
        stale_interface.attached_dpu_machine_id,
        Some(dpu_id.try_into()?)
    );
    assert_eq!(stale_interface.interface_type, InterfaceType::Data);
    assert!(stale_interface.primary_interface);
    expected_txn.commit().await?;

    let mut verify_txn = pool.txn_begin().await?;
    let reconciled = find_one(verify_txn.as_pgconn(), interface.id).await?;
    verify_txn.commit().await?;

    assert_eq!(reconciled.attached_dpu_machine_id, Some(dpu_id.try_into()?));
    assert_eq!(reconciled.interface_type, InterfaceType::Data);
    assert!(reconciled.primary_interface);

    Ok(())
}

/// Pre-allocating a different IP for an existing MAC must error, rather than
/// silently reassigning. If an `expected_machine.bmc_ip_address` (or an
/// `ExpectedInterface.fixed_ip`) drifts from its `machine_interface` row,
/// operators should see the conflict instead of an automatic rewrite.
#[crate::sqlx_test]
async fn test_preallocate_machine_interface_rejects_conflicting_ip(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    let mac: MacAddress = "7A:7B:7C:7D:7E:32".parse().unwrap();
    let ip1: std::net::IpAddr = "192.0.2.242".parse().unwrap();
    let ip2: std::net::IpAddr = "192.0.2.243".parse().unwrap();

    let mut txn = pool.txn_begin().await?;
    preallocate_machine_interface(txn.as_pgconn(), mac, ip1, None).await?;
    txn.commit().await?;

    let mut txn = pool.txn_begin().await?;
    let result = preallocate_machine_interface(txn.as_pgconn(), mac, ip2, None).await;
    assert!(
        matches!(result, Err(DatabaseError::InvalidArgument(_))),
        "preallocating a different IP for the same MAC should be rejected, got {result:?}"
    );

    Ok(())
}

#[crate::sqlx_test]
async fn fixed_preallocation_rechecks_static_address_after_waiting(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_id = create_managed_segment(
        &pool,
        "fixed-address-after-wait",
        "2001:db8:5398::/64",
        NetworkSegmentType::HostInband,
        AllocationStrategy::Reserved,
    )
    .await?;
    let mac: MacAddress = "7A:7B:7C:7D:7E:56".parse()?;
    let mut setup = pool.txn_begin().await?;
    let interface_id: MachineInterfaceId = sqlx::query_scalar(
        "INSERT INTO machine_interfaces
            (segment_id, mac_address, primary_interface, hostname)
         VALUES ($1, $2, false, 'fixed-address-after-wait') RETURNING id",
    )
    .bind(segment_id)
    .bind(mac)
    .fetch_one(&mut *setup)
    .await?;
    setup.commit().await?;

    let committed_address: IpAddr = "2001:db8:5398::20".parse()?;
    let requested_address: IpAddr = "2001:db8:5398::21".parse()?;
    let mut holder = pool.txn_begin().await?;
    sqlx::query("SELECT id FROM machine_interfaces WHERE id = $1 FOR UPDATE")
        .bind(interface_id)
        .fetch_one(&mut *holder)
        .await?;
    db::machine_interface_address::insert(
        &mut holder,
        interface_id,
        committed_address,
        AllocationType::Static,
    )
    .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let mut waiter = pool.txn_begin().await?;
    let waiter_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *waiter)
        .await?;

    // Preallocation must reject the different static address after waiting;
    // only the explicit assignment API may replace it.
    let preallocate = async {
        let result = preallocate_machine_interface(&mut waiter, mac, requested_address, None).await;
        if result.is_ok() {
            waiter.commit().await?;
        } else {
            waiter.rollback().await?;
        }
        Ok::<_, Box<dyn std::error::Error>>(result)
    };
    let commit_static_address = async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT $1 = ANY(pg_blocking_pids($2))")
                .bind(holder_pid)
                .bind(waiter_pid)
                .fetch_one(&pool)
                .await?;
            if blocked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        holder.commit().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let (preallocation, assignment) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(preallocate, commit_static_address)
        })
        .await?;
    assignment?;
    let error = preallocation?.expect_err("a different static reservation must be rejected");
    match error {
        DatabaseError::InvalidArgument(message) => {
            assert!(
                message.contains(&committed_address.to_string()),
                "{message}"
            );
        }
        error => panic!("expected an invalid-argument error, got {error:?}"),
    }

    let mut connection = pool.acquire().await?;
    let addresses =
        db::machine_interface_address::find_for_interface(&mut *connection, interface_id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].address, committed_address);
    assert_eq!(addresses[0].allocation_type, AllocationType::Static);
    Ok(())
}

/// Symmetric to `test_preallocate_machine_interface_rejects_conflicting_ip`: pre-allocating
/// an IP that another MAC already owns must error rather than silently reassigning. Covers
/// the `find_by_address`-branch in `preallocate_machine_interface_with_type`.
#[crate::sqlx_test]
async fn test_preallocate_machine_interface_rejects_ip_owned_by_different_mac(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    let mac_a: MacAddress = "7A:7B:7C:7D:7E:35".parse().unwrap();
    let mac_b: MacAddress = "7A:7B:7C:7D:7E:36".parse().unwrap();
    let ip: std::net::IpAddr = "192.0.2.248".parse().unwrap();

    let mut txn = pool.txn_begin().await?;
    preallocate_machine_interface(txn.as_pgconn(), mac_a, ip, None).await?;
    txn.commit().await?;

    let mut txn = pool.txn_begin().await?;
    let result = preallocate_machine_interface(txn.as_pgconn(), mac_b, ip, None).await;
    assert!(
        matches!(result, Err(DatabaseError::InvalidArgument(_))),
        "preallocating an IP owned by a different MAC should be rejected, got {result:?}"
    );

    Ok(())
}

/// After a `machine_interface` row gets deleted (e.g. force-delete
/// --delete-interfaces), a subsequent `preallocate_machine_interface` call
/// must successfully recreate it with the same static IP. This is the
/// deferred-allocation flow that we rely on with DHCP discover(...).
#[crate::sqlx_test]
async fn test_preallocate_machine_interface_recreates_after_deletion(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    let mac: MacAddress = "7A:7B:7C:7D:7E:33".parse().unwrap();
    let ip: std::net::IpAddr = "192.0.2.244".parse().unwrap();

    let mut txn = pool.txn_begin().await?;
    preallocate_machine_interface(txn.as_pgconn(), mac, ip, None).await?;
    let interfaces_before = find_by_mac_address(&mut txn, mac).await?;
    let interface_id = interfaces_before[0].id;
    delete(&interface_id, txn.as_pgconn(), false).await?;
    txn.commit().await?;

    let mut txn = pool.txn_begin().await?;
    preallocate_machine_interface(txn.as_pgconn(), mac, ip, None).await?;
    let interfaces_after = find_by_mac_address(&mut txn, mac).await?;
    txn.commit().await?;

    assert_eq!(
        interfaces_after.len(),
        1,
        "interface should be re-created after deletion"
    );
    assert!(
        interfaces_after[0].addresses.contains(&ip),
        "re-created interface should carry the same static IP"
    );

    Ok(())
}

/// When an interface row already exists for the right (MAC, IP) but with the wrong
/// `interface_type`, a subsequent preallocate call should promote the type rather than
/// erroring or creating a duplicate. Covers the case where a host NIC initially DHCPs in as
/// `InterfaceType::Data`, then the operator's expected_machine config later marks the same
/// MAC as the BMC (or vice versa), and the next reconciliation pass (or discover hook)
/// reconciles.
#[crate::sqlx_test]
async fn test_preallocate_machine_interface_promotes_interface_type(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    let mac: MacAddress = "7A:7B:7C:7D:7E:34".parse().unwrap();
    let ip: std::net::IpAddr = "192.0.2.247".parse().unwrap();

    // Initial preallocation lands as InterfaceType::Data.
    let mut txn = pool.txn_begin().await?;
    preallocate_machine_interface(txn.as_pgconn(), mac, ip, None).await?;
    let before = find_by_mac_address(&mut txn, mac).await?;
    assert_eq!(
        before[0].interface_type,
        InterfaceType::Data,
        "Data-variant preallocate should start as InterfaceType::Data"
    );
    txn.commit().await?;

    // Re-preallocate the same (MAC, IP) but as the BMC variant. Helper should promote
    // the existing row's interface_type rather than erroring or creating a duplicate.
    let mut txn = pool.txn_begin().await?;
    preallocate_bmc_machine_interface(txn.as_pgconn(), mac, ip, None).await?;
    let after = find_by_mac_address(&mut txn, mac).await?;
    txn.commit().await?;

    assert_eq!(after.len(), 1, "no duplicate row should have been created");
    assert_eq!(
        after[0].interface_type,
        InterfaceType::Bmc,
        "Bmc-variant preallocate should promote the existing row to InterfaceType::Bmc"
    );
    assert!(
        after[0].addresses.contains(&ip),
        "promoted row should still carry the same IP"
    );

    Ok(())
}

#[crate::sqlx_test]
async fn test_retained_host_bmc_is_static_at_first_allocation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_id = create_managed_segment(
        &pool,
        "retained-first-allocation",
        "192.0.2.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let mac_address: MacAddress = "7A:7B:7C:7D:7E:37".parse()?;
    let expected = ExpectedInterface {
        mac_address: Some(mac_address),
        role: ExpectedInterfaceRole::HostBmc,
        ..Default::default()
    };

    let mut txn = pool.txn_begin().await?;
    lock_network_segments_shared(&mut txn, &[segment_id]).await?;
    let interface = find_or_create_machine_interface_for_family(
        &mut txn,
        None,
        mac_address,
        &["192.0.2.1".parse()?],
        FindOrCreateMachineInterfaceOptions {
            expected_interface: Some(expected),
            is_primary: None,
            retained_window: None,
        },
        IpAddressFamily::Ipv4,
        &[segment_id],
    )
    .await?;
    let addresses =
        crate::machine_interface_address::find_for_interface(&mut txn, interface.id).await?;
    assert_eq!(interface.segment_id, segment_id);
    assert_eq!(interface.interface_type, InterfaceType::Bmc);
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].allocation_type, AllocationType::Static);
    txn.commit().await?;
    Ok(())
}

/// A reservation can become parked after Fixed's early ownership check. The
/// release must recheck DHCP's owner under the parked row lock, not rely on the
/// earlier absence. Separate transactions reproduce that order without sleeps.
#[crate::sqlx_test]
async fn fixed_preallocation_rechecks_owner_after_interface_deletion(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_managed_segment(
        &pool,
        "fixed-owner-race",
        "192.0.2.0/24",
        NetworkSegmentType::Admin,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let mac: MacAddress = "02:00:00:00:42:03".parse()?;
    let conflicting_bmc: MacAddress = "02:00:00:00:42:04".parse()?;
    let reserved: IpAddr = "192.0.2.143".parse()?;
    let replacement: IpAddr = "192.0.2.243".parse()?;
    let declaration = ExpectedInterface {
        mac_address: Some(mac),
        fixed_ip: Some(replacement),
        ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
        ..Default::default()
    };
    let owner_id = uuid::Uuid::from_u128(2);
    let mut setup = pool.txn_begin().await?;
    // The top-level BMC owner wins even though the nested owner has a lower ID.
    sqlx::query(
        "INSERT INTO expected_machines
        (id, bmc_mac_address, serial_number, bmc_username, bmc_password, host_nics)
        VALUES ($1, $2, 'reservation-owner', '', '', '[]'),
               ($3, $4, 'conflicting-owner', '', '', $5)",
    )
    .bind(owner_id)
    .bind(mac)
    .bind(uuid::Uuid::from_u128(1))
    .bind(conflicting_bmc)
    .bind(sqlx::types::Json(vec![declaration.clone()]))
    .execute(&mut *setup)
    .await?;
    preallocate_machine_interface(&mut setup, mac, reserved, None).await?;
    let interface = find_by_mac_address(&mut setup, mac).await?.remove(0);
    assert!(
        db::machine_interface_address::mark_reserved(
            &mut setup,
            interface.id,
            IpAddressFamily::Ipv4,
        )
        .await?
    );
    setup.commit().await?;

    // Fixed starts while the marked address is still active, so its early
    // check succeeds. Keep that transaction open while teardown parks the IP.
    let mut assigning = pool.txn_begin().await?;
    db::expected_machine::validate_fixed_address_owner(
        &mut assigning,
        conflicting_bmc,
        mac,
        replacement,
    )
    .await?;
    let mut deleting = pool.txn_begin().await?;
    delete(&interface.id, &mut deleting, false).await?;
    deleting.commit().await?;

    let error = preallocate_expected_machine_interface(
        &mut assigning,
        &declaration,
        Some(conflicting_bmc),
        None,
    )
    .await
    .expect_err("Fixed must not release another declaration's newly parked IP");
    assert!(
        matches!(error, DatabaseError::FailedPrecondition(ref message)
        if message.contains(&owner_id.to_string()) && message.contains(&reserved.to_string()))
    );
    assigning.rollback().await?;

    // Reload committed ownership: no replacement row or active interface may
    // survive the rejection, and the original MAC must retain its reservation.
    let parked = db::machine_interface_address::find_reserved(&pool, Some(mac), None).await?;
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].address, reserved);
    assert_eq!(parked[0].reserved_by_mac, mac);
    assert!(find_by_mac_address(&pool, mac).await?.is_empty());
    assert!(
        db::machine_interface_address::find_by_address(&pool, replacement)
            .await?
            .is_none()
    );
    Ok(())
}

#[crate::sqlx_test]
async fn expected_fixed_preserves_existing_and_removed_family_but_applies_role(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_managed_segment(
        &pool,
        "fixed-initial-only",
        "192.0.2.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let mac_address: MacAddress = "7A:7B:7C:7D:7E:38".parse()?;
    let mut txn = pool.txn_begin().await?;
    let interface = validate_existing_mac_and_create(
        &mut txn,
        mac_address,
        &["192.0.2.1".parse()?],
        None,
        None,
    )
    .await?;
    let expected = ExpectedInterface {
        mac_address: Some(mac_address),
        role: ExpectedInterfaceRole::DpuBmc,
        ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
        fixed_ip: Some("192.0.2.100".parse()?),
        ..Default::default()
    };
    preallocate_expected_machine_interface(&mut txn, &expected, Some(mac_address), None).await?;
    let preserved = find_one(&mut txn, interface.id).await?;
    assert_eq!(preserved.addresses, interface.addresses);
    assert_eq!(preserved.interface_type, InterfaceType::Bmc);
    assert!(!preserved.primary_interface);
    let addresses =
        crate::machine_interface_address::find_for_interface(&mut txn, interface.id).await?;
    assert_eq!(addresses[0].allocation_type, AllocationType::Dhcp);

    crate::machine_interface_address::delete_by_interface_family(
        &mut txn,
        interface.id,
        IpAddressFamily::Ipv4,
        AllocationType::Dhcp,
    )
    .await?;
    preallocate_expected_machine_interface(&mut txn, &expected, Some(mac_address), None).await?;
    assert!(find_one(&mut txn, interface.id).await?.addresses.is_empty());
    assert!(can_apply_expected_allocation(&mut txn, interface.id, IpAddressFamily::Ipv6).await?);
    txn.commit().await?;
    Ok(())
}

#[crate::sqlx_test]
async fn test_expected_interface_role_controls_fixed_preallocation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    let segment_id = create_managed_segment(
        &pool,
        "expected-interface-underlay",
        "192.0.2.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Reserved,
    )
    .await?;

    struct Case {
        name: &'static str,
        suffix: u8,
        role: ExpectedInterfaceRole,
        primary: Option<bool>,
        expected_type: InterfaceType,
        expected_primary: bool,
    }

    for Case {
        name,
        suffix,
        role,
        primary,
        expected_type,
        expected_primary,
    } in [
        Case {
            name: "host default",
            suffix: 0x51,
            role: ExpectedInterfaceRole::Host,
            primary: None,
            expected_type: InterfaceType::Data,
            expected_primary: true,
        },
        Case {
            name: "Host false retains legacy creation default",
            suffix: 0x52,
            role: ExpectedInterfaceRole::Host,
            primary: Some(false),
            expected_type: InterfaceType::Data,
            expected_primary: true,
        },
        Case {
            name: "DPU OS",
            suffix: 0x53,
            role: ExpectedInterfaceRole::DpuOs,
            primary: None,
            expected_type: InterfaceType::Data,
            expected_primary: true,
        },
        Case {
            name: "DPU BMC",
            suffix: 0x54,
            role: ExpectedInterfaceRole::DpuBmc,
            primary: None,
            expected_type: InterfaceType::Bmc,
            expected_primary: false,
        },
    ] {
        let expected_interface = ExpectedInterface {
            mac_address: Some(MacAddress::new([0x7a, 0x7b, 0x7c, 0x7d, 0x7e, suffix])),
            role,
            ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
            network_segment_type: Some(NetworkSegmentType::Underlay),
            fixed_ip: Some(format!("192.0.2.{suffix}").parse()?),
            primary,
            ..Default::default()
        };

        let mut txn = pool.txn_begin().await?;
        preallocate_expected_machine_interface(
            txn.as_pgconn(),
            &expected_interface,
            expected_interface.mac_address,
            None,
        )
        .await?;
        let interfaces =
            find_by_mac_address(txn.as_pgconn(), expected_interface.mac_address.unwrap()).await?;
        txn.commit().await?;

        assert_eq!(interfaces.len(), 1, "case: {name}");
        assert_eq!(interfaces[0].interface_type, expected_type, "case: {name}");
        assert_eq!(
            interfaces[0].primary_interface, expected_primary,
            "case: {name}",
        );
        assert_eq!(interfaces[0].segment_id, segment_id, "case: {name}");
        assert_eq!(
            interfaces[0].addresses,
            vec![expected_interface.fixed_ip.unwrap()],
            "case: {name}",
        );
    }

    Ok(())
}

#[crate::sqlx_test]
async fn test_fixed_host_preallocation_does_not_override_machine_wide_primary_selection(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    create_managed_segment(
        &pool,
        "fixed-host-primary",
        "192.0.2.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Reserved,
    )
    .await?;
    let expected_interface = ExpectedInterface {
        mac_address: Some("7A:7B:7C:7D:7E:59".parse()?),
        ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
        fixed_ip: Some("192.0.2.59".parse()?),
        ..Default::default()
    };

    let mut txn = pool.txn_begin().await?;
    preallocate_expected_machine_interface(
        txn.as_pgconn(),
        &expected_interface,
        expected_interface.mac_address,
        None,
    )
    .await?;
    let interface_id =
        find_by_mac_address(txn.as_pgconn(), expected_interface.mac_address.unwrap())
            .await?
            .pop()
            .expect("fixed Host preallocation should create an interface")
            .id;

    // DHCP applies the ExpectedMachine-wide primary declaration. A later Site
    // Explorer pass must not replace it with the Host creation default.
    set_primary_interface(&interface_id, false, txn.as_pgconn()).await?;
    preallocate_expected_machine_interface(
        txn.as_pgconn(),
        &expected_interface,
        expected_interface.mac_address,
        None,
    )
    .await?;
    let interface = find_one(txn.as_pgconn(), interface_id).await?;
    txn.commit().await?;

    assert!(!interface.primary_interface);

    Ok(())
}

#[crate::sqlx_test]
async fn test_fixed_preallocation_resolves_managed_prefix_and_segment_type(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    let underlay_segment = create_managed_segment(
        &pool,
        "fixed-address-underlay",
        "198.51.100.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Reserved,
    )
    .await?;
    let non_target_segment = create_test_segment(&pool, "fixed-address-non-target").await?;

    let mut txn = pool.txn_begin().await?;
    let legacy_hint = ExpectedInterface {
        mac_address: Some("7A:7B:7C:7D:7E:61".parse()?),
        ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
        nic_type: Some("onboard".to_string()),
        fixed_ip: Some("198.51.100.61".parse()?),
        ..Default::default()
    };
    preallocate_expected_machine_interface(
        txn.as_pgconn(),
        &legacy_hint,
        legacy_hint.mac_address,
        None,
    )
    .await?;
    let interface = find_by_mac_address(txn.as_pgconn(), legacy_hint.mac_address.unwrap())
        .await?
        .pop()
        .expect("legacy fixed interface should be preallocated");
    assert_eq!(interface.segment_id, underlay_segment);
    let reconciled = validate_existing_mac_and_create(
        txn.as_pgconn(),
        legacy_hint.mac_address.unwrap(),
        &["198.51.100.1".parse()?],
        Some(legacy_hint.clone()),
        None,
    )
    .await?;
    assert_eq!(
        reconciled.segment_id, underlay_segment,
        "legacy nic_type must not reject an existing row whose fixed IP selected the segment",
    );

    let legacy_typed_segment = ExpectedInterface {
        mac_address: Some("7A:7B:7C:7D:7E:64".parse()?),
        network_segment_type: Some(NetworkSegmentType::Underlay),
        fixed_ip: Some("203.0.113.64".parse()?),
        ..Default::default()
    };
    preallocate_expected_machine_interface(txn.as_pgconn(), &legacy_typed_segment, None, None)
        .await?;
    let legacy_interface =
        find_by_mac_address(txn.as_pgconn(), legacy_typed_segment.mac_address.unwrap())
            .await?
            .pop()
            .expect("legacy fixed interface should be preallocated");
    let static_assignments = db::network_segment::static_assignments(txn.as_pgconn()).await?;
    assert_eq!(
        legacy_interface.segment_id, static_assignments.id,
        "a legacy Host declaration must not turn its DHCP selector into a fixed-address guard",
    );

    let legacy_host_bmc = ExpectedInterface {
        mac_address: Some("7A:7B:7C:7D:7E:69".parse()?),
        role: ExpectedInterfaceRole::HostBmc,
        fixed_ip: Some("203.0.113.69".parse()?),
        ..Default::default()
    };
    preallocate_expected_machine_interface(txn.as_pgconn(), &legacy_host_bmc, None, None).await?;
    let legacy_host_bmc_interface =
        find_by_mac_address(txn.as_pgconn(), legacy_host_bmc.mac_address.unwrap())
            .await?
            .pop()
            .expect("legacy Host BMC fixed interface should be preallocated");
    assert_eq!(legacy_host_bmc_interface.segment_id, static_assignments.id);
    assert_eq!(legacy_host_bmc_interface.interface_type, InterfaceType::Bmc);
    assert!(!legacy_host_bmc_interface.primary_interface);

    // The address alone cannot make an exact row idempotent when an explicit
    // policy resolves it to a different managed segment.
    let misplaced_mac: MacAddress = "7A:7B:7C:7D:7E:68".parse()?;
    let misplaced_ip: IpAddr = "198.51.100.68".parse()?;
    let misplaced_interface_id: MachineInterfaceId = sqlx::query_scalar(
        "INSERT INTO machine_interfaces
            (segment_id, mac_address, primary_interface, hostname)
         VALUES ($1, $2, true, 'fixed-address-non-target')
         RETURNING id",
    )
    .bind(non_target_segment)
    .bind(misplaced_mac)
    .fetch_one(txn.as_pgconn())
    .await?;
    crate::machine_interface_address::insert(
        txn.as_pgconn(),
        misplaced_interface_id,
        misplaced_ip,
        AllocationType::Static,
    )
    .await?;
    let misplaced_reservation = ExpectedInterface {
        mac_address: Some(misplaced_mac),
        ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
        fixed_ip: Some(misplaced_ip),
        ..Default::default()
    };
    let error = preallocate_expected_machine_interface(
        txn.as_pgconn(),
        &misplaced_reservation,
        Some(misplaced_mac),
        None,
    )
    .await
    .expect_err("an exact reservation on another segment should be rejected");
    assert!(matches!(error, DatabaseError::InvalidArgument(_)));
    let misplaced_interface = find_one(txn.as_pgconn(), misplaced_interface_id).await?;
    assert_eq!(misplaced_interface.segment_id, non_target_segment);

    /// One generalized fixed-address declaration that must reject the
    /// out-of-prefix address used by this test.
    struct OutsidePrefixCase {
        name: &'static str,
        suffix: u8,
        role: ExpectedInterfaceRole,
        ip_allocation: Option<ExpectedInterfaceIpAllocation>,
        network_segment_type: Option<NetworkSegmentType>,
    }

    for case in [
        OutsidePrefixCase {
            name: "explicit Host Fixed policy",
            suffix: 0x65,
            role: ExpectedInterfaceRole::Host,
            ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
            network_segment_type: None,
        },
        OutsidePrefixCase {
            name: "DPU OS inferred Fixed policy",
            suffix: 0x66,
            role: ExpectedInterfaceRole::DpuOs,
            ip_allocation: None,
            network_segment_type: None,
        },
        OutsidePrefixCase {
            name: "DPU BMC inferred Fixed policy",
            suffix: 0x67,
            role: ExpectedInterfaceRole::DpuBmc,
            ip_allocation: None,
            network_segment_type: None,
        },
        OutsidePrefixCase {
            name: "explicit Host BMC Fixed policy",
            suffix: 0x6a,
            role: ExpectedInterfaceRole::HostBmc,
            ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
            network_segment_type: None,
        },
        OutsidePrefixCase {
            name: "inferred Host BMC Fixed policy with a segment guard",
            suffix: 0x6b,
            role: ExpectedInterfaceRole::HostBmc,
            ip_allocation: None,
            network_segment_type: Some(NetworkSegmentType::Underlay),
        },
    ] {
        let expected_interface = ExpectedInterface {
            mac_address: Some(MacAddress::new([0x7a, 0x7b, 0x7c, 0x7d, 0x7e, case.suffix])),
            role: case.role,
            ip_allocation: case.ip_allocation,
            fixed_ip: Some(format!("203.0.113.{}", case.suffix).parse()?),
            network_segment_type: case.network_segment_type,
            ..Default::default()
        };

        let error = preallocate_expected_machine_interface(
            txn.as_pgconn(),
            &expected_interface,
            expected_interface.mac_address.filter(|_| {
                expected_interface.ip_allocation == Some(ExpectedInterfaceIpAllocation::Fixed)
            }),
            None,
        )
        .await
        .expect_err(case.name);
        assert!(
            matches!(error, DatabaseError::InvalidArgument(_)),
            "case: {}",
            case.name,
        );
        assert!(
            find_by_mac_address(txn.as_pgconn(), expected_interface.mac_address.unwrap())
                .await?
                .is_empty(),
            "case: {}",
            case.name,
        );
    }

    let wrong_guard = ExpectedInterface {
        mac_address: Some("7A:7B:7C:7D:7E:62".parse()?),
        ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
        network_segment_type: Some(NetworkSegmentType::Admin),
        fixed_ip: Some("198.51.100.62".parse()?),
        ..Default::default()
    };
    let error = preallocate_expected_machine_interface(
        txn.as_pgconn(),
        &wrong_guard,
        wrong_guard.mac_address,
        None,
    )
    .await
    .expect_err("the typed segment guard should reject a different segment type");
    assert!(matches!(error, DatabaseError::InvalidArgument(_)));

    let outside_guard = ExpectedInterface {
        mac_address: Some("7A:7B:7C:7D:7E:63".parse()?),
        ip_allocation: Some(ExpectedInterfaceIpAllocation::Fixed),
        network_segment_type: Some(NetworkSegmentType::Underlay),
        fixed_ip: Some("203.0.113.63".parse()?),
        ..Default::default()
    };
    let error = preallocate_expected_machine_interface(
        txn.as_pgconn(),
        &outside_guard,
        outside_guard.mac_address,
        None,
    )
    .await
    .expect_err("a guarded fixed IP should belong to a configured segment");
    assert!(matches!(error, DatabaseError::InvalidArgument(_)));
    txn.rollback().await?;

    Ok(())
}

/// Existing Host declarations used `network_segment_type` only to narrow the
/// first DHCP segment choice. An explicit allocation policy turns that same
/// field into a guard for later DHCP reconciliation.
#[crate::sqlx_test]
async fn test_explicit_policy_opts_existing_host_interface_into_segment_guard(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_static_assignments_segment(&pool).await?;
    let segment_id = create_managed_segment(
        &pool,
        "legacy-host-segment-selector",
        "198.51.100.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let mac_address: MacAddress = "7A:7B:7C:7D:7E:65".parse()?;
    let fixed_ip = "198.51.100.65".parse()?;
    let relay = "198.51.100.1".parse()?;

    let mut txn = pool.txn_begin().await?;
    preallocate_machine_interface(txn.as_pgconn(), mac_address, fixed_ip, None).await?;

    let legacy_interface = ExpectedInterface {
        mac_address: Some(mac_address),
        network_segment_type: Some(NetworkSegmentType::Admin),
        ..Default::default()
    };
    let reconciled = validate_existing_mac_and_create(
        txn.as_pgconn(),
        mac_address,
        &[relay],
        Some(legacy_interface.clone()),
        None,
    )
    .await?;
    assert_eq!(reconciled.segment_id, segment_id);

    let explicit_policy = ExpectedInterface {
        ip_allocation: Some(ExpectedInterfaceIpAllocation::Dynamic),
        ..legacy_interface
    };
    let error = validate_existing_mac_and_create(
        txn.as_pgconn(),
        mac_address,
        &[relay],
        Some(explicit_policy),
        None,
    )
    .await
    .expect_err("an explicit policy should enforce the typed segment guard");
    assert!(matches!(error, DatabaseError::FailedPrecondition(_)));
    assert!(
        error
            .to_string()
            .contains("do not identify the expected admin network segment type"),
        "{error}",
    );
    txn.rollback().await?;

    Ok(())
}

#[crate::sqlx_test]
async fn test_expected_interface_role_controls_observed_interface_creation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let segment_id = create_managed_segment(
        &pool,
        "observed-interface-underlay",
        "203.0.113.0/24",
        NetworkSegmentType::Underlay,
        AllocationStrategy::Dynamic,
    )
    .await?;
    let relay = "203.0.113.1".parse()?;

    struct Case {
        name: &'static str,
        suffix: u8,
        role: ExpectedInterfaceRole,
        primary: Option<bool>,
        expected_type: InterfaceType,
        expected_primary: bool,
    }

    for Case {
        name,
        suffix,
        role,
        primary,
        expected_type,
        expected_primary,
    } in [
        Case {
            name: "Host false retains legacy creation default",
            suffix: 0x81,
            role: ExpectedInterfaceRole::Host,
            primary: Some(false),
            expected_type: InterfaceType::Data,
            expected_primary: true,
        },
        Case {
            name: "DPU OS",
            suffix: 0x82,
            role: ExpectedInterfaceRole::DpuOs,
            primary: None,
            expected_type: InterfaceType::Data,
            expected_primary: true,
        },
        Case {
            name: "DPU BMC",
            suffix: 0x83,
            role: ExpectedInterfaceRole::DpuBmc,
            primary: None,
            expected_type: InterfaceType::Bmc,
            expected_primary: false,
        },
    ] {
        let expected_interface = ExpectedInterface {
            mac_address: Some(MacAddress::new([0x7a, 0x7b, 0x7c, 0x7d, 0x7e, suffix])),
            role,
            ip_allocation: Some(ExpectedInterfaceIpAllocation::Dynamic),
            network_segment_type: Some(NetworkSegmentType::Underlay),
            primary,
            ..Default::default()
        };
        let mut txn = pool.txn_begin().await?;
        let interface = find_or_create_observed_machine_interface(
            txn.as_pgconn(),
            None,
            expected_interface.mac_address.unwrap(),
            &[relay],
            Some(expected_interface),
            None,
            None,
        )
        .await?;
        txn.commit().await?;

        assert_eq!(interface.segment_id, segment_id, "case: {name}");
        assert_eq!(interface.interface_type, expected_type, "case: {name}");
        assert_eq!(
            interface.primary_interface, expected_primary,
            "case: {name}",
        );
        assert!(interface.addresses.is_empty(), "case: {name}");
    }

    Ok(())
}

#[test]
fn segment_lock_mode_cases() {
    use carbide_test_support::{Check, check_values};

    check_values(
        [
            Check {
                scenario: "no prefixes",
                input: vec![],
                expect: SegmentLockMode::Shared,
            },
            Check {
                scenario: "IPv4 prefixes only",
                input: vec!["192.0.2.0/24", "198.51.100.0/24"],
                expect: SegmentLockMode::Shared,
            },
            Check {
                scenario: "one IPv6 prefix among IPv4 prefixes",
                input: vec!["192.0.2.0/24", "2001:db8::/64", "198.51.100.0/24"],
                expect: SegmentLockMode::Exclusive,
            },
        ],
        |prefixes: Vec<&str>| {
            let prefixes = prefixes
                .into_iter()
                .map(|prefix| prefix.parse::<IpNetwork>().unwrap())
                .collect::<Vec<_>>();
            segment_lock_mode(&prefixes)
        },
    );
}

/// A Postgres error carrying only a SQLSTATE, as sqlx reports one, so the
/// classifier can be exercised without a database.
#[derive(Debug)]
struct SqlState(&'static str);

impl std::fmt::Display for SqlState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SQLSTATE {}", self.0)
    }
}

impl std::error::Error for SqlState {}

impl sqlx::error::DatabaseError for SqlState {
    fn message(&self) -> &str {
        "test error"
    }

    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(std::borrow::Cow::Borrowed(self.0))
    }

    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

fn sql_state_error(code: &'static str) -> DatabaseError {
    DatabaseError::query(
        "test query",
        sqlx::Error::Database(Box::new(SqlState(code))),
    )
}

#[test]
fn transient_reconcile_failure_cases() {
    use carbide_test_support::{Check, check_values};

    check_values(
        [
            Check {
                scenario: "allocation lost a lock race",
                input: DatabaseError::TryAgain,
                expect: true,
            },
            Check {
                scenario: "network config bump lost every swap",
                input: DatabaseError::NetworkConfigVersionChanged {
                    machine_id: MachineId::new(
                        MachineIdSource::ProductBoardChassisSerial,
                        [0x7b; 32],
                        MachineType::Host,
                    ),
                    attempts: NETWORK_CONFIG_BUMP_ATTEMPTS,
                },
                expect: true,
            },
            Check {
                scenario: "transaction aborted for a deadlock",
                input: sql_state_error("40P01"),
                expect: true,
            },
            Check {
                scenario: "Postgres error that is not a lock conflict",
                input: sql_state_error("23505"),
                expect: false,
            },
            Check {
                scenario: "pool connection timed out",
                input: DatabaseError::query("test query", sqlx::Error::PoolTimedOut),
                expect: false,
            },
            Check {
                scenario: "host without a primary admin interface",
                input: DatabaseError::internal("no primary admin interface".to_string()),
                expect: false,
            },
        ],
        |error| is_transient_reconcile_failure(&error),
    );
}

/// Creates a ready Admin segment with `prefixes` and returns its id.
async fn create_admin_segment(
    pool: &sqlx::PgPool,
    name: &str,
    prefixes: &[&str],
) -> Result<NetworkSegmentId, Box<dyn std::error::Error>> {
    let segment_id = NetworkSegmentId::new();
    let prefixes = prefixes
        .iter()
        .map(|prefix| {
            Ok(NewNetworkPrefix {
                prefix: prefix.parse()?,
                gateway: None,
                dhcpv6_link_address: None,
                num_reserved: 0,
            })
        })
        .collect::<Result<Vec<_>, ipnetwork::IpNetworkError>>()?;
    let mut txn = pool.txn_begin().await?;
    db::network_segment::persist(
        NewNetworkSegment {
            id: segment_id,
            name: name.to_string(),
            subdomain_id: None,
            vpc_id: None,
            mtu: 1500,
            prefixes,
            vlan_id: None,
            vni: None,
            segment_type: NetworkSegmentType::Admin,
            can_stretch: Some(false),
            allocation_strategy: AllocationStrategy::Dynamic,
            infer_slaac_eui64_addresses: false,
        },
        txn.as_pgconn(),
        NetworkSegmentControllerState::Ready,
    )
    .await?;
    txn.commit().await?;
    Ok(segment_id)
}

/// Advisory lock modes the current session holds, sorted by mode.
async fn held_advisory_lock_modes(conn: &mut PgConnection) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT mode FROM pg_locks \
         WHERE pid = pg_backend_pid() AND locktype = 'advisory' AND granted \
         ORDER BY mode",
    )
    .fetch_all(conn)
    .await
}

/// At an IPv4-only site the allocation mode holds every admin segment shared:
/// a second allocating transaction is admitted alongside the first, the
/// reconcile's own pass re-acquires the keys without upgrading them, and an
/// exclusive request waits for every holder.
#[crate::sqlx_test]
async fn allocation_mode_locks_ipv4_only_admin_segments_shared(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_admin_segment(&pool, "admin-v4-a", &["192.0.2.0/24"]).await?;
    create_admin_segment(&pool, "admin-v4-b", &["198.51.100.0/24"]).await?;

    let mut holder = pool.txn_begin().await?;
    let admin_segment_count =
        db::network_segment::list_segment_ids(&mut holder, Some(NetworkSegmentType::Admin))
            .await?
            .len();
    lock_all_admin_segments_for_allocation(&mut holder).await?;
    let shared_modes = vec!["ShareLock".to_string(); admin_segment_count];
    assert_eq!(held_advisory_lock_modes(&mut holder).await?, shared_modes);
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let mut peer = pool.txn_begin().await?;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        lock_all_admin_segments_for_allocation(&mut peer),
    )
    .await??;
    let peer_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *peer)
        .await?;

    // The locked reconcile pass takes the same set in the same mode: no wait
    // behind the peer, and no exclusive lock appears.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        load_and_lock_all_admin_segments(&mut holder),
    )
    .await??;
    assert_eq!(held_advisory_lock_modes(&mut holder).await?, shared_modes);

    // The exclusive request waits for each holder in turn: still blocked by
    // the peer once the holder is gone, admitted once the peer is gone too.
    let mut teardown = pool.txn_begin().await?;
    let teardown_lock = async {
        lock_all_admin_segments(&mut teardown).await?;
        teardown.rollback().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let release = async {
        wait_for_blocked_query(
            &mut PgPoolReader::from(pool.clone()),
            holder_pid,
            "pg_advisory_xact_lock(",
        )
        .await;
        holder.rollback().await?;
        wait_for_blocked_query(
            &mut PgPoolReader::from(pool.clone()),
            peer_pid,
            "pg_advisory_xact_lock(",
        )
        .await;
        peer.rollback().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::try_join!(teardown_lock, release)
    })
    .await??;
    Ok(())
}

/// One IPv6 admin prefix makes the allocation mode exclusive on every admin
/// segment, the IPv4-only ones included, so no later IPv6 allocation upgrades
/// a lock.
#[crate::sqlx_test]
async fn ipv6_admin_prefix_locks_every_admin_segment_exclusively(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    create_admin_segment(&pool, "admin-v4", &["192.0.2.0/24"]).await?;
    create_admin_segment(&pool, "admin-dual", &["198.51.100.0/24", "2001:db8::/64"]).await?;

    let mut holder = pool.txn_begin().await?;
    let admin_segment_count =
        db::network_segment::list_segment_ids(&mut holder, Some(NetworkSegmentType::Admin))
            .await?
            .len();
    lock_all_admin_segments_for_allocation(&mut holder).await?;
    assert_eq!(
        held_advisory_lock_modes(&mut holder).await?,
        vec!["ExclusiveLock".to_string(); admin_segment_count]
    );
    holder.rollback().await?;
    Ok(())
}

/// Attributes newly created or adopted host primaries to LegacyUnknown while preserving an owned
/// Operator decision, preventing discovery from claiming or replacing explicit networking intent.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn machine_get_or_create_attributes_only_newly_owned_host_primaries(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Keep addressing out of this fixture so only machine existence and interface ownership vary.
    let mut setup = pool.begin().await?;
    let segment = db::network_segment::persist(
        managed_segment(
            "discovery-primary-selection",
            "192.0.2.0/24",
            NetworkSegmentType::HostInband,
            AllocationStrategy::Dynamic,
        ),
        &mut setup,
        NetworkSegmentControllerState::Ready,
    )
    .await?;
    setup.commit().await?;
    let operator_time: DateTime<Utc> = "2020-01-02T03:04:05Z".parse()?;

    for (scenario, host_exists, already_owned, identity) in [
        // Creating the machine must also attribute its first primary after associating the
        // interface.
        ("new host primary", false, false, 0x81),
        // An existing host adopts an unowned primary through a separate get_or_create branch.
        ("adopted host primary", true, false, 0x82),
        // Re-registering the same owned primary must not replace an explicit decision or refresh
        // its time.
        ("owned Operator primary", true, true, 0x83),
    ] {
        let host_id = MachineId::new(MachineIdSource::Tpm, [identity; 32], MachineType::Host);
        let mut setup = pool.begin().await?;
        if host_exists {
            db::machine::create(
                &mut setup,
                None,
                &host_id,
                ManagedHostState::Created,
                None,
                CURRENT_STATE_MODEL_VERSION,
            )
            .await?;
        }
        let interface = create_without_addresses(
            &mut setup,
            &segment,
            &MacAddress::new([2, 0, 0, 0, 0, identity]),
            true, // Only a selected primary receives networking attribution.
            InterfaceType::Data,
            None,
        )
        .await?;
        if already_owned {
            associate_interface_with_machine(
                &interface.id,
                MachineInterfaceAssociation::Machine(host_id),
                &mut setup,
            )
            .await?;
            set_primary_interface_selection(
                &mut setup,
                &host_id,
                InterfaceSelectionSource::Operator,
                true,
            )
            .await?;
            // Fix the original decision time so an unintended rewrite cannot pass through clock
            // precision.
            sqlx::query(
                "UPDATE machine_interfaces SET primary_selection_updated_at = $2 WHERE id = $1",
            )
            .bind(interface.id)
            .bind(operator_time)
            .execute(&mut *setup)
            .await?;
        }
        let reporting_interface = find_one(&mut *setup, interface.id).await?;
        setup.commit().await?;

        // Exercise machine::get_or_create with the persisted ownership snapshot.
        let mut discovery = pool.begin().await?;
        let discovered =
            db::machine::get_or_create(&mut discovery, None, &host_id, &reporting_interface)
                .await?;
        assert_eq!(discovered.id, host_id, "{scenario}");
        discovery.commit().await?;

        // Reload both records so returned create values cannot stand in for persisted attribution.
        let primary = find_one(&pool, interface.id).await?;
        assert_eq!(primary.machine_id, Some(host_id), "{scenario}");
        assert!(primary.primary_interface, "{scenario}");
        let host = db::machine::find_one(&pool, &host_id, Default::default())
            .await?
            .expect("persisted host");
        let selection = host
            .config
            .primary_interface_selection
            .expect("attributed primary");
        let expected_source = if already_owned {
            InterfaceSelectionSource::Operator
        } else {
            InterfaceSelectionSource::LegacyUnknown
        };
        assert_eq!(selection.source, expected_source, "{scenario}");
        let decision_time = selection
            .updated_at
            .expect("recorded networking decision time");
        if already_owned {
            assert_eq!(decision_time, operator_time, "{scenario}");
        }
    }
    Ok(())
}

/// Preserves legacy Operator choices independently of boot MAC, transfers matching automatic
/// choices, and permits old writers after migration.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn migration_baselines_existing_choices_without_coupling_future_boot_writes(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Construct existing primary and boot choices before removing the new schema.
    let mut txn = pool.begin().await?;
    let segment = crate::network_segment::persist(
        crate::test_support::network_segment::admin_segment(
            "primary-provenance",
            "192.0.2.0/24",
            "192.0.2.1",
            3,
        ),
        &mut txn,
        NetworkSegmentControllerState::Ready,
    )
    .await?;
    let decision_time = DateTime::from_timestamp(1_722_000_000, 0).expect("decision timestamp");
    let mut expectations = Vec::new();
    for (index, source, same_mac, expected_source) in [
        // Ambiguous historical Operator provenance is deliberately preserved as an explicit
        // networking choice.
        (
            0,
            Some(InterfaceSelectionSource::Operator),
            false,
            Some(InterfaceSelectionSource::Operator),
        ),
        // A matching automatic boot target identifies the primary decision without guessing at a
        // pending declaration.
        (
            1,
            Some(InterfaceSelectionSource::ExpectedMachine),
            true,
            Some(InterfaceSelectionSource::ExpectedMachine),
        ),
        // A separate automatic boot target cannot attribute the current networking primary.
        (
            2,
            Some(InterfaceSelectionSource::ExpectedMachine),
            false,
            None,
        ),
        // Machines without boot provenance remain unattributed rather than receiving invented
        // history.
        (3, None, true, None),
        // Unknown legacy decisions retain an absent time instead of receiving fabricated history.
        (
            4,
            Some(InterfaceSelectionSource::LegacyUnknown),
            true,
            Some(InterfaceSelectionSource::LegacyUnknown),
        ),
    ] {
        let host_id = MachineId::new(MachineIdSource::Tpm, [0x60 + index; 32], MachineType::Host);
        crate::machine::create(
            &mut txn,
            None,
            &host_id,
            ManagedHostState::Created,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
        let primary_mac = MacAddress::new([2, 0, 0, 0, index, 1]);
        let interface = crate::machine_interface::create(
            &mut txn,
            std::slice::from_ref(&segment),
            &primary_mac,
            true,
            model::address_selection_strategy::AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await?;
        crate::machine_interface::associate_interface_with_machine(
            &interface.id,
            MachineInterfaceAssociation::Machine(host_id),
            &mut txn,
        )
        .await?;
        if let Some(source) = source {
            let boot_mac = if same_mac {
                primary_mac
            } else {
                MacAddress::new([2, 0, 0, 0, index, 2])
            };
            crate::machine_desired_boot_interface::set(
                &mut txn,
                &host_id.try_into()?,
                &MachineBootInterfaceTarget::MacOnly(boot_mac),
                source,
            )
            .await?;
            // Fix predecessor decision times, leaving the LegacyUnknown time absent, so backfill
            // must copy history rather than create a new timestamp.
            sqlx::query("UPDATE machine_boot_interfaces SET selection_updated_at = $2 WHERE machine_id = $1")
                .bind(host_id).bind((source != InterfaceSelectionSource::LegacyUnknown).then_some(decision_time)).execute(&mut *txn).await?;
        }
        // A secondary interface must not inherit the current primary's decision during backfill.
        let secondary = crate::machine_interface::create(
            &mut txn,
            std::slice::from_ref(&segment),
            &MacAddress::new([2, 0, 0, 0, index, 3]),
            false,
            model::address_selection_strategy::AddressSelectionStrategy::NextAvailableIp,
            None,
        )
        .await?;
        crate::machine_interface::associate_interface_with_machine(
            &secondary.id,
            MachineInterfaceAssociation::Machine(host_id),
            &mut txn,
        )
        .await?;
        let expected_time =
            (source != Some(InterfaceSelectionSource::LegacyUnknown)).then_some(decision_time);
        expectations.push((
            host_id,
            interface.id,
            secondary.id,
            expected_source,
            expected_time,
            source.is_some(),
        ));
    }

    // Apply the shipped SQL to the populated predecessor schema, then exercise a boot-only writer.
    sqlx::raw_sql(
        "ALTER TABLE machine_interfaces
         DROP CONSTRAINT machine_interfaces_primary_selection_time_consistent,
         DROP COLUMN primary_selection_source,
         DROP COLUMN primary_selection_updated_at",
    )
    .execute(&mut *txn)
    .await?;
    sqlx::raw_sql(include_str!(
        "../../migrations/20261109170923_primary_interface_selection.sql"
    ))
    .execute(&mut *txn)
    .await?;
    sqlx::query(
        "UPDATE machine_boot_interfaces SET desired_mac_address = '02:00:00:ff:00:01',
        selection_source = 'operator', selection_updated_at = clock_timestamp()",
    )
    .execute(&mut *txn)
    .await?;

    // Create a new owned primary after backfill using predecessor INSERT/association statements
    // that omit the added columns.
    let late_host = MachineId::new(MachineIdSource::Tpm, [0xfe; 32], MachineType::Host);
    crate::machine::create(
        &mut txn,
        None,
        &late_host,
        ManagedHostState::Ready,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    let late_mac: MacAddress = "02:00:00:fe:00:01".parse()?;
    let late_primary: MachineInterfaceId = sqlx::query_scalar(
        "INSERT INTO machine_interfaces (segment_id, mac_address, hostname, domain_id, primary_interface, interface_type)
         VALUES ($1, $2, 'late-old-writer', NULL, true, 'Data') RETURNING id"
    ).bind(segment.id).bind(late_mac).fetch_one(&mut *txn).await?;
    sqlx::query(
        "UPDATE machine_interfaces SET machine_id = $2, association_type = 'Machine' WHERE id = $1",
    )
    .bind(late_primary)
    .bind(late_host)
    .execute(&mut *txn)
    .await?;
    crate::machine_desired_boot_interface::set(
        &mut txn,
        &late_host.try_into()?,
        &MachineBootInterfaceTarget::MacOnly(late_mac),
        InterfaceSelectionSource::RedfishChassisId,
    )
    .await?;

    // Reload to prove old creation leaves absent primary attribution beside genuine automatic boot
    // provenance after migration.
    let late = crate::machine::find_one(&mut *txn, &late_host, Default::default())
        .await?
        .expect("postmigration old-writer host");
    assert!(late.config.primary_interface_selection.is_none());
    assert_eq!(
        late.config
            .boot_interface_selection
            .expect("automatic old-writer boot")
            .source,
        InterfaceSelectionSource::RedfishChassisId
    );
    assert_eq!(
        late.config
            .desired_boot_interface
            .expect("old-writer target")
            .value
            .mac_address(),
        late_mac
    );

    // Reload normal machine snapshots so schema defaults, backfill meaning, and boot-only
    // independence are verified together.
    for (host_id, primary_id, secondary_id, expected_source, expected_time, had_boot_selection) in
        expectations
    {
        let host = crate::machine::find_one(&mut *txn, &host_id, Default::default())
            .await?
            .expect("migrated host");
        assert_eq!(
            host.config.desired_boot_interface.is_some(),
            had_boot_selection
        );
        if let Some(desired) = &host.config.desired_boot_interface {
            assert_eq!(
                desired.value.mac_address(),
                "02:00:00:ff:00:01".parse::<MacAddress>()?
            );
            assert_eq!(
                host.config
                    .boot_interface_selection
                    .expect("old-writer boot selection")
                    .source,
                InterfaceSelectionSource::Operator
            );
        }
        assert_eq!(
            host.config.primary_interface_selection,
            expected_source.map(|source| InterfaceSelection {
                source,
                updated_at: expected_time,
            })
        );
        let secondary_unattributed: bool = sqlx::query_scalar(
            "SELECT primary_selection_source IS NULL AND primary_selection_updated_at IS NULL
             FROM machine_interfaces WHERE id = $1",
        )
        .bind(secondary_id)
        .fetch_one(&mut *txn)
        .await?;
        assert!(secondary_unattributed);

        // Old binaries change flags and associations without maintaining the new metadata.
        sqlx::query("UPDATE machine_interfaces SET primary_interface = false WHERE id = $1")
            .bind(primary_id)
            .execute(&mut *txn)
            .await?;
        let demoted = crate::machine::find_one(&mut *txn, &host_id, Default::default())
            .await?
            .expect("demoted host");
        assert!(demoted.config.primary_interface_selection.is_none());
        sqlx::query("UPDATE machine_interfaces SET machine_id = NULL, association_type = 'None' WHERE id = $1")
            .bind(primary_id).execute(&mut *txn).await?;
        sqlx::query("UPDATE machine_interfaces SET machine_id = $2, association_type = 'Machine', primary_interface = true WHERE id = $1")
            .bind(primary_id).bind(host_id).execute(&mut *txn).await?;
        let restored = crate::machine::find_one(&mut *txn, &host_id, Default::default())
            .await?
            .expect("old-writer host");
        assert_eq!(
            restored.config.primary_interface_selection,
            host.config.primary_interface_selection
        );
    }
    txn.rollback().await?;
    Ok(())
}

/// Preserves an Operator-selected primary when delayed DHCP replays a consumed prediction,
/// preventing either cached flag from undoing explicit networking intent or its independent boot
/// choice. A still-live prediction supplies its current primary flag even when the first request
/// cached the opposite value.
///
/// # Arguments
///
/// - `pool`: Isolated test database used for fixture transactions and persisted-state assertions.
#[crate::sqlx_test]
async fn consumed_prediction_preserves_new_operator_primary(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use model::predicted_machine_interface::NewPredictedMachineInterface;

    for (prediction_primary, host_seed, subnet) in [
        // A cached secondary must not demote the same NIC after Operator selects it for networking
        // independently of boot.
        (false, 0x95, 2),
        // A cached primary must not reclaim networking after Operator moves the selection to
        // another owned NIC.
        (true, 0x96, 3),
    ] {
        // Vary the cached prediction flag; the host, second NIC and dynamic segment supply ordinary
        // promotion and selection state.
        let host_id: HostMachineId =
            MachineId::new(MachineIdSource::Tpm, [host_seed; 32], MachineType::Host).try_into()?;
        let predicted_mac = MacAddress::new([2, 0, 0, 0, host_seed, 1]);
        let other_mac = MacAddress::new([2, 0, 0, 0, host_seed, 2]);
        let relay_ip: IpAddr = format!("192.0.{subnet}.1").parse()?;
        let mut setup = pool.begin().await?;
        db::machine::create(
            &mut setup,
            None,
            &host_id,
            ManagedHostState::Ready,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?;
        let segment = db::network_segment::persist(
            managed_segment(
                &format!("delayed-prediction-{subnet}"),
                &format!("192.0.{subnet}.0/24"),
                NetworkSegmentType::HostInband,
                AllocationStrategy::Dynamic,
            ),
            &mut setup,
            NetworkSegmentControllerState::Ready,
        )
        .await?;
        let other_interface = create_without_addresses(
            &mut setup,
            &segment,
            &other_mac,
            false,
            InterfaceType::Data,
            None,
        )
        .await?;
        associate_interface_with_machine(
            &other_interface.id,
            MachineInterfaceAssociation::Machine(*host_id.as_machine_id()),
            &mut setup,
        )
        .await?;
        db::predicted_machine_interface::create(
            NewPredictedMachineInterface {
                machine_id: &host_id,
                mac_address: predicted_mac,
                expected_network_segment_type: NetworkSegmentType::HostInband,
                boot_interface_id: Some("NIC.Embedded.1-1-1"),
                // The delayed request retains this flag from before Operator selection.
                primary_interface: prediction_primary,
            },
            &mut setup,
        )
        .await?;
        setup.commit().await?;

        // Cache the prediction as a second DHCP request does, then let the first request adopt the
        // NIC and consume it.
        let mut adoption = pool.begin().await?;
        let cached_prediction =
            db::predicted_machine_interface::find_by_mac_address(&mut *adoption, predicted_mac)
                .await?
                .expect("pending prediction");
        let locked_segments = [segment.id];
        lock_network_segments_exclusive(&mut adoption, &locked_segments).await?;
        // Supply the opposite cached flag for the first request to prove promotion reads the
        // still-live prediction.
        let mut first_request_prediction = cached_prediction.clone();
        first_request_prediction.primary_interface = !prediction_primary;
        move_predicted_machine_interface_to_machine(
            &mut adoption,
            &first_request_prediction,
            relay_ip,
            None,
            &locked_segments,
            true,
        )
        .await?;
        adoption.commit().await?;

        // Reload adoption and prediction cleanup before establishing the later Operator choice.
        let adopted = find_by_mac_address(&pool, predicted_mac)
            .await?
            .into_iter()
            .next()
            .expect("adopted NIC");
        assert_eq!(adopted.machine_id, Some(*host_id.as_machine_id()));
        assert_eq!(adopted.primary_interface, prediction_primary);
        assert!(
            db::predicted_machine_interface::find_by_mac_address(&pool, predicted_mac)
                .await?
                .is_none()
        );

        // Commit the explicit networking selection and an independent boot choice before the
        // delayed request resumes.
        let operator_primary_id = if prediction_primary {
            other_interface.id
        } else {
            adopted.id
        };
        let mut selection = pool.begin().await?;
        lock_network_segments_exclusive(&mut selection, &locked_segments).await?;
        find_by_machine_id_for_update(&mut selection, host_id.as_machine_id()).await?;
        db::machine_desired_boot_interface::lock(&mut selection, &host_id).await?;
        // Clear the adopted NIC first so selecting the other NIC satisfies the unique-primary
        // constraint.
        set_primary_interface(&adopted.id, false, &mut selection).await?;
        set_primary_interface(&operator_primary_id, true, &mut selection).await?;
        set_primary_interface_selection(
            &mut selection,
            &host_id,
            InterfaceSelectionSource::Operator,
            true,
        )
        .await?;
        bump_network_config_version(&mut selection, &host_id).await?;
        let selected_boot = db::machine_desired_boot_interface::set(
            &mut selection,
            &host_id,
            &MachineBootInterfaceTarget::MacOnly(other_mac),
            InterfaceSelectionSource::Operator,
        )
        .await?;
        // Verify this desired generation before replay so clearing a stored observation cannot pass
        // as unchanged absence.
        assert_eq!(
            db::machine_desired_boot_interface::mark_verified(
                &mut selection,
                &host_id,
                selected_boot.desired.version,
                chrono::Utc::now(),
            )
            .await?,
            db::ConditionalWrite::Applied(())
        );
        selection.commit().await?;

        // Reload Operator provenance so replay compares against the persisted source and decision
        // time.
        let before = db::machine::find_one(&pool, &host_id, Default::default())
            .await?
            .expect("Operator-selected host");
        let operator_selection = before
            .config
            .primary_interface_selection
            .expect("Operator decision");
        assert_eq!(
            operator_selection.source,
            InterfaceSelectionSource::Operator
        );
        assert!(operator_selection.updated_at.is_some());
        // Check the persisted verification names this desired generation before testing that replay
        // preserves it.
        let verified_boot = before
            .status
            .boot_interface_status_observation
            .as_ref()
            .expect("verified Operator boot target");
        assert_eq!(verified_boot.config_version, selected_boot.desired.version);
        assert!(!verified_boot.assumed);

        // Reuse the consumed prediction under the normal promotion locks, matching the delayed DHCP
        // call's cached argument.
        let mut delayed = pool.begin().await?;
        lock_network_segments_exclusive(&mut delayed, &locked_segments).await?;
        move_predicted_machine_interface_to_machine(
            &mut delayed,
            &cached_prediction,
            relay_ip,
            None,
            &locked_segments,
            true,
        )
        .await?;
        delayed.commit().await?;

        // Reload both NICs and their decisions so lost attribution cannot hide behind unchanged
        // boot intent.
        let after = db::machine::find_one(&pool, &host_id, Default::default())
            .await?
            .expect("host after delayed DHCP");
        assert_eq!(after.status.interfaces.len(), 2);
        assert!(after.status.interfaces.iter().all(|row| {
            row.machine_id == Some(*host_id.as_machine_id())
                && [adopted.id, other_interface.id].contains(&row.id)
        }));
        let primary_ids: Vec<_> = after
            .status
            .interfaces
            .iter()
            .filter(|row| row.primary_interface)
            .map(|row| row.id)
            .collect();
        assert_eq!(primary_ids, [operator_primary_id]);
        assert_eq!(
            after.config.primary_interface_selection,
            Some(operator_selection)
        );
        type PrimarySelectionDecision = (
            MachineInterfaceId,
            bool,
            Option<InterfaceSelectionSource>,
            Option<chrono::DateTime<chrono::Utc>>,
        );
        let decisions: Vec<PrimarySelectionDecision> = sqlx::query_as(
            "SELECT id, primary_interface, primary_selection_source, primary_selection_updated_at
             FROM machine_interfaces WHERE machine_id = $1",
        )
        .bind(host_id)
        .fetch_all(&pool)
        .await?;
        assert_eq!(decisions.len(), 2);
        for (interface_id, primary, source, updated_at) in decisions {
            let expected = if interface_id == operator_primary_id {
                (
                    true,
                    Some(InterfaceSelectionSource::Operator),
                    operator_selection.updated_at,
                )
            } else {
                (false, None, None)
            };
            assert_eq!((primary, source, updated_at), expected);
        }

        // Preserve both boot authority and network publication while finishing consumed-prediction
        // bookkeeping.
        assert_eq!(
            after.config.boot_interface_selection,
            before.config.boot_interface_selection
        );
        assert_eq!(
            after
                .config
                .desired_boot_interface
                .as_ref()
                .map(|desired| (&desired.value, desired.version)),
            before
                .config
                .desired_boot_interface
                .as_ref()
                .map(|desired| (&desired.value, desired.version))
        );
        assert_eq!(
            after.status.boot_interface_status_observation,
            before.status.boot_interface_status_observation
        );
        assert_eq!(after.network_config.version, before.network_config.version);
        assert!(
            db::predicted_machine_interface::find_by_mac_address(&pool, predicted_mac)
                .await?
                .is_none()
        );
    }
    Ok(())
}
