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
//! GW placement: public IPs translated on the GW DPUs of the VPC's group.
//!
//! A VPC with a public IP holds one internet slot on every GW DPU of its
//! GW group, and those GW DPUs render the VPC's routing instance on the
//! slot. Core places the VPC on a group with its first public IP and keeps it
//! there until its last public IP is deleted. The VPC does not store its
//! group; it is the group on the VPC's slot assignments.
//!
//! A GW DPU carries every VPC of its group and routes between them and the
//! border by VNI, so a VPC whose address space overlaps another VPC's gets no
//! slot, and a VPC with a slot cannot come to overlap one.

use std::collections::{BTreeMap, HashMap};

use ::rpc::forge as rpc;
use carbide_network::virtualization::VpcVirtualizationType;
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use db::ObjectColumnFilter;
use ipnetwork::IpNetwork;
use model::ConfigValidationError;
use model::gw_slot::{GwSlotAssignment, GwSlotKind};
use model::vpc::Vpc;
use sqlx::PgConnection;

use crate::api::Api;
use crate::cfg::file::{CarbideConfig, GwDpuConfig, GwRouteTargetConfig, GwSlotConfig};
use crate::handlers::tray_internet;
use crate::{CarbideError, CarbideResult};

/// Returns the configured GW DPU with this id.
pub(crate) fn find_gw_dpu<'a>(
    config: &'a CarbideConfig,
    dpu_machine_id: &DpuMachineId,
) -> Option<&'a GwDpuConfig> {
    config
        .gw_dpus
        .iter()
        .find(|gw_dpu| gw_dpu.dpu_machine_id == (*dpu_machine_id).into())
}

fn gw_dpu_id(gw_dpu: &GwDpuConfig) -> CarbideResult<DpuMachineId> {
    DpuMachineId::try_from(gw_dpu.dpu_machine_id).map_err(|_| CarbideError::Internal {
        message: format!("GW DPU {} is not a DPU", gw_dpu.dpu_machine_id),
    })
}

/// The site's GW groups by name, each with its GW DPUs in config order.
fn groups(config: &CarbideConfig) -> BTreeMap<&str, Vec<&GwDpuConfig>> {
    let mut groups: BTreeMap<&str, Vec<&GwDpuConfig>> = BTreeMap::new();
    for gw_dpu in &config.gw_dpus {
        groups.entry(&gw_dpu.group).or_default().push(gw_dpu);
    }
    groups
}

/// The first internet slot of the GW DPU that is not taken.
fn free_internet_slot<'a>(
    gw_dpu: &'a GwDpuConfig,
    taken: &HashMap<DpuMachineId, Vec<(String, u16)>>,
    dpu_machine_id: &DpuMachineId,
) -> Option<&'a GwSlotConfig> {
    let taken = taken.get(dpu_machine_id);
    gw_dpu.internet_slots.iter().find(|slot| {
        !taken.is_some_and(|taken| {
            taken
                .iter()
                .any(|(uplink, vlan_id)| *uplink == slot.uplink && *vlan_id == slot.vlan_id)
        })
    })
}

fn no_free_slot(dpu_machine_id: &DpuMachineId) -> CarbideError {
    CarbideError::FailedPrecondition(format!("GW DPU {dpu_machine_id} has no free internet slot"))
}

/// The VPC's L3 VNI VLAN on the GW DPU: the one it holds there already, or
/// the lowest of `gw_l3vni_vlans` that no VPC holds there. Records a new one
/// in `l3vni_vlans`.
fn take_l3vni_vlan(
    config: &CarbideConfig,
    l3vni_vlans: &mut HashMap<DpuMachineId, Vec<(VpcId, u16)>>,
    dpu_machine_id: DpuMachineId,
    vpc_id: VpcId,
) -> CarbideResult<u16> {
    let held = l3vni_vlans.entry(dpu_machine_id).or_default();
    if let Some((_, vlan)) = held.iter().find(|(vpc, _)| *vpc == vpc_id) {
        return Ok(*vlan);
    }
    // Startup refuses GW DPUs without the range.
    let vlans = config.gw_l3vni_vlans.as_ref().ok_or_else(|| {
        CarbideError::FailedPrecondition("the site has GW DPUs and no gw_l3vni_vlans".to_string())
    })?;
    let vlan = vlans
        .range()
        .find(|vlan| !held.iter().any(|(_, taken)| taken == vlan))
        .ok_or_else(|| {
            CarbideError::ResourceExhausted(format!(
                "GW DPU {dpu_machine_id} has no free VLAN left in gw_l3vni_vlans"
            ))
        })?;
    held.push((vpc_id, vlan));
    Ok(vlan)
}

/// Chooses the group for a VPC that holds no slot yet: among the groups whose
/// GW DPUs list internet slots, the one with the fewest VPCs among those
/// where every GW DPU carries fewer than the cap and has a free internet slot,
/// the first by name among equals.
fn choose_group<'a>(
    config: &'a CarbideConfig,
    assignments: &[GwSlotAssignment],
    taken: &HashMap<DpuMachineId, Vec<(String, u16)>>,
) -> CarbideResult<&'a str> {
    let mut vpcs_by_dpu: HashMap<DpuMachineId, Vec<VpcId>> = HashMap::new();
    let mut vpcs_by_group: HashMap<&str, Vec<VpcId>> = HashMap::new();
    for assignment in assignments {
        let on_dpu = vpcs_by_dpu.entry(assignment.gw_dpu_machine_id).or_default();
        if !on_dpu.contains(&assignment.vpc_id) {
            on_dpu.push(assignment.vpc_id);
        }
        let in_group = vpcs_by_group
            .entry(assignment.gw_group.as_str())
            .or_default();
        if !in_group.contains(&assignment.vpc_id) {
            in_group.push(assignment.vpc_id);
        }
    }
    let cap = usize::try_from(config.gw_max_vpcs_per_dpu).unwrap_or(usize::MAX);

    let mut with_room = Vec::new();
    for (name, gw_dpus) in groups(config) {
        // Startup makes every GW DPU of a group list the same slot kinds.
        if gw_dpus
            .iter()
            .all(|gw_dpu| gw_dpu.internet_slots.is_empty())
        {
            continue;
        }
        let mut ids = Vec::new();
        for gw_dpu in &gw_dpus {
            ids.push((gw_dpu_id(gw_dpu)?, *gw_dpu));
        }
        if ids
            .iter()
            .all(|(id, _)| vpcs_by_dpu.get(id).map_or(0, Vec::len) < cap)
        {
            with_room.push((vpcs_by_group.get(name).map_or(0, Vec::len), name, ids));
        }
    }
    // BTreeMap order makes the sort stable by name among equal counts.
    with_room.sort_by_key(|(count, _, _)| *count);
    let Some((_, _, first_ids)) = with_room.first() else {
        return Err(CarbideError::ResourceExhausted(format!(
            "every GW group has a GW DPU at gw_max_vpcs_per_dpu ({cap} VPCs); a GW \
             group must be added before another VPC can have a public IP"
        )));
    };
    for (_, name, ids) in &with_room {
        if ids
            .iter()
            .all(|(id, gw_dpu)| free_internet_slot(gw_dpu, taken, id).is_some())
        {
            return Ok(*name);
        }
    }
    let (lacking, _) = first_ids
        .iter()
        .find(|(id, gw_dpu)| free_internet_slot(gw_dpu, taken, id).is_none())
        .ok_or_else(|| CarbideError::Internal {
            message: "a GW group without a free slot has no GW DPU lacking one".to_string(),
        })?;
    Err(no_free_slot(lacking))
}

/// Refuses a VPC the GW DPUs cannot carry: one that is not an FNN VPC, or
/// whose address space overlaps another VPC's.
async fn check_vpc(txn: &mut PgConnection, vpc: &Vpc) -> CarbideResult<()> {
    if vpc.config.network_virtualization_type != VpcVirtualizationType::Fnn {
        return Err(CarbideError::FailedPrecondition(format!(
            "VPC {} is not an FNN VPC; only FNN VPCs can have public IPs on GW DPUs",
            vpc.id
        )));
    }
    if db::gw_slot::vpc_shares_address_space(&mut *txn, vpc.id).await? {
        return Err(CarbideError::FailedPrecondition(format!(
            "VPC {} shares address space with another VPC and cannot use the GW DPUs",
            vpc.id
        )));
    }
    Ok(())
}

/// Gives the VPC an internet slot on every GW DPU of its group, keeping any
/// it holds, and places it on a group first when it holds none. The caller
/// holds the tenant prefix overlap lock.
pub(crate) async fn assign_internet_slots(
    txn: &mut PgConnection,
    config: &CarbideConfig,
    vpc: &Vpc,
) -> CarbideResult<()> {
    if config
        .gw_dpus
        .iter()
        .all(|gw_dpu| gw_dpu.internet_slots.is_empty())
    {
        return Err(CarbideError::FailedPrecondition(
            "the site has no GW DPU with internet slots".to_string(),
        ));
    }
    check_vpc(&mut *txn, vpc).await?;
    db::gw_slot::lock(&mut *txn).await?;
    let assignments = db::gw_slot::find_all(&mut *txn).await?;
    let taken = db::gw_slot::find_taken_slots(&mut *txn).await?;
    let mut l3vni_vlans = db::gw_slot::find_l3vni_vlans(&mut *txn).await?;
    let held: Vec<&GwSlotAssignment> = assignments
        .iter()
        .filter(|assignment| assignment.vpc_id == vpc.id)
        .collect();
    let group = match held.first() {
        Some(assignment) => assignment.gw_group.clone(),
        None => choose_group(config, &assignments, &taken)?.to_string(),
    };
    for gw_dpu in config.gw_dpus.iter().filter(|gw_dpu| gw_dpu.group == group) {
        let id = gw_dpu_id(gw_dpu)?;
        if held.iter().any(|assignment| {
            assignment.gw_dpu_machine_id == id && assignment.kind == GwSlotKind::Internet
        }) {
            continue;
        }
        let slot = free_internet_slot(gw_dpu, &taken, &id).ok_or_else(|| no_free_slot(&id))?;
        let l3vni_vlan = take_l3vni_vlan(config, &mut l3vni_vlans, id, vpc.id)?;
        db::gw_slot::assign(
            &mut *txn,
            &GwSlotAssignment {
                gw_dpu_machine_id: id,
                kind: GwSlotKind::Internet,
                uplink: slot.uplink.clone(),
                vlan_id: slot.vlan_id,
                gw_group: group.clone(),
                vpc_id: vpc.id,
                l3vni_vlan,
            },
        )
        .await?;
    }
    Ok(())
}

/// Frees the VPC's internet slots once it has no public IP left. Call it after
/// the delete, in the same transaction.
pub(crate) async fn release_internet_slots_if_unused(
    txn: &mut PgConnection,
    vpc_id: VpcId,
) -> CarbideResult<()> {
    db::gw_slot::lock(&mut *txn).await?;
    if !db::public_ip::vpc_has_public_ips(&mut *txn, vpc_id).await? {
        db::gw_slot::release_internet(&mut *txn, vpc_id).await?;
    }
    Ok(())
}

/// Refuses a new prefix of `vpc_id` that overlaps another VPC's prefix while
/// either VPC holds a GW slot. The caller holds the tenant prefix overlap
/// lock. The message does not name the other VPC, which may be another
/// tenant's.
pub(crate) async fn check_new_prefix(
    txn: &mut PgConnection,
    vpc_id: VpcId,
    prefix: IpNetwork,
) -> CarbideResult<()> {
    if db::gw_slot::prefix_would_share_gw_space(&mut *txn, vpc_id, prefix).await? {
        return Err(CarbideError::InvalidArgument(format!(
            "the prefix {prefix} overlaps another VPC's address space while one of the two VPCs \
             has public IPs on the GW DPUs"
        )));
    }
    Ok(())
}

/// Builds the VPCs a GW DPU carries: those holding an internet slot on it,
/// which are VPCs of its group only.
pub(crate) async fn gw_vpcs_for_dpu(
    txn: &mut PgConnection,
    gw_dpu: &GwDpuConfig,
    gw_route_target: Option<GwRouteTargetConfig>,
    dpu_machine_id: &DpuMachineId,
) -> CarbideResult<Vec<rpc::GwVpc>> {
    let mut gw_vpcs = Vec::new();
    for assignment in db::gw_slot::find_for_dpu(&mut *txn, dpu_machine_id).await? {
        let Some(slot) = gw_dpu
            .internet_slots
            .iter()
            .find(|slot| slot.uplink == assignment.uplink && slot.vlan_id == assignment.vlan_id)
        else {
            tracing::warn!(
                %dpu_machine_id,
                uplink = %assignment.uplink,
                vlan_id = assignment.vlan_id,
                "assigned internet slot is not in the GW DPU's configuration"
            );
            continue;
        };
        let Some(vpc) = db::vpc::find_by(
            &mut *txn,
            ObjectColumnFilter::One(db::vpc::IdColumn, &assignment.vpc_id),
        )
        .await?
        .pop() else {
            continue;
        };
        let Some(vni) = vpc.status.vni.and_then(|vni| u32::try_from(vni).ok()) else {
            continue;
        };
        let public_ips = tray_internet::public_ip_mappings(&mut *txn, vpc.id, None).await?;
        gw_vpcs.push(rpc::GwVpc {
            vpc_id: vpc.id.to_string(),
            vni,
            internet_slot: Some(rpc::GwSlotConfig {
                uplink: slot.uplink.clone(),
                vlan_id: u32::from(slot.vlan_id),
                address: slot.address.to_string(),
                gateway: slot.gateway.to_string(),
                routes: gw_dpu
                    .internet_routes
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                border_asn: gw_dpu.border_asn,
            }),
            public_ips,
            gw_route_target: gw_route_target.map(|gw| gw.for_vni(vni)),
            l3vni_vlan: u32::from(assignment.l3vni_vlan),
        });
    }
    Ok(gw_vpcs)
}

/// Brings stored assignments in line with the configured GW DPUs before
/// Core serves requests. Refuses to start when a site pool overlaps a stored
/// VPC or segment prefix, when a stored VPC override names a target under
/// the GW route target ASN, or when a GW DPU holds slots of another group
/// than the one configured. A GW DPU added to a group takes an internet
/// slot for each VPC of the group, and Core refuses to start when it lacks
/// them.
pub(crate) async fn apply_site_config(api: &Api) -> CarbideResult<()> {
    let config = &api.runtime_config;
    let mut txn = api.txn_begin().await?;
    if let Some(gw) = config.gw_route_target {
        for (vpc_id, overrides) in db::vpc::find_routing_profile_overrides(&mut txn).await? {
            if overrides.route_targets().any(|target| target.asn == gw.asn) {
                return Err(config_error(format!(
                    "VPC {vpc_id} has a route target override under gw_route_target.asn {}; \
                     choose another asn",
                    gw.asn
                )));
            }
        }
    }
    for (name, pool) in config.public_ip_site_pools() {
        if let Some((vpc_id, prefix)) =
            db::gw_slot::find_prefix_in(&mut txn, &[IpNetwork::V4(pool)]).await?
        {
            return Err(config_error(format!(
                "{name} {pool} overlaps prefix {prefix} of VPC {vpc_id}"
            )));
        }
    }
    // A GW DPU taken out of the configuration keeps its slots until it applied a config
    // without them, so the addresses it announced do not move to another VPC first.
    let configured = config
        .gw_dpus
        .iter()
        .map(gw_dpu_id)
        .collect::<CarbideResult<Vec<_>>>()?;
    db::gw_slot::release_unconfigured(&mut txn, &configured).await?;
    if config.gw_dpus.is_empty() {
        return Ok(txn.commit().await?);
    }

    db::gw_slot::lock(&mut txn).await?;
    let assignments = db::gw_slot::find_all(&mut txn).await?;
    let mut taken = db::gw_slot::find_taken_slots(&mut txn).await?;
    let mut l3vni_vlans = db::gw_slot::find_l3vni_vlans(&mut txn).await?;
    for assignment in &assignments {
        if let Some(gw_dpu) = find_gw_dpu(config, &assignment.gw_dpu_machine_id)
            && gw_dpu.group != assignment.gw_group
        {
            return Err(config_error(format!(
                "GW DPU {} holds slots of group {} and is configured in group {}; remove it, \
                 wait until it has left, then add it to the new group",
                assignment.gw_dpu_machine_id, assignment.gw_group, gw_dpu.group
            )));
        }
    }
    for gw_dpu in &config.gw_dpus {
        let id = gw_dpu_id(gw_dpu)?;
        let mut missing = Vec::new();
        let mut group_vpcs: Vec<VpcId> = assignments
            .iter()
            .filter(|assignment| {
                assignment.gw_group == gw_dpu.group && assignment.kind == GwSlotKind::Internet
            })
            .map(|assignment| assignment.vpc_id)
            .collect();
        group_vpcs.sort();
        group_vpcs.dedup();
        for vpc_id in group_vpcs {
            if assignments.iter().any(|assignment| {
                assignment.vpc_id == vpc_id
                    && assignment.gw_dpu_machine_id == id
                    && assignment.kind == GwSlotKind::Internet
            }) {
                continue;
            }
            let Some(slot) = free_internet_slot(gw_dpu, &taken, &id) else {
                missing.push(vpc_id);
                continue;
            };
            let l3vni_vlan = take_l3vni_vlan(config, &mut l3vni_vlans, id, vpc_id)
                .map_err(|error| config_error(error.to_string()))?;
            let assignment = GwSlotAssignment {
                gw_dpu_machine_id: id,
                kind: GwSlotKind::Internet,
                uplink: slot.uplink.clone(),
                vlan_id: slot.vlan_id,
                gw_group: gw_dpu.group.clone(),
                vpc_id,
                l3vni_vlan,
            };
            db::gw_slot::assign(&mut txn, &assignment).await?;
            taken
                .entry(id)
                .or_default()
                .push((assignment.uplink, assignment.vlan_id));
        }
        if !missing.is_empty() {
            return Err(config_error(format!(
                "GW DPU {id} needs {} more internet slots for the VPCs of group {}",
                missing.len(),
                gw_dpu.group
            )));
        }
    }
    txn.commit().await?;
    Ok(())
}

fn config_error(message: String) -> CarbideError {
    CarbideError::InvalidConfiguration(ConfigValidationError::InvalidValue(message))
}
