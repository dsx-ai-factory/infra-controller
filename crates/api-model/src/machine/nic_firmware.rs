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

//! Durable NIC firmware progress for the managed-host controller.
//!
//! An admitted [`NicFirmwareOperation`] freezes its cards, firmware requests
//! and execution choices. Supervisor receipts describe what execution did;
//! fresh ordinary inventory establishes that a card runs the requested version.
//! Unknown fields in workflow-owned state structures are rejected rather than
//! dropped: ignoring a future effect or ownership guard would make resuming that
//! state unsafe. Embedded shared catalog and execution types retain their own
//! decoding contracts.

use carbide_libmlx_model::device::identity::normalize_pci_address;
use carbide_libmlx_model::device::info::MlxDeviceInfo;
use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
use carbide_libmlx_model::firmware::operation::{
    FirmwareOperation, FirmwareOperationPhase, FirmwareOperationState,
};
use carbide_uuid::instance::InstanceId;
use chrono::{DateTime, Utc};
use mac_address::MacAddress;
use serde::{Deserialize, Serialize};

use super::CleanupContext;
use crate::ConfigValidationError;
use crate::nic_firmware::{
    NicFirmwareCardSelector, NicFirmwareProfileConfig, NicFirmwareResolution,
};

#[cfg(test)]
mod tests;

/// Locate the requested physical card and rule out another possible occupant of
/// its PCI slot before preparing or accepting post-activation inventory.
pub fn unique_card_slot(
    selector: &NicFirmwareCardSelector,
    devices: &[MlxDeviceInfo],
) -> Result<(usize, String), String> {
    let selected = selector.device_index(devices).map_err(|e| e.to_string())?;
    let device = &devices[selected];
    let mac = device
        .base_mac
        .and_then(|m| NicFirmwareCardSelector::Mac(m).validate().ok());
    if let Some(mac) = mac {
        // A GUID pin must not hide a base MAC shared by multiple functions.
        mac.device_index(devices).map_err(|e| e.to_string())?;
    }
    if let Some(guid) = device
        .base_guid
        .as_ref()
        .and_then(|id| NicFirmwareCardSelector::Guid(id.clone()).validate().ok())
    {
        guid.device_index(devices).map_err(|e| e.to_string())?;
    }
    let Some(address) = normalize_pci_address(&device.pci_name) else {
        return Err("selected NIC requires a valid PCI BDF".into());
    };
    // An unknown identifier on either card cannot rule out a shared slot.
    let compatible = |a: &Option<String>, b: &Option<String>| {
        a.as_deref()
            .filter(|v| !v.is_empty())
            .zip(b.as_deref().filter(|v| !v.is_empty()))
            .is_none_or(|(a, b)| a == b)
    };
    let slot = &address[..10];
    for (index, other) in devices.iter().enumerate() {
        if index == selected {
            continue;
        }
        match normalize_pci_address(&other.pci_name) {
            Some(pci) if pci.starts_with(slot) => {
                return Err(format!(
                    "multiple PCI functions resolve to selected NIC slot {slot}"
                ));
            }
            None if compatible(&other.part_number, &device.part_number)
                && compatible(&other.psid, &device.psid) =>
            {
                return Err(format!(
                    "cannot exclude an overlapping NIC with an unknown PCI address on slot {slot}"
                ));
            }
            _ => {}
        }
    }
    Ok((selected, address))
}

/// A discovered host retains its place while the manager checks the current selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwarePreparation {
    /// Preserve the reboot check made by the discovered host.
    pub skip_reboot_wait: bool,
    /// Core database time used for demand ordering and the inventory boundary.
    pub requested_at: DateTime<Utc>,
    /// Last unusable collection. Scout must collect again even if Core received it recently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_inventory_after: Option<DateTime<Utc>>,
    /// Receipt for the whole-host inventory used to identify the lockdown candidates.
    /// A replacement report requires new status, including when a GUID's MAC changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preflight_inventory_received_at: Option<DateTime<Utc>>,
    /// Why preparation is waiting, or absence before the first check.
    pub diagnostic: Option<NicFirmwarePreparationDiagnostic>,
    /// Mutable candidate plan and correlated read-only status, without a slot.
    pub targets: Vec<NicFirmwarePreparationTarget>,
    /// Hardware command last seen by the manager. A different command invalidates
    /// the candidate status before Scout can supply fresh readback.
    pub observed_dispatch: Option<uuid::Uuid>,
}

impl NicFirmwarePreparation {
    /// Inventory must follow the latest preparation request, retry, reported boot,
    /// or hardware dispatch. Use the settlement time once a dispatch has finished.
    pub fn inventory_not_before(
        &self,
        dispatch: Option<&crate::hardware_dispatch::HardwareDispatch>,
        last_reboot_time: Option<DateTime<Utc>>,
    ) -> DateTime<Utc> {
        let dispatch_time =
            dispatch.map(|command| command.settled_at.unwrap_or(command.started_at));
        self.retry_inventory_after
            .into_iter()
            .chain(last_reboot_time)
            .chain(dispatch_time)
            .fold(self.requested_at, std::cmp::max)
    }

    /// Keep the specific Scout error until a fresh status or changed plan replaces it.
    /// Return whether the repeated report changed the saved reason.
    pub fn record_lockdown_status_error(&mut self, detail: String) -> bool {
        let diagnostic = NicFirmwarePreparationDiagnostic::LockdownStatusError { detail };
        if self.diagnostic.as_ref() == Some(&diagnostic) {
            return false;
        }
        self.diagnostic = Some(diagnostic);
        true
    }
}

/// A Scout status error remains distinguishable from the manager's reason for waiting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum NicFirmwarePreparationDiagnostic {
    /// Plain manager diagnostics are stored as strings.
    Waiting(String),
    /// Scout could not read the target's lockdown status.
    LockdownStatusError {
        /// Vendor or transport diagnostic from the failed status request.
        #[serde(rename = "lockdown_status_error")]
        detail: String,
    },
}

impl std::fmt::Display for NicFirmwarePreparationDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Waiting(reason) => f.write_str(reason),
            Self::LockdownStatusError { detail } => {
                write!(f, "NIC lockdown status failed: {detail}")
            }
        }
    }
}

/// Scout's read-only evidence for one candidate. The manager discards it
/// when the selected profile, card identity, or PCI function changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwarePreparationTarget {
    /// Physical card identity used to correlate this candidate's status.
    pub selector: NicFirmwareCardSelector,
    /// PCI BDF from inventory, checked again when the manager reserves a slot.
    pub pci_name: String,
    /// Current catalog selection; a changed selection discards prior status.
    pub resolution: NicFirmwareResolution,
    /// Correlated live lock status, or absence while a status read is needed.
    pub lockdown: Option<NicFirmwareLockdownStatus>,
}

/// A site may enable updates for this exact host platform and NIC PN/PSID.
/// Site configuration requires every field. Identity strings use exact case and
/// contain 1..=256 UTF-8 bytes without surrounding whitespace or control
/// characters; duplicate four-field identities are rejected.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwarePlatform {
    /// Exact host DMI system vendor.
    pub sys_vendor: String,
    /// Exact host DMI product name paired with `sys_vendor`.
    pub product_name: String,
    /// Exact inventory NIC part number paired with `psid`.
    pub part_number: String,
    /// Exact inventory NIC PSID paired with `part_number`.
    pub psid: String,
    /// Execution and activation choices copied into the saved operation.
    pub options: NicFirmwareExecutionOptions,
}

/// Last approved cards and the host-owned obligation to restore and qualify them.
/// An empty baseline with no remaining obligations is stored as SQL NULL.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareBaseline {
    /// Post-activation inventory already accepted for this operation. Lockdown
    /// restoration may take several passes before these cards can be approved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_inventory: Option<NicFirmwareVerifiedInventory>,
    /// Newly invalidated confirmation for the last submitted card, if no other
    /// writer already required restoration. Older records keep their existing debt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_firmware_write: Option<Box<NicFirmwareWriteCheckpoint>>,
    /// Approvals keyed by selector; order has no meaning.
    pub cards: Vec<NicFirmwareBaselineCard>,
    /// Selectors whose previous approval no longer establishes the current baseline.
    /// An empty list means that no card is awaiting restoration.
    pub restoration_targets: Vec<NicFirmwareCardSelector>,
    /// Hardware changed and normal host preparation has to qualify it again before allocation.
    pub qualification_required: bool,
    /// The host entered hardware ingestion or explicit re-ingestion. A validation
    /// or reprovision returning independently to Discovered does not set this flag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub initial_discovery: bool,
    /// Repeat TPM preparation and inventory after flashing an initial bundle,
    /// skipping the mlxconfig reset and link settings from the first discovery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rediscover_after_flash: bool,
    /// Cards confirmed by a version-only check or a completed firmware operation.
    /// A later incomplete report cannot release their platform qualification.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checked_cards: Vec<NicFirmwareCardSelector>,
    /// Already-current siblings in the admitted update. Completion carries them
    /// into platform qualification. A failed update can start over with a different selection.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub current_siblings: Vec<NicFirmwareCardSelector>,
    /// This discovery has finished checking NICs. The normal transition out of
    /// Discovered consumes the marker so the next cycle checks fresh inventory.
    pub preparation_checked: bool,
}

/// The supervisor may prove that a failed or canceled submission never began
/// changing the card. Keep the prior qualification state until that is known.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareWriteCheckpoint {
    /// Only the receipt for this operation can release this newly added duty.
    pub operation_id: String,
    /// Physical card selected by the submitted operation.
    pub selector: NicFirmwareCardSelector,
    /// Qualification could already be required by an earlier hardware change.
    qualification_required: bool,
    /// A version-only check can finish before the new command arrives.
    preparation_checked: bool,
}

/// The evidence accepted when leaving Reobserving. Store only the frozen cards'
/// timestamps and physical selector aliases, independent of later inventory polls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareVerifiedInventory {
    /// Owning operation; a replacement cannot reuse a predecessor's evidence.
    pub operation_id: String,
    /// Collection of the report that matched every frozen target.
    pub observed_at: DateTime<Utc>,
    /// Core database time when that collection was received.
    pub received_at: DateTime<Utc>,
    /// Unique GUID, if reported, for each frozen target in operation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_guids: Vec<Option<String>>,
    /// MAC and GUID selectors that uniquely resolved to those targets in that report.
    pub selectors: Vec<NicFirmwareCardSelector>,
}

impl NicFirmwareBaseline {
    /// Keep every card confirmed by this successful update visible through
    /// platform qualification, including siblings that were already on target.
    pub fn finish_initial_update(&mut self, targets: &[NicFirmwareTarget]) {
        self.rediscover_after_flash = true;
        for selector in std::mem::take(&mut self.current_siblings)
            .into_iter()
            .chain(targets.iter().map(|target| target.selector.clone()))
        {
            if !self.checked_cards.contains(&selector) {
                self.checked_cards.push(selector);
            }
        }
    }

    /// Discovery must reconcile both a newly discovered host and any firmware
    /// qualification or restoration still owed before it can enter Ready.
    pub fn needs_discovery_check(&self) -> bool {
        self.initial_discovery
            || self.preparation_checked
            || self.qualification_required
            || !self.restoration_targets.is_empty()
    }

    /// Keep restoration tied to the original physical card when a previously approved
    /// MAC changes. An unobserved GUID or an absent card cannot prove a replacement.
    pub fn restoration_identity(
        &self,
        selector: &NicFirmwareCardSelector,
    ) -> NicFirmwareCardSelector {
        self.cards
            .iter()
            .find(|card| card.selector == *selector)
            .and_then(|card| card.base_guid.clone())
            .map(NicFirmwareCardSelector::Guid)
            .unwrap_or_else(|| selector.clone())
    }

    /// Merge confirmed cards by physical identity. Preserve unrelated approvals and
    /// restoration obligations, including ones whose card is no longer present.
    pub fn approve(
        &mut self,
        cards: Vec<NicFirmwareBaselineCard>,
        devices: &[MlxDeviceInfo],
    ) -> Result<(), ConfigValidationError> {
        let confirmed = cards
            .iter()
            .map(|c| c.selector.device_index(devices))
            .collect::<Result<Vec<_>, _>>()?;
        self.approve_verified(cards, |selector| {
            selector
                .device_index(devices)
                .is_ok_and(|i| confirmed.contains(&i))
        });
        Ok(())
    }

    /// Merge approvals from the exact cards confirmed in a whole-host inventory.
    /// The supplied identity check also covers uniquely observed aliases.
    pub fn approve_verified(
        &mut self,
        cards: Vec<NicFirmwareBaselineCard>,
        confirmed: impl Fn(&NicFirmwareCardSelector) -> bool,
    ) {
        // Preserve the physical identity of cards flashed under a MAC selector
        // before a fresh approval can replace that MAC or move it to a new card.
        for checked in &mut self.checked_cards {
            if let Some(card) = self.cards.iter().find(|old| old.selector == *checked) {
                *checked = card.physical_identity();
            }
        }
        // Two distinct cards can use the same MAC at different times. Retain the
        // old card and any outstanding duty under its known GUID before replacing that MAC.
        for old in &mut self.cards {
            let identity = old.physical_identity();
            if old.selector != identity
                && !confirmed(&identity)
                && cards.iter().any(|card| card.selector == old.selector)
            {
                for debt in &mut self.restoration_targets {
                    if debt == &old.selector {
                        *debt = identity.clone();
                    }
                }
                old.selector = identity;
            }
        }
        self.restoration_targets = self
            .restoration_targets
            .iter()
            .filter(|selector| !confirmed(&self.restoration_identity(selector)))
            .cloned()
            .collect();
        if self
            .pending_firmware_write
            .as_ref()
            .is_some_and(|checkpoint| confirmed(&self.restoration_identity(&checkpoint.selector)))
        {
            self.pending_firmware_write = None;
        }
        self.cards
            .retain(|card| !confirmed(&card.physical_identity()));
        self.cards.extend(cards);
    }

    /// Record who added a new restoration duty. A pre-existing obligation must
    /// survive even if this particular operation later proves it did no work.
    pub fn checkpoint_firmware_write(
        &mut self,
        operation_id: &str,
        selector: &NicFirmwareCardSelector,
    ) -> bool {
        if self
            .restoration_targets
            .iter()
            .any(|debt| self.restoration_identity(debt) == self.restoration_identity(selector))
        {
            return false;
        }
        let checkpoint = NicFirmwareWriteCheckpoint {
            operation_id: operation_id.into(),
            selector: selector.clone(),
            qualification_required: self.qualification_required,
            preparation_checked: self.preparation_checked,
        };
        self.invalidate(selector.clone());
        self.pending_firmware_write = Some(Box::new(checkpoint));
        true
    }

    /// Undo just this submission's invalidation when a correlated terminal
    /// receipt proves the supervisor stopped in inspection or preparation.
    pub fn confirm_firmware_not_written(
        &mut self,
        operation_id: &str,
        selector: &NicFirmwareCardSelector,
    ) -> bool {
        if !self
            .pending_firmware_write
            .as_ref()
            .is_some_and(|c| c.operation_id == operation_id && &c.selector == selector)
        {
            return false;
        }
        let Some(checkpoint) = self.pending_firmware_write.take() else {
            return false;
        };
        self.restoration_targets.retain(|id| id != selector);
        if self.restoration_targets.is_empty() {
            self.qualification_required = checkpoint.qualification_required;
            self.preparation_checked = checkpoint.preparation_checked;
        }
        true
    }

    /// A separate writer establishes its own restoration duty, even on a card
    /// already awaiting a supervisor reply. Return whether persistence is needed.
    pub fn invalidate(&mut self, selector: NicFirmwareCardSelector) -> bool {
        let mut changed = !self.qualification_required || self.preparation_checked;
        if self.pending_firmware_write.as_ref().is_some_and(|p| {
            self.restoration_identity(&p.selector) == self.restoration_identity(&selector)
        }) {
            self.pending_firmware_write = None;
            changed = true;
        }
        if !self.restoration_targets.contains(&selector) {
            self.restoration_targets.push(selector);
            changed = true;
        }
        self.qualification_required = true;
        self.preparation_checked = false;
        changed
    }
}

/// A card is approved only from ordinary inventory confirming its exact target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareBaselineCard {
    /// Unique hardware GUID seen with the approved selector. A later MAC change
    /// can still be tied to this card when the operator selects its stable GUID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_guid: Option<String>,
    /// Stable card identity used for replacement/merge, never a PCI locator.
    pub selector: NicFirmwareCardSelector,
    /// Exact selected revision and target approved by the completed workflow.
    /// Config-bearing historical approval is not current proof for a dirty card.
    pub resolution: NicFirmwareResolution,
    /// Scout collection time of the confirming whole-host inventory.
    pub observed_at: DateTime<Utc>,
    /// Core database receipt time of that inventory.
    pub received_at: DateTime<Utc>,
}

impl NicFirmwareBaselineCard {
    /// Compare a command's physical result with the saved approval. An absent
    /// shared identifier cannot tell us whether this card changed.
    pub fn matches_reported_device(&self, device: &MlxDeviceInfo) -> Option<bool> {
        if let (NicFirmwareCardSelector::Guid(guid), Some(reported)) =
            (self.physical_identity(), device.base_guid.as_ref())
            && NicFirmwareCardSelector::Guid(reported.clone())
                .validate()
                .is_ok()
        {
            return Some(&guid == reported);
        }
        match (&self.selector, device.base_mac) {
            (NicFirmwareCardSelector::Mac(mac), Some(reported))
                if NicFirmwareCardSelector::Mac(reported).validate().is_ok() =>
            {
                if *mac == reported {
                    Some(true)
                } else if self.base_guid.is_none() {
                    Some(false)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// The GUID, when observed, continues identifying this card across a MAC change.
    pub fn physical_identity(&self) -> NicFirmwareCardSelector {
        self.base_guid
            .clone()
            .map(NicFirmwareCardSelector::Guid)
            .unwrap_or_else(|| self.selector.clone())
    }
}

/// One admitted host workflow, processing its frozen targets in order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareOperation {
    /// Stable workflow identity: 1..=256 printable nonspace ASCII bytes,
    /// without the `dpa-firmware:` prefix reserved for DPA state entries.
    /// Every card's request uses it as both the supervisor operation ID and
    /// the workflow phase ID. Each PCI slot keeps its own supervisor journal,
    /// so one ID is enough to tell the cards apart.
    pub operation_id: String,
    /// The lifecycle that admitted this workflow and where it resumes.
    pub purpose: NicFirmwarePurpose,
    /// Nonempty ordered physical targets supplied by admission; never re-resolved.
    pub targets: Vec<NicFirmwareTarget>,
    /// Execution choices sent unchanged with every card's request.
    pub options: NicFirmwareExecutionOptions,
    /// Delivery chosen at admission, independent of subsequent site settings.
    /// Omission preserves the original Direct behavior of an older workflow.
    #[serde(default, skip_serializing_if = "FirmwareDeliveryMode::is_direct")]
    pub delivery_mode: FirmwareDeliveryMode,
    /// Where the workflow stands. A step must be stored before its commands go
    /// out, so a restart resumes from it.
    pub phase: NicFirmwarePhase,
    /// The current lockdown command and its accepted report. A phase or card
    /// transition must start over with a status read.
    pub lockdown: NicFirmwareLockdownProgress,
}

/// The lifecycle that admitted the workflow and owns its successful continuation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum NicFirmwarePurpose {
    /// Establish or update the tenant-free baseline.
    Baseline {
        /// Existing host preparation or idle state to resume.
        continuation: NicFirmwareBaselineContinuation,
    },
    /// Apply the firmware requirement frozen for one allocation, then resume
    /// `InstanceState::DpaProvisioning`.
    Allocation {
        /// Allocation that must still own the host at completion.
        instance_id: InstanceId,
    },
    /// Return the cards to the baseline that applies at release, then resume
    /// `CleanupState::Init` with the original cleanup context.
    RestoreBaseline {
        /// Allocation whose cleanup owns this work.
        instance_id: InstanceId,
        /// Existing cleanup reason, preserved across firmware work.
        cleanup_context: CleanupContext,
    },
}

/// Supported tenant-free continuation points, without arbitrary host states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum NicFirmwareBaselineContinuation {
    /// Resume the discovered host's existing boot configuration and preparation.
    InitialPreparation {
        /// Preserve the discovered host's existing reboot-wait choice.
        skip_reboot_wait: bool,
    },
    /// Return an idle, already prepared host to the allocation pool. Admission
    /// must qualify that the recipe preserves its readiness checks; firmware
    /// version and lockdown evidence alone cannot establish that qualification.
    Ready,
}

/// A frozen card request and the evidence accepted for that exact request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareTarget {
    /// Stable card identity. Scout checks it against the live card before any
    /// mutation, and later inventory must report it too.
    pub selector: NicFirmwareCardSelector,
    /// Full lowercase PCI BDF (`dddd:bb:dd.f`) naming this card's supervisor
    /// journal for every retry.
    pub pci_name: String,
    /// Exact selected profile revision, hardware pair, source URLs and digests.
    pub resolution: NicFirmwareResolution,
    /// Lockdown policy read before the update and restored afterward,
    /// including the original key context.
    pub original_lockdown: NicFirmwareLockdownPolicy,
    /// Helper instance observed without this card's receipt. It may change
    /// during initial observation, before a submission could be authorized.
    /// After that phase a replacement cannot authorize a new burn. Without it,
    /// the card can only be observed:
    /// `validate` rejects `Unlocking` and `UpdatingFirmware` for a card that has
    /// neither this value nor a receipt. Present values contain 1..=256
    /// printable nonspace ASCII bytes.
    pub supervisor_instance_id: Option<String>,
    /// Last accepted correlated receipt; a terminal receipt cannot regress.
    pub receipt: Option<FirmwareOperation>,
    /// Nonsecret workflow diagnostic from correlated delivery, missing-receipt,
    /// or lockdown reports. An accepted new receipt, a receipt-free initial
    /// helper change, or a consumed successful lockdown report clears it.
    pub diagnostic: Option<String>,
    /// Classification of the last correlated delivery error. An accepted
    /// receipt clears it. Unavailable or missing answers cannot replace a
    /// permanent failure; absence alone never renews submission permission.
    pub delivery_error_code: Option<NicFirmwareDeliveryErrorCode>,
}

/// Delivery failures retain their class so recovery never parses diagnostic
/// text or treats an unavailable answer as proof that no work was admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NicFirmwareDeliveryErrorCode {
    /// The frozen request is invalid.
    InvalidTask,
    /// This identity already names different immutable inputs.
    Conflict,
    /// The implementation cannot honor the required contract.
    Unsupported,
    /// Receipt lookup failed and admission may already have occurred.
    Unavailable,
}

impl NicFirmwareDeliveryErrorCode {
    /// Whether unchanged frozen inputs require operator intervention rather
    /// than another submission. Status-only observation remains permitted.
    pub fn requires_intervention(self) -> bool {
        match self {
            Self::InvalidTask | Self::Conflict | Self::Unsupported => true,
            Self::Unavailable => false,
        }
    }
}

/// Execution choices frozen at admission. Core sends them unchanged with every
/// card's request, so a retry keeps the supervisor's request identity; omitted
/// timing stays absent for the same reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareExecutionOptions {
    /// Ask the supervisor to compare each burned card with the staged image.
    pub verify_image: bool,
    /// Ask the supervisor to read back each card's exact requested version.
    pub verify_version: bool,
    /// How each burned card starts running its new firmware.
    pub activation: NicFirmwareActivation,
}

impl NicFirmwareExecutionOptions {
    /// Resolve supervisor defaults when comparing selected platforms for a new operation.
    /// Saved options keep their original representation for request replay.
    pub fn effective_options(&self) -> Self {
        use carbide_libmlx_model::firmware::{
            DEFAULT_POST_RESET_VERIFY_RETRY_INTERVAL_SECONDS,
            DEFAULT_POST_RESET_VERIFY_TIMEOUT_SECONDS,
        };
        let mut options = self.clone();
        if let NicFirmwareActivation::CardReset {
            post_reset_verify_retry_interval_seconds: interval,
            post_reset_verify_timeout_seconds: timeout,
            ..
        } = &mut options.activation
        {
            let verify = self.verify_image || self.verify_version;
            *interval = verify
                .then(|| interval.unwrap_or(DEFAULT_POST_RESET_VERIFY_RETRY_INTERVAL_SECONDS));
            *timeout = verify.then(|| timeout.unwrap_or(DEFAULT_POST_RESET_VERIFY_TIMEOUT_SECONDS));
        }
        options
    }

    /// Check the reset verification bounds supported by the firmware supervisor.
    /// Use the same check for site configuration and recovered frozen operations.
    pub fn validate(&self) -> Result<(), ConfigValidationError> {
        if let NicFirmwareActivation::CardReset {
            post_reset_verify_retry_interval_seconds,
            post_reset_verify_timeout_seconds,
            ..
        } = self.activation
            && [
                post_reset_verify_retry_interval_seconds,
                post_reset_verify_timeout_seconds,
            ]
            .into_iter()
            .flatten()
            .any(|seconds| !(1..=1800).contains(&seconds))
        {
            return Err(ConfigValidationError::InvalidValue(
                "NIC firmware post-reset verification timing must be in 1..=1800 seconds".into(),
            ));
        }
        Ok(())
    }
}

/// How burned cards start running their new firmware. One choice covers every
/// card in the operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum NicFirmwareActivation {
    /// The supervisor resets each card after its burn, then runs any requested
    /// verification.
    CardReset {
        /// MFT reset level passed to `mlxfwreset`.
        reset_level: u8,
        /// Delay between post-reset verification attempts, in 1..=1800 seconds.
        /// Omission uses the supervisor's 10-second default; timing never
        /// requests a verification by itself.
        post_reset_verify_retry_interval_seconds: Option<u32>,
        /// Budget for all post-reset verification, in 1..=1800 seconds.
        /// Omission uses the supervisor's 1800-second default. This is not a
        /// deadline for host reconciliation.
        post_reset_verify_timeout_seconds: Option<u32>,
    },
    /// One host reboot after the last burn activates every card at once. Its
    /// requests set `reset: false` and `reset_level` to the supervisor's default.
    /// Core stores no per-operation reset level for this mode.
    HostReboot,
}

/// Lockdown policy read before changing the card; credentials are never saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum NicFirmwareLockdownPolicy {
    /// Leave a card that was already unlocked unlocked.
    Unlocked,
    /// Lock the card again under the exact key identity that locked it.
    Locked {
        /// Version of the site-wide lockdown input-key material.
        ikm_version: u32,
        /// MAC used with the owning host ID by the existing lockdown KDF.
        mac_address: MacAddress,
    },
}

/// A successful live lock status read; an unsupported or unknown status is not
/// unlocked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NicFirmwareLockdownStatus {
    /// The card is locked.
    Locked,
    /// The card is unlocked.
    Unlocked,
}

/// `NicFirmwareLockdownProgress` keeps a lockdown change separate from its readback.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NicFirmwareLockdownProgress {
    /// The lockdown command for the current phase.
    pub step: NicFirmwareLockdownStep,
    /// The report that answered `step`, or absence while delivery is pending.
    /// Only a report correlated with the request that asked belongs here, and
    /// `step` must not be resent while one is stored.
    pub result: Option<NicFirmwareLockdownResult>,
}

/// `NicFirmwareLockdownStep` identifies a status read or an idempotent lock change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NicFirmwareLockdownStep {
    /// Read the selected card's lock status without changing it.
    #[default]
    Observe,
    /// Apply the lockdown policy required by the current phase.
    Change,
}

/// `NicFirmwareLockdownResult` is a card's answer to a lockdown command: a
/// status read, a completed change, or an error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum NicFirmwareLockdownResult {
    /// Lock status read from the exact selected card.
    Status(NicFirmwareLockdownStatus),
    /// The lock or unlock completed; a later status read is still required.
    Changed,
    /// The command failed or its effect is uncertain; read the status before
    /// retrying.
    Error {
        /// Nonsecret explanation retained until the next controller iteration.
        diagnostic: String,
    },
}

/// The controller's recovery point, separate from supervisor execution phases.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum NicFirmwarePhase {
    /// Read the card's receipt before letting this helper submit.
    ObservingSupervisor {
        /// Index of the card being processed.
        target_index: usize,
    },
    /// Get a live unlocked status before submitting firmware work.
    Unlocking {
        /// Index of the card being processed.
        target_index: usize,
    },
    /// Deliver or observe the immutable request until its execution settles.
    UpdatingFirmware {
        /// Index of the card being processed.
        target_index: usize,
    },
    /// Activate all completed burns through one planned host reboot.
    Rebooting {
        /// Database time when the activation stage was committed. Reboot reports
        /// must arrive after it and cover the latest attempt and power request;
        /// their receipt time does not identify a hardware boot.
        started_at: DateTime<Utc>,
        /// Database time of the last bounded reboot attempt, or absence before
        /// the first attempt.
        last_attempt_at: Option<DateTime<Utc>>,
    },
    /// Wait for fresh ordinary inventory that reports each card's exact
    /// requested version.
    Reobserving {
        /// Database time of the activation boundary, comparable with
        /// `MlxDeviceObservation::received_at`. Inventory received at or before
        /// it cannot establish success. Receipt time alone does not prove when
        /// Scout collected a report.
        not_before: DateTime<Utc>,
    },
    /// Restore and independently read back each card's original lockdown policy.
    RestoringLockdown {
        /// Index of the card whose lockdown is being restored.
        target_index: usize,
        /// Why firmware convergence failed, kept while lockdown is restored.
        /// Absence means every card converged.
        failure: Option<String>,
    },
    /// Lockdown restoration finished, but firmware convergence did not succeed.
    /// Like `RestoringLockdown`, this requires every card with a receipt to have
    /// settled safely (see `NicFirmwareTarget::can_restore_lockdown`).
    Failed {
        /// Nonsecret actionable explanation; this state does not permit a reburn.
        reason: String,
    },
}

impl NicFirmwareOperation {
    /// Return the lock status requested by the current lockdown phase.
    pub fn desired_lockdown(&self) -> Option<NicFirmwareLockdownStatus> {
        match self.phase {
            NicFirmwarePhase::Unlocking { .. } => Some(NicFirmwareLockdownStatus::Unlocked),
            NicFirmwarePhase::RestoringLockdown { .. } => {
                self.current_target()
                    .map(|target| match target.original_lockdown {
                        NicFirmwareLockdownPolicy::Unlocked => NicFirmwareLockdownStatus::Unlocked,
                        NicFirmwareLockdownPolicy::Locked { .. } => {
                            NicFirmwareLockdownStatus::Locked
                        }
                    })
            }
            _ => None,
        }
    }

    /// Resolve a card phase's target without trusting a persisted index.
    pub fn current_target(&self) -> Option<&NicFirmwareTarget> {
        self.targets.get(self.current_target_index()?)
    }

    /// Return the card the current phase works on, or absence for host-wide phases.
    fn current_target_index(&self) -> Option<usize> {
        match self.phase {
            NicFirmwarePhase::ObservingSupervisor { target_index }
            | NicFirmwarePhase::Unlocking { target_index }
            | NicFirmwarePhase::UpdatingFirmware { target_index }
            | NicFirmwarePhase::RestoringLockdown { target_index, .. } => Some(target_index),
            NicFirmwarePhase::Rebooting { .. }
            | NicFirmwarePhase::Reobserving { .. }
            | NicFirmwarePhase::Failed { .. } => None,
        }
    }

    /// Return the card that may take an execution report. Only the current
    /// card qualifies, during initial observation or execution monitoring, and
    /// only when the report names this workflow as both its operation and
    /// phase, names the card's PCI address, and the card has no terminal
    /// receipt yet. Late progress therefore never replaces a settled result.
    fn reporting_target_mut(
        &mut self,
        operation_id: &str,
        phase_id: &str,
        pci_name: &str,
    ) -> Option<&mut NicFirmwareTarget> {
        let (NicFirmwarePhase::ObservingSupervisor { target_index }
        | NicFirmwarePhase::UpdatingFirmware { target_index }) = self.phase
        else {
            return None;
        };
        if operation_id != self.operation_id || phase_id != self.operation_id {
            return None;
        }
        self.targets.get_mut(target_index).filter(|target| {
            target.pci_name == pci_name
                && !target
                    .receipt
                    .as_ref()
                    .is_some_and(|receipt| is_terminal(receipt.state))
        })
    }

    /// Accept the current card's exact correlated receipt during initial
    /// observation or execution monitoring; a receipt never grants submission.
    /// Stale identifiers, repeated values and updates after a terminal receipt
    /// are ignored. The return value says whether the operation changed.
    pub fn accept_receipt(
        &mut self,
        operation_id: &str,
        phase_id: &str,
        pci_name: &str,
        receipt: FirmwareOperation,
    ) -> bool {
        let Some(target) = self.reporting_target_mut(operation_id, phase_id, pci_name) else {
            return false;
        };
        if receipt.operation_id != operation_id || target.receipt.as_ref() == Some(&receipt) {
            return false;
        }
        target.receipt = Some(receipt);
        target.diagnostic = None;
        target.delivery_error_code = None;
        true
    }

    /// Record the helper that answered a correlated read without a receipt.
    /// During receipt-free initial observation, an answer may refresh
    /// `supervisor_instance_id`; no update can have been authorized in that
    /// phase. A later replacement without a receipt records a permanent
    /// conflict without replacing the saved identity. Other missing evidence
    /// records uncertainty without replacing a receipt. Malformed identities,
    /// unrelated results and answers after a permanent failure are ignored.
    /// The return value says whether the operation changed.
    pub fn accept_missing_receipt(
        &mut self,
        operation_id: &str,
        phase_id: &str,
        pci_name: &str,
        supervisor_instance_id: String,
    ) -> bool {
        let observing = matches!(self.phase, NicFirmwarePhase::ObservingSupervisor { .. });
        if !valid_token(&supervisor_instance_id) {
            return false;
        }
        let Some(target) = self.reporting_target_mut(operation_id, phase_id, pci_name) else {
            return false;
        };
        if target
            .delivery_error_code
            .is_some_and(NicFirmwareDeliveryErrorCode::requires_intervention)
        {
            return false;
        }
        if observing && target.receipt.is_none() {
            if target.supervisor_instance_id.as_ref() == Some(&supervisor_instance_id) {
                return false;
            }
            target.supervisor_instance_id = Some(supervisor_instance_id);
            target.diagnostic = None;
            target.delivery_error_code = None;
            return true;
        }
        let (diagnostic, code) = if target.receipt.is_some() {
            (
                "previously accepted firmware receipt is unavailable; observing without resubmitting",
                None,
            )
        } else if target.supervisor_instance_id.as_ref() != Some(&supervisor_instance_id) {
            (
                "firmware supervisor instance changed without a receipt; initial submission permission is not renewed",
                Some(NicFirmwareDeliveryErrorCode::Conflict),
            )
        } else {
            return false;
        };
        if target.diagnostic.as_deref() == Some(diagnostic) && target.delivery_error_code == code {
            return false;
        }
        target.diagnostic = Some(diagnostic.to_string());
        target.delivery_error_code = code;
        true
    }

    /// Retain a correlated delivery failure without replacing settled execution
    /// evidence. An unavailable answer cannot downgrade a retained permanent
    /// failure or its diagnostic. This diagnostic never authorizes another
    /// helper instance. The return value says whether the operation changed.
    pub fn accept_error(
        &mut self,
        operation_id: &str,
        phase_id: &str,
        pci_name: &str,
        code: NicFirmwareDeliveryErrorCode,
        diagnostic: String,
    ) -> bool {
        // The wire carries a nonempty diagnostic of at most 2048 bytes; anything
        // else is malformed and must not grow the stored operation.
        if diagnostic.is_empty() || diagnostic.len() > 2048 {
            return false;
        }
        let Some(target) = self.reporting_target_mut(operation_id, phase_id, pci_name) else {
            return false;
        };
        if code == NicFirmwareDeliveryErrorCode::Unavailable
            && target
                .delivery_error_code
                .is_some_and(NicFirmwareDeliveryErrorCode::requires_intervention)
        {
            return false;
        }
        if target.delivery_error_code == Some(code)
            && target.diagnostic.as_ref() == Some(&diagnostic)
        {
            return false;
        }
        target.diagnostic = Some(diagnostic);
        target.delivery_error_code = Some(code);
        true
    }

    /// Validate operation identity, card uniqueness, request inputs and the
    /// evidence each persisted phase requires. This does not qualify hardware
    /// or authorize production admission.
    pub fn validate(&self) -> Result<(), ConfigValidationError> {
        if !valid_token(&self.operation_id)
            || self.operation_id.starts_with("dpa-firmware:")
            || self.targets.is_empty()
        {
            return Err(ConfigValidationError::InvalidValue(
                "NIC firmware operation requires a valid identity and at least one target".into(),
            ));
        }
        if self
            .current_target_index()
            .is_some_and(|index| index >= self.targets.len())
        {
            return Err(ConfigValidationError::InvalidValue(
                "NIC firmware phase references a missing target".into(),
            ));
        }
        self.options.validate()?;
        for (index, target) in self.targets.iter().enumerate() {
            target.selector.clone().validate()?;
            if target
                .supervisor_instance_id
                .as_ref()
                .is_some_and(|token| !valid_token(token))
            {
                return Err(ConfigValidationError::InvalidValue(
                    "NIC firmware target has an invalid supervisor instance".into(),
                ));
            }
            if normalize_pci_address(&target.pci_name).as_deref() != Some(target.pci_name.as_str())
            {
                return Err(ConfigValidationError::InvalidValue(
                    "NIC firmware target requires a full lowercase PCI BDF".into(),
                ));
            }
            let normalized = NicFirmwareProfileConfig {
                entries: vec![target.resolution.entry.clone()],
            }
            .validate_and_normalize()?;
            if normalized.entries.as_slice() != std::slice::from_ref(&target.resolution.entry) {
                return Err(ConfigValidationError::InvalidValue(
                    "NIC firmware target requires a normalized firmware entry".into(),
                ));
            }
            if let NicFirmwareLockdownPolicy::Locked { mac_address, .. } = target.original_lockdown
            {
                NicFirmwareCardSelector::Mac(mac_address).validate()?;
                if matches!(target.selector, NicFirmwareCardSelector::Mac(selected) if selected != mac_address)
                {
                    return Err(ConfigValidationError::InvalidValue(
                        "NIC firmware lockdown context does not match the selected card".into(),
                    ));
                }
            }
            if self.targets[..index].iter().any(|previous| {
                previous.selector == target.selector || previous.pci_name == target.pci_name
            }) {
                return Err(ConfigValidationError::InvalidValue(
                    "NIC firmware targets must have distinct identities and PCI locators".into(),
                ));
            }
        }
        // A persisted phase must carry the evidence its earlier phases gathered.
        // Cards run one at a time, so a card's work starts only after every
        // earlier card completed. Firmware goes out only under a frozen helper
        // instance, unless the card already has a receipt to observe.
        if let NicFirmwarePhase::ObservingSupervisor { target_index }
        | NicFirmwarePhase::Unlocking { target_index }
        | NicFirmwarePhase::UpdatingFirmware { target_index } = self.phase
        {
            if self.targets[..target_index]
                .iter()
                .any(|target| !target.is_complete(&self.operation_id, &self.options))
            {
                return Err(ConfigValidationError::InvalidValue(
                    "NIC firmware card work requires every earlier card to complete".into(),
                ));
            }
            let target = &self.targets[target_index];
            if !matches!(self.phase, NicFirmwarePhase::ObservingSupervisor { .. })
                && target.supervisor_instance_id.is_none()
                && target.receipt.is_none()
            {
                return Err(ConfigValidationError::InvalidValue(
                    "NIC firmware submission requires a frozen supervisor instance or a receipt"
                        .into(),
                ));
            }
        }
        if matches!(self.phase, NicFirmwarePhase::Rebooting { .. })
            && !matches!(self.options.activation, NicFirmwareActivation::HostReboot)
        {
            return Err(ConfigValidationError::InvalidValue(
                "NIC firmware host reboot requires host reboot activation".into(),
            ));
        }
        if matches!(
            self.phase,
            NicFirmwarePhase::Rebooting { .. }
                | NicFirmwarePhase::Reobserving { .. }
                | NicFirmwarePhase::RestoringLockdown { failure: None, .. }
        ) && self
            .targets
            .iter()
            .any(|target| !target.is_complete(&self.operation_id, &self.options))
        {
            return Err(ConfigValidationError::InvalidValue(
                "NIC firmware activation and success require evidence for every requested phase"
                    .into(),
            ));
        }
        if matches!(
            self.phase,
            NicFirmwarePhase::RestoringLockdown { .. } | NicFirmwarePhase::Failed { .. }
        ) && self.targets.iter().any(|target| {
            target.receipt.is_some() && !target.can_restore_lockdown(&self.operation_id)
        }) {
            return Err(ConfigValidationError::InvalidValue(
                "NIC firmware lockdown cannot be restored while execution effects remain uncertain"
                    .into(),
            ));
        }
        Ok(())
    }
}

impl NicFirmwarePurpose {
    /// Check the attached instance and its deletion status before delivery or
    /// continuation. General instance configuration edits preserve ownership.
    /// Cleanup may outlive its deleted owner, but cannot attach to a replacement.
    pub fn matches_owner(&self, owner: Option<(InstanceId, bool)>) -> bool {
        match (self, owner) {
            (Self::Baseline { .. } | Self::RestoreBaseline { .. }, None) => true,
            (Self::Allocation { instance_id }, Some((current_id, deleted))) => {
                *instance_id == current_id && !deleted
            }
            (Self::RestoreBaseline { instance_id, .. }, Some((current_id, deleted))) => {
                *instance_id == current_id && deleted
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for NicFirmwarePhase {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ObservingSupervisor { .. } => "ObservingSupervisor",
            Self::Unlocking { .. } => "Unlocking",
            Self::UpdatingFirmware { .. } => "UpdatingFirmware",
            Self::Rebooting { .. } => "Rebooting",
            Self::Reobserving { .. } => "Reobserving",
            Self::RestoringLockdown { .. } => "RestoringLockdown",
            Self::Failed { .. } => "Failed",
        })
    }
}

impl NicFirmwareTarget {
    /// Whether this card's execution has settled safely enough to restore its
    /// lockdown policy: a completed receipt, or a failure or cancellation
    /// before configuration or burn with no reported mutation. A terminal label
    /// alone does not settle uncertain effects. A missing receipt returns
    /// false; callers may separately know that delivery never reached
    /// firmware submission.
    pub fn can_restore_lockdown(&self, operation_id: &str) -> bool {
        self.receipt.as_ref().is_some_and(|receipt| {
            receipt.operation_id == operation_id
                && match receipt.state {
                    FirmwareOperationState::Complete => true,
                    FirmwareOperationState::Failed | FirmwareOperationState::Canceled => {
                        matches!(
                            receipt.phase,
                            None | Some(
                                FirmwareOperationPhase::Inspect | FirmwareOperationPhase::Prepare
                            )
                        ) && !receipt.report.flashed
                            && receipt.report.reset != Some(true)
                            && receipt.report.verified_image != Some(true)
                            && receipt.report.verified_version != Some(true)
                    }
                    _ => false,
                }
        })
    }

    /// A correlated Failed or Canceled receipt in the pre-mutation phases
    /// distinguishes a known non-write from an uncertain submission.
    pub fn confirms_no_firmware_write(&self, operation_id: &str) -> bool {
        self.receipt.as_ref().is_some_and(|r| {
            matches!(
                r.state,
                FirmwareOperationState::Failed | FirmwareOperationState::Canceled
            )
        }) && self.can_restore_lockdown(operation_id)
    }

    /// Whether this card's receipt proves a completed burn of its exact
    /// requested version, with successful evidence for exactly the phases
    /// `options` requested. Missing required evidence cannot be repaired by
    /// later inventory.
    pub fn is_complete(&self, operation_id: &str, options: &NicFirmwareExecutionOptions) -> bool {
        let version = self.resolution.entry.firmware.version.as_str();
        let reset = matches!(options.activation, NicFirmwareActivation::CardReset { .. });
        self.receipt.as_ref().is_some_and(|receipt| {
            receipt.operation_id == operation_id
                && receipt.is_complete()
                && receipt.report.flashed
                && receipt.report.expected_version.as_deref() == Some(version)
                && receipt.report.reset == reset.then_some(true)
                && receipt.report.verified_image == options.verify_image.then_some(true)
                && receipt.report.verified_version == options.verify_version.then_some(true)
                && (!options.verify_version
                    || receipt.report.observed_version.as_deref() == Some(version))
        })
    }
}

/// Matches the supervisor's token syntax: 1..=256 printable nonspace ASCII bytes.
fn valid_token(value: &str) -> bool {
    (1..=256).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Whether supervisor execution has stopped, so no later report can change the
/// receipt. `Interrupted` and `ManualIntervention` count as stopped: neither
/// permits completion or lockdown restoration, so the first one stored stands.
fn is_terminal(state: FirmwareOperationState) -> bool {
    match state {
        FirmwareOperationState::Accepted
        | FirmwareOperationState::Running
        | FirmwareOperationState::CancelRequested => false,
        FirmwareOperationState::Complete
        | FirmwareOperationState::Canceled
        | FirmwareOperationState::Interrupted
        | FirmwareOperationState::ManualIntervention
        | FirmwareOperationState::Failed => true,
    }
}
