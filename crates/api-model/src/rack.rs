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
use std::collections::HashMap;
use std::fmt::Display;

use carbide_uuid::machine::HostMachineId;
use carbide_uuid::power_shelf::PowerShelfId;
use carbide_uuid::rack::{RackGroupId, RackId, RackProfileId};
use carbide_uuid::switch::SwitchId;
use chrono::{DateTime, Utc};
use config_version::{ConfigVersion, Versioned};
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, Row};

use crate::StateSla;
use crate::component_manager::PowerAction;
use crate::controller_outcome::PersistentStateHandlerOutcome;
use crate::health::HealthReportSources;
use crate::metadata::Metadata;

// Well-known label keys!
//
// For rack chassis and location, there are currently a few labels that we
// are passing through from the NICo REST API into NICo. These labels get
// used by orchestration systems and tooling who want to work on, and have
// awareness of, racks based on their physical location.
//
// At the time of this writing, these are all new and optional, but it made
// the most sense to put them in as labels due to their optional and flexible
// nature as we smooth things out. In the interim, it seemed to make sense
// to at least have some "well known" defs for now, which may very well
// change over time.
//
// These labels apply to both ExpectedRack AND Rack metadata labels, which
// are applied from Expected -> Managed at promition time.
//
// First, rack chassis info labels, which physically identifies the rack
// hardware itself.
pub const LABEL_CHASSIS_MANUFACTURER: &str = "chassis.manufacturer";
pub const LABEL_CHASSIS_SERIAL_NUMBER: &str = "chassis.serial-number";
pub const LABEL_CHASSIS_MODEL: &str = "chassis.model";

// Next, rack location info labels, which identifies where the rack
// physically lives.
pub const LABEL_LOCATION_REGION: &str = "location.region";
pub const LABEL_LOCATION_DATACENTER: &str = "location.datacenter";
pub const LABEL_LOCATION_ROOM: &str = "location.room";
pub const LABEL_LOCATION_POSITION: &str = "location.position";

/// A managed rack and its persisted controller state.
#[derive(Debug, Clone)]
pub struct Rack {
    pub id: RackId,
    pub rack_profile_id: Option<RackProfileId>,
    /// External group identity copied from the expected rack at discovery.
    pub rack_group_id: Option<RackGroupId>,
    pub config: RackConfig,
    pub controller_state: Versioned<RackState>,
    pub controller_state_outcome: Option<PersistentStateHandlerOutcome>,
    pub firmware_upgrade_job: Option<FirmwareUpgradeJob>,
    pub nvos_update_job: Option<NvosUpdateJob>,
    pub health_reports: HealthReportSources,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    pub deleted: Option<DateTime<Utc>>,
    pub metadata: Metadata,
    pub version: ConfigVersion,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FirmwareUpgradeJob {
    pub job_id: Option<String>,
    #[serde(default)]
    pub firmware_id: Option<String>,
    pub status: Option<FirmwareProgressState>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Supplemental ingestion firmware started after all rack maintenance finished.
    /// Resume Completed instead of repeating NVOS, rack reboots, and NMX setup.
    #[serde(default)]
    pub return_to_completed: bool,
    #[serde(default)]
    pub batch_job_ids: Vec<String>,
    #[serde(default)]
    pub machines: Vec<FirmwareUpgradeDeviceStatus>,
    #[serde(default)]
    pub switches: Vec<FirmwareUpgradeDeviceStatus>,
    #[serde(default)]
    pub power_shelves: Vec<FirmwareUpgradeDeviceStatus>,
    /// Shelves admitted to this automatic ingestion cycle's controller requests.
    /// Separate from RMS handles because the backend may not return shelf jobs.
    /// Missing on predecessor jobs; polling recovers membership from rack-owned requests.
    #[serde(default)]
    pub ingestion_power_shelf_ids: Option<Vec<PowerShelfId>>,
}

impl FirmwareUpgradeJob {
    pub fn all_devices(&self) -> impl Iterator<Item = &FirmwareUpgradeDeviceStatus> {
        self.machines
            .iter()
            .chain(self.switches.iter())
            .chain(self.power_shelves.iter())
    }

    pub fn all_devices_mut(&mut self) -> impl Iterator<Item = &mut FirmwareUpgradeDeviceStatus> {
        self.machines
            .iter_mut()
            .chain(self.switches.iter_mut())
            .chain(self.power_shelves.iter_mut())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NvosUpdateJob {
    /// On-demand selection retained after maintenance scope cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RackNvosUpdateRequest>,
    pub job_id: Option<String>,
    pub firmware_id: String,
    pub image_filename: String,
    pub local_file_path: String,
    pub version: Option<String>,
    pub status: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub switches: Vec<NvosUpdateSwitchStatus>,
}

/// Request facts needed to interpret the retained NVOS job after scope cleanup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RackNvosUpdateRequest {
    /// Stable public target for this request, independent of later rack jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
    /// Server acceptance boundary for excluding predecessor device results.
    pub requested_at: DateTime<Utc>,
    /// Switches submitted for NVOS, or selected for a pre-dispatch skip/failure.
    pub switch_ids: Vec<SwitchId>,
    /// This cycle has hardware firmware results to aggregate with NVOS.
    pub firmware: bool,
    /// The controller deliberately skipped NVOS without submitting a backend job.
    pub skipped: bool,
    /// Terminal controller failure, including pre-job and password recovery errors.
    pub failure: Option<String>,
}

impl NvosUpdateJob {
    pub fn all_switches(&self) -> impl Iterator<Item = &NvosUpdateSwitchStatus> {
        self.switches.iter()
    }

    pub fn all_switches_mut(&mut self) -> impl Iterator<Item = &mut NvosUpdateSwitchStatus> {
        self.switches.iter_mut()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedNvosArtifact {
    pub firmware_id: String,
    pub image_filename: String,
    pub local_file_path: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NvosUpdateSwitchStatus {
    #[serde(default)]
    pub node_id: String,
    pub mac: String,
    pub bmc_ip: String,
    pub nvos_ip: String,
    pub status: String,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,

    /// Desired-password recovery after the image operation.
    #[serde(default)]
    pub password_update: NvosPasswordUpdateState,
}

/// Persisted desired-password recovery state for one switch in an NVOS update.
///
/// The state starts at [`Self::NotStarted`], advances to [`Self::InProgress`]
/// after the backend accepts a recovery job, and reaches [`Self::Completed`]
/// after the backend confirms the desired password, or [`Self::Failed`] when
/// recovery cannot succeed. An unresolved job returns the state to
/// [`Self::NotStarted`] so the same credentials can be resubmitted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum NvosPasswordUpdateState {
    /// No password recovery job has been submitted.
    #[default]
    NotStarted,

    /// The backend accepted a password recovery job that has not completed.
    InProgress {
        /// Backend-owned job ID used to poll the recovery operation.
        job_id: String,
    },

    /// RMS confirmed the desired password.
    Completed,

    /// Recovery cannot succeed for this switch; it is not retried.
    Failed {
        /// Backend job that reported the failure; None when recovery could not
        /// be submitted.
        job_id: Option<String>,
        /// Why recovery failed.
        cause: String,
    },
}

impl NvosPasswordUpdateState {
    /// Whether recovery has finished, successfully or not.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed { .. })
    }
}

/// Per-device input passed to RMS when starting a firmware upgrade.
/// TODO to be replaced with RMS protobuf message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareUpgradeDeviceInfo {
    pub node_id: String,
    pub mac: String,
    pub bmc_ip: String,
    pub bmc_username: String,
    pub bmc_password: String,
    pub os_mac: Option<String>,
    pub os_ip: Option<String>,
    pub os_username: Option<String>,
    pub os_password: Option<String>,
    pub os_hostname: Option<String>,
}

/// Progress of a firmware upgrade, per device and for the job as a whole.
///
/// `Unknown` keeps a value written by an older revision from failing the whole
/// rack row: `FirmwareUpgradeJob` is persisted as `jsonb`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareProgressState {
    /// The backend accepted the upgrade but has not started it.
    Pending,

    /// The backend is applying the upgrade.
    InProgress,

    /// The upgrade completed successfully.
    Completed,

    /// The upgrade completed unsuccessfully.
    Failed,

    /// A state written by a newer producer that this revision does not recognize.
    #[serde(untagged)]
    Unknown(String),
}

impl FirmwareProgressState {
    /// Returns `true` once the upgrade has settled and will not advance again
    /// without a new request. `Unknown` is not terminal: an unrecognized value
    /// is treated as still in flight rather than silently completed.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

/// Per-device status tracked inside `FirmwareUpgradeJob`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareUpgradeDeviceStatus {
    #[serde(default)]
    pub node_id: String,
    pub mac: String,
    pub bmc_ip: String,
    pub status: FirmwareProgressState,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub parent_job_id: Option<String>,
    #[serde(default)]
    pub error_message: Option<String>,
}

/// Per-device firmware upgrade status set by the rack state machine during a
/// rack-level firmware upgrade. Used on both machines and switches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RackFirmwareUpgradeStatus {
    pub task_id: String,
    pub status: RackFirmwareUpgradeState,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
}

impl RackFirmwareUpgradeStatus {
    /// Returns true if the firmware upgrade is still in progress
    /// (i.e. `ended_at` has not been set yet).
    pub fn is_in_progress(&self) -> bool {
        self.ended_at.is_none()
    }

    /// Returns true if the firmware upgrade finished successfully or failed.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            RackFirmwareUpgradeState::Completed | RackFirmwareUpgradeState::Failed { .. }
        )
    }

    /// Returns true when this status belongs to the active rack-upgrade cycle.
    pub fn is_current_for(&self, requested_at: DateTime<Utc>) -> bool {
        self.ended_at.is_some_and(|ts| ts >= requested_at)
            || self.started_at.is_some_and(|ts| ts >= requested_at)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RackFirmwareUpgradeState {
    Started,
    InProgress,
    Completed,
    Failed { cause: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchNvosUpdateStatus {
    pub task_id: String,
    pub firmware_id: String,
    pub image_filename: String,
    pub status: SwitchNvosUpdateState,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
}

impl SwitchNvosUpdateStatus {
    pub fn is_in_progress(&self) -> bool {
        self.ended_at.is_none()
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            SwitchNvosUpdateState::Completed | SwitchNvosUpdateState::Failed { .. }
        )
    }

    pub fn is_current_for(&self, requested_at: DateTime<Utc>) -> bool {
        self.ended_at.is_some_and(|ts| ts >= requested_at)
            || self.started_at.is_some_and(|ts| ts >= requested_at)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SwitchNvosUpdateState {
    Started,
    InProgress,
    Completed,
    Failed { cause: String },
}

#[derive(Clone, Debug, Default)]
pub struct RackSearchFilter {
    pub label: Option<crate::metadata::LabelFilter>,
    pub deleted: crate::DeletedFilter,
}

pub fn derive_rack_aggregate_health(sources: &HealthReportSources) -> health_report::HealthReport {
    if let Some(replace) = &sources.replace {
        return replace.clone();
    }
    let mut output = health_report::HealthReport::empty("rack-aggregate-health".to_string());
    for report in sources.merges.values() {
        if report.source == health_report::HealthReport::RACK_FIRMWARE_SOURCE {
            output.merge(&summarize_firmware_mismatches(report));
        } else {
            output.merge(report);
        }
    }
    output.observed_at = Some(chrono::Utc::now());
    output
}

/// Summarizes component evidence without changing its persisted recovery state.
/// The timestamp is the earliest outstanding mismatch; the target is the rack.
fn summarize_firmware_mismatches(
    report: &health_report::HealthReport,
) -> health_report::HealthReport {
    let probe_id = health_report::HealthProbeId::rack_firmware_mismatch();
    let mut mismatches = report
        .alerts
        .iter()
        .filter(|alert| alert.id == probe_id)
        .collect::<Vec<_>>();
    if mismatches.is_empty() {
        return report.clone();
    }
    mismatches.sort_by(|first, second| first.target.cmp(&second.target));
    let summary = health_report::HealthProbeAlert {
        id: probe_id.clone(),
        target: None,
        in_alert_since: mismatches
            .iter()
            .filter_map(|alert| alert.in_alert_since)
            .min(),
        message: format!(
            "Firmware version mismatch in {} rack component(s):\n{}",
            mismatches.len(),
            mismatches
                .iter()
                .map(|alert| alert.message.as_str())
                .join("\n"),
        ),
        tenant_message: None,
        classifications: mismatches
            .iter()
            .flat_map(|alert| alert.classifications.iter().cloned())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect(),
    };
    let mut report = report.clone();
    report.alerts.retain(|alert| alert.id != probe_id);
    report.alerts.push(summary);
    report
}

/// SQL `NULL` maps to `None` for `controller_state_outcome`,
/// `firmware_upgrade_job`, and `nvos_update_job`, and to empty `health_reports`.
/// Only `controller_state_outcome` also accepts exactly `{}` as `None` for legacy
/// rows. JSON values incompatible with the field's model, including JSON `null`,
/// return [`sqlx::Error::ColumnDecode`] with the column and deserialization error.
impl<'r> FromRow<'r, PgRow> for Rack {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let config: sqlx::types::Json<RackConfig> = row.try_get("config")?;
        let controller_state: sqlx::types::Json<RackState> = row.try_get("controller_state")?;
        let controller_state_outcome: Option<sqlx::types::Json<serde_json::Value>> =
            row.try_get("controller_state_outcome")?;
        let controller_state_outcome = match controller_state_outcome {
            None => None,
            // Older `create_with_group` writers store `{}` without an `outcome`
            // tag. Keep this exception while those writers can run or stored
            // `{}` rows remain.
            Some(sqlx::types::Json(serde_json::Value::Object(object))) if object.is_empty() => None,
            Some(sqlx::types::Json(value)) => Some(serde_json::from_value(value).map_err(
                |source| sqlx::Error::ColumnDecode {
                    index: "\"controller_state_outcome\"".to_string(),
                    source: Box::new(source),
                },
            )?),
        };
        let health_reports: HealthReportSources = row
            .try_get::<Option<sqlx::types::Json<HealthReportSources>>, _>("health_reports")?
            .map(|j| j.0)
            .unwrap_or_default();
        let labels: sqlx::types::Json<HashMap<String, String>> = row.try_get("labels")?;
        let metadata = Metadata {
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            labels: labels.0,
        };
        let firmware_upgrade_job: Option<FirmwareUpgradeJob> = row
            .try_get::<Option<sqlx::types::Json<FirmwareUpgradeJob>>, _>("firmware_upgrade_job")?
            .map(|j| j.0);
        let nvos_update_job: Option<NvosUpdateJob> = row
            .try_get::<Option<sqlx::types::Json<NvosUpdateJob>>, _>("nvos_update_job")?
            .map(|j| j.0);
        Ok(Rack {
            id: row.try_get("id")?,
            rack_profile_id: row.try_get("rack_profile_id")?,
            rack_group_id: row.try_get("rack_group_id")?,
            config: config.0,
            controller_state: Versioned {
                value: controller_state.0,
                version: row.try_get("controller_state_version")?,
            },
            controller_state_outcome,
            firmware_upgrade_job,
            nvos_update_job,
            health_reports,
            created: row.try_get("created")?,
            updated: row.try_get("updated")?,
            deleted: row.try_get("deleted")?,
            metadata,
            version: row.try_get("version")?,
        })
    }
}

// ============================================================================
// RACK STATES
// ============================================================================

/// Determines how a rack can leave [`RackState::Error`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RackErrorRecoveryPolicy {
    /// The rack returns to Ready when no switch or power shelf is in Error
    /// and no machine is Failed.
    /// Also applies when a persisted Error state has no recovery metadata.
    #[default]
    ComponentsReady,

    /// Retired: rack maintenance now runs on the NVLink Domain. A rack
    /// persisted with this policy recovers as [`Self::ComponentsReady`].
    MaintenanceRequestRequired,
}

/// State of a Rack as tracked by the controller.
///
/// The rack controller only counts discovered devices, checks them against
/// the rack profile, and raises alerts. Firmware, NVOS, power reset and NMX
/// configuration run on the rack's NVLink Domain. Rack validation is retired.
///
/// ## State Flow
///
/// ```text
/// Created -> Discovering -> Ready
///                             |  ^
///                             v  |
///                            Error
/// ```
///
/// `Maintenance` and `Validating` are retired and stay only so persisted
/// racks decode. A rack persisted in either state returns to Ready on its next
/// controller iteration; Ready does not mean validation ran.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RackState {
    /// Rack has been created in Carbide.
    /// Created when ExpectedMachine/Switch/PS references this rack.
    #[default]
    #[serde(alias = "expected", alias = "unknown")]
    Created,

    /// Discovery waits for the rack profile's minimum number of ready switches.
    /// Compute tray and power shelf counts and readiness do not gate this state.
    Discovering,

    /// Retired validation phase, kept so persisted racks decode. A rack in
    /// this state moves to Ready without running validation.
    #[serde(alias = "validation")]
    Validating {
        #[serde(alias = "rack_validation")]
        validating_state: RackValidationState,
    },

    /// Rack has its expected devices and no current failure.
    Ready,

    /// Retired maintenance phase, kept so persisted racks decode. Maintenance
    /// runs on the rack's NVLink Domain; a rack in this state moves to Ready.
    Maintenance {
        #[serde(alias = "rack_maintenance")]
        maintenance_state: RackMaintenanceState,
    },

    /// There is error in the Rack; Rack can not be used if it's in error.
    Error {
        /// Current terminal component failures, or the maintenance failure that
        /// requires a new request before the rack can recover.
        cause: String,

        /// Certificate diagnostics, absent for older rows and unrelated errors.
        /// Exposed in lifecycle state and state history without a separate job API.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        certificate_failure: Option<crate::component_manager::SwitchCertificateFailure>,

        /// Policy controlling when the rack may leave Error.
        #[serde(default)]
        recovery_policy: RackErrorRecoveryPolicy,
    },

    /// Rack is in the process of deleting.
    Deleting,
}

/// Sub-states of maintenance, run by an NVLink Domain.
///
/// ## Sub-state Flow
///
/// ```text
/// FirmwareUpgrade -> NVOSUpdate -> [PowerSequence(PowerReset)]
///   -> ConfigureNmxCluster -> Completed -> Ready
/// ```
/// Ingestion resets compute hosts only after an actual NVOS update succeeds.
/// On-demand maintenance resets only for an explicit PowerSequence activity,
/// before NMX-C configuration. Submitted batches finish regardless of scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RackMaintenanceState {
    FirmwareUpgrade {
        rack_firmware_upgrade: FirmwareUpgradeState,
    },
    NVOSUpdate {
        nvos_update: NvosUpdateState,
    },
    ConfigureNmxCluster {
        configure_nmx_cluster: ConfigureNmxClusterState,
    },
    PowerSequence {
        rack_power: RackPowerState,
        /// Hosts claimed by PowerReset. None means no batch has been submitted;
        /// Some (including an empty list) resumes an already submitted batch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restart_machine_ids: Option<Vec<HostMachineId>>,
    },
    Completed,
}

impl Display for RackMaintenanceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RackMaintenanceState::FirmwareUpgrade {
                rack_firmware_upgrade,
            } => {
                write!(f, "FirmwareUpgrade({})", rack_firmware_upgrade)
            }
            RackMaintenanceState::NVOSUpdate { nvos_update } => {
                write!(f, "NVOSUpdate({})", nvos_update)
            }
            RackMaintenanceState::ConfigureNmxCluster {
                configure_nmx_cluster,
            } => {
                write!(f, "ConfigureNmxCluster({})", configure_nmx_cluster)
            }
            RackMaintenanceState::PowerSequence { rack_power, .. } => {
                write!(f, "PowerSequence({})", rack_power)
            }
            RackMaintenanceState::Completed => write!(f, "Completed"),
        }
    }
}

/// Sub-states of `RackMaintenanceState::ConfigureNmxCluster`.
///
/// Configuration rotates switch-local certificates before submitting the asynchronous
/// RMS ScaleUpFabricManager workflow. `WaitForSwitchCertificateJob`,
/// `WaitForScaleUpFabricManagerJob`, and the optional telemetry-only
/// `WaitForPrimarySwitchCertificateJob` persist each asynchronous phase across
/// controller restarts. `Start` validates prerequisites and submits certificates;
/// it does not request compute-host resets.
///
/// `ConfigureCertificates`, `DisableScaleUpFabricState`,
/// `ConfigureScaleUpFabricManager`, and `WaitForFabricStatus` name sub-states of
/// a workflow this version does not run. A `controller_state` row can still
/// hold one, so they are decoded to keep that row from failing the batch queries
/// that load every rack. Maintenance cannot resume from them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigureNmxClusterState {
    /// Checks prerequisites and submits the switch-certificate batch.
    Start,

    /// Waits for the RMS switch-certificate batch to complete.
    WaitForSwitchCertificateJob {
        /// Parent RMS job identifier returned by batch certificate configuration.
        job_id: String,
    },

    WaitForScaleUpFabricManagerJob {
        /// RMS job identifier returned by submission.
        job_id: String,
    },

    /// Waits for the configured primary nmx-telemetry binding to complete.
    WaitForPrimarySwitchCertificateJob {
        /// Parent RMS job identifier returned by certificate configuration.
        job_id: String,
    },

    /// Retired sub-state. The braces make this a struct variant, which absorbs
    /// the payload the retired workflow wrote; a unit variant would reject it.
    ConfigureCertificates {},

    /// Retired sub-state.
    DisableScaleUpFabricState,

    /// Retired sub-state.
    ConfigureScaleUpFabricManager,

    /// Retired sub-state.
    WaitForFabricStatus,
}

impl Display for ConfigureNmxClusterState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigureNmxClusterState::Start => write!(f, "Start"),
            ConfigureNmxClusterState::WaitForSwitchCertificateJob { job_id } => {
                write!(f, "WaitForSwitchCertificateJob({job_id})")
            }
            ConfigureNmxClusterState::WaitForScaleUpFabricManagerJob { job_id } => {
                write!(f, "WaitForScaleUpFabricManagerJob({job_id})")
            }
            ConfigureNmxClusterState::WaitForPrimarySwitchCertificateJob { job_id } => {
                write!(f, "WaitForPrimarySwitchCertificateJob({job_id})")
            }
            ConfigureNmxClusterState::ConfigureCertificates {} => {
                write!(f, "ConfigureCertificates")
            }
            ConfigureNmxClusterState::DisableScaleUpFabricState => {
                write!(f, "DisableScaleUpFabricState")
            }
            ConfigureNmxClusterState::ConfigureScaleUpFabricManager => {
                write!(f, "ConfigureScaleUpFabricManager")
            }
            ConfigureNmxClusterState::WaitForFabricStatus => write!(f, "WaitForFabricStatus"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FirmwareUpgradeState {
    Start,
    WaitForComplete,
}

impl Display for FirmwareUpgradeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FirmwareUpgradeState::Start => write!(f, "Start"),
            FirmwareUpgradeState::WaitForComplete => write!(f, "WaitForComplete"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NvosUpdateState {
    Start,
    WaitForComplete,
}

impl Display for NvosUpdateState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NvosUpdateState::Start => write!(f, "Start"),
            NvosUpdateState::WaitForComplete => write!(f, "WaitForComplete"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RackPowerState {
    PoweringOn,
    PoweringOff,
    /// Submits graceful compute-host reboots, or waits for the saved batch.
    PowerReset,
}

impl Display for RackPowerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RackPowerState::PoweringOn => write!(f, "PoweringOn"),
            RackPowerState::PoweringOff => write!(f, "PoweringOff"),
            RackPowerState::PowerReset => write!(f, "PowerReset"),
        }
    }
}

/// Sub-states of rack validation.
///
/// The rack enters validation after maintenance completes (starting in
/// `Pending`). RVS drives transitions by writing instance metadata labels
/// that BMMC polls and aggregates into partition-level summaries.
///
/// All non-`Pending` substates carry the `run_id` of the active RVS run.
/// The run ID is set when the first `rv.run-id` label is observed on a
/// rack machine (the `Pending -> InProgress` transition); all subsequent
/// substates inherit it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RackValidationState {
    /// All nodes discovered and all machines have reached
    /// ManagedHostState::Ready. Waiting for RVS to begin partition
    /// validation.
    ///
    /// TODO[#416]: The responsibility of gating production instance allocation
    /// should live in the node/tray-level state machine, not the rack SM.
    /// The proposed mechanism is to force health overrides for each
    /// node that transitioning into READY state, essentially make
    /// nodes "unhealthy". This way no instance can be allocated
    /// for the tenant. RVS, however, will be able to force the
    /// instance via supplying "allow_unhealthy" flag while creating
    /// instances.
    Pending,

    /// At least one partition has started validation, but none have
    /// completed (neither passed nor failed yet).
    InProgress { run_id: String },

    /// At least one partition has passed validation, and no partitions
    /// have failed. Waiting for remaining partitions to complete.
    Partial { run_id: String },

    /// At least one partition has failed validation.
    /// Can recover to Partial if failed partitions are re-validated.
    FailedPartial { run_id: String },

    /// All partitions have passed validation successfully.
    /// Rack is ready to transition to the Ready state.
    Validated { run_id: String },

    /// All partitions have failed validation.
    /// Requires intervention before the rack can be used.
    Failed { run_id: String },
}

impl RackValidationState {
    /// Returns the active RVS run ID, or `None` for the `Pending` substate.
    pub fn run_id(&self) -> Option<&str> {
        match self {
            RackValidationState::InProgress { run_id }
            | RackValidationState::Partial { run_id }
            | RackValidationState::FailedPartial { run_id }
            | RackValidationState::Validated { run_id }
            | RackValidationState::Failed { run_id } => Some(run_id),
            RackValidationState::Pending => None,
        }
    }
}

impl Display for RackValidationState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RackValidationState::Pending => write!(f, "Pending"),
            RackValidationState::InProgress { .. } => write!(f, "InProgress"),
            RackValidationState::Partial { .. } => write!(f, "Partial"),
            RackValidationState::FailedPartial { .. } => write!(f, "FailedPartial"),
            RackValidationState::Validated { .. } => write!(f, "Validated"),
            RackValidationState::Failed { .. } => write!(f, "Failed"),
        }
    }
}

impl Display for RackState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RackState::Created => write!(f, "Created"),
            RackState::Discovering => write!(f, "Discovering"),
            RackState::Validating { validating_state } => {
                write!(f, "Validating({})", validating_state)
            }
            RackState::Ready => write!(f, "Ready"),
            RackState::Maintenance { maintenance_state } => {
                write!(f, "Maintenance({})", maintenance_state)
            }
            RackState::Error { cause, .. } => write!(f, "Error({})", cause),
            RackState::Deleting => write!(f, "Deleting"),
        }
    }
}

/// Individual maintenance activities that can be performed during on-demand
/// rack maintenance. When the activities list on [`MaintenanceScope`] is
/// empty, all non-power activities are performed. Compute resets require an
/// explicit [`MaintenanceActivity::PowerSequence`] selection.
///
/// Activity-specific configuration is carried inline on the variant
/// (e.g. `FirmwareUpgrade` holds the optional target firmware version).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaintenanceActivity {
    FirmwareUpgrade {
        /// SOT JSON for RMS ApplyFirmwareObject.
        /// `None` is only valid for implicit all-activity maintenance skips.
        #[serde(default)]
        firmware_version: Option<String>,
        /// Firmware components to update (e.g. "BMC", "CPLD", "BIOS").
        /// Empty means all components.
        #[serde(default)]
        components: Vec<String>,
        #[serde(default)]
        force_update: bool,
    },
    NvosUpdate {
        /// Ephemeral SOT JSON used with RMS ApplySwitchSystemImage.
        /// The access token is stored separately as a maintenance credential.
        config_json: String,
    },
    ConfigureNmxCluster,
    /// Explicitly requests compute-host resets before NMX-C configuration.
    /// Unlike other activities, an empty activities list does not request resets.
    PowerSequence,
    /// Per-device power control, dispatched by the rack state controller to
    /// the listed devices on its next tick. Framed out here for the component
    /// manager routing path; the rack state handler side is a follow-up.
    PowerControl {
        action: PowerAction,
    },
}

impl MaintenanceActivity {
    /// Returns `true` if two activities are the same kind, ignoring
    /// any per-activity configuration (e.g. firmware version).
    pub fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

impl std::fmt::Display for MaintenanceActivity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MaintenanceActivity::FirmwareUpgrade { .. } => write!(f, "FirmwareUpgrade"),
            MaintenanceActivity::NvosUpdate { .. } => write!(f, "NvosUpdate"),
            MaintenanceActivity::ConfigureNmxCluster => write!(f, "ConfigureNmxCluster"),
            MaintenanceActivity::PowerSequence => write!(f, "PowerSequence"),
            MaintenanceActivity::PowerControl { .. } => write!(f, "PowerControl"),
        }
    }
}

/// Specifies which devices in the rack should be included in an on-demand
/// maintenance cycle. When all three device-id lists are empty, the full rack
/// is maintained.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct MaintenanceScope {
    /// Durable CM action reference, absent for legacy work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub machine_ids: Vec<HostMachineId>,
    #[serde(default)]
    pub switch_ids: Vec<SwitchId>,
    #[serde(default)]
    pub power_shelf_ids: Vec<PowerShelfId>,
    /// Activities to perform. Empty selects all non-power activities; compute
    /// resets require an explicit PowerSequence entry for on-demand maintenance.
    #[serde(default)]
    pub activities: Vec<MaintenanceActivity>,
    /// When this request was accepted, stamped by the server rather than
    /// supplied by the caller. It marks the boundary of the current maintenance
    /// cycle, so a persisted per-device status can be tested against it to tell
    /// this request's result from a leftover of the previous one.
    #[serde(default)]
    pub requested_at: Option<DateTime<Utc>>,
    /// Racks the selected devices belong to, stamped by the server on
    /// acceptance. A scope that is not full-rack applies only to these racks
    /// of its NVLink Domain. Requests persisted with the earlier single
    /// `requested_rack_id` key are read as one rack.
    #[serde(
        default,
        alias = "requested_rack_id",
        deserialize_with = "deserialize_requested_rack_ids",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub requested_rack_ids: Vec<RackId>,
}

fn deserialize_requested_rack_ids<'de, D>(deserializer: D) -> Result<Vec<RackId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(RackId),
        Many(Vec<RackId>),
    }

    Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(OneOrMany::One(rack_id)) => vec![rack_id],
        Some(OneOrMany::Many(rack_ids)) => rack_ids,
    })
}

impl MaintenanceScope {
    /// Returns `true` when no specific devices were selected, meaning the
    /// maintenance applies to every device in the rack.
    pub fn is_full_rack(&self) -> bool {
        self.machine_ids.is_empty() && self.switch_ids.is_empty() && self.power_shelf_ids.is_empty()
    }

    /// Whether this request applies to `rack_id`: a full-rack request covers
    /// every rack of the Domain, any other covers only the racks its devices
    /// belong to.
    pub fn applies_to_rack(&self, rack_id: &RackId) -> bool {
        self.is_full_rack() || self.requested_rack_ids.contains(rack_id)
    }

    /// Selects an activity; PowerSequence requires explicit membership even
    /// when the empty list selects every other activity.
    pub fn should_run(&self, activity: &MaintenanceActivity) -> bool {
        self.activities.iter().any(|a| a.same_kind(activity))
            || (self.activities.is_empty()
                && !matches!(activity, MaintenanceActivity::PowerSequence))
    }

    /// Returns `true` when `other` selects the same devices and activities as
    /// this scope, used to tell a resubmission of the pending request
    /// (`AlreadyPending`) from a different one arriving while it is still in
    /// flight (`Busy`).
    ///
    /// This deliberately ignores [`Self::requested_at`] and
    /// [`Self::requested_rack_ids`]. They are stamped on acceptance, so the
    /// pending scope always carries them and an incoming scope never does;
    /// comparing them would make every resubmission look like a different
    /// request and turn an idempotent retry into a spurious `Busy`.
    pub fn same_request(&self, other: &Self) -> bool {
        let Self {
            machine_ids,
            switch_ids,
            power_shelf_ids,
            activities,
            requested_at: _,
            requested_rack_ids: _,
            action_id: _,
        } = self;
        *machine_ids == other.machine_ids
            && *switch_ids == other.switch_ids
            && *power_shelf_ids == other.power_shelf_ids
            && *activities == other.activities
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RackConfig {
    /// Discovery started this ingestion cycle. Cleared on completion or an
    /// explicit reprovision; on-demand requests never enable automatic resets.
    /// Absent in predecessor rows, which do not gain an implicit reset.
    #[serde(default)]
    pub ingestion_in_progress: bool,

    /// Retired: the rack controller no longer acts on this flag; reprovision
    /// the rack through its NVLink Domain.
    #[serde(default)]
    pub reprovision_requested: bool,

    /// Retired: on-demand maintenance requests go to the rack's NVLink Domain.
    /// The rack controller clears a value left by a retired workflow.
    #[serde(default)]
    pub maintenance_requested: Option<MaintenanceScope>,

    /// Retired: termination is requested on the rack's NVLink Domain. The rack
    /// controller consumes a value left by a retired workflow.
    #[serde(default)]
    pub maintenance_termination_requested: bool,
}

/// Reason a rack will not accept a new on-demand maintenance request.
/// See `Rack::check_accepts_maintenance`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RackMaintenanceRejection {
    /// The rack is not in `Ready` or `Error`. Carries the current state so
    /// callers can report exactly what state they saw.
    NotReadyOrError(RackState),
    /// A maintenance request is already pending on this rack.
    AlreadyPending,
}

impl Display for RackMaintenanceRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RackMaintenanceRejection::NotReadyOrError(state) => write!(
                f,
                "rack is not in Ready or Error state (current: {state:?}); \
                 maintenance can only be requested from those states",
            ),
            RackMaintenanceRejection::AlreadyPending => {
                write!(f, "rack already has a pending maintenance request")
            }
        }
    }
}

impl Rack {
    /// Tells us if this rack will accept a new on-demand maintenance requests
    /// right now. Used by every caller that writes to `RackConfig::maintenance_requested`
    /// (e.g. the on-demand-maintenance gRPC handler + and the Component Manager
    /// state controller wrappers). This gives us a way to gate maintenance requests
    /// making their way into the backing `maintenance_requested` data in `RackConfig`.
    pub fn check_accepts_maintenance(&self) -> Result<(), RackMaintenanceRejection> {
        if !matches!(
            *self.controller_state,
            RackState::Ready | RackState::Error { .. }
        ) {
            return Err(RackMaintenanceRejection::NotReadyOrError(
                self.controller_state.value.clone(),
            ));
        }
        if self.config.maintenance_requested.is_some() {
            return Err(RackMaintenanceRejection::AlreadyPending);
        }
        Ok(())
    }
}

// ============================================================================
// SLA & CONVERSIONS
// ============================================================================

pub fn state_sla(state: &RackState, state_version: &ConfigVersion) -> StateSla {
    let _time_in_state = chrono::Utc::now()
        .signed_duration_since(state_version.timestamp())
        .to_std()
        .unwrap_or(std::time::Duration::from_secs(60 * 60 * 24));

    // TODO[#416]: Define SLAs for validation and maintenance states
    match state {
        RackState::Created => StateSla::no_sla(),
        RackState::Discovering => StateSla::no_sla(),
        RackState::Validating { .. } => StateSla::no_sla(),
        RackState::Ready => StateSla::no_sla(),
        RackState::Maintenance { .. } => StateSla::no_sla(),
        RackState::Error { .. } => StateSla::no_sla(),
        RackState::Deleting => StateSla::no_sla(),
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use carbide_uuid::power_shelf::{PowerShelfIdSource, PowerShelfType};
    use carbide_uuid::switch::{SwitchIdSource, SwitchType};

    use super::*;

    #[test]
    fn maintenance_scope_applies_to_selected_rack() {
        use carbide_test_support::value_scenarios;

        let rack_a = RackId::new("rack-a");
        let rack_b = RackId::new("rack-b");
        let gpu_on_a = MaintenanceScope {
            machine_ids: vec![
                "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30"
                    .parse()
                    .unwrap(),
            ],
            requested_rack_ids: vec![rack_a.clone()],
            ..Default::default()
        };
        value_scenarios!(
            run = |(scope, rack): (MaintenanceScope, &RackId)| scope.applies_to_rack(rack);
            "a full-rack request covers every rack of the Domain" {
                (MaintenanceScope::default(), &rack_b) => true,
            }
            "a device request covers the racks of its devices" {
                (gpu_on_a.clone(), &rack_a) => true,
            }
            "a device request does not cover the other racks" {
                (gpu_on_a.clone(), &rack_b) => false,
            }
            "a device request without a requested rack covers none" {
                (MaintenanceScope { requested_rack_ids: vec![], ..gpu_on_a }, &rack_a) => false,
            }
        );
    }

    #[test]
    fn maintenance_scope_reads_legacy_single_requested_rack() {
        carbide_test_support::value_scenarios!(
            run = |json: &str| {
                serde_json::from_str::<MaintenanceScope>(json)
                    .unwrap()
                    .requested_rack_ids
            };
            "a request persisted before multi-rack requests names one rack" {
                r#"{"requested_rack_id":"rack-a"}"# => vec![RackId::new("rack-a")],
            }
            "a multi-rack request names every rack" {
                r#"{"requested_rack_ids":["rack-a","rack-b"]}"# =>
                    vec![RackId::new("rack-a"), RackId::new("rack-b")],
            }
            "a full-rack request names none" {
                "{}" => Vec::<RackId>::new(),
            }
        );
    }

    #[test]
    fn rack_firmware_summary_preserves_evidence_and_override_semantics() {
        use health_report::{
            HealthAlertClassification, HealthProbeAlert, HealthProbeId, HealthReport,
        };

        let started = Utc::now();
        let mut report = HealthReport::empty(HealthReport::RACK_FIRMWARE_SOURCE.to_string());
        report.alerts = [
            ("switch/BMC", "switch BMC: 1 versus 2", started),
            (
                "compute/BIOS",
                "compute BIOS: 3 versus 4",
                started - chrono::Duration::seconds(1),
            ),
        ]
        .into_iter()
        .map(|(target, message, in_alert_since)| HealthProbeAlert {
            id: HealthProbeId::rack_firmware_mismatch(),
            target: Some(target.to_string()),
            message: message.to_string(),
            in_alert_since: Some(in_alert_since),
            tenant_message: None,
            classifications: vec![HealthAlertClassification::hardware()],
        })
        .collect();
        let mut sources = HealthReportSources::default();
        sources.merges.insert(report.source.clone(), report.clone());
        let aggregate = derive_rack_aggregate_health(&sources);
        let [alert] = aggregate.alerts.as_slice() else {
            panic!("expected one rack firmware summary");
        };
        assert_eq!(alert.id, HealthProbeId::rack_firmware_mismatch());
        assert_eq!(alert.target, None);
        assert_eq!(
            alert.in_alert_since,
            Some(started - chrono::Duration::seconds(1))
        );
        assert_eq!(
            alert.classifications,
            vec![HealthAlertClassification::hardware()]
        );
        assert_eq!(
            alert.message,
            "Firmware version mismatch in 2 rack component(s):\ncompute BIOS: 3 versus 4\nswitch BMC: 1 versus 2"
        );
        assert_eq!(sources.merges[HealthReport::RACK_FIRMWARE_SOURCE], report);

        let mut external_report = report;
        external_report.source = "operator".to_string();
        let mut external_sources = HealthReportSources::default();
        external_sources
            .merges
            .insert(external_report.source.clone(), external_report.clone());
        let mut expected_alerts = external_report.alerts.clone();
        expected_alerts.sort_by(|first, second| first.target.cmp(&second.target));
        assert_eq!(
            derive_rack_aggregate_health(&external_sources).alerts,
            expected_alerts
        );
        sources.replace = Some(external_report.clone());
        assert_eq!(derive_rack_aggregate_health(&sources), external_report);
    }

    #[test]
    fn power_sequence_preserves_legacy_states_and_submitted_targets() {
        let host_id: HostMachineId = "fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30"
            .parse()
            .unwrap();
        for (encoded, rack_power, restart_machine_ids) in [
            (
                serde_json::json!({"PowerSequence": {"rack_power": "PoweringOn"}}),
                RackPowerState::PoweringOn,
                None,
            ),
            (
                serde_json::json!({"PowerSequence": {"rack_power": "PoweringOff"}}),
                RackPowerState::PoweringOff,
                None,
            ),
            (
                serde_json::json!({"PowerSequence": {"rack_power": "PowerReset"}}),
                RackPowerState::PowerReset,
                None,
            ),
            (
                serde_json::json!({"PowerSequence": {"rack_power": "PowerReset", "restart_machine_ids": []}}),
                RackPowerState::PowerReset,
                Some(vec![]),
            ),
            (
                serde_json::json!({"PowerSequence": {"rack_power": "PowerReset", "restart_machine_ids": [host_id]}}),
                RackPowerState::PowerReset,
                Some(vec![host_id]),
            ),
        ] {
            let expected = RackMaintenanceState::PowerSequence {
                rack_power,
                restart_machine_ids,
            };
            let decoded: RackMaintenanceState = serde_json::from_value(encoded.clone()).unwrap();
            assert_eq!(decoded, expected);
            assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
        }
    }

    // ConfigureNmxClusterState wire compatibility

    /// Pins the shapes a `controller_state` row can hold for a rack that was
    /// mid-maintenance under the retired synchronous workflow. Decoding these
    /// keeps one such row from failing the batch queries that load every rack.
    #[test]
    fn configure_nmx_cluster_state_decodes_retired_sub_states() {
        for (encoded, expected) in [
            (
                serde_json::json!("DisableScaleUpFabricState"),
                ConfigureNmxClusterState::DisableScaleUpFabricState,
            ),
            (
                serde_json::json!("ConfigureScaleUpFabricManager"),
                ConfigureNmxClusterState::ConfigureScaleUpFabricManager,
            ),
            (
                serde_json::json!("WaitForFabricStatus"),
                ConfigureNmxClusterState::WaitForFabricStatus,
            ),
            (
                serde_json::json!({"ConfigureCertificates": {"configure_certificate": "Start"}}),
                ConfigureNmxClusterState::ConfigureCertificates {},
            ),
            (
                serde_json::json!({
                    "ConfigureCertificates": {
                        "configure_certificate": {
                            "WaitForComplete": {"jobs": [{"switch_id": "s", "job_id": "j"}]}
                        }
                    }
                }),
                ConfigureNmxClusterState::ConfigureCertificates {},
            ),
        ] {
            let decoded: ConfigureNmxClusterState = serde_json::from_value(encoded.clone())
                .unwrap_or_else(|error| panic!("{encoded} should decode: {error}"));

            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn rack_state_decodes_retired_nmx_sub_state_without_failing_the_row() {
        let persisted = serde_json::json!({
            "state": "maintenance",
            "maintenance_state": {
                "ConfigureNmxCluster": {"configure_nmx_cluster": "WaitForFabricStatus"}
            }
        });

        let state: RackState =
            serde_json::from_value(persisted).expect("persisted rack state should decode");

        assert_eq!(
            state,
            RackState::Maintenance {
                maintenance_state: RackMaintenanceState::ConfigureNmxCluster {
                    configure_nmx_cluster: ConfigureNmxClusterState::WaitForFabricStatus,
                },
            }
        );
    }

    #[test]
    fn rack_error_recovery_policy_decodes_legacy_and_explicit_states() {
        scenarios!(
            run = |encoded| serde_json::from_str::<RackState>(encoded).map_err(|error| error.to_string());

            "legacy error retains automatic component recovery" {
                r#"{"state":"error","cause":"switch failed"}"# => Yields(RackState::Error {
                    certificate_failure: None,
                    cause: "switch failed".to_string(),
                    recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
                }),
            }

            "maintenance error requires a new request" {
                r#"{"state":"error","cause":"maintenance failed","recovery_policy":"maintenance_request_required"}"# => Yields(RackState::Error {
                    certificate_failure: None,
                    cause: "maintenance failed".to_string(),
                    recovery_policy: RackErrorRecoveryPolicy::MaintenanceRequestRequired,
                }),
            }
        );
    }

    // ── MaintenanceScope ────────────────────────────────────────────────

    #[test]
    fn is_full_rack_when_all_lists_empty() {
        let scope = MaintenanceScope::default();
        assert!(scope.is_full_rack());
    }

    #[test]
    fn is_not_full_rack_with_machines() {
        let scope = MaintenanceScope {
            machine_ids: vec![
                MachineId::new(MachineIdSource::Tpm, [0; 32], MachineType::Host)
                    .try_into()
                    .unwrap(),
            ],
            ..Default::default()
        };
        assert!(!scope.is_full_rack());
    }

    #[test]
    fn is_not_full_rack_with_switches() {
        let scope = MaintenanceScope {
            switch_ids: vec![SwitchId::new(
                SwitchIdSource::Tpm,
                [0; 32],
                SwitchType::NvLink,
            )],
            ..Default::default()
        };
        assert!(!scope.is_full_rack());
    }

    #[test]
    fn is_not_full_rack_with_power_shelves() {
        let scope = MaintenanceScope {
            power_shelf_ids: vec![PowerShelfId::new(
                PowerShelfIdSource::Tpm,
                [0; 32],
                PowerShelfType::Rack,
            )],
            ..Default::default()
        };
        assert!(!scope.is_full_rack());
    }

    #[test]
    fn should_run_all_except_power_sequence_when_activities_empty() {
        let scope = MaintenanceScope::default();
        assert!(scope.should_run(&MaintenanceActivity::FirmwareUpgrade {
            firmware_version: None,
            components: vec![],
            force_update: false,
        }));
        assert!(scope.should_run(&MaintenanceActivity::NvosUpdate {
            config_json: String::new(),
        }));
        assert!(scope.should_run(&MaintenanceActivity::ConfigureNmxCluster));
        assert!(!scope.should_run(&MaintenanceActivity::PowerSequence));
    }

    #[test]
    fn should_run_only_selected_activity() {
        let scope = MaintenanceScope {
            activities: vec![MaintenanceActivity::FirmwareUpgrade {
                firmware_version: Some("v2.0".into()),
                components: vec![],
                force_update: false,
            }],
            ..Default::default()
        };
        assert!(scope.should_run(&MaintenanceActivity::FirmwareUpgrade {
            firmware_version: None,
            components: vec![],
            force_update: false,
        }));
        assert!(!scope.should_run(&MaintenanceActivity::NvosUpdate {
            config_json: String::new(),
        }));
        assert!(!scope.should_run(&MaintenanceActivity::ConfigureNmxCluster));
        assert!(!scope.should_run(&MaintenanceActivity::PowerSequence));
    }

    #[test]
    fn should_run_multiple_selected_activities() {
        let scope = MaintenanceScope {
            activities: vec![
                MaintenanceActivity::FirmwareUpgrade {
                    firmware_version: None,
                    components: vec![],
                    force_update: false,
                },
                MaintenanceActivity::NvosUpdate {
                    config_json: r#"{"Id":"fw-nvos"}"#.into(),
                },
                MaintenanceActivity::PowerSequence,
            ],
            ..Default::default()
        };
        assert!(scope.should_run(&MaintenanceActivity::FirmwareUpgrade {
            firmware_version: Some("v1.0".into()),
            components: vec![],
            force_update: false,
        }));
        assert!(!scope.should_run(&MaintenanceActivity::ConfigureNmxCluster));
        assert!(scope.should_run(&MaintenanceActivity::NvosUpdate {
            config_json: String::new(),
        }));
        assert!(scope.should_run(&MaintenanceActivity::PowerSequence));
    }

    // ── MaintenanceActivity ─────────────────────────────────────────────

    #[test]
    fn same_kind_matches_regardless_of_config() {
        let a = MaintenanceActivity::FirmwareUpgrade {
            firmware_version: Some("v1".into()),
            components: vec!["BMC".into()],
            force_update: false,
        };
        let b = MaintenanceActivity::FirmwareUpgrade {
            firmware_version: None,
            components: vec![],
            force_update: false,
        };
        assert!(a.same_kind(&b));

        let a = MaintenanceActivity::NvosUpdate {
            config_json: r#"{"Id":"fw-a"}"#.into(),
        };
        let b = MaintenanceActivity::NvosUpdate {
            config_json: String::new(),
        };
        assert!(a.same_kind(&b));
    }

    #[test]
    fn same_kind_does_not_match_different_variants() {
        let a = MaintenanceActivity::FirmwareUpgrade {
            firmware_version: None,
            components: vec![],
            force_update: false,
        };
        let b = MaintenanceActivity::ConfigureNmxCluster;
        assert!(!a.same_kind(&b));
    }

    #[test]
    fn maintenance_activity_display() {
        assert_eq!(
            MaintenanceActivity::FirmwareUpgrade {
                firmware_version: None,
                components: vec![],
                force_update: false,
            }
            .to_string(),
            "FirmwareUpgrade"
        );
        assert_eq!(
            MaintenanceActivity::ConfigureNmxCluster.to_string(),
            "ConfigureNmxCluster"
        );
        assert_eq!(
            MaintenanceActivity::NvosUpdate {
                config_json: String::new(),
            }
            .to_string(),
            "NvosUpdate"
        );
        assert_eq!(
            MaintenanceActivity::PowerSequence.to_string(),
            "PowerSequence"
        );
    }

    #[test]
    fn rack_config_defaults_missing_maintenance_termination_request_to_false() {
        let config: RackConfig = serde_json::from_str("{}").unwrap();
        assert!(!config.maintenance_termination_requested);
        assert!(!config.ingestion_in_progress);

        let config: RackConfig =
            serde_json::from_str(r#"{"maintenance_termination_requested":true}"#).unwrap();
        assert!(config.maintenance_termination_requested);
    }

    #[test]
    fn nvos_switch_status_defaults_missing_password_update_state() {
        let status: NvosUpdateSwitchStatus = serde_json::from_str(
            r#"{"mac":"00:11:22:33:44:55","bmc_ip":"192.0.2.10","nvos_ip":"192.0.2.20","status":"completed"}"#,
        )
        .unwrap();

        assert_eq!(status.password_update, NvosPasswordUpdateState::NotStarted);
    }

    #[test]
    fn predecessor_nvos_job_has_no_request_metadata() {
        let job: NvosUpdateJob = serde_json::from_str(r#"{"job_id":null,"firmware_id":"fw","image_filename":"nvos.img","local_file_path":"","version":null,"status":"completed","started_at":null,"completed_at":null}"#).unwrap();
        assert!(job.request.is_none());
    }

    #[test]
    fn predecessor_nvos_request_has_no_captured_target() {
        let request: RackNvosUpdateRequest = serde_json::from_value(serde_json::json!({
            "requested_at": "2026-11-19T00:00:00Z",
            "switch_ids": [],
            "firmware": true,
            "skipped": false,
            "failure": null
        }))
        .unwrap();
        assert!(request.target_version.is_none());
    }

    // ── Rack::check_accepts_maintenance ─────────────────────────────────

    fn test_rack(state: RackState, maintenance_requested: Option<MaintenanceScope>) -> Rack {
        Rack {
            id: RackId::default(),
            rack_profile_id: None,
            rack_group_id: None,
            config: RackConfig {
                maintenance_requested,
                ..Default::default()
            },
            controller_state: Versioned::new(state, ConfigVersion::initial()),
            controller_state_outcome: None,
            firmware_upgrade_job: None,
            nvos_update_job: None,
            health_reports: Default::default(),
            created: Utc::now(),
            updated: Utc::now(),
            deleted: None,
            metadata: Metadata::default(),
            version: ConfigVersion::initial(),
        }
    }

    // check_accepts_maintenance: Ready/Error (with no pending request) accept;
    // every other state is rejected as NotReadyOrError, and a state that already
    // has a pending request is rejected as AlreadyPending. The originals only
    // asserted the rejection variant (via matches!), so we compare the error's
    // discriminant rather than its full value. The input is the (state, pending)
    // pair handed to `test_rack`.
    #[test]
    fn check_accepts_maintenance_cases() {
        // Discriminant sentinels for the two rejection variants.
        let not_ready_or_error = std::mem::discriminant(
            &RackMaintenanceRejection::NotReadyOrError(RackState::Created),
        );
        let already_pending = std::mem::discriminant(&RackMaintenanceRejection::AlreadyPending);

        scenarios!(
            run = |(state, maintenance_requested)| {
                test_rack(state, maintenance_requested)
                    .check_accepts_maintenance()
                    .map_err(|e| std::mem::discriminant(&e))
            };
            "accepts in ready state" {
                (RackState::Ready, None) => Yields(()),
            }

            "accepts in error state" {
                (
                    RackState::Error {
                        certificate_failure: None,
                        cause: "something broke".into(),
                        recovery_policy: RackErrorRecoveryPolicy::ComponentsReady,
                    },
                    None,
                ) => Yields(()),
            }

            "rejects in created state" {
                (RackState::Created, None) => FailsWith(not_ready_or_error),
            }

            "rejects in discovering state" {
                (RackState::Discovering, None) => FailsWith(not_ready_or_error),
            }

            "rejects in maintenance state" {
                (
                    RackState::Maintenance {
                        maintenance_state: RackMaintenanceState::Completed,
                    },
                    None,
                ) => FailsWith(not_ready_or_error),
            }

            "rejects when already pending" {
                (RackState::Ready, Some(MaintenanceScope::default())) => FailsWith(already_pending),
            }
        );
    }

    // ── RackMaintenanceRejection display ────────────────────────────────

    #[test]
    fn rejection_not_ready_or_error_display() {
        let rejection = RackMaintenanceRejection::NotReadyOrError(RackState::Discovering);
        let msg = rejection.to_string();
        assert!(msg.contains("not in Ready or Error state"));
    }

    #[test]
    fn rejection_already_pending_display() {
        let rejection = RackMaintenanceRejection::AlreadyPending;
        let msg = rejection.to_string();
        assert!(msg.contains("already has a pending maintenance request"));
    }

    // ── FirmwareProgressState ───────────────────────────────────────────

    #[test]
    fn firmware_progress_state_round_trips_persisted_wire_values() {
        let cases = [
            (FirmwareProgressState::Pending, "\"pending\""),
            (FirmwareProgressState::InProgress, "\"in_progress\""),
            (FirmwareProgressState::Completed, "\"completed\""),
            (FirmwareProgressState::Failed, "\"failed\""),
            (
                FirmwareProgressState::Unknown("verifying".into()),
                "\"verifying\"",
            ),
        ];

        for (state, wire) in cases {
            assert_eq!(serde_json::to_string(&state).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<FirmwareProgressState>(wire).unwrap(),
                state
            );
        }
    }

    #[test]
    fn firmware_upgrade_job_preserves_shelf_membership() {
        for ids in [
            None,
            Some(Vec::new()),
            Some(vec![PowerShelfId::from(uuid::Uuid::from_bytes([1; 16]))]),
        ] {
            let mut wire = serde_json::json!({ "job_id": null, "status": null, "started_at": null, "completed_at": null });
            if let Some(ids) = &ids {
                wire["ingestion_power_shelf_ids"] = serde_json::to_value(ids).unwrap();
            }
            let job: FirmwareUpgradeJob = serde_json::from_value(wire).unwrap();
            let reloaded: FirmwareUpgradeJob =
                serde_json::from_str(&serde_json::to_string(&job).unwrap()).unwrap();
            assert_eq!(reloaded.ingestion_power_shelf_ids, ids);
        }
    }

    #[test]
    fn firmware_upgrade_job_preserves_completed_return_marker() {
        scenarios!(
            run = |marker: Option<bool>| -> Result<bool, String> {
                // Predecessor job JSON has no return marker or device lists.
                let mut wire = serde_json::json!({
                    "job_id": "parent-job", "status": "in_progress",
                    "started_at": null, "completed_at": null
                });
                if let Some(marker) = marker {
                    wire["return_to_completed"] = serde_json::json!(marker);
                }
                let job: FirmwareUpgradeJob = serde_json::from_value(wire).map_err(|error| error.to_string())?;
                let persisted = serde_json::to_string(&job).map_err(|error| error.to_string())?;
                let resumed: FirmwareUpgradeJob =
                    serde_json::from_str(&persisted).map_err(|error| error.to_string())?;
                Ok(resumed.return_to_completed)
            };
            "legacy and normal jobs retain the normal maintenance continuation" {
                None => Yields(false),
                Some(false) => Yields(false),
            }
            "supplemental jobs retain their continuation after reload" {
                Some(true) => Yields(true),
            }
        );
    }

    #[test]
    fn firmware_upgrade_job_tolerates_an_unrecognized_device_status() {
        let job: FirmwareUpgradeJob = serde_json::from_str(
            r#"{
                "job_id": "parent-job",
                "firmware_id": "fw-1",
                "status": "in_progress",
                "started_at": null,
                "completed_at": null,
                "machines": [
                    {
                        "node_id": "node-1",
                        "mac": "00:11:22:33:44:55",
                        "bmc_ip": "192.0.2.10",
                        "status": "in_progress"
                    },
                    {
                        "node_id": "node-2",
                        "mac": "00:11:22:33:44:56",
                        "bmc_ip": "192.0.2.11",
                        "status": "sideways"
                    }
                ]
            }"#,
        )
        .expect("one unrecognized device status must not fail the whole rack row");

        assert_eq!(job.status, Some(FirmwareProgressState::InProgress));
        assert_eq!(job.machines[0].status, FirmwareProgressState::InProgress);
        assert_eq!(
            job.machines[1].status,
            FirmwareProgressState::Unknown("sideways".into())
        );
        assert!(!job.machines[1].status.is_terminal());
    }
}
