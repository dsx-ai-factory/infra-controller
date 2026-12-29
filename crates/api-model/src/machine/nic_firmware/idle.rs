// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Requests to apply configured NIC firmware while a host is unassigned.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::initial::NicFirmwarePreparation;
use crate::machine::{ManagedHostState, ManagedHostStateSnapshot};
use crate::power_manager::PowerState;

/// A pending request does not reserve capacity or change the approved firmware.
/// The started marker retains one host slot through its existing controller
/// workflow; the operation and per-card progress remain in controller state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum NicFirmwareIdleUpdate {
    /// Read-only preparation on an idle Ready host. Allocation can withdraw it.
    Pending {
        /// Fresh inventory, lockdown evidence and any current wait reason,
        /// resolved again at reservation.
        preparation: NicFirmwarePreparation,
        /// Sampled physical Scout contact for this request. Without a sample,
        /// a request waits for an authenticated poll before it can reserve.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scout: Option<IdleFirmwareScout>,
    },
    /// Maintenance has reserved the host and must finish before allocation.
    Started,
}

/// Evidence from an authenticated physical Scout polling during idle preparation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleFirmwareScout {
    /// Database time of the sampled poll. Sampling can expire before the
    /// general heartbeat, which also accepts machine-a-tron contacts.
    pub last_seen: DateTime<Utc>,
    /// Whether this Scout advertised support for SiteCache delivery.
    pub site_cache_supported: bool,
}

impl IdleFirmwareScout {
    /// Check contact using the database clock and the site's Scout reporting timeout.
    pub fn is_recent(self, now: DateTime<Utc>, timeout: TimeDelta) -> bool {
        now.signed_duration_since(self.last_seen) < timeout
    }
}

/// Return the existing maintenance request or power policy that idle NIC work
/// must wait for. Callers separately check Ready, ownership and allocatability,
/// and hold the host row when this decision authorizes a write or reservation.
///
/// # Arguments
/// * `snapshot` - Current host and attached DPU requests.
/// * `bom_validation_enabled` - Whether the controller processes SKU verification.
/// * `power_management_enabled` - Whether the Ready controller manages host power.
/// * `dpf_enabled` - Whether the site can rotate BMC credentials on DPF-ingested hosts.
pub fn idle_update_wait_reason(
    snapshot: &ManagedHostStateSnapshot,
    bom_validation_enabled: bool,
    power_management_enabled: bool,
    dpf_enabled: bool,
) -> Option<&'static str> {
    let host = &snapshot.host_snapshot;
    if host.host_reprovision_requested.is_some() {
        return Some("waiting for queued host maintenance");
    }
    if snapshot
        .dpu_snapshots
        .iter()
        .any(|dpu| dpu.reprovision_requested.is_some())
    {
        return Some("waiting for queued DPU maintenance");
    }
    if bom_validation_enabled
        && host.config.hw_sku.is_some()
        && host.is_sku_verification_requested()
    {
        return Some("waiting for SKU verification");
    }
    if host.on_demand_machine_validation_request.unwrap_or(false) {
        return Some("waiting for on-demand machine validation");
    }
    hardware_wait_reason(snapshot, power_management_enabled, dpf_enabled)
}

/// Credential and power work that takes precedence over a new idle NIC reservation,
/// including one that starts with an already queued DPU reprovision. Only Ready
/// refreshes the cached power observation and its recovery timer.
///
/// # Arguments
/// * `snapshot` - Host and attached DPU requests used by the Ready controller.
/// * `power_management_enabled` - Whether Ready applies the host's power policy.
/// * `dpf_enabled` - Whether Ready can rotate BMC credentials on DPF-ingested hosts.
pub fn hardware_wait_reason(
    snapshot: &ManagedHostStateSnapshot,
    power_management_enabled: bool,
    dpf_enabled: bool,
) -> Option<&'static str> {
    let host = &snapshot.host_snapshot;
    if host.uefi_credential_rotation_requested
        || host.lockdown_ikm_credential_rotation_requested
        || snapshot
            .dpu_snapshots
            .iter()
            .any(|dpu| dpu.uefi_credential_rotation_requested)
        || (snapshot.site_allows_bmc_rotation(dpf_enabled)
            && snapshot.forced_bmc_machine_ids().next().is_some())
    {
        return Some("waiting for requested credential rotation");
    }
    power_wait_reason(snapshot, power_management_enabled)
}

/// Power policy also applies after a NIC reservation retains a card through boot configuration.
///
/// # Arguments
/// * `snapshot` - Host power settings and controller state.
/// * `power_management_enabled` - Whether Ready applies the host's power policy.
pub fn power_wait_reason(
    snapshot: &ManagedHostStateSnapshot,
    power_management_enabled: bool,
) -> Option<&'static str> {
    if power_management_enabled && let Some(power) = &snapshot.host_snapshot.status.power_options {
        match power.desired_power_state {
            PowerState::Off => {
                return Some("waiting for desired power state to permit maintenance");
            }
            // Only Ready refreshes the power observation and runs its recovery
            // timer. Post-DPU preparation checks fresh post-reboot NIC evidence.
            PowerState::On
                if matches!(snapshot.managed_state, ManagedHostState::Ready)
                    && (power.last_fetched_power_state == PowerState::Off
                        || chrono::Utc::now()
                            < power.wait_until_time_before_performing_next_power_action) =>
            {
                return Some("waiting for host power-on recovery");
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;
    use crate::test_support::machine_snapshot::managed_host_state_snapshot;

    /// A saved BMC request on a DPF-ingested host defers idle firmware only
    /// when the Ready controller can act on that request.
    #[test]
    fn idle_update_yields_only_to_runnable_dpf_bmc_rotation() {
        let mut host = managed_host_state_snapshot();
        host.host_snapshot.config.dpf.used_for_ingestion = true;
        host.dpu_snapshots[0].bmc_credential_rotation_requested = true;
        value_scenarios!(run = |dpf_enabled| idle_update_wait_reason(&host, false, false, dpf_enabled);
            "site DPF disabled leaves the accepted BMC request dormant" { false => None, }
            "site DPF enabled lets Ready handle the DPU BMC request" {
                true => Some("waiting for requested credential rotation"),
            }
        );
    }
}
