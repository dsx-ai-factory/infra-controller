// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Recheck the discovered host under the update manager's existing transaction.
//! Until it commits a frozen operation, Scout may only read inventory and lock status.

use std::collections::HashSet;

use carbide_libmlx_model::device::identity::normalize_pci_address;
use carbide_libmlx_model::firmware::FirmwareDeliveryMode;
use carbide_uuid::machine::HostMachineId;
use model::machine::nic_firmware::{
    NicFirmwareBaseline, NicFirmwareBaselineCard, NicFirmwareBaselineContinuation,
    NicFirmwareExecutionOptions, NicFirmwareLockdownPolicy, NicFirmwareLockdownProgress,
    NicFirmwareLockdownStatus, NicFirmwareOperation, NicFirmwarePhase, NicFirmwarePlatform,
    NicFirmwarePreparation, NicFirmwarePreparationDiagnostic, NicFirmwarePreparationTarget,
    NicFirmwarePurpose, NicFirmwareTarget,
};
use model::machine::status::{MlxDeviceObservation, managed_dpu_machine_ids};
use model::machine::{HostMachine, MachineState, ManagedHostState};
use model::nic_firmware::{
    NicFirmwareCardSelector, NicFirmwareHardware, NicFirmwareProfile, NicFirmwareProfileId,
    NicFirmwareSelections, resolve_nic_firmware,
};
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::db_read::DbReader;
use crate::{ConditionalWrite, DatabaseError, DatabaseResult};

/// Save approved cards and outstanding restoration obligations on the existing
/// host row locked by the caller's state transition.
pub async fn store_baseline(
    txn: &mut PgConnection,
    host: HostMachineId,
    baseline: &NicFirmwareBaseline,
) -> DatabaseResult<()> {
    let query = "UPDATE machines SET nic_firmware_baseline = $2 WHERE id = $1";
    sqlx::query(query)
        .bind(host)
        .bind((baseline != &NicFirmwareBaseline::default()).then_some(Json(baseline)))
        .execute(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Store the accepted inventory together with the transition to lockdown
/// restoration. The caller locks the current host and verifies its initialized
/// baseline before adding evidence to that record.
pub async fn store_verified_inventory(
    txn: &mut PgConnection,
    host: HostMachineId,
    verified: &model::machine::nic_firmware::NicFirmwareVerifiedInventory,
) -> DatabaseResult<()> {
    let query = "UPDATE machines SET nic_firmware_baseline = jsonb_set(nic_firmware_baseline, '{verified_inventory}', $2) WHERE id=$1";
    sqlx::query(query)
        .bind(host)
        .bind(Json(verified))
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// Begin the one initial hardware lifecycle under the caller's host lock. Preserve
/// card approvals and restoration duties when a reset re-enters hardware ingestion.
pub async fn set_initial_discovery(
    txn: &mut PgConnection,
    host: HostMachineId,
) -> DatabaseResult<()> {
    let query = "UPDATE machines SET nic_firmware_baseline = (COALESCE(nic_firmware_baseline, $2) - 'verified_inventory' - 'pending_firmware_write' - 'current_siblings' - 'rediscover_after_flash') || jsonb_build_object('initial_discovery', true, 'preparation_checked', false) WHERE id=$1";
    sqlx::query(query)
        .bind(host)
        .bind(Json(NicFirmwareBaseline::default()))
        .execute(txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(())
}

/// What must finish before a host can enter Ready.
pub enum ReadyQualification {
    Complete,
    WaitingForMlxConfig,
    CheckBaseline,
}

/// Read the approvals and the command that can invalidate them under the
/// same host lock used to settle the command.
pub async fn lock_ready_qualification(
    txn: &mut crate::Transaction<'_>,
    host: HostMachineId,
) -> DatabaseResult<ReadyQualification> {
    use model::hardware_dispatch::HardwareDispatch;

    let query = "SELECT nic_firmware_baseline, hardware_dispatch FROM machines WHERE id=$1 FOR NO KEY UPDATE";
    let (baseline, dispatch): (
        Option<Json<NicFirmwareBaseline>>,
        Option<Json<HardwareDispatch>>,
    ) = sqlx::query_as(query)
        .bind(host)
        .fetch_one(txn.as_mut())
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let Some(baseline) = baseline else {
        return Ok(ReadyQualification::Complete);
    };
    if baseline
        .cards
        .iter()
        .any(|card| card.resolution.entry.device_config.is_some())
        && dispatch.is_some_and(|d| d.is_pending() && d.owner.writes_host_mlxconfig(host))
    {
        return Ok(ReadyQualification::WaitingForMlxConfig);
    }
    Ok(if baseline.needs_discovery_check() {
        ReadyQualification::CheckBaseline
    } else {
        ReadyQualification::Complete
    })
}

/// A notification can also mean a slot was released. Check for any waiting host
/// before loading the fleet snapshots needed to calculate the shared budget.
pub async fn pending_hosts(db: impl DbReader<'_>) -> DatabaseResult<Vec<HostMachineId>> {
    use carbide_uuid::machine::MachineType;
    let query = "SELECT id FROM machines WHERE (id LIKE $1 OR id LIKE $2) AND controller_state->>'state' = 'checkingnicfirmware'";
    sqlx::query_scalar(query)
        .bind(format!("{}%", MachineType::Host.id_prefix()))
        .bind(format!("{}%", MachineType::PredictedHost.id_prefix()))
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// A queued reprovision reserves its host. An unstarted request on a host still
/// checking its NICs cannot run until that host leaves preparation.
#[derive(sqlx::FromRow)]
pub struct ReprovisionReservation {
    pub host_id: HostMachineId,
    runnable: bool,
}

/// Count host and attached-DPU requests together so a machine reserves one slot.
pub async fn reprovision_hosts(
    db: impl DbReader<'_>,
) -> DatabaseResult<Vec<ReprovisionReservation>> {
    let query = "WITH requests(host_id, started) AS (
        SELECT id, host_reprovisioning_requested->>'started_at' IS NOT NULL FROM machines
        WHERE host_reprovisioning_requested IS NOT NULL
        UNION ALL
        SELECT i.machine_id, d.reprovisioning_requested->>'started_at' IS NOT NULL
        FROM machines d JOIN machine_interfaces i ON i.attached_dpu_machine_id=d.id
        WHERE d.reprovisioning_requested IS NOT NULL AND i.interface_type != 'Bmc' AND i.machine_id != d.id
    )
    SELECT r.host_id, bool_or(r.started OR h.controller_state->>'state' IS DISTINCT FROM 'checkingnicfirmware') AS runnable
    FROM requests r JOIN machines h ON h.id=r.host_id GROUP BY r.host_id";
    sqlx::query_as(query)
        .fetch_all(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

/// Check the saved selection against authoritative current inventory. A disabled
/// site can finish its original qualification without consulting mutable policies.
pub fn approved_cards_are_current(host: &HostMachine, baseline: &NicFirmwareBaseline) -> bool {
    approved_cards_match(host, baseline, &baseline.checked_cards)
}

fn approved_cards_match(
    host: &HostMachine,
    baseline: &NicFirmwareBaseline,
    selectors: &[NicFirmwareCardSelector],
) -> bool {
    let Some(observation) = &host.status.mlx_device_observation else {
        return false;
    };
    let Some(received_at) = observation.received_at else {
        return false;
    };
    // Scout reports its boot before it publishes current inventory. A report
    // from the previous boot cannot confirm the cards after platform setup.
    if host
        .status
        .last_reboot_time
        .is_some_and(|boot| observation.observed_at <= boot || received_at <= boot)
        || host
            .status
            .hardware_dispatch
            .as_ref()
            .is_some_and(|dispatch| {
                dispatch.settled_at.is_none_or(|settled| {
                    received_at <= settled || observation.observed_at <= settled
                })
            })
    {
        return false;
    }
    selectors.iter().all(|selector| {
        let Some(card) = baseline
            .cards
            .iter()
            .find(|card| &card.selector == selector || &card.physical_identity() == selector)
        else {
            return false;
        };
        let Ok((index, _)) = model::machine::nic_firmware::unique_card_slot(
            &card.physical_identity(),
            &observation.devices,
        ) else {
            return false;
        };
        let device = &observation.devices[index];
        let firmware = &card.resolution.entry.firmware;
        received_at >= card.received_at
            && observation.observed_at >= card.observed_at
            && device.part_number.as_ref() == Some(&firmware.part_number)
            && device.psid.as_ref() == Some(&firmware.psid)
            && device.fw_version_current.as_ref() == Some(&firmware.version)
            && device.fw_version_running.as_ref() == Some(&firmware.version)
    })
}

/// Recheck the one-use completion marker against current selected hardware.
/// A new bundle or a replacement card during platform qualification needs another check.
pub async fn selection_is_current<DB>(db: &mut DB, host: &HostMachine) -> DatabaseResult<bool>
where
    for<'db> &'db mut DB: DbReader<'db>,
{
    if !has_policy(&mut *db, host).await? {
        return Ok(host
            .status
            .nic_firmware_baseline
            .as_ref()
            .is_none_or(|baseline| {
                !baseline.qualification_required || approved_cards_are_current(host, baseline)
            }));
    }
    let Some(observation) = host.status.mlx_device_observation.as_ref() else {
        return Ok(false);
    };
    let Ok(plan) = plan(db, host, &[], observation).await? else {
        return Ok(false);
    };
    let Some(baseline) = &host.status.nic_firmware_baseline else {
        return Ok(false);
    };
    Ok(approved_cards_are_current(host, baseline)
        && plan.updates.is_empty()
        && plan.current.iter().all(|new| {
            baseline.cards.iter().any(|old| {
                old.physical_identity() == new.physical_identity()
                    && old.resolution == new.resolution
            })
        }))
}

async fn has_policy(db: impl DbReader<'_>, host: &HostMachine) -> DatabaseResult<bool> {
    if host.config.nic_firmware_profile_id.is_some()
        || !host.config.nic_firmware_card_selections.is_empty()
    {
        return Ok(true);
    }
    let query = "SELECT EXISTS (SELECT 1 FROM nic_firmware_site_defaults)";
    sqlx::query_scalar(query)
        .fetch_one(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))
}

struct Plan {
    current: Vec<NicFirmwareBaselineCard>,
    updates: Vec<NicFirmwarePreparationTarget>,
}

/// Hardware can return better evidence on the next request. An incompatible catalog
/// selection needs an operator edit and does not warrant continuous Scout inventory.
#[derive(Debug)]
enum PlanError {
    Inventory(String),
    Selection(String),
}

impl PlanError {
    fn inventory(reason: impl Into<String>) -> Self {
        Self::Inventory(reason.into())
    }
}

type SiteSelection = (String, String, NicFirmwareProfileId);

#[derive(sqlx::FromRow)]
struct SelectedCatalog {
    #[sqlx(json)]
    sites: Vec<SiteSelection>,
    #[sqlx(json)]
    profiles: Vec<NicFirmwareProfile>,
    incomplete_match: bool,
}

/// Resolve against a single statement snapshot. Profile writers take catalog locks before
/// machine locks, so a reader holding the machine must never acquire a catalog row lock.
async fn plan(
    db: impl DbReader<'_>,
    host: &HostMachine,
    candidates: &[NicFirmwarePreparationTarget],
    observation: &MlxDeviceObservation,
) -> DatabaseResult<Result<Plan, PlanError>> {
    let (parts, psids): (Vec<_>, Vec<_>) = observation
        .devices
        .iter()
        .filter(|d| managed_dpu_machine_ids(d.base_mac, &host.status.interfaces).is_empty())
        .map(|d| (d.part_number.as_deref(), d.psid.as_deref()))
        .unzip();
    let explicit: Vec<_> = host
        .config
        .nic_firmware_profile_id
        .iter()
        .chain(
            host.config
                .nic_firmware_card_selections
                .iter()
                .map(|pin| &pin.profile_id),
        )
        .cloned()
        .collect();
    // An incomplete card needs a new collection only if a site selection could
    // apply. Its possible matches need neither their profile configs nor their rows.
    let query = r#"
        WITH hardware AS (
            SELECT DISTINCT * FROM unnest($1::text[], $2::text[]) h(part_number, psid)
        ), defaults AS (
            SELECT d.part_number, d.psid, d.profile_id FROM nic_firmware_site_defaults d
            JOIN hardware USING (part_number, psid)
        )
        SELECT COALESCE((SELECT jsonb_agg(jsonb_build_array(part_number, psid, profile_id))
                         FROM defaults), '[]') AS sites,
               COALESCE((SELECT jsonb_agg(p) FROM nic_firmware_profiles p
                         WHERE id = ANY($3) OR id IN (SELECT profile_id FROM defaults)), '[]') AS profiles,
               EXISTS (SELECT 1 FROM hardware h JOIN nic_firmware_site_defaults d
                       ON (h.part_number IS NULL OR d.part_number = h.part_number)
                       AND (h.psid IS NULL OR d.psid = h.psid)
                       WHERE h.part_number IS NULL OR h.psid IS NULL) AS incomplete_match
    "#;
    let catalog = sqlx::query_as::<_, SelectedCatalog>(query)
        .bind(parts)
        .bind(psids)
        .bind(explicit)
        .fetch_one(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    if catalog.incomplete_match {
        return Ok(Err(PlanError::inventory(
            "selected NIC lacks complete part number and PSID evidence",
        )));
    }
    Ok(select_cards(
        host,
        candidates,
        observation,
        &catalog.sites,
        &catalog.profiles,
    ))
}

/// Compare the physical cards in this inventory to operator selections. Only cards
/// with an exact match, or an explicit selection that cannot be satisfied, affect preparation.
fn select_cards(
    host: &HostMachine,
    candidates: &[NicFirmwarePreparationTarget],
    observation: &MlxDeviceObservation,
    sites: &[SiteSelection],
    profiles: &[NicFirmwareProfile],
) -> Result<Plan, PlanError> {
    let mut current = Vec::new();
    let mut updates = Vec::new();
    let received_at = observation
        .received_at
        .ok_or_else(|| PlanError::inventory("waiting for a timestamped NIC inventory"))?;
    let pins = &host.config.nic_firmware_card_selections;
    for pin in pins {
        pin.selector
            .device_index(&observation.devices)
            .map_err(|error| PlanError::inventory(error.to_string()))?;
    }
    let mut eligible_card = false;
    for device in &observation.devices {
        let mut matching = pins.iter().filter(|pin| pin.selector.matches(device));
        let pinned = matching.next();
        if matching.next().is_some() {
            return Err(PlanError::Selection(
                "multiple card selections identify the same NIC".into(),
            ));
        }
        let dpu = !managed_dpu_machine_ids(device.base_mac, &host.status.interfaces).is_empty();
        let machine_pin = host.config.nic_firmware_profile_id.as_ref();
        if dpu && pinned.is_none() {
            continue;
        }
        if dpu {
            return Err(PlanError::Selection(
                "explicit NIC selection identifies a managed DPU".into(),
            ));
        }
        eligible_card = true;
        let (Some(part_number), Some(psid)) = (&device.part_number, &device.psid) else {
            if pinned.is_some() || machine_pin.is_some() {
                return Err(PlanError::inventory(
                    "selected NIC lacks complete part number and PSID evidence",
                ));
            }
            continue;
        };
        let selection = NicFirmwareSelections {
            card: pinned.map(|pin| &pin.profile_id),
            machine: machine_pin,
            site: sites
                .iter()
                .find(|(pn, id, _)| pn == part_number && id == psid)
                .map(|(_, _, id)| id),
        };
        let hardware = NicFirmwareHardware {
            part_number: part_number.clone(),
            psid: psid.clone(),
        };
        let Some(resolution) = resolve_nic_firmware(&hardware, profiles, selection, None)
            .map_err(|error| PlanError::Selection(error.to_string()))?
        else {
            continue;
        };
        // This flow verifies firmware versions. A profile that requires mlxconfig
        // parameters needs a separate way to apply and verify them after flashing.
        if resolution.entry.device_config.is_some() {
            return Err(PlanError::Selection(format!(
                "select a firmware-only entry for {part_number}/{psid} during initial host preparation (profile {} requires mlxconfig parameters)",
                resolution.profile_id
            )));
        }
        let guid = device
            .base_guid
            .clone()
            .map(NicFirmwareCardSelector::Guid)
            .and_then(|id| id.validate().ok());
        let mac = device
            .base_mac
            .map(NicFirmwareCardSelector::Mac)
            .and_then(|id| id.validate().ok());
        let selector = pinned
            .map(|pin| pin.selector.clone())
            .or(mac)
            .or_else(|| guid.clone())
            .ok_or_else(|| PlanError::inventory("selected NIC lacks a physical identity"))?;
        let pci_name = validate_card_slot(host, observation, &selector, device)
            .map_err(PlanError::inventory)?;
        let (Some(installed), Some(running)) =
            (&device.fw_version_current, &device.fw_version_running)
        else {
            return Err(PlanError::inventory(
                "selected NIC lacks installed and running firmware evidence",
            ));
        };
        let baseline = host.status.nic_firmware_baseline.as_ref();
        // A GUID approval can outlive its pin. Without that GUID on this report,
        // a compatible MAC-selected card could be the one already approved.
        if guid.is_none()
            && baseline.is_some_and(|b| {
                b.cards.iter().any(|card| {
                    let identity = card.physical_identity();
                    let firmware = &card.resolution.entry.firmware;
                    matches!(identity, NicFirmwareCardSelector::Guid(_))
                        && (card.selector == selector
                            || (&firmware.part_number == part_number && &firmware.psid == psid))
                        && identity.device_index(&observation.devices).is_err()
                })
            })
        {
            return Err(PlanError::inventory(
                "selected NIC lacks its previously observed hardware GUID",
            ));
        }
        let dirty = baseline.is_some_and(|b| {
            b.restoration_targets
                .iter()
                .any(|s| b.restoration_identity(s).matches(device))
        });
        let approved = baseline.and_then(|b| {
            b.cards
                .iter()
                .find(|c| c.physical_identity().matches(device))
        });
        // Version readback can establish an initial firmware-only baseline. Once
        // we know different bytes were approved, or a write may have run, the
        // same displayed version no longer proves the requested bundle.
        let bundle_current = approved
            .is_none_or(|card| card.resolution.entry.image.sha256 == resolution.entry.image.sha256);
        if installed == &resolution.entry.firmware.version
            && running == installed
            && bundle_current
            && !dirty
        {
            current.push(NicFirmwareBaselineCard {
                base_guid: device.base_guid.clone().filter(|guid| {
                    NicFirmwareCardSelector::Guid(guid.clone())
                        .validate()
                        .and_then(|id| id.device_index(&observation.devices))
                        .is_ok()
                }),
                selector,
                resolution,
                observed_at: observation.observed_at,
                received_at,
            });
        } else {
            // Policy can select the card by MAC. A confirmed hardware GUID stays
            // with the physical card even if a replacement later takes its MAC and BDF.
            let selector = guid.unwrap_or(selector);
            let lockdown = candidates
                .iter()
                .find(|target| {
                    target.selector == selector
                        && target.pci_name == pci_name
                        && target.resolution == resolution
                })
                .and_then(|target| target.lockdown);
            updates.push(NicFirmwarePreparationTarget {
                selector,
                pci_name,
                resolution,
                lockdown,
            });
        }
    }
    if !eligible_card && host.config.nic_firmware_profile_id.is_some() {
        return Err(PlanError::inventory(
            "selected NIC profile has no observed eligible hardware",
        ));
    }
    updates.sort_by(|left, right| left.pci_name.cmp(&right.pci_name));
    Ok(Plan { current, updates })
}

/// Recheck the reset scope for an initial update if the host has attached DPUs.
/// The saved operation can still be observed or restored when topology changes.
pub fn target_ownership_error(
    host: &HostMachine,
    operation: &NicFirmwareOperation,
) -> Option<String> {
    if !matches!(
        operation.purpose,
        NicFirmwarePurpose::Baseline {
            continuation: NicFirmwareBaselineContinuation::InitialPreparation { .. }
        }
    ) || !matches!(
        operation.phase,
        NicFirmwarePhase::ObservingSupervisor { .. }
            | NicFirmwarePhase::Unlocking { .. }
            | NicFirmwarePhase::UpdatingFirmware { .. }
    ) || !host
        .status
        .interfaces
        .iter()
        .any(|iface| iface.attached_dpu_machine_id.is_some())
    {
        return None;
    }
    let target = operation.current_target()?;
    let Some(observation) = &host.status.mlx_device_observation else {
        return Some("cannot exclude attached DPUs without NIC inventory".into());
    };
    let identity = &target.selector;
    let scope = identity
        .device_index(&observation.devices)
        .map_err(|e| e.to_string())
        .and_then(|index| {
            let device = &observation.devices[index];
            if !managed_dpu_machine_ids(device.base_mac, &host.status.interfaces).is_empty() {
                return Err("selected NIC belongs to a managed DPU".into());
            }
            validate_card_slot(host, observation, identity, device)
        });
    match scope {
        Ok(address) if address == target.pci_name => None,
        Ok(_) => Some("selected NIC has moved from its saved PCI address".into()),
        Err(reason) => Some(reason),
    }
}

/// Verify the card's physical identity and the scope of a card reset before
/// declaring the card current or authorizing a change to any PCI function.
fn validate_card_slot(
    host: &HostMachine,
    observation: &MlxDeviceObservation,
    selector: &NicFirmwareCardSelector,
    device: &carbide_libmlx_model::device::info::MlxDeviceInfo,
) -> Result<String, String> {
    let (_, address) =
        model::machine::nic_firmware::unique_card_slot(selector, &observation.devices)?;
    let slot = &address[..10];
    if !device
        .base_mac
        .is_some_and(|mac| NicFirmwareCardSelector::Mac(mac).validate().is_ok())
        && host
            .status
            .interfaces
            .iter()
            .any(|iface| iface.attached_dpu_machine_id.is_some())
    {
        return Err("cannot exclude a managed DPU without a valid host interface MAC".into());
    }
    let attachments = host.associated_dpu_machine_ids();
    if !attachments.is_empty() {
        let host_pf = device.base_mac.is_some_and(|mac| {
            host.status.interfaces.iter().any(|iface| {
                iface.interface_type == model::machine_interface::InterfaceType::Data
                    && iface.mac_address == mac
                    && iface.attached_dpu_machine_id.is_none()
            })
        });
        // A management MAC can be a site-explorer fallback. Unmatched is
        // unknown unless the selected host PF or every attached DPU can be
        // positively identified on a different observed slot.
        if !host_pf
            && !attachments.iter().all(|dpu| {
                observation.devices.iter().any(|other| {
                    managed_dpu_machine_ids(other.base_mac, &host.status.interfaces).as_slice()
                        == [*dpu]
                        && other.base_mac.is_some_and(|m| {
                            NicFirmwareCardSelector::Mac(m)
                                .device_index(&observation.devices)
                                .is_ok()
                        })
                        && normalize_pci_address(&other.pci_name)
                            .is_some_and(|bdf| !bdf.starts_with(slot))
                })
            })
        {
            return Err("cannot exclude an attached managed DPU from the selected NIC slot".into());
        }
    }
    Ok(address)
}

/// Mutable site policy for a manager pass. The committed operation owns a copy
/// of its execution options and delivery mode, so later edits only affect new work.
pub struct PreparationPolicy<'a> {
    /// Whether new preparation can reserve a host update slot.
    pub enabled: bool,
    /// Qualified host/card pairs and execution choices.
    pub platforms: &'a [NicFirmwarePlatform],
    /// Firmware pairs already managed by SVPC at this site.
    pub legacy_pairs: &'a [(String, String)],
    /// Artifact delivery mode to freeze with each operation.
    pub delivery: FirmwareDeliveryMode,
}

/// Whether this host can use an update slot in the current manager pass.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UpdateSlot<'a> {
    Available {
        /// Distinct hosts already charged against the manager's pass.
        counted: &'a HashSet<HostMachineId>,
        /// How many more physical hosts may start, including this one.
        remaining: i32,
        /// This host can use a larger allowance only while its own reprovision is queued.
        uses_reprovision: bool,
    },
    Full,
    /// A NIC occupies the last slot. Recheck live reprovision requests before releasing a host.
    FullWithActiveNic,
    /// Check whether a queued reprovision will stay behind a valid NIC update.
    CheckReprovision,
}

/// Only a committed state change is published to controller listeners.
pub enum PreparationCheck {
    Unchanged,
    Changed(Box<ManagedHostState>),
    /// Leaving preparation allows the queued host or DPU reprovision to use this slot.
    ReleasedReprovision(Box<ManagedHostState>),
    /// The manager can recheck this host after counting other reprovisions.
    RequiresSlot,
}

/// Check this candidate under the manager's shared budget and the host/attached-DPU
/// locks. Only a newly committed operation occupies an update slot.
pub async fn check(
    txn: &mut PgConnection,
    id: HostMachineId,
    version: config_version::ConfigVersion,
    mut preparation: NicFirmwarePreparation,
    slot: UpdateSlot<'_>,
    policy: &PreparationPolicy<'_>,
) -> DatabaseResult<PreparationCheck> {
    // A selection edit can drop targets still awaiting lockdown status. Take
    // the cache lock if any previously checked target could start this pass.
    if policy.enabled
        && matches!(slot, UpdateSlot::Available { .. })
        && preparation.targets.iter().any(|t| t.lockdown.is_some())
    {
        crate::nic_firmware_artifact::lock_retention_for_update(txn).await?;
    }
    let purpose = NicFirmwarePurpose::Baseline {
        continuation: NicFirmwareBaselineContinuation::InitialPreparation {
            skip_reboot_wait: preparation.skip_reboot_wait,
        },
    };
    if !matches!(
        crate::machine::prepare_nic_firmware_completion(txn, &id, version, &purpose).await?,
        ConditionalWrite::Applied(())
    ) {
        return Ok(PreparationCheck::Unchanged);
    }
    let Some(host) = crate::machine::find_one(&mut *txn, &id, Default::default()).await? else {
        return Ok(PreparationCheck::Unchanged);
    };
    // The machine controller owns the reset or decommission handoff and checks
    // for unfinished hardware work before leaving preparation.
    if host.decommission_requested
        || host
            .reset_requested
            .as_ref()
            .is_some_and(|request| request.started_at.is_none())
    {
        return Ok(PreparationCheck::Unchanged);
    }
    let resume = ManagedHostState::HostInit {
        machine_state: MachineState::Discovered {
            // Discovered already observed its reboot before queuing this check.
            // Writing a new state version must not request that reboot again.
            skip_reboot_wait: true,
        },
    };
    let previous = preparation.clone();
    let dispatch = host.status.hardware_dispatch.as_ref();
    if preparation.observed_dispatch != dispatch.map(|d| d.token) {
        preparation.targets.clear();
        preparation.diagnostic = None;
        preparation.observed_dispatch = dispatch.map(|d| d.token);
    }
    let decision = if policy.enabled {
        evaluate(
            txn,
            &host,
            &mut preparation,
            matches!(
                slot,
                UpdateSlot::Available { .. } | UpdateSlot::CheckReprovision
            ),
            policy,
            purpose,
        )
        .await?
    } else if host
        .status
        .nic_firmware_baseline
        .as_ref()
        .is_some_and(|b| !b.restoration_targets.is_empty())
    {
        Decision::waiting(
            "NIC updates are disabled while a previous hardware change requires restoration",
        )
    } else if let Some(baseline) = host
        .status
        .nic_firmware_baseline
        .as_ref()
        .filter(|b| b.qualification_required)
    {
        // A disabled site can request current inventory for its already-qualified
        // cards. Never reserve a slot or start another firmware operation here.
        if baseline.preparation_checked && !approved_cards_are_current(&host, baseline) {
            let fresh = host
                .status
                .mlx_device_observation
                .as_ref()
                .filter(|report| report.observed_at >= preparation.requested_at);
            preparation.retry_inventory_after = fresh.map(|report| report.observed_at);
            Decision::waiting("waiting for current inventory of the previously approved NICs")
        } else {
            Decision::Ready {
                baseline: baseline.clone(),
                operation: None,
            }
        }
    } else {
        Decision::Resume
    };
    // The manager's fleet snapshot predates this transaction. Both the host and
    // its attached DPUs are locked now, so this includes newly queued reprovisions.
    let releases_reprovision = if matches!(
        decision,
        Decision::Resume
            | Decision::Ready {
                operation: None,
                ..
            }
    ) {
        let query = "SELECT EXISTS (SELECT 1 FROM machine_interfaces i JOIN machines d ON d.id=i.attached_dpu_machine_id
            WHERE i.machine_id=$1 AND i.interface_type != 'Bmc' AND d.reprovisioning_requested IS NOT NULL)";
        host.host_reprovision_requested.is_some()
            || sqlx::query_scalar::<_, bool>(query)
                .bind(id)
                .fetch_one(&mut *txn)
                .await
                .map_err(|e| DatabaseError::query(query, e))?
    } else {
        false
    };
    // The artifact and machine locks can take time. Account for manual work
    // committed on other hosts during that wait, before saving the NIC baseline.
    let mut capacity_used = releases_reprovision && slot == UpdateSlot::FullWithActiveNic;
    if let UpdateSlot::Available {
        counted,
        remaining,
        uses_reprovision,
    } = slot
        && matches!(
            decision,
            Decision::Ready {
                operation: Some(_),
                ..
            }
        )
    {
        let live = reprovision_hosts(&mut *txn).await?;
        let additional = live
            .iter()
            .filter(|r| r.runnable && r.host_id != id && !counted.contains(&r.host_id))
            .count();
        capacity_used = additional >= remaining as usize
            || (uses_reprovision && !live.iter().any(|r| r.host_id == id));
    }
    let decision = if capacity_used {
        Decision::waiting("waiting for shared host update capacity")
    } else {
        decision
    };
    let next = match decision {
        Decision::Resume => resume,
        Decision::Wait(reason) => {
            preparation.diagnostic = Some(reason);
            if previous == preparation {
                return Ok(PreparationCheck::Unchanged);
            }
            ManagedHostState::CheckingNicFirmware { preparation }
        }
        Decision::Ready {
            operation: Some(_), ..
        } if slot == UpdateSlot::CheckReprovision => return Ok(PreparationCheck::RequiresSlot),
        Decision::Ready {
            mut baseline,
            operation,
        } => {
            let started = operation.is_some();
            let already_qualified = baseline.preparation_checked;
            baseline.preparation_checked = !started;
            store_baseline(txn, id, &baseline).await?;
            match operation {
                Some(operation) => ManagedHostState::NicFirmwareUpdating {
                    operation: *operation,
                },
                None if baseline.qualification_required && !already_qualified => {
                    ManagedHostState::HostInit {
                        machine_state: MachineState::WaitingForPlatformConfiguration {
                            retry_count: 0,
                        },
                    }
                }
                None => resume,
            }
        }
    };
    crate::machine::update_state(txn, &id, &next).await?;
    Ok(
        if releases_reprovision && matches!(next, ManagedHostState::HostInit { .. }) {
            PreparationCheck::ReleasedReprovision(Box::new(next))
        } else {
            PreparationCheck::Changed(Box::new(next))
        },
    )
}

enum Decision {
    /// The rollout is off and this host has no outstanding qualification.
    Resume,
    Wait(NicFirmwarePreparationDiagnostic),
    Ready {
        baseline: NicFirmwareBaseline,
        operation: Option<Box<NicFirmwareOperation>>,
    },
}

impl Decision {
    fn waiting(reason: impl Into<String>) -> Self {
        Self::Wait(NicFirmwarePreparationDiagnostic::Waiting(reason.into()))
    }
}

/// Read eligibility while the host is locked. A missing observation, invalid selection,
/// or busy platform belongs to this host; a database failure aborts the transaction.
async fn evaluate(
    txn: &mut PgConnection,
    host: &HostMachine,
    pending: &mut NicFirmwarePreparation,
    capacity: bool,
    policy: &PreparationPolicy<'_>,
    purpose: NicFirmwarePurpose,
) -> DatabaseResult<Decision> {
    let mut baseline = host
        .status
        .nic_firmware_baseline
        .clone()
        .unwrap_or_default();
    // Missing MFT inventory cannot hold an unconfigured host with nothing to restore.
    if baseline.restoration_targets.is_empty() && !has_policy(&mut *txn, host).await? {
        if baseline.qualification_required {
            if !approved_cards_are_current(host, &baseline) {
                let fresh = host
                    .status
                    .mlx_device_observation
                    .as_ref()
                    .filter(|report| report.observed_at >= pending.requested_at);
                pending.retry_inventory_after = fresh.map(|report| report.observed_at);
                return Ok(Decision::waiting(
                    "waiting for current inventory of the previously approved NICs",
                ));
            }
        } else {
            baseline.checked_cards.clear();
        }
        return Ok(Decision::Ready {
            baseline,
            operation: None,
        });
    }
    let query =
        "SELECT COALESCE(bool_or(d.reprovisioning_requested->>'started_at' IS NOT NULL), false)
                FROM machine_interfaces i JOIN machines d ON d.id=i.attached_dpu_machine_id
                WHERE i.machine_id=$1 AND i.interface_type != 'Bmc'";
    let dpu_updating: bool = sqlx::query_scalar(query)
        .bind(host.id)
        .fetch_one(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let dispatch = host.status.hardware_dispatch.as_ref();
    if dpu_updating
        || dispatch.is_some_and(|d| d.is_pending())
        // Queued maintenance is serviced from Ready, after preparation.
        || host.reset_requested.is_some()
        || host
            .host_reprovision_requested
            .as_ref()
            .is_some_and(|r| r.started_at.is_some())
    {
        pending.targets.clear();
        return Ok(Decision::waiting(
            "waiting for other host hardware work to settle",
        ));
    }
    let barrier = pending.inventory_not_before(dispatch, host.status.last_reboot_time);
    let Some(observation) = host
        .status
        .mlx_device_observation
        .as_ref()
        .filter(|o| o.observed_at > barrier && o.received_at.is_some_and(|t| t > barrier))
    else {
        pending.targets.clear();
        if pending.retry_inventory_after.is_some()
            && let Some(reason) = &pending.diagnostic
        {
            return Ok(Decision::Wait(reason.clone()));
        }
        return Ok(Decision::waiting(
            "waiting for fresh whole-host NIC inventory",
        ));
    };
    if pending.preflight_inventory_received_at != observation.received_at {
        pending.targets.clear();
        pending.preflight_inventory_received_at = observation.received_at;
    }
    let plan = match plan(&mut *txn, host, &pending.targets, observation).await? {
        Ok(plan) => plan,
        Err(error) => {
            pending.targets.clear();
            let reason = match error {
                PlanError::Inventory(reason) => {
                    pending.retry_inventory_after = Some(observation.observed_at);
                    reason
                }
                PlanError::Selection(reason) => reason,
            };
            return Ok(Decision::waiting(reason));
        }
    };
    let overlaps_legacy_firmware = plan
        .current
        .iter()
        .map(|card| &card.resolution.entry.firmware)
        .chain(
            plan.updates
                .iter()
                .map(|card| &card.resolution.entry.firmware),
        )
        .any(|firmware| {
            policy.legacy_pairs.iter().any(|(part_number, psid)| {
                part_number == &firmware.part_number && psid == &firmware.psid
            })
        });
    if overlaps_legacy_firmware {
        pending.targets.clear();
        return Ok(Decision::waiting(
            "selected card also has a legacy SuperNIC firmware profile",
        ));
    }
    let selected: Vec<_> = plan
        .current
        .iter()
        .map(|card| card.physical_identity())
        .chain(plan.updates.iter().map(|card| card.selector.clone()))
        .collect();
    // Removing one of several pins during platform qualification does not erase
    // the requirement to verify the physical card we just changed.
    let mut retained = Vec::new();
    if baseline.qualification_required {
        for selector in &baseline.checked_cards {
            let identity = baseline.restoration_identity(selector);
            if !identity
                .device_index(&observation.devices)
                .is_ok_and(|i| selected.iter().any(|s| s.matches(&observation.devices[i])))
            {
                retained.push(identity);
            }
        }
        if !approved_cards_match(host, &baseline, &retained) {
            pending.targets.clear();
            pending.retry_inventory_after = Some(observation.observed_at);
            return Ok(Decision::waiting(
                "waiting for current inventory of the previously approved NICs",
            ));
        }
    }
    baseline.current_siblings = if plan.updates.is_empty() {
        Vec::new()
    } else {
        plan.current
            .iter()
            .map(|card| card.physical_identity())
            .collect()
    };
    baseline.approve(plan.current, &observation.devices)?;
    if plan.updates.is_empty() {
        // Ready must recheck the cards confirmed here as well as any deselected
        // cards that still need post-update qualification.
        baseline.checked_cards = selected;
        baseline.checked_cards.extend(retained);
    } else if !baseline.qualification_required {
        // The operation owns the plan. Only cards actually changed need
        // post-update qualification if it fails before reaching a sibling.
        baseline.checked_cards.clear();
    }
    let mut missing_profile = false;
    for dirty in &baseline.restoration_targets {
        let identity = baseline.restoration_identity(dirty);
        let Ok(index) = identity.device_index(&observation.devices) else {
            pending.targets.clear();
            pending.retry_inventory_after = Some(observation.observed_at);
            return Ok(Decision::waiting(
                "waiting for current inventory of a NIC requiring baseline restoration",
            ));
        };
        if !plan
            .updates
            .iter()
            .any(|update| update.selector.matches(&observation.devices[index]))
        {
            missing_profile = true;
        }
    }
    if missing_profile {
        pending.targets.clear();
        return Ok(Decision::waiting(
            "a NIC requiring baseline restoration has no current selected profile",
        ));
    }
    if plan.updates.is_empty() {
        return Ok(Decision::Ready {
            baseline,
            operation: None,
        });
    }
    let options = match execution_options(host, &plan.updates, policy) {
        Ok(options) => options,
        Err(reason) => {
            pending.targets.clear();
            return Ok(Decision::waiting(reason));
        }
    };
    if pending.targets != plan.updates {
        // A new profile revision or physical path requires its own status result.
        pending.diagnostic = None;
        pending.targets = plan.updates;
    }
    if pending
        .targets
        .iter()
        .any(|target| target.lockdown.is_none())
    {
        if let Some(error @ NicFirmwarePreparationDiagnostic::LockdownStatusError { .. }) =
            &pending.diagnostic
        {
            return Ok(Decision::Wait(error.clone()));
        }
        return Ok(Decision::waiting(
            "waiting for correlated NIC lockdown status",
        ));
    }
    if !capacity {
        return Ok(Decision::waiting("waiting for shared host update capacity"));
    }
    let mut targets = Vec::with_capacity(pending.targets.len());
    for target in &pending.targets {
        let original_lockdown = match lockdown_policy(txn, target, observation).await? {
            Ok(policy) => policy,
            Err(LockdownWait::MissingMac) => {
                pending.retry_inventory_after = Some(observation.observed_at);
                return Ok(Decision::waiting("waiting for the locked NIC's base MAC"));
            }
            Err(LockdownWait::KeyVersion) => {
                return Ok(Decision::waiting(
                    "waiting for a settled lockdown key version",
                ));
            }
        };
        targets.push(NicFirmwareTarget {
            selector: target.selector.clone(),
            pci_name: target.pci_name.clone(),
            resolution: target.resolution.clone(),
            original_lockdown,
            supervisor_instance_id: None,
            receipt: None,
            diagnostic: None,
            delivery_error_code: None,
        });
    }
    let operation = NicFirmwareOperation {
        operation_id: format!("nic-{}-{}", host.id, host.state.version),
        purpose,
        targets,
        options,
        delivery_mode: policy.delivery,
        phase: NicFirmwarePhase::ObservingSupervisor { target_index: 0 },
        lockdown: NicFirmwareLockdownProgress::default(),
    };
    if let Err(error) = operation.validate() {
        return Ok(Decision::waiting(error.to_string()));
    }
    Ok(Decision::Ready {
        baseline,
        operation: Some(Box::new(operation)),
    })
}

/// All changed cards share one host activation. Match exact host DMI and NIC
/// identities before accepting any candidate's readback or freezing that activation.
fn execution_options(
    host: &HostMachine,
    targets: &[NicFirmwarePreparationTarget],
    policy: &PreparationPolicy<'_>,
) -> Result<NicFirmwareExecutionOptions, &'static str> {
    let dmi = host
        .status
        .hardware_info
        .as_ref()
        .and_then(|info| info.dmi_data.as_ref());
    let mut options = None;
    for target in targets {
        let fw = &target.resolution.entry.firmware;
        let matched = policy
            .platforms
            .iter()
            .find(|p| {
                dmi.is_some_and(|d| {
                    d.sys_vendor == p.sys_vendor && d.product_name == p.product_name
                }) && fw.part_number == p.part_number
                    && fw.psid == p.psid
            })
            .ok_or("selected NIC firmware is not qualified for this platform")?;
        let first = *options.get_or_insert(&matched.options);
        if first != &matched.options
            && first.effective_options() != matched.options.effective_options()
        {
            return Err("selected cards require conflicting host activation options");
        }
    }
    options.cloned().ok_or("no NIC firmware targets")
}

#[derive(Debug, PartialEq, Eq)]
enum LockdownWait {
    MissingMac,
    KeyVersion,
}

/// Freeze the active IKM version when the original card is locked. A missing
/// key during rotation is retryable and must keep the workflow read-only.
async fn lockdown_policy(
    txn: &mut PgConnection,
    target: &NicFirmwarePreparationTarget,
    observation: &MlxDeviceObservation,
) -> DatabaseResult<Result<NicFirmwareLockdownPolicy, LockdownWait>> {
    if target.lockdown == Some(NicFirmwareLockdownStatus::Unlocked) {
        return Ok(Ok(NicFirmwareLockdownPolicy::Unlocked));
    }
    let index = target
        .selector
        .device_index(&observation.devices)
        .map_err(model::ConfigValidationError::from)?;
    let Some(mac_address) = observation.devices[index]
        .base_mac
        .filter(|mac| NicFirmwareCardSelector::Mac(*mac).validate().is_ok())
    else {
        return Ok(Err(LockdownWait::MissingMac));
    };
    let keys = crate::credential_rotation::device_rotation_operation_state(
        txn,
        crate::credential_rotation::CredentialRotationType::LockdownIkm,
        mac_address,
    )
    .await?;
    let version = keys
        .filter(|s| s.rotating_to_version.is_none())
        .and_then(|s| s.current_version)
        .and_then(|v| u32::try_from(v).ok());
    Ok(version
        .map(|ikm_version| NicFirmwareLockdownPolicy::Locked {
            ikm_version,
            mac_address,
        })
        .ok_or(LockdownWait::KeyVersion))
}

/// Before returning a frozen firmware request, retain the affected card's restoration
/// obligation. A report for a previously submitted request can use the same checkpoint.
pub async fn invalidate_firmware(
    txn: &mut PgConnection,
    host: HostMachineId,
    version: config_version::ConfigVersion,
    operation_id: &str,
    selector: &NicFirmwareCardSelector,
) -> DatabaseResult<()> {
    update_write_checkpoint(txn, host, version, |b| {
        b.checkpoint_firmware_write(operation_id, selector)
    })
    .await
}

/// Apply the known non-write under the current machine revision, retaining every
/// other writer's restoration duty and the last verified card records.
pub async fn confirm_firmware_not_written(
    txn: &mut PgConnection,
    host: HostMachineId,
    version: config_version::ConfigVersion,
    operation_id: &str,
    selector: &NicFirmwareCardSelector,
) -> DatabaseResult<()> {
    update_write_checkpoint(txn, host, version, |b| {
        b.confirm_firmware_not_written(operation_id, selector)
    })
    .await
}

async fn update_write_checkpoint(
    txn: &mut PgConnection,
    host: HostMachineId,
    version: config_version::ConfigVersion,
    update: impl FnOnce(&mut NicFirmwareBaseline) -> bool,
) -> DatabaseResult<()> {
    let query = "SELECT nic_firmware_baseline FROM machines WHERE id=$1 AND controller_state_version=$2 FOR NO KEY UPDATE";
    let baseline: Option<Option<Json<NicFirmwareBaseline>>> = sqlx::query_scalar(query)
        .bind(host)
        .bind(version)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let mut baseline = baseline
        .ok_or_else(|| {
            DatabaseError::FailedPrecondition("NIC firmware state changed before submission".into())
        })?
        .map(|b| b.0)
        .unwrap_or_default();
    if update(&mut baseline) {
        store_baseline(txn, host, &baseline).await?;
    }
    Ok(())
}

/// Physical identifiers needed to distinguish a register write from every saved configuration approval.
pub async fn register_approval_selectors(
    db: impl DbReader<'_>,
    host: HostMachineId,
) -> DatabaseResult<Vec<NicFirmwareCardSelector>> {
    let query = "SELECT nic_firmware_baseline FROM machines WHERE id=$1 AND nic_firmware_baseline IS NOT NULL";
    let baseline: Option<Json<NicFirmwareBaseline>> = sqlx::query_scalar(query)
        .bind(host)
        .fetch_optional(db)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    Ok(baseline
        .into_iter()
        .flat_map(|b| b.0.cards)
        .filter(|card| card.resolution.entry.device_config.is_some())
        .map(|card| card.physical_identity())
        .collect())
}

/// Record the card actually changed under Scout's exclusive hardware claim. The
/// caller commits this together with settlement of that exact command's token.
pub async fn invalidate_reported_registers(
    txn: &mut PgConnection,
    host: HostMachineId,
    device: &carbide_libmlx_model::device::info::MlxDeviceInfo,
) -> DatabaseResult<()> {
    let query = "SELECT nic_firmware_baseline FROM machines WHERE id=$1 AND nic_firmware_baseline IS NOT NULL FOR NO KEY UPDATE";
    let Some(Json(mut baseline)): Option<Json<NicFirmwareBaseline>> = sqlx::query_scalar(query)
        .bind(host)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?
    else {
        return Ok(());
    };
    let mut changed = Vec::new();
    for card in baseline
        .cards
        .iter()
        .filter(|card| card.resolution.entry.device_config.is_some())
    {
        // Prefer the GUID when both reports have one. A card can keep that GUID
        // across a MAC change; one card can also take another card's old MAC.
        let matched = card.matches_reported_device(device).ok_or_else(|| {
            DatabaseError::FailedPrecondition(
                "cannot compare reported NIC identity with register approval".into(),
            )
        })?;
        if matched {
            changed.push(card.selector.clone());
        }
    }
    let mut invalidated = false;
    for selector in changed {
        invalidated |= baseline.invalidate(selector);
    }
    if invalidated {
        store_baseline(txn, host, &baseline).await?;
    }
    Ok(())
}

/// Checkpoint an SVPC write before delivery. Its locator is resolved again on
/// Scout, so withhold the command if a move could invalidate another clean card.
pub async fn try_invalidate_svpc_target(
    txn: &mut PgConnection,
    host: HostMachineId,
    pci_name: Option<&str>,
    expected_mac: Option<mac_address::MacAddress>,
    firmware_changed: bool,
) -> DatabaseResult<bool> {
    let query = "SELECT nic_firmware_baseline, mlx_device_observation FROM machines WHERE id=$1 AND nic_firmware_baseline IS NOT NULL FOR NO KEY UPDATE";
    let row: Option<(
        Json<NicFirmwareBaseline>,
        Option<Json<MlxDeviceObservation>>,
    )> = sqlx::query_as(query)
        .bind(host)
        .fetch_optional(&mut *txn)
        .await
        .map_err(|e| DatabaseError::query(query, e))?;
    let Some((Json(mut baseline), observation)) = row else {
        return Ok(true);
    };
    let relevant = baseline
        .cards
        .iter()
        .filter(|c| firmware_changed || c.resolution.entry.device_config.is_some());
    if relevant.clone().next().is_none() {
        return Ok(true);
    }
    let Some(observation) = observation else {
        return Ok(false);
    };
    if pci_name.is_none() && expected_mac.is_none() {
        return Ok(false);
    }
    let mut matching = observation.devices.iter().filter(|dev| {
        pci_name.is_none_or(|pci| normalize_pci_address(&dev.pci_name).as_deref() == Some(pci))
            && expected_mac.is_none_or(|mac| dev.base_mac == Some(mac))
    });
    let Some(device) = matching.next() else {
        return Ok(false);
    };
    if matching.next().is_some() {
        return Ok(false);
    }
    let mut targets = Vec::new();
    for card in relevant {
        let Some(matched) = card.matches_reported_device(device) else {
            return Ok(false);
        };
        if matched {
            let identity = if card.physical_identity().matches(device) {
                card.physical_identity()
            } else {
                card.selector.clone()
            };
            if identity.device_index(&observation.devices).is_err() {
                return Ok(false);
            }
            targets.push(card.selector.clone());
        } else {
            let identity = card.physical_identity();
            let dirty = baseline
                .restoration_targets
                .iter()
                .any(|s| baseline.restoration_identity(s) == identity);
            let could_clear = baseline
                .pending_firmware_write
                .as_ref()
                .is_some_and(|write| baseline.restoration_identity(&write.selector) == identity);
            if !dirty || could_clear {
                return Ok(false);
            }
        }
    }
    let mut invalidated = false;
    for target in targets {
        invalidated |= baseline.invalidate(target);
    }
    if invalidated {
        store_baseline(txn, host, &baseline).await?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
