// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! NIC firmware checks before a discovered or released host becomes available.

use carbide_libmlx_model::device::info::MlxDeviceInfo;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::NicFirmwareLockdownStatus;
use super::baseline::{VerifiedNicFirmware, usable_mac};
use crate::machine::status::{MachineStatus, MlxDeviceObservation};
use crate::nic_firmware::{NicFirmwareCardSelector, NicFirmwareResolution};

/// Why the selected cards cannot be qualified for a write with the current evidence.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum NicFirmwareQualificationError {
    /// Scout has yet to identify the host platform.
    #[error("waiting for the host DMI identity for NIC firmware qualification")]
    MissingDmi,
    /// The selected cards conflict with site policy or require incompatible options.
    #[error("{0}")]
    Policy(&'static str),
}

/// Progress retained with the card approvals while the host follows its ordinary lifecycle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InitialNicFirmwareStage {
    /// Ingestion still needs to check the selected cards.
    Discovery,
    /// Cards still requiring qualification before allocation, including earlier writes.
    /// Release enrolls this stage before cleanup. An idle DPU start can reserve
    /// an empty stage so fresh discovery checks the NICs before allocation.
    Requalifying {
        /// Physical cards that remain readiness obligations through setup and rediscovery.
        cards: Vec<NicFirmwareCardSelector>,
        /// Targets this preparation has handed to Scout. Earlier writes alone
        /// do not populate this list or establish a pending submission.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        submitted: Vec<NicFirmwareCardSelector>,
    },
    /// Recheck these approvals before the host becomes available for allocation.
    Checked {
        /// Qualified cards that must pass the final inventory check before allocation.
        cards: Vec<NicFirmwareCardSelector>,
    },
}

/// Merge freshly verified identities into the cards still due before allocation.
/// The caller must have validated each report's identities against its whole
/// inventory. A GUID replaces its earlier MAC selector only when the same current
/// row uniquely reports both. Historical MACs cannot remove another card's
/// obligation, and historical approvals are untouched.
///
/// # Arguments
/// * `cards` - Saved readiness obligations, updated in place.
/// * `verified` - Approvals confirmed against the current whole-host inventory.
/// * `devices` - The current whole-host inventory used to confirm these approvals.
pub fn merge_verified_card_selectors(
    cards: &mut Vec<NicFirmwareCardSelector>,
    verified: &[VerifiedNicFirmware],
    devices: &[MlxDeviceInfo],
) {
    for VerifiedNicFirmware { identity, .. } in verified {
        if matches!(identity, NicFirmwareCardSelector::Guid(_))
            && let Ok(index) = identity.device_index(devices)
            && let Some(mac) = usable_mac(&devices[index])
            && NicFirmwareCardSelector::Mac(mac)
                .device_index(devices)
                .is_ok_and(|found| found == index)
        {
            cards.retain(|card| card != &NicFirmwareCardSelector::Mac(mac));
        }
        if !cards.contains(identity) {
            cards.push(identity.clone());
        }
    }
}

/// Candidate cards and their read-only observations while waiting for an update slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwarePreparation {
    /// Database time of the request, used for ordering and inventory freshness.
    pub requested_at: DateTime<Utc>,
    /// Lower bound for a replacement collection: a rejected report's collection
    /// time or the database time recorded when retrying a host or DPU reboot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_inventory_after: Option<DateTime<Utc>>,
    /// Whole-host inventory receipt used to select the cards for a lockdown query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_inventory_received_at: Option<DateTime<Utc>>,
    /// Why the manager is waiting or cannot execute the requested selection.
    pub diagnostic: Option<String>,
    /// Mutable until the manager rechecks the selection and saves a firmware operation.
    pub targets: Vec<NicFirmwarePreparationTarget>,
    /// Last hardware command known when gathering the targets' lockdown status.
    pub observed_dispatch: Option<uuid::Uuid>,
}

impl NicFirmwarePreparation {
    /// Start a firmware check that needs a fresh inventory before selecting cards.
    ///
    /// # Arguments
    /// * `requested_at` - Database time of the request, used for ordering and the inventory cutoff.
    pub fn awaiting_inventory(requested_at: DateTime<Utc>) -> Self {
        Self {
            requested_at,
            retry_inventory_after: None,
            preflight_inventory_received_at: None,
            diagnostic: None,
            targets: Vec::new(),
            observed_dispatch: None,
        }
    }

    /// The latest event after which Scout must collect this preparation's inventory.
    pub fn inventory_not_before(&self, status: &MachineStatus) -> DateTime<Utc> {
        let dispatch_time = status
            .hardware_dispatch
            .as_ref()
            .map(|command| command.settled_at.unwrap_or(command.started_at));
        self.retry_inventory_after
            .into_iter()
            .chain(status.last_reboot_time)
            .chain(dispatch_time)
            .fold(self.requested_at, std::cmp::max)
    }

    /// Return inventory that Scout collected and Core received after this request
    /// and any later retry, reboot, or hardware command.
    pub fn current_inventory<'a>(
        &self,
        status: &'a MachineStatus,
    ) -> Option<&'a MlxDeviceObservation> {
        let report = status.mlx_device_observation.as_ref()?;
        let barrier = self.inventory_not_before(status);
        (report.observed_at > barrier && report.received_at? > barrier).then_some(report)
    }
}

/// A candidate's mutable selection and the correlated lockdown status from Scout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwarePreparationTarget {
    /// Physical card identity for the lockdown query.
    pub selector: NicFirmwareCardSelector,
    /// PCI function selected from inventory and checked again before a flash.
    pub pci_name: String,
    /// Catalog entry and version that the manager must still confirm.
    pub resolution: NicFirmwareResolution,
    /// Last correlated status, or absent while Scout has yet to answer.
    pub lockdown: Option<NicFirmwareLockdownStatus>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Starting another card's flash must retain unrelated obligations without
    /// keeping a second selector for a card the same inventory already verified.
    #[test]
    fn verified_guid_replaces_mac_while_other_cards_remain_due() {
        let mut current = crate::test_support::nic_firmware::verified_card("card-a", "ConnectX");
        let mac = "02:00:00:00:00:01".parse().unwrap();
        current.base_mac = Some(mac);
        let target = NicFirmwareCardSelector::Guid("card-b".into());
        let unrelated = NicFirmwareCardSelector::Guid("card-c".into());
        let paired: MlxDeviceInfo = serde_json::from_value(serde_json::json!({
            "pci_name": "0000:01:00.0", "device_type": "ConnectX",
            "base_guid": "card-a", "base_mac": mac,
        }))
        .unwrap();
        let mut guid_only = paired.clone();
        guid_only.base_mac = None;
        let mut mac_only = paired.clone();
        mac_only.pci_name = "0000:02:00.0".into();
        mac_only.base_guid = None;
        for (scenario, devices, mut due, expected) in [
            // A fresh same-row alias replaces the old MAC, retaining other targets.
            (
                "current GUID and MAC pair",
                vec![paired],
                vec![
                    NicFirmwareCardSelector::Mac(mac),
                    target.clone(),
                    unrelated.clone(),
                ],
                vec![target, unrelated.clone(), current.identity.clone()],
            ),
            // The approval's old MAC now belongs to another card that still needs work.
            (
                "historical MAC belongs to a separate current card",
                vec![guid_only, mac_only],
                vec![
                    current.identity.clone(),
                    NicFirmwareCardSelector::Mac(mac),
                    unrelated.clone(),
                ],
                vec![
                    current.identity.clone(),
                    NicFirmwareCardSelector::Mac(mac),
                    unrelated,
                ],
            ),
        ] {
            merge_verified_card_selectors(&mut due, std::slice::from_ref(&current), &devices);

            assert_eq!(due, expected, "{scenario}");
        }
    }
}
