/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Administrator-owned declarations, independent of NMX-C observed domain identities.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::str::FromStr;

use carbide_uuid::nvlink::NvLinkDomainId;
use carbide_uuid::rack::{RackGroupId, RackId};
use chrono::{DateTime, Utc};
use config_version::{ConfigVersion, Versioned};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use crate::controller_outcome::PersistentStateHandlerOutcome;
use crate::expected_rack_group::ExpectedRackGroup;
// These Rack subtypes also define persisted Domain JSON; preserve its decoding compatibility.
use crate::rack::{
    FirmwareUpgradeJob, MaintenanceScope, NvosUpdateJob, RackMaintenanceState, RackValidationState,
};
use crate::rack_type::RackCapabilityType;

/// An immutable declaration of compute and NVSwitch tray membership.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct NvLinkDomain {
    /// Core-generated declaration identity, not an observed NMX-C domain UUID.
    pub id: NvLinkDomainId,
    /// Physical inventory group containing the declared trays' racks.
    pub rack_group_id: RackGroupId,
    /// Optional operator-facing name; names need not be unique.
    pub name: Option<String>,
    /// Positions ordered by rack index, slot index, and component type.
    #[sqlx(json)]
    pub members: Vec<NvLinkDomainMember>,
}

/// Administrator declaration with its persisted controller observations.
#[derive(Debug, FromRow)]
pub struct NvLinkDomainRecord {
    /// Declared identity and member positions.
    #[sqlx(flatten)]
    pub domain: NvLinkDomain,
    /// Absent for declarations predating controller adoption.
    #[sqlx(json(nullable))]
    pub controller_state: Option<NvLinkDomainState>,
    /// Version of the persisted lifecycle state.
    pub controller_state_version: Option<ConfigVersion>,
    /// Last controller iteration outcome.
    #[sqlx(json(nullable))]
    pub controller_state_outcome: Option<PersistentStateHandlerOutcome>,
    /// Time deletion was requested.
    pub deleted: Option<DateTime<Utc>>,
}

/// A tray position within the domain's rack group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvLinkDomainMember {
    /// Zero-based position in the rack group's ordered racks array.
    pub rack_index: u32,
    /// Caller-supplied tray slot index.
    pub slot_index: u32,
    /// Compute or Switch; power shelves cannot join an NVLink domain.
    pub component_type: NvLinkDomainMemberType,
}

/// Map each rack's lowest compute rack-unit position to slot 1, preserving physical offsets.
pub fn derive_managed_members(
    group: &ExpectedRackGroup,
) -> Result<Vec<NvLinkDomainMember>, String> {
    let mut positions = Vec::new();
    for (index, rack) in group.racks.iter().enumerate() {
        let Some(first) = rack
            .members
            .iter()
            .filter(|member| member.device_type == RackCapabilityType::Compute)
            .min_by_key(|member| member.position)
        else {
            if rack
                .members
                .iter()
                .any(|member| member.device_type == RackCapabilityType::Switch)
            {
                return Err(format!(
                    "rack {} has a switch but no compute position to anchor slot 1",
                    rack.rack_id
                ));
            }
            continue;
        };
        let position = |member: &crate::expected_rack_group::ExpectedRackGroupMember| {
            member.position.ok_or_else(|| {
                format!(
                    "rack {} member {} has no rack-unit position",
                    rack.rack_id, member.id
                )
            })
        };
        let base = position(first)?;
        let rack_index =
            u32::try_from(index).map_err(|_| format!("rack index {index} exceeds u32"))?;
        let mut occupied = HashSet::new();
        for member in &rack.members {
            let component_type = match member.device_type {
                RackCapabilityType::Compute => NvLinkDomainMemberType::Compute,
                RackCapabilityType::Switch => NvLinkDomainMemberType::Switch,
                RackCapabilityType::PowerShelf => continue,
            };
            let member_position = position(member)?;
            let slot_index = slot_index_from_position(member_position, base).ok_or_else(|| {
                format!(
                    "rack {} position {member_position} relative to base {base} exceeds slot range",
                    rack.rack_id
                )
            })?;
            if !occupied.insert((slot_index, component_type.clone())) {
                return Err(format!(
                    "rack {} declares multiple {component_type} members at slot {slot_index}",
                    rack.rack_id
                ));
            }
            positions.push(NvLinkDomainMember {
                rack_index,
                slot_index,
                component_type,
            });
        }
    }
    Ok(positions)
}

fn slot_index_from_position(position: u32, base: u32) -> Option<u32> {
    position
        .checked_sub(base)?
        .checked_add(1)
        .filter(|slot| i32::try_from(*slot).is_ok())
}

/// Component types that can participate in an NVLink Domain.
/// Parsing and serialization use the case-sensitive names Compute and Switch.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NvLinkDomainMemberType {
    /// A compute tray.
    Compute,
    /// An NVSwitch tray.
    Switch,
}

impl FromStr for NvLinkDomainMemberType {
    type Err = serde::de::value::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(serde::de::value::StrDeserializer::<Self::Err>::new(value))
    }
}

impl NvLinkDomainMemberType {
    /// Returns the case-sensitive name used in storage and RPC payloads.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Compute => "Compute",
            Self::Switch => "Switch",
        }
    }
}

impl fmt::Display for NvLinkDomainMemberType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The inventory a declared member's rack and slot are matched against to
/// find its tray. Configured with the lowercase names `actual` and `expected`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NvLinkDomainMemberSource {
    /// The rack and slot number each tray reports.
    #[default]
    Actual,
    /// The rack and `slot_id` label of each expected machine or switch,
    /// followed to the tray with the same BMC MAC address.
    Expected,
}

/// Persisted Domain lifecycle using the Rack controller's state organization.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NvLinkDomainState {
    /// A newly created Domain awaiting member discovery.
    #[default]
    Created,
    /// The controller is waiting for the declared member trays.
    Discovering,
    /// Validation progress after bringup or maintenance.
    Validating {
        /// Shared validation substate representation.
        validating_state: RackValidationState,
    },
    /// The Domain has completed ingestion and validation.
    Ready,
    /// Execution shared by first-time ingestion and requested maintenance.
    Maintenance {
        /// Shared firmware, NVOS, power, and fabric workflow substates.
        maintenance_state: RackMaintenanceState,
    },
    /// A lifecycle failure awaiting recovery.
    Error {
        /// Diagnostic cause of the failure.
        cause: String,
    },
    /// Deletion was requested; member positions remain claimed during cleanup.
    Deleting,
}

impl fmt::Display for NvLinkDomainState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Created => f.write_str("Created"),
            Self::Discovering => f.write_str("Discovering"),
            Self::Validating { validating_state } => write!(f, "Validating({validating_state})"),
            Self::Maintenance { maintenance_state } => {
                write!(f, "Maintenance({maintenance_state})")
            }
            Self::Ready => f.write_str("Ready"),
            Self::Error { cause } => write!(f, "Error({cause})"),
            Self::Deleting => f.write_str("Deleting"),
        }
    }
}

/// Persisted requests consumed by the Domain lifecycle controller.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvLinkDomainConfig {
    /// Derive default Domain membership from its rack group during initialization.
    #[serde(default)]
    pub managed: bool,
    /// Requested member-scoped maintenance; omission means no pending request.
    #[serde(default)]
    pub maintenance_requested: Option<MaintenanceScope>,
    /// Requests termination of the current maintenance operation.
    #[serde(default)]
    pub maintenance_termination_requested: bool,
    /// The request API is still storing the pending request's access tokens;
    /// maintenance does not start until they are stored.
    #[serde(default)]
    pub maintenance_credentials_pending: bool,
}

/// Declaration and runtime state loaded together for one controller iteration.
#[derive(Clone, Debug)]
pub struct NvLinkDomainSnapshot {
    /// Domain identity and declared member positions.
    pub domain: NvLinkDomain,
    /// Requests and their configuration version.
    pub config: Versioned<NvLinkDomainConfig>,
    /// Lifecycle state and its independent controller version.
    pub controller_state: Versioned<NvLinkDomainState>,
    /// Most recently persisted controller result.
    pub controller_state_outcome: Option<PersistentStateHandlerOutcome>,
    /// Deletion intent; positions remain reserved until teardown completes.
    pub deleted: Option<DateTime<Utc>>,
    /// Backend firmware jobs of the current maintenance, keyed by member rack.
    pub firmware_upgrade_jobs: BTreeMap<RackId, FirmwareUpgradeJob>,
    /// Backend NVOS jobs of the current maintenance, keyed by member rack.
    pub nvos_update_jobs: BTreeMap<RackId, NvosUpdateJob>,
}

/// Initiator recorded on device requests submitted by Domain maintenance.
pub fn nvlink_domain_maintenance_initiator(domain_id: &NvLinkDomainId) -> String {
    format!("{NVLINK_DOMAIN_MAINTENANCE_INITIATOR_PREFIX}{domain_id}")
}

/// The Domain whose maintenance posted a device request, if a Domain did.
pub fn nvlink_domain_id_from_initiator(initiator: &str) -> Option<NvLinkDomainId> {
    initiator
        .strip_prefix(NVLINK_DOMAIN_MAINTENANCE_INITIATOR_PREFIX)?
        .parse()
        .ok()
}

const RACK_MAINTENANCE_INITIATOR_PREFIX: &str = "rack-";
const NVLINK_DOMAIN_MAINTENANCE_INITIATOR_PREFIX: &str = "nvlink-domain-";

/// Returns true when a device request belongs to Rack or Domain maintenance,
/// whose firmware runs through the rack firmware backend.
pub fn is_rack_firmware_initiator(initiator: &str) -> bool {
    initiator.starts_with(RACK_MAINTENANCE_INITIATOR_PREFIX)
        || initiator.starts_with(NVLINK_DOMAIN_MAINTENANCE_INITIATOR_PREFIX)
}

#[cfg(test)]
mod tests;
