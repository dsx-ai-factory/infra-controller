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

//! Internet links: public IPs translated on the instance's own DPU.
//!
//! When the site configures `internet_links`, the DPU in front of an instance
//! translates that instance's public IPs on a VLAN sub-interface of its uplink
//! toward the leaf, one link per VPC. The public IP handlers allocate a link
//! with the first public IP of a VPC that targets the instance and release it
//! with the last. Deleting the instance releases what is left. The network
//! config handler sends each DPU its links.

use std::collections::HashSet;
use std::net::IpAddr;

use ::rpc::forge as rpc;
use carbide_network::virtualization::VpcVirtualizationType;
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::network::NetworkSegmentId;
use db::ObjectColumnFilter;
use model::instance::config::network::{DeviceLocator, InstanceInterfaceConfig};
use model::instance::snapshot::InstanceSnapshot;
use model::machine::machine_search_config::MachineSearchConfig;
use model::public_ip::PublicIpTarget;
use model::vpc::Vpc;
use sqlx::PgConnection;

use crate::CarbideError;
use crate::cfg::file::InternetLinksConfig;

/// Whether the DPU at `device_locator` serves the interface. An interface
/// without a device locator belongs to the primary DPU.
fn interface_is_on_dpu(
    interface: &InstanceInterfaceConfig,
    is_primary_dpu: bool,
    device_locator: Option<&DeviceLocator>,
) -> bool {
    match &interface.device_locator {
        None => is_primary_dpu,
        Some(locator) => device_locator == Some(locator),
    }
}

/// Returns the DPU that serves the interface holding the target address.
async fn target_dpu(
    txn: &mut PgConnection,
    instance: &InstanceSnapshot,
    segment_id: NetworkSegmentId,
    target: PublicIpTarget,
) -> Result<DpuMachineId, CarbideError> {
    let no_dpu = || {
        CarbideError::FailedPrecondition(format!(
            "instance {} has no DPU serving address {}",
            instance.id, target.private_address
        ))
    };
    // An address is unique only inside its VPC, so the segment has to match too.
    let interface = instance
        .config
        .network
        .interfaces
        .iter()
        .find(|interface| {
            interface.network_segment_id == Some(segment_id)
                && interface
                    .ip_addrs
                    .values()
                    .any(|address| *address == target.private_address)
        })
        .ok_or_else(no_dpu)?;
    let host = db::machine::find_one(
        &mut *txn,
        &instance.machine_id,
        MachineSearchConfig::default(),
    )
    .await?
    .ok_or_else(|| CarbideError::NotFoundError {
        kind: "machine",
        id: instance.machine_id.to_string(),
    })?;
    let dpu = match &interface.device_locator {
        None => host.primary_attached_dpu_machine_id(),
        Some(locator) => {
            let (_, dpus_by_device) = host.get_dpu_device_and_id_mappings()?;
            dpus_by_device
                .get(&locator.device)
                .and_then(|dpus| dpus.get(locator.device_instance))
                .copied()
        }
    };
    dpu.ok_or_else(no_dpu)
}

/// Gives the DPU behind the target address an internet link for the VPC, or
/// keeps the one it has. Call it in the transaction that creates the public IP.
pub(crate) async fn allocate_link(
    txn: &mut PgConnection,
    config: &InternetLinksConfig,
    vpc: &Vpc,
    segment_id: NetworkSegmentId,
    target: PublicIpTarget,
) -> Result<(), CarbideError> {
    // HBN translates on the sub-interface only when it sits in a routed VRF.
    if vpc.config.network_virtualization_type != VpcVirtualizationType::Fnn {
        return Err(CarbideError::FailedPrecondition(format!(
            "VPC {} is not an FNN VPC, so its instances cannot be reached on a public IP",
            vpc.id
        )));
    }
    if !target.private_address.is_ipv4() {
        return Err(CarbideError::FailedPrecondition(
            "a public IP can be attached to an IPv4 address only".to_string(),
        ));
    }

    // Take the lock before reading the instance. An instance delete releases
    // the instance's links under the same lock, so it either sees this link or
    // this read sees the instance gone.
    db::internet_link::lock(txn).await?;
    let instance = db::instance::find_by_id(&mut *txn, target.instance_id)
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "instance",
            id: target.instance_id.to_string(),
        })?;
    let dpu = target_dpu(txn, &instance, segment_id, target).await?;
    let link = db::internet_link::allocate(
        txn,
        &dpu,
        vpc.id,
        instance.id,
        &config.vlans,
        config.link_pool,
    )
    .await?;
    if link.is_none() {
        return Err(CarbideError::ResourceExhausted(format!(
            "DPU {dpu} has no free internet link VLAN, or the link pool {} has no free /31",
            config.link_pool
        )));
    }
    Ok(())
}

/// Builds the internet links of the DPU for its current instance, each with the
/// one-to-one translations of the instance's public IPs in the link's VPC.
///
/// A public IP is left out while this DPU does not serve its private address,
/// for example after the interface moved to another DPU of the host.
pub(crate) async fn links_for_dpu(
    txn: &mut PgConnection,
    config: &InternetLinksConfig,
    dpu_machine_id: &DpuMachineId,
    instance: &InstanceSnapshot,
    is_primary_dpu: bool,
    device_locator: Option<&DeviceLocator>,
) -> Result<Vec<rpc::InternetLinkConfig>, CarbideError> {
    let served_addresses: HashSet<IpAddr> = instance
        .config
        .network
        .interfaces
        .iter()
        .filter(|interface| interface_is_on_dpu(interface, is_primary_dpu, device_locator))
        .flat_map(|interface| interface.ip_addrs.values().copied())
        .collect();

    let mut links = Vec::new();
    for link in db::internet_link::find_for_dpu(&mut *txn, dpu_machine_id).await? {
        // A link of an earlier instance must never carry traffic of this one.
        if link.instance_id != instance.id {
            continue;
        }
        let Some(vpc) = db::vpc::find_by(
            &mut *txn,
            ObjectColumnFilter::One(db::vpc::IdColumn, &link.vpc_id),
        )
        .await?
        .pop() else {
            continue;
        };
        if vpc.config.network_virtualization_type != VpcVirtualizationType::Fnn {
            continue;
        }
        let Some(vpc_vni) = vpc.status.vni.and_then(|vni| u32::try_from(vni).ok()) else {
            continue;
        };
        let public_ips = db::public_ip::find_by_target_instance(&mut *txn, vpc.id, instance.id)
            .await?
            .into_iter()
            .filter_map(|public_ip| {
                let target = public_ip.config.target?;
                (public_ip.config.address.is_ipv4()
                    && target.private_address.is_ipv4()
                    && served_addresses.contains(&target.private_address))
                .then(|| rpc::PublicIpTranslation {
                    public_ip_id: Some(public_ip.id),
                    public_address: public_ip.config.address.ip().to_string(),
                    private_address: target.private_address.to_string(),
                })
            })
            .collect();
        links.push(rpc::InternetLinkConfig {
            vpc_id: Some(vpc.id),
            vpc_vni,
            uplink: config.uplink.clone(),
            vlan_id: u32::from(link.vlan_id),
            local_address: format!("{}/31", link.dpu_address()),
            peer_address: link.leaf_address().to_string(),
            peer_asn: config.peer_asn,
            public_ips,
        });
    }
    Ok(links)
}
