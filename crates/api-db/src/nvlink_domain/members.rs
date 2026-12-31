/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Shared position lookup for Domain ingestion and maintenance.

use std::collections::{BTreeMap, HashMap};

use carbide_uuid::machine::{HostMachineId, MachineId};
use carbide_uuid::nvlink::NvLinkDomainId;
use carbide_uuid::rack::{RackGroupId, RackId};
use carbide_uuid::switch::SwitchId;
use config_version::{ConfigVersion, Versioned};
use model::expected_rack_group::ExpectedRackGroup;
use model::machine::ManagedHostState;
use model::nvlink_domain::{NvLinkDomain, NvLinkDomainMember, NvLinkDomainMemberType};
use model::switch::SwitchControllerState;
use sqlx::types::Json;

use crate::db_read::AsDbReader;
use crate::{DatabaseError, DatabaseResult};

/// An actual discovered tray and its observed, versioned lifecycle state.
#[derive(Clone, Debug)]
pub enum NvLinkDomainTray {
    /// A stable compute host; predicted hosts and DPUs are excluded.
    Compute {
        /// Actual host identity.
        machine_id: HostMachineId,
        /// State observed during inventory lookup; no readiness filtering is applied.
        controller_state: Box<Versioned<ManagedHostState>>,
    },
    /// A switch that has not been soft-deleted.
    Switch {
        /// Actual switch identity.
        switch_id: SwitchId,
        /// State observed during inventory lookup; no readiness filtering is applied.
        controller_state: Box<Versioned<SwitchControllerState>>,
    },
}

/// One declared position mapped to its actual rack and optional discovered device.
#[derive(Clone, Debug)]
pub struct ResolvedNvLinkDomainMember {
    /// Original position, preserving the Domain declaration's order.
    pub member: NvLinkDomainMember,
    /// RackGroup's rack identity at the declared rack index.
    pub rack_id: RackId,
    /// None when no actual tray has been discovered at this position.
    pub tray: Option<NvLinkDomainTray>,
}

/// Membership of one declared Domain resolved against actual inventory.
#[derive(Clone, Debug)]
pub struct ResolvedNvLinkDomain {
    /// Declaration identity. Not the domain UUID NMX-C reports in Hello.
    pub id: NvLinkDomainId,
    /// Physical inventory group the declared positions index into.
    pub rack_group_id: RackGroupId,
    /// Every declared position, in declaration order.
    pub members: Vec<ResolvedNvLinkDomainMember>,
}

impl ResolvedNvLinkDomain {
    /// Discovered compute hosts at declared positions, in declaration order.
    pub fn host_machine_ids(&self) -> impl Iterator<Item = HostMachineId> + '_ {
        self.members.iter().filter_map(|member| match &member.tray {
            Some(NvLinkDomainTray::Compute { machine_id, .. }) => Some(*machine_id),
            _ => None,
        })
    }

    /// Discovered switches at declared positions, in declaration order.
    pub fn switch_ids(&self) -> impl Iterator<Item = SwitchId> + '_ {
        self.members.iter().filter_map(|member| match &member.tray {
            Some(NvLinkDomainTray::Switch { switch_id, .. }) => Some(*switch_id),
            _ => None,
        })
    }
}

/// A declaration whose positions cannot be resolved against inventory.
#[derive(Clone, Debug)]
pub struct UnresolvedNvLinkDomain {
    /// Declaration identity.
    pub id: NvLinkDomainId,
    /// Why the declaration could not be resolved against inventory.
    pub reason: String,
}

/// Every declared Domain, split by whether its positions resolved.
#[derive(Debug, Default)]
pub struct ResolvedNvLinkDomains {
    /// Domains whose declaration maps onto rack group and inventory, in UUID order.
    pub resolved: Vec<ResolvedNvLinkDomain>,
    /// Domains left to their owner because the declaration or inventory is invalid.
    pub unresolved: Vec<UnresolvedNvLinkDomain>,
}

type Position = (RackId, i64);

#[derive(Clone)]
struct TrayPosition {
    rack_id: RackId,
    component_type: NvLinkDomainMemberType,
    slot_index: u32,
}

/// What inventory holds at one position of one component type.
enum Occupant {
    Tray(NvLinkDomainTray),
    /// More than one live tray of the type claims the position.
    Ambiguous,
}

#[derive(Default)]
struct Inventory {
    compute: HashMap<Position, Occupant>,
    switches: HashMap<Position, Occupant>,
}

impl Inventory {
    /// The tray at `position`, `None` when undiscovered, or the reason the position is ambiguous.
    fn get(&self, position: &TrayPosition) -> Result<Option<NvLinkDomainTray>, String> {
        let key = (position.rack_id.clone(), i64::from(position.slot_index));
        let occupant = match position.component_type {
            NvLinkDomainMemberType::Compute => self.compute.get(&key),
            NvLinkDomainMemberType::Switch => self.switches.get(&key),
        };
        match occupant {
            None => Ok(None),
            Some(Occupant::Tray(tray)) => Ok(Some(tray.clone())),
            Some(Occupant::Ambiguous) => Err(format!(
                "multiple actual trays of the same type occupy rack {} slot {}",
                position.rack_id, position.slot_index
            )),
        }
    }
}

fn positions(
    members: &[TrayPosition],
    component_type: NvLinkDomainMemberType,
) -> (Vec<String>, Vec<i64>) {
    members
        .iter()
        .filter(|member| member.component_type == component_type)
        .map(|member| (member.rack_id.to_string(), i64::from(member.slot_index)))
        .unzip()
}

fn insert(
    inventory: &mut HashMap<Position, Occupant>,
    rack_id: RackId,
    slot_number: i32,
    tray: NvLinkDomainTray,
) {
    inventory
        .entry((rack_id, i64::from(slot_number)))
        .and_modify(|occupant| *occupant = Occupant::Ambiguous)
        .or_insert(Occupant::Tray(tray));
}

/// Identify discovered compute members for failure cleanup without decoding
/// device states. Skip missing or ambiguous positions, including during termination.
pub async fn compute_ids_by_rack<DB: AsDbReader>(
    db: &mut DB,
    domain: &NvLinkDomain,
) -> DatabaseResult<BTreeMap<RackId, Vec<HostMachineId>>> {
    let mut targets = BTreeMap::<RackId, Vec<HostMachineId>>::new();
    let Some(group) =
        crate::expected_rack_group::find_by_rack_group_id(db.as_db_reader(), &domain.rack_group_id)
            .await?
    else {
        return Ok(targets);
    };
    let Ok(members) = member_racks(domain, &group) else {
        return Ok(targets);
    };
    let (racks, slots) = positions(&tray_positions(&members), NvLinkDomainMemberType::Compute);
    if racks.is_empty() {
        return Ok(targets);
    }
    let query = "SELECT id, rack_id, slot_number FROM machines
        WHERE (rack_id, slot_number) IN (SELECT * FROM unnest($1::text[], $2::bigint[]))";
    let rows: Vec<(MachineId, RackId, i32)> = sqlx::query_as(query)
        .bind(racks)
        .bind(slots)
        .fetch_all(db.as_db_reader())
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let mut hosts = BTreeMap::new();
    for (id, rack, slot) in rows {
        if id.machine_type().is_host() {
            let host = HostMachineId::try_from(id)
                .map_err(|e| DatabaseError::new(query, sqlx::Error::Decode(e.into())))?;
            hosts
                .entry((rack, slot))
                .and_modify(|value| *value = None)
                .or_insert(Some(host));
        }
    }
    for ((rack, _), host) in hosts {
        if let Some(id) = host {
            targets.entry(rack).or_default().push(id);
        }
    }
    Ok(targets)
}

async fn load_inventory<DB: AsDbReader>(
    db: &mut DB,
    members: &[TrayPosition],
) -> DatabaseResult<Inventory> {
    let mut inventory = Inventory::default();
    let (rack_ids, slots) = positions(members, NvLinkDomainMemberType::Compute);
    if !rack_ids.is_empty() {
        // SlotID is persisted as slot_number; tray_index is a separate RMS location field.
        let query = "SELECT id, rack_id, slot_number, controller_state, controller_state_version
            FROM machines WHERE (rack_id, slot_number) IN
            (SELECT * FROM unnest($1::text[], $2::bigint[]))";
        let rows: Vec<(
            MachineId,
            RackId,
            i32,
            Json<serde_json::Value>,
            ConfigVersion,
        )> = sqlx::query_as(query)
            .bind(rack_ids)
            .bind(slots)
            .fetch_all(db.as_db_reader())
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
        for (id, rack_id, slot_number, state, version) in rows {
            if !id.machine_type().is_host() {
                continue;
            }
            let machine_id = HostMachineId::try_from(id)
                .map_err(|e| DatabaseError::new(query, sqlx::Error::Decode(e.into())))?;
            let state = serde_json::from_value(state.0)
                .map_err(|e| DatabaseError::new(query, sqlx::Error::Decode(e.into())))?;
            insert(
                &mut inventory.compute,
                rack_id,
                slot_number,
                NvLinkDomainTray::Compute {
                    machine_id,
                    controller_state: Box::new(Versioned::new(state, version)),
                },
            );
        }
    }
    let (rack_ids, slots) = positions(members, NvLinkDomainMemberType::Switch);
    if !rack_ids.is_empty() {
        let query = "SELECT id, rack_id, slot_number, controller_state, controller_state_version
            FROM switches WHERE deleted IS NULL AND (rack_id, slot_number) IN
            (SELECT * FROM unnest($1::text[], $2::bigint[]))";
        let rows: Vec<(
            SwitchId,
            RackId,
            i32,
            Json<SwitchControllerState>,
            ConfigVersion,
        )> = sqlx::query_as(query)
            .bind(rack_ids)
            .bind(slots)
            .fetch_all(db.as_db_reader())
            .await
            .map_err(|e| DatabaseError::query(query, e))?;
        for (switch_id, rack_id, slot_number, state, version) in rows {
            insert(
                &mut inventory.switches,
                rack_id,
                slot_number,
                NvLinkDomainTray::Switch {
                    switch_id,
                    controller_state: Box::new(Versioned::new(state.0, version)),
                },
            );
        }
    }
    Ok(inventory)
}

/// Resolve every Domain member, using RackGroup only to map rack index to rack ID.
/// Device identity and state come from actual inventory, matched by slot_number (SlotID).
/// Missing trays remain None; invalid rack indexes and ambiguous inventory are errors.
/// Inventory is read in one batch per device type with declared positions.
///
/// Each query borrows the supplied [`AsDbReader`]; no transaction is started here.
/// A shared snapshot depends on the caller's handle and isolation level.
pub async fn resolve_domain_members<DB: AsDbReader>(
    db: &mut DB,
    domain: &NvLinkDomain,
) -> DatabaseResult<Vec<ResolvedNvLinkDomainMember>> {
    let group =
        crate::expected_rack_group::find_by_rack_group_id(db.as_db_reader(), &domain.rack_group_id)
            .await?
            .ok_or_else(|| DatabaseError::NotFoundError {
                kind: "expected_rack_group",
                id: domain.rack_group_id.to_string(),
            })?;
    let mut members = member_racks(domain, &group).map_err(DatabaseError::FailedPrecondition)?;
    let positions = tray_positions(&members);
    let inventory = load_inventory(db, &positions).await?;
    attach_trays(&mut members, &positions, &inventory)
        .map_err(DatabaseError::FailedPrecondition)?;
    Ok(members)
}

/// `domains` with their members placed onto the rack group's racks, or the
/// reason they cannot be placed. Placement does not read tray inventory.
async fn place_domains<DB: AsDbReader>(
    db: &mut DB,
    domains: Vec<NvLinkDomain>,
) -> DatabaseResult<
    Vec<(
        NvLinkDomain,
        Result<Vec<ResolvedNvLinkDomainMember>, String>,
    )>,
> {
    let groups = rack_groups(db, &domains).await?;

    Ok(domains
        .into_iter()
        .map(|domain| {
            let placed = groups
                .get(&domain.rack_group_id)
                .ok_or_else(|| format!("rack group {} not found", domain.rack_group_id))
                .and_then(|group| member_racks(&domain, group));
            (domain, placed)
        })
        .collect())
}

/// Resolve every Domain without a pending deletion in one inventory pass.
///
/// Uses the same rack-index mapping and position matching as
/// [`resolve_domain_members`], reading all rack groups together and inventory in
/// one batch per device type with declared positions. A Domain whose rack group
/// is missing, whose rack index is outside the group, or whose position is ambiguous
/// is reported in `unresolved` instead of failing the pass. Database errors still fail
/// the whole call.
///
/// Each query borrows the supplied [`AsDbReader`]; no transaction is started here.
/// Pool reads can observe different snapshots between the declaration, rack-group,
/// and inventory queries.
pub async fn resolve_all_domain_members<DB: AsDbReader>(
    db: &mut DB,
) -> DatabaseResult<ResolvedNvLinkDomains> {
    let domains = super::find_not_deleted(db.as_db_reader()).await?;
    resolve_domains_members(db, domains).await
}

/// Resolve the given Domains in one inventory pass, as
/// [`resolve_all_domain_members`] does for every Domain without a pending
/// deletion. The query count does not depend on how many Domains are given.
pub async fn resolve_domains_members<DB: AsDbReader>(
    db: &mut DB,
    domains: Vec<NvLinkDomain>,
) -> DatabaseResult<ResolvedNvLinkDomains> {
    let mut result = ResolvedNvLinkDomains::default();
    let mut pending: Vec<(ResolvedNvLinkDomain, Vec<TrayPosition>)> = Vec::new();
    for (domain, placed) in place_domains(db, domains).await? {
        match placed {
            Ok(members) => {
                let positions = tray_positions(&members);
                pending.push((
                    ResolvedNvLinkDomain {
                        id: domain.id,
                        rack_group_id: domain.rack_group_id,
                        members,
                    },
                    positions,
                ));
            }
            Err(reason) => result.unresolved.push(UnresolvedNvLinkDomain {
                id: domain.id,
                reason,
            }),
        }
    }

    let all_positions: Vec<TrayPosition> = pending
        .iter()
        .flat_map(|(_, positions)| positions.iter().cloned())
        .collect();
    let inventory = load_inventory(db, &all_positions).await?;
    for (mut domain, positions) in pending {
        match attach_trays(&mut domain.members, &positions, &inventory) {
            Ok(()) => result.resolved.push(domain),
            Err(reason) => result.unresolved.push(UnresolvedNvLinkDomain {
                id: domain.id,
                reason,
            }),
        }
    }
    Ok(result)
}

/// Map each declared rack index onto the rack group's rack identity.
fn member_racks(
    domain: &NvLinkDomain,
    group: &ExpectedRackGroup,
) -> Result<Vec<ResolvedNvLinkDomainMember>, String> {
    domain
        .members
        .iter()
        .map(|member| {
            let rack = usize::try_from(member.rack_index)
                .ok()
                .and_then(|index| group.racks.get(index))
                .ok_or_else(|| {
                    format!(
                        "domain {} rack index {} is outside rack group {}",
                        domain.id, member.rack_index, group.rack_group_id
                    )
                })?;
            Ok(ResolvedNvLinkDomainMember {
                member: member.clone(),
                rack_id: rack.rack_id.clone(),
                tray: None,
            })
        })
        .collect()
}

fn tray_positions(members: &[ResolvedNvLinkDomainMember]) -> Vec<TrayPosition> {
    members
        .iter()
        .map(|member| TrayPosition {
            rack_id: member.rack_id.clone(),
            component_type: member.member.component_type.clone(),
            slot_index: member.member.slot_index,
        })
        .collect()
}

/// Fill each member's tray from `inventory`; fails on the first ambiguous position.
fn attach_trays(
    members: &mut [ResolvedNvLinkDomainMember],
    positions: &[TrayPosition],
    inventory: &Inventory,
) -> Result<(), String> {
    for (member, position) in members.iter_mut().zip(positions) {
        member.tray = inventory.get(position)?;
    }
    Ok(())
}

/// Racks in which `domain` declares at least one position, sorted. Positions
/// whose rack index is outside the rack group are skipped, and a missing rack
/// group declares no racks. Tray inventory is not read.
pub async fn declared_rack_ids<DB: AsDbReader>(
    db: &mut DB,
    domain: &NvLinkDomain,
) -> DatabaseResult<Vec<RackId>> {
    let groups = rack_groups(db, std::slice::from_ref(domain)).await?;
    Ok(declared_racks(domain, &groups))
}

/// The member rack at the lowest rack group index, if any position places.
pub async fn first_declared_rack_id<DB: AsDbReader>(
    db: &mut DB,
    domain: &NvLinkDomain,
) -> DatabaseResult<Option<RackId>> {
    let groups = rack_groups(db, std::slice::from_ref(domain)).await?;
    let Some(group) = groups.get(&domain.rack_group_id) else {
        return Ok(None);
    };
    Ok(domain
        .members
        .iter()
        .filter_map(|member| usize::try_from(member.rack_index).ok())
        .filter(|index| *index < group.racks.len())
        .min()
        .map(|index| group.racks[index].rack_id.clone()))
}

/// Every rack a Domain declares a position in, mapped to those Domains sorted
/// by ID. A Domain pending deletion still counts until it is removed, a Domain
/// counts whether or not its trays are discovered, and a position that cannot
/// be placed onto the rack group does not hide the Domain's other positions.
pub async fn domain_ids_by_rack<DB: AsDbReader>(
    db: &mut DB,
) -> DatabaseResult<HashMap<RackId, Vec<NvLinkDomainId>>> {
    let domains = super::find_all(db.as_db_reader()).await?;
    let groups = rack_groups(db, &domains).await?;
    let mut owners: HashMap<RackId, Vec<NvLinkDomainId>> = HashMap::new();
    for domain in &domains {
        for rack_id in declared_racks(domain, &groups) {
            owners.entry(rack_id).or_default().push(domain.id.clone());
        }
    }
    for ids in owners.values_mut() {
        ids.sort();
    }
    Ok(owners)
}

/// Domains that declare a position in `rack_id`, sorted by ID, under the rules
/// of [`domain_ids_by_rack`].
pub async fn domain_ids_for_rack<DB: AsDbReader>(
    db: &mut DB,
    rack_id: &RackId,
) -> DatabaseResult<Vec<NvLinkDomainId>> {
    Ok(domain_ids_by_rack(db)
        .await?
        .remove(rack_id)
        .unwrap_or_default())
}

async fn rack_groups<DB: AsDbReader>(
    db: &mut DB,
    domains: &[NvLinkDomain],
) -> DatabaseResult<HashMap<RackGroupId, ExpectedRackGroup>> {
    let mut group_ids: Vec<RackGroupId> = domains
        .iter()
        .map(|domain| domain.rack_group_id.clone())
        .collect();
    group_ids.sort();
    group_ids.dedup();
    Ok(
        crate::expected_rack_group::find_by_ids(db.as_db_reader(), &group_ids)
            .await?
            .into_iter()
            .map(|group| (group.rack_group_id.clone(), group))
            .collect(),
    )
}

fn declared_racks(
    domain: &NvLinkDomain,
    groups: &HashMap<RackGroupId, ExpectedRackGroup>,
) -> Vec<RackId> {
    let Some(group) = groups.get(&domain.rack_group_id) else {
        return Vec::new();
    };
    let mut racks = domain
        .members
        .iter()
        .filter_map(|member| {
            usize::try_from(member.rack_index)
                .ok()
                .and_then(|index| group.racks.get(index))
                .map(|rack| rack.rack_id.clone())
        })
        .collect::<Vec<_>>();
    racks.sort();
    racks.dedup();
    racks
}

/// Find an actual tray by rack, component type, and slot_number (SlotID).
/// Returns None if undiscovered; rejects multiple active matches.
/// The inventory query borrows the supplied [`AsDbReader`], including any caller-owned transaction.
pub async fn find_tray<DB: AsDbReader>(
    db: &mut DB,
    rack_id: &RackId,
    component_type: NvLinkDomainMemberType,
    slot_index: u32,
) -> DatabaseResult<Option<NvLinkDomainTray>> {
    let position = TrayPosition {
        rack_id: rack_id.clone(),
        slot_index,
        component_type,
    };
    let inventory = load_inventory(db, std::slice::from_ref(&position)).await?;
    inventory
        .get(&position)
        .map_err(DatabaseError::FailedPrecondition)
}

#[cfg(test)]
mod tests;
