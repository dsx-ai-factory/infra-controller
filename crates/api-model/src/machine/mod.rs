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
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::LazyLock;

use carbide_uuid::domain::DomainId;
use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::{
    AsMachineId, DpuMachineId, HostMachineId, InvalidMachineType, MachineId, MachineIdSubtypeTrait,
    MachineInterfaceId, PredictedHostMachineId, StableHostMachineId,
};
use carbide_uuid::machine_validation::MachineValidationId;
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::rack::RackId;
use carbide_uuid::switch::SwitchId;
use carbide_uuid::vpc::VpcId;
use chrono::{DateTime, Duration, Utc};
use config_version::{ConfigVersion, Versioned};
use duration_str::deserialize_duration_chrono;
use health_report::HealthReport;
use itertools::Itertools;
use json::MachineSnapshotPgJson;
use mac_address::MacAddress;
use serde::{Deserialize, Serialize, Serializer};
use sqlx::postgres::PgRow;
use sqlx::{Column, FromRow, Row};
use strum_macros::EnumIter;

use self::dpf_bmc_rotation::DpfBmcRotation;
use self::network::{MachineNetworkStatusObservation, ManagedHostNetworkConfig};
use super::StateSla;
use super::instance::snapshot::InstanceSnapshot;
use super::instance::status::extension_service::InstanceExtensionServiceStatusObservationByType;
use super::instance::status::network::InstanceNetworkStatusObservation;
use super::machine_boot_interface::{MachineBootInterface, MachineBootInterfaceTarget};
use super::metadata::Metadata;
use crate::controller_outcome::PersistentStateHandlerOutcome;
use crate::dpa_interface::{DpaInterface, DpaInterfaceType};
use crate::errors::{ModelError, ModelResult};
use crate::expected_machine::ExpectedMachineData;
use crate::extension_service::service_vpc::{
    ServiceVpcChainIntent, ServiceVpcChainStatus, network_acknowledged,
};
use crate::extension_service::{ExtensionServiceChainSelector, ExtensionServiceType};
use crate::firmware::FirmwareComponentType;
use crate::instance::config::network::DeviceLocator;
use crate::instance::snapshot::InstanceSnapshotPgJson;
use crate::machine::capabilities::MachineCapabilitiesSet;
use crate::machine::health_override::HealthReportSources;
use crate::machine_interface::InterfaceType;
use crate::machine_interface_address::InterfaceAssociationType;
use crate::network_segment::NetworkSegmentType;
use crate::predicted_machine_interface::PredictedMachineInterface;
use crate::state_history::StateHistoryRecord;

// Rack-scoped probes excluded from host health aggregation.
static RACK_ONLY_PROBES: LazyLock<[health_report::HealthProbeId; 3]> = LazyLock::new(|| {
    [
        health_report::HealthProbeId::missing_rack_component(),
        health_report::HealthProbeId::rack_firmware_mismatch(),
        health_report::HealthProbeId::nvlink_domain_firmware_mismatch(),
    ]
});

pub mod slas;

pub mod astra;
pub mod capabilities;
pub mod config;
pub mod dpf_bmc_rotation;
pub mod health_override;
pub mod infiniband;
pub mod json;
pub mod machine_id;
pub mod machine_search_config;
pub mod network;
pub mod nic_firmware;
pub mod nvlink;
pub mod spx;
pub mod spx_multiplane;
pub mod status;
pub mod topology;
pub mod upgrade_policy;

pub use self::config::MachineConfig;
pub use self::spx_multiplane::MachineSpxMultiplane;
pub use self::status::MachineStatus;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DpuOsOperationalState {
    pub state_detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DpuRepresentorStatus {
    pub name: String,
    pub carrier_up: Option<bool>,
    pub state: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DpuInfoStatusObservation {
    pub os_operational_state: Option<DpuOsOperationalState>,
    pub firmware_version: Option<String>,
    pub representors: Vec<DpuRepresentorStatus>,
    pub last_heartbeat: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DpuInfo {
    pub id: String,
    pub loopback_ip: String,
    pub observed_status: Option<DpuInfoStatusObservation>,
}

type DpuDeviceMappings = (
    HashMap<DpuMachineId, String>,
    HashMap<String, Vec<DpuMachineId>>,
);

pub fn get_display_ids(machines: &[Machine<impl MachineIdSubtypeTrait>]) -> String {
    machines.iter().map(|x| x.id).join("/")
}

fn default_true() -> bool {
    true
}

// This should be updated on each new model introduction
pub const CURRENT_STATE_MODEL_VERSION: i16 = 3;

fn pending_boot_interface_config_version(
    desired_version: Option<ConfigVersion>,
    verified_version: Option<ConfigVersion>,
) -> Option<ConfigVersion> {
    desired_version.filter(|desired_version| Some(*desired_version) != verified_version)
}

/// Represents the current state of `Machine`
#[derive(Debug, Clone)]
pub struct ManagedHostStateSnapshot {
    pub host_snapshot: HostMachine,
    pub dpu_snapshots: Vec<DpuMachine>,
    pub dpa_interface_snapshots: Vec<DpaInterface>,
    /// If there is an instance provisioned on top of the machine, this holds
    /// its state
    pub instance: Option<InstanceSnapshot>,
    pub managed_state: ManagedHostState,
    /// Aggregated health. This is calculated based on the health of Hosts and DPUs
    pub aggregate_health: health_report::HealthReport,
    /// Health overrides inherited from the rack this host belongs to (if any).
    /// Populated at read time; not stored on the machines table.
    pub rack_health_overrides: Option<HealthReportSources>,
    /// Which parts of `hardware_info` the host and DPU snapshots hold.
    /// Populated at read time by the loader. Compact snapshots from
    /// `load_compact_by_host_ids` load no topology at all, so their
    /// `hardware_info` is always `None` and this field doesn't describe them.
    pub hardware_info_scope: HardwareInfoScope,
}

impl<'r> sqlx::FromRow<'r, sqlx::postgres::PgRow> for ManagedHostStateSnapshot {
    fn from_row(row: &'r sqlx::postgres::PgRow) -> Result<Self, sqlx::Error> {
        #[derive(Deserialize)]
        struct RackHealthOverrides {
            json: HealthReportSources,
        }

        let host_snapshot: sqlx::types::Json<MachineSnapshotPgJson> =
            row.try_get("host_snapshot")?;
        let dpu_snapshots: sqlx::types::Json<Vec<Option<MachineSnapshotPgJson>>> =
            row.try_get("dpu_snapshots")?;
        let rack_health_overrides: sqlx::types::Json<Vec<Option<RackHealthOverrides>>> =
            row.try_get("rack_health_overrides")?;
        // We are setting dpa_interface_snapshots to an emtpy vector here.
        // This will be filled by load_object_state later.
        let dpa_interface_snapshots: Vec<DpaInterface> = Vec::new();

        let mut instance: Option<InstanceSnapshot> =
            if let Some(column) = row.columns().iter().find(|c| c.name() == "instance") {
                let json: sqlx::types::Json<Option<InstanceSnapshotPgJson>> =
                    row.try_get(column.ordinal())?;
                json.0.map(TryInto::try_into).transpose()?
            } else {
                None
            };

        let host_snapshot: HostMachine = host_snapshot.0.try_into()?;

        let dpu_snapshots: Vec<DpuMachine> = dpu_snapshots
            .0
            .into_iter()
            .flatten()
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, _>>()?;

        let rack_health_overrides = rack_health_overrides
            .0
            .into_iter()
            .next()
            .flatten()
            .and_then(|overrides| {
                let overrides = overrides.json;
                if overrides.replace.is_some() || !overrides.merges.is_empty() {
                    Some(overrides)
                } else {
                    None
                }
            });

        // Instance network observation is fetched from dpu_snapshots.
        if let Some(instance) = &mut instance {
            instance.observations.network =
                InstanceNetworkStatusObservation::aggregate_instance_observation(&dpu_snapshots);
            let selectors: sqlx::types::Json<Vec<ExtensionServiceChainSelector>> =
                row.try_get("service_vpc_chain_selectors")?;
            let mut observations =
                InstanceExtensionServiceStatusObservationByType::aggregate_instance_observation(
                    &dpu_snapshots,
                );
            // Downgrade only cloned completion flags so stale status retains its Node and sticky
            // cleanup evidence without authorizing completion for an obsolete host or selector.
            for (dpu_id, by_type) in &mut observations {
                let Some(observation) = by_type
                    .by_service_type
                    .get_mut(&ExtensionServiceType::DpfHelmChart.to_string())
                else {
                    continue;
                };
                for evidence in &mut observation.service_vpc_endpoints {
                    let current = dpu_snapshots
                        .iter()
                        .find(|dpu| dpu.id == *dpu_id)
                        .is_some_and(|dpu| {
                            selectors.0.iter().any(|selector| {
                                evidence.matches_current_context(
                                    &host_snapshot,
                                    &host_snapshot.state.value,
                                    instance,
                                    dpu,
                                    selector,
                                )
                            })
                        });
                    if !current {
                        evidence.placement_observed = false;
                        evidence.network_acknowledged = false;
                        evidence.chain_status = ServiceVpcChainStatus::Unconfirmed;
                    }
                }
            }
            instance.observations.extension_services = observations;
        }

        // TODO: consider dropping this field from ManagedHostStateSnapshot
        let managed_state = host_snapshot.state.value.clone();

        let mut result = Self {
            host_snapshot,
            dpu_snapshots,
            dpa_interface_snapshots,
            managed_state,
            instance,
            rack_health_overrides,
            // This will need to be modified by callers, as its value depends on a
            // HardwareHealthReportsConfig being specified.
            aggregate_health: health_report::HealthReport::empty("".to_string()),
            // Every snapshot query loads full hardware unless a `WithoutComponents`
            // load overwrites this.
            hardware_info_scope: HardwareInfoScope::Full,
        };

        result.sort_dpu_snapshots()?;

        Ok(result)
    }
}

/// Reasons why a Machine is not allocatable
#[derive(thiserror::Error, Clone, PartialEq, Eq, Debug)]
pub enum NotAllocatableReason {
    #[error("the machine is in a state other than `ready`: {0:?}")]
    InvalidState(Box<ManagedHostState>),
    #[error(
        "the machine has a pending instance creation request, that has not yet been processed by the state handler"
    )]
    PendingInstanceCreation,
    #[error("the machine has a pending decommission request")]
    PendingDecommission,
    /// An initiated force-delete retains the Machine until administrative cleanup completes.
    #[error("the machine has a pending force-delete request")]
    PendingForceDeletion,
    #[error("the machine has a pending boot configuration")]
    PendingBootConfiguration,
    /// A DPU reprovision request has started and must finish before allocation.
    #[error("the machine has a started DPU reprovision request")]
    DpuReprovisioningStarted,
    #[error("there are no dpu_snapshots, but associated_dpu_machine_ids is non-empty")]
    NoDpuSnapshots,
    #[error("the machine is in maintenance mode")]
    MaintenanceMode,
    #[error("A health alert prevents the machine from being allocated: {0:?}")]
    HealthAlert(Box<health_report::HealthProbeAlert>),
    /// A DPU in the host topology has not reported the current host network
    /// configuration version as applied.
    #[error("a DPU of the machine has not applied the current network configuration")]
    DpuNetworkConfigNotApplied,
}

impl NotAllocatableReason {
    /// The stable snake_case code reported by the API.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidState(_) => "invalid_state",
            Self::PendingInstanceCreation => "pending_instance_creation",
            Self::PendingDecommission => "pending_decommission",
            Self::PendingForceDeletion => "pending_force_deletion",
            Self::PendingBootConfiguration => "pending_boot_configuration",
            Self::DpuReprovisioningStarted => "dpu_reprovisioning_started",
            Self::NoDpuSnapshots => "no_dpu_snapshots",
            Self::MaintenanceMode => "maintenance_mode",
            Self::HealthAlert(_) => "health_alert",
            Self::DpuNetworkConfigNotApplied => "dpu_network_config_not_applied",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ManagedHostStateSnapshotError {
    #[error(transparent)]
    InvalidMachineType(#[from] InvalidMachineType),

    #[error("missing primary interface. machine id: {0}")]
    PrimaryInterfaceMissing(HostMachineId),

    #[error("missing dpu with primary dpu id. machine id: {0}, DPU ID: {1}")]
    MissingPrimaryDpu(HostMachineId, DpuMachineId),
}

impl From<ManagedHostStateSnapshotError> for sqlx::Error {
    fn from(value: ManagedHostStateSnapshotError) -> Self {
        Self::Decode(Box::new(value))
    }
}

/// Pick the MAC address the host should boot from, given its interfaces.
///
/// See `ManagedHostStateSnapshot::boot_interface_mac` for the caller-facing
/// details. I split this out as a function so it can be unit-tested directly
/// without constructing a full `ManagedHostStateSnapshot`.
///
/// Ordering:
/// 1. Any interface with `primary_interface == true` wins. This is the
///    path operators can drive explicitly via `ExpectedInterface.primary`,
///    in the case of zero DPU hosts, and is also how hosts with DPU(s)
///    end up with a boot MAC automatically during site-explorer ingestion.
/// 2. If there's no primary interface, the interface outside the management
///    segment with the "smallest" MAC address wins -- mainly so we can
///    have some sense of a stable MAC for zero-DPU hosts where no operator
///    explicitly declared a primary NIC (and ingestion didn't assign one either).
/// 3. `None` -- This is the "I don't have any candidate interfaces yet" case,
///    so it's on the caller to figure out. What this usually means is the
///    caller passes `boot_interface_mac: None` to machine_setup, and then
///    subsequent logic flows from there (e.g. ::NoDpu handling).
///
/// Public because admin boot-interface resolution (api-core) applies the same
/// selection to a machine's interface rows when targeting a host by BMC
/// endpoint.
pub fn pick_boot_interface(
    interfaces: &[MachineInterfaceSnapshot],
) -> Option<&MachineInterfaceSnapshot> {
    // The primary wins!
    if let Some(primary) = interfaces.iter().find(|x| x.primary_interface) {
        return Some(primary);
    }
    // ..no primary, so lets try to find *some* interface.
    pick_default_boot_interface(interfaces)
}

/// What [`pick_boot_interface`] falls back to when no row is flagged primary:
/// the lowest-MAC non-underlay interface (ordering rationale in its docs).
///
/// Public so the admin boot-interface view can report this pick alongside the
/// effective one: comparing the two shows whether a primary designation is
/// overriding what the automation would have chosen, or merely confirming it.
pub fn pick_default_boot_interface(
    interfaces: &[MachineInterfaceSnapshot],
) -> Option<&MachineInterfaceSnapshot> {
    interfaces
        .iter()
        .filter(|x| x.network_segment_type != Some(NetworkSegmentType::Underlay))
        .min_by_key(|x| x.mac_address)
}

fn pick_boot_interface_mac(
    interfaces: &[MachineInterfaceSnapshot],
) -> Option<mac_address::MacAddress> {
    pick_boot_interface(interfaces).map(|x| x.mac_address)
}

/// Resolves the boot interface to the picked interface's own
/// [`MachineBootInterface`]. Split out like `pick_boot_interface_mac` so it's
/// unit-testable without a full snapshot.
fn pick_boot_interface_pair(
    interfaces: &[MachineInterfaceSnapshot],
) -> Option<MachineBootInterface> {
    pick_boot_interface(interfaces).and_then(MachineInterfaceSnapshot::boot_interface)
}

/// Pick the predicted interface a host should boot from in the window before
/// its first DHCP lease creates a real `machine_interfaces` row. Mirrors
/// `pick_boot_interface`'s precedence, one step down -- predictions, not rows:
///
/// 1. A prediction flagged `primary_interface` wins -- the declared
///    `ExpectedInterface.primary`, recorded onto the prediction at minting.
/// 2. Otherwise the sole non-underlay prediction. With several and none
///    declared primary the boot NIC is unknowable (e.g. a host whose report
///    lists SuperNICs alongside the boot NIC), so this returns `None` rather
///    than guess against whichever NIC happens to sort first.
///
/// Public because both the machine-controller and admin boot-interface
/// resolution apply it for the pre-first-lease window, when the real rows
/// offer no candidate yet. Callers map the chosen prediction to a boot target
/// via `PredictedMachineInterface::boot_interface()`.
pub fn pick_boot_prediction(
    predictions: &[PredictedMachineInterface],
) -> Option<&PredictedMachineInterface> {
    // The declared primary wins, exactly as in `pick_boot_interface`.
    if let Some(primary) = predictions.iter().find(|p| p.primary_interface) {
        return Some(primary);
    }
    // Otherwise only a sole non-underlay prediction is unambiguous.
    let mut non_underlay = predictions
        .iter()
        .filter(|p| p.expected_network_segment_type != NetworkSegmentType::Underlay);
    match (non_underlay.next(), non_underlay.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

impl ManagedHostStateSnapshot {
    /// Returns `true` if this managed host has at least one DPU snapshot
    /// attached -- i.e. a DPU we actively manage as a `Machine`.
    ///
    /// A `false` return ("no managed DPUs") covers the two effective policies
    /// that intentionally attach no DPU snapshots: `HostDpuPolicy::Ignore` and
    /// `HostDpuPolicy::Nic`. A `Nic` host may have DPU hardware, but
    /// site-explorer puts it into NIC mode at ingestion, so no DPU snapshot is
    /// ever attached.
    ///
    /// Some callers combine this w/ `associated_dpu_machine_ids().is_empty()`
    /// to distinguish between truly no managed DPUs vs. DPU expected per
    /// topology (but something happened, like the snapshot failed to load).
    /// Those sites intentionally inspect both sides of this, so simply relying
    /// on this might not be what they'd want (at least for now).
    ///
    /// NOTE(chet): State-controller handlers normally reject a topology with
    /// no loaded DPU snapshots before dispatch, so `false` means no managed DPUs.
    /// `ManagedHostState::BootConfiguring` is the exception: it must dispatch so
    /// `ReadyBootConfigState::LockHost` can restore lockdown and
    /// `ReadyBootConfigState::Prepare` can wait for a
    /// `MachineNetworkStatusObservation` from every DPU in the host topology.
    ///
    /// Now, callers OUTSIDE the state-controller path DON'T get that upstream
    /// guard; if you need the stronger guarantee there, you'll need to
    /// check both:
    /// `self.dpu_snapshots.is_empty()` and
    /// `self.host_snapshot.associated_dpu_machine_ids().is_empty()`.
    pub fn has_managed_dpus(&self) -> bool {
        !self.dpu_snapshots.is_empty()
    }

    /// A host ingested through DPF can enter BMC rotation only while the site
    /// still enables DPF, including when an operator requested the rotation.
    ///
    /// # Arguments
    /// * `dpf_enabled` - The site's DPF enablement setting.
    pub fn site_allows_bmc_rotation(&self, dpf_enabled: bool) -> bool {
        !self.host_snapshot.config.dpf.used_for_ingestion || dpf_enabled
    }

    /// Return the host and attached DPUs whose BMC rotation an operator requested.
    pub fn forced_bmc_machine_ids(&self) -> impl Iterator<Item = MachineId> + '_ {
        self.host_snapshot
            .bmc_credential_rotation_requested
            .then(|| self.host_snapshot.id.into())
            .into_iter()
            .chain(
                self.dpu_snapshots
                    .iter()
                    .filter(|dpu| dpu.bmc_credential_rotation_requested)
                    .map(|dpu| dpu.id.into()),
            )
    }

    /// Returns `true` if this managed host is currently operating on the
    /// admin network (rather than a tenant overlay).
    ///
    /// Zero-DPU hosts always return `true`, because there's no DPU to
    /// handle tenant overlay networking. This allows consumers like the
    /// IB and NVLink partition monitors to treat the host as admin-only
    /// and detach.
    pub fn use_admin_network(&self) -> bool {
        self.host_snapshot
            .network_config
            .use_admin_network
            .unwrap_or(true)
    }

    /// Returns `true` if the instance boots from its DHCP option set in the current state.
    pub fn instance_uses_tenant_dhcp_options(&self) -> bool {
        // NIC firmware preparation and reprovisioning need NICo's boot options for Scout.
        self.instance.as_ref().is_some_and(|instance| {
            instance.deleted.is_none()
                && matches!(
                    instance.config.os.variant,
                    crate::os::OperatingSystemVariant::External(_)
                )
        }) && matches!(
            &self.managed_state,
            ManagedHostState::Assigned { instance_state } if !matches!(
                instance_state,
                InstanceState::CheckingNicFirmware { .. }
                    | InstanceState::HostPlatformConfiguration { .. }
                    | InstanceState::WaitingForDpusToUp
                    | InstanceState::BootingWithDiscoveryImage { .. }
                    | InstanceState::DPUReprovision { .. }
                    | InstanceState::HostReprovision { .. }
                    | InstanceState::Failed { .. }
            )
        )
    }

    /// Returns `true` if the host's DPUs serve the instance's DHCP option set values.
    pub fn use_tenant_dhcp_options(&self) -> bool {
        // Tenant values ship in the same network config version that moves the host to the tenant
        // network, so the DPU acknowledgment the controller waits for before rebooting covers them.
        self.instance_uses_tenant_dhcp_options() && !self.use_admin_network()
    }

    /// Returns the MAC address the host should boot from, if one can be
    /// determined from this snapshot.
    ///
    /// For hosts with DPUs, this is the DPU-facing "primary" `machine_interface`,
    /// flagged as `primary_interface: true` during site-explorer ingestion.
    ///
    /// For zero-DPU hosts, the `primary_interface` flag is not (yet) set at
    /// ingestion time, so this method "falls back" to the first non-underlay
    /// `machine_interface` (i.e. not the BMC) sorted deterministically by MAC.
    ///
    /// Returns `None` if the host has no non-underlay interfaces yet -- e.g.
    /// only the BMC has been discovered, or the host's primary NIC hasn't
    /// DHCP'd yet.
    ///
    /// This helper exists to centralize the boot MAC selection logic that used
    /// to be duplicated at every state controller callsite needing to pass a MAC
    /// into things like machine_setup, is_bios_setup, etc.
    pub fn boot_interface_mac(&self) -> Option<mac_address::MacAddress> {
        pick_boot_interface_mac(&self.host_snapshot.status.interfaces)
    }

    /// Returns the host's boot interface as a fully-populated
    /// [`MachineBootInterface`] (MAC + Redfish interface id), derived from the
    /// same primary `machine_interface` row that [`Self::boot_interface_mac`]
    /// selects.
    ///
    /// Returns `None` when that row hasn't captured a Redfish interface id yet
    /// (e.g. not yet explored, or a zero-DPU host) -- callers then target the MAC
    /// alone. Because the MAC and id come from one row, the pair can never name a
    /// different interface than `boot_interface_mac`.
    pub fn boot_interface(&self) -> Option<MachineBootInterface> {
        pick_boot_interface_pair(&self.host_snapshot.status.interfaces)
    }

    // We are examining the dpa_interface_snapshots of the MH to see if has
    // any NICs of type Astra.
    pub fn has_astra_nics(&self) -> bool {
        self.dpa_interface_snapshots
            .iter()
            .any(|nic| matches!(nic.interface_type, DpaInterfaceType::Astra))
    }

    // Returns the Astra NICs found in the MH's dpa_interface_snapshots. Only
    // interfaces whose interface_type is Astra are returned.
    pub fn astra_nics(&self) -> Vec<&DpaInterface> {
        self.dpa_interface_snapshots
            .iter()
            .filter(|nic| matches!(nic.interface_type, DpaInterfaceType::Astra))
            .collect()
    }

    /// Returns `true` if override report is hw_health, `false` otherwise.
    fn merge_override_report_with_hw_health(
        output: &mut HealthReport,
        source: &str,
        report: &mut HealthReport,
        hardware_health_config: HardwareHealthReportsConfig,
    ) -> bool {
        if HealthReportSources::is_hardware_health_override_source(source) {
            match hardware_health_config {
                HardwareHealthReportsConfig::Disabled => {}
                HardwareHealthReportsConfig::MonitorOnly => {
                    for alert in &mut report.alerts {
                        alert.classifications.clear();
                    }
                    output.merge(report)
                }
                HardwareHealthReportsConfig::Enabled => output.merge(report),
            }
            true
        } else {
            output.merge(report);
            false
        }
    }

    /// Returns `Ok` if the Host can be used as an instance
    ///
    /// This requires
    /// - the Machine to be in `Ready` state
    /// - the Machine has not yet been target of an instance creation request
    /// - no pending decommission, even when `allow_unhealthy` is true
    /// - no initiated force-delete, even when `allow_unhealthy` is true
    /// - no health alerts which classification `PreventAllocations` to be set
    /// - no pending or operator maintenance, even when `allow_unhealthy` is true
    /// - the desired boot-interface generation to have a matching observation
    /// - no started DPU reprovision request, even when `allow_unhealthy` is true
    /// - every DPU in the host topology to have applied the current host network
    ///   configuration, even when `allow_unhealthy` is true
    ///
    /// `FindHostStatesByIds` also runs this on a compact snapshot that blanks
    /// host topology, interface addresses and vendors, DPU interfaces,
    /// topology and BMC info, NIC firmware, power options and SKU device type.
    /// A new input from those parts must be loaded by the compact query too.
    pub fn is_usable_as_instance(&self, allow_unhealthy: bool) -> Result<(), NotAllocatableReason> {
        // TODO: allow other states than Ready when allow_unhealthy=true. Will require changes to state machine (see Matthias).
        if !matches!(self.managed_state, ManagedHostState::Ready) {
            return Err(NotAllocatableReason::InvalidState(Box::new(
                self.managed_state.clone(),
            )));
        }

        // A new instance can be created only in Ready state.
        // This is possible that a instance is created by user, but still not picked by state machine.
        // To avoid that race condition, need to check if db has any entry with given machine id.
        if self.instance.is_some() {
            return Err(NotAllocatableReason::PendingInstanceCreation);
        }

        let host = &self.host_snapshot;
        // A force-delete poll still targets this Machine after graceful service cleanup.
        // Keep it unavailable even if another cleanup path has removed the Instance.
        if host.force_delete_requires_admin_ack.is_some() {
            return Err(NotAllocatableReason::PendingForceDeletion);
        }
        if host.decommission_requested {
            return Err(NotAllocatableReason::PendingDecommission);
        }
        if host.machine_maintenance_requested.is_some()
            || host.health_reports.maintenance_override().is_some()
        {
            return Err(NotAllocatableReason::MaintenanceMode);
        }

        // A desired boot-interface update and instance allocation can race
        // before machine-controller has persisted BootConfiguring. Keep the
        // host unavailable as soon as the desired version lacks a matching
        // convergence status.
        if self
            .host_snapshot
            .pending_boot_interface_config_version()
            .is_some()
        {
            return Err(NotAllocatableReason::PendingBootConfiguration);
        }

        if self.dpu_snapshots.is_empty()
            && !self.host_snapshot.associated_dpu_machine_ids().is_empty()
        {
            return Err(NotAllocatableReason::NoDpuSnapshots);
        }

        // Reprovisioning records its start before hardware work while the host
        // can still be Ready. That committed claim must also block allocations
        // that bypass health alerts.
        if self.dpu_snapshots.iter().any(|dpu| {
            dpu.reprovision_requested
                .as_ref()
                .is_some_and(|request| request.started_at.is_some())
        }) {
            return Err(NotAllocatableReason::DpuReprovisioningStarted);
        }

        if !allow_unhealthy
            && let Some(alert) = self.aggregate_health.find_alert_by_classification(
                &health_report::HealthAlertClassification::prevent_allocations(),
            )
        {
            return Err(NotAllocatableReason::HealthAlert(Box::new(alert.clone())));
        }

        // `InstanceState::WaitingForNetworkConfig` holds a new instance until
        // every DPU applies the host network configuration, whatever
        // `allow_unhealthy` was. A DPU that has not applied the current version
        // may never apply the next one, so the host is not offered. This check
        // stays last so that hosts blocked above keep their reason.
        if !self.managed_host_network_config_version_synced() {
            return Err(NotAllocatableReason::DpuNetworkConfigNotApplied);
        }

        Ok(())
    }

    /// Derives the aggregate health of the Managed Host based on individual
    /// health reports
    ///
    /// Rack component inventory shortages remain rack-scoped; other rack alerts
    /// are included unless a host replacement report takes precedence.
    ///
    /// Also runs on the compact snapshot, see [`Self::is_usable_as_instance`].
    pub fn derive_aggregate_health(&mut self, host_health_config: HostHealthConfig) {
        let source = "aggregate-host-health".to_string();
        let observed_at = Some(chrono::Utc::now());

        // If there is an [`HealthReportApplyMode::Replace`] health report override on
        // the host, then use that. A host-level Replace takes full precedence,
        // including over any rack-level overrides.
        if let Some(mut over) = self.host_snapshot.health_reports.replace.clone() {
            over.source = source;
            over.observed_at = observed_at;
            self.aggregate_health = over;
            return;
        }

        let mut output = health_report::HealthReport::empty("".to_string());

        let merge_or_timeout =
            |output: &mut HealthReport, input: &Option<HealthReport>, target: String| {
                if let Some(input) = input {
                    output.merge(input);
                } else {
                    output.merge(&HealthReport::heartbeat_timeout(
                        "".to_string(),
                        target,
                        "".to_string(),
                        true,
                        false,
                    ));
                }
            };

        // Merge DPU's alerts.  If DPU alerts should be suppressed, than remove the classification from the
        // alert so that metrics won't show a critical issue.
        let suppress_dpu_alerts = self.managed_state.suppress_dpu_alerts();
        for snapshot in self.dpu_snapshots.iter_mut() {
            if let Some(over) = snapshot.health_reports.replace.as_mut() {
                let source = over.source.clone();
                Self::merge_override_report_with_hw_health(
                    &mut output,
                    &source,
                    over,
                    host_health_config.hardware_health_reports,
                );
                continue;
            }

            let health_report = if suppress_dpu_alerts {
                let mut health_report = snapshot.dpu_agent_health_report().cloned();

                if let Some(health_report) = &mut health_report {
                    for alert in &mut health_report.alerts {
                        alert.classifications.clear();
                    }
                }
                health_report
            } else {
                snapshot.dpu_agent_health_report().cloned()
            };

            if let Some(network_status_observation) = snapshot.network_status_observation.as_ref()
                && let Some(health_report) = network_status_observation
                    .expired_version_health_report(
                        host_health_config.dpu_agent_version_staleness_threshold,
                        host_health_config.prevent_allocations_on_stale_dpu_agent_version,
                    )
            {
                output.merge(&health_report);
            }

            merge_or_timeout(&mut output, &health_report, "forge-dpu-agent".to_string());

            for (source, over) in snapshot
                .health_reports
                .merges
                .iter_mut()
                .filter(|(source, _)| source.as_str() != HealthReport::DPU_AGENT_SOURCE)
            {
                Self::merge_override_report_with_hw_health(
                    &mut output,
                    source,
                    over,
                    host_health_config.hardware_health_reports,
                );
            }
        }

        let mut has_host_hardware_health = false;
        for (source, over) in self.host_snapshot.health_reports.merges.iter_mut() {
            let merged_hardware = Self::merge_override_report_with_hw_health(
                &mut output,
                source,
                over,
                host_health_config.hardware_health_reports,
            );
            has_host_hardware_health |= merged_hardware;
        }

        if host_health_config.hardware_health_reports == HardwareHealthReportsConfig::Enabled
            && !has_host_hardware_health
        {
            merge_or_timeout(&mut output, &None, "hardware-health".to_string());
        }

        if let Some(rack_overrides) = &self.rack_health_overrides {
            for report in rack_overrides
                .replace
                .iter()
                .chain(rack_overrides.merges.values())
            {
                // Rack-only alerts are actionable at the rack, not on each host.
                // Filter before merging so host-owned alerts remain untouched.
                let mut report = report.clone();
                report
                    .alerts
                    .retain(|alert| !RACK_ONLY_PROBES.contains(&alert.id));
                output.merge(&report);
            }
        }

        output.source = source;
        output.observed_at = observed_at;
        self.aggregate_health = output;
    }

    /// Returns true when every DPU in the host topology has applied the current
    /// host network configuration.
    ///
    /// Each topology DPU must have a `MachineNetworkStatusObservation` whose
    /// `network_config_version` matches `host_snapshot.network_config.version`.
    /// Matching by machine ID prevents an empty or partial `dpu_snapshots` load
    /// from appearing current. A host with no topology DPUs is already current.
    pub fn managed_host_network_config_version_synced(&self) -> bool {
        let host_version = self.host_snapshot.network_config.version;

        self.host_snapshot
            .associated_dpu_machine_ids()
            .into_iter()
            .all(|dpu_machine_id| {
                self.dpu_snapshots
                    .iter()
                    .find(|dpu_snapshot| dpu_snapshot.id == dpu_machine_id)
                    .is_some_and(|dpu_snapshot| {
                        dpu_snapshot.managed_host_network_config_version_synced(host_version)
                    })
            })
    }

    /// `needs_site_prefix_isolation` selects hosts that can still serve tenant
    /// traffic, including assignments that have not switched out of Admin yet.
    /// A deleted Instance is not proof that forwarding stopped. Hosts remain
    /// included until every expected DPU acknowledges the return to Admin, or
    /// decommissioning finishes replacing the managed DPU configuration.
    /// `WaitingForNetworkReconfig` and `Failed` hosts need no further update
    /// once every DPU acknowledges their current Admin configuration and every
    /// secondary service port has current withdrawal evidence. Active secondary
    /// service ports still need routing updates while the host remains on Admin.
    /// A later transition to Tenant requests a new network version before forwarding.
    pub fn needs_site_prefix_isolation(&self) -> bool {
        if self.host_snapshot.associated_dpu_machine_ids().is_empty()
            || matches!(
                self.managed_state,
                ManagedHostState::Decommissioning {
                    decommissioning_state: DecommissioningState::Decommissioned,
                }
            )
        {
            return false;
        }

        if self.use_admin_network()
            && matches!(
                self.managed_state,
                ManagedHostState::Assigned {
                    instance_state: InstanceState::WaitingForNetworkReconfig
                        | InstanceState::Failed { .. },
                }
            )
        {
            // Secondary Admin responses can still route service traffic; only current withdrawal
            // evidence makes a retained endpoint safe to omit from routing updates and completion.
            return !self.managed_host_network_config_version_synced()
                || self.instance.as_ref().is_some_and(|instance| {
                    instance
                        .config
                        .network
                        .service_interfaces
                        .iter()
                        .filter(|endpoint| {
                            Some(endpoint.dpu_id)
                                != self.host_snapshot.primary_attached_dpu_machine_id()
                        })
                        .any(|endpoint| {
                            instance
                                .config
                                .extension_services
                                .service_configs
                                .iter()
                                .find(|attachment| attachment.id == Some(endpoint.attachment_id))
                                .is_none_or(|attachment| attachment.removed.is_none())
                                || !self
                                    .dpu_snapshots
                                    .iter()
                                    .find(|dpu| dpu.id == endpoint.dpu_id)
                                    .is_some_and(|dpu| {
                                        network_acknowledged(
                                            &self.host_snapshot,
                                            &self.managed_state,
                                            instance,
                                            dpu,
                                            ServiceVpcChainIntent::Retiring,
                                        )
                                    })
                        })
                });
        }

        self.instance.is_some()
            || !self.use_admin_network()
            || matches!(self.managed_state, ManagedHostState::Assigned { .. })
            || (matches!(
                self.managed_state,
                ManagedHostState::ForceDeletion | ManagedHostState::Decommissioning { .. }
            ) && !self.managed_host_network_config_version_synced())
    }

    /// Sort the DPUs by pci address and then make sure the primary DPU is the first.
    pub fn sort_dpu_snapshots(&mut self) -> Result<(), ManagedHostStateSnapshotError> {
        let mac_pci_map: HashMap<MacAddress, Option<&str>> = self
            .host_snapshot
            .status
            .hardware_info
            .iter()
            .flat_map(|hi| &hi.network_interfaces)
            .map(|interface| {
                (
                    interface.mac_address,
                    interface
                        .pci_properties
                        .as_ref()
                        .and_then(|pci| pci.slot.as_deref()),
                )
            })
            .collect();

        self.dpu_snapshots
            .sort_by(|lhs, rhs| compare_dpus(lhs, rhs, &mac_pci_map));

        let primary_interface = self
            .host_snapshot
            .status
            .interfaces
            .iter()
            .find(|interface| interface.primary_interface);
        let primary_dpu_id =
            primary_interface.and_then(|interface| interface.attached_dpu_machine_id);

        if let Some(primary_dpu_id) = primary_dpu_id {
            let index = self
                .dpu_snapshots
                .iter()
                .position(|x| x.id == primary_dpu_id)
                .ok_or({
                    ManagedHostStateSnapshotError::MissingPrimaryDpu(
                        self.host_snapshot.id,
                        primary_dpu_id,
                    )
                })?;

            if index != 0 {
                let snapshot = self.dpu_snapshots.remove(index);
                self.dpu_snapshots.insert(0, snapshot);
            }
        } else if primary_interface.is_none() && self.has_managed_dpus() {
            // DPU hosts still need some primary interface so boot/network callers have a host
            // primary to anchor on. A present primary interface without an attached DPU is valid:
            // ExpectedMachine can declare a non-DPU host admin NIC as primary, and in that case no
            // DPU should be promoted ahead of PCI order.
            return Err(ManagedHostStateSnapshotError::PrimaryInterfaceMissing(
                self.host_snapshot.id,
            ));
        };

        Ok(())
    }
}

/// Orders DPUs by the host PCI slot of their factory MAC. DPUs without a slot
/// come next, then DPUs without a factory MAC. The order is total, so sorting
/// stays valid when hardware info is not loaded.
fn compare_dpus(
    lhs: &DpuMachine,
    rhs: &DpuMachine,
    mac_pci: &HashMap<MacAddress, Option<&str>>,
) -> Ordering {
    let sort_key = |dpu: &DpuMachine| {
        let mac: Option<MacAddress> = dpu
            .status
            .hardware_info
            .as_ref()
            .and_then(|hi| hi.dpu_info.as_ref())
            .and_then(|di| di.factory_mac_address.parse().ok());
        let slot = mac.and_then(|mac| mac_pci.get(&mac).copied().flatten());
        (mac.is_none(), slot.is_none(), slot)
    };
    sort_key(lhs).cmp(&sort_key(rhs))
}

/// Represents the last_reboot_requested data
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
pub enum MachineLastRebootRequestedMode {
    Reboot,
    PowerOff,
    PowerOn,
    GracefulShutdown,
}

impl Display for MachineLastRebootRequestedMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineLastRebootRequested {
    pub time: DateTime<Utc>,
    pub mode: MachineLastRebootRequestedMode,
    pub restart_verified: Option<bool>,
    pub verification_attempts: Option<i32>,
}

impl Default for MachineLastRebootRequested {
    fn default() -> Self {
        MachineLastRebootRequested {
            time: Default::default(),
            mode: MachineLastRebootRequestedMode::Reboot,
            restart_verified: None,
            verification_attempts: None,
        }
    }
}

/// A machine whose ID may identify any machine kind.
pub type AnyMachine = Machine<MachineId>;
/// A machine with an ID known to be a DPU (fm100d).
pub type DpuMachine = Machine<DpuMachineId>;
/// A machine with an ID known to be a predicted host (fm100p).
pub type PredictedHostMachine = Machine<PredictedHostMachineId>;
/// A machine with an ID known to be either a stable (fm100h) or predicted (fm100p) host.
pub type HostMachine = Machine<HostMachineId>;
/// A machine with an ID known to be a stable host (fm100h ID).
pub type StableHostMachine = Machine<StableHostMachineId>;

impl DpuMachine {
    /// NIC firmware version from DPU discovery or live component verification during a combined update.
    pub fn reported_nic_firmware_version(&self) -> Option<&str> {
        self.status
            .hardware_info
            .as_ref()?
            .dpu_info
            .as_ref()
            .map(|dpu| dpu.firmware_version.as_str())
    }
}

/// A machine is a standalone system that performs network booting via normal DHCP processes.
#[derive(Debug, Clone)]
pub struct Machine<ID: MachineIdSubtypeTrait> {
    /// The ID of the machine, this is an internal identifier in the database that's unique for
    /// all machines managed by this instance of carbide.
    pub id: ID,

    /// The current state of the machine.
    pub state: Versioned<ManagedHostState>,

    /// The current network state of the machine, excluding the tenant related
    /// configuration. The latter will be tracked as part of the InstanceNetworkConfig.
    pub network_config: Versioned<ManagedHostNetworkConfig>,

    /// The most recent status forge-dpu-agent observed. Tells us if network_config has been
    /// applied yet, and other useful things.
    pub network_status_observation: Option<MachineNetworkStatusObservation>,

    /// A list of [StateHistoryRecord]s that this machine has experienced
    pub history: Vec<StateHistoryRecord>,

    /// Machine metadata
    pub metadata: Metadata,

    /// Shared edit version, including metadata and NIC firmware machine and card
    /// selection changes.
    pub version: ConfigVersion,
    // Columns for these exist, but are unused in rust code
    // /// When this machine record was created
    // pub created: DateTime<Utc>,
    // /// When the machine record was last modified
    // pub updated: DateTime<Utc>,
    // /// When the machine was last deployed
    // pub deployed: Option<DateTime<Utc>>,
    /// The rack this machine is assigned to (sourced from the expected-machine record at
    /// ingestion time; not operator-mutable).
    pub rack_id: Option<RackId>,

    /// Desired machine configuration.
    pub config: MachineConfig,

    /// System-observed state.
    pub status: MachineStatus,

    /// All health report sources
    pub health_reports: HealthReportSources,

    /// Last time when machine reprovision requested.
    pub reprovision_requested: Option<ReprovisionRequest>,

    /// Last time when host reprovision requested
    pub host_reprovision_requested: Option<HostReprovisionRequest>,

    /// When set by an operator, the state controller tears down the host's instance
    /// and DPF resources, then re-ingests it.
    pub reset_requested: Option<ResetRequest>,

    /// Records force-delete intent and its Admin acknowledgement requirement until Machine
    /// deletion. `None` means no intent has been recorded; `Some(false)` still prevents allocation
    /// without requiring the Admin acknowledgement wait.
    pub force_delete_requires_admin_ack: Option<bool>,

    /// When set by an external entity, the state controller transitions the host into
    /// [`ManagedHostState::Maintenance`] to execute the requested operation.
    pub machine_maintenance_requested: Option<MachineMaintenanceRequest>,

    /// Desired Astra plane maintenance keyed by logical interface name; absent on non-Astra machines.
    pub spx_multiplane: Option<MachineSpxMultiplane>,

    /// When set by the API, the state controller transitions an unassigned managed host into the
    /// decommissioning workflow and clears the marker in the same transaction.
    pub decommission_requested: bool,

    /// Operator "force-converge this BMC now" request. Set on the machine
    /// that owns the BMC (a host machine for its host BMC, a DPU machine for its
    /// DPU BMC). When `true`, the machine state controller enters `RotatingBmc`
    /// and force-converges this machine's single BMC on its next sweep,
    /// bypassing the passive site-wide gate and the device's backoff quarantine.
    pub bmc_credential_rotation_requested: bool,

    /// Operator "force-converge this UEFI credential now" request.
    /// Set on the machine that owns the UEFI credential (a host machine for its
    /// host UEFI; a DPU machine for its DPU UEFI). When
    /// `true`, the machine state controller enters `RotatingHostUefi` (or
    /// `RotatingDpuUefi` for a DPU) and force-converges this machine's UEFI
    /// credential on its next sweep,
    /// bypassing the passive site-wide gate and the device's backoff quarantine.
    pub uefi_credential_rotation_requested: bool,

    /// Force the rotation of the NIC lockdown keys on this host.
    /// Bypasses the site-config flag for NIC lockdown rotation.
    pub lockdown_ikm_credential_rotation_requested: bool,

    /// Does the forge-dpu-agent on this DPU need upgrading?
    pub dpu_agent_upgrade_requested: Option<UpgradeDecision>,

    /// The result of the last attempt to change state
    pub controller_state_outcome: Option<PersistentStateHandlerOutcome>,

    // Is the bios password set on the machine
    pub bios_password_set_time: Option<DateTime<Utc>>,

    /// Last host validation finished.
    pub last_machine_validation_time: Option<DateTime<Utc>>,

    /// current discovery validation id.
    pub discovery_machine_validation_id: Option<MachineValidationId>,

    /// current cleanup validation id.
    pub cleanup_machine_validation_id: Option<MachineValidationId>,

    /// current on demand validation id.
    pub on_demand_machine_validation_id: Option<MachineValidationId>,

    pub on_demand_machine_validation_request: Option<bool>,

    pub asn: Option<u32>,

    /// Per-host profile for state-machine-affecting settings, seeded from the
    /// expected-machine record. Future per-host knobs that influence ingestion
    /// or state transitions should be added here.
    pub host_profile: HostProfile,

    /// Rack-level firmware upgrade status, updated by the rack state machine.
    pub rack_fw_details: Option<RackFirmwareUpgradeStatus>,

    /// Timestamp when manual firmware upgrade was marked as completed
    /// TEMPORARY: Used for workflow where manual upgrades are required before automatic ones
    /// TODO: Remove after upgrade-through-scout is complete
    pub manual_firmware_upgrade_completed: Option<DateTime<Utc>>,
}

impl<ID: MachineIdSubtypeTrait> Machine<ID> {
    /// Reconstruct this machine into type with a different ID. Should be an efficient memcpy
    fn with_id<NewID>(self, new_id: NewID) -> Machine<NewID>
    where
        NewID: MachineIdSubtypeTrait,
    {
        Machine {
            id: new_id,
            state: self.state,
            network_config: self.network_config,
            network_status_observation: self.network_status_observation,
            history: self.history,
            metadata: self.metadata,
            version: self.version,
            rack_id: self.rack_id,
            config: self.config,
            status: self.status,
            health_reports: self.health_reports,
            reprovision_requested: self.reprovision_requested,
            host_reprovision_requested: self.host_reprovision_requested,
            reset_requested: self.reset_requested,
            force_delete_requires_admin_ack: self.force_delete_requires_admin_ack,
            machine_maintenance_requested: self.machine_maintenance_requested,
            spx_multiplane: self.spx_multiplane,
            decommission_requested: self.decommission_requested,
            bmc_credential_rotation_requested: self.bmc_credential_rotation_requested,
            uefi_credential_rotation_requested: self.uefi_credential_rotation_requested,
            lockdown_ikm_credential_rotation_requested: self
                .lockdown_ikm_credential_rotation_requested,
            dpu_agent_upgrade_requested: self.dpu_agent_upgrade_requested,
            controller_state_outcome: self.controller_state_outcome,
            bios_password_set_time: self.bios_password_set_time,
            last_machine_validation_time: self.last_machine_validation_time,
            discovery_machine_validation_id: self.discovery_machine_validation_id,
            cleanup_machine_validation_id: self.cleanup_machine_validation_id,
            on_demand_machine_validation_id: self.on_demand_machine_validation_id,
            on_demand_machine_validation_request: self.on_demand_machine_validation_request,
            asn: self.asn,
            host_profile: self.host_profile,
            rack_fw_details: self.rack_fw_details,
            manual_firmware_upgrade_completed: self.manual_firmware_upgrade_completed,
        }
    }

    /// Converts this machine to a narrower ID when its ID has the required kind. (so AnyMachine to
    /// DpuMachine, etc)
    pub fn try_into_subtype<NewID>(self) -> Result<Machine<NewID>, InvalidMachineType>
    where
        NewID: MachineIdSubtypeTrait,
    {
        let new_id = self.id.to_machine_id().try_into().map_err(Into::into)?;
        Ok(self.with_id(new_id))
    }

    /// Converts this machine to a compatible, broader ID subtype (so DpuMachine to AnyMachine, etc)
    pub fn into_subtype<NewID>(self) -> Machine<NewID>
    where
        NewID: MachineIdSubtypeTrait + From<ID>,
    {
        let new_id = NewID::from(self.id);
        self.with_id(new_id)
    }
}

macro_rules! impl_try_from_any_machine {
    ($type:ty) => {
        impl TryFrom<AnyMachine> for $type {
            type Error = InvalidMachineType;
            fn try_from(value: AnyMachine) -> Result<Self, Self::Error> {
                value.try_into_subtype()
            }
        }
    };
}

macro_rules! impl_from_host_machine_subtype {
    ($type:ty) => {
        impl From<$type> for HostMachine {
            fn from(value: $type) -> Self {
                value.into_subtype()
            }
        }
    };
}

impl_try_from_any_machine!(HostMachine);
impl_try_from_any_machine!(DpuMachine);
impl_try_from_any_machine!(PredictedHostMachine);
impl_try_from_any_machine!(StableHostMachine);

impl_from_host_machine_subtype!(PredictedHostMachine);
impl_from_host_machine_subtype!(StableHostMachine);

// Dpf status field.
#[derive(Debug, Default, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Dpf {
    // This field is copied from expected_machines.
    pub enabled: bool,
    // If dpf is used for ingestion.
    pub used_for_ingestion: bool,
}

/// Per-host profile for settings that affect state-machine progression,
/// seeded from the expected-machine record at discovery time. Add new
/// per-host knobs here rather than creating separate JSONB columns.
#[derive(Debug, Default, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostProfile {
    /// When `true` the ingestion state machine skips re-enabling lockdown
    /// after BIOS/UEFI configuration.
    pub disable_lockdown: bool,
    /// When `true` this machine is designated to retain-hbn-config-on-boot.
    /// This records the offline-boot designation; HBN persistence must be
    /// configured separately. No state machine consumes this designation.
    /// Defaulted on deserialization
    /// because snapshots written before this field exists omit it.
    #[serde(default)]
    pub retain_hbn_config_on_boot: bool,
}

impl HostProfile {
    /// Resolve a runtime `HostProfile` from an optional expected-machine
    /// record. When `None` (no expected-machine entry) every field falls
    /// back to its default.
    ///
    /// New profile fields should be resolved here so the
    /// expected-machine → machine conversion stays in one place.
    pub fn from_expected_machine(data: Option<&ExpectedMachineData>) -> Self {
        match data {
            Some(d) => Self {
                disable_lockdown: d
                    .host_lifecycle_profile
                    .disable_lockdown
                    .unwrap_or_default(),
                retain_hbn_config_on_boot: d
                    .host_lifecycle_profile
                    .retain_hbn_config_on_boot
                    .unwrap_or_default(),
            },
            None => Self::default(),
        }
    }
}

// We need to implement FromRow because we can't associate dependent tables with the default derive
// (i.e. it can't default unknown fields)
impl<'r, ID: MachineIdSubtypeTrait> FromRow<'r, PgRow> for Machine<ID>
where
    Machine<ID>: TryFrom<MachineSnapshotPgJson, Error = sqlx::Error>,
{
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        // Json<T> deserializes the row bytes straight into the snapshot
        // struct, skipping the intermediate serde_json::Value DOM.
        let json: sqlx::types::Json<MachineSnapshotPgJson> = row.try_get(0)?;
        json.0.try_into()
    }
}

impl<ID: MachineIdSubtypeTrait> Machine<ID> {
    /// Returns whether the Machine is a DPU, based on the HardwareInfo that
    /// was available when the Machine was discovered
    pub fn is_dpu(&self) -> bool {
        self.id.machine_type().is_dpu()
    }

    pub fn bmc_vendor(&self) -> bmc_vendor::BMCVendor {
        match self.status.hardware_info.as_ref() {
            Some(hw) => hw.bmc_vendor(),
            None => bmc_vendor::BMCVendor::Unknown,
        }
    }

    /// Whether this machine's BMC must have its lockdown disabled before its
    /// UEFI (BIOS setup) password can be changed, and re-enabled afterward.
    /// Dell and Lenovo XCC BMCs can lock BIOS settings. On older Lenovo
    /// firmware, the Redfish client skips the unsupported OEM controls.
    pub fn needs_bmc_unlock_for_uefi_setup(&self) -> bool {
        matches!(
            self.bmc_vendor(),
            bmc_vendor::BMCVendor::Dell | bmc_vendor::BMCVendor::Lenovo
        )
    }

    /// Does the forge-dpu-agent on this DPU need upgrading?
    pub fn needs_agent_upgrade(&self) -> bool {
        self.dpu_agent_upgrade_requested
            .as_ref()
            .map(|d| d.should_upgrade)
            .unwrap_or(false)
    }

    /// Return the current state of the machine.
    pub fn current_state(&self) -> &ManagedHostState {
        &self.state.value
    }

    /// Return the current version of state of the machine.
    pub fn current_version(&self) -> ConfigVersion {
        self.state.version
    }

    /// Whether SKU verification is pending for the current state revision.
    /// Callers separately apply BOM enablement and assigned-SKU policy.
    pub fn is_sku_verification_requested(&self) -> bool {
        self.status
            .hw_sku
            .as_ref()
            .is_some_and(|status| status.verification_requested_for(self.state.version))
    }

    /// Returns the desired boot-interface version whose persisted convergence
    /// status is not current, if any.
    ///
    /// Comparing versions keeps the Ready-state decision DB-only. Redfish is
    /// queried only after the controller has persisted
    /// [`ManagedHostState::BootConfiguring`].
    pub fn pending_boot_interface_config_version(&self) -> Option<ConfigVersion> {
        pending_boot_interface_config_version(
            self.config
                .desired_boot_interface
                .as_ref()
                .map(|desired| desired.version),
            self.status
                .boot_interface_status_observation
                .as_ref()
                .map(|observation| observation.config_version),
        )
    }

    /// Latest health report received from forge-dpu-agent.
    pub fn dpu_agent_health_report(&self) -> Option<&HealthReport> {
        self.health_reports
            .merges
            .get(HealthReport::DPU_AGENT_SOURCE)
    }

    /// Latest health report generated by validation tests.
    ///
    /// Machine validation is stored as a regular merge health report source in
    /// `health_reports`, but callsites that update it need a convenient default.
    pub fn machine_validation_health_report(&self) -> HealthReport {
        self.health_reports
            .merges
            .get(HealthReport::MACHINE_VALIDATION_SOURCE)
            .cloned()
            .unwrap_or_else(|| {
                HealthReport::empty(HealthReport::MACHINE_VALIDATION_SOURCE.to_string())
            })
    }

    /// Latest SKU validation health report, if validation found alerts.
    pub fn sku_validation_health_report(&self) -> Option<&HealthReport> {
        self.health_reports
            .merges
            .get(HealthReport::SKU_VALIDATION_SOURCE)
    }

    /// Latest site-explorer health report, if exploration found alerts.
    pub fn site_explorer_health_report(&self) -> Option<&HealthReport> {
        self.health_reports
            .merges
            .get(HealthReport::SITE_EXPLORER_SOURCE)
    }

    /// K8s-safe identifier derived from the BMC MAC address, used as both the
    /// DPF node and device component in CR names.
    /// e.g. `9C:63:C0:E6:B4:3D` -> `9c-63-c0-e6-b4-3d`.
    /// Not using Machine ID because it's too long, and not using IP because it's not stable.
    pub fn dpf_id(&self) -> Option<String> {
        self.status.bmc_info.mac.map(|mac| {
            let [a, b, c, d, e, f] = mac.bytes();
            format!("{a:02x}-{b:02x}-{c:02x}-{d:02x}-{e:02x}-{f:02x}")
        })
    }

    pub fn loopback_ip(&self) -> Option<IpAddr> {
        self.network_config.loopback_ip
    }

    /// Returns the DPU's reserved FNN IPv6 loopback when its optional pool is
    /// configured.
    pub fn loopback_ip_v6(&self) -> Option<Ipv6Addr> {
        self.network_config.loopback_ip_v6
    }

    /// Returns all associated DPU Machine IDs if this is Host Machine
    pub fn associated_dpu_machine_ids(&self) -> Vec<DpuMachineId> {
        if self.is_dpu() {
            return Vec::new();
        }

        self.status
            .interfaces
            .iter()
            .filter_map(|i| i.attached_dpu_machine_id)
            .collect::<Vec<DpuMachineId>>()
    }

    pub fn bmc_addr(&self) -> Option<SocketAddr> {
        self.status
            .bmc_info
            .ip
            .map(|ip| SocketAddr::new(ip, self.status.bmc_info.port.unwrap_or(443)))
    }

    /// If this machine is a DPU, returns whether the version of the
    /// given ManagedHostNetworkConfig (which is a host-level versioned
    /// config that is kept in sync across all DPUs on a host) has been
    /// applied + reported back as same by the carbide-dpu-agent.
    pub fn managed_host_network_config_version_synced(&self, host_version: ConfigVersion) -> bool {
        let dpu_observation = self.network_status_observation.as_ref();

        let dpu_observed_version: ConfigVersion = match dpu_observation {
            None => {
                return false;
            }
            Some(network_status) => match network_status.network_config_version {
                None => {
                    return false;
                }
                Some(version) => version,
            },
        };

        host_version == dpu_observed_version
    }

    pub fn to_capabilities(&self) -> Option<MachineCapabilitiesSet> {
        self.status.hardware_info.as_ref().map(|info| {
            MachineCapabilitiesSet::from_hardware_info(
                info,
                self.status.infiniband_status_observation.as_ref(),
                self.associated_dpu_machine_ids(),
                &self.status.interfaces,
            )
        })
    }

    pub fn get_device_locator_for_dpu_id(
        &self,
        dpu_machine_id: &DpuMachineId,
    ) -> ModelResult<DeviceLocator> {
        let (id_to_device_map, device_to_id_map) = self.get_dpu_device_and_id_mappings()?;

        if let Some(device) = id_to_device_map.get(dpu_machine_id)
            && let Some(id_vec) = device_to_id_map.get(device)
            && let Some(instance) = id_vec.iter().position(|id| id == dpu_machine_id)
        {
            return Ok(DeviceLocator {
                device: device.clone(),
                device_instance: instance,
            });
        }
        Err(ModelError::DpuMappingError(format!(
            "No device instance found for dpu {} in machine {}",
            dpu_machine_id, self.id
        )))
    }

    pub fn primary_attached_dpu_machine_id(&self) -> Option<DpuMachineId> {
        self.status
            .interfaces
            .iter()
            .find(|iface| iface.primary_interface)
            .and_then(|iface| iface.attached_dpu_machine_id)
    }

    pub fn get_dpu_device_and_id_mappings(&self) -> ModelResult<DpuDeviceMappings> {
        if self.is_dpu() {
            return Err(ModelError::DpuMappingError(
                "get_device_instance_and_dpu_id_mapping called on dpu".to_string(),
            ));
        }

        let hardware_info = self.status.hardware_info.as_ref().ok_or_else(|| {
            ModelError::DpuMappingError(format!(
                "Missing hardware information for machine {}",
                self.id
            ))
        })?;

        let mut id_to_device_map: HashMap<DpuMachineId, String> = HashMap::default();
        let mut device_to_id_map: HashMap<String, Vec<DpuMachineId>> = HashMap::default();
        // in order to ensure that the primary dpu is assigned a network config, it is configured first.
        // hardware_interfaces has the primary dpu as the first interface, self.status.interfaces may not.
        // iterate over hardware_interfaces and match it to self.status.interfaces using the mac address
        for hardware_iface in &hardware_info.network_interfaces {
            if let Some(pci) = &hardware_iface.pci_properties
                && let Some(iface) = self
                    .status
                    .interfaces
                    .iter()
                    .find(|i| i.mac_address == hardware_iface.mac_address)
                && let Some(dpu_machine_id) = iface.attached_dpu_machine_id
            {
                id_to_device_map.insert(dpu_machine_id, pci.device.clone());
                let id_vec = device_to_id_map.entry(pci.device.clone()).or_default();
                id_vec.push(dpu_machine_id);
            }
        }

        Ok((id_to_device_map, device_to_id_map))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct DpuDiscoveringStates {
    pub states: HashMap<DpuMachineId, DpuDiscoveringState>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct DpuInitStates {
    pub states: HashMap<DpuMachineId, DpuInitState>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct DpuReprovisionStates {
    pub states: HashMap<DpuMachineId, ReprovisionState>,
}

/// Possible Machine state-machine implementation
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
/// Possible ManagedHost state-machine implementation
/// Only DPU machine field in DB will contain state. Host will be empty. DPU state field will be
/// used to derive state for DPU and Host both.
pub enum ManagedHostState {
    /// Dpu was discovered by a site-explorer and is being configuring via redfish.
    DpuDiscoveringState {
        dpu_states: DpuDiscoveringStates,
    },
    /// DPU is not yet ready.
    DPUInit {
        dpu_states: DpuInitStates,
    },
    /// DPU is ready, Host is not yet Ready.
    // We don't need dpu_states as DPU's machine state is always Ready here.
    HostInit {
        machine_state: MachineState,
    },
    /// Host validation state for machine and DPU validation
    Validation {
        validation_state: ValidationState,
    },
    /// Host is Ready for instance creation.
    Ready,

    /// Host is being removed from managed service.
    Decommissioning {
        decommissioning_state: DecommissioningState,
    },

    /// Host is being torn down and re-ingested at an operator's request.
    Reset {
        reset_state: ResetState,
    },

    /// An unassigned Ready host is converging its Redfish boot configuration
    /// to the desired boot interface persisted on the machine.
    ///
    /// The desired target and version are captured when convergence starts.
    /// The controller checks that version before issuing new Redfish writes,
    /// uses the captured target while work is in flight, and records it
    /// verified only when the version is still current after final observation.
    BootConfiguring {
        desired_version: ConfigVersion,
        desired_boot_interface: MachineBootInterfaceTarget,
        /// Number of complete reconciliation passes retried because the final
        /// Redfish observation drifted after lockdown was restored.
        #[serde(default)]
        post_lock_verification_retry_count: u32,
        boot_config_state: ReadyBootConfigState,
    },

    /// Host is executing an operator-requested maintenance operation.
    Maintenance {
        operation: MachineMaintenanceOperation,
        /// The request admitted before external work began. Older saved states
        /// omit this, so their completion must leave pending requests alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<MachineMaintenanceRequest>,
    },

    /// Host-owned generic NIC firmware work, separate from legacy DPA commands.
    NicFirmwareUpdating {
        /// Frozen requests and durable progress for the admitted cards.
        operation: nic_firmware::NicFirmwareOperation,
    },

    /// Host is assigned to an Instance.
    Assigned {
        instance_state: InstanceState,
    },
    /// Some cleanup is going on.
    // This is host specific state. We expect DPU to be in Ready state.
    WaitingForCleanup {
        cleanup_state: CleanupState,
        #[serde(default)]
        cleanup_context: CleanupContext,
    },

    /// A forced deletion process has been triggered by the admin CLI
    /// State controller will no longer manage the Machine
    ForceDeletion,

    /// A dummy state used to create DPU in beginning. State will sync to Init when host will be
    /// created.
    Created,

    /// Enable Astra on CX9 NICs if necessary
    ConfigureAstra {
        #[serde(default)]
        configure_astra_state: ConfigureAstraState,
    },

    /// Machine moved to failed state. Recovery will be based on FailedCause
    Failed {
        details: FailureDetails,
        machine_id: MachineId,
        #[serde(default)]
        retry_count: u32,
    },

    /// State used to indicate that DPU reprovisioning is going on.
    DPUReprovision {
        dpu_states: DpuReprovisionStates,
    },

    /// State used to indicate that host reprovisioning is going on
    HostReprovision {
        reprovision_state: HostReprovisionState,
        #[serde(default)]
        retry_count: u32,
    },

    /// The host and/or its DPUs are converging their BMC root credential to the
    /// staged site-wide rotation target. A pool-only, top-level state:
    /// it blocks instance creation (which requires exact `Ready`) for the bounded
    /// duration of the rotation. Per-device backoff/quarantine is owned by the
    /// rotation engine's `device_credential_rotation` bookkeeping, so this state
    /// carries only a retry budget for transient handler failures.
    RotatingBmc {
        #[serde(default)]
        retry_count: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dpf_rotation: Option<Box<DpfBmcRotation>>,
    },

    /// The host is converging its own UEFI (BIOS setup) password to the staged
    /// site-wide rotation target. A pool-only, top-level state: it
    /// blocks instance creation (which requires exact `Ready`) for the bounded
    /// duration of the rotation. Unlike `RotatingBmc`, applying a new UEFI
    /// password requires a BIOS config job plus a full host power-cycle, so this
    /// state carries the multi-tick [`UefiSetupInfo`] sub-state (job id + step).
    /// Unlike the single-tick `RotatingBmc`, there is no separate handler retry
    /// budget: transient failures use the state framework's built-in retry (as
    /// the ingestion UEFI-setup FSM does) and device-level faults are backed off
    /// by the rotation engine's `device_credential_rotation` bookkeeping.
    ///
    /// This state is host-specific on purpose: a DPU's UEFI password is a
    /// distinct device (keyed by the DPU BMC MAC), applied through a DPU restart
    /// rather than a host power-cycle, and a host can carry several DPUs. That
    /// gets its own sibling `RotatingDpuUefi` state rather than an overloaded
    /// discriminator here.
    RotatingHostUefi {
        uefi_setup_info: UefiSetupInfo,
    },

    /// One of the host's DPUs is converging its own UEFI (BIOS setup) password
    /// to the staged site-wide `dpu_uefi` rotation target. A
    /// pool-only, top-level state (same instance-creation block as
    /// `RotatingHostUefi`), but keyed to a single DPU: applying a DPU UEFI
    /// password stages a `Bios/Settings` change and commits it with a DPU
    /// restart (distinct from a host power-cycle), so the reboot is scoped to
    /// that DPU. Because a host can carry several DPUs, this state names the
    /// `dpu_machine_id` it is converging and processes one DPU per
    /// `Ready -> RotatingDpuUefi -> Ready` cycle; the Ready entry guard
    /// re-selects the next lagging or force-requested DPU on a later sweep.
    ///
    /// Unlike the host's multi-tick `RotatingHostUefi`, a DPU UEFI change is
    /// applied in a single tick -- stage the `Bios/Settings` change, issue the
    /// DPU restart that commits it, then record convergence -- so this state
    /// carries no [`UefiSetupInfo`] sub-state: it names only the DPU it targets
    /// and re-runs idempotently if the controller restarts mid-tick. Per-device
    /// backoff/quarantine is the rotation engine's `device_credential_rotation`
    /// bookkeeping keyed by that DPU's BMC MAC.
    RotatingDpuUefi {
        dpu_machine_id: DpuMachineId,
    },

    /// The host is rekeying its NIC lockdown keys to the staged
    /// site-wide `lockdown_ikm` target. This host state drives the
    /// cards through a tenant-free `RotateKeyUnlocking -> RotateKeyLocking`
    /// cycle and waits for them to converge.
    RotatingNicLockdown,

    /// State used to indicate the API is currently waiting on the
    /// machine to send attestation measurements, or waiting for
    /// measurements to match a valid/approved measurement bundle,
    /// before continuing on towards a Ready state.
    // This is host specific state. We expect DPU to be in Ready state.
    Measuring {
        measuring_state: MeasuringState,
    },

    // this includes MeasuredBoot and SPDM attestations
    PostAssignedMeasuring {
        attestation_mode: AttestationMode,
    },

    // Ready -> PreAssignedMeasuring -> StartAssignmentCycle -> Move into Assigned State(s)
    PreAssignedMeasuring {
        spdm_measuring_state: SpdmMeasuringState,
    },

    StartAssignmentCycle,

    BomValidating {
        bom_validating_state: BomValidating,
    },
}

/// Progress through the managed host decommissioning workflow.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum DecommissioningState {
    /// Site Explorer is being suppressed before the destructive reset.
    SuppressingSiteExplorer,
    DeconfiguringHost {
        deconfiguring_state: DeconfiguringHostState,
    },
    DeconfiguringDpus {
        dpu_states: HashMap<DpuMachineId, DeconfiguringDpuState>,
    },
    /// OOB DHCP is suppressed before the host power cycle so post-cycle discovers are ignored.
    SuppressingOobDhcp,
    /// Power-cycles the host to force OOB rediscovery against the pre-cycle suppression.
    PowerCyclingHost,
    /// Powers the host back on after the cycle so OOB rediscovery can proceed.
    PoweringOnHost,
    /// Waiting for the pre-cycle OOB DHCP suppression to be acknowledged.
    /// An endpoint skips this wait if its MAC has at least one recorded interface,
    /// every interface has a current `AllocationType::Static` address, and no
    /// current address lies within any configured network prefix.
    WaitingForOobDhcpAcknowledgement,
    /// Resume point for predecessor records; new workflows enter
    /// `FactoryResettingBmcs` directly and suppress DHCP per BMC.
    SuppressingBmcDhcp,
    /// Issues BMC factory resets for the host and its DPUs.
    FactoryResettingBmcs {
        /// BMCs whose factory-reset requests returned successfully.
        completed: HashSet<MachineId>,
    },
    /// Waiting for the pre-reset BMC DHCP suppression to be acknowledged.
    /// An endpoint skips this wait if its MAC has at least one recorded interface,
    /// every interface has a current `AllocationType::Static` address, and no
    /// current address lies within any configured network prefix.
    WaitingForBmcDhcpAcknowledgement,
    /// Managed per-device BMC and DPU credentials are being removed after factory reset.
    DeletingManagedCredentials,
    Decommissioned,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum DeconfiguringHostState {
    DisableLockdown,
    RebootAfterLockdown,
    ClearSuperNicLockdown,
    WaitForSuperNicLockdown,
    ClearUefiPassword,
    WaitForUefiPasswordJobScheduled { job_id: String },
    RebootAfterUefiPassword { job_id: String },
    WaitForUefiPasswordJobCompletion { job_id: String },
    ResetUefiSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum DeconfiguringDpuState {
    DeletingFromDpf,
    InstallingBfb,
    WaitForInstallComplete { task_id: String },
    WaitingForBootAfterBfbInstall,
    Complete,
}

/// Sub-states of [`ManagedHostState::Reset`]: wait for Admin networking before
/// deleting the tenant Instance, then remove the DPF CRs and credential Secrets before re-ingestion.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
#[allow(clippy::enum_variant_names)] // Each step deletes a different owned resource.
pub enum ResetState {
    /// Retains the Instance and its network resources until every topology DPU
    /// acknowledges Admin networking, then deletes them before host cleanup.
    /// A host without an Instance proceeds directly to `DeletingCrs`.
    DeletingInstance,
    /// Deletes the CRs and polls until they are gone. Registration refuses a CR that
    /// still carries a deletionTimestamp, so re-ingestion has to wait for the drain
    /// rather than for the delete to be accepted.
    DeletingCrs,
    /// Deletes NICo-owned per-DPU BMC credential Secrets after DPF resources are gone,
    /// and waits for Secret finalizers before re-ingestion.
    DeletingBmcCredentialSecrets,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum AttestationMode {
    MeasuredBoot {
        measuring_state: MeasuringState,
    },
    SpdmAttestation {
        spdm_measuring_state: SpdmMeasuringState,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum MachineValidatingState {
    RebootHost {
        validation_id: MachineValidationId,
    },
    MachineValidating {
        context: String,
        id: MachineValidationId,
        completed: usize,
        total: usize,
        #[serde(default = "default_true")]
        is_enabled: bool,
    },
    /// Machine validation ensures the host's boot device config is in place.
    /// When it reads reverted -- however it drifted (changed externally, a
    /// BIOS quirk, or the boot NIC dropping off the BMC's inventory during a
    /// reboot's POST) -- these states correct it, mirroring host boot repair:
    /// unlock the BMC, drive the boot-order flow, re-lock, resume validation.
    PrepareBootRepair {
        validation_id: MachineValidationId,
    },
    UnlockForBootRepair {
        validation_id: MachineValidationId,
        unlock_host_state: UnlockHostState,
    },
    CheckBootConfigForRepair {
        validation_id: MachineValidationId,
    },
    ConfigureBootBios {
        validation_id: MachineValidationId,
        #[serde(default)]
        retry_count: u32,
    },
    WaitingForBootBiosJob {
        validation_id: MachineValidationId,
        bios_config_info: BiosConfigInfo,
    },
    PollingBootBiosSetup {
        validation_id: MachineValidationId,
        #[serde(default)]
        retry_count: u32,
    },
    RepairBootConfig {
        validation_id: MachineValidationId,
        set_boot_order_info: SetBootOrderInfo,
    },
    LockAfterBootRepair {
        validation_id: MachineValidationId,
    },
}

/// Action to take after Ready boot convergence restores lockdown.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ReadyBootConfigPostLockAction {
    /// Return to `Prepare` after cleanup, even if DPU network status becomes
    /// current while lockdown is being restored.
    #[serde(rename = "return_to_prepare")]
    ReturnToPrepare,
    /// The boot-config convergence flow could not complete automatically.
    Convergence { failure: String },
    /// An independent host or DPU failure appeared while lockdown was open.
    /// Preserve its original attribution while routing through LockHost.
    Machine {
        machine_id: MachineId,
        details: FailureDetails,
    },
}

/// Progress while a newly ingested host enables Astra (EastWestControl) on
/// its CX9 NICs and waits for the required AC power cycle to take effect.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum ConfigureAstraState {
    /// PATCH Oem.Nvidia.EastWestControlEnabled on each declared CX9 NIC.
    #[default]
    EnableNics,
    /// Wait for the host AC power cycle issued after enabling CX9 NICs.
    WaitingForPowercycle,
}

impl Display for ConfigureAstraState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EnableNics => write!(f, "EnableNics"),
            Self::WaitingForPowercycle => write!(f, "WaitingForPowercycle"),
        }
    }
}

/// `ReadyBootConfigState` persists progress while an unassigned Ready host
/// converges its desired Redfish boot configuration.
///
/// BIOS and boot-order job details reuse the same model types as HostInit,
/// assigned platform configuration, and validation so controller restarts
/// retain vendor job IDs, recovery substates, and retry budgets.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum ReadyBootConfigState {
    /// Observe the target, then inspect lockdown only when convergence may
    /// require a write.
    Prepare,
    /// Disable lockdown, including any vendor-specific reboot and wait.
    UnlockHost {
        #[serde(default)]
        unlock_host_state: UnlockHostState,
    },
    /// Observe BIOS and boot order and select the smallest required update.
    CheckHostConfig,
    /// Run `machine_setup` for the desired boot interface.
    ConfigureBios {
        #[serde(default)]
        retry_count: u32,
    },
    /// Wait for the vendor BIOS configuration job returned by `machine_setup`.
    WaitingForBiosJob { bios_config_info: BiosConfigInfo },
    /// Verify that the BIOS configuration has been applied.
    PollingBiosSetup {
        #[serde(default)]
        retry_count: u32,
    },
    /// Set, apply, and verify boot order.
    SetBootOrder {
        set_boot_order_info: SetBootOrderInfo,
    },
    /// Restore the configured lockdown policy before either conditionally
    /// marking the desired boot-interface version verified or surfacing a
    /// terminal convergence failure.
    LockHost {
        /// Action deferred until lockdown has been restored. Absent on the
        /// successful convergence path. The persisted field keeps its original
        /// name for compatibility with existing controller state.
        #[serde(
            rename = "terminal_failure",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        post_lock_action: Option<ReadyBootConfigPostLockAction>,
        /// Shared restoration deadline and verification requirement.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recovery: Option<ReadyBootLockdownRecovery>,
    },
    /// Restore the full platform policy when BMC-only lockdown is insufficient.
    /// Preserve the captured target and deferred action across the BIOS reboot.
    RestoreFullLockdown {
        /// Action deferred until the full security policy is restored.
        post_lock_action: Option<ReadyBootConfigPostLockAction>,
        /// Persisted boundary for the policy write, restart, boot wait or status poll.
        stage: ReadyBootLockdownStage,
        /// Carried across all restoration stages, including the final LockHost check.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recovery: Option<ReadyBootLockdownRecovery>,
    },
    /// Automated convergence could not complete safely after lockdown was
    /// restored. The host remains unavailable until an operator changes its
    /// desired boot interface, starting a fresh pass from
    /// [`ReadyBootConfigState::Prepare`], or successfully completes a
    /// maintenance operation, which returns the host to
    /// [`ManagedHostState::Ready`].
    Failed { failure: String },
}

/// One total 90-minute restoration budget, using [`slas::BOOT_CONFIGURING`].
/// Expiry requires operator intervention without more writes or restarts. A
/// changed desired target does not re-arm it. Old states acquire their original
/// state timestamp before any restoration effects. Older binaries ignore this
/// metadata on recognized states, losing the deadline and strict final check.
/// They cannot decode the new RestoreFullLockdown variant at all. Its writer
/// gate defaults off until all readers are upgraded. Before an older-code
/// rollback, disable new entries and drain both RestoreFullLockdown and LockHost
/// states with recovery metadata. See the host firmware rollout guide.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct ReadyBootLockdownRecovery {
    pub started_at: DateTime<Utc>,
    /// Once full-policy recovery was needed, unsupported status is not success.
    #[serde(default)]
    pub full_policy_required: bool,
}

/// Persist progress between polls. An external effect can repeat if its state commit fails.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReadyBootLockdownStage {
    /// Submit the full platform lockdown policy.
    SetPolicy,
    /// Wait until the BMC accepts a restart of the powered-on host.
    Reboot,
    /// Wait for the configured UEFI boot interval after the accepted restart.
    WaitForUefiBoot,
    /// Observe full lockdown before continuing boot-target verification.
    PollStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "validation_type", rename_all = "lowercase")]
pub enum ValidationState {
    /// Host machine validation
    /// placeholder for DPU machine validation
    /// TODO: add DPU validation state
    /// SKU validatioon can also be moved here, so that all validation done @ one place
    MachineValidation {
        machine_validation: MachineValidatingState,
    },
}

impl std::fmt::Display for ValidationState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

/// The retry budget for a failed host firmware upgrade: once
/// [`ManagedHostState::HostReprovision`] has consumed this many retries, the
/// machine stays in its failure state until an operator intervenes.
pub const MAX_FIRMWARE_UPGRADE_RETRIES: u32 = 5;

impl ManagedHostState {
    /// Whether an enrolled allocation still needs to enter NIC firmware preparation.
    /// A failed pre-assignment SPDM check resumes at `StartAssignmentCycle`.
    pub fn precedes_tenant_nic_firmware_check(&self) -> bool {
        matches!(
            self,
            Self::Ready
                | Self::PreAssignedMeasuring { .. }
                | Self::StartAssignmentCycle
                | Self::Failed {
                    details: FailureDetails {
                        cause: FailureCause::SpdmAttestationFailed { .. },
                        source: FailureSource::StateMachineArea(StateMachineArea::MainFlow),
                        ..
                    },
                    ..
                }
        )
    }

    /// Whether this live allocation is still waiting for its pre-handoff NIC firmware check.
    /// `Ready` includes the interval between the allocation commit and controller pickup.
    ///
    /// # Arguments
    /// * `instance` - Allocation whose request and identity are compared with the host state.
    pub fn awaiting_tenant_nic_firmware(&self, instance: &InstanceSnapshot) -> bool {
        instance.deleted.is_none()
            && instance
                .nic_firmware_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.check_before_handoff)
            && match self {
                Self::Assigned {
                    instance_state: InstanceState::CheckingNicFirmware { instance_id, .. },
                } => *instance_id == instance.id,
                _ => self.precedes_tenant_nic_firmware_check(),
            }
    }

    /// Whether any DPU is waiting for DPF provisioning or handling its requested reboot.
    /// Site Explorer must stay paused until every DPU leaves these states.
    pub fn suppresses_exploration_for_dpf(&self) -> bool {
        let active = |state: &DpfState| {
            matches!(
                state,
                DpfState::WaitingForReady { .. } | DpfState::HandleReboot { .. }
            )
        };
        match self {
            Self::DPUInit { dpu_states } => dpu_states
                .states
                .values()
                .any(|state| matches!(state, DpuInitState::DpfStates { state } if active(state))),
            _ => self.dpu_reprovision_states().is_some_and(|states| {
                states.states.values().any(|state| {
                    matches!(state, ReprovisionState::DpfStates { substate } if active(substate))
                })
            }),
        }
    }

    /// Whether this state can hand control to a pending maintenance request.
    /// Ready and Failed hosts can do so, as can boot configuration before writes
    /// begin or after recovery has restored lockdown and parked in Failed.
    /// Instance ownership and competing requests must be checked separately.
    pub fn accepts_maintenance_request(&self) -> bool {
        matches!(
            self,
            Self::Ready
                | Self::Failed { .. }
                | Self::BootConfiguring {
                    boot_config_state: ReadyBootConfigState::Prepare
                        | ReadyBootConfigState::Failed { .. },
                    ..
                }
        )
    }

    /// Starts `Maintenance` with the requested operation and saves the full
    /// request so completion can check whether it is still pending.
    pub fn maintenance_for_request(request: MachineMaintenanceRequest) -> Self {
        Self::Maintenance {
            operation: request.operation.clone(),
            request: Some(request),
        }
    }

    /// Returns the DPU reprovision states embedded in either host allocation mode.
    pub fn dpu_reprovision_states(&self) -> Option<&DpuReprovisionStates> {
        match self {
            ManagedHostState::DPUReprovision { dpu_states }
            | ManagedHostState::Assigned {
                instance_state: InstanceState::DPUReprovision { dpu_states },
            } => Some(dpu_states),
            _ => None,
        }
    }

    pub fn as_reprovision_state(&self, dpu_id: &DpuMachineId) -> Option<&ReprovisionState> {
        self.dpu_reprovision_states()?.states.get(dpu_id)
    }

    pub fn suppress_dpu_alerts(&self) -> bool {
        matches!(
            self,
            ManagedHostState::DpuDiscoveringState { .. }
                | ManagedHostState::DPUInit { .. }
                | ManagedHostState::DPUReprovision { .. }
        )
    }

    pub fn get_host_repro_retry_count(&self) -> u32 {
        match self {
            ManagedHostState::HostReprovision { retry_count, .. } => *retry_count,
            _ => 0,
        }
    }

    /// True when this machine is in host reprovisioning with no
    /// firmware-upgrade retry budget left (see
    /// [`MAX_FIRMWARE_UPGRADE_RETRIES`]).
    pub fn host_repro_retries_exhausted(&self) -> bool {
        matches!(
            self,
            ManagedHostState::HostReprovision { retry_count, .. }
                if *retry_count >= MAX_FIRMWARE_UPGRADE_RETRIES
        )
    }

    /// Returns true if the current state of this managed host is such that it should be serving
    /// tenant cloud-init instructions
    pub fn should_serve_tenant_cloud_init(&self) -> bool {
        matches!(
            self,
            ManagedHostState::Assigned {
                instance_state: InstanceState::Ready | InstanceState::WaitingForRebootToReady,
            }
        )
    }
}

// Since order is derived, Enum members must be in initial to last state sequence.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum ReprovisionState {
    // Deprecated
    BmcFirmwareUpgrade {
        substate: BmcFirmwareUpgradeSubstate,
    },
    // Deprecated
    FirmwareUpgrade,
    DpfStates {
        substate: DpfState,
    },
    InstallDpuOs {
        substate: InstallDpuOsState,
    },
    WaitingForNetworkInstall,
    PoweringOffHost,
    PowerDown,
    // Deprecated
    BufferTime,
    VerifyFirmareVersions,
    WaitingForNetworkConfig,
    PrepareHostBootRepair,
    UnlockHostForBootRepair {
        #[serde(default)]
        unlock_host_state: UnlockHostState,
    },
    CheckHostBootConfig,
    CheckHostBootConfigAfterHostReboot,
    ConfigureHostBoot {
        #[serde(default)]
        retry_count: u32,
    },
    WaitingForHostBiosJob {
        bios_config_info: BiosConfigInfo,
    },
    PollingHostBiosSetup {
        #[serde(default)]
        retry_count: u32,
    },
    SetHostBootOrder {
        set_boot_order_info: SetBootOrderInfo,
    },
    LockHostAfterBootRepair,
    RebootHostBmc,
    RebootHost,
    NotUnderReprovision,
}

pub trait NextStateBFBSupport<A> {
    fn next_substate_based_on_bfb_support(
        enable_secure_boot: bool,
        state: &ManagedHostStateSnapshot,
        dpf_enabled_at_site: bool,
    ) -> A;
}

impl NextStateBFBSupport<DpuDiscoveringState> for DpuDiscoveringState {
    fn next_substate_based_on_bfb_support(
        enable_secure_boot: bool,
        state: &ManagedHostStateSnapshot,
        _dpf_enabled_at_site: bool,
    ) -> DpuDiscoveringState {
        if state.host_snapshot.config.dpf.used_for_ingestion {
            return DpuDiscoveringState::RebootAllDPUS;
        }

        if enable_secure_boot && bfb_install_support(&state.dpu_snapshots) {
            // Move with a redfish install path
            DpuDiscoveringState::EnableSecureBoot {
                count: 0,
                enable_secure_boot_state: SetSecureBootState::CheckSecureBootStatus,
            }
        } else {
            DpuDiscoveringState::DisableSecureBoot {
                count: 0,
                disable_secure_boot_state: Some(SetSecureBootState::CheckSecureBootStatus),
            }
        }
    }
}

impl NextStateBFBSupport<ReprovisionState> for ReprovisionState {
    fn next_substate_based_on_bfb_support(
        enable_secure_boot: bool,
        state: &ManagedHostStateSnapshot,
        dpf_enabled_at_site: bool,
    ) -> ReprovisionState {
        let bfb_support = bfb_install_support(&state.dpu_snapshots);
        let is_dpf_based_provisioning_possible =
            dpf_based_dpu_provisioning_possible(state, dpf_enabled_at_site, true);
        if is_dpf_based_provisioning_possible {
            ReprovisionState::DpfStates {
                substate: DpfState::Reprovisioning,
            }
        } else if enable_secure_boot && bfb_support {
            tracing::info!("All DPUs support BFB install via Redfish");
            // Move with a redfish install path
            ReprovisionState::InstallDpuOs {
                substate: InstallDpuOsState::InstallingBFB,
            }
        } else {
            ReprovisionState::WaitingForNetworkInstall
        }
    }
}

fn bfb_install_support(dpu_snapshots: &[DpuMachine]) -> bool {
    !dpu_snapshots.is_empty()
        && dpu_snapshots
            .iter()
            .all(|m| m.status.bmc_info.supports_bfb_install())
}

/// MeasuringState contains states used for host attestion (or
/// measured boot).
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum MeasuringState {
    /// WaitingForMeasurements is reported when the machine
    /// has reached a state where the API is now expecting
    /// measurements from the machine, which Scout sends upon
    /// receiving an Action::Measure from the API.
    WaitingForMeasurements,

    /// PendingBundle is reported when the API has received
    /// measurements from the machine, but the measurements
    /// do not match a known bundle. At this point, a matching
    /// bundle needs to be created, either via "promoting" a
    /// measurement report from a machine (through manual
    /// interaction or trusted approval automation), or by
    /// manually creating a new bundle.
    PendingBundle,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum SpdmMeasuringState {
    TriggerMeasurements,
    PollResult(uuid::Uuid), // the job id to poll
}

/// Tenant has requested network config update for the existing instance.
/// At this point, instance config, instance network config version are already increased.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum NetworkConfigUpdateState {
    WaitingForNetworkSegmentToBeReady,
    WaitingForConfigSynced,
    // State machine should identify the old resources which needs to be freed and free them.
    ReleaseOldResources,
}

#[derive(derive_more::Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum HostReprovisionState {
    // deprecated, kept for backwards compatibility with existing database entries: FORGE-7975
    CheckingFirmware,
    // deprecated, kept for backwards compatibility with existing database entries: FORGE-7975
    CheckingFirmwareRepeat,
    CheckingFirmwareV2 {
        firmware_type: Option<FirmwareComponentType>,
        firmware_number: Option<u32>,
    },
    CheckingFirmwareRepeatV2 {
        firmware_type: Option<FirmwareComponentType>,
        firmware_number: Option<u32>,
    },
    InitialReset {
        phase: InitialResetPhase,
        last_time: DateTime<Utc>,
    },
    WaitingForManualUpgrade {
        manual_upgrade_started: DateTime<Utc>,
    },
    WaitingForScript {},
    WaitingForUpload {
        final_version: String,
        firmware_type: FirmwareComponentType,
        power_drains_needed: Option<u32>,
        firmware_number: Option<u32>,
    },
    WaitingForFirmwareUpgrade {
        task_id: String,
        final_version: String,
        firmware_type: FirmwareComponentType,
        power_drains_needed: Option<u32>,
        firmware_number: Option<u32>,
        started_waiting: Option<DateTime<Utc>>,
    },
    ResetForNewFirmware {
        final_version: String,
        firmware_type: FirmwareComponentType,
        firmware_number: Option<u32>,
        power_drains_needed: Option<u32>,
        delay_until: Option<i64>,
        last_power_drain_operation: Option<PowerDrainState>,
        #[serde(default)]
        reset_retry_count: u32,
    },
    NewFirmwareReportedWait {
        final_version: String,
        firmware_type: FirmwareComponentType,
        firmware_number: Option<u32>,
        previous_reset_time: Option<i64>,
        #[serde(default)]
        reset_retry_count: u32,
    },
    FailedFirmwareUpgrade {
        firmware_type: FirmwareComponentType,
        report_time: Option<DateTime<Utc>>,
        reason: Option<String>,
    },
    WaitingForRackFirmwareUpgrade,
    WaitingForScoutUpgrade {
        upgrade_task_id: String,
        firmware_type: FirmwareComponentType,
        final_version: String,
        #[serde(default)]
        power_drains_needed: Option<u32>,
        started_at: DateTime<Utc>,
        /// Completion deadline, shifted once by the delivery wait inferred from Scout contact.
        deadline: DateTime<Utc>,
        /// Scout contact used to infer delivery; absent until delivery is recorded.
        #[serde(default)]
        delivered_at: Option<DateTime<Utc>>,
        /// Serialized ScoutFirmwareUpgradeTask delivered to Scout. Its URLs may carry credentials.
        #[debug(skip)]
        task_json: String,
        #[serde(default)]
        result: Option<Box<ScoutUpgradeResult>>,
    },
}

/// Completion report saved by Core. Debug shows the exit status and omits free-form report text.
#[derive(derive_more::Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct ScoutUpgradeResult {
    pub success: bool,
    pub exit_code: i32,
    #[debug(skip)]
    pub stdout: String,
    #[debug(skip)]
    pub stderr: String,
    #[debug(skip)]
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InitialResetPhase {
    Start,
    /// Records observed host Off during pending force-delete so the saved reset time starts its
    /// power-down grace.
    PowerOffObserved,
    BMCWasReset,
    WaitHostBoot,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PowerDrainState {
    Off,
    Powercycle,
    On,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum FailureCause {
    NoError,
    NVMECleanFailed { err: String },
    Discovery { err: String },
    Reprovisioning { err: String },
    MachineValidation { err: String },
    UnhandledState { err: String },

    // Host Attestation / Measured Boot related failure causes.
    //
    // MeasurementsFailedSignatureCheck is returned when the
    // signed PCR quote fails signature verification. That is,
    // we cannot verify the PCR (Platform Configuration Register,
    // in the context of Trusted Platform Modules) values were
    // signed by the TPM. If this state is being reported, a TPM
    // event log should have been dumped by the API for viewing.
    MeasurementsFailedSignatureCheck { err: String },

    // MeasurementsRetired is returned when the measurements
    // provided by the machine match a bundle that has been
    // marked as retired, thus not allowing the machine to
    // move forward towards a Ready state.
    MeasurementsRetired { err: String },

    // MeasurementsRevoked is returned when the measurements
    // provided by the machine match a bundle that has been
    // marked as revoked, thus not allowing the machine to
    // move forward towards a Ready state.
    //
    // The difference between retired and revoked is that a
    // retired bundle can be moved out of retirement, whereas
    // a revoked bundle cannot.
    MeasurementsRevoked { err: String },

    MeasurementsCAValidationFailed { err: String },

    // MeasurementsNotReceived is returned when the host has been in
    // WaitingForMeasurements longer than the configured timeout without
    // Scout ever submitting a report. This typically means the host is
    // not network-booting at all.
    MeasurementsNotReceived { err: String },

    DpfProvisioning { err: String },

    SpdmAttestationFailed { err: String },

    BiosSetupFailed { err: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum StateMachineArea {
    Default,
    HostInit,
    MainFlow,
    AssignedInstance,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum FailureSource {
    NoError,
    Scout,
    StateMachine,
    StateMachineArea(StateMachineArea),
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub struct FailureDetails {
    pub cause: FailureCause,
    pub failed_at: DateTime<Utc>,
    pub source: FailureSource,
}

// Since order is derived, Enum members must be in initial to last state sequence.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(tag = "bmcfirmwareupdatesubstate", rename_all = "lowercase")]
pub enum BmcFirmwareUpgradeSubstate {
    CheckFwVersion,
    WaitForUpdateCompletion {
        firmware_type: FirmwareComponentType,
        task_id: String,
    },
    Reboot {
        count: u32,
    },
    // Wait for ERoT is not in the middle of a background copy of the new BMC image
    WaitForERoTBackgroundCopyToComplete,
    HostPowerCycle,
    Failed {
        failure_details: String,
    },
    FwUpdateCompleted,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(tag = "dpudiscoverystate", rename_all = "lowercase")]
pub enum DpuDiscoveringState {
    /// Dpu discovery via redfish states
    Initializing,
    Configuring,
    RebootAllDPUS,
    EnableSecureBoot {
        count: u32,
        enable_secure_boot_state: SetSecureBootState,
    },
    DisableSecureBoot {
        // this substate is optional because it was added after DisableSecureBoot was initially created (just in case we have a machine stuck in this state even though we shouldnt)
        disable_secure_boot_state: Option<SetSecureBootState>,
        count: u32,
    },
    SetUefiHttpBoot,
    EnableRshim,
}

#[derive(Debug, Deserialize, Serialize, Eq, PartialEq, Hash, Clone, Ord, PartialOrd)]
#[serde(tag = "installdpuosstate", rename_all = "lowercase")]
pub enum InstallDpuOsState {
    InstallingBFB,
    WaitForInstallComplete { task_id: String, progress: String },
    Completed,
    InstallationError { msg: String },
}

#[derive(Debug, Deserialize, Serialize, Eq, PartialEq, Hash, Clone, Ord, PartialOrd)]
#[serde(tag = "disablesecurebootstate", rename_all = "lowercase")]
pub enum SetSecureBootState {
    CheckSecureBootStatus,
    DisableSecureBoot, // Deprecated
    SetSecureBoot,
    RebootDPU { reboot_count: u32 },
    WaitCertificateUpload { task_id: String },
}

// Derived ordering gates states through `Init` and selects the least-advanced
// DPU for SLA and status reporting. Host-wide power-cycle phases transition
// every DPU together, so their relative ordering is not observed.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(tag = "dpustate", rename_all = "lowercase")]
pub enum DpuInitState {
    InstallDpuOs {
        substate: InstallDpuOsState,
    },
    DpfStates {
        state: DpfState,
    },
    Init,
    WaitingForPlatformPowercycle {
        substate: PerformPowerOperation,
    },
    /// Waits for Redfish to confirm the platform is `Off` before the
    /// idempotent power-on phase begins.
    WaitingForPlatformPowerOff,
    WaitingForPlatformConfiguration,
    /// Waits for network and agent health observations newer than the UEFI
    /// password-change restart request before accepting network readiness.
    WaitingForUefiRestart,
    PollingBiosSetup,
    WaitingForNetworkConfig,
    WaitingForNetworkInstall, // Deprecated now, not used
}

/// DPF operator integration states.
///
/// The DPF operator manages all internal provisioning logic. Carbide only
/// declares the setup, waits for completion, and handles cleanup.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(tag = "dpfstate", rename_all = "lowercase")]
pub enum DpfState {
    /// Registering DPU devices and node with DPF operator.
    Provisioning,
    /// Waiting for DPF operator to complete provisioning.
    /// Watcher callbacks drive transitions (DPU ready, reboot required).
    WaitingForReady {
        /// Current DPU phase detail from DPF SDK while Provisioning (for debugging/observability only).
        /// Carbide should not care about non actionable DPF internal phases.
        #[serde(default)]
        phase_detail: Option<String>,
    },
    /// Executing a DPF-requested power cycle. `state.version.timestamp()`
    /// records when this step started; the handler uses it to enforce the
    /// configured power-transition delay (`reachability_params.power_down_wait`).
    HandleReboot {
        op: PerformPowerOperation,
        #[serde(default)]
        retry_count: u32,
    },
    /// DPU device reported ready by the DPF operator. Carbide
    /// waits for all DPUs to reach this state before proceeding.
    DeviceReady,
    /// Triggering reprovisioning via DPF operator.
    Reprovisioning,
    /// Catch-all for unrecognized variant tags stored by a previous implementation.
    /// The state handler transitions this back to `Provisioning`.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum PerformPowerOperation {
    Off,
    On,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum MachineState {
    Init,
    EnableIpmiOverLan,
    /// Toggle onboard NICs off during initialization of Vera Rubin hosts with managed DPUs.
    /// Other SKUs do not support disabling onboard NICs through the BMC and skip this state.
    DisableOnboardNics {
        /// Persist the write or application wait across controller iterations.
        disable_onboard_nics_state: DisableOnboardNicsState,
    },
    WaitingForPlatformConfiguration {
        /// Retries after BIOS job failure remediation; re-run machine_setup from this state.
        #[serde(default)]
        retry_count: u32,
    },
    /// Wait for BIOS config job (Dell) to complete before PollingBiosSetup / SetBootOrder.
    WaitingForBiosJob {
        bios_config_info: BiosConfigInfo,
    },
    PollingBiosSetup {
        #[serde(default)]
        retry_count: u32,
    },
    SetBootOrder {
        set_boot_order_info: Option<SetBootOrderInfo>,
    },
    UefiSetup {
        uefi_setup_info: UefiSetupInfo,
    },
    Measuring {
        measuring_state: MeasuringState,
    },
    SpdmMeasuring {
        spdm_measuring_state: SpdmMeasuringState,
    },
    WaitingForDiscovery,
    Discovered {
        #[serde(default)]
        skip_reboot_wait: bool,
    },
    /// Check selected NIC firmware during initial host ingestion. Satisfied checks
    /// continue to `Ready` or `BootConfiguring`; required updates wait for the
    /// update manager to start `NicFirmwareUpdating`.
    CheckingNicFirmware {
        /// Selected cards and read-only observations retained while the check waits.
        preparation: nic_firmware::initial::NicFirmwarePreparation,
    },
    /// Lockdown handling.
    WaitingForLockdown {
        lockdown_info: LockdownInfo,
    },
    // MachineValidating has been moved to ValidationState
}

/// Vera Rubin-only sequence that enables, then disables onboard NICs, with a
/// ten-second application wait after each successful write. Other SKUs do not
/// support this BMC operation; hosts without managed DPUs also skip the sequence.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum DisableOnboardNicsState {
    /// Write the requested onboard NIC setting; failures retry this substate.
    ConfigureOnboardNics {
        /// Enable first (`true`), then disable (`false`).
        enable: bool,
    },
    /// Wait at least ten seconds from entry before continuing the sequence.
    WaitForConfigToBeApplied {
        /// Whether the preceding write disabled the NICs, completing the sequence.
        onboard_nics_disabled: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub struct LockdownInfo {
    pub state: LockdownState,
    pub mode: LockdownMode,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub struct UefiSetupInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uefi_password_jid: Option<String>,
    /// Site-wide version selected for an ingestion password job. Absent before
    /// dispatch and in saved ingestion jobs created without version tracking.
    /// Rotation jobs track their version in `device_credential_rotation` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_version: Option<u32>,
    pub uefi_setup_state: UefiSetupState,
}

/// Substates of enabling/disabling lockdown
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, EnumIter)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum UefiSetupState {
    UnlockHost,
    SetUefiPassword,
    WaitForPasswordJobScheduled,
    PowercycleHost,
    WaitForPasswordJobCompletion,
    /// Legacy ingestion no-op; transitions to WaitingForLockdown::SetLockdown.
    /// Lenovo rotation retries BMC re-locking here after a failed password change.
    LockdownHost,
}

/// Tracks progress waiting for the Dell BIOS config job (from machine_setup PATCH) to complete
/// before configuring boot order. Same pattern as SetBootOrderInfo / SetBootOrderState.
///
/// `bios_job_id` is `Some` while polling a vendor BIOS job (e.g. Dell). `None` when the BMC
/// returns no job, where the host restarts in `RebootHost`, and during `HandleBiosJobFailure`
/// recovery from stuck PollingBiosSetup.
///
/// Derived ordering is used by enclosing reprovision states to report the least advanced DPU.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub struct BiosConfigInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bios_job_id: Option<String>,
    pub bios_config_state: BiosConfigState,
    /// Shared host boot-configuration convergence retry count, including BIOS
    /// job-failure recovery cycles.
    #[serde(default)]
    pub retry_count: u32,
}

/// Variant order follows BIOS job progression for derived reprovision-state comparisons.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum BiosConfigState {
    WaitForBiosJobScheduled,
    RebootHost,
    WaitForBiosJobCompletion,
    /// Power off → BMC reset → power on when job fails or is scheduled with errors (same as boot order).
    HandleBiosJobFailure {
        failure: String,
        power_state: PowerState,
    },
}

/// Derived ordering is used by enclosing reprovision states to report the least advanced DPU.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub struct SetBootOrderInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_boot_order_jid: Option<String>,
    pub set_boot_order_state: SetBootOrderState,
    /// Shared host boot-configuration convergence retry count. Defaults to 0
    /// for backwards compatibility.
    #[serde(default)]
    pub retry_count: u32,
}

/// Variant order follows boot-order job progression for derived reprovision-state comparisons.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum SetBootOrderState {
    SetBootOrder,
    /// Legacy persisted state from the former inline HTTP-device repair flow.
    /// It polls the device across the already-started reboot, then either
    /// resumes `SetBootOrder` or migrates to the shared BIOS repair stages.
    WaitForHttpBootDeviceApplied,
    WaitForSetBootOrderJobScheduled,
    RebootHost,
    WaitForSetBootOrderJobCompletion,
    HandleJobFailure {
        failure: String,
        power_state: PowerState,
    },
    CheckBootOrder,
}

/// Last iteration eligible for automated BOSS job recovery (the initial iteration is zero).
pub const MAX_BOSS_JOB_RECOVERY_ITERATION: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub struct SecureEraseBossContext {
    pub boss_controller_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure_erase_jid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration: Option<u32>,
    pub secure_erase_boss_state: SecureEraseBossState,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum SecureEraseBossState {
    UnlockHost,
    SecureEraseBoss,
    WaitForJobCompletion,
    HandleJobFailure {
        failure: String,
        power_state: PowerState,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub struct CreateBossVolumeContext {
    pub boss_controller_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_boss_volume_jid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iteration: Option<u32>,
    pub create_boss_volume_state: CreateBossVolumeState,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum CreateBossVolumeState {
    CreateBossVolume,
    WaitForJobScheduled,
    RebootHost,
    WaitForJobCompletion,
    HandleJobFailure {
        failure: String,
        power_state: PowerState,
    },
    LockHost,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum CleanupState {
    Init,
    // Only for Dells with BOSS drives (currently on Dell XE9860s). This will also delete the volume on the BOSS controller.
    SecureEraseBoss {
        secure_erase_boss_context: SecureEraseBossContext,
    },
    HostCleanup {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        boss_controller_id: Option<String>,
    },
    // Only for Dells with BOSS drives (currently on Dell XE9860s)
    CreateBossVolume {
        create_boss_volume_context: CreateBossVolumeContext,
    },
    // Unused
    DisableBIOSBMCLockdown,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CleanupContext {
    #[default]
    Deprovision,
    InitialDiscovery,
    Reset,
}
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, EnumIter)]
#[serde(rename_all = "lowercase")]
pub enum LockdownState {
    SetLockdown,
    TimeWaitForDPUDown,
    WaitForDPUUp,
    PollingLockdownStatus,
}

/// Whether lockdown should be enabled or disabled in an operation
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")] // No tag required - this will never be nested
pub enum LockdownMode {
    Enable,
    Disable,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")] // No tag required - this will never be nested
pub struct RetryInfo {
    pub count: u64,
}

/// Possible Instance state-machine implementation, for when the machine host is assigned to a tenant
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum InstanceState {
    Init, // Instance is created but not picked by state machine yet.
    /// Check the allocated host's NIC firmware before tenant provisioning continues.
    CheckingNicFirmware {
        /// Instance that owns this preparation and its eventual firmware operation.
        instance_id: InstanceId,
        /// Pending inventory, selected targets and lockdown observations for this check.
        preparation: nic_firmware::initial::NicFirmwarePreparation,
    },
    // In case of vpc_prefix based interface config, state machine should wait until network
    // segment reaches to Ready state.
    WaitingForNetworkSegmentToBeReady,
    WaitingForNetworkConfig,
    WaitingForStorageConfig,
    DpaProvisioning,
    WaitingForDpaToBeReady,
    WaitingForExtensionServicesConfig,
    WaitingForRebootToReady,
    Ready,
    HostPlatformConfiguration {
        platform_config_state: HostPlatformConfigurationState,
    },
    WaitingForDpusToUp,
    BootingWithDiscoveryImage {
        #[serde(default)]
        retry: RetryInfo,
    },
    SwitchToAdminNetwork,
    WaitingForNetworkReconfig,
    DPUReprovision {
        dpu_states: DpuReprovisionStates,
    },
    Failed {
        details: FailureDetails,
        machine_id: MachineId,
    },
    HostReprovision {
        reprovision_state: HostReprovisionState,
    },
    NetworkConfigUpdate {
        network_config_update_state: NetworkConfigUpdateState,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum HostPlatformConfigurationState {
    PowerCycle {
        power_on: bool,
        /// Number of times we have sent power-on and are still waiting for the host to come up.
        #[serde(default)]
        power_on_retry_count: u32,
    },
    UnlockHost {
        #[serde(default)]
        unlock_host_state: UnlockHostState,
    },
    CheckHostConfig,
    /// Run `machine_setup` / BIOS PATCH; on job ID, transition to [`WaitingForBiosJob`].
    ConfigureBios {
        /// Legacy only: persisted `Some` is migrated to `WaitingForBiosJob` on next handle. New flows use [`WaitingForBiosJob`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bios_config_info: Option<BiosConfigInfo>,
        #[serde(default)]
        retry_count: u32,
    },
    /// Wait for Dell (etc.) BIOS config Redfish job to complete before `PollingBiosSetup` (mirrors HostInit `WaitingForBiosJob`).
    WaitingForBiosJob {
        bios_config_info: BiosConfigInfo,
    },
    PollingBiosSetup {
        #[serde(default)]
        retry_count: u32,
    },
    SetBootOrder {
        set_boot_order_info: SetBootOrderInfo,
    },
    LockHost,
    /// Deletion-only, site-gated BMC factory-reset sub-flow. Runs before
    /// `PowerCycle` to proactively clear wedged BMC state (bad/rejected boot
    /// order). Gating and per-step behavior are handled inside the sub-state
    /// machine; see [`FactoryResetBmcState`]. We have seen BMCs on GB200,
    /// Grace-Grace, and SMC machines that have been wedged in a bad state where
    /// they report an incorrect boot order and do NOT register a new boot
    /// order with the UEFI (https://github.com/NVIDIA/infra-controller/issues/4759).
    FactoryResetBmc {
        #[serde(default)]
        reset_state: FactoryResetBmcState,
    },
}

/// Variant order follows unlock progression for derived reprovision-state comparisons.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, PartialOrd, Ord, Default)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum UnlockHostState {
    #[default]
    DisableLockdown,
    RebootHost,
    WaitForUefiBoot,
}

/// Sub-states of [`HostPlatformConfigurationState::FactoryResetBmc`].
///
/// Ordering of the flow: check the site-config gate and verify the factory
/// credentials are recoverable, suppress site-explorer against the host BMC and
/// wait for the suppression to be acknowledged, issue the factory reset, wait
/// for the BMC to come back, verify the factory credentials and restore the
/// device to its previous per-device credential, then remove the suppression and
/// hand off to `PowerCycle`.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Default)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum FactoryResetBmcState {
    /// Entry point, run once. Checks the site-config gate (transparent
    /// pass-through to `PowerCycle` when disabled) and checks for a usable
    /// `expected_machines` factory-credential entry; if none exists the reset is
    /// skipped (straight to `PowerCycle`) rather than parked, since without those
    /// credentials the device could never be restored afterward and blocking the
    /// release on a config gap helps no one. Doing this here, rather than on every
    /// `SuppressExploration` dispatch, keeps the `expected_machines` lookup off
    /// the hot acknowledgement-wait loop.
    #[default]
    CheckPreconditions,
    /// Idempotently suppress site-explorer for the host BMC and wait up to a
    /// fixed budget for it to acknowledge, proceeding anyway once the budget
    /// elapses (a disabled or unavailable site-explorer can never acknowledge,
    /// and the suppression row alone already blocks new exploration). The budget
    /// is measured from the suppression row, so no retry/counter bookkeeping is
    /// needed.
    SuppressExploration,
    /// Issue `Manager.ResetToDefaults` against the BMC using stored credentials.
    ResetToDefaults,
    /// Wait for the BMC to respond to an anonymous service-root read. Polls at
    /// the controller dispatch cadence and never parks; a BMC that never returns
    /// is surfaced by the `HostPlatformConfiguration` time-in-state SLA. The
    /// anonymous probe consumes no auth attempt, so there is no lockout risk and
    /// hence no retry/backoff bookkeeping.
    WaitForBmc,
    /// Verify the factory credentials, then change the BMC root password from the
    /// factory default back to the device's previous per-device credential (read
    /// from Vault; Vault is never written). `retry_count` drives a login backoff
    /// derived from the state version timestamp (immediate first probe, then
    /// 5/10/15/20 min, then hourly) for the factory-credential verification: that
    /// path never parks and degrades to hourly polling to avoid BMC lockout. Once
    /// the factory credentials verify, a genuine password-change failure parks.
    RestoreCredentials {
        #[serde(default)]
        retry_count: u32,
    },
    /// Delete the site-explorer suppression, then hand off to `PowerCycle`.
    RemoveSuppression,
}

/// Struct to store information if Reprovision is requested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReprovisionRequest {
    /// Initial install route for a request that reserved the host for NIC maintenance.
    /// A retry must use this route even if site configuration or hardware has changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combined_route: Option<ReprovisionState>,
    pub requested_at: DateTime<Utc>,
    pub initiator: String,
    // Deprecated: Not used anymore. Now fw update is tried in every reprovision request.
    pub update_firmware: bool,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub user_approval_received: bool,
    #[serde(default)]
    pub restart_reprovision_requested_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "lowercase")]
#[allow(clippy::enum_variant_names)]
pub enum MachineMaintenanceOperation {
    /// Power on the host.
    PowerOn,
    /// Power off the host.
    PowerOff {
        #[serde(default)]
        graceful: bool,
    },
    /// Restart the host, gracefully when requested and forcibly otherwise.
    Reset {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        graceful: bool,
    },
    /// Gracefully reboot the host without falling back to a forced restart.
    Reboot,
    /// AC power cycle the compute tray through its configured backend.
    AcPowercycle {
        #[serde(default)]
        state: AcPowercycleState,
    },
    /// Reset the identified Redfish chassis through the host BMC.
    ChassisReset { chassis_id: String },
}

/// Durable AC-cycle progress. Once command success is persisted, retry NIC
/// restoration without another cycle. Vera Rubin hosts use the ingestion sequence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "lowercase")]
pub enum AcPowercycleState {
    /// Determine NIC restoration eligibility, then submit the AC power-cycle command.
    #[default]
    PowerCycle,
    /// Restore onboard NIC configuration after a Vera Rubin AC cycle.
    DisableOnboardNics { state: DisableOnboardNicsState },
}

#[derive(Debug, Clone, Eq, Serialize, Deserialize)]
pub struct MachineMaintenanceRequest {
    /// Durable CM action reference, retained by admitted controller state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<uuid::Uuid>,
    pub requested_at: DateTime<Utc>,
    pub initiator: String,
    pub operation: MachineMaintenanceOperation,
}

// Log correlation is not request identity: legacy controllers may omit it.
impl PartialEq for MachineMaintenanceRequest {
    fn eq(&self, other: &Self) -> bool {
        self.requested_at == other.requested_at
            && self.initiator == other.initiator
            && self.operation == other.operation
    }
}

/// Struct to store information if host reprovision is requested.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostReprovisionRequest {
    pub requested_at: DateTime<Utc>,
    pub initiator: String,
    pub started_at: Option<DateTime<Utc>>,
    pub user_approval_received: bool,
    pub request_reset: Option<bool>,
}

/// Struct to store information if a managed host reset is requested.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetRequest {
    pub requested_at: DateTime<Utc>,
    pub initiator: String,
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub ignore_cleanup: bool,
}

pub use crate::rack::RackFirmwareUpgradeStatus;

/// Should a forge-dpu-agent upgrade itself?
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpgradeDecision {
    pub should_upgrade: bool,
    pub to_version: String,
    pub last_updated: DateTime<Utc>,
}

/// `DpuAgentUpgradeStatus` contains the persisted inputs to an agent upgrade decision.
#[derive(Debug, sqlx::FromRow)]
pub struct DpuAgentUpgradeStatus {
    /// The DPU whose observation and upgrade decision were read.
    pub id: DpuMachineId,
    /// The version in the latest network observation, or `None` if unreported.
    pub agent_version: Option<String>,
    /// Whether an agent upgrade is requested; an absent decision means `false`.
    pub upgrade_requested: bool,
    /// Whether the attached host was ingested with DPF, which manages its upgrades.
    pub host_dpf_used_for_ingestion: bool,
}

impl Display for DpuDiscoveringState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl Display for DpuInitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl Display for MachineState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Keep the state label stable while diagnostics and selected targets change.
            Self::CheckingNicFirmware { .. } => f.write_str("CheckingNicFirmware"),
            _ => std::fmt::Debug::fmt(self, f),
        }
    }
}

impl Display for InstanceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Keep the public state label stable across inventory and lockdown observations.
            Self::CheckingNicFirmware { .. } => f.write_str("CheckingNicFirmware"),
            _ => std::fmt::Debug::fmt(self, f),
        }
    }
}

impl Display for CleanupState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl Display for LockdownState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl Display for FailureSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl FailureCause {
    /// Stable snake_case token for use as a metric label value. Unlike
    /// [`Display`], never interpolates the free-text `err` (metric labels must
    /// come from a closed set).
    pub fn metric_label(&self) -> &'static str {
        match self {
            FailureCause::NoError => "no_error",
            FailureCause::NVMECleanFailed { .. } => "nvme_clean_failed",
            FailureCause::Discovery { .. } => "discovery",
            FailureCause::Reprovisioning { .. } => "reprovisioning",
            FailureCause::MachineValidation { .. } => "machine_validation",
            FailureCause::UnhandledState { .. } => "unhandled_state",
            FailureCause::MeasurementsFailedSignatureCheck { .. } => {
                "measurements_failed_signature_check"
            }
            FailureCause::MeasurementsRetired { .. } => "measurements_retired",
            FailureCause::MeasurementsRevoked { .. } => "measurements_revoked",
            FailureCause::MeasurementsCAValidationFailed { .. } => {
                "measurements_ca_validation_failed"
            }
            FailureCause::MeasurementsNotReceived { .. } => "measurements_not_received",
            FailureCause::DpfProvisioning { .. } => "dpf_provisioning",
            FailureCause::SpdmAttestationFailed { .. } => "spdm_attestation_failed",
            FailureCause::BiosSetupFailed { .. } => "bios_setup_failed",
        }
    }
}

impl Display for FailureCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FailureCause::NVMECleanFailed { .. } => write!(f, "NVMECleanFailed"),
            FailureCause::NoError => write!(f, "NoError"),
            FailureCause::Discovery { .. } => write!(f, "Discovery"),
            FailureCause::Reprovisioning { .. } => write!(f, "Reprovisioning"),
            FailureCause::UnhandledState { .. } => write!(f, "UnknownState"),
            FailureCause::MeasurementsFailedSignatureCheck { .. } => {
                write!(f, "MeasurementsFailedSignatureCheck")
            }
            FailureCause::MeasurementsRetired { .. } => write!(f, "MeasurementsRetired"),
            FailureCause::MeasurementsRevoked { .. } => write!(f, "MeasurementsRevoked"),
            FailureCause::MachineValidation { .. } => write!(f, "MachineValidation"),
            FailureCause::MeasurementsCAValidationFailed { .. } => {
                write!(f, "MeasurementsCAValidationFailed")
            }
            FailureCause::MeasurementsNotReceived { .. } => {
                write!(f, "MeasurementsNotReceived")
            }
            FailureCause::DpfProvisioning { err } => write!(f, "DpfProvisioning {err}"),
            FailureCause::SpdmAttestationFailed { .. } => {
                write!(f, "SpdmAttestationFailed")
            }
            FailureCause::BiosSetupFailed { .. } => write!(f, "BiosSetupFailed"),
        }
    }
}

impl Display for FailureDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.source, self.cause)?;
        // Failure details carry the explanation; lifecycle labels use the cause alone.
        if let FailureCause::SpdmAttestationFailed { err } = &self.cause {
            write!(f, ": {err}")?;
        }
        Ok(())
    }
}

impl Display for ReprovisionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl Display for HostReprovisionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl Display for MeasuringState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl Display for SpdmMeasuringState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

impl Display for ReadyBootConfigState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Prepare => "Prepare",
            Self::UnlockHost { .. } => "UnlockHost",
            Self::CheckHostConfig => "CheckHostConfig",
            Self::ConfigureBios { .. } => "ConfigureBios",
            Self::WaitingForBiosJob { .. } => "WaitingForBiosJob",
            Self::PollingBiosSetup { .. } => "PollingBiosSetup",
            Self::SetBootOrder { .. } => "SetBootOrder",
            Self::LockHost { .. } => "LockHost",
            Self::RestoreFullLockdown { .. } => "RestoreFullLockdown",
            Self::Failed { .. } => "Failed",
        };
        f.write_str(name)
    }
}

impl Display for DecommissioningState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecommissioningState::SuppressingSiteExplorer => write!(f, "SuppressingSiteExplorer"),
            DecommissioningState::DeconfiguringHost {
                deconfiguring_state,
            } => write!(f, "DeconfiguringHost/{deconfiguring_state:?}"),
            DecommissioningState::DeconfiguringDpus { .. } => write!(f, "DeconfiguringDpus"),
            DecommissioningState::SuppressingOobDhcp => write!(f, "SuppressingOobDhcp"),
            DecommissioningState::PowerCyclingHost => write!(f, "PowerCyclingHost"),
            DecommissioningState::PoweringOnHost => write!(f, "PoweringOnHost"),
            DecommissioningState::WaitingForOobDhcpAcknowledgement => {
                write!(f, "WaitingForOobDhcpAcknowledgement")
            }
            DecommissioningState::SuppressingBmcDhcp => write!(f, "SuppressingBmcDhcp"),
            DecommissioningState::FactoryResettingBmcs { .. } => write!(f, "FactoryResettingBmcs"),
            DecommissioningState::WaitingForBmcDhcpAcknowledgement => {
                write!(f, "WaitingForBmcDhcpAcknowledgement")
            }
            DecommissioningState::DeletingManagedCredentials => {
                write!(f, "DeletingManagedCredentials")
            }
            DecommissioningState::Decommissioned => write!(f, "Decommissioned"),
        }
    }
}

impl Display for ManagedHostState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ManagedHostState::ConfigureAstra {
                configure_astra_state,
            } => {
                write!(f, "ConfigureAstra/{configure_astra_state}")
            }
            ManagedHostState::DpuDiscoveringState { dpu_states } => {
                // Min state indicates the least processed DPU. The state machine is blocked
                // becasue of this.
                f.write_str("DPUDiscovering/")?;
                match dpu_states.states.values().min() {
                    Some(state) => write!(f, "{state}"),
                    None => f.write_str("Unknown"),
                }
            }
            ManagedHostState::DPUInit { dpu_states } => {
                f.write_str("DPUInitializing/")?;
                match dpu_states.states.values().min() {
                    Some(state) => write!(f, "{state}"),
                    None => f.write_str("Unknown"),
                }
            }
            ManagedHostState::HostInit { machine_state } => {
                write!(f, "HostInitializing/{machine_state}")
            }
            ManagedHostState::Ready => write!(f, "Ready"),
            ManagedHostState::Decommissioning {
                decommissioning_state,
            } => write!(f, "Decommissioning/{decommissioning_state}"),
            ManagedHostState::Reset { reset_state } => write!(f, "Reset/{reset_state:?}"),
            ManagedHostState::BootConfiguring {
                boot_config_state, ..
            } => {
                write!(f, "BootConfiguring/{boot_config_state}")
            }
            ManagedHostState::Maintenance { operation, .. } => {
                write!(f, "Maintenance({operation:?})")
            }
            ManagedHostState::NicFirmwareUpdating { operation } => {
                write!(f, "NicFirmwareUpdating/{}", operation.phase)
            }
            ManagedHostState::Assigned { instance_state, .. } => match instance_state {
                InstanceState::DPUReprovision { dpu_states } => {
                    f.write_str("Assigned/Reprovision/")?;
                    match dpu_states.states.values().min() {
                        Some(state) => write!(f, "{state}"),
                        None => f.write_str("Unknown"),
                    }
                }
                _ => {
                    write!(f, "Assigned/{instance_state}")
                }
            },
            ManagedHostState::WaitingForCleanup { cleanup_state, .. } => {
                write!(f, "WaitingForCleanup/{cleanup_state}")
            }
            ManagedHostState::ForceDeletion => write!(f, "ForceDeletion"),
            ManagedHostState::Failed { details, .. } => {
                write!(f, "Failed/{}", details.cause)
            }
            ManagedHostState::DPUReprovision { dpu_states } => {
                f.write_str("Reprovisioning/")?;
                match dpu_states.states.values().min() {
                    Some(state) => write!(f, "{state}"),
                    None => f.write_str("Unknown"),
                }
            }
            ManagedHostState::HostReprovision {
                reprovision_state, ..
            } => {
                write!(f, "HostReprovisioning/{reprovision_state}")
            }
            ManagedHostState::RotatingBmc { .. } => write!(f, "RotatingBmc"),
            ManagedHostState::RotatingHostUefi { uefi_setup_info } => {
                write!(f, "RotatingHostUefi/{:?}", uefi_setup_info.uefi_setup_state)
            }
            ManagedHostState::RotatingDpuUefi { dpu_machine_id } => {
                write!(f, "RotatingDpuUefi/{dpu_machine_id}")
            }
            ManagedHostState::RotatingNicLockdown => write!(f, "RotatingNicLockdown"),
            ManagedHostState::Measuring { measuring_state } => {
                write!(f, "Measuring/{measuring_state}")
            }
            ManagedHostState::PostAssignedMeasuring { attestation_mode } => {
                match attestation_mode {
                    AttestationMode::MeasuredBoot { measuring_state } => {
                        write!(f, "PostAssignedMeasuring/MeasuredBoot/{measuring_state}")
                    }
                    AttestationMode::SpdmAttestation {
                        spdm_measuring_state,
                    } => write!(
                        f,
                        "PostAssignedMeasuring/SpdmAttestation/{spdm_measuring_state}"
                    ),
                }
            }
            ManagedHostState::PreAssignedMeasuring {
                spdm_measuring_state,
            } => {
                write!(f, "PreAssignedMeasuring/{spdm_measuring_state}")
            }
            ManagedHostState::Created => write!(f, "Created"),
            ManagedHostState::BomValidating {
                bom_validating_state,
            } => {
                write!(f, "BomValidating/{bom_validating_state:?}")
            }
            ManagedHostState::Validation { validation_state } => {
                write!(f, "{validation_state}")
            }
            ManagedHostState::StartAssignmentCycle => {
                write!(f, "StartAssignmentCycle")
            }
        }
    }
}

impl ManagedHostState {
    pub fn dpu_state_string(&self, dpu_id: &DpuMachineId) -> String {
        match self {
            ManagedHostState::ConfigureAstra {
                configure_astra_state,
            } => format!("ConfigureAstra/{configure_astra_state}"),
            ManagedHostState::DpuDiscoveringState { dpu_states } => dpu_states
                .states
                .get(dpu_id)
                .map(|x| x.to_string())
                .unwrap_or_else(|| "Unknown DPU".to_string()),
            ManagedHostState::DPUInit { dpu_states } => match dpu_states.states.get(dpu_id) {
                Some(state) => format!("DPUInitializing/{state}"),
                None => "DPUInitializing/Unknown DPU".to_string(),
            },
            ManagedHostState::HostInit { machine_state } => {
                format!("HostInitializing/{machine_state}")
            }
            ManagedHostState::Ready => "Ready".to_string(),
            ManagedHostState::Decommissioning {
                decommissioning_state,
            } => format!("Decommissioning/{decommissioning_state}"),
            ManagedHostState::Reset { reset_state } => format!("Reset/{reset_state:?}"),
            ManagedHostState::BootConfiguring {
                boot_config_state, ..
            } => {
                format!("BootConfiguring/{boot_config_state}")
            }
            ManagedHostState::Maintenance { operation, .. } => {
                format!("Maintenance({operation:?})")
            }
            ManagedHostState::NicFirmwareUpdating { .. } => self.to_string(),
            ManagedHostState::Assigned { instance_state } => match instance_state {
                InstanceState::DPUReprovision { dpu_states } => {
                    match dpu_states.states.get(dpu_id) {
                        Some(state) => format!("Assigned/Reprovision/{state}"),
                        None => "Assigned/Reprovision/Unknown DPU".to_string(),
                    }
                }
                _ => format!("Assigned/{instance_state}"),
            },
            ManagedHostState::WaitingForCleanup { cleanup_state, .. } => {
                format!("WaitingForCleanup/{cleanup_state}")
            }
            ManagedHostState::ForceDeletion => "ForceDeletion".to_string(),
            ManagedHostState::Failed { details, .. } => {
                format!("Failed/{}", details.cause)
            }
            ManagedHostState::DPUReprovision { dpu_states } => {
                match dpu_states.states.get(dpu_id) {
                    Some(state) => format!("Reprovisioning/{state}"),
                    None => "Reprovisioning/Unknown DPU".to_string(),
                }
            }
            ManagedHostState::HostReprovision {
                reprovision_state, ..
            } => {
                format!("HostReprovisioning/{reprovision_state}")
            }
            ManagedHostState::RotatingBmc { .. } => "RotatingBmc".to_string(),
            ManagedHostState::RotatingHostUefi { .. } => "RotatingHostUefi".to_string(),
            ManagedHostState::RotatingDpuUefi { .. } => "RotatingDpuUefi".to_string(),
            ManagedHostState::RotatingNicLockdown => "RotatingNicLockdown".to_string(),
            ManagedHostState::Measuring { measuring_state } => {
                format!("Measuring/{measuring_state}")
            }
            ManagedHostState::PostAssignedMeasuring { attestation_mode } => {
                match attestation_mode {
                    AttestationMode::MeasuredBoot { measuring_state } => {
                        format!("PostAssignedMeasuring/MeasuredBoot/{measuring_state}")
                    }
                    AttestationMode::SpdmAttestation {
                        spdm_measuring_state,
                    } => format!("PostAssignedMeasuring/SpdmAttestation/{spdm_measuring_state}"),
                }
            }
            ManagedHostState::PreAssignedMeasuring {
                spdm_measuring_state,
            } => {
                format!("PreAssignedMeasuring/{spdm_measuring_state}")
            }
            ManagedHostState::Created => "Created".to_string(),
            ManagedHostState::BomValidating {
                bom_validating_state,
            } => format!("BomValidating/{bom_validating_state:?}"),
            ManagedHostState::Validation { validation_state } => {
                format!("{validation_state}")
            }
            ManagedHostState::StartAssignmentCycle => "StartAssignmentCycle".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineInterfaceSnapshot {
    pub id: MachineInterfaceId,
    pub hostname: String,
    pub interface_type: InterfaceType,
    pub primary_interface: bool,
    pub mac_address: MacAddress,
    /// Vendor-native Redfish `EthernetInterface.Id` for this interface, captured
    /// by site-explorer alongside the MAC. Combined with `mac_address` it forms a
    /// [`MachineBootInterface`]; for the `primary_interface` row that pair is the
    /// host's boot device.
    pub boot_interface_id: Option<String>,
    pub attached_dpu_machine_id: Option<DpuMachineId>,
    pub domain_id: Option<DomainId>,
    pub machine_id: Option<MachineId>,
    pub segment_id: NetworkSegmentId,
    pub vendors: Vec<String>,
    pub created: DateTime<Utc>,
    pub last_dhcp: Option<DateTime<Utc>>,
    pub addresses: Vec<IpAddr>,
    // Note: this field is denormalized, brought in from a JOIN when coming from machine_interface::find_by or machine::find_by. It is otherwise not set.
    pub network_segment_type: Option<NetworkSegmentType>,
    // Note: this field is denormalized, brought in from a JOIN when coming from machine_interface::find_by or machine::find_by. It is otherwise not set.
    pub network_segment_vpc_id: Option<VpcId>,
    pub power_shelf_id: Option<PowerShelfId>,
    pub switch_id: Option<SwitchId>,
    pub association_type: Option<InterfaceAssociationType>,
}

impl MachineInterfaceSnapshot {
    /// Selects the BMC address for preingestion and remediation on this interface.
    /// Prefers IPv4, falls back to IPv6, and returns `None` without an address.
    /// Each interface supports at most one address per family.
    pub fn primary_bmc_address(&self) -> Option<IpAddr> {
        self.addresses
            .iter()
            .find(|address| address.is_ipv4())
            .or_else(|| self.addresses.first())
            .copied()
    }

    /// This row's [`MachineBootInterface`]: its MAC plus its captured Redfish
    /// interface id. `None` until site-explorer has recorded the id from an
    /// exploration report.
    pub fn boot_interface(&self) -> Option<MachineBootInterface> {
        MachineBootInterface::for_mac(self.mac_address, self.boot_interface_id.clone())
    }

    pub fn mock_with_mac(mac_address: MacAddress) -> Self {
        Self {
            id: MachineInterfaceId::from(uuid::Uuid::nil()),
            attached_dpu_machine_id: None,
            domain_id: None,
            machine_id: None,
            segment_id: uuid::Uuid::nil().into(),
            mac_address,
            boot_interface_id: None,
            hostname: String::new(),
            interface_type: InterfaceType::Data,
            primary_interface: true,
            addresses: Vec::new(),
            vendors: Vec::new(),
            created: chrono::DateTime::default(),
            last_dhcp: None,
            network_segment_type: None,
            power_shelf_id: None,
            switch_id: None,
            association_type: None,
            network_segment_vpc_id: None,
        }
    }
}

pub struct DpuInitNextStateResolver;
pub struct InstanceNextStateResolver;
pub struct MachineNextStateResolver;

/// Returns the SLA for the current state.
///
/// If any alert in `aggregate_health` carries the `ExcludeFromStateMachineSla` classification,
/// no SLA applies regardless of the current state. This allows operators to suppress
/// SLA violations during manual operations without stopping the state machine.
///
/// Health can only waive the SLA, never impose or shorten one. The DPU service
/// sync hold gauges rely on that to skip loading health for hosts that are
/// within their limit without it.
pub fn state_sla(
    machine_id: &MachineId,
    state: &ManagedHostState,
    state_version: &ConfigVersion,
    aggregate_health: &health_report::HealthReport,
    sla_config: &slas::MachineSlaConfig,
) -> StateSla {
    let exclude = health_report::HealthAlertClassification::exclude_from_state_machine_sla();
    if aggregate_health
        .alerts
        .iter()
        .any(|a| a.classifications.contains(&exclude))
    {
        tracing::debug!(
            machine_id = %machine_id,
            health_alert_classification = %exclude,
            "Skipping state machine SLA due to classification",
        );
        return StateSla::no_sla();
    }

    // Inventory and lockdown observations advance the state version during a single check.
    let time_in_state = match state {
        ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        }
        | ManagedHostState::Assigned {
            instance_state: InstanceState::CheckingNicFirmware { preparation, .. },
        } => Utc::now()
            .signed_duration_since(preparation.requested_at)
            .to_std()
            .unwrap_or_default(),
        _ => Utc::now()
            .signed_duration_since(state_version.timestamp())
            .to_std()
            .unwrap_or(std::time::Duration::from_secs(60 * 60 * 24)),
    };

    match state {
        ManagedHostState::ConfigureAstra { .. } => {
            StateSla::with_sla(slas::CONFIGURE_ASTRA, time_in_state)
        }
        ManagedHostState::DpuDiscoveringState { dpu_states } => {
            // Min state indicates the least processed DPU. The state machine is blocked
            // because of this.
            let dpu_state = dpu_states.states.values().min();
            let Some(dpu_state) = dpu_state else {
                return StateSla::no_sla();
            };

            match dpu_state {
                DpuDiscoveringState::Initializing
                | DpuDiscoveringState::Configuring
                | DpuDiscoveringState::EnableSecureBoot { .. }
                | DpuDiscoveringState::DisableSecureBoot { .. }
                | DpuDiscoveringState::SetUefiHttpBoot
                | DpuDiscoveringState::RebootAllDPUS
                | DpuDiscoveringState::EnableRshim => {
                    StateSla::with_sla(slas::DPUDISCOVERING, time_in_state)
                }
            }
        }
        ManagedHostState::DPUInit { dpu_states } => {
            // Min state indicates the least processed DPU. The state machine is blocked
            // because of this.
            let dpu_state = dpu_states.states.values().min();
            let Some(dpu_state) = dpu_state else {
                return StateSla::no_sla();
            };

            // Init has no SLA since starting discovery requires a manual action
            match dpu_state {
                DpuInitState::Init => StateSla::no_sla(),
                _ => StateSla::with_sla(slas::DPUINIT_NOTINIT, time_in_state),
            }
        }
        ManagedHostState::HostInit { machine_state } => match machine_state {
            MachineState::Init => StateSla::no_sla(),
            _ => StateSla::with_sla(slas::HOST_INIT, time_in_state),
        },
        ManagedHostState::Ready => StateSla::no_sla(),
        ManagedHostState::Decommissioning {
            decommissioning_state,
        } => match decommissioning_state {
            DecommissioningState::SuppressingSiteExplorer => StateSla::with_sla(
                slas::DECOMMISSIONING_SUPPRESSING_SITE_EXPLORER,
                time_in_state,
            ),
            DecommissioningState::DeconfiguringHost { .. } => {
                StateSla::with_sla(slas::DECOMMISSIONING_DECONFIGURING_HOST, time_in_state)
            }
            DecommissioningState::DeconfiguringDpus { .. } => {
                StateSla::with_sla(slas::DECOMMISSIONING_DECONFIGURING_DPUS, time_in_state)
            }
            DecommissioningState::SuppressingOobDhcp => {
                StateSla::with_sla(slas::DECOMMISSIONING_SUPPRESSING_OOB_DHCP, time_in_state)
            }
            DecommissioningState::PowerCyclingHost => {
                StateSla::with_sla(slas::DECOMMISSIONING_POWER_CYCLING_HOST, time_in_state)
            }
            DecommissioningState::PoweringOnHost => {
                StateSla::with_sla(slas::DECOMMISSIONING_POWERING_ON_HOST, time_in_state)
            }
            DecommissioningState::WaitingForOobDhcpAcknowledgement => StateSla::with_sla(
                slas::DECOMMISSIONING_WAITING_FOR_OOB_DHCP_ACKNOWLEDGEMENT,
                time_in_state,
            ),
            DecommissioningState::SuppressingBmcDhcp => {
                StateSla::with_sla(slas::DECOMMISSIONING_SUPPRESSING_BMC_DHCP, time_in_state)
            }
            DecommissioningState::FactoryResettingBmcs { .. } => {
                StateSla::with_sla(slas::DECOMMISSIONING_FACTORY_RESETTING_BMCS, time_in_state)
            }
            DecommissioningState::WaitingForBmcDhcpAcknowledgement => StateSla::with_sla(
                slas::DECOMMISSIONING_WAITING_FOR_BMC_DHCP_ACKNOWLEDGEMENT,
                time_in_state,
            ),
            DecommissioningState::DeletingManagedCredentials => StateSla::with_sla(
                slas::DECOMMISSIONING_DELETING_MANAGED_CREDENTIALS,
                time_in_state,
            ),
            DecommissioningState::Decommissioned => StateSla::no_sla(),
        },
        ManagedHostState::Reset { .. } => StateSla::with_sla(slas::RESET, time_in_state),
        ManagedHostState::BootConfiguring {
            boot_config_state: ReadyBootConfigState::Failed { .. },
            ..
        } => StateSla::with_sla(std::time::Duration::ZERO, time_in_state),
        ManagedHostState::BootConfiguring { .. } => {
            StateSla::with_sla(slas::BOOT_CONFIGURING, time_in_state)
        }
        ManagedHostState::Maintenance { .. } => {
            StateSla::with_sla(slas::MAINTENANCE, time_in_state)
        }
        ManagedHostState::NicFirmwareUpdating { operation }
            if matches!(
                operation.phase,
                nic_firmware::NicFirmwarePhase::Failed { .. }
            ) =>
        {
            StateSla::with_sla(std::time::Duration::ZERO, time_in_state)
        }
        ManagedHostState::NicFirmwareUpdating { .. } => StateSla::no_sla(),
        ManagedHostState::Assigned { instance_state } => match instance_state {
            InstanceState::Ready => StateSla::no_sla(),
            InstanceState::BootingWithDiscoveryImage { retry } => {
                if retry.count > 1 {
                    StateSla::with_sla(std::time::Duration::ZERO, time_in_state)
                } else {
                    StateSla::with_sla(
                        sla_config.assigned_booting_with_discovery_image,
                        time_in_state,
                    )
                }
            }
            InstanceState::HostPlatformConfiguration { .. } => {
                StateSla::with_sla(slas::ASSIGNED_HOST_PLATFORM_CONFIGURATION, time_in_state)
            }
            _ => StateSla::with_sla(slas::ASSIGNED, time_in_state),
        },
        ManagedHostState::WaitingForCleanup { cleanup_state, .. } => {
            let iteration = match cleanup_state {
                CleanupState::SecureEraseBoss {
                    secure_erase_boss_context,
                } => secure_erase_boss_context.iteration,
                CleanupState::CreateBossVolume {
                    create_boss_volume_context,
                } => create_boss_volume_context.iteration,
                _ => None,
            };
            let mut sla = StateSla::with_sla(slas::WAITING_FOR_CLEANUP, time_in_state);
            // Resubmission and polling reset the age but do not restore the budget.
            sla.time_in_state_above_sla |=
                iteration.unwrap_or_default() > MAX_BOSS_JOB_RECOVERY_ITERATION;
            sla
        }
        ManagedHostState::Created => StateSla::with_sla(slas::CREATED, time_in_state),
        ManagedHostState::ForceDeletion => StateSla::with_sla(slas::FORCE_DELETION, time_in_state),
        ManagedHostState::Failed { .. } => {
            StateSla::with_sla(std::time::Duration::ZERO, time_in_state)
        }
        ManagedHostState::DPUReprovision { .. } => {
            StateSla::with_sla(slas::DPU_REPROVISION, time_in_state)
        }
        ManagedHostState::HostReprovision { .. } => {
            // Multiple types of firmware may need to be updated, and in some cases it can take a while.
            // This SHOULD be enough based on current observed behavior, but may need to be extended.
            StateSla::with_sla(slas::HOST_REPROVISION, time_in_state)
        }
        ManagedHostState::RotatingBmc { .. } => {
            StateSla::with_sla(slas::ROTATING_BMC, time_in_state)
        }
        ManagedHostState::RotatingHostUefi { .. } => {
            StateSla::with_sla(slas::ROTATING_HOST_UEFI, time_in_state)
        }
        ManagedHostState::RotatingDpuUefi { .. } => {
            StateSla::with_sla(slas::ROTATING_DPU_UEFI, time_in_state)
        }
        ManagedHostState::RotatingNicLockdown => {
            StateSla::with_sla(slas::ROTATING_NIC_LOCKDOWN, time_in_state)
        }
        ManagedHostState::Measuring { measuring_state } => match measuring_state {
            // The API shouldn't be waiting for measurements for long. As soon
            // as it transitions into this state, Scout should get an Action::Measure
            // action, and it should pretty quickly send measurements in (~seconds).
            MeasuringState::WaitingForMeasurements => {
                StateSla::with_sla(slas::MEASUREMENT_WAIT_FOR_MEASUREMENT, time_in_state)
            }
            // If the machine is waiting for a matching bundle, this could
            // take a bit, since it means either auto-bundle generation OR
            // manual bundle generation needs to happen. In the case of new
            // turn ups, this could take hours or even days (e.g. if new gear
            // is sitting there).
            MeasuringState::PendingBundle => StateSla::no_sla(),
        },
        ManagedHostState::PostAssignedMeasuring { attestation_mode } => match attestation_mode {
            AttestationMode::MeasuredBoot { measuring_state } => match measuring_state {
                // The API shouldn't be waiting for measurements for long. As soon
                // as it transitions into this state, Scout should get an Action::Measure
                // action, and it should pretty quickly send measurements in (~seconds).
                MeasuringState::WaitingForMeasurements => {
                    StateSla::with_sla(slas::MEASUREMENT_WAIT_FOR_MEASUREMENT, time_in_state)
                }
                // If the machine is waiting for a matching bundle, this could
                // take a bit, since it means either auto-bundle generation OR
                // manual bundle generation needs to happen. In the case of new
                // turn ups, this could take hours or even days (e.g. if new gear
                // is sitting there).
                MeasuringState::PendingBundle => StateSla::no_sla(),
            },
            AttestationMode::SpdmAttestation {
                spdm_measuring_state,
            } => match spdm_measuring_state {
                SpdmMeasuringState::PollResult(..) => {
                    StateSla::with_sla(slas::SPDM_ATTESTATION_RESULT_POLL, time_in_state)
                }
                SpdmMeasuringState::TriggerMeasurements => {
                    StateSla::with_sla(slas::SPDM_ATTESTATION_TRIGGER, time_in_state)
                }
            },
        },
        ManagedHostState::PreAssignedMeasuring {
            spdm_measuring_state,
        } => match spdm_measuring_state {
            SpdmMeasuringState::PollResult(..) => {
                StateSla::with_sla(slas::SPDM_ATTESTATION_RESULT_POLL, time_in_state)
            }
            SpdmMeasuringState::TriggerMeasurements => {
                StateSla::with_sla(slas::SPDM_ATTESTATION_TRIGGER, time_in_state)
            }
        },
        ManagedHostState::StartAssignmentCycle => {
            StateSla::with_sla(slas::START_ASSIGNMENT_CYCLE, time_in_state)
        }
        ManagedHostState::BomValidating {
            bom_validating_state,
        } => match bom_validating_state {
            BomValidating::SkuVerificationFailed(_bom_validating_context) => StateSla::no_sla(),
            BomValidating::WaitingForSkuAssignment(_bom_validating_context) => StateSla::no_sla(),
            _ => StateSla::with_sla(slas::BOM_VALIDATION, time_in_state),
        },
        ManagedHostState::Validation { validation_state } => match validation_state {
            ValidationState::MachineValidation { machine_validation } => match machine_validation {
                MachineValidatingState::MachineValidating { .. } => {
                    StateSla::with_sla(slas::VALIDATION, time_in_state)
                }
                MachineValidatingState::RebootHost { .. } => {
                    StateSla::with_sla(slas::VALIDATION, time_in_state)
                }
                MachineValidatingState::PrepareBootRepair { .. }
                | MachineValidatingState::UnlockForBootRepair { .. }
                | MachineValidatingState::CheckBootConfigForRepair { .. }
                | MachineValidatingState::ConfigureBootBios { .. }
                | MachineValidatingState::WaitingForBootBiosJob { .. }
                | MachineValidatingState::PollingBootBiosSetup { .. }
                | MachineValidatingState::RepairBootConfig { .. }
                | MachineValidatingState::LockAfterBootRepair { .. } => {
                    StateSla::with_sla(slas::VALIDATION, time_in_state)
                }
            },
        },
    }
}

/// A context for passing information between states thoughout the BOM validation
/// process.
#[derive(Debug, Default, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct BomValidatingContext {
    // Machine validation works differently depending on how it is started.  In order
    // to preserve that behavior BOM validation must carry that context through
    // so that machine validation works properly.  Additionally, "None" may be
    // used to skip machine validation.  Note that "None" is not a valid
    // context for machine validation, but only services to skip it.
    pub machine_validation_context: Option<MachineValidationContext>,
    pub reboot_retry_count: Option<i64>,
}

#[derive(Debug, Copy, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub enum MachineValidationContext {
    Discovery,
    Cleanup,
    OnDemand,
}

impl AsRef<str> for MachineValidationContext {
    fn as_ref(&self) -> &str {
        match self {
            MachineValidationContext::Discovery => "Discovery",
            MachineValidationContext::Cleanup => "Cleanup",
            MachineValidationContext::OnDemand => "OnDemand",
        }
    }
}

impl Display for MachineValidationContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_ref())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub enum BomValidating {
    MatchingSku(BomValidatingContext),
    UpdatingInventory(BomValidatingContext),
    VerifyingSku(BomValidatingContext),
    SkuVerificationFailed(BomValidatingContext),
    WaitingForSkuAssignment(BomValidatingContext),
    SkuMissing(BomValidatingContext),
}

/// Represents the machine validation test filter
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MachineValidationFilter {
    pub tags: Vec<String>,
    pub allowed_tests: Vec<String>,
    pub run_unverfied_tests: Option<bool>,
    pub contexts: Option<Vec<String>>,
}

impl Display for MachineValidationFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

/// Which parts of each machine's `status.hardware_info` a snapshot load decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareInfoScope {
    /// All discovered hardware, including the component lists.
    Full,
    /// Everything except the component lists a SKU is built from: CPUs, memory,
    /// block devices, NVMe devices, GPUs, InfiniBand interfaces and the TPM
    /// description. Those aren't loaded: the lists are empty when decoded, and
    /// `tpm_description` is `None`.
    WithoutComponents,
}

pub struct LoadSnapshotOptions {
    /// Whether to also load the Machines history
    pub include_history: bool,
    /// Whether to load instance details
    pub include_instance_data: bool,
    /// How to use hardware health for health report aggregation
    pub host_health_config: HostHealthConfig,
}

impl Default for LoadSnapshotOptions {
    fn default() -> Self {
        Self {
            include_history: false,
            include_instance_data: true,
            host_health_config: Default::default(),
        }
    }
}

impl LoadSnapshotOptions {
    pub fn with_host_health(mut self, value: HostHealthConfig) -> Self {
        self.host_health_config = value;
        self
    }
}

impl<'r> FromRow<'r, PgRow> for MachineInterfaceSnapshot {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        // Note: Make sure to use the MACHINE_INTERFACE_SNAPSHOT_QUERY when querying, or these
        // columns will not be present in the result.
        let addrs_json: sqlx::types::Json<Vec<Option<IpAddr>>> = row.try_get("addresses")?;
        let vendors_json: sqlx::types::Json<Vec<Option<String>>> = row.try_get("vendors")?;

        Ok(MachineInterfaceSnapshot {
            id: row.try_get("id")?,
            attached_dpu_machine_id: row.try_get("attached_dpu_machine_id")?,
            machine_id: row.try_get("machine_id")?,
            segment_id: row.try_get("segment_id")?,
            domain_id: row.try_get("domain_id")?,
            hostname: row.try_get("hostname")?,
            interface_type: row.try_get("interface_type")?,
            mac_address: row.try_get("mac_address")?,
            boot_interface_id: row.try_get("boot_interface_id")?,
            primary_interface: row.try_get("primary_interface")?,
            created: row.try_get("created")?,
            last_dhcp: row.try_get("last_dhcp")?,
            network_segment_type: row.try_get("network_segment_type")?,
            addresses: addrs_json.0.into_iter().flatten().collect(),
            vendors: vendors_json.0.into_iter().flatten().collect(),
            power_shelf_id: row.try_get("power_shelf_id")?,
            switch_id: row.try_get("switch_id")?,
            association_type: row.try_get("association_type")?,
            network_segment_vpc_id: row.try_get("network_segment_vpc_id")?,
        })
    }
}

// TODO: reconcile with site_explorer::PowerState. They are almost
// identical but here we have Reset enum item.
/// Variant order is a deterministic tie-breaker inside derived recovery-state comparisons.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PowerState {
    Off,
    On,
    PoweringOff,
    PoweringOn,
    Paused,
    Reset,
    Unknown,
}

impl Display for PowerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostHealthConfig {
    /// Whether or not to use hardware health reports in aggregate health reports
    /// and for restricting state transitions.
    #[serde(default)]
    pub hardware_health_reports: HardwareHealthReportsConfig,
    /// How old a DPU agent's version should be before considering stale
    #[serde(
        default = "HostHealthConfig::dpu_agent_version_staleness_threshold_default",
        deserialize_with = "deserialize_duration_chrono",
        serialize_with = "as_duration"
    )]
    pub dpu_agent_version_staleness_threshold: Duration,

    /// Whether to fail health checks if a DPU agent version is stale
    #[serde(default)]
    pub prevent_allocations_on_stale_dpu_agent_version: bool,

    /// Whether the scout heartbeat timeout alert should prevent allocations
    #[serde(default)]
    pub prevent_allocations_on_scout_heartbeat_timeout: bool,

    /// Whether the scout heartbeat timeout alert should suppress external alerting
    #[serde(default = "HostHealthConfig::default_suppress_ext_alert_on_scout_heartbeat")]
    pub suppress_external_alerting_on_scout_heartbeat_timeout: bool,
}

/// As of now, chrono::Duration does not support Serialization, so we have to handle it manually.
fn as_duration<S>(d: &Duration, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.collect_str(&format_args!("{}s", d.num_seconds()))
}

impl Default for HostHealthConfig {
    fn default() -> Self {
        HostHealthConfig {
            hardware_health_reports: HardwareHealthReportsConfig::default(),
            dpu_agent_version_staleness_threshold:
                Self::dpu_agent_version_staleness_threshold_default(),
            prevent_allocations_on_stale_dpu_agent_version: false,
            prevent_allocations_on_scout_heartbeat_timeout: false,
            suppress_external_alerting_on_scout_heartbeat_timeout:
                Self::default_suppress_ext_alert_on_scout_heartbeat(),
        }
    }
}

impl HostHealthConfig {
    pub fn dpu_agent_version_staleness_threshold_default() -> Duration {
        Duration::days(1)
    }

    fn default_suppress_ext_alert_on_scout_heartbeat() -> bool {
        true
    }
}

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq)]
pub enum HardwareHealthReportsConfig {
    #[default]
    Disabled,
    /// Include successes and alerts but remove their classifications
    MonitorOnly,
    /// Include successes, alerts, and classifications.
    Enabled,
}

pub fn dpf_based_dpu_provisioning_possible(
    state: &ManagedHostStateSnapshot,
    dpf_enabled_at_site: bool,
    reprovisioning_case: bool,
) -> bool {
    // DPF is disabled at site.
    if !dpf_enabled_at_site {
        return false;
    }

    // DPF should be enabled for host.
    if !state.host_snapshot.config.dpf.enabled {
        tracing::info!(
            machine_id = %state.host_snapshot.id,
            "DPF based DPU provisioning is not possible because DPF is not enabled for the host.",
        );
        tracing::warn!(
            machine_id = %state.host_snapshot.id,
            docs = "https://docs.nvidia.com/infra-controller/documentation/getting-started/installation-options/dpf-setup",
            "iPXE provisioning strategy (internally) is deprecated; enable DPF management for DPUs to migrate"
        );

        return false;
    }

    if state.dpu_snapshots.is_empty() {
        tracing::info!(
            machine_id = %state.host_snapshot.id,
            "DPF based DPU provisioning is not possible because the host has no DPUs.",
        );
        return false;
    }

    // if it is reprovisioning case, initial ingestion should be done with dpf
    // to continue or we should be trying to reprovision all the dpus (switching
    // to DPF). Reprovisioning only a subset of DPUs cannot flip the host to DPF.
    if reprovisioning_case
        && !state.host_snapshot.config.dpf.used_for_ingestion
        && !state
            .dpu_snapshots
            .iter()
            .all(|dpu| dpu.reprovision_requested.is_some())
    {
        tracing::info!(
            machine_id = %state.host_snapshot.id,
            "DPF based DPU reprovisioning is not possible for host because initial ingestion is not done with DPF and not all DPUs are being reprovisioned.",
        );
        tracing::warn!(
            machine_id = %state.host_snapshot.id,
            docs = "https://docs.nvidia.com/infra-controller/documentation/getting-started/installation-options/dpf-setup",
            "iPXE provisioning strategy (internally) is deprecated; enable DPF management for DPUs to migrate"
        );
        return false;
    }

    // Flipping a host to DPF also flips the extension-service delivery path
    // from the DPU agent to DPUDevice placement labels. Attachments admitted
    // against the agent path cannot follow that flip -- only a detach moves
    // them -- so keep such a host on the legacy path rather than stranding
    // services the new path will never reconcile. Any service attached to a
    // host that is not yet DPF-managed is agent-delivered by admission, so no
    // service-type lookup is needed here.
    if reprovisioning_case
        && !state.host_snapshot.config.dpf.used_for_ingestion
        && state.instance.as_ref().is_some_and(|instance| {
            !instance
                .config
                .extension_services
                .service_configs
                .is_empty()
        })
    {
        tracing::warn!(
            machine_id = %state.host_snapshot.id,
            "DPF based DPU reprovisioning is not possible for host because its instance has attached extension services; detach them before migrating the host to DPF.",
        );
        return false;
    }

    // All DPUs should not be Bluefield 2.
    if state.dpu_snapshots.iter().any(|dpu| {
        dpu.status
            .hardware_info
            .as_ref()
            .and_then(|hardware_info| hardware_info.dpu_info.as_ref())
            .map(|dpu_data| crate::site_explorer::is_bf2_dpu_part_number(&dpu_data.part_number))
            .unwrap_or(false)
    }) {
        tracing::info!(
            machine_id = %state.host_snapshot.id,
            "DPF-based DPU provisioning is not possible because some DPUs are BlueField-2",
        );
        tracing::warn!(
            machine_id = %state.host_snapshot.id,
            docs = "https://docs.nvidia.com/infra-controller/documentation/getting-started/installation-options/dpf-setup",
            "iPXE provisioning strategy (internally) is deprecated; enable DPF management for DPUs to migrate"
        );
        return false;
    }

    // All DPUs support BFB install via Redfish.
    if !state
        .dpu_snapshots
        .iter()
        .all(|dpu| dpu.status.bmc_info.supports_bfb_install())
    {
        tracing::info!(
            "DPF based DPU provisioning is not possible because some DPUs do not support BFB install via Redfish."
        );
        tracing::warn!(
            machine_id = %state.host_snapshot.id,
            docs = "https://docs.nvidia.com/infra-controller/documentation/getting-started/installation-options/dpf-setup",
            "iPXE provisioning strategy (internally) is deprecated; enable DPF management for DPUs to migrate"
        );
        return false;
    }

    true
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Check, check_values, scenarios, value_scenarios};

    use super::*;
    use crate::test_support::machine_snapshot::{
        dpu_machine, dpu_machine_id, host_machine, managed_host_state_snapshot,
    };

    /// Assigned hosts show the firmware target and reported outcome while Scout keeps its original task.
    #[test]
    fn queued_scout_state_identifies_the_task_and_outcome() {
        let now = Utc::now();
        let queued = HostReprovisionState::WaitingForScoutUpgrade {
            upgrade_task_id: "task-17".into(),
            firmware_type: FirmwareComponentType::Bmc,
            final_version: "1.2.3".into(),
            power_drains_needed: None,
            started_at: now,
            deadline: now + chrono::TimeDelta::hours(1),
            delivered_at: Some(now),
            task_json:
                r#"{"script":{"url":"https://example.test/private-script?signature=secret"}}"#
                    .into(),
            result: Some(Box::new(ScoutUpgradeResult {
                success: false,
                exit_code: 17,
                stdout: "stdout-marker".into(),
                stderr: "stderr-marker".into(),
                error: "error-marker".into(),
            })),
        };
        let state = ManagedHostState::Assigned {
            instance_state: InstanceState::HostReprovision {
                reprovision_state: queued,
            },
        };

        for rendered in [format!("{state:?}"), state.to_string()] {
            for visible in ["task-17", "Bmc", "1.2.3", "success: false", "exit_code: 17"] {
                assert!(
                    rendered.contains(visible),
                    "missing {visible} in {rendered}"
                );
            }
            for hidden in [
                "private-script",
                "signature",
                "stdout-marker",
                "stderr-marker",
                "error-marker",
            ] {
                assert!(!rendered.contains(hidden), "queued state printed {hidden}");
            }
        }

        // The stored state must still deliver the task and preserve the original report.
        let stored = serde_json::to_string(&state).unwrap();
        let reopened: ManagedHostState = serde_json::from_str(&stored).unwrap();
        assert_eq!(reopened, state);
    }

    #[test]
    fn scout_upgrade_state_without_delivery_timestamp_remains_readable() {
        let fixture = r#"{"waitingforscoutupgrade":{
            "upgrade_task_id":"legacy-task","firmware_type":"bmc",
            "final_version":"1.2.3","started_at":"2026-10-28T12:00:00Z",
            "deadline":"2026-10-28T13:00:00Z","task_json":"{}","result":null
        }}"#;
        let state: HostReprovisionState = serde_json::from_str(fixture).unwrap();
        let HostReprovisionState::WaitingForScoutUpgrade {
            delivered_at,
            deadline,
            ..
        } = &state
        else {
            panic!("unexpected state")
        };
        assert!(delivered_at.is_none());
        assert_eq!(
            *deadline,
            "2026-10-28T13:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        let roundtrip: HostReprovisionState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(roundtrip, state);
    }

    #[test]
    fn dpu_state_display_preserves_lowest_state_and_missing_labels() {
        let dpu_id = dpu_machine_id(1);
        let states = DpuReprovisionStates {
            states: HashMap::new(),
        };
        value_scenarios!(run = |state: ManagedHostState| (state.to_string(), state.dpu_state_string(&dpu_id));
            "discovery without observations" {
                ManagedHostState::DpuDiscoveringState { dpu_states: DpuDiscoveringStates { states: HashMap::new() } }
                    => ("DPUDiscovering/Unknown".to_string(), "Unknown DPU".to_string()),
            }
            "discovery selects the lowest observation" {
                ManagedHostState::DpuDiscoveringState { dpu_states: DpuDiscoveringStates { states: HashMap::from([(dpu_id, DpuDiscoveringState::EnableRshim), (dpu_machine_id(2), DpuDiscoveringState::Initializing)]) } }
                    => ("DPUDiscovering/Initializing".to_string(), "EnableRshim".to_string()),
            }
            "initialization without observations" {
                ManagedHostState::DPUInit { dpu_states: DpuInitStates { states: HashMap::new() } }
                    => ("DPUInitializing/Unknown".to_string(), "DPUInitializing/Unknown DPU".to_string()),
            }
            "initialization for the requested DPU" {
                ManagedHostState::DPUInit { dpu_states: DpuInitStates { states: HashMap::from([(dpu_id, DpuInitState::Init)]) } }
                    => ("DPUInitializing/Init".to_string(), "DPUInitializing/Init".to_string()),
            }
            "reprovision without observations" {
                ManagedHostState::DPUReprovision { dpu_states: states.clone() }
                    => ("Reprovisioning/Unknown".to_string(), "Reprovisioning/Unknown DPU".to_string()),
            }
            "assigned reprovision without observations" {
                ManagedHostState::Assigned { instance_state: InstanceState::DPUReprovision { dpu_states: states } }
                    => ("Assigned/Reprovision/Unknown".to_string(), "Assigned/Reprovision/Unknown DPU".to_string()),
            }
        );
    }

    #[test]
    fn dpf_id_uses_lowercase_mac_octets_and_hyphens() {
        let mut machine = dpu_machine(1);
        machine.status.bmc_info.mac = Some(MacAddress::new([0x0a, 0, 1, 0xb0, 0xcd, 0xff]));
        assert_eq!(machine.dpf_id().as_deref(), Some("0a-00-01-b0-cd-ff"));
    }

    #[derive(Clone, Copy)]
    struct DpuProvisioningInput {
        part_number: &'static str,
        firmware_version: Option<&'static str>,
        reprovision_requested: bool,
    }

    const BF2_SUPPORTED: DpuProvisioningInput = DpuProvisioningInput {
        part_number: "MBF2M516C",
        firmware_version: Some("BF-24.10"),
        reprovision_requested: false,
    };
    const BF3_SUPPORTED: DpuProvisioningInput = DpuProvisioningInput {
        part_number: "900-9D3B6",
        firmware_version: Some("BF-24.10"),
        reprovision_requested: false,
    };
    const BF3_REQUESTED: DpuProvisioningInput = DpuProvisioningInput {
        reprovision_requested: true,
        ..BF3_SUPPORTED
    };
    const BF3_UNSUPPORTED_BFB: DpuProvisioningInput = DpuProvisioningInput {
        firmware_version: Some("BF-24.04"),
        ..BF3_SUPPORTED
    };
    const BF4_SUPPORTED: DpuProvisioningInput = DpuProvisioningInput {
        part_number: "900-9D4B4",
        firmware_version: Some("BF4-26.04"),
        reprovision_requested: false,
    };

    #[test]
    fn pending_boot_interface_version_requires_matching_verification() {
        let desired = ConfigVersion::new(7);
        let stale = ConfigVersion::new(6);

        value_scenarios!(
            run = |(desired_version, verified_version)| {
                pending_boot_interface_config_version(desired_version, verified_version)
            };
            "no desired target needs no verification" {
                (None, None) => None,
            }
            "an unobserved desired target needs verification" {
                (Some(desired), None) => Some(desired),
            }
            "a stale observation needs verification" {
                (Some(desired), Some(stale)) => Some(desired),
            }
            "a matching observation is converged" {
                (Some(desired), Some(desired)) => None,
            }
        );
    }

    #[test]
    fn managed_host_network_config_sync_requires_every_expected_dpu() {
        enum DpuNetworkConfigCase {
            ZeroDpu,
            AllExpectedCurrent,
            MissingSnapshots,
            PartialSnapshots,
        }

        value_scenarios!(run = |case| {
                let mut state = managed_host_state_snapshot();

                match case {
                    DpuNetworkConfigCase::ZeroDpu => {
                        for interface in &mut state.host_snapshot.status.interfaces {
                            interface.attached_dpu_machine_id = None;
                        }
                        state.dpu_snapshots.clear();
                    }
                    DpuNetworkConfigCase::AllExpectedCurrent => {}
                    DpuNetworkConfigCase::MissingSnapshots => state.dpu_snapshots.clear(),
                    DpuNetworkConfigCase::PartialSnapshots => state.dpu_snapshots.truncate(1),
                }

                state.managed_host_network_config_version_synced()
            };
            "DPU network configuration" {
                DpuNetworkConfigCase::ZeroDpu => true,
                DpuNetworkConfigCase::AllExpectedCurrent => true,
                DpuNetworkConfigCase::MissingSnapshots => false,
                DpuNetworkConfigCase::PartialSnapshots => false,
            }
        );
    }

    /// Keeps hosts eligible until host traffic and secondary service ports are withdrawn so
    /// routing readiness cannot mistake an acknowledged Admin configuration for stopped forwarding.
    #[test]
    fn site_prefix_isolation_retains_hosts_until_admin_is_applied() {
        use crate::instance::config::InstanceConfig;
        use crate::instance::config::tenant_config::TenantConfig;
        use crate::instance::status::InstanceStatusObservations;
        use crate::os::{InlineIpxe, OperatingSystem, OperatingSystemVariant};

        enum Scenario {
            Idle,
            AssignmentBeforeTenantMode,
            TenantModeWithoutInstance,
            TenantModeWithoutDpus,
            ReturningToAdminWithMissingSnapshots,
            AdminAppliedWithInstance,
            FailedAfterAdminApplied,
            FailedBeforeAdminApplied,
            FailedWithTenantApplied,
            ForceDeletionWithMissingSnapshots,
            ForceDeletionAfterAdminApplied,
            DecommissioningWithInstance,
            DecommissionedWithInstance,
        }

        // Supply a complete Instance whose host interfaces and extension services start empty.
        let instance = InstanceSnapshot {
            id: carbide_uuid::instance::InstanceId::nil(),
            machine_id: host_machine().id.into(),
            instance_type_id: None,
            metadata: Metadata::default(),
            config: InstanceConfig {
                tenant: TenantConfig {
                    tenant_organization_id: "tenant-a".parse().unwrap(),
                    tenant_keyset_ids: Vec::new(),
                    hostname: None,
                },
                os: OperatingSystem {
                    user_data: None,
                    variant: OperatingSystemVariant::Ipxe(InlineIpxe {
                        ipxe_script: "boot".to_string(),
                    }),
                    phone_home_enabled: false,
                    run_provisioning_instructions_on_every_boot: false,
                },
                network: Default::default(),
                infiniband: Default::default(),
                network_security_group_id: None,
                extension_services: Default::default(),
                nvlink: Default::default(),
                spxconfig: Default::default(),
                power_profile: None,
            },
            nic_firmware_snapshot: None,
            config_version: ConfigVersion::initial(),
            network_config_version: ConfigVersion::initial(),
            ib_config_version: ConfigVersion::initial(),
            nvlink_config_version: ConfigVersion::initial(),
            spx_config_version: ConfigVersion::initial(),
            storage_config_version: ConfigVersion::initial(),
            extension_services_config_version: ConfigVersion::initial(),
            observations: InstanceStatusObservations {
                network: HashMap::new(),
                extension_services: HashMap::new(),
                phone_home_last_contact: None,
            },
            use_custom_pxe_on_boot: false,
            custom_pxe_reboot_requested: false,
            deleted: None,
            update_network_config_request: None,
        };
        // Exercise the existing host-network exclusions independently of service-interface evidence.
        value_scenarios!(run = |scenario| {
            let mut host = managed_host_state_snapshot();
            host.host_snapshot.network_config.use_admin_network = Some(true);
            host.managed_state = ManagedHostState::Ready;
            match scenario {
                Scenario::Idle => {}
                Scenario::AssignmentBeforeTenantMode => {
                    host.managed_state = ManagedHostState::Assigned {
                        instance_state: InstanceState::WaitingForNetworkSegmentToBeReady,
                    };
                }
                Scenario::TenantModeWithoutInstance => {
                    host.host_snapshot.network_config.use_admin_network = Some(false);
                }
                Scenario::TenantModeWithoutDpus => {
                    host.host_snapshot.network_config.use_admin_network = Some(false);
                    for interface in &mut host.host_snapshot.status.interfaces {
                        interface.attached_dpu_machine_id = None;
                    }
                    host.dpu_snapshots.clear();
                }
                Scenario::ReturningToAdminWithMissingSnapshots | Scenario::AdminAppliedWithInstance => {
                    host.instance = Some(instance.clone());
                    host.managed_state = ManagedHostState::Assigned {
                        instance_state: InstanceState::WaitingForNetworkReconfig,
                    };
                    if matches!(scenario, Scenario::ReturningToAdminWithMissingSnapshots) {
                        host.dpu_snapshots.clear();
                    }
                }
                Scenario::FailedAfterAdminApplied
                | Scenario::FailedBeforeAdminApplied
                | Scenario::FailedWithTenantApplied => {
                    host.instance = Some(instance.clone());
                    host.managed_state = ManagedHostState::Assigned {
                        instance_state: InstanceState::Failed {
                            details: FailureDetails {
                                cause: FailureCause::NVMECleanFailed {
                                    err: "cleanup failed".to_string(),
                                },
                                failed_at: DateTime::<Utc>::UNIX_EPOCH,
                                source: FailureSource::Scout,
                            },
                            machine_id: host.host_snapshot.id.into(),
                        },
                    };
                    match scenario {
                        Scenario::FailedBeforeAdminApplied => {
                            host.dpu_snapshots[0].network_status_observation = None;
                        }
                        Scenario::FailedWithTenantApplied => {
                            host.host_snapshot.network_config.use_admin_network = Some(false);
                        }
                        _ => {}
                    }
                }
                Scenario::ForceDeletionWithMissingSnapshots | Scenario::ForceDeletionAfterAdminApplied => {
                    host.managed_state = ManagedHostState::ForceDeletion;
                    if matches!(scenario, Scenario::ForceDeletionWithMissingSnapshots) {
                        host.dpu_snapshots.clear();
                    }
                }
                Scenario::DecommissioningWithInstance | Scenario::DecommissionedWithInstance => {
                    host.instance = Some(instance.clone());
                    host.dpu_snapshots.clear();
                    host.managed_state = ManagedHostState::Decommissioning {
                        decommissioning_state: match scenario {
                            Scenario::DecommissionedWithInstance => DecommissioningState::Decommissioned,
                            _ => DecommissioningState::SuppressingSiteExplorer,
                        },
                    };
                }
            }
            host.needs_site_prefix_isolation()
        };
            "receiver membership" {
                // An idle Admin host has no tenant configuration to refresh.
                Scenario::Idle => false,
                // An assignment can already have a fetched response before the Tenant switch.
                Scenario::AssignmentBeforeTenantMode => true,
                // A missing Instance row does not prove that Tenant forwarding stopped.
                Scenario::TenantModeWithoutInstance => true,
                // A host without managed DPUs has no DPU routing configuration to update.
                Scenario::TenantModeWithoutDpus => false,
                // Incomplete topology evidence cannot prove the return to Admin.
                Scenario::ReturningToAdminWithMissingSnapshots => true,
                // Retaining an endpoint-free Instance does not require another Admin receipt.
                Scenario::AdminAppliedWithInstance => false,
                // A failed endpoint-free host can remain excluded while its DPU is offline.
                Scenario::FailedAfterAdminApplied => false,
                // A failure cannot waive an unacknowledged return to Admin.
                Scenario::FailedBeforeAdminApplied => true,
                // A failed Tenant host can still forward tenant traffic.
                Scenario::FailedWithTenantApplied => true,
                // Terminal deletion must retain hosts whose Admin return is unproved.
                Scenario::ForceDeletionWithMissingSnapshots => true,
                // Terminal deletion needs no routing update after Admin is acknowledged.
                Scenario::ForceDeletionAfterAdminApplied => false,
                // Incomplete decommissioning does not establish stopped forwarding.
                Scenario::DecommissioningWithInstance => true,
                // Completed decommissioning already replaced the managed DPU configuration.
                Scenario::DecommissionedWithInstance => false,
            }
        );

        // Keep one valid /31 allocation; only its DPU, attachment removal, and applied receipt vary.
        let mut service_instance = instance;
        let attachment_id = uuid::Uuid::new_v4();
        let service_uuid = uuid::Uuid::new_v4();
        service_instance
            .config
            .extension_services
            .service_configs
            .push(
                crate::instance::config::extension_services::InstanceExtensionServiceConfig {
                    id: Some(attachment_id), // Match the endpoint to its retained attachment.
                    service_id: carbide_uuid::extension_service::ExtensionServiceId::new(),
                    version: ConfigVersion::initial(),
                    dpu_target: None,
                    removed: Some(DateTime::<Utc>::UNIX_EPOCH), // Begin with a retiring endpoint.
                },
            );
        service_instance.config.network.service_interfaces.push(
            crate::instance::config::network::InstanceServiceInterfaceConfig {
                attachment_id,
                interface_ordinal: 0,
                dpu_id: dpu_machine_id(1), // Secondary Admin can still carry this service port.
                slot_index: 0,
                vpc_id: carbide_uuid::vpc::VpcId::new(),
                vpc_prefix_id: carbide_uuid::vpc::VpcPrefixId::new(),
                network_segment_id: carbide_uuid::network::NetworkSegmentId::new(),
                network_prefix_id: carbide_uuid::network::NetworkPrefixId::new(),
                link_prefix: "192.0.2.0/31".parse().expect("service link"),
                mac_address: "02:00:00:00:00:18".parse().expect("service MAC"),
                internal_uuid: service_uuid,
            },
        );
        value_scenarios!(run = |(primary_only, active, receipt_generation, retained_uuid)| {
            // Reuse acknowledged Admin topology and retain the Instance during its final network wait.
            let mut host = managed_host_state_snapshot();
            host.host_snapshot.network_config.use_admin_network = Some(true);
            host.managed_state = ManagedHostState::Assigned {
                instance_state: InstanceState::WaitingForNetworkReconfig,
            };
            let mut instance = service_instance.clone();
            if primary_only {
                // Move the endpoint onto the primary DPU without changing its attachment or receipt.
                instance.config.network.service_interfaces[0].dpu_id = host.host_snapshot
                    .primary_attached_dpu_machine_id().expect("primary DPU");
            }
            if active {
                // Restore the active attachment marker while retaining the same endpoint and receipt.
                instance.config.extension_services.service_configs[0].removed = None;
            }

            // Keep the outer Admin acknowledgement fixed while varying the nested withdrawal proof.
            host.dpu_snapshots[1].network_status_observation.as_mut().expect("Admin receipt")
                .service_vpc_network_observation = receipt_generation.map(|current| {
                    network::ServiceVpcNetworkStatusObservation {
                        network_config_version: Some(if current {
                            instance.network_config_version
                        } else {
                            instance.network_config_version.increment()
                        }),
                        interfaces: if retained_uuid {
                            vec![network::ServiceVpcInterfaceStatusObservation {
                                internal_uuid: service_uuid,
                                network_security_group: None,
                            }]
                        } else {
                            vec![]
                        },
                    }
                });
            // Retain the endpoint after reporting so receipt evidence, rather than record deletion, decides exclusion.
            host.instance = Some(instance);

            // Receiver eligibility must distinguish stopped host networking from secondary service forwarding.
            host.needs_site_prefix_isolation()
        };
            "Admin service-port receiver membership" {
                // Primary Admin never renders service ports, even when their attachments remain active.
                (true, true, None, false) => false,
                // An active secondary port still needs future policy updates after a complete receipt.
                (false, true, Some(true), true) => true,
                // Missing nested evidence cannot establish that a retained secondary port was removed.
                (false, false, None, false) => true,
                // An empty set from another Instance generation does not acknowledge this withdrawal.
                (false, false, Some(false), false) => true,
                // Matching generations cannot hide a UUID that the DPU still reports as applied.
                (false, false, Some(true), true) => true,
                // Current empty evidence permits exclusion before unrelated chain cleanup releases the row.
                (false, false, Some(true), false) => false,
            }
        );
    }

    #[test]
    fn ready_boot_config_defaults_survive_persisted_state_loading() {
        scenarios!(
            run = |json| serde_json::from_str::<ReadyBootConfigState>(json).map_err(drop);
            "unlock starts by disabling lockdown" {
                r#"{"state":"unlockhost"}"# => Yields(ReadyBootConfigState::UnlockHost {
                    unlock_host_state: UnlockHostState::DisableLockdown,
                }),
            }

            "BIOS setup starts with no retries" {
                r#"{"state":"configurebios"}"# => Yields(ReadyBootConfigState::ConfigureBios {
                    retry_count: 0,
                }),
            }

            "BIOS verification starts with no retries" {
                r#"{"state":"pollingbiossetup"}"# => Yields(
                    ReadyBootConfigState::PollingBiosSetup { retry_count: 0 },
                ),
            }

            "lockdown restoration defaults to the success path" {
                r#"{"state":"lockhost"}"# => Yields(ReadyBootConfigState::LockHost {
                    post_lock_action: None,
                    recovery: None,
                }),
            }

            "existing convergence failure field remains readable" {
                r#"{"state":"lockhost","terminal_failure":{"kind":"convergence","failure":"stopped"}}"# =>
                    Yields(ReadyBootConfigState::LockHost {
                        post_lock_action: Some(ReadyBootConfigPostLockAction::Convergence {
                            failure: "stopped".to_string(),
                        }),
                        recovery: None,
                    }),
            }
        );
    }

    #[test]
    fn legacy_lockdown_recovery_defaults_and_new_metadata_round_trips() {
        for json in [
            r#"{"state":"lockhost"}"#,
            r#"{"state":"restorefulllockdown","post_lock_action":null,"stage":"poll_status"}"#,
        ] {
            let mut state: ReadyBootConfigState = serde_json::from_str(json).unwrap();
            let strict = matches!(state, ReadyBootConfigState::RestoreFullLockdown { .. });
            match &mut state {
                ReadyBootConfigState::LockHost { recovery, .. }
                | ReadyBootConfigState::RestoreFullLockdown { recovery, .. } => {
                    assert!(recovery.is_none());
                    *recovery = Some(ReadyBootLockdownRecovery {
                        started_at: Utc::now(),
                        full_policy_required: strict,
                    });
                }
                _ => unreachable!(),
            }
            assert_eq!(
                serde_json::from_value::<ReadyBootConfigState>(
                    serde_json::to_value(&state).unwrap()
                )
                .unwrap(),
                state
            );
        }
    }

    #[test]
    fn ready_boot_config_post_lock_actions_round_trip() {
        let machine_id =
            MachineId::from_str("fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng")
                .unwrap();
        let failure_details = FailureDetails {
            cause: FailureCause::BiosSetupFailed {
                err: "BIOS job retries exhausted".to_string(),
            },
            failed_at: DateTime::<Utc>::UNIX_EPOCH,
            source: FailureSource::StateMachine,
        };

        check_values(
            [
                Check {
                    scenario: "stale DPU network status returns to Prepare after cleanup",
                    input: ReadyBootConfigState::LockHost {
                        post_lock_action: Some(ReadyBootConfigPostLockAction::ReturnToPrepare),
                        recovery: None,
                    },
                    expect: true,
                },
                Check {
                    scenario: "convergence failure waits for lockdown",
                    input: ReadyBootConfigState::LockHost {
                        post_lock_action: Some(ReadyBootConfigPostLockAction::Convergence {
                            failure: "BIOS job retries exhausted".to_string(),
                        }),
                        recovery: None,
                    },
                    expect: true,
                },
                Check {
                    scenario: "independent machine failure keeps its attribution",
                    input: ReadyBootConfigState::LockHost {
                        post_lock_action: Some(ReadyBootConfigPostLockAction::Machine {
                            machine_id,
                            details: failure_details,
                        }),
                        recovery: None,
                    },
                    expect: true,
                },
                Check {
                    scenario: "full policy repair preserves its reboot boundary and deferred failure",
                    input: ReadyBootConfigState::RestoreFullLockdown {
                        post_lock_action: Some(ReadyBootConfigPostLockAction::Convergence {
                            failure: "BIOS job retries exhausted".to_string(),
                        }),
                        stage: ReadyBootLockdownStage::WaitForUefiBoot,
                        recovery: None,
                    },
                    expect: true,
                },
                Check {
                    scenario: "terminal convergence failure persists",
                    input: ReadyBootConfigState::Failed {
                        failure: "BIOS job retries exhausted".to_string(),
                    },
                    expect: true,
                },
            ],
            |state| {
                serde_json::from_str::<ReadyBootConfigState>(
                    &serde_json::to_string(&state).unwrap(),
                )
                .unwrap()
                    == state
            },
        );

        assert_eq!(
            serde_json::to_value(ReadyBootConfigState::LockHost {
                post_lock_action: Some(ReadyBootConfigPostLockAction::ReturnToPrepare),
                recovery: None,
            })
            .unwrap(),
            serde_json::json!({
                "state": "lockhost",
                "terminal_failure": { "kind": "return_to_prepare" },
            }),
        );
    }

    #[test]
    fn configure_astra_defaults_survive_persisted_state_loading() {
        scenarios!(
            run = |json| serde_json::from_str::<ManagedHostState>(json).map_err(drop);
            "legacy unit-shaped ConfigureAstra starts at EnableNics" {
                r#"{"state":"configureastra"}"# => Yields(ManagedHostState::ConfigureAstra {
                    configure_astra_state: ConfigureAstraState::EnableNics,
                }),
            }
            "explicit EnableNics substate round-trips" {
                r#"{"state":"configureastra","configure_astra_state":{"state":"enablenics"}}"# =>
                    Yields(ManagedHostState::ConfigureAstra {
                        configure_astra_state: ConfigureAstraState::EnableNics,
                    }),
            }
            "WaitingForPowercycle substate round-trips" {
                r#"{"state":"configureastra","configure_astra_state":{"state":"waitingforpowercycle"}}"# =>
                    Yields(ManagedHostState::ConfigureAstra {
                        configure_astra_state: ConfigureAstraState::WaitingForPowercycle,
                    }),
            }
        );
    }

    #[test]
    fn maintenance_restart_preserves_mode_and_reads_legacy_operations() {
        check_values(
            [
                Check {
                    scenario: "legacy reset preserves its serialized shape",
                    input: serde_json::json!({"operation": "reset"}),
                    expect: (
                        MachineMaintenanceOperation::Reset { graceful: false },
                        serde_json::json!({"operation": "reset"}),
                    ),
                },
                Check {
                    scenario: "explicit forced restart",
                    input: serde_json::json!({"operation": "reset", "graceful": false}),
                    expect: (
                        MachineMaintenanceOperation::Reset { graceful: false },
                        serde_json::json!({"operation": "reset"}),
                    ),
                },
                Check {
                    scenario: "graceful restart",
                    input: serde_json::json!({"operation": "reset", "graceful": true}),
                    expect: (
                        MachineMaintenanceOperation::Reset { graceful: true },
                        serde_json::json!({"operation": "reset", "graceful": true}),
                    ),
                },
                Check {
                    scenario: "existing reboot remains readable",
                    input: serde_json::json!({"operation": "reboot"}),
                    expect: (
                        MachineMaintenanceOperation::Reboot,
                        serde_json::json!({"operation": "reboot"}),
                    ),
                },
            ],
            |encoded| {
                let wire = serde_json::json!({"state": "maintenance", "operation": encoded});
                let state: ManagedHostState = serde_json::from_value(wire).unwrap();
                let serialized = serde_json::to_value(&state).unwrap();
                let ManagedHostState::Maintenance { operation, request } = state else {
                    panic!("expected maintenance state");
                };
                assert!(request.is_none());
                (operation, serialized["operation"].clone())
            },
        );
    }

    #[test]
    fn pending_decommission_blocks_allocation_even_with_the_health_override() {
        let mut snapshot = managed_host_state_snapshot();
        snapshot.host_snapshot.decommission_requested = true;
        for allow_unhealthy in [false, true] {
            assert_eq!(
                snapshot.is_usable_as_instance(allow_unhealthy),
                Err(NotAllocatableReason::PendingDecommission),
            );
        }
        snapshot.host_snapshot.decommission_requested = false;
        assert_eq!(snapshot.is_usable_as_instance(false), Ok(()));
    }

    /// Rejects a Ready Machine with force-delete intent even when health checks are overridden,
    /// preventing a delayed administrative poll from reaching a replacement Instance.
    #[test]
    fn pending_force_deletion_blocks_allocation_without_an_instance() {
        scenarios!(
            run = |(force_delete_requires_admin_ack, allow_unhealthy)| {
                // Keep the Ready fixture free of an Instance so only force-delete intent blocks reuse.
                let mut snapshot = managed_host_state_snapshot();
                snapshot.host_snapshot.force_delete_requires_admin_ack =
                    force_delete_requires_admin_ack;
                snapshot.is_usable_as_instance(allow_unhealthy)
            };
            "force-delete allocation eligibility" {
                // An absent request leaves the otherwise usable Machine available.
                (None, false) => Yields(()),
                // Disabling the Admin wait still records deletion intent and defeats the health override.
                (Some(false), true) => FailsWith(NotAllocatableReason::PendingForceDeletion),
            }
        );
    }

    #[test]
    fn ready_host_with_unverified_boot_interface_is_not_allocatable() {
        let mut snapshot = managed_host_state_snapshot();
        let desired_version = ConfigVersion::new(7);
        let desired_boot_interface =
            MachineBootInterfaceTarget::MacOnly(MacAddress::new([1, 2, 3, 4, 5, 6]));
        snapshot.host_snapshot.config.desired_boot_interface =
            Some(Versioned::new(desired_boot_interface, desired_version));
        snapshot
            .host_snapshot
            .status
            .boot_interface_status_observation = None;

        assert_eq!(
            snapshot.is_usable_as_instance(false),
            Err(NotAllocatableReason::PendingBootConfiguration)
        );
    }

    #[test]
    fn ready_host_with_pending_maintenance_is_not_allocatable() {
        let mut snapshot = managed_host_state_snapshot();
        snapshot.host_snapshot.machine_maintenance_requested = Some(MachineMaintenanceRequest {
            action_id: None,
            requested_at: chrono::Utc::now(),
            initiator: "test".to_string(),
            operation: MachineMaintenanceOperation::ChassisReset {
                chassis_id: "HGX_Chassis_0".to_string(),
            },
        });

        assert_eq!(
            snapshot.is_usable_as_instance(false),
            Err(NotAllocatableReason::MaintenanceMode),
        );
    }

    #[test]
    fn dpu_reprovision_start_blocks_allocation() {
        scenarios!(
            run = |(started_at, allow_unhealthy)| {
                let mut snapshot = managed_host_state_snapshot();
                let dpu = snapshot
                    .dpu_snapshots
                    .last_mut()
                    .expect("fixture has two DPUs");
                dpu.reprovision_requested = Some(ReprovisionRequest {
                    combined_route: None,
                    requested_at: DateTime::<Utc>::UNIX_EPOCH,
                    initiator: "test".to_string(),
                    update_firmware: false,
                    started_at,
                    user_approval_received: false,
                    restart_reprovision_requested_at: DateTime::<Utc>::UNIX_EPOCH,
                });
                snapshot.is_usable_as_instance(allow_unhealthy)
            };
            "an unstarted request leaves the host eligible for allocation" {
                (None, false) => Yields(()),
            }
            "a started request on any DPU blocks even unhealthy allocation" {
                (Some(DateTime::<Utc>::UNIX_EPOCH), true) =>
                    FailsWith(NotAllocatableReason::DpuReprovisioningStarted),
            }
        );
    }

    /// Keeps a host out of allocation while a DPU in its topology has not applied the current
    /// network configuration.
    #[test]
    fn unapplied_dpu_network_config_blocks_allocation() {
        let blocking_alert = alert_with_classifications(vec![
            health_report::HealthAlertClassification::prevent_allocations(),
        ]);

        scenarios!(
            run = |(with_blocking_alert, allow_unhealthy)| {
                let mut snapshot = managed_host_state_snapshot();
                let dpu = snapshot
                    .dpu_snapshots
                    .last_mut()
                    .expect("fixture has two DPUs");
                dpu.network_status_observation
                    .as_mut()
                    .expect("fixture DPU has reported its network status")
                    .network_config_version = None;
                if with_blocking_alert {
                    snapshot.aggregate_health.alerts.push(blocking_alert.clone());
                }
                snapshot.is_usable_as_instance(allow_unhealthy)
            };
            "an unapplied network configuration on any DPU blocks even unhealthy allocation" {
                (false, true) => FailsWith(NotAllocatableReason::DpuNetworkConfigNotApplied),
            }
            "a blocking health alert keeps its own reason" {
                (true, false) =>
                    FailsWith(NotAllocatableReason::HealthAlert(Box::new(blocking_alert.clone()))),
            }
        );
    }

    /// Preserves distinct allocation rejection codes so API clients can identify why a Machine
    /// is unavailable, including a force-delete that has not reached terminal cleanup.
    #[test]
    fn not_allocatable_reason_codes_are_stable_and_unique() {
        // Include every supported reason so a new rejection cannot reuse another reason's code.
        let alert = alert_with_classifications(vec![]);
        let codes = [
            NotAllocatableReason::InvalidState(Box::new(ManagedHostState::Ready)),
            NotAllocatableReason::PendingInstanceCreation,
            NotAllocatableReason::PendingDecommission,
            NotAllocatableReason::PendingForceDeletion,
            NotAllocatableReason::PendingBootConfiguration,
            NotAllocatableReason::DpuReprovisioningStarted,
            NotAllocatableReason::NoDpuSnapshots,
            NotAllocatableReason::MaintenanceMode,
            NotAllocatableReason::HealthAlert(Box::new(alert)),
            NotAllocatableReason::DpuNetworkConfigNotApplied,
        ]
        .map(|reason| reason.code());

        // Check the published spelling and uniqueness independently of the reason implementation.
        assert_eq!(
            codes,
            [
                "invalid_state",
                "pending_instance_creation",
                "pending_decommission",
                "pending_force_deletion",
                "pending_boot_configuration",
                "dpu_reprovisioning_started",
                "no_dpu_snapshots",
                "maintenance_mode",
                "health_alert",
                "dpu_network_config_not_applied",
            ]
        );
        assert_eq!(HashSet::from(codes).len(), codes.len());
    }

    /// A fixture DPU reporting `factory_mac`, or without hardware info.
    fn dpu_with_factory_mac(index: u8, factory_mac: Option<MacAddress>) -> DpuMachine {
        let mut dpu = dpu_machine(index);
        match factory_mac {
            Some(mac) => {
                dpu.status
                    .hardware_info
                    .as_mut()
                    .and_then(|hi| hi.dpu_info.as_mut())
                    .expect("fixture DPU has DPU info")
                    .factory_mac_address = mac.to_string()
            }
            None => dpu.status.hardware_info = None,
        }
        dpu
    }

    #[test]
    fn dpu_comparator_is_antisymmetric() {
        let [slot_1, slot_2, no_slot, unknown] =
            [1, 2, 3, 4].map(|i| MacAddress::new([0x0a, 0, 0, 0, 0x02, i]));
        let mac_pci = HashMap::from([(slot_1, Some("1")), (slot_2, Some("2")), (no_slot, None)]);

        value_scenarios!(
            run = |(lhs, rhs)| {
                let (lhs, rhs) = (dpu_with_factory_mac(0, lhs), dpu_with_factory_mac(1, rhs));
                let ordering = compare_dpus(&lhs, &rhs, &mac_pci);
                assert_eq!(ordering, compare_dpus(&rhs, &lhs, &mac_pci).reverse());
                ordering
            };
            "DPUs without a factory MAC are equal" {
                (None, None) => Ordering::Equal,
            }
            "a DPU without a factory MAC sorts last" {
                (None, Some(slot_1)) => Ordering::Greater,
                (None, Some(no_slot)) => Ordering::Greater,
            }
            "slotted DPUs sort by slot, then DPUs without a slot" {
                (Some(slot_1), Some(slot_2)) => Ordering::Less,
                (Some(slot_2), Some(no_slot)) => Ordering::Less,
                (Some(no_slot), Some(unknown)) => Ordering::Equal,
            }
        );
    }

    #[test]
    fn dpu_sort_keeps_pci_order_and_promotes_primary() {
        let mut snapshot = managed_host_state_snapshot();
        // Host NIC `i` sits in PCI slot `i`. The primary interface is attached to DPU 0.
        let nic_macs: Vec<_> = snapshot
            .host_snapshot
            .status
            .hardware_info
            .as_ref()
            .unwrap()
            .network_interfaces
            .iter()
            .map(|nic| nic.mac_address)
            .collect();
        snapshot.dpu_snapshots = vec![
            dpu_with_factory_mac(3, None),
            dpu_with_factory_mac(0, Some(nic_macs[2])),
            dpu_with_factory_mac(1, Some(nic_macs[1])),
            dpu_with_factory_mac(2, Some(nic_macs[0])),
        ];

        snapshot.sort_dpu_snapshots().unwrap();

        let order: Vec<_> = snapshot.dpu_snapshots.iter().map(|dpu| dpu.id).collect();
        assert_eq!(order, [0, 2, 1, 3].map(dpu_machine_id));
    }

    #[test]
    fn operator_maintenance_blocks_allocation_until_cleared() {
        let mut snapshot = managed_host_state_snapshot();
        let mut alert = alert_with_classifications(vec![
            health_report::HealthAlertClassification::prevent_allocations(),
        ]);
        alert.id = "Maintenance".parse().unwrap();
        snapshot.host_snapshot.health_reports.merges.insert(
            "maintenance".to_string(),
            health_report_with_alerts(vec![alert]),
        );

        assert_eq!(
            snapshot.is_usable_as_instance(true),
            Err(NotAllocatableReason::MaintenanceMode),
        );
        snapshot
            .host_snapshot
            .health_reports
            .merges
            .remove("maintenance");
        assert_eq!(snapshot.is_usable_as_instance(true), Ok(()));
    }

    #[test]
    fn boot_configuring_state_has_stable_state_strings() {
        let state = ManagedHostState::BootConfiguring {
            desired_version: ConfigVersion::new(7),
            desired_boot_interface: MachineBootInterfaceTarget::MacOnly(MacAddress::new([
                1, 2, 3, 4, 5, 6,
            ])),
            post_lock_verification_retry_count: 0,
            boot_config_state: ReadyBootConfigState::Failed {
                failure: "payload must not enter state labels".to_string(),
            },
        };
        let dpu_id =
            MachineId::from_str("fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng")
                .unwrap()
                .try_into()
                .unwrap();

        assert_eq!(state.to_string(), "BootConfiguring/Failed");
        assert_eq!(state.dpu_state_string(&dpu_id), "BootConfiguring/Failed");
    }

    #[test]
    fn machine_bmc_vendor_delegates_to_hardware_info() {
        let mut with_hardware_info = host_machine();
        with_hardware_info
            .status
            .hardware_info
            .as_mut()
            .and_then(|hardware_info| hardware_info.dmi_data.as_mut())
            .expect("fixture host has DMI data")
            .sys_vendor = "Dell Inc.".to_string();

        let mut without_hardware_info = host_machine();
        without_hardware_info.status.hardware_info = None;

        check_values(
            [
                Check {
                    scenario: "hardware info delegates to its DMI vendor",
                    input: with_hardware_info,
                    expect: bmc_vendor::BMCVendor::Dell,
                },
                Check {
                    scenario: "missing hardware info falls back to unknown",
                    input: without_hardware_info,
                    expect: bmc_vendor::BMCVendor::Unknown,
                },
            ],
            |machine| machine.bmc_vendor(),
        );
    }

    #[test]
    fn uefi_password_changes_unlock_dell_and_lenovo_xcc() {
        check_values(
            [
                Check {
                    scenario: "Dell",
                    input: "Dell Inc.",
                    expect: true,
                },
                Check {
                    scenario: "Lenovo XCC",
                    input: "Lenovo",
                    expect: true,
                },
                Check {
                    scenario: "Supermicro unchanged",
                    input: "Supermicro",
                    expect: false,
                },
                Check {
                    scenario: "HPE unchanged",
                    input: "HPE",
                    expect: false,
                },
                Check {
                    scenario: "unknown unchanged",
                    input: "unknown",
                    expect: false,
                },
            ],
            |vendor| {
                let mut machine = host_machine();
                machine
                    .status
                    .hardware_info
                    .as_mut()
                    .and_then(|hardware| hardware.dmi_data.as_mut())
                    .expect("fixture host has DMI data")
                    .sys_vendor = vendor.to_string();
                machine.needs_bmc_unlock_for_uefi_setup()
            },
        );
    }

    #[derive(Clone, Copy)]
    struct DpfProvisioningInput {
        dpf_enabled_at_site: bool,
        dpf_enabled_for_host: bool,
        used_for_ingestion: bool,
        reprovisioning_case: bool,
        dpus: &'static [DpuProvisioningInput],
    }

    fn dpf_input(dpus: &'static [DpuProvisioningInput]) -> DpfProvisioningInput {
        DpfProvisioningInput {
            dpf_enabled_at_site: true,
            dpf_enabled_for_host: true,
            used_for_ingestion: false,
            reprovisioning_case: false,
            dpus,
        }
    }

    fn provisioning_state(input: DpfProvisioningInput) -> ManagedHostStateSnapshot {
        let mut state = managed_host_state_snapshot();
        state.host_snapshot.config.dpf = Dpf {
            enabled: input.dpf_enabled_for_host,
            used_for_ingestion: input.used_for_ingestion,
        };
        state.dpu_snapshots = input
            .dpus
            .iter()
            .enumerate()
            .map(|(index, input)| {
                let mut dpu = dpu_machine(index as u8);
                dpu.status.bmc_info.firmware_version = input.firmware_version.map(str::to_string);
                dpu.status
                    .hardware_info
                    .as_mut()
                    .expect("fixture DPU has hardware info")
                    .dpu_info
                    .as_mut()
                    .expect("fixture DPU has DPU info")
                    .part_number = input.part_number.to_string();
                dpu.reprovision_requested =
                    input.reprovision_requested.then(|| ReprovisionRequest {
                        combined_route: None,
                        requested_at: DateTime::<Utc>::UNIX_EPOCH,
                        initiator: "test".to_string(),
                        update_firmware: false,
                        started_at: None,
                        user_approval_received: false,
                        restart_reprovision_requested_at: DateTime::<Utc>::UNIX_EPOCH,
                    });
                dpu
            })
            .collect();
        state
    }

    #[test]
    fn dpf_provisioning_policy_matrix() {
        check_values(
            [
                Check {
                    scenario: "site flag disables DPF provisioning",
                    input: DpfProvisioningInput {
                        dpf_enabled_at_site: false,
                        ..dpf_input(&[BF3_SUPPORTED])
                    },
                    expect: false,
                },
                Check {
                    scenario: "host flag disables DPF provisioning",
                    input: DpfProvisioningInput {
                        dpf_enabled_for_host: false,
                        ..dpf_input(&[BF3_SUPPORTED])
                    },
                    expect: false,
                },
                Check {
                    scenario: "initial BF3 provisioning is eligible",
                    input: dpf_input(&[BF3_SUPPORTED]),
                    expect: true,
                },
                Check {
                    scenario: "legacy ingestion can switch when every DPU is requested",
                    input: DpfProvisioningInput {
                        reprovisioning_case: true,
                        dpus: &[BF3_REQUESTED, BF3_REQUESTED],
                        ..dpf_input(&[])
                    },
                    expect: true,
                },
                Check {
                    scenario: "legacy ingestion cannot switch a requested subset",
                    input: DpfProvisioningInput {
                        reprovisioning_case: true,
                        dpus: &[BF3_REQUESTED, BF3_SUPPORTED],
                        ..dpf_input(&[])
                    },
                    expect: false,
                },
                Check {
                    scenario: "DPF ingestion permits a requested subset",
                    input: DpfProvisioningInput {
                        used_for_ingestion: true,
                        reprovisioning_case: true,
                        dpus: &[BF3_REQUESTED, BF3_SUPPORTED],
                        ..dpf_input(&[])
                    },
                    expect: true,
                },
                Check {
                    scenario: "a BF2 DPU prevents DPF provisioning",
                    input: dpf_input(&[BF3_SUPPORTED, BF2_SUPPORTED]),
                    expect: false,
                },
                Check {
                    scenario: "BF4 provisioning is eligible",
                    input: dpf_input(&[BF4_SUPPORTED]),
                    expect: true,
                },
                Check {
                    scenario: "unsupported BFB firmware prevents DPF provisioning",
                    input: dpf_input(&[BF3_UNSUPPORTED_BFB]),
                    expect: false,
                },
                Check {
                    scenario: "mixed BFB support prevents DPF provisioning",
                    input: dpf_input(&[BF3_SUPPORTED, BF3_UNSUPPORTED_BFB]),
                    expect: false,
                },
                Check {
                    scenario: "a host without DPUs is ineligible",
                    input: dpf_input(&[]),
                    expect: false,
                },
            ],
            |input| {
                let state = provisioning_state(input);
                dpf_based_dpu_provisioning_possible(
                    &state,
                    input.dpf_enabled_at_site,
                    input.reprovisioning_case,
                )
            },
        );
    }

    #[derive(Clone, Copy)]
    struct DpuProvisioningRouteInput {
        dpf: DpfProvisioningInput,
        enable_secure_boot: bool,
    }

    #[test]
    fn dpu_provisioning_route_matrix() {
        check_values(
            [
                Check {
                    scenario: "DPF takes priority over secure boot",
                    input: DpuProvisioningRouteInput {
                        dpf: DpfProvisioningInput {
                            used_for_ingestion: true,
                            ..dpf_input(&[BF3_SUPPORTED])
                        },
                        enable_secure_boot: true,
                    },
                    expect: (
                        DpuDiscoveringState::RebootAllDPUS,
                        ReprovisionState::DpfStates {
                            substate: DpfState::Reprovisioning,
                        },
                    ),
                },
                Check {
                    scenario: "DPF-enabled site uses secure boot fallback when the host was not selected",
                    input: DpuProvisioningRouteInput {
                        dpf: dpf_input(&[BF3_SUPPORTED]),
                        enable_secure_boot: true,
                    },
                    expect: (
                        DpuDiscoveringState::EnableSecureBoot {
                            count: 0,
                            enable_secure_boot_state: SetSecureBootState::CheckSecureBootStatus,
                        },
                        ReprovisionState::InstallDpuOs {
                            substate: InstallDpuOsState::InstallingBFB,
                        },
                    ),
                },
                Check {
                    scenario: "Redfish BFB is selected when site DPF is disabled",
                    input: DpuProvisioningRouteInput {
                        dpf: DpfProvisioningInput {
                            dpf_enabled_at_site: false,
                            ..dpf_input(&[BF3_SUPPORTED])
                        },
                        enable_secure_boot: true,
                    },
                    expect: (
                        DpuDiscoveringState::EnableSecureBoot {
                            count: 0,
                            enable_secure_boot_state: SetSecureBootState::CheckSecureBootStatus,
                        },
                        ReprovisionState::InstallDpuOs {
                            substate: InstallDpuOsState::InstallingBFB,
                        },
                    ),
                },
                Check {
                    scenario: "secure boot disabled bypasses Redfish BFB",
                    input: DpuProvisioningRouteInput {
                        dpf: DpfProvisioningInput {
                            dpf_enabled_at_site: false,
                            ..dpf_input(&[BF3_SUPPORTED])
                        },
                        enable_secure_boot: false,
                    },
                    expect: (
                        DpuDiscoveringState::DisableSecureBoot {
                            count: 0,
                            disable_secure_boot_state: Some(
                                SetSecureBootState::CheckSecureBootStatus,
                            ),
                        },
                        ReprovisionState::WaitingForNetworkInstall,
                    ),
                },
                Check {
                    scenario: "mixed BFB support uses network installation",
                    input: DpuProvisioningRouteInput {
                        dpf: DpfProvisioningInput {
                            dpf_enabled_at_site: false,
                            dpus: &[BF3_SUPPORTED, BF3_UNSUPPORTED_BFB],
                            ..dpf_input(&[])
                        },
                        enable_secure_boot: true,
                    },
                    expect: (
                        DpuDiscoveringState::DisableSecureBoot {
                            count: 0,
                            disable_secure_boot_state: Some(
                                SetSecureBootState::CheckSecureBootStatus,
                            ),
                        },
                        ReprovisionState::WaitingForNetworkInstall,
                    ),
                },
                Check {
                    scenario: "unselected host only uses the legacy initial-ingestion route",
                    input: DpuProvisioningRouteInput {
                        dpf: DpfProvisioningInput {
                            dpus: &[BF3_REQUESTED, BF3_SUPPORTED],
                            ..dpf_input(&[])
                        },
                        enable_secure_boot: true,
                    },
                    expect: (
                        DpuDiscoveringState::EnableSecureBoot {
                            count: 0,
                            enable_secure_boot_state: SetSecureBootState::CheckSecureBootStatus,
                        },
                        ReprovisionState::InstallDpuOs {
                            substate: InstallDpuOsState::InstallingBFB,
                        },
                    ),
                },
                Check {
                    scenario: "BF2 falls back to Redfish BFB installation",
                    input: DpuProvisioningRouteInput {
                        dpf: dpf_input(&[BF2_SUPPORTED]),
                        enable_secure_boot: true,
                    },
                    expect: (
                        DpuDiscoveringState::EnableSecureBoot {
                            count: 0,
                            enable_secure_boot_state: SetSecureBootState::CheckSecureBootStatus,
                        },
                        ReprovisionState::InstallDpuOs {
                            substate: InstallDpuOsState::InstallingBFB,
                        },
                    ),
                },
                Check {
                    scenario: "an empty DPU set cannot select aggregate routes",
                    input: DpuProvisioningRouteInput {
                        dpf: dpf_input(&[]),
                        enable_secure_boot: true,
                    },
                    expect: (
                        DpuDiscoveringState::DisableSecureBoot {
                            count: 0,
                            disable_secure_boot_state: Some(
                                SetSecureBootState::CheckSecureBootStatus,
                            ),
                        },
                        ReprovisionState::WaitingForNetworkInstall,
                    ),
                },
            ],
            |input| {
                let state = provisioning_state(input.dpf);
                (
                    DpuDiscoveringState::next_substate_based_on_bfb_support(
                        input.enable_secure_boot,
                        &state,
                        input.dpf.dpf_enabled_at_site,
                    ),
                    ReprovisionState::next_substate_based_on_bfb_support(
                        input.enable_secure_boot,
                        &state,
                        input.dpf.dpf_enabled_at_site,
                    ),
                )
            },
        );
    }

    // Deserializing a `FailureDetails` JSON blob: the parsed value must match the
    // expected struct (cause + failed_at + source). The type is PartialEq, so we
    // yield the whole struct.
    #[test]
    fn test_json_deserialize_failure_details() {
        let failed_at = chrono::DateTime::parse_from_rfc3339("2023-07-31T11:26:18.261228950+00:00")
            .unwrap()
            .with_timezone(&Utc);
        scenarios!(
            run = |s| serde_json::from_str::<FailureDetails>(s).map_err(drop);
            "no error" {
                r#"{"cause": "noerror", "source": "noerror", "failed_at": "2023-07-31T11:26:18.261228950Z"}"# => Yields(FailureDetails {
                    cause: FailureCause::NoError,
                    failed_at,
                    source: FailureSource::NoError,
                }),
            }

            "nvme clean failed" {
                r#"{"cause": {"nvmecleanfailed":{"err": "error1"}},  "source": "noerror","failed_at": "2023-07-31T11:26:18.261228950Z"}"# => Yields(FailureDetails {
                    cause: FailureCause::NVMECleanFailed {
                        err: "error1".to_string(),
                    },
                    failed_at,
                    source: FailureSource::NoError,
                }),
            }
        );
    }

    // Reprovisioning states deserialize to the expected `ManagedHostState` AND
    // render the expected `Display` string; we yield the (state, display) pair so
    // both assertions ride along.
    #[test]
    fn test_json_deserialize_reprovisioning_states() {
        let machine_id: DpuMachineId =
            MachineId::from_str("fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng")
                .unwrap()
                .try_into()
                .unwrap();
        scenarios!(
            run = |s| {
                serde_json::from_str::<ManagedHostState>(s)
                    .map(|state| (state.clone(), state.to_string()))
                    .map_err(drop)
            };
            "dpu reprovision firmware upgrade" {
                r#"{"state":"dpureprovision","dpu_states":{"states":{"fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng":"firmwareupgrade"}}}"# => Yields((
                    ManagedHostState::DPUReprovision {
                        dpu_states: DpuReprovisionStates {
                            states: HashMap::from([(
                                machine_id,
                                ReprovisionState::FirmwareUpgrade,
                            )]),
                        },
                    },
                    "Reprovisioning/FirmwareUpgrade".to_string(),
                )),
            }

            "assigned dpu reprovision firmware upgrade" {
                r#"{"state":"assigned","instance_state":{"state":"dpureprovision","dpu_states":{"states":{"fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng":"firmwareupgrade"}}}}"# => Yields((
                    ManagedHostState::Assigned {
                        instance_state: InstanceState::DPUReprovision {
                            dpu_states: DpuReprovisionStates {
                                states: HashMap::from([(
                                    machine_id,
                                    ReprovisionState::FirmwareUpgrade,
                                )]),
                            },
                        },
                    },
                    "Assigned/Reprovision/FirmwareUpgrade".to_string(),
                )),
            }
        );
    }

    // The remaining `ManagedHostState` JSON blobs each deserialize to a specific
    // variant; the parsed value (PartialEq) is the whole assertion.
    #[test]
    fn test_json_deserialize_managed_host_states() {
        let machine_id: DpuMachineId =
            MachineId::from_str("fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng")
                .unwrap()
                .try_into()
                .unwrap();

        scenarios!(
            run = |s| serde_json::from_str::<ManagedHostState>(s).map_err(drop);
            "assigned booting with discovery image, default retry" {
                r#"{"state":"assigned","instance_state":{"state":"bootingwithdiscoveryimage"}}"# => Yields(ManagedHostState::Assigned {
                    instance_state: InstanceState::BootingWithDiscoveryImage {
                        retry: RetryInfo { count: 0 },
                    },
                }),
            }

            "assigned booting with discovery image, explicit retry" {
                r#"{"state":"assigned","instance_state":{"state":"bootingwithdiscoveryimage", "retry":{"count": 10}}}"# => Yields(ManagedHostState::Assigned {
                    instance_state: InstanceState::BootingWithDiscoveryImage {
                        retry: RetryInfo { count: 10 },
                    },
                }),
            }

            "dpu reprovision host boot configure state" {
                r#"{"state":"dpureprovision","dpu_states":{"states":{"fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng":{"configurehostboot":{"retry_count":2}}}}}"# => Yields(ManagedHostState::DPUReprovision {
                    dpu_states: DpuReprovisionStates {
                        states: HashMap::from([(
                            machine_id,
                            ReprovisionState::ConfigureHostBoot { retry_count: 2 },
                        )]),
                    },
                }),
            }

            "dpu reprovision host boot unlock default state" {
                r#"{"state":"dpureprovision","dpu_states":{"states":{"fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng":{"unlockhostforbootrepair":{}}}}}"# => Yields(ManagedHostState::DPUReprovision {
                    dpu_states: DpuReprovisionStates {
                        states: HashMap::from([(
                            machine_id,
                            ReprovisionState::UnlockHostForBootRepair {
                                unlock_host_state: UnlockHostState::DisableLockdown,
                            },
                        )]),
                    },
                }),
            }

            "host init polling bios setup, default retry" {
                r#"{"state":"hostinit","machine_state":{"state":"pollingbiossetup"}}"# => Yields(ManagedHostState::HostInit {
                    machine_state: MachineState::PollingBiosSetup { retry_count: 0 },
                }),
            }

            "host init polling bios setup, explicit retry count" {
                r#"{"state":"hostinit","machine_state":{"state":"pollingbiossetup","retry_count":2}}"# => Yields(ManagedHostState::HostInit {
                    machine_state: MachineState::PollingBiosSetup { retry_count: 2 },
                }),
            }

            "assigned host platform configuration polling bios setup (legacy)" {
                r#"{"state":"assigned","instance_state":{"state":"hostplatformconfiguration","platform_config_state":{"state":"pollingbiossetup"}}}"# => Yields(ManagedHostState::Assigned {
                    instance_state: InstanceState::HostPlatformConfiguration {
                        platform_config_state:
                            HostPlatformConfigurationState::PollingBiosSetup { retry_count: 0 },
                    },
                }),
            }

            "host init waiting for lockdown" {
                r#"{"state":"hostinit","machine_state":{"state":"waitingforlockdown","lockdown_info":{"state":"setlockdown","mode":"enable"}}}"# => Yields(ManagedHostState::HostInit {
                    machine_state: MachineState::WaitingForLockdown {
                        lockdown_info: LockdownInfo {
                            state: LockdownState::SetLockdown,
                            mode: LockdownMode::Enable,
                        },
                    },
                }),
            }
        );
    }

    #[test]
    fn test_json_deserialize_machine_last_reboot_requested() {
        let serialized = r#"{"time":"2023-07-31T11:26:18.261228950+00:00","mode":"Reboot"}"#;
        let deserialized: MachineLastRebootRequested = serde_json::from_str(serialized).unwrap();

        assert_eq!(
            chrono::DateTime::parse_from_rfc3339("2023-07-31T11:26:18.261228950+00:00").unwrap(),
            deserialized.time,
        );
        assert!(matches!(
            deserialized.mode,
            MachineLastRebootRequestedMode::Reboot,
        ));
    }

    // Current `DpfState` tags deserialize to the expected variant and survive a
    // serialize/deserialize round-trip; the unknown-tag rows verify the lenient
    // fall-back to `DpfState::Unknown`. We yield the (parsed, round-tripped) pair
    // so both the direct parse and the round-trip are asserted.
    #[test]
    fn test_dpf_state_deserialize_and_roundtrip() {
        scenarios!(
            run = |s| {
                let parsed: DpfState = serde_json::from_str(s).map_err(drop)?;
                let serialized = serde_json::to_string(&parsed).map_err(drop)?;
                let roundtrip: DpfState = serde_json::from_str(&serialized).map_err(drop)?;
                Ok::<_, ()>((parsed, roundtrip))
            };
            "provisioning" {
                r#"{"dpfstate":"provisioning"}"# => Yields((DpfState::Provisioning, DpfState::Provisioning)),
            }

            "waiting for ready, no phase detail" {
                r#"{"dpfstate":"waitingforready"}"# => Yields((
                    DpfState::WaitingForReady { phase_detail: None },
                    DpfState::WaitingForReady { phase_detail: None },
                )),
            }

            "waiting for ready, with phase detail" {
                r#"{"dpfstate":"waitingforready","phase_detail":"some-detail"}"# => Yields((
                    DpfState::WaitingForReady {
                        phase_detail: Some("some-detail".to_string()),
                    },
                    DpfState::WaitingForReady {
                        phase_detail: Some("some-detail".to_string()),
                    },
                )),
            }

            "device ready" {
                r#"{"dpfstate":"deviceready"}"# => Yields((DpfState::DeviceReady, DpfState::DeviceReady)),
            }

            "reprovisioning" {
                r#"{"dpfstate":"reprovisioning"}"# => Yields((DpfState::Reprovisioning, DpfState::Reprovisioning)),
            }

            "unknown tag falls back to Unknown" {
                r#"{"dpfstate":"somethingold"}"# => Yields((DpfState::Unknown, DpfState::Unknown)),
            }

            "bogus tag with extra field falls back to Unknown" {
                r#"{"dpfstate":"bogus","extra":"field"}"# => Yields((DpfState::Unknown, DpfState::Unknown)),
            }
        );
    }

    #[test]
    fn test_factory_reset_bmc_state_deserialize_and_roundtrip() {
        scenarios!(
            run = |s| {
                let parsed: HostPlatformConfigurationState =
                    serde_json::from_str(s).map_err(drop)?;
                let serialized = serde_json::to_string(&parsed).map_err(drop)?;
                let roundtrip: HostPlatformConfigurationState =
                    serde_json::from_str(&serialized).map_err(drop)?;
                Ok::<_, ()>((parsed, roundtrip))
            };
            "factory reset defaults to check preconditions when reset_state omitted" {
                r#"{"state":"factoryresetbmc"}"# => Yields((
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::CheckPreconditions,
                    },
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::CheckPreconditions,
                    },
                )),
            }

            "explicit check preconditions" {
                r#"{"state":"factoryresetbmc","reset_state":{"state":"checkpreconditions"}}"# => Yields((
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::CheckPreconditions,
                    },
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::CheckPreconditions,
                    },
                )),
            }

            "explicit suppress exploration" {
                r#"{"state":"factoryresetbmc","reset_state":{"state":"suppressexploration"}}"# => Yields((
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::SuppressExploration,
                    },
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::SuppressExploration,
                    },
                )),
            }

            "reset to defaults" {
                r#"{"state":"factoryresetbmc","reset_state":{"state":"resettodefaults"}}"# => Yields((
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::ResetToDefaults,
                    },
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::ResetToDefaults,
                    },
                )),
            }

            "wait for bmc" {
                r#"{"state":"factoryresetbmc","reset_state":{"state":"waitforbmc"}}"# => Yields((
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::WaitForBmc,
                    },
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::WaitForBmc,
                    },
                )),
            }

            "restore credentials, explicit retry" {
                r#"{"state":"factoryresetbmc","reset_state":{"state":"restorecredentials","retry_count":5}}"# => Yields((
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::RestoreCredentials { retry_count: 5 },
                    },
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::RestoreCredentials { retry_count: 5 },
                    },
                )),
            }

            "restore credentials, default retry" {
                r#"{"state":"factoryresetbmc","reset_state":{"state":"restorecredentials"}}"# => Yields((
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::RestoreCredentials { retry_count: 0 },
                    },
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::RestoreCredentials { retry_count: 0 },
                    },
                )),
            }

            "remove suppression" {
                r#"{"state":"factoryresetbmc","reset_state":{"state":"removesuppression"}}"# => Yields((
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::RemoveSuppression,
                    },
                    HostPlatformConfigurationState::FactoryResetBmc {
                        reset_state: FactoryResetBmcState::RemoveSuppression,
                    },
                )),
            }
        );
    }

    #[test]
    fn rack_only_alerts_are_not_host_health() {
        use health_report::{
            HealthAlertClassification, HealthProbeId, HealthProbeSuccess, HealthReportApplyMode,
        };

        for mode in [HealthReportApplyMode::Merge, HealthReportApplyMode::Replace] {
            let mut host = managed_host_state_snapshot();
            host.host_snapshot.health_reports = HealthReportSources::default();
            let missing = health_report::HealthProbeAlert {
                id: HealthProbeId::missing_rack_component(),
                target: Some("switch".to_string()),
                ..alert_with_classifications(vec![HealthAlertClassification::hardware()])
            };
            let domain_firmware = health_report::HealthProbeAlert {
                id: HealthProbeId::nvlink_domain_firmware_mismatch(),
                target: Some("nvlink-domain/domain-a".to_string()),
                ..alert_with_classifications(vec![HealthAlertClassification::hardware()])
            };
            let other = health_report::HealthProbeAlert {
                id: "RackLeak".parse().unwrap(),
                ..alert_with_classifications(vec![HealthAlertClassification::prevent_allocations()])
            };
            let firmware = health_report::HealthProbeAlert {
                id: HealthProbeId::rack_firmware_mismatch(),
                target: Some("compute/BMC".to_string()),
                ..alert_with_classifications(vec![HealthAlertClassification::hardware()])
            };
            let mut report = health_report_with_alerts(vec![
                missing.clone(),
                firmware.clone(),
                domain_firmware.clone(),
                other.clone(),
            ]);
            report.successes.push(HealthProbeSuccess {
                id: "RackProbe".parse().unwrap(),
                target: None,
            });
            let mut sources = HealthReportSources::default();
            match mode {
                HealthReportApplyMode::Merge => {
                    sources.merges.insert(report.source.clone(), report.clone());
                }
                HealthReportApplyMode::Replace => sources.replace = Some(report.clone()),
            }
            host.rack_health_overrides = Some(sources.clone());
            // A snapshot produced by the previous implementation already has this alert.
            host.aggregate_health = report.clone();
            host.derive_aggregate_health(HostHealthConfig::default());
            assert!(!host.aggregate_health.alerts.contains(&missing), "{mode:?}");
            assert!(
                !host.aggregate_health.alerts.contains(&firmware),
                "{mode:?}"
            );
            assert!(
                !host.aggregate_health.alerts.contains(&domain_firmware),
                "{mode:?}"
            );
            assert!(host.aggregate_health.alerts.contains(&other), "{mode:?}");
            assert!(
                host.aggregate_health
                    .successes
                    .contains(&report.successes[0])
            );
            assert_eq!(host.rack_health_overrides, Some(sources));

            // Filtering rack data must not remove an identically named host-owned alert.
            let host_report = health_report_with_alerts(vec![missing.clone(), firmware.clone()]);
            host.host_snapshot
                .health_reports
                .merges
                .insert(host_report.source.clone(), host_report);
            host.derive_aggregate_health(HostHealthConfig::default());
            assert!(host.aggregate_health.alerts.contains(&missing), "{mode:?}");
            assert!(host.aggregate_health.alerts.contains(&firmware), "{mode:?}");
        }
    }

    fn alert_with_classifications(
        classifications: Vec<health_report::HealthAlertClassification>,
    ) -> health_report::HealthProbeAlert {
        health_report::HealthProbeAlert {
            id: health_report::HealthProbeId::heartbeat_timeout(),
            target: None,
            in_alert_since: Some(chrono::Utc::now()),
            message: "test alert".to_string(),
            tenant_message: None,
            classifications,
        }
    }

    fn health_report_with_alerts(
        alerts: Vec<health_report::HealthProbeAlert>,
    ) -> health_report::HealthReport {
        health_report::HealthReport {
            source: "test".to_string(),
            triggered_by: None,
            observed_at: Some(chrono::Utc::now()),
            successes: vec![],
            alerts,
        }
    }

    #[test]
    fn state_sla_maps_machine_states_and_health_to_limits() {
        struct Inputs {
            state: ManagedHostState,
            state_version: ConfigVersion,
            aggregate_health: health_report::HealthReport,
        }

        let machine_id: DpuMachineId =
            MachineId::from_str("fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng")
                .unwrap()
                .try_into()
                .unwrap();
        let other_dpu_id: DpuMachineId =
            MachineId::from_str("fm100dtjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0")
                .unwrap()
                .try_into()
                .unwrap();
        let validation_id = MachineValidationId::nil();
        let sla_config = slas::MachineSlaConfig::new(chrono::Duration::minutes(10));
        let failed = || ManagedHostState::Failed {
            details: FailureDetails {
                cause: FailureCause::NoError,
                failed_at: chrono::Utc::now(),
                source: FailureSource::NoError,
            },
            machine_id: machine_id.into(),
            retry_count: 1,
        };
        let excluded = || {
            alert_with_classifications(vec![
                health_report::HealthAlertClassification::exclude_from_state_machine_sla(),
            ])
        };
        let unrelated = || {
            alert_with_classifications(vec![
                health_report::HealthAlertClassification::prevent_allocations(),
            ])
        };
        let seconds = |value| Some(std::time::Duration::from_secs(value));
        // Use an old version for elapsed-time breaches and a fresh one for
        // counterchecks that must not depend on an expired timer.
        let stale = |state| Inputs {
            state,
            state_version: ConfigVersion::invalid(),
            aggregate_health: health_report_with_alerts(vec![]),
        };
        let fresh = |state| Inputs {
            state,
            state_version: ConfigVersion::initial(),
            aggregate_health: health_report_with_alerts(vec![]),
        };
        let erase = |iteration| ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::SecureEraseBoss {
                secure_erase_boss_context: SecureEraseBossContext {
                    boss_controller_id: "BOSS.1".to_string(),
                    secure_erase_jid: None,
                    iteration: Some(iteration),
                    secure_erase_boss_state: SecureEraseBossState::SecureEraseBoss,
                },
            },
            cleanup_context: CleanupContext::Deprovision,
        };
        let create = |iteration| ManagedHostState::WaitingForCleanup {
            cleanup_state: CleanupState::CreateBossVolume {
                create_boss_volume_context: CreateBossVolumeContext {
                    boss_controller_id: "BOSS.1".to_string(),
                    create_boss_volume_jid: Some("JID_boss".to_string()),
                    iteration: Some(iteration),
                    create_boss_volume_state: CreateBossVolumeState::WaitForJobScheduled,
                },
            },
            cleanup_context: CleanupContext::Deprovision,
        };

        check_values(
            vec![
                Check {
                    scenario: "one exclusion among several alerts suppresses a failed-state SLA",
                    input: Inputs {
                        state: failed(),
                        state_version: ConfigVersion::invalid(),
                        aggregate_health: health_report_with_alerts(vec![unrelated(), excluded()]),
                    },
                    expect: (None, false),
                },
                Check {
                    scenario: "a sole exclusion suppresses a positive SLA",
                    input: Inputs {
                        state: ManagedHostState::Created,
                        state_version: ConfigVersion::invalid(),
                        aggregate_health: health_report_with_alerts(vec![excluded()]),
                    },
                    expect: (None, false),
                },
                Check {
                    scenario: "an unrelated alert leaves the positive SLA in effect",
                    input: Inputs {
                        state: ManagedHostState::Created,
                        state_version: ConfigVersion::initial(),
                        aggregate_health: health_report_with_alerts(vec![unrelated()]),
                    },
                    expect: (seconds(1_800), false),
                },
                Check {
                    scenario: "DPU discovery without a DPU has no SLA",
                    input: stale(ManagedHostState::DpuDiscoveringState {
                        dpu_states: DpuDiscoveringStates {
                            states: HashMap::new(),
                        },
                    }),
                    expect: (None, false),
                },
                Check {
                    scenario: "nonempty DPU discovery uses the discovery SLA",
                    input: stale(ManagedHostState::DpuDiscoveringState {
                        dpu_states: DpuDiscoveringStates {
                            states: HashMap::from([
                                (machine_id, DpuDiscoveringState::EnableRshim),
                                (other_dpu_id, DpuDiscoveringState::Initializing),
                            ]),
                        },
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "DPU initialization without a DPU has no SLA",
                    input: stale(ManagedHostState::DPUInit {
                        dpu_states: DpuInitStates {
                            states: HashMap::new(),
                        },
                    }),
                    expect: (None, false),
                },
                Check {
                    scenario: "DPU initialization at Init has no SLA",
                    input: stale(ManagedHostState::DPUInit {
                        dpu_states: DpuInitStates {
                            states: HashMap::from([
                                (machine_id, DpuInitState::WaitingForPlatformConfiguration),
                                (other_dpu_id, DpuInitState::Init),
                            ]),
                        },
                    }),
                    expect: (None, false),
                },
                Check {
                    scenario: "a pre-Init DPU sets the initialization SLA",
                    input: stale(ManagedHostState::DPUInit {
                        dpu_states: DpuInitStates {
                            states: HashMap::from([
                                (machine_id, DpuInitState::Init),
                                (
                                    other_dpu_id,
                                    DpuInitState::InstallDpuOs {
                                        substate: InstallDpuOsState::InstallingBFB,
                                    },
                                ),
                            ]),
                        },
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "host initialization at Init has no SLA",
                    input: stale(ManagedHostState::HostInit {
                        machine_state: MachineState::Init,
                    }),
                    expect: (None, false),
                },
                Check {
                    scenario: "host initialization waiting for discovery uses the host SLA",
                    input: stale(ManagedHostState::HostInit {
                        machine_state: MachineState::WaitingForDiscovery,
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "Ready has no SLA",
                    input: stale(ManagedHostState::Ready),
                    expect: (None, false),
                },
                Check {
                    scenario: "active boot configuration uses the convergence SLA",
                    input: stale(ManagedHostState::BootConfiguring {
                        desired_version: ConfigVersion::initial(),
                        desired_boot_interface: MachineBootInterfaceTarget::MacOnly(
                            MacAddress::new([1, 2, 3, 4, 5, 6]),
                        ),
                        post_lock_verification_retry_count: 0,
                        boot_config_state: ReadyBootConfigState::Prepare,
                    }),
                    expect: (seconds(5_400), true),
                },
                Check {
                    scenario: "terminal boot configuration immediately breaches its SLA",
                    input: stale(ManagedHostState::BootConfiguring {
                        desired_version: ConfigVersion::initial(),
                        desired_boot_interface: MachineBootInterfaceTarget::MacOnly(
                            MacAddress::new([1, 2, 3, 4, 5, 6]),
                        ),
                        post_lock_verification_retry_count: 0,
                        boot_config_state: ReadyBootConfigState::Failed {
                            failure: "BIOS job retries exhausted".to_string(),
                        },
                    }),
                    expect: (seconds(0), true),
                },
                Check {
                    scenario: "maintenance uses the maintenance SLA",
                    input: stale(ManagedHostState::Maintenance {
                        operation: MachineMaintenanceOperation::PowerOn,
                        request: None,
                    }),
                    expect: (seconds(300), true),
                },
                Check {
                    scenario: "an assigned Ready machine has no SLA",
                    input: stale(ManagedHostState::Assigned {
                        instance_state: InstanceState::Ready,
                    }),
                    expect: (None, false),
                },
                Check {
                    scenario: "the first discovery-image retry uses the configured SLA",
                    input: stale(ManagedHostState::Assigned {
                        instance_state: InstanceState::BootingWithDiscoveryImage {
                            retry: RetryInfo { count: 1 },
                        },
                    }),
                    expect: (seconds(660), true),
                },
                Check {
                    scenario: "the second discovery-image retry has a zero SLA",
                    input: stale(ManagedHostState::Assigned {
                        instance_state: InstanceState::BootingWithDiscoveryImage {
                            retry: RetryInfo { count: 2 },
                        },
                    }),
                    expect: (seconds(0), true),
                },
                Check {
                    scenario: "host platform configuration uses its extended SLA",
                    input: stale(ManagedHostState::Assigned {
                        instance_state: InstanceState::HostPlatformConfiguration {
                            platform_config_state: HostPlatformConfigurationState::CheckHostConfig,
                        },
                    }),
                    expect: (seconds(5_400), true),
                },
                Check {
                    scenario: "other assigned substates use the assigned SLA",
                    input: stale(ManagedHostState::Assigned {
                        instance_state: InstanceState::Init,
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "cleanup uses the cleanup SLA",
                    input: stale(ManagedHostState::WaitingForCleanup {
                        cleanup_state: CleanupState::Init,
                        cleanup_context: CleanupContext::Deprovision,
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "resubmitting erase does not clear an exhausted recovery budget",
                    input: fresh(erase(MAX_BOSS_JOB_RECOVERY_ITERATION + 1)),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "polling a new create job does not clear an exhausted recovery budget",
                    input: fresh(create(MAX_BOSS_JOB_RECOVERY_ITERATION + 1)),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "the last eligible recovery iteration still allows a fresh state",
                    input: fresh(erase(MAX_BOSS_JOB_RECOVERY_ITERATION)),
                    expect: (seconds(1_800), false),
                },
                Check {
                    scenario: "a host with recovery left can still breach the elapsed-time SLA",
                    input: stale(erase(MAX_BOSS_JOB_RECOVERY_ITERATION)),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "force deletion uses the force-deletion SLA",
                    input: stale(ManagedHostState::ForceDeletion),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "a failed state immediately exceeds its zero SLA",
                    input: stale(failed()),
                    expect: (seconds(0), true),
                },
                Check {
                    scenario: "DPU reprovisioning uses the DPU reprovision SLA",
                    input: stale(ManagedHostState::DPUReprovision {
                        dpu_states: DpuReprovisionStates {
                            states: HashMap::new(),
                        },
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "host reprovisioning uses the host reprovision SLA",
                    input: stale(ManagedHostState::HostReprovision {
                        reprovision_state: HostReprovisionState::CheckingFirmware,
                        retry_count: 0,
                    }),
                    expect: (seconds(5_400), true),
                },
                Check {
                    scenario: "pre-assignment measurement collection uses the measurement SLA",
                    input: stale(ManagedHostState::Measuring {
                        measuring_state: MeasuringState::WaitingForMeasurements,
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "pre-assignment pending bundles have no SLA",
                    input: stale(ManagedHostState::Measuring {
                        measuring_state: MeasuringState::PendingBundle,
                    }),
                    expect: (None, false),
                },
                Check {
                    scenario: "post-assignment measured boot collection uses the measurement SLA",
                    input: stale(ManagedHostState::PostAssignedMeasuring {
                        attestation_mode: AttestationMode::MeasuredBoot {
                            measuring_state: MeasuringState::WaitingForMeasurements,
                        },
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "post-assignment measured boot pending bundles have no SLA",
                    input: stale(ManagedHostState::PostAssignedMeasuring {
                        attestation_mode: AttestationMode::MeasuredBoot {
                            measuring_state: MeasuringState::PendingBundle,
                        },
                    }),
                    expect: (None, false),
                },
                Check {
                    scenario: "post-assignment SPDM polling uses the poll SLA",
                    input: stale(ManagedHostState::PostAssignedMeasuring {
                        attestation_mode: AttestationMode::SpdmAttestation {
                            spdm_measuring_state: SpdmMeasuringState::PollResult(uuid::uuid!(
                                "123e4567-e89b-12d3-a456-426614174000"
                            )),
                        },
                    }),
                    expect: (seconds(600), true),
                },
                Check {
                    scenario: "post-assignment SPDM collection uses the trigger SLA",
                    input: stale(ManagedHostState::PostAssignedMeasuring {
                        attestation_mode: AttestationMode::SpdmAttestation {
                            spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
                        },
                    }),
                    expect: (seconds(30), true),
                },
                Check {
                    scenario: "pre-assignment SPDM polling uses the poll SLA",
                    input: stale(ManagedHostState::PreAssignedMeasuring {
                        spdm_measuring_state: SpdmMeasuringState::PollResult(uuid::uuid!(
                            "123e4567-e89b-12d3-a456-426614174000"
                        )),
                    }),
                    expect: (seconds(600), true),
                },
                Check {
                    scenario: "pre-assignment SPDM collection uses the trigger SLA",
                    input: stale(ManagedHostState::PreAssignedMeasuring {
                        spdm_measuring_state: SpdmMeasuringState::TriggerMeasurements,
                    }),
                    expect: (seconds(30), true),
                },
                Check {
                    scenario: "assignment-cycle startup uses the assignment SLA",
                    input: stale(ManagedHostState::StartAssignmentCycle),
                    expect: (seconds(60), true),
                },
                Check {
                    scenario: "SKU verification failure has no SLA",
                    input: stale(ManagedHostState::BomValidating {
                        bom_validating_state: BomValidating::SkuVerificationFailed(
                            BomValidatingContext::default(),
                        ),
                    }),
                    expect: (None, false),
                },
                Check {
                    scenario: "waiting for SKU assignment has no SLA",
                    input: stale(ManagedHostState::BomValidating {
                        bom_validating_state: BomValidating::WaitingForSkuAssignment(
                            BomValidatingContext::default(),
                        ),
                    }),
                    expect: (None, false),
                },
                Check {
                    scenario: "active BOM validation uses the BOM SLA",
                    input: stale(ManagedHostState::BomValidating {
                        bom_validating_state: BomValidating::MatchingSku(
                            BomValidatingContext::default(),
                        ),
                    }),
                    expect: (seconds(300), true),
                },
                Check {
                    scenario: "machine validation uses the validation SLA",
                    input: stale(ManagedHostState::Validation {
                        validation_state: ValidationState::MachineValidation {
                            machine_validation: MachineValidatingState::MachineValidating {
                                context: "Discovery".to_string(),
                                id: validation_id,
                                completed: 0,
                                total: 1,
                                is_enabled: true,
                            },
                        },
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "validation reboot uses the validation SLA",
                    input: stale(ManagedHostState::Validation {
                        validation_state: ValidationState::MachineValidation {
                            machine_validation: MachineValidatingState::RebootHost {
                                validation_id,
                            },
                        },
                    }),
                    expect: (seconds(1_800), true),
                },
                Check {
                    scenario: "boot repair validation uses the validation SLA",
                    input: stale(ManagedHostState::Validation {
                        validation_state: ValidationState::MachineValidation {
                            machine_validation: MachineValidatingState::PrepareBootRepair {
                                validation_id,
                            },
                        },
                    }),
                    expect: (seconds(1_800), true),
                },
            ],
            |Inputs {
                 state,
                 state_version,
                 aggregate_health,
             }| {
                let state_sla = state_sla(
                    &machine_id,
                    &state,
                    &state_version,
                    &aggregate_health,
                    &sla_config,
                );
                (state_sla.sla, state_sla.time_in_state_above_sla)
            },
        );
    }

    /// The pool BMC-rotation state is wired end to end: `ManagedHostState`
    /// deserializes (defaulting the transient `retry_count` when the field is
    /// absent, and round-tripping it when present), renders its stable `Display`
    /// label, and carries the dedicated rotation SLA rather than falling through
    /// to a default. A mis-wired serde tag, `Display` arm, or `state_sla` mapping
    /// for a freshly added state is an easy and silent regression, so pin all
    /// three. (The tenant-side `Assigned/RotatingBmc` state is deferred to a
    /// later PR; see the plan.)
    #[test]
    fn rotating_bmc_state_serde_display_and_sla() {
        // The literal wire form pins the `state` tag and the `#[serde(default)]`
        // retry_count (absent means 0); the `parse -> serialize -> reparse` run
        // then pins serializer symmetry, so a dropped/renamed retry_count or a
        // mis-wired tag can't slip through a deserialize-only check. Each row
        // yields `(parsed, round-tripped, Display)` so the serde tag and the
        // stable, retry-count-free label are asserted together.
        scenarios!(
            run = |s| {
                let parsed = serde_json::from_str::<ManagedHostState>(s).map_err(drop)?;
                let serialized = serde_json::to_string(&parsed).map_err(drop)?;
                let roundtrip =
                    serde_json::from_str::<ManagedHostState>(&serialized).map_err(drop)?;
                Ok::<_, ()>((parsed.clone(), roundtrip, parsed.to_string()))
            };
            "absent retry_count defaults to 0" {
                r#"{"state":"rotatingbmc"}"# => Yields((
                    ManagedHostState::RotatingBmc { retry_count: 0, dpf_rotation: None },
                    ManagedHostState::RotatingBmc { retry_count: 0, dpf_rotation: None },
                    "RotatingBmc".to_string(),
                )),
            }

            "explicit retry_count round-trips" {
                r#"{"state":"rotatingbmc","retry_count":4}"# => Yields((
                    ManagedHostState::RotatingBmc { retry_count: 4, dpf_rotation: None },
                    ManagedHostState::RotatingBmc { retry_count: 4, dpf_rotation: None },
                    "RotatingBmc".to_string(),
                )),
            }
        );

        // It carries the dedicated rotation SLA (not a default), and a freshly
        // entered state is within it.
        let machine_id =
            MachineId::from_str("fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng")
                .unwrap();
        let sla = state_sla(
            &machine_id,
            &ManagedHostState::RotatingBmc {
                retry_count: 0,
                dpf_rotation: None,
            },
            &ConfigVersion::initial(),
            &health_report_with_alerts(vec![]),
            &slas::MachineSlaConfig::default(),
        );
        assert_eq!(sla.sla, Some(slas::ROTATING_BMC));
        assert!(
            !sla.time_in_state_above_sla,
            "a freshly entered RotatingBmc state is within its SLA"
        );
    }

    #[test]
    fn rotating_nic_lockdown_state_serde_display_and_sla() {
        // The unit variant pins to the bare `state` tag with no payload; the
        // `parse -> serialize -> reparse` run pins serializer symmetry and the
        // stable Display label.
        scenarios!(
            run = |s| {
                let parsed = serde_json::from_str::<ManagedHostState>(s).map_err(drop)?;
                let serialized = serde_json::to_string(&parsed).map_err(drop)?;
                let roundtrip =
                    serde_json::from_str::<ManagedHostState>(&serialized).map_err(drop)?;
                Ok::<_, ()>((parsed.clone(), roundtrip, parsed.to_string()))
            };
            "bare tag round-trips" {
                r#"{"state":"rotatingniclockdown"}"# => Yields((
                    ManagedHostState::RotatingNicLockdown,
                    ManagedHostState::RotatingNicLockdown,
                    "RotatingNicLockdown".to_string(),
                )),
            }
        );

        // It carries the dedicated rekey SLA (not a default), and a freshly
        // entered state is within it.
        let machine_id =
            MachineId::from_str("fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng")
                .unwrap();
        let sla = state_sla(
            &machine_id,
            &ManagedHostState::RotatingNicLockdown,
            &ConfigVersion::initial(),
            &health_report_with_alerts(vec![]),
            &slas::MachineSlaConfig::default(),
        );
        assert_eq!(sla.sla, Some(slas::ROTATING_NIC_LOCKDOWN));
        assert!(
            !sla.time_in_state_above_sla,
            "a freshly entered RotatingNicLockdown state is within its SLA"
        );
    }

    /// A refreshed preparation keeps its discovery age and exposes only its phase in the label.
    #[test]
    fn checking_nic_firmware_reloads_under_host_init() {
        let wire = serde_json::json!({
            "state": "hostinit",
            "machine_state": {
                "state": "checkingnicfirmware",
                "preparation": {
                    "requested_at": "2020-01-01T00:00:00Z",
                    "diagnostic": "waiting for fresh inventory", "targets": [], "observed_dispatch": null
                }
            }
        });
        let mut state: ManagedHostState = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&state).unwrap(), wire);
        assert_eq!(state.to_string(), "HostInitializing/CheckingNicFirmware");

        // A new state version cannot hide a check that is already past the host initialization SLA.
        let sla = state_sla(
            &crate::test_support::machine_snapshot::host_machine_id().into(),
            &state,
            &ConfigVersion::initial(),
            &health_report_with_alerts(vec![]),
            &slas::MachineSlaConfig::default(),
        );
        assert_eq!(sla.sla, Some(slas::HOST_INIT));
        assert!(sla.time_in_state_above_sla);

        let ManagedHostState::HostInit {
            machine_state: MachineState::CheckingNicFirmware { preparation },
        } = &mut state
        else {
            panic!("decoded initial firmware check");
        };
        // The same observations during tenant assignment must preserve the original SLA age.
        let assigned = ManagedHostState::Assigned {
            instance_state: InstanceState::CheckingNicFirmware {
                instance_id: InstanceId::nil(),
                preparation: preparation.clone(),
            },
        };
        let assigned_sla = state_sla(
            &crate::test_support::machine_snapshot::host_machine_id().into(),
            &assigned,
            &ConfigVersion::initial(),
            &health_report_with_alerts(vec![]),
            &slas::MachineSlaConfig::default(),
        );
        assert_eq!(assigned_sla.sla, Some(slas::ASSIGNED));
        assert!(assigned_sla.time_in_state_above_sla);

        // A newly requested check starts within its SLA.
        preparation.requested_at = chrono::Utc::now();
        let fresh = state_sla(
            &crate::test_support::machine_snapshot::host_machine_id().into(),
            &state,
            &ConfigVersion::initial(),
            &health_report_with_alerts(vec![]),
            &slas::MachineSlaConfig::default(),
        );
        assert!(!fresh.time_in_state_above_sla);
    }

    /// Pin populated persisted progress and the labels consumed outside Rust.
    /// Active workflow age has no SLA; restored terminal failure breaches
    /// immediately. Individual calls have their own deadlines.
    #[test]
    fn nic_firmware_state_serde_display_and_sla() {
        use carbide_libmlx_model::firmware::operation::{
            FirmwareOperation, FirmwareOperationPhase, FirmwareOperationState,
        };
        use carbide_libmlx_model::firmware::result::FirmwareFlashReport;

        use crate::machine::nic_firmware::{NicFirmwareDeliveryErrorCode, NicFirmwarePhase};

        let wire = serde_json::json!({
            "state": "nicfirmwareupdating",
            "operation": {
                "operation_id": "nic-workflow",
                "purpose": {"Baseline": {"continuation": "Ready"}},
                "targets": [{
                    "selector": {"BaseMac": "02:00:00:00:00:01"},
                    "pci_name": "0000:01:00.0",
                    "resolution": {
                        "scope": "Site", "profile_id": "baseline", "profile_version": "V1-T0",
                        "entry": {
                            "firmware": {"part_number": "test-card", "psid": "test-psid", "version": "1.2.3"},
                            "image": {"url": "https://firmware.example.test/image.bin", "sha256": "ab".repeat(32)},
                            "device_config": null, "approach": "Scout"
                        }
                    },
                    "original_lockdown": "Unlocked", "supervisor_instance_id": "helper-a",
                    "receipt": {
                        "operation_id": "nic-workflow", "state": "Running", "phase": "Burn",
                        "report": {"flashed": false, "reset": null, "verified_image": null,
                            "verified_version": null, "observed_version": null, "expected_version": "1.2.3"},
                        "diagnostic": null
                    },
                    "diagnostic": "supervisor unavailable", "delivery_error_code": "Unavailable"
                }],
                "options": {"verify_image": false, "verify_version": false, "activation": "HostReboot"},
                "phase": {"UpdatingFirmware": {"target_index": 0}},
                "lockdown": {"step": "Observe", "result": null}
            }
        });
        let mut operation = crate::test_support::nic_firmware::operation();
        operation.targets[0].resolution.profile_version = "V1-T0".parse().expect("fixture version");
        operation.phase = NicFirmwarePhase::UpdatingFirmware { target_index: 0 };
        operation.targets[0].supervisor_instance_id = Some("helper-a".into());
        operation.targets[0].receipt = Some(FirmwareOperation {
            operation_id: "nic-workflow".into(),
            state: FirmwareOperationState::Running,
            phase: Some(FirmwareOperationPhase::Burn),
            report: FirmwareFlashReport {
                expected_version: Some("1.2.3".into()),
                ..Default::default()
            },
            diagnostic: None,
        });
        operation.targets[0].diagnostic = Some("supervisor unavailable".into());
        operation.targets[0].delivery_error_code = Some(NicFirmwareDeliveryErrorCode::Unavailable);
        operation.validate().expect("reachable progress fixture");
        let mut failed_operation = operation.clone();
        let expected = ManagedHostState::NicFirmwareUpdating { operation };
        let parsed: ManagedHostState =
            serde_json::from_value(wire.clone()).expect("decode frozen state");
        assert_eq!(parsed, expected);
        assert_eq!(
            serde_json::to_value(&parsed).expect("encode frozen state"),
            wire
        );
        assert_eq!(parsed.to_string(), "NicFirmwareUpdating/UpdatingFirmware");
        let dpu_id =
            MachineId::from_str("fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng")
                .expect("fixture DPU ID")
                .try_into()
                .expect("DPU machine type");
        assert_eq!(
            parsed.dpu_state_string(&dpu_id),
            "NicFirmwareUpdating/UpdatingFirmware"
        );

        // Go consumes this exact terminal substate after safe restoration.
        let failed_receipt = failed_operation.targets[0]
            .receipt
            .as_mut()
            .expect("receipt");
        failed_receipt.state = FirmwareOperationState::Failed;
        failed_receipt.phase = Some(FirmwareOperationPhase::Inspect);
        failed_operation.targets[0].delivery_error_code = None;
        failed_operation.phase = NicFirmwarePhase::Failed {
            reason: "inspection failed".into(),
        };
        failed_operation
            .validate()
            .expect("reachable safe failure fixture");
        let failed = ManagedHostState::NicFirmwareUpdating {
            operation: failed_operation,
        };
        assert_eq!(failed.to_string(), "NicFirmwareUpdating/Failed");
        assert_eq!(
            failed.dpu_state_string(&dpu_id),
            "NicFirmwareUpdating/Failed"
        );

        let machine_id = "fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng"
            .parse()
            .expect("fixture host ID");
        check_values(
            [
                Check {
                    scenario: "active firmware work has no state SLA",
                    input: &parsed,
                    expect: (None, false),
                },
                Check {
                    scenario: "restored terminal firmware failure breaches the SLA",
                    input: &failed,
                    expect: (Some(std::time::Duration::ZERO), true),
                },
            ],
            |state| {
                let sla = state_sla(
                    &machine_id,
                    state,
                    &ConfigVersion::new(0),
                    &health_report_with_alerts(vec![]),
                    &slas::MachineSlaConfig::default(),
                );
                (sla.sla, sla.time_in_state_above_sla)
            },
        );
    }

    /// Build a mock `MachineInterfaceSnapshot` with the fields
    /// `pick_boot_interface_mac` actually inspects (MAC, primary flag,
    /// segment type) set, and everything else left at the mock default.
    fn build_mock_interface(
        mac: &str,
        primary: bool,
        segment_type: Option<NetworkSegmentType>,
    ) -> MachineInterfaceSnapshot {
        MachineInterfaceSnapshot {
            primary_interface: primary,
            network_segment_type: segment_type,
            ..MachineInterfaceSnapshot::mock_with_mac(mac.parse().unwrap())
        }
    }

    // Whichever interface is flagged `primary_interface` wins, regardless
    // of MAC ordering or segment type of the other interfaces. This covers
    // both paths that can set the flag, whether it be site-explorer w/ DPU
    // ingestion, or operator-driven `ExpectedInterface.primary` for zero-DPU
    // hosts.
    #[test]
    fn pick_boot_interface_mac_returns_primary_interface_when_set() {
        let primary_mac = "10:00:00:00:00:01";
        let other_mac = "05:00:00:00:00:01"; // numerically lower but not primary
        let interfaces = vec![
            build_mock_interface(other_mac, false, Some(NetworkSegmentType::HostInband)),
            build_mock_interface(primary_mac, true, Some(NetworkSegmentType::Admin)),
        ];

        assert_eq!(
            pick_boot_interface_mac(&interfaces),
            Some(primary_mac.parse().unwrap())
        );
    }

    // This is our zero DPU fallback case -- no interface is flagged primary,
    // so pick the lowest-MAC non-underlay interface. Verifies (a) the underlay
    // BMC interface is excluded, and (b) ordering is deterministic across
    // multiple non-underlay candidates.
    #[test]
    fn pick_boot_interface_mac_falls_back_to_lowest_non_underlay_mac_when_no_primary() {
        let bmc_mac = "01:00:00:00:00:01"; // numerically lowest, but BMC!
        let onboard_mac_lo = "10:00:00:00:00:01";
        let onboard_mac_hi = "20:00:00:00:00:01";
        let interfaces = vec![
            build_mock_interface(bmc_mac, false, Some(NetworkSegmentType::Underlay)),
            build_mock_interface(onboard_mac_hi, false, Some(NetworkSegmentType::HostInband)),
            build_mock_interface(onboard_mac_lo, false, Some(NetworkSegmentType::HostInband)),
        ];

        assert_eq!(
            pick_boot_interface_mac(&interfaces),
            Some(onboard_mac_lo.parse().unwrap())
        );
    }

    // The default pick deliberately ignores the primary flag: it answers "what
    // would the automation choose if nothing were declared?", so a primary on a
    // higher MAC must not win here even though `pick_boot_interface` returns it.
    #[test]
    fn pick_default_boot_interface_ignores_the_primary_flag() {
        let primary_mac = "10:00:00:00:00:01";
        let lower_mac = "05:00:00:00:00:01";
        let interfaces = vec![
            build_mock_interface(lower_mac, false, Some(NetworkSegmentType::HostInband)),
            build_mock_interface(primary_mac, true, Some(NetworkSegmentType::Admin)),
        ];

        assert_eq!(
            pick_boot_interface(&interfaces).map(|i| i.mac_address),
            Some(primary_mac.parse().unwrap()),
            "the effective pick honors the primary flag"
        );
        assert_eq!(
            pick_default_boot_interface(&interfaces).map(|i| i.mac_address),
            Some(lower_mac.parse().unwrap()),
            "the default pick masks the primary flag and takes the lowest non-underlay MAC"
        );
    }

    // Underlay rows are never default-pick candidates, and an all-underlay set
    // yields no default at all.
    #[test]
    fn pick_default_boot_interface_excludes_underlay_rows() {
        let underlay_mac = "01:00:00:00:00:01";
        let interfaces = vec![build_mock_interface(
            underlay_mac,
            false,
            Some(NetworkSegmentType::Underlay),
        )];

        assert!(pick_default_boot_interface(&interfaces).is_none());
    }

    // boot_interface() derives the full pair from the SAME primary row that the
    // MAC selection uses, so the MAC and id can never name different interfaces.
    #[test]
    fn pick_boot_interface_pair_uses_primary_rows_mac_and_id() {
        let other = build_mock_interface(
            "05:00:00:00:00:01",
            false,
            Some(NetworkSegmentType::HostInband),
        );
        let primary = MachineInterfaceSnapshot {
            boot_interface_id: Some("NIC.Slot.7-1-1".to_string()),
            ..build_mock_interface("10:00:00:00:00:01", true, Some(NetworkSegmentType::Admin))
        };

        assert_eq!(
            pick_boot_interface_pair(&[other, primary]),
            Some(MachineBootInterface {
                mac_address: "10:00:00:00:00:01".parse().unwrap(),
                interface_id: "NIC.Slot.7-1-1".to_string(),
            })
        );
    }

    // When the primary row hasn't captured a Redfish interface id yet, there's no
    // complete pair -- callers fall back to the MAC alone.
    #[test]
    fn pick_boot_interface_pair_is_none_without_captured_id() {
        let primary =
            build_mock_interface("10:00:00:00:00:01", true, Some(NetworkSegmentType::Admin));
        assert_eq!(pick_boot_interface_pair(&[primary]), None);
    }

    /// Build a mock `PredictedMachineInterface` with the fields
    /// `pick_boot_prediction` inspects (MAC, primary flag, segment type).
    fn build_mock_prediction(
        mac: &str,
        primary: bool,
        segment_type: NetworkSegmentType,
    ) -> PredictedMachineInterface {
        PredictedMachineInterface {
            id: uuid::Uuid::nil(),
            machine_id: MachineId::from_str(
                "fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng",
            )
            .unwrap(),
            mac_address: mac.parse().unwrap(),
            expected_network_segment_type: segment_type,
            boot_interface_id: None,
            primary_interface: primary,
        }
    }

    // A declared-primary prediction wins outright, mirroring pick_boot_interface
    // -- regardless of how many other predictions there are.
    #[test]
    fn pick_boot_prediction_returns_the_declared_primary() {
        let predictions = vec![
            build_mock_prediction("05:00:00:00:00:01", false, NetworkSegmentType::HostInband),
            build_mock_prediction("10:00:00:00:00:01", true, NetworkSegmentType::HostInband),
            build_mock_prediction("20:00:00:00:00:01", false, NetworkSegmentType::HostInband),
        ];
        assert_eq!(
            pick_boot_prediction(&predictions).map(|p| p.mac_address),
            Some("10:00:00:00:00:01".parse().unwrap())
        );
    }

    // With no declared primary, a sole non-underlay prediction is unambiguous.
    #[test]
    fn pick_boot_prediction_returns_the_sole_non_underlay_prediction() {
        let predictions = vec![
            build_mock_prediction("01:00:00:00:00:01", false, NetworkSegmentType::Underlay),
            build_mock_prediction("10:00:00:00:00:01", false, NetworkSegmentType::HostInband),
        ];
        assert_eq!(
            pick_boot_prediction(&predictions).map(|p| p.mac_address),
            Some("10:00:00:00:00:01".parse().unwrap())
        );
    }

    // Several non-underlay predictions and none declared primary: the boot NIC
    // is unknowable, so refuse to guess rather than program boot order against
    // whichever sorts first (the Gigawatt SuperNIC safety case).
    #[test]
    fn pick_boot_prediction_refuses_multiple_non_primary_predictions() {
        let predictions = vec![
            build_mock_prediction("10:00:00:00:00:01", false, NetworkSegmentType::HostInband),
            build_mock_prediction("20:00:00:00:00:01", false, NetworkSegmentType::HostInband),
        ];
        assert!(pick_boot_prediction(&predictions).is_none());
    }

    // Underlay predictions are never a boot candidate on their own.
    #[test]
    fn pick_boot_prediction_ignores_underlay_only_predictions() {
        let predictions = vec![build_mock_prediction(
            "01:00:00:00:00:01",
            false,
            NetworkSegmentType::Underlay,
        )];
        assert!(pick_boot_prediction(&predictions).is_none());
    }

    // Check the case  where only the BMC has been discovered so far (which
    // is common during early ingestion). In this case, there's no valid boot MAC
    // yet; callers fall back to the `::NoDpu` handling downstream.
    #[test]
    fn pick_boot_interface_mac_returns_none_when_only_underlay_interfaces() {
        let bmc_mac = "01:00:00:00:00:01";
        let interfaces = vec![build_mock_interface(
            bmc_mac,
            false,
            Some(NetworkSegmentType::Underlay),
        )];

        assert_eq!(pick_boot_interface_mac(&interfaces), None);
    }

    #[test]
    fn host_profile_defaults_to_lockdown_enabled() {
        let profile = HostProfile::default();
        assert!(!profile.disable_lockdown);
    }

    // A `HostProfile` serializes to the expected JSON and deserializes back to an
    // equal value. We yield the (serialized json, round-tripped profile) pair so
    // the exact serialized form and the round-trip equality are both asserted.
    #[test]
    fn host_profile_serde_round_trip() {
        scenarios!(
            run = |profile| {
                let json = serde_json::to_string(&profile).map_err(drop)?;
                let back: HostProfile = serde_json::from_str(&json).map_err(drop)?;
                Ok::<_, ()>((json, back))
            };
            "lockdown disabled (true)" {
                HostProfile {
                    disable_lockdown: true,
                    retain_hbn_config_on_boot: false,
                } => Yields((
                    r#"{"disable_lockdown":true,"retain_hbn_config_on_boot":false}"#.to_string(),
                    HostProfile {
                        disable_lockdown: true,
                        retain_hbn_config_on_boot: false,
                    },
                )),
            }

            "lockdown enabled (false)" {
                HostProfile {
                    disable_lockdown: false,
                    retain_hbn_config_on_boot: false,
                } => Yields((
                    r#"{"disable_lockdown":false,"retain_hbn_config_on_boot":false}"#.to_string(),
                    HostProfile {
                        disable_lockdown: false,
                        retain_hbn_config_on_boot: false,
                    },
                )),
            }

            "retain-hbn-config-on-boot designated (true)" {
                HostProfile {
                    disable_lockdown: false,
                    retain_hbn_config_on_boot: true,
                } => Yields((
                    r#"{"disable_lockdown":false,"retain_hbn_config_on_boot":true}"#.to_string(),
                    HostProfile {
                        disable_lockdown: false,
                        retain_hbn_config_on_boot: true,
                    },
                )),
            }
        );
    }

    #[test]
    fn host_profile_deserializes_from_db_default() {
        let db_default = r#"{"disable_lockdown": false}"#;
        let profile: HostProfile = serde_json::from_str(db_default).unwrap();
        assert!(!profile.disable_lockdown);
        assert!(!profile.retain_hbn_config_on_boot);
    }

    #[test]
    fn host_profile_default_used_when_parent_field_missing() {
        assert_eq!(
            HostProfile::default(),
            HostProfile {
                disable_lockdown: false,
                retain_hbn_config_on_boot: false,
            }
        );
    }

    #[test]
    fn host_profile_from_expected_none_uses_defaults() {
        let profile = HostProfile::from_expected_machine(None);
        assert_eq!(profile, HostProfile::default());
    }

    #[test]
    fn host_profile_from_expected_empty_profile_uses_defaults() {
        let data = ExpectedMachineData::default();
        let profile = HostProfile::from_expected_machine(Some(&data));
        assert!(!profile.disable_lockdown);
    }

    #[test]
    fn host_profile_from_expected_resolves_disable_lockdown() {
        let mut data = ExpectedMachineData::default();

        data.host_lifecycle_profile.disable_lockdown = Some(true);
        assert!(HostProfile::from_expected_machine(Some(&data)).disable_lockdown);

        data.host_lifecycle_profile.disable_lockdown = Some(false);
        assert!(!HostProfile::from_expected_machine(Some(&data)).disable_lockdown);
    }

    #[test]
    fn host_profile_from_expected_resolves_retain_hbn_config_on_boot() {
        let mut data = ExpectedMachineData::default();

        data.host_lifecycle_profile.retain_hbn_config_on_boot = Some(true);
        assert!(HostProfile::from_expected_machine(Some(&data)).retain_hbn_config_on_boot);

        data.host_lifecycle_profile.retain_hbn_config_on_boot = Some(false);
        assert!(!HostProfile::from_expected_machine(Some(&data)).retain_hbn_config_on_boot);
    }

    #[test]
    fn failure_details_preserve_lifecycle_labels() {
        let machine_id =
            MachineId::from_str("fm100ds7blqjsadm2uuh3qqbf1h7k8pmf47um6v9uckrg7l03po8mhqgvng")
                .unwrap();

        // Detailed errors can expand without changing the labels used to identify states.
        value_scenarios!(
            run = |cause| {
                let details = FailureDetails {
                    cause,
                    failed_at: Utc::now(),
                    source: FailureSource::StateMachine,
                };
                let description = details.to_string();
                let state = ManagedHostState::Failed {
                    details,
                    machine_id,
                    retry_count: 1,
                };
                (description, state.to_string())
            };
            "DPF keeps its existing detailed state label" {
                FailureCause::DpfProvisioning { err: "provisioning failed".into() } => (
                    "StateMachine/DpfProvisioning provisioning failed".to_string(),
                    "Failed/DpfProvisioning provisioning failed".to_string(),
                ),
            }
            "SPDM details include the explanation while its state label stays short" {
                FailureCause::SpdmAttestationFailed { err: "NRAS measurement mismatch".into() } => (
                    "StateMachine/SpdmAttestationFailed: NRAS measurement mismatch".to_string(),
                    "Failed/SpdmAttestationFailed".to_string(),
                ),
            }
            "other failures keep their existing formatting" {
                FailureCause::Discovery { err: "discovery failed".into() } => (
                    "StateMachine/Discovery".to_string(),
                    "Failed/Discovery".to_string(),
                ),
            }
        );
    }
}
