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

use super::idle::NicFirmwareIdleUpdate;
use super::initial::{InitialNicFirmwareStage, merge_verified_card_selectors};
use super::{NicFirmwareLockdownStep, NicFirmwareTarget};
use crate::nic_firmware::{
    NicFirmwareArtifact, NicFirmwareCardSelector, NicFirmwareHardware, NicFirmwareProfileId,
};

/// Approval survives a profile edit or PCI move. A write retains the old image
/// as evidence but no longer certifies what is running. A new release flash uses
/// the current selection, with no historical-image fallback.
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
    /// NIC readiness obligations retained across ingestion, release and rediscovery,
    /// including unresolved writes while new updates are disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_preparation: Option<InitialNicFirmwareStage>,
    /// Pending read-only preparation, or a reserved maintenance window retained
    /// through NIC firmware verification and rediscovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_update: Option<NicFirmwareIdleUpdate>,
}

/// One whole-host collection already checked against the operation's frozen targets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareVerification {
    /// The frozen host operation that supplied the accepted inventory.
    pub operation_id: String,
    /// Confirmed targets still awaiting lockdown. A write can remove a target.
    pub cards: Vec<VerifiedNicFirmware>,
    /// A shared MAC cannot identify which historical image this operation replaced.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ambiguous_macs: Vec<MacAddress>,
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
    /// The version actually seen at a unique MAC before this one submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_firmware: Option<(NicFirmwareCardSelector, String)>,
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
    /// Match two known GUIDs exactly. Without both GUIDs, the MAC and hardware
    /// pair identify which saved approvals can apply to this device.
    pub fn matches_hardware(&self, device: &MlxDeviceInfo) -> bool {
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
            && device.part_number.as_ref() == Some(&self.firmware.part_number)
            && device.psid.as_ref() == Some(&self.firmware.psid)
    }

    /// Confirm a lockdown readback against the accepted inventory. Distinct valid
    /// GUIDs identify different cards even when every other field matches. Without
    /// both GUIDs, require the saved MAC, part number and installed version. A
    /// supplied part number, PSID, installed or running version must always agree.
    pub(crate) fn matches_readback(&self, device: &MlxDeviceInfo) -> bool {
        let contradicts = |reported: &Option<String>, expected: &str| {
            reported.as_deref().is_some_and(|value| value != expected)
        };
        if contradicts(&device.part_number, &self.firmware.part_number)
            || contradicts(&device.psid, &self.firmware.psid)
            || contradicts(&device.fw_version_current, &self.firmware.version)
            || contradicts(&device.fw_version_running, &self.firmware.version)
        {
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

/// A missing, multicast or zero MAC cannot identify hardware for firmware management.
pub fn usable_mac(device: &MlxDeviceInfo) -> Option<MacAddress> {
    device
        .base_mac
        .filter(|mac| NicFirmwareCardSelector::Mac(*mac).validate().is_ok())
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
    /// Match each verified card to a distinct inventory row, returning its index
    /// and confirmed identity in verification order. Returns `None` if any card
    /// lacks a distinct, consistent readback. Leaves approvals and writes intact.
    ///
    /// # Arguments
    /// * `devices` - Complete physical inventory to compare with the saved verification.
    /// * `previous` - Existing approvals used to recover an unambiguous historical GUID.
    pub fn confirmed_cards(
        &self,
        devices: &[MlxDeviceInfo],
        previous: &[VerifiedNicFirmware],
    ) -> Option<Vec<(usize, NicFirmwareCardSelector)>> {
        let mut confirmed = Vec::with_capacity(self.cards.len());
        for card in &self.cards {
            let index = match card.identity.device_index(devices) {
                Err(MlxDeviceSelectorError::NotFound(NicFirmwareCardSelector::Guid(_))) => card
                    .base_mac
                    .filter(|mac| !self.ambiguous_macs.contains(mac))
                    .and_then(|mac| NicFirmwareCardSelector::Mac(mac).device_index(devices).ok()),
                result => result.ok(),
            }?;
            let device = &devices[index];
            if confirmed.iter().any(|(used, _)| *used == index) || !card.matches_readback(device) {
                return None;
            }
            // A MAC-only target can acquire a GUID from its own latest row.
            // Fall back to history only if neither collection places that GUID
            // on a different card and the MAC and firmware identify one approval.
            let guid = match (&card.identity, reported_guid(device)) {
                (NicFirmwareCardSelector::Mac(_), Some(guid)) => {
                    guid.device_index(devices).is_ok().then_some(guid)
                }
                (NicFirmwareCardSelector::Mac(mac), None) if !self.ambiguous_macs.contains(mac) => {
                    let mut aliases = previous.iter().filter(|old| {
                        old.base_mac == card.base_mac && old.firmware == card.firmware
                    });
                    match (aliases.next(), aliases.next()) {
                        (Some(old), None)
                            if matches!(old.identity, NicFirmwareCardSelector::Guid(_))
                                && !self
                                    .cards
                                    .iter()
                                    .any(|accepted| accepted.identity == old.identity)
                                && !devices
                                    .iter()
                                    .any(|reported| old.identity.matches(reported)) =>
                        {
                            Some(old.identity.clone())
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            confirmed.push((index, guid.unwrap_or_else(|| card.identity.clone())));
        }
        Some(confirmed)
    }
}

impl NicFirmwareWrite {
    /// A write can affect an observed NIC only if its selector and hardware match.
    pub fn affects_observed(&self, device: &MlxDeviceInfo, firmware: &FirmwareSpec) -> bool {
        self.identity.matches(device) && compatible(&self.hardware, firmware)
    }

    /// A known approval may identify the same card even when Scout omits its GUID.
    pub fn affects_approval(&self, card: &VerifiedNicFirmware) -> bool {
        self.identity == card.identity && compatible(&self.hardware, &card.firmware)
    }
}

impl NicFirmwareBaseline {
    /// A combined DPU window can give up its slot before the NIC admission
    /// records a target. Legacy writes from this window enroll their own cards,
    /// while older, unrelated writes stay in the baseline for their original owner.
    pub fn is_unsubmitted_idle_check(&self) -> bool {
        matches!(self.idle_update, Some(NicFirmwareIdleUpdate::Started))
            && matches!(
                &self.initial_preparation,
                Some(InitialNicFirmwareStage::Requalifying { cards, submitted })
                    if cards.is_empty() && submitted.is_empty()
            )
            && self.restoring.is_none()
    }

    /// Identify an unsubmitted DPU reservation, including one saved before the first-write marker existed.
    ///
    /// # Arguments
    /// * `first_write` - Whether this reservation owns the durable first-write marker.
    /// * `dpf_ingested` - Whether the host could have a legacy DPF reservation without the marker.
    pub fn is_unsubmitted_combined_check(&self, first_write: bool, dpf_ingested: bool) -> bool {
        (first_write || dpf_ingested) && self.is_unsubmitted_idle_check()
    }

    /// An empty post-DPU check can return to Ready, including after boot configuration
    /// saved an empty approval list while this reservation still owned its first NIC write.
    ///
    /// # Arguments
    /// * `first_write` - Whether the saved first-write marker matches the current reservation.
    /// * `dpf_ingested` - Whether the host could have a legacy DPF reservation without the marker.
    pub fn can_yield_combined_check(&self, first_write: bool, dpf_ingested: bool) -> bool {
        self.is_unsubmitted_combined_check(first_write, dpf_ingested)
            || (first_write
                && matches!(self.idle_update, Some(NicFirmwareIdleUpdate::Started))
                && self.restoring.is_none()
                && matches!(&self.initial_preparation,
                    Some(InitialNicFirmwareStage::Checked { cards }) if cards.is_empty()))
    }

    /// Refresh current firmware under its observed identity without retiring a
    /// historical alias or clearing an earlier firmware write.
    pub fn remember_current(&mut self, cards: impl IntoIterator<Item = VerifiedNicFirmware>) {
        for card in cards {
            self.cards
                .retain(|prior| prior.identity != card.identity || prior.firmware != card.firmware);
            self.cards.push(card);
        }
    }

    /// Preserve historical images when a scan shows that another NIC could own
    /// the MAC. The verified NIC can still finish under its own identity.
    pub fn note_ambiguous_macs(&mut self, devices: &[MlxDeviceInfo]) {
        let Some(verification) = self.restoring.as_mut() else {
            return;
        };
        for card in &verification.cards {
            let Some(mac) = card.base_mac else { continue };
            if verification.ambiguous_macs.contains(&mac) {
                continue;
            }
            let mut sharing = devices.iter().filter(|row| usable_mac(row) == Some(mac));
            let duplicate = sharing.nth(1).is_some();
            let known_peer = self.cards.iter().any(|old| {
                old.base_mac == Some(mac)
                    && matches!(old.identity, NicFirmwareCardSelector::Guid(_))
                    && old.identity != card.identity
                    && devices.iter().any(|row| {
                        old.identity.matches(row)
                            && usable_mac(row).is_some_and(|other| other != mac)
                    })
            });
            if duplicate || known_peer {
                verification.ambiguous_macs.push(mac);
            }
        }
    }

    /// Remember which card could have changed even if the delivery reply is lost.
    fn record_write(
        &mut self,
        identity: NicFirmwareCardSelector,
        pair: &NicFirmwareHardware,
        submission: Option<(String, NicFirmwareCardSelector)>,
    ) {
        if let Some(verification) = &mut self.restoring {
            verification
                .cards
                .retain(|c| c.identity != identity || !compatible(pair, &c.firmware));
        }
        if let Some(write) = self
            .writes
            .iter_mut()
            .find(|w| w.identity == identity && &w.hardware == pair)
        {
            if write.submission != submission {
                write.submission = None;
                write.previous_firmware = None;
            }
        } else {
            self.writes.push(NicFirmwareWrite {
                identity,
                hardware: pair.clone(),
                submission,
                previous_firmware: None,
            });
        }
    }

    /// Record what Scout can write. Its MAC guard also admits a replacement that
    /// took that MAC since the last report, even if that report names a unique GUID.
    pub fn record_submission(
        &mut self,
        operation_id: &str,
        selector: &NicFirmwareCardSelector,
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
        let observed = lookup(selector).filter(|d| accepts_image(d));
        let identity = observed
            .and_then(|d| unique_guid(d, devices))
            .unwrap_or_else(|| selector.clone());
        let approvals = self
            .cards
            .iter()
            .chain(self.restoring.iter().flat_map(|v| &v.cards));
        let saved_targets: Vec<_> = approvals
            .clone()
            .filter(|c| &c.identity == selector)
            .collect();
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
                        // Without a known MAC this compatible historical GUID could
                        // still answer at the MAC that Scout checks before writing.
                        let current = lookup(&card.identity);
                        if current.is_some_and(|d| !accepts_image(d)) {
                            return false;
                        }
                        let known_mac = card.base_mac.or_else(|| current.and_then(usable_mac));
                        known_mac.is_none_or(|known| known == *mac)
                    }
                    (NicFirmwareCardSelector::Guid(_), NicFirmwareCardSelector::Mac(old)) => {
                        // Only their shared verification can establish that the MAC
                        // belonged to a separate card then. It may have moved since.
                        !saved_targets.iter().any(|target| {
                            target.base_mac != Some(*old)
                                && target.received_at == card.received_at
                                && target.observed_at == card.observed_at
                        })
                    }
                    (NicFirmwareCardSelector::Guid(_), NicFirmwareCardSelector::Guid(_)) => false,
                }
            })
            .map(|card| card.identity.clone())
            .collect();
        let submission = Some((operation_id.to_owned(), selector.clone()));
        let mac = observed.and_then(usable_mac);
        // Only the first handout can tie an old MAC-only image to this flash.
        // A later poll or a supervisor receipt may describe an already updated card.
        let before = observed.and_then(|row| {
            let mac = mac?;
            let key = NicFirmwareCardSelector::Mac(mac);
            if key.device_index(devices).is_err()
                || row.part_number.as_ref() != Some(&pair.part_number)
                || row.psid.as_ref() != Some(&pair.psid)
                || self
                    .writes
                    .iter()
                    .any(|w| w.identity == key && w.hardware == pair)
            {
                return None;
            }
            Some((key, (identity.clone(), row.fw_version_current.clone()?)))
        });
        for alias in aliases {
            self.record_write(alias, &pair, submission.clone());
        }
        self.record_write(identity, &pair, submission);
        if let Some((key, previous)) = before
            && let Some(write) = self
                .writes
                .iter_mut()
                .find(|w| w.identity == key && w.hardware == pair)
        {
            write.previous_firmware = Some(previous);
        }
    }

    /// A receipt from an older Core can be the first evidence of delivery.
    /// Today's inventory does not establish which NIC was present at that handout.
    pub fn record_receipt(
        &mut self,
        operation_id: &str,
        selector: &NicFirmwareCardSelector,
        firmware: &FirmwareSpec,
    ) {
        if !self.writes.iter().any(|write| {
            write
                .submission
                .as_ref()
                .is_some_and(|(id, target)| id == operation_id && target == selector)
        }) {
            self.record_submission(operation_id, selector, firmware, &[]);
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
            // A legacy handout during release or rediscovery can invalidate a
            // card after enrollment. Add only this handout's affected cards;
            // ordinary ingestion must not import unrelated historical writes.
            if let Some(
                InitialNicFirmwareStage::Requalifying { cards, .. }
                | InitialNicFirmwareStage::Checked { cards },
            ) = &mut self.initial_preparation
                && !cards.contains(&identity)
            {
                cards.push(identity.clone());
            }
            self.record_write(identity, &pair, None);
        }
    }

    /// A later independent writer still needs restoration after a failed submission.
    pub fn confirm_no_write(&mut self, operation_id: &str, selector: &NicFirmwareCardSelector) {
        self.writes.retain(|w| {
            !w.submission
                .as_ref()
                .is_some_and(|(id, s)| id == operation_id && s == selector)
        });
    }

    /// Check the lockdown reply against the card whose firmware was verified.
    /// A status read may be the first observation to identify that card by GUID.
    /// Retain it for the final inventory unless another card also reports it.
    pub fn record_lockdown_identity(
        &mut self,
        operation_id: &str,
        selector: &NicFirmwareCardSelector,
        step: NicFirmwareLockdownStep,
        device: &MlxDeviceInfo,
        devices: &[MlxDeviceInfo],
    ) -> Result<(), NicFirmwareCardSelector> {
        let Some(verification) = self
            .restoring
            .as_mut()
            .filter(|v| v.operation_id == operation_id)
        else {
            // Older operations can restore lockdown without granting a firmware approval.
            return Ok(());
        };
        let Some(index) = verification
            .cards
            .iter()
            .position(|card| &card.selector == selector)
        else {
            // An intervening write may have removed the card. Completion will reobserve.
            return Ok(());
        };
        let card = &verification.cards[index];
        if !card.matches_readback(device) {
            return Err(card.identity.clone());
        }
        if step == NicFirmwareLockdownStep::Observe
            && matches!(card.identity, NicFirmwareCardSelector::Mac(_))
            && let Some(guid) = reported_guid(device)
        {
            let current = guid.device_index(devices);
            if matches!(current, Err(MlxDeviceSelectorError::Ambiguous(_))) {
                // Keep using the MAC if the host confirms its row actually shares
                // this GUID. Duplicates on other rows cannot explain this reply.
                return if selector
                    .device_index(devices)
                    .is_ok_and(|i| guid.matches(&devices[i]))
                {
                    Ok(())
                } else {
                    Err(card.identity.clone())
                };
            }
            if current
                .as_ref()
                .is_ok_and(|i| !selector.matches(&devices[*i]))
                || verification
                    .cards
                    .iter()
                    .any(|other| other.identity == guid)
            {
                return Err(card.identity.clone());
            }
            if card
                .base_mac
                .is_some_and(|mac| verification.ambiguous_macs.contains(&mac))
            {
                // A shared MAC cannot tie this read to a GUID observed on another function.
                match current {
                    Ok(i) if devices[i].pci_name != device.pci_name => {
                        return Err(card.identity.clone());
                    }
                    Err(_) => return Ok(()),
                    _ => {}
                }
            }
            verification.cards[index].identity = guid;
        }
        Ok(())
    }

    /// Promote the matching collection and clear the writes it settles. Return
    /// false when an intervening write removed a target or the latest inventory
    /// cannot confirm every card. Historical operations without a collection
    /// can finish without granting approvals.
    pub fn finish(
        &mut self,
        operation_id: &str,
        target_count: usize,
        devices: &[MlxDeviceInfo],
    ) -> bool {
        self.note_ambiguous_macs(devices);
        let Some(verification) = self.restoring.take_if(|v| v.operation_id == operation_id) else {
            // A workflow already restoring lockdown at upgrade has no saved
            // collection. Its existing completion does not grant a new approval.
            return true;
        };
        let confirmed = (verification.cards.len() == target_count)
            .then(|| verification.confirmed_cards(devices, &self.cards))
            .flatten();
        let Some(confirmed) = confirmed else {
            if !verification.ambiguous_macs.is_empty() {
                self.restoring = Some(verification);
            }
            return false;
        };
        let previous_cards = self.cards.clone();
        let previous_writes = self.writes.clone();
        for (mut card, (index, identity)) in verification.cards.into_iter().zip(confirmed) {
            card.identity = identity;
            let mac_key = card.base_mac.map(NicFirmwareCardSelector::Mac);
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
            let pair = hardware(&card.firmware);
            let this_submission = |write: &NicFirmwareWrite| {
                write
                    .submission
                    .as_ref()
                    .is_some_and(|(id, selector)| id == operation_id && selector == &card.selector)
            };
            let ambiguous = card
                .base_mac
                .is_some_and(|mac| verification.ambiguous_macs.contains(&mac));
            let previous = previous_writes
                .iter()
                .find(|w| same_mac(&w.identity) && w.hardware == pair && this_submission(w))
                .and_then(|w| w.previous_firmware.as_ref());
            let known_guid = matches!(card.identity, NicFirmwareCardSelector::Guid(_))
                && previous_cards
                    .iter()
                    .any(|old| old.identity == card.identity && compatible(&pair, &old.firmware));
            let replaces = |prior: &VerifiedNicFirmware| {
                if !compatible(&pair, &prior.firmware) {
                    return false;
                }
                if matches!(prior.identity, NicFirmwareCardSelector::Guid(_)) {
                    return prior.identity == card.identity;
                }
                if ambiguous || known_guid || !same_mac(&prior.identity) {
                    return false;
                }
                match previous {
                    Some((id, version))
                        if matches!(card.identity, NicFirmwareCardSelector::Guid(_)) =>
                    {
                        version == &prior.firmware.version
                            && (matches!(id, NicFirmwareCardSelector::Mac(_))
                                || id == &card.identity)
                    }
                    _ => {
                        prior.firmware.version == card.firmware.version
                            || previous
                                .is_some_and(|(_, version)| version == &prior.firmware.version)
                    }
                }
            };
            let replaces_mac = previous_cards.iter().any(|prior| {
                matches!(prior.identity, NicFirmwareCardSelector::Mac(_)) && replaces(prior)
            });
            // A broad legacy marker cannot explain why the version at a reused
            // MAC changed. Preserve the old image and its outstanding write.
            let unresolved_mac = previous_cards.iter().any(|prior| {
                same_mac(&prior.identity) && compatible(&pair, &prior.firmware) && !replaces(prior)
            });
            self.writes.retain(|write| {
                if write.hardware != pair {
                    return true;
                }
                if same_mac(&write.identity) {
                    return ambiguous
                        || unresolved_mac
                        || !(write.identity == card.identity
                            || replaces_mac
                            || this_submission(write));
                }
                write.identity != card.identity
            });
            // Repeated MAC-only verification refreshes the same tuple without
            // retiring a different card's write at a disputed address.
            self.cards.retain(|prior| {
                !(replaces(prior)
                    || (prior.identity == card.identity
                        && prior.firmware == card.firmware
                        && prior.image == card.image))
            });
            // Settle the writes from the verified collection first. Keep the
            // latest MAC for future commands if the same GUID moved to a new MAC.
            card.base_mac = usable_mac(&devices[index]).or(card.base_mac);
            // Only accepted inventory can change which card must pass rediscovery.
            // A cached MAC cannot establish that two saved selectors name one card.
            if let Some(InitialNicFirmwareStage::Requalifying { cards, .. }) =
                &mut self.initial_preparation
            {
                let current_alias = reported_guid(&devices[index]).as_ref() == Some(&card.identity)
                    && usable_mac(&devices[index]).is_some_and(|mac| {
                        NicFirmwareCardSelector::Mac(mac)
                            .device_index(devices)
                            .is_ok_and(|found| found == index)
                    });
                if current_alias {
                    merge_verified_card_selectors(cards, std::slice::from_ref(&card), devices);
                } else if let Some(selector) = cards.iter_mut().find(|id| **id == card.selector) {
                    selector.clone_from(&card.identity);
                }
            }
            self.cards.push(card);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A later legacy handout extends an enrolled check with its affected cards,
    /// without enrolling ordinary discovery or importing older unrelated writes.
    #[test]
    fn legacy_handout_retains_cards_only_in_an_enrolled_check() {
        let card = crate::test_support::nic_firmware::verified_card("cx7", "ConnectX-7");
        let other = crate::test_support::nic_firmware::verified_card("other", "BlueField-3");
        let mut baseline = NicFirmwareBaseline {
            cards: vec![card.clone(), other.clone()],
            ..Default::default()
        };
        baseline.record_submission("older", &other.identity, &other.firmware, &[]);
        let record = |stage| {
            let mut baseline = baseline.clone();
            baseline.initial_preparation = stage;
            baseline.record_cx7_write();
            assert_eq!(baseline.writes.len(), 2);
            baseline.initial_preparation
        };
        carbide_test_support::value_scenarios!(record:
            "unenrolled legacy behavior" {
                // Disabled release does not acquire a new check from a handout.
                None => None,
                // Ordinary ingestion preserves its unselected historical writes.
                Some(InitialNicFirmwareStage::Discovery)
                    => Some(InitialNicFirmwareStage::Discovery),
            }
            "retained readiness obligations" {
                // Keep another target's submission; add only the newly written CX7.
                Some(InitialNicFirmwareStage::Requalifying {
                    cards: vec![], submitted: vec![other.identity.clone()],
                }) => Some(InitialNicFirmwareStage::Requalifying {
                    cards: vec![card.identity.clone()], submitted: vec![other.identity.clone()],
                }),
                // A repeated handout cannot duplicate an already checked card.
                Some(InitialNicFirmwareStage::Checked { cards: vec![card.identity.clone()] })
                    => Some(InitialNicFirmwareStage::Checked { cards: vec![card.identity] }),
            }
        );
    }

    /// A current version read refreshes its own record, but cannot discharge an
    /// earlier write or replace a card saved under another observed identity.
    #[test]
    fn initial_inventory_preserves_unresolved_writes_and_other_cards() {
        let mut current = crate::test_support::nic_firmware::verified_card("current", "ConnectX-7");
        let other = crate::test_support::nic_firmware::verified_card("other", "ConnectX-7");
        let mut baseline = NicFirmwareBaseline {
            cards: vec![current.clone(), other.clone()],
            ..Default::default()
        };
        baseline.record_submission("previous", &current.identity, &current.firmware, &[]);
        let writes = baseline.writes.clone();
        current.received_at += chrono::Duration::seconds(1);
        baseline.remember_current([current.clone()]);
        assert_eq!(baseline.cards, [other, current]);
        assert_eq!(baseline.writes, writes);
    }

    /// A rejected collection must not select the card used by later rediscovery.
    /// Successful completion uses the identity confirmed by the final inventory.
    #[test]
    fn initial_preparation_identity_changes_only_after_verified_completion() {
        let target = crate::test_support::nic_firmware::target();
        let mut device: MlxDeviceInfo = serde_json::from_value(serde_json::json!({
            "pci_name": target.pci_name,
            "device_type": "ConnectX-7",
        }))
        .unwrap();
        device.base_mac = Some("02:00:00:00:00:01".parse().unwrap());
        device.part_number = Some(target.resolution.entry.firmware.part_number.clone());
        device.psid = Some(target.resolution.entry.firmware.psid.clone());
        device.fw_version_current = Some(target.resolution.entry.firmware.version.clone());
        device.fw_version_running = device.fw_version_current.clone();
        for (scenario, first_guid, retry_guid) in [
            // Rejected GUID evidence cannot survive a later MAC-only confirmation.
            (
                "rejected GUID then MAC-only recovery",
                Some("0011223344556677"),
                None,
            ),
            // The final inventory may reveal a GUID absent from the earlier collection.
            (
                "GUID first observed at completion",
                None,
                Some("0011223344556688"),
            ),
        ] {
            let mut device = device.clone();
            device.base_guid = first_guid.map(str::to_owned);
            let now = Utc::now();
            let collected = |device: &MlxDeviceInfo| NicFirmwareVerification {
                operation_id: "initial".into(),
                cards: vec![VerifiedNicFirmware::from_inventory(
                    &target,
                    observed_identity(&target.selector, std::slice::from_ref(device)),
                    device,
                    now,
                    now,
                )],
                ambiguous_macs: Vec::new(),
            };
            let original_stage = Some(InitialNicFirmwareStage::Requalifying {
                cards: vec![target.selector.clone()],
                submitted: Vec::new(),
            });
            let mut baseline = NicFirmwareBaseline {
                restoring: Some(collected(&device)),
                initial_preparation: original_stage.clone(),
                ..Default::default()
            };
            let mut rejected = device.clone();
            rejected.fw_version_running = Some("different-version".into());
            assert!(!baseline.finish("initial", 1, &[rejected]), "{scenario}");
            assert_eq!(baseline.initial_preparation, original_stage, "{scenario}");
            assert!(baseline.cards.is_empty(), "{scenario}");

            device.base_guid = None;
            baseline.restoring = Some(collected(&device));
            device.base_guid = retry_guid.map(str::to_owned);
            assert!(
                baseline.finish("initial", 1, std::slice::from_ref(&device)),
                "{scenario}"
            );
            let confirmed = match retry_guid {
                Some(guid) => NicFirmwareCardSelector::Guid(guid.into()),
                None => NicFirmwareCardSelector::Mac("02:00:00:00:00:01".parse().unwrap()),
            };
            assert_eq!(baseline.cards[0].identity, confirmed, "{scenario}");
            assert_eq!(
                baseline.initial_preparation,
                Some(InitialNicFirmwareStage::Requalifying {
                    cards: vec![confirmed],
                    submitted: Vec::new(),
                }),
                "{scenario}"
            );
        }

        // A later operation can freeze the GUID while the original MAC remains
        // due from an earlier flash. Only a positive, unique current alias merges them.
        let mut guid_target = target;
        let guid = NicFirmwareCardSelector::Guid("0011223344556699".into());
        guid_target.selector = guid.clone();
        device.base_guid = Some("0011223344556699".into());
        let now = Utc::now();
        let verification = NicFirmwareVerification {
            operation_id: "guid-target".into(),
            cards: vec![VerifiedNicFirmware::from_inventory(
                &guid_target,
                guid.clone(),
                &device,
                now,
                now,
            )],
            ambiguous_macs: Vec::new(),
        };
        let unrelated = NicFirmwareCardSelector::Guid("another-card".into());
        let original_cards = vec![
            NicFirmwareCardSelector::Mac(device.base_mac.unwrap()),
            guid.clone(),
            unrelated.clone(),
        ];
        let mut missing_mac = device.clone();
        missing_mac.base_mac = None;
        let mut duplicate_mac = device.clone();
        duplicate_mac.base_guid = Some("different-card".into());
        duplicate_mac.pci_name = "0000:02:00.0".into();
        for (scenario, devices, expected_cards) in [
            // Verified GUID completion removes its old MAC, not the unrelated card.
            (
                "current unique alias",
                vec![device.clone()],
                vec![guid.clone(), unrelated],
            ),
            // The approval's saved MAC is not evidence that this report links it.
            ("cached MAC only", vec![missing_mac], original_cards.clone()),
            // A shared current MAC cannot collapse distinct readiness obligations.
            (
                "ambiguous current MAC",
                vec![device, duplicate_mac],
                original_cards.clone(),
            ),
        ] {
            let original_stage = Some(InitialNicFirmwareStage::Requalifying {
                cards: original_cards.clone(),
                submitted: Vec::new(),
            });
            let mut baseline = NicFirmwareBaseline {
                restoring: Some(verification.clone()),
                initial_preparation: original_stage.clone(),
                ..Default::default()
            };
            let mut rejected = devices.clone();
            rejected[0].fw_version_running = Some("different-version".into());
            assert!(!baseline.finish("guid-target", 1, &rejected), "{scenario}");
            assert_eq!(baseline.initial_preparation, original_stage, "{scenario}");
            assert!(baseline.cards.is_empty(), "{scenario}");

            baseline.restoring = Some(verification.clone());
            assert!(baseline.finish("guid-target", 1, &devices), "{scenario}");
            assert_eq!(baseline.cards[0].identity, guid, "{scenario}");
            assert_eq!(
                baseline.initial_preparation,
                Some(InitialNicFirmwareStage::Requalifying {
                    cards: expected_cards,
                    submitted: Vec::new(),
                }),
                "{scenario}",
            );
        }
    }

    /// A stored approval only carries a continuation once initial discovery starts.
    #[test]
    fn initial_preparation_is_absent_on_existing_baselines() {
        let legacy = serde_json::json!({"cards": [], "writes": [], "restoring": null});
        let mut baseline: NicFirmwareBaseline = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(baseline.initial_preparation, None);
        assert_eq!(baseline.idle_update, None);
        assert_eq!(serde_json::to_value(&baseline).unwrap(), legacy);

        // Rediscovery must retain the physical card from this update across a process restart.
        baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
            cards: vec![NicFirmwareCardSelector::Guid("0011223344556677".into())],
            submitted: Vec::new(),
        });
        let mut saved = legacy;
        saved["initial_preparation"] =
            serde_json::json!({"Requalifying": {"cards": [{"BaseGuid": "0011223344556677"}]}});
        assert_eq!(serde_json::to_value(&baseline).unwrap(), saved);
        assert_eq!(
            serde_json::from_value::<NicFirmwareBaseline>(saved).unwrap(),
            baseline
        );
    }
}
