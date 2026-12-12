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

use carbide_network::ip::IpAddressFamily;
use ipnetwork::IpNetwork;
use mac_address::MacAddress;
use model::address_selection_strategy::AddressSelectionStrategy;
use model::dns::{Domain, NewDomain};
use model::network_prefix::NewNetworkPrefix;
use model::network_segment::{
    NetworkSegmentControllerState, NetworkSegmentType, NewNetworkSegment,
};

use crate as db;
use crate::TransactionVending as _;

async fn init_dwrt1_domain(txn: &mut crate::Transaction<'_>) -> db::DatabaseResult<Domain> {
    db::dns::domain::persist(NewDomain::new("dwrt1.com"), txn.as_mut()).await
}

/// Active readers follow the address's interface, not the MAC that reserves it.
#[crate::sqlx_test]
async fn parked_address_is_absent_from_active_lookups(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = pool.txn_begin().await?;
    let domain = init_dwrt1_domain(&mut txn).await?;

    let new_ns = NewNetworkSegment {
        name: "PDX01-M01-H14-IPMITOR-01".to_string(),
        subdomain_id: Some(domain.id),
        vpc_id: None,
        mtu: 1490,
        prefixes: vec![NewNetworkPrefix {
            prefix: IpNetwork::V4("192.168.0.0/24".parse().unwrap()),
            gateway: Some(IpAddr::V4("192.168.0.1".parse().unwrap())),
            dhcpv6_link_address: None,
            num_reserved: 14,
        }],
        vlan_id: None,
        vni: None,
        segment_type: NetworkSegmentType::Underlay,
        id: uuid::uuid!("f9860f19-37d5-44f6-b637-84de4648cd39").into(),
        can_stretch: None,
        allocation_strategy: Default::default(),
        infer_slaac_eui64_addresses: false,
        ignore_unexpected_devices: false,
    };
    let network_segment =
        db::network_segment::persist(new_ns, &mut txn, NetworkSegmentControllerState::Ready)
            .await?;
    // This standalone primary Data interface publishes a name without a Machine.
    let mac: MacAddress = "ff:ff:ff:ff:ff:ff".parse()?;
    let interface = db::machine_interface::create(
        &mut txn,
        std::slice::from_ref(&network_segment),
        &mac,
        true,
        AddressSelectionStrategy::NextAvailableIp,
        None,
    )
    .await?;
    let address = interface.addresses[0];
    let address_text = address.to_string();
    let name = format!("{}.dwrt1.com.", interface.hostname);
    assert!(super::mark_reserved(txn.as_mut(), interface.id, IpAddressFamily::Ipv4).await?);
    for attached in [true, false] {
        if !attached {
            // Keep the interface row: the readers must follow the address attachment, not just the MAC.
            assert_eq!(
                super::park_reserved(txn.as_mut(), interface.id).await?,
                [address]
            );
            assert!(
                db::machine_interface::find_one(txn.as_mut(), interface.id)
                    .await?
                    .addresses
                    .is_empty()
            );
            let reservations = super::find_reserved(txn.as_mut(), Some(mac), Some(address)).await?;
            assert_eq!(reservations.len(), 1);
            assert_eq!(reservations[0].reserved_by_mac, mac);
            assert_eq!(reservations[0].address, address);
        }
        let owner = super::find_by_address(txn.as_mut(), address).await?;
        let preflight = db::machine_interface::find_by_ip(txn.as_mut(), address).await?;
        let discovery =
            db::machine_interface::find_optional_for_update_by_ip(txn.as_mut(), address).await?;
        let lease = db::dhcp_record::find_by_mac_address(
            txn.as_mut(),
            &mac,
            &network_segment.id,
            IpAddressFamily::Ipv4,
        )
        .await?;
        let forward = db::dns::resource_record::find_record(txn.as_mut(), &name).await?;
        let ptr = db::dns::resource_record::find_ptr_record(txn.as_mut(), address).await?;
        assert_eq!(ptr.len(), usize::from(attached));
        assert_eq!(
            ptr.first().map(|row| row.ptr_content.as_str()),
            attached.then_some(name.as_str())
        );
        assert_eq!(owner.map(|row| row.id), attached.then_some(interface.id));
        assert_eq!(
            preflight.map(|row| row.id),
            attached.then_some(interface.id)
        );
        assert_eq!(
            discovery.map(|row| row.id),
            attached.then_some(interface.id)
        );
        assert_eq!(lease.map(|row| row.address), attached.then_some(address));
        assert_eq!(forward.len(), usize::from(attached));
        assert_eq!(
            forward.first().map(|row| row.record.as_str()),
            attached.then_some(address_text.as_str())
        );
    }

    Ok(())
}
