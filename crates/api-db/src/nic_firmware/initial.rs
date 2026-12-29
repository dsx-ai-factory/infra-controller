// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Resolve firmware profiles against a discovered host before reserving an update.

mod allocation_handoff;
#[cfg(test)]
mod allocation_tests;
mod assessment;
pub use allocation_handoff::{HandoffBlocker, check_allocation_handoff};
pub use assessment::{
    Check, assess, assess_allocation, current_inventory, needs_post_dpu_check,
    recheck_qualified_cards, target_still_owned,
};
use carbide_libmlx_model::device::identity::normalize_pci_address;
use carbide_libmlx_model::device::info::MlxDeviceInfo;
use carbide_uuid::machine::HostMachineId;
use chrono::{DateTime, TimeDelta, Utc};
use config_version::ConfigVersion;
use const_format::concatcp;
use model::instance::nic_firmware::InstanceNicFirmwareSnapshot;
use model::machine::nic_firmware::baseline::NicFirmwareBaseline;
use model::machine::nic_firmware::idle::{
    IdleFirmwareScout, NicFirmwareIdleUpdate, hardware_wait_reason, power_wait_reason,
};
use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
use model::machine::status::{MlxDeviceObservation, managed_dpu_machine_ids};
use model::machine::{HardwareInfoScope, HostMachine, LoadSnapshotOptions};
use model::machine_interface::InterfaceType;
use model::machine_pending_action::MachinePendingActionKind;
use model::nic_firmware::{
    NicFirmwareCardSelection, NicFirmwareCardSelector, NicFirmwareHardware, NicFirmwareProfile,
    NicFirmwareProfileId, NicFirmwareResolution, NicFirmwareSelections, resolve_nic_firmware,
};
use sqlx::types::Json;

use crate::db_read::{AsDbReader, DbReader};
use crate::{DatabaseError, DatabaseResult};

/// A selected physical card in the supplied whole-host inventory.
#[derive(Debug, PartialEq, Eq)]
pub struct SelectedCard {
    /// Prefer the card's own GUID when available, even for a MAC-based policy.
    selector: NicFirmwareCardSelector,
    pci_name: String,
    /// Profile revision and applicable firmware entry selected for this card.
    pub resolution: NicFirmwareResolution,
    device_index: usize,
    /// Both installed and running versions match. The caller must also check
    /// any recorded image digest and outstanding firmware writes.
    versions_match: bool,
}

/// A fresh report may supply missing hardware evidence. An invalid selection
/// requires a policy change before the controller can use it.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Selected(Vec<SelectedCard>),
    NeedInventory(String),
    InvalidSelection(String),
}

type SiteSelection = (String, String, NicFirmwareProfileId);

/// Protect the artifact set and acquire the catalog read locks before locking a host.
/// An exclusive catalog lock defers the pass immediately. Ordinary profile edits
/// can still commit before the assessment reads the selected revision.
///
/// # Arguments
/// * `txn` - Admission transaction that retains both locks until commit or rollback.
pub async fn lock_for_admission(txn: &mut crate::Transaction<'_>) -> DatabaseResult<()> {
    crate::nic_firmware_artifact::lock_retention_for_update(txn.as_mut()).await?;
    lock_catalog_for_read(txn).await
}

/// Acquire the catalog read locks without waiting for DDL or a SKU replacement.
/// A caller that already holds machine locks must roll back on contention so the
/// catalog writer can finish updating those machines.
///
/// # Arguments
/// * `txn` - Preparation or admission transaction that will read the catalog.
pub async fn lock_catalog_for_read(txn: &mut crate::Transaction<'_>) -> DatabaseResult<()> {
    let query = "LOCK TABLE nic_firmware_site_defaults, nic_firmware_profiles, machine_skus
                 IN ACCESS SHARE MODE NOWAIT";
    sqlx::query(query)
        .execute(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Whether a post-DPU window can start its first NIC write under the current hardware policy.
pub enum CombinedHardwareCheck {
    /// Power policy, credential work and DPU service synchronization permit the write.
    Eligible,
    /// A concurrent policy change or reboot must settle before the decision.
    Retry(&'static str),
    /// A committed power hold or higher-priority Ready request prevents the write.
    Blocked(&'static str),
}

/// Recheck power, credential and DPF service work before admission or release of an unsubmitted
/// combined NIC check. Hold the policy stable until the caller's transition commits.
///
/// # Arguments
/// * `txn` - Transaction holding the SKU catalog read lock and the host, interface
///   and attached DPU locks.
/// * `host` - Locked host in post-DPU NIC preparation.
/// * `can_yield` - Whether the locked reservation can return to Ready for queued work.
/// * `power_enabled` - Whether the Ready controller manages host power.
/// * `dpf_enabled` - Whether Ready can rotate credentials on DPF-ingested hosts.
pub async fn check_combined_hardware(
    txn: &mut crate::Transaction<'_>,
    host: HostMachineId,
    can_yield: bool,
    power_enabled: bool,
    dpf_enabled: bool,
) -> DatabaseResult<CombinedHardwareCheck> {
    if power_enabled && !crate::power_options::try_lock_for_read(&host, txn).await? {
        return Ok(CombinedHardwareCheck::Retry(
            "waiting for host power policy update",
        ));
    }
    let snapshot = crate::managed_host::load_snapshot_with_hardware_info_scope(
        txn,
        &host.into(),
        LoadSnapshotOptions {
            include_instance_data: false,
            ..Default::default()
        },
        HardwareInfoScope::WithoutComponents,
    )
    .await?
    .ok_or_else(|| DatabaseError::NotFoundError {
        kind: "Host",
        id: host.to_string(),
    })?;
    // A DPU reboot may have been queued after the controller's snapshot.
    // Keep the window until the verifier settles it before returning to Ready.
    if snapshot.dpu_snapshots.iter().any(|dpu| {
        dpu.status
            .last_reboot_requested
            .is_some_and(|request| request.restart_verified == Some(false))
    }) {
        return Ok(CombinedHardwareCheck::Retry(
            "waiting for DPU reboot verification",
        ));
    }
    // Credential rotation and service sync run from Ready. Once this reservation
    // owes a card, yielding to either would expose the host before verification.
    let reason = if can_yield {
        hardware_wait_reason(&snapshot, power_enabled, dpf_enabled)
    } else {
        power_wait_reason(&snapshot, power_enabled)
    };
    if let Some(reason) = reason {
        return Ok(CombinedHardwareCheck::Blocked(reason));
    }
    if can_yield
        && crate::machine_pending_action::is_outstanding(
            txn,
            &host,
            MachinePendingActionKind::DpuServiceSync,
        )
        .await?
    {
        // The host lock fences the watcher's foreign-key insert until this decision commits.
        return Ok(CombinedHardwareCheck::Blocked(
            "waiting for DPF service synchronization",
        ));
    }
    Ok(CombinedHardwareCheck::Eligible)
}

// A later standalone reservation must ignore an earlier post-DPU window left by teardown.
const FIRST_WRITE_PENDING: &str = "nic_firmware_first_write_window = nic_firmware_idle_started_at";

/// Load the saved approvals and whether this reservation still owns the first post-DPU write.
/// A read-only approval can survive boot configuration before any write is admitted.
///
/// # Arguments
/// * `db` - Reader for the host row, locked by callers that will persist a decision.
/// * `host` - Host undergoing NIC firmware preparation.
pub async fn checking_baseline(
    db: impl DbReader<'_>,
    host: HostMachineId,
) -> DatabaseResult<(NicFirmwareBaseline, bool)> {
    let query = concatcp!(
        "SELECT nic_firmware_baseline, (",
        FIRST_WRITE_PENDING,
        ") IS TRUE FROM machines WHERE id=$1"
    );
    let (baseline, first_write_pending): (Option<Json<NicFirmwareBaseline>>, bool) =
        sqlx::query_as(query)
            .bind(host)
            .fetch_optional(db)
            .await
            .map_err(|error| DatabaseError::query(query, error))?
            .unwrap_or_default();
    Ok((
        baseline.map(|saved| saved.0).unwrap_or_default(),
        first_write_pending,
    ))
}

/// Identify a saved, unsubmitted DPU reservation that is still checking the host NICs.
///
/// # Arguments
/// * `db` - Reader for the host's saved reservation. A caller using this result to
///   authorize a write must hold the host row through that write. An unlocked read
///   observes the reservation only at the time of the query.
/// * `host` - The physical host owning the maintenance window.
/// * `dpf_ingested` - Enables compatibility with DPF reservations saved before the
///   first-write marker.
pub async fn is_unsubmitted_combined_check(
    db: impl DbReader<'_>,
    host: HostMachineId,
    dpf_ingested: bool,
) -> DatabaseResult<bool> {
    let (baseline, first_write_pending) = checking_baseline(db, host).await?;
    Ok(baseline.is_unsubmitted_combined_check(first_write_pending, dpf_ingested))
}

/// Reserve the locked host with its DPU start and require fresh Scout capability
/// before its first SiteCache admission. Commit both with the DPU start timestamps.
pub async fn reserve_after_dpu(
    txn: &mut crate::Transaction<'_>,
    host: HostMachineId,
) -> DatabaseResult<()> {
    super::baseline::update(txn, host, |baseline| {
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started);
        baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
            cards: Vec::new(),
            submitted: Vec::new(),
        });
    })
    .await?;
    let query = "UPDATE machines SET nic_firmware_first_write_window=nic_firmware_idle_started_at,
                        nic_firmware_scout=NULL
                 WHERE id=$1 AND nic_firmware_idle_started_at IS NOT NULL RETURNING id";
    sqlx::query(query)
        .bind(host)
        .fetch_one(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Consume the first-write requirement in the transaction that admits the NIC operation.
pub async fn finish_combined_admission(
    txn: &mut crate::Transaction<'_>,
    host: HostMachineId,
) -> DatabaseResult<()> {
    let query = "UPDATE machines SET nic_firmware_first_write_window=NULL, nic_firmware_scout=NULL
                 WHERE id=$1 AND nic_firmware_first_write_window IS NOT NULL";
    sqlx::query(query)
        .bind(host)
        .execute(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Record physical Scout contact while checking firmware. Retain the transport
/// capability for tenant preparation and the first NIC admission after DPU maintenance.
/// Returns the locked controller revision and whether this reservation still owns its first write.
///
/// # Arguments
/// * `txn` - Poll transaction, rolled back if authentication or the revision check fails.
/// * `host` - Physical host issuing the poll.
/// * `site_cache_supported` - Capability advertised on this individual poll.
pub async fn record_checking_scout_contact(
    txn: &mut crate::Transaction<'_>,
    host: HostMachineId,
    site_cache_supported: bool,
) -> DatabaseResult<(ConfigVersion, bool)> {
    // NOW() dates the start of the poll. For the active window, retain the newest
    // advertisement and prefer lack of support when two samples have the same time.
    // Other checks record ordinary contact.
    const RECORD_CAPABILITY: &str = concatcp!(
        "(",
        FIRST_WRITE_PENDING,
        r#" OR controller_state @> '{"state":"assigned","instance_state":{"state":"checkingnicfirmware"}}')"#
    );
    let query = concatcp!(
        "UPDATE machines SET last_scout_contact_time = CASE WHEN ", RECORD_CAPABILITY, "
             THEN GREATEST(last_scout_contact_time, NOW()) ELSE NOW() END,
         nic_firmware_scout = CASE WHEN ", RECORD_CAPABILITY, "
             AND GREATEST(last_scout_contact_time, (nic_firmware_scout->>'last_seen')::timestamptz, NOW()) = NOW()
             THEN jsonb_build_object('last_seen', NOW(), 'site_cache_supported',
                  $2::boolean AND ((nic_firmware_scout->>'last_seen')::timestamptz IS DISTINCT FROM NOW()
                                   OR (nic_firmware_scout->>'site_cache_supported')::boolean))
             ELSE nic_firmware_scout END
         WHERE id=$1 RETURNING controller_state_version, (", FIRST_WRITE_PENDING, ") IS TRUE"
    );
    sqlx::query_as(query)
        .bind(host)
        .bind(site_cache_supported)
        .fetch_one(txn.as_mut())
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Read the physical Scout's SiteCache advertisement for the current NIC preparation.
/// Both tenant preparation and the first NIC write after DPU maintenance require a sample from this boot.
///
/// # Arguments
/// * `db` - Reader under the admission or controller transaction's host lock.
/// * `host` - Host whose latest physical Scout contact must match the advertisement.
/// * `after` - Latest preparation, reboot, or hardware-command cutoff.
/// * `timeout` - Site's physical Scout reporting timeout.
async fn checking_site_cache_support(
    db: impl DbReader<'_>,
    host: HostMachineId,
    after: DateTime<Utc>,
    timeout: TimeDelta,
) -> DatabaseResult<Option<bool>> {
    // A poll served by an older Core can update the heartbeat alone. Its
    // contact supersedes the previous capability until a physical Scout confirms it.
    let query =
        "SELECT CASE WHEN (nic_firmware_scout->>'last_seen')::timestamptz = last_scout_contact_time
                 THEN nic_firmware_scout END, clock_timestamp() FROM machines WHERE id=$1";
    let (scout, now): (Option<Json<IdleFirmwareScout>>, DateTime<Utc>) = sqlx::query_as(query)
        .bind(host)
        .fetch_one(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(scout
        .filter(|scout| scout.last_seen > after && scout.is_recent(now, timeout))
        .map(|scout| scout.site_cache_supported))
}

/// Check retained whole-host inventory for work worth preparing on an idle host.
/// Missing inventory requests a fresh collection only if a firmware policy could
/// apply. Incomplete evidence for a selected card also needs a fresh collection.
/// Current cards without a saved approval need one fresh check so later image
/// changes are visible.
/// Approved current cards and hosts without a selection need no request. This does not
/// qualify an update or approve firmware: admission still requires a new
/// collection and a locked assessment of the current policy and hardware.
/// An invalid selection returns true so preparation can record its diagnostic.
///
/// # Arguments
/// * `db` - Caller’s handle for the policy and retained-approval queries. This
///   function does not start a transaction; pool-backed reads can see different snapshots.
/// * `host` - Host snapshot supplying configured selections and retained inventory.
///
/// # Examples
///
/// Forward a handle to the candidate check without requiring a transaction:
///
/// ```rust,no_run
/// use db::db_read::AsDbReader;
/// use db::nic_firmware::initial::needs_update;
/// use model::machine::HostMachine;
///
/// async fn check_candidate(
///     db: &mut impl AsDbReader,
///     host: &HostMachine,
/// ) -> db::DatabaseResult<bool> {
///     needs_update(db, host).await
/// }
/// ```
pub async fn needs_update<DB: AsDbReader>(db: &mut DB, host: &HostMachine) -> DatabaseResult<bool> {
    let inventory = current_inventory(host).map(|(report, _)| report);
    let Plan::Selected(cards) = plan(db.as_db_reader(), host, inventory).await? else {
        return Ok(true);
    };
    if cards.is_empty() {
        return Ok(false);
    }
    let baseline = super::baseline::find(db.as_db_reader(), host.id)
        .await?
        .unwrap_or_default();
    Ok(inventory.is_none_or(|report| {
        cards.iter().any(|card| {
            let device = &report.devices[card.device_index];
            assessment::applicable_approvals(&baseline, device, &card.selector)
                .next()
                .is_none()
                || !assessment::firmware_is_current(card, device, &baseline)
        })
    }))
}

#[derive(sqlx::FromRow)]
struct Catalog {
    #[sqlx(json)]
    sites: Vec<SiteSelection>,
    #[sqlx(json)]
    profiles: Vec<NicFirmwareProfile>,
    possible_site_match: bool,
}

/// Load the applicable site selections and profile revisions in a single read.
/// The caller supplies current, complete inventory or `None` while waiting for
/// Scout. The caller can repeat this read while holding the host lock and save
/// the returned revisions without taking the catalog locks held by profile writers.
/// That read selects the policy frozen into an operation; a concurrent catalog
/// edit does not cancel an operation already being saved from those revisions.
async fn plan(
    db: impl DbReader<'_>,
    host: &HostMachine,
    inventory: Option<&MlxDeviceObservation>,
) -> DatabaseResult<Plan> {
    let pins = &host.config.nic_firmware_card_selections;
    let machine = host.config.nic_firmware_profile_id.as_ref();
    let Some(inventory) = inventory.filter(|report| report.received_at.is_some()) else {
        let query = "SELECT EXISTS (SELECT 1 FROM nic_firmware_site_defaults)";
        let has_policy = machine.is_some()
            || !pins.is_empty()
            || sqlx::query_scalar::<_, bool>(query)
                .fetch_one(db)
                .await
                .map_err(|error| DatabaseError::query(query, error))?;
        return Ok(if has_policy {
            Plan::NeedInventory("waiting for NIC inventory".into())
        } else {
            Plan::Selected(Vec::new())
        });
    };
    let explicit: Vec<_> = machine
        .into_iter()
        .chain(pins.iter().map(|p| &p.profile_id))
        .cloned()
        .collect();
    let (parts, psids): (Vec<_>, Vec<_>) = inventory
        .devices
        .iter()
        .filter(|d| managed_dpu_machine_ids(d.base_mac, &host.status.interfaces).is_empty())
        .map(|d| {
            (
                reported_hardware_id(&d.part_number),
                reported_hardware_id(&d.psid),
            )
        })
        .unzip();
    // An incomplete card can require another collection even without an exact
    // pair. Only fetch profile bodies for explicit pins and exact site matches.
    let query = r#"
        WITH hardware AS (
            SELECT DISTINCT * FROM unnest($1::text[], $2::text[]) h(part_number, psid)
        ), defaults AS (
            SELECT d.part_number, d.psid, d.profile_id
            FROM nic_firmware_site_defaults d JOIN hardware USING (part_number, psid)
        )
        SELECT COALESCE((SELECT jsonb_agg(jsonb_build_array(part_number, psid, profile_id))
                         FROM defaults), '[]') AS sites,
               COALESCE((SELECT jsonb_agg(p) FROM nic_firmware_profiles p
                         WHERE id = ANY($3) OR id IN (SELECT profile_id FROM defaults)), '[]') AS profiles,
               EXISTS (SELECT 1 FROM hardware h JOIN nic_firmware_site_defaults d
                       ON (h.part_number IS NULL OR d.part_number = h.part_number)
                       AND (h.psid IS NULL OR d.psid = h.psid)
                       WHERE h.part_number IS NULL OR h.psid IS NULL) AS possible_site_match
    "#;
    let catalog = sqlx::query_as::<_, Catalog>(query)
        .bind(parts)
        .bind(psids)
        .bind(explicit)
        .fetch_one(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(select_cards(host, &inventory.devices, &catalog))
}

fn reported(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| {
        !s.is_empty()
            && s.trim() == *s
            && !s.chars().any(char::is_control)
            && !matches!(*s, "--" | "N/A")
    })
}

/// A partial report can rule out an entry only with a usable hardware identifier.
fn reported_hardware_id(value: &Option<String>) -> Option<&str> {
    reported(value).filter(|id| NicFirmwareHardware::is_valid_identifier(id))
}

fn select_cards(host: &HostMachine, devices: &[MlxDeviceInfo], catalog: &Catalog) -> Plan {
    let policy = Selection {
        pins: &host.config.nic_firmware_card_selections,
        machine: host.config.nic_firmware_profile_id.as_ref(),
        sites: &catalog.sites,
        profiles: &catalog.profiles,
        tenant: None,
    };
    match select_physical_cards(host, devices, policy) {
        Plan::Selected(_) if catalog.possible_site_match => Plan::NeedInventory(
            "a NIC that could match a site selection lacks a part number or PSID".into(),
        ),
        result => result,
    }
}

/// Use only the operator choices captured on the instance. The tenant profile's
/// exact hardware pairs identify applicable host cards; SPX attachments and live
/// site defaults do not select hardware for this check.
fn allocation_plan(
    host: &HostMachine,
    report: Option<&MlxDeviceObservation>,
    snapshot: &InstanceNicFirmwareSnapshot,
) -> Plan {
    let Some(id) = snapshot
        .tenant
        .as_ref()
        .and_then(|tenant| tenant.profile_id.as_ref())
    else {
        return Plan::InvalidSelection(
            "enrolled allocation has no frozen tenant firmware profile".into(),
        );
    };
    let Some(tenant) = snapshot.profiles.iter().find(|profile| &profile.id == id) else {
        return Plan::InvalidSelection(format!(
            "frozen tenant NIC firmware profile {id} is missing"
        ));
    };
    // An invalid requirement cannot establish that no host hardware matches.
    match tenant.config.clone().validate_and_normalize() {
        Ok(valid) if valid == tenant.config => {}
        Ok(_) => {
            return Plan::InvalidSelection(format!(
                "frozen tenant NIC firmware profile {id} is not normalized"
            ));
        }
        Err(error) => {
            return Plan::InvalidSelection(format!(
                "invalid frozen tenant NIC firmware profile {id}: {error}"
            ));
        }
    }
    let Some(report) = report.filter(|report| report.received_at.is_some()) else {
        return Plan::NeedInventory(
            "waiting for NIC inventory for tenant firmware preparation".into(),
        );
    };
    let policy = Selection {
        pins: &snapshot.card_selections,
        machine: snapshot.machine_profile_id.as_ref(),
        sites: &[],
        profiles: &snapshot.profiles,
        tenant: Some(tenant),
    };
    select_physical_cards(host, &report.devices, policy)
}

/// Sources are either the live baseline catalog or a single instance's frozen selections.
struct Selection<'a> {
    pins: &'a [NicFirmwareCardSelection],
    machine: Option<&'a NicFirmwareProfileId>,
    sites: &'a [SiteSelection],
    profiles: &'a [NicFirmwareProfile],
    tenant: Option<&'a NicFirmwareProfile>,
}

fn select_physical_cards(
    host: &HostMachine,
    devices: &[MlxDeviceInfo],
    policy: Selection<'_>,
) -> Plan {
    let Selection {
        pins,
        machine,
        sites,
        profiles,
        tenant,
    } = policy;
    for pin in pins {
        if let Err(error) = pin.selector.device_index(devices) {
            return Plan::NeedInventory(error.to_string());
        }
    }
    let mut cards = Vec::new();
    for (index, device) in devices.iter().enumerate() {
        let mut matching = pins.iter().filter(|pin| pin.selector.matches(device));
        let pin = matching.next();
        if matching.next().is_some() {
            return Plan::InvalidSelection("multiple card selections identify the same NIC".into());
        }
        if !managed_dpu_machine_ids(device.base_mac, &host.status.interfaces).is_empty() {
            if pin.is_some() {
                return Plan::InvalidSelection("card selection identifies a managed DPU".into());
            }
            continue;
        }
        let part_number = reported_hardware_id(&device.part_number);
        let psid = reported_hardware_id(&device.psid);
        let (Some(part_number), Some(psid)) = (part_number, psid) else {
            // A frozen tenant entry must agree with every identifier Scout supplied.
            // A card pin still needs the complete pair to check its operator selection.
            let needs_identity = tenant.map_or(machine.is_some(), |profile| {
                profile.config.entries.iter().any(|entry| {
                    part_number.is_none_or(|pn| pn == entry.firmware.part_number)
                        && psid.is_none_or(|psid| psid == entry.firmware.psid)
                })
            });
            if pin.is_some() || needs_identity {
                return Plan::NeedInventory("selected NIC lacks a part number or PSID".into());
            }
            continue;
        };
        let hardware = NicFirmwareHardware {
            part_number: part_number.to_owned(),
            psid: psid.to_owned(),
        };
        if tenant.is_some_and(|profile| profile.config.entry_for(&hardware).is_none()) {
            continue;
        }
        let site = sites
            .iter()
            .find(|(pn, psid, _)| pn == &hardware.part_number && psid == &hardware.psid)
            .map(|(_, _, id)| id);
        let selections = NicFirmwareSelections {
            card: pin.map(|p| &p.profile_id),
            machine,
            site,
        };
        let resolution = match resolve_nic_firmware(
            &hardware,
            profiles,
            selections,
            tenant.map(|profile| &profile.id),
        ) {
            Ok(Some(resolution)) => resolution,
            Ok(None) => continue,
            Err(error) => return Plan::InvalidSelection(error.to_string()),
        };
        if resolution.entry.device_config.is_some() {
            return Plan::InvalidSelection(format!(
                "profile {} requests mlxconfig parameters for {}/{} but NIC preparation supports firmware-only entries",
                resolution.profile_id, hardware.part_number, hardware.psid
            ));
        }
        let (selector, pci_name) = match physical_card(host, devices, index) {
            Ok(card) => card,
            Err(error) => return Plan::NeedInventory(error),
        };
        let (Some(installed), Some(running)) = (
            reported(&device.fw_version_current),
            reported(&device.fw_version_running),
        ) else {
            return Plan::NeedInventory(format!(
                "NIC {pci_name} lacks an installed or running firmware version"
            ));
        };
        cards.push(SelectedCard {
            selector,
            pci_name,
            device_index: index,
            versions_match: installed == resolution.entry.firmware.version && running == installed,
            resolution,
        });
    }
    cards.sort_by(|a, b| a.pci_name.cmp(&b.pci_name));
    Plan::Selected(cards)
}

/// Require consistent card identifiers and exclude reported sibling PCI functions
/// and attached managed DPUs. Slot addresses establish this inventory boundary;
/// the platform's actual reset scope still requires hardware qualification.
fn physical_card(
    host: &HostMachine,
    devices: &[MlxDeviceInfo],
    index: usize,
) -> Result<(NicFirmwareCardSelector, String), String> {
    let device = &devices[index];
    let guid = device
        .base_guid
        .clone()
        .and_then(|g| NicFirmwareCardSelector::Guid(g).validate().ok());
    let mac = device
        .base_mac
        .and_then(|m| NicFirmwareCardSelector::Mac(m).validate().ok());
    for id in guid.iter().chain(&mac) {
        id.device_index(devices).map_err(|e| e.to_string())?;
    }
    let attachments = host.associated_dpu_machine_ids();
    if !attachments.is_empty() && mac.is_none() {
        return Err("cannot exclude an attached managed DPU without a valid NIC MAC".into());
    }
    let selector = guid
        .or(mac)
        .ok_or("selected NIC lacks a physical identity")?;
    let pci = normalize_pci_address(&device.pci_name).ok_or("selected NIC lacks a PCI BDF")?;
    let slot = &pci[..10];
    let compatible = |a: &Option<String>, b: &Option<String>| {
        reported_hardware_id(a)
            .zip(reported_hardware_id(b))
            .is_none_or(|(a, b)| a == b)
    };
    for (i, other) in devices.iter().enumerate() {
        if i == index {
            continue;
        }
        match normalize_pci_address(&other.pci_name) {
            Some(other) if other.starts_with(slot) => {
                return Err(format!("multiple PCI functions share NIC slot {slot}"));
            }
            None if compatible(&device.part_number, &other.part_number)
                && compatible(&device.psid, &other.psid) =>
            {
                return Err(format!(
                    "another NIC with unknown PCI address could share slot {slot}"
                ));
            }
            _ => {}
        }
    }
    // A management MAC may differ from the host PF MAC. Accept a known host
    // interface, or independently locate every attached DPU on a different slot.
    let interfaces = &host.status.interfaces;
    let host_pf = interfaces.iter().any(|i| {
        i.interface_type == InterfaceType::Data
            && Some(i.mac_address) == device.base_mac
            && i.attached_dpu_machine_id.is_none()
    });
    if !attachments.is_empty()
        && !host_pf
        && !attachments.iter().all(|id| {
            devices.iter().any(|d| {
                managed_dpu_machine_ids(d.base_mac, interfaces).as_slice() == [*id]
                    && d.base_mac.is_some_and(|m| {
                        NicFirmwareCardSelector::Mac(m)
                            .device_index(devices)
                            .is_ok()
                    })
                    && normalize_pci_address(&d.pci_name)
                        .is_some_and(|other| !other.starts_with(slot))
            })
        })
    {
        return Err(format!(
            "cannot exclude an attached managed DPU from NIC slot {slot}"
        ));
    }
    Ok((selector, pci))
}

#[cfg(test)]
mod tests {
    use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
    use model::machine::MachineInterfaceSnapshot;
    use model::machine::nic_firmware::initial::NicFirmwarePreparation;
    use model::nic_firmware::{
        NicFirmwareCardSelection, NicFirmwareProfileConfig, NicFirmwareSelectionScope,
    };
    use model::test_support::{machine_snapshot, nic_firmware as fixtures};

    use super::*;

    /// Two similarly configured cards can share a profile, but never a reset.
    pub(super) fn card(slot: u8) -> MlxDeviceInfo {
        let fw = fixtures::target().resolution.entry.firmware;
        serde_json::from_value(serde_json::json!({
            "pci_name": format!("{slot:02x}:00.0"),
            "device_type": "ConnectX",
            "base_guid": format!("guid-{slot}"),
            "base_mac": format!("02:00:00:00:00:{slot:02x}"),
            "part_number": fw.part_number,
            "psid": fw.psid,
            "fw_version_current": fw.version,
            "fw_version_running": fw.version
        }))
        .unwrap()
    }

    /// A known firmware-only site choice for every test card of this model.
    pub(super) fn site_catalog() -> Catalog {
        let target = fixtures::target().resolution;
        let fw = &target.entry.firmware;
        Catalog {
            sites: vec![(
                fw.part_number.clone(),
                fw.psid.clone(),
                target.profile_id.clone(),
            )],
            profiles: vec![NicFirmwareProfile {
                id: target.profile_id,
                version: target.profile_version,
                config: NicFirmwareProfileConfig {
                    entries: vec![target.entry],
                },
            }],
            possible_site_match: false,
        }
    }

    fn preparation(requested_at: chrono::DateTime<chrono::Utc>) -> NicFirmwarePreparation {
        NicFirmwarePreparation {
            requested_at,
            retry_inventory_after: None,
            preflight_inventory_received_at: None,
            diagnostic: None,
            targets: Vec::new(),
            observed_dispatch: None,
        }
    }

    /// A late positive poll must not supersede a newer Scout's refusal on a reserved host.
    #[crate::sqlx_test]
    async fn checking_scout_capability_respects_poll_order_and_freshness(
        pool: sqlx::PgPool,
    ) -> eyre::Result<()> {
        use crate::TransactionVending as _;

        let id: HostMachineId = machine_snapshot::host_machine_id().into();
        let mut setup = pool.txn_begin().await?;
        sqlx::query(r#"INSERT INTO machines (id, dpf) VALUES ($1, '{"used_for_ingestion":true}')"#)
            .bind(id)
            .execute(setup.as_mut())
            .await?;
        reserve_after_dpu(&mut setup, id).await?;
        setup.commit().await?;
        // Older Core and newer Core both date a poll at BEGIN. The earlier
        // transaction has not taken the machine row when the second poll commits.
        let mut earlier = pool.txn_begin().await?;
        let first: DateTime<Utc> = sqlx::query_scalar("SELECT NOW()")
            .fetch_one(earlier.as_mut())
            .await?;
        let mut newer = pool.txn_begin().await?;
        let second: DateTime<Utc> = sqlx::query_scalar("SELECT NOW()")
            .fetch_one(newer.as_mut())
            .await?;
        assert!(first < second);
        assert!(
            record_checking_scout_contact(&mut newer, id, false)
                .await?
                .1
        );
        newer.commit().await?;
        assert!(
            record_checking_scout_contact(&mut earlier, id, true)
                .await?
                .1
        );
        earlier.commit().await?;
        let window = TimeDelta::minutes(5);
        assert_eq!(
            checking_site_cache_support(&pool, id, first, window).await?,
            Some(false)
        );
        // A poll at the reboot or inventory cutoff cannot qualify the next boot.
        assert_eq!(
            checking_site_cache_support(&pool, id, second, window).await?,
            None
        );

        // An older positive on the same boot still agrees with its heartbeat,
        // but expires without another physical poll.
        let aged = second - window - window;
        sqlx::query(
            "UPDATE machines SET last_scout_contact_time=$2, nic_firmware_scout=$3 WHERE id=$1",
        )
        .bind(id)
        .bind(aged)
        .bind(Json(IdleFirmwareScout {
            last_seen: aged,
            site_cache_supported: true,
        }))
        .execute(&pool)
        .await?;
        assert_eq!(
            checking_site_cache_support(&pool, id, aged - window, window).await?,
            None
        );
        Ok(())
    }

    /// Idle preparation can ask for another inventory. Reserving a DPU window
    /// requires a current collection that identifies a NIC write.
    #[crate::sqlx_test]
    async fn idle_candidates_use_only_current_retained_inventory(
        pool: sqlx::PgPool,
    ) -> DatabaseResult<()> {
        use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};

        use crate::TransactionVending as _;

        let mut txn = pool.txn_begin().await?;
        let mut host: HostMachine = crate::machine::create(
            &mut txn,
            None,
            &machine_snapshot::host_machine_id().into(),
            ManagedHostState::Ready,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?
        .try_into_subtype()
        .unwrap();
        // No policy must remain a no-op even when this host has no NIC report.
        assert!(!needs_update(&mut txn, &host).await?);
        let profile = site_catalog().profiles.remove(0);
        crate::nic_firmware::create(&mut txn, &profile.id, &profile.config).await?;
        host.config.nic_firmware_profile_id = Some(profile.id);
        let now = chrono::Utc::now();
        let current = MlxDeviceObservation {
            observed_at: now,
            received_at: Some(now),
            devices: vec![card(1)],
        };
        let mut partial = current.clone();
        partial.devices[0].psid = None;
        let mut older_version = current.clone();
        older_version.devices[0].fw_version_running = Some("older".into());
        let mut replacement = current.clone();
        replacement.devices[0].part_number = Some("incompatible-replacement".into());
        let mut second_card = current.clone();
        second_card.devices.push(card(2));
        // Even a matching report needs preparation until the first approval exists.
        host.status.mlx_device_observation = Some(current.clone());
        assert!(needs_update(&mut txn, &host).await?);
        assert!(
            crate::nic_firmware::baseline::find(&mut txn, host.id)
                .await?
                .is_none()
        );
        // The filter only identifies work. Existing assessment records the first
        // current image, after which the same report no longer needs preparation.
        let mut pending = preparation(now - chrono::Duration::seconds(1));
        let Check::Current(approvals) = assess(
            &mut txn,
            &host,
            &mut pending,
            FirmwareDeliveryMode::Direct,
            chrono::Duration::minutes(5),
            |_, _| Ok(None),
        )
        .await?
        else {
            panic!("matching first inventory should establish an approval without flashing");
        };
        crate::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
            baseline.remember_current(approvals);
        })
        .await?;
        let baseline = crate::nic_firmware::baseline::find(&mut txn, host.id)
            .await?
            .unwrap();
        // The outdated card below qualifies only when platform policy accepts its write.
        host.status.mlx_device_observation = Some(older_version.clone());
        assert!(!needs_post_dpu_check(&mut txn, &host, &baseline, |_, _| false).await?);
        for (scenario, report, last_reboot, needs_preflight, needs_window) in [
            // The saved approval and current running image agree.
            ("approved and current", Some(current), None, false, false),
            // A replacement incompatible with the saved policy still needs preparation.
            (
                "incompatible replacement",
                Some(replacement),
                None,
                true,
                false,
            ),
            // The first card's approval does not cover a newly discovered second card.
            (
                "second card unapproved",
                Some(second_card),
                None,
                true,
                false,
            ),
            // A report that otherwise requires a write cannot reserve a host after a reboot.
            (
                "previous boot",
                Some(older_version.clone()),
                Some(now),
                true,
                false,
            ),
            // Installed firmware alone cannot prove the running image changed.
            ("older running image", Some(older_version), None, true, true),
            // An existing approval does not replace a missing collection.
            ("missing inventory", None, None, true, false),
            // A machine selection needs the card's PSID to identify its firmware image.
            ("partial inventory", Some(partial), None, true, false),
        ] {
            host.status.mlx_device_observation = report;
            host.status.last_reboot_time = last_reboot;
            assert_eq!(
                needs_update(&mut txn, &host).await?,
                needs_preflight,
                "{scenario}"
            );
            assert_eq!(
                needs_post_dpu_check(&mut txn, &host, &baseline, |_, _| true).await?,
                needs_window,
                "{scenario}"
            );
        }
        txn.commit().await?;
        Ok(())
    }

    /// A legacy CX7 write survives initial discovery on a host without policy.
    /// Only an explicit commitment from this lifecycle makes that card due here.
    #[crate::sqlx_test]
    async fn initial_discovery_leaves_unselected_legacy_writes_alone(
        pool: sqlx::PgPool,
    ) -> DatabaseResult<()> {
        use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
        use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};

        use crate::TransactionVending as _;

        let mut txn = pool.txn_begin().await?;
        let host: HostMachine = crate::machine::create(
            &mut txn,
            None,
            &machine_snapshot::host_machine_id().into(),
            ManagedHostState::Ready,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?
        .try_into_subtype()
        .unwrap();
        let prior = fixtures::verified_card("previous-card", "ConnectX-7");
        crate::nic_firmware::baseline::update(&mut txn, host.id, |b| {
            b.remember_current([prior.clone()]);
            b.record_cx7_write();
            b.initial_preparation = Some(InitialNicFirmwareStage::Discovery);
        })
        .await?;
        let mut pending = preparation(chrono::Utc::now());
        assert!(
            matches!(assess(&mut txn, &host, &mut pending, FirmwareDeliveryMode::Direct, chrono::Duration::minutes(5), |_, _| panic!("no selected cards")).await?, Check::Current(cards) if cards.is_empty())
        );
        let saved = crate::nic_firmware::baseline::find(&mut txn, host.id)
            .await?
            .unwrap();
        assert_eq!(saved.writes.len(), 1);
        assert_eq!(saved.writes[0].identity, prior.identity);
        crate::nic_firmware::baseline::update(&mut txn, host.id, |b| {
            b.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
                cards: vec![prior.identity],
                submitted: Vec::new(),
            });
        })
        .await?;
        assert!(matches!(
            assess(
                &mut txn,
                &host,
                &mut pending,
                FirmwareDeliveryMode::Direct,
                chrono::Duration::minutes(5),
                |_, _| panic!("no selected cards")
            )
            .await?,
            Check::Waiting
        ));
        assert!(
            pending
                .diagnostic
                .as_deref()
                .is_some_and(|s| s.contains("previously qualified"))
        );
        Ok(())
    }

    /// A completed update must not flash repeatedly because an older
    /// legacy write still prevents retiring its historical approval.
    #[crate::sqlx_test]
    async fn initial_assessment_waits_after_verified_update_with_unresolved_write(
        pool: sqlx::PgPool,
    ) -> DatabaseResult<()> {
        use model::machine::nic_firmware::NicFirmwareLockdownStatus;
        use model::machine::nic_firmware::baseline::{
            NicFirmwareVerification, VerifiedNicFirmware,
        };
        use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
        use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};

        use crate::TransactionVending as _;

        for (scenario, guid) in [
            // The card can remain MAC-only throughout the completed update.
            ("MAC-only report", None),
            // A GUID first reported at verification must still use the original
            // MAC command's submission evidence, without settling the older write.
            ("GUID appears after handout", Some("reported-guid")),
        ] {
            let mut txn = pool.txn_begin().await?;
            let mut host: HostMachine = crate::machine::create(
                &mut txn,
                None,
                &machine_snapshot::host_machine_id().into(),
                ManagedHostState::Ready,
                None,
                CURRENT_STATE_MODEL_VERSION,
            )
            .await?
            .try_into_subtype()
            .unwrap();
            let mut profile = site_catalog().profiles.remove(0);
            profile.config.entries[0].firmware.version = "2.0.0".into();
            profile.config.entries[0].image.sha256 = "cd".repeat(32);
            crate::nic_firmware::create(&mut txn, &profile.id, &profile.config).await?;
            host.config.nic_firmware_profile_id = Some(profile.id);

            let now = chrono::Utc::now();
            let mut device = card(1);
            device.base_guid = None;
            device.device_type = "ConnectX-7".into();
            device.fw_version_current = Some("1.0.0".into());
            device.fw_version_running = device.fw_version_current.clone();
            let selector = NicFirmwareCardSelector::Mac(device.base_mac.unwrap());
            let mut prior = fixtures::verified_card("unused", "ConnectX-7");
            prior.identity = selector.clone();
            prior.selector = selector.clone();
            prior.base_mac = device.base_mac;
            prior.firmware.version = "1.0.0".into();
            prior.observed_at = now;
            prior.received_at = now;
            crate::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
                baseline.remember_current([prior.clone()]);
                baseline.initial_preparation = Some(InitialNicFirmwareStage::Requalifying {
                    cards: Vec::new(),
                    submitted: Vec::new(),
                });
                // A resumed legacy handout invalidates the saved image before the
                // generic release update gets its first opportunity to restore it.
                baseline.record_cx7_write();
            })
            .await?;
            host.status.mlx_device_observation = Some(MlxDeviceObservation {
                observed_at: now,
                received_at: Some(now),
                devices: vec![device.clone()],
            });
            let mut pending = preparation(now - chrono::Duration::seconds(1));
            assert!(
                matches!(
                    assess(
                        &mut txn,
                        &host,
                        &mut pending,
                        FirmwareDeliveryMode::Direct,
                        chrono::Duration::minutes(5),
                        |_, _| Ok(Some(fixtures::operation().options)),
                    )
                    .await?,
                    Check::Waiting
                ),
                "{scenario}"
            );
            assert_eq!(pending.targets.len(), 1, "{scenario}");
            pending.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Unlocked);
            let Check::Update { operation, .. } = assess(
                &mut txn,
                &host,
                &mut pending,
                FirmwareDeliveryMode::Direct,
                chrono::Duration::minutes(5),
                |_, _| Ok(Some(fixtures::operation().options)),
            )
            .await?
            else {
                panic!(
                    "{scenario}: the legacy write must allow the first remediation after preflight"
                )
            };
            let target = &operation.targets[0];
            assert_eq!(target.selector, selector, "{scenario}");
            assert_eq!(
                target.resolution.entry.firmware.version, "2.0.0",
                "{scenario}"
            );
            crate::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
                baseline.record_submission(
                    &operation.operation_id,
                    &target.selector,
                    &target.resolution.entry.firmware,
                    std::slice::from_ref(&device),
                );
                // The real handout records this separately when a legacy writer
                // prevents assigning the outstanding write to just this operation.
                let Some(InitialNicFirmwareStage::Requalifying { submitted, .. }) =
                    &mut baseline.initial_preparation
                else {
                    panic!("{scenario}: release must retain its preparation stage")
                };
                submitted.push(target.selector.clone());
            })
            .await?;

            // Successful firmware and lockdown verification retains the independent
            // legacy marker; the assessment must respect that settlement decision.
            let verified_at = now + chrono::Duration::seconds(1);
            device.fw_version_current = Some("2.0.0".into());
            device.fw_version_running = device.fw_version_current.clone();
            device.base_guid = guid.map(str::to_owned);
            let verified_identity = match guid {
                Some(guid) => NicFirmwareCardSelector::Guid(guid.into()),
                None => selector,
            };
            let verified = VerifiedNicFirmware::from_inventory(
                target,
                verified_identity,
                &device,
                verified_at,
                verified_at,
            );
            let completed = crate::nic_firmware::baseline::update(&mut txn, host.id, |baseline| {
                baseline.restoring = Some(NicFirmwareVerification {
                    operation_id: operation.operation_id.clone(),
                    cards: vec![verified.clone()],
                    ambiguous_macs: Vec::new(),
                });
                assert!(
                    baseline.finish(&operation.operation_id, 1, std::slice::from_ref(&device)),
                    "{scenario}"
                );
                baseline.clone()
            })
            .await?;
            assert_eq!(completed.writes.len(), 1, "{scenario}");
            assert_eq!(completed.writes[0].identity, prior.identity, "{scenario}");
            assert_eq!(completed.cards, [prior, verified], "{scenario}");
            host.status.mlx_device_observation = Some(MlxDeviceObservation {
                observed_at: verified_at,
                received_at: Some(verified_at),
                devices: vec![device],
            });
            // Keep the preflight receipt current so the diagnostic wait itself,
            // rather than inventory replacement, must discard the repeat candidate.
            pending.preflight_inventory_received_at = Some(verified_at);
            assert!(!pending.targets.is_empty(), "{scenario}");
            assert!(
                matches!(
                    assess(
                        &mut txn,
                        &host,
                        &mut pending,
                        FirmwareDeliveryMode::Direct,
                        chrono::Duration::minutes(5),
                        |_, _| Ok(Some(fixtures::operation().options)),
                    )
                    .await?,
                    Check::Waiting
                ),
                "{scenario}"
            );
            assert!(pending.targets.is_empty(), "{scenario}");
            assert!(
                pending.diagnostic.as_deref().is_some_and(|reason| {
                    reason.contains("verified NIC firmware still has unresolved write evidence")
                }),
                "{scenario}"
            );
            assert_eq!(
                crate::nic_firmware::baseline::find(&mut txn, host.id).await?,
                Some(completed),
                "{scenario}: waiting must preserve the write, approvals and submitted release target"
            );
            txn.rollback().await?;
        }
        Ok(())
    }

    /// MAC fallback must not bypass a retained GUID still present in inventory.
    /// If that GUID is absent, the existing MAC-only matching rule still applies.
    #[crate::sqlx_test]
    async fn initial_assessment_rechecks_a_reported_guid_before_mac_fallback(
        pool: sqlx::PgPool,
    ) -> DatabaseResult<()> {
        use model::machine::nic_firmware::initial::InitialNicFirmwareStage;
        use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};

        use crate::TransactionVending as _;

        let mut txn = pool.txn_begin().await?;
        let mut host: HostMachine = crate::machine::create(
            &mut txn,
            None,
            &machine_snapshot::host_machine_id().into(),
            ManagedHostState::Ready,
            None,
            CURRENT_STATE_MODEL_VERSION,
        )
        .await?
        .try_into_subtype()
        .unwrap();
        let mut selected = card(2);
        selected.base_guid = None;
        let mut prior = fixtures::verified_card("guid-1", "ConnectX");
        prior.base_mac = selected.base_mac;
        let profile = site_catalog().profiles.remove(0);
        crate::nic_firmware::create(&mut txn, &profile.id, &profile.config).await?;
        // Only the MAC is selected now; the saved GUID remains an obligation
        // from the earlier flash and must be checked independently if present.
        host.config.nic_firmware_card_selections = vec![NicFirmwareCardSelection {
            selector: NicFirmwareCardSelector::Mac(selected.base_mac.unwrap()),
            profile_id: profile.id,
        }];
        crate::nic_firmware::baseline::update(&mut txn, host.id, |b| {
            b.remember_current([prior.clone()]);
            b.initial_preparation = Some(InitialNicFirmwareStage::Checked {
                cards: vec![prior.identity.clone()],
            });
        })
        .await?;
        let mut drifted = card(1);
        drifted.fw_version_current = Some("older".into());
        drifted.fw_version_running = Some("older".into());
        let now = chrono::Utc::now();
        for (scenario, devices, current) in [
            // Positive GUID evidence belongs to its own card, despite the old MAC.
            (
                "GUID still reported",
                vec![drifted, selected.clone()],
                false,
            ),
            // An omitted GUID must not introduce a new unique-identity requirement.
            ("GUID omitted", vec![selected], true),
        ] {
            host.status.mlx_device_observation = Some(MlxDeviceObservation {
                observed_at: now,
                received_at: Some(now),
                devices,
            });
            let mut pending = preparation(now - chrono::Duration::seconds(1));
            let check = assess(
                &mut txn,
                &host,
                &mut pending,
                FirmwareDeliveryMode::Direct,
                chrono::Duration::minutes(5),
                |_, _| Ok(None),
            )
            .await?;
            assert_eq!(matches!(check, Check::Current(_)), current, "{scenario}");
            if !current {
                assert!(matches!(check, Check::Waiting), "{scenario}");
                assert_eq!(pending.retry_inventory_after, Some(now), "{scenario}");
                assert_eq!(
                    pending.diagnostic.as_deref(),
                    Some("waiting for fresh inventory of the previously qualified NICs"),
                    "{scenario}"
                );
            }
        }
        Ok(())
    }

    /// A missing PSID only warrants another inventory if the known part number
    /// could match a site selection. Exercise the actual catalog query.
    #[crate::sqlx_test]
    async fn partial_inventory_only_waits_for_a_possible_site_match(
        pool: sqlx::PgPool,
    ) -> DatabaseResult<()> {
        use crate::TransactionVending as _;

        let mut txn = pool.txn_begin().await?;
        let mut host: HostMachine = machine_snapshot::host_machine().into();
        host.status.interfaces.clear();
        let profile = site_catalog().profiles.remove(0);
        let device = card(1);
        let hardware = crate::nic_firmware::observed_hardware(&device).unwrap();
        crate::nic_firmware::create(&mut txn, &profile.id, &profile.config).await?;
        crate::nic_firmware::set_site_selection(&mut txn, &hardware, &profile.id, None).await?;
        let now = chrono::Utc::now();
        let mut report = MlxDeviceObservation {
            observed_at: now,
            received_at: Some(now),
            devices: vec![device],
        };
        let Plan::Selected(cards) = plan(&mut txn, &host, Some(&report)).await? else {
            panic!("expected an exact hardware match")
        };
        assert_eq!(cards[0].resolution.profile_id, profile.id);
        // With a matching PSID, an unusable part number still leaves the site default possible.
        report.devices[0].part_number = Some("x".repeat(257));
        assert!(matches!(
            plan(&mut txn, &host, Some(&report)).await?,
            Plan::NeedInventory(reason) if reason.contains("site selection")
        ));
        report.devices[0].part_number = Some(hardware.part_number);
        report.devices[0].psid = None;
        assert!(matches!(
            plan(&mut txn, &host, Some(&report)).await?,
            Plan::NeedInventory(_)
        ));
        report.devices[0].part_number = Some("another-model".into());
        assert_eq!(
            plan(&mut txn, &host, Some(&report)).await?,
            Plan::Selected(Vec::new())
        );
        Ok(())
    }

    /// A lockdown result for an older selection or inventory cannot start a
    /// burn. A new status for the exact changed profile and report can.
    #[crate::sqlx_test]
    async fn preflight_freezes_only_status_for_the_same_profile_and_inventory(
        pool: sqlx::PgPool,
    ) -> DatabaseResult<()> {
        use model::machine::nic_firmware::NicFirmwareLockdownStatus;

        use crate::TransactionVending as _;

        async fn check(
            txn: &mut sqlx::PgConnection,
            host: &HostMachine,
            pending: &mut NicFirmwarePreparation,
        ) -> DatabaseResult<Check> {
            assess(
                txn,
                host,
                pending,
                FirmwareDeliveryMode::SiteCache,
                chrono::Duration::minutes(5),
                |_, _| Ok(Some(fixtures::operation().options)),
            )
            .await
        }
        let mut txn = pool.txn_begin().await?;
        let mut host: HostMachine = machine_snapshot::host_machine().into();
        host.status.interfaces.clear();
        let mut profile = site_catalog().profiles.remove(0);
        let stored = crate::nic_firmware::create(&mut txn, &profile.id, &profile.config).await?;
        host.config.nic_firmware_profile_id = Some(profile.id.clone());
        let now = chrono::Utc::now();
        host.status.mlx_device_observation = Some(MlxDeviceObservation {
            observed_at: now,
            received_at: Some(now),
            devices: vec![card(1)],
        });
        let mut pending = preparation(now - chrono::Duration::seconds(1));
        // A selected card already running the image needs no execution options
        // or update slot. The same card below needs a fresh preflight after drift.
        let Check::Current(current) = assess(
            &mut txn,
            &host,
            &mut pending,
            FirmwareDeliveryMode::SiteCache,
            chrono::Duration::minutes(5),
            |selected, changes| {
                assert_eq!(selected.len(), 1);
                assert!(changes.is_empty());
                Ok(None)
            },
        )
        .await?
        else {
            panic!("an already-current card must finish its read-only check")
        };
        assert_eq!(current.len(), 1);
        assert!(pending.targets.is_empty());
        host.status.mlx_device_observation.as_mut().unwrap().devices[0].fw_version_running =
            Some("previous".into());
        assert!(matches!(
            check(&mut txn, &host, &mut pending).await?,
            Check::Waiting
        ));
        assert_eq!(pending.targets.len(), 1);
        assert_eq!(pending.targets[0].lockdown, None);
        pending.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Unlocked);

        // Same displayed version and hardware, but the profile now selects different bytes.
        profile.config.entries[0].image.sha256 = "cd".repeat(32);
        let edited =
            crate::nic_firmware::update(&mut txn, &profile.id, &profile.config, stored.version)
                .await?;
        assert!(matches!(
            check(&mut txn, &host, &mut pending).await?,
            Check::Waiting
        ));
        assert_eq!(
            pending.targets[0].resolution.profile_version,
            edited.version
        );
        assert_eq!(pending.targets[0].lockdown, None);
        pending.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Unlocked);

        // Replacing the report behind that same selector also expires its status.
        let later = now + chrono::Duration::seconds(1);
        host.status
            .mlx_device_observation
            .as_mut()
            .unwrap()
            .received_at = Some(later);
        assert!(matches!(
            check(&mut txn, &host, &mut pending).await?,
            Check::Waiting
        ));
        assert_eq!(pending.preflight_inventory_received_at, Some(later));
        assert_eq!(pending.targets[0].lockdown, None);
        // A fresh status cannot admit a locked card without a usable site key.
        pending.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Locked);
        assert!(matches!(
            check(&mut txn, &host, &mut pending).await?,
            Check::PolicyBlocked
        ));
        assert_eq!(
            pending.diagnostic.as_deref(),
            Some("locked NIC has no enrolled lockdown key version")
        );
        // A key rotation already in progress can settle without a policy change.
        crate::credential_rotation::mark_device_rotating_to_version(
            txn.as_mut(),
            host.status.mlx_device_observation.as_ref().unwrap().devices[0]
                .base_mac
                .unwrap(),
            crate::credential_rotation::CredentialRotationType::LockdownIkm,
            1,
        )
        .await?;
        assert!(matches!(
            check(&mut txn, &host, &mut pending).await?,
            Check::Waiting
        ));
        pending.targets[0].lockdown = Some(NicFirmwareLockdownStatus::Unlocked);
        let Check::Update { current, operation } = check(&mut txn, &host, &mut pending).await?
        else {
            panic!("expected a frozen update")
        };
        assert!(current.is_empty());
        assert_eq!(operation.targets.len(), 1);
        assert_eq!(
            operation.targets[0].resolution.profile_version,
            edited.version
        );
        assert_eq!(
            operation.targets[0].resolution.entry.image.sha256,
            "cd".repeat(32)
        );
        assert_eq!(
            operation.operation_id,
            format!("nic-{}-{}", host.id, host.state.version)
        );
        assert_eq!(operation.delivery_mode, FirmwareDeliveryMode::SiteCache);
        Ok(())
    }

    /// A MAC-pinned downgrade wins over the site default only for the indicated
    /// card. Saving indices preserves the association after sorting by slot.
    #[test]
    fn selected_cards_keep_their_profile_identity_and_inventory_index() {
        let mut host: HostMachine = machine_snapshot::host_machine().into();
        host.status.interfaces.clear();
        let mut catalog = site_catalog();
        let mut older = catalog.profiles[0].clone();
        older.id = "older".parse().unwrap();
        older.config.entries[0].firmware.version = "1.0".into();
        let devices = [card(2), card(1)];
        host.config
            .nic_firmware_card_selections
            .push(NicFirmwareCardSelection {
                selector: NicFirmwareCardSelector::Mac(devices[0].base_mac.unwrap()),
                profile_id: older.id.clone(),
            });
        catalog.profiles.push(older);
        let Plan::Selected(cards) = select_cards(&host, &devices, &catalog) else {
            panic!("expected two selected cards")
        };
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].pci_name, "0000:01:00.0");
        assert_eq!(cards[0].device_index, 1);
        assert!(cards[0].versions_match);
        assert_eq!(cards[0].resolution.scope, NicFirmwareSelectionScope::Site);
        assert_eq!(
            cards[1].selector,
            NicFirmwareCardSelector::Guid("guid-2".into())
        );
        assert_eq!(cards[1].device_index, 0);
        assert!(!cards[1].versions_match);
        assert_eq!(cards[1].resolution.scope, NicFirmwareSelectionScope::Card);
        assert_eq!(cards[1].resolution.entry.firmware.version, "1.0");
    }

    /// Distinguish a stale running image, a missing observation and a policy
    /// that this firmware-only producer cannot execute. None imply one another.
    #[test]
    fn initial_discovery_requires_running_firmware_and_a_firmware_only_profile() {
        let mut host: HostMachine = machine_snapshot::host_machine().into();
        host.status.interfaces.clear();
        let mut catalog = site_catalog();
        let mut device = card(1);
        device.fw_version_running = Some("previous".into());
        let Plan::Selected(cards) = select_cards(&host, std::slice::from_ref(&device), &catalog)
        else {
            panic!("expected selected card")
        };
        assert!(!cards[0].versions_match);
        device.fw_version_running = None;
        assert!(
            matches!(select_cards(&host, std::slice::from_ref(&device), &catalog), Plan::NeedInventory(reason) if reason.contains("running"))
        );
        let entry = &mut catalog.profiles[0].config.entries[0];
        entry.device_config = Some(entry.image.clone());
        assert!(
            matches!(select_cards(&host, &[card(1)], &catalog), Plan::InvalidSelection(reason) if reason.contains("mlxconfig"))
        );

        // A bad explicit choice cannot silently pick a usable site default.
        catalog.profiles[0].config.entries[0].device_config = None;
        host.config.nic_firmware_profile_id = Some("missing".parse().unwrap());
        assert!(
            matches!(select_cards(&host, &[card(1)], &catalog), Plan::InvalidSelection(reason) if reason.contains("missing"))
        );
    }

    /// A machine-wide profile applies only to eligible NICs. Complete inventory
    /// with no such NICs finishes without changing the configured profile.
    #[test]
    fn machine_profile_without_eligible_nics_needs_no_update() {
        let mut host: HostMachine = machine_snapshot::host_machine().into();
        let catalog = site_catalog();
        host.config.nic_firmware_profile_id = Some(catalog.profiles[0].id.clone());
        let managed_dpu = card(1);
        let mut attachment = MachineInterfaceSnapshot::mock_with_mac(managed_dpu.base_mac.unwrap());
        attachment.attached_dpu_machine_id = Some(machine_snapshot::dpu_machine_id(0));
        host.status.interfaces = vec![attachment];
        for (scenario, devices) in [
            // An explicit profile does not imply a physical NIC must be present.
            ("confirmed empty inventory", Vec::new()),
            // Managed DPUs retain their separate firmware ownership.
            ("only the managed DPU", vec![managed_dpu]),
        ] {
            assert_eq!(
                select_cards(&host, &devices, &catalog),
                Plan::Selected(Vec::new()),
                "{scenario}"
            );
        }
    }

    /// The GUID and slot can still match after an operator changes the base MAC.
    /// A saved lockdown key is derived for the original MAC and must not be used.
    #[test]
    fn frozen_lockdown_key_stays_bound_to_the_observed_mac() {
        use model::machine::nic_firmware::NicFirmwareLockdownPolicy;

        let mut host: HostMachine = machine_snapshot::host_machine().into();
        host.status.interfaces.clear();
        let device = card(1);
        let mut target = fixtures::target();
        target.selector = NicFirmwareCardSelector::Guid(device.base_guid.clone().unwrap());
        target.original_lockdown = NicFirmwareLockdownPolicy::Locked {
            ikm_version: 1,
            mac_address: device.base_mac.unwrap(),
        };
        let now = chrono::Utc::now();
        host.status.mlx_device_observation = Some(MlxDeviceObservation {
            observed_at: now,
            received_at: Some(now),
            devices: vec![device],
        });
        assert!(target_still_owned(&host, &target));
        host.status.mlx_device_observation.as_mut().unwrap().devices[0].base_mac = card(2).base_mac;
        assert!(!target_still_owned(&host, &target));
        target.original_lockdown = NicFirmwareLockdownPolicy::Unlocked;
        assert!(target_still_owned(&host, &target));
        // A receipt from Core cannot make pre-reboot hardware current.
        host.status.last_reboot_time = Some(now);
        assert!(!target_still_owned(&host, &target));
    }

    /// Before a mutation, a peer with an unknown PCI address must be excluded by usable hardware evidence.
    #[test]
    fn mutation_recheck_requires_a_valid_identifier_to_exclude_a_peer() {
        carbide_test_support::value_scenarios!(
            run = |part_number: String| {
                let mut host: HostMachine = machine_snapshot::host_machine().into();
                host.status.interfaces.clear();
                let mut peer = card(2);
                peer.pci_name.clear();
                peer.part_number = Some(part_number);
                let now = chrono::Utc::now();
                host.status.mlx_device_observation = Some(MlxDeviceObservation {
                    observed_at: now,
                    received_at: Some(now),
                    devices: vec![card(1), peer],
                });
                target_still_owned(&host, &fixtures::target())
            };
            "the peer shares the target's PSID and has no reported PCI address" {
                "different-part".to_string() => true,
                "x".repeat(257) => false,
            }
        );
    }

    /// A management MAC can differ from the reported PF. Accept the host card
    /// only after locating its attached DPU on another physical slot.
    #[test]
    fn separate_physical_slot_excludes_the_attached_dpu() {
        let mut host: HostMachine = machine_snapshot::host_machine().into();
        let mut devices = [card(1), card(2)];
        let mut attachment = MachineInterfaceSnapshot::mock_with_mac(devices[1].base_mac.unwrap());
        attachment.attached_dpu_machine_id = Some(machine_snapshot::dpu_machine_id(0));
        host.status.interfaces = vec![attachment];
        let catalog = site_catalog();
        assert!(
            matches!(select_cards(&host, &devices[..1], &catalog), Plan::NeedInventory(reason) if reason.contains("DPU"))
        );
        let Plan::Selected(cards) = select_cards(&host, &devices, &catalog) else {
            panic!("expected only the host NIC")
        };
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].pci_name, "0000:01:00.0");
        // Two functions on one card share the reset even with different GUIDs.
        devices[1].pci_name = "0000:01:00.1".into();
        assert!(
            matches!(select_cards(&host, &devices, &catalog), Plan::NeedInventory(reason) if reason.contains("share NIC slot"))
        );
    }
}
