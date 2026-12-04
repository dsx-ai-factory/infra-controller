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

//! Firmware verified on a host's physical cards and writes that can make it stale.
//! Each machine row holds one JSON record. Its own structures reject unknown
//! fields so an older Core cannot erase a new verification or restoration rule
//! when merging an update. The embedded firmware and catalog types use their
//! own deserialization contracts.

use carbide_libmlx_model::device::identity::MlxDeviceSelectorError;
use carbide_libmlx_model::device::info::MlxDeviceInfo;
use carbide_libmlx_model::firmware::FirmwareSpec;
use chrono::{DateTime, Utc};
use config_version::ConfigVersion;
use mac_address::MacAddress;
use serde::{Deserialize, Serialize};

use super::{NicFirmwareLockdownStep, NicFirmwareOperation, NicFirmwarePhase, NicFirmwareTarget};
use crate::machine::status::MlxDeviceObservation;
use crate::nic_firmware::{
    NicFirmwareArtifact, NicFirmwareCardSelector, NicFirmwareHardware, NicFirmwareProfileId,
};

/// Approval survives a profile edit or PCI move. A write keeps the old image
/// available for restoration but no longer certifies what is running.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareBaseline {
    /// Verified images, including images a later write made stale. Distinct known GUIDs
    /// or distinguishable hardware/firmware tuples can have used the same MAC.
    pub cards: Vec<VerifiedNicFirmware>,
    /// Physical cards with an outstanding firmware write or restoration obligation.
    pub writes: Vec<NicFirmwareWrite>,
    /// Matching inventory accepted before the controller finished restoring lockdown.
    pub restoring: Option<NicFirmwareVerification>,
}

/// One whole-host collection already checked against the operation's frozen targets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareVerification {
    /// The frozen host operation that supplied the accepted inventory.
    pub operation_id: String,
    /// Physical identities confirmed before lockdown, including targets awaiting a new scan.
    pub cards: Vec<VerifiedNicFirmware>,
    /// GUIDs the accepted inventory located on other physical cards. A later
    /// sparse report cannot assign one of those identities to a MAC-only target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    other_guids: Vec<(NicFirmwareCardSelector, NicFirmwareCardSelector)>,
    /// MACs shared with a peer, and historical GUIDs ruled out by an inventory
    /// reading. Only a direct observation can establish one of those identities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    peer_aliases: Vec<(NicFirmwareCardSelector, NicFirmwareCardSelector)>,
    /// A GUID seen on both rows needs a unique whole-host reading before promotion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    shared_guids: Vec<(NicFirmwareCardSelector, NicFirmwareCardSelector)>,
    /// A positive identity, hardware or version contradiction requires a new
    /// verified collection before this operation may grant firmware approval.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    needs_reverification: bool,
    /// Targets whose lock policy needs fresh identity or firmware evidence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lockdown_checks: Vec<(NicFirmwareCardSelector, LockdownCheck)>,
}

/// A whole-host scan can dispute several cards at once. During failed cleanup
/// the lock status and subsequent command must refer to the same actual firmware.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum LockdownCheck {
    Refresh {
        // A legacy write has no collection timestamp. The first inventory
        // received after it establishes the barrier for a fresh Scout scan.
        after: Option<DateTime<Utc>>,
        // A response to a command from this revision may predate the conflict.
        previous_status: Option<ConfigVersion>,
        confirm_guid: bool,
    },
    RecoveryVersion {
        installed: String,
        running: Option<String>,
    },
}

impl LockdownCheck {
    /// In failed cleanup, use the firmware corroborated by the last status
    /// read. A newer omitted version carries no contradiction.
    fn conflicts(&self, row: &MlxDeviceInfo) -> bool {
        matches!(self, Self::RecoveryVersion { installed, running } if
            row.fw_version_current.as_ref().is_some_and(|v| v != installed)
                || row.fw_version_running.as_ref().is_some_and(|v| Some(v) != running.as_ref()))
    }
}

/// A verified firmware image and the physical identity that supplied the evidence.
/// A firmware version cannot attest to any mlxconfig parameters in a historical profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedNicFirmware {
    /// Unique observed GUID when available, otherwise the frozen selector.
    pub identity: NicFirmwareCardSelector,
    /// Original selection on the admitted operation, even when inventory also found a GUID.
    pub selector: NicFirmwareCardSelector,
    /// Last known MAC for this card, used to identify potential writes by MAC.
    pub base_mac: Option<MacAddress>,
    /// PCI function that supplied the verifying inventory. While lockdown is
    /// pending, a positive move cannot authorize a change at this old function.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) verified_pci_name: String,
    /// Hardware family reported by MFT, including an empty string when unknown.
    pub device_type: String,
    /// Catalog profile used to choose this image.
    pub profile_id: NicFirmwareProfileId,
    /// Revision of the selected profile frozen for this operation.
    pub profile_version: ConfigVersion,
    /// Frozen PN, PSID and version confirmed by installed and running inventory.
    pub firmware: FirmwareSpec,
    /// Frozen source and SHA-256 for that selection.
    pub image: NicFirmwareArtifact,
    /// Time Scout collected the confirming inventory.
    pub observed_at: DateTime<Utc>,
    /// Time Core received the confirming report.
    pub received_at: DateTime<Utc>,
}

/// Only a terminal pre-mutation result for the same submission can undo its
/// write marker. An independent writer leaves no such exemption.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareWrite {
    /// Card this write may have changed.
    pub identity: NicFirmwareCardSelector,
    /// Only this PN/PSID can pass the flasher's hardware check.
    hardware: NicFirmwareHardware,
    /// The operation ID and frozen selector of the sole known submitter.
    submission: Option<(String, NicFirmwareCardSelector)>,
    /// Latest generic handout when this marker also covers an independent write.
    /// A failed preflight can clear the handout but must leave the write pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shared_submission: Option<(String, NicFirmwareCardSelector)>,
    /// Firmware observed before the first handout. A version read from one
    /// known GUID cannot retire its saved image when another card is verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_firmware: Option<PreFlashFirmware>,
    /// This operation saw a different GUID at this card's saved MAC. A handout
    /// for another target cannot make a missing GUID identify this card again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    contradicted_by_operation: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreFlashFirmware {
    identity: NicFirmwareCardSelector,
    version: String,
}

impl NicFirmwareWrite {
    fn submitted_by(&self, operation_id: &str, target: &NicFirmwareCardSelector) -> bool {
        self.submission
            .as_ref()
            .is_some_and(|(id, selector)| id == operation_id && selector == target)
    }
}

/// Only the original submission can attribute a pre-flash reading to a MAC.
fn pre_flash_firmware<'a>(
    writes: &'a [NicFirmwareWrite],
    operation_id: &str,
    card: &VerifiedNicFirmware,
) -> Option<(MacAddress, &'a PreFlashFirmware)> {
    writes
        .iter()
        .filter(|write| {
            compatible(&write.hardware, &card.firmware)
                && write.submitted_by(operation_id, &card.selector)
        })
        .find_map(|write| match (&write.identity, &write.previous_firmware) {
            (NicFirmwareCardSelector::Mac(mac), Some(seen)) => Some((*mac, seen)),
            _ => None,
        })
}

/// Prefer a unique reported GUID to a MAC that another card can reuse.
pub fn observed_identity(
    selector: &NicFirmwareCardSelector,
    devices: &[MlxDeviceInfo],
) -> NicFirmwareCardSelector {
    selector
        .device_index(devices)
        .ok()
        .and_then(|index| unique_guid(&devices[index], devices))
        .unwrap_or_else(|| selector.clone())
}

fn unique_guid(
    device: &MlxDeviceInfo,
    devices: &[MlxDeviceInfo],
) -> Option<NicFirmwareCardSelector> {
    reported_guid(device).filter(|guid| guid.device_index(devices).is_ok())
}

fn reported_guid(device: &MlxDeviceInfo) -> Option<NicFirmwareCardSelector> {
    NicFirmwareCardSelector::Guid(device.base_guid.clone()?)
        .validate()
        .ok()
}

impl VerifiedNicFirmware {
    /// A single collection can establish that a MAC-only approval belonged to
    /// a sibling before the GUID card later took its MAC.
    fn observed_separately_from(&self, sibling: &Self, mac: MacAddress) -> bool {
        self.base_mac != Some(mac)
            && self.received_at == sibling.received_at
            && self.observed_at == sibling.observed_at
    }

    /// A positive GUID at the selected MAC can rule out an older GUID at that MAC.
    fn different_guid_at_saved_mac(
        &self,
        selected: &NicFirmwareCardSelector,
        reported: &NicFirmwareCardSelector,
    ) -> bool {
        matches!(selected, NicFirmwareCardSelector::Mac(mac) if self.base_mac == Some(*mac))
            && matches!(&self.identity, NicFirmwareCardSelector::Guid(_))
            && &self.identity != reported
    }

    fn matches_hardware(&self, device: &MlxDeviceInfo) -> bool {
        device
            .part_number
            .as_ref()
            .is_none_or(|pn| pn == &self.firmware.part_number)
            && device
                .psid
                .as_ref()
                .is_none_or(|psid| psid == &self.firmware.psid)
    }

    fn firmware_conflicts(&self, device: &MlxDeviceInfo) -> bool {
        [&device.fw_version_current, &device.fw_version_running]
            .into_iter()
            .flatten()
            .any(|version| version != &self.firmware.version)
    }

    fn inventory_index(&self, devices: &[MlxDeviceInfo]) -> Option<usize> {
        match self.identity.device_index(devices) {
            Err(MlxDeviceSelectorError::NotFound(NicFirmwareCardSelector::Guid(_))) => self
                .base_mac
                .and_then(|mac| NicFirmwareCardSelector::Mac(mac).device_index(devices).ok()),
            result => result.ok(),
        }
    }

    /// PCI alone can contradict a known identity but cannot verify one.
    fn frozen_slot_index(&self, devices: &[MlxDeviceInfo]) -> Option<usize> {
        let mut at_slot = devices.iter().enumerate().filter(|(_, row)| {
            !self.verified_pci_name.is_empty() && row.pci_name == self.verified_pci_name
        });
        let (index, _) = at_slot.next()?;
        at_slot.next().is_none().then_some(index)
    }

    fn shares_mac(&self, mac: MacAddress, index: usize, devices: &[MlxDeviceInfo]) -> bool {
        devices.iter().enumerate().any(|(other, device)| {
            other != index && usable_mac(device) == Some(mac) && self.matches_hardware(device)
        })
    }

    /// Confirm a lockdown readback against the accepted inventory. Distinct valid
    /// GUIDs identify different cards even when every other field matches. Without
    /// both GUIDs, require the saved MAC, part number and installed version. A
    /// supplied part number, PSID, installed or running version must always agree.
    pub(crate) fn matches_readback(&self, device: &MlxDeviceInfo) -> bool {
        !self.firmware_conflicts(device) && self.matches_identity(device)
    }

    fn matches_identity(&self, device: &MlxDeviceInfo) -> bool {
        if !self.matches_hardware(device) {
            return false;
        }
        if let NicFirmwareCardSelector::Guid(expected) = &self.identity
            && let Some(reported) = &device.base_guid
            && NicFirmwareCardSelector::Guid(reported.clone())
                .validate()
                .is_ok()
        {
            return expected == reported;
        }
        self.base_mac.is_some()
            && self.base_mac == usable_mac(device)
            && device.part_number.is_some()
            && device.fw_version_current.is_some()
    }

    /// Failed cleanup may restore lockdown on a different firmware version.
    /// Its independent readback must corroborate the installed version on this NIC.
    fn recovery_version<'a>(&self, device: &'a MlxDeviceInfo) -> Option<&'a str> {
        if !self.matches_identity(device)
            || device.part_number.as_ref() != Some(&self.firmware.part_number)
            || device.psid.as_ref() != Some(&self.firmware.psid)
        {
            return None;
        }
        device
            .fw_version_current
            .as_deref()
            .filter(|version| !version.is_empty())
    }

    /// The controller has checked the installed and running versions against this
    /// exact resolution. Keep only the firmware portion of that frozen profile.
    pub fn from_inventory(
        target: &NicFirmwareTarget,
        identity: NicFirmwareCardSelector,
        device: &MlxDeviceInfo,
        observed_at: DateTime<Utc>,
        received_at: DateTime<Utc>,
    ) -> Self {
        Self {
            identity,
            selector: target.selector.clone(),
            base_mac: usable_mac(device),
            verified_pci_name: device.pci_name.clone(),
            device_type: device.device_type.clone(),
            profile_id: target.resolution.profile_id.clone(),
            profile_version: target.resolution.profile_version,
            firmware: target.resolution.entry.firmware.clone(),
            image: target.resolution.entry.image.clone(),
            observed_at,
            received_at,
        }
    }
}

fn usable_mac(device: &MlxDeviceInfo) -> Option<MacAddress> {
    device
        .base_mac
        .filter(|mac| NicFirmwareCardSelector::Mac(*mac).validate().is_ok())
}

/// An MST alias in a sparse report cannot establish that a NIC moved.
fn different_pci_functions(left: &str, right: &str) -> bool {
    crate::pci::PciBdfOrderingKey::from_bdf(left)
        .ok()
        .zip(crate::pci::PciBdfOrderingKey::from_bdf(right).ok())
        .is_some_and(|(left, right)| left != right)
}

fn hardware(firmware: &FirmwareSpec) -> NicFirmwareHardware {
    NicFirmwareHardware {
        part_number: firmware.part_number.clone(),
        psid: firmware.psid.clone(),
    }
}

fn compatible(pair: &NicFirmwareHardware, firmware: &FirmwareSpec) -> bool {
    pair.part_number == firmware.part_number && pair.psid == firmware.psid
}

impl NicFirmwareVerification {
    /// Keep the non-target identity evidence from the same whole-host inventory
    /// that confirmed the target firmware, until lockdown completes.
    pub(crate) fn from_inventory(
        operation_id: String,
        cards: Vec<VerifiedNicFirmware>,
        devices: &[MlxDeviceInfo],
    ) -> Self {
        let mut verification = Self {
            operation_id,
            cards,
            other_guids: Vec::new(),
            peer_aliases: Vec::new(),
            shared_guids: Vec::new(),
            needs_reverification: false,
            lockdown_checks: Vec::new(),
        };
        verification.record_peers(devices, true);
        verification
    }

    /// A later sparse report must not forget an identity seen on a peer during
    /// lockdown. Only classify peers when this scan also identifies the target.
    fn record_peers(&mut self, devices: &[MlxDeviceInfo], verified: bool) {
        for card in &self.cards {
            let target = card
                .inventory_index(devices)
                .or_else(|| card.selector.device_index(devices).ok())
                .or_else(|| {
                    card.frozen_slot_index(devices)
                        .filter(|&i| card.selector.matches(&devices[i]))
                });
            let Some(target) = target else { continue };
            let own_guid = reported_guid(&devices[target]);
            for (index, peer) in devices.iter().enumerate() {
                if index == target {
                    continue;
                }
                if let Some(guid) = reported_guid(peer) {
                    let shared = Some(&guid) == own_guid.as_ref();
                    let pair = (card.selector.clone(), guid);
                    // Omitting the target's previously shared GUID cannot make
                    // that GUID exclusive to a peer.
                    let evidence =
                        if shared || (own_guid.is_none() && self.shared_guids.contains(&pair)) {
                            &mut self.shared_guids
                        } else if verified {
                            &mut self.other_guids
                        } else {
                            // An intermediate sighting blocks historical inference. A
                            // new direct status read at the target can still establish G.
                            &mut self.peer_aliases
                        };
                    if !evidence.contains(&pair) {
                        evidence.push(pair);
                    }
                }
                if card.matches_hardware(peer)
                    && let Some(mac) = usable_mac(peer)
                {
                    let pair = (card.selector.clone(), NicFirmwareCardSelector::Mac(mac));
                    if !self.peer_aliases.contains(&pair) {
                        self.peer_aliases.push(pair);
                    }
                }
            }
        }
    }

    fn peer_alias(&self, card: &VerifiedNicFirmware, identity: &NicFirmwareCardSelector) -> bool {
        self.peer_aliases
            .iter()
            .chain(&self.shared_guids)
            .any(|(selector, alias)| selector == &card.selector && alias == identity)
    }

    fn lockdown_check(&self, selector: &NicFirmwareCardSelector) -> Option<&LockdownCheck> {
        self.lockdown_checks
            .iter()
            .find(|(id, _)| id == selector)
            .map(|(_, check)| check)
    }

    fn require_inventory(
        &mut self,
        selector: &NicFirmwareCardSelector,
        evidence: Option<(DateTime<Utc>, ConfigVersion)>,
        confirm_guid: bool,
    ) {
        let confirm_guid = confirm_guid
            || matches!(
                self.lockdown_check(selector),
                Some(LockdownCheck::Refresh {
                    confirm_guid: true,
                    ..
                })
            );
        self.lockdown_checks.retain(|(id, _)| id != selector);
        let (after, previous_status) = evidence.unzip();
        self.lockdown_checks.push((
            selector.clone(),
            LockdownCheck::Refresh {
                after,
                previous_status,
                confirm_guid,
            },
        ));
    }

    /// A MAC-only target cannot acquire a GUID already identified on a different card.
    fn guid_belongs_to_another_card(
        &self,
        target: &VerifiedNicFirmware,
        guid: &NicFirmwareCardSelector,
    ) -> bool {
        self.other_guids
            .iter()
            .any(|(selector, other)| selector == &target.selector && other == guid)
            || self.cards.iter().any(|card| &card.identity == guid)
    }

    /// A new GUID is usable only when no accepted or current row places it on a peer.
    fn permits_guid(
        &self,
        card: &VerifiedNicFirmware,
        guid: &NicFirmwareCardSelector,
        devices: &[MlxDeviceInfo],
    ) -> bool {
        // A repeated GUID cannot uniquely identify this card, but a different
        // reply still contradicts what the selected inventory row reported.
        if card
            .selector
            .device_index(devices)
            .is_ok_and(|i| reported_guid(&devices[i]).is_some_and(|occupant| &occupant != guid))
        {
            return false;
        }
        if matches!(card.identity, NicFirmwareCardSelector::Guid(_)) {
            return &card.identity == guid;
        }
        if self.guid_belongs_to_another_card(card, guid) {
            return false;
        }
        match guid.device_index(devices) {
            Ok(i) => card.selector.matches(&devices[i]),
            Err(MlxDeviceSelectorError::NotFound(_)) => true,
            Err(_) => card
                .selector
                .device_index(devices)
                .is_ok_and(|i| guid.matches(&devices[i])),
        }
    }

    /// Whole-host reobservation must still select the previously verified card.
    /// A missing GUID is compatible only if the inventory does not locate it elsewhere.
    fn matches_inventory_identity(
        &self,
        card: &VerifiedNicFirmware,
        index: usize,
        devices: &[MlxDeviceInfo],
    ) -> bool {
        let row = &devices[index];
        if reported_guid(row).is_some_and(|guid| !self.permits_guid(card, &guid, devices)) {
            return false;
        }
        match card.identity {
            NicFirmwareCardSelector::Mac(_) => true,
            NicFirmwareCardSelector::Guid(_) => {
                card.inventory_index(devices) == Some(index) && card.matches_identity(row)
            }
        }
    }

    /// Confirm each collected card against a distinct row in the latest host
    /// inventory before promoting any approval or clearing any outstanding write.
    fn confirmed_cards(
        &self,
        devices: &[MlxDeviceInfo],
        baseline: &NicFirmwareBaseline,
    ) -> Option<Vec<(usize, NicFirmwareCardSelector)>> {
        let mut confirmed = Vec::with_capacity(self.cards.len());
        for card in &self.cards {
            let index = card.inventory_index(devices)?;
            let device = &devices[index];
            if confirmed.iter().any(|(used, _)| *used == index) || !card.matches_readback(device) {
                return None;
            }
            // A MAC-only target can acquire a GUID from its own latest row.
            // Fall back to history only if neither collection places that GUID
            // on a different card and the MAC and firmware identify one approval.
            let guid = match (&card.identity, reported_guid(device)) {
                (NicFirmwareCardSelector::Mac(_), Some(guid)) => {
                    if !self.permits_guid(card, &guid, devices) {
                        return None;
                    }
                    guid.device_index(devices).is_ok().then_some(guid)
                }
                (NicFirmwareCardSelector::Mac(_), None) => {
                    // An existing MAC-only approval matching this tuple has its
                    // own history. A sparse row cannot also settle a saved GUID.
                    let has_mac_approval = baseline
                        .cards
                        .iter()
                        .any(|old| old.identity == card.identity && old.firmware == card.firmware);
                    let mut aliases = baseline.cards.iter().filter(|old| {
                        !has_mac_approval
                            && matches!(old.identity, NicFirmwareCardSelector::Guid(_))
                            && !self.guid_belongs_to_another_card(card, &old.identity)
                            && old.base_mac == card.base_mac
                            && old.firmware == card.firmware
                            && !devices
                                .iter()
                                .any(|reported| old.identity.matches(reported))
                    });
                    match (aliases.next(), aliases.next()) {
                        // A recorded H at handout rules out inferring a different
                        // historical G. It cannot choose between ambiguous histories.
                        (Some(one), None)
                            if !self.peer_alias(card, &one.identity)
                                && !baseline.writes.iter().any(|write| {
                                    write.identity == one.identity
                                        && compatible(&write.hardware, &card.firmware)
                                        && write.contradicted_by_operation.as_ref()
                                            == Some(&self.operation_id)
                                }) =>
                        {
                            Some(one.identity.clone())
                        }
                        _ => None,
                    }
                }
                (NicFirmwareCardSelector::Guid(_), _) => None,
            };
            confirmed.push((index, guid.unwrap_or_else(|| card.identity.clone())));
        }
        Some(confirmed)
    }
}

impl NicFirmwareBaseline {
    /// Rechecking firmware can refresh its version evidence. A different GUID at
    /// the same frozen selector cannot take over the previous card's operation.
    pub fn accept_inventory(
        &mut self,
        operation_id: &str,
        mut cards: Vec<VerifiedNicFirmware>,
        devices: &[MlxDeviceInfo],
    ) -> bool {
        let Some(verification) = self
            .restoring
            .as_mut()
            .filter(|v| v.operation_id == operation_id)
        else {
            self.restoring = Some(NicFirmwareVerification::from_inventory(
                operation_id.to_owned(),
                cards,
                devices,
            ));
            return true;
        };
        let mut lockdown_checks = Vec::new();
        for card in &mut cards {
            let Some(prior) = verification
                .cards
                .iter()
                .find(|prior| prior.selector == card.selector)
            else {
                continue;
            };
            let Ok(index) = card.selector.device_index(devices) else {
                return false;
            };
            let check = verification.lockdown_check(&prior.selector);
            // Reobserving may already be open when another writer gets a
            // handout. A scan collected before that handout cannot approve it.
            if matches!(check, Some(LockdownCheck::Refresh { after, .. })
                    if after.is_none_or(|time| card.observed_at <= time || card.received_at <= time))
                || !verification.matches_inventory_identity(prior, index, devices)
            {
                return false;
            }
            if matches!(prior.identity, NicFirmwareCardSelector::Guid(_)) {
                card.identity = prior.identity.clone();
                card.base_mac = card.base_mac.or(prior.base_mac);
                if let Some(
                    check @ LockdownCheck::Refresh {
                        confirm_guid: true, ..
                    },
                ) = check
                    && unique_guid(&devices[index], devices).as_ref() != Some(&prior.identity)
                {
                    lockdown_checks.push((card.selector.clone(), check.clone()));
                }
            }
        }
        verification.cards = cards;
        verification.lockdown_checks = lockdown_checks;
        verification.needs_reverification = false;
        verification.record_peers(devices, true);
        true
    }

    /// Preserve an explicit firmware contradiction before a newer, sparse
    /// whole-host report can replace it. Missing versions carry no new evidence.
    pub fn observe_inventory(
        &mut self,
        devices: &[MlxDeviceInfo],
        received_at: DateTime<Utc>,
        revision: ConfigVersion,
    ) {
        let Some(verification) = &mut self.restoring else {
            return;
        };
        verification.record_peers(devices, false);
        for i in 0..verification.cards.len() {
            let card = &verification.cards[i];
            let selected = card.selector.device_index(devices).ok();
            let physical = card.inventory_index(devices);
            let Some(index) = selected.or(physical).or_else(|| {
                card.frozen_slot_index(devices).filter(|&i| {
                    let row = &devices[i];
                    card.selector.matches(row)
                        || (matches!(card.identity, NicFirmwareCardSelector::Guid(_))
                            && reported_guid(row).is_some_and(|guid| guid != card.identity))
                })
            }) else {
                continue;
            };
            let row = &devices[index];
            let guid = reported_guid(row);
            let same_guid = guid.as_ref() == Some(&card.identity);
            // Following the GUID to another card's slot cannot establish who
            // is at the MAC that a pending Scout lock command actually uses.
            let moved = same_guid
                && (different_pci_functions(&row.pci_name, &card.verified_pci_name)
                    || matches!(card.selector, NicFirmwareCardSelector::Mac(mac) if usable_mac(row).is_some_and(|at| at != mac)));
            let displaced = matches!(card.identity, NicFirmwareCardSelector::Guid(_))
                && (moved
                    || guid.as_ref().is_some_and(|id| id != &card.identity)
                    || physical.is_some_and(|other| other != index));
            let incompatible = !card.matches_hardware(row)
                || guid
                    .as_ref()
                    .is_some_and(|id| !verification.permits_guid(card, id, devices));
            // A later MAC-only report cannot assign this observation to a
            // different historical GUID. A direct GUID read can still identify it.
            if let Some(here) = &guid
                && matches!(card.identity, NicFirmwareCardSelector::Mac(_))
                && row.pci_name == card.verified_pci_name
                && selected == Some(index)
            {
                for old in &self.cards {
                    if old.firmware == card.firmware
                        && old.different_guid_at_saved_mac(&card.selector, here)
                    {
                        let pair = (card.selector.clone(), old.identity.clone());
                        if !verification.peer_aliases.contains(&pair) {
                            verification.peer_aliases.push(pair);
                        }
                    }
                }
            }
            let version_changed = card.firmware_conflicts(row);
            verification.needs_reverification |= displaced || incompatible || version_changed;
            let needs_scan = match verification.lockdown_check(&card.selector) {
                Some(LockdownCheck::Refresh { after, .. }) => after.is_none(),
                Some(check @ LockdownCheck::RecoveryVersion { .. }) => {
                    !same_guid && check.conflicts(row)
                }
                None => !same_guid && version_changed,
            };
            if displaced || incompatible || needs_scan {
                let selector = card.selector.clone();
                verification.require_inventory(&selector, Some((received_at, revision)), displaced);
            }
        }
    }

    /// Remember which card could have changed even if the delivery reply is lost.
    fn record_write(
        &mut self,
        identity: NicFirmwareCardSelector,
        pair: &NicFirmwareHardware,
        submission: Option<(String, NicFirmwareCardSelector)>,
        previous_firmware: Option<&PreFlashFirmware>,
        contradicted_by: Option<&str>,
    ) {
        if let Some(verification) = &mut self.restoring {
            for i in 0..verification.cards.len() {
                let card = &verification.cards[i];
                if card.identity == identity && compatible(pair, &card.firmware) {
                    let selector = card.selector.clone();
                    verification.needs_reverification = true;
                    verification.require_inventory(&selector, None, false);
                }
            }
        }
        if let Some(write) = self
            .writes
            .iter_mut()
            .find(|w| w.identity == identity && &w.hardware == pair)
        {
            if let Some(operation_id) = contradicted_by {
                write.contradicted_by_operation = Some(operation_id.to_owned());
            }
            if write.submission != submission {
                write.shared_submission = submission.or_else(|| write.submission.take());
                write.submission = None;
                write.previous_firmware = None;
            }
        } else {
            self.writes.push(NicFirmwareWrite {
                identity,
                hardware: pair.clone(),
                submission,
                shared_submission: None,
                previous_firmware: previous_firmware.cloned(),
                contradicted_by_operation: contradicted_by.map(str::to_owned),
            });
        }
    }

    /// Record what Scout can write. Its MAC guard also admits a replacement that
    /// took that MAC since the last report, even if that report names a unique GUID.
    pub fn record_submission(
        &mut self,
        operation_id: &str,
        selector: &NicFirmwareCardSelector,
        pci_name: &str,
        firmware: &FirmwareSpec,
        devices: &[MlxDeviceInfo],
    ) {
        let pair = hardware(firmware);
        let lookup =
            |id: &NicFirmwareCardSelector| id.device_index(devices).ok().map(|i| &devices[i]);
        // A stale inventory may associate the MAC with hardware that cannot
        // accept this image. It cannot expand the write to that hardware's GUID.
        let accepts_image = |device: &MlxDeviceInfo| {
            device
                .part_number
                .as_ref()
                .is_none_or(|pn| pn == &pair.part_number)
                && device.psid.as_ref().is_none_or(|psid| psid == &pair.psid)
        };
        let observed = lookup(selector).filter(|d| d.pci_name == pci_name && accepts_image(d));
        let identity = observed
            .and_then(|d| unique_guid(d, devices))
            .unwrap_or_else(|| selector.clone());
        let approvals = self
            .cards
            .iter()
            .chain(self.restoring.iter().flat_map(|v| &v.cards));
        let saved_targets: Vec<_> = approvals
            .clone()
            .filter(|c| &c.identity == selector && compatible(&pair, &c.firmware))
            .collect();
        let at_mac = observed.and_then(reported_guid);
        let aliases: Vec<_> = approvals
            .filter(|card| {
                if card.identity == identity || !compatible(&pair, &card.firmware) {
                    return false;
                }
                match (selector, &card.identity) {
                    (NicFirmwareCardSelector::Mac(mac), NicFirmwareCardSelector::Mac(old)) => {
                        mac == old
                    }
                    (NicFirmwareCardSelector::Mac(mac), NicFirmwareCardSelector::Guid(_)) => {
                        // An old MAC can be a possible alias, but a different old
                        // MAC cannot locate a GUID missing from the latest inventory.
                        // Only a compatible row can locate this physical card.
                        // An incompatible sibling can report the same GUID.
                        let current = lookup(&card.identity).filter(|d| accepts_image(d));
                        card.base_mac == Some(*mac)
                            || (current
                                .and_then(usable_mac)
                                .is_none_or(|known| known == *mac)
                                && matches!(identity, NicFirmwareCardSelector::Mac(_)))
                    }
                    (NicFirmwareCardSelector::Guid(_), NicFirmwareCardSelector::Mac(old)) => {
                        // Only their shared verification can establish that the MAC
                        // belonged to a separate card then. It may have moved since.
                        !saved_targets
                            .iter()
                            .any(|target| target.observed_separately_from(card, *old))
                    }
                    (NicFirmwareCardSelector::Guid(_), NicFirmwareCardSelector::Guid(_)) => false,
                }
            })
            .map(|card| {
                let different_guid = at_mac
                    .as_ref()
                    .is_some_and(|guid| card.different_guid_at_saved_mac(selector, guid));
                (
                    card.identity.clone(),
                    different_guid.then_some(operation_id),
                )
            })
            .collect();
        let submission = Some((operation_id.to_owned(), selector.clone()));
        // A version change can supersede a MAC-only image only if the first
        // handout actually saw that image on the uniquely selected card.
        let before = observed.and_then(|device| {
            let mac = NicFirmwareCardSelector::Mac(usable_mac(device)?);
            let version = device.fw_version_current.as_deref()?;
            (!self.has_submission(operation_id, selector)
                && mac.device_index(devices).is_ok()
                && device.psid.as_deref() == Some(pair.psid.as_str())
                && self.cards.iter().any(|old| {
                    old.identity == mac
                        && compatible(&pair, &old.firmware)
                        && old.matches_readback(device)
                }))
            .then(|| {
                let previous = PreFlashFirmware {
                    identity: reported_guid(device).unwrap_or_else(|| mac.clone()),
                    version: version.to_owned(),
                };
                (mac, previous)
            })
        });
        for (id, contradicted_by) in aliases.into_iter().chain([(identity, None)]) {
            let previous = before
                .as_ref()
                .filter(|(mac, _)| mac == &id)
                .map(|(_, previous)| previous);
            self.record_write(id, &pair, submission.clone(), previous, contradicted_by);
        }
    }

    /// A saved marker proves Core allowed a submission. Older replicas could
    /// hand out the same command without saving a marker.
    pub fn has_submission(&self, operation_id: &str, selector: &NicFirmwareCardSelector) -> bool {
        self.writes.iter().any(|write| {
            write
                .submission
                .iter()
                .chain(&write.shared_submission)
                .any(|(id, s)| id == operation_id && s == selector)
        })
    }

    /// Recover a predecessor's handout from its journal receipt. Scout reports
    /// the operation, so inventory collected after submission cannot identify
    /// the card that received it.
    pub fn record_receipt(
        &mut self,
        operation_id: &str,
        selector: &NicFirmwareCardSelector,
        pci_name: &str,
        firmware: &FirmwareSpec,
    ) {
        if !self.has_submission(operation_id, selector) {
            self.record_submission(operation_id, selector, pci_name, firmware, &[]);
        }
    }

    /// The legacy CX7 script chooses compatible images at execution. Keep the
    /// obligation for every verified card its family scan could select.
    pub fn record_cx7_write(&mut self) {
        self.record_legacy_write(|card| {
            card.device_type.is_empty()
                || card.device_type.starts_with("ConnectX-7")
                || card.device_type.starts_with("ConnectX7")
        });
    }

    /// SVPC binds its burn to a locator and the PN/PSID checked by its
    /// supervisor. Identical cards could have traded slots since the DPA report.
    pub fn record_svpc_write(&mut self, firmware: &FirmwareSpec) {
        self.record_legacy_write(|card| {
            card.firmware.part_number == firmware.part_number && card.firmware.psid == firmware.psid
        });
    }

    fn record_legacy_write(&mut self, may_flash: impl Fn(&VerifiedNicFirmware) -> bool) {
        let identities: Vec<_> = self
            .cards
            .iter()
            .chain(self.restoring.iter().flat_map(|v| &v.cards))
            .filter(|card| may_flash(card))
            .map(|card| (card.identity.clone(), hardware(&card.firmware)))
            .collect();
        for (identity, pair) in identities {
            self.record_write(identity, &pair, None, None, None);
        }
    }

    /// A later independent writer still needs restoration after a failed submission.
    pub fn confirm_no_write(&mut self, operation_id: &str, selector: &NicFirmwareCardSelector) {
        self.writes.retain_mut(|w| {
            w.shared_submission
                .take_if(|(id, s)| id == operation_id && s == selector);
            !w.submission
                .as_ref()
                .is_some_and(|(id, s)| id == operation_id && s == selector)
        });
    }

    /// A previously authorized lock change needs a new status read after an
    /// intervening report contradicted the MAC-based identity used to authorize it.
    pub fn lockdown_status_disputed(&self, operation: &NicFirmwareOperation) -> bool {
        self.restoring
            .as_ref()
            .filter(|v| v.operation_id == operation.operation_id)
            .zip(operation.current_target())
            .is_some_and(|(v, target)| {
                matches!(
                    v.lockdown_check(&target.selector),
                    Some(LockdownCheck::Refresh { .. })
                )
            })
    }

    /// Check the current occupant before a lock change. A disputed status also
    /// needs fresh inventory. Success requires the requested firmware. Failure
    /// recovery restores the original lock on the card running its actual version.
    pub fn needs_lockdown_inventory(
        &self,
        operation: &NicFirmwareOperation,
        inventory: Option<&MlxDeviceObservation>,
    ) -> bool {
        let Some(verification) = self
            .restoring
            .as_ref()
            .filter(|v| v.operation_id == operation.operation_id)
        else {
            return false;
        };
        let Some(target) = operation.current_target() else {
            return false;
        };
        let Some(card) = verification
            .cards
            .iter()
            .find(|card| card.selector == target.selector)
        else {
            return false;
        };
        let check = verification.lockdown_check(&target.selector);
        let refresh_after = match check {
            Some(LockdownCheck::Refresh { after: None, .. }) => return true,
            Some(LockdownCheck::Refresh { after, .. }) => *after,
            _ => None,
        };
        // A lock or unlock can alter the hardware. Recheck the current occupant
        // even when the preceding status did not require a new inventory.
        if refresh_after.is_none() && operation.lockdown.step != NicFirmwareLockdownStep::Change {
            return false;
        }
        !inventory.is_some_and(|report| {
            if refresh_after.is_some_and(|after| {
                report.observed_at <= after || report.received_at.is_none_or(|at| at <= after)
            }) {
                return false;
            }
            let Ok(index) = target.selector.device_index(&report.devices) else {
                return false;
            };
            let row = &report.devices[index];
            if row.pci_name != target.pci_name
                || !card.matches_hardware(row)
                || !verification.matches_inventory_identity(card, index, &report.devices)
            {
                return false;
            }
            // A fresh full scan identifying the original card can authorize a
            // status read even if its firmware changed. Its lock still needs
            // restoration and firmware approval still needs a matching version.
            if refresh_after.is_some()
                && unique_guid(row, &report.devices).as_ref() == Some(&card.identity)
            {
                return row.part_number.as_ref() == Some(&card.firmware.part_number)
                    && row.psid.as_ref() == Some(&card.firmware.psid);
            }
            // A complete MAC-based scan can support a read-only status request.
            // The status must then supply the original GUID before a lock change.
            match refresh_after {
                None => true,
                Some(_)
                    if matches!(
                        operation.phase,
                        NicFirmwarePhase::RestoringLockdown {
                            failure: Some(_),
                            ..
                        }
                    ) =>
                {
                    card.recovery_version(row).is_some()
                }
                Some(_) => target.matches_firmware_inventory(row),
            }
        })
    }

    /// A correlated observation can identify a replacement even when MFT cannot
    /// read the lock status. Remember that fact before accepting another reply.
    pub fn record_lockdown_conflict(
        &mut self,
        operation: &NicFirmwareOperation,
        selector: &NicFirmwareCardSelector,
        device: &MlxDeviceInfo,
        devices: &[MlxDeviceInfo],
        received_at: DateTime<Utc>,
        revision: ConfigVersion,
    ) -> Option<NicFirmwareCardSelector> {
        let verification = self
            .restoring
            .as_mut()
            .filter(|v| v.operation_id == operation.operation_id)?;
        let card = verification
            .cards
            .iter()
            .find(|card| &card.selector == selector)?;
        let conflicting_guid =
            reported_guid(device).is_some_and(|id| !verification.permits_guid(card, &id, devices));
        // Unknown lock status can still report an explicit firmware mismatch.
        // A determinate status follows the normal version check during recovery.
        let unknown_version_conflict = matches!(
            operation.lockdown.result,
            Some(super::NicFirmwareLockdownResult::Error { .. })
        ) && card.firmware_conflicts(device);
        if !conflicting_guid && card.matches_hardware(device) && !unknown_version_conflict {
            return None;
        }
        let identity = card.identity.clone();
        verification.needs_reverification = true;
        verification.require_inventory(
            selector,
            Some((received_at, revision)),
            conflicting_guid && matches!(identity, NicFirmwareCardSelector::Guid(_)),
        );
        Some(identity)
    }

    /// Check the lockdown reply against the card whose firmware was verified.
    /// A status read may be the first observation to identify that card by GUID.
    /// Retain it for the final inventory unless another card also reports it.
    pub fn record_lockdown_identity(
        &mut self,
        operation: &NicFirmwareOperation,
        selector: &NicFirmwareCardSelector,
        device: &MlxDeviceInfo,
        devices: &[MlxDeviceInfo],
        received_at: DateTime<Utc>,
        revision: ConfigVersion,
    ) -> Result<(), NicFirmwareCardSelector> {
        let step = operation.lockdown.step;
        let Some(verification) = self
            .restoring
            .as_mut()
            .filter(|v| v.operation_id == operation.operation_id)
        else {
            // Older operations can restore lockdown without granting a firmware approval.
            return Ok(());
        };
        let Some(index) = verification
            .cards
            .iter()
            .position(|card| &card.selector == selector)
        else {
            // An older provisional record can lack this card. Completion will reobserve.
            return Ok(());
        };
        let card = &verification.cards[index];
        // Inventory publication does not advance the controller version. A
        // reply for that same command may already have been in flight when the
        // conflicting inventory arrived. The next Observe uses a new version.
        if matches!(verification.lockdown_check(selector), Some(LockdownCheck::Refresh {previous_status: Some(previous), ..}) if *previous == revision)
        {
            return Err(card.identity.clone());
        }
        // Failure recovery restores the original lock policy and never approves
        // firmware. Corroborate the actual installed version with the full scan.
        let same_guid =
            reported_guid(device).as_ref() == Some(&card.identity) && card.matches_hardware(device);
        let recovering = matches!(
            operation.phase,
            NicFirmwarePhase::RestoringLockdown {
                failure: Some(_),
                ..
            }
        );
        let latest = selector.device_index(devices).ok();
        if !same_guid
            && !latest
                .is_some_and(|i| unique_guid(&devices[i], devices).as_ref() == Some(&card.identity))
            && matches!(
                verification.lockdown_check(selector),
                Some(LockdownCheck::Refresh {
                    confirm_guid: true,
                    ..
                })
            )
        {
            let identity = card.identity.clone();
            verification.require_inventory(selector, Some((received_at, revision)), true);
            return Err(identity);
        }
        let disputed = verification.lockdown_check(selector).is_some()
            || latest.is_some_and(|i| card.firmware_conflicts(&devices[i]))
            || card.firmware_conflicts(device);
        let matches = if recovering && disputed && !same_guid {
            card.matches_identity(device)
                && latest.is_some_and(|i| {
                    let row = &devices[i];
                    verification.matches_inventory_identity(card, i, devices)
                        && row.pci_name == device.pci_name
                        && card.recovery_version(row).is_some_and(|version| {
                            Some(version) == device.fw_version_current.as_deref()
                        })
                        && device
                            .fw_version_running
                            .as_ref()
                            .is_none_or(|v| Some(v) == row.fw_version_running.as_ref())
                })
        } else {
            card.matches_readback(device)
        };
        if !matches {
            if !same_guid {
                if matches!(selector, NicFirmwareCardSelector::Mac(_))
                    && card.base_mac.is_some()
                    && usable_mac(device) == card.base_mac
                    && device.part_number.as_ref() == Some(&card.firmware.part_number)
                    && card.matches_hardware(device)
                    && (recovering || card.firmware_conflicts(device))
                    && reported_guid(device)
                        .is_none_or(|guid| verification.permits_guid(card, &guid, devices))
                {
                    let identity = card.identity.clone();
                    verification.require_inventory(selector, Some((received_at, revision)), false);
                    verification.needs_reverification = true;
                    return Err(identity);
                }
                return Err(card.identity.clone());
            }
            // The same GUID still needs its original policy after firmware drift.
            verification.needs_reverification = true;
        }
        if reported_guid(device).is_none() {
            // A sparse status cannot speak for a card that inventory positively
            // identifies elsewhere, or for a known sibling now at the target MAC.
            let at_mac = card
                .base_mac
                .and_then(|mac| NicFirmwareCardSelector::Mac(mac).device_index(devices).ok());
            let conflicting_occupant = at_mac
                .and_then(|i| reported_guid(&devices[i]))
                .is_some_and(|guid| !verification.permits_guid(card, &guid, devices));
            if conflicting_occupant
                || (matches!(card.identity, NicFirmwareCardSelector::Guid(_))
                    && card.identity.device_index(devices).is_ok_and(|i| {
                        at_mac.is_some_and(|other| other != i)
                            || usable_mac(&devices[i]).is_some_and(|mac| Some(mac) != card.base_mac)
                            || different_pci_functions(&devices[i].pci_name, &device.pci_name)
                    }))
            {
                return Err(card.identity.clone());
            }
        }
        if matches!(card.identity, NicFirmwareCardSelector::Mac(_))
            && let Some(guid) = reported_guid(device)
        {
            if !verification.permits_guid(card, &guid, devices) {
                return Err(card.identity.clone());
            }
            // If the target shares the GUID, continue using its verified MAC.
            if step == NicFirmwareLockdownStep::Observe
                && match guid.device_index(devices) {
                    Ok(_) => true,
                    Err(MlxDeviceSelectorError::NotFound(_)) => !verification
                        .shared_guids
                        .iter()
                        .any(|(target, shared)| target == &card.selector && shared == &guid),
                    Err(_) => false,
                }
            {
                verification.cards[index].identity = guid;
            }
        }
        if step == NicFirmwareLockdownStep::Observe {
            verification
                .lockdown_checks
                .retain(|(id, _)| id != selector);
            if recovering
                && disputed
                && !same_guid
                && let Some(row) = latest.map(|i| &devices[i])
                && let Some(installed) = &row.fw_version_current
            {
                verification.lockdown_checks.push((
                    selector.clone(),
                    LockdownCheck::RecoveryVersion {
                        installed: installed.clone(),
                        running: row.fw_version_running.clone(),
                    },
                ));
            }
        }
        Ok(())
    }

    /// Promote the matching collection and clear the writes it settles. Return
    /// false when an intervening write invalidated verification or the latest inventory
    /// cannot confirm every card. Historical operations without a collection
    /// can finish without granting approvals.
    pub fn finish(
        &mut self,
        operation_id: &str,
        target_count: usize,
        devices: &[MlxDeviceInfo],
    ) -> bool {
        let Some(verification) = self.restoring.take_if(|v| v.operation_id == operation_id) else {
            // A workflow already restoring lockdown at upgrade has no saved
            // collection. Its existing completion does not grant a new approval.
            return true;
        };
        // A predecessor can accept a lockdown reply without consulting a new
        // replica's pending identity check. Keep the write until that check clears.
        let awaiting_guid = verification.lockdown_checks.iter().any(|(_, check)| {
            matches!(
                check,
                LockdownCheck::Refresh {
                    confirm_guid: true,
                    ..
                }
            )
        });
        let confirmed = (!verification.needs_reverification
            && !awaiting_guid
            && verification.cards.len() == target_count)
            .then(|| verification.confirmed_cards(devices, self))
            .flatten();
        let Some(confirmed) = confirmed else {
            // A new full scan can verify the firmware again. Keep any known
            // physical identity so that a replacement cannot finish this operation.
            self.restoring = Some(verification);
            return false;
        };
        // Evaluate every replacement against the same history, even when
        // several cards complete together and one has taken another's old MAC.
        let mut remaining: Vec<_> = self.cards.iter().collect();
        let mut verified = Vec::with_capacity(target_count);
        for (mut card, (index, identity)) in verification.cards.into_iter().zip(confirmed) {
            card.identity = identity;
            let final_mac = usable_mac(&devices[index]);
            let pair = hardware(&card.firmware);
            let pre_flash = pre_flash_firmware(&self.writes, operation_id, &card);
            // The GUID can change MAC during a flash. Its first handout identifies
            // the old MAC image it can replace and says nothing about the new MAC's history.
            let alias = pre_flash
                .filter(|(_, seen)| seen.identity == card.identity)
                .map(|(mac, _)| mac)
                .or(card.base_mac)
                .or(final_mac);
            let previous = pre_flash
                .filter(|(mac, _)| Some(*mac) == alias)
                .map(|(_, seen)| seen);
            let mac_key = alias.map(NicFirmwareCardSelector::Mac);
            // A missing MAC on a later read does not remove a known alias.
            if card.base_mac.is_none() && matches!(card.identity, NicFirmwareCardSelector::Guid(_))
            {
                card.base_mac = self
                    .cards
                    .iter()
                    .find(|old| {
                        old.identity == card.identity
                            && old.firmware.part_number == card.firmware.part_number
                            && old.firmware.psid == card.firmware.psid
                    })
                    .and_then(|old| old.base_mac);
            }
            let same_mac = |identity: &NicFirmwareCardSelector| Some(identity) == mac_key.as_ref();
            // Several GUID-selected cards can report the same MAC. A successful
            // read for one cannot settle that MAC's history while another
            // compatible row could still own it.
            let shared_mac = alias.is_some_and(|mac| {
                verification.peer_aliases.iter().any(|(target, peer)| {
                    target == &card.selector && *peer == NicFirmwareCardSelector::Mac(mac)
                }) || card.shares_mac(mac, index, devices)
            });
            let known_guid = matches!(card.identity, NicFirmwareCardSelector::Guid(_))
                && self
                    .cards
                    .iter()
                    .any(|old| old.identity == card.identity && compatible(&pair, &old.firmware));
            // Only a MAC-only approval can be promoted to a newly observed GUID.
            // A known pre-flash version identifies which MAC image that GUID replaces.
            // When the result stays MAC-only, coalesce the indistinguishable final tuple.
            let replaces = |prior: &VerifiedNicFirmware| {
                if matches!(prior.identity, NicFirmwareCardSelector::Guid(_)) {
                    return prior.identity == card.identity && compatible(&pair, &prior.firmware);
                }
                // Refreshing a GUID with its own record cannot also retire a
                // separate MAC approval, even if the NICs now report the same tuple.
                !known_guid
                    && !shared_mac
                    && same_mac(&prior.identity)
                    && compatible(&pair, &prior.firmware)
                    && (previous.is_some_and(|seen| {
                        seen.version == prior.firmware.version
                            && (matches!(seen.identity, NicFirmwareCardSelector::Mac(_))
                                || seen.identity == card.identity)
                    }) || (prior.firmware.version == card.firmware.version
                        && (previous.is_none() || card.identity == prior.identity)))
            };
            let replaces_mac = self.cards.iter().any(|prior| {
                matches!(prior.identity, NicFirmwareCardSelector::Mac(_)) && replaces(prior)
            });
            // A broad legacy marker cannot explain why the version at a reused
            // MAC changed. Preserve the old image and its outstanding write.
            let unresolved_mac = self.cards.iter().any(|prior| {
                same_mac(&prior.identity) && compatible(&pair, &prior.firmware) && !replaces(prior)
            });
            remaining.retain(|prior| !replaces(prior));
            self.writes.retain(|write| {
                if write.hardware != pair {
                    return true;
                }
                if same_mac(&write.identity) {
                    return shared_mac
                        || unresolved_mac
                        || !(write.identity == card.identity
                            || replaces_mac
                            || write.submitted_by(operation_id, &card.selector));
                }
                write.identity != card.identity
            });
            // Settle the writes from the verified collection first. Keep the
            // latest MAC for future commands if the same GUID moved to a new MAC.
            card.base_mac = final_mac.or(card.base_mac);
            verified.push(card);
        }
        self.cards = remaining.into_iter().cloned().chain(verified).collect();
        true
    }
}
