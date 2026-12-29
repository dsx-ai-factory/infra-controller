// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use carbide_libmlx_model::device::info::MlxDeviceInfo;
use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
use chrono::{DateTime, Utc};
use model::instance::snapshot::InstanceSnapshot;
use model::machine::HostMachine;
use model::machine::nic_firmware::baseline::{
    NicFirmwareBaseline, VerifiedNicFirmware, observed_identity, usable_mac,
};
use model::machine::nic_firmware::initial::{
    InitialNicFirmwareStage, NicFirmwarePreparation, NicFirmwarePreparationTarget,
    NicFirmwareQualificationError,
};
use model::machine::nic_firmware::{
    NicFirmwareBaselineContinuation, NicFirmwareExecutionOptions, NicFirmwareLockdownPolicy,
    NicFirmwareLockdownStatus, NicFirmwareOperation, NicFirmwarePhase, NicFirmwarePurpose,
    NicFirmwareTarget,
};
use model::machine::status::{MlxDeviceObservation, managed_dpu_machine_ids};
use model::nic_firmware::NicFirmwareCardSelector;

use super::{Plan, SelectedCard, allocation_plan, physical_card, plan};
use crate::credential_rotation::{CredentialRotationType, device_rotation_operation_state};
use crate::db_read::AsDbReader;
use crate::{DatabaseError, DatabaseResult};

/// The controller can finish a read-only check immediately. The update manager
/// admits proposed NIC writes, including those on a host reserved by a DPU start.
pub enum Check {
    /// More inventory, lockdown evidence or hardware recovery is required.
    Waiting,
    /// Selection, credentials, platform policy, Scout capability or an earlier
    /// operation's pending lockdown restoration prevents a write.
    /// A combined idle check may return to Pending if it has no readiness obligation.
    PolicyBlocked,
    /// Every selected card is current. Baseline preparation can save these approvals.
    /// An allocation can proceed without changing the provider's approvals.
    Current(Vec<VerifiedNicFirmware>),
    /// The manager must recheck the proposed operation before it can run.
    Update {
        /// Baseline approvals for cards already running their requested firmware.
        /// Empty for an allocation, whose operation saves them in `current_cards` for handoff.
        current: Vec<VerifiedNicFirmware>,
        /// Proposed work the manager has yet to admit and save.
        operation: Box<NicFirmwareOperation>,
    },
}

type QualifiedOptions = Result<Option<NicFirmwareExecutionOptions>, NicFirmwareQualificationError>;

#[derive(Clone, Copy)]
enum Preparation<'a> {
    Baseline,
    Allocation(&'a InstanceSnapshot),
}

/// Recheck the candidate and update its pending inventory, targets and diagnostic
/// in memory. This helper does not acquire locks, write the database or touch hardware.
/// A caller that persists the result must first lock and reload the host and its
/// dependencies, then assess and save its decision in that same transaction.
///
/// Each database operation borrows from the supplied [`AsDbReader`]. This starts no
/// transaction, and pool-backed reads do not share a snapshot.
///
/// `qualify` checks site policy for all selected cards and the subset needing a
/// write. It returns common execution options for those writes, or `None` when
/// no write is needed. Missing platform identity waits for discovery. A policy
/// rejection saves its diagnostic and returns [`Check::PolicyBlocked`].
/// The first SiteCache write in a combined DPU maintenance window needs a physical
/// Scout that advertised support after the last reboot and within `scout_timeout`.
pub async fn assess<DB: AsDbReader>(
    db: &mut DB,
    host: &HostMachine,
    pending: &mut NicFirmwarePreparation,
    delivery: FirmwareDeliveryMode,
    scout_timeout: chrono::TimeDelta,
    qualify: impl FnOnce(&[SelectedCard], &[NicFirmwarePreparationTarget]) -> QualifiedOptions,
) -> DatabaseResult<Check> {
    assess_preparation(
        db,
        host,
        pending,
        Preparation::Baseline,
        delivery,
        scout_timeout,
        qualify,
    )
    .await
}

/// Check an enrolled allocation against the instance's frozen selections using the
/// same inventory, hardware and lockdown preflight as baseline preparation. The caller
/// must lock and reload both the instance owner and the host before saving the result.
/// `Check::Current` describes tenant firmware and must not replace release approvals.
/// A SiteCache write needs physical Scout capability reported within `scout_timeout`.
pub async fn assess_allocation<DB: AsDbReader>(
    db: &mut DB,
    host: &HostMachine,
    pending: &mut NicFirmwarePreparation,
    instance: &InstanceSnapshot,
    delivery: FirmwareDeliveryMode,
    scout_timeout: chrono::TimeDelta,
    qualify: impl FnOnce(&[SelectedCard], &[NicFirmwarePreparationTarget]) -> QualifiedOptions,
) -> DatabaseResult<Check> {
    assess_preparation(
        db,
        host,
        pending,
        Preparation::Allocation(instance),
        delivery,
        scout_timeout,
        qualify,
    )
    .await
}

async fn assess_preparation<DB: AsDbReader>(
    db: &mut DB,
    host: &HostMachine,
    pending: &mut NicFirmwarePreparation,
    preparation: Preparation<'_>,
    delivery: FirmwareDeliveryMode,
    scout_timeout: chrono::TimeDelta,
    qualify: impl FnOnce(&[SelectedCard], &[NicFirmwarePreparationTarget]) -> QualifiedOptions,
) -> DatabaseResult<Check> {
    let dispatch = host.status.hardware_dispatch.as_ref();
    let token = dispatch.map(|command| command.token);
    if pending.observed_dispatch != token {
        pending.observed_dispatch = token;
        pending.targets.clear();
        pending.diagnostic = None;
    }
    let report = pending.current_inventory(&host.status);
    let received_at = report.and_then(|r| r.received_at);
    if received_at != pending.preflight_inventory_received_at {
        pending.targets.clear();
        pending.preflight_inventory_received_at = received_at;
        if received_at.is_some() {
            pending.diagnostic = None;
        }
    }
    let selected = match preparation {
        Preparation::Baseline => plan(db.as_db_reader(), host, report).await?,
        Preparation::Allocation(instance) => match &instance.nic_firmware_snapshot {
            Some(snapshot)
                if snapshot.check_before_handoff
                    && instance.machine_id == host.id
                    && instance.deleted.is_none() =>
            {
                allocation_plan(host, report, snapshot)
            }
            _ => Plan::InvalidSelection(
                "host has no live instance enrolled for NIC firmware preparation".into(),
            ),
        },
    };
    let cards = match selected {
        Plan::Selected(cards) => cards,
        Plan::InvalidSelection(reason) => {
            pending.targets.clear();
            pending.diagnostic = Some(reason);
            return Ok(Check::PolicyBlocked);
        }
        Plan::NeedInventory(reason) => {
            // Preserve the specific reason for the last rejected collection until
            // Scout supplies a newer one.
            if report.is_none()
                && pending.retry_inventory_after.is_some()
                && pending.diagnostic.is_some()
            {
                return Ok(Check::Waiting);
            }
            return Ok(wait(pending, reason, report.map(|r| r.observed_at)));
        }
    };
    let (baseline, first_write_pending) =
        super::checking_baseline(db.as_db_reader(), host.id).await?;
    // Only the cards promised by this initial lifecycle remain due after a
    // policy edit. Other historical write markers belong to their own lifecycle.
    let committed = match (preparation, &baseline.initial_preparation) {
        (
            Preparation::Baseline,
            Some(
                InitialNicFirmwareStage::Requalifying { cards, .. }
                | InitialNicFirmwareStage::Checked { cards },
            ),
        ) => cards.as_slice(),
        _ => &[],
    };
    let retained: Vec<_> = committed
        .iter()
        .filter(|id| {
            !report.is_some_and(|r| {
                cards.iter().any(|card| {
                    let device = &r.devices[card.device_index];
                    id.matches(device)
                        || (!r.devices.iter().any(|other| id.matches(other))
                            && baseline
                                .cards
                                .iter()
                                .any(|old| &old.identity == *id && old.matches_hardware(device)))
                })
            })
        })
        .cloned()
        .collect();
    let retained_current = if retained.is_empty() {
        Vec::new()
    } else if let Some(current) =
        report.and_then(|_| recheck_qualified_cards(host, &baseline, &retained))
    {
        current
    } else {
        return Ok(wait(
            pending,
            "waiting for fresh inventory of the previously qualified NICs",
            report.map(|r| r.observed_at),
        ));
    };
    if cards.is_empty() {
        return Ok(Check::Current(retained_current));
    }
    if dispatch.is_some_and(|d| d.is_pending())
        || host.reset_requested.is_some()
        // The existing restart verifier can still issue a retry while this is false.
        || host
            .status
            .last_reboot_requested
            .is_some_and(|request| request.restart_verified == Some(false))
        || host.decommission_requested
        || host
            .host_reprovision_requested
            .as_ref()
            .is_some_and(|r| r.started_at.is_some())
    {
        return Ok(wait(
            pending,
            "waiting for other host hardware work to finish",
            None,
        ));
    }
    // A queued reprovision can run after preparation. A started reprovision
    // or pending restart verification can still cause an attached DPU reset.
    let query = "SELECT EXISTS (SELECT 1 FROM machine_interfaces i JOIN machines d ON d.id=i.attached_dpu_machine_id
         WHERE i.machine_id=$1 AND i.interface_type != 'Bmc'
           AND (d.reprovisioning_requested->>'started_at' IS NOT NULL
                OR d.last_reboot_requested->>'restart_verified' = 'false'))";
    if sqlx::query_scalar::<_, bool>(query)
        .bind(host.id)
        .fetch_one(db.as_db_reader())
        .await
        .map_err(|e| DatabaseError::query(query, e))?
    {
        return Ok(wait(
            pending,
            "waiting for attached DPU reprovisioning or restart verification to finish",
            None,
        ));
    }
    let (Some(report), Some(received_at)) = (report, received_at) else {
        return Ok(wait(
            pending,
            "waiting for inventory of previously changed NICs",
            None,
        ));
    };
    let devices = &report.devices;
    let CardEvidence {
        mut current,
        changes,
    } = card_evidence(&cards, &baseline, report, received_at, &pending.targets);
    current.extend(retained_current);
    let options = match qualify(&cards, &changes) {
        Ok(options) => options,
        Err(reason) => {
            pending.targets.clear();
            pending.diagnostic = Some(reason.to_string());
            return Ok(match reason {
                NicFirmwareQualificationError::MissingDmi => Check::Waiting,
                NicFirmwareQualificationError::Policy(_) => Check::PolicyBlocked,
            });
        }
    };
    if changes.is_empty() {
        return Ok(Check::Current(current));
    }
    if matches!(preparation, Preparation::Allocation(_)) && baseline.restoring.is_some() {
        pending.targets.clear();
        pending.diagnostic = Some(
            "another NIC firmware operation still owns verification before lockdown restoration"
                .into(),
        );
        return Ok(Check::PolicyBlocked);
    }
    if delivery == FirmwareDeliveryMode::SiteCache
        && (first_write_pending || matches!(preparation, Preparation::Allocation(_)))
    {
        if scout_timeout <= chrono::TimeDelta::zero() {
            // No poll can meet this cutoff. The unsubmitted window may yield.
            pending.targets.clear();
            pending.diagnostic =
                Some("SiteCache admission requires a positive Scout reporting timeout".into());
            return Ok(Check::PolicyBlocked);
        }
        match super::checking_site_cache_support(
            db.as_db_reader(),
            host.id,
            pending.inventory_not_before(&host.status),
            scout_timeout,
        )
        .await?
        {
            Some(true) => {}
            Some(false) => {
                pending.targets.clear();
                pending.diagnostic =
                    Some("physical Scout does not support NIC firmware SiteCache delivery".into());
                return Ok(Check::PolicyBlocked);
            }
            None => {
                if pending.targets != changes {
                    pending.targets.clear();
                }
                // The download capability is independent of a read-only lockdown
                // query. Keep its revision while a matching reply is in flight.
                if pending.targets.iter().all(|t| t.lockdown.is_some()) {
                    pending.diagnostic =
                        Some("waiting for a current physical Scout SiteCache advertisement".into());
                }
                return Ok(Check::Waiting);
            }
        }
    }
    // A verified update can retain an older writer's evidence. Another
    // identical flash cannot resolve that history, so keep the obligation visible.
    if matches!(preparation, Preparation::Baseline)
        && let Some(InitialNicFirmwareStage::Requalifying { submitted, .. }) =
            &baseline.initial_preparation
        && cards.iter().any(|card| {
            let device = &devices[card.device_index];
            card.versions_match
                && baseline.cards.iter().any(|approved| {
                    approved.matches_hardware(device)
                        && submitted.contains(&approved.selector)
                        && approved.firmware == card.resolution.entry.firmware
                        && approved.image.sha256 == card.resolution.entry.image.sha256
                })
                && baseline
                    .writes
                    .iter()
                    .any(|write| write.affects_observed(device, &card.resolution.entry.firmware))
        })
    {
        return Ok(wait(
            pending,
            "verified NIC firmware still has unresolved write evidence; reconciliation is required",
            None,
        ));
    }
    let Some(options) = options else {
        return Ok(wait(
            pending,
            "no execution options for the selected NIC updates",
            None,
        ));
    };
    if pending.targets != changes {
        pending.targets = changes;
        pending.diagnostic = None;
    }
    let mut targets = Vec::with_capacity(pending.targets.len());
    for change in &pending.targets {
        let original_lockdown = match change.lockdown {
            Some(NicFirmwareLockdownStatus::Unlocked) => NicFirmwareLockdownPolicy::Unlocked,
            Some(NicFirmwareLockdownStatus::Locked) => {
                let index = change
                    .selector
                    .device_index(devices)
                    .map_err(model::ConfigValidationError::from)?;
                let Some(mac_address) = usable_mac(&devices[index]) else {
                    return Ok(wait(
                        pending,
                        "waiting for the locked NIC's base MAC",
                        Some(report.observed_at),
                    ));
                };
                let key = device_rotation_operation_state(
                    db.as_db_reader(),
                    CredentialRotationType::LockdownIkm,
                    mac_address,
                )
                .await?;
                if key
                    .as_ref()
                    .is_some_and(|key| key.rotating_to_version.is_some())
                {
                    pending.diagnostic =
                        Some("waiting for a settled NIC lockdown key version".into());
                    return Ok(Check::Waiting);
                }
                let Some(ikm_version) =
                    key.and_then(|key| u32::try_from(key.current_version?).ok())
                else {
                    pending.diagnostic =
                        Some("locked NIC has no enrolled lockdown key version".into());
                    return Ok(Check::PolicyBlocked);
                };
                NicFirmwareLockdownPolicy::Locked {
                    mac_address,
                    ikm_version,
                }
            }
            None => {
                pending
                    .diagnostic
                    .get_or_insert_with(|| "waiting for NIC lockdown status".into());
                return Ok(Check::Waiting);
            }
        };
        targets.push(NicFirmwareTarget {
            selector: change.selector.clone(),
            pci_name: change.pci_name.clone(),
            resolution: change.resolution.clone(),
            original_lockdown,
            supervisor_instance_id: None,
            first_handout_pending: false,
            receipt: None,
            diagnostic: None,
            delivery_error_code: None,
        });
    }
    let operation = NicFirmwareOperation {
        operation_id: format!("nic-{}-{}", host.id, host.state.version),
        purpose: match preparation {
            Preparation::Baseline => NicFirmwarePurpose::Baseline {
                continuation: NicFirmwareBaselineContinuation::InitialPreparation {
                    skip_reboot_wait: true,
                },
            },
            Preparation::Allocation(instance) => NicFirmwarePurpose::Allocation {
                instance_id: instance.id,
                current_cards: Some(std::mem::take(&mut current)),
            },
        },
        targets,
        options,
        delivery_mode: delivery,
        phase: NicFirmwarePhase::ObservingSupervisor { target_index: 0 },
        lockdown: Default::default(),
    };
    if let Err(error) = operation.validate() {
        pending.targets.clear();
        pending.diagnostic = Some(error.to_string());
        return Ok(Check::PolicyBlocked);
    }
    pending.diagnostic = None;
    Ok(Check::Update {
        current,
        operation: Box::new(operation),
    })
}

/// Recheck the physical cards promised by this preparation, even
/// if the live site policy has changed. Neither a previous boot's collection
/// nor an outstanding write can confirm their installed and running firmware.
/// Return `None` if any card cannot be confirmed. On success, return the approvals
/// that can safely refresh their identity and observation times without changing
/// another historical identity's policy or image; not every card needs a new record.
///
/// # Arguments
/// * `host` - Host inventory and hardware-work freshness barriers.
/// * `baseline` - Saved approvals and outstanding writes.
/// * `identities` - Cards still required by the initial firmware workflow.
pub fn recheck_qualified_cards(
    host: &HostMachine,
    baseline: &NicFirmwareBaseline,
    identities: &[NicFirmwareCardSelector],
) -> Option<Vec<VerifiedNicFirmware>> {
    if identities.is_empty() {
        return Some(Vec::new());
    }
    let (report, received_at) = current_inventory(host)?;
    let mut refreshed = Vec::new();
    for id in identities {
        // A formerly reported GUID can be absent from the next collection.
        // Only that absence permits MAC fallback; a reported card rejected by
        // the PCI or DPU checks must keep the host waiting.
        let card = host_card(host, report, id).or_else(|| {
            if report.devices.iter().any(|device| id.matches(device)) {
                return None;
            }
            let original = baseline.cards.iter().find(|c| &c.identity == id)?;
            let card = host_card(
                host,
                report,
                &NicFirmwareCardSelector::Mac(original.base_mac?),
            )?;
            original.matches_hardware(card.0).then_some(card)
        });
        let (device, selector, _) = card?;
        let mut approvals = applicable_approvals(baseline, device, &selector).peekable();
        let &first = approvals.peek()?;
        let confirmed = !baseline
            .writes
            .iter()
            .any(|w| w.affects_observed(device, &first.firmware))
            && approvals.all(|approval| {
                approval.image.sha256 == first.image.sha256
                    && received_at >= approval.received_at
                    && report.observed_at >= approval.observed_at
                    && !baseline.writes.iter().any(|w| w.affects_approval(approval))
                    && device.fw_version_current.as_ref() == Some(&approval.firmware.version)
                    && device.fw_version_running.as_ref() == Some(&approval.firmware.version)
            });
        if !confirmed {
            return None;
        }
        let identity = observed_identity(id, &report.devices);
        // MAC-only evidence can still qualify the saved card under the existing
        // fallback rule. It cannot move a different identity's policy or image.
        if identity != first.identity && !matches!(selector, NicFirmwareCardSelector::Guid(_)) {
            continue;
        }
        refreshed.push(VerifiedNicFirmware {
            identity,
            base_mac: usable_mac(device).or(first.base_mac),
            observed_at: report.observed_at,
            received_at,
            ..first.clone()
        });
    }
    Some(refreshed)
}

/// Confirm fresh inventory still identifies the frozen card, PCI function,
/// part number and PSID without a reported managed-DPU conflict. A locked card
/// must also retain its saved base MAC. This checks reported topology, not the
/// physical reset scope or current key version; profile edits cannot retarget it.
pub fn target_still_owned(host: &HostMachine, target: &NicFirmwareTarget) -> bool {
    let Some((report, _)) = current_inventory(host) else {
        return false;
    };
    let Some((device, _, pci)) = host_card(host, report, &target.selector) else {
        return false;
    };
    let fw = &target.resolution.entry.firmware;
    pci == target.pci_name
        && device.part_number.as_ref() == Some(&fw.part_number)
        && device.psid.as_ref() == Some(&fw.psid)
        && match &target.original_lockdown {
            NicFirmwareLockdownPolicy::Unlocked => true,
            NicFirmwareLockdownPolicy::Locked { mac_address, .. } => {
                device.base_mac.as_ref() == Some(mac_address)
            }
        }
}

/// Return whether current inventory and site policy identify a NIC write worth
/// reserving with DPU maintenance. Admission repeats the check after reboot.
///
/// # Arguments
/// * `db` - Reader in the reservation transaction that locked the host and its DPUs.
/// * `host` - Host reloaded under those locks.
/// * `baseline` - Saved approvals and outstanding writes for this host.
/// * `qualified` - Returns true when the selected cards and proposed writes meet site policy.
pub async fn needs_post_dpu_check(
    db: impl crate::db_read::DbReader<'_>,
    host: &HostMachine,
    baseline: &NicFirmwareBaseline,
    qualified: impl FnOnce(&[SelectedCard], &[NicFirmwarePreparationTarget]) -> bool,
) -> DatabaseResult<bool> {
    let Some((report, received_at)) = current_inventory(host) else {
        return Ok(false);
    };
    let Plan::Selected(cards) = plan(db, host, Some(report)).await? else {
        return Ok(false);
    };
    let changes = card_evidence(&cards, baseline, report, received_at, &[]).changes;
    Ok(!changes.is_empty() && qualified(&cards, &changes))
}

/// Inventory collected and received after the latest reboot or hardware dispatch.
pub fn current_inventory(host: &HostMachine) -> Option<(&MlxDeviceObservation, DateTime<Utc>)> {
    let report = host.status.mlx_device_observation.as_ref()?;
    let received_at = report.received_at?;
    let before = |time| report.observed_at <= time || received_at <= time;
    if host.status.last_reboot_time.is_some_and(before)
        || host
            .status
            .hardware_dispatch
            .as_ref()
            .is_some_and(|d| d.settled_at.is_none_or(before))
    {
        return None;
    }
    Some((report, received_at))
}

fn host_card<'a>(
    host: &HostMachine,
    report: &'a MlxDeviceObservation,
    id: &NicFirmwareCardSelector,
) -> Option<(&'a MlxDeviceInfo, NicFirmwareCardSelector, String)> {
    let index = id.device_index(&report.devices).ok()?;
    let device = &report.devices[index];
    if !managed_dpu_machine_ids(device.base_mac, &host.status.interfaces).is_empty() {
        return None;
    }
    let (selector, pci) = physical_card(host, &report.devices, index).ok()?;
    Some((device, selector, pci))
}

struct CardEvidence {
    current: Vec<VerifiedNicFirmware>,
    changes: Vec<NicFirmwarePreparationTarget>,
}

/// Identify cards that need a write after comparing both live inventory and
/// Core's saved image. Reuse lockdown readbacks only for identical candidates.
fn card_evidence(
    cards: &[SelectedCard],
    baseline: &NicFirmwareBaseline,
    report: &MlxDeviceObservation,
    received_at: DateTime<Utc>,
    previous: &[NicFirmwarePreparationTarget],
) -> CardEvidence {
    let devices = &report.devices;
    let mut current = Vec::new();
    let mut changes = Vec::new();
    for card in cards {
        let device = &devices[card.device_index];
        if firmware_is_current(card, device, baseline) {
            current.push(VerifiedNicFirmware {
                identity: card.selector.clone(),
                selector: card.selector.clone(),
                base_mac: usable_mac(device),
                device_type: device.device_type.clone(),
                profile_id: card.resolution.profile_id.clone(),
                profile_version: card.resolution.profile_version,
                firmware: card.resolution.entry.firmware.clone(),
                image: card.resolution.entry.image.clone(),
                observed_at: report.observed_at,
                received_at,
            });
        } else {
            // A changed profile version, physical card, or PCI address must get
            // its own status reply. A different inventory receipt dropped all
            // previous replies above, including when a card's base MAC changed.
            let lockdown = previous
                .iter()
                .find(|old| {
                    old.selector == card.selector
                        && old.pci_name == card.pci_name
                        && old.resolution == card.resolution
                })
                .and_then(|old| old.lockdown);
            changes.push(NicFirmwarePreparationTarget {
                selector: card.selector.clone(),
                pci_name: card.pci_name.clone(),
                resolution: card.resolution.clone(),
                lockdown,
            });
        }
    }
    CardEvidence { current, changes }
}

/// A MAC-only NIC can have historical GUIDs. Once its current selector has
/// its own verified image, other cards' saved images and writes stay with them.
pub(super) fn applicable_approvals<'a>(
    baseline: &'a NicFirmwareBaseline,
    device: &'a MlxDeviceInfo,
    selector: &'a NicFirmwareCardSelector,
) -> impl Iterator<Item = &'a VerifiedNicFirmware> {
    let matching = baseline.cards.iter().filter(move |c| {
        c.matches_hardware(device)
            && device.part_number.as_ref() == Some(&c.firmware.part_number)
            && device.psid.as_ref() == Some(&c.firmware.psid)
    });
    let has_exact_approval = matching.clone().any(|c| &c.identity == selector);
    matching.filter(move |c| !has_exact_approval || &c.identity == selector)
}

/// Displayed versions alone cannot distinguish different image bytes, or show
/// which writer last changed a card after its verification.
/// On first discovery, matching installed and running versions suffice when
/// Core has no saved image or possible write for the card.
pub(super) fn firmware_is_current(
    card: &SelectedCard,
    device: &MlxDeviceInfo,
    baseline: &NicFirmwareBaseline,
) -> bool {
    card.versions_match
        && !baseline
            .writes
            .iter()
            .any(|w| w.affects_observed(device, &card.resolution.entry.firmware))
        && applicable_approvals(baseline, device, &card.selector).all(|old| {
            old.image.sha256 == card.resolution.entry.image.sha256
                && !baseline.writes.iter().any(|w| w.affects_approval(old))
        })
}

/// Discard targets whose selection or inventory must be checked again. Waits for
/// an existing target's lockdown status or key version retain those targets instead.
fn wait(
    pending: &mut NicFirmwarePreparation,
    reason: impl Into<String>,
    retry_after: Option<DateTime<Utc>>,
) -> Check {
    pending.targets.clear();
    if let Some(stamp) = retry_after {
        pending.retry_inventory_after = Some(stamp);
    }
    pending.diagnostic = Some(reason.into());
    Check::Waiting
}

#[cfg(test)]
mod tests {
    use model::test_support::nic_firmware as fixtures;

    use super::*;

    /// Two images can report the same version. An equal version also survives
    /// a write by another firmware flow, which cannot reapprove the old bytes.
    #[test]
    fn displayed_version_does_not_override_saved_image_or_a_later_write() {
        let approval = fixtures::verified_card("physical-card", "ConnectX-7");
        let target = fixtures::target();
        let selected = SelectedCard {
            selector: approval.identity.clone(),
            pci_name: target.pci_name.clone(),
            resolution: target.resolution,
            device_index: 0,
            versions_match: true,
        };
        let device = serde_json::from_value(serde_json::json!({
            "pci_name": target.pci_name, "device_type": "ConnectX-7", "base_guid": "physical-card",
            "part_number": approval.firmware.part_number, "psid": approval.firmware.psid
        }))
        .unwrap();
        let is_current =
            |baseline: &NicFirmwareBaseline| firmware_is_current(&selected, &device, baseline);
        let mut baseline = NicFirmwareBaseline::default();
        baseline.remember_current([approval]);
        assert!(is_current(&baseline));
        baseline.cards[0].image.sha256 = "cd".repeat(32);
        assert!(!is_current(&baseline));
        baseline.cards[0].image.sha256 = selected.resolution.entry.image.sha256.clone();
        // Another part sharing this selector cannot accept the approved image's write.
        let mut other = selected.resolution.entry.firmware.clone();
        other.psid.push_str("-other");
        baseline.record_submission("different-part", &selected.selector, &other, &[]);
        assert!(is_current(&baseline));
        baseline.record_cx7_write();
        assert!(!is_current(&baseline));
    }

    /// A NIC identified by MAC can use agreeing history or a freshly confirmed
    /// image of its own. Neither case requires assigning a historical GUID to it.
    #[test]
    fn fresh_mac_only_inventory_can_reconfirm_a_previously_reported_guid() {
        let mut prior = fixtures::verified_card("original", "ConnectX-7");
        let mac = "02:00:00:00:00:01".parse().unwrap();
        prior.base_mac = Some(mac);
        let target = fixtures::target();
        let selected = SelectedCard {
            selector: NicFirmwareCardSelector::Mac(mac),
            pci_name: target.pci_name.clone(),
            resolution: target.resolution,
            device_index: 0,
            versions_match: true,
        };
        let device = serde_json::from_value(serde_json::json!({
            "pci_name": target.pci_name, "base_mac": mac, "device_type": "ConnectX-7",
            "part_number": prior.firmware.part_number, "psid": prior.firmware.psid,
            "fw_version_current": prior.firmware.version, "fw_version_running": prior.firmware.version
        })).unwrap();
        let now = Utc::now();
        let mut host: HostMachine = model::test_support::machine_snapshot::host_machine().into();
        host.status.interfaces.clear();
        host.status.last_reboot_time = None;
        host.status.hardware_dispatch = None;
        host.status.mlx_device_observation = Some(MlxDeviceObservation {
            observed_at: now,
            received_at: Some(now),
            devices: vec![device],
        });
        let mut baseline = NicFirmwareBaseline::default();
        let mut second = prior.clone();
        second.identity = NicFirmwareCardSelector::Guid("another".into());
        second.selector = second.identity.clone();
        baseline.remember_current([prior.clone(), second]);
        let ids = std::slice::from_ref(&prior.identity);
        assert_eq!(
            recheck_qualified_cards(&host, &baseline, ids),
            Some(vec![VerifiedNicFirmware {
                observed_at: now,
                received_at: now,
                ..prior.clone()
            }]),
            "a fresh MAC-only report must preserve the known GUID and approved image"
        );

        // The GUID is still reported, but its new MAC belongs to a DPU.
        // A host NIC at the saved MAC cannot override that ownership rejection.
        let mut dpu_host = host.clone();
        let mut dpu = host.status.mlx_device_observation.as_ref().unwrap().devices[0].clone();
        dpu.base_guid = Some("original".into());
        dpu.base_mac = Some("02:00:00:00:00:02".parse().unwrap());
        dpu.pci_name = "0000:02:00.0".into();
        let mut attachment =
            model::machine::MachineInterfaceSnapshot::mock_with_mac(dpu.base_mac.unwrap());
        attachment.attached_dpu_machine_id =
            Some(model::test_support::machine_snapshot::dpu_machine_id(0));
        dpu_host.status.interfaces.push(attachment);
        dpu_host
            .status
            .mlx_device_observation
            .as_mut()
            .unwrap()
            .devices
            .push(dpu);
        let dpu_report = dpu_host.status.mlx_device_observation.as_ref().unwrap();
        assert!(host_card(&dpu_host, dpu_report, &selected.selector).is_some());
        assert!(recheck_qualified_cards(&dpu_host, &baseline, ids).is_none());

        let report = host.status.mlx_device_observation.as_ref().unwrap();
        let live = std::slice::from_ref(&selected);
        let evidence = card_evidence(live, &baseline, report, now, &[]);
        assert_eq!(evidence.current[0].identity, selected.selector);
        // A possible write to either GUID makes its saved approval unreliable.
        baseline.record_submission("old-write", &prior.identity, &prior.firmware, &[]);
        assert!(recheck_qualified_cards(&host, &baseline, ids).is_none());
        baseline.confirm_no_write("old-write", &prior.identity);

        // Differing digests with the same displayed version require an update.
        baseline.cards[1].image.sha256 = "cd".repeat(32);
        assert!(recheck_qualified_cards(&host, &baseline, ids).is_none());
        assert_eq!(
            card_evidence(live, &baseline, report, now, &[])
                .changes
                .len(),
            1
        );
        // The verified update settles the live MAC, leaving its historical GUIDs
        // available for their own later checks without causing another flash here.
        baseline.record_submission(
            "update",
            &selected.selector,
            &prior.firmware,
            &report.devices,
        );
        baseline.restoring = Some(
            model::machine::nic_firmware::baseline::NicFirmwareVerification {
                operation_id: "update".into(),
                cards: evidence.current,
                ambiguous_macs: Vec::new(),
            },
        );
        assert!(baseline.finish("update", 1, &report.devices));
        assert!(
            card_evidence(live, &baseline, report, now, &[])
                .changes
                .is_empty()
        );
        assert_eq!(
            recheck_qualified_cards(&host, &baseline, ids),
            Some(Vec::new()),
            "MAC fallback can qualify the card without rewriting another identity's history"
        );

        // Positive conflicting hardware must never borrow the original GUID's approval.
        host.status.mlx_device_observation.as_mut().unwrap().devices[0].base_guid =
            Some("replacement".into());
        assert!(recheck_qualified_cards(&host, &baseline, ids).is_none());
        host.status.mlx_device_observation.as_mut().unwrap().devices[0].base_guid = None;
        // The legacy script can also invalidate the freshly verified MAC target.
        baseline.record_cx7_write();
        assert!(recheck_qualified_cards(&host, &baseline, ids).is_none());
    }
}
