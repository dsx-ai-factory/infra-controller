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

use std::net::IpAddr;

use carbide_network::ip::IdentifyAddressFamily;
use carbide_uuid::machine::MachineInterfaceId;
use carbide_uuid::network::NetworkSegmentId;
use db::TransactionVending as _;
use mac_address::MacAddress;
use model::allocation_type::AllocationType;
use rpc::forge::ExpectedInterfaceIpAllocation as Policy;
use rpc::forge::forge_server::Forge;
use tonic::Request;

use super::common::api_fixtures::{FIXTURE_DHCP_RELAY_ADDRESS, create_test_env};
use super::common::postgres::wait_for_blocked_query;
use super::common::rpc_builder::DhcpDiscovery;
use super::machine_dhcp::{
    RPC_MESSAGE_KIND_V6_INFO_REQUEST, RPC_MESSAGE_KIND_V6_SOLICIT, add_ipv6_prefix,
    create_admin_network_segment_with_id, dhcpv6_discovery, enable_slaac_eui64_inference,
    expected_slaac_address,
};

/// Read the persisted owner and marker, including a row without an interface.
/// `address` identifies the globally unique physical allocation in `pool`.
async fn address_owner(
    pool: &sqlx::PgPool,
    address: IpAddr,
) -> Result<
    (
        Option<MachineInterfaceId>,
        AllocationType,
        Option<MacAddress>,
    ),
    sqlx::Error,
> {
    sqlx::query_as("SELECT interface_id, allocation_type, reserved_by_mac FROM machine_interface_addresses WHERE address = $1")
        .bind(address)
        .fetch_one(pool)
        .await
}

/// Build one physical Host declaration. `mac` is distinct from its owning BMC;
/// each test supplies its policy explicitly so omission remains meaningful.
fn expected_host(mac: MacAddress, policy: Policy) -> rpc::forge::ExpectedMachine {
    rpc::forge::ExpectedMachine {
        bmc_mac_address: "02:00:00:00:01:41".into(),
        chassis_serial_number: "PRESERVED-41".into(),
        host_nics: vec![rpc::forge::ExpectedInterface {
            mac_address: Some(mac.to_string()),
            ip_allocation: Some(policy as i32),
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// Public configuration must learn and restore both families. Starting with an
/// options request proves that an observation alone creates no stateful owner;
/// later policy edits must not undo a reservation already learned in this life.
#[crate::sqlx_test]
async fn preserved_dhcp_parks_and_restores_each_family(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:00:41".parse()?;
    let expected = expected_host(mac, Policy::Preserved);
    env.api
        .add_expected_machine(Request::new(expected.clone()))
        .await?;
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:41::/64", None).await?;
    enable_slaac_eui64_inference(&pool, env.admin_segment()).await?;
    let discover_v4 = || {
        env.api
            .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
    };
    let discover_v6 = |kind| {
        env.api
            .discover_dhcp(dhcpv6_discovery(mac, "2001:db8:41::1", kind))
    };

    // Inspect the complete row set before any stateful request. Checking only
    // the expected SLAAC row would miss an accidental additional reservation.
    let observation = discover_v6(RPC_MESSAGE_KIND_V6_INFO_REQUEST)
        .await?
        .into_inner();
    assert!(observation.address.is_empty());
    let interface_id = observation.machine_interface_id.unwrap();
    let observed: Vec<(IpAddr, AllocationType, Option<MacAddress>)> = sqlx::query_as(
        "SELECT address, allocation_type, reserved_by_mac FROM machine_interface_addresses WHERE interface_id = $1 OR reserved_by_mac = $2 ORDER BY address",
    ).bind(interface_id).bind(mac).fetch_all(&pool).await?;
    assert_eq!(
        observed,
        vec![(
            expected_slaac_address("2001:db8:41::".parse()?, mac),
            AllocationType::Slaac,
            None
        )]
    );

    let v4 = discover_v4().await?.into_inner();
    let v6 = discover_v6(RPC_MESSAGE_KIND_V6_SOLICIT).await?.into_inner();
    assert_eq!(v4.machine_interface_id, Some(interface_id));
    assert_eq!(v6.machine_interface_id, Some(interface_id));
    let addresses = [v4.address.parse::<IpAddr>()?, v6.address.parse::<IpAddr>()?];
    assert!(addresses[0].is_ipv4() && addresses[1].is_ipv6());
    for address in addresses {
        assert_eq!(
            address_owner(&pool, address).await?,
            (Some(interface_id), AllocationType::Static, Some(mac))
        );
    }

    // The ordinary remove-address RPC cannot silently release learned ownership.
    let error = env
        .api
        .remove_static_address(Request::new(rpc::forge::RemoveStaticAddressRequest {
            interface_id: Some(interface_id),
            ip_address: v4.address.clone(),
        }))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains(&mac.to_string()));
    assert!(error.message().contains(
        "delete the owning interface to park the address, then release it with AdminReleaseReservedAddresses"
    ));
    assert_eq!(
        address_owner(&pool, addresses[0]).await?,
        (Some(interface_id), AllocationType::Static, Some(mac))
    );

    // A policy edit affects the next lifetime, not either active family.
    let mut dynamic = expected.clone();
    dynamic.host_nics[0].ip_allocation = Some(Policy::Dynamic as i32);
    env.api
        .update_expected_machine(Request::new(dynamic))
        .await?;
    assert_eq!(discover_v4().await?.into_inner().address, v4.address);
    assert_eq!(
        discover_v6(RPC_MESSAGE_KIND_V6_SOLICIT)
            .await?
            .into_inner()
            .address,
        v6.address
    );
    env.api
        .delete_interface(Request::new(rpc::forge::InterfaceDeleteQuery {
            id: Some(interface_id),
            mac_address: None,
        }))
        .await?;
    for address in addresses {
        assert_eq!(
            address_owner(&pool, address).await?,
            (None, AllocationType::Static, Some(mac))
        );
        assert!(
            db::dhcp_record::find_by_mac_address(
                &pool,
                &mac,
                &env.admin_segment(),
                address.address_family()
            )
            .await?
            .is_none()
        );
    }

    // Re-select Preserved before re-ingestion. Production DHCP must attach the
    // same rows to a new interface and retain the markers for the next deletion.
    env.api
        .update_expected_machine(Request::new(expected))
        .await?;
    // Restoration is a static assignment, even if the operator has since
    // disabled new dynamic allocations on this segment.
    sqlx::query("UPDATE network_segments SET allocation_strategy = 'reserved' WHERE id = $1")
        .bind(env.admin_segment())
        .execute(&pool)
        .await?;
    let restored_v4 = discover_v4().await?.into_inner();
    let restored_v6 = discover_v6(RPC_MESSAGE_KIND_V6_SOLICIT).await?.into_inner();
    assert_eq!(restored_v4.address, v4.address);
    assert_eq!(restored_v6.address, v6.address);
    let restored_id = restored_v4.machine_interface_id.unwrap();
    assert_ne!(restored_id, interface_id);
    assert_eq!(restored_v6.machine_interface_id, Some(restored_id));
    for address in addresses {
        assert_eq!(
            address_owner(&pool, address).await?,
            (Some(restored_id), AllocationType::Static, Some(mac))
        );
    }
    Ok(())
}

/// A relay mismatch must retain ownership, not allocate a substitute. An
/// options-only observation on that wrong relay must not prevent restoration
/// once the client reaches the compatible segment, even if it inferred SLAAC.
#[crate::sqlx_test]
async fn preserved_restore_moves_only_an_uninitialized_observation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:00:42".parse()?;
    env.api
        .add_expected_machine(Request::new(expected_host(mac, Policy::Preserved)))
        .await?;
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:42::/64", None).await?;
    let other_segment = create_admin_network_segment_with_id(
        &env,
        NetworkSegmentId::new(),
        "other-observation",
        "198.51.100.0/24",
        "198.51.100.1",
    )
    .await?;
    add_ipv6_prefix(&pool, other_segment, "2001:db8:43::/64", None).await?;
    enable_slaac_eui64_inference(&pool, other_segment).await?;

    // Learn through the brand-new-interface path, then park through the API.
    let original = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:42::1",
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await?
        .into_inner();
    let address: IpAddr = original.address.parse()?;
    env.api
        .delete_interface(Request::new(rpc::forge::InterfaceDeleteQuery {
            id: original.machine_interface_id,
            mac_address: None,
        }))
        .await?;
    let error = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:43::1",
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains(&address.to_string()));
    assert_eq!(
        address_owner(&pool, address).await?,
        (None, AllocationType::Static, Some(mac))
    );
    assert!(
        db::machine_interface::find_by_mac_address(&pool, mac)
            .await?
            .is_empty()
    );

    // SLAAC records observation, not initialization of the stateful family.
    let observed = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:43::1",
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
        ))
        .await?
        .into_inner();
    assert!(observed.address.is_empty());
    let observed_id = observed.machine_interface_id.unwrap();
    let observed_addresses =
        db::machine_interface_address::find_for_interface(&pool, observed_id).await?;
    assert_eq!(observed_addresses.len(), 1);
    assert_eq!(observed_addresses[0].allocation_type, AllocationType::Slaac);
    assert_eq!(
        observed_addresses[0].address,
        expected_slaac_address("2001:db8:43::".parse()?, mac)
    );
    assert_eq!(
        db::machine_interface::find_one(&pool, observed_id)
            .await?
            .segment_id,
        other_segment
    );
    let restored = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:42::1",
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await?
        .into_inner();
    assert_eq!(restored.address, original.address);
    assert_eq!(restored.machine_interface_id, Some(observed_id));
    let interface = db::machine_interface::find_one(&pool, observed_id).await?;
    assert_eq!(interface.segment_id, env.admin_segment());
    assert_eq!(interface.addresses, vec![address]);
    assert_eq!(
        address_owner(&pool, address).await?,
        (Some(observed_id), AllocationType::Static, Some(mac))
    );

    // A first IPv4 request must not move the interface away from its now-live
    // IPv6 family, even when IPv4 has a compatible park on the other relay.
    let sibling: IpAddr = "198.51.100.100".parse()?;
    let mut txn = pool.txn_begin().await?;
    db::machine_interface_address::insert_reserved(&mut txn, mac, sibling, AllocationType::Static)
        .await?;
    txn.commit().await?;
    assert!(
        env.api
            .discover_dhcp(DhcpDiscovery::builder(mac, "198.51.100.1").tonic_request())
            .await
            .is_err()
    );
    assert_eq!(
        db::machine_interface::find_one(&pool, observed_id)
            .await?
            .segment_id,
        env.admin_segment()
    );
    assert_eq!(
        address_owner(&pool, address).await?,
        (Some(observed_id), AllocationType::Static, Some(mac))
    );
    assert_eq!(
        address_owner(&pool, sibling).await?,
        (None, AllocationType::Static, Some(mac))
    );
    Ok(())
}

/// Explicit Dynamic and Retained may replace a park even when INFO_REQUEST
/// observed a different relay first. The new lease must have no MAC marker.
#[crate::sqlx_test]
async fn preserved_dynamic_supersession_moves_an_uninitialized_observation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:42::/64", None).await?;
    let other_segment = create_admin_network_segment_with_id(
        &env,
        NetworkSegmentId::new(),
        "supersession-observation",
        "198.51.100.0/24",
        "198.51.100.1",
    )
    .await?;
    add_ipv6_prefix(&pool, other_segment, "2001:db8:43::/64", None).await?;
    enable_slaac_eui64_inference(&pool, other_segment).await?;

    // Both explicit non-Fixed policies release the old reservation, but they
    // persist different allocation types on the replacement.
    for (mac, policy, allocation_type, parked) in [
        (
            "02:00:00:00:42:01",
            Policy::Dynamic,
            AllocationType::Dhcp,
            "2001:db8:42::ff01",
        ),
        (
            "02:00:00:00:42:02",
            Policy::Retained,
            AllocationType::Static,
            "2001:db8:42::ff02",
        ),
    ] {
        let mac: MacAddress = mac.parse()?;
        let parked: IpAddr = parked.parse()?;
        let mut expected = expected_host(mac, Policy::Preserved);
        expected.bmc_mac_address = format!("02:00:00:01:42:{:02x}", mac.bytes()[5]);
        env.api
            .add_expected_machine(Request::new(expected.clone()))
            .await?;
        let mut txn = pool.txn_begin().await?;
        db::machine_interface_address::insert_reserved(
            &mut txn,
            mac,
            parked,
            AllocationType::Static,
        )
        .await?;
        txn.commit().await?;
        let observation = env
            .api
            .discover_dhcp(dhcpv6_discovery(
                mac,
                "2001:db8:43::1",
                RPC_MESSAGE_KIND_V6_INFO_REQUEST,
            ))
            .await?
            .into_inner();

        expected.host_nics[0].ip_allocation = Some(policy as i32);
        env.api
            .update_expected_machine(Request::new(expected))
            .await?;
        let assigned = env
            .api
            .discover_dhcp(dhcpv6_discovery(
                mac,
                "2001:db8:42::1",
                RPC_MESSAGE_KIND_V6_SOLICIT,
            ))
            .await?
            .into_inner();
        assert_eq!(
            assigned.machine_interface_id,
            observation.machine_interface_id
        );
        assert_eq!(
            address_owner(&pool, assigned.address.parse()?).await?,
            (assigned.machine_interface_id, allocation_type, None)
        );
        assert!(
            db::machine_interface_address::find_reserved(&pool, Some(mac), None)
                .await?
                .is_empty()
        );
        let interface =
            db::machine_interface::find_one(&pool, assigned.machine_interface_id.unwrap()).await?;
        assert_eq!(interface.segment_id, env.admin_segment());
        assert_eq!(
            interface.addresses,
            vec![assigned.address.parse::<IpAddr>()?]
        );
    }
    Ok(())
}

/// Fixed supersession must use DHCP's owner: a top-level BMC takes precedence,
/// then the lowest-ID nested declaration. Rejection must preserve inventory and
/// the reserved address in both Core and Site Explorer; the owner may replace it.
#[crate::sqlx_test]
async fn preserved_fixed_preallocation_respects_the_dhcp_owner(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:42:03".parse()?;
    let bmc_owner = rpc::forge::ExpectedMachine {
        bmc_mac_address: mac.to_string(),
        chassis_serial_number: "BMC-RESERVATION-OWNER".into(),
        bmc_ip_allocation: Some(rpc::forge::BmcIpAllocationType::Preserved as i32),
        ..Default::default()
    };
    let mut nested_owner = expected_host(mac, Policy::Preserved);
    nested_owner.bmc_mac_address = "02:00:00:00:42:04".into();
    nested_owner.chassis_serial_number = "NESTED-RESERVATION-OWNER".into();
    nested_owner.host_nics[0].role = Some(rpc::forge::ExpectedInterfaceRole::Host as i32);
    let parked: IpAddr = "192.0.2.143".parse()?;
    let mut txn = pool.txn_begin().await?;
    db::machine_interface_address::insert_reserved(&mut txn, mac, parked, AllocationType::Static)
        .await?;
    txn.commit().await?;

    // Reverse the UUID ordering for the BMC case so precedence cannot pass by
    // chance. Explicit Host roles prevent ReplaceAll from inheriting the prior
    // BMC role when the IDs swap; the parked address stays unchanged.
    for (mut owner, owner_id, conflicting_id) in [(bmc_owner, 2, 1), (nested_owner.clone(), 1, 2)] {
        owner.id = Some(rpc::common::Uuid {
            value: uuid::Uuid::from_u128(owner_id).to_string(),
        });
        let mut conflicting = expected_host(mac, Policy::Dynamic);
        conflicting.host_nics[0].role = Some(rpc::forge::ExpectedInterfaceRole::Host as i32);
        conflicting.id = Some(rpc::common::Uuid {
            value: uuid::Uuid::from_u128(conflicting_id).to_string(),
        });
        env.api
            .replace_all_expected_machines(Request::new(rpc::forge::ExpectedMachineList {
                expected_machines: vec![owner, conflicting.clone()],
                allow_delete_with_actual_inventory: false,
            }))
            .await?;
        let mut txn = pool.txn_begin().await?;
        assert_eq!(
            db::expected_machine::find_for_dhcp(&mut txn, mac)
                .await?
                .unwrap()
                .id,
            Some(uuid::Uuid::from_u128(owner_id))
        );
        txn.rollback().await?;

        conflicting.host_nics[0].ip_allocation = Some(Policy::Fixed as i32);
        conflicting.host_nics[0].fixed_ip = Some("192.0.2.243".into());
        let error = env
            .api
            .update_expected_machine(Request::new(conflicting.clone()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert!(
            error
                .message()
                .contains(&uuid::Uuid::from_u128(owner_id).to_string())
        );
        assert_eq!(
            address_owner(&pool, parked).await?,
            (None, AllocationType::Static, Some(mac))
        );
        assert!(
            db::machine_interface::find_by_mac_address(&pool, mac)
                .await?
                .is_empty()
        );
        let stored = db::expected_machine::find_by_bmc_mac_address(
            &pool,
            conflicting.bmc_mac_address.parse()?,
        )
        .await?
        .unwrap();
        assert_eq!(
            stored.data.interfaces[0].ip_allocation,
            Some(model::expected_machine::ExpectedInterfaceIpAllocation::Dynamic)
        );

        // Add/ReplaceAll may store a declaration without preallocating. Site
        // Explorer must reject the same conflicting intent when it later applies it.
        let mut stored = stored;
        stored.data.interfaces[0].ip_allocation =
            Some(model::expected_machine::ExpectedInterfaceIpAllocation::Fixed);
        stored.data.interfaces[0].fixed_ip = Some("192.0.2.243".parse()?);
        let mut txn = pool.txn_begin().await?;
        db::expected_machine::update(&mut txn, &stored).await?;
        txn.commit().await?;
        carbide_site_explorer::try_apply_expected_interface(
            &pool,
            &stored,
            &stored.data.interfaces[0],
            None,
        )
        .await;
        assert_eq!(
            address_owner(&pool, parked).await?,
            (None, AllocationType::Static, Some(mac))
        );
        assert!(
            db::machine_interface::find_by_mac_address(&pool, mac)
                .await?
                .is_empty()
        );
    }

    // A legacy update selected by BMC MAC has no request UUID. The actual
    // nested owner must still be able to replace its park beside the conflict.
    nested_owner.host_nics[0].ip_allocation = Some(Policy::Fixed as i32);
    nested_owner.host_nics[0].fixed_ip = Some("192.0.2.243".into());
    env.api
        .update_expected_machine(Request::new(nested_owner))
        .await?;
    assert!(
        db::machine_interface_address::find_reserved(&pool, Some(mac), None)
            .await?
            .is_empty()
    );
    let interfaces = db::machine_interface::find_by_mac_address(&pool, mac).await?;
    assert_eq!(interfaces.len(), 1);
    assert_eq!(
        interfaces[0].addresses,
        vec!["192.0.2.243".parse::<IpAddr>()?]
    );
    Ok(())
}

/// An INFO_REQUEST may consume a DPU prediction, but cannot turn its Underlay
/// identity into permission to learn on Admin. A compatible Underlay park can
/// still move that addressless observation and retain its machine association.
#[crate::sqlx_test]
async fn preserved_predicted_dpu_keeps_its_segment_type_before_restoration(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    preserved_dpu_observation_order(pool, false).await
}

/// Discovery must give an earlier wrong-relay observation the same Underlay
/// identity as a prediction; associating the row must not strand its reservation.
#[crate::sqlx_test]
async fn preserved_dpu_restores_after_observation_precedes_discovery(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    preserved_dpu_observation_order(pool, true).await
}

/// Exercise OOB association on either side of INFO_REQUEST. `pool` supplies an
/// isolated fixture; `observe_first` selects discovery of an existing Admin
/// observation instead of consumption of an Underlay prediction.
async fn preserved_dpu_observation_order(
    pool: sqlx::PgPool,
    observe_first: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use model::machine::ManagedHostState;
    use model::network_segment::NetworkSegmentType;

    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:50:01".parse()?;
    let dpu = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x50; 32],
        MachineType::Dpu,
    );
    let observed_segment = create_admin_network_segment_with_id(
        &env,
        NetworkSegmentId::new(),
        "predicted-underlay",
        "198.51.100.0/24",
        "198.51.100.1",
    )
    .await?;
    let restored_segment = create_admin_network_segment_with_id(
        &env,
        NetworkSegmentId::new(),
        "restored-underlay",
        "203.0.113.0/24",
        "203.0.113.1",
    )
    .await?;
    // Both observations are infrastructure, but only these two satisfy the
    // prediction. The default Admin segment deliberately has the wrong type.
    sqlx::query("UPDATE network_segments SET network_segment_type = 'underlay' WHERE id = ANY($1)")
        .bind(&[observed_segment, restored_segment][..])
        .execute(&pool)
        .await?;
    add_ipv6_prefix(&pool, observed_segment, "2001:db8:50::/64", None).await?;
    add_ipv6_prefix(&pool, restored_segment, "2001:db8:51::/64", None).await?;
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:52::/64", None).await?;
    let mut txn = pool.txn_begin().await?;
    db::machine::create(
        &mut txn,
        None,
        &dpu,
        ManagedHostState::Ready,
        None,
        model::machine::CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    if !observe_first {
        db::predicted_machine_interface::create(
            model::predicted_machine_interface::NewPredictedMachineInterface {
                mac_address: mac,
                machine_id: &dpu,
                expected_network_segment_type: NetworkSegmentType::Underlay,
                boot_interface_id: None,
                primary_interface: true,
            },
            &mut txn,
        )
        .await?;
    }
    txn.commit().await?;
    let mut expected = expected_host(mac, Policy::Preserved);
    expected.host_nics[0].role = Some(rpc::forge::ExpectedInterfaceRole::DpuOs as i32);
    env.api.add_expected_machine(Request::new(expected)).await?;
    let observation = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            if observe_first {
                "2001:db8:52::1"
            } else {
                "2001:db8:50::1"
            },
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
        ))
        .await?
        .into_inner();
    let interface_id = observation.machine_interface_id.unwrap();
    assert_eq!(observation.machine_id, (!observe_first).then_some(dpu));
    if observe_first {
        let mut txn = pool.txn_begin().await?;
        assert!(
            db::machine_interface::ensure_dpu_oob_interface_ownership(&mut txn, &dpu, mac,).await?
        );
        txn.commit().await?;
    }
    assert!(
        db::predicted_machine_interface::find_by_mac_address(&pool, mac)
            .await?
            .is_none()
    );
    assert!(
        db::machine_interface_address::find_for_interface(&pool, interface_id)
            .await?
            .is_empty()
    );

    // Keep the park present during rejection, not just during the later restore.
    let parked: IpAddr = "2001:db8:51::100".parse()?;
    let mut txn = pool.txn_begin().await?;
    db::machine_interface_address::insert_reserved(&mut txn, mac, parked, AllocationType::Static)
        .await?;
    txn.commit().await?;
    assert!(
        env.api
            .discover_dhcp(dhcpv6_discovery(
                mac,
                "2001:db8:52::1",
                RPC_MESSAGE_KIND_V6_SOLICIT
            ))
            .await
            .is_err()
    );
    let unchanged = db::machine_interface::find_one(&pool, interface_id).await?;
    assert_eq!(
        unchanged.segment_id,
        if observe_first {
            env.admin_segment()
        } else {
            observed_segment
        }
    );
    assert!(unchanged.addresses.is_empty());
    assert_eq!(
        address_owner(&pool, parked).await?,
        (None, AllocationType::Static, Some(mac))
    );
    let restored = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:51::1",
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await?
        .into_inner();
    assert_eq!(restored.address, parked.to_string());
    assert_eq!(restored.machine_interface_id, Some(interface_id));
    assert_eq!(restored.machine_id, Some(dpu));
    let interface = db::machine_interface::find_one(&pool, interface_id).await?;
    assert_eq!(interface.segment_id, restored_segment);
    assert_eq!(interface.machine_id, Some(dpu));
    assert_eq!(
        address_owner(&pool, parked).await?,
        (Some(interface_id), AllocationType::Static, Some(mac))
    );
    Ok(())
}

/// Teardown can park an active lease after DHCP's initial lookup. If the new
/// allocation cannot produce a DHCP record, its staged release must roll back
/// even though the first snapshot described an already initialized interface.
#[crate::sqlx_test]
async fn preserved_concurrent_teardown_keeps_release_atomic_with_dhcp_record(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:49:01".parse()?;
    let mut expected = expected_host(mac, Policy::Preserved);
    env.api
        .add_expected_machine(Request::new(expected.clone()))
        .await?;
    let original = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
        .await?
        .into_inner();
    let address: IpAddr = original.address.parse()?;
    expected.host_nics[0].ip_allocation = Some(Policy::Dynamic as i32);
    env.api
        .update_expected_machine(Request::new(expected))
        .await?;
    let destination = create_admin_network_segment_with_id(
        &env,
        NetworkSegmentId::new(),
        "missing-dhcp-domain",
        "198.51.100.0/24",
        "198.51.100.1",
    )
    .await?;
    // Allocation can succeed here, but the DHCP view needs a domain.
    sqlx::query("UPDATE network_segments SET subdomain_id = NULL WHERE id = $1")
        .bind(destination)
        .execute(&pool)
        .await?;
    let mut gate = pool.txn_begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    db::machine_interface::lock_network_segments_exclusive(&mut gate, &[destination]).await?;
    let request = || DhcpDiscovery::builder(mac, "198.51.100.1").tonic_request();
    let discovery = env.api.discover_dhcp(request());
    tokio::pin!(discovery);
    tokio::select! {
        result = &mut discovery => panic!("DHCP did not wait for the destination lock: {result:?}"),
        _ = wait_for_blocked_query(&pool, blocker_pid, "pg_advisory_xact_lock") => {}
    }
    // The marker read preceded this real, independently committed teardown.
    env.api
        .delete_interface(Request::new(rpc::forge::InterfaceDeleteQuery {
            id: original.machine_interface_id,
            mac_address: None,
        }))
        .await?;
    assert_eq!(
        address_owner(&pool, address).await?,
        (None, AllocationType::Static, Some(mac))
    );
    gate.commit().await?;
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), &mut discovery)
        .await?
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
    assert!(error.message().contains("DHCP record"));
    assert_eq!(
        address_owner(&pool, address).await?,
        (None, AllocationType::Static, Some(mac))
    );
    assert!(
        db::machine_interface::find_by_mac_address(&pool, mac)
            .await?
            .is_empty()
    );

    // Repairing only the domain makes the same policy succeed and commits the release.
    sqlx::query("UPDATE network_segments SET subdomain_id = (SELECT subdomain_id FROM network_segments WHERE id = $1) WHERE id = $2")
        .bind(env.admin_segment()).bind(destination).execute(&pool).await?;
    let replacement = env.api.discover_dhcp(request()).await?.into_inner();
    assert_eq!(replacement.segment_id, Some(destination));
    assert!(
        db::machine_interface_address::find_reserved(&pool, Some(mac), None)
            .await?
            .is_empty()
    );
    assert_eq!(
        address_owner(&pool, replacement.address.parse()?).await?,
        (replacement.machine_interface_id, AllocationType::Dhcp, None)
    );
    Ok(())
}

/// A Fixed declaration applies to the next interface lifetime. If teardown
/// happens during the allocator wait, DHCP must retry rather than allocate a
/// dynamic substitute; the retry releases only the replaced family's reservation.
#[crate::sqlx_test]
async fn preserved_fixed_policy_survives_teardown_during_dhcp_wait(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    fixed_policy_survives_teardown_during_dhcp_wait(pool, Policy::Preserved).await
}

/// Fixed initialization must also retry when the deleted lifetime was Dynamic;
/// an absent reservation marker is not evidence that the interface still exists.
#[crate::sqlx_test]
async fn preserved_fixed_policy_survives_unmarked_teardown_during_dhcp_wait(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    fixed_policy_survives_teardown_during_dhcp_wait(pool, Policy::Dynamic).await
}

/// Exercise the same teardown boundary in `pool` with a marked or unmarked
/// initial `policy`. The IPv6 sibling stays parked in either case.
async fn fixed_policy_survives_teardown_during_dhcp_wait(
    pool: sqlx::PgPool,
    policy: Policy,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:49:06".parse()?;
    let mut expected = expected_host(mac, policy);
    env.api
        .add_expected_machine(Request::new(expected.clone()))
        .await?;
    let original = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
        .await?
        .into_inner();
    let original_address: IpAddr = original.address.parse()?;
    let sibling: IpAddr = "2001:db8:49::106".parse()?;
    let mut txn = pool.txn_begin().await?;
    db::machine_interface_address::insert_reserved(&mut txn, mac, sibling, AllocationType::Static)
        .await?;
    txn.commit().await?;
    let destination = create_admin_network_segment_with_id(
        &env,
        NetworkSegmentId::new(),
        "fixed-after-teardown",
        "198.51.100.0/24",
        "198.51.100.1",
    )
    .await?;
    let fixed: IpAddr = "198.51.100.40".parse()?;
    expected.host_nics[0].ip_allocation = Some(Policy::Fixed as i32);
    expected.host_nics[0].fixed_ip = Some(fixed.to_string());
    env.api
        .update_expected_machine(Request::new(expected))
        .await?;

    // The initialized interface skips Fixed preallocation before waiting here.
    let mut gate = pool.txn_begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    db::machine_interface::lock_network_segments_exclusive(&mut gate, &[destination]).await?;
    let request = || DhcpDiscovery::builder(mac, "198.51.100.1").tonic_request();
    let discovery = env.api.discover_dhcp(request());
    tokio::pin!(discovery);
    tokio::select! {
        result = &mut discovery => panic!("DHCP did not wait for the destination lock: {result:?}"),
        _ = wait_for_blocked_query(&pool, blocker_pid, "pg_advisory_xact_lock") => {}
    }
    env.api
        .delete_interface(Request::new(rpc::forge::InterfaceDeleteQuery {
            id: original.machine_interface_id,
            mac_address: None,
        }))
        .await?;
    gate.commit().await?;
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), &mut discovery)
        .await?
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("retry"));
    if policy == Policy::Preserved {
        assert_eq!(
            address_owner(&pool, original_address).await?,
            (None, AllocationType::Static, Some(mac))
        );
    } else {
        // Active-owner lookups also omit parked rows. Check storage directly
        // before the Fixed retry could release an incorrectly parked lease.
        let remains: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM machine_interface_addresses WHERE address = $1)",
        )
        .bind(original_address)
        .fetch_one(&pool)
        .await?;
        assert!(!remains);
    }
    assert_eq!(
        address_owner(&pool, sibling).await?,
        (None, AllocationType::Static, Some(mac))
    );
    assert!(
        db::machine_interface::find_by_mac_address(&pool, mac)
            .await?
            .is_empty()
    );

    // Retrying observes the new lifetime and uses the ordinary Fixed path.
    let assigned = env.api.discover_dhcp(request()).await?.into_inner();
    assert_eq!(assigned.address, fixed.to_string());
    assert_eq!(
        address_owner(&pool, fixed).await?,
        (assigned.machine_interface_id, AllocationType::Static, None)
    );
    let reserved = db::machine_interface_address::find_reserved(&pool, Some(mac), None).await?;
    assert_eq!(reserved.len(), 1);
    assert_eq!(reserved[0].address, sibling);
    assert_eq!(
        address_owner(&pool, sibling).await?,
        (None, AllocationType::Static, Some(mac))
    );
    Ok(())
}

/// ReplaceAll can recreate the same BMC with a different inventory UUID while
/// DHCP waits for its writer lock. Allocation must read the replacement policy,
/// not mistake the vanished UUID for missing inventory and fall back to Dynamic.
#[crate::sqlx_test]
async fn preserved_dhcp_uses_inventory_recreated_by_replace_all(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    dhcp_uses_replaced_inventory(pool, true).await
}

/// An unchanged inventory UUID does not mean the owner BMC MAC is unchanged.
/// DHCP must find the requesting NIC again after ReplaceAll commits the edit.
#[crate::sqlx_test]
async fn preserved_dhcp_uses_inventory_with_replaced_bmc_mac(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    dhcp_uses_replaced_inventory(pool, false).await
}

/// Pause ReplaceAll storage in `pool` while changing either its inventory UUID
/// (`replace_id`) or BMC key. The request MAC and intended policy stay explicit.
async fn dhcp_uses_replaced_inventory(
    pool: sqlx::PgPool,
    replace_id: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:49:07".parse()?;
    env.api
        .add_expected_machine(Request::new(expected_host(mac, Policy::Dynamic)))
        .await?;
    let mut replacement = pool.txn_begin().await?;
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *replacement)
        .await?;
    let mut machines = db::expected_machine::find_all_for_replace(&mut replacement).await?;
    let machine = machines
        .iter_mut()
        .find(|machine| {
            machine
                .data
                .interfaces
                .iter()
                .any(|interface| interface.mac_address == Some(mac))
        })
        .unwrap();
    let original_id = machine.id;
    let original_bmc = machine.bmc_mac_address;
    if replace_id {
        machine.id = None;
    } else {
        machine.bmc_mac_address = "02:00:00:00:01:42".parse()?;
    }
    machine.data.interfaces[0].ip_allocation =
        Some(model::expected_machine::ExpectedInterfaceIpAllocation::Preserved);

    // Use ReplaceAll's storage operations to pause after its table lock, while
    // DHCP can still read the old owner and then wait for that lock to commit.
    let discovery = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request());
    tokio::pin!(discovery);
    tokio::select! {
        result = &mut discovery => panic!("DHCP did not wait for inventory replacement: {result:?}"),
        _ = wait_for_blocked_query(&pool, blocker_pid, "LOCK TABLE expected_machines IN ROW EXCLUSIVE MODE") => {}
    }
    db::expected_machine::clear(&mut replacement).await?;
    for machine in machines {
        db::expected_machine::create(&mut replacement, machine).await?;
    }
    replacement.commit().await?;

    // The changed identity and marked lease prove the locked read used current intent.
    let assigned = tokio::time::timeout(std::time::Duration::from_secs(5), &mut discovery)
        .await??
        .into_inner();
    let current = db::expected_machine::find_by_interface_mac_address(&pool, mac)
        .await?
        .unwrap();
    assert_eq!(current.id != original_id, replace_id);
    assert_eq!(current.bmc_mac_address != original_bmc, !replace_id);
    assert_eq!(
        address_owner(&pool, assigned.address.parse()?).await?,
        (
            assigned.machine_interface_id,
            AllocationType::Static,
            Some(mac)
        )
    );
    Ok(())
}

/// ReplaceAll stores Fixed intent without preallocation. An INFO_REQUEST must
/// neither release its earlier reservation nor strand it on a foreign segment;
/// the following compatible stateful request replaces only that family's address.
#[crate::sqlx_test]
async fn preserved_fixed_supersession_waits_for_stateful_dhcpv6(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:49:02".parse()?;
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:49::/64", None).await?;
    let parked: IpAddr = "2001:db8:49::100".parse()?;
    let fixed: IpAddr = "2001:db8:49::200".parse()?;
    let sibling: IpAddr = "192.0.2.102".parse()?;
    let mut txn = pool.txn_begin().await?;
    for address in [parked, sibling] {
        db::machine_interface_address::insert_reserved(
            &mut txn,
            mac,
            address,
            AllocationType::Static,
        )
        .await?;
    }
    txn.commit().await?;
    let mut expected = expected_host(mac, Policy::Fixed);
    expected.host_nics[0].fixed_ip = Some(fixed.to_string());
    env.api
        .replace_all_expected_machines(Request::new(rpc::forge::ExpectedMachineList {
            expected_machines: vec![expected],
            allow_delete_with_actual_inventory: false,
        }))
        .await?;
    let foreign_segment = create_admin_network_segment_with_id(
        &env,
        NetworkSegmentId::new(),
        "foreign-fixed-observation",
        "198.51.100.0/24",
        "198.51.100.1",
    )
    .await?;
    add_ipv6_prefix(&pool, foreign_segment, "2001:db8:50::/64", None).await?;
    enable_slaac_eui64_inference(&pool, foreign_segment).await?;
    // A foreign observation must not create a SLAAC-bearing interface that
    // would prevent ordinary Fixed preallocation on the destination segment.
    let error = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:50::1",
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains(&fixed.to_string()));
    assert!(
        db::machine_interface::find_by_mac_address(&pool, mac)
            .await?
            .is_empty()
    );
    for address in [parked, sibling] {
        assert_eq!(
            address_owner(&pool, address).await?,
            (None, AllocationType::Static, Some(mac))
        );
    }

    // An options request on the destination is harmless; only SOLICIT releases.
    let observed = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:49::1",
            RPC_MESSAGE_KIND_V6_INFO_REQUEST,
        ))
        .await?
        .into_inner();
    assert!(observed.address.is_empty());
    assert!(
        db::machine_interface_address::find_for_interface(
            &pool,
            observed.machine_interface_id.unwrap()
        )
        .await?
        .is_empty()
    );
    assert_eq!(
        address_owner(&pool, parked).await?,
        (None, AllocationType::Static, Some(mac))
    );
    let assigned = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:49::1",
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await?
        .into_inner();
    assert_eq!(assigned.address, fixed.to_string());
    assert_eq!(assigned.machine_interface_id, observed.machine_interface_id);
    let reserved = db::machine_interface_address::find_reserved(&pool, Some(mac), None).await?;
    assert_eq!(reserved.len(), 1);
    assert_eq!(reserved[0].address, sibling);
    assert_eq!(
        address_owner(&pool, sibling).await?,
        (None, AllocationType::Static, Some(mac))
    );
    assert_eq!(
        address_owner(&pool, fixed).await?,
        (assigned.machine_interface_id, AllocationType::Static, None)
    );
    Ok(())
}

/// IPv6 options cannot pin an uninitialized interface away from a pending IPv4
/// Fixed replacement. An observation made before the policy edit can move, but
/// the IPv6 reservation must survive the IPv4 replacement.
#[crate::sqlx_test]
async fn preserved_ipv4_fixed_replacement_moves_an_earlier_ipv6_observation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:49:08".parse()?;
    let parked: IpAddr = "192.0.2.108".parse()?;
    let sibling: IpAddr = "2001:db8:49::108".parse()?;
    let fixed: IpAddr = "198.51.100.40".parse()?;
    let destination = create_admin_network_segment_with_id(
        &env,
        NetworkSegmentId::new(),
        "fixed-after-ipv6-observation",
        "198.51.100.0/24",
        "198.51.100.1",
    )
    .await?;
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:49::/64", None).await?;
    enable_slaac_eui64_inference(&pool, env.admin_segment()).await?;
    let mut txn = pool.txn_begin().await?;
    for address in [parked, sibling] {
        db::machine_interface_address::insert_reserved(
            &mut txn,
            mac,
            address,
            AllocationType::Static,
        )
        .await?;
    }
    txn.commit().await?;
    let mut fixed_declaration = expected_host(mac, Policy::Fixed);
    fixed_declaration.host_nics[0].fixed_ip = Some(fixed.to_string());
    env.api
        .replace_all_expected_machines(Request::new(rpc::forge::ExpectedMachineList {
            expected_machines: vec![fixed_declaration.clone()],
            allow_delete_with_actual_inventory: false,
        }))
        .await?;

    // The request family is IPv6, but the pending Fixed address is IPv4.
    let observation_request =
        || dhcpv6_discovery(mac, "2001:db8:49::1", RPC_MESSAGE_KIND_V6_INFO_REQUEST);
    let error = env
        .api
        .discover_dhcp(observation_request())
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains(&fixed.to_string()));
    assert!(
        db::machine_interface::find_by_mac_address(&pool, mac)
            .await?
            .is_empty()
    );

    // A policy can change after observation, so rejection alone is not enough.
    env.api
        .replace_all_expected_machines(Request::new(rpc::forge::ExpectedMachineList {
            expected_machines: vec![expected_host(mac, Policy::Preserved)],
            allow_delete_with_actual_inventory: false,
        }))
        .await?;
    let observed = env
        .api
        .discover_dhcp(observation_request())
        .await?
        .into_inner();
    let observed_id = observed.machine_interface_id.unwrap();
    let addresses = db::machine_interface_address::find_for_interface(&pool, observed_id).await?;
    assert_eq!(addresses.len(), 1);
    assert_eq!(addresses[0].allocation_type, AllocationType::Slaac);
    for address in [parked, sibling] {
        assert_eq!(
            address_owner(&pool, address).await?,
            (None, AllocationType::Static, Some(mac))
        );
    }
    env.api
        .replace_all_expected_machines(Request::new(rpc::forge::ExpectedMachineList {
            expected_machines: vec![fixed_declaration],
            allow_delete_with_actual_inventory: false,
        }))
        .await?;

    let assigned = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, "198.51.100.1").tonic_request())
        .await?
        .into_inner();
    assert_eq!(assigned.address, fixed.to_string());
    assert_eq!(assigned.machine_interface_id, Some(observed_id));
    let interface = db::machine_interface::find_one(&pool, observed_id).await?;
    assert_eq!(interface.segment_id, destination);
    assert_eq!(interface.addresses, vec![fixed]);
    assert_eq!(
        address_owner(&pool, fixed).await?,
        (Some(observed_id), AllocationType::Static, None)
    );
    let reserved = db::machine_interface_address::find_reserved(&pool, Some(mac), None).await?;
    assert_eq!(reserved.len(), 1);
    assert_eq!(reserved[0].address, sibling);
    assert_eq!(
        address_owner(&pool, sibling).await?,
        (None, AllocationType::Static, Some(mac))
    );
    Ok(())
}

/// Scalar Host BMC Fixed retains its legacy external-address fallback. A
/// missing DHCP record must not undo the successful static replacement that
/// discovery relies on, even when it supersedes an earlier reservation.
#[crate::sqlx_test]
async fn preserved_scalar_fixed_bmc_keeps_external_preallocation(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:49:03".parse()?;
    let parked: IpAddr = "192.0.2.103".parse()?;
    let external: IpAddr = "203.0.113.103".parse()?;
    let mut txn = pool.txn_begin().await?;
    db::machine_interface_address::insert_reserved(&mut txn, mac, parked, AllocationType::Static)
        .await?;
    txn.commit().await?;
    // ReplaceAll records inventory without running fixed preallocation first.
    env.api
        .replace_all_expected_machines(Request::new(rpc::forge::ExpectedMachineList {
            expected_machines: vec![rpc::forge::ExpectedMachine {
                bmc_mac_address: mac.to_string(),
                chassis_serial_number: "PRESERVED-EXTERNAL-BMC".into(),
                bmc_ip_address: Some(external.to_string()),
                bmc_ip_allocation: Some(rpc::forge::BmcIpAllocationType::Fixed as i32),
                ..Default::default()
            }],
            allow_delete_with_actual_inventory: false,
        }))
        .await?;
    let error = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
    assert!(error.message().contains("DHCP"));
    let interfaces = db::machine_interface::find_by_mac_address(&pool, mac).await?;
    assert_eq!(interfaces.len(), 1);
    assert_eq!(interfaces[0].addresses, vec![external]);
    assert_eq!(
        address_owner(&pool, external).await?,
        (Some(interfaces[0].id), AllocationType::Static, None)
    );
    assert!(
        db::machine_interface_address::find_reserved(&pool, Some(mac), None)
            .await?
            .is_empty()
    );
    Ok(())
}

/// Expiration is renewal, not another first allocation. A later Preserved edit
/// must not mark a Dynamic lease, either while it is active or after it expires.
#[crate::sqlx_test]
async fn preserved_policy_edit_does_not_change_dhcp_renewal(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use super::common::api_fixtures::{TestEnvOverrides, create_test_env_with_overrides};
    let env = create_test_env_with_overrides(
        pool.clone(),
        TestEnvOverrides {
            dhcp_lease_expiry_handling: Some(true),
            ..Default::default()
        },
    )
    .await;
    let mac: MacAddress = "02:00:00:00:49:04".parse()?;
    let mut expected = expected_host(mac, Policy::Dynamic);
    env.api
        .add_expected_machine(Request::new(expected.clone()))
        .await?;
    let discover = || {
        env.api
            .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
    };
    let first = discover().await?.into_inner();
    let id = first.machine_interface_id.unwrap();
    expected.host_nics[0].ip_allocation = Some(Policy::Preserved as i32);
    env.api
        .update_expected_machine(Request::new(expected))
        .await?;
    assert_eq!(discover().await?.into_inner().address, first.address);
    assert_eq!(
        address_owner(&pool, first.address.parse()?).await?,
        (Some(id), AllocationType::Dhcp, None)
    );

    // Exercise the real expiry endpoint and reload, so this is not merely an
    // ordinary renew that happens to leave an existing row alone.
    env.api
        .expire_dhcp_lease(Request::new(rpc::forge::ExpireDhcpLeaseRequest {
            ip_address: first.address,
            mac_address: Some(mac.to_string()),
        }))
        .await?;
    assert!(
        db::machine_interface_address::find_for_interface(&pool, id)
            .await?
            .is_empty()
    );
    let renewed = discover().await?.into_inner();
    assert_eq!(renewed.machine_interface_id, Some(id));
    assert_eq!(
        address_owner(&pool, renewed.address.parse()?).await?,
        (Some(id), AllocationType::Dhcp, None)
    );
    Ok(())
}

/// A failed IPv6 allocation cannot pin its policy. Correcting inventory before
/// retry must take effect for IPv6 while preserving the live IPv4 reservation.
#[crate::sqlx_test]
async fn preserved_failed_family_uses_the_policy_at_success(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:00:44".parse()?;
    let mut expected = expected_host(mac, Policy::Preserved);
    env.api
        .add_expected_machine(Request::new(expected.clone()))
        .await?;
    let v4 = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
        .await?
        .into_inner();
    let interface_id = v4.machine_interface_id.unwrap();
    let v4_address: IpAddr = v4.address.parse()?;

    // Exhaust this tiny pool by reserving all four addresses. This fails in
    // allocation, after the handler has selected the current Preserved policy.
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:44::/126", None).await?;
    sqlx::query(
        "UPDATE network_prefixes SET num_reserved = 4 WHERE segment_id = $1 AND family(prefix) = 6",
    )
    .bind(env.admin_segment())
    .execute(&pool)
    .await?;
    let error = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:44::1",
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::ResourceExhausted);
    assert_eq!(
        db::machine_interface::find_one(&pool, interface_id)
            .await?
            .addresses,
        vec![v4_address]
    );

    expected.host_nics[0].ip_allocation = Some(Policy::Dynamic as i32);
    env.api
        .update_expected_machine(Request::new(expected))
        .await?;
    sqlx::query(
        "UPDATE network_prefixes SET num_reserved = 0 WHERE segment_id = $1 AND family(prefix) = 6",
    )
    .bind(env.admin_segment())
    .execute(&pool)
    .await?;
    let v6 = env
        .api
        .discover_dhcp(dhcpv6_discovery(
            mac,
            "2001:db8:44::1",
            RPC_MESSAGE_KIND_V6_SOLICIT,
        ))
        .await?
        .into_inner();
    assert_eq!(v6.machine_interface_id, Some(interface_id));
    assert_eq!(
        address_owner(&pool, v6.address.parse()?).await?,
        (Some(interface_id), AllocationType::Dhcp, None)
    );
    assert_eq!(
        address_owner(&pool, v4_address).await?,
        (Some(interface_id), AllocationType::Static, Some(mac))
    );
    Ok(())
}

/// Only an explicit replacement policy releases the prior lifetime's address,
/// and only for the family being allocated. Omitted/inferred policies retain
/// the reservation; Retained still releases its new lease on normal deletion.
#[crate::sqlx_test]
async fn preserved_supersession_requires_an_explicit_policy(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    for (index, (policy, fixed, release, allocation_type)) in [
        (Some(Policy::Dynamic), false, true, AllocationType::Dhcp),
        (Some(Policy::Retained), false, true, AllocationType::Static),
        (Some(Policy::Fixed), true, true, AllocationType::Static),
        (None, false, false, AllocationType::Dhcp),
        (None, true, false, AllocationType::Static),
    ]
    .into_iter()
    .enumerate()
    {
        let mac: MacAddress = format!("02:00:00:00:45:{index:02x}").parse()?;
        let parked: IpAddr = format!("192.0.2.{}", 100 + index).parse()?;
        let sibling: IpAddr = format!("2001:db8:45::{index}").parse()?;
        let fixed_address = format!("192.0.2.{}", 200 + index);
        // Seed the already-shipped parked representation. The lifecycle test
        // separately proves how production DHCP and deletion produce this row.
        let mut txn = pool.txn_begin().await?;
        for address in [parked, sibling] {
            db::machine_interface_address::insert_reserved(
                &mut txn,
                mac,
                address,
                AllocationType::Static,
            )
            .await?;
        }
        txn.commit().await?;
        let mut expected = expected_host(mac, Policy::Dynamic);
        expected.bmc_mac_address = format!("02:00:00:01:45:{index:02x}");
        expected.chassis_serial_number = format!("SUPERSEDE-{index}");
        expected.host_nics[0].ip_allocation = policy.map(|policy| policy as i32);
        expected.host_nics[0].fixed_ip = fixed.then_some(fixed_address.clone());
        env.api.add_expected_machine(Request::new(expected)).await?;
        let lease = env
            .api
            .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
            .await?
            .into_inner();
        let interface_id = lease.machine_interface_id.unwrap();
        let address: IpAddr = lease.address.parse()?;
        if fixed {
            assert_eq!(lease.address, fixed_address);
        }
        assert_eq!(
            address_owner(&pool, address).await?,
            (Some(interface_id), allocation_type, None),
            "{policy:?}, fixed={fixed}"
        );
        let remaining =
            db::machine_interface_address::find_reserved(&pool, Some(mac), None).await?;
        assert_eq!(remaining.len(), if release { 1 } else { 2 });
        assert!(remaining.iter().any(|row| row.address == sibling));
        assert_eq!(remaining.iter().any(|row| row.address == parked), !release);

        // Unlike Preserved, none of these replacement policies parks its lease.
        env.api
            .delete_interface(Request::new(rpc::forge::InterfaceDeleteQuery {
                id: Some(interface_id),
                mac_address: None,
            }))
            .await?;
        let remains: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM machine_interface_addresses WHERE address = $1)",
        )
        .bind(address)
        .fetch_one(&pool)
        .await?;
        assert!(!remains, "{policy:?}, fixed={fixed}");
    }
    Ok(())
}

/// Management declarations use the same first-allocation path, including an
/// already associated DPU OS interface. Force deletion has a separate BMC
/// branch: prove that branch parks a learned address and DHCP restores it.
#[crate::sqlx_test]
async fn preserved_management_addresses_survive_force_deletion(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use model::machine::ManagedHostState;
    use model::machine::machine_search_config::MachineSearchConfig;
    use model::machine_interface::InterfaceType;
    use model::machine_interface_address::MachineInterfaceAssociation;
    use rpc::forge::{BmcIpAllocationType, ExpectedInterfaceRole as Role};

    let env = create_test_env(pool.clone()).await;
    let host_bmc: MacAddress = "02:00:00:00:46:01".parse()?;
    let dpu_os: MacAddress = "02:00:00:00:46:02".parse()?;
    let dpu_bmc: MacAddress = "02:00:00:00:46:03".parse()?;
    let dpu = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x46; 32],
        MachineType::Dpu,
    );
    // Discovery knows this DPU before its first DHCP allocation. This fixture
    // deliberately leaves its interface addressless instead of retagging a lease.
    let mut txn = pool.txn_begin().await?;
    db::machine::create(
        &mut txn,
        None,
        &dpu,
        ManagedHostState::Ready,
        None,
        model::machine::CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    db::machine_interface::find_or_create_observed_machine_interface(
        &mut txn,
        None,
        dpu_os,
        &[FIXTURE_DHCP_RELAY_ADDRESS.parse()?],
        None,
        None,
        None,
    )
    .await?;
    assert!(
        db::machine_interface::ensure_dpu_oob_interface_ownership(&mut txn, &dpu, dpu_os).await?
    );
    txn.commit().await?;
    env.api
        .add_expected_machine(Request::new(rpc::forge::ExpectedMachine {
            bmc_mac_address: host_bmc.to_string(),
            chassis_serial_number: "PRESERVED-MANAGEMENT".into(),
            bmc_ip_allocation: Some(BmcIpAllocationType::Preserved as i32),
            host_nics: [(dpu_os, Role::DpuOs), (dpu_bmc, Role::DpuBmc)]
                .into_iter()
                .map(|(mac, role)| rpc::forge::ExpectedInterface {
                    mac_address: Some(mac.to_string()),
                    role: Some(role as i32),
                    ip_allocation: Some(Policy::Preserved as i32),
                    ..Default::default()
                })
                .collect(),
            host_lifecycle_profile: Some(rpc::forge::HostLifecycleProfile {
                retain_hbn_config_on_boot: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await?;
    let mut dpu_leases = Vec::new();
    for (mac, interface_type) in [
        (dpu_os, InterfaceType::Data),
        (dpu_bmc, InterfaceType::Bmc),
        (host_bmc, InterfaceType::Bmc),
    ] {
        let lease = env
            .api
            .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
            .await?
            .into_inner();
        let id = lease.machine_interface_id.unwrap();
        let address: IpAddr = lease.address.parse()?;
        let interface = db::machine_interface::find_one(&pool, id).await?;
        assert_eq!(interface.interface_type, interface_type);
        assert_eq!(
            address_owner(&pool, address).await?,
            (Some(id), AllocationType::Static, Some(mac))
        );
        if mac != host_bmc {
            dpu_leases.push((mac, id, address));
        }
        if mac == dpu_bmc {
            let mut txn = pool.txn_begin().await?;
            db::machine_interface::associate_interface_with_machine(
                &id,
                MachineInterfaceAssociation::Machine(dpu),
                &mut txn,
            )
            .await?;
            txn.commit().await?;
        }
    }
    let snapshot = db::machine::find_one(&pool, &dpu, MachineSearchConfig::default())
        .await?
        .unwrap();
    assert_eq!(
        snapshot.status.bmc_info.machine_interface_id,
        Some(dpu_leases[1].1)
    );
    let deleted = env
        .api
        .admin_force_delete_machine(Request::new(rpc::forge::AdminForceDeleteMachineRequest {
            host_query: dpu.to_string(),
            delete_interfaces: true,
            delete_bmc_interfaces: true,
            ..Default::default()
        }))
        .await?
        .into_inner();
    assert!(
        deleted.all_done && deleted.dpu_interfaces_deleted && deleted.dpu_bmc_interface_deleted
    );

    for (mac, original_id, address) in dpu_leases {
        assert_eq!(
            address_owner(&pool, address).await?,
            (None, AllocationType::Static, Some(mac))
        );
        assert!(
            db::machine_interface_address::find_by_address(&pool, address)
                .await?
                .is_none()
        );
        assert!(
            db::dhcp_record::find_by_mac_address(
                &pool,
                &mac,
                &env.admin_segment(),
                address.address_family()
            )
            .await?
            .is_none()
        );
        let lease = env
            .api
            .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
            .await?
            .into_inner();
        assert_eq!(lease.address, address.to_string());
        assert_ne!(lease.machine_interface_id, Some(original_id));
        assert_eq!(
            address_owner(&pool, address).await?,
            (
                lease.machine_interface_id,
                AllocationType::Static,
                Some(mac)
            )
        );
    }
    Ok(())
}

/// Replacing an earlier lifetime's reservation is part of the inventory write,
/// not an independent release. Contention must ask the caller to retry without
/// waiting in the reverse lock order; a later address conflict must roll back
/// both the policy edit and the release.
#[crate::sqlx_test]
async fn preserved_fixed_replacement_rolls_back_on_contention_and_conflict(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:47:01".parse()?;
    let parked: IpAddr = "192.0.2.147".parse()?;
    let target: IpAddr = "192.0.2.247".parse()?;
    let expected = expected_host(mac, Policy::Preserved);
    env.api
        .add_expected_machine(Request::new(expected.clone()))
        .await?;
    let mut txn = pool.txn_begin().await?;
    db::machine_interface_address::insert_reserved(&mut txn, mac, parked, AllocationType::Static)
        .await?;
    db::machine_interface::preallocate_machine_interface(
        &mut txn,
        "02:00:00:00:47:02".parse()?,
        target,
        None,
    )
    .await?;
    txn.commit().await?;
    let mut replacement = expected.clone();
    replacement.host_nics[0].ip_allocation = Some(Policy::Fixed as i32);
    replacement.host_nics[0].fixed_ip = Some(target.to_string());

    // Hold exactly the shared lock used by IPv4 DHCP. The inventory RPC must
    // finish while it remains held, not wait with its ExpectedMachine row lock.
    let mut gate = pool.txn_begin().await?;
    db::machine_interface::lock_network_segments_shared(&mut gate, &[env.admin_segment()]).await?;
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        env.api
            .update_expected_machine(Request::new(replacement.clone())),
    )
    .await?
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::FailedPrecondition);
    assert!(error.message().contains("retry"));
    gate.rollback().await?;

    // The lock is now available, so rejection happens after the staged release
    // reaches assignment of the occupied address.
    let error = env
        .api
        .update_expected_machine(Request::new(replacement.clone()))
        .await
        .unwrap_err();
    assert!(error.message().contains(&target.to_string()));
    assert_eq!(
        address_owner(&pool, parked).await?,
        (None, AllocationType::Static, Some(mac))
    );
    let stored =
        db::expected_machine::find_by_bmc_mac_address(&pool, expected.bmc_mac_address.parse()?)
            .await?
            .unwrap();
    assert_eq!(
        stored.data.interfaces[0].ip_allocation,
        Some(model::expected_machine::ExpectedInterfaceIpAllocation::Preserved)
    );
    assert!(
        db::machine_interface::find_by_mac_address(&pool, mac)
            .await?
            .is_empty()
    );

    env.api
        .delete_interface(Request::new(rpc::forge::InterfaceDeleteQuery {
            id: None,
            mac_address: Some("02:00:00:00:47:02".to_string()),
        }))
        .await?;
    env.api
        .update_expected_machine(Request::new(replacement))
        .await?;
    assert!(
        db::machine_interface_address::find_reserved(&pool, Some(mac), None)
            .await?
            .is_empty()
    );
    let lease = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
        .await?
        .into_inner();
    assert_eq!(lease.address, target.to_string());
    assert_eq!(
        address_owner(&pool, target).await?,
        (lease.machine_interface_id, AllocationType::Static, None)
    );
    Ok(())
}

/// Atomic PATCH and legacy Update batches must lock later inventory rows before
/// an earlier Fixed replacement takes the segment lock. Otherwise a DHCP
/// transaction holding the later row can deadlock while acquiring that segment.
#[crate::sqlx_test]
async fn preserved_fixed_batch_locks_inventory_before_allocating(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let env = create_test_env(pool.clone()).await;
    // These are separate public batch implementations sharing the same lock contract.
    for (case, use_patch) in [(0, false), (1, true)] {
        let mut machines = Vec::new();
        for index in 0..2 {
            let mac: MacAddress = format!("02:00:00:48:{case:02x}:{index:02x}").parse()?;
            let mut machine = expected_host(mac, Policy::Preserved);
            machine.bmc_mac_address = format!("02:00:01:48:{case:02x}:{index:02x}");
            machine.chassis_serial_number = format!("BATCH-{case}-{index}");
            env.api
                .add_expected_machine(Request::new(machine.clone()))
                .await?;
            let stored = db::expected_machine::find_by_bmc_mac_address(
                &pool,
                machine.bmc_mac_address.parse()?,
            )
            .await?
            .unwrap();
            machine.id = Some(rpc::common::Uuid {
                value: stored.id.unwrap().to_string(),
            });
            machines.push(machine);
        }
        machines.sort_by_key(|machine| {
            uuid::Uuid::parse_str(&machine.id.as_ref().unwrap().value).unwrap()
        });
        let mac: MacAddress = machines[0].host_nics[0]
            .mac_address
            .as_ref()
            .unwrap()
            .parse()?;
        let parked: IpAddr = format!("192.0.2.{}", 148 + case).parse()?;
        let target: IpAddr = format!("192.0.2.{}", 248 + case).parse()?;
        let mut txn = pool.txn_begin().await?;
        db::machine_interface_address::insert_reserved(
            &mut txn,
            mac,
            parked,
            AllocationType::Static,
        )
        .await?;
        txn.commit().await?;
        machines[0].host_nics[0].ip_allocation = Some(Policy::Fixed as i32);
        machines[0].host_nics[0].fixed_ip = Some(target.to_string());
        let first_bmc: MacAddress = machines[0].bmc_mac_address.parse()?;

        // Model DHCP's inventory-first order for the later row. Wait for the
        // batch's actual SQL lock wait before testing whether it holds the segment.
        let mut dhcp = pool.txn_begin().await?;
        let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *dhcp)
            .await?;
        db::expected_machine::find_for_update(
            &mut dhcp,
            &model::expected_machine::ExpectedMachineRequest {
                id: Some(uuid::Uuid::parse_str(
                    &machines[1].id.as_ref().unwrap().value,
                )?),
                bmc_mac_address: None,
            },
        )
        .await?;
        let batch = async {
            if use_patch {
                env.api
                    .patch_expected_machines(Request::new(
                        rpc::forge::PatchExpectedMachinesRequest {
                            patches: machines
                                .into_iter()
                                .map(|machine| rpc::forge::PatchExpectedMachineRequest {
                                    expected_machine: Some(machine),
                                    update_mask: Some(prost_types::FieldMask {
                                        paths: vec!["host_nics".into()],
                                    }),
                                })
                                .collect(),
                        },
                    ))
                    .await?;
            } else {
                env.api
                    .update_expected_machines(Request::new(
                        rpc::forge::BatchExpectedMachineOperationRequest {
                            expected_machines: Some(rpc::forge::ExpectedMachineList {
                                expected_machines: machines,
                                allow_delete_with_actual_inventory: false,
                            }),
                            accept_partial_results: false,
                        },
                    ))
                    .await?;
            }
            Ok::<(), tonic::Status>(())
        };
        tokio::pin!(batch);
        tokio::select! {
            result = &mut batch => panic!("batch did not wait for later inventory row: {result:?}"),
            _ = wait_for_blocked_query(&pool, blocker_pid, "expected_machines") => {}
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            db::machine_interface::lock_network_segments_exclusive(
                &mut dhcp,
                &[env.admin_segment()],
            ),
        )
        .await
        .expect("batch held the allocator lock while waiting for DHCP's inventory row")?;
        dhcp.commit().await?;
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut batch).await??;

        // Both the policy and replacement become durable together after the wait.
        let stored = db::expected_machine::find_by_bmc_mac_address(&pool, first_bmc)
            .await?
            .unwrap();
        let nic = stored
            .data
            .interfaces
            .iter()
            .find(|nic| nic.mac_address == Some(mac))
            .unwrap();
        assert_eq!(
            nic.ip_allocation,
            Some(model::expected_machine::ExpectedInterfaceIpAllocation::Fixed)
        );
        assert_eq!(nic.fixed_ip, Some(target));
        assert!(
            db::machine_interface_address::find_reserved(&pool, Some(mac), None)
                .await?
                .is_empty()
        );
        let interface = db::machine_interface::find_by_mac_address(&pool, mac)
            .await?
            .remove(0);
        assert_eq!(
            address_owner(&pool, target).await?,
            (Some(interface.id), AllocationType::Static, None)
        );
    }
    Ok(())
}

/// Discovery must validate the actual topology MAC, not trust the inventory
/// role. Clearing the declaration is insufficient once DHCP has marked an
/// address: adoption must also refuse that active owner without modifying it.
#[crate::sqlx_test]
async fn preserved_proactive_dpu_adoption_checks_policy_and_active_owner(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use model::hardware_info::{DpuData, HardwareInfo};
    let env = create_test_env(pool.clone()).await;
    let mac: MacAddress = "02:00:00:00:49:05".parse()?;
    let dpu = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x59; 32],
        MachineType::Dpu,
    );
    let mut txn = pool.txn_begin().await?;
    db::machine::create(
        &mut txn,
        None,
        &dpu,
        model::machine::ManagedHostState::Ready,
        None,
        model::machine::CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    txn.commit().await?;
    let topology = HardwareInfo {
        dpu_info: Some(DpuData {
            factory_mac_address: mac.to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut expected = expected_host(mac, Policy::Preserved);
    expected.id = Some(rpc::common::Uuid {
        value: uuid::Uuid::from_u128(2).to_string(),
    });
    expected.host_nics[0].role = Some(rpc::forge::ExpectedInterfaceRole::DpuOs as i32);
    // A non-Preserved BMC or nested row must not mask another machine's
    // Preserved declaration for the same topology MAC.
    let scalar_bmc = rpc::forge::ExpectedMachine {
        bmc_mac_address: mac.to_string(),
        chassis_serial_number: "PRESERVED-SCALAR-ADOPTION".into(),
        bmc_ip_allocation: Some(rpc::forge::BmcIpAllocationType::Preserved as i32),
        ..Default::default()
    };
    let ordinary_bmc = rpc::forge::ExpectedMachine {
        bmc_ip_allocation: Some(rpc::forge::BmcIpAllocationType::Dynamic as i32),
        ..scalar_bmc.clone()
    };
    let mut ordinary_nic = expected_host(mac, Policy::Dynamic);
    // A lowest-ID-only lookup must select the ordinary row, not pass by chance.
    ordinary_nic.id = Some(rpc::common::Uuid {
        value: uuid::Uuid::from_u128(1).to_string(),
    });
    ordinary_nic.bmc_mac_address = "02:00:00:00:49:06".into();
    ordinary_nic.chassis_serial_number = "ORDINARY-NESTED-ADOPTION".into();
    for (case, declarations) in [
        ("scalar BMC", vec![scalar_bmc]),
        (
            "nested beside another BMC",
            vec![ordinary_bmc, expected.clone()],
        ),
        (
            "nested beside another nested declaration",
            vec![ordinary_nic, expected.clone()],
        ),
        ("nested DPU OS", vec![expected.clone()]),
    ] {
        env.api
            .replace_all_expected_machines(Request::new(rpc::forge::ExpectedMachineList {
                expected_machines: declarations,
                allow_delete_with_actual_inventory: false,
            }))
            .await?;
        let mut txn = pool.txn_begin().await?;
        db::machine_interface::lock_all_admin_segments(&mut txn).await?;
        let error = db::machine_interface::create_host_machine_dpu_interface_proactively(
            &mut txn,
            Some(&topology),
            &dpu,
            false,
            None,
            true,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, db::DatabaseError::FailedPrecondition(ref message) if message.contains("select another allocation policy")),
            "{case}: {error}"
        );
        txn.rollback().await?;
        assert!(
            db::machine_interface::find_by_mac_address(&pool, mac)
                .await?
                .is_empty(),
            "{case}"
        );
    }

    // Learn through DHCP, then remove the declaration's policy. This separates
    // the active-address guard from the earlier inventory-policy rejection.
    let lease = env
        .api
        .discover_dhcp(DhcpDiscovery::builder(mac, FIXTURE_DHCP_RELAY_ADDRESS).tonic_request())
        .await?
        .into_inner();
    expected.host_nics[0].ip_allocation = Some(Policy::Dynamic as i32);
    env.api
        .update_expected_machine(Request::new(expected))
        .await?;
    let mut txn = pool.txn_begin().await?;
    db::machine_interface::lock_all_admin_segments(&mut txn).await?;
    let error = db::machine_interface::create_host_machine_dpu_interface_proactively(
        &mut txn,
        Some(&topology),
        &dpu,
        false,
        None,
        true,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, db::DatabaseError::FailedPrecondition(ref message) if message.contains(&lease.address)),
        "{error}"
    );
    txn.rollback().await?;
    let interface =
        db::machine_interface::find_one(&pool, lease.machine_interface_id.unwrap()).await?;
    assert!(interface.attached_dpu_machine_id.is_none());
    assert_eq!(
        address_owner(&pool, lease.address.parse()?).await?,
        (Some(interface.id), AllocationType::Static, Some(mac))
    );
    Ok(())
}

/// A DPU-backed Host link cannot opt into MAC-owned addressing. The schema also
/// accepts marked DHCP rows; neither donor selection nor dormant-link cleanup
/// may move or delete them.
#[crate::sqlx_test]
async fn preserved_dpu_served_host_links_do_not_transfer_mac_ownership(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    use carbide_network::ip::IpAddressFamily;
    use model::network_segment::NetworkSegmentType;

    use super::common::api_fixtures::create_managed_host_multi_dpu;

    let env = create_test_env(pool.clone()).await;
    let host = create_managed_host_multi_dpu(&env, 2).await;
    let mut interfaces = db::machine_interface::find_by_machine_ids(&pool, &[host.id]).await?;
    let interfaces = interfaces.remove(&host.id).unwrap();
    let primary = interfaces
        .iter()
        .find(|interface| {
            interface.network_segment_type == Some(NetworkSegmentType::Admin)
                && interface.primary_interface
        })
        .unwrap();
    let secondary = interfaces
        .iter()
        .find(|interface| {
            interface.network_segment_type == Some(NetworkSegmentType::Admin)
                && !interface.primary_interface
        })
        .unwrap();
    let address = primary.addresses[0];
    let error = env
        .api
        .add_expected_machine(Request::new(expected_host(
            primary.mac_address,
            Policy::Preserved,
        )))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert!(error.message().contains("DPU"));

    // Seed the supported marked-DHCP shape, then request the other primary. A
    // Reserved segment makes accidental donor reuse observable as false success.
    let mut txn = pool.txn_begin().await?;
    assert!(
        db::machine_interface_address::mark_reserved(&mut txn, primary.id, IpAddressFamily::Ipv4)
            .await?
    );
    db::machine_interface::set_primary_interface(&primary.id, false, &mut txn).await?;
    db::machine_interface::set_primary_interface(&secondary.id, true, &mut txn).await?;
    sqlx::query("UPDATE network_segments SET allocation_strategy = 'reserved' WHERE id = $1")
        .bind(primary.segment_id)
        .execute(&mut *txn)
        .await?;
    txn.commit().await?;
    // RemoveStatic must still report NotFound for a marked DHCP row; it must
    // not diagnose the wrong allocation type as a failed static removal.
    let removed = env
        .api
        .remove_static_address(Request::new(rpc::forge::RemoveStaticAddressRequest {
            interface_id: Some(primary.id),
            ip_address: address.to_string(),
        }))
        .await?
        .into_inner();
    assert_eq!(
        removed.status,
        rpc::forge::RemoveStaticAddressStatus::NotFound as i32
    );
    let mut txn = pool.txn_begin().await?;
    let error = db::machine_interface::reconcile_admin_addresses_for_host(&mut txn, &host.id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("static DHCP leases only"));
    txn.rollback().await?;
    assert_eq!(
        address_owner(&pool, address).await?,
        (
            Some(primary.id),
            AllocationType::Dhcp,
            Some(primary.mac_address)
        )
    );

    // Once fresh allocation is permitted, failover uses another address. Check
    // the persisted marker too: preserving only the IP would miss a lost park.
    let mut txn = pool.txn_begin().await?;
    sqlx::query("UPDATE network_segments SET allocation_strategy = 'dynamic' WHERE id = $1")
        .bind(primary.segment_id)
        .execute(&mut *txn)
        .await?;
    assert!(db::machine_interface::reconcile_admin_addresses_for_host(&mut txn, &host.id).await?);
    txn.commit().await?;
    assert_eq!(
        address_owner(&pool, address).await?,
        (
            Some(primary.id),
            AllocationType::Dhcp,
            Some(primary.mac_address)
        )
    );
    let replacement = db::machine_interface::find_one(&pool, secondary.id).await?;
    assert_eq!(replacement.addresses.len(), 1);
    assert_ne!(replacement.addresses[0], address);

    // An already adopted link can retain a marked sibling from older state.
    // Repairing a newly enabled family must not reuse the adoption-only guard.
    let mut txn = pool.txn_begin().await?;
    assert!(
        db::machine_interface_address::mark_reserved(&mut txn, secondary.id, IpAddressFamily::Ipv4)
            .await?
    );
    txn.commit().await?;
    add_ipv6_prefix(&pool, env.admin_segment(), "2001:db8:46::/64", None).await?;
    let mut txn = pool.txn_begin().await?;
    assert!(db::machine_interface::reconcile_admin_addresses_for_host(&mut txn, &host.id).await?);
    txn.commit().await?;
    assert_eq!(
        address_owner(&pool, replacement.addresses[0]).await?,
        (
            Some(secondary.id),
            AllocationType::Dhcp,
            Some(secondary.mac_address)
        )
    );
    let repaired = db::machine_interface_address::find_for_interface(&pool, secondary.id).await?;
    assert!(repaired.iter().any(|row| row.address.is_ipv6()
        && row.allocation_type == AllocationType::Dhcp
        && row.reserved_by_mac.is_none()));
    Ok(())
}
