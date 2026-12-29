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

//! Tray internet links: public IPs translated on the instance's own DPU.
//!
//! In tray placement, the DPU that carries an instance's interface in a VPC
//! translates that instance's public IPs on a VLAN sub-interface of its uplink
//! toward the leaf, one link per VPC. The public IP handlers allocate a link
//! with the first public IP of a VPC that targets the instance and release it
//! with the last. Deleting the instance releases what is left. The network
//! config handler sends each DPU its links.

use std::collections::HashMap;
use std::net::IpAddr;

use ::rpc::forge as rpc;
use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::vpc::VpcId;
use db::ObjectColumnFilter;
use model::instance::config::network::InstanceInterfaceConfig;
use model::instance::snapshot::InstanceSnapshot;
use model::machine::machine_search_config::MachineSearchConfig;
use model::public_ip::{PublicIp, PublicIpSearchFilter};
use sqlx::PgConnection;

use crate::CarbideError;
use crate::cfg::file::TrayInternetConfig;

/// Returns the instance's interface on a network segment of the VPC, which is
/// the interface a public IP of that VPC translates to. The physical interface
/// comes first when several are in the VPC.
pub(crate) async fn interface_in_vpc<'a>(
    txn: &mut PgConnection,
    instance: &'a InstanceSnapshot,
    vpc_id: VpcId,
) -> Result<Option<&'a InstanceInterfaceConfig>, CarbideError> {
    interface_in_vpc_with(txn, instance, vpc_id, &mut HashMap::new()).await
}

/// [`interface_in_vpc`], with `in_vpc` remembering for each segment whether it is in the VPC, so
/// a render over many instances looks each segment up once.
async fn interface_in_vpc_with<'a>(
    txn: &mut PgConnection,
    instance: &'a InstanceSnapshot,
    vpc_id: VpcId,
    in_vpc: &mut HashMap<NetworkSegmentId, bool>,
) -> Result<Option<&'a InstanceInterfaceConfig>, CarbideError> {
    let mut interfaces: Vec<&InstanceInterfaceConfig> =
        instance.config.network.interfaces.iter().collect();
    // A VF can put the host in a second VPC while its physical interface stays in the first.
    interfaces.sort_by_key(|interface| {
        rpc::InterfaceFunctionType::from(interface.function_id.function_type())
            != rpc::InterfaceFunctionType::Physical
    });
    for interface in interfaces {
        let Some(segment_id) = interface.network_segment_id else {
            continue;
        };
        let found = match in_vpc.get(&segment_id) {
            Some(found) => *found,
            None => {
                let found = db::vpc::find_by_segment(&mut *txn, segment_id)
                    .await?
                    .is_some_and(|vpc| vpc.id == vpc_id);
                in_vpc.insert(segment_id, found);
                found
            }
        };
        if found {
            return Ok(Some(interface));
        }
    }
    Ok(None)
}

/// Returns the instance's IPv4 address in the VPC, the private side of each of
/// its public IPs of that VPC.
async fn vpc_ipv4(
    txn: &mut PgConnection,
    instance: &InstanceSnapshot,
    vpc_id: VpcId,
    in_vpc: &mut HashMap<NetworkSegmentId, bool>,
) -> Result<Option<IpAddr>, CarbideError> {
    Ok(interface_in_vpc_with(txn, instance, vpc_id, in_vpc)
        .await?
        .and_then(|interface| interface.ip_addrs.values().copied().find(IpAddr::is_ipv4)))
}

/// Returns the DPU that carries the instance's interface in the VPC: the
/// host's primary DPU unless the interface names a device.
async fn instance_dpu(
    txn: &mut PgConnection,
    instance: &InstanceSnapshot,
    vpc_id: VpcId,
) -> Result<DpuMachineId, CarbideError> {
    let no_dpu = || {
        CarbideError::FailedPrecondition(format!(
            "instance {} has no DPU for its interface in vpc {vpc_id}",
            instance.id
        ))
    };
    let device_locator = interface_in_vpc(txn, instance, vpc_id)
        .await?
        .ok_or_else(no_dpu)?
        .device_locator
        .clone();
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
    let dpu = match &device_locator {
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

/// Gives the instance's DPU an internet link for the VPC, or keeps the one it
/// has. Call it in the transaction that creates a public IP with this target.
pub(crate) async fn allocate_link(
    txn: &mut PgConnection,
    tray: &TrayInternetConfig,
    instance_id: InstanceId,
    vpc_id: VpcId,
) -> Result<(), CarbideError> {
    let instance = db::instance::find_by_id(&mut *txn, instance_id)
        .await?
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "instance",
            id: instance_id.to_string(),
        })?;
    let dpu = instance_dpu(txn, &instance, vpc_id).await?;
    let link = db::tray_internet_link::allocate(
        txn,
        &dpu,
        vpc_id,
        instance_id,
        &tray.vlans,
        tray.link_pool,
    )
    .await?;
    if link.is_none() {
        return Err(CarbideError::FailedPrecondition(format!(
            "DPU {dpu} has no free tray internet VLAN, or the link pool {} has no free /31",
            tray.link_pool
        )));
    }
    Ok(())
}

/// The VPC's public IPs a DPU may translate, ordered by address: those that
/// target `target_instance_id` when one is given, every one with a target
/// otherwise. An IPv6 public IP is left out, and so is a deleted one and one
/// whose address a hold still waits on.
pub(crate) async fn translatable_public_ips(
    txn: &mut PgConnection,
    vpc_id: VpcId,
    target_instance_id: Option<InstanceId>,
) -> Result<Vec<PublicIp>, CarbideError> {
    let ids = db::public_ip::find_ids(
        &mut *txn,
        PublicIpSearchFilter {
            vpc_id: Some(vpc_id),
            target_instance_id,
            ..Default::default()
        },
    )
    .await?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut public_ips = db::public_ip::find_by_ids(&mut *txn, &ids).await?;
    // A deleted public IP is rendered nowhere. Without a target or with an IPv6 address there is
    // nothing to translate.
    public_ips.retain(|public_ip| {
        public_ip.deleted.is_none()
            && public_ip.config.target_instance_id.is_some()
            && public_ip.config.address.is_ipv4()
    });
    // An address taken again stays out until the DPUs that had it from the deleted public IP
    // dropped it, so two DPUs never translate it at once.
    let addresses: Vec<_> = public_ips
        .iter()
        .map(|public_ip| public_ip.config.address)
        .collect();
    let held = db::public_address_hold::held_addresses(&mut *txn, &addresses).await?;
    public_ips.retain(|public_ip| !held.contains(&public_ip.config.address));
    public_ips.sort_by_key(|public_ip| public_ip.config.address);
    Ok(public_ips)
}

/// Returns the 1:1 translations of the VPC's public IPs, ordered by address:
/// those that target `instance` when one is given, every one with a target
/// otherwise. A public IP is left out while its target has no IPv4 address in
/// the VPC, and so is an IPv6 public IP, a deleted one and one whose address a
/// hold still waits on.
pub(crate) async fn public_ip_mappings(
    txn: &mut PgConnection,
    vpc_id: VpcId,
    instance: Option<&InstanceSnapshot>,
) -> Result<Vec<rpc::PublicIpMapping>, CarbideError> {
    let public_ips =
        translatable_public_ips(&mut *txn, vpc_id, instance.map(|instance| instance.id)).await?;

    // The private side of each translation is the target's IPv4 address in the VPC, looked up
    // once per target. A GW DPU renders every public IP of the VPC, so their targets are loaded
    // in one query.
    let mut in_vpc = HashMap::new();
    let mut private_addresses: HashMap<InstanceId, Option<IpAddr>> = HashMap::new();
    match instance {
        Some(instance) => {
            let address = vpc_ipv4(&mut *txn, instance, vpc_id, &mut in_vpc).await?;
            private_addresses.insert(instance.id, address);
        }
        None => {
            let mut target_ids: Vec<InstanceId> = public_ips
                .iter()
                .filter_map(|public_ip| public_ip.config.target_instance_id)
                .collect();
            target_ids.sort();
            target_ids.dedup();
            let targets = db::instance::find(
                &mut *txn,
                ObjectColumnFilter::List(db::instance::IdColumn, &target_ids),
            )
            .await?;
            for target in &targets {
                let address = vpc_ipv4(&mut *txn, target, vpc_id, &mut in_vpc).await?;
                private_addresses.insert(target.id, address);
            }
        }
    }
    Ok(public_ips
        .into_iter()
        .filter_map(|public_ip| {
            let target_instance_id = public_ip.config.target_instance_id?;
            let private_address = private_addresses.get(&target_instance_id).copied()??;
            Some(rpc::PublicIpMapping {
                id: Some(public_ip.id),
                public_address: public_ip.config.address.ip().to_string(),
                private_address: private_address.to_string(),
            })
        })
        .collect())
}

/// Builds the DPU's internet links, each with the one-to-one translations of
/// its instance's public IPs in the link's VPC. A public IP is left out while
/// the instance has no IPv4 address in the VPC.
pub(crate) async fn links_for_dpu(
    txn: &mut PgConnection,
    tray: &TrayInternetConfig,
    dpu_machine_id: &DpuMachineId,
) -> Result<Vec<rpc::TrayInternetLink>, CarbideError> {
    let mut links = Vec::new();
    for link in db::tray_internet_link::find_for_dpu(&mut *txn, dpu_machine_id).await? {
        let Some(instance) = db::instance::find_by_id(&mut *txn, link.instance_id).await? else {
            continue;
        };
        let Some(vpc) = db::vpc::find_by(
            &mut *txn,
            ObjectColumnFilter::One(db::vpc::IdColumn, &link.vpc_id),
        )
        .await?
        .pop() else {
            continue;
        };
        let Some(vni) = vpc.status.vni.and_then(|vni| u32::try_from(vni).ok()) else {
            continue;
        };
        let public_ips = public_ip_mappings(&mut *txn, link.vpc_id, Some(&instance)).await?;
        links.push(rpc::TrayInternetLink {
            vpc_id: link.vpc_id.to_string(),
            vni,
            slot: Some(rpc::GwSlotConfig {
                uplink: tray.uplink.clone(),
                vlan_id: u32::from(link.vlan_id),
                address: format!("{}/31", link.dpu_address()),
                gateway: link.leaf_address().to_string(),
                routes: Vec::new(),
                border_asn: None,
            }),
            peer_asn: tray.peer_asn,
            public_ips,
        });
    }
    Ok(links)
}
