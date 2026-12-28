// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Carry qualified NIC work through an unassigned host's existing DPU maintenance.

use carbide_uuid::machine::HostMachineId;
use model::machine::nic_firmware::idle::{NicFirmwareIdleUpdate, hardware_wait_reason};
use model::machine::{
    DpfState, DpuMachine, InstallDpuOsState, ManagedHostStateSnapshot, NextStateBFBSupport,
    ReprovisionState, dpf_based_dpu_provisioning_possible,
};
use model::machine_pending_action::MachinePendingActionKind;

use crate::config::MachineStateHandlerSiteConfig;

/// Whether this site's policy can reserve a host NIC with a new DPU request.
/// Ready locks the host row for Scout inventory and the host topology for DMI.
pub(in crate::handler) fn nic_assessment_enabled(site: &MachineStateHandlerSiteConfig) -> bool {
    site.firmware_global.nic_firmware_updates_enabled
        && site.machine_state_controller.scout_reporting_timeout > chrono::TimeDelta::zero()
        && !site.firmware_global.nic_firmware_platforms.is_empty()
}

/// Decide whether this snapshot needs the interface and power-policy locks for
/// NIC assessment. Recheck under the host and topology locks because an MLX
/// report or DMI discovery can change eligibility without a new Ready revision.
///
/// # Arguments
/// * `snapshot` - Unassigned host and its participating DPU requests.
/// * `site` - Site opt-in, reporting timeout and qualified platforms.
pub(in crate::handler) fn can_assess_nics(
    snapshot: &ManagedHostStateSnapshot,
    site: &MachineStateHandlerSiteConfig,
) -> bool {
    let host = &snapshot.host_snapshot;
    nic_assessment_enabled(site)
        && db::nic_firmware::initial::current_inventory(host)
            .is_some_and(|(report, _)| !report.devices.is_empty())
        && host
            .status
            .hardware_info
            .as_ref()
            .and_then(|info| info.dmi_data.as_ref())
            .is_some_and(|dmi| {
                site.firmware_global
                    .nic_firmware_platforms
                    .iter()
                    .any(|platform| {
                        platform.sys_vendor == dmi.sys_vendor
                            && platform.product_name == dmi.product_name
                    })
            })
}

/// Determine whether the locked host needs a NIC reservation. The caller checks
/// the DPU verification policy and commits the reservation with the DPU start.
///
/// # Arguments
/// * `txn` - Transaction holding the unassigned Ready host, its DPUs and enabled power policy.
/// * `snapshot` - Current host and DPU requests reloaded under those locks.
/// * `site` - Current enablement and platform qualification for this host.
/// * `power_management_enabled` - Whether the Ready controller applies the host's power policy.
pub(in crate::handler) async fn needs_nic_reservation(
    txn: &mut db::Transaction<'_>,
    snapshot: &ManagedHostStateSnapshot,
    site: &MachineStateHandlerSiteConfig,
    power_management_enabled: bool,
) -> db::DatabaseResult<bool> {
    let host = &snapshot.host_snapshot;
    let firmware = &site.firmware_global;
    if hardware_wait_reason(snapshot, power_management_enabled, site.dpf_enabled).is_some() {
        return Ok(false);
    }
    if db::machine_pending_action::is_outstanding(
        &mut *txn,
        &host.id,
        MachinePendingActionKind::DpuServiceSync,
    )
    .await?
    {
        return Ok(false);
    }
    let baseline = db::nic_firmware::baseline::find(&mut *txn, host.id)
        .await?
        .unwrap_or_default();
    // Release or ingestion can return through Ready to resume a started DPU.
    // Its saved NIC check still owns readiness, even if it owes no cards yet.
    if baseline.initial_preparation.is_some() {
        return Ok(false);
    }
    // The host is already locked. Yield immediately to a catalog writer that
    // may also need this host before deciding which NIC work to reserve.
    db::nic_firmware::initial::lock_catalog_for_read(txn).await?;
    db::nic_firmware::initial::needs_post_dpu_check(&mut *txn, host, &baseline, |cards, changes| {
        firmware
            .initial_nic_firmware_options(
                host,
                cards.iter().map(|card| &card.resolution.entry.firmware),
                changes,
                &site.legacy_supernic_firmware_pairs,
            )
            .is_ok()
    })
    .await
}

/// Select the routes that might own a combined reservation on this host. Older
/// requests omitted the route because only DPF-ingested hosts could reserve NICs
/// and only on the DPF reprovision route. Confirm ownership with the baseline.
pub(in crate::handler) fn possible_reserved_routes(
    snapshot: &ManagedHostStateSnapshot,
) -> impl Iterator<Item = &ReprovisionState> {
    let ingested_with_dpf = snapshot.host_snapshot.config.dpf.used_for_ingestion;
    snapshot
        .dpu_snapshots
        .iter()
        .filter_map(move |dpu| started_route(dpu, ingested_with_dpf))
}

/// Look up a DPU's committed route, including the DPF default for older records.
fn started_route(dpu: &DpuMachine, ingested_with_dpf: bool) -> Option<&ReprovisionState> {
    static DPF_ROUTE: ReprovisionState = ReprovisionState::DpfStates {
        substate: DpfState::Reprovisioning,
    };
    let request = dpu.reprovision_requested.as_ref()?;
    request.started_at?;
    request
        .combined_route
        .as_ref()
        .or(ingested_with_dpf.then_some(&DPF_ROUTE))
}

/// A retry at the installation entry state still needs its route's prerequisites.
///
/// # Arguments
/// * `snapshot` - Host state used to distinguish installation from later DPU work.
/// * `dpu` - Participant whose saved installation route should be checked.
pub(in crate::handler) fn active_install_route<'a>(
    snapshot: &ManagedHostStateSnapshot,
    dpu: &'a DpuMachine,
) -> Option<&'a ReprovisionState> {
    let route = started_route(dpu, snapshot.host_snapshot.config.dpf.used_for_ingestion)?;
    (matches!(
        snapshot.managed_state,
        model::machine::ManagedHostState::Ready
    ) || snapshot.managed_state.as_reprovision_state(&dpu.id) == Some(route))
    .then_some(route)
}

/// Select the boot source for a DPU reachability retry. Redfish BFB boots its
/// installed image throughout reprovisioning. A PXE install needs HTTP boot
/// while waiting for discovery.
///
/// # Arguments
/// * `snapshot` - Host state and DPF ingestion history for legacy requests.
/// * `dpu` - Participant whose saved installation owns the pending boot.
pub(in crate::handler) fn retry_boot_route<'a>(
    snapshot: &ManagedHostStateSnapshot,
    dpu: &'a DpuMachine,
) -> Option<&'a ReprovisionState> {
    let route = started_route(dpu, snapshot.host_snapshot.config.dpf.used_for_ingestion)?;
    match (snapshot.managed_state.as_reprovision_state(&dpu.id), route) {
        (Some(ReprovisionState::WaitingForNetworkInstall), _)
        | (Some(_), ReprovisionState::InstallDpuOs { .. }) => Some(route),
        _ => active_install_route(snapshot, dpu),
    }
}

/// Resume the installation method committed with a started NIC reservation.
/// A newly preferred method cannot redirect an installation in progress.
///
/// # Arguments
/// * `snapshot` - Host owning the reservation and the DPU requests to resume.
/// * `secure_boot` - Whether site policy allows the Redfish BFB install path.
/// * `dpf_available` - Whether the site enables DPF and has a configured SDK.
pub(in crate::handler) fn reserved_install_route(
    snapshot: &ManagedHostStateSnapshot,
    secure_boot: bool,
    dpf_available: bool,
) -> Result<Option<&ReprovisionState>, &'static str> {
    let mut routes = possible_reserved_routes(snapshot);
    let Some(saved) = routes.next() else {
        return Ok(None);
    };
    if routes.any(|route| route != saved) {
        return Err("conflicting DPU installation routes in reserved NIC maintenance");
    }
    match saved {
        ReprovisionState::WaitingForNetworkInstall => {}
        ReprovisionState::DpfStates {
            substate: DpfState::Reprovisioning,
        } => {
            if !dpf_based_dpu_provisioning_possible(snapshot, dpf_available, true) {
                return Err("waiting for DPF reprovisioning to resume reserved NIC maintenance");
            }
        }
        ReprovisionState::InstallDpuOs {
            substate: InstallDpuOsState::InstallingBFB,
        } => {
            // Check the classic method on its own even if DPF is now preferred.
            if ReprovisionState::next_substate_based_on_bfb_support(secure_boot, snapshot, false)
                != *saved
            {
                return Err(
                    "reserved Redfish BFB installation requires DPU secure boot enabled and BFB install support on all DPUs",
                );
            }
        }
        _ => return Err("invalid DPU installation route in reserved NIC maintenance"),
    }
    Ok(Some(saved))
}

/// Read the durable idle NIC reservation, which survives a DPU request restart.
/// Pass the caller's transaction when the decision shares its locked snapshot.
pub(in crate::handler) async fn has_started_reservation(
    db: impl db::db_read::DbReader<'_>,
    host_id: HostMachineId,
) -> db::DatabaseResult<bool> {
    Ok(db::nic_firmware::baseline::find(db, host_id)
        .await?
        .is_some_and(|baseline| baseline.idle_update == Some(NicFirmwareIdleUpdate::Started)))
}
